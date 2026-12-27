//! Hanzo provider support (pure logic, no network).
//!
//! Supports the OpenAI-compatible provider `hanzo` at
//! `https://api.hanzo.ai/v1`: allowance / tier / balance parsing, HTTP
//! classification and retry policy, persisted quota state, model catalog
//! handling, served-model reporting, ledger spend aggregation, and
//! empty-completion handling.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use serde::{Deserialize, Serialize};

/// Grace period (seconds) after an exhaustion observation with no known
/// reset time during which the provider is still treated as exhausted.
pub const DEFAULT_EXHAUSTED_GRACE_SECS: u64 = 3600;

/// Maximum number of attempts for a transiently failing call.
pub const MAX_ATTEMPTS: u32 = 3;

// ---------------------------------------------------------------------------
// Allowance
// ---------------------------------------------------------------------------

/// Standing of the shared pool, when the allowance reports one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PoolStanding {
    /// Pool capacity is available (also the fallback for unknown values).
    #[default]
    Available,
    /// Pool is busy but not exhausted.
    Busy,
    /// Pool is exhausted.
    Exhausted,
}

impl<'de> Deserialize<'de> for PoolStanding {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Ok(match s.to_ascii_lowercase().as_str() {
            "busy" => PoolStanding::Busy,
            "exhausted" => PoolStanding::Exhausted,
            _ => PoolStanding::Available,
        })
    }
}

/// Parsed `GET /v1/allowance` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Allowance {
    /// Plan name (e.g. `"free"`).
    #[serde(default)]
    pub plan: String,
    /// Usage limit; `0` means unbounded.
    #[serde(default)]
    pub limit: i64,
    /// Usage consumed in the current window.
    #[serde(default)]
    pub used: i64,
    /// Whether the allowance is spent.
    #[serde(default)]
    pub spent: bool,
    /// Reset time as epoch seconds; `<= 0` means unknown.
    #[serde(default)]
    pub resets: i64,
    /// Whether usage is pooled.
    #[serde(default)]
    pub pooled: bool,
    /// Pool standing, from `pool` / `poolStanding` / `pool_standing`.
    #[serde(default)]
    pub pool_standing: PoolStanding,
}

impl<'de> Deserialize<'de> for Allowance {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Raw {
            #[serde(default)]
            plan: String,
            #[serde(default)]
            limit: i64,
            #[serde(default)]
            used: i64,
            #[serde(default)]
            spent: bool,
            #[serde(default)]
            resets: i64,
            #[serde(default)]
            pooled: bool,
            #[serde(default)]
            pool: Option<String>,
            #[serde(default, rename = "poolStanding")]
            pool_standing_camel: Option<String>,
            #[serde(default, rename = "pool_standing")]
            pool_standing_snake: Option<String>,
        }
        let raw = Raw::deserialize(deserializer)?;
        let standing = raw
            .pool
            .as_deref()
            .or(raw.pool_standing_camel.as_deref())
            .or(raw.pool_standing_snake.as_deref())
            .map(|s| match s.to_ascii_lowercase().as_str() {
                "busy" => PoolStanding::Busy,
                "exhausted" => PoolStanding::Exhausted,
                _ => PoolStanding::Available,
            })
            .unwrap_or_default();
        Ok(Allowance {
            plan: raw.plan,
            limit: raw.limit,
            used: raw.used,
            spent: raw.spent,
            resets: raw.resets,
            pooled: raw.pooled,
            pool_standing: standing,
        })
    }
}

/// Parse a recorded `GET /v1/allowance` body.
pub fn parse_allowance(body: &str) -> anyhow::Result<Allowance> {
    serde_json::from_str(body).map_err(|e| anyhow::anyhow!("malformed allowance body: {e}"))
}

impl Allowance {
    /// Reset instant, or `None` when `resets` is not positive.
    pub fn resets_at(&self) -> Option<DateTime<Utc>> {
        if self.resets <= 0 {
            return None;
        }
        Utc.timestamp_opt(self.resets, 0).single()
    }

    /// Whether the allowance is exhausted at `now`: spent, pool exhausted,
    /// or count at/over a positive limit, while the reset is unknown or
    /// still in the future. `Busy` is not exhausted; limit `0` never
    /// exhausts by count.
    pub fn is_exhausted_at(&self, now: DateTime<Utc>) -> bool {
        let exhausted = self.spent
            || self.pool_standing == PoolStanding::Exhausted
            || (self.limit > 0 && self.used >= self.limit);
        if !exhausted {
            return false;
        }
        match self.resets_at() {
            Some(reset) => now < reset,
            None => true,
        }
    }
}

// ---------------------------------------------------------------------------
// Tier / balance
// ---------------------------------------------------------------------------

/// Parsed `GET /v1/billing/tier` response (amounts in cents).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TierInfo {
    /// Tier name.
    #[serde(default)]
    pub name: String,
    /// Human-readable tier name.
    #[serde(default, rename = "displayName")]
    pub display_name: String,
    /// Models allowed on this tier.
    #[serde(default, rename = "allowedModels")]
    pub allowed_models: Vec<String>,
    /// Prepaid balance available, in cents.
    #[serde(default, rename = "prepaidAvailable")]
    pub prepaid_available_cents: i64,
    /// Daily remaining balance, in cents.
    #[serde(default, rename = "dailyRemaining")]
    pub daily_remaining_cents: i64,
    /// Effective available balance, in cents.
    #[serde(default, rename = "effectiveAvailable")]
    pub effective_available_cents: i64,
}

/// Parse a `GET /v1/billing/tier` body; unknown fields are ignored and
/// missing numeric fields default to `0`.
pub fn parse_tier(body: &str) -> anyhow::Result<TierInfo> {
    #[derive(Deserialize, Default)]
    #[serde(default)]
    struct Tier {
        name: String,
        #[serde(rename = "displayName")]
        display_name: String,
        #[serde(rename = "allowedModels")]
        allowed_models: Vec<String>,
    }
    #[derive(Deserialize, Default)]
    #[serde(default)]
    struct Balance {
        #[serde(rename = "prepaidAvailable")]
        prepaid_available: i64,
        #[serde(rename = "dailyRemaining")]
        daily_remaining: i64,
        #[serde(rename = "effectiveAvailable")]
        effective_available: i64,
    }
    #[derive(Deserialize, Default)]
    #[serde(default)]
    struct Raw {
        tier: Tier,
        balance: Balance,
    }
    let raw: Raw =
        serde_json::from_str(body).map_err(|e| anyhow::anyhow!("malformed tier body: {e}"))?;
    Ok(TierInfo {
        name: raw.tier.name,
        display_name: raw.tier.display_name,
        allowed_models: raw.tier.allowed_models,
        prepaid_available_cents: raw.balance.prepaid_available,
        daily_remaining_cents: raw.balance.daily_remaining,
        effective_available_cents: raw.balance.effective_available,
    })
}

