//! Maintainer acceptance tests for wiring `zoder_core::hanzo` into the call path.
//! Written before the implementation; not editable by the model that implements it.
use std::time::Duration;

use chrono::{Duration as ChronoDuration, Utc};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use zoder_core::hanzo::*;
use zoder_core::ledger::FinOpsTags;
use zoder_core::{Auth, BillingMode, ChatRequest, Message, OpenAiProvider, Provider};
use zoder_test_support::IsolatedHome;

fn cfg(id: &str, base_url: &str) -> Provider {
    Provider {
        id: id.into(),
        engine_provider_ref: None,
        base_url: base_url.to_string(),
        kind: "openai-chat".into(),
        auth: Auth::None,
        paid: false,
        billing: BillingMode::Free,
        subscription: None,
        serves: Vec::new(),
        azure_api_version: None,
        max_context_tokens: None,
        overload_backoff_min_s: None,
        first_token_timeout_s: None,
        stream: None,
        rate_limit_group: None,
        max_concurrent: None,
        max_requests_per_minute: None,
        model_aliases: Vec::new(),
    }
}

fn req() -> ChatRequest {
    ChatRequest {
        model: "enso-auto".into(),
        messages: vec![Message::new("user", "hi")],
        max_tokens: 16,
        temperature: Some(0.0),
        stream: true,
        show_reasoning: false,
        reasoning_effort: None,
        top_p: None,
        top_k: None,
        presence_penalty: None,
        chat_template_kwargs: None,
        response_format: None,
    }
}

const SSE_OK: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":1}}\n\ndata: [DONE]\n\n";

#[test]
fn hanzo_provider_detection_is_case_insensitive_on_id_or_url() {
    assert!(is_hanzo_provider("hanzo", "https://x.example/v1"));
    assert!(is_hanzo_provider("Hanzo-Free", "https://x.example/v1"));
    assert!(is_hanzo_provider("zen", "https://api.hanzo.ai/v1"));
    assert!(is_hanzo_provider("z", "https://API.HANZO.AI/v1"));
    assert!(!is_hanzo_provider("minimax", "https://api.minimax.io/v1"));
    assert!(!is_hanzo_provider("test", "http://127.0.0.1:1/v1"));
}

#[test]
fn observing_a_rate_limit_persists_an_exhausted_state() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("nested").join("hanzo-quota.json");
    let now = Utc::now();
    observe_rate_limit(&p, now).unwrap();
    let st = load_state(&p);
    assert!(st.is_exhausted_at(now + ChronoDuration::seconds(1)));
}

#[test]
fn only_an_exhausted_hanzo_provider_is_reported_exhausted() {
    let now = Utc::now();
    let mut spent = HanzoState::default();
    spent.record_rate_limit(now);
    let fresh = HanzoState::default();
    let hanzo = cfg("hanzo", "https://api.hanzo.ai/v1");
    let other = cfg("minimax", "https://api.minimax.io/v1");
    let later = now + ChronoDuration::seconds(5);
    assert!(provider_is_exhausted(&hanzo, &spent, later));
    assert!(!provider_is_exhausted(&hanzo, &fresh, later));
    assert!(!provider_is_exhausted(&other, &spent, later));
}

#[tokio::test]
async fn the_served_model_header_reaches_the_call_telemetry() {
    let _home = IsolatedHome::new();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-hanzo-served", "zen-coder")
                .set_body_string(SSE_OK),
        )
        .mount(&server)
        .await;
    let p = OpenAiProvider::new(&cfg("hanzo", &format!("{}/v1", server.uri()))).unwrap();
    let res = p.stream_chat(&req(), None).await.unwrap();
    assert_eq!(res.telemetry.served_model.as_deref(), Some("zen-coder"));
}

#[tokio::test]
async fn a_429_from_a_hanzo_provider_marks_the_allowance_exhausted() {
    let home = IsolatedHome::new();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(429).set_body_string("{\"error\":{\"message\":\"quota\"}}"),
        )
        .mount(&server)
        .await;
    let p = OpenAiProvider::new(&cfg("hanzo", &format!("{}/v1", server.uri()))).unwrap();
    let err = p.stream_chat(&req(), None).await.unwrap_err();
    assert_eq!(err.status, Some(429));
    let state_path = default_state_path().expect("home is set");
    assert!(
        state_path.starts_with(home.home()),
        "state must live in the isolated home"
    );
    assert!(
        load_state(&state_path).is_exhausted_at(Utc::now() + ChronoDuration::seconds(1)),
        "the 429 must be persisted so routing skips Hanzo"
    );
}

