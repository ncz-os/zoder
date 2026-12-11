//! `zoder quota hanzo` command module: fetch, persist and render Hanzo quota.

use std::collections::BTreeMap;
use std::path::Path;
#[cfg(test)]
use std::time::{Duration, Instant};

use chrono::{DateTime, NaiveDate, Utc};
use zoder_core::hanzo::{
    acquire_call_slot, classify_http, daily_spend, load_state, parse_allowance,
    parse_balance_total_cents, parse_ledger, parse_tier, retry_delay_secs, save_state,
    should_retry, Allowance, CallClass, TierInfo, MAX_ATTEMPTS,
};

/// How long `fetch` will wait to acquire the process-wide Hanzo single-call
/// permit before returning a typed transient error. Production uses 60 s. It is
/// a parameter of [`fetch`] rather than a global so the bound test can use a
/// short value without changing the wait every other test (and the product)
/// sees.
const PERMIT_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Plain inputs for a Hanzo quota collection; never reads config or credentials.
pub struct Options<'a> {
    /// Provider base URL, either `https://host/v1` or `https://host`.
    pub base_url: &'a str,
    /// Bearer token (never printed or included in errors).
    pub token: &'a str,
    /// Whether `run` should print JSON instead of text.
    pub json: bool,
    /// Optional persisted-state path.
    pub state_path: Option<&'a Path>,
    /// Retry delay unit in milliseconds (production passes 1000).
    pub retry_unit_ms: u64,
}

/// Collected Hanzo quota report.
#[derive(Debug)]
pub struct Report {
    /// Plan name from the allowance.
    pub plan: String,
    /// Parsed allowance.
    pub allowance: Allowance,
    /// Whether the allowance is exhausted at collection time.
    pub exhausted: bool,
    /// Allowance reset when exhausted, else `None`.
    pub exhausted_until: Option<DateTime<Utc>>,
    /// Tier info, when fetched successfully.
    pub tier: Option<TierInfo>,
    /// Total balance in cents, when fetched successfully.
    pub balance_cents: Option<i64>,
    /// Daily spend in cents by UTC day, when fetched successfully.
    pub daily_spend_cents: Option<BTreeMap<NaiveDate, i64>>,
    /// Whether routing should skip this provider (persisted state verdict).
    pub routing_skip: bool,
    /// Non-fatal warnings for optional endpoints / state save.
    pub warnings: Vec<String>,
    /// Root base URL without trailing slash and without `/v1`.
    pub base_url: String,
}

/// Root URL: trim trailing slashes and a trailing `/v1`.
fn root_of(base_url: &str) -> String {
    let trimmed = base_url.trim_end_matches('/');
    trimmed.strip_suffix("/v1").unwrap_or(trimmed).to_string()
}

struct FetchError {
    class: CallClass,
    desc: String,
}

async fn fetch(
    client: &reqwest::Client,
    url: &str,
    token: &str,
    retry_unit_ms: u64,
) -> Result<String, FetchError> {
    fetch_with_permit_timeout(client, url, token, retry_unit_ms, PERMIT_WAIT_TIMEOUT).await
}

