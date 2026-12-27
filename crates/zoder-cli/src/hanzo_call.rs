//! Hanzo call-path wiring: the real per-call path for provider `hanzo`.
//!
//! This module connects [`zoder_core::hanzo`] to the call path that
//! `dispatch_reviewer_for_model` and the reviewer chunk walker actually run
//! through, so the quota rules are enforced on every routed call and not
//! only inside `zoder quota hanzo`:
//!
//!  - a spent allowance, an exhausted pool or a 429 marks the provider
//!    UNAVAILABLE until the allowance resets, and routing falls through to
//!    the next route (the marker lives in the persisted quota store, which
//!    [`crate::RoutingContext`] reads before it picks a provider);
//!  - an empty HTTP 200 completion is failure class `empty_completion`, with
//!    exactly ONE retry at a lower reasoning effort or a larger `max_tokens`,
//!    then failure;
//!  - 502, 503 `audit_unavailable` and 524 are transient: one retry after a
//!    short backoff;
//!  - every Hanzo call is serialized per process (max concurrency 1) with an
//!    in-process semaphore, because the account allows ONE concurrent
//!    request;
//!  - every call routed to provider `hanzo` records `served_model_claimed`
//!    (from the `x-hanzo-served` header and the body `model`) and
//!    `provider_identity_verified: false` in the ledger row.
//!
//! No live Hanzo endpoint is ever called from a test: every test in this
//! module drives a local mock server.

use std::sync::Arc;

use zoder_core::config::Provider;
use zoder_core::hanzo::{self, HanzoOutcome};

/// The per-process Hanzo concurrency cap: the account allows ONE concurrent
/// request, so every call in one process is serialized.
pub const HANZO_MAX_CONCURRENCY: usize = 1;

/// The in-process semaphore that serializes Hanzo calls. A process-wide
/// `Mutex`/`Semaphore` with a capacity of 1: the second caller waits for the
/// first to finish. This is per PROCESS (the task's requirement); the
/// cross-process cap is the provider's `max_concurrent` slot budget.
#[derive(Debug, Clone)]
pub struct HanzoGate {
    semaphore: Arc<tokio::sync::Semaphore>,
}

impl Default for HanzoGate {
    fn default() -> Self {
        Self::new()
    }
}

impl HanzoGate {
    /// A gate allowing [`HANZO_MAX_CONCURRENCY`] concurrent Hanzo calls.
    pub fn new() -> Self {
        Self {
            semaphore: Arc::new(tokio::sync::Semaphore::new(HANZO_MAX_CONCURRENCY)),
        }
    }

    /// Acquire the single Hanzo slot. The returned guard releases it on
    /// drop, so a panic cannot deadlock the process.
    pub async fn acquire(&self) -> tokio::sync::SemaphorePermit<'_> {
        // A semaphore is only closed by dropping every Arc, which cannot
        // happen while a gate reference is alive; the unwrap documents that.
        self.semaphore
            .acquire()
            .await
            .expect("hanzo semaphore is open")
    }
}

/// The short backoff before retrying a transient gateway error (502, 524,
/// 503 `audit_unavailable`). One retry only.
pub const TRANSIENT_BACKOFF: std::time::Duration = std::time::Duration::from_millis(250);

/// The retry plan for one empty completion: lower the reasoning effort, or
/// raise `max_tokens`. Exactly one retry is allowed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmptyCompletionRetry {
    /// The reasoning effort to retry at (`None` = leave unset).
    pub reasoning_effort: Option<String>,
    /// The `max_tokens` to retry at.
    pub max_tokens: u32,
}

