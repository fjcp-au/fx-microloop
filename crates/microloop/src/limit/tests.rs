//! The provider error bodies below are the shapes the providers send (Anthropic's
//! `{"type":"error","error":{...},"request_id":...}`, the others' `{"error":{...}}`).

use super::*;

const ANTHROPIC_CREDIT: &str = r#"{"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing to upgrade or purchase credits."},"request_id":"req_011CTxxxxxxxxxxxxxxxxxxx"}"#;
const ANTHROPIC_CAP: &str = r#"{"type":"error","error":{"type":"invalid_request_error","message":"You have reached your specified API usage limits. You will regain access on 2026-12-01 at 00:00 UTC."},"request_id":"req_011CTxxxxxxxxxxxxxxxxxxx"}"#;
const ANTHROPIC_RATE: &str = r#"{"type":"error","error":{"type":"rate_limit_error","message":"This request would exceed the rate limit for your organization (0000) of 30,000 input tokens per minute. For details, refer to: https://docs.claude.com/en/api/rate-limits."},"request_id":"req_011CTxxxxxxxxxxxxxxxxxxx"}"#;
const ANTHROPIC_OVERLOADED: &str = r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"},"request_id":"req_011CTxxxxxxxxxxxxxxxxxxx"}"#;
const OPENROUTER_CREDIT: &str = r#"{"error":{"message":"Insufficient credits. Add more using https://openrouter.ai/settings/credits","code":402}}"#;
const OPENAI_QUOTA: &str = r#"{"error":{"message":"You exceeded your current quota, please check your plan and billing details. For more information on this error, read the docs: https://platform.openai.com/docs/guides/error-codes/api-errors.","type":"insufficient_quota","param":null,"code":"insufficient_quota"}}"#;
const OPENAI_RATE: &str = r#"{"error":{"message":"Rate limit reached for gpt-4o in organization org-xxxx on tokens per min (TPM): Limit 30000, Used 29000, Requested 4000. Please try again in 6s.","type":"tokens","param":null,"code":"rate_limit_exceeded"}}"#;

fn limit(verdict: Verdict) -> Limit {
    match verdict {
        Verdict::Limit(l) => l,
        other => panic!("not a limit: {other:?}"),
    }
}

#[test]
fn anthropic_credit_is_a_credit_limit_with_no_reset() {
    let l = limit(classify(400, ANTHROPIC_CREDIT));
    assert_eq!((l.kind, l.resets_at, l.topup), (LimitKind::Credit, None, true));
    assert_eq!(l.message.as_deref(), Some("Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing to upgrade or purchase credits."));
    assert_eq!((l.source, l.provider, l.window), (None, None, None)); // the caller names the provider
}

#[test]
fn anthropic_cap_is_a_cap_limit_with_its_reset() {
    let l = limit(classify(400, ANTHROPIC_CAP));
    assert_eq!((l.kind, l.resets_at, l.topup), (LimitKind::Cap, Some(1_796_083_200), false)); // 2026-12-01 00:00 UTC
    assert_eq!(l.message.as_deref(), Some("You have reached your specified API usage limits. You will regain access on 2026-12-01 at 00:00 UTC."));
}

#[test]
fn a_cap_whose_reset_does_not_parse_has_none() {
    for text in ["You have reached your specified workspace API usage limits.",
                 "You have reached your specified API usage limits. You will regain access on soon.",
                 "You have reached your specified API usage limits. You will regain access on 2026-12-01 at 00:00 PST.",
                 "You have reached your specified API usage limits. You will regain access on 2026-13-01 at 00:00 UTC.",
                 "You have reached your specified API usage limits. You will regain access on 2026-12-01 at 25:00 UTC.",
                 "You have reached your specified API usage limits. You will regain access on 2026-12-01-02 at 00:00 UTC.",
                 "You have reached your specified API usage limits. You will regain access on x-12-01 at 00:00 UTC.",
                 "You have reached your specified API usage limits. You will regain access on 2026-12-01 at 0000 UTC."] {
        let body = serde_json::json!({"type": "error", "error": {"type": "invalid_request_error", "message": text}}).to_string();
        let l = limit(classify(400, &body));
        assert_eq!((l.kind, l.resets_at), (LimitKind::Cap, None), "{text}");
    }
    // and a workspace's cap, with its date, reads the same
    let body = ANTHROPIC_CAP.replace("API usage", "workspace API usage");
    assert_eq!(limit(classify(400, &body)).resets_at, Some(1_796_083_200));
}

#[test]
fn openrouter_402_is_a_credit_limit_by_code_alone() {
    let l = limit(classify(402, OPENROUTER_CREDIT));
    assert_eq!((l.kind, l.resets_at, l.topup), (LimitKind::Credit, None, true));
    assert_eq!(l.message.as_deref(), Some("Insufficient credits. Add more using https://openrouter.ai/settings/credits"));
    // a body that is not JSON still carries its words, clipped
    let l = limit(classify(402, "Payment Required"));
    assert_eq!((l.kind, l.message.as_deref()), (LimitKind::Credit, Some("Payment Required")));
    assert_eq!(limit(classify(402, "")).message, None);
}

