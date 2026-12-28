//! Pre-query health gate for providers that opt in via `[health]`.
//!
//! Some hosted providers rate-limit across a fleet: a study run saw HTTP 429
//! on 7.5% of reviewer calls, in bursts, even at one request in flight.
//! Querying such a provider blindly made every zoder process on every host
//! retry into the same limiter. A provider opts in by id:
//!
//! ```toml
//! [health]
//! providers = ["provider-a"]
//! ```
//!
//! For those providers, this gate:
//!
//! * checks a model before the first query of a run, and again after the TTL
//!   (`ZODER_PROVIDER_HEALTH_TTL_S`, default 300s) or after any 429/5xx/timeout,
//!   with a bounded `GET {base}/models` probe (5s) that must list the model.
//!   The provider needs no per-model status endpoint; the "Healthy" tables in
//!   logs come from zoder's own `~/.zoder/health.json`, which is also where
//!   this gate keeps its state, so every process on a host shares it;
//! * keeps a per-model circuit breaker in that store: it opens on 429, 5xx,
//!   timeouts and failed probes with exponential backoff (30s doubling to
//!   15 min), never shorter than the provider's Retry-After, and goes
//!   half-open afterwards with a single probe claimed by one process;
//! * skips a gated model immediately while its breaker is open, so the caller
//!   falls to the next configured route. A skipped reviewer is never counted
//!   as a pass: it is reported in `skipped_unhealthy`, and a panel missing its
//!   member stays incomplete.
//!
//! Providers that do not opt in are never gated, and routing rules are
//! unchanged.

use std::sync::Mutex;
use std::time::Duration;

use serde_json::{json, Value};
use zoder_core::config::{HealthConfig, Provider};
use zoder_core::health::Precheck;
use zoder_core::{Classification, HealthStore, OpenAiProvider};

const DEFAULT_TTL_SECS: i64 = 300;
const DEFAULT_PROBE_TIMEOUT_MS: u64 = 5000;

/// Skip records for this process, drained into `skipped_unhealthy`.
static SKIPPED: Mutex<Vec<Value>> = Mutex::new(Vec::new());

/// Whether this provider opted in to pre-query health gating.
pub(crate) fn is_gated(health: &HealthConfig, provider: &Provider) -> bool {
    health.providers.iter().any(|id| id == &provider.id)
}

fn ttl_secs() -> i64 {
    std::env::var("ZODER_PROVIDER_HEALTH_TTL_S")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(DEFAULT_TTL_SECS)
}

/// Test-only probe bound override (milliseconds; 0 = unset), so tests do not
/// mutate the process environment from a multi-threaded runtime.
#[cfg(test)]
pub(crate) static PROBE_TIMEOUT_OVERRIDE_MS: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

