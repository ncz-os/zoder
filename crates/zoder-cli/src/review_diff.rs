//! Deterministic helpers for reviewing large diffs.
//!
//! Three problems this module solves, all without a model in the loop:
//!
//! 1. **Generated-file exclusion.** `--exclude <glob>` (repeatable), the
//!    `[review].exclude` config list, and a repo-root `.zoderignore` file all
//!    drop matching paths from the diff *and* from the size check, while
//!    reporting how many files/bytes were dropped and which pattern matched.
//!    A pattern with no `/` matches at any depth; a leading `/` anchors it to
//!    the repository root (see [`glob_match`]).
//! 2. **Chunk-aware context.** When a diff is split across several reviewer
//!    requests, [`build_diff_map`] emits a compact, deterministic map of every
//!    file's +/- counts and its added/removed definitions (plus rename pairs).
//!    The map is prepended to every chunk so a reviewer never reports a symbol
//!    as missing when it was merely defined in another chunk.
//! 3. **Configurable size caps.** [`DEFAULT_MAX_DIFF_BYTES`] (120000) and
//!    [`DEFAULT_MAX_HUNK_BYTES`] (9000) are only defaults; a CLI flag beats the
//!    `[review]` config key, which beats the default. An oversized single hunk
//!    is split deterministically into ordered sub-hunks at line boundaries
//!    (each labelled `part k/n of <file>`), unless splitting is disabled.
//!
//! Everything in here is pure except [`load_zoderignore`],
//! [`load_zoderignore_at`] and [`repo_root`], which read the repository.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::bail;
use zoder_core::config::RouteReviewDefaults;

/// Historical total-diff cap, kept as the default so behavior is unchanged
/// when neither the flag nor the config key is set.
pub const DEFAULT_MAX_DIFF_BYTES: usize = 120_000;
/// Historical per-hunk cap, kept as the default.
pub const DEFAULT_MAX_HUNK_BYTES: usize = 9_000;
/// Hard ceiling for the diff map. Larger maps are truncated with a count so
/// the per-chunk prompt stays bounded.
pub const DIFF_MAP_MAX_BYTES: usize = 4_096;
/// Historical maximum number of reviewer chunks. Derived caps can raise it.
pub const DEFAULT_MAX_REVIEW_CHUNKS: usize = 24;
/// Number of trailing context lines repeated at the start of the next part
/// when an oversized hunk is split. Only context (` `) lines are repeated, so
/// the union of the parts' added/removed lines is still exactly the original
/// hunk.
const HUNK_OVERLAP_LINES: usize = 3;
/// Cap on definitions listed per file in the diff map.
const MAX_DEFS_PER_FILE: usize = 40;

/// Resolve a size cap with flag-over-config-over-default precedence.
pub fn resolve_limit(flag: Option<usize>, config: Option<usize>, default: usize) -> usize {
    flag.or(config).unwrap_or(default)
}

/// Resolve a size cap with full per-route precedence:
/// CLI flag > `[review.route_defaults.<model>].*` > `[review].*` > default.
///
/// Precedence matrix:
///
/// | Flag | Route | Config | Result |
/// | :--- | :--- | :--- | :--- |
/// | Some(F) | - | - | F |
/// | Some(F) | Some(R) | - | F |
/// | Some(F) | Some(R) | Some(C) | F |
/// | None | Some(R) | - | R |
/// | None | Some(R) | Some(C) | R |
/// | None | None | Some(C) | C |
/// | None | None | None | default |
///
/// `route` is the reviewer-specific value (already looked up for the resolved
/// reviewer model), so a caller only has to pass the three `Option`s it holds.
pub fn resolve_limit_for_route(
    flag: Option<usize>,
    route: Option<usize>,
    config: Option<usize>,
    default: usize,
) -> usize {
    resolve_limit(flag.or(route), config, default)
}

/// Look up the per-route review defaults for a reviewer model id.
///
/// Matching is exact first, then by the basename after the last `/`, so a
/// `[review.route_defaults.nemotron-3-ultra-550b-a55b]` entry matches the
/// served id `nvidia/nemotron-3-ultra-550b-a55b` without the operator having to
/// spell the provider prefix. The exact key always wins over a basename match.
///
/// This lookup provides the `Route` component in the precedence matrix
/// used by `resolve_limit_for_route`.
pub fn route_default_for<'a>(
    route_defaults: &'a BTreeMap<String, RouteReviewDefaults>,
    model: &str,
) -> Option<&'a RouteReviewDefaults> {
    if model.is_empty() {
        return None;
    }
    if let Some(d) = route_defaults.get(model) {
        return Some(d);
    }
    let base = model.rsplit('/').next().unwrap_or(model);
    if base != model {
        if let Some(d) = route_defaults.get(base) {
            return Some(d);
        }
    }
    None
}

/// Effective review sizing for one reviewer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReviewCaps {
    pub max_hunk_bytes: usize,
    pub max_diff_bytes: usize,
    pub max_chunks: usize,
    /// Per-route output-token floor, when configured.
    pub max_tokens_floor: Option<u32>,
    /// True when a `[review.route_defaults]` entry matched this reviewer.
    pub from_route: bool,
}

/// Resolve the sizing for `model` with precedence
/// CLI flag > `[review.route_defaults.<model>]` > `[review]` > built-in
/// default (9000 / 120000; chunks derived from the two caps).
///
/// Precedence matrix:
///
/// | Flag | Route | Config | Result |
/// | :------ | :--- | :--- | :--- |
/// | Some(F) | - | - | F |
/// | Some(F) | Some(R) | - | F |
/// | Some(F) | Some(R) | Some(C) | F |
/// | None | Some(R) | - | R |
/// | None | Some(R) | Some(C) | R |
/// | None | None | Some(C) | C |
/// | None | None | None | default |
pub fn resolve_review_caps(
    flag_hunk: Option<usize>,
    flag_diff: Option<usize>,
    cfg: Option<&zoder_core::config::ReviewConfig>,
    model: Option<&str>,
) -> ReviewCaps {
    let route = match (cfg, model) {
        (Some(c), Some(m)) => route_default_for(&c.route_defaults, m),
        _ => None,
    };
    let max_hunk_bytes = resolve_limit_for_route(
        flag_hunk,
        route.and_then(|r| r.max_hunk_bytes),
        cfg.and_then(|c| c.max_hunk_bytes),
        DEFAULT_MAX_HUNK_BYTES,
    );
    let max_diff_bytes = resolve_limit_for_route(
        flag_diff,
        route.and_then(|r| r.max_diff_bytes),
        cfg.and_then(|c| c.max_diff_bytes),
        DEFAULT_MAX_DIFF_BYTES,
    );
    let max_chunks = route
        .and_then(|r| r.max_chunks)
        .filter(|n| *n > 0)
        .unwrap_or_else(|| derived_max_chunks(max_diff_bytes, max_hunk_bytes));
    ReviewCaps {
        max_hunk_bytes,
        max_diff_bytes,
        max_chunks,
        max_tokens_floor: route.and_then(|r| r.max_tokens),
        from_route: route.is_some(),
    }
}

/// Derive how many reviewer chunks a total cap implies (with slack), never
/// below the historical floor so the default path is unchanged.
pub fn derived_max_chunks(max_diff_bytes: usize, max_hunk_bytes: usize) -> usize {
    let per_chunk = max_hunk_bytes.max(1);
    let implied = max_diff_bytes / per_chunk + 4;
    implied.max(DEFAULT_MAX_REVIEW_CHUNKS)
}

// ---------------------------------------------------------------------------
// Glob matching
// ---------------------------------------------------------------------------

/// Match `path` (repo-relative, `/`-separated) against a gitignore-style glob.
///
/// * `*` matches any run of characters within one path segment.
/// * `?` matches one character within a segment.
/// * `**` matches any number of whole segments.
/// * A pattern with no `/` matches the path's basename at any depth
///   (`*.min.js` excludes `dist/app.min.js`).
/// * A leading `/` anchors the pattern to the repository root, so
///   `/docs/*.md` matches `docs/index.md` but never `src/docs/index.md`.
///   Without the leading `/` the same pattern matches at any depth.
/// * A trailing `/` means "this directory and everything beneath"
///   (`generated/` excludes `generated/a/b.json`).
/// * A pattern containing another `/` starts at the first path segment:
///   `generated/` matches `generated/a/b.json` but not
///   `src/generated/a/b.json`, and `src/*.rs` matches `src/lib.rs` but not
///   `nested/src/lib.rs`.
pub fn glob_match(pattern: &str, path: &str) -> bool {
    let mut pat = pattern.trim().to_string();
    if pat.is_empty() {
        return false;
    }
    let anchored = pat.starts_with('/');
    pat = pat
        .trim_start_matches('/')
        .trim_end_matches('/')
        .to_string();
    if pat.is_empty() {
        return false;
    }
    if pattern.trim_end().ends_with('/') {
        pat.push_str("/**");
    }
    let path = path.trim_start_matches("./");
    let vseg: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if vseg.is_empty() {
        return false;
    }
    let pseg: Vec<&str> = pat.split('/').filter(|s| !s.is_empty()).collect();
    if pseg.is_empty() {
        return false;
    }
    if pseg.len() == 1 && !anchored && !pat.contains('/') {
        // No slash in the pattern: match the basename at any depth.
        return vseg.last().is_some_and(|base| segment_match(pseg[0], base));
    }
    match_segments(&pseg, &vseg)
}

fn match_segments(pat: &[&str], path: &[&str]) -> bool {
    match pat.first() {
        None => path.is_empty(),
        Some(&"**") => {
            // `**` consumes zero or more whole segments.
            match_segments(&pat[1..], path) || (!path.is_empty() && match_segments(pat, &path[1..]))
        }
        Some(seg) => match path.first() {
            Some(first) => segment_match(seg, first) && match_segments(&pat[1..], &path[1..]),
            None => false,
        },
    }
}

