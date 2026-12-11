//! Maintainer acceptance tests for `zoder_core::hanzo`, written after reading the first iteration.
//! Not editable by the model that wrote the module.
use chrono::{DateTime, TimeZone, Utc};
use zoder_core::hanzo::*;

fn at(secs: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(secs, 0).single().unwrap()
}

#[test]
fn fresh_429_after_a_past_reset_is_exhausted() {
    // A reset time that has already passed must not mask a new 429.
    let mut s = HanzoState::default();
    let spent = parse_allowance(
        r#"{"plan":"free","limit":10,"used":10,"spent":true,"resets":1000,"pooled":false}"#,
    )
    .unwrap();
    s.record_allowance(spent, at(500));
    assert!(s.is_exhausted_at(at(900)));
    assert!(!s.is_exhausted_at(at(1100)));
    s.record_rate_limit(at(2000));
    assert!(
        s.is_exhausted_at(at(2001)),
        "new 429 must count even though the old reset is in the past"
    );
    assert!(!s.is_exhausted_at(at(2000 + DEFAULT_EXHAUSTED_GRACE_SECS as i64 + 1)));
}

#[test]
fn rate_limit_keeps_a_future_reset() {
    let mut s = HanzoState::default();
    let spent = parse_allowance(
        r#"{"plan":"free","limit":0,"used":0,"spent":true,"resets":5000,"pooled":false}"#,
    )
    .unwrap();
    s.record_allowance(spent, at(100));
    s.record_rate_limit(at(200));
    assert!(s.is_exhausted_at(at(4999)));
    assert!(!s.is_exhausted_at(at(5001)));
}

#[test]
fn exhausted_allowance_without_reset_drops_a_stale_reset() {
    let mut s = HanzoState::default();
    let first = parse_allowance(r#"{"spent":true,"resets":1000}"#).unwrap();
    s.record_allowance(first, at(10));
    let again = parse_allowance(r#"{"spent":true,"resets":0}"#).unwrap();
    s.record_allowance(again, at(3000));
    assert!(
        s.is_exhausted_at(at(3001)),
        "stale past reset must not hide a fresh exhausted observation"
    );
}

#[test]
fn ledger_error_body_is_an_error_not_zero_spend() {
    assert!(parse_ledger(r#"{"error":{"message":"unauthorized"}}"#).is_err());
    assert!(parse_ledger("null").is_err());
    assert!(parse_ledger("not json").is_err());
    assert_eq!(parse_ledger("[]").unwrap().len(), 0);
}

#[test]
fn null_or_odd_pool_values_do_not_break_the_allowance() {
    let a = parse_allowance(
        r#"{"plan":"free","limit":0,"used":0,"spent":false,"resets":0,"pooled":true,"pool":null}"#,
    )
    .unwrap();
    assert_eq!(a.pool_standing, PoolStanding::Available);
    let b = parse_allowance(r#"{"spent":false,"poolStanding":"Exhausted","resets":0}"#).unwrap();
    assert_eq!(b.pool_standing, PoolStanding::Exhausted);
    assert!(b.is_exhausted_at(at(1)));
    let c = parse_allowance(r#"{"spent":false,"pool":"busy"}"#).unwrap();
    assert!(!c.is_exhausted_at(at(1)));
}

#[test]
fn state_file_round_trip_keeps_pool_standing() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("sub").join("hanzo-quota.json");
    let mut s = HanzoState::default();
    s.record_allowance(
        parse_allowance(r#"{"spent":false,"pool":"busy","limit":5,"used":1,"resets":9999999999}"#)
            .unwrap(),
        at(5),
    );
    save_state(&p, &s).unwrap();
    assert_eq!(load_state(&p), s);
    std::fs::write(&p, "{broken").unwrap();
    assert_eq!(load_state(&p), HanzoState::default());
    assert!(dir
        .path()
        .join("sub")
        .join("hanzo-quota.json.corrupt")
        .exists());
}

#[test]
fn empty_completion_edge_cases() {
    assert!(is_empty_completion(
        200,
        r#"{"choices":[{"message":{"content":"  \n"}}]}"#
    ));
    assert!(is_empty_completion(
        200,
        r#"{"choices":[{"message":{"content":null}}]}"#
    ));
    assert!(is_empty_completion(
        200,
        r#"{"choices":[{"message":{"role":"assistant"}}]}"#
    ));
    assert!(!is_empty_completion(
        200,
        r#"{"choices":[{"message":{"content":"ok"}}]}"#
    ));
    assert!(!is_empty_completion(
        200,
        r#"{"choices":[{"message":{"content":"","tool_calls":[{"id":"1"}]}}]}"#
    ));
    assert!(is_empty_completion(
        200,
        r#"{"choices":[{"message":{"content":"","tool_calls":[]}}]}"#
    ));
    assert!(!is_empty_completion(
        500,
        r#"{"choices":[{"message":{"content":""}}]}"#
    ));
    assert!(!is_empty_completion(200, "not json"));
}

#[test]
fn free_only_never_returns_a_paid_or_unknown_id() {
    let cat = parse_models(r#"{"data":[{"id":"zen-coder","free":true},{"id":"big-paid"},{"id":"also-paid","free":false}]}"#).unwrap();
    assert_eq!(choose_model("zen-coder", &cat, true).unwrap(), "zen-coder");
    assert_eq!(
        choose_model("big-paid", &cat, true),
        Err(ModelRefusal::NotFree("big-paid".into()))
    );
    assert_eq!(
        choose_model("also-paid", &cat, true),
        Err(ModelRefusal::NotFree("also-paid".into()))
    );
    assert_eq!(
        choose_model("nope", &cat, true),
        Err(ModelRefusal::NotInCatalog("nope".into()))
    );
    assert!(choose_model("zen-coder", &[], true).is_err());
    assert_eq!(choose_model("big-paid", &cat, false).unwrap(), "big-paid");
}

#[test]
fn served_model_never_claims_verified_identity() {
    let s = served_model(
        "zen-coder",
        Some("zen-coder"),
        r#"{"model":"zen-coder","choices":[]}"#,
    );
    assert!(!s.provider_identity_verified);
    assert_eq!(s.claimed, "zen-coder");
    let t = served_model("zen-coder", None, "garbage");
    assert_eq!(t.claimed, "zen-coder");
    assert!(!t.provider_identity_verified);
}