/// Health-probe bound (`ZODER_PROVIDER_HEALTH_PROBE_TIMEOUT_MS`, default 5000).
fn probe_timeout() -> Duration {
    #[cfg(test)]
    {
        let ms = PROBE_TIMEOUT_OVERRIDE_MS.load(std::sync::atomic::Ordering::SeqCst);
        if ms > 0 {
            return Duration::from_millis(ms);
        }
    }
    Duration::from_millis(
        std::env::var("ZODER_PROVIDER_HEALTH_PROBE_TIMEOUT_MS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(DEFAULT_PROBE_TIMEOUT_MS),
    )
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Every model this process skipped as unhealthy (drained).
pub(crate) fn take_skipped() -> Vec<Value> {
    SKIPPED
        .lock()
        .map(|mut v| std::mem::take(&mut *v))
        .unwrap_or_default()
}

/// Forget every skip record, so a command reports only its own (ZD-15).
pub(crate) fn reset_skipped() {
    if let Ok(mut v) = SKIPPED.lock() {
        v.clear();
    }
}

/// Record a skip without a health store, for tests outside this module.
#[cfg(test)]
pub(crate) fn note_skip_for_test(model: &str, provider: &str) {
    let _ = note_skip(model, provider, now(), "test");
}

fn note_skip(model: &str, provider: &str, until_unix: i64, reason: &str) -> String {
    if let Ok(mut v) = SKIPPED.lock() {
        v.push(json!({
            "model": model,
            "provider": provider,
            "reason": reason,
            "retry_not_before_unix": until_unix,
        }));
    }
    let wait = until_unix.saturating_sub(now()).max(0);
    format!(
        "skipped unhealthy provider model {model} (provider {provider}): {reason}; not querying it \
         for another {wait}s (circuit breaker); falling back to the next configured route"
    )
}

/// Resolve the gate decision. Reads `health.json` and may rewrite it to claim
/// a half-open probe: small blocking fsync IO, so callers on the async runtime
/// run it through `spawn_blocking` ([`decide_async`]), which resolves the TTL
/// on the task and passes it in here.
fn decide_with_ttl(health_path: &std::path::Path, model: &str, at: i64, ttl: i64) -> Precheck {
    let mut decision = None;
    let locked = HealthStore::mutate_locked(health_path, |h| {
        let m = h.models.entry(model.to_string()).or_default();
        let d = m.precheck_at(at, ttl);
        if matches!(d, Precheck::NeedsProbe { half_open: true }) {
            m.claim_half_open_at(at);
        }
        decision = Some(d);
    });
    match (locked, decision) {
        (Ok(()), Some(d)) => d,
        // Lock unavailable: decide from a read-only snapshot (no claim).
        _ => HealthStore::load(health_path)
            .models
            .get(model)
            .map(|m| m.precheck_at(at, ttl))
            .unwrap_or(Precheck::NeedsProbe { half_open: false }),
    }
}

/// The gate decision off the async task.
///
/// The store read (and the possible half-open claim write) both take the
/// health-store lock and fsync; that is milliseconds of blocking IO on a task
/// that is about to make a network call. The blocking thread gets the TTL the
/// async task resolved, so the environment is still read on the task and the
/// decision is identical to the synchronous version.
async fn decide_async(health_path: &std::path::Path, model: &str, at: i64) -> Precheck {
    let ttl = ttl_secs();
    let path = health_path.to_path_buf();
    let key = model.to_string();
    match tokio::task::spawn_blocking(move || decide_with_ttl(&path, &key, at, ttl)).await {
        Ok(decision) => decision,
        // A panicked/cancelled blocking task must not take the gate down: the
        // synchronous decision still yields the same answer.
        Err(_) => decide_with_ttl(health_path, model, at, ttl),
    }
}

/// Record a gate outcome without blocking the async task for the store's
/// fsync. Used by [`admit`]; the synchronous helpers stay available to callers
/// that are already off the runtime. A panicked blocking task falls back to
/// the synchronous write so an outcome is never silently dropped.
async fn record_failure_async(
    health_path: &std::path::Path,
    provider_id: &str,
    model: &str,
    classification: Classification,
    retry_after: Option<Duration>,
    reason: &str,
) {
    let (path, key, key_model) = (
        health_path.to_path_buf(),
        provider_id.to_string(),
        model.to_string(),
    );
    let key_reason = reason.to_string();
    let join = tokio::task::spawn_blocking(move || {
        record_failure(
            &path,
            &key,
            &key_model,
            classification,
            retry_after,
            &key_reason,
        );
    })
    .await;
    if join.is_err() {
        record_failure(
            health_path,
            provider_id,
            model,
            classification,
            retry_after,
            reason,
        );
    }
}

/// [`record_success`] off the async task (see [`record_failure_async`]).
async fn record_success_async(health_path: &std::path::Path, provider_id: &str, model: &str) {
    let (path, key, key_model) = (
        health_path.to_path_buf(),
        provider_id.to_string(),
        model.to_string(),
    );
    let join = tokio::task::spawn_blocking(move || record_success(&path, &key, &key_model)).await;
    if join.is_err() {
        record_success(health_path, provider_id, model);
    }
}

/// Read the newest retry horizon for `model` off the async task.
async fn retry_horizon_async(health_path: &std::path::Path, model: &str, fallback: i64) -> i64 {
    let path = health_path.to_path_buf();
    let key = model.to_string();
    let join = tokio::task::spawn_blocking(move || {
        HealthStore::load(&path)
            .models
            .get(&key)
            .and_then(|m| m.gate.as_ref())
            .and_then(|g| g.retry_not_before_unix)
            .unwrap_or(fallback)
    })
    .await;
    join.unwrap_or(fallback)
}

fn classify(error: &zoder_core::ProviderError) -> Classification {
    error
        .status
        .map(Classification::from_status)
        .unwrap_or_else(|| zoder_core::classify_err_kind(error.kind))
}

/// Record a gate failure for `model`.
pub(crate) fn record_failure(
    health_path: &std::path::Path,
    provider_id: &str,
    model: &str,
    classification: Classification,
    retry_after: Option<Duration>,
    reason: &str,
) {
    let at = now();
    let _ = HealthStore::mutate_locked(health_path, |h| {
        h.models
            .entry(model.to_string())
            .or_default()
            .record_gate_failure_at(
                at,
                provider_id,
                classification,
                retry_after.map(|d| d.as_secs()),
                reason,
            );
    });
}

/// Record a healthy check / successful call for `model`.
pub(crate) fn record_success(health_path: &std::path::Path, provider_id: &str, model: &str) {
    let at = now();
    let _ = HealthStore::mutate_locked(health_path, |h| {
        h.models
            .entry(model.to_string())
            .or_default()
            .record_gate_success_at(at, provider_id);
    });
}

/// Record the outcome of a real call to a gated model. Only failures that
/// mean "the model is not answering" open the breaker (429, 5xx, timeout,
/// transport); a 4xx caused by the request itself does not.
pub(crate) fn record_call_error(
    health_path: &std::path::Path,
    provider_id: &str,
    model: &str,
    error: &zoder_core::ProviderError,
) {
    use zoder_core::ErrKind;
    if matches!(
        error.kind,
        ErrKind::RateLimit | ErrKind::Server | ErrKind::Timeout | ErrKind::Network
    ) {
        record_failure(
            health_path,
            provider_id,
            model,
            classify(error),
            error.retry_after,
            &error.message,
        );
    }
}

/// Decide whether `model` may be queried now. `Ok` carries the `health`
/// object for receipts; `Err` carries the skip message (already recorded in
/// `skipped_unhealthy`).
pub(crate) async fn admit(
    health_path: &std::path::Path,
    provider_cfg: &Provider,
    provider: &OpenAiProvider,
    model: &str,
) -> Result<Value, String> {
    let at = now();
    match decide_async(health_path, model, at).await {
        Precheck::Fresh { checked_at_unix } => Ok(json!({
            "state": "healthy",
            "source": "cache",
            "checked_at_unix": checked_at_unix,
        })),
        Precheck::Skip { until_unix, reason } => {
            Err(note_skip(model, &provider_cfg.id, until_unix, &reason))
        }
        Precheck::NeedsProbe { half_open } => {
            let bound = probe_timeout();
            let outcome = tokio::time::timeout(bound, provider.list_models()).await;
            let failure: Option<(Classification, Option<Duration>, String)> = match outcome {
                Ok(Ok(ids)) if ids.iter().any(|id| id == model) => None,
                Ok(Ok(_)) => Some((
                    Classification::Unprovisioned,
                    None,
                    format!("health probe: {model} is not listed by the gateway's /models"),
                )),
                Ok(Err(e)) => Some((
                    classify(&e),
                    e.retry_after,
                    format!("health probe failed: {}", e.message),
                )),
                Err(_) => Some((
                    Classification::Error,
                    None,
                    format!("health probe timed out after {}ms", bound.as_millis()),
                )),
            };
            match failure {
                None => {
                    record_success_async(health_path, &provider_cfg.id, model).await;
                    Ok(json!({
                        "state": "healthy",
                        "source": if half_open { "half_open_probe" } else { "probe" },
                        "checked_at_unix": now(),
                    }))
                }
                Some((class, retry_after, reason)) => {
                    record_failure_async(
                        health_path,
                        &provider_cfg.id,
                        model,
                        class,
                        retry_after,
                        &reason,
                    )
                    .await;
                    let until = retry_horizon_async(health_path, model, at).await;
                    Err(note_skip(model, &provider_cfg.id, until, &reason))
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(id: &str, base_url: &str) -> Provider {
        Provider {
            model_aliases: Vec::new(),
            id: id.into(),
            engine_provider_ref: None,
            base_url: base_url.into(),
            kind: "openai-chat".into(),
            auth: zoder_core::config::Auth::None,
            paid: false,
            billing: zoder_core::BillingMode::Free,
            subscription: None,
            serves: vec![],
            azure_api_version: None,
            max_context_tokens: None,
            overload_backoff_min_s: None,
            first_token_timeout_s: None,
            stream: None,
            rate_limit_group: None,
            max_concurrent: None,
            max_requests_per_minute: None,
        }
    }

    /// D5.9: the gate's store IO (lock + read + fsync, and the half-open
    /// claim write) runs on the blocking pool, so it never stalls the async
    /// worker that is about to make the provider call.
    ///
    /// On a current-thread runtime there is exactly one worker. If `decide` ran
    /// inline, the decide and the concurrent tick would serialize; running it
    /// on the blocking pool lets the tick fire while the store is being
    /// mutated, and forbids any await inside the locked mutation (the tick
    /// could never be polled then, and `block_on` would panic).
    #[test]
    fn gate_store_io_runs_off_the_async_worker() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current-thread runtime");
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("health.json");
        HealthStore::load(&path).save().expect("seed store");

        let ticks = std::cell::Cell::new(0_u32);
        let decision = runtime.block_on(async {
            let decided = decide_async(&path, "model-x", now());
            let ticked = async {
                tokio::task::yield_now().await;
                ticks.set(ticks.get() + 1);
            };
            let (decision, ()) = tokio::join!(decided, ticked);
            decision
        });
        assert!(
            matches!(decision, Precheck::NeedsProbe { half_open: false }),
            "a never-seen model still needs its first probe"
        );
        assert_eq!(
            ticks.get(),
            1,
            "the concurrent tick must run while the gate awaits its store IO"
        );
    }

    /// Only providers named in `[health].providers` are gated; a provider is
    /// never gated by its id or endpoint unless the operator opts it in.
    #[test]
    fn only_opted_in_providers_are_gated() {
        let health = HealthConfig {
            providers: vec!["provider-a".into()],
        };
        assert!(is_gated(
            &health,
            &provider("provider-a", "https://api.example.invalid/v1")
        ));
        assert!(!is_gated(
            &health,
            &provider("provider-b", "https://api.example.invalid/v1")
        ));
        assert!(!is_gated(
            &health,
            &provider("provider-c", "http://localhost:8006/v1")
        ));
        assert!(!is_gated(
            &HealthConfig::default(),
            &provider("provider-a", "https://api.example.invalid/v1")
        ));
    }

    /// Exercise interleaved failure/success records from concurrent workers
    /// through the shared JSON store. Distinct model keys keep the assertions
    /// exact while still forcing every update through the same file lock.
    #[test]
    fn concurrent_failure_and_success_updates_reach_the_shared_store() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("health.json");
        let workers: usize = 8;
        let models_per_worker = 4;
        let start = std::sync::Arc::new(std::sync::Barrier::new(workers));
        let handles = (0..workers)
            .map(|worker| {
                let path = path.clone();
                let start = std::sync::Arc::clone(&start);
                std::thread::spawn(move || {
                    start.wait();
                    for model_index in 0..models_per_worker {
                        let model = format!("model-{worker}-{model_index}");
                        record_failure(
                            &path,
                            &format!("provider-{worker}"),
                            &model,
                            Classification::Capacity,
                            Some(Duration::from_secs(2)),
                            "429",
                        );
                        record_success(&path, &format!("provider-{worker}"), &model);
                    }
                })
            })
            .collect::<Vec<_>>();

        for handle in handles {
            handle.join().expect("recording thread");
        }

        let store = HealthStore::load(&path);
        assert_eq!(store.models.len(), workers * models_per_worker);
        for worker in 0..workers {
            for model_index in 0..models_per_worker {
                let model = &store.models[&format!("model-{worker}-{model_index}")];
                assert!(model.gate.is_none());
                assert_eq!(model.classification, Some(Classification::Reachable));
                assert!(model.checked_at_unix.is_some());
            }
        }

        let mut paths = std::fs::read_dir(dir.path())
            .expect("read tempdir")
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .collect::<Vec<_>>();
        paths.sort();
        assert_eq!(
            paths,
            vec![path],
            "temporary write files must be renamed away"
        );
    }

    /// Skip accounting is process-local: concurrent skips are drained once,
    /// and resetting between commands leaves no prior-record leak.
    #[test]
    fn concurrent_skip_records_are_drained_once_between_commands() {
        // Skip records are process-global: hold the shared test lock so no
        // other test records or drains while the exact counts are asserted.
        let _lock = zoder_test_support::ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        reset_skipped();
        let workers = 8;
        let per_worker = 32;
        let start = std::sync::Arc::new(std::sync::Barrier::new(workers));
        let handles = (0..workers)
            .map(|worker| {
                let start = std::sync::Arc::clone(&start);
                std::thread::spawn(move || {
                    start.wait();
                    for index in 0..per_worker {
                        note_skip_for_test(
                            &format!("model-{worker}-{index}"),
                            &format!("provider-{worker}"),
                        );
                    }
                })
            })
            .collect::<Vec<_>>();
        for handle in handles {
            handle.join().expect("skip-recording thread");
        }

        let first = take_skipped();
        assert_eq!(first.len(), workers * per_worker);
        assert!(take_skipped().is_empty(), "take_skipped must drain records");

        note_skip_for_test("stale-model", "provider-a");
        assert_eq!(take_skipped().len(), 1);
        reset_skipped();
        assert!(take_skipped().is_empty());

        note_skip_for_test("fresh-model", "provider-b");
        let next = take_skipped();
        assert_eq!(next.len(), 1);
        assert_eq!(next[0]["model"], "fresh-model");
        assert_eq!(next[0]["provider"], "provider-b");
    }

    /// Cover the module-header burst scenario: many 429s from concurrent
    /// workers must account once each and preserve a live retry horizon.
    #[test]
    fn concurrent_burst_of_429s_keeps_the_shared_backoff_current() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("health.json");
        let workers = 16;
        let start = std::sync::Arc::new(std::sync::Barrier::new(workers));
        let handles = (0..workers)
            .map(|worker| {
                let path = path.clone();
                let start = std::sync::Arc::clone(&start);
                std::thread::spawn(move || {
                    start.wait();
                    for _ in 0..4 {
                        record_failure(
                            &path,
                            &format!("provider-{worker}"),
                            "burst-model",
                            Classification::Capacity,
                            Some(Duration::from_secs(3)),
                            "429 burst",
                        );
                    }
                })
            })
            .collect::<Vec<_>>();
        for handle in handles {
            handle.join().expect("429-recording thread");
        }

        let model = &HealthStore::load(&path).models["burst-model"];
        let gate = model.gate.as_ref().expect("429 burst opens the gate");
        assert_eq!(gate.open_count, workers as u32 * 4);
        assert_eq!(gate.reason.as_deref(), Some("429 burst"));
        assert!(gate.retry_not_before_unix.unwrap_or_default() > now());
    }

    /// Separate OS processes record interleaved outcomes through the same
    /// shared store file without losing updates. Each child writes one
    /// outcome for a distinct model; every model must survive on reload.
    #[test]
    fn separate_processes_record_interleaved_outcomes_without_loss() {
        if let Ok(spec) = std::env::var("ZODER_PROVIDER_HEALTH_RACE_CHILD") {
            let parts: Vec<&str> = spec.split('|').collect();
            assert_eq!(parts.len(), 4, "ZODER_PROVIDER_HEALTH_RACE_CHILD malformed");
            let path = std::path::PathBuf::from(parts[0]);
            match parts[1] {
                "fail" => record_failure(
                    &path,
                    parts[3],
                    parts[2],
                    Classification::Capacity,
                    Some(Duration::from_secs(2)),
                    "429",
                ),
                "ok" => record_success(&path, parts[3], parts[2]),
                op => panic!("unknown race child op: {op}"),
            }
            return;
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("health.json");
        HealthStore::load(&path).save().expect("seed store");

        let exe = std::env::current_exe().expect("current test binary");
        let test_name =
            "provider_health::tests::separate_processes_record_interleaved_outcomes_without_loss";
        let cases = [
            ("fail", "proc-fail-0", "provider-a"),
            ("fail", "proc-fail-1", "provider-b"),
            ("ok", "proc-ok-0", "provider-a"),
            ("ok", "proc-ok-1", "provider-b"),
        ];
        let mut children = Vec::new();
        for (op, model, provider) in cases {
            let spec = format!("{}|{op}|{model}|{provider}", path.display());
            let mut cmd = std::process::Command::new(&exe);
            cmd.env("ZODER_PROVIDER_HEALTH_RACE_CHILD", spec);
            cmd.arg(test_name).arg("--exact").arg("--nocapture");
            children.push(cmd.spawn().expect("spawn race child"));
        }
        for mut child in children {
            let status = child.wait().expect("wait for race child");
            assert!(status.success(), "race child failed: {status:?}");
        }

        let store = HealthStore::load(&path);
        assert_eq!(store.models.len(), cases.len());
        for (op, model, _) in cases {
            let entry = &store.models[model];
            match op {
                "fail" => {
                    assert!(entry.gate.is_some(), "{model} keeps its failure");
                    assert_eq!(entry.classification, Some(Classification::Capacity));
                }
                "ok" => {
                    assert!(entry.gate.is_none(), "{model} keeps its success");
                    assert_eq!(entry.classification, Some(Classification::Reachable));
                }
                _ => unreachable!(),
            }
        }

        let mut paths = std::fs::read_dir(dir.path())
            .expect("read tempdir")
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .collect::<Vec<_>>();
        paths.sort();
        assert_eq!(
            paths,
            vec![path],
            "temporary write files must be renamed away"
        );
    }
}