/// [`fetch`] with an explicit permit-wait bound. Production passes
/// [`PERMIT_WAIT_TIMEOUT`]; the bound test passes a short value so it can prove
/// the timeout without sleeping a real minute or changing what every other
/// caller waits.
async fn fetch_with_permit_timeout(
    client: &reqwest::Client,
    url: &str,
    token: &str,
    retry_unit_ms: u64,
    permit_wait: std::time::Duration,
) -> Result<String, FetchError> {
    let mut attempt = 1u32;
    loop {
        // The call slot is held for the request only: it is released when this
        // block ends, before any backoff sleep below.
        let permit = match tokio::time::timeout(permit_wait, acquire_call_slot()).await {
            Ok(permit) => permit,
            Err(_) => {
                // Return a typed transient failure so the existing quota
                // retry/classification path remains responsible for the final
                // report. This bounded acquisition prevents an unavailable
                // single-call permit from hanging the command indefinitely.
                return Err(FetchError {
                    class: CallClass::Transient,
                    desc: format!(
                        "timed out acquiring Hanzo single-call permit after {} seconds",
                        permit_wait.as_secs_f32()
                    ),
                });
            }
        };
        let result = {
            let _permit = permit;
            match client.get(url).bearer_auth(token).send().await {
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    match resp.text().await {
                        Ok(body) => {
                            let class = classify_http(status, &body);
                            if class == CallClass::Ok {
                                Ok(body)
                            } else {
                                Err(FetchError {
                                    class,
                                    desc: format!("HTTP {status}"),
                                })
                            }
                        }
                        Err(e) => Err(FetchError {
                            class: CallClass::Transient,
                            desc: format!("transport failure: {e}"),
                        }),
                    }
                }
                Err(e) => Err(FetchError {
                    class: CallClass::Transient,
                    desc: format!("transport failure: {e}"),
                }),
            }
        };
        match result {
            Ok(body) => return Ok(body),
            Err(err) => {
                if should_retry(attempt, err.class) && attempt < MAX_ATTEMPTS {
                    // retry_delay_secs is in seconds; retry_unit_ms is the number of
                    // milliseconds one such second lasts (1000 in production, 1 in tests).
                    let delay = retry_delay_secs(attempt) * retry_unit_ms;
                    if delay > 0 {
                        tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                    }
                    attempt += 1;
                    continue;
                }
                return Err(err);
            }
        }
    }
}

async fn fetch_optional<T, F>(
    client: &reqwest::Client,
    url: &str,
    token: &str,
    retry_unit_ms: u64,
    label: &str,
    parse: F,
    warnings: &mut Vec<String>,
) -> Option<T>
where
    F: FnOnce(&str) -> anyhow::Result<T>,
{
    match fetch(client, url, token, retry_unit_ms).await {
        Ok(body) => match parse(&body) {
            Ok(v) => Some(v),
            Err(e) => {
                warnings.push(format!("{label} unavailable: {e}"));
                None
            }
        },
        Err(e) => {
            warnings.push(format!("{label} unavailable: {}", e.desc));
            None
        }
    }
}

/// Collect a Hanzo quota report at `now`.
pub async fn collect(opts: &Options<'_>, now: DateTime<Utc>) -> anyhow::Result<Report> {
    let root = root_of(opts.base_url);
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()?;
    let allowance_url = format!("{root}/v1/allowance");
    let body = fetch(&client, &allowance_url, opts.token, opts.retry_unit_ms)
        .await
        .map_err(|e| {
            if e.class == CallClass::Transient {
                anyhow::anyhow!(
                    "allowance request failed: {} (transient gateway error; NOT treated as spent)",
                    e.desc
                )
            } else if e.class == CallClass::RateLimited {
                anyhow::anyhow!("allowance request failed: {} (rate limited)", e.desc)
            } else {
                anyhow::anyhow!("allowance request failed: {}", e.desc)
            }
        })?;
    let allowance =
        parse_allowance(&body).map_err(|e| anyhow::anyhow!("allowance request failed: {e}"))?;
    let exhausted = allowance.is_exhausted_at(now);
    let exhausted_until = if exhausted {
        allowance.resets_at()
    } else {
        None
    };
    let plan = allowance.plan.clone();
    let mut warnings = Vec::new();
    let tier = fetch_optional(
        &client,
        &format!("{root}/v1/billing/tier"),
        opts.token,
        opts.retry_unit_ms,
        "tier",
        parse_tier,
        &mut warnings,
    )
    .await;
    let balance_cents = fetch_optional(
        &client,
        &format!("{root}/v1/billing/credit-balance/breakdown"),
        opts.token,
        opts.retry_unit_ms,
        "balance breakdown",
        parse_balance_total_cents,
        &mut warnings,
    )
    .await;
    let daily_spend_cents = fetch_optional(
        &client,
        &format!("{root}/v1/billing/ledger"),
        opts.token,
        opts.retry_unit_ms,
        "ledger",
        parse_ledger,
        &mut warnings,
    )
    .await
    .map(|rows| daily_spend(&rows));
    let routing_skip = if let Some(path) = opts.state_path {
        let mut state = load_state(path);
        state.record_allowance(allowance.clone(), now);
        let skip = state.is_exhausted_at(now);
        if let Err(e) = save_state(path, &state) {
            warnings.push(format!("could not persist quota state: {e}"));
        }
        skip
    } else {
        exhausted
    };
    Ok(Report {
        plan,
        allowance,
        exhausted,
        exhausted_until,
        tier,
        balance_cents,
        daily_spend_cents,
        routing_skip,
        warnings,
        base_url: root,
    })
}

