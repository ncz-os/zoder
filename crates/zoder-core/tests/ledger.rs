use chrono::{DateTime, NaiveDateTime, Utc};
use zoder_core::{Entry, FinOpsTags, Ledger, Period};

fn ts(s: &str) -> DateTime<Utc> {
    NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S")
        .unwrap()
        .and_utc()
}

fn entry(t: &str, model: &str, cost: f64, tin: u64, tout: u64) -> Entry {
    Entry {
        ts_utc: ts(t),
        provider: "default".into(),
        model: model.into(),
        host: model
            .split_once('/')
            .map(|(h, _)| h.to_string())
            .unwrap_or_default(),
        tokens_in: tin,
        tokens_out: tout,
        cost_usd: cost,
        cost_unknown: false,
        calls: 1,
        violation: None,
        tags: FinOpsTags::default(),
        billing: None,
        estimated_cost_usd: None,
        served_model_claimed: None,
        provider_identity_verified: false,
        fallback_chain: None,
    }
}

#[test]
fn legacy_entry_without_unknown_flag_defaults_to_known_cost() {
    let raw = r#"{"ts_utc":"2026-01-01T00:00:00Z","provider":"p","model":"m","tokens_in":1,"tokens_out":2,"cost_usd":0.0}"#;
    let parsed: Entry = serde_json::from_str(raw).unwrap();
    assert!(!parsed.cost_unknown);
}

#[test]
fn rollup_and_by_model_and_date_window() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.jsonl");
    let led = Ledger::new(&path);

    led.record(&entry("2026-01-10 10:00:00", "a", 0.0, 100, 50))
        .unwrap();
    led.record(&entry("2026-01-10 11:00:00", "b", 0.5, 200, 80))
        .unwrap();
    led.record(&entry("2026-02-01 09:00:00", "a", 1.0, 10, 5))
        .unwrap();

    // Monthly rollup: two buckets.
    let monthly = led.rollup(Period::Month).unwrap();
    assert_eq!(monthly.len(), 2);
    assert_eq!(monthly.get("2026-01").unwrap().calls, 2);
    assert!((monthly.get("2026-01").unwrap().cost_usd - 0.5).abs() < 1e-9);
    assert!((monthly.get("2026-02").unwrap().cost_usd - 1.0).abs() < 1e-9);

    // by_model groups across time.
    let bm = led.by_model(None, None).unwrap();
    assert_eq!(bm.get("a").unwrap().calls, 2);
    assert_eq!(bm.get("b").unwrap().calls, 1);

    // Date window excludes February.
    let since = ts("2026-01-01 00:00:00");
    let until = ts("2026-01-31 23:59:59");
    let jan = led
        .rollup_in(Period::Month, Some(since), Some(until))
        .unwrap();
    assert_eq!(jan.len(), 1);
    assert_eq!(jan.get("2026-01").unwrap().calls, 2);
}

#[test]
fn tolerant_read_skips_garbage_lines() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.jsonl");
    let led = Ledger::new(&path);
    led.record(&entry("2026-01-10 10:00:00", "a", 0.0, 1, 1))
        .unwrap();
    // Append a mangled line.
    std::fs::write(
        &path,
        format!(
            "{}{}",
            std::fs::read_to_string(&path).unwrap(),
            "{not json\n"
        ),
    )
    .unwrap();
    let entries = led.entries().unwrap();
    assert_eq!(entries.len(), 1);
}

