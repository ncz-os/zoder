//! Selection for an explicitly configured secondary reviewer pool.
//! Eligibility is earned by a successful exact-provider health record, never
//! inferred from the model catalog. A record older than an hour no longer ranks
//! its route by latency, but the route stays reachable as a last resort: hosts
//! that review rarely would otherwise have an empty pool exactly when the
//! primary fails.
//!
//! Fail-closed: records with missing timestamps, non-finite latency, wrong
//! provider binding, or breaker/skip classification are excluded even when a
//! route nominally matches. Only records that pass every check contribute.

use zoder_core::{Classification, HealthStore};

pub(crate) const MAX_HEALTH_AGE_SECS: i64 = 3600;

/// Keep only routes whose last exact-provider record is healthy. Recently
/// verified routes come first, ordered by observed EWMA latency (stable ties
/// retain the configured order); routes last verified longer ago follow in the
/// configured order. Unknown and failed routes stay out until a call or probe
/// succeeds; no arbitrary fallback is introduced.
///
/// Fail-closed rules:
/// - `checked_at_unix` must be present and `<= now`.
/// - `ewma_latency_ms` must be present, finite, and `>= 0.0`.
/// - `provider_id` must match the route's provider exactly.
/// - `classification` must be `Reachable`.
/// - `consecutive_failures` must be 0.
/// - Breaker must not be open and route must not be skipped by classification.
///
/// Records satisfying all rules are split into fresh (`now - checked <
/// MAX_HEALTH_AGE_SECS`) and stale. Fresh records sort by latency ascending;
/// stale records retain configured order and follow fresh ones.
pub(crate) fn healthy_models(
    routes: &[(String, String)],
    health: &HealthStore,
    now: i64,
) -> Vec<String> {
    let mut fresh: Vec<(&str, f64)> = Vec::new();
    let mut stale: Vec<&str> = Vec::new();
    for (provider, model, record) in routes
        .iter()
        .filter_map(|(provider, model)| Some((provider, model, health.models.get(model)?)))
    {
        // Fail-closed: every check must pass.
        let (Some(checked), Some(latency)) = (record.checked_at_unix, record.ewma_latency_ms)
        else {
            continue;
        };
        if record.provider_id.as_deref() != Some(provider.as_str())
            || record.classification != Some(Classification::Reachable)
            || record.consecutive_failures != 0
            || record.breaker_open()
            || record.is_skipped_by_classification()
            || checked > now
            || !latency.is_finite()
            || latency < 0.0
        {
            continue;
        }
        if now.saturating_sub(checked) < MAX_HEALTH_AGE_SECS {
            fresh.push((model.as_str(), latency));
        } else {
            stale.push(model.as_str());
        }
    }
    fresh.sort_by(|a, b| a.1.total_cmp(&b.1));
    fresh
        .into_iter()
        .map(|(model, _)| model)
        .chain(stale)
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(health: &mut HealthStore, model: &str, latency: f64) {
        health.record_classified_success(
            model,
            latency,
            "review-provider",
            Classification::Reachable,
        );
        health.models.get_mut(model).unwrap().checked_at_unix = Some(1000);
    }

    #[test]
    fn healthy_pool_ranks_latency_with_stable_ties() {
        let mut health = HealthStore::default();
        record(&mut health, "slow", 200.0);
        record(&mut health, "fast", 20.0);
        record(&mut health, "tie", 20.0);
        let routes = ["slow", "fast", "tie"].map(|model| ("review-provider".into(), model.into()));
        assert_eq!(
            healthy_models(&routes, &health, 1001),
            ["fast", "tie", "slow"]
        );
    }

    #[test]
    fn unknown_wrong_provider_and_failed_models_are_excluded() {
        let mut health = HealthStore::default();
        for model in [
            "wrong",
            "capacity",
            "broken",
            "unknown-class",
            "future",
            "nan",
            "negative-latency",
            "no-checked-time",
        ] {
            record(&mut health, model, 20.0);
        }
        health.models.get_mut("wrong").unwrap().provider_id = Some("coder-provider".into());
        health.models.get_mut("capacity").unwrap().classification = Some(Classification::Capacity);
        health
            .models
            .get_mut("broken")
            .unwrap()
            .consecutive_failures = 3;
        health
            .models
            .get_mut("unknown-class")
            .unwrap()
            .classification = Some(Classification::Unknown);
        health.models.get_mut("future").unwrap().checked_at_unix = Some(5000);
        health.models.get_mut("nan").unwrap().ewma_latency_ms = Some(f64::NAN);
        health
            .models
            .get_mut("negative-latency")
            .unwrap()
            .ewma_latency_ms = Some(-1.0);
        health
            .models
            .get_mut("no-checked-time")
            .unwrap()
            .checked_at_unix = None;
        let routes = [
            "missing",
            "wrong",
            "capacity",
            "broken",
            "unknown-class",
            "future",
            "nan",
            "negative-latency",
            "no-checked-time",
        ]
        .map(|model| ("review-provider".into(), model.into()));
        assert!(healthy_models(&routes, &health, 4000).is_empty());
    }

    #[test]
    fn stale_routes_follow_the_fresh_ones_in_configured_order() {
        let mut health = HealthStore::default();
        for (model, latency) in [("old-slow", 90.0), ("old-fast", 1.0), ("fresh", 200.0)] {
            record(&mut health, model, latency);
        }
        health.models.get_mut("fresh").unwrap().checked_at_unix = Some(1001);
        let routes = ["old-slow", "old-fast", "fresh"]
            .map(|model| ("review-provider".to_string(), model.to_string()));
        assert_eq!(
            healthy_models(&routes, &health, 1000 + MAX_HEALTH_AGE_SECS),
            ["fresh", "old-slow", "old-fast"],
            "a record exactly MAX_HEALTH_AGE_SECS old is stale: kept, but tried last"
        );
    }

    #[test]
    fn reasoning_route_probe_record_is_admitted_for_its_own_provider_only() {
        // The shape a reasoning route's probe now leaves behind: classified
        // Reachable, bound to its provider, zero consecutive failures.
        let mut health = HealthStore::default();
        health.record_classified_success(
            "reasoner",
            900.0,
            "review-provider",
            Classification::Reachable,
        );
        let checked = health.models["reasoner"].checked_at_unix.unwrap();
        let routes = [("review-provider".to_string(), "reasoner".to_string())];
        assert_eq!(healthy_models(&routes, &health, checked + 60), ["reasoner"]);
        let wrong_provider = [("other-provider".to_string(), "reasoner".to_string())];
        assert!(healthy_models(&wrong_provider, &health, checked + 60).is_empty());
    }

    #[test]
    fn failed_pool_member_requires_successful_probe_to_recover() {
        let mut health = HealthStore::default();
        record(&mut health, "model", 20.0);
        health.record_classified_failure(
            "model",
            "503",
            "review-provider",
            Classification::Capacity,
        );
        let routes = [("review-provider".into(), "model".into())];
        assert!(healthy_models(&routes, &health, 1001).is_empty());
        record(&mut health, "model", 30.0);
        assert_eq!(healthy_models(&routes, &health, 1001), ["model"]);
    }

    #[test]
    fn breaker_open_route_is_excluded_until_half_open_probe_succeeds() {
        let mut health = HealthStore::default();
        record(&mut health, "model", 20.0);
        health.models.get_mut("model").unwrap().consecutive_failures = 5;
        let routes = [("review-provider".into(), "model".into())];
        assert!(
            healthy_models(&routes, &health, 1001).is_empty(),
            "breaker-open route must be excluded"
        );
        record(&mut health, "model", 30.0);
        assert_eq!(
            healthy_models(&routes, &health, 1001),
            ["model"],
            "successful probe after breaker opens must re-admit route"
        );
    }
}