fn fmt_time(t: DateTime<Utc>) -> String {
    t.format("%Y-%m-%d %H:%M:%S UTC").to_string()
}

/// Render a report as human-readable text.
pub fn render_text(r: &Report) -> String {
    let mut lines = Vec::new();
    let limit = if r.allowance.limit == 0 {
        "unbounded".to_string()
    } else {
        r.allowance.limit.to_string()
    };
    let resets = r
        .allowance
        .resets_at()
        .map(fmt_time)
        .unwrap_or_else(|| "unknown".to_string());
    lines.push(format!(
        "hanzo  plan {}  (allowance {}, used {}, resets {})",
        r.plan, limit, r.allowance.used, resets
    ));
    let mut tier_parts: Vec<String> = Vec::new();
    if let Some(t) = &r.tier {
        tier_parts.push(format!("tier {} ({})", t.name, t.display_name));
    }
    if let Some(b) = r.balance_cents {
        tier_parts.push(format!("balance {b} cents"));
    }
    if let Some(t) = &r.tier {
        tier_parts.push(format!("prepaid {}", t.prepaid_available_cents));
        tier_parts.push(format!("daily remaining {}", t.daily_remaining_cents));
    }
    if !tier_parts.is_empty() {
        lines.push(format!("  {}", tier_parts.join("  ")));
    }
    if let Some(spend) = &r.daily_spend_cents {
        if !spend.is_empty() {
            let parts: Vec<String> = spend.iter().map(|(d, c)| format!("{d} {c}c")).collect();
            lines.push(format!("  spend by UTC day: {}", parts.join(", ")));
        }
    }
    if r.routing_skip {
        let until = r
            .exhausted_until
            .or_else(|| r.allowance.resets_at())
            .map(fmt_time)
            .unwrap_or_else(|| "the window resets".to_string());
        lines.push(format!(
            "  STATUS: EXHAUSTED, routing skips this provider until {until}"
        ));
    } else {
        lines.push("  STATUS: headroom remaining".to_string());
    }
    for w in &r.warnings {
        lines.push(format!("  warning: {w}"));
    }
    lines.join("\n")
}

/// Render a report as JSON.
pub fn render_json(r: &Report) -> serde_json::Value {
    let daily = r.daily_spend_cents.as_ref().map(|m| {
        let mut obj = serde_json::Map::new();
        for (d, c) in m {
            obj.insert(d.format("%Y-%m-%d").to_string(), serde_json::json!(c));
        }
        serde_json::Value::Object(obj)
    });
    serde_json::json!({
        "provider": "hanzo",
        "base_url": r.base_url,
        "plan": r.plan,
        "allowance": {
            "limit": r.allowance.limit,
            "used": r.allowance.used,
            "spent": r.allowance.spent,
            "resets_utc": r.allowance.resets_at().map(|t| t.to_rfc3339()),
            "pooled": r.allowance.pooled,
            "pool_standing": serde_json::to_value(r.allowance.pool_standing).unwrap_or(serde_json::Value::Null),
        },
        "exhausted": r.exhausted,
        "exhausted_until_utc": r.exhausted_until.map(|t| t.to_rfc3339()),
        "tier": r.tier.as_ref().map(|t| serde_json::to_value(t).unwrap_or(serde_json::Value::Null)),
        "balance_cents": r.balance_cents,
        "daily_spend_cents": daily,
        "routing_skip": r.routing_skip,
        "warnings": r.warnings,
    })
}

