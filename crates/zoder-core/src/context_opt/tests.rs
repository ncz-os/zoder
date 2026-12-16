//! Unit tests for the context levers. Every lever is pure, so the whole
//! contract is testable without a provider: what moves, what stays put, and
//! how much the move saves.

use super::*;

fn tool_turn(name: &str, bytes: usize) -> Turn {
    Turn::tool_result(name, "x".repeat(bytes))
}

// --- cache telemetry -------------------------------------------------------

#[test]
fn cache_telemetry_splits_hits_from_misses() {
    let t = CacheTelemetry {
        prompt_tokens: 128_000,
        cache_hit_tokens: 127_000,
        completion_tokens: 400,
        reported_cache_miss: Some(1_000),
    };
    assert_eq!(t.cache_miss_tokens(), 1_000);
    assert!((t.hit_share_raw().unwrap() - 0.992_187_5).abs() < 1e-6);
}

#[test]
fn cache_telemetry_derives_the_miss_when_none_is_reported() {
    // OpenAI-shaped `cached_tokens`: only the hit count is published.
    let t = CacheTelemetry {
        prompt_tokens: 1_000,
        cache_hit_tokens: 900,
        completion_tokens: 10,
        reported_cache_miss: None,
    };
    assert_eq!(t.cache_miss_tokens(), 100);
    assert_eq!(t.cache_read_tokens(), 900);
}

#[test]
fn cache_telemetry_empty_prompt_is_a_full_hit() {
    let t = CacheTelemetry::default();
    assert_eq!(t.hit_share_raw(), Some(1.0));
    // A call with no prompt is not evidence either way.
    assert_eq!(
        classify(ProviderCacheShape::Split, &t, 0.98),
        CacheVerdict::Unknown
    );
}

#[test]
fn a_silent_provider_never_claims_a_hit_share() {
    // MiniMax publishes no cache counter. Reporting `Some(0.0)` here would read
    // as a catastrophic cache break on a provider that is actually reusing the
    // prefix; the honest answer is "unknown".
    let t = CacheTelemetry {
        prompt_tokens: 40_000,
        cache_hit_tokens: 0,
        completion_tokens: 300,
        reported_cache_miss: None,
    };
    assert_eq!(t.hit_share(ProviderCacheShape::None), None);
    assert_eq!(t.hit_share_raw(), None);
    assert_eq!(
        classify(ProviderCacheShape::None, &t, DEFAULT_CACHE_HIT_FLOOR),
        CacheVerdict::Unknown
    );
    // The same numbers from a provider that DOES report a split: a miss that is
    // explicitly reported as the whole prompt is a real prefix break.
    let reported = CacheTelemetry {
        reported_cache_miss: Some(40_000),
        ..t
    };
    assert_eq!(
        classify(
            ProviderCacheShape::Split,
            &reported,
            DEFAULT_CACHE_HIT_FLOOR
        ),
        CacheVerdict::PrefixBreak
    );
}

#[test]
fn classify_reports_prefix_break_below_the_floor() {
    let healthy = CacheTelemetry {
        prompt_tokens: 10_000,
        cache_hit_tokens: 9_900,
        completion_tokens: 5,
        reported_cache_miss: None,
    };
    assert_eq!(
        classify(ProviderCacheShape::Split, &healthy, DEFAULT_CACHE_HIT_FLOOR),
        CacheVerdict::Cached
    );
    let broken = CacheTelemetry {
        prompt_tokens: 10_000,
        cache_hit_tokens: 6_000,
        completion_tokens: 5,
        reported_cache_miss: None,
    };
    assert_eq!(
        classify(ProviderCacheShape::Split, &broken, DEFAULT_CACHE_HIT_FLOOR),
        CacheVerdict::PrefixBreak
    );
}

#[test]
fn cost_bills_the_cached_tokens_once_at_the_cache_rate() {
    // The 30-day DeepSeek numbers: 10.6B input, 98.9% cached.
    let t = CacheTelemetry {
        prompt_tokens: 10_600_000_000,
        cache_hit_tokens: 10_484_400_000,
        completion_tokens: 50_100_000,
        reported_cache_miss: None,
    };
    let cost = t.cost_usd(0.003, 0.15, 0.60);
    let expected =
        (10_484_400_000f64 * 0.003 + 115_600_000f64 * 0.15 + 50_100_000f64 * 0.60) / 1_000_000.0;
    assert!((cost - expected).abs() < 1e-6, "{cost} vs {expected}");
    // Never more than charging every token at the input rate.
    assert!(cost < t.cost_usd(0.15, 0.15, 0.60));
}

#[test]
fn cost_never_bills_more_tokens_than_the_prompt_carried() {
    // A reported miss larger than `prompt - hit` (DeepSeek re-billing the
    // schema block on a break) must not be ADDED to the hit count: the cached
    // tokens are part of the prompt, not extra on top of it.
    let t = CacheTelemetry {
        prompt_tokens: 1_000,
        cache_hit_tokens: 900,
        completion_tokens: 0,
        reported_cache_miss: Some(250),
    };
    let cost = t.cost_usd(0.0, 1.0, 0.0);
    // 900 at $0 + 100 at $1/Mtok.
    assert!((cost - 0.000_1).abs() < 1e-12, "{cost}");
}

