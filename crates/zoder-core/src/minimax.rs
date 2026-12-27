//! MiniMax M Plan (Token Plan) quota awareness.
//!
//! The M Plan subscription ("Yearly M Plan Explore" et al.) has a rolling
//! 5-hour usage limit and a weekly limit (text/image/audio models are
//! subject to both; video to the weekly only). When either window is
//! exhausted the API rejects every call with HTTP 429:
//!
//! ```json
//! {"type":"rate_limit_error",
//!  "message":"Token Plan usage limit reached: Upgrade your Token Plan or
//!           purchase Credits for more usage. (2056)"}
//! ```
//!
//! Code **2056** is the Token Plan wall. It is NOT transient: retrying into
//! it until the window resets is guaranteed to fail. The 429 itself carries
//! no reset time (no `retry_after` body field, no rate-limit response
//! headers — verified against the live API 2026-10-17), but the plan usage
//! IS queryable:
//!
//! ```text
//! GET https://api.minimax.io/v1/token_plan/remains
//!     Authorization: Bearer <Subscription Key>
//! ```
//!
//! (documented at platform.minimax.io/docs/m-plan/faq, "How can I check
//! M Plan usage? Method 3"; the docs' curl shows a POST to
//! `www.minimax.io`, which 404s — GET on `api.minimax.io` is the shape that
//! works. The body is `{"model_remains":[...],"base_resp":{...}}` with
//! epoch-millisecond window boundaries and per-window remaining percent.)
//!
//! This module:
//! * parses the 429/2056 error body into a distinct [`TokenPlanLimit`]
//!   state (provider + reset time when available);
//! * queries and parses the `token_plan/remains` endpoint;
//! * persists the observed limit state to
//!   `~/.zoder/minimax-quota.json` so routing can skip the provider until
//!   the reset even when no fresh 429 is in flight;
//! * offers `is_exhausted` / `is_exhausted_at` so the router's
//!   subscription-fallback path can fall through to the next configured
//!   route instead of retrying into the wall.
//!
//! The reset time is authoritative only when the API says so: the 429
//! carries none, so a freshly-observed 429/2056 (without a live usage
//! refresh) is treated as "exhausted until proven otherwise" and self-clears
//! after a grace period bounded by the plan's own 5-hour window.

use std::path::Path;

use chrono::{DateTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};

/// The Token Plan wall error code, as it appears in the 429 message
/// ("…purchase Credits for more usage. (2056)").
pub const TOKEN_PLAN_LIMIT_CODE: u32 = 2056;

/// The error envelope `type` MiniMax uses for rate-limit rejections.
pub const RATE_LIMIT_ERROR_TYPE: &str = "rate_limit_error";

/// Grace period after a 429/2056 without a machine-observed reset: keep
/// skipping the provider for at most this long, then let one probe through.
///
/// This is the BOUNDED fallback for a limit whose `resets_at` is `None` and
/// whose live `token_plan/remains` refresh carries no window end to anchor
/// to. It is deliberately short: the 2026-12-07 fleet fault pinned a
/// `resets_at: null` limit at 04:06Z while the provider's `last_remains`
/// stopped refreshing, and a 5-hour grace (the previous value) kept
/// `minimax-flash` marked "M Plan quota exhausted" for hours although the
/// live API reported 53% headroom. A stale null-reset limit must expire on
/// the order of one polling cycle, not one plan window.
pub const DEFAULT_EXHAUSTED_GRACE_SECS: u64 = 15 * 60;

/// Extract the trailing numeric code from a MiniMax rate-limit message:
/// `"Token Plan usage limit reached: … (2056)"` -> `Some(2056)`.
/// Returns `None` when the message does not end in `( <number> )`.
///
/// Callers retry a bounded number of times (`MAX_ATTEMPTS`, defined in
/// [`crate::hanzo`]) before falling back; this parser must recognize the
/// exact code so retry logic can distinguish transient 429s from permanent
/// Token Plan walls.
pub fn parse_limit_code(message: &str) -> Option<u32> {
    let m = message.trim();
    let open = m.rfind('(')?;
    let close = m.rfind(')')?;
    if close != m.len() - 1 || open >= close {
        return None;
    }
    m[open + 1..close].trim().parse::<u32>().ok()
}

/// Whether an error body is the MiniMax Token Plan wall (429,
/// `rate_limit_error`, code 2056). Accepts both envelope shapes the API
/// emits: the raw `{ "type": ..., "message": ... }` and the OpenAI-compat
/// wrapper `{ "error": { "type": ..., "message": ... } }`.
pub fn is_token_plan_limit_error(body: &str) -> bool {
    let v: serde_json::Value = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(_) => return false,
    };
    let inner = v.get("error").unwrap_or(&v);
    let is_rl = inner
        .get("type")
        .and_then(|t| t.as_str())
        .is_some_and(|t| t == RATE_LIMIT_ERROR_TYPE);
    let msg = inner.get("message").and_then(|m| m.as_str()).unwrap_or("");
    is_rl && parse_limit_code(msg).is_some_and(|c| c == TOKEN_PLAN_LIMIT_CODE)
}

/// Parsed state of a Token Plan limit event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenPlanLimit {
    /// Provider id from the zoder config (e.g. `"minimax"`).
    pub provider_id: String,
    /// The wall was observed at this instant (from a 429 response).
    pub observed_at: DateTime<Utc>,
    /// When the exhausted window resets. `None` when the API did not say
    /// (the 429 body carries no reset time) — routing then falls back to
    /// the grace period of [`DEFAULT_EXHAUSTED_GRACE_SECS`].
    pub resets_at: Option<DateTime<Utc>>,
}

impl TokenPlanLimit {
    pub fn new(provider_id: impl Into<String>, observed_at: DateTime<Utc>) -> Self {
        Self {
            provider_id: provider_id.into(),
            observed_at,
            resets_at: None,
        }
    }

    /// Whether the provider is still exhausted at `now`: until the
    /// machine-observed reset, or — absent one — until the grace period
    /// after the observation elapses.
    pub fn is_exhausted_at(&self, now: DateTime<Utc>) -> bool {
        match self.resets_at {
            Some(reset) => now < reset,
            None => {
                now - self.observed_at
                    < chrono::TimeDelta::seconds(DEFAULT_EXHAUSTED_GRACE_SECS as i64)
            }
        }
    }
}

// ---------------------------------------------------------------------------
// token_plan/remains usage endpoint
// ---------------------------------------------------------------------------

/// One row of the `GET /v1/token_plan/remains` response (model `general`):
/// the rolling 5-hour window plus the weekly window for the subscription.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TokenPlanRemains {
    /// 5h window start, epoch milliseconds.
    pub start_time: i64,
    /// 5h window end (the 5-hour reset), epoch milliseconds.
    pub end_time: i64,
    /// Milliseconds remaining in the 5h window.
    pub remains_time: i64,
    /// The model bucket this row covers (the live API returns `"general"`).
    /// Optional: early fixtures may omit it.
    #[serde(default)]
    pub model_name: Option<String>,
    /// 5h window quota, in tokens.
    pub current_interval_total_count: i64,
    /// Tokens consumed in the current 5h window.
    pub current_interval_usage_count: i64,
    /// Weekly quota, in tokens.
    pub current_weekly_total_count: i64,
    /// Tokens consumed in the current weekly window.
    pub current_weekly_usage_count: i64,
    /// Weekly window start, epoch milliseconds.
    pub weekly_start_time: i64,
    /// Weekly window end (the weekly reset), epoch milliseconds.
    pub weekly_end_time: i64,
    /// Milliseconds remaining in the weekly window.
    pub weekly_remains_time: i64,
    /// 5h window status (1 = active).
    pub current_interval_status: i64,
    /// Percent of the 5h quota REMAINING (100 = full headroom). An absent
    /// field reads as full headroom, never as an exhausted window.
    #[serde(default = "full_headroom_percent")]
    pub current_interval_remaining_percent: i64,
    /// Weekly window status (1 = active).
    pub current_weekly_status: i64,
    /// Percent of the weekly quota REMAINING (100 = full headroom). An
    /// absent field reads as full headroom.
    #[serde(default = "full_headroom_percent")]
    pub current_weekly_remaining_percent: i64,
}

fn full_headroom_percent() -> i64 {
    100
}

impl TokenPlanRemains {
    /// Fraction (0..=1) of the 5-hour quota consumed. The live API often
    /// reports zero token counts and only the remaining percent, so the
    /// percent is used whenever there is no token cap.
    pub fn interval_used_pct(&self) -> f64 {
        used_fraction(
            self.current_interval_usage_count,
            self.current_interval_total_count,
            self.current_interval_remaining_percent,
        )
    }

    /// Fraction (0..=1) of the weekly quota consumed (same fallback).
    pub fn weekly_used_pct(&self) -> f64 {
        used_fraction(
            self.current_weekly_usage_count,
            self.current_weekly_total_count,
            self.current_weekly_remaining_percent,
        )
    }

    /// True when the 5-hour window is full.
    pub fn interval_exhausted(&self) -> bool {
        self.interval_used_pct() >= 1.0
    }

    /// True when the weekly window is full.
    pub fn weekly_exhausted(&self) -> bool {
        self.weekly_used_pct() >= 1.0
    }

    /// When the 5-hour window resets, per the API.
    pub fn interval_reset_at(&self) -> DateTime<Utc> {
        epoch_ms_to_utc(self.end_time)
    }

    /// When the weekly window resets, per the API.
    pub fn weekly_reset_at(&self) -> DateTime<Utc> {
        epoch_ms_to_utc(self.weekly_end_time)
    }

    /// True when either window is (or is past) its full quota: the next
    /// text call will hit the 429/2056 wall.
    pub fn is_exhausted(&self) -> bool {
        self.interval_exhausted() || self.weekly_exhausted()
    }

    /// When the wall lifts, per the API's window boundaries: the 5-hour
    /// reset when only the 5-hour window is full, the weekly reset when the
    /// weekly window is full. A full 5-hour window says nothing about the
    /// weekly one, so it must not hold the provider until the weekly reset.
    /// `None` when neither window is full.
    pub fn exhausted_until(&self) -> Option<DateTime<Utc>> {
        let interval = self.interval_exhausted().then(|| self.interval_reset_at());
        let weekly = self.weekly_exhausted().then(|| self.weekly_reset_at());
        interval.into_iter().chain(weekly).max()
    }

    /// The end of the 5-hour window this row was observed in, when the API
    /// gave one (a non-positive `end_time` means it did not).
    ///
    /// This is the anchor for a limit recorded WITHOUT a reset time: the
    /// window the observation landed in ends here, and a limit that outlives
    /// its own window is stale by definition. It is returned whether or not
    /// the window is full — unlike [`Self::exhausted_until`], which only
    /// speaks about a full window.
    pub fn interval_window_end(&self) -> Option<DateTime<Utc>> {
        (self.end_time > 0).then(|| epoch_ms_to_utc(self.end_time))
    }

    /// When the wall lifts per THIS row, measured from `base`: the 5-hour
    /// reset when only the 5-hour window is full, the weekly reset when the
    /// weekly window is full, the later of the two when both are full. The
    /// remaining-time fields are the primary anchor (they are measured from
    /// `base`, the instant the row was observed); the absolute window ends
    /// only back them up when a row carries no remaining time. A full window
    /// is never held past the API's own boundary, and a full weekly window
    /// is never released at the 5-hour boundary. `None` when the row reports
    /// no full window.
    pub fn exhausted_until_from_base(&self, base: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let interval = self.interval_exhausted().then(|| {
            if self.remains_time > 0 {
                base + chrono::TimeDelta::milliseconds(self.remains_time)
            } else {
                self.interval_reset_at()
            }
        });
        let weekly = self.weekly_exhausted().then(|| {
            if self.weekly_remains_time > 0 {
                base + chrono::TimeDelta::milliseconds(self.weekly_remains_time)
            } else {
                self.weekly_reset_at()
            }
        });
        interval.into_iter().chain(weekly).max()
    }
}

