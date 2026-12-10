//! Integration tests for Hanzo AI quota awareness.
//!
//! All tests use a local wiremock server (no live Hanzo API calls).

use chrono::TimeZone;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use zoder_core::hanzo::{self, HanzoOutcome, ServedModelClaim, SpendReport};

/// Recorded /v1/allowance response (free tier, bounded).
const ALLOWANCE_BODY: &str = r#"{
  "plan": "free",
  "limit": 1000,
  "used": 450,
  "spent": false,
  "pooled": false,
  "pool": "available",
  "resets": 1792300000
}"#;

/// Recorded /v1/billing/tier response.
const BILLING_TIER_BODY: &str = r#"{
  "tier": {
    "name": "free",
    "displayName": "Free"
  }
}"#;

/// Recorded /v1/models response.
const MODELS_BODY: &str = r#"{
  "data": [
    {"id": "mistralai/mistral-large-4-1t-a52b", "free": true},
    {"id": "moonshotai/kimi-k3.1-pro", "free": true},
    {"id": "premium-model", "free": false}
  ]
}"#;

#[tokio::test]
async fn parses_the_allowance_from_a_mock_server() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/allowance"))
        .respond_with(ResponseTemplate::new(200).set_body_string(ALLOWANCE_BODY))
        .mount(&server)
        .await;

    let resp = reqwest::Client::new()
        .get(format!("{}/v1/allowance", server.uri()))
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    let body = resp.text().await.unwrap();
    let parsed = hanzo::parse_allowance(&body).unwrap();
    assert_eq!(parsed.plan, "free");
    assert_eq!(parsed.limit, 1000);
    assert_eq!(parsed.used, 450);
    assert_ne!(parsed.limit, 0, "a bounded plan is not unbounded");
}

#[tokio::test]
async fn parses_the_billing_tier_from_a_mock_server() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/billing/tier"))
        .respond_with(ResponseTemplate::new(200).set_body_string(BILLING_TIER_BODY))
        .mount(&server)
        .await;

    let resp = reqwest::Client::new()
        .get(format!("{}/v1/billing/tier", server.uri()))
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    let body = resp.text().await.unwrap();
    let parsed = hanzo::parse_tier(&body).unwrap();
    assert_eq!(parsed.name, "free");
    assert_eq!(parsed.display_name, "Free");
}

#[tokio::test]
async fn parses_the_model_catalog_from_a_mock_server() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_string(MODELS_BODY))
        .mount(&server)
        .await;

    let resp = reqwest::Client::new()
        .get(format!("{}/v1/models", server.uri()))
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    let body = resp.text().await.unwrap();
    let parsed = hanzo::parse_models(&body).unwrap();
    let free: Vec<_> = parsed.iter().filter(|m| m.free).collect();
    assert_eq!(free.len(), 2);
    assert!(
        free.iter()
            .any(|m| m.id == "mistralai/mistral-large-4-1t-a52b")
    );
    assert!(free.iter().any(|m| m.id == "moonshotai/kimi-k3.1-pro"));
    assert!(!free.iter().any(|m| m.id == "premium-model"));
}

