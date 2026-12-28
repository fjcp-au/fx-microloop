//! Sorting a provider's HTTP error into what it means for the agent: a usage limit
//! that stops it for longer than a retry (the turn ends with `turn_end.limit`), a
//! per-minute rate limit (a retry clears it), or a plain failure.
//!
//! The table is in fx-agents-arch's `docs/2026-11-26-limits-and-cold-resume-design.md`;
//! the wire is `microprotocol::limits` (fx-microprotocol's `docs/limits.md`). It matches
//! on the status code and the error's own `type` and `code` first, and on the message
//! text only where a provider gives nothing else (Anthropic words both its credit and
//! its cap errors as a bare `invalid_request_error`, and Fireworks' 412 says only that
//! the account is suspended at its spending limit). The message is the provider's own
//! words: shown, and read only to tell those two apart and to find a cap's reset.

use std::time::Duration;

use microprotocol::limits::{Limit, LimitKind};
use microprotocol_util::clock::days_from_civil;
use microprotocol_util::pyfmt::take_chars;
use serde_json::Value;

/// what a rate-limited request waits when the reply gives no `retry-after`
const DEFAULT_WAIT: Duration = Duration::from_secs(5);
/// a `retry-after` longer than this is no per-minute limit: it is not waited for
const LONGEST_WAIT: Duration = Duration::from_secs(60);

/// what a failed HTTP reply is
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    /// a usage limit: the turn ends with it (the caller fills in `provider`)
    Limit(Limit),
    /// a per-minute limit on requests or tokens: no beacon, a retry
    Rate,
    /// anything else, as it has always been reported
    Other,
}

/// sort the reply to a request (its status code and body text)
pub fn classify(code: u16, body: &str) -> Verdict {
    let parsed: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    // Anthropic nests {"type":"error","error":{...}}, the others {"error":{...}}
    let error = parsed.get("error").filter(|e| e.is_object());
    let field = |name: &str| error.and_then(|e| e.get(name)).and_then(Value::as_str);
    let kind = field("type");
    let provider_code = field("code");
    let message = field("message").or_else(|| parsed.get("message").and_then(Value::as_str)).or_else(|| parsed.get("error").and_then(Value::as_str));
    let said = message.map(str::to_lowercase).unwrap_or_default();
    let limit = |kind: LimitKind, resets_at: Option<i64>| {
        let text = message.map(str::to_string).or_else(|| Some(take_chars(body.trim(), 500).to_string()).filter(|t| !t.is_empty()));
        Verdict::Limit(Limit { kind, resets_at, topup: kind == LimitKind::Credit, message: text, ..Limit::default() })
    };
    match code {
        // OpenRouter, and any provider that answers a spent balance with its own status
        402 => limit(LimitKind::Credit, None),
        // OpenAI: the quota is the account's money, not a rate
        429 if kind == Some("insufficient_quota") || provider_code == Some("insufficient_quota") => limit(LimitKind::Credit, None),
        429 => Verdict::Rate,
        // Fireworks: an account suspended at its spending limit (the text may sit in `error` as a bare string)
        412 if spending_suspended(&said, body) => limit(LimitKind::Credit, None),
        400 if kind == Some("invalid_request_error") && said.contains("credit balance is too low") => limit(LimitKind::Credit, None),
        400 if kind == Some("invalid_request_error") && said.contains("reached your specified") && said.contains("usage limit") => {
            limit(LimitKind::Cap, said.find("regain access on ").and_then(|i| reset_at(&said[i + "regain access on ".len()..])))
        }
        _ => Verdict::Other,
    }
}

/// Fireworks' 412 body names a suspension for the spending limit, in the error's message or as the body's own text
fn spending_suspended(said: &str, body: &str) -> bool {
    let text = if said.is_empty() { body.to_lowercase() } else { said.to_string() };
    text.contains("suspended") || text.contains("spending limit")
}

/// a cap's reset, from "2026-12-01 at 00:00 UTC. ...": epoch seconds, or None when
/// the text is not in that form (another zone is not guessed at)
fn reset_at(text: &str) -> Option<i64> {
    let (date, rest) = text.split_once(" at ")?;
    let (time, rest) = rest.split_once(' ')?;
    if !rest.starts_with("utc") {
        return None;
    }
    let number = |s: &str| s.parse::<i64>().ok();
    let mut d = date.split('-');
    let (y, m, day) = (number(d.next()?)?, number(d.next()?)?, number(d.next()?)?);
    let (h, min) = time.split_once(':')?;
    let (h, min) = (number(h)?, number(min)?);
    if d.next().is_some() || !(1..=12).contains(&m) || !(1..=31).contains(&day) || !(0..24).contains(&h) || !(0..60).contains(&min) {
        return None;
    }
    Some(days_from_civil(y, m as u32, day as u32) * 86_400 + h * 3600 + min * 60)
}

/// how long a rate-limited request waits before it is sent again: the reply's
/// `retry-after` (seconds), else a default; None when that is too long to be a
/// per-minute limit, and the failure is reported as it is
pub fn retry_wait(retry_after: Option<&str>) -> Option<Duration> {
    let wait = match retry_after.map(str::trim) {
        Some(v) => match v.parse::<f64>() {
            Ok(s) if s.is_finite() && s >= 0.0 => Duration::try_from_secs_f64(s).ok()?,
            _ => DEFAULT_WAIT, // an HTTP date, or nonsense
        },
        None => DEFAULT_WAIT,
    };
    (wait <= LONGEST_WAIT).then_some(wait)
}

#[cfg(test)]
mod tests;