/// Total cents from a `GET /v1/billing/credit-balance/breakdown` body.
pub fn parse_balance_total_cents(body: &str) -> anyhow::Result<i64> {
    #[derive(Deserialize)]
    struct Raw {
        total: Cents,
    }
    #[derive(Deserialize)]
    struct Cents {
        cents: i64,
    }
    let raw: Raw = serde_json::from_str(body)
        .map_err(|e| anyhow::anyhow!("malformed balance breakdown body: {e}"))?;
    Ok(raw.total.cents)
}

// ---------------------------------------------------------------------------
// HTTP classification / retry
// ---------------------------------------------------------------------------

/// Classification of a provider HTTP response for retry decisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallClass {
    /// Success (2xx).
    Ok,
    /// Transient failure; retrying may succeed.
    Transient,
    /// Rate limited (429).
    RateLimited,
    /// Permanent failure; do not retry.
    Permanent,
}

/// Classify an HTTP status (body is accepted for context; classification is
/// by status). 401 is transient: the gateway returns intermittent 401s even
/// with a valid key, and it must never be treated as spent.
pub fn classify_http(status: u16, _body: &str) -> CallClass {
    match status {
        200..=299 => CallClass::Ok,
        429 => CallClass::RateLimited,
        401 | 408 | 500 | 502 | 503 | 504 | 524 => CallClass::Transient,
        _ => CallClass::Permanent,
    }
}

/// Bounded exponential backoff in seconds: attempt 0 -> 0, 1 -> 2, 2 -> 4,
/// 3 -> 8, capped at 30.
pub fn retry_delay_secs(attempt: u32) -> u64 {
    if attempt == 0 {
        return 0;
    }
    let shift = attempt.min(31);
    (1u64 << shift).min(30)
}

/// Whether another attempt should be made: only for transient failures
/// while `attempt < MAX_ATTEMPTS`.
pub fn should_retry(attempt: u32, class: CallClass) -> bool {
    class == CallClass::Transient && attempt < MAX_ATTEMPTS
}

/// Outcome of classifying one Hanzo HTTP response, for the call path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HanzoOutcome {
    /// HTTP 2xx: the call succeeded (the body may still be an empty
    /// completion, which [`is_empty_completion`] classifies separately).
    Success,
    /// HTTP 429: the plan window or the concurrency limit refused the call.
    /// The provider is unavailable until the allowance resets.
    RateLimited,
    /// A transient gateway error ([`CallClass::Transient`]): retry once
    /// after a backoff.
    Transient,
    /// Any other non-2xx: a real failure, not retried.
    Failed,
}

/// Classify a Hanzo HTTP status + body into a [`HanzoOutcome`], built on
/// [`classify_http`]: a transient 5xx/401 stays transient, 429 is the quota
/// wall, and everything else is a real failure.
pub fn classify_response(status: u16, body: &str) -> HanzoOutcome {
    match classify_http(status, body) {
        CallClass::Ok => HanzoOutcome::Success,
        CallClass::RateLimited => HanzoOutcome::RateLimited,
        CallClass::Transient => HanzoOutcome::Transient,
        CallClass::Permanent => HanzoOutcome::Failed,
    }
}

// ---------------------------------------------------------------------------
// Persisted state
// ---------------------------------------------------------------------------

/// Persisted Hanzo quota state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct HanzoState {
    /// When a limit (429 or exhausted allowance) was last observed.
    #[serde(default)]
    pub limit_observed_at: Option<DateTime<Utc>>,
    /// Known reset time for the current limit, if any.
    #[serde(default)]
    pub resets_at: Option<DateTime<Utc>>,
    /// Last allowance seen.
    #[serde(default)]
    pub last_allowance: Option<Allowance>,
    /// When the allowance was last refreshed.
    #[serde(default)]
    pub refreshed_at: Option<DateTime<Utc>>,
    /// When a rate-limit response (429) was last recorded. Kept in state
    /// alongside the limit observation so callers can distinguish a 429
    /// from an exhausted allowance.
    #[serde(default)]
    pub last_rate_limit_at: Option<DateTime<Utc>>,
}

impl HanzoState {
    /// Record a 429 at `now`, keeping any known future reset. A reset that
    /// is already in the past at `now` is stale and must not mask this
    /// fresh observation, so it is dropped.
    pub fn record_rate_limit(&mut self, now: DateTime<Utc>) {
        self.limit_observed_at = Some(now);
        self.last_rate_limit_at = Some(now);
        if let Some(reset) = self.resets_at {
            if reset <= now {
                self.resets_at = None;
            }
        }
    }

    /// Record a fresh allowance at `now`. An exhausted allowance sets the
    /// reset time when it has one; an exhausted allowance without a reset
    /// drops any stale reset; a non-exhausted allowance clears any
    /// recorded limit.
    pub fn record_allowance(&mut self, a: Allowance, now: DateTime<Utc>) {
        let exhausted = a.is_exhausted_at(now);
        let reset = a.resets_at();
        self.last_allowance = Some(a);
        self.refreshed_at = Some(now);
        if exhausted {
            self.limit_observed_at = Some(now);
            self.resets_at = reset;
        } else {
            self.limit_observed_at = None;
            self.resets_at = None;
        }
    }

    /// Whether the last recorded rate-limit response (429) is no older
    /// than `window`. The persisted state distinguishes a 429 from an
    /// exhausted allowance.
    pub fn rate_limited_at(&self, now: DateTime<Utc>, window: std::time::Duration) -> bool {
        match self.last_rate_limit_at {
            Some(ts) => {
                let elapsed = now.signed_duration_since(ts).to_std().unwrap_or_default();
                elapsed <= window
            }
            None => false,
        }
    }

    /// Whether the provider is exhausted at `now`: until a known reset
    /// that postdates the observation, or within the grace period after
    /// an observation whose reset is unknown or already past. A stale
    /// reset at or before the observation never masks a fresh 429 or
    /// exhausted allowance.
    pub fn is_exhausted_at(&self, now: DateTime<Utc>) -> bool {
        let grace_end = |observed: DateTime<Utc>| {
            observed + chrono::TimeDelta::seconds(DEFAULT_EXHAUSTED_GRACE_SECS as i64)
        };
        match (self.resets_at, self.limit_observed_at) {
            (Some(reset), Some(observed)) if reset > observed => now < reset,
            (_, Some(observed)) => now < grace_end(observed),
            (Some(reset), None) => now < reset,
            (None, None) => false,
        }
    }
}