/// `*`/`?` matcher over a single path segment.
fn segment_match(pat: &str, value: &str) -> bool {
    let p = pat.as_bytes();
    let v = value.as_bytes();
    let (mut pi, mut vi) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut star_value = 0usize;
    while vi < v.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == v[vi]) {
            pi += 1;
            vi += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star = Some(pi);
            pi += 1;
            star_value = vi;
        } else if let Some(sp) = star {
            pi = sp + 1;
            star_value += 1;
            vi = star_value;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

// ---------------------------------------------------------------------------
// Diff parsing
// ---------------------------------------------------------------------------

/// File-section starts: index 0 plus the byte after each `\ndiff --git `.
///
/// Shared with the acquisition-side section filter (`drop_matching_diff_sections`
/// in `agentic.rs`) so both apply the same file boundaries.
pub(crate) fn section_starts(diff: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    starts.extend(diff.match_indices("\ndiff --git ").map(|(i, _)| i + 1));
    starts
}

fn sections(diff: &str) -> Vec<&str> {
    let starts = section_starts(diff);
    let mut out = Vec::with_capacity(starts.len());
    for (i, start) in starts.iter().enumerate() {
        let end = starts.get(i + 1).copied().unwrap_or(diff.len());
        out.push(&diff[*start..end]);
    }
    out
}

/// Repo-relative paths of every file the diff touches, deduplicated and
/// sorted lexicographically so downstream display is stable regardless of
/// section order in the diff. Rename pairs (a pre-image `---` header with a
/// different post-image `+++` header) map to the post-image path.
pub fn touched_paths(diff: &str) -> Vec<String> {
    let mut out: BTreeSet<String> = BTreeSet::new();
    for section in sections(diff) {
        // Prefer the post-image path (`+++`), including when a rename changes
        // the file path. Fall back to the pre-image only when the post-image is
        // absent (`/dev/null` in a deletion).
        if let Some(path) = section_path(section) {
            out.insert(path);
        }
    }
    out.into_iter().collect()
}

/// Repo-relative path for one diff section, taken from the `+++`/`---` header
/// (or `/dev/null` for pure adds/deletes). `None` when the section carries no
/// path (e.g. a leading preamble).
pub(crate) fn section_path(section: &str) -> Option<String> {
    let mut minus: Option<&str> = None;
    let mut plus: Option<&str> = None;
    for line in section.lines() {
        if line.starts_with("@@") {
            break;
        }
        if minus.is_none() {
            if let Some(rest) = line.strip_prefix("--- ") {
                minus = Some(rest);
            }
        }
        if let Some(rest) = line.strip_prefix("+++ ") {
            plus = Some(rest);
            break;
        }
    }
    // Prefer the post-image path, but fall back to the pre-image path when the
    // post-image is `/dev/null` (a deletion). Previously `plus.or(minus)` fed
    // `/dev/null` into `clean_git_path`, which returns `None`, so a deleted
    // file had no path at all: it could not be excluded, was skipped by the
    // diff map, and any split part label carried an empty path.
    plus.and_then(clean_git_path)
        .or_else(|| minus.and_then(clean_git_path))
}

fn clean_git_path(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() || raw == "/dev/null" {
        return None;
    }
    let unquoted = if raw.starts_with('"') {
        unquote_git_path(raw)
    } else {
        raw.to_string()
    };
    let stripped = unquoted
        .strip_prefix("a/")
        .or_else(|| unquoted.strip_prefix("b/"))
        .unwrap_or(&unquoted);
    Some(stripped.to_string())
}

/// Minimal git C-style path unquoting: surrounding quotes plus `\"`, `\\`,
/// `\t`, `\n`, `\r`, and octal escapes. Non-quoted paths are returned
/// verbatim.
///
/// Git quotes every non-ASCII byte of a path as a separate octal escape
/// (`caf\303\251.txt` is `café.txt`), so the escapes are decoded into BYTES
/// and the result is decoded as UTF-8 once at the end. Pushing each escape as
/// its own `char` produced Latin-1 mojibake (`cafÃ©.txt`), which then failed
/// to match `--exclude` / `.zoderignore` globs and mislabelled split parts.
fn unquote_git_path(raw: &str) -> String {
    let inner = raw
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(raw);
    let bytes = inner.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'"' => {
                    out.push(b'"');
                    i += 2;
                }
                b'\\' => {
                    out.push(b'\\');
                    i += 2;
                }
                b't' => {
                    out.push(b'\t');
                    i += 2;
                }
                b'n' => {
                    out.push(b'\n');
                    i += 2;
                }
                b'r' => {
                    out.push(b'\r');
                    i += 2;
                }
                b'0'..=b'7' => {
                    // Up to three octal digits encode one byte (<= 0o377).
                    let mut val = 0u32;
                    let mut n = 0;
                    while n < 3
                        && i + 1 + n < bytes.len()
                        && (b'0'..=b'7').contains(&bytes[i + 1 + n])
                    {
                        val = val * 8 + u32::from(bytes[i + 1 + n] - b'0');
                        n += 1;
                    }
                    if let Ok(b) = u8::try_from(val) {
                        out.push(b);
                    }
                    i += 1 + n;
                }
                other => {
                    out.push(other);
                    i += 2;
                }
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    match String::from_utf8(out) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    }
}

// ---------------------------------------------------------------------------
// Exclusion
// ---------------------------------------------------------------------------

/// A file dropped from the diff by [`filter_diff`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExcludedFile {
    pub path: String,
    pub bytes: usize,
    pub pattern: String,
}

/// Summary of everything [`filter_diff`] removed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExclusionReport {
    pub files: Vec<ExcludedFile>,
    pub bytes: usize,
}

impl ExclusionReport {
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Human-readable one-block summary for the review output / dry-run.
    pub fn render(&self) -> String {
        if self.files.is_empty() {
            return String::new();
        }
        let mut out = format!(
            "excluded {} file(s), {} bytes, from review",
            self.files.len(),
            self.bytes
        );
        for f in &self.files {
            out.push_str(&format!(
                "\n  - {} ({} bytes) matched `{}`",
                f.path, f.bytes, f.pattern
            ));
        }
        out
    }
}

/// Drop every diff section whose path matches one of `patterns`. Returns the
/// filtered diff (byte-for-byte identical to the input minus the dropped
/// sections) and a report naming the matched pattern for each dropped file.
///
/// Pattern semantics come from [`glob_match`]: a pattern with no `/` matches at
/// any depth, a leading `/` anchors to the repository root, and a trailing `/`
/// selects a directory and everything beneath it. Unanchored patterns that
/// contain another `/` start at the first path segment.
pub fn filter_diff(diff: &str, patterns: &[String]) -> (String, ExclusionReport) {
    let mut report = ExclusionReport::default();
    if patterns.is_empty() {
        return (diff.to_string(), report);
    }
    let mut out = String::with_capacity(diff.len());
    for section in sections(diff) {
        let path = section_path(section);
        let matched = path
            .as_ref()
            .and_then(|p| patterns.iter().find(|pat| glob_match(pat, p)));
        match (path, matched) {
            (Some(path), Some(pattern)) => {
                report.bytes += section.len();
                report.files.push(ExcludedFile {
                    path,
                    bytes: section.len(),
                    pattern: pattern.clone(),
                });
            }
            _ => out.push_str(section),
        }
    }
    (out, report)
}

/// Read repository-relative exclude globs from `<root>/.zoderignore`.
/// Blank lines and `#` comments are ignored. A missing file yields no patterns.
pub fn load_zoderignore(root: &Path) -> Vec<String> {
    let path = root.join(".zoderignore");
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    parse_zoderignore(&raw)
}

/// Read repository-relative exclude globs from `<rev>:.zoderignore` in the git
/// repository at `cwd`.
///
/// Branch/base review scopes use this so a change cannot exempt itself: the
/// branch's own `.zoderignore` additions/edits are part of the diff under
/// review and must not take effect until the base moves. A revision with no
/// `.zoderignore`, a non-git `cwd`, or any git failure yields no patterns (the
/// caller's explicit `--exclude` / `[review].exclude` still apply).
pub fn load_zoderignore_at(cwd: &Path, rev: &str) -> Vec<String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["show", &format!("{rev}:.zoderignore")])
        .output();
    match out {
        Ok(o) if o.status.success() => parse_zoderignore(&String::from_utf8_lossy(&o.stdout)),
        _ => Vec::new(),
    }
}

/// Parse `.zoderignore` text: trim, drop blanks and `#` comments.
fn parse_zoderignore(raw: &str) -> Vec<String> {
    raw.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(str::to_string)
        .collect()
}

/// Resolve the repository root for `cwd`, falling back to `cwd` itself.
pub fn repo_root(cwd: &Path) -> std::path::PathBuf {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--show-toplevel"])
        .output();
    match out {
        Ok(o) if o.status.success() => {
            let s = String::from_utf8_lossy(&o.stdout);
            let s = s.trim();
            if s.is_empty() {
                cwd.to_path_buf()
            } else {
                std::path::PathBuf::from(s)
            }
        }
        _ => cwd.to_path_buf(),
    }
}

// ---------------------------------------------------------------------------
// Diff map
// ---------------------------------------------------------------------------