#[test]
fn an_inconsistent_split_is_not_reported_as_a_zero_percent_hit_rate() {
    // 0 hits AND 0 misses for a non-empty prompt cannot be a real split; it is
    // a broken report, not evidence of a cache miss.
    let t = CacheTelemetry {
        prompt_tokens: 5_000,
        cache_hit_tokens: 0,
        completion_tokens: 10,
        reported_cache_miss: Some(0),
    };
    assert_eq!(t.hit_share_raw(), None);
    assert_eq!(
        classify(ProviderCacheShape::Split, &t, DEFAULT_CACHE_HIT_FLOOR),
        CacheVerdict::Unknown
    );
}

#[test]
fn cost_with_no_cache_counter_bills_every_token_at_the_miss_rate() {
    let t = CacheTelemetry {
        prompt_tokens: 1_000,
        cache_hit_tokens: 0,
        completion_tokens: 0,
        reported_cache_miss: None,
    };
    assert!((t.cost_usd(0.000_003, 0.15, 0.0) - 0.000_15).abs() < 1e-12);
}

// --- prompt composition ----------------------------------------------------

#[test]
fn composition_shares_sum_to_one() {
    let c = PromptComposition {
        prefix_bytes: 4_000,
        history_bytes: 2_000,
        tool_output_bytes: 13_000,
        task_bytes: 1_000,
    };
    let total: f64 = c.shares().iter().map(|(_, s)| s).sum();
    assert!((total - 1.0).abs() < 1e-9);
    assert_eq!(c.total_bytes(), 20_000);
}

#[test]
fn composition_of_an_empty_prompt_reports_zero_shares() {
    let c = PromptComposition::default();
    for (_, share) in c.shares() {
        assert_eq!(share, 0.0, "no division by zero");
    }
}

#[test]
fn token_estimate_matches_the_budget_helper() {
    assert_eq!(estimate_tokens(0), 0);
    assert_eq!(estimate_tokens(4), 1);
    assert_eq!(estimate_tokens(5), 2);
    assert_eq!(estimate_tokens(128_000), 32_000);
}

// --- tool-output cap -------------------------------------------------------

#[test]
fn a_small_result_is_untouched() {
    let t = tool_turn("src/lib.rs", 100);
    assert_eq!(cap_tool_output(&t, 16_384), t);
}

#[test]
fn a_cap_of_zero_disables_the_lever() {
    let t = tool_turn("src/lib.rs", 100_000);
    assert_eq!(cap_tool_output(&t, 0), t);
}

#[test]
fn a_large_result_keeps_head_and_tail_and_names_the_omitted_count() {
    let mut body = String::new();
    body.push_str("HEAD-MARKER\n");
    body.push_str(&"m".repeat(50_000));
    body.push_str("\nTAIL-MARKER");
    let t = Turn::tool_result("src/lib.rs", body);
    let capped = cap_tool_output(&t, 3_000);
    assert!(capped.content.starts_with("HEAD-MARKER"));
    assert!(capped.content.ends_with("TAIL-MARKER"));
    assert!(capped.content.contains(ELISION_MARKER));
    assert!(capped.content.contains("src/lib.rs"));
    // The stub's count is the TRUE byte delta, not a guess.
    let omitted: u64 = capped
        .content
        .split(ELISION_MARKER)
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap();
    // The claimed omission is the exact gap between what was kept.
    let kept = (capped.content.len() as u64) - stub_len(&capped.content);
    assert_eq!(
        kept + omitted,
        t.content.len() as u64,
        "head + omitted + tail must reconstruct the original byte count"
    );
    assert!(capped.content.len() < t.content.len());
}

/// Length of the elision stub including its surrounding blank lines, i.e. the
/// part of the capped content that was not in the original. Located from the
/// marker so the original content cannot be mistaken for the stub.
fn stub_len(content: &str) -> u64 {
    // The stub is "\n\n" + marker + one line ending in "]" + "\n\n". Locate
    // the terminator from the marker onward; the marker itself never contains
    // a ']'.
    let at = content.find(ELISION_MARKER).expect("marker present");
    let close = content[at..].find(']').expect("stub close") + at;
    let end = close + 1 + 2; // "]" + "\n\n"
    (end - (at - 2)) as u64
}

#[test]
fn a_tiny_cap_cannot_produce_a_stub_that_dropped_nothing() {
    // cap 1 used to round both boundaries to 0/len and emit a stub claiming a
    // huge omission while keeping every byte. It is raised to MIN_CAP_BYTES and
    // the result must still be smaller than the input and honest about the
    // cap it actually applied.
    let t = tool_turn("src/lib.rs", 4_000);
    let capped = cap_tool_output(&t, 1);
    assert!(capped.content.len() < t.content.len());
    assert!(capped.content.contains(ELISION_MARKER));
    // The stub names the cap actually in force (MIN_CAP_BYTES, or the input
    // length if that is smaller), never the impossible one requested.
    assert!(
        capped
            .content
            .contains(&format!("cap of {MIN_CAP_BYTES} bytes")),
        "stub names the applied cap"
    );
    let omitted: u64 = capped
        .content
        .split(ELISION_MARKER)
        .nth(1)
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse()
        .unwrap();
    let kept = (capped.content.len() as u64) - stub_len(&capped.content);
    assert_eq!(kept + omitted, t.content.len() as u64);
}