/// Default state path: `<home>/.zoder/hanzo-quota.json`.
pub fn default_state_path() -> Option<PathBuf> {
    let home = dirs::home_dir()?;
    Some(home.join(".zoder").join("hanzo-quota.json"))
}

/// Load persisted state; a missing file yields the default, and a corrupt
/// file is renamed to `<name>.corrupt` (with a warning on stderr) and the
/// default is returned.
pub fn load_state(path: &Path) -> HanzoState {
    match std::fs::read_to_string(path) {
        Ok(s) => match serde_json::from_str(&s) {
            Ok(st) => st,
            Err(e) => {
                eprintln!(
                    "zoder: warning: hanzo quota state {} is corrupt ({e}); ignoring",
                    path.display()
                );
                let mut backup = path.as_os_str().to_owned();
                backup.push(".corrupt");
                let _ = std::fs::rename(path, PathBuf::from(backup));
                HanzoState::default()
            }
        },
        Err(_) => HanzoState::default(),
    }
}

/// Atomically persist state via a temp file in the same directory.
pub fn save_state(path: &Path, state: &HanzoState) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let data = serde_json::to_string_pretty(state)?;
    let tmp = path.with_extension(format!(
        "json.tmp.{}.{}",
        std::process::id(),
        Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    std::fs::write(&tmp, data).and_then(|_| std::fs::rename(&tmp, path))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Catalog
// ---------------------------------------------------------------------------

/// One entry of the `GET /v1/models` catalog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelEntry {
    /// Model id.
    pub id: String,
    /// Whether the model is free; a missing flag means not free.
    #[serde(default)]
    pub free: bool,
}

/// Parse a `GET /v1/models` body.
pub fn parse_models(body: &str) -> anyhow::Result<Vec<ModelEntry>> {
    #[derive(Deserialize)]
    struct Raw {
        data: Vec<ModelEntry>,
    }
    let raw: Raw =
        serde_json::from_str(body).map_err(|e| anyhow::anyhow!("malformed models body: {e}"))?;
    Ok(raw.data)
}

/// A fetched model catalog with its fetch time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogCache {
    /// When the catalog was fetched.
    pub fetched_at: DateTime<Utc>,
    /// Catalog entries.
    pub models: Vec<ModelEntry>,
}

impl CatalogCache {
    /// Whether the catalog is still fresh at `now` under `ttl_secs`.
    pub fn is_fresh_at(&self, now: DateTime<Utc>, ttl_secs: i64) -> bool {
        let age = (now - self.fetched_at).num_seconds();
        age >= 0 && age < ttl_secs
    }
}

/// Why a requested model was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelRefusal {
    /// The model exists in the catalog but is not free.
    NotFree(String),
    /// The model is not in the catalog.
    NotInCatalog(String),
}

impl std::fmt::Display for ModelRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ModelRefusal::NotFree(id) => write!(f, "model {id} is not free"),
            ModelRefusal::NotInCatalog(id) => write!(f, "model {id} is not in the catalog"),
        }
    }
}

impl std::error::Error for ModelRefusal {}

/// Choose a model. With `require_free`, only a free catalog entry is
/// allowed (paid or unknown ids are refused, never substituted); without
/// it, the requested id is returned as-is.
pub fn choose_model(
    requested: &str,
    catalog: &[ModelEntry],
    require_free: bool,
) -> Result<String, ModelRefusal> {
    if !require_free {
        return Ok(requested.to_string());
    }
    match catalog.iter().find(|m| m.id == requested) {
        Some(entry) if entry.free => Ok(requested.to_string()),
        Some(_) => Err(ModelRefusal::NotFree(requested.to_string())),
        None => Err(ModelRefusal::NotInCatalog(requested.to_string())),
    }
}

// ---------------------------------------------------------------------------
// Served model
// ---------------------------------------------------------------------------

/// The model a completion claims to have been served by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServedModel {
    /// Claimed model id: body `model`, else header, else requested.
    pub claimed: String,
    /// Value of the model header, if any.
    pub header: Option<String>,
    /// Whether provider identity was verified; always `false` for Hanzo
    /// because the gateway echoes the requested id.
    pub provider_identity_verified: bool,
}

/// Resolve the served model from the response body and header.
pub fn served_model(requested: &str, header_value: Option<&str>, body: &str) -> ServedModel {
    let body_model = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| {
            v.get("model")
                .and_then(|m| m.as_str())
                .map(|s| s.to_string())
        });
    let claimed = body_model
        .or_else(|| header_value.map(|s| s.to_string()))
        .unwrap_or_else(|| requested.to_string());
    ServedModel {
        claimed,
        header: header_value.map(|s| s.to_string()),
        provider_identity_verified: false,
    }
}

// ---------------------------------------------------------------------------
// Served-model claim (ledger)
// ---------------------------------------------------------------------------

/// The ledger field name the served-model claim is recorded under. It is
/// `served_model_claimed` exactly — never `served_model`, which the ledger
/// already uses for a different (verified) purpose.
pub const SERVED_MODEL_CLAIMED_FIELD: &str = "served_model_claimed";

/// Served model claim from a Hanzo API response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServedModelClaim {
    /// The x-hanzo-served header value (if present).
    pub header_served: Option<String>,
    /// The body model field.
    pub body_model: String,
    /// Whether the provider identity is verified (always false for Hanzo).
    pub provider_identity_verified: bool,
}

impl ServedModelClaim {
    /// Extract from response headers and body.
    pub fn from_response(headers: &reqwest::header::HeaderMap, body: &serde_json::Value) -> Self {
        let header_served = headers
            .get("x-hanzo-served")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let body_model = body
            .get("model")
            .and_then(|m| m.as_str())
            .unwrap_or("unknown")
            .to_string();

        Self {
            header_served,
            body_model,
            // Hanzo echoes the requested id, so the serving model is NOT verifiable.
            provider_identity_verified: false,
        }
    }

    /// The claim as a JSON object for the ledger row: the header value and
    /// the body model, plus `provider_identity_verified: false`. Hanzo's
    /// header and body only echo the requested id, so this is a CLAIM, never
    /// a verification.
    pub fn to_ledger_json(&self) -> serde_json::Value {
        serde_json::json!({
            "header_served": self.header_served,
            "body_model": self.body_model,
            "provider_identity_verified": self.provider_identity_verified,
        })
    }