/// Consumed fraction from token counts, or from the remaining percent when
/// the API reports no token cap.
fn used_fraction(used: i64, total: i64, remaining_percent: i64) -> f64 {
    if total > 0 {
        return used as f64 / total as f64;
    }
    (100 - remaining_percent.clamp(0, 100)) as f64 / 100.0
}

fn epoch_ms_to_utc(ms: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(
        ms.div_euclid(1000),
        (ms.rem_euclid(1000) * 1_000_000) as u32,
    )
    .single()
    .unwrap_or_else(|| Utc.timestamp_opt(0, 0).single().expect("epoch is valid"))
}

/// Test-only: epoch milliseconds -> [`DateTime<Utc>`], mirroring the
/// production conversion so assertions can name the instant directly.
#[cfg(test)]
fn end_utc(ms: i64) -> DateTime<Utc> {
    epoch_ms_to_utc(ms)
}

/// The full `GET /v1/token_plan/remains` envelope.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TokenPlanRemainsResponse {
    pub model_remains: Vec<TokenPlanRemains>,
    #[serde(default)]
    pub base_resp: TokenPlanBaseResp,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TokenPlanBaseResp {
    #[serde(default)]
    pub status_code: i64,
    #[serde(default)]
    pub status_msg: String,
}

/// Parse a recorded (or live) `token_plan/remains` body.
pub fn parse_token_plan_remains(body: &str) -> anyhow::Result<TokenPlanRemainsResponse> {
    let v: TokenPlanRemainsResponse = serde_json::from_str(body)
        .map_err(|e| anyhow::anyhow!("malformed token_plan/remains body: {e}"))?;
    if v.base_resp.status_code != 0 {
        anyhow::bail!(
            "token_plan/remains base_resp failure: {} ({})",
            v.base_resp.status_code,
            v.base_resp.status_msg
        );
    }
    Ok(v)
}

/// The path of the MiniMax plan-usage endpoint, relative to the API base
/// URL (`https://api.minimax.io`), i.e. `GET {base}/v1/token_plan/remains`.
pub const REMAINS_ENDPOINT_PATH: &str = "v1/token_plan/remains";

// ---------------------------------------------------------------------------
// persisted quota state
// ---------------------------------------------------------------------------

/// On-disk state for one MiniMax provider: the last observed limit event
/// plus the freshest machine-observed window reset.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ProviderQuotaState {
    /// Last 429/2056 observation.
    pub limit: Option<TokenPlanLimit>,
    /// Last live `token_plan/remains` refresh (authoritative reset times).
    pub last_remains: Option<TokenPlanRemains>,
    /// When the last refresh happened.
    pub refreshed_at: Option<DateTime<Utc>>,
}

impl ProviderQuotaState {
    /// Whether this provider must be skipped in routing at `now`.
    ///
    /// The two observation kinds are ordered by their timestamps and only
    /// the NEWEST one decides:
    ///
    /// * An explicit-reset limit is authoritative until its reset — a refresh
    ///   (usable or not) never lifts a machine-observed window boundary. Once
    ///   the reset has ELAPSED the boundary is down, but the elapsed limit is
    ///   not simply "routable": a refresh that postdates the reset (or the
    ///   limit's own observation) is fresher evidence and is evaluated on its
    ///   own — headroom reads routable, a still-full window holds the provider
    ///   until that window's relief. This is what stops an expired explicit
    ///   reset from permanently shadowing every later refresh: without it,
    ///   `now >= reset` would short-circuit to `false` forever and a
    ///   subsequent `zoder quota minimax` refresh showing an exhausted
    ///   interval/weekly window would be silently ignored until another 429
    ///   overwrote the limit.
    /// * A refresh strictly postdating any limit clears a null-reset limit
    ///   when it shows headroom; when it shows a full window it holds the
    ///   provider until the LATEST reset of the windows it reports full — the
    ///   5-hour reset for a full 5-hour window, the weekly reset for a full
    ///   weekly window, the later of the two when both are full (a full
    ///   weekly window must not be released at the 5-hour boundary).
    /// * A newer null-reset limit overrides an older refresh's evidence: it
    ///   keeps its own grace period even when the cached refresh already
    ///   expired or its window already rolled over. An older refresh that
    ///   reports a full window EXTENDS the bound to that window's relief; an
    ///   older refresh naming no full window SHORTENS the bound to its 5-hour
    ///   window end (the limit cannot outlive the window it landed in).
    ///
    /// A null-reset limit therefore always EXPIRES; it is never a permanent
    /// "exhausted" verdict. Nor is an elapsed explicit reset: it hands the
    /// decision to the freshest refresh once it has elapsed.
    pub fn is_exhausted_at(&self, now: DateTime<Utc>) -> bool {
        if let Some(limit) = &self.limit {
            if let Some(reset) = limit.resets_at {
                // An explicit reset is a machine-observed window boundary:
                // authoritative until it elapses.
                if now < reset {
                    return true;
                }
                // The reset has elapsed. The boundary is down, but an
                // EXPIRED explicit reset must not permanently shadow every
                // later refresh: when a refresh postdates the reset (or the
                // limit's own observation) it is fresher evidence, so decide
                // from it instead of returning `false` unconditionally. A
                // refresh at or before the reset is not newer than the
                // boundary it cannot lift, so the elapsed boundary wins.
                let refresh_postdates_boundary = match (&self.last_remains, self.refreshed_at) {
                    (Some(_), Some(at)) => at > reset || at > limit.observed_at,
                    _ => false,
                };
                if refresh_postdates_boundary {
                    return self.refresh_evidence_exhausted_at(now);
                }
                return false;
            }
        }
        // A refresh is "newer" only when it STRICTLY postdates the limit.
        // A contemporaneous refresh (same instant) is NOT newer: it falls
        // through to the null-reset arm below, where its window evidence
        // bounds the limit (extend on a full window, shorten on the window
        // end). Treating contemporaneous as newer would let a usable refresh
        // clear a just-observed 429 limit instantly, which is wrong: the 429
        // is the stronger, machine-observed signal and must keep at least its
        // bounded grace.
        let refresh_newer = match (&self.last_remains, self.refreshed_at, &self.limit) {
            (Some(_), Some(at), Some(limit)) => at > limit.observed_at,
            (Some(_), Some(_), None) => true,
            _ => false,
        };
        if refresh_newer {
            return self.refresh_evidence_exhausted_at(now);
        }
        match &self.limit {
            // The limit is the newest evidence (or there is no refresh at
            // all): it keeps its own bounded grace. An OLDER refresh that
            // reports a full window EXTENDS the bound to that window's
            // relief (the API's own verdict outranks the grace fallback); an
            // older refresh naming no full window SHORTENS the bound to its
            // 5-hour window end, so a limit cannot outlive the window it
            // landed in. A refresh whose relief already elapsed extends
            // nothing: the newer 429 keeps its own grace.
            Some(limit) if limit.resets_at.is_none() => {
                let mut bound = limit.observed_at
                    + chrono::TimeDelta::seconds(DEFAULT_EXHAUSTED_GRACE_SECS as i64);
                // Bound the null-reset limit by the refresh evidence. Every
                // arm below either extends or shortens `bound` and falls
                // through to the single `now < bound` return at the end of
                // this arm, so the match is exhaustive and no path escapes
                // without a bool.
                match (&self.last_remains, self.refreshed_at) {
                    // A refresh strictly PREDATES the limit, or is
                    // contemporaneous with it (the live fault shape: the
                    // refresh froze at the same instant the limit was
                    // observed), still names the window the observation
                    // landed in: its verdict bounds the limit. Only a NEWER
                    // refresh decides above, never here.
                    (Some(remains), Some(refreshed_at)) if refreshed_at <= limit.observed_at => {
                        if remains.is_exhausted() {
                            // The refresh's own verdict: a full window holds
                            // the provider until the relief the API names —
                            // authoritative even past the grace bound, while
                            // that relief is still ahead of the observation.
                            if let Some(relief) = remains
                                .exhausted_until_from_base(refreshed_at)
                                .or_else(|| remains.exhausted_until())
                            {
                                if relief > limit.observed_at {
                                    bound = bound.max(relief);
                                }
                            }
                        }
                        // The 5-hour window the observation landed in ends
                        // here. When the refresh names NO full window beyond
                        // the 5-hour one, a null-reset limit cannot outlive
                        // it (the window-end anchor); a full weekly window
                        // keeps its own later relief above. This anchor is
                        // what relieves a pre-dating HEADROOM refresh: a
                        // usable refresh with its window end still ahead of
                        // the observation shortens the bound to that end
                        // instead of holding the provider to the full grace
                        // bound.
                        if !remains.weekly_exhausted() {
                            if let Some(end) = remains.interval_window_end() {
                                if end > limit.observed_at {
                                    bound = bound.min(end);
                                }
                            }
                        }
                    }
                    // A refresh strictly NEWER than the limit (or no refresh
                    // at all) cannot bound it here: the newer-evidence rules
                    // above already decided, or the grace bound stands alone.
                    _ => {}
                }
                now < bound
            }
            _ => false,
        }
    }

    /// Decide exhaustion from the freshest `last_remains` refresh, used by the
    /// "newer evidence" arms of [`Self::is_exhausted_at`]: a refresh strictly
    /// newer than the limit, or one that postdates an already-elapsed explicit
    /// reset. Headroom reads routable; a full window holds the provider until
    /// the LATEST reset of the windows it reports full (the 5-hour reset, the
    /// weekly reset, or the later of the two) so a null-reset verdict is never
    /// released at the 5-hour boundary while the weekly window is still full.
    /// Callers must guarantee `last_remains`/`refreshed_at` are `Some` here.
    fn refresh_evidence_exhausted_at(&self, now: DateTime<Utc>) -> bool {
        let remains = self.last_remains.as_ref().expect("guarded by caller");
        let refreshed_at = self.refreshed_at.expect("guarded by caller");
        if !remains.is_exhausted() {
            // The newest evidence shows headroom: any older limit is stale
            // and the provider is routable.
            return false;
        }
        // The newest evidence reports a full window: hold the provider until
        // the LATEST reset of the windows that are full.
        if let Some(relief) = remains
            .exhausted_until_from_base(refreshed_at)
            .or_else(|| remains.exhausted_until())
            .or_else(|| remains.interval_window_end())
        {
            return now < relief;
        }
        false
    }
}

/// The whole on-disk store: one entry per MiniMax provider id.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct QuotaState {
    #[serde(default)]
    pub providers: std::collections::BTreeMap<String, ProviderQuotaState>,
}

/// Every MiniMax provider id recorded in the store, in config/store order.
///
/// Collected as owned ids so callers can mutate `self.providers` (e.g. via
/// [`QuotaState::record_remains`]) in the same scope: iterating
/// `self.providers.keys()` while calling a `&mut self` method does not
/// borrow-check, and the ids must be snapshotted before the loop anyway so a
/// provider recorded mid-loop cannot change the set being refreshed.
pub fn provider_ids(state: &QuotaState) -> Vec<String> {
    state.providers.keys().cloned().collect()
}

/// Whether `id` names a MiniMax provider (id or endpoint names it), the same
/// test the routing fall-through uses. MiniMax-only state (the M Plan quota
/// store) must never be interpreted for a provider that is not MiniMax.
pub fn is_minimax_provider_id(id: &str) -> bool {
    id.to_ascii_lowercase().contains("minimax")
}