#[test]
fn multibyte_content_is_cut_on_char_boundaries() {
    // Every char is 3 bytes; a boundary mid-char would panic on slicing.
    let body: String = "日".repeat(2_000);
    let t = Turn::tool_result("docs/日本.md", body);
    let capped = cap_tool_output(&t, 1_000);
    assert!(capped.content.contains(ELISION_MARKER));
    assert!(capped.content.chars().filter(|c| *c == '日').count() > 0);
}

#[test]
fn a_cap_below_the_floor_never_returns_a_shrunk_but_bigger_stub() {
    // cap 599 < MIN_CAP_BYTES: the request cannot be honoured honestly, so the
    // turn is returned untouched rather than elided to a size that claims more
    // than it saved.
    let t = Turn::tool_result("f", "x".repeat(600));
    let capped = cap_tool_output(&t, 599);
    assert_eq!(capped, t, "below the floor: nothing to do, nothing dropped");
    assert!(!capped.content.contains(ELISION_MARKER));

    // A body only slightly over the floor has almost nothing to elide, so the
    // turn is left alone instead of paying for a stub that drops <1 KiB.
    let tight = Turn::tool_result("f", "y".repeat(MIN_CAP_BYTES + 1));
    assert_eq!(cap_tool_output(&tight, MIN_CAP_BYTES), tight);

    // Far enough over the floor that the elision is worth the stub.
    let big = Turn::tool_result("f", "y".repeat(MIN_CAP_BYTES + MIN_ELISION_BYTES));
    let out = cap_tool_output(&big, MIN_CAP_BYTES);
    assert!(out.content.contains(ELISION_MARKER));
    assert!(out.content.len() < big.content.len());
}

// --- stale elision ---------------------------------------------------------

#[test]
fn elision_replaces_old_large_tool_outputs_only() {
    let mut turns = vec![
        Turn::new("system", "prefix"),
        tool_turn("old.rs", 5_000),
        Turn::new("assistant", "working"),
        tool_turn("recent.rs", 5_000),
    ];
    let n = elide_stale(&mut turns, 2, 2_048);
    assert_eq!(n, 1, "only the old tool result is elided");
    assert!(is_elided(&turns[1]));
    assert!(
        turns[1].content.contains("old.rs"),
        "re-read reference kept"
    );
    assert!(turns[1].content.contains("5000 bytes"));
    assert!(!is_elided(&turns[3]), "the recent turn stays verbatim");
    assert_eq!(turns[0].content, "prefix");
}

#[test]
fn elision_leaves_small_and_non_tool_turns_alone() {
    let mut turns = vec![
        tool_turn("tiny.rs", 10),
        Turn::new("assistant", "z".repeat(9_000)),
        tool_turn("big.rs", 9_000),
        tool_turn("tail.rs", 9_000),
    ];
    let n = elide_stale(&mut turns, 1, 2_048);
    assert_eq!(n, 1);
    assert!(!is_elided(&turns[0]), "below the byte floor");
    assert!(!is_elided(&turns[1]), "not a tool turn");
    assert!(is_elided(&turns[2]));
}

#[test]
fn elision_is_idempotent() {
    let mut turns = vec![tool_turn("a.rs", 9_000), tool_turn("b.rs", 9_000)];
    assert_eq!(elide_stale(&mut turns, 1, 2_048), 1);
    let once = turns.clone();
    assert_eq!(elide_stale(&mut turns, 1, 2_048), 0, "already elided");
    assert_eq!(turns, once);
}

#[test]
fn elision_of_an_empty_conversation_is_a_no_op() {
    let mut turns: Vec<Turn> = Vec::new();
    assert_eq!(elide_stale(&mut turns, 8, 2_048), 0);
}

#[test]
fn a_zero_keep_window_elides_every_eligible_turn() {
    let mut turns = vec![tool_turn("a.rs", 9_000), tool_turn("b.rs", 9_000)];
    assert_eq!(elide_stale(&mut turns, 0, 2_048), 2);
}

// --- history compaction ----------------------------------------------------

fn conversation(turns: usize, bytes: usize) -> Vec<Turn> {
    let mut v = vec![Turn::new("system", "You are the AUTHOR.")];
    v.push(Turn::new("user", "TASK: fix the order-total rounding"));
    for i in 0..turns {
        // A real tool result: a diff naming the file, then bulk.
        let mut body = format!("diff --git a/src/f{i}.rs b/src/f{i}.rs\n+++ b/src/f{i}.rs\n");
        body.push_str(&"m".repeat(bytes));
        v.push(Turn::tool_result(&format!("src/f{i}.rs"), body));
        v.push(Turn::new(
            "assistant",
            format!("We decided to clamp at the boundary in step {i}. TODO: rerun the test."),
        ));
    }
    v
}

#[test]
fn compaction_below_the_threshold_moves_nothing() {
    let turns = conversation(3, 1_000);
    let out = compact(&turns, 48_000, 6, 64, 40);
    assert_eq!(out.folded, 0);
    assert_eq!(out.turns, turns);
    assert_eq!(out.bytes_after, out.bytes_before);
}

#[test]
fn compaction_is_disabled_at_a_zero_threshold() {
    let turns = conversation(30, 4_000);
    let out = compact(&turns, 0, 6, 64, 40);
    assert_eq!(out.folded, 0);
}