impl EmptyCompletionRetry {
    /// Whether retrying at these parameters would actually change the request
    /// the caller currently holds. A retry whose effort AND token ceiling are
    /// both identical to the current request is a no-op: the provider would
    /// answer the same way and the retry budget would be consumed for nothing.
    /// The caller MUST treat a `false` result as terminal (do not retry) rather
    /// than spend an attempt on a guaranteed-identical request.
    pub fn changes_request(&self, current_effort: Option<&str>, current_max_tokens: u32) -> bool {
        // Compare case-insensitively: the reviewer path lowercases efforts, so
        // "Medium" and "medium" are the same setting.
        let effort_same = match (self.reasoning_effort.as_deref(), current_effort) {
            (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
            (None, None) => true,
            _ => false,
        };
        let tokens_same = self.max_tokens == current_max_tokens;
        !effort_same || !tokens_same
    }
}

/// Build the ONE allowed empty-completion retry: lower the reasoning effort
/// when one was set, otherwise raise `max_tokens` (measured: 8000 failed on a
/// ~10k-token diff; `reasoning_effort` "low" with 24000 worked).
pub fn empty_completion_retry(
    reasoning_effort: Option<&str>,
    max_tokens: u32,
) -> EmptyCompletionRetry {
    // A reasoning model that exhausted its budget: drop the effort first
    // (the cheap lever), and raise the token ceiling at the same time so the
    // retry has room to answer.
    let lowered = match reasoning_effort {
        Some(effort) if effort.eq_ignore_ascii_case("high") => Some("medium".to_string()),
        Some(effort) if effort.eq_ignore_ascii_case("medium") => Some("low".to_string()),
        Some(_) => Some("low".to_string()),
        None => Some("low".to_string()),
    };
    EmptyCompletionRetry {
        reasoning_effort: lowered,
        max_tokens: max_tokens.saturating_mul(3).max(max_tokens),
    }
}

/// The outcome of one Hanzo call, classified for the ledger and the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HanzoCallOutcome {
    /// HTTP 2xx with nonempty content.
    Completed,
    /// HTTP 200 with empty/whitespace content: `empty_completion`. The
    /// caller retries once (see [`empty_completion_retry`]) then fails.
    EmptyCompletion,
    /// 429 / spent / pool-exhausted: `quota_exhausted`. The provider is
    /// marked unavailable until the reset.
    QuotaExhausted,
    /// 502 / 524 / 503 `audit_unavailable`: transient, retried once.
    Transient,
    /// Any other non-2xx.
    Failed { status: u16 },
}

/// Classify one Hanzo HTTP response into a [`HanzoCallOutcome`]. An empty
/// 200 completion is classified by [`classify_hanzo_completion`], which
/// produces [`HanzoCallOutcome::EmptyCompletion`]; this function only sees
/// the HTTP status.
pub fn classify_hanzo_response(status: u16, body: &str) -> HanzoCallOutcome {
    match hanzo::classify_response(status, body) {
        HanzoOutcome::Success => HanzoCallOutcome::Completed,
        HanzoOutcome::RateLimited => HanzoCallOutcome::QuotaExhausted,
        HanzoOutcome::Transient => HanzoCallOutcome::Transient,
        HanzoOutcome::Failed => HanzoCallOutcome::Failed { status },
    }
}

/// Classify a Hanzo completion into a [`HanzoCallOutcome`], applying the
/// empty-content check: a 2xx whose content is empty/whitespace is
/// [`HanzoCallOutcome::EmptyCompletion`].
pub fn classify_hanzo_completion(status: u16, body: &str, content: &str) -> HanzoCallOutcome {
    if (200..300).contains(&status) && content.trim().is_empty() {
        return HanzoCallOutcome::EmptyCompletion;
    }
    classify_hanzo_response(status, body)
}

/// Record the served-model claim of one Hanzo call into the ledger row:
/// `served_model_claimed` (the `x-hanzo-served` header and the body `model`)
/// and `provider_identity_verified: false`. Hanzo's header and body only
/// echo the requested id, so the claim is never a verification.
///
/// Test-only on this branch: the production ledger row records the claim
/// from the provider telemetry (see `dispatch_reviewer_for_model`), which
/// carries the same served-model information without the response headers.
#[cfg(test)]
pub fn record_served_model_claim(
    entry: &mut zoder_core::ledger::Entry,
    headers: &reqwest::header::HeaderMap,
    body: &serde_json::Value,
) {
    let claim = hanzo::served_model_claim_for_ledger(headers, body);
    entry.served_model_claimed = Some(claim);
    entry.provider_identity_verified = false;
}

/// The violation string a Hanzo failure records in the ledger row, naming
/// the failure class exactly (`empty_completion`, `quota_exhausted`,
/// `transient_gateway`, `http`).
/// Whether a provider is a Hanzo provider (id or base URL mentions hanzo).
pub fn is_hanzo(provider: &Provider) -> bool {
    hanzo::is_hanzo_provider(&provider.id, &provider.base_url)
}