// FB252 (2026-11-05): cost ledger integrity — temp dir, public API only.
//
// The strict side fails closed on malformed rows (pinned in-crate by
// `month_to_date_fails_closed_on_malformed_non_empty_row`); these
// tests pin the lenient side: an interrupted write is skipped, never
// fatal, and concurrent writers cannot produce one.
#[test]
fn truncated_final_line_is_ignored_not_fatal() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.jsonl");
    let led = Ledger::new(&path);
    led.record(&entry("2026-01-10 10:00:00", "a", 1.25, 1, 1))
        .unwrap();
    led.record(&entry("2026-01-10 11:00:00", "b", 2.50, 1, 1))
        .unwrap();
    // A true mid-line cut: partial JSON with NO trailing newline, as an
    // interrupted append leaves it (not merely a stripped newline over a
    // complete payload, which parses and counts).
    let raw = std::fs::read(&path).unwrap();
    let cut = br#"{"ts_utc":"2026-01-10T12:00:00Z","prov"#;
    let mut joined = raw;
    joined.extend_from_slice(cut);
    std::fs::write(&path, joined).unwrap();
    let entries = led.entries().unwrap();
    assert_eq!(entries.len(), 2);
}

#[test]
fn concurrent_writers_never_interleave_a_partial_line() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.jsonl");
    let led = Ledger::new(&path);
    let led_ref = &led;
    std::thread::scope(|s| {
        for t in 0..8 {
            s.spawn(move || {
                for j in 0..25 {
                    led_ref
                        .record(&entry(
                            "2026-01-10 10:00:00",
                            &format!("t{t}/m{j}"),
                            0.01,
                            1,
                            1,
                        ))
                        .unwrap();
                }
            });
        }
    });
    // Every line is whole and parses: an interleaved partial line would
    // be skipped by the lenient reader and shrink this count. What keeps
    // the appends from interleaving is the exclusive sidecar lock held
    // across the seek/write in `record`, not the single-buffer write.
    assert_eq!(led.entries().unwrap().len(), 8 * 25);
}

#[test]
fn corrupt_line_is_reported_once_and_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.jsonl");
    let led = Ledger::new(&path);
    led.record(&entry("2026-01-10 10:00:00", "a", 1.0, 1, 1))
        .unwrap();
    std::fs::write(
        &path,
        format!(
            "{}{}",
            std::fs::read_to_string(&path).unwrap(),
            "{not json}\n"
        ),
    )
    .unwrap();
    // Record the second entry by appending its serialized line directly:
    // Ledger::record fails closed (strict) when the file already holds a
    // malformed row, so recording through the API after corruption would
    // (correctly) error here. The lenient read path is what this test pins.
    let second = serde_json::to_string(&entry("2026-01-10 11:00:00", "b", 2.0, 1, 1)).unwrap();
    std::fs::write(
        &path,
        format!("{}{}\n", std::fs::read_to_string(&path).unwrap(), second),
    )
    .unwrap();
    let mut reports: Vec<(usize, String)> = Vec::new();
    let entries = led
        .entries_observed(|line_no, raw| reports.push((line_no, raw.to_string())))
        .unwrap();
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert_eq!(reports[0].0, 2);
    assert_eq!(entries.len(), 2);
}

#[test]
fn totals_equal_the_sum_of_intact_entries() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.jsonl");
    let led = Ledger::new(&path);
    led.record(&entry("2026-01-10 10:00:00", "a", 1.25, 1, 1))
        .unwrap();
    std::fs::write(
        &path,
        format!(
            "{}{}",
            std::fs::read_to_string(&path).unwrap(),
            "{corrupt}\n"
        ),
    )
    .unwrap();
    // Same fail-closed note as above: append the third entry directly so
    // the lenient reader (not the strict writer) is what gets exercised.
    let third = serde_json::to_string(&entry("2026-01-10 11:00:00", "b", 2.50, 1, 1)).unwrap();
    std::fs::write(
        &path,
        format!("{}{}\n", std::fs::read_to_string(&path).unwrap(), third),
    )
    .unwrap();
    let raw = std::fs::read(&path).unwrap();
    let mut joined = raw;
    joined.extend_from_slice(br#"{"ts_utc":"2026-01-10T12:00"#);
    std::fs::write(&path, joined).unwrap();
    let entries = led.entries().unwrap();
    assert_eq!(entries.len(), 2);
    let total: f64 = entries.iter().map(|e| e.cost_usd).sum();
    assert!((total - 3.75).abs() < 1e-9, "{total}");
}