#[test]
fn compaction_folds_old_turns_and_keeps_the_recent_ones_verbatim() {
    let turns = conversation(60, 4_000);
    let out = compact(&turns, 48_000, 6, 64, 40);
    assert!(out.folded > 0);
    assert!(out.bytes_after < out.bytes_before);
    // Layout: system prompt, then the brief verbatim, then the digest, then the
    // recent turns verbatim. The instructions must never be replaced by a
    // summary of themselves.
    assert_eq!(out.turns[0].role, "system");
    assert_eq!(out.turns[0].content, "You are the AUTHOR.");
    assert!(out.turns[1].content.starts_with("TASK:"), "brief survives");
    assert!(is_digest(&out.turns[2]), "digest follows the brief");
    let tail = &out.turns[out.turns.len() - 6..];
    assert_eq!(tail, &turns[turns.len() - 6..]);
    assert!(
        out.turns.iter().any(|t| t.content.starts_with("TASK:")),
        "the brief survives compaction"
    );
}

#[test]
fn the_digest_names_files_decisions_and_todos() {
    let turns = conversation(60, 4_000);
    let out = compact(&turns, 48_000, 6, 64, 40);
    let digest = &out
        .turns
        .iter()
        .find(|t| is_digest(t))
        .expect("a digest")
        .content;
    assert!(digest.contains("Files touched:"), "{digest}");
    assert!(digest.contains("src/f0.rs"));
    assert!(digest.contains("Decisions:"));
    assert!(digest.contains("Decided") || digest.contains("decided"));
    assert!(digest.contains("Open todos:"));
    assert!(digest.contains("TODO"));
}

#[test]
fn compaction_twice_keeps_exactly_one_digest() {
    // The pre-fix code folded a digest into a fresh digest, so every pass
    // nested one level deeper and the conversation grew instead of shrinking.
    let turns = conversation(60, 4_000);
    let once = compact(&turns, 48_000, 6, 64, 40);
    let digest_count = once.turns.iter().filter(|t| is_digest(t)).count();
    assert_eq!(digest_count, 1);
    let twice = compact(&once.turns, 1, 6, 64, 40);
    assert_eq!(
        twice.turns.iter().filter(|t| is_digest(t)).count(),
        1,
        "a second pass must reuse the digest, not nest one inside another"
    );
    let once_digest = once.turns.iter().find(|t| is_digest(t)).unwrap();
    let twice_digest = twice.turns.iter().find(|t| is_digest(t)).unwrap();
    assert_eq!(
        twice_digest.content, once_digest.content,
        "unchanged digest"
    );
    // The pinned head and the verbatim tail are untouched by the second pass.
    assert_eq!(twice.turns[0].content, once.turns[0].content);
    assert_eq!(twice.turns[1].content, once.turns[1].content);
}

#[test]
fn a_carried_digest_keeps_its_files_and_todos() {
    let mut turns = conversation(20, 4_000);
    turns.push(Turn::new(
        "system",
        digest_for(&["src/deep.rs"], &["TODO: audit"]),
    ));
    for i in 0..30 {
        let name = format!("src/new{i}.rs");
        let body = format!(
            "diff --git a/{name} b/{name}\n+++ b/{name}\n{}",
            "m".repeat(4_000)
        );
        turns.push(Turn::tool_result(&name, body));
        turns.push(Turn::new("assistant", "We must keep going."));
    }
    // A wide cap so the carried-vs-new distinction is not masked by truncation.
    let out = compact(&turns, 48_000, 6, 256, 256);
    let digest = &out
        .turns
        .iter()
        .find(|t| is_digest(t))
        .expect("a digest")
        .content;
    assert_eq!(out.turns.iter().filter(|t| is_digest(t)).count(), 1);
    assert!(digest.contains("src/deep.rs"), "carried file: {digest}");
    assert!(digest.contains("TODO: audit"), "carried todo: {digest}");
    // Newly folded work is represented (the list is capped, so assert on the
    // fact that new files are present rather than on a specific index).
    assert!(digest.contains("src/new"), "new work folded in: {digest}");
}

#[test]
fn a_rendered_digest_round_trips_through_the_parser() {
    // `digest_from_render` must recover what `render` wrote, or a carried
    // digest silently loses its lists and its turn count.
    let d = Digest {
        files: vec!["src/a.rs".into(), "src/b.rs".into()],
        decisions: vec!["We decided to clamp".into()],
        open_todos: vec!["TODO: rerun".into()],
        turns: 37,
        bytes_before: 102_400,
        absorbed_digests: 0,
    };
    let back = digest_from_render(&d.render());
    assert_eq!(back.files, d.files);
    assert_eq!(back.decisions, d.decisions);
    assert_eq!(back.open_todos, d.open_todos);
    assert_eq!(back.turns, 37, "the turn count is at index 4, not 3 or 5");
}

#[test]
fn carrying_a_digest_does_not_inflate_the_reported_span() {
    // The carried digest's own turns/bytes describe work that is no longer in
    // the conversation. Adding them to the fresh counts makes the header claim
    // more than this pass saw, unbounded across passes.
    let mut turns = conversation(20, 4_000);
    turns.push(Turn::new(
        "system",
        digest_for_count(&["src/deep.rs"], 100, 900_000),
    ));
    for i in 0..30 {
        let name = format!("src/new{i}.rs");
        let body = format!(
            "diff --git a/{name} b/{name}\n+++ b/{name}\n{}",
            "m".repeat(4_000)
        );
        turns.push(Turn::tool_result(&name, body));
        turns.push(Turn::new("assistant", "We must keep going."));
    }
    let out = compact(&turns, 48_000, 6, 256, 256);
    let digest = out.turns.iter().find(|t| is_digest(t)).unwrap();
    let parsed = digest_from_render(&digest.content);
    // This pass folded 60 turns; the carried digest claimed 100 of its own.
    assert_eq!(
        parsed.turns, out.folded,
        "the header reports this pass's span, not the prior digest's history"
    );
    assert!(
        parsed.bytes_before < 900_000,
        "the prior digest's byte total is not added in"
    );
    assert_eq!(parsed.absorbed_digests, 1, "the absorption is disclosed");
    // The lists still carry the earlier work.
    assert!(parsed.files.iter().any(|f| f == "src/deep.rs"));
}