#[tokio::test]
async fn a_429_from_another_provider_leaves_hanzo_state_alone() {
    let _home = IsolatedHome::new();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(429).set_body_string("{}"))
        .mount(&server)
        .await;
    let p = OpenAiProvider::new(&cfg("test", &format!("{}/v1", server.uri()))).unwrap();
    let err = p.stream_chat(&req(), None).await.unwrap_err();
    assert_eq!(err.status, Some(429));
    let state_path = default_state_path().expect("home is set");
    assert!(
        !state_path.exists(),
        "a non-Hanzo 429 must not write Hanzo state"
    );
}

#[tokio::test]
async fn hanzo_calls_wait_for_the_single_call_slot_and_other_providers_do_not() {
    let _home = IsolatedHome::new();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_string(SSE_OK))
        .mount(&server)
        .await;
    let base = format!("{}/v1", server.uri());

    let permit = acquire_call_slot().await;
    // A non-Hanzo provider is not gated.
    let other = OpenAiProvider::new(&cfg("test", &base)).unwrap();
    tokio::time::timeout(Duration::from_secs(5), other.stream_chat(&req(), None))
        .await
        .expect("non-Hanzo call must not wait for the Hanzo slot")
        .unwrap();
    let before = server.received_requests().await.unwrap().len();

    // A Hanzo provider waits while the slot is held ...
    let hanzo = OpenAiProvider::new(&cfg("hanzo", &base)).unwrap();
    let blocked =
        tokio::time::timeout(Duration::from_millis(400), hanzo.stream_chat(&req(), None)).await;
    assert!(
        blocked.is_err(),
        "Hanzo call must wait while the slot is held"
    );
    assert_eq!(
        server.received_requests().await.unwrap().len(),
        before,
        "no request may reach the gateway while the slot is held"
    );

    // ... and goes through once it is released.
    drop(permit);
    tokio::time::timeout(Duration::from_secs(5), hanzo.stream_chat(&req(), None))
        .await
        .expect("Hanzo call proceeds once the slot is free")
        .unwrap();
}

#[test]
fn finops_tags_new_fields_are_invisible_when_unset_and_round_trip_when_set() {
    let none = serde_json::to_value(FinOpsTags::default()).unwrap();
    let text = none.to_string();
    assert!(!text.contains("served_model_claimed"), "{text}");
    assert!(!text.contains("provider_identity_verified"), "{text}");
    let legacy: FinOpsTags = serde_json::from_str(r#"{"caller":"zoder"}"#).unwrap();
    assert_eq!(legacy.caller.as_deref(), Some("zoder"));
    let set = FinOpsTags {
        served_model_claimed: Some("zen-coder".into()),
        provider_identity_verified: Some(false),
        ..Default::default()
    };
    let back: FinOpsTags = serde_json::from_str(&serde_json::to_string(&set).unwrap()).unwrap();
    assert_eq!(back.served_model_claimed.as_deref(), Some("zen-coder"));
    assert_eq!(back.provider_identity_verified, Some(false));
}

#[tokio::test]
async fn an_intermittent_401_from_hanzo_is_retryable_and_not_a_spent_allowance() {
    let home = IsolatedHome::new();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(401).set_body_string("{\"code\":\"unauthorized\"}"))
        .mount(&server)
        .await;
    let p = OpenAiProvider::new(&cfg("hanzo", &format!("{}/v1", server.uri()))).unwrap();
    let err = p.stream_chat(&req(), None).await.unwrap_err();
    assert_eq!(err.status, Some(401));
    assert!(
        err.retryable(),
        "Hanzo 401 is transient and must be retried"
    );
    let state_path = default_state_path().expect("home is set");
    assert!(state_path.starts_with(home.home()));
    assert!(
        !load_state(&state_path).is_exhausted_at(Utc::now() + ChronoDuration::seconds(1)),
        "a 401 must never be treated as a spent allowance"
    );
}

#[tokio::test]
async fn a_401_from_another_provider_stays_a_permanent_caller_error() {
    let _home = IsolatedHome::new();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(401).set_body_string("{}"))
        .mount(&server)
        .await;
    let p = OpenAiProvider::new(&cfg("plain", &format!("{}/v1", server.uri()))).unwrap();
    let err = p.stream_chat(&req(), None).await.unwrap_err();
    assert_eq!(err.status, Some(401));
    assert!(!err.retryable());
}

#[tokio::test]
async fn a_hanzo_400_stays_a_permanent_caller_error() {
    let _home = IsolatedHome::new();
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(400).set_body_string("{\"msg\":\"model not available\"}"),
        )
        .mount(&server)
        .await;
    let p = OpenAiProvider::new(&cfg("hanzo", &format!("{}/v1", server.uri()))).unwrap();
    let err = p.stream_chat(&req(), None).await.unwrap_err();
    assert_eq!(err.status, Some(400));
    assert!(!err.retryable());
}