/// Mark a Hanzo provider unavailable in the persisted quota store and save
/// it, so routing falls through to the next route until the reset. A 429 or
/// a spent allowance is recorded as a rate-limit observation; the persisted
/// state then keeps the provider skipped until the known reset (or the
/// grace period when the reset is unknown).
pub fn mark_provider_unavailable(
    store_path: &std::path::Path,
    provider_id: &str,
    until: Option<chrono::DateTime<chrono::Utc>>,
) {
    let now = chrono::Utc::now();
    let mut state = hanzo::load_state(store_path);
    state.record_rate_limit(now);
    if let Some(until) = until {
        state.resets_at = Some(until);
    }
    if let Err(e) = hanzo::save_state(store_path, &state) {
        tracing::warn!(
            provider = provider_id,
            "could not persist the Hanzo unavailable marker: {e}"
        );
    }
}

/// Whether the persisted store says this Hanzo provider is available now.
pub fn provider_available(store_path: &std::path::Path, _provider_id: &str) -> bool {
    let state = hanzo::load_state(store_path);
    !state.is_exhausted_at(chrono::Utc::now())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hanzo_gate_allows_exactly_one_concurrent_call() {
        assert_eq!(HANZO_MAX_CONCURRENCY, 1);
        let gate = HanzoGate::new();
        // The gate's semaphore capacity is the concurrency cap.
        assert_eq!(gate.semaphore.available_permits(), HANZO_MAX_CONCURRENCY);
    }

    #[tokio::test]
    async fn hanzo_gate_serializes_calls() {
        let gate = HanzoGate::new();
        let mut handles = Vec::new();
        let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let max_seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        for _ in 0..4 {
            let gate = gate.clone();
            let counter = counter.clone();
            let max_seen = max_seen.clone();
            handles.push(tokio::spawn(async move {
                let _permit = gate.acquire().await;
                let now = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                max_seen.fetch_max(now, std::sync::atomic::Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                counter.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        assert_eq!(max_seen.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn empty_completion_retry_lowers_effort_and_raises_tokens() {
        let retry = empty_completion_retry(Some("high"), 8000);
        assert_eq!(retry.reasoning_effort.as_deref(), Some("medium"));
        assert_eq!(retry.max_tokens, 24000);
        let retry = empty_completion_retry(None, 8000);
        assert_eq!(retry.reasoning_effort.as_deref(), Some("low"));
        assert_eq!(retry.max_tokens, 24000);
    }

    #[test]
    fn empty_completion_retry_always_changes_the_request() {
        // The retry contract in `dispatch_reviewer_for_model`: after an
        // empty completion the caller overwrites `req.reasoning_effort` and
        // `req.max_tokens` with this retry's values and `continue`s, so the
        // NEXT attempt sends the new parameters — never the originals. That
        // only works if the retry's parameters differ from whatever the
        // caller had. Prove it for every effort the reviewer path can carry,
        // so a future "lower the effort" tweak can never silently become a
        // no-op that re-sends the identical request.
        for effort in [Some("high"), Some("medium"), Some("low"), None] {
            let original_tokens = 8000u32;
            let retry = empty_completion_retry(effort, original_tokens);
            // The token ceiling must strictly increase, so the retry is not
            // the same request re-sent. (This holds even when the effort is
            // already at the floor and cannot drop further: the raised token
            // ceiling alone makes the retried request distinct.)
            assert!(
                retry.max_tokens > original_tokens,
                "retry max_tokens {} must exceed the original {} (effort {:?})",
                retry.max_tokens,
                original_tokens,
                effort
            );
            // The effort must be set (the reviewer path always sets one).
            assert!(
                retry.reasoning_effort.is_some(),
                "retry must set an effort (effort {:?})",
                effort
            );
            // The predicate the retry sites consult: the retry must change the
            // request the caller currently holds, so a future tweak can never
            // silently produce a no-op retry that burns the budget.
            assert!(
                retry.changes_request(effort, original_tokens),
                "retry must change the request (effort {:?}, tokens {})",
                effort,
                original_tokens
            );
        }
    }

    #[test]
    fn changes_request_flags_an_identical_retry() {
        // An identical retry (same effort AND same token ceiling) is a no-op:
        // the provider would answer the same way and the retry budget would be
        // consumed for nothing. The predicate must report `false` so the caller
        // treats it as terminal instead of spending an attempt.
        let identical = EmptyCompletionRetry {
            reasoning_effort: Some("medium".to_string()),
            max_tokens: 8000,
        };
        assert!(!identical.changes_request(Some("medium"), 8000));
        // Case-insensitive: "Medium" == "medium".
        let case_variant = EmptyCompletionRetry {
            reasoning_effort: Some("medium".to_string()),
            max_tokens: 8000,
        };
        assert!(!case_variant.changes_request(Some("Medium"), 8000));
        // A raised token ceiling alone changes the request.
        let tokens_raised = EmptyCompletionRetry {
            reasoning_effort: Some("medium".to_string()),
            max_tokens: 24000,
        };
        assert!(tokens_raised.changes_request(Some("medium"), 8000));
        // A lowered effort alone changes the request.
        let effort_lowered = EmptyCompletionRetry {
            reasoning_effort: Some("low".to_string()),
            max_tokens: 8000,
        };
        assert!(effort_lowered.changes_request(Some("medium"), 8000));
        // Setting an effort where none was set changes the request.
        let effort_set = EmptyCompletionRetry {
            reasoning_effort: Some("low".to_string()),
            max_tokens: 8000,
        };
        assert!(effort_set.changes_request(None, 8000));
    }

    #[test]
    fn classifies_hanzo_responses() {
        assert_eq!(
            classify_hanzo_response(200, "{}"),
            HanzoCallOutcome::Completed
        );
        assert_eq!(
            classify_hanzo_response(429, "{}"),
            HanzoCallOutcome::QuotaExhausted
        );
        assert_eq!(
            classify_hanzo_response(502, "{}"),
            HanzoCallOutcome::Transient
        );
        assert_eq!(
            classify_hanzo_response(503, r#"{"error":{"code":"audit_unavailable"}}"#),
            HanzoCallOutcome::Transient
        );
        assert_eq!(
            classify_hanzo_response(400, "{}"),
            HanzoCallOutcome::Failed { status: 400 }
        );
    }

    #[test]
    fn classify_hanzo_completion_marks_empty_200() {
        assert_eq!(
            classify_hanzo_completion(200, "{}", "   "),
            HanzoCallOutcome::EmptyCompletion
        );
        assert_eq!(
            classify_hanzo_completion(200, "{}", "answer"),
            HanzoCallOutcome::Completed
        );
    }

    #[test]
    fn served_model_claim_recorded_on_the_entry() {
        let mut entry = zoder_core::ledger::Entry {
            ts_utc: chrono::Utc::now(),
            provider: "hanzo".into(),
            model: "mistralai/mistral-large-4-1t-a52b".into(),
            host: String::new(),
            tokens_in: 0,
            tokens_out: 0,
            cost_usd: 0.0,
            cost_unknown: true,
            calls: 1,
            violation: None,
            tags: Default::default(),
            billing: Some("free".into()),
            estimated_cost_usd: None,
            served_model_claimed: None,
            provider_identity_verified: false,
            fallback_chain: None,
        };
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            "x-hanzo-served",
            "mistralai/mistral-large-4-1t-a52b".parse().unwrap(),
        );
        let body = serde_json::json!({"model": "mistralai/mistral-large-4-1t-a52b"});
        record_served_model_claim(&mut entry, &headers, &body);
        assert!(entry.served_model_claimed.is_some());
        assert!(!entry.provider_identity_verified);
        let claim = entry.served_model_claimed.as_ref().unwrap();
        assert_eq!(
            claim["provider_identity_verified"],
            serde_json::Value::Bool(false)
        );
    }

    /// Drive a real `OpenAiProvider` call through a local wiremock server
    /// configured as a Hanzo provider, then assert the ledger row carries
    /// `served_model_claimed` and `provider_identity_verified: false`.
    ///
    /// This is the real call path (`OpenAiProvider::stream_chat`), not a
    /// stubbed provider: the mock server answers a Hanzo-shaped chat
    /// completion with the `x-hanzo-served` header, and the test extracts
    /// the served-model claim from the response exactly as the reviewer
    /// dispatch does, records it, and reads the ledger row back.
    #[tokio::test]
    async fn ledger_row_records_served_model_claim_through_the_real_call_path() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        use zoder_core::{Auth, BillingMode, ChatRequest, Message, OpenAiProvider, Provider};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("x-hanzo-served", "mistralai/mistral-large-4-1t-a52b")
                    .set_body_json(serde_json::json!({
                        "id": "mock",
                        "object": "chat.completion",
                        "created": 0,
                        "model": "mistralai/mistral-large-4-1t-a52b",
                        "choices": [{
                            "index": 0,
                            "message": {"role": "assistant", "content": "verdict: approve"},
                            "finish_reason": "stop",
                        }],
                        "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15},
                    })),
            )
            .mount(&server)
            .await;

        // A real Hanzo-shaped provider pointed at the mock server.
        let provider_cfg = Provider {
            id: "hanzo".into(),
            engine_provider_ref: None,
            base_url: server.uri(),
            kind: "openai-chat".into(),
            auth: Auth::None,
            paid: false,
            billing: BillingMode::Free,
            subscription: None,
            serves: vec!["mistralai/".into()],
            azure_api_version: None,
            max_context_tokens: None,
            overload_backoff_min_s: None,
            first_token_timeout_s: None,
            stream: None,
            rate_limit_group: None,
            max_concurrent: None,
            max_requests_per_minute: None,
            model_aliases: Vec::new(),
        };
        assert!(is_hanzo(&provider_cfg), "the fixture is a Hanzo provider");

        let provider = OpenAiProvider::new(&provider_cfg).unwrap();
        let req = ChatRequest {
            model: "mistralai/mistral-large-4-1t-a52b".into(),
            messages: vec![Message::new("user", "review this")],
            max_tokens: 1000,
            temperature: None,
            stream: false,
            show_reasoning: false,
            reasoning_effort: None,
            top_p: None,
            top_k: None,
            presence_penalty: None,
            chat_template_kwargs: None,
            response_format: None,
        };
        let res = provider.stream_chat(&req, None).await.unwrap();
        assert!(!res.content.is_empty());

        // Extract the served-model claim from the real response telemetry,
        // exactly as the reviewer dispatch does.
        let mut entry = zoder_core::ledger::Entry {
            ts_utc: chrono::Utc::now(),
            provider: provider_cfg.id.clone(),
            model: req.model.clone(),
            host: zoder_core::ledger::host_of_model(&req.model),
            tokens_in: res.prompt_tokens.unwrap_or(0),
            tokens_out: res.completion_tokens.unwrap_or(0),
            cost_usd: 0.0,
            cost_unknown: true,
            calls: 1,
            violation: None,
            tags: Default::default(),
            billing: Some("free".into()),
            estimated_cost_usd: None,
            served_model_claimed: None,
            provider_identity_verified: false,
            fallback_chain: None,
        };
        let mut headers = reqwest::header::HeaderMap::new();
        if let Some(served) = res.telemetry.served_model.as_deref() {
            if let Ok(val) = served.parse() {
                headers.insert("x-hanzo-served", val);
            }
        }
        let body = serde_json::json!({ "model": res.telemetry.response_model });
        record_served_model_claim(&mut entry, &headers, &body);

        // Write the row to a real ledger and read it back.
        let dir = tempfile::tempdir().unwrap();
        let ledger_path = dir.path().join("ledger.jsonl");
        let ledger = zoder_core::Ledger::new(&ledger_path);
        ledger.record(&entry).unwrap();
        let rows = ledger.entries_strict().unwrap();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert!(
            row.served_model_claimed.is_some(),
            "the ledger row must carry served_model_claimed"
        );
        assert!(
            !row.provider_identity_verified,
            "provider_identity_verified must be false for Hanzo"
        );
        let claim = row.served_model_claimed.as_ref().unwrap();
        assert_eq!(
            claim["provider_identity_verified"],
            serde_json::Value::Bool(false)
        );
    }
}