#[test]
fn repeated_passes_do_not_grow_the_digest_header() {
    let turns = conversation(120, 4_000);
    let first = compact(&turns, 48_000, 6, 256, 256);
    let d1 = digest_from_render(&first.turns.iter().find(|t| is_digest(t)).unwrap().content);
    let mut second_in = first.turns.clone();
    second_in.push(Turn::new("assistant", "z".repeat(200_000)));
    let second = compact(&second_in, 1, 6, 256, 256);
    let d2 = digest_from_render(&second.turns.iter().find(|t| is_digest(t)).unwrap().content);
    assert!(
        d2.turns <= d1.turns + 2,
        "a second pass must not inflate the count: {} -> {}",
        d1.turns,
        d2.turns
    );
}

fn digest_for_count(files: &[&str], turns: usize, bytes: u64) -> String {
    Digest {
        files: files.iter().map(|s| s.to_string()).collect(),
        decisions: vec![],
        open_todos: vec![],
        turns,
        bytes_before: bytes,
        absorbed_digests: 0,
    }
    .render()
}

fn digest_for(files: &[&str], todos: &[&str]) -> String {
    Digest {
        files: files.iter().map(|s| s.to_string()).collect(),
        decisions: vec![],
        open_todos: todos.iter().map(|s| s.to_string()).collect(),
        turns: 12,
        bytes_before: 48_000,
        absorbed_digests: 0,
    }
    .render()
}

#[test]
fn a_short_conversation_with_nothing_foldable_is_unchanged() {
    let turns = vec![
        Turn::new("system", "s"),
        Turn::new("user", "task"),
        Turn::new("assistant", "ok"),
    ];
    let out = compact(&turns, 1, 3, 64, 40);
    assert_eq!(out.folded, 0);
    assert_eq!(out.turns, turns);
}

#[test]
fn the_brief_is_never_folded() {
    let mut turns = vec![Turn::new("system", "s"), Turn::new("user", "THE BRIEF")];
    for _ in 0..60 {
        turns.push(Turn::new("assistant", "y".repeat(4_000)));
    }
    let out = compact(&turns, 1_000, 4, 64, 40);
    assert!(out.turns.iter().any(|t| t.content == "THE BRIEF"));
}

#[test]
fn is_brief_is_bounds_safe() {
    let turns = vec![Turn::new("user", "a")];
    assert!(is_brief(&turns, 0));
    assert!(!is_brief(&turns, 9), "out of range is not the brief");
    assert!(!is_brief(&[], 0));
    let digest = Turn::new("system", Digest::default().render());
    assert!(!is_brief(&[digest], 0));
}

#[test]
fn squash_never_exceeds_its_budget() {
    let long = "word ".repeat(200);
    let out = squash(&long);
    assert!(out.len() <= SQUASH_MAX, "{} bytes", out.len());
    assert!(out.ends_with("..."));
    // A single word longer than the budget is cut, not dropped.
    let one = squash(&"x".repeat(500));
    assert!(one.len() <= SQUASH_MAX);
    assert!(one.ends_with("..."));
    // Multi-byte content is cut on a char boundary and still bounded.
    let jp = squash(&"日本語".repeat(200));
    assert!(jp.len() <= SQUASH_MAX);
    assert!(std::str::from_utf8(jp.as_bytes()).is_ok());
    // Short lines pass through unchanged.
    assert_eq!(squash("  short   line "), "short line");
}

#[test]
fn a_leading_word_longer_than_the_budget_is_cut_not_dropped() {
    // A digest line whose first token is a long path or URL is the informative
    // case: the old loop broke before writing anything and returned "...", so
    // the file the agent had to re-read was lost from the digest entirely.
    let path = format!("/home/jperlow/{}/src/main.rs", "deep/".repeat(60));
    let out = squash(&format!(
        "{path} changed because the input ran past the limit"
    ));
    assert!(out.len() <= SQUASH_MAX, "{} bytes", out.len());
    assert!(out.starts_with("/home/jperlow/"), "the path is kept: {out}");
    assert!(out.ends_with("..."), "{out}");
    // Multi-byte leading word: cut on a char boundary, never mid-character.
    let jp = squash(&format!("{} の説明", "日本語".repeat(100)));
    assert!(jp.len() <= SQUASH_MAX);
    assert!(jp.starts_with("日本語"));
    assert!(jp.ends_with("..."));
    // A normal sentence still stops at a word boundary.
    let words = squash(&format!("first {} tail", "word ".repeat(100)));
    assert!(words.starts_with("first word"));
    assert!(words.len() <= SQUASH_MAX);
}