    /// A one-line rendering for reports: `header=<x> body=<y> verified=false`.
    pub fn as_line(&self) -> String {
        format!(
            "header={} body={} verified={}",
            self.header_served.as_deref().unwrap_or("-"),
            self.body_model,
            self.provider_identity_verified
        )
    }
}

/// Record the served-model claim of one Hanzo call into a ledger row's
/// `tags`-adjacent JSON: returns the value to store under
/// [`SERVED_MODEL_CLAIMED_FIELD`]. Hanzo calls ALWAYS carry
/// `provider_identity_verified: false` — the header and the body only echo
/// the requested id, so the serving model cannot be verified.
pub fn served_model_claim_for_ledger(
    headers: &reqwest::header::HeaderMap,
    body: &serde_json::Value,
) -> serde_json::Value {
    ServedModelClaim::from_response(headers, body).to_ledger_json()
}

// ---------------------------------------------------------------------------
// Spend ledger
// ---------------------------------------------------------------------------

/// One row of the `GET /v1/billing/ledger` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerRow {
    /// Row id.
    pub id: String,
    /// Row date.
    pub date: DateTime<Utc>,
    /// Row description.
    pub description: String,
    /// Amount in cents (signed): positive is a credit grant, negative a debit.
    pub cents: i64,
}

/// Parse a ledger body, skipping rows whose date does not parse. A body
/// that is not a JSON array (e.g. an error object) is an error, never
/// silently treated as zero spend.
pub fn parse_ledger(body: &str) -> anyhow::Result<Vec<LedgerRow>> {
    let value: serde_json::Value =
        serde_json::from_str(body).map_err(|e| anyhow::anyhow!("malformed ledger body: {e}"))?;
    let rows = value
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("ledger body is not a JSON array"))?;
    let mut out = Vec::new();
    for row in rows {
        let date_str = row.get("date").and_then(|d| d.as_str()).unwrap_or("");
        let Ok(date) = DateTime::parse_from_rfc3339(date_str) else {
            continue;
        };
        out.push(LedgerRow {
            id: row
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
            date: date.with_timezone(&Utc),
            description: row
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string(),
            cents: row.get("cents").and_then(|v| v.as_i64()).unwrap_or(0),
        });
    }
    Ok(out)
}

/// Daily spend in cents per UTC date: the magnitude of the NEGATIVE rows only.
///
/// Positive rows are credits: the live ledger shows admin grants as positive
/// cents, so counting them as spend reported a $65 grant as $65 of spend. Rows
/// of zero cents are the free-model usage records. That debits are negative is
/// the sign convention of the field, not yet seen on a paid call.
pub fn daily_spend(rows: &[LedgerRow]) -> BTreeMap<NaiveDate, i64> {
    let mut totals: BTreeMap<NaiveDate, i64> = BTreeMap::new();
    for row in rows {
        if row.cents >= 0 {
            continue;
        }
        *totals.entry(row.date.date_naive()).or_insert(0) += -row.cents;
    }
    totals
}

// ---------------------------------------------------------------------------
// Empty completion
// ---------------------------------------------------------------------------

/// Whether a response is an empty completion: a 2xx body whose first
/// choice has no content (missing, null, or whitespace-only) and no
/// `tool_calls`. Unparseable bodies and non-2xx statuses are not empty.
pub fn is_empty_completion(status: u16, body: &str) -> bool {
    if !(200..=299).contains(&status) {
        return false;
    }
    let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else {
        return false;
    };
    let Some(choice) = v
        .get("choices")
        .and_then(|c| c.as_array())
        .and_then(|a| a.first())
    else {
        return false;
    };
    let message = choice.get("message");
    let has_tool_calls = message.and_then(|m| m.get("tool_calls")).is_some_and(|t| {
        t.as_array().is_some_and(|a| !a.is_empty()) || !t.is_null() && t.as_array().is_none()
    });
    if has_tool_calls {
        return false;
    }
    match message.and_then(|m| m.get("content")) {
        None => true,
        Some(serde_json::Value::Null) => true,
        Some(serde_json::Value::String(s)) => s.trim().is_empty(),
        Some(_) => false,
    }
}

/// Recovery step for an empty completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmptyRetry {
    /// Retry once with lowered reasoning.
    LowerReasoning,
    /// Retry once with a raised max-token budget.
    RaiseMaxTokens,
    /// Give up.
    Fail,
}

/// Retry plan for an empty completion attempt: 1 -> lower reasoning,
/// 2 -> raise max tokens, anything else -> fail.
pub fn empty_retry_plan(attempt: u32) -> EmptyRetry {
    match attempt {
        1 => EmptyRetry::LowerReasoning,
        2 => EmptyRetry::RaiseMaxTokens,
        _ => EmptyRetry::Fail,
    }
}

// ---------------------------------------------------------------------------
// Spend tracking
// ---------------------------------------------------------------------------

/// Per-day spend derived from `GET /v1/billing/ledger`, plus the credit
/// balance when one could be read.
///
/// A failed read is UNKNOWN, never zero: [`SpendReport::known`] is false and
/// [`SpendReport::spend_unknown`] carries why. Callers must not render an
/// unknown as `$0`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SpendReport {
    /// Whether the spend figure is known. False when the ledger read failed.
    pub known: bool,
    /// Per-day spend in USD, keyed by UTC `YYYY-MM-DD`. Empty when unknown.
    pub per_day: BTreeMap<String, f64>,
    /// Total across [`Self::per_day`], in USD. `None` when unknown.
    pub total: Option<f64>,
    /// Credit balance in USD when the breakdown read succeeded.
    pub credit_balance: Option<f64>,
    /// Why the spend is unknown (`None` when [`Self::known`] is true).
    pub spend_unknown: Option<String>,
}

impl SpendReport {
    /// An unknown-spend report carrying the reason.
    pub fn unknown(reason: impl Into<String>) -> Self {
        Self {
            known: false,
            per_day: BTreeMap::new(),
            total: None,
            credit_balance: None,
            spend_unknown: Some(reason.into()),
        }
    }

