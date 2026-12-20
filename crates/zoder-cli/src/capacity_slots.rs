//! Reviewer rung skip from the placement supervisor's slot view.
//!
//! The supervisor (`GET /v1/capacity/slots`) reports which local model is
//! loaded in each swap slot. A static reviewer chain such as
//! `swap-model-a,swap-model-b,...` can name both models of one swap slot, so
//! the chain used to try the unloaded one first and wait for the refused
//! connection. With `HIVE_CAPACITY_SLOTS_URL` set, reviewer candidates whose
//! slot is known to be not routable are moved to the tail of the chain.
//!
//! Rules:
//! - Demote, never drop: a stale view can only cost a late retry, never a
//!   reviewer. The list keeps its length and relative order.
//! - Fail open: unset URL, fetch or parse error, a view older than
//!   `MAX_VIEW_AGE_S` or dated more than `MAX_CLOCK_SKEW_S` ahead, a route the
//!   view does not list, or a slot in state
//!   `unknown` all leave the candidate where it is.
//! - The explicit `--reviewer` pin is never moved.

use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;

pub(crate) const URL_ENV: &str = "HIVE_CAPACITY_SLOTS_URL";
const FETCH_TIMEOUT: Duration = Duration::from_millis(1500);
const CACHE_TTL_S: f64 = 30.0;
const MAX_VIEW_AGE_S: f64 = 120.0;
/// A view dated further ahead of the local clock than this is not trusted.
const MAX_CLOCK_SKEW_S: f64 = 30.0;

/// Slot names the view reports as known-not-routable at `now` (unix
/// seconds). Empty on any malformed or stale input (fail open).
pub(crate) fn unroutable_names(view: &Value, now: f64) -> Vec<String> {
    let Some(generated_at) = view.get("generated_at").and_then(Value::as_f64) else {
        return Vec::new();
    };
    let age = now - generated_at;
    if !age.is_finite() || !(-MAX_CLOCK_SKEW_S..=MAX_VIEW_AGE_S).contains(&age) {
        return Vec::new();
    }
    let Some(slots) = view.get("slots").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for slot in slots {
        let name = slot.get("name").and_then(Value::as_str);
        let routable = slot.get("routable").and_then(Value::as_bool);
        let state = slot
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        if let (Some(name), Some(false)) = (name, routable) {
            if !state.eq_ignore_ascii_case("unknown") && !state.is_empty() {
                out.push(name.to_string());
            }
        }
    }
    out
}

/// Stable partition: candidates named in `unroutable` (except `pinned`) go
/// to the tail. Returns the reordered list and the demoted names.
pub(crate) fn demote(
    candidates: Vec<String>,
    unroutable: &[String],
    pinned: Option<&str>,
) -> (Vec<String>, Vec<String>) {
    let mut head = Vec::with_capacity(candidates.len());
    let mut tail = Vec::new();
    for c in candidates {
        let down = pinned != Some(c.as_str()) && unroutable.iter().any(|u| u == &c);
        if down {
            tail.push(c);
        } else {
            head.push(c);
        }
    }
    let demoted = tail.clone();
    head.extend(tail);
    (head, demoted)
}

fn now_s() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn cache_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))?;
    Some(base.join("zoder").join("capacity-slots.json"))
}

fn read_cache() -> Option<Value> {
    let path = cache_path()?;
    let age = SystemTime::now()
        .duration_since(std::fs::metadata(&path).ok()?.modified().ok()?)
        .ok()?
        .as_secs_f64();
    if age > CACHE_TTL_S {
        return None;
    }
    serde_json::from_slice(&std::fs::read(&path).ok()?).ok()
}