#[test]
fn strip_todo_tail_handles_non_ascii_and_byte_aligned_markers() {
    // `to_ascii_lowercase` is 1:1 on bytes, but the slice must still be on a
    // char boundary of the ORIGINAL string; a multi-byte sentence before the
    // marker used to be a panic path.
    assert_eq!(
        strip_todo_tail("Decided to clamp 日本語 here. TODO: rerun"),
        "Decided to clamp 日本語 here"
    );
    assert_eq!(
        strip_todo_tail("We will ship 😀 it FIXME: later"),
        "We will ship 😀 it"
    );
    // A marker at index 0 is not a trailing clause.
    assert_eq!(strip_todo_tail("TODO: everything"), "TODO: everything");
    // Nothing to strip.
    assert_eq!(strip_todo_tail("no marker here"), "no marker here");
}

#[test]
fn a_multibyte_decision_line_folds_without_panicking() {
    // Whole-path check: a conversation of CJK/emoji assistant lines goes
    // through digest_turns (squash + strip_todo_tail) and produces files.
    let mut turns = conversation(6, 2_000);
    for i in 0..4 {
        turns.push(Turn::new(
            "assistant",
            format!("決定 {i}: 境界でクランプする必要があります because 丸め. TODO: 再実行"),
        ));
    }
    let out = compact(&turns, 1_000, 2, 64, 40);
    assert!(out.folded > 0);
    let digest = out.turns.iter().find(|t| is_digest(t)).expect("a digest");
    assert!(digest.content.contains("Decisions:") || digest.content.contains("Open todos:"));
}

#[test]
fn a_digest_in_the_verbatim_tail_stays_verbatim_instead_of_vanishing() {
    // keep_recent large enough that an existing digest lands in the tail.
    // The tail is the agent's live window: a digest sitting there is a real
    // turn in the conversation and must survive, not be absorbed and filtered
    // out (the pre-fix code deleted it, leaving only a rebuilt summary line).
    let mut turns = conversation(30, 4_000);
    turns.push(Turn::new(
        "system",
        digest_for(&["src/tail.rs"], &["TODO: tail"]),
    ));
    for i in 0..10 {
        let name = format!("src/t{i}.rs");
        let body = format!(
            "diff --git a/{name} b/{name}\n+++ b/{name}\n{}",
            "m".repeat(4_000)
        );
        turns.push(Turn::tool_result(&name, body));
    }
    let out = compact(&turns, 1, 100, 256, 256);
    // Nothing was foldable (the whole conversation is inside keep_recent), so
    // the conversation comes back byte for byte.
    assert_eq!(out.folded, 0);
    assert_eq!(out.turns, turns, "the verbatim window is untouched");
}

#[test]
fn a_tail_digest_survives_a_compaction_that_folds_earlier_turns() {
    // keep_recent window starts BEFORE the tail digest, so the turns folded are
    // all earlier; the digest plus the turns after it are the verbatim tail.
    let mut turns = conversation(20, 4_000);
    turns.push(Turn::new(
        "system",
        digest_for(&["src/tail.rs"], &["TODO: tail"]),
    ));
    for i in 0..6 {
        let name = format!("src/t{i}.rs");
        let body = format!(
            "diff --git a/{name} b/{name}\n+++ b/{name}\n{}",
            "m".repeat(4_000)
        );
        turns.push(Turn::tool_result(&name, body));
    }
    let keep = 8; // the digest + the 6 turns after it + one more
    let out = compact(&turns, 1_000, keep, 256, 256);
    assert!(out.folded > 0, "the earlier turns were folded");
    let tail = &out.turns[out.turns.len() - keep..];
    assert_eq!(
        tail,
        &turns[turns.len() - keep..],
        "tail verbatim, digest included"
    );
    assert!(
        out.turns.iter().filter(|t| is_digest(t)).count() >= 1,
        "a digest is still present"
    );
    assert!(
        out.turns.iter().any(|t| t.content.contains("src/tail.rs")),
        "the tail digest's content was not lost"
    );
}

#[test]
fn two_passes_over_a_tail_digest_do_not_duplicate_it() {
    // Idempotency still holds after the tail fix: folding the same span twice
    // leaves one digest in the head, and the tail is still byte-identical.
    let mut turns = conversation(20, 4_000);
    turns.push(Turn::new(
        "system",
        digest_for(&["src/tail.rs"], &["TODO: tail"]),
    ));
    for i in 0..6 {
        let name = format!("src/t{i}.rs");
        let body = format!(
            "diff --git a/{name} b/{name}\n+++ b/{name}\n{}",
            "m".repeat(4_000)
        );
        turns.push(Turn::tool_result(&name, body));
    }
    let once = compact(&turns, 1_000, 8, 256, 256);
    let twice = compact(&once.turns, 1_000, 8, 256, 256);
    assert_eq!(
        twice.turns, once.turns,
        "a second pass over an already-compacted conversation changes nothing"
    );
}

#[test]
fn folded_counts_only_the_turns_actually_removed() {
    // The pinned system prompt and the brief stay in the conversation verbatim,
    // so they must not be counted as folded.
    let turns = conversation(60, 4_000);
    let out = compact(&turns, 48_000, 6, 64, 40);
    let removed = turns.len() - out.turns.len() + 1; // +1 for the digest added
    assert_eq!(
        out.folded, removed,
        "folded must equal the turns removed, not the span including pinned turns"
    );
    // And the digest header agrees with `folded`.
    let d = digest_from_render(&out.turns.iter().find(|t| is_digest(t)).unwrap().content);
    assert_eq!(d.turns, out.folded, "header and field must not disagree");
}