/// Build the compact, deterministic map prepended to every reviewer chunk.
/// Covers all files in `diff` (not just one chunk): per-file +/- counts,
/// added/removed definitions, and removed->added rename/replacement pairs.
pub fn build_diff_map(diff: &str) -> String {
    let mut blocks: Vec<String> = Vec::new();
    for section in sections(diff) {
        let Some(path) = section_path(section) else {
            continue;
        };
        let (added, removed, add_defs, del_defs) = file_facts(section);
        let mut renames: BTreeSet<(String, String)> = BTreeSet::new();
        for d in &del_defs {
            for a in &add_defs {
                // Match when either name contains the other (e.g., new contains old, or old contains new)
                // and both are at least 3 chars to avoid trivial matches
                if a != d
                    && (a.contains(d.as_str()) || d.contains(a.as_str()))
                    && d.len() >= 3
                    && a.len() >= 3
                {
                    renames.insert((d.clone(), a.clone()));
                }
            }
        }
        let mut block = format!("f {path} +{added} -{removed}\n");
        if !add_defs.is_empty() {
            block.push_str(&format!(" +defs: {}\n", join_defs(&add_defs)));
        }
        if !del_defs.is_empty() {
            block.push_str(&format!(" -defs: {}\n", join_defs(&del_defs)));
        }
        for (d, a) in &renames {
            block.push_str(&format!(" rename {d} -> {a}\n"));
        }
        blocks.push(block);
    }

    let mut map = String::from("diff-map (deterministic; covers ALL chunks):\n");
    let mut omitted = 0usize;
    let mut omitted_defs = 0usize;
    for block in &blocks {
        // Always reserve room for the trailing "omitted" note.
        const NOTE_RESERVE: usize = 96;
        if map.len() + block.len() + NOTE_RESERVE > DIFF_MAP_MAX_BYTES {
            omitted += 1;
            omitted_defs += block.matches("\n ").count();
            continue;
        }
        map.push_str(block);
    }
    if omitted > 0 {
        map.push_str(&format!(
            "... {omitted} more file(s) (~{omitted_defs} definition lines) omitted to keep the map under {DIFF_MAP_MAX_BYTES} bytes\n"
        ));
    }
    if map.len() > DIFF_MAP_MAX_BYTES {
        map.truncate(DIFF_MAP_MAX_BYTES);
        if !map.ends_with('\n') {
            map.push('\n');
        }
    }
    map
}