#[tokio::test]
async fn transient_error_is_retried_through_the_call_path() {
    let server = MockServer::start().await;
    // First two calls return 503 audit_unavailable, third succeeds.
    Mock::given(method("GET"))
        .and(path("/v1/allowance"))
        .respond_with(
            ResponseTemplate::new(503).set_body_string(r#"{"error":{"code":"audit_unavailable"}}"#),
        )
        .up_to_n_times(2)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/allowance"))
        .respond_with(ResponseTemplate::new(200).set_body_string(ALLOWANCE_BODY))
        .mount(&server)
        .await;

    let client = reqwest::Client::new();
    let mut attempts = 0;
    loop {
        attempts += 1;
        let resp = client
            .get(format!("{}/v1/allowance", server.uri()))
            .send()
            .await
            .unwrap();
        let status = resp.status().as_u16();
        let body = resp.text().await.unwrap();
        match hanzo::classify_response(status, &body) {
            HanzoOutcome::Success => {
                let parsed = hanzo::parse_allowance(&body).unwrap();
                assert_eq!(parsed.plan, "free");
                assert_eq!(attempts, 3); // 2 transient failures + 1 success
                break;
            }
            HanzoOutcome::Transient => {
                assert!(attempts < 4, "must not retry forever");
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
    }
}

#[tokio::test]
async fn served_model_claim_is_extracted_from_headers_and_body() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-hanzo-served", "mistralai/mistral-large-4-1t-a52b")
                .set_body_string(MODELS_BODY),
        )
        .mount(&server)
        .await;

    let resp = reqwest::Client::new()
        .get(format!("{}/v1/models", server.uri()))
        .send()
        .await
        .unwrap();
    let headers = resp.headers().clone();
    let body = resp.text().await.unwrap();
    let body_json: serde_json::Value = serde_json::from_str(&body).unwrap();

    let claim = ServedModelClaim::from_response(&headers, &body_json);
    // Hanzo echoes the requested id, so provider_identity_verified is always false.
    assert!(!claim.provider_identity_verified);
    assert_eq!(
        claim.header_served,
        Some("mistralai/mistral-large-4-1t-a52b".to_string())
    );
    // The models response has no top-level `model` field, so it is "unknown".
    assert_eq!(claim.body_model, "unknown");
}

#[test]
fn empty_completion_detection() {
    assert!(hanzo::is_empty_completion(
        200,
        r#"{"choices":[{"message":{"content":""}}]}"#
    ));
    assert!(hanzo::is_empty_completion(
        200,
        r#"{"choices":[{"message":{"content":"   "}}]}"#
    ));
    assert!(hanzo::is_empty_completion(
        200,
        r#"{"choices":[{"message":{"content":"\n\t"}}]}"#
    ));
    assert!(!hanzo::is_empty_completion(
        200,
        r#"{"choices":[{"message":{"content":"Some content"}}]}"#
    ));
    assert!(!hanzo::is_empty_completion(
        200,
        r#"{"choices":[{"message":{"content":"Hello world"}}]}"#
    ));
}

#[test]
fn spent_allowance_detection() {
    let body = r#"{"plan":"free","limit":100,"used":100,"spent":false,"pooled":false,"pool":"available","resets":1792300000}"#;
    let parsed = hanzo::parse_allowance(body).unwrap();
    assert!(parsed.is_exhausted_at(chrono::Utc.timestamp_opt(1792200000, 0).single().unwrap()));

    let body2 = r#"{"plan":"free","limit":1000,"used":500,"spent":false,"pooled":true,"pool":"exhausted","resets":1792300000}"#;
    let parsed2 = hanzo::parse_allowance(body2).unwrap();
    assert!(parsed2.is_exhausted_at(chrono::Utc.timestamp_opt(1792200000, 0).single().unwrap()));

    let body3 = r#"{"plan":"free","limit":1000,"used":450,"spent":false,"pooled":false,"pool":"available","resets":1792300000}"#;
    let parsed3 = hanzo::parse_allowance(body3).unwrap();
    assert!(!parsed3.is_exhausted_at(chrono::Utc.timestamp_opt(1792200000, 0).single().unwrap()));
}

#[test]
fn spend_report_treats_a_failed_balance_read_as_unknown() {
    // A 503 balance read is unknown, never zero.
    let report = hanzo::spend_from_reads(Some(503), None, false, None);
    assert!(!report.known);
    assert!(report.total.is_none());
    assert!(report.spend_unknown.is_some());
    // A 401 is unknown too.
    let report = hanzo::spend_from_reads(Some(401), None, false, None);
    assert!(!report.known);
    // A transport/timeout failure is unknown.
    let report = hanzo::spend_from_reads(None, None, true, None);
    assert!(!report.known);
    // A good ledger read is known.
    let body = r#"[{"id":"a","date":"2026-01-02T03:04:05Z","description":"call","cents":-150}]"#;
    let report = hanzo::spend_from_reads(Some(200), Some(body), false, None);
    assert!(report.known);
    assert_eq!(report.total, Some(1.5));
    // The report is a known struct.
    let _: &SpendReport = &report;
}