// --- lever profiles --------------------------------------------------------

#[test]
fn deepseek_profile_compacts_inside_the_measured_window() {
    let l = Levers::DEEPSEEK;
    assert!((40_000..=60_000).contains(&l.compact_after_tokens));
    assert!(l.tool_output_cap_bytes > 0 && l.tool_output_cap_bytes <= 32_768);
    assert!(l.elide_after_turns > 0);
}

#[test]
fn minimax_profile_is_tighter_than_deepseek_and_still_enabled() {
    let d = Levers::DEEPSEEK;
    let m = Levers::MINIMAX;
    assert!(m.compact_after_tokens > 0);
    assert!(m.compact_after_tokens < d.compact_after_tokens);
    assert!(m.tool_output_cap_bytes < d.tool_output_cap_bytes);
    assert!(m.elide_after_turns <= d.elide_after_turns);
}

#[test]
fn the_other_profile_caps_and_elides_but_never_compacts() {
    // A local model has no per-token bill; a summarised history is pure
    // quality risk there.
    let o = Levers::OTHER;
    assert_eq!(o.compact_after_tokens, 0);
    assert!(o.tool_output_cap_bytes > 0);
    assert!(o.elide_after_turns > 0);
    assert_eq!(Levers::default(), Levers::OTHER);
}

#[test]
fn applying_every_lever_shrinks_a_long_conversation() {
    let turns = conversation(120, 8_000);
    let out = Levers::DEEPSEEK.apply(&turns);
    assert!(
        out.bytes_after * 4 < out.bytes_before,
        "levers should cut a 120-turn conversation to a quarter: {} -> {}",
        out.bytes_before,
        out.bytes_after
    );
}

#[test]
fn a_conversation_shrunk_below_the_threshold_is_not_compacted() {
    // Caps and elision alone can bring a conversation under the compaction
    // threshold; folding it then would summarise a prompt that is already
    // small, which only risks quality.
    let turns = conversation(60, 8_000);
    let out = Levers::DEEPSEEK.apply(&turns);
    let capped_and_elided = {
        let mut v: Vec<Turn> = turns
            .iter()
            .map(|t| {
                if t.role == "tool" {
                    cap_tool_output(t, Levers::DEEPSEEK.tool_output_cap_bytes)
                } else {
                    t.clone()
                }
            })
            .collect();
        elide_stale(
            &mut v,
            Levers::DEEPSEEK.elide_after_turns,
            Levers::DEEPSEEK.elide_min_bytes,
        );
        v
    };
    let tokens: u64 = capped_and_elided
        .iter()
        .map(|t| estimate_tokens(t.bytes()))
        .sum();
    if tokens <= Levers::DEEPSEEK.compact_after_tokens {
        assert_eq!(out.folded, 0, "under the threshold after caps/elision");
    }
    assert!(out.bytes_after < out.bytes_before);
}

#[test]
fn applying_the_levers_to_a_short_conversation_is_a_no_op() {
    let turns = conversation(2, 500);
    let out = Levers::DEEPSEEK.apply(&turns);
    assert_eq!(out.folded, 0);
    assert_eq!(out.bytes_after, out.bytes_before);
}

// --- deployment profile ----------------------------------------------------

#[test]
fn the_fleet_profile_numbers_are_the_documented_ones() {
    // The fleet numbers are the ones the fleet operator tuned; they are
    // quoted in docs/CONTEXT-OPTIMIZATION.md and in the deployable config
    // patch, so a drift in either direction is a bug.
    assert_eq!(Levers::FLEET_DEEPSEEK.tool_output_cap_bytes, 16_384);
    assert_eq!(Levers::FLEET_DEEPSEEK.elide_after_turns, 8);
    assert_eq!(Levers::FLEET_DEEPSEEK.elide_min_bytes, 2_048);
    assert_eq!(Levers::FLEET_DEEPSEEK.compact_after_tokens, 48_000);
    assert_eq!(Levers::FLEET_DEEPSEEK.keep_recent_turns, 6);
    assert_eq!(Levers::FLEET_DEEPSEEK.max_context_tokens, 131_072);

    assert_eq!(Levers::FLEET_MINIMAX.tool_output_cap_bytes, 12_288);
    assert_eq!(Levers::FLEET_MINIMAX.elide_after_turns, 6);
    assert_eq!(Levers::FLEET_MINIMAX.compact_after_tokens, 32_000);
    assert_eq!(Levers::FLEET_MINIMAX.max_context_tokens, 204_800);

    assert_eq!(Levers::FLEET_OTHER.compact_after_tokens, 0);
    assert_eq!(Levers::FLEET_OTHER.max_context_tokens, 0);
}

#[test]
fn the_standalone_profile_numbers_are_looser_than_the_fleet_ones() {
    // A single operator is not paying a fleet-scale token bill, so the
    // working set is kept much looser: bigger caps, later compaction, and
    // more of the recent turns kept verbatim.
    assert_eq!(
        Levers::STANDALONE_DEEPSEEK.tool_output_cap_bytes,
        Levers::FLEET_DEEPSEEK.tool_output_cap_bytes * 2
    );
    assert_eq!(
        Levers::STANDALONE_DEEPSEEK.compact_after_tokens,
        Levers::FLEET_DEEPSEEK.compact_after_tokens * 2
    );
    assert_eq!(
        Levers::STANDALONE_DEEPSEEK.keep_recent_turns,
        Levers::FLEET_DEEPSEEK.keep_recent_turns + 4
    );
    assert_eq!(
        Levers::STANDALONE_MINIMAX.tool_output_cap_bytes,
        Levers::FLEET_MINIMAX.tool_output_cap_bytes * 2
    );
    assert_eq!(Levers::STANDALONE_OTHER.compact_after_tokens, 0);
}