    /// Build a known report from parsed ledger rows (negative `cents` are
    /// debits and count as spend; credits and zero rows do not), optionally
    /// with the credit balance in USD when the breakdown read succeeded.
    pub fn from_ledger(rows: &[LedgerRow], credit_balance_cents: Option<i64>) -> Self {
        let mut per_day: BTreeMap<String, f64> = BTreeMap::new();
        let mut total = 0.0f64;
        for (day, cents) in daily_spend(rows) {
            let usd = cents as f64 / 100.0;
            *per_day
                .entry(day.format("%Y-%m-%d").to_string())
                .or_insert(0.0) += usd;
            total += usd;
        }
        Self {
            known: true,
            per_day,
            total: Some(total),
            credit_balance: credit_balance_cents.map(|cents| cents as f64 / 100.0),
            spend_unknown: None,
        }
    }
}

/// Whether a read-only billing/allowance HTTP read should be treated as
/// UNKNOWN spend rather than zero spend. A 503, a 401 and a
/// transport/timeout failure all mean "we could not see the balance", which
/// is never `$0`.
pub fn is_unreadable_balance(status: Option<u16>, transport_error: bool) -> bool {
    transport_error || matches!(status, Some(401) | Some(503))
}

/// Classify a billing read outcome into a known [`SpendReport`] on success
/// and [`SpendReport::unknown`] on any failure. The credit balance is
/// best-effort: a failed balance read leaves the ledger-derived spend known
/// and only `credit_balance` `None`.
pub fn spend_from_reads(
    ledger_status: Option<u16>,
    ledger_body: Option<&str>,
    ledger_transport_error: bool,
    credit_balance_cents: Option<i64>,
) -> SpendReport {
    if is_unreadable_balance(ledger_status, ledger_transport_error) || ledger_body.is_none() {
        let reason = match ledger_status {
            Some(401) => "billing/ledger read refused (HTTP 401)".to_string(),
            Some(503) => "billing/ledger read unavailable (HTTP 503)".to_string(),
            Some(other) => format!("billing/ledger read failed (HTTP {other})"),
            None if ledger_transport_error => "billing/ledger read timed out".to_string(),
            None => "billing/ledger read returned no body".to_string(),
        };
        return SpendReport::unknown(reason);
    }
    match ledger_body.and_then(|body| parse_ledger(body).ok()) {
        Some(rows) => SpendReport::from_ledger(&rows, credit_balance_cents),
        None => SpendReport::unknown("billing/ledger body was malformed".to_string()),
    }
}

// ---------------------------------------------------------------------------
// One call at a time
// ---------------------------------------------------------------------------

static CALL_GATE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

/// Take the single-call slot (the gateway allows one concurrent request
/// per key). The permit can be held across `.await` points.
pub async fn acquire_call_slot() -> tokio::sync::SemaphorePermit<'static> {
    CALL_GATE
        .acquire()
        .await
        .expect("call gate semaphore closed")
}

/// True when `id` or `base_url` contains "hanzo", ignoring case.
pub fn is_hanzo_provider(id: &str, base_url: &str) -> bool {
    let id = id.to_lowercase();
    let url = base_url.to_lowercase();
    id.contains("hanzo") || url.contains("hanzo")
}

/// Load the state at `path`, record a fresh rate limit at `now`, save it.
pub fn observe_rate_limit(
    path: &std::path::Path,
    now: chrono::DateTime<chrono::Utc>,
) -> anyhow::Result<()> {
    let mut state = load_state(path);
    state.record_rate_limit(now);
    save_state(path, &state)
}

/// Best effort for the call path: `default_state_path()`, `observe_rate_limit(.., Utc::now())`;
/// a failure is logged with `tracing::warn!` and swallowed.
pub fn observe_rate_limit_default() {
    if let Some(path) = default_state_path() {
        if let Err(e) = observe_rate_limit(&path, Utc::now()) {
            tracing::warn!(error = %e, "failed to record hanzo rate limit");
        }
    }
}