/// `(added_lines, removed_lines, added_defs, removed_defs)` for one section.
fn file_facts(section: &str) -> (usize, usize, Vec<String>, Vec<String>) {
    let mut added = 0usize;
    let mut removed = 0usize;
    let mut add_defs: Vec<String> = Vec::new();
    let mut del_defs: Vec<String> = Vec::new();
    let mut in_hunks = false;
    for line in section.lines() {
        if !in_hunks {
            if line.starts_with("@@") {
                in_hunks = true;
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix('+') {
            if rest.starts_with("++") {
                continue;
            }
            added += 1;
            for d in extract_defs(rest) {
                if !add_defs.contains(&d) {
                    add_defs.push(d);
                }
            }
        } else if let Some(rest) = line.strip_prefix('-') {
            if rest.starts_with("--") {
                continue;
            }
            removed += 1;
            for d in extract_defs(rest) {
                if !del_defs.contains(&d) {
                    del_defs.push(d);
                }
            }
        }
    }
    (added, removed, add_defs, del_defs)
}

fn join_defs(defs: &[String]) -> String {
    let mut sorted: Vec<&String> = defs.iter().collect();
    sorted.sort();
    sorted.dedup();
    if sorted.len() > MAX_DEFS_PER_FILE {
        let shown: Vec<&str> = sorted[..MAX_DEFS_PER_FILE]
            .iter()
            .map(|s| s.as_str())
            .collect();
        format!(
            "{} (+{} more)",
            shown.join(", "),
            sorted.len() - MAX_DEFS_PER_FILE
        )
    } else {
        sorted
            .iter()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Keywords that introduce a named definition in the supported languages.
const DEF_KEYWORDS: &[&str] = &[
    "fn",
    "def",
    "func",
    "function",
    "class",
    "struct",
    "enum",
    "union",
    "interface",
    "trait",
    "type",
    "impl",
    "sub",
    "proc",
    "namespace",
    "errordomain",
    "record",
];

/// Control-flow / expression keywords that a `name(` scan must not mistake for
/// a C-style function definition.
const CONTROL_KEYWORDS: &[&str] = &[
    "if", "else", "for", "while", "switch", "case", "return", "sizeof", "do", "catch", "try",
    "throw", "new", "delete", "assert", "defined", "typeof", "await", "yield", "match", "when",
];

/// Extract candidate definition names from one (prefix-stripped) source line.
/// Language-agnostic: keyword definitions (`fn`/`def`/`class`/`struct`/…),
/// C-style `RET name(`, and shell-style `name() {`.
pub fn extract_defs(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let line = raw.trim();
    if line.is_empty() {
        return out;
    }
    let first = line.as_bytes()[0];
    if matches!(first, b'/' | b'*' | b'#') {
        return out;
    }
    if let Some(name) = keyword_def(line) {
        out.push(name);
        return out;
    }
    if let Some(name) = shell_def(line) {
        out.push(name);
        return out;
    }
    if let Some(name) = c_style_def(line) {
        out.push(name);
    }
    out
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// `is_ident_char` over a decoded `char`. Any non-ASCII character counts as a
/// non-identifier character, matching the historical byte test while keeping
/// the answer well-defined for multi-byte input. Using this instead of a
/// `c as u8` cast avoids treating a name like `Łódź` (whose `Ł` truncates to
/// ASCII `L`) as if it were an identifier.
fn is_ident_char_ch(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn keyword_def(line: &str) -> Option<String> {
    // Only scan the declaration part: a `struct` inside a parameter list is
    // not the definition keyword (`static int wl_handle_init(struct s *st)`).
    let decl = match line.find('(') {
        Some(open) => &line[..open],
        None => line,
    };
    let bytes = decl.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if is_ident_start(bytes[i]) {
            let start = i;
            while i < bytes.len() && is_ident_char(bytes[i]) {
                i += 1;
            }
            let word = &decl[start..i];
            if DEF_KEYWORDS.contains(&word) {
                let mut j = i;
                while j < bytes.len() && !is_ident_start(bytes[j]) {
                    j += 1;
                }
                if j < bytes.len() {
                    let s2 = j;
                    while j < bytes.len() && is_ident_char(bytes[j]) {
                        j += 1;
                    }
                    return Some(decl[s2..j].to_string());
                }
            }
        } else {
            i += 1;
        }
    }
    None
}

fn shell_def(line: &str) -> Option<String> {
    let open = line.find('(')?;
    let name = line[..open].trim_end();
    if name.is_empty() || !name.bytes().all(is_ident_char) || !is_ident_start(name.as_bytes()[0]) {
        return None;
    }
    let after = line[open + 1..].trim_start();
    if after.starts_with(')') {
        Some(name.to_string())
    } else {
        None
    }
}

fn c_style_def(line: &str) -> Option<String> {
    let open = line.find('(')?;
    let prefix = line[..open].trim_end();
    if prefix.contains('=') {
        return None;
    }
    let name_start = prefix
        .char_indices()
        .rev()
        .find(|&(_, c)| !is_ident_char_ch(c))
        .map(|(i, c)| i + c.len_utf8())?;
    let name = &prefix[name_start..];
    if name.is_empty() || !is_ident_start(name.as_bytes()[0]) {
        return None;
    }
    if CONTROL_KEYWORDS.contains(&name) {
        return None;
    }
    let before = prefix[..name_start].trim_end();
    if before.is_empty() {
        return None;
    }
    // A method/member call (`obj.foo(`, `ptr->foo(`) is not a definition.
    if before.ends_with('.') || before.ends_with("->") || before.ends_with("::") {
        return None;
    }
    // The return type must contain something type-like, not just punctuation.
    if !before
        .chars()
        .any(|c| c.is_alphanumeric() || c == '_' || c == '*' || c == '&')
    {
        return None;
    }
    Some(name.to_string())
}

// ---------------------------------------------------------------------------
// Hunk splitting and chunk packing
// ---------------------------------------------------------------------------

/// Split `diff` into reviewer chunks, each at most `max_hunk_bytes`.
///
/// Hunks larger than the cap are split into ordered sub-hunks at line
/// boundaries when `split_hunks` is set; otherwise the call fails naming
/// `--max-hunk-bytes`. `max_chunks` bounds the total number of chunks.
pub fn review_diff_chunks(
    diff: &str,
    max_hunk_bytes: usize,
    split_hunks: bool,
    max_chunks: usize,
) -> anyhow::Result<Vec<String>> {
    let cap = max_hunk_bytes.max(1);
    // An empty (or whitespace-only) diff has no chunks. Returning `[""]` here
    // would hand a reviewer a single empty chunk, which typically draws an
    // APPROVE -- the exact fail-open path this module now guards against.
    if diff.trim().is_empty() {
        return Ok(Vec::new());
    }
    // Each unit is (file header, body). Consecutive units of the same file
    // that land in one chunk share a single header, so a fragment-heavy diff
    // is not inflated by repeating `diff --git`/`index`/`---`/`+++` for every
    // hunk (measured ~40% inflation on a 391-hunk diff).
    let mut units: Vec<(String, String)> = Vec::new();
    for section in sections(diff) {
        let path = section_path(section).unwrap_or_default();
        let Some(first_hunk) = section.find("\n@@").map(|i| i + 1) else {
            if section.len() > cap {
                // A single diff section that cannot be split is a diff that
                // cannot be reviewed as configured: `diff_too_large`.
                return Err(crate::failure::classified_err(
                    crate::failure::FailureCode::DiffTooLarge,
                    format!(
                        "one diff section is {} bytes with no split point, above the {}-byte review limit; pass --max-hunk-bytes N to raise it",
                        section.len(),
                        cap
                    ),
                ));
            }
            units.push((String::new(), section.to_owned()));
            continue;
        };
        let header = &section[..first_hunk];
        let body = &section[first_hunk..];
        let mut hunk_starts = vec![0usize];
        hunk_starts.extend(body.match_indices("\n@@").map(|(i, _)| i + 1));
        for (hidx, hstart) in hunk_starts.iter().enumerate() {
            let hend = hunk_starts.get(hidx + 1).copied().unwrap_or(body.len());
            let hunk = &body[*hstart..hend];
            if header.len() + hunk.len() <= cap {
                units.push((header.to_owned(), hunk.to_owned()));
            } else if split_hunks {
                let parts = split_oversized_hunk(header, hunk, &path, cap)?;
                for part in parts {
                    let rest = part.strip_prefix(header).unwrap_or(&part).to_owned();
                    units.push((header.to_owned(), rest));
                }
            } else {
                // An oversized hunk that was not split: the diff cannot be
                // reviewed as configured, so the class is `diff_too_large`.
                return Err(crate::failure::classified_err(
                    crate::failure::FailureCode::DiffTooLarge,
                    format!(
                        "one diff hunk is {} bytes, above the {}-byte review limit; pass --max-hunk-bytes N to raise it, or omit --no-split-hunks to split it automatically",
                        header.len() + hunk.len(),
                        cap
                    ),
                ));
            }
        }
    }

    let mut chunks: Vec<String> = Vec::new();
    // Header of the last unit placed in the current chunk.
    let mut last_header: Option<String> = None;
    for (header, body) in units {
        let continues_file = !header.is_empty() && last_header.as_deref() == Some(header.as_str());
        let cost = if continues_file {
            body.len()
        } else {
            header.len() + body.len()
        };
        let needs_new = chunks.last().is_none_or(|chunk| chunk.len() + cost > cap);
        if needs_new {
            chunks.push(String::new());
        }
        let chunk = chunks.last_mut().expect("chunk was just created");
        if needs_new || !continues_file {
            chunk.push_str(&header);
        }
        chunk.push_str(&body);
        last_header = Some(header);
        if chunks.len() > max_chunks {
            bail!(
                "diff needs more than {max_chunks} review chunks at {cap} bytes each; raise --max-hunk-bytes for larger chunks (or --max-diff-bytes for more chunks), or --exclude generated files"
            );
        }
    }
    Ok(chunks)
}

/// Split one oversized hunk (file `header` + a single `@@` hunk) into ordered
/// sub-hunks no larger than `cap`. Each part repeats the file header and a
/// recomputed hunk header labelled `part k/n of <file>`, with a few trailing
/// context lines carried over from the previous part for readability.
fn split_oversized_hunk(
    header: &str,
    hunk: &str,
    path: &str,
    cap: usize,
) -> anyhow::Result<Vec<String>> {
    let (hunk_header, body) = match hunk.find('\n') {
        Some(nl) => (&hunk[..nl], &hunk[nl + 1..]),
        None => (hunk, ""),
    };
    let (old_start, _, new_start, _) = parse_hunk_header(hunk_header);
    let lines: Vec<&str> = body.split_inclusive('\n').collect();
    if lines.is_empty() {
        bail!("cannot split an empty diff hunk for {path}");
    }

    // Reserve room for the repeated file header plus a generated hunk header.
    let overhead = header.len() + path.len() + 160;
    if overhead >= cap {
        bail!(
            "cannot split the diff hunk for {path}: the {}-byte cap is smaller than its file header; pass --max-hunk-bytes N to raise it",
            cap
        );
    }
    let budget = cap - overhead;

    let mut groups: Vec<(Vec<usize>, usize)> = Vec::new();
    let mut cur: Vec<usize> = Vec::new();
    let mut cur_bytes = 0usize;
    for (i, line) in lines.iter().enumerate() {
        if line.len() > budget {
            bail!(
                "cannot split the diff hunk for {path}: a single line is {} bytes, above the {}-byte cap; pass --max-hunk-bytes N to raise it",
                line.len(),
                cap
            );
        }
        if !cur.is_empty() && cur_bytes + line.len() > budget {
            groups.push((std::mem::take(&mut cur), 0));
            cur_bytes = 0;
        }
        cur.push(i);
        cur_bytes += line.len();
    }
    if !cur.is_empty() {
        groups.push((cur, 0));
    }

    // Prepend up to HUNK_OVERLAP_LINES trailing context lines from the previous
    // group to each subsequent group (tracked as `overlap` prefix length).
    let plain: Vec<Vec<usize>> = groups.into_iter().map(|(v, _)| v).collect();
    let mut with_overlap: Vec<(Vec<usize>, usize)> = Vec::with_capacity(plain.len());
    for (gi, group) in plain.iter().enumerate() {
        if gi == 0 {
            with_overlap.push((group.clone(), 0));
            continue;
        }
        let prev = &plain[gi - 1];
        // Only a contiguous suffix can be carried forward without moving
        // context across intervening additions/deletions and corrupting the
        // generated line numbers.
        let mut overlap: Vec<usize> = prev
            .iter()
            .rev()
            .copied()
            .take_while(|&j| lines[j].starts_with(' '))
            .take(HUNK_OVERLAP_LINES)
            .collect();
        overlap.reverse();
        // Never let the carried context defeat the cap.
        let mut overlap_bytes: usize = overlap.iter().map(|&j| lines[j].len()).sum();
        while !overlap.is_empty()
            && overlap_bytes + group.iter().map(|&j| lines[j].len()).sum::<usize>() > budget
        {
            let removed = overlap.remove(0);
            overlap_bytes -= lines[removed].len();
        }
        let ov = overlap.len();
        overlap.extend(group.iter().copied());
        with_overlap.push((overlap, ov));
    }

    let total = with_overlap.len();
    let mut parts = Vec::with_capacity(total);
    let mut old_pos = old_start;
    let mut new_pos = new_start;
    for (gi, (indices, overlap)) in with_overlap.iter().enumerate() {
        let mut ov_old = 0usize;
        let mut ov_new = 0usize;
        for &j in &indices[..*overlap] {
            let (o, n) = line_counts(lines[j]);
            ov_old += o;
            ov_new += n;
        }
        let part_old_start = old_pos.saturating_sub(ov_old);
        let part_new_start = new_pos.saturating_sub(ov_new);
        let mut count_old = 0usize;
        let mut count_new = 0usize;
        let mut core_old = 0usize;
        let mut core_new = 0usize;
        for (li, &j) in indices.iter().enumerate() {
            let (o, n) = line_counts(lines[j]);
            count_old += o;
            count_new += n;
            if li >= *overlap {
                core_old += o;
                core_new += n;
            }
        }
        let label = format!("part {}/{} of {}", gi + 1, total, path);
        let mut part = String::with_capacity(header.len() + budget + 160);
        part.push_str(header);
        part.push_str(&format!(
            "@@ -{part_old_start},{count_old} +{part_new_start},{count_new} @@ {label}\n"
        ));
        for &j in indices.iter() {
            part.push_str(lines[j]);
        }
        if !part.ends_with('\n') {
            part.push('\n');
        }
        anyhow::ensure!(part.len() <= cap, "split hunk exceeded {cap}-byte cap");
        parts.push(part);
        old_pos += core_old;
        new_pos += core_new;
    }
    Ok(parts)
}

/// `(old_lines, new_lines)` contributed by one hunk body line.
fn line_counts(line: &str) -> (usize, usize) {
    match line.as_bytes().first() {
        Some(b'-') => (1, 0),
        Some(b'+') => (0, 1),
        Some(b'\\') => (0, 0), // "No newline at end of file" is metadata.
        _ => (1, 1),
    }
}

/// Parse `@@ -a,b +c,d @@ tail` into `(old_start, old_count, new_start,
/// new_count)`, tolerating omitted counts.
fn parse_hunk_header(header: &str) -> (usize, usize, usize, usize) {
    let parse_pair = |s: &str| -> (usize, usize) {
        let (start, count) = s.split_once(',').unwrap_or((s, "1"));
        (
            start.trim().parse().unwrap_or(0),
            count.trim().parse().unwrap_or(1),
        )
    };
    let rest = header.strip_prefix("@@ ").unwrap_or(header);
    let mut old = (0usize, 1usize);
    let mut new = (0usize, 1usize);
    for tok in rest.split_whitespace().take(2) {
        if let Some(s) = tok.strip_prefix('-') {
            old = parse_pair(s);
        } else if let Some(s) = tok.strip_prefix('+') {
            new = parse_pair(s);
        }
    }
    (old.0, old.1, new.0, new.1)
}

// ---------------------------------------------------------------------------
// Pipeline
// ---------------------------------------------------------------------------

/// The result of preparing a diff for review: what survived exclusion, the
/// exclusion report, the reviewer chunks, the cross-chunk diff map, and the
/// effective caps applied.
#[derive(Debug, Clone)]
pub struct PreparedDiff {
    pub filtered: String,
    pub excluded: ExclusionReport,
    /// True if any exclusions were requested via CLI or config,
    /// as opposed to only via `.zoderignore`.
    #[allow(dead_code)]
    pub explicit_excluded: bool,
    /// `None` when the diff fits in a single chunk (no cross-chunk blindness).
    pub diff_map: Option<String>,
    pub chunks: Vec<String>,
    /// Effective caps: max_diff_bytes, max_hunk_bytes, max_chunks.
    #[allow(dead_code)]
    pub max_diff_bytes: usize,
    #[allow(dead_code)]
    pub max_hunk_bytes: usize,
    #[allow(dead_code)]
    pub max_chunks: usize,
}

/// Full prep pipeline shared by `zoder review` and the dry-run mode.
///
/// `zoderignore` is the already-resolved repo-level glob list: the caller reads
/// it from the working tree for working-tree scope and from the base revision
/// for branch/base scope (see `review_zoderignore_patterns`), so a change under
/// review cannot exempt itself. Pattern precedence for exclusion is union
/// (`zoderignore`, then configured `[review].exclude`, then `--exclude`). The
/// total cap is checked *after* exclusion; a diff over it fails naming
/// `--max-diff-bytes`.
#[cfg(test)]
pub fn prepare_review_diff(
    zoderignore: &[String],
    raw_diff: &str,
    cli_excludes: &[String],
    config_excludes: &[String],
    max_diff_bytes: usize,
    max_hunk_bytes: usize,
    split_hunks: bool,
) -> anyhow::Result<PreparedDiff> {
    prepare_review_diff_with_chunks(
        zoderignore,
        raw_diff,
        cli_excludes,
        config_excludes,
        max_diff_bytes,
        max_hunk_bytes,
        derived_max_chunks(max_diff_bytes, max_hunk_bytes),
        split_hunks,
    )
}

/// [`prepare_review_diff`] with an explicit chunk-count bound (per-route
/// `max_chunks`).
#[allow(clippy::too_many_arguments)]
pub fn prepare_review_diff_with_chunks(
    zoderignore: &[String],
    raw_diff: &str,
    cli_excludes: &[String],
    config_excludes: &[String],
    max_diff_bytes: usize,
    max_hunk_bytes: usize,
    max_chunks: usize,
    split_hunks: bool,
) -> anyhow::Result<PreparedDiff> {
    let (filtered_z, mut excluded) = filter_diff(raw_diff, zoderignore);

    let mut explicit_patterns = config_excludes.to_vec();
    explicit_patterns.extend(cli_excludes.iter().cloned());
    let (filtered, excluded_explicit) = filter_diff(&filtered_z, &explicit_patterns);

    // Merge explicit exclusions into the report.
    let explicit_excluded = !excluded_explicit.files.is_empty();
    excluded.bytes += excluded_explicit.bytes;
    excluded.files.extend(excluded_explicit.files);

    for section in sections(&filtered) {
        if section.lines().any(|line| {
            (line.starts_with("Binary files ") && line.ends_with(" differ"))
                || line == "GIT binary patch"
        }) {
            let path = section_path(section).unwrap_or_else(|| "(unknown path)".into());
            bail!("review incomplete: binary content for {path} is not available in the diff");
        }
    }
    if filtered.len() > max_diff_bytes {
        // The diff is larger than the review budget. The class is
        // `diff_too_large`: the operator must raise the cap or exclude
        // files, and an identical retry fails identically.
        return Err(crate::failure::classified_err(
            crate::failure::FailureCode::DiffTooLarge,
            format!(
                "review diff is {} bytes, above the {}-byte limit; pass --max-diff-bytes N (or set [review].max_diff_bytes) to raise it, or --exclude <glob> to drop generated files",
                filtered.len(),
                max_diff_bytes
            ),
        ));
    }
    let chunks = review_diff_chunks(&filtered, max_hunk_bytes, split_hunks, max_chunks)?;
    let diff_map = if chunks.len() > 1 {
        Some(build_diff_map(&filtered))
    } else {
        None
    };
    Ok(PreparedDiff {
        filtered,
        excluded,
        explicit_excluded,
        diff_map,
        chunks,
        max_diff_bytes,
        max_hunk_bytes,
        max_chunks,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn diff_file(path: &str, hunk: &str) -> String {
        format!(
            "diff --git a/{path} b/{path}\nindex 1111111..2222222 100644\n--- a/{path}\n+++ b/{path}\n{hunk}"
        )
    }

    fn new_file(path: &str, body: &str) -> String {
        format!(
            "diff --git a/{path} b/{path}\nnew file mode 100644\nindex 0000000..2222222\n--- /dev/null\n+++ b/{path}\n@@ -0,0 +1,{} @@\n{body}",
            body.lines().count()
        )
    }

    #[test]
    fn prepared_diff_exposes_effective_caps() {
        let d = diff_file("src/real.c", "@@ -1 +1 @@\n-old\n+new\n");
        let prepared =
            prepare_review_diff_with_chunks(&[], &d, &[], &[], 50_000, 5_000, 12, true).unwrap();
        assert_eq!(prepared.max_diff_bytes, 50_000);
        assert_eq!(prepared.max_hunk_bytes, 5_000);
        assert_eq!(prepared.max_chunks, 12);
        assert!(prepared.excluded.is_empty());
    }

    #[test]
    fn prepared_diff_with_exclusion_report_and_caps() {
        let d = format!(
            "{}{}",
            new_file("assets/big.tsv", "+a\n+b\n"),
            diff_file("src/real.c", "@@ -1 +1 @@\n-old\n+new\n")
        );
        let prepared = prepare_review_diff_with_chunks(
            &["*.tsv".to_string()],
            &d,
            &[],
            &[],
            50_000,
            5_000,
            8,
            true,
        )
        .unwrap();
        assert_eq!(prepared.excluded.files.len(), 1);
        assert!(!prepared.excluded.is_empty());
        assert_eq!(prepared.max_diff_bytes, 50_000);
        assert_eq!(prepared.max_hunk_bytes, 5_000);
        assert_eq!(prepared.max_chunks, 8);
        assert!(!prepared.filtered.contains("big.tsv"));
        assert!(prepared.filtered.contains("src/real.c"));
    }

    #[test]
    fn resolve_limit_prefers_flag_then_config_then_default() {
        assert_eq!(resolve_limit(Some(7), Some(9), 3), 7);
        assert_eq!(resolve_limit(None, Some(9), 3), 9);
        assert_eq!(resolve_limit(None, None, 3), 3);
    }

    /// Integration-review finding: git octal-quotes each UTF-8 byte of a
    /// non-ASCII path; the bytes must be reassembled, not cast to chars.
    #[test]
    fn quoted_utf8_path_is_decoded_as_utf8() {
        assert_eq!(unquote_git_path("\"caf\\303\\251.txt\""), "café.txt");
        assert_eq!(
            unquote_git_path("\"docs/\\346\\227\\245\\346\\234\\254.md\""),
            "docs/日本.md"
        );
        assert_eq!(unquote_git_path("café.txt"), "café.txt");
        assert_eq!(unquote_git_path("\"a\\tb\\\"c\\\\d\""), "a\tb\"c\\d");
        let diff = "diff --git \"a/caf\\303\\251.txt\" \"b/caf\\303\\251.txt\"\n--- \"a/caf\\303\\251.txt\"\n+++ \"b/caf\\303\\251.txt\"\n@@ -1 +1 @@\n-a\n+b\n";
        let (kept, report) = filter_diff(diff, &["café.txt".to_string()]);
        assert!(
            kept.trim().is_empty(),
            "non-ASCII path must match its glob: {kept}"
        );
        assert_eq!(report.files.len(), 1);
        assert_eq!(report.files[0].path, "café.txt");
    }

    #[test]
    fn glob_matches_basename_at_any_depth() {
        assert!(glob_match("*.min.js", "dist/app.min.js"));
        assert!(glob_match("*.min.js", "app.min.js"));
        assert!(!glob_match("*.min.js", "dist/app.js"));
        assert!(glob_match("Cargo.lock", "deep/nested/Cargo.lock"));
        assert!(glob_match("*.tsv", "assets/x/y.tsv"));
    }

    #[test]
    fn glob_matches_path_patterns_and_doublestar() {
        assert!(glob_match("assets/**", "assets/x.tsv"));
        assert!(glob_match("assets/**", "assets/a/b/c.tsv"));
        assert!(!glob_match("assets/**", "src/a.tsv"));
        assert!(glob_match("**/generated/*.json", "a/b/generated/x.json"));
        assert!(glob_match("src/*.rs", "src/lib.rs"));
        assert!(!glob_match("src/*.rs", "src/nested/lib.rs"));
        assert!(glob_match("generated/", "generated/a/b.json"));
    }

    /// A leading `/` pins the pattern to the repository root instead of
    /// letting it match the basename (or a trailing segment) at any depth.
    #[test]
    fn glob_leading_slash_anchors_to_the_repo_root() {
        assert!(glob_match("/src/*.rs", "src/lib.rs"));
        assert!(!glob_match("/src/*.rs", "nested/src/lib.rs"));
        assert!(glob_match("/src/*.rs", "/src/lib.rs"));
        assert!(glob_match("/docs/*.md", "docs/index.md"));
        assert!(!glob_match("/docs/*.md", "src/docs/index.md"));
        assert!(glob_match("/generated/", "generated/a/b.json"));
        assert!(!glob_match("/generated/", "src/generated/a/b.json"));
        // An unanchored pattern containing `/` still starts at the first path
        // segment; the leading `/` makes that rooted match explicit.
        assert!(!glob_match("src/*.rs", "nested/src/lib.rs"));
        assert!(glob_match("src/*.rs", "src/lib.rs"));
    }

    /// A trailing `/` selects that directory and everything beneath it.
    #[test]
    fn glob_trailing_slash_selects_a_directory_and_everything_beneath() {
        assert!(glob_match("generated/", "generated/a/b.json"));
        assert!(glob_match("generated/", "generated/x.json"));
        assert!(!glob_match("generated/", "generator/x.json"));
        // Explicitly anchored directory form: root `build/` only.
        assert!(glob_match("/build/", "build/out/app.js"));
        assert!(!glob_match("/build/", "src/build/out/app.js"));
    }

    #[test]
    fn filter_diff_honors_anchored_unanchored_and_directory_patterns() {
        let d = format!(
            "{}{}{}{}",
            new_file("docs/index.md", "+root doc\n"),
            new_file("src/docs/nested.md", "+nested doc\n"),
            new_file("src/generated/x.json", "+x\n"),
            diff_file("src/real.c", "@@ -1 +1 @@\n-old\n+new\n")
        );

        let (out, rep) = filter_diff(&d, &["/docs/*.md".to_string()]);
        assert!(!out.contains("docs/index.md"));
        assert!(
            out.contains("src/docs/nested.md"),
            "an anchored pattern must not reach a nested segment: {out}"
        );
        assert_eq!(rep.files.len(), 1);
        assert_eq!(rep.files[0].pattern, "/docs/*.md");

        let (out, rep) = filter_diff(&d, &["*.md".to_string()]);
        assert!(!out.contains("docs/index.md"));
        assert!(!out.contains("src/docs/nested.md"));
        assert_eq!(rep.files.len(), 2);

        let (out, rep) = filter_diff(&d, &["src/generated/".to_string()]);
        assert!(!out.contains("src/generated/x.json"));
        assert!(out.contains("src/real.c"));
        assert_eq!(rep.files.len(), 1);
        assert_eq!(rep.files[0].pattern, "src/generated/");
    }

    #[test]
    fn filter_diff_drops_matches_and_reports_them() {
        let d = format!(
            "{}{}",
            new_file("assets/big.tsv", "+a\n+b\n"),
            diff_file("src/real.c", "@@ -1 +1 @@\n-old\n+new\n")
        );
        let (out, rep) = filter_diff(&d, &["*.tsv".to_string()]);
        assert!(!out.contains("assets/big.tsv"));
        assert!(out.contains("src/real.c"));
        assert_eq!(rep.files.len(), 1);
        assert_eq!(rep.files[0].path, "assets/big.tsv");
        assert_eq!(rep.files[0].pattern, "*.tsv");
        assert!(rep.bytes > 0);
        assert!(rep.render().contains("excluded 1 file(s)"));
    }

    #[test]
    fn opaque_binary_diff_is_not_reviewable() {
        let diff = "diff --git a/image.bin b/image.bin\nindex 111..222 100644\nBinary files a/image.bin and b/image.bin differ\n";
        let result = prepare_review_diff(&[], diff, &[], &[], 9000, 9000, true);
        assert!(
            result.is_err(),
            "binary content cannot be reviewed: {result:?}"
        );
    }

    #[test]
    fn filter_diff_with_no_patterns_is_byte_identical() {
        let d = diff_file("src/a.c", "@@ -1 +1 @@\n-x\n+y\n");
        let (out, rep) = filter_diff(&d, &[]);
        assert_eq!(out, d);
        assert!(rep.is_empty());
    }

    #[test]
    fn diff_map_extracts_definitions_and_rename_pairs() {
        let d = format!(
            "{}{}{}",
            diff_file(
                "launcher/idled.c",
                "@@ -1 +1 @@\n-static int wl_handle_init(struct s *st, GError **err)\n+static int wl_handle_init_once(struct s *st, GError **err)\n"
            ),
            diff_file(
                "launcher/idled.c",
                "@@ -10 +10 @@\n-static int wl_handle_init(struct s *st, GError **err)\n+static int wl_handle_init(struct s *st, GError **err)\n"
            ),
            diff_file(
                "src/app.py",
                "@@ -1 +1 @@\n-def old_name():\n+def new_name():\n+class Helper:\n"
            ),
        );
        let map = build_diff_map(&d);
        assert!(map.contains("wl_handle_init_once"), "{map}");
        assert!(
            map.contains("rename wl_handle_init -> wl_handle_init_once"),
            "{map}"
        );
        assert!(map.contains("new_name"), "{map}");

        // Test reverse rename detection: longer deleted name containing shorter added name
        let d2 = diff_file(
            "src/reverse.c",
            "@@ -1 +1 @@\n-static int long_function_name(void)\n+static int long_func(void)\n",
        );
        let map2 = build_diff_map(&d2);
        assert!(
            map2.contains("rename long_function_name -> long_func"),
            "{map2}"
        );
    }

    #[test]
    fn touched_paths_are_sorted_deduplicated_and_map_renames() {
        let diff = format!(
            "{}{}{}{}",
            diff_file(
                "src/beta.rs",
                "@@ -1,2 +1,2 @@\n-old\n+use std::collections::BTreeSet;\n",
            ),
            diff_file(
                "src/beta.rs",
                "@@ -10,2 +10,2 @@\n-old1\n+new1\n-old2\n+new2\n",
            ),
            diff_file(
                "src/alpha.rs",
                "@@ -1 +1 @@\n-old\n+new\n",
            ),
            "diff --git a/src/old_name.rs b/src/new_name.rs\nsimilarity index 90%\nrename from src/old_name.rs\nrename to src/new_name.rs\n--- a/src/old_name.rs\n+++ b/src/new_name.rs\n@@ -1 +1 @@\n-x\n+y\n"
        );
        let paths = touched_paths(&diff);
        assert_eq!(
            paths,
            vec!["src/alpha.rs", "src/beta.rs", "src/new_name.rs"]
        );
    }

    #[test]
    fn diff_map_is_truncated_under_the_cap() {
        let mut body = String::new();
        for i in 0..500 {
            body.push_str(&format!("+static int generated_fn_{i}(void)\n"));
        }
        let mut d = String::new();
        for f in 0..30 {
            d.push_str(&new_file(&format!("gen/file_{f}.c"), &body));
        }
        let map = build_diff_map(&d);
        assert!(
            map.len() <= DIFF_MAP_MAX_BYTES,
            "map was {} bytes",
            map.len()
        );
        assert!(map.contains("omitted"), "{map}");
    }

    #[test]
    fn diff_map_unchanged_by_hunk_splitting() {
        let mut body = String::new();
        for i in 0..2000 {
            body.push_str(&format!("+int line_{i} = {i};\n"));
        }
        let d = new_file("src/big.c", &body);
        let before = build_diff_map(&d);
        let _ = review_diff_chunks(&d, 9000, true, 64).unwrap();
        let after = build_diff_map(&d);
        assert_eq!(before, after);
    }

    #[test]
    fn size_check_names_the_knob_without_excludes() {
        let d = new_file("assets/generated.tsv", &"+x\n".repeat(2000));
        let err = prepare_review_diff(&[], &d, &[], &[], 5000, 9000, true).unwrap_err();
        assert!(err.to_string().contains("--max-diff-bytes"), "{err}");
    }

    #[test]
    fn integration_large_generated_diff_excluded_then_proceeds() {
        let generated = new_file("assets/catalog.tsv", &"+col\n".repeat(4000));
        let real = diff_file(
            "src/real.c",
            "@@ -1,2 +1,2 @@\n-int old(void) {\n+int old_once(void) {\n return 0;\n",
        );
        let d = format!("{generated}{real}");

        // Without --exclude the generated file pushes it over the cap: the
        // error must name the knob.
        let err = prepare_review_diff(&[], &d, &[], &[], 5000, 9000, true).unwrap_err();
        assert!(err.to_string().contains("--max-diff-bytes"), "{err}");

        // With --exclude it proceeds and reports exactly what was dropped.
        let prepared =
            prepare_review_diff(&[], &d, &["*.tsv".to_string()], &[], 5000, 9000, true).unwrap();
        assert!(prepared.excluded.files.len() == 1);
        assert!(prepared.filtered.contains("src/real.c"));
        assert!(!prepared.filtered.contains("assets/catalog.tsv"));
        assert!(prepared.excluded.render().contains("matched `*.tsv`"));
        assert!(!prepared.chunks.is_empty());
    }

    #[test]
    fn config_exclude_patterns_are_honored() {
        let d = format!(
            "{}{}",
            new_file("assets/big.tsv", "+a\n"),
            diff_file("src/real.c", "@@ -1 +1 @@\n-x\n+y\n")
        );
        let prepared =
            prepare_review_diff(&[], &d, &[], &["*.tsv".to_string()], 9000, 9000, true).unwrap();
        assert!(!prepared.filtered.contains("big.tsv"));
        assert_eq!(prepared.excluded.files.len(), 1);
        assert!(!prepared.chunks.is_empty());
    }

    #[test]
    fn zoderignore_defaults_are_loaded() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".zoderignore"),
            "# generated files\n*.tsv\n\n*.min.js\n",
        )
        .unwrap();
        let pats = load_zoderignore(dir.path());
        assert_eq!(pats, vec!["*.tsv".to_string(), "*.min.js".to_string()]);
    }

    // -----------------------------------------------------------------------
    // Defect 1: c_style_def must not slice mid-UTF-8-char.
    // -----------------------------------------------------------------------

    /// A multi-byte char immediately before `(` used to make
    /// `c_style_def` slice one byte into the codepoint and PANIC. These inputs
    /// must simply produce no candidate definition.
    #[test]
    fn c_style_def_handles_multibyte_before_paren() {
        // `é` (2 bytes) as the last identifier-ish char before `(`.
        assert!(extract_defs("Voir la fonction café(x)").is_empty());
        // CJK (3 bytes).
        assert!(extract_defs("参照(foo)").is_empty());
        // Emoji (4 bytes).
        assert!(extract_defs("🚀(x)").is_empty());
        // A non-ASCII name followed by an ASCII identifier: the ASCII tail is
        // still recovered without panicking.
        assert_eq!(extract_defs("café int foo(x)"), vec!["foo".to_string()]);
    }

    /// Full split-diff regression: a diff larger than the per-hunk cap that
    /// gets split runs `extract_defs` over every added/removed line via
    /// `build_diff_map`. The multi-byte definition line must not panic there.
    #[test]
    fn split_diff_with_multibyte_definition_does_not_panic() {
        let mut body = String::new();
        for i in 0..700 {
            body.push_str(&format!("+int filler_{i}(void) {{ return {i}; }}\n"));
        }
        body.push_str("+Voir la fonction café(x)\n");
        body.push_str("+参照(foo)\n");
        let d = new_file("src/i18n.c", &body);
        assert!(d.len() > 9000, "fixture only {} bytes", d.len());
        let chunks = review_diff_chunks(&d, 9000, true, 64).unwrap();
        assert!(chunks.len() > 1, "fixture should split");
        // build_diff_map is what reaches extract_defs for a multi-chunk diff.
        let map = build_diff_map(&d);
        assert!(map.contains("src/i18n.c"), "{map}");
    }

    // -----------------------------------------------------------------------
    // Defect 2: a deleted file's path must come from the `---` side.
    // -----------------------------------------------------------------------

    fn deleted_file(path: &str, body: &str) -> String {
        format!(
            "diff --git a/{path} b/{path}\ndeleted file mode 100644\nindex 2222222..0000000\n--- a/{path}\n+++ /dev/null\n@@ -1,{n} +0,0 @@\n{body}",
            n = body.lines().count()
        )
    }

    #[test]
    fn deleted_file_path_falls_back_to_preimage() {
        let d = deleted_file("src/old.c", "-int old_impl(void) {\n-}\n");
        assert_eq!(section_path(sections(&d)[0]).as_deref(), Some("src/old.c"));
    }

    #[test]
    fn deleted_file_is_excludable_and_appears_in_diff_map() {
        // Excludable: a deleted `*.tsv` matches even though `+++` is /dev/null.
        let d = deleted_file("assets/data.tsv", "-col\n-val\n");
        let (out, rep) = filter_diff(&d, &["*.tsv".to_string()]);
        assert!(
            out.trim().is_empty(),
            "deleted file was not excluded: {out}"
        );
        assert_eq!(rep.files.len(), 1);
        assert_eq!(rep.files[0].path, "assets/data.tsv");
        assert_eq!(rep.files[0].pattern, "*.tsv");

        // Diff map: removed definitions of a deleted file are now visible.
        let d2 = deleted_file("src/old.c", "-int removed_symbol(void) {\n-}\n");
        let map = build_diff_map(&d2);
        assert!(map.contains("f src/old.c"), "{map}");
        assert!(map.contains("removed_symbol"), "{map}");
        assert!(map.contains("-defs"), "{map}");
    }

    #[test]
    fn deleted_file_split_labels_carry_the_path() {
        let body: String = (0..2000)
            .map(|i| format!("-int removed_{i}(void) {{\n"))
            .collect();
        let d = deleted_file("src/legacy.c", &body);
        assert!(d.len() > 9000, "fixture only {} bytes", d.len());
        let chunks = review_diff_chunks(&d, 9000, true, 64).unwrap();
        assert!(chunks.len() > 1, "fixture should split");
        assert!(
            chunks.iter().all(|c| c.contains("part ")),
            "split parts lost their labels"
        );
        assert!(
            chunks.iter().all(|c| c.contains("src/legacy.c")),
            "split part labels must carry the deleted file's path"
        );
    }

    // -----------------------------------------------------------------------
    // Defect 3: empty-after-exclusion must be detectable (fail closed).
    // -----------------------------------------------------------------------

    #[test]
    fn self_hiding_zoderignore_star_is_detected_as_emptied() {
        // The change under review adds `.zoderignore` containing `*` and a real
        // edit. If those patterns applied to the diff, every section (including
        // the ignore file itself) would vanish, leaving an empty review.
        let d = format!(
            "{}{}",
            new_file(".zoderignore", "+*\n"),
            diff_file("src/real.c", "@@ -1 +1 @@\n-old\n+new\n")
        );
        let prepared =
            prepare_review_diff(&["*".to_string()], &d, &[], &[], 120_000, 9_000, true).unwrap();
        assert!(prepared.filtered.trim().is_empty());
        assert_eq!(prepared.excluded.files.len(), 2);
        // The old bug sent one EMPTY chunk; there must be none now.
        assert!(
            prepared.chunks.is_empty(),
            "no chunk must be produced for an emptied diff"
        );
    }

    #[test]
    fn partial_exclusion_is_not_flagged_as_emptied() {
        let d = format!(
            "{}{}",
            new_file("assets/big.tsv", "+a\n"),
            diff_file("src/real.c", "@@ -1 +1 @@\n-x\n+y\n")
        );
        let prepared =
            prepare_review_diff(&[], &d, &["*.tsv".to_string()], &[], 120_000, 9_000, true)
                .unwrap();
        assert_eq!(prepared.excluded.files.len(), 1);
        assert!(!prepared.chunks.is_empty());
    }

    #[test]
    fn empty_diff_produces_no_chunks() {
        assert!(review_diff_chunks("", 9000, true, 24).unwrap().is_empty());
        assert!(review_diff_chunks("   \n", 9000, true, 24)
            .unwrap()
            .is_empty());
    }

    /// Defect 3 (part 2): base/branch scopes read `.zoderignore` from the base
    /// revision, so a change cannot exempt itself. Working-tree scope is the
    /// only scope that reads the working tree.
    #[test]
    fn zoderignore_is_read_from_a_revision_for_base_scopes() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().to_path_buf();
        let run = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .envs(zoder_test_support::git::ISOLATED_ENV.iter().copied())
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run(&["init", "-q"]);
        zoder_test_support::git::harden_fixture_repo(&repo);
        run(&["config", "user.email", "test@example.invalid"]);
        run(&["config", "user.name", "review-diff-test"]);
        std::fs::write(repo.join(".zoderignore"), "*.tsv\n# comment\n\n").unwrap();
        run(&["add", ".zoderignore"]);
        run(&["commit", "-q", "-m", "add zoderignore"]);
        let sha = String::from_utf8(
            std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["rev-parse", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_string();

        assert_eq!(load_zoderignore_at(&repo, &sha), vec!["*.tsv".to_string()]);

        // The branch then rewrites `.zoderignore` to hide everything. Working
        // tree sees `*`, but the base revision still reports the original set.
        std::fs::write(repo.join(".zoderignore"), "*\n").unwrap();
        assert_eq!(load_zoderignore(&repo), vec!["*".to_string()]);
        assert_eq!(load_zoderignore_at(&repo, &sha), vec!["*.tsv".to_string()]);
        // A revision with no `.zoderignore` (or an unknown rev) yields nothing.
        assert!(load_zoderignore_at(&repo, "0000000000000000000000000000000000000000").is_empty());
    }

    #[test]
    fn hunk_split_40kb_new_file_parts_are_ordered_and_exact() {
        let file_content: String = (0..2000)
            .map(|i| format!("int generated_line_{i}(void) {{\n"))
            .collect();
        let body: String = file_content.lines().map(|l| format!("+{l}\n")).collect();
        let d = new_file("src/huge.c", &body);
        assert!(d.len() > 40_000, "fixture only {} bytes", d.len());

        let chunks = review_diff_chunks(&d, 9000, true, 64).unwrap();
        // Each chunk respects the cap.
        for chunk in &chunks {
            assert!(chunk.len() <= 9000, "chunk was {} bytes", chunk.len());
        }
        // Every part is labelled and carries the file header.
        let joined = chunks.join("");
        assert!(joined.contains("part 1/"), "no part label");
        assert!(joined.contains("@@ -0,0 +1,"));
        // Concatenating the added lines reproduces the file exactly.
        let added: String = joined
            .lines()
            .filter(|l| l.starts_with('+') && !l.starts_with("+++"))
            .map(|l| format!("{}\n", &l[1..]))
            .collect();
        assert_eq!(added, file_content, "added lines do not reproduce the file");
    }

    #[test]
    fn hunk_split_disabled_errors_naming_the_knob() {
        let body: String = (0..2000)
            .map(|i| format!("+int generated_line_{i}(void) {{\n"))
            .collect();
        let d = new_file("src/huge.c", &body);
        let err = review_diff_chunks(&d, 9000, false, 64).unwrap_err();
        assert!(err.to_string().contains("--max-hunk-bytes"), "{err}");
        assert!(err.to_string().contains("--no-split-hunks"), "{err}");
    }

    #[test]
    fn single_small_hunk_is_not_split() {
        let d = diff_file("src/a.c", "@@ -1 +1 @@\n-old\n+new\n");
        let chunks = review_diff_chunks(&d, 9000, true, 24).unwrap();
        assert_eq!(chunks.len(), 1);
        assert!(!chunks[0].contains("part 1/"));
    }

    #[test]
    fn derived_max_chunks_scales_with_caps() {
        assert_eq!(
            derived_max_chunks(DEFAULT_MAX_DIFF_BYTES, DEFAULT_MAX_HUNK_BYTES),
            24
        );
        assert!(derived_max_chunks(1_000_000, 9000) > 100);
    }

    #[test]
    fn split_long_utf8_path_preserves_bytes_and_bound() {
        let path = format!("{}/résumé.rs", "nested/".repeat(50));
        let body = "+let message = \"こんにちは\";\n".repeat(700);
        let chunks = review_diff_chunks(&new_file(&path, &body), 9000, true, 64).unwrap();
        assert!(chunks.len() > 1);
        assert!(chunks.iter().all(|c| c.len() <= 9000));
        let recovered: String = chunks
            .iter()
            .flat_map(|c| c.split_inclusive('\n'))
            .filter(|l| l.starts_with('+') && !l.starts_with("+++"))
            .collect();
        assert_eq!(recovered, body);
    }

    #[test]
    fn hunk_positions_ignore_metadata_and_function_tail() {
        assert_eq!(line_counts("\\ No newline at end of file\n"), (0, 0));
        assert_eq!(
            parse_hunk_header("@@ -10,3 +20,4 @@ fn f() +999 -888"),
            (10, 3, 20, 4)
        );
        let header = "diff --git a/a b/a\n--- a/a\n+++ b/a\n";
        // Force groups with a context line followed by an addition at the
        // boundary. Non-contiguous context must not be moved into part 2.
        let hunk = format!(
            "@@ -1,1 +1,4 @@\n {}\n+{}\n+{}\n+{}\n",
            "c".repeat(48),
            "a".repeat(48),
            "b".repeat(48),
            "d".repeat(48)
        );
        let parts = split_oversized_hunk(header, &hunk, "a", header.len() + 161 + 102).unwrap();
        assert_eq!(parts.len(), 2);
        assert!(parts[1].contains("@@ -2,0 +3,2 @@"), "{}", parts[1]);
        assert!(!parts[1].contains(&"c".repeat(48)));
    }

    /// Chunkstudy finding: every hunk unit repeated its file header, so a
    /// fragment-heavy diff grew ~40% when packed. Hunks of one file in one
    /// chunk now share one header, and the chunk is still a valid diff.
    #[test]
    fn hunks_of_one_file_in_one_chunk_share_a_single_header() {
        let mut diff = String::from(
            "diff --git a/f.rs b/f.rs\nindex 1111111..2222222 100644\n--- a/f.rs\n+++ b/f.rs\n",
        );
        for h in 0..50 {
            diff.push_str(&format!(
                "@@ -{0},1 +{0},1 @@\n-old {h}\n+new {h}\n",
                h * 10 + 1
            ));
        }
        let chunks = review_diff_chunks(&diff, 200_000, true, 64).unwrap();
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].matches("diff --git").count(), 1);
        assert_eq!(chunks[0].matches("\n@@ ").count(), 50);
        assert!(chunks[0].len() <= diff.len());
        // At a small cap every chunk still starts with the file header.
        let small = review_diff_chunks(&diff, 300, true, 64).unwrap();
        assert!(small.len() > 1);
        assert!(small
            .iter()
            .all(|c| c.starts_with("diff --git a/f.rs") && c.len() <= 300));
        let total: usize = small.iter().map(|c| c.matches("\n@@ ").count()).sum();
        assert_eq!(total, 50);
    }

    /// Per-route sizing: each reviewer gets its own caps, CLI flags win, an
    /// unknown reviewer keeps the historical 9000, and the output floor and
    /// chunk bound come from the route entry.
    #[test]
    fn review_caps_are_resolved_per_reviewer() {
        use zoder_core::config::{ReviewConfig, RouteReviewDefaults};
        let mut cfg = ReviewConfig {
            max_diff_bytes: Some(400_000),
            ..Default::default()
        };
        cfg.route_defaults.insert(
            "qwen38".into(),
            RouteReviewDefaults {
                max_hunk_bytes: Some(64_000),
                max_tokens: Some(16_384),
                ..Default::default()
            },
        );
        cfg.route_defaults.insert(
            "MiniMax-M3".into(),
            RouteReviewDefaults {
                max_hunk_bytes: Some(48_000),
                max_chunks: Some(3),
                max_tokens: Some(32_768),
                ..Default::default()
            },
        );
        let q = resolve_review_caps(None, None, Some(&cfg), Some("qwen38"));
        assert_eq!((q.max_hunk_bytes, q.max_diff_bytes), (64_000, 400_000));
        assert_eq!(q.max_tokens_floor, Some(16_384));
        assert!(q.from_route);
        let g = resolve_review_caps(None, None, Some(&cfg), Some("gemma4-31b"));
        assert_eq!(g.max_hunk_bytes, DEFAULT_MAX_HUNK_BYTES);
        assert_eq!(g.max_diff_bytes, 400_000);
        assert!(!g.from_route && g.max_tokens_floor.is_none());
        let m = resolve_review_caps(None, None, Some(&cfg), Some("MiniMax-M3"));
        assert_eq!(m.max_chunks, 3);
        let flagged = resolve_review_caps(Some(9_000), Some(50_000), Some(&cfg), Some("qwen38"));
        assert_eq!(
            (flagged.max_hunk_bytes, flagged.max_diff_bytes),
            (9_000, 50_000)
        );
        let none = resolve_review_caps(None, None, None, None);
        assert_eq!(none.max_hunk_bytes, DEFAULT_MAX_HUNK_BYTES);
        assert_eq!(none.max_diff_bytes, DEFAULT_MAX_DIFF_BYTES);
    }

    #[test]
    fn resolve_limit_prefers_flag_then_route_then_config_then_default() {
        use super::{resolve_limit_for_route, DEFAULT_MAX_HUNK_BYTES};
        // Row 1, 2, 3: Flag wins
        assert_eq!(resolve_limit_for_route(Some(1), Some(2), Some(3), 9), 1);
        assert_eq!(resolve_limit_for_route(Some(1), None, Some(3), 9), 1);
        assert_eq!(resolve_limit_for_route(Some(1), None, None, 9), 1);
        // Row 4, 5: Route wins
        assert_eq!(resolve_limit_for_route(None, Some(2), Some(3), 9), 2);
        assert_eq!(resolve_limit_for_route(None, Some(2), None, 9), 2);
        // Row 6: Config wins
        assert_eq!(resolve_limit_for_route(None, None, Some(3), 9), 3);
        // Row 7: Default wins
        assert_eq!(
            resolve_limit_for_route(None, None, None, DEFAULT_MAX_HUNK_BYTES),
            9_000
        );
    }

    #[test]
    fn route_default_lookup_is_exact_then_basename() {
        use super::route_default_for;
        use zoder_core::config::RouteReviewDefaults;
        let mut m: BTreeMap<String, RouteReviewDefaults> = BTreeMap::new();
        m.insert(
            "qwen38".into(),
            RouteReviewDefaults {
                max_hunk_bytes: Some(64_000),
                max_diff_bytes: None,
                ..Default::default()
            },
        );
        m.insert(
            "nemotron-3-ultra-550b-a55b".into(),
            RouteReviewDefaults {
                max_hunk_bytes: Some(24_000),
                max_diff_bytes: Some(400_000),
                ..Default::default()
            },
        );
        // exact hit
        let d = route_default_for(&m, "qwen38").expect("exact");
        assert_eq!(d.max_hunk_bytes, Some(64_000));
        // basename hit for a namespaced served id
        let d = route_default_for(&m, "nvidia/nemotron-3-ultra-550b-a55b").expect("basename");
        assert_eq!(d.max_hunk_bytes, Some(24_000));
        assert_eq!(d.max_diff_bytes, Some(400_000));
        // unknown route -> None (caller falls back to 9000)
        assert!(route_default_for(&m, "gemma4-31b").is_none());
        assert!(route_default_for(&m, "").is_none());
    }

    fn synth_multi_hunk_diff(files: usize, added_lines: usize) -> String {
        let mut out = String::new();
        for f in 0..files {
            out.push_str(&format!(
                "diff --git a/f{f} b/f{f}\n--- a/f{f}\n+++ b/f{f}\n"
            ));
            out.push_str(&format!("@@ -1,1 +1,{} @@\n", added_lines + 1));
            out.push_str("-old line\n");
            for i in 0..added_lines {
                out.push_str(&format!("+added line {f}/{i}\n"));
            }
        }
        out
    }

    #[test]
    fn raised_cap_yields_fewer_chunks_and_all_fit() {
        let diff = synth_multi_hunk_diff(60, 200); // ~100 KB of added lines
        assert!(diff.len() > 90_000, "fixture must exceed the 9000 cap");
        let c9 = review_diff_chunks(&diff, 9_000, true, 10_000).unwrap();
        let c24 = review_diff_chunks(&diff, 24_000, true, 10_000).unwrap();
        let c64 = review_diff_chunks(&diff, 64_000, true, 10_000).unwrap();
        assert!(
            c9.len() > c24.len() && c24.len() > c64.len(),
            "chunk counts must fall as the cap rises: {} {} {}",
            c9.len(),
            c24.len(),
            c64.len()
        );
        assert!(c9.iter().all(|c| c.len() <= 9_000));
        assert!(c24.iter().all(|c| c.len() <= 24_000));
        assert!(c64.iter().all(|c| c.len() <= 64_000));
    }

    #[test]
    fn generated_extreme_hunk_sizes_preserve_byte_bounds() {
        for cap in [4_096, 9_000] {
            let body: String = (0..500)
                .map(|i| format!("+{}\n", "x".repeat(3_000 + i % 500)))
                .collect();
            let diff = new_file("src/generated.rs", &body);

            let chunks = review_diff_chunks(&diff, cap, true, 1_000).unwrap();
            assert!(!chunks.is_empty(), "cap {cap} produced no chunks");
            assert!(
                chunks.iter().all(|chunk| chunk.len() <= cap),
                "cap {cap} exceeded: {}",
                chunks.iter().map(|chunk| chunk.len()).max().unwrap()
            );
        }
    }

    #[test]
    fn generated_many_tiny_hunks_preserve_byte_bounds_and_headers() {
        for cap in [224, 512, 2_048, 9_000] {
            let header = "diff --git a/src/tiny.rs b/src/tiny.rs\nindex 1111111..2222222 100644\n--- a/src/tiny.rs\n+++ b/src/tiny.rs\n".to_string();
            let diff = format!(
                "{}{}",
                header,
                (0..400)
                    .map(|i| format!("@@ -{0},1 +{0},1 @@\n-old {i}\n+new {i}\n", i + 1))
                    .collect::<String>()
            );

            let chunks = review_diff_chunks(&diff, cap, true, 1_000).unwrap();
            assert!(!chunks.is_empty(), "cap {cap} produced no chunks");
            assert!(
                chunks.iter().all(|chunk| chunk.len() <= cap),
                "cap {cap} exceeded: {}",
                chunks.iter().map(|chunk| chunk.len()).max().unwrap()
            );
            assert!(
                chunks.iter().all(|chunk| chunk.starts_with(&header)),
                "cap {cap} produced a chunk without its file header"
            );
            let hunks = chunks
                .iter()
                .map(|chunk| chunk.matches("\n@@ ").count())
                .sum::<usize>();
            assert_eq!(hunks, 400, "cap {cap} lost hunks");
        }
    }
}