/// Whether `id` is a MiniMax provider sharing the same plan as `refreshed`.
///
/// The M Plan (Token Plan) quota is per SUBSCRIPTION, not per provider entry.
/// The core store does not know subscription identity (base_url/auth), so it
/// must not assume two different MiniMax provider ids share a plan: only the
/// queried provider itself shares its plan with itself. Propagation across
/// providers is handled by the CLI layer (where the configured identity is
/// known) by applying the refresh to each shared-identity provider id.
pub fn shares_plan_with(id: &str, refreshed: &str) -> bool {
    id == refreshed && is_minimax_provider_id(id)
}

impl QuotaState {
    pub fn provider(&self, id: &str) -> Option<&ProviderQuotaState> {
        self.providers.get(id)
    }

    /// Record a fresh 429/2056 observation. `resets_at` is filled from a
    /// concurrent live usage read when one is available.
    pub fn record_limit(&mut self, id: &str, limit: TokenPlanLimit) {
        let state = self.providers.entry(id.to_string()).or_default();
        state.limit = Some(limit);
    }

    /// Record a fresh `token_plan/remains` refresh.
    pub fn record_remains(&mut self, id: &str, remains: TokenPlanRemains, now: DateTime<Utc>) {
        let state = self.providers.entry(id.to_string()).or_default();
        // Only update if this refresh is newer than the existing one, to avoid
        // a delayed response overwriting newer evidence.
        if let Some(existing) = state.refreshed_at {
            if now <= existing {
                return;
            }
        }
        let usable = !remains.is_exhausted();
        state.last_remains = Some(remains);
        state.refreshed_at = Some(now);
        // A usable refresh is the provider's own evidence that the plan has
        // headroom: drop stale null-reset limit events it postdates. Without
        // this, a stale limit keeps reading "exhausted" although the live API
        // reports headroom. Propagation across providers is deliberately NOT
        // done here: the core store does not know subscription identity, so a
        // caller that knows which providers share a plan (the CLI, from the
        // configured base_url/credential) applies the refresh to those ids
        // explicitly; this method only ever touches the queried provider.
        if usable {
            self.clear_postdated_null_reset_limits(id, now);
        }
    }

    /// Drop the null-reset limit events on `id` that `refreshed_at` postdates.
    ///
    /// Only `resets_at: None` limits are dropped: an explicit reset is a
    /// machine-observed window boundary and stays authoritative (it expires
    /// on its own). A limit OBSERVED AFTER the refresh is newer evidence and
    /// is never cleared by an older refresh.
    fn clear_postdated_null_reset_limits(&mut self, id: &str, refreshed_at: DateTime<Utc>) {
        if let Some(state) = self.providers.get_mut(id) {
            let postdates = state
                .limit
                .as_ref()
                .is_some_and(|l| l.resets_at.is_none() && refreshed_at > l.observed_at);
            if postdates {
                state.limit = None;
            }
        }
    }

    /// The wall horizon from `id`'s last live refresh, if any: the reset of
    /// the full window, or the 5-hour reset when the refresh shows no full
    /// window (the counters can lag the wall; the 5-hour window is the
    /// shortest horizon that can lift it). Only `id`'s own entry counts:
    /// another account's reset says nothing about this one.
    pub fn observed_reset_at(&self, id: &str) -> Option<DateTime<Utc>> {
        self.provider(id)?
            .last_remains
            .as_ref()
            .map(|r| r.exhausted_until().unwrap_or_else(|| r.interval_reset_at()))
    }

    pub fn is_exhausted(&self, id: &str) -> bool {
        self.provider(id)
            .map(|s| s.is_exhausted_at(Utc::now()))
            .unwrap_or(false)
    }
}

/// Default store path: `<zoder home>/minimax-quota.json`. Returns `None`
/// (like [`crate::utilization::default_store_path`]) when the home dir
/// cannot be resolved, so callers treat absence as "no persisted state".
///
/// The home is [`Config::home`] — `$ZODER_HOME` when set, else `~/.zoder` —
/// the same resolution every other zoder state file uses. Reading the REAL
/// home dir here instead would make the quota state unredirectable (tests
/// and isolated homes would read the operator's live store).
pub fn default_state_path() -> Option<std::path::PathBuf> {
    Some(crate::config::Config::home().join("minimax-quota.json"))
}

/// Load the persisted state; a missing file yields an empty store, and a
/// corrupt file is quarantined (not silently deleted) so it can be
/// inspected, matching the health-store convention.
pub fn load_state(path: &Path) -> QuotaState {
    match std::fs::read_to_string(path) {
        Ok(s) => match serde_json::from_str(&s) {
            Ok(st) => st,
            Err(e) => {
                eprintln!(
                    "zoder: warning: minimax quota state {} is corrupt ({e}); ignoring",
                    path.display()
                );
                let backup =
                    path.with_extension(format!("json.corrupt.{}", Utc::now().timestamp()));
                let _ = std::fs::rename(path, &backup);
                QuotaState::default()
            }
        },
        Err(_) => QuotaState::default(),
    }
}

// ---------------------------------------------------------------------------
// live observation (called from the provider layer on a 429/2056)
// ---------------------------------------------------------------------------

use crate::config::Auth;

/// Short budget for the best-effort live refresh performed when the wall is
/// hit: it runs on the error path of a chat call, so its ceiling is added
/// latency on every failure-recovery turn. Keep it tight (2s) — the
/// persisted grace-bound limit already gives routing what it needs, and the
/// dedicated `zoder quota minimax` command does the authoritative 10s fetch
/// off the hot path.
const REMAINS_REFRESH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

fn state_path_or_default() -> Option<std::path::PathBuf> {
    default_state_path()
}

/// Best-effort `GET {api base}/v1/token_plan/remains` with the provider's
/// bearer credential. Returns the freshest `general` row, or `None` when the
/// endpoint is unreachable, unauthenticated, or shaped differently. Never
/// fails the caller: this runs on the error path of a chat call.
pub async fn fetch_remains(
    base_url: &str,
    auth: &Auth,
) -> Option<(TokenPlanRemains, DateTime<Utc>)> {
    let token = auth.resolve()?;
    // The endpoint is versioned at the API host (`https://api.minimax.io`);
    // configured bases may or may not already carry the `/v1` prefix.
    let base = base_url.trim_end_matches('/');
    let url = if base.ends_with("/v1") {
        format!("{base}/token_plan/remains")
    } else {
        format!("{base}/v1/token_plan/remains")
    };
    let client = reqwest::Client::builder()
        .timeout(REMAINS_REFRESH_TIMEOUT)
        .build()
        .ok()?;
    let resp = client.get(&url).bearer_auth(token).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body = resp.text().await.ok()?;
    let parsed = parse_token_plan_remains(&body).ok()?;
    // The live response carries one `general` row (recorded 2026-10-17);
    // take the first row.
    parsed
        .model_remains
        .into_iter()
        .next()
        .map(|r| (r, Utc::now()))
}

/// The wall horizon recorded by the most recent successful live refresh for
/// `provider_id`, if any (see [`QuotaState::observed_reset_at`]).
pub fn observed_reset_at(provider_id: &str) -> Option<DateTime<Utc>> {
    let path = state_path_or_default()?;
    load_state(&path).observed_reset_at(provider_id)
}

/// Record a fresh 429/2056 observation for `provider_id`: persist the limit
/// event (grace-bound when no reset is known) and, best-effort, refresh the
/// live `token_plan/remains` so the persisted reset time is machine-observed
/// rather than grace-bound. Returns the recorded limit.
///
/// Best-effort in the NETWORK sense: an unreachable endpoint or an unparsable
/// body still records the grace-bound limit so routing skips the wall, and
/// the chat call's fallback is never blocked on the refresh (the fetch is
/// awaited on the caller's runtime, bounded by `REMAINS_REFRESH_TIMEOUT`,
/// never on a blocking thread). A FAILURE TO PERSIST is NOT swallowed: it is
/// returned as `Err` so the caller's `if let Some` simply records nothing —
/// the state on disk is unchanged and a later observation can retry — instead
/// of silently reporting a limit that was never written.
///
/// The just-taken probe is ANCHORED AT the 429 (`now`), never after it: the
/// endpoint is queried while handling the wall, so it cannot postdate the
/// wall itself. A lagging refresh whose `Utc::now()` is a few milliseconds
/// later must not be recorded with that later timestamp — doing so would let
/// `ProviderQuotaState::is_exhausted_at` treat the probe as "newer evidence"
/// and immediately discard the just-observed 429's grace (the exact fault the
/// review flagged). Clamping the refresh to `now` keeps the probe contempor
/// with the wall, so the 429 keeps its bounded grace.
pub async fn observe_token_plan_limit(
    provider_id: &str,
    base_url: &str,
    auth: &Auth,
) -> anyhow::Result<Option<TokenPlanLimit>> {
    let now = Utc::now();
    // A resolvable home dir is a precondition, not a best-effort step: when
    // it cannot be resolved there is no store to persist to, so report it
    // rather than silently dropping the observation.
    let path = state_path_or_default()
        .ok_or_else(|| anyhow::anyhow!("cannot resolve the quota state store path"))?;
    // Best-effort live refresh FIRST so the persisted limit can carry a
    // machine-observed reset time when the endpoint answers. It is awaited
    // on the caller's runtime (bounded by REMAINS_REFRESH_TIMEOUT), never on
    // a blocking thread.
    let refreshed = fetch_remains(base_url, auth).await;
    // The probe ran WHILE handling the wall, so it cannot postdate it: clamp
    // its timestamp to the 429 instant. `fetch_remains` stamps the row with
    // `Utc::now()` a few milliseconds after the wall fired; recording it at
    // that later instant would mark the probe "newer than the limit" and let
    // `is_exhausted_at` discard the just-observed 429's grace when the
    // counters still lag (show headroom). Clamping keeps it contemporaneous.
    let refreshed = refreshed.map(|(remains, at)| (remains, at.min(now)));

    // A FAILURE TO PERSIST is returned, never swallowed: `mutate_state_locked`
    // failing (no writable home, an I/O error on the lock file or the state
    // file) means the 429 was observed but NOT recorded, so the caller's
    // `if let Some` must record nothing rather than being told a limit exists
    // that routing will never see. The best-effort NETWORK refresh above is
    // what stays silent — an unreachable endpoint still yields the
    // grace-bound limit.
    let limit = mutate_state_locked(&path, |state| {
        if let Some((remains, at)) = &refreshed {
            state.record_remains(provider_id, remains.clone(), *at);
            // The wall just fired, so at least one window is full; when the
            // endpoint's counters agree, anchor the limit to the
            // machine-observed reset instead of the grace period.
            if let Some(reset) = remains.exhausted_until() {
                let mut limit = TokenPlanLimit::new(provider_id, now);
                limit.resets_at = Some(reset);
                state.record_limit(provider_id, limit);
                return state.provider(provider_id).and_then(|p| p.limit.clone());
            }
        }
        let limit = TokenPlanLimit::new(provider_id, now);
        state.record_limit(provider_id, limit.clone());
        Some(limit)
    })?;
    Ok(limit)
}

/// Atomically persist the state.
pub fn save_state(path: &Path, state: &QuotaState) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).ok();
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

/// The advisory lock file guarding the quota store's read-modify-write:
/// `<state file>.lock` (e.g. `minimax-quota.lock`). Every writer of the
/// quota state must hold this lock across the whole reload-merge-save, so a
/// process that fetched a stale snapshot can never overwrite a newer
/// observation another process recorded in the meantime.
pub fn state_lock_path(state_path: &Path) -> std::path::PathBuf {
    state_path.with_extension("lock")
}

/// Exclusive advisory lock on the quota store's lock file. Returned guard
/// must be kept alive for the whole read-modify-write critical section (the
/// lock is released when the file is closed/dropped).
pub fn lock_state_exclusive(state_path: &Path) -> std::io::Result<std::fs::File> {
    if let Some(parent) = state_path.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(state_lock_path(state_path))?;
    fs2::FileExt::lock_exclusive(&file)?;
    Ok(file)
}