/// True when `p` is a Hanzo provider and `state.is_exhausted_at(now)`.
pub fn provider_is_exhausted(
    p: &crate::config::Provider,
    state: &HanzoState,
    now: chrono::DateTime<chrono::Utc>,
) -> bool {
    is_hanzo_provider(&p.id, &p.base_url) && state.is_exhausted_at(now)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALLOWANCE_BODY: &str =
        r#"{"plan":"free","limit":0,"used":0,"spent":false,"resets":1796947200,"pooled":false}"#;
    const TIER_BODY: &str = r#"{"tier":{"name":"free","displayName":"Free","allowedModels":["zen-coder"]},"balance":{"prepaidAvailable":100,"creditsRemaining":50,"dailyRemaining":25,"effectiveAvailable":75},"user":{"id":"example-user"}}"#;
    const BREAKDOWN_BODY: &str =
        r#"{"breakdown":{"credit":{"cents":6499}},"total":{"cents":6499}}"#;
    const MODELS_BODY: &str = r#"{"data":[{"id":"zen-coder","free":true},{"id":"paid-model","free":false},{"id":"mystery-model"}]}"#;
    const LEDGER_BODY: &str = r#"[{"id":"a","date":"2026-01-02T03:04:05Z","description":"call","cents":-150},{"id":"bad","date":"not-a-date","description":"x","cents":-999},{"id":"b","date":"2026-01-02T10:00:00Z","description":"call","cents":50},{"id":"c","date":"2026-01-03T00:00:00Z","description":"zero","cents":0}]"#;

    fn at(secs: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(secs, 0).single().unwrap()
    }

    #[test]
    fn parses_recorded_allowance_and_unbounded_never_exhausts_by_count() {
        let a = parse_allowance(ALLOWANCE_BODY).unwrap();
        assert_eq!(a.plan, "free");
        assert_eq!(a.limit, 0);
        assert_eq!(a.resets_at(), Some(at(1796947200)));
        assert_eq!(a.pool_standing, PoolStanding::Available);
        let mut big = a.clone();
        big.used = i64::MAX;
        assert!(!big.is_exhausted_at(at(1796947199)));
    }

    #[test]
    fn allowance_exhaustion_rules() {
        let now = at(1_700_000_000);
        let mut a = parse_allowance(ALLOWANCE_BODY).unwrap();
        a.limit = 10;
        a.used = 10;
        a.resets = 1_700_000_100;
        assert!(a.is_exhausted_at(now), "at limit with future reset");
        a.resets = 1_699_999_900;
        assert!(!a.is_exhausted_at(now), "past reset is not exhausted");
        a.resets = 0;
        assert!(a.is_exhausted_at(now), "unknown reset stays exhausted here");
        assert_eq!(a.resets_at(), None);

        let mut spent = parse_allowance(ALLOWANCE_BODY).unwrap();
        spent.spent = true;
        spent.resets = 1_700_000_100;
        assert!(spent.is_exhausted_at(now));
        spent.resets = 1_699_999_900;
        assert!(!spent.is_exhausted_at(now));
    }

    #[test]
    fn pool_standing_parsing() {
        for (body, want) in [
            (r#"{"pool":"exhausted"}"#, PoolStanding::Exhausted),
            (r#"{"poolStanding":"busy"}"#, PoolStanding::Busy),
            (r#"{"pool":"available"}"#, PoolStanding::Available),
            (r#"{"pool":"something-else"}"#, PoolStanding::Available),
            (r#"{}"#, PoolStanding::Available),
        ] {
            assert_eq!(parse_allowance(body).unwrap().pool_standing, want);
        }
        let now = at(1_700_000_000);
        let mut a = parse_allowance(r#"{"pool":"busy","resets":1700000100}"#).unwrap();
        assert!(!a.is_exhausted_at(now), "Busy is not exhausted");
        a.pool_standing = PoolStanding::Exhausted;
        assert!(a.is_exhausted_at(now));
    }

    #[test]
    fn parses_tier_and_balance_total() {
        let t = parse_tier(TIER_BODY).unwrap();
        assert_eq!(t.name, "free");
        assert_eq!(t.display_name, "Free");
        assert_eq!(t.allowed_models, vec!["zen-coder".to_string()]);
        assert_eq!(t.prepaid_available_cents, 100);
        assert_eq!(t.daily_remaining_cents, 25);
        assert_eq!(t.effective_available_cents, 75);
        let sparse = parse_tier(r#"{"tier":{"name":"free"}}"#).unwrap();
        assert_eq!(sparse.allowed_models.len(), 0);
        assert_eq!(sparse.effective_available_cents, 0);
        assert_eq!(parse_balance_total_cents(BREAKDOWN_BODY).unwrap(), 6499);
    }

    #[test]
    fn classify_http_table() {
        // 2xx: every success code classifies as Ok.
        for s in 200..=299 {
            assert_eq!(classify_http(s, ""), CallClass::Ok, "{s}");
        }
        // 3xx: redirects are not successes and must never be transient.
        for s in 300..=399 {
            assert_eq!(classify_http(s, ""), CallClass::Permanent, "{s}");
        }
        // 401 and 408 are transient gateway conditions.
        for s in [401, 408] {
            assert_eq!(classify_http(s, ""), CallClass::Transient, "{s}");
        }
        // 429 is rate limited and distinct from transient.
        assert_eq!(classify_http(429, ""), CallClass::RateLimited);
        // Common 4xx client errors are permanent.
        for s in [400, 402, 403, 404, 405, 409, 413, 422] {
            assert_eq!(classify_http(s, ""), CallClass::Permanent, "{s}");
        }
        // 4xx codes not in the transient list are permanent.
        for s in [410, 418, 451] {
            assert_eq!(classify_http(s, ""), CallClass::Permanent, "{s}");
        }
        // Unusual 5xx and known gateway timeouts are transient.
        for s in [500, 502, 503, 504, 524] {
            assert_eq!(classify_http(s, ""), CallClass::Transient, "{s}");
        }
        assert_eq!(
            classify_http(503, r#"{"error":"audit_unavailable"}"#),
            CallClass::Transient
        );
        // Any other status is permanent.
        for s in [199, 300, 405, 600, 700] {
            assert_eq!(classify_http(s, ""), CallClass::Permanent, "{s}");
        }
    }

    #[test]
    fn retry_delay_stays_within_cap() {
        use rand::{Rng, SeedableRng};
        let mut rng = rand::rngs::StdRng::seed_from_u64(42);
        for _ in 0..10_000 {
            let attempt: u32 = rng.gen();
            let delay = retry_delay_secs(attempt);
            assert!(delay <= 30, "attempt {attempt} produced {delay}");
            if attempt == 0 {
                assert_eq!(delay, 0);
            }
        }
    }

    #[test]
    fn backoff_and_retry_rules() {
        assert_eq!(retry_delay_secs(0), 0);
        assert_eq!(retry_delay_secs(1), 2);
        assert_eq!(retry_delay_secs(2), 4);
        assert_eq!(retry_delay_secs(3), 8);
        assert_eq!(retry_delay_secs(4), 16);
        assert_eq!(retry_delay_secs(10), 30);
        assert!(should_retry(1, CallClass::Transient));
        assert!(should_retry(2, CallClass::Transient));
        assert!(!should_retry(3, CallClass::Transient));
        assert!(!should_retry(1, CallClass::RateLimited));
        assert!(!should_retry(1, CallClass::Permanent));
        assert!(!should_retry(1, CallClass::Ok));
    }

    #[test]
    fn classify_response_matches_classify_http() {
        assert_eq!(classify_response(200, "{}"), HanzoOutcome::Success);
        assert_eq!(classify_response(299, "{}"), HanzoOutcome::Success);
        assert_eq!(classify_response(301, "{}"), HanzoOutcome::Failed);
        assert_eq!(classify_response(429, "{}"), HanzoOutcome::RateLimited);
        assert_eq!(
            classify_response(503, r#"{"error":{"code":"audit_unavailable"}}"#),
            HanzoOutcome::Transient
        );
        assert_eq!(classify_response(502, "{}"), HanzoOutcome::Transient);
        assert_eq!(classify_response(524, "{}"), HanzoOutcome::Transient);
        assert_eq!(classify_response(400, "{}"), HanzoOutcome::Failed);
        assert_eq!(classify_response(500, "{}"), HanzoOutcome::Transient);
        assert_eq!(classify_response(401, "{}"), HanzoOutcome::Transient);
        assert_eq!(classify_response(408, "{}"), HanzoOutcome::Transient);
    }

    #[test]
    fn rate_limit_state_and_clear_on_healthy_allowance() {
        let t0 = at(1_700_000_000);
        let mut s = HanzoState::default();
        s.record_rate_limit(t0);
        assert!(s.is_exhausted_at(t0));
        assert_eq!(s.last_rate_limit_at, Some(t0));
        assert!(
            s.rate_limited_at(
                t0 + chrono::TimeDelta::seconds(59),
                std::time::Duration::from_secs(60)
            ),
            "fresh 429 stays in the rate-limit window"
        );

        // An exhausted allowance does not replace the 429 observation.
        let spent = parse_allowance(
            r#"{"plan":"free","limit":10,"used":10,"spent":true,"resets":1700000500}"#,
        )
        .unwrap();
        s.record_allowance(spent, t0 + chrono::TimeDelta::seconds(10));
        assert_eq!(s.last_rate_limit_at, Some(t0));

        // A healthy allowance clears the rate-limit window.
        let ok = parse_allowance(ALLOWANCE_BODY).unwrap();
        s.record_allowance(ok, t0 + chrono::TimeDelta::seconds(120));
        assert_eq!(s.limit_observed_at, None);
        assert_eq!(s.resets_at, None);
        assert!(
            !s.rate_limited_at(
                t0 + chrono::TimeDelta::seconds(121),
                std::time::Duration::from_secs(60)
            ),
            "healthy allowance clears the rate-limit window"
        );
    }

    #[test]
    fn rate_limit_grace_then_lapses_and_allowance_clears() {
        let t0 = at(1_700_000_000);
        let mut s = HanzoState::default();
        s.record_rate_limit(t0);
        assert!(s.is_exhausted_at(t0));
        assert!(s.is_exhausted_at(t0 + chrono::TimeDelta::seconds(3599)));
        assert!(!s.is_exhausted_at(t0 + chrono::TimeDelta::seconds(3601)));

        let ok = parse_allowance(ALLOWANCE_BODY).unwrap();
        s.record_allowance(ok, t0 + chrono::TimeDelta::seconds(10));
        assert!(!s.is_exhausted_at(t0 + chrono::TimeDelta::seconds(11)));
        assert_eq!(s.limit_observed_at, None);
        assert_eq!(s.resets_at, None);

        let mut spent = parse_allowance(ALLOWANCE_BODY).unwrap();
        spent.spent = true;
        spent.resets = 1_700_000_500;
        s.record_allowance(spent, t0);
        assert_eq!(s.resets_at, Some(at(1_700_000_500)));
        assert!(s.is_exhausted_at(at(1_700_000_499)));
        assert!(!s.is_exhausted_at(at(1_700_000_501)));
    }

    #[test]
    fn fresh_429_after_past_reset_is_exhausted() {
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
            "new 429 must count even though old reset is past"
        );
        assert!(!s.is_exhausted_at(at(2000 + DEFAULT_EXHAUSTED_GRACE_SECS as i64 + 1)));
    }

    #[test]
    fn rate_limit_keeps_future_reset() {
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
    fn exhausted_allowance_without_reset_drops_stale_reset() {
        let mut s = HanzoState::default();
        let first = parse_allowance(r#"{"spent":true,"resets":1000}"#).unwrap();
        s.record_allowance(first, at(10));
        let again = parse_allowance(r#"{"spent":true,"resets":0}"#).unwrap();
        s.record_allowance(again, at(3000));
        assert_eq!(s.resets_at, None);
        assert!(
            s.is_exhausted_at(at(3001)),
            "stale past reset must not hide fresh observation"
        );
        assert!(!s.is_exhausted_at(at(3000 + DEFAULT_EXHAUSTED_GRACE_SECS as i64 + 1)));
    }

    #[test]
    fn ledger_non_array_body_is_error_not_zero_spend() {
        assert!(parse_ledger(r#"{"error":{"message":"unauthorized"}}"#).is_err());
        assert!(parse_ledger("null").is_err());
        assert!(parse_ledger("not json").is_err());
        assert!(parse_ledger(r#""text""#).is_err());
        assert!(parse_ledger("42").is_err());
        assert_eq!(parse_ledger("[]").unwrap().len(), 0);
    }

    #[test]
    fn state_save_load_round_trip_and_corrupt_quarantine() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hanzo-quota.json");
        let mut s = HanzoState::default();
        s.record_rate_limit(at(1_700_000_000));
        save_state(&path, &s).unwrap();
        assert_eq!(load_state(&path), s);
        assert_eq!(
            load_state(&dir.path().join("missing.json")),
            HanzoState::default()
        );

        std::fs::write(&path, "not json").unwrap();
        assert_eq!(load_state(&path), HanzoState::default());
        assert!(!path.exists());
        let quarantined = dir.path().join("hanzo-quota.json.corrupt");
        assert!(quarantined.exists(), "corrupt file quarantined");
    }

    #[test]
    fn catalog_parsing_ttl_and_free_only_choice() {
        let models = parse_models(MODELS_BODY).unwrap();
        assert_eq!(models.len(), 3);
        assert!(models[0].free);
        assert!(!models[1].free);
        assert!(!models[2].free, "missing free flag means not free");

        let fetched = at(1_700_000_000);
        let cache = CatalogCache {
            fetched_at: fetched,
            models: models.clone(),
        };
        assert!(cache.is_fresh_at(fetched + chrono::TimeDelta::seconds(59), 60));
        assert!(!cache.is_fresh_at(fetched + chrono::TimeDelta::seconds(61), 60));

        assert_eq!(
            choose_model("zen-coder", &models, true).unwrap(),
            "zen-coder"
        );
        assert_eq!(
            choose_model("paid-model", &models, true),
            Err(ModelRefusal::NotFree("paid-model".to_string()))
        );
        assert_eq!(
            choose_model("unknown", &models, true),
            Err(ModelRefusal::NotInCatalog("unknown".to_string()))
        );
        assert_eq!(
            choose_model("zen-coder", &[], true),
            Err(ModelRefusal::NotInCatalog("zen-coder".to_string()))
        );
        assert_eq!(choose_model("anything", &[], false).unwrap(), "anything");
        assert!(ModelRefusal::NotFree("x".to_string())
            .to_string()
            .contains('x'));
    }

    #[test]
    fn served_model_precedence_and_unverified_identity() {
        let s = served_model("req", Some("hdr"), r#"{"model":"body-model"}"#);
        assert_eq!(s.claimed, "body-model");
        assert_eq!(s.header.as_deref(), Some("hdr"));
        assert!(!s.provider_identity_verified);

        let s = served_model("req", Some("hdr"), "not json");
        assert_eq!(s.claimed, "hdr");
        assert!(!s.provider_identity_verified);

        let s = served_model("req", None, "not json");
        assert_eq!(s.claimed, "req");
        assert_eq!(s.header, None);
        assert!(!s.provider_identity_verified);
    }

    #[test]
    fn ledger_parse_skips_bad_rows_and_daily_spend_groups() {
        let rows = parse_ledger(LEDGER_BODY).unwrap();
        assert_eq!(rows.len(), 3, "bad-date row skipped");
        let spend = daily_spend(&rows);
        assert_eq!(spend.len(), 1);
        // -150 is a debit; +50 the same day is a credit and is not spend.
        assert_eq!(spend[&NaiveDate::from_ymd_opt(2026, 1, 2).unwrap()], 150);
    }

    #[test]
    fn credit_grants_and_free_usage_rows_are_not_spend() {
        // Shape of the live ledger: two admin grants (positive) and many
        // zero-cent usage rows from free models.
        let body = r#"[{"id":"g1","date":"2026-12-09T18:23:39Z","description":"Admin grant: welcome credit","cents":1500},{"id":"g2","date":"2026-12-09T22:06:41Z","description":"Admin grant: content credit","cents":5000},{"id":"u1","date":"2026-12-10T00:12:28Z","description":"usage","cents":0}]"#;
        let rows = parse_ledger(body).unwrap();
        assert_eq!(rows.len(), 3);
        assert!(daily_spend(&rows).is_empty());
    }

    #[test]
    fn empty_completion_variants_and_retry_plan() {
        assert!(is_empty_completion(
            200,
            r#"{"choices":[{"message":{"content":""}}]}"#
        ));
        assert!(is_empty_completion(
            200,
            r#"{"choices":[{"message":{"content":null}}]}"#
        ));
        assert!(is_empty_completion(200, r#"{"choices":[{"message":{}}]}"#));
        assert!(is_empty_completion(
            200,
            r#"{"choices":[{"message":{"content":"  \n "}}]}"#
        ));
        assert!(!is_empty_completion(
            200,
            r#"{"choices":[{"message":{"content":"hi"}}]}"#
        ));
        assert!(!is_empty_completion(
            200,
            r#"{"choices":[{"message":{"content":"","tool_calls":[{"id":"1"}]}}]}"#
        ));
        assert!(!is_empty_completion(
            500,
            r#"{"choices":[{"message":{"content":""}}]}"#
        ));
        assert!(!is_empty_completion(200, "not json"));

        assert_eq!(empty_retry_plan(1), EmptyRetry::LowerReasoning);
        assert_eq!(empty_retry_plan(2), EmptyRetry::RaiseMaxTokens);
        assert_eq!(empty_retry_plan(0), EmptyRetry::Fail);
        assert_eq!(empty_retry_plan(3), EmptyRetry::Fail);
    }

    #[tokio::test]
    async fn call_gate_blocks_second_acquire_until_first_dropped() {
        let first = acquire_call_slot().await;
        let timed_out =
            tokio::time::timeout(std::time::Duration::from_millis(50), acquire_call_slot()).await;
        assert!(
            timed_out.is_err(),
            "second acquire must time out while held"
        );
        drop(first);
        let second =
            tokio::time::timeout(std::time::Duration::from_millis(50), acquire_call_slot())
                .await
                .expect("second acquire succeeds after drop");
        drop(second);
    }

    #[test]
    fn classifies_response_outcomes() {
        assert_eq!(classify_response(200, "{}"), HanzoOutcome::Success);
        assert_eq!(classify_response(429, "{}"), HanzoOutcome::RateLimited);
        assert_eq!(
            classify_response(503, r#"{"error":{"code":"audit_unavailable"}}"#),
            HanzoOutcome::Transient
        );
        assert_eq!(classify_response(502, "{}"), HanzoOutcome::Transient);
        assert_eq!(classify_response(524, "{}"), HanzoOutcome::Transient);
        assert_eq!(classify_response(400, "{}"), HanzoOutcome::Failed);
        assert_eq!(classify_response(500, "{}"), HanzoOutcome::Transient);
    }

    #[test]
    fn served_model_claim_is_never_verified() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            "x-hanzo-served",
            "mistralai/mistral-large-4-1t-a52b".parse().unwrap(),
        );
        let body = serde_json::json!({"model": "mistralai/mistral-large-4-1t-a52b"});
        let claim = ServedModelClaim::from_response(&headers, &body);
        assert!(!claim.provider_identity_verified);
        let ledger = served_model_claim_for_ledger(&headers, &body);
        assert_eq!(
            ledger["provider_identity_verified"],
            serde_json::Value::Bool(false)
        );
        assert_eq!(ledger["body_model"], "mistralai/mistral-large-4-1t-a52b");
        assert_eq!(
            ledger["header_served"],
            serde_json::Value::String("mistralai/mistral-large-4-1t-a52b".into())
        );
    }

    #[test]
    fn served_model_claim_line_shows_header_body_and_unverified() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("x-hanzo-served", "zen-coder".parse().unwrap());
        let body = serde_json::json!({"model": "zen-coder"});
        let claim = ServedModelClaim::from_response(&headers, &body);
        assert_eq!(
            claim.as_line(),
            "header=zen-coder body=zen-coder verified=false"
        );
        let missing = ServedModelClaim::from_response(
            &reqwest::header::HeaderMap::new(),
            &serde_json::json!({}),
        );
        assert_eq!(missing.as_line(), "header=- body=unknown verified=false");
        // The ledger field name is stable: `served_model_claimed`, never
        // `served_model`, which the ledger uses for a verified identity.
        assert_eq!(SERVED_MODEL_CLAIMED_FIELD, "served_model_claimed");
    }

    #[test]
    fn spend_report_treats_failed_read_as_unknown() {
        // A 503 balance read is unknown, never zero.
        let report = spend_from_reads(Some(503), None, false, None);
        assert!(!report.known);
        assert!(report.total.is_none());
        assert!(report.spend_unknown.is_some());
        // A 401 is unknown too.
        let report = spend_from_reads(Some(401), None, false, None);
        assert!(!report.known);
        // A transport/timeout failure is unknown.
        let report = spend_from_reads(None, None, true, None);
        assert!(!report.known);
        // A good ledger read is known.
        let body =
            r#"[{"id":"a","date":"2026-01-02T03:04:05Z","description":"call","cents":-150}]"#;
        let report = spend_from_reads(Some(200), Some(body), false, None);
        assert!(report.known);
        assert_eq!(report.total, Some(1.5));
    }

    #[test]
    fn spend_per_day_buckets_by_utc_date() {
        let body = r#"[
            {"id":"a","date":"2026-01-02T03:04:05Z","description":"call","cents":-150},
            {"id":"b","date":"2026-01-02T10:00:00Z","description":"call","cents":-100},
            {"id":"c","date":"2026-01-03T00:00:00Z","description":"call","cents":-250}
        ]"#;
        let rows = parse_ledger(body).unwrap();
        let report = SpendReport::from_ledger(&rows, None);
        assert!(report.known);
        assert_eq!(report.total, Some(5.0));
        assert_eq!(report.per_day.len(), 2);
    }
}