/// Collect with `Utc::now()` and print the rendered report to stdout.
pub async fn run(opts: Options<'_>) -> anyhow::Result<()> {
    let report = collect(&opts, Utc::now()).await?;
    if opts.json {
        println!("{}", serde_json::to_string_pretty(&render_json(&report))?);
    } else {
        println!("{}", render_text(&report));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const TOKEN: &str = "SECRET-TOKEN-xyz-12345";
    const ALLOWANCE: &str =
        r#"{"plan":"free","limit":0,"used":0,"spent":false,"resets":1796947200,"pooled":false}"#;
    const SPENT: &str =
        r#"{"plan":"free","limit":10,"used":10,"spent":true,"resets":1796947200,"pooled":false}"#;
    const TIER: &str = r#"{"tier":{"name":"free","displayName":"Free","allowedModels":["zen-coder"]},"balance":{"prepaidAvailable":6500,"dailyRemaining":0,"effectiveAvailable":6499}}"#;
    const BREAKDOWN: &str = r#"{"total":{"cents":6499}}"#;
    const LEDGER: &str =
        r#"[{"id":"a","date":"2026-12-09T01:00:00Z","description":"call","cents":-1}]"#;

    fn now() -> DateTime<Utc> {
        Utc.timestamp_opt(1796688000, 0).single().unwrap()
    }

    fn opts<'a>(base: &'a str) -> Options<'a> {
        Options {
            base_url: base,
            token: TOKEN,
            json: false,
            state_path: None,
            retry_unit_ms: 1,
        }
    }

    fn ok(body: &'static str) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_raw(body, "application/json")
    }

    async fn mount_standard(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/v1/allowance"))
            .respond_with(ok(ALLOWANCE))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/billing/tier"))
            .respond_with(ok(TIER))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/billing/credit-balance/breakdown"))
            .respond_with(ok(BREAKDOWN))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/billing/ledger"))
            .respond_with(ok(LEDGER))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn headroom_text_and_json() {
        let server = MockServer::start().await;
        mount_standard(&server).await;
        let uri = server.uri();
        let r = collect(&opts(&uri), now()).await.unwrap();
        assert_eq!(r.plan, "free");
        assert!(!r.exhausted);
        assert!(!r.routing_skip);
        assert_eq!(r.balance_cents, Some(6499));
        assert!(r.warnings.is_empty(), "{:?}", r.warnings);
        let text = render_text(&r);
        assert!(text.contains("hanzo  plan free"), "{text}");
        assert!(text.contains("unbounded"), "{text}");
        assert!(text.contains("used 0"), "{text}");
        assert!(text.contains("2026-12-11 00:00:00 UTC"), "{text}");
        assert!(text.contains("tier free (Free)"), "{text}");
        assert!(text.contains("balance 6499 cents"), "{text}");
        assert!(text.contains("prepaid 6500"), "{text}");
        assert!(text.contains("daily remaining 0"), "{text}");
        assert!(text.contains("spend by UTC day: 2026-12-09 1c"), "{text}");
        assert!(text.contains("STATUS: headroom remaining"), "{text}");
        let j = render_json(&r);
        assert_eq!(j["provider"], "hanzo");
        assert_eq!(j["plan"], "free");
        assert_eq!(j["allowance"]["limit"], 0);
        assert_eq!(j["allowance"]["used"], 0);
        assert_eq!(j["allowance"]["spent"], false);
        assert_eq!(j["allowance"]["pooled"], false);
        assert_eq!(j["allowance"]["pool_standing"], "available");
        assert_eq!(j["exhausted"], false);
        assert!(j["exhausted_until_utc"].is_null());
        assert_eq!(j["tier"]["name"], "free");
        assert_eq!(j["balance_cents"], 6499);
        assert_eq!(j["daily_spend_cents"]["2026-12-09"], 1);
        assert_eq!(j["routing_skip"], false);
        assert!(!text.contains(TOKEN));
        assert!(!j.to_string().contains(TOKEN));
    }

    #[tokio::test]
    async fn spent_allowance_persists_state_and_routing_skip() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/allowance"))
            .respond_with(ok(SPENT))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/billing/tier"))
            .respond_with(ok(TIER))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/billing/credit-balance/breakdown"))
            .respond_with(ok(BREAKDOWN))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/billing/ledger"))
            .respond_with(ok(LEDGER))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hanzo-quota.json");
        let uri = server.uri();
        let mut o = opts(&uri);
        o.state_path = Some(&path);
        let r = collect(&o, now()).await.unwrap();
        assert!(r.exhausted);
        assert!(r.routing_skip);
        assert_eq!(
            r.exhausted_until,
            Some(Utc.timestamp_opt(1796947200, 0).single().unwrap())
        );
        assert!(path.exists());
        let state = load_state(&path);
        assert!(state.is_exhausted_at(now()));
        let text = render_text(&r);
        assert!(text.contains("STATUS: EXHAUSTED"), "{text}");
        assert!(text.contains("routing skips this provider until"), "{text}");
        assert!(!text.contains(TOKEN));
    }

    #[tokio::test]
    async fn transient_503_twice_then_200_succeeds() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/allowance"))
            .respond_with(
                ResponseTemplate::new(503)
                    .set_body_raw(r#"{"error":"audit_unavailable"}"#, "application/json"),
            )
            .up_to_n_times(2)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/allowance"))
            .respond_with(ok(ALLOWANCE))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/billing/tier"))
            .respond_with(ok(TIER))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/billing/credit-balance/breakdown"))
            .respond_with(ok(BREAKDOWN))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/billing/ledger"))
            .respond_with(ok(LEDGER))
            .mount(&server)
            .await;
        let uri = server.uri();
        let r = collect(&opts(&uri), now()).await.unwrap();
        assert_eq!(r.plan, "free");
    }

    #[tokio::test]
    async fn persistent_401_is_transient_error_and_no_state() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/allowance"))
            .respond_with(
                ResponseTemplate::new(401)
                    .set_body_raw(r#"{"error":"unauthorized"}"#, "application/json"),
            )
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hanzo-quota.json");
        let uri = server.uri();
        let mut o = opts(&uri);
        o.state_path = Some(&path);
        let err = collect(&o, now()).await.unwrap_err().to_string();
        assert!(err.contains("401"), "{err}");
        assert!(err.contains("transient"), "{err}");
        assert!(err.contains("NOT treated as spent"), "{err}");
        assert!(!err.contains(TOKEN), "{err}");
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn allowance_429_is_not_transient() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/allowance"))
            .respond_with(ResponseTemplate::new(429))
            .mount(&server)
            .await;
        let uri = server.uri();
        let err = collect(&opts(&uri), now()).await.unwrap_err().to_string();
        assert!(err.contains("429"), "{err}");
        assert!(!err.contains("transient"), "{err}");
        assert!(!err.contains(TOKEN), "{err}");
    }

    #[tokio::test]
    async fn ledger_error_object_is_warning_not_zero() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/allowance"))
            .respond_with(ok(ALLOWANCE))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/billing/tier"))
            .respond_with(ok(TIER))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/billing/credit-balance/breakdown"))
            .respond_with(ok(BREAKDOWN))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/billing/ledger"))
            .respond_with(ok(r#"{"error":{"message":"unauthorized"}}"#))
            .mount(&server)
            .await;
        let uri = server.uri();
        let r = collect(&opts(&uri), now()).await.unwrap();
        assert!(r.daily_spend_cents.is_none());
        assert!(
            r.warnings.iter().any(|w| w.contains("ledger")),
            "{:?}",
            r.warnings
        );
        assert!(render_json(&r)["daily_spend_cents"].is_null());
        assert!(!render_text(&r).contains(TOKEN));
    }

    #[tokio::test]
    async fn tier_500_warns_and_rest_renders() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/allowance"))
            .respond_with(ok(ALLOWANCE))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/billing/tier"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/billing/credit-balance/breakdown"))
            .respond_with(ok(BREAKDOWN))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/billing/ledger"))
            .respond_with(ok(LEDGER))
            .mount(&server)
            .await;
        let uri = server.uri();
        let r = collect(&opts(&uri), now()).await.unwrap();
        assert!(r.tier.is_none());
        assert!(
            r.warnings.iter().any(|w| w.contains("tier")),
            "{:?}",
            r.warnings
        );
        let text = render_text(&r);
        assert!(text.contains("balance 6499 cents"), "{text}");
        assert!(text.contains("warning:"), "{text}");
        assert!(!text.contains(TOKEN));
    }

    #[tokio::test]
    async fn base_url_variants_hit_same_paths() {
        let server = MockServer::start().await;
        mount_standard(&server).await;
        for suffix in ["", "/", "/v1", "/v1/", "/v1//"] {
            let base = format!("{}{}", server.uri(), suffix);
            let r = collect(&opts(&base), now()).await.unwrap();
            assert_eq!(r.plan, "free", "base {base}");
            assert_eq!(r.base_url, server.uri(), "base {base}");
            assert_eq!(r.balance_cents, Some(6499));
        }
    }

    #[tokio::test]
    async fn failed_state_save_is_warning() {
        let server = MockServer::start().await;
        mount_standard(&server).await;
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, "x").unwrap();
        let path = blocker.join("hanzo-quota.json");
        let uri = server.uri();
        let mut o = opts(&uri);
        o.state_path = Some(&path);
        let r = collect(&o, now()).await.unwrap();
        assert!(
            r.warnings.iter().any(|w| w.contains("persist")),
            "{:?}",
            r.warnings
        );
        assert!(!render_text(&r).contains(TOKEN));
    }

    #[tokio::test]
    async fn single_call_permit_wait_is_bounded() {
        // Hold the process-wide Hanzo single-call permit, then verify that a
        // quota fetch returns the typed timeout instead of waiting forever.
        // The bound is passed in (a short value here) rather than read from a
        // global, so the proof does not sleep a real minute and every other
        // test keeps the production 60 s wait: the fetch must return AFTER the
        // permit timeout elapsed (it waited, it did not fail for another
        // reason) and well BEFORE the timeout plus slack (it did not wait for
        // the outer guard or forever).
        let permit_wait = Duration::from_millis(200);
        let _held = zoder_core::hanzo::acquire_call_slot().await;
        // The client timeout is far larger than the permit wait on purpose: the
        // permit timeout must be the limiting factor, so a slow request cannot
        // fail with a client timeout and mask the permit behaviour under test.
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();
        let started = Instant::now();
        let error = fetch_with_permit_timeout(
            &client,
            "http://127.0.0.1:1/v1/allowance",
            "test-token",
            1,
            permit_wait,
        )
        .await
        .expect_err("an unavailable permit must produce a typed error");
        let elapsed = started.elapsed();
        assert_eq!(error.class, CallClass::Transient);
        assert!(
            error.desc.contains("Hanzo single-call permit"),
            "{}",
            error.desc
        );
        assert!(
            elapsed >= permit_wait,
            "the fetch must actually wait the permit timeout, got {elapsed:?}"
        );
        assert!(
            elapsed < permit_wait + Duration::from_secs(2),
            "the fetch must return soon after the permit timeout, got {elapsed:?}"
        );
    }
}