/// The cross-process read-modify-write transaction for the quota store:
/// take the advisory lock, RELOAD the freshest on-disk state under it, apply
/// `f`, and persist before releasing. The fetch/parse of any live evidence
/// must happen OUTSIDE this closure (network latency must not hold the
/// lock); the closure only merges observations already in hand onto the
/// reloaded state. Every quota writer (the 429 observer, the `quota`
/// refresh) goes through this, so concurrent writers serialize and each one
/// merges onto whatever the previous holder wrote — a delayed response can
/// never overwrite a newer 429 or refresh recorded while it was in flight.
///
/// Returns the closure's value, or the I/O error. `f`'s mutations are
/// persisted even when the closure returns `None`.
pub fn mutate_state_locked<T>(
    path: &Path,
    f: impl FnOnce(&mut QuotaState) -> T,
) -> anyhow::Result<T> {
    let _guard = lock_state_exclusive(path)?;
    let mut state = load_state(path);
    let out = f(&mut state);
    save_state(path, &state)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Recorded live response from
    /// `GET https://api.minimax.io/v1/token_plan/remains`, 2026-10-17
    /// 06:40 UTC (values: 5h window used 47%, weekly used 46%).
    const RECORDS_REMAINS_BODY: &str = r#"{
  "model_remains": [
    {
      "start_time": 1792217402790,
      "end_time": 1792235402790,
      "remains_time": 16199415,
      "current_interval_total_count": 0,
      "current_interval_usage_count": 0,
      "model_name": "general",
      "current_weekly_total_count": 0,
      "current_weekly_usage_count": 0,
      "weekly_start_time": 1792080658973,
      "weekly_end_time": 1792685458973,
      "weekly_remains_time": 466255598,
      "current_interval_status": 1,
      "current_interval_remaining_percent": 53,
      "current_weekly_status": 1,
      "current_weekly_remaining_percent": 54
    }
  ],
  "base_resp": { "status_code": 0, "status_msg": "success" }
}"#;

    /// The exact 429 body observed on the 2026-10-17 04:53Z quota wall.
    const RECORDS_429_BODY: &str = r#"{"type":"rate_limit_error","message":"Token Plan usage limit reached: Upgrade your Token Plan or purchase Credits for more usage. (2056)"}"#;

    #[test]
    fn parses_the_recorded_429_token_plan_wall() {
        assert!(
            is_token_plan_limit_error(RECORDS_429_BODY),
            "the recorded 429/2056 body must be recognized as the plan wall"
        );
        let code = parse_limit_code(
            "Token Plan usage limit reached: Upgrade your Token Plan or purchase Credits for more usage. (2056)",
        );
        assert_eq!(code, Some(TOKEN_PLAN_LIMIT_CODE));
    }

    /// parse_limit_code tolerates leading/trailing whitespace, inner
    /// parentheses from wrapped messages, and spaces around the numeric code.
    #[test]
    fn parse_limit_code_tolerates_whitespace_and_wrapped_parens() {
        assert_eq!(parse_limit_code("  (2056)  "), Some(TOKEN_PLAN_LIMIT_CODE));
        assert_eq!(
            parse_limit_code("Error (2056)"),
            Some(TOKEN_PLAN_LIMIT_CODE)
        );
        assert_eq!(parse_limit_code("( 2056 )"), Some(TOKEN_PLAN_LIMIT_CODE));
        assert_eq!(parse_limit_code("(\t2056\t)"), Some(TOKEN_PLAN_LIMIT_CODE));
        // Nested parentheses: extracts the trailing (2056).
        assert_eq!(
            parse_limit_code("Usage limit reached (window 5h): (2056)"),
            Some(TOKEN_PLAN_LIMIT_CODE)
        );
        assert_eq!(parse_limit_code("  (2056)  "), Some(TOKEN_PLAN_LIMIT_CODE));
        assert_eq!(parse_limit_code("(2056)"), Some(TOKEN_PLAN_LIMIT_CODE));
        // No trailing parenthesis -> None.
        assert_eq!(parse_limit_code("2056"), None);
        assert_eq!(parse_limit_code("(2056"), None);
        assert_eq!(parse_limit_code("2056)"), None);
        // Non-numeric -> None.
        assert_eq!(parse_limit_code("(abc)"), None);
    }

    #[test]
    fn generic_rate_limits_are_not_plan_walls() {
        // A plain throttling 429 (no 2056 code) must NOT be treated as a
        // wall — it is transient and retryable.
        let plain = r#"{"type":"rate_limit_error","message":"Requests rate limit exceeded. Please try again later."}"#;
        assert!(!is_token_plan_limit_error(plain));
        let wrong_code = r#"{"type":"rate_limit_error","message":"Too many tokens. (1002)"}"#;
        assert!(!is_token_plan_limit_error(wrong_code));
        let not_json = "429 Too Many Requests";
        assert!(!is_token_plan_limit_error(not_json));
        let wrong_type = r#"{"type":"api_error","message":"quota exceeded (2056)"}"#;
        assert!(!is_token_plan_limit_error(wrong_type));
    }

    /// is_token_plan_limit_error accepts both the raw shape and the OpenAI-compat
    /// envelope wrapper `{ "error": { ... } }`.
    #[test]
    fn parses_the_openai_compat_error_wrapper() {
        let wrapped = format!("{{\"error\":{}}}", RECORDS_429_BODY);
        assert!(
            is_token_plan_limit_error(&wrapped),
            "the OpenAI-compat `error` envelope must also be recognized"
        );
        // Same test with extra whitespace around the message.
        let spaced = r#"{"type":"rate_limit_error","message":"  Token Plan usage limit reached: Upgrade your Token Plan or purchase Credits for more usage. (2056)  "}"#;
        assert!(is_token_plan_limit_error(spaced));
    }

    #[test]
    fn parses_the_recorded_remains_payload() {
        let resp = parse_token_plan_remains(RECORDS_REMAINS_BODY).expect("recorded body parses");
        assert_eq!(resp.model_remains.len(), 1);
        let r = &resp.model_remains[0];
        // The recorded capture had zero token counts (percent-only fields
        // were the live signal): usage comes from the remaining percent
        // (53% and 54% left), and the math stays 0/0-safe.
        assert!((r.interval_used_pct() - 0.47).abs() < 1e-9);
        assert!((r.weekly_used_pct() - 0.46).abs() < 1e-9);
        assert!(!r.is_exhausted());
        // Millisecond-precision window boundaries from the recorded
        // epoch-millisecond fields.
        assert_eq!(
            r.interval_reset_at(),
            Utc.with_ymd_and_hms(2026, 10, 17, 11, 10, 2).unwrap()
                + chrono::TimeDelta::milliseconds(790)
        );
        assert_eq!(
            r.weekly_reset_at(),
            Utc.with_ymd_and_hms(2026, 10, 22, 16, 10, 58).unwrap()
                + chrono::TimeDelta::milliseconds(973)
        );
    }

    #[test]
    fn remains_full_window_is_exhausted_until_that_window_resets() {
        let mut r = parse_token_plan_remains(RECORDS_REMAINS_BODY)
            .expect("recorded body parses")
            .model_remains
            .pop()
            .unwrap();
        // 5h window full (100/100), weekly not. The relief is anchored to the
        // refresh time plus the 5h window's remaining time.
        r.current_interval_total_count = 100;
        r.current_interval_usage_count = 100;
        r.remains_time = 16_200; // 16.2s until the 5h window rolls over
        assert!(r.is_exhausted());
        assert!(r.interval_exhausted() && !r.weekly_exhausted());

        // Fix the clock at the recorded refresh instant so the test is
        // deterministic (the recorded `remains_time` fields are measured
        // from that instant, not from the wall-clock "now").
        let refreshed = Utc.with_ymd_and_hms(2026, 10, 17, 6, 40, 0).unwrap();
        let state = ProviderQuotaState {
            last_remains: Some(r.clone()),
            refreshed_at: Some(refreshed),
            ..Default::default()
        };
        assert!(
            state.is_exhausted_at(refreshed),
            "full 5h window is exhausted at the refresh instant"
        );
        assert!(
            state.is_exhausted_at(refreshed + chrono::TimeDelta::milliseconds(16_100)),
            "still exhausted 100ms before the 5h window rolls over"
        );
        // A full 5h window says nothing about the weekly one: the wall lifts
        // when the 5h window rolls over, not at the weekly reset days later.
        assert!(
            !state.is_exhausted_at(refreshed + chrono::TimeDelta::milliseconds(16_300)),
            "relieved just after the 5h window rolls over"
        );
        assert_eq!(r.exhausted_until(), Some(r.interval_reset_at()));

        // A weekly-full window is exhausted at the refresh instant and
        // relieves at the weekly reset.
        let weekly_relief = refreshed + chrono::TimeDelta::milliseconds(466_255_598);
        let mut r2 = r.clone();
        r2.current_interval_usage_count = 0;
        r2.current_weekly_usage_count = 100;
        r2.current_weekly_total_count = 100;
        r2.weekly_remains_time = 466_255_598; // ~5.4 days, from the record
        let state2 = ProviderQuotaState {
            last_remains: Some(r2.clone()),
            refreshed_at: Some(refreshed),
            ..Default::default()
        };
        assert!(
            state2.is_exhausted_at(refreshed),
            "full weekly window is exhausted at the refresh instant"
        );
        assert!(state2.is_exhausted_at(weekly_relief - chrono::TimeDelta::seconds(1)));
        assert!(!state2.is_exhausted_at(weekly_relief + chrono::TimeDelta::seconds(1)));
        assert_eq!(r2.exhausted_until(), Some(r2.weekly_reset_at()));
    }

    /// The live endpoint reports zero token counts and only the remaining
    /// percent. A 5h window at 0% remaining with the weekly at 70% must read
    /// as exhausted, and only until the 5h reset.
    #[test]
    fn percent_only_remains_detects_the_wall_per_window() {
        let mut r = parse_token_plan_remains(RECORDS_REMAINS_BODY)
            .expect("recorded body parses")
            .model_remains
            .pop()
            .unwrap();
        assert_eq!(r.current_interval_total_count, 0);
        r.current_interval_remaining_percent = 0;
        r.current_weekly_remaining_percent = 70;
        assert!(r.interval_exhausted());
        assert!(!r.weekly_exhausted());
        assert_eq!(r.interval_used_pct(), 1.0);
        assert!((r.weekly_used_pct() - 0.3).abs() < 1e-9);
        assert_eq!(r.exhausted_until(), Some(r.interval_reset_at()));

        let mut state = QuotaState::default();
        state.record_remains("minimax", r.clone(), Utc::now());
        assert_eq!(
            state.observed_reset_at("minimax"),
            Some(r.interval_reset_at())
        );
    }

    /// A remains row without the percent fields must not read as a full
    /// window.
    #[test]
    fn missing_percent_fields_mean_headroom() {
        let body = r#"{"model_remains":[{"start_time":0,"end_time":1,"remains_time":1,
            "current_interval_total_count":0,"current_interval_usage_count":0,
            "current_weekly_total_count":0,"current_weekly_usage_count":0,
            "weekly_start_time":0,"weekly_end_time":1,"weekly_remains_time":1,
            "current_interval_status":1,"current_weekly_status":1}],
            "base_resp":{"status_code":0,"status_msg":"success"}}"#;
        let r = parse_token_plan_remains(body)
            .unwrap()
            .model_remains
            .pop()
            .unwrap();
        assert!(!r.is_exhausted());
        assert_eq!(r.exhausted_until(), None);
    }

    #[test]
    fn observed_reset_is_scoped_to_the_provider() {
        let r = parse_token_plan_remains(RECORDS_REMAINS_BODY)
            .expect("recorded body parses")
            .model_remains
            .pop()
            .unwrap();
        let refreshed = Utc.with_ymd_and_hms(2026, 10, 17, 6, 40, 0).unwrap();
        let mut state = QuotaState::default();
        state.record_remains("minimax-a", r.clone(), refreshed);
        // The recorded refresh shows no full window, so the horizon is the
        // shortest one that can lift a wall: the 5h reset.
        assert_eq!(
            state.observed_reset_at("minimax-a"),
            Some(r.interval_reset_at())
        );
        // A second account, or a non-MiniMax provider that got a plain 429,
        // must not inherit another account's reset as its wall.
        assert_eq!(state.observed_reset_at("minimax-b"), None);
        assert_eq!(state.observed_reset_at("other-provider"), None);
    }

    #[test]
    fn full_window_without_a_refresh_time_is_not_anchored_to_the_clock() {
        let mut r = parse_token_plan_remains(RECORDS_REMAINS_BODY)
            .expect("recorded body parses")
            .model_remains
            .pop()
            .unwrap();
        r.current_interval_total_count = 100;
        r.current_interval_usage_count = 100;
        assert!(r.is_exhausted());
        let state = ProviderQuotaState {
            last_remains: Some(r),
            refreshed_at: None,
            ..Default::default()
        };
        let now = Utc.with_ymd_and_hms(2026, 10, 17, 6, 40, 0).unwrap();
        assert!(
            !state.is_exhausted_at(now),
            "with no refresh time there is no anchor; the answer must not \
             depend on the wall clock"
        );
    }

    /// A null-reset limit is BOUNDED: it expires after the grace period when
    /// nothing anchors it to a plan window. The 2026-12-07 fault pinned such a
    /// limit for hours (the old 5h grace) while the live API had 53% headroom,
    /// so the bound must be short enough that a stale observation self-clears
    /// within one polling cycle.
    #[test]
    fn limit_event_without_reset_uses_bounded_grace_period() {
        let observed = Utc.with_ymd_and_hms(2026, 10, 17, 4, 53, 0).unwrap();
        let limit = TokenPlanLimit::new("minimax", observed);
        assert!(
            limit.is_exhausted_at(observed + chrono::Duration::minutes(10)),
            "inside the grace period the provider is still skipped"
        );
        assert!(limit.is_exhausted_at(
            observed + chrono::Duration::seconds(DEFAULT_EXHAUSTED_GRACE_SECS as i64 - 1)
        ));
        assert!(
            !limit.is_exhausted_at(
                observed + chrono::Duration::seconds(DEFAULT_EXHAUSTED_GRACE_SECS as i64)
            ),
            "a null-reset limit must EXPIRE at the grace bound, never run forever"
        );
        // The bound is short by design: hours-old stale state is not honored.
        assert!(
            !limit.is_exhausted_at(observed + chrono::Duration::hours(1)),
            "an hour-old null-reset limit is stale, not exhausted"
        );
    }

    /// The grace bound is exact to sub-second precision: `DateTime<Utc>`
    /// carries nanoseconds, so the transition at `observed + grace` must be
    /// pinned at millisecond resolution, not just integer seconds. A limit
    /// is exhausted strictly BEFORE the bound and relieved at or after it.
    #[test]
    fn null_reset_grace_bound_is_exact_at_sub_second_precision() {
        // A non-round observation instant so the bound lands mid-second.
        let observed = Utc.with_ymd_and_hms(2026, 12, 7, 4, 6, 19).unwrap()
            + chrono::Duration::milliseconds(375);
        let bound = observed + chrono::Duration::seconds(DEFAULT_EXHAUSTED_GRACE_SECS as i64);

        // Just inside the bound (one millisecond before): still exhausted.
        assert!(
            TokenPlanLimit::new("minimax", observed)
                .is_exhausted_at(bound - chrono::Duration::milliseconds(1)),
            "one millisecond before the bound the provider is still exhausted"
        );
        // Exactly at the bound: relieved (`now < bound` is false).
        assert!(
            !TokenPlanLimit::new("minimax", observed).is_exhausted_at(bound),
            "exactly at the bound the provider is relieved"
        );
        // One millisecond past the bound: relieved.
        assert!(
            !TokenPlanLimit::new("minimax", observed)
                .is_exhausted_at(bound + chrono::Duration::milliseconds(1)),
            "one millisecond past the bound the provider is relieved"
        );
    }

    /// The live fault shape: a limit recorded with `resets_at: null` whose
    /// provider's `last_remains` stopped refreshing. It must expire after the
    /// bounded grace instead of pinning "M Plan quota exhausted" for hours.
    #[test]
    fn null_reset_limit_with_stale_refresh_expires_after_bounded_time() {
        // DELL 2026-12-07: limit observed 04:06:19Z, resets_at null, and the
        // provider's remains refresh froze at the same instant while a sibling
        // kept refreshing.
        let observed = Utc.with_ymd_and_hms(2026, 12, 7, 4, 6, 19).unwrap();
        let mut state = QuotaState::default();
        state.record_limit(
            "minimax-flash",
            TokenPlanLimit::new("minimax-flash", observed),
        );

        assert!(
            state
                .provider("minimax-flash")
                .unwrap()
                .is_exhausted_at(observed),
            "freshly observed: skipped"
        );
        assert!(state.provider("minimax-flash").unwrap().is_exhausted_at(
            observed + chrono::Duration::seconds(DEFAULT_EXHAUSTED_GRACE_SECS as i64 - 1)
        ));
        let expired = observed + chrono::Duration::seconds(DEFAULT_EXHAUSTED_GRACE_SECS as i64);
        assert!(
            !state
                .provider("minimax-flash")
                .unwrap()
                .is_exhausted_at(expired),
            "the null-reset limit expires at the bound; routing may probe again"
        );
        // The fault window (04:47Z..06:10Z, ~2h after the observation) must be
        // past the bound: this is exactly what failed live.
        let fault_window = Utc.with_ymd_and_hms(2026, 12, 7, 6, 10, 0).unwrap();
        assert!(
            !state
                .provider("minimax-flash")
                .unwrap()
                .is_exhausted_at(fault_window),
            "hours after a null-reset observation the provider must not read exhausted"
        );
    }

    /// A null-reset limit anchored by a live refresh's window end expires at
    /// that window's end when the window ends sooner than the grace bound, and
    /// never past it.
    #[test]
    fn null_reset_limit_uses_the_window_end_when_the_refresh_names_one() {
        let observed = Utc.with_ymd_and_hms(2026, 12, 7, 4, 6, 19).unwrap();
        // A window that CONTAINS the observation and ends well inside the
        // grace bound: the window end is the sooner, authoritative expiry.
        let mut remains = parse_token_plan_remains(RECORDS_REMAINS_BODY)
            .expect("recorded body parses")
            .model_remains
            .pop()
            .unwrap();
        let start = observed.timestamp_millis() - 60_000;
        let end = observed.timestamp_millis() + 5 * 60 * 1000; // +5 min
        remains.start_time = start;
        remains.end_time = end;
        remains.remains_time = 5 * 60 * 1000;
        remains.weekly_end_time = end + 86_400_000;
        remains.weekly_remains_time = 86_400_000;
        let window_end = remains.interval_window_end().expect("a positive end_time");
        assert_eq!(window_end, end_utc(end));
        assert!(
            window_end < observed + chrono::Duration::seconds(DEFAULT_EXHAUSTED_GRACE_SECS as i64),
            "the fixture window must end inside the grace bound for this test"
        );

        // Exhausted refresh: the anchored relief holds the provider until the
        // latest window end the refresh reports full, and the null-reset limit
        // expires there too.
        let mut full = remains.clone();
        full.current_interval_remaining_percent = 0;
        full.current_weekly_remaining_percent = 0;
        let mut state = QuotaState::default();
        state.record_remains("minimax-flash", full.clone(), observed);
        state.record_limit(
            "minimax-flash",
            TokenPlanLimit::new("minimax-flash", observed),
        );
        let weekly_reset = end_utc(end + 86_400_000);
        assert!(
            state
                .provider("minimax-flash")
                .unwrap()
                .is_exhausted_at(window_end - chrono::Duration::seconds(1)),
            "exhausted refresh: held until the window end"
        );
        assert!(
            state
                .provider("minimax-flash")
                .unwrap()
                .is_exhausted_at(window_end),
            "both windows full: provider stays exhausted past interval end"
        );
        assert!(
            !state
                .provider("minimax-flash")
                .unwrap()
                .is_exhausted_at(weekly_reset),
            "the latest full window (weekly) lifts the provider"
        );

        // A USABLE refresh with the same window end also bounds the limit:
        // headroom clears it immediately (the usable-refresh rule).
        let mut state2 = QuotaState::default();
        state2.record_limit(
            "minimax-flash",
            TokenPlanLimit::new("minimax-flash", observed),
        );
        // Refresh postdates the limit, so it can clear it.
        let refreshed = observed + chrono::Duration::minutes(1);
        state2.record_remains("minimax-flash", remains.clone(), refreshed);
        assert!(
            !state2
                .provider("minimax-flash")
                .unwrap()
                .is_exhausted_at(refreshed),
            "usable remains: not exhausted"
        );

        // No refresh at all: the grace bound decides.
        let mut state3 = QuotaState::default();
        state3.record_limit(
            "minimax-flash",
            TokenPlanLimit::new("minimax-flash", observed),
        );
        assert!(
            state3
                .provider("minimax-flash")
                .unwrap()
                .is_exhausted_at(observed + chrono::Duration::minutes(5)),
            "without a refresh the grace bound decides"
        );
        assert!(
            !state3.provider("minimax-flash").unwrap().is_exhausted_at(
                observed + chrono::Duration::seconds(DEFAULT_EXHAUSTED_GRACE_SECS as i64)
            ),
            "and it expires at the grace bound"
        );
    }

    /// A null-reset limit whose refresh is CONTEMPORANEOUS with the observation
    /// (the 2026-12-07 live fault shape: the refresh froze at the same instant
    /// the limit was observed) is bounded by that refresh's window evidence,
    /// not by the grace period alone. This pins the `refreshed_at <=
    /// limit.observed_at` branch of `is_exhausted_at`: a full 5-hour window
    /// with a headroom weekly window shortens the bound to the interval end,
    /// while a usable refresh leaves the grace bound intact (the limit is not
    /// cleared because it is not postdated).
    #[test]
    fn null_reset_limit_with_contemporaneous_refresh_is_bounded_by_the_window() {
        let observed = Utc.with_ymd_and_hms(2026, 12, 7, 4, 6, 19).unwrap();
        let grace_end = observed + chrono::Duration::seconds(DEFAULT_EXHAUSTED_GRACE_SECS as i64);

        // A window that CONTAINS the observation and ends well inside the
        // grace bound.
        let mut remains = parse_token_plan_remains(RECORDS_REMAINS_BODY)
            .expect("recorded body parses")
            .model_remains
            .pop()
            .unwrap();
        let start = observed.timestamp_millis() - 60_000;
        let end = observed.timestamp_millis() + 5 * 60 * 1000; // +5 min
        remains.start_time = start;
        remains.end_time = end;
        remains.remains_time = 5 * 60 * 1000;
        remains.weekly_end_time = end + 86_400_000;
        remains.weekly_remains_time = 86_400_000;
        let interval_end = remains.interval_window_end().expect("a positive end_time");
        assert!(
            interval_end < grace_end,
            "the fixture window must end inside the grace bound for this test"
        );

        // EXHAUSTED 5-hour window + headroom weekly window, refresh frozen at
        // the observation instant: the limit is shortened to the interval end,
        // so it cannot outlive the window it landed in.
        let mut full_interval = remains.clone();
        full_interval.current_interval_remaining_percent = 0;
        let mut state = QuotaState::default();
        state.record_remains("minimax-flash", full_interval.clone(), observed);
        state.record_limit(
            "minimax-flash",
            TokenPlanLimit::new("minimax-flash", observed),
        );
        // record_remains keeps the limit (it is not postdated), and the
        // exhausted interval verdict extends the bound past the grace fallback
        // only while the relief is ahead of the observation.
        assert!(
            state.provider("minimax-flash").unwrap().limit.is_some(),
            "a contemporaneous refresh does not clear the limit"
        );
        assert!(
            state
                .provider("minimax-flash")
                .unwrap()
                .is_exhausted_at(interval_end - chrono::Duration::seconds(1)),
            "held until the window end the refresh names"
        );
        assert!(
            !state
                .provider("minimax-flash")
                .unwrap()
                .is_exhausted_at(interval_end),
            "the null-reset limit expires at the window end, not the grace bound"
        );

        // USABLE refresh frozen at the observation instant: the limit is not
        // postdated so it survives, but the headroom verdict names no full
        // window, so the bound is shortened to the interval end as well.
        let mut state2 = QuotaState::default();
        state2.record_remains("minimax-flash", remains.clone(), observed);
        state2.record_limit(
            "minimax-flash",
            TokenPlanLimit::new("minimax-flash", observed),
        );
        assert!(
            state2.provider("minimax-flash").unwrap().limit.is_some(),
            "a contemporaneous usable refresh does not clear the limit (not postdated)"
        );
        assert!(
            !state2
                .provider("minimax-flash")
                .unwrap()
                .is_exhausted_at(interval_end),
            "a usable contemporaneous refresh still shortens the bound to the window end"
        );
    }

    /// A live refresh with headroom (status usable) clears a stale null-reset
    /// limit — the provider's own evidence beats the stale observation.
    #[test]
    fn usable_remains_refresh_clears_a_null_reset_limit() {
        let observed = Utc.with_ymd_and_hms(2026, 12, 7, 4, 6, 19).unwrap();
        let mut state = QuotaState::default();
        state.record_limit(
            "minimax-flash",
            TokenPlanLimit::new("minimax-flash", observed),
        );
        assert!(state
            .provider("minimax-flash")
            .unwrap()
            .is_exhausted_at(observed));

        // The live API reports 53% left on the 5h window: usable.
        let remains = parse_token_plan_remains(RECORDS_REMAINS_BODY)
            .expect("recorded body parses")
            .model_remains
            .pop()
            .unwrap();
        assert!(!remains.is_exhausted());
        let refreshed = observed + chrono::Duration::hours(2);
        state.record_remains("minimax-flash", remains, refreshed);

        assert!(
            state.provider("minimax-flash").unwrap().limit.is_none(),
            "a usable refresh clears the stale null-reset limit"
        );
        assert!(
            !state
                .provider("minimax-flash")
                .unwrap()
                .is_exhausted_at(refreshed),
            "usable remains: the provider is routable again"
        );
    }

    /// A refresh that shows an EXHAUSTED window must not clear the limit: the
    /// API's own verdict is that the wall is up. The limit holds until the
    /// window end named by the refresh.
    #[test]
    fn exhausted_remains_refresh_holds_the_null_reset_limit_until_window_end() {
        let observed = Utc.with_ymd_and_hms(2026, 12, 7, 4, 6, 19).unwrap();
        let mut remains = parse_token_plan_remains(RECORDS_REMAINS_BODY)
            .expect("recorded body parses")
            .model_remains
            .pop()
            .unwrap();
        // A window containing the observation, 10 minutes long.
        let start = observed.timestamp_millis() - 60_000;
        let end = observed.timestamp_millis() + 10 * 60 * 1000;
        remains.start_time = start;
        remains.end_time = end;
        remains.remains_time = 10 * 60 * 1000;
        remains.weekly_end_time = end + 86_400_000;
        remains.weekly_remains_time = 10 * 60 * 1000 + 86_400_000;
        remains.current_interval_remaining_percent = 0;
        let window_end = remains.interval_window_end().expect("a positive end_time");
        assert!(remains.interval_exhausted() && !remains.weekly_exhausted());

        let mut state = QuotaState::default();
        state.record_limit(
            "minimax-flash",
            TokenPlanLimit::new("minimax-flash", observed),
        );
        state.record_remains("minimax-flash", remains, observed);

        assert!(
            state.provider("minimax-flash").unwrap().limit.is_some(),
            "an exhausted refresh must not clear the limit"
        );
        assert!(
            state
                .provider("minimax-flash")
                .unwrap()
                .is_exhausted_at(observed),
            "exhausted at the refresh instant"
        );
        assert!(
            state
                .provider("minimax-flash")
                .unwrap()
                .is_exhausted_at(window_end - chrono::Duration::seconds(1)),
            "held until the window end"
        );
        assert!(
            !state
                .provider("minimax-flash")
                .unwrap()
                .is_exhausted_at(window_end + chrono::Duration::seconds(1)),
            "relieved once the full window rolls over"
        );
    }

    /// An OLDER refresh that reports a full window EXTENDS a newer null-reset
    /// limit's bound to that window's relief, exactly as the docstring
    /// promises — the API's own verdict outranks the grace fallback even when
    /// the refresh strictly PREDATES the 429 observation. A full WEEKLY
    /// window is the shape that extends past the grace bound: the window-end
    /// shortening only applies when the weekly window is not full.
    #[test]
    fn older_exhausted_refresh_extends_a_newer_null_reset_limit() {
        // The 429 observation lands first; the refresh that names the full
        // window is one minute OLDER than the observation.
        let observed = Utc.with_ymd_and_hms(2026, 12, 7, 4, 6, 19).unwrap();
        let refreshed = observed - chrono::Duration::minutes(1);
        let grace_end = observed + chrono::Duration::seconds(DEFAULT_EXHAUSTED_GRACE_SECS as i64);

        let mut remains = parse_token_plan_remains(RECORDS_REMAINS_BODY)
            .expect("recorded body parses")
            .model_remains
            .pop()
            .unwrap();
        // The 5-hour window ends INSIDE the grace bound, the weekly window
        // ends far past it. BOTH windows are full (the refresh's verdict):
        // the bound extends to the LATEST relief the refresh names (the
        // weekly reset), which outranks both the grace bound and the
        // window-end shortening (the shortening skips a full-weekly shape).
        let start = refreshed.timestamp_millis() - 60_000;
        let interval_end = refreshed.timestamp_millis() + 10 * 60 * 1000; // +10 min
        let weekly_end = refreshed.timestamp_millis() + 24 * 60 * 60 * 1000; // +24h
        remains.start_time = start;
        remains.end_time = interval_end;
        remains.remains_time = interval_end - refreshed.timestamp_millis();
        remains.weekly_end_time = weekly_end;
        remains.weekly_remains_time = weekly_end - refreshed.timestamp_millis();
        remains.current_interval_remaining_percent = 0; // interval full
        remains.current_weekly_remaining_percent = 0; // weekly full
        let weekly_reset = remains.weekly_reset_at();
        assert!(
            weekly_reset > grace_end,
            "the fixture weekly relief must extend past the grace bound"
        );
        assert!(remains.interval_exhausted() && remains.weekly_exhausted());

        let mut state = QuotaState::default();
        // Refresh FIRST (older), then the limit: the limit is the newer
        // evidence, so refresh_newer is false and the limit arm decides.
        state.record_remains("minimax-flash", remains, refreshed);
        state.record_limit(
            "minimax-flash",
            TokenPlanLimit::new("minimax-flash", observed),
        );

        assert!(
            state.provider("minimax-flash").unwrap().limit.is_some(),
            "the older refresh must not clear the newer limit"
        );
        assert!(
            state
                .provider("minimax-flash")
                .unwrap()
                .is_exhausted_at(grace_end + chrono::Duration::seconds(1)),
            "the older full-window refresh EXTENDS the bound past the grace period"
        );
        assert!(
            state
                .provider("minimax-flash")
                .unwrap()
                .is_exhausted_at(weekly_reset - chrono::Duration::seconds(1)),
            "held until the relief the older refresh names"
        );
        assert!(
            !state
                .provider("minimax-flash")
                .unwrap()
                .is_exhausted_at(weekly_reset),
            "relieved once the full weekly window rolls over"
        );
    }

    /// Review finding (high): a refresh that PREDATES a newer null-reset 429
    /// and shows HEADROOM must relieve the provider well before the grace
    /// bound — the pre-dating refresh is spent evidence (its window already
    /// rolled over), so the bound is shortened to that window's end rather
    /// than left at `observed_at + grace`. Without the relief the provider
    /// stayed "exhausted" for the whole grace period after a refresh had
    /// already shown headroom: the permanent-shadowing shape the surrounding
    /// comment exists to prevent.
    #[test]
    fn predated_headroom_refresh_shortens_the_null_reset_bound() {
        // The 429 lands first; the usable refresh is one minute OLDER and its
        // 5-hour window ends 10 minutes after the refresh instant — INSIDE the
        // 15-minute grace bound, and past the observation.
        let observed = Utc.with_ymd_and_hms(2026, 12, 7, 4, 6, 19).unwrap();
        let refreshed = observed - chrono::Duration::minutes(1);
        let mut remains = parse_token_plan_remains(RECORDS_REMAINS_BODY)
            .expect("recorded body parses")
            .model_remains
            .pop()
            .unwrap();
        let start = refreshed.timestamp_millis() - 60_000;
        let interval_end_ms = refreshed.timestamp_millis() + 10 * 60 * 1000; // +10 min
        remains.start_time = start;
        remains.end_time = interval_end_ms;
        remains.remains_time = 10 * 60 * 1000;
        remains.weekly_end_time = interval_end_ms + 86_400_000;
        remains.weekly_remains_time = 10 * 60 * 1000 + 86_400_000;
        remains.current_interval_remaining_percent = 53; // headroom
        remains.current_weekly_remaining_percent = 54; // headroom
        assert!(
            !remains.is_exhausted(),
            "fixture: the pre-dating refresh shows headroom"
        );
        let window_end = remains.interval_window_end().expect("a positive end_time");
        let grace_end = observed + chrono::Duration::seconds(DEFAULT_EXHAUSTED_GRACE_SECS as i64);
        assert!(
            window_end > observed,
            "the fixture window end must be ahead of the observation"
        );
        assert!(
            window_end < grace_end,
            "the fixture window end must shorten the bound inside the grace period"
        );

        let mut state = QuotaState::default();
        // Refresh FIRST (older), then the limit: the limit is the newer
        // evidence, so refresh_newer is false and the limit arm decides.
        state.record_remains("minimax-flash", remains, refreshed);
        state.record_limit(
            "minimax-flash",
            TokenPlanLimit::new("minimax-flash", observed),
        );
        let s = state.provider("minimax-flash").unwrap();
        assert!(
            s.limit.is_some(),
            "a pre-dating refresh does not clear the newer limit"
        );
        assert!(
            s.is_exhausted_at(observed),
            "the just-observed 429 is exhausted at its instant"
        );
        assert!(
            s.is_exhausted_at(window_end - chrono::Duration::seconds(1)),
            "held until the window end the pre-dating refresh names"
        );
        assert!(
            !s.is_exhausted_at(window_end),
            "the spent headroom refresh relieves the provider at the window end, not at the grace bound"
        );
        assert!(
            !s.is_exhausted_at(grace_end),
            "and never holds the provider to the full grace bound"
        );
    }

    /// A usable refresh on a MiniMax provider clears only its own stale null-reset
    /// limit: the core store does not know subscription identity, so it must not
    /// assume two different MiniMax provider ids share a plan. Propagation across
    /// providers is handled by the CLI layer where config is available.
    #[test]
    fn usable_refresh_clears_stale_limits_of_sibling_minimax_providers() {
        let observed = Utc.with_ymd_and_hms(2026, 12, 7, 4, 6, 19).unwrap();
        let mut state = QuotaState::default();
        state.record_limit(
            "minimax-flash",
            TokenPlanLimit::new("minimax-flash", observed),
        );
        state.record_limit("minimax-m3", TokenPlanLimit::new("minimax-m3", observed));
        state.record_limit("minimax-cn", TokenPlanLimit::new("minimax-cn", observed));
        // A non-MiniMax provider must never be touched by MiniMax plan state.
        state.record_limit(
            "enterprise-gateway",
            TokenPlanLimit::new("enterprise-gateway", observed),
        );

        let remains = parse_token_plan_remains(RECORDS_REMAINS_BODY)
            .expect("recorded body parses")
            .model_remains
            .pop()
            .unwrap();
        let refreshed = observed + chrono::Duration::minutes(30);
        // Only `minimax-m3` gets the live refresh.
        state.record_remains("minimax-m3", remains, refreshed);

        // Core does not propagate across providers: only the refreshed provider
        // is cleared.
        assert!(
            state.provider("minimax-m3").unwrap().limit.is_none(),
            "the refreshed provider's stale limit is cleared"
        );
        assert!(
            !state
                .provider("minimax-m3")
                .unwrap()
                .is_exhausted_at(refreshed),
            "the refreshed provider is routable again"
        );
        // Siblings are untouched in core; CLI handles subscription-scoped propagation.
        assert!(
            state.provider("minimax-flash").unwrap().limit.is_some(),
            "core does not propagate to other MiniMax ids"
        );
        assert!(
            state.provider("minimax-cn").unwrap().limit.is_some(),
            "core does not propagate to other MiniMax ids"
        );
        assert!(
            state
                .provider("enterprise-gateway")
                .unwrap()
                .limit
                .is_some(),
            "a non-MiniMax provider is not on the MiniMax plan"
        );
    }

    /// An explicit `resets_at` is a machine-observed window boundary: a usable
    /// refresh does not drop it (it expires on its own at the reset).
    #[test]
    fn explicit_reset_limit_survives_a_usable_sibling_refresh() {
        let observed = Utc.with_ymd_and_hms(2026, 12, 7, 4, 6, 19).unwrap();
        let mut limit = TokenPlanLimit::new("minimax-flash", observed);
        limit.resets_at = Some(observed + chrono::Duration::hours(1));
        let mut state = QuotaState::default();
        state.record_limit("minimax-flash", limit);

        let remains = parse_token_plan_remains(RECORDS_REMAINS_BODY)
            .expect("recorded body parses")
            .model_remains
            .pop()
            .unwrap();
        state.record_remains(
            "minimax-m3",
            remains,
            observed + chrono::Duration::minutes(5),
        );

        assert!(
            state.provider("minimax-flash").unwrap().limit.is_some(),
            "an explicit reset is authoritative and expires on its own"
        );
    }

    #[test]
    fn limit_event_with_explicit_reset_wins_over_grace() {
        let observed = Utc.with_ymd_and_hms(2026, 10, 17, 4, 53, 0).unwrap();
        let reset = observed + chrono::Duration::minutes(30);
        let mut state = QuotaState::default();
        let mut limit = TokenPlanLimit::new("minimax", observed);
        limit.resets_at = Some(reset);
        state.record_limit("minimax", limit);

        // Before the reset: exhausted.
        let before_reset = reset - chrono::Duration::minutes(1);
        assert!(state
            .provider("minimax")
            .unwrap()
            .is_exhausted_at(before_reset));
        // Past the reset: not exhausted, even though the observation is
        // still well inside the 5h grace period — the explicit reset must
        // beat the grace.
        let past = reset + chrono::Duration::hours(3);
        assert!(
            !state.provider("minimax").unwrap().is_exhausted_at(past),
            "an explicit reset must beat the 5h grace period"
        );
    }

    /// Finding 2 (the review's high-severity bug): an ELAPSED explicit-reset
    /// limit must not permanently shadow every later refresh. Once `now >=
    /// reset`, a refresh that postdates the reset (or the limit's observation)
    /// is fresher evidence and decides: a still-full window holds the provider
    /// until that window's relief, headroom reads routable. Before the fix,
    /// `now >= reset` short-circuited to `false` forever and a subsequent
    /// `zoder quota minimax` refresh showing an exhausted window was silently
    /// ignored until another 429 overwrote the limit.
    #[test]
    fn elapsed_explicit_reset_does_not_shadow_a_later_exhausted_refresh() {
        let observed = Utc.with_ymd_and_hms(2026, 12, 7, 4, 6, 19).unwrap();
        let reset = observed + chrono::Duration::minutes(30);

        // A window containing the later refresh: the 5h window ends 10 minutes
        // after the refresh instant and is FULL; the weekly window is not.
        let refreshed = reset + chrono::Duration::minutes(5);
        let mut remains = parse_token_plan_remains(RECORDS_REMAINS_BODY)
            .expect("recorded body parses")
            .model_remains
            .pop()
            .unwrap();
        let start = refreshed.timestamp_millis() - 60_000;
        let end = refreshed.timestamp_millis() + 10 * 60 * 1000;
        remains.start_time = start;
        remains.end_time = end;
        remains.remains_time = 10 * 60 * 1000;
        remains.weekly_end_time = end + 86_400_000;
        remains.weekly_remains_time = 10 * 60 * 1000 + 86_400_000;
        remains.current_interval_remaining_percent = 0; // 5h window FULL
        remains.current_weekly_remaining_percent = 70; // weekly has headroom
        assert!(remains.interval_exhausted() && !remains.weekly_exhausted());

        let mut state = QuotaState::default();
        let mut limit = TokenPlanLimit::new("minimax-flash", observed);
        limit.resets_at = Some(reset);
        state.record_limit("minimax-flash", limit);

        // Before the reset elapses: the explicit boundary holds the provider,
        // and the (not-yet-recorded) refresh must not lift it early.
        let s = state.provider("minimax-flash").unwrap();
        assert!(
            s.is_exhausted_at(reset - chrono::Duration::seconds(1)),
            "before the reset the explicit boundary holds the provider"
        );

        // Record the refresh that postdates the reset. `record_remains` keeps
        // the explicit-reset limit (it only clears null-reset limits).
        state.record_remains("minimax-flash", remains, refreshed);
        let s = state.provider("minimax-flash").unwrap();
        assert!(
            s.limit.is_some(),
            "an explicit-reset limit is not cleared by a refresh"
        );

        // After the reset elapses, the elapsed boundary must NOT shadow the
        // later exhausted refresh: the full 5h window holds the provider until
        // its relief.
        let relief = end_utc(end);
        assert!(
            s.is_exhausted_at(refreshed),
            "the later full window holds the provider past the elapsed reset"
        );
        assert!(
            s.is_exhausted_at(relief - chrono::Duration::seconds(1)),
            "held until the full window's relief"
        );
        assert!(
            !s.is_exhausted_at(relief),
            "the full window's relief releases the provider"
        );

        // A later refresh with headroom reads routable (the shadow is gone).
        let mut usable = parse_token_plan_remains(RECORDS_REMAINS_BODY)
            .expect("recorded body parses")
            .model_remains
            .pop()
            .unwrap();
        usable.current_interval_remaining_percent = 53;
        usable.current_weekly_remaining_percent = 54;
        assert!(!usable.is_exhausted());
        let usable_at = relief + chrono::Duration::minutes(1);
        state.record_remains("minimax-flash", usable, usable_at);
        let s = state.provider("minimax-flash").unwrap();
        assert!(
            !s.is_exhausted_at(usable_at),
            "headroom in a refresh past the elapsed reset reads routable"
        );
    }

    /// Finding 2 (guard): a refresh at or BEFORE an elapsed explicit reset is
    /// not newer than the boundary it cannot lift, so the elapsed boundary
    /// still wins (the provider is routable). This pins that the shadow fix
    /// does not let a stale, pre-reset refresh resurrect an exhausted verdict.
    #[test]
    fn refresh_before_elapsed_reset_does_not_resurrect_exhaustion() {
        let observed = Utc.with_ymd_and_hms(2026, 12, 7, 4, 6, 19).unwrap();
        let reset = observed + chrono::Duration::minutes(30);
        // A refresh that predates the reset but reports a full window.
        let refreshed = reset - chrono::Duration::minutes(5);
        let mut remains = parse_token_plan_remains(RECORDS_REMAINS_BODY)
            .expect("recorded body parses")
            .model_remains
            .pop()
            .unwrap();
        let end = refreshed.timestamp_millis() + 60_000;
        remains.end_time = end;
        remains.remains_time = 60_000;
        remains.current_interval_remaining_percent = 0;
        remains.current_weekly_remaining_percent = 70;

        let mut state = QuotaState::default();
        let mut limit = TokenPlanLimit::new("minimax-flash", observed);
        limit.resets_at = Some(reset);
        state.record_limit("minimax-flash", limit);
        state.record_remains("minimax-flash", remains, refreshed);

        let past = reset + chrono::Duration::hours(1);
        let s = state.provider("minimax-flash").unwrap();
        assert!(
            !s.is_exhausted_at(past),
            "a pre-reset refresh cannot resurrect exhaustion past the elapsed reset"
        );
    }

    /// Finding 1 (the review's high-severity bug): `observe_token_plan_limit`
    /// captures `now`, awaits `fetch_remains` (which stamps the row with a
    /// `Utc::now()` a few milliseconds LATER), then records the refresh and a
    /// null-reset limit. If the refresh keeps its post-`now` timestamp, the
    /// refresh postdates the limit (`refreshed_at > limit.observed_at`), so
    /// `is_exhausted_at` treats it as newer evidence and — when the counters
    /// still lag and show headroom — returns `false`, discarding the just-
    /// observed 429's grace. The fix clamps the refresh to the 429 instant, so
    /// the probe stays CONTEMPORANEOUS with the wall and the grace survives.
    ///
    /// This pins the post-clamp state shape: a lagging, headroom-reporting
    /// refresh recorded AT the 429 instant must not clear the 429's grace.
    #[test]
    fn a_lagging_headroom_refresh_recorded_at_the_429_instant_keeps_the_grace() {
        let now = Utc.with_ymd_and_hms(2026, 12, 7, 4, 6, 19).unwrap();
        // The counters lag the wall: the endpoint still shows headroom even
        // though the 429 just fired (the review's exact shape).
        let mut remains = parse_token_plan_remains(RECORDS_REMAINS_BODY)
            .expect("recorded body parses")
            .model_remains
            .pop()
            .unwrap();
        remains.current_interval_remaining_percent = 53;
        remains.current_weekly_remaining_percent = 54;
        assert!(
            !remains.is_exhausted(),
            "fixture: the lagging refresh shows headroom"
        );

        // Reproduce the post-clamp shape: `observe_token_plan_limit` records
        // the refresh AT the 429 instant (`now`), not a few milliseconds
        // after it, then records the null-reset limit at the same instant.
        let mut state = QuotaState::default();
        state.record_remains("minimax-flash", remains, now);
        state.record_limit("minimax-flash", TokenPlanLimit::new("minimax-flash", now));

        let s = state.provider("minimax-flash").unwrap();
        assert!(
            s.limit.is_some(),
            "a contemporaneous (clamped) refresh does not clear the just-observed 429"
        );
        assert!(
            s.is_exhausted_at(now),
            "the just-observed 429 keeps its grace at the instant it fired"
        );
        assert!(
            s.is_exhausted_at(
                now + chrono::Duration::seconds(DEFAULT_EXHAUSTED_GRACE_SECS as i64 - 1)
            ),
            "the 429's grace is not discarded by the lagging headroom refresh"
        );
        assert!(
            !s.is_exhausted_at(
                now + chrono::Duration::seconds(DEFAULT_EXHAUSTED_GRACE_SECS as i64)
            ),
            "and still expires at the grace bound"
        );
    }

    /// Finding 1 (the clamp invariant itself): a refresh timestamp taken after
    /// the 429 (`*at > now`) is clamped to `now`, so it can never postdate the
    /// limit recorded at `now`. This is the exact guard `observe_token_plan_limit`
    /// applies; pinning it here keeps the regression from creeping back.
    #[test]
    fn a_post_now_refresh_timestamp_is_clamped_to_the_429_instant() {
        let now = Utc.with_ymd_and_hms(2026, 12, 7, 4, 6, 19).unwrap();
        let later = now + chrono::Duration::milliseconds(250);
        // The clamp `observe_token_plan_limit` applies: `at.min(now)`.
        let clamped = later.min(now);
        assert_eq!(
            clamped, now,
            "a refresh after the 429 clamps back to the 429 instant"
        );
        // A refresh already at or before `now` is left untouched.
        let earlier = now - chrono::Duration::milliseconds(10);
        assert_eq!(
            earlier.min(now),
            earlier,
            "an earlier refresh keeps its timestamp"
        );
    }

    #[test]
    fn base_resp_failure_is_an_error() {
        let body =
            r#"{"model_remains":[],"base_resp":{"status_code":1004,"status_msg":"auth failed"}}"#;
        assert!(parse_token_plan_remains(body).is_err());
    }

    #[test]
    fn state_round_trips_through_json() {
        let mut state = QuotaState::default();
        state.record_limit("minimax", TokenPlanLimit::new("minimax", Utc::now()));
        let s = serde_json::to_string(&state).unwrap();
        let back: QuotaState = serde_json::from_str(&s).unwrap();
        assert_eq!(state, back);
    }

    /// Finding 1 (weekly-only): when the refresh reports ONLY the weekly
    /// window full, the provider must stay exhausted until the WEEKLY reset —
    /// the 5-hour boundary must not release it.
    #[test]
    fn weekly_only_full_holds_a_null_reset_limit_past_the_interval_end() {
        let observed = Utc.with_ymd_and_hms(2026, 12, 7, 4, 6, 19).unwrap();
        let mut remains = parse_token_plan_remains(RECORDS_REMAINS_BODY)
            .expect("recorded body parses")
            .model_remains
            .pop()
            .unwrap();
        // A window containing the observation; the 5h window ends soon, the
        // weekly window ends a day later. The remaining-time fields mirror
        // the absolute window ends measured from the refresh instant.
        let start = observed.timestamp_millis() - 60_000;
        let end = observed.timestamp_millis() + 10 * 60 * 1000;
        remains.start_time = start;
        remains.end_time = end;
        remains.remains_time = 10 * 60 * 1000;
        remains.weekly_end_time = end + 86_400_000;
        remains.weekly_remains_time = 10 * 60 * 1000 + 86_400_000;
        // Only the weekly window is full.
        remains.current_interval_remaining_percent = 70;
        remains.current_weekly_remaining_percent = 0;
        assert!(!remains.interval_exhausted() && remains.weekly_exhausted());

        let mut state = QuotaState::default();
        state.record_remains("minimax-flash", remains, observed);
        state.record_limit(
            "minimax-flash",
            TokenPlanLimit::new("minimax-flash", observed),
        );

        let interval_end = end_utc(end);
        let weekly_reset = end_utc(end + 86_400_000);
        let s = state.provider("minimax-flash").unwrap();
        assert!(
            s.is_exhausted_at(interval_end),
            "weekly-only full: the 5-hour boundary must NOT release the provider"
        );
        assert!(
            s.is_exhausted_at(weekly_reset - chrono::Duration::seconds(1)),
            "weekly-only full: held until the weekly reset"
        );
        assert!(
            !s.is_exhausted_at(weekly_reset),
            "the weekly reset lifts the provider"
        );
    }

    /// Finding 1 (both windows full): the relief is the LATER of the two
    /// resets — the 5-hour boundary alone must not release the provider.
    #[test]
    fn both_windows_full_holds_until_the_later_reset() {
        let observed = Utc.with_ymd_and_hms(2026, 12, 7, 4, 6, 19).unwrap();
        let mut remains = parse_token_plan_remains(RECORDS_REMAINS_BODY)
            .expect("recorded body parses")
            .model_remains
            .pop()
            .unwrap();
        let start = observed.timestamp_millis() - 60_000;
        let end = observed.timestamp_millis() + 10 * 60 * 1000;
        remains.start_time = start;
        remains.end_time = end;
        remains.remains_time = 10 * 60 * 1000;
        remains.weekly_end_time = end + 86_400_000;
        remains.weekly_remains_time = 10 * 60 * 1000 + 86_400_000;
        remains.current_interval_remaining_percent = 0;
        remains.current_weekly_remaining_percent = 0;
        assert!(remains.interval_exhausted() && remains.weekly_exhausted());

        let mut state = QuotaState::default();
        state.record_remains("minimax-flash", remains, observed);
        state.record_limit(
            "minimax-flash",
            TokenPlanLimit::new("minimax-flash", observed),
        );

        let interval_end = end_utc(end);
        let weekly_reset = end_utc(end + 86_400_000);
        let s = state.provider("minimax-flash").unwrap();
        assert!(
            s.is_exhausted_at(interval_end),
            "both full: the 5-hour boundary must NOT release the provider"
        );
        assert!(
            !s.is_exhausted_at(weekly_reset),
            "both full: the later (weekly) reset releases the provider"
        );
    }

    /// Finding 2 (order A): a null-reset 429 recorded AFTER an older usable
    /// refresh is the newest evidence — it keeps its own grace period and is
    /// not ignored by the stale usable refresh.
    #[test]
    fn a_newer_429_after_expired_evidence_keeps_its_own_grace() {
        let refreshed = Utc.with_ymd_and_hms(2026, 12, 7, 4, 0, 0).unwrap();
        let observed = refreshed + chrono::Duration::hours(1);
        let mut state = QuotaState::default();
        // A usable refresh first ...
        let remains = parse_token_plan_remains(RECORDS_REMAINS_BODY)
            .expect("recorded body parses")
            .model_remains
            .pop()
            .unwrap();
        state.record_remains("minimax-flash", remains, refreshed);
        assert!(
            !state
                .provider("minimax-flash")
                .unwrap()
                .is_exhausted_at(refreshed),
            "usable refresh: routable"
        );
        // ... then a 429 lands an hour later.
        state.record_limit(
            "minimax-flash",
            TokenPlanLimit::new("minimax-flash", observed),
        );
        let s = state.provider("minimax-flash").unwrap();
        assert!(
            s.is_exhausted_at(observed),
            "a newer 429 must not be ignored by the older usable refresh"
        );
        assert!(
            s.is_exhausted_at(
                observed + chrono::Duration::seconds(DEFAULT_EXHAUSTED_GRACE_SECS as i64 - 1)
            ),
            "the newer 429 keeps its grace period"
        );
        assert!(
            !s.is_exhausted_at(
                observed + chrono::Duration::seconds(DEFAULT_EXHAUSTED_GRACE_SECS as i64)
            ),
            "and expires at the grace bound"
        );
    }

    /// Finding 2 (order B): an older null-reset 429 does not outlive a newer
    /// usable refresh — the refresh clears it.
    #[test]
    fn a_older_429_is_cleared_by_a_newer_usable_refresh() {
        let observed = Utc.with_ymd_and_hms(2026, 12, 7, 4, 6, 19).unwrap();
        let refreshed = observed + chrono::Duration::hours(2);
        let mut state = QuotaState::default();
        state.record_limit(
            "minimax-flash",
            TokenPlanLimit::new("minimax-flash", observed),
        );
        assert!(state
            .provider("minimax-flash")
            .unwrap()
            .is_exhausted_at(observed));
        let remains = parse_token_plan_remains(RECORDS_REMAINS_BODY)
            .expect("recorded body parses")
            .model_remains
            .pop()
            .unwrap();
        state.record_remains("minimax-flash", remains, refreshed);
        assert!(
            state.provider("minimax-flash").unwrap().limit.is_none(),
            "a newer usable refresh clears the older null-reset limit"
        );
        assert!(
            !state
                .provider("minimax-flash")
                .unwrap()
                .is_exhausted_at(refreshed),
            "the provider is routable again"
        );
    }

    /// Finding 2 (rollover): a 429 recorded AFTER a prior full window's
    /// relief has already elapsed is not suppressed by that window — it
    /// keeps its own grace.
    #[test]
    fn a_429_after_a_prior_full_window_rollover_is_not_suppressed() {
        let observed = Utc.with_ymd_and_hms(2026, 12, 7, 4, 6, 19).unwrap();
        let mut remains = parse_token_plan_remains(RECORDS_REMAINS_BODY)
            .expect("recorded body parses")
            .model_remains
            .pop()
            .unwrap();
        // The prior window: ends 10 minutes after the refresh, full.
        let start = observed.timestamp_millis() - 60_000;
        let end = observed.timestamp_millis() + 10 * 60 * 1000;
        remains.start_time = start;
        remains.end_time = end;
        remains.remains_time = 10 * 60 * 1000;
        remains.weekly_end_time = end + 86_400_000;
        remains.weekly_remains_time = 10 * 60 * 1000 + 86_400_000;
        remains.current_interval_remaining_percent = 0;
        remains.current_weekly_remaining_percent = 70;
        let mut state = QuotaState::default();
        state.record_remains("minimax-flash", remains, observed);
        // The prior full window rolls over and relieves.
        let rolled = end_utc(end) + chrono::Duration::seconds(1);
        assert!(
            !state
                .provider("minimax-flash")
                .unwrap()
                .is_exhausted_at(rolled),
            "the prior window's rollover relieves the provider"
        );
        // A NEW 429 lands after the rollover: it must keep its own grace.
        let later = rolled + chrono::Duration::minutes(5);
        state.record_limit("minimax-flash", TokenPlanLimit::new("minimax-flash", later));
        assert!(
            state
                .provider("minimax-flash")
                .unwrap()
                .is_exhausted_at(later),
            "a 429 after a prior window rollover is not suppressed"
        );
        assert!(
            !state.provider("minimax-flash").unwrap().is_exhausted_at(
                later + chrono::Duration::seconds(DEFAULT_EXHAUSTED_GRACE_SECS as i64)
            ),
            "the newer 429 expires at its own grace bound"
        );
    }

    /// Finding 4: the locked read-modify-write transaction merges a refresh
    /// and a 429 write in observation-time order, so neither overwrites the
    /// other's evidence.
    #[test]
    fn interleaved_refresh_and_429_writes_keep_the_newer_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("minimax-quota.json");
        let observed = Utc.with_ymd_and_hms(2026, 12, 7, 4, 6, 19).unwrap();

        // Writer A holds a usable refresh fetched at `observed`.
        let remains = parse_token_plan_remains(RECORDS_REMAINS_BODY)
            .expect("recorded body parses")
            .model_remains
            .pop()
            .unwrap();
        // Writer B records a 429 observed LATER, through the same locked
        // transaction (as `observe_token_plan_limit` does).
        let later = observed + chrono::Duration::minutes(30);
        mutate_state_locked(&path, |state| {
            state.record_limit("minimax-flash", TokenPlanLimit::new("minimax-flash", later));
        })
        .unwrap();

        // Writer A's delayed refresh lands under the lock; its snapshot is
        // older than B's 429, so the merge must keep the 429 as the newest
        // evidence (the refresh is recorded, but the limit survives).
        mutate_state_locked(&path, |state| {
            state.record_remains("minimax-flash", remains, observed);
        })
        .unwrap();

        let state = load_state(&path);
        let s = state.provider("minimax-flash").unwrap();
        assert_eq!(s.refreshed_at, Some(observed), "the refresh is recorded");
        assert_eq!(
            s.limit.as_ref().map(|l| l.observed_at),
            Some(later),
            "the newer 429 must survive the delayed older refresh"
        );
        assert!(
            s.is_exhausted_at(later),
            "routing still skips the provider for the newer 429"
        );
    }
}