#[test]
fn openai_insufficient_quota_is_credit_on_the_type_or_the_code() {
    let l = limit(classify(429, OPENAI_QUOTA));
    assert_eq!((l.kind, l.resets_at, l.topup), (LimitKind::Credit, None, true));
    assert!(l.message.unwrap().starts_with("You exceeded your current quota"));
    // either field alone is enough
    assert!(matches!(classify(429, r#"{"error":{"type":"insufficient_quota"}}"#), Verdict::Limit(_)));
    assert!(matches!(classify(429, r#"{"error":{"code":"insufficient_quota"}}"#), Verdict::Limit(_)));
}

#[test]
fn a_per_minute_429_is_a_rate_not_a_limit() {
    assert_eq!(classify(429, ANTHROPIC_RATE), Verdict::Rate);
    assert_eq!(classify(429, OPENAI_RATE), Verdict::Rate);
    assert_eq!(classify(429, "Too Many Requests"), Verdict::Rate);
    assert_eq!(classify(429, ""), Verdict::Rate);
}

#[test]
fn overload_and_server_errors_are_neither() {
    assert_eq!(classify(529, ANTHROPIC_OVERLOADED), Verdict::Other);
    for code in [500, 502, 503, 504] {
        assert_eq!(classify(code, "oops"), Verdict::Other);
    }
}

#[test]
fn other_400s_are_not_limits() {
    // a bad request that is not about money
    assert_eq!(classify(400, r#"{"type":"error","error":{"type":"invalid_request_error","message":"messages: text content blocks must be non-empty"}}"#), Verdict::Other);
    // the credit words under another type, or without an error object, are not matched
    assert_eq!(classify(400, r#"{"type":"error","error":{"type":"api_error","message":"credit balance is too low"}}"#), Verdict::Other);
    assert_eq!(classify(400, "credit balance is too low"), Verdict::Other);
    assert_eq!(classify(400, r#"{"error":"credit balance is too low"}"#), Verdict::Other);
    // a cap needs both halves of its text
    assert_eq!(classify(400, r#"{"error":{"type":"invalid_request_error","message":"reached your specified limit"}}"#), Verdict::Other);
    assert_eq!(classify(401, ANTHROPIC_CREDIT), Verdict::Other);
}

#[test]
fn fireworks_412_for_the_spending_limit_is_a_credit_limit() {
    let l = limit(classify(412, r#"{"error":{"message":"Account my-acct is suspended due to spending limit","type":"invalid_request_error"}}"#));
    assert_eq!(l.kind, LimitKind::Credit);
    assert!(l.topup);
    assert_eq!(l.resets_at, None);
    assert_eq!(l.message.as_deref(), Some("Account my-acct is suspended due to spending limit"));
    // the text as the error itself, or as the whole body
    let l = limit(classify(412, r#"{"error":"account suspended due to spending limit"}"#));
    assert_eq!(l.kind, LimitKind::Credit);
    assert_eq!(l.message.as_deref(), Some("account suspended due to spending limit"));
    assert_eq!(limit(classify(412, "Account suspended due to spending limit")).kind, LimitKind::Credit);
    // a 412 about anything else is no limit, nor is that text under another status
    assert_eq!(classify(412, r#"{"error":{"message":"precondition failed"}}"#), Verdict::Other);
    assert_eq!(classify(412, ""), Verdict::Other);
    assert_eq!(classify(400, r#"{"error":{"message":"suspended due to spending limit"}}"#), Verdict::Other);
}

#[test]
fn a_top_level_message_is_read_when_the_error_has_none() {
    let l = limit(classify(402, r#"{"message":"out of credit","error":{"code":402}}"#));
    assert_eq!(l.message.as_deref(), Some("out of credit"));
}

#[test]
fn retry_wait_follows_the_reply() {
    assert_eq!(retry_wait(Some("7")), Some(Duration::from_secs(7)));
    assert_eq!(retry_wait(Some(" 0 ")), Some(Duration::ZERO));
    assert_eq!(retry_wait(Some("1.5")), Some(Duration::from_millis(1500)));
    assert_eq!(retry_wait(Some("60")), Some(Duration::from_secs(60)));
    // none, an HTTP date or nonsense: the default
    for v in [None, Some("Wed, 21 Oct 2026 07:28:00 GMT"), Some("soon"), Some("-3"), Some("NaN")] {
        assert_eq!(retry_wait(v), Some(DEFAULT_WAIT), "{v:?}");
    }
    // too long for a per-minute limit: not waited for
    assert_eq!(retry_wait(Some("61")), None);
    assert_eq!(retry_wait(Some("3600")), None);
    assert_eq!(retry_wait(Some("1e30")), None);
}