#[test]
fn the_profile_gate_selects_the_levers_on_the_right_numbers() {
    assert_eq!(
        Levers::for_model(ContextProfile::Fleet, "deepseek-flash"),
        Levers::FLEET_DEEPSEEK
    );
    assert_eq!(
        Levers::for_model(ContextProfile::Standalone, "deepseek-flash"),
        Levers::STANDALONE_DEEPSEEK
    );
    // The namespace in front of the model id is ignored.
    assert_eq!(
        Levers::for_model(ContextProfile::Fleet, "azure_ai/FW-DeepSeek-V4-Flash"),
        Levers::FLEET_DEEPSEEK
    );
    // An unknown provider family is OTHER under either profile.
    assert_eq!(
        Levers::for_model(ContextProfile::Fleet, "qwen38"),
        Levers::FLEET_OTHER
    );
    assert_eq!(
        Levers::for_model(ContextProfile::Standalone, "qwen38"),
        Levers::STANDALONE_OTHER
    );
}

#[test]
fn an_unknown_profile_name_is_not_a_guess() {
    assert_eq!(ContextProfile::named("cluster"), None);
    assert_eq!(ContextProfile::named("Fleet"), Some(ContextProfile::Fleet));
    assert_eq!(
        ContextProfile::named(" standalone "),
        Some(ContextProfile::Standalone)
    );
}

#[test]
fn the_fleet_profile_turns_the_levers_on_and_standalone_leaves_them_off() {
    assert!(ContextProfile::Fleet.default_enabled());
    assert!(!ContextProfile::Standalone.default_enabled());
}

// --- fitting a prompt to the provider's window ------------------------------

#[test]
fn a_prompt_that_already_fits_is_left_alone() {
    let turns = conversation(2, 500);
    let fit = fit_to_window(&turns, 100_000);
    assert_eq!(fit.action, WindowAction::AlreadyFits);
    assert_eq!(fit.turns.len(), turns.len());
    assert_eq!(
        fit.tokens,
        estimate_tokens(turns.iter().map(Turn::bytes).sum())
    );
}

#[test]
fn no_configured_window_means_no_trimming() {
    // A window of 0 is "no window stated", NOT "a window of zero tokens".
    let turns = conversation(40, 8_000);
    let fit = fit_to_window(&turns, 0);
    assert_eq!(fit.action, WindowAction::AlreadyFits);
    assert_eq!(fit.turns.len(), turns.len());
}

#[test]
fn an_oversized_prompt_is_elided_until_it_fits() {
    let turns = conversation(40, 8_000);
    let before = estimate_tokens(turns.iter().map(Turn::bytes).sum());
    let fit = fit_to_window(&turns, before / 2);
    assert_eq!(fit.action, WindowAction::Elided);
    assert!(
        fit.tokens <= before / 2,
        "the fit must land under the window"
    );
    assert!(
        fit.turns.iter().any(is_elided),
        "the tool outputs were replaced by stubs"
    );
    // The brief and the system prompt survive: a prompt that lost the task
    // is not a smaller task.
    assert!(fit.turns.iter().any(|t| t.role == "user"));
}

#[test]
fn a_prompt_that_cannot_fit_even_after_compaction_fails_rather_than_truncating() {
    // A window smaller than the pinned head and the brief alone.
    let turns = conversation(40, 8_000);
    let fit = fit_to_window(&turns, 1);
    assert_eq!(fit.action, WindowAction::TooLarge);
}

#[test]
fn fitting_to_the_window_never_grows_the_prompt() {
    let turns = conversation(30, 4_000);
    for window in [1u64, 10, 1_000, 10_000, 100_000] {
        let fit = fit_to_window(&turns, window);
        assert!(
            fit.tokens <= estimate_tokens(turns.iter().map(Turn::bytes).sum()),
            "window {window} grew the prompt"
        );
    }
}

#[test]
fn folding_a_single_turn_that_fits_is_a_fit_not_too_large() {
    // One oversized turn sits between the pinned head and the live tail, so
    // the fold replaces exactly ONE turn with its digest: the turn count is
    // unchanged, yet the prompt now fits. That is a fit, and refusing it as
    // too large would refuse a call the provider would accept.
    let turns = vec![
        Turn::new("system", "You are the author."),
        Turn::new("user", "Fix the failing test."),
        Turn::new("assistant", "I read the whole module. ".repeat(4_000)),
        Turn::new("assistant", "Next I will run the tests."),
        Turn::new("user", "What did you decide?"),
    ];
    let before = estimate_tokens(turns.iter().map(Turn::bytes).sum());
    let window = 4_000;
    assert!(before > window, "the fixture must start over the window");
    let fit = fit_to_window(&turns, window);
    assert_eq!(fit.turns.len(), turns.len(), "one turn became one digest");
    assert!(
        fit.tokens <= window,
        "the folded prompt fits: {}",
        fit.tokens
    );
    assert_eq!(fit.action, WindowAction::Compacted);
}