fn write_cache(body: &[u8]) {
    if let Some(path) = cache_path() {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, body).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

fn fetch(url: &str) -> Option<Value> {
    let url = url.to_string();
    // A plain thread: reqwest::blocking panics inside a tokio runtime.
    let handle = std::thread::spawn(move || -> Option<Vec<u8>> {
        let client = reqwest::blocking::Client::builder()
            .timeout(FETCH_TIMEOUT)
            .connect_timeout(FETCH_TIMEOUT)
            .build()
            .ok()?;
        let resp = client.get(&url).send().ok()?;
        if !resp.status().is_success() {
            return None;
        }
        Some(resp.bytes().ok()?.to_vec())
    });
    let body = handle.join().ok()??;
    let v: Value = serde_json::from_slice(&body).ok()?;
    write_cache(&body);
    Some(v)
}

/// Current not-routable slot names, or empty (feature off or fail open).
pub(crate) fn current_unroutable() -> Vec<String> {
    let Some(url) = std::env::var(URL_ENV).ok().filter(|u| !u.trim().is_empty()) else {
        return Vec::new();
    };
    let now = now_s();
    let view = read_cache().or_else(|| fetch(url.trim()));
    view.map(|v| unroutable_names(&v, now)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    fn view(now: f64) -> Value {
        json!({"generated_at": now, "slots": [
            {"name": "swap-model-a", "state": "loaded", "routable": true},
            {"name": "swap-model-b", "state": "unreachable", "routable": false},
            {"name": "sleeping-model", "state": "sleeping", "routable": false},
            {"name": "unknown-model", "state": "unknown", "routable": false},
            {"name": "pool-reviewer", "state": "loaded", "routable": true}
        ]})
    }

    #[test]
    fn known_not_routable_only() {
        let mut names = unroutable_names(&view(1000.0), 1000.0);
        names.sort();
        assert_eq!(names, s(&["sleeping-model", "swap-model-b"]));
    }

    #[test]
    fn stale_or_malformed_view_fails_open() {
        assert!(unroutable_names(&view(1000.0), 1000.0 + MAX_VIEW_AGE_S + 1.0).is_empty());
        assert!(unroutable_names(&view(1000.0), 1000.0 - MAX_CLOCK_SKEW_S - 1.0).is_empty());
        assert!(!unroutable_names(&view(1000.0), 1000.0 - MAX_CLOCK_SKEW_S + 1.0).is_empty());
        assert!(unroutable_names(&json!({"slots": []}), 1.0).is_empty());
        assert!(unroutable_names(&json!({"error": "registry not loaded"}), 1.0).is_empty());
        assert!(unroutable_names(&json!({"generated_at": 1.0, "slots": "x"}), 1.0).is_empty());
    }

    #[test]
    fn demote_is_stable_and_keeps_length() {
        let c = s(&[
            "swap-model-b",
            "swap-model-a",
            "sleeping-model",
            "pool-reviewer",
            "MiniMax-M3.1-Flash",
        ]);
        let (out, down) = demote(c, &s(&["swap-model-b", "sleeping-model"]), None);
        assert_eq!(
            out,
            s(&[
                "swap-model-a",
                "pool-reviewer",
                "MiniMax-M3.1-Flash",
                "swap-model-b",
                "sleeping-model"
            ])
        );
        assert_eq!(down, s(&["swap-model-b", "sleeping-model"]));
    }

    #[test]
    fn explicit_pin_is_never_moved() {
        let c = s(&["swap-model-b", "swap-model-a"]);
        let (out, down) = demote(c, &s(&["swap-model-b"]), Some("swap-model-b"));
        assert_eq!(out, s(&["swap-model-b", "swap-model-a"]));
        assert!(down.is_empty());
    }

    #[test]
    fn unlisted_routes_stay_put() {
        let c = s(&["deepseek-flash", "swap-model-a"]);
        let (out, down) = demote(c.clone(), &s(&["swap-model-b"]), None);
        assert_eq!(out, c);
        assert!(down.is_empty());
    }

    #[test]
    fn unset_url_is_off() {
        // SAFETY of the read: only checks the env var is absent in the test env.
        if std::env::var(URL_ENV).is_err() {
            assert!(current_unroutable().is_empty());
        }
    }
}
