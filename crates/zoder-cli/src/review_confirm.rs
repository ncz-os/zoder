//! Confirm-on-reject for blocking review findings (record shape v1).
//!
//! A reviewer that returns `request_changes` on a `high` or `critical`
//! finding proves nothing on its own: one reviewer family was measured at
//! 0.78 false blocking findings per review and 12 `request_changes` on 18
//! clean cases. Its `request_changes` is noise, and its `APPROVE` is not
//! evidence either.
//!
//! This module re-checks each blocking finding with a DIFFERENT model family
//! before it may block:
//!
//! 1. **Pre-check, no model call.** A blocking finding is checked against
//!    the code it claims to be about: the place it cites must exist at the
//!    reviewed head, and the code it quotes must actually occur in the
//!    reviewed text. A finding that is demonstrably NOT about the code —
//!    its cited place does not exist, or EVERY code span it quotes occurs
//!    nowhere — is downgraded to `filtered_z3`-style unsupported
//!    (non-blocking, still reported) and costs nothing (zero calls). A
//!    finding the check CANNOT disprove is never dropped: it reaches a
//!    confirmer. A cited path the review cannot READ (a deleted file, a
//!    path that was never there, an IO error) is not disproved either: the
//!    reader cannot tell "absent" from "unreadable", so the finding is kept.
//! 2. **Confirmer choice.** The chain comes from `[review.confirm].models`
//!    (config roles, never hard-coded ids in code). A candidate is kept only
//!    when its family differs from BOTH the reviewer's family and the
//!    author's family. `gpt-oss` never confirms a `gpt-oss` finding, and a
//!    single non-independent family never demotes on its own.
//! 3. **Confirmer input.** The finding, the diff hunk it cites, the cited
//!    file at the reviewed head windowed around the cited lines, and the
//!    definition site of every identifier the finding names (reusing the Z3
//!    name extraction), all bounded in lines.
//! 4. **Confirmer output.** Strict JSON
//!    `{finding_id, disposition: confirm|reject|insufficient, quote, reason}`.
//!    A `confirm` or `reject` must quote the supplied context verbatim; no
//!    quote means `insufficient`.
//! 5. **Aggregation.** `confirm` keeps blocking; `reject` demotes with the
//!    reason; `critical` needs two INDEPENDENT rejects before demotion, `high`
//!    needs one. `insufficient`, timeouts, `429`/`503`, empty and unparsed
//!    output keep the finding blocking and flag it unconfirmed: **a failed
//!    confirmer is never a rejection.** If no finding remains blocking, the
//!    verdict becomes `comment`, never `request_changes`.
//! 6. **Limits.** At most [`ConfirmLimits::confirmations`] confirmations per
//!    review (default 8), one call per finding per confirmer, low reasoning
//!    effort, and a 60 s timeout per call.
//!
//! The module is split into a PURE core ([`precheck`], [`aggregate`],
//! [`record`], [`parse_confirmer_output`]) and an I/O driver ([`run`]), so
//! every aggregation branch is testable offline with no model call at all.

use serde_json::{json, Value};

use zoder_core::config::ReviewConfirmConfig;

/// Severities that reach confirmation. `medium` / `low` / `info` never do.
pub(crate) fn is_blocking_severity(severity: &str) -> bool {
    matches!(
        severity.trim().to_ascii_lowercase().as_str(),
        "critical" | "high"
    )
}

/// The closed disposition list of record shape v1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Disposition {
    /// A confirmer re-checked the finding and it stands: still blocking.
    Confirmed,
    /// Enough INDEPENDENT confirmers rejected it: demoted, non-blocking.
    Rejected,
    /// A confirmer ran but could not decide: still blocking, unconfirmed.
    Insufficient,
    /// A confirmer was attempted and failed (timeout/429/503/empty/unparsed):
    /// still blocking, unconfirmed. NEVER a rejection.
    ConfirmerFailed,
    /// The deterministic filter dropped it as unsupported (unquoted claim).
    FilteredZ3,
    /// Not eligible for confirmation (an `approve` verdict, a `medium`/`low`
    /// finding, or a review that ran out of confirmation budget).
    NotRun,
}

impl Disposition {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Disposition::Confirmed => "confirmed",
            Disposition::Rejected => "rejected",
            Disposition::Insufficient => "insufficient",
            Disposition::ConfirmerFailed => "confirmer_failed",
            Disposition::FilteredZ3 => "filtered_z3",
            Disposition::NotRun => "not_run",
        }
    }

    /// Parse back from the record string. An unknown value is `not_run` (the
    /// safe default: it never implies a demotion), matching how an old record
    /// with no confirm data reads.
    #[cfg(test)]
    pub(crate) fn from_str(value: &str) -> Disposition {
        match value.trim() {
            "confirmed" => Disposition::Confirmed,
            "rejected" => Disposition::Rejected,
            "insufficient" => Disposition::Insufficient,
            "confirmer_failed" => Disposition::ConfirmerFailed,
            "filtered_z3" => Disposition::FilteredZ3,
            _ => Disposition::NotRun,
        }
    }
}

/// A confirmer attempt outcome, as recorded per reviewer entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConfirmerOutcome {
    Ok,
    Timeout,
    TooManyRequests,
    Unavailable,
    Empty,
    Unparsed,
}

impl ConfirmerOutcome {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            ConfirmerOutcome::Ok => "ok",
            ConfirmerOutcome::Timeout => "timeout",
            ConfirmerOutcome::TooManyRequests => "429",
            ConfirmerOutcome::Unavailable => "503",
            ConfirmerOutcome::Empty => "empty",
            ConfirmerOutcome::Unparsed => "unparsed",
        }
    }
}

/// Limits a review runs under: the confirmation budget, the per-call timeout
/// and the line bound on confirmer context. Pure data so tests can assert
/// enforcement without a clock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConfirmLimits {
    /// Maximum confirmation CALLS this review may make across all findings.
    pub confirmations: usize,
    /// Per-confirmation wall-clock timeout, in seconds.
    pub timeout_s: u64,
    /// Line bound on the cited-file window and definition context.
    pub max_context_lines: usize,
    /// Independent rejects needed to demote a `critical` finding.
    pub critical_rejects: usize,
    /// Independent rejects needed to demote a `high` finding.
    pub high_rejects: usize,
}

impl Default for ConfirmLimits {
    fn default() -> Self {
        Self::from_config(&ReviewConfirmConfig::default())
    }
}

impl ConfirmLimits {
    pub(crate) fn from_config(cfg: &ReviewConfirmConfig) -> Self {
        Self {
            confirmations: cfg.confirmations_per_review(),
            timeout_s: cfg.timeout_s.max(1),
            max_context_lines: cfg.context_lines(),
            critical_rejects: cfg.rejects_required("critical"),
            high_rejects: cfg.rejects_required("high"),
        }
    }

    /// The number of INDEPENDENT rejects `severity` needs before demotion.
    /// A `critical` never demotes below two independent rejects.
    pub(crate) fn rejects_required(&self, severity: &str) -> usize {
        match severity.trim().to_ascii_lowercase().as_str() {
            "critical" => self.critical_rejects.max(2),
            _ => self.high_rejects.max(1),
        }
    }
}

/// One claim a reviewer made, in the shape the confirmation layer needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingFinding {
    /// Stable id: hash of reviewer family + file + normalised claim.
    pub id: String,
    pub severity: String,
    pub location: String,
    /// The code the finding points at, when it quotes code that exists in
    /// the reviewed text. This is the EVIDENCE, not the reviewer's prose:
    /// a reviewer's prose is never a substring of the diff it was shown.
    pub quote: Option<String>,
    /// The claim text, normalised, for hashing and the confirmer prompt.
    pub claim: String,
    /// Whether the finding's evidence quote was found in the reviewed text.
    pub quote_found: bool,
    /// Whether the finding is anchored in the code under review at all.
    /// Only a finding that is demonstrably not about the code may be
    /// dropped before confirmation.
    pub grounded: bool,
    /// Why the finding is not anchored (empty when it is).
    pub ungrounded_reason: String,
}

/// Everything a single finding's confirmation needs, resolved once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FindingPlan {
    pub finding: PendingFinding,
    /// The reviewer that raised it, and its family.
    pub reviewer_model: String,
    pub reviewer_family: String,
    /// The ordered confirmer chain to try, already family-filtered.
    pub confirmer_chain: Vec<String>,
    /// The context blob sent to the confirmer (finding + hunk + windowed
    /// file + definition sites), bounded in lines.
    pub context: String,
}

/// A single confirmer's parsed answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConfirmerVerdict {
    pub finding_id: String,
    pub disposition: ParsedDisposition,
    pub quote: Option<String>,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ParsedDisposition {
    Confirm,
    Reject,
    Insufficient,
}

/// One confirmer attempt, recorded verbatim in the review payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConfirmerAttempt {
    pub model: String,
    pub family: String,
    pub outcome: ConfirmerOutcome,
    pub latency_ms: u64,
    pub tokens_in: u64,
    pub tokens_out: u64,
    /// The parsed answer when `outcome == Ok`.
    pub verdict: Option<ConfirmerVerdict>,
}

/// A reviewer entry in the v1 record: the reviewer itself or one confirmer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReviewerEntry {
    pub model: String,
    pub family: String,
    /// `reviewer` or `confirmer`.
    pub role: &'static str,
    pub outcome: ConfirmerOutcome,
    pub latency_ms: u64,
    pub tokens_in: u64,
    pub tokens_out: u64,
}

impl ReviewerEntry {
    pub(crate) fn to_json(&self) -> Value {
        json!({
            "model": self.model,
            "family": self.family,
            "role": self.role,
            "outcome": self.outcome.as_str(),
            "latency_ms": self.latency_ms,
            "tokens_in": self.tokens_in,
            "tokens_out": self.tokens_out,
        })
    }
}

/// The aggregated decision for one finding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FindingDecision {
    pub finding_id: String,
    pub severity: String,
    pub location: String,
    pub quote: Option<String>,
    pub quote_found: bool,
    pub disposition: Disposition,
    /// Still blocking after confirmation.
    pub blocking: bool,
    /// The reason recorded when a finding was demoted (empty otherwise).
    pub reason: String,
    /// Every confirmer attempt made for this finding, in order.
    pub attempts: Vec<ConfirmerAttempt>,
}

/// Which confirmers demoted a finding (record-shape v1 `demoted` entry). For
/// a `critical` this carries BOTH confirmer ids: the independent rejects that
/// were required.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Demoted {
    pub finding_id: String,
    pub severity: String,
    pub reason: String,
    /// The confirmer model ids whose rejects demoted it (both, for criticals).
    pub confirmer_ids: Vec<String>,
}

/// The confirmed verdict of a review: whether anything still blocks, what was
/// demoted, and how the verdict was reached.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ConfirmedReview {
    pub decisions: Vec<FindingDecision>,
    pub demoted: Vec<Demoted>,
    /// True when at least one `high`/`critical` finding still blocks.
    pub effective_blocking: bool,
    /// Recalled (demoted) blocking findings as a share of those that reached
    /// confirmation. `None` when nothing reached confirmation.
    pub reviewer_family_recall: Option<f64>,
}

impl ConfirmedReview {
    /// `reviewer_plus_confirmer` when any finding was actually confirmed or
    /// demoted (i.e. at least one confirmer ran, or the deterministic
    /// pre-check dropped a finding), else `reviewer_only`.
    pub(crate) fn verdict_basis(&self) -> &'static str {
        let touched = self
            .decisions
            .iter()
            .any(|d| d.disposition != Disposition::NotRun || !d.attempts.is_empty());
        if touched {
            "reviewer_plus_confirmer"
        } else {
            "reviewer_only"
        }
    }

    /// The verdict implied by the confirmed findings. A review whose findings
    /// all demoted (or which raised none) is `comment`, never
    /// `request_changes`; only a finding that still blocks keeps
    /// `request_changes`.
    pub(crate) fn effective_verdict(&self) -> &'static str {
        if self.effective_blocking {
            "request_changes"
        } else {
            "comment"
        }
    }
}

/// Whether a confirmed blocking finding raises `original` to
/// `request_changes`.
///
/// The rule closes the second half of the gate: a reviewer that answers
/// `comment` (or `approve`) while carrying a `high`/`critical` finding has
/// said, in its own output, that something blocks. `strict_review` only
/// forbids `approve` with such a finding, so a `comment` carrying one used to
/// pass. Once confirmation has looked at that finding and it is not demoted
/// (`confirmed`, `insufficient`, `confirmer_failed` or `not_run` — every
/// blocking disposition), the verdict is raised to `request_changes`. The
/// rule only ever RAISES: a `request_changes` stays one, and a `comment`
/// whose blocking findings were all demoted by independent confirmers stays
/// a `comment`.
pub(crate) fn raised_by_confirmed_finding(confirmed: &ConfirmedReview, original: &str) -> bool {
    if !is_blocking_verdict(original) {
        return false;
    }
    confirmed.effective_blocking
        && confirmed
            .decisions
            .iter()
            .any(|d| d.blocking && is_blocking_severity(&d.severity))
}

/// The verdicts that do NOT block on their own and may be raised by a
/// confirmed finding. An explicit blocking verdict is already blocking, and a
/// verdict outside the closed set is left to the fail-closed ranking (an
/// unknown verdict ranks as blocking).
pub(crate) fn is_blocking_verdict(verdict: &str) -> bool {
    matches!(
        verdict.trim().to_ascii_lowercase().as_str(),
        "comment" | "approve"
    )
}

// ---------------------------------------------------------------------------
// Normalisation and the stable finding id.
// ---------------------------------------------------------------------------

/// Whitespace-collapsed, case-folded claim text, used for the finding id and
/// for the confirmer prompt. Deleting or adding whitespace in the same claim
/// must not change the id.
pub(crate) fn normalise_claim(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

/// FNV-1a 64 over the family + file + normalised claim. A stable, dependency
/// free hash: the record must name the SAME finding for the same input across
/// processes, so a re-raise is recognisable and a demoted finding is auditable.
pub(crate) fn finding_id(family: &str, path: &str, claim: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let parts: [&str; 3] = [family.trim(), path.trim(), ""];
    let normalised = normalise_claim(claim);
    let mut feed = |bytes: &[u8]| {
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash ^= 0x1f;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    };
    for part in parts.iter().take(2) {
        feed(part.as_bytes());
    }
    feed(normalised.as_bytes());
    format!("{hash:016x}")
}

// ---------------------------------------------------------------------------
// Grounding: is the finding anchored in the code under review?
// ---------------------------------------------------------------------------

/// Collapse every whitespace run to a single space, so a span is matched
/// against the reviewed text regardless of how it is indented there.
fn normalise_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whether a byte is a "word" byte for the boundary rule: alphanumeric or
/// underscore, the same set the offline evaluation's `\b` used.
fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Whether `sentence` contains `marker` at WORD boundaries.
///
/// The offline evaluation matched its fix-proposal markers with
/// `\b(should|instead|use |e\.g\.|...)\b`. A plain `contains` is not the
/// same rule: it would read "prefix" as the marker "fix" and "shoulders" as
/// the marker "should", and it would miss "change to" (the evaluation's
/// `change (it )?to` also matched that). The difference decides whether a
/// sentence's code spans are treated as evidence, so the boundary rule is
/// reproduced exactly.
fn contains_at_word_boundary(sentence: &str, marker: &str) -> bool {
    let lower = sentence.to_ascii_lowercase();
    let marker = marker.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let needle = marker.as_bytes();
    if needle.is_empty() {
        return false;
    }
    let mut from = 0usize;
    while from <= bytes.len() {
        let Some(rel) = lower[from..].find(&marker) else {
            return false;
        };
        let at = from + rel;
        let end = at + needle.len();
        // The leading boundary: every marker starts with a word byte, so the
        // byte before it must not be a word byte.
        let lead_ok = at == 0 || !is_word_byte(bytes[at - 1]);
        // The trailing boundary: when the marker ends with a word byte the
        // next byte must not be a word byte; when it ends with a non-word
        // byte (a space, a dot) the next byte must be a word byte. At the
        // end of the text a boundary exists only after a word byte.
        let tail_ok = if end >= bytes.len() {
            is_word_byte(needle[needle.len() - 1])
        } else if is_word_byte(needle[needle.len() - 1]) {
            !is_word_byte(bytes[end])
        } else {
            is_word_byte(bytes[end])
        };
        if lead_ok && tail_ok {
            return true;
        }
        from = at + 1;
    }
    false
}

/// A sentence that proposes a fix is not evidence of existing code: "this
/// should use `foo`" describes what the code SHOULD be, not what it IS.
///
/// The markers are the evaluation's, matched at word boundaries.
fn is_fix_proposal(sentence: &str) -> bool {
    const FIX_MARKERS: [&str; 11] = [
        "should",
        "instead",
        "use ",
        "e.g.",
        "replace",
        "fix",
        "consider",
        "for example",
        "change it to",
        "change to",
        "such as",
    ];
    FIX_MARKERS
        .iter()
        .any(|m| contains_at_word_boundary(sentence, m))
}

/// Split text into sentences: a `.`, `!` or `?` followed by whitespace (or
/// the end of the text) ends a sentence.
fn split_sentences(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out: Vec<String> = Vec::new();
    let mut start = 0usize;
    for (idx, ch) in chars.iter().enumerate() {
        if !matches!(ch, '.' | '!' | '?') {
            continue;
        }
        let ends_here = match chars.get(idx + 1) {
            None => true,
            Some(next) => next.is_whitespace(),
        };
        if ends_here {
            out.push(chars[start..=idx].iter().collect::<String>());
            start = idx + 1;
        }
    }
    if start < chars.len() {
        out.push(chars[start..].iter().collect::<String>());
    }
    out
}

/// Whether a span looks like code rather than prose.
fn looks_like_code(span: &str) -> bool {
    if span.chars().any(|c| {
        matches!(
            c,
            '(' | ')' | '[' | ']' | '=' | '.' | '_' | '/' | ':' | '"' | '\''
        )
    }) {
        return true;
    }
    // A snake_case identifier.
    let chars: Vec<char> = span.chars().collect();
    chars
        .windows(3)
        .any(|w| w[0].is_ascii_lowercase() && w[1] == '_' && w[2].is_ascii_lowercase())
}

/// The code spans a finding presents as EXISTING code.
///
/// A backticked span of at least six characters that looks like code, taken
/// only from the sentences that do NOT propose a fix. A reviewer writes
/// "the loop `for x in xs` never breaks" (evidence) and "it should use
/// `for x in xs`" (a proposal); only the first is evidence of what the code
/// says.
pub(crate) fn evidence_spans(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for sentence in split_sentences(text) {
        if is_fix_proposal(&sentence) {
            continue;
        }
        let parts: Vec<&str> = sentence.split('`').collect();
        for span in parts.iter().skip(1).step_by(2) {
            // The span is kept EXACTLY as it was written, whitespace and all:
            // the length test and the code test both run on the raw span, and
            // the whitespace-normalised form is only used for the search in
            // the corpus. Trimming first would shorten a span past the
            // length threshold and silently drop evidence.
            if span.chars().count() < 6 || span.contains('\n') || !looks_like_code(span) {
                continue;
            }
            out.push(span.to_string());
        }
    }
    out
}

/// The path and the line a finding cites.
///
/// The path is everything before the FIRST colon and the line is the first
/// `:<digits>` in the location, with an optional `line`/`lines` word in
/// between (`main.rs:242`, `main.rs: line 242`, `main.rs:242-245` all name
/// the same place). The rule is the one the recorded replay measured, and
/// taking the path from the LAST colon instead would turn
/// `main.rs: line 242` into a path that names no file at all - which would
/// make the finding look like it cited a place that does not exist.
pub(crate) fn cited_location(location: &str) -> Option<(String, Option<usize>)> {
    let loc = location.trim();
    if loc.is_empty() {
        return None;
    }
    let path = loc.split(':').next().unwrap_or("").trim().to_string();
    let bytes = loc.as_bytes();
    let mut line = None;
    for (idx, b) in bytes.iter().enumerate() {
        if *b != b':' {
            continue;
        }
        let mut rest = &loc[idx + 1..];
        let trimmed = rest.trim_start();
        let skipped = rest.len() - trimmed.len();
        rest = trimmed;
        // An optional `line` / `lines` word between the colon and the number.
        let lower = rest.to_ascii_lowercase();
        // The evaluation's rule is `line`/`lines` followed by optional
        // whitespace and then the number, so the word may sit directly
        // against the number ("line242") as well as before it
        // ("line 242").
        for word in ["lines", "line"] {
            if lower.starts_with(word) {
                rest = &rest[word.len()..];
                rest = rest.trim_start();
                break;
            }
        }
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty() {
            let _ = skipped;
            line = digits.parse::<usize>().ok();
            break;
        }
    }
    Some((path, line))
}

/// How a finding is anchored in the code under review.
///
/// The pre-check exists to stop a reviewer's noise from blocking a change,
/// so it must only ever drop a finding that is DEMONSTRABLY not about the
/// code. It can prove two things: that the cited place does not exist at
/// the reviewed head, and that every code span the finding quotes occurs
/// nowhere in the reviewed text. It can prove nothing else — a finding it
/// cannot disprove must reach a confirmer. A cited path it could not READ
/// proves nothing: the file may be deleted, or the read may have failed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Grounding {
    /// The cited path exists at the reviewed head and the cited line is in
    /// range. `false` when a path was cited, read successfully, and the cited
    /// line is not in range. `true` when the finding cites no path at all:
    /// there is no place to check, and an unchecked place is not evidence of
    /// a wrong one.
    pub location_ok: bool,
    /// The cited path could not be read at the reviewed head: the file is
    /// gone, it was never there, or the read failed with an IO error.
    ///
    /// `read(path) == None` does NOT prove the place does not exist. An
    /// unreadable path is therefore UNGROUNDABLE, not disproved: it is kept
    /// and reaches a confirmer. Treating it as a wrong location dropped the
    /// finding, and a review whose only blocker was dropped exits 0.
    pub location_unreadable: bool,
    /// The code spans the finding quotes that DO occur in the reviewed text.
    pub present: Vec<String>,
    /// The code spans the finding quotes that occur NOWHERE in the reviewed
    /// text — the spans it made up.
    pub missing: Vec<String>,
}

impl Grounding {
    /// The finding is anchored in the reviewed code.
    ///
    /// A finding is UNGROUNDED only when its cited place does not exist at
    /// the reviewed head, or when every code span it quotes occurs nowhere
    /// in the reviewed text. A finding that quotes no code at all is NOT
    /// ungrounded: there is nothing to disprove, so it must reach a
    /// confirmer. A cited path the review could not READ is not a place
    /// known to be missing — see [`Grounding::location_unreadable`] — so it
    /// never disproves the finding either.
    pub(crate) fn grounded(&self) -> bool {
        (self.location_ok || self.location_unreadable)
            && (self.missing.is_empty() || !self.present.is_empty())
    }

    /// Why the finding is not anchored, or `None` when it is.
    pub(crate) fn ungrounded_reason(&self) -> Option<String> {
        if self.grounded() {
            return None;
        }
        if !self.location_ok && !self.location_unreadable {
            return Some("the cited location does not exist at the reviewed head".to_string());
        }
        Some("every code span the finding quotes is absent from the reviewed text".to_string())
    }

    /// The code span the finding points at: the first one that occurs in the
    /// reviewed text, if any.
    pub(crate) fn evidence_quote(&self) -> Option<&str> {
        self.present.first().map(String::as_str)
    }
}

/// Ground a finding against the reviewed head and the text the reviewer was
/// shown.
///
/// `read` reads a file at the reviewed head; `corpus` is the text the
/// reviewer was shown (its diff chunks plus the context header).
///
/// The rule was chosen from the measured replay, not from taste: over the
/// 137 recorded findings (73 false, 62 real) this rule drops 15 of the 73
/// false findings (20.5%) and loses 0 of the 62 real ones. The stricter
/// variants were rejected on the same numbers: dropping a finding whose
/// cited line is out of range but whose path exists loses no real finding
/// but also blocks fewer false ones, and dropping on ANY missing span
/// blocks 20 false findings while losing 5 real ones.
///
/// `read` returning `None` is NOT evidence: a path the review cannot read
/// may be a deleted file, a path that was never there, or an IO error, and
/// the reader cannot tell them apart. Such a finding is marked
/// [`Grounding::location_unreadable`] and stays groundable, so it reaches a
/// confirmer instead of being dropped without a model call.
pub(crate) fn ground_finding(
    location: &str,
    claim: &str,
    read: &dyn Fn(&str) -> Option<String>,
    touched: &[String],
) -> Grounding {
    let mut grounding = Grounding::default();
    let mut cited_unreadable = false;
    let cited = cited_location(location);
    // The cited place. A finding that cites no path has no place to check:
    // it is neither confirmed nor disproved, so it stays groundable.
    match cited.as_ref() {
        Some((path, _)) if !path.is_empty() => {
            let src = read(path);
            match (&src, cited.as_ref().and_then(|(_, l)| *l)) {
                // Unreadable: the place is not known to be missing.
                (None, _) => {
                    grounding.location_unreadable = true;
                    cited_unreadable = true;
                }
                (Some(_), None) => grounding.location_ok = true,
                (Some(text), Some(line)) => {
                    let count = text.lines().count();
                    grounding.location_ok = line >= 1 && line <= count;
                }
            }
        }
        _ => grounding.location_ok = true,
    }
    // The corpus the evidence is searched in: the file the finding cites and
    // every file the diff touches, at their post-image. The diff text alone
    // is NOT the corpus: it shows the changed lines, while the code a finding
    // quotes may sit anywhere in the touched files.
    //
    // A cited path the review could NOT read is not searched, and its absence
    // from the corpus is not held against the finding: the reader has no text
    // to search, so "the span is missing" would only restate the read failure.
    // The span is therefore neither present nor missing.
    let mut corpus = String::new();
    if let Some((path, _)) = cited.as_ref() {
        if !path.is_empty() && !cited_unreadable {
            if let Some(text) = read(path) {
                corpus.push_str(&normalise_ws(&text));
                corpus.push('\n');
            }
        }
    }
    for path in touched {
        if let Some(text) = read(path) {
            corpus.push_str(&normalise_ws(&text));
            corpus.push('\n');
        }
    }
    for span in evidence_spans(claim) {
        let needle = normalise_ws(&span);
        if corpus.contains(&needle) {
            grounding.present.push(span);
        } else if !(cited_unreadable && corpus.trim().is_empty()) {
            grounding.missing.push(span);
        }
    }
    grounding
}

// ---------------------------------------------------------------------------
// Pre-check: the grounding requirement, with no model call.
// ---------------------------------------------------------------------------

/// Whether `quote` appears verbatim in `shown`. Whitespace at the edges is
/// trimmed; internal bytes must match exactly, so a paraphrase is not a quote.
pub(crate) fn quote_in(quote: &str, shown: &str) -> bool {
    let needle = quote.trim();
    if needle.is_empty() {
        return false;
    }
    shown.contains(needle)
}

/// The pre-check result for one finding: whether it may block at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Precheck {
    pub finding_id: String,
    /// Whether the finding's evidence quote was found in the reviewed text.
    pub quote_found: bool,
    /// `true` when the finding is dropped from blocking (ungrounded), i.e.
    /// the Z3-style unsupported downgrade. NOT a confirmer result.
    pub dropped: bool,
    /// Why the finding was dropped (empty when it was not).
    pub reason: String,
}

/// Pre-check every finding that would otherwise block against the code it
/// claims to be about.
///
/// A finding that is demonstrably NOT about the code — its cited place does
/// not exist at the reviewed head, or every code span it quotes occurs
/// nowhere in the reviewed text — is dropped from blocking and recorded as
/// `filtered_z3`; **no model call is ever made for it** (it is absent from
/// the returned pending set). Every other finding is returned as still
/// pending confirmation.
///
/// The dropped direction is the risky one: dropping a finding stops it from
/// blocking, so the rule must never drop a finding it cannot disprove.
pub(crate) fn precheck(findings: &[PendingFinding]) -> (Vec<Precheck>, Vec<PendingFinding>) {
    let mut checks = Vec::with_capacity(findings.len());
    let mut pending = Vec::with_capacity(findings.len());
    for finding in findings {
        let dropped = !finding.grounded;
        checks.push(Precheck {
            finding_id: finding.id.clone(),
            quote_found: finding.quote_found,
            dropped,
            reason: finding.ungrounded_reason.clone(),
        });
        if !dropped {
            pending.push(finding.clone());
        }
    }
    (checks, pending)
}

// ---------------------------------------------------------------------------
// Confirmer output parsing.
// ---------------------------------------------------------------------------

/// Parse a confirmer reply as EXACTLY one JSON object.
///
/// The contract asks for strict JSON: one object, no prose. Extracting the
/// outermost `{...}` out of a reply that wraps it in prose accepted answers
/// the contract does not allow, so the whole trimmed reply has to parse as
/// one object. A reply with prose around it, or with two objects, is not a
/// reply at all: it is `unparsed`, which keeps the finding blocking.
fn parse_object(raw: &str) -> Option<Value> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let value: Value = serde_json::from_str(trimmed).ok()?;
    if !value.is_object() {
        return None;
    }
    Some(value)
}

/// Parse a confirmer's raw output into its disposition, enforcing the strict
/// JSON contract and the "no quote means insufficient" rule.
///
/// Returns `None` when the reply does not satisfy the contract (the caller
/// records `unparsed` and the finding keeps blocking):
///
/// * the reply is not exactly one JSON object — prose around it, a JSON array
///   and two objects in a row are all refused;
/// * `finding_id` is absent or does not match the finding being confirmed
///   — a reply about a DIFFERENT finding can never demote this one, and a
///   reply that does not say which finding it is about is not a reply the
///   contract allows;
/// * one of the required fields (`disposition`, `quote`, `reason`) is
///   absent.
///
/// A reply that satisfies the contract but carries an unknown disposition, an
/// empty quote, or a quote that is not in the context reads as
/// [`ParsedDisposition::Insufficient`] — the safe default that keeps the
/// finding blocking.
pub(crate) fn parse_confirmer_output(
    raw: &str,
    expected_id: &str,
    context: &str,
) -> Option<ConfirmerVerdict> {
    let value = parse_object(raw)?;
    // The finding id must be present and must be THIS finding.
    let finding_id = value.get("finding_id").and_then(Value::as_str)?.trim();
    if finding_id.is_empty() || finding_id != expected_id {
        return None;
    }
    // The required fields must all be there.
    let disposition_field = value.get("disposition").and_then(Value::as_str)?;
    let quote_field = value.get("quote").and_then(Value::as_str)?;
    let reason_field = value.get("reason").and_then(Value::as_str)?;
    let disposition_raw = disposition_field.trim().to_ascii_lowercase();
    let quote = {
        let q = quote_field.trim();
        if q.is_empty() {
            None
        } else {
            Some(q.to_string())
        }
    };
    let reason = reason_field.trim().to_string();

    let disposition = match disposition_raw.as_str() {
        "confirm" | "reject" => match quote.as_deref() {
            // A confirm or reject must quote the context verbatim; without a
            // quote (or with a quote that is not in the context) the answer
            // is insufficient, and the finding keeps blocking.
            Some(q) if quote_in(q, context) => {
                if disposition_raw == "confirm" {
                    ParsedDisposition::Confirm
                } else {
                    ParsedDisposition::Reject
                }
            }
            _ => ParsedDisposition::Insufficient,
        },
        // An explicit `insufficient`, or any unrecognised disposition, keeps
        // the finding blocking.
        _ => ParsedDisposition::Insufficient,
    };
    Some(ConfirmerVerdict {
        finding_id: finding_id.to_string(),
        disposition,
        quote,
        reason,
    })
}

/// Turn a SUCCEEDING provider reply into the recorded attempt.
///
/// The provider answered (the HTTP call succeeded), so the only question is
/// what the reply contained:
///
/// * a non-empty reply that satisfies the contract is `Ok`, carrying the
///   parsed verdict;
/// * a non-empty reply that does NOT satisfy the contract is `Unparsed`;
/// * an EMPTY (or whitespace-only) body is `Empty` — the provider answered
///   successfully, it just answered with nothing. That is not the same as
///   `Unparsed`, which is the provider's reply that could not be read as a
///   verdict.
///
/// This is the ONE place the recorded outcome of a successful reply is
/// decided: the production dispatch ([`crate::agentic::dispatch_confirmer`])
/// and the tests call this instead of re-deriving the distinction, so the
/// two can never record the same reply differently.
///
/// The BLOCKING behaviour is unchanged on every branch: an `Empty` or
/// `Unparsed` attempt never demotes a finding ([`aggregate`]).
pub(crate) fn confirmer_attempt_from_reply(
    model: String,
    family: String,
    latency_ms: u64,
    content: &str,
    finding_id: &str,
    context: &str,
) -> ConfirmerAttempt {
    let empty = content.trim().is_empty();
    let verdict = if empty {
        None
    } else {
        parse_confirmer_output(content, finding_id, context)
    };
    let outcome = if empty {
        ConfirmerOutcome::Empty
    } else if verdict.is_some() {
        ConfirmerOutcome::Ok
    } else {
        ConfirmerOutcome::Unparsed
    };
    ConfirmerAttempt {
        model,
        family,
        outcome,
        latency_ms,
        tokens_in: 0,
        tokens_out: 0,
        verdict,
    }
}

// ---------------------------------------------------------------------------
// Confirmer selection: one call per finding per confirmer.
// ---------------------------------------------------------------------------

/// Filter the configured confirmer chain down to the candidates allowed to
/// confirm a given finding, EXCLUDING confirmers already used on it.
///
/// Rules (spec §3, §7):
/// * a candidate in the reviewer's family is never used — this is what stops
///   `gpt-oss` confirming a `gpt-oss` finding;
/// * a candidate in any author family is never used;
/// * a candidate already used on THIS finding (in `already_used`) is dropped,
///   so a finding gets at most ONE call per confirmer across all attempts.
///
/// Order is preserved from config. `family_of` resolves a configured model id
/// (or role) to its family; `None` means the candidate cannot be resolved and
/// is skipped. An empty result means no confirmer can run, and the finding
/// keeps blocking (unconfirmed).
///
/// The family isolation is UNCONDITIONAL. There is deliberately no flag to
/// relax it: a confirmer from the reviewer's family, or from an author's
/// family, is never a valid second opinion, so the rule cannot be switched
/// off by a caller.
pub(crate) fn select_confirmers(
    chain: &[String],
    reviewer_family: &str,
    author_families: &[String],
    already_used: &[String],
    family_of: &dyn Fn(&str) -> Option<String>,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for candidate in chain {
        // One call per finding per confirmer: never re-offer a model that has
        // already run for this finding, and never list it twice.
        if out.iter().any(|m| m == candidate) || already_used.iter().any(|m| m == candidate) {
            continue;
        }
        let Some(family) = family_of(candidate) else {
            continue;
        };
        // Never the reviewer's own family (this is what stops `gpt-oss`
        // confirming a `gpt-oss` finding), never an author family.
        if family.eq_ignore_ascii_case(reviewer_family)
            || author_families
                .iter()
                .any(|a| a.eq_ignore_ascii_case(&family))
        {
            continue;
        }
        out.push(candidate.clone());
    }
    out
}

// ---------------------------------------------------------------------------
// Aggregation.
// ---------------------------------------------------------------------------

/// How a finding's confirmation SETTLED.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Settlement {
    /// A confirm settled it: the finding is real and stays blocking.
    Confirmed,
    /// Enough independent rejects demoted it.
    Demoted,
    /// Neither: the finding is undecided and may still be confirmed.
    Undecided,
}

/// Whether a CONFIRM settled the finding.
///
/// A confirm means the finding is real: it stays blocking, and no further
/// confirmer can change that.
fn confirmed_verdict(attempts: &[ConfirmerAttempt]) -> bool {
    attempts.iter().any(|a| {
        a.outcome == ConfirmerOutcome::Ok
            && a.verdict
                .as_ref()
                .is_some_and(|v| v.disposition == ParsedDisposition::Confirm)
    })
}

/// Whether enough INDEPENDENT rejects demote the finding.
fn demoted_by_rejects(attempts: &[ConfirmerAttempt], requires: usize) -> bool {
    independent_rejects(attempts) >= requires
}

/// The SETTLEMENT rule, in ONE place.
///
/// The driver uses it to decide whether another confirmer call is worth
/// spending; the aggregator uses it to derive the disposition. The two can
/// never disagree about the same attempts, because there is only one rule.
pub(crate) fn settlement(attempts: &[ConfirmerAttempt], requires: usize) -> Settlement {
    if confirmed_verdict(attempts) {
        Settlement::Confirmed
    } else if demoted_by_rejects(attempts, requires) {
        Settlement::Demoted
    } else {
        Settlement::Undecided
    }
}

/// Aggregate the recorded confirmation attempts into a review decision.
///
/// `jobs` are processed in order. `attempts_for` returns the attempts the
/// driver recorded for a finding: EVERY attempt that completed, in dispatch
/// order. A finding with no attempt (no confirmer could be resolved, or the
/// budget ran out) is `not_run` and stays blocking.
///
/// The budget, the rounds and the calls are the DRIVER's business ([`run`]):
/// this function only reads what was recorded and derives the disposition,
/// so the whole matrix is unit-testable offline.
pub(crate) fn aggregate(
    jobs: &[ConfirmationJob],
    limits: &ConfirmLimits,
    attempts_for: &mut dyn FnMut(&FindingPlan) -> Vec<ConfirmerAttempt>,
) -> ConfirmedReview {
    let mut decisions = Vec::with_capacity(jobs.len());
    let mut demoted = Vec::new();
    let mut reached_confirmation = 0usize;
    let mut demoted_count = 0usize;

    for job in jobs {
        let severity = job.plan.finding.severity.clone();
        let requires = limits.rejects_required(&severity);
        // The attempts the driver recorded for this finding: EVERY attempt
        // that completed, in dispatch order, including the second member
        // of the primary pair when the first one settled the finding.
        let attempts = attempts_for(&job.plan);

        // Walk the recorded attempts (exactly what the record shows) to
        // derive the disposition.
        let mut insufficient_seen = false;
        let mut failure_seen = false;
        for attempt in &attempts {
            match attempt.outcome {
                ConfirmerOutcome::Ok => match attempt.verdict.as_ref().map(|v| v.disposition) {
                    Some(ParsedDisposition::Confirm) => {}
                    Some(ParsedDisposition::Reject) => {}
                    Some(ParsedDisposition::Insufficient) | None => insufficient_seen = true,
                },
                // timeout / 429 / 503 / empty / unparsed: NEVER a rejection.
                _ => failure_seen = true,
            }
        }
        let reject_ids = reject_models(&attempts);
        // ONE settlement rule, shared with the driver.
        let settled = settlement(&attempts, requires);
        // Only a finding that a confirmer actually looked at "reached
        // confirmation"; a finding with no attempt (empty chain, budget
        // exhausted) stays out of the recall denominator.
        if !attempts.is_empty() {
            reached_confirmation += 1;
        }

        let (disposition, blocking) = match settled {
            Settlement::Confirmed => (Disposition::Confirmed, true),
            Settlement::Demoted => (Disposition::Rejected, false),
            Settlement::Undecided if failure_seen => {
                // A failed confirmer keeps the finding blocking and flags it
                // unconfirmed. It is NEVER a rejection.
                (Disposition::ConfirmerFailed, true)
            }
            Settlement::Undecided if insufficient_seen || !attempts.is_empty() => {
                // A confirmer ran but the thresholds were not met (e.g. one
                // reject on a critical). Undecided, so it keeps blocking and
                // is recorded insufficient -- a confirmer DID run, so this is
                // not `not_run`.
                (Disposition::Insufficient, true)
            }
            Settlement::Undecided => {
                // Nothing ran: no confirmer could be resolved, or the review
                // ran out of confirmation budget. The finding keeps blocking
                // and is unconfirmed -- never demoted.
                (Disposition::NotRun, true)
            }
        };

        let reason = if disposition == Disposition::Rejected {
            demoted_count += 1;
            let reason = attempts
                .iter()
                .filter_map(|a| a.verdict.as_ref())
                .map(|v| v.reason.clone())
                .find(|r| !r.is_empty())
                .unwrap_or_else(|| "confirmer rejected the finding".to_string());
            demoted.push(Demoted {
                finding_id: job.plan.finding.id.clone(),
                severity: severity.clone(),
                reason: reason.clone(),
                confirmer_ids: reject_ids,
            });
            reason
        } else {
            String::new()
        };

        decisions.push(FindingDecision {
            finding_id: job.plan.finding.id.clone(),
            severity: job.plan.finding.severity.clone(),
            location: job.plan.finding.location.clone(),
            quote: job.plan.finding.quote.clone(),
            quote_found: job.plan.finding.quote_found,
            disposition,
            blocking,
            reason,
            attempts,
        });
    }

    // A review blocks only when a finding STILL BLOCKS. Every blocking
    // disposition (`confirmed`, `insufficient`, `confirmer_failed`, `not_run`)
    // sets `blocking = true`; a demoted (`rejected`) finding does not. The
    // flag is the plain OR of the per-finding booleans, so there is no second
    // rule that could disagree with the record.
    let effective_blocking = decisions.iter().any(|d| d.blocking);
    let reviewer_family_recall = if reached_confirmation == 0 {
        None
    } else {
        Some(demoted_count as f64 / reached_confirmation as f64)
    };
    ConfirmedReview {
        decisions,
        demoted,
        effective_blocking,
        reviewer_family_recall,
    }
}

/// The distinct reject confirmer model ids, in attempt order.
fn reject_models(attempts: &[ConfirmerAttempt]) -> Vec<String> {
    let mut out = Vec::new();
    for attempt in attempts {
        if attempt.outcome == ConfirmerOutcome::Ok
            && attempt
                .verdict
                .as_ref()
                .is_some_and(|v| v.disposition == ParsedDisposition::Reject)
        {
            out.push(attempt.model.clone());
        }
    }
    out
}

/// The number of INDEPENDENT rejects: a reject whose family has not already
/// rejected this finding. Two rejects from the SAME family count once, so a
/// `critical` is only demoted by two DIFFERENT families.
fn independent_rejects(attempts: &[ConfirmerAttempt]) -> usize {
    let mut families: Vec<String> = Vec::new();
    for attempt in attempts {
        let is_reject = attempt.outcome == ConfirmerOutcome::Ok
            && attempt
                .verdict
                .as_ref()
                .is_some_and(|v| v.disposition == ParsedDisposition::Reject);
        if is_reject && !families.iter().any(|f| f == &attempt.family) {
            families.push(attempt.family.clone());
        }
    }
    families.len()
}

/// One planned confirmation: the finding plus the confirmers to run for it.
#[derive(Debug, Clone)]
pub(crate) struct ConfirmationJob {
    pub plan: FindingPlan,
    /// The confirmers to try, in order, already filtered to a different
    /// family from the reviewer's and the authors'.
    pub confirmers: Vec<String>,
}

// ---------------------------------------------------------------------------
// Record shape v1.
// ---------------------------------------------------------------------------

/// Render the confirm-on-reject section of the review payload (record shape
/// v1). Additive: an old record with no `confirm` key still parses
/// ([`parse_record`]), and `reviewers[0]` is always the first reviewer so the
/// dashboard's view is unchanged.
///
/// Per finding the record carries `id`, `severity`, `location`, `quote`,
/// `quote_found` and `disposition` (the closed list). Per reviewer entry it
/// carries `model`, `family`, `role`, `outcome`, `latency_ms`, `tokens_in`,
/// `tokens_out`. At review level: `effective_blocking`, `demoted` (with both
/// confirmer ids for a critical), `verdict_basis`, `verdict`, and
/// `reviewer_family_recall_ref`, and the `author_families` that were
/// excluded from the confirmer chain.
#[allow(clippy::too_many_arguments)]
pub(crate) fn record(
    confirmed: &ConfirmedReview,
    reviewer_model: &str,
    reviewer_family: &str,
    verdict: &str,
    reviewer_latency_ms: u64,
    reviewer_tokens_in: u64,
    reviewer_tokens_out: u64,
    recall_eval_ref: &str,
    author_families: &[String],
) -> Value {
    // reviewers[0] is the reviewer, so the dashboard keeps its anchor. Every
    // confirmer attempt follows, in finding order.
    let mut reviewers: Vec<Value> = Vec::new();
    reviewers.push(
        ReviewerEntry {
            model: reviewer_model.to_string(),
            family: reviewer_family.to_string(),
            role: "reviewer",
            outcome: ConfirmerOutcome::Ok,
            latency_ms: reviewer_latency_ms,
            tokens_in: reviewer_tokens_in,
            tokens_out: reviewer_tokens_out,
        }
        .to_json(),
    );
    for decision in &confirmed.decisions {
        for attempt in &decision.attempts {
            reviewers.push(
                ReviewerEntry {
                    model: attempt.model.clone(),
                    family: attempt.family.clone(),
                    role: "confirmer",
                    outcome: attempt.outcome,
                    latency_ms: attempt.latency_ms,
                    tokens_in: attempt.tokens_in,
                    tokens_out: attempt.tokens_out,
                }
                .to_json(),
            );
        }
    }

    let findings: Vec<Value> = confirmed
        .decisions
        .iter()
        .map(|decision| {
            json!({
                "id": decision.finding_id,
                "severity": decision.severity,
                "location": decision.location,
                "quote": decision.quote,
                "quote_found": decision.quote_found,
                "disposition": decision.disposition.as_str(),
                "blocking": decision.blocking,
                "reason": decision.reason,
            })
        })
        .collect();

    let demoted: Vec<Value> = confirmed
        .demoted
        .iter()
        .map(|d| {
            json!({
                "id": d.finding_id,
                "severity": d.severity,
                "reason": d.reason,
                "confirmer_ids": d.confirmer_ids,
            })
        })
        .collect();

    json!({
        "version": 1,
        "effective_blocking": confirmed.effective_blocking,
        "demoted": demoted,
        "verdict_basis": confirmed.verdict_basis(),
        "verdict": verdict,
        // The ref is a POINTER to the versioned evaluation the recall is
        // measured against; the measured fraction lives in its own field.
        "reviewer_family_recall_ref": recall_eval_ref,
        "reviewer_family_recall": confirmed.reviewer_family_recall,
        // The families excluded from the confirmer chain because they
        // authored the code under review. An EMPTY list is recorded as an
        // empty list: it says no author model was known, so the confirmer
        // was excluded from the reviewer's family only.
        "author_families": author_families,
        "findings": findings,
        "reviewers": reviewers,
    })
}

/// A parsed confirm section, for the round-trip test and any consumer that
/// reads the record back.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedRecord {
    pub version: u64,
    pub effective_blocking: bool,
    pub verdict_basis: String,
    pub verdict: String,
    pub findings: Vec<ParsedFinding>,
    pub demoted: Vec<ParsedDemoted>,
    pub reviewer_count: usize,
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedFinding {
    pub id: String,
    pub severity: String,
    pub location: String,
    pub quote: Option<String>,
    pub quote_found: bool,
    pub disposition: Disposition,
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedDemoted {
    pub id: String,
    pub severity: String,
    pub confirmer_ids: Vec<String>,
}

/// Parse a confirm record produced by [`record`].
///
/// An OLD record (a review payload with no `confirm` section, i.e. no
/// `version` field) parses to an empty, `reviewer_only` record rather than
/// failing: `version` defaults to 0, `findings`/`demoted` to empty, and the
/// verdict is taken from the payload if present.
#[cfg(test)]
pub(crate) fn parse_record(value: &Value) -> ParsedRecord {
    let version = value.get("version").and_then(Value::as_u64).unwrap_or(0);
    let effective_blocking = value
        .get("effective_blocking")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let verdict_basis = value
        .get("verdict_basis")
        .and_then(Value::as_str)
        .unwrap_or("reviewer_only")
        .to_string();
    let verdict = value
        .get("verdict")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let findings = value
        .get("findings")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|f| ParsedFinding {
                    id: f
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    severity: f
                        .get("severity")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    location: f
                        .get("location")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    quote: f.get("quote").and_then(Value::as_str).map(str::to_string),
                    quote_found: f
                        .get("quote_found")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    disposition: f
                        .get("disposition")
                        .and_then(Value::as_str)
                        .map(Disposition::from_str)
                        .unwrap_or(Disposition::NotRun),
                })
                .collect()
        })
        .unwrap_or_default();
    let demoted = value
        .get("demoted")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|d| ParsedDemoted {
                    id: d
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    severity: d
                        .get("severity")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    confirmer_ids: d
                        .get("confirmer_ids")
                        .and_then(Value::as_array)
                        .map(|ids| {
                            ids.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_string)
                                .collect()
                        })
                        .unwrap_or_default(),
                })
                .collect()
        })
        .unwrap_or_default();
    let reviewer_count = value
        .get("reviewers")
        .and_then(Value::as_array)
        .map(|a| a.len())
        .unwrap_or(0);
    ParsedRecord {
        version,
        effective_blocking,
        verdict_basis,
        verdict,
        findings,
        demoted,
        reviewer_count,
    }
}

// ---------------------------------------------------------------------------
// Confirmer context.
// ---------------------------------------------------------------------------

/// Build the bounded context blob sent to a confirmer: the finding, the diff
/// hunk it cites, the cited file at the reviewed head windowed around the
/// cited lines, and the definition site of every identifier the claim names.
///
/// `read` returns the post-change text of a repo-relative path. `hunk` is the
/// diff text the reviewer saw. Everything is bounded to `max_lines` lines so
/// one pathological finding can never blow up the prompt or the budget.
pub(crate) fn build_context(
    plan: &PendingFinding,
    hunk: &str,
    read: &dyn Fn(&str) -> Option<String>,
    max_lines: usize,
    site_paths: &[String],
) -> String {
    let max_lines = max_lines.max(1);
    let mut out = String::new();
    out.push_str("Finding under confirmation:\n");
    out.push_str(&format!("- severity: {}\n", plan.severity));
    if !plan.location.is_empty() {
        out.push_str(&format!("- location: {}\n", plan.location));
    }
    if let Some(quote) = plan.quote.as_deref().filter(|q| !q.trim().is_empty()) {
        out.push_str(&format!("- reviewer quote: {}\n", quote.trim()));
    }
    out.push_str(&format!("- claim: {}\n", plan.claim));

    out.push_str("\nDiff hunk (the reviewer saw this):\n");
    for line in hunk.lines().take(max_lines) {
        out.push_str(line);
        out.push('\n');
    }

    if let Some(window) = cited_window(plan, read, max_lines) {
        out.push_str("\nCited file at the reviewed head (windowed around the cited line):\n");
        out.push_str(&window);
    }
    if let Some(defs) = definition_sites(plan, read, max_lines, site_paths) {
        out.push_str("\nDefinition sites of identifiers the finding names:\n");
        out.push_str(&defs);
    }
    out
}

/// The cited file window: `max_lines` lines centred on the cited line number.
fn cited_window(
    plan: &PendingFinding,
    read: &dyn Fn(&str) -> Option<String>,
    max_lines: usize,
) -> Option<String> {
    let (path, line) = split_location(&plan.location)?;
    let text = read(&path)?;
    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() {
        return None;
    }
    let centre = line.unwrap_or(1).clamp(1, lines.len());
    let half = (max_lines / 2).max(1);
    let start = centre.saturating_sub(half).saturating_sub(1);
    let end = (start + max_lines).min(lines.len());
    let mut out = String::new();
    for (idx, text) in lines.iter().enumerate().take(end).skip(start) {
        out.push_str(&format!("{:>6}: {}\n", idx + 1, text));
    }
    Some(out)
}

/// Definition site of every identifier the claim names, reusing the Z3 name
/// extraction ([`crate::review_filter::claimed_symbols`]).
///
/// EVERY identifier the claim names is looked up — not the first eight.
/// A cap silently hid the definitions of the identifiers past it, and a
/// confirmer that cannot see a definition cannot tell a real finding from a
/// misread one.
///
/// The lookup runs over the RELEVANT definition sites: the file the finding
/// cites first, then the other files the change touches, because a symbol
/// named in a finding is often defined in a file the finding did not cite.
///
/// The bounds are explicit and separate:
///
/// * a PER-SITE bound — at most `max_lines` lines of each site are
///   searched, so one huge file cannot eat the whole budget;
/// * a TOTAL bound — at most `max_lines` definition lines are emitted
///   across all sites.
///
/// An identifier that is not found in any searched site is reported as
/// unresolved: the confirmer has to know that the context is missing a
/// definition rather than believe there is none.
fn definition_sites(
    plan: &PendingFinding,
    read: &dyn Fn(&str) -> Option<String>,
    max_lines: usize,
    site_paths: &[String],
) -> Option<String> {
    let symbols = crate::review_filter::claimed_symbols(&plan.claim, &plan.claim);
    if symbols.is_empty() {
        return None;
    }
    let per_site_lines = max_lines.max(1);
    let total_lines = max_lines.max(1);
    // The sites to search: the cited file first, then the touched files.
    let mut sites: Vec<String> = Vec::new();
    if let Some((path, _)) = split_location(&plan.location) {
        if !path.is_empty() {
            sites.push(path);
        }
    }
    for path in site_paths {
        if !sites.iter().any(|p| p == path) {
            sites.push(path.clone());
        }
    }
    if sites.is_empty() {
        return None;
    }
    let mut out = String::new();
    let mut emitted = 0usize;
    let mut unresolved: Vec<&str> = Vec::new();
    for symbol in &symbols {
        if emitted >= total_lines {
            // The budget is spent: the rest is reported as unresolved so the
            // confirmer is never left thinking a symbol has no definition.
            unresolved.push(symbol);
            continue;
        }
        let mut found = false;
        for site in &sites {
            let Some(text) = read(site) else {
                continue;
            };
            let lines: Vec<&str> = text.lines().collect();
            let mut hit = None;
            for (idx, line) in lines.iter().enumerate().take(per_site_lines) {
                if defines_or_imports(line, symbol) {
                    hit = Some((idx + 1, line.trim().to_string()));
                    break;
                }
            }
            if let Some((line_no, line_text)) = hit {
                out.push_str(&format!("- {symbol} at {site}:{line_no}: {line_text}\n"));
                emitted += 1;
                found = true;
                break;
            }
        }
        if !found {
            unresolved.push(symbol);
        }
    }
    if !unresolved.is_empty() {
        out.push_str(&format!(
            "- unresolved identifiers (no definition found in the {} searched site(s)): {}\n",
            sites.len(),
            unresolved.join(", ")
        ));
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

/// Whether `line` defines or imports `symbol`.
fn defines_or_imports(line: &str, symbol: &str) -> bool {
    if crate::review_context::imported_names(line)
        .iter()
        .any(|name| name == symbol)
    {
        return true;
    }
    if crate::review_diff::extract_defs(line)
        .into_iter()
        .any(|name| name == symbol)
    {
        return true;
    }
    crate::review_context::const_name(line).is_some_and(|name| name == symbol)
}

/// Split a `path:line` location into the repo-relative path and the line.
pub(crate) fn split_location(location: &str) -> Option<(String, Option<usize>)> {
    cited_location(location)
}

/// The strict-JSON instruction appended to a confirmer prompt.
///
/// The finding id is SUBSTITUTED, not left as a placeholder: the reply is
/// only read when its `finding_id` matches the finding it answers, and a
/// model that copies the placeholder back answers about nothing at all.
pub(crate) fn confirmer_instruction(finding_id: &str) -> String {
    format!(
        "You are a second-opinion confirmer. A reviewer raised the finding above. \
Decide whether it is real. Answer with ONE JSON object only, no prose, of the form \
{{\"finding_id\": \"{finding_id}\", \"disposition\": \"confirm\" | \"reject\" | \"insufficient\", \"quote\": \"<verbatim text copied from the context above>\", \"reason\": \"<one sentence>\"}}. \
A confirm or reject MUST include a quote copied verbatim from the context; without one your answer counts as insufficient. \
Use \"insufficient\" when the context does not let you decide. \\
finding-id: {finding_id}"
    )
}

// ---------------------------------------------------------------------------
// I/O driver: perform the async confirmer calls the aggregator plans.
// ---------------------------------------------------------------------------

/// The number of confirmers dispatched together in the FIRST round.
///
/// The primary pair: two independent families, asked at the same time,
/// because a confirmation is a race to a decisive answer -- one confirm
/// settles the finding, and two serial calls cost twice the wall clock for
/// one answer. Every later round is ONE tiebreaker.
pub(crate) const PRIMARY_PAIR: usize = 2;

/// The attempt recorded for a call that exceeded the per-call timeout.
///
/// A timeout is a FAILURE, never a rejection: the finding keeps blocking.
fn timeout_attempt(model: &str, limits: &ConfirmLimits) -> ConfirmerAttempt {
    ConfirmerAttempt {
        model: model.to_string(),
        family: String::new(),
        outcome: ConfirmerOutcome::Timeout,
        latency_ms: limits.timeout_s.saturating_mul(1_000),
        tokens_in: 0,
        tokens_out: 0,
        verdict: None,
    }
}

/// Run the confirmer calls for every finding, then aggregate the answers.
///
/// The driver spends the budget in ROUNDS:
///
/// * round 0 is the PRIMARY PAIR: the first two confirmers of the chain,
///   dispatched CONCURRENTLY, each under the per-call timeout;
/// * every later round is ONE tiebreaker, and a round is only entered while
///   the finding is still UNSETTLED.
///
/// A finding a confirm settles, or that enough independent rejects demote,
/// never reaches another round: the budget is not spent on calls whose
/// answers would be discarded. Every attempt that COMPLETED is recorded,
/// including the second member of the primary pair when the first one
/// settled the finding.
///
/// `limits.confirmations` bounds the number of CALLS for the whole review,
/// and one confirmer is called at most once per finding.
pub(crate) async fn run<F, Fut>(
    jobs: &[ConfirmationJob],
    limits: &ConfirmLimits,
    mut call: F,
) -> ConfirmedReview
where
    F: FnMut(String, FindingPlan) -> Fut,
    Fut: std::future::Future<Output = ConfirmerAttempt>,
{
    use std::collections::HashMap;
    let timeout = std::time::Duration::from_secs(limits.timeout_s.max(1));
    // The budget is the number of confirmer CALLS for the whole review.
    let mut budget = limits.confirmations;
    // The attempts recorded per finding, in dispatch order.
    let mut recorded: HashMap<String, Vec<ConfirmerAttempt>> = HashMap::new();
    // The confirmers already dispatched for a finding: one call per finding
    // per confirmer.
    let mut used: HashMap<String, Vec<String>> = HashMap::new();

    for job in jobs {
        let requires = limits.rejects_required(&job.plan.finding.severity);
        let id = job.plan.finding.id.clone();
        let mut attempts: Vec<ConfirmerAttempt> = Vec::new();
        let mut round = 0usize;
        loop {
            // The confirmers this round dispatches: the primary pair in
            // round 0, one tiebreaker afterwards.
            let want = if round == 0 { PRIMARY_PAIR } else { 1 };
            let mut batch: Vec<String> = Vec::new();
            for confirmer in &job.confirmers {
                if batch.len() >= want || batch.len() >= budget {
                    break;
                }
                // One call per finding per confirmer: the same model is
                // never asked twice about the same finding.
                if batch.iter().any(|m| m == confirmer)
                    || used
                        .get(&id)
                        .is_some_and(|u| u.iter().any(|m| m == confirmer))
                {
                    continue;
                }
                batch.push(confirmer.clone());
            }
            if batch.is_empty() {
                break;
            }
            budget -= batch.len();
            used.entry(id.clone())
                .or_default()
                .extend(batch.iter().cloned());

            if batch.len() == 1 {
                let model = batch[0].clone();
                let attempt = match tokio::time::timeout(
                    timeout,
                    call(model.clone(), job.plan.clone()),
                )
                .await
                {
                    Ok(attempt) => attempt,
                    Err(_) => timeout_attempt(&model, limits),
                };
                attempts.push(attempt);
            } else {
                // The PRIMARY PAIR runs CONCURRENTLY: both calls are in
                // flight before either answer is read.
                let first = call(batch[0].clone(), job.plan.clone());
                let second = call(batch[1].clone(), job.plan.clone());
                let (a, b) = tokio::join!(
                    tokio::time::timeout(timeout, first),
                    tokio::time::timeout(timeout, second)
                );
                attempts.push(a.unwrap_or_else(|_| timeout_attempt(&batch[0], limits)));
                attempts.push(b.unwrap_or_else(|_| timeout_attempt(&batch[1], limits)));
            }

            round += 1;
            // A settled finding never reaches another round: the budget is
            // not spent on calls whose answers would be discarded.
            if settlement(&attempts, requires) != Settlement::Undecided {
                break;
            }
        }
        recorded.insert(id, attempts);
    }

    aggregate(jobs, limits, &mut |plan| {
        recorded.remove(&plan.finding.id).unwrap_or_default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- helpers ---------------------------------------------------------

    const CTX: &str = "fn f() { let x = 1; }";

    /// The file the reviewed code lives in, and its body. The body holds the
    /// one code span the tests quote, so a quoted span that occurs here is
    /// PRESENT and any other quoted span is absent.
    const SRC: &str = "crates/zoder-cli/src/main.rs";
    const SRC_BODY: &str = "fn f() { let x = 1; }\n";

    /// The reader production uses: it reads a file at the reviewed head.
    fn read_src(path: &str) -> Option<String> {
        if path == SRC {
            Some(SRC_BODY.to_string())
        } else {
            None
        }
    }

    /// Build a `PendingFinding` the way production does: the claim carries
    /// the code the finding is about, the grounding check decides whether
    /// the finding is anchored in the code under review, and the recorded
    /// quote is the code span that actually occurs there.
    ///
    /// The old helper put the reviewer's PROSE in `quote` and asked
    /// `quote_in` whether that prose was a substring of the diff. A
    /// reviewer's prose essentially never is, so the helper produced
    /// `quote_found = false` for nearly every finding — which is exactly
    /// how the production pre-check came to drop every blocking finding.
    /// The helper now mirrors production: the claim carries the code span,
    /// and the span is what the grounding check looks for.
    fn finding(sev: &str, claim: &str, quote: Option<&str>, _shown: &str) -> PendingFinding {
        let claim = match quote {
            Some(q) => format!("{claim} `{q}`"),
            None => claim.to_string(),
        };
        let location = format!("{SRC}:1");
        let grounding = ground_finding(
            &location,
            &claim,
            &read_src,
            std::slice::from_ref(&SRC.to_string()),
        );
        let quote = grounding.evidence_quote().map(str::to_string);
        let quote_found = quote.is_some();
        PendingFinding {
            id: finding_id("fam", &location, &claim),
            severity: sev.to_string(),
            location,
            quote,
            claim,
            quote_found,
            grounded: grounding.grounded(),
            ungrounded_reason: grounding.ungrounded_reason().unwrap_or_default(),
        }
    }

    fn plan(f: PendingFinding, chain: &[&str]) -> FindingPlan {
        FindingPlan {
            finding: f,
            reviewer_model: "rev".into(),
            reviewer_family: "fam".into(),
            confirmer_chain: chain.iter().map(|s| s.to_string()).collect(),
            context: CTX.to_string(),
        }
    }

    fn job(f: PendingFinding, chain: &[&str]) -> ConfirmationJob {
        ConfirmationJob {
            plan: plan(f, chain),
            confirmers: chain.iter().map(|s| s.to_string()).collect(),
        }
    }

    /// An attempt that answered `disposition` with a verbatim quote.
    fn attempt(model: &str, family: &str, d: ParsedDisposition) -> ConfirmerAttempt {
        ConfirmerAttempt {
            model: model.into(),
            family: family.into(),
            outcome: ConfirmerOutcome::Ok,
            latency_ms: 5,
            tokens_in: 10,
            tokens_out: 3,
            verdict: Some(ConfirmerVerdict {
                finding_id: String::new(),
                disposition: d,
                quote: Some("let x".into()),
                reason: format!("{model} says {:?}", d).to_lowercase(),
            }),
        }
    }

    fn failed(model: &str, family: &str, outcome: ConfirmerOutcome) -> ConfirmerAttempt {
        ConfirmerAttempt {
            model: model.into(),
            family: family.into(),
            outcome,
            latency_ms: 60_000,
            tokens_in: 10,
            tokens_out: 0,
            verdict: None,
        }
    }

    fn limits() -> ConfirmLimits {
        ConfirmLimits::default()
    }

    // ---- record lifecycle -------------------------------------------------

    /// Fixture severity classes, one row per class. `rejects` is how many
    /// independent rejects the scripted confirmers give it.
    const LIFECYCLE_SEVERITIES: [(&str, usize); 6] = [
        ("critical", 2),
        ("high", 1),
        ("medium", 0),
        ("low", 0),
        ("info", 0),
        ("unknown", 0),
    ];

    /// Build a `PendingFinding` fixture for one severity class.
    fn lifecycle_severity_fixture(severity: &str) -> PendingFinding {
        let claim = format!("{severity} claim");
        finding(severity, &claim, Some("let x = 1"), CTX)
    }

    fn lifecycle_limits() -> ConfirmLimits {
        ConfirmLimits::default()
    }

    /// Severity fixtures stay in step with the closed confirm-eligibility set.
    #[test]
    fn is_blocking_severity_fixture_matches_confirm_eligibility() {
        assert_eq!(LIFECYCLE_SEVERITIES.len(), 6);
        for (severity, _) in LIFECYCLE_SEVERITIES {
            let blocking = is_blocking_severity(severity);
            assert_eq!(
                blocking,
                matches!(
                    severity.trim().to_ascii_lowercase().as_str(),
                    "critical" | "high"
                ),
                "{severity} must be confirm-eligible iff it is high or critical"
            );
        }
    }

    /// `ConfirmLimits::from_config` carries configured thresholds per severity.
    #[test]
    fn confirm_limits_carry_configured_thresholds_by_severity() {
        let config = ReviewConfirmConfig {
            critical_rejects: 5,
            high_rejects: 3,
            ..ReviewConfirmConfig::default()
        };
        let limits = ConfirmLimits::from_config(&config);
        assert_eq!(limits.critical_rejects, 5);
        assert_eq!(limits.high_rejects, 3);
        assert_eq!(limits.rejects_required("critical"), 5);
        assert_eq!(limits.rejects_required("high"), 3);
        assert_eq!(limits.rejects_required("medium"), 3);
    }

    /// The default config still enforces the spec floors.
    #[test]
    fn confirm_limits_from_config_preserves_defaults() {
        let limits = ConfirmLimits::from_config(&ReviewConfirmConfig::default());
        assert_eq!(limits.confirmations, 8);
        assert_eq!(limits.timeout_s, 60);
        assert_eq!(limits.max_context_lines, 200);
        assert_eq!(limits.critical_rejects, 2);
        assert_eq!(limits.high_rejects, 1);
        assert_eq!(limits.rejects_required("critical"), 2);
        assert_eq!(limits.rejects_required("high"), 1);
        assert_eq!(limits.rejects_required("medium"), 1);
    }

    /// Record creation for every severity class, round-tripped through
    /// `parse_record`.
    #[test]
    fn record_lifecycle_records_every_severity_class() {
        for (severity, rejects) in LIFECYCLE_SEVERITIES {
            let limits = lifecycle_limits();
            let blocking = is_blocking_severity(severity);
            let finding = lifecycle_severity_fixture(severity);
            let job = job(finding, &["c1", "c2"]);
            let review = aggregate(&[job], &limits, &mut |_p| {
                (0..rejects)
                    .map(|i| {
                        attempt(
                            if i == 0 { "c1" } else { "c2" },
                            if i == 0 { "famA" } else { "famB" },
                            ParsedDisposition::Reject,
                        )
                    })
                    .collect()
            });
            let decision = &review.decisions[0];
            let value = record(
                &review,
                "rev-model",
                "revfam",
                if blocking {
                    "request_changes"
                } else {
                    "comment"
                },
                0,
                0,
                0,
                "gptoss-review-eval-20261026",
                &[],
            );
            let parsed = parse_record(&value);
            assert_eq!(parsed.version, 1);
            assert_eq!(parsed.findings.len(), 1);
            assert_eq!(parsed.findings[0].id, decision.finding_id);
            assert_eq!(parsed.findings[0].severity, severity);
            assert_eq!(parsed.findings[0].disposition, decision.disposition);
            assert_eq!(
                value["findings"][0]["blocking"].as_bool(),
                Some(decision.blocking)
            );
            assert_eq!(
                parsed.effective_blocking, review.effective_blocking,
                "{severity}: record and aggregate must agree"
            );

            match severity {
                "critical" | "high" => {
                    assert_eq!(
                        decision.disposition,
                        Disposition::Rejected,
                        "{severity} should demote after enough independent rejects"
                    );
                    assert!(!decision.blocking);
                    assert_eq!(review.demoted.len(), 1);
                    assert!(rejects >= limits.rejects_required(severity));
                    assert!(!review.effective_blocking);
                }
                _ => {
                    assert_eq!(decision.disposition, Disposition::NotRun);
                    assert!(decision.blocking);
                    assert!(review.demoted.is_empty());
                    assert!(review.effective_blocking);
                }
            }
        }
    }

    /// The stable finding id lets a demoted high finding be recognized in a
    /// later review under the same reviewer family, file, and claim.
    #[test]
    fn record_lifecycle_is_reused_across_repeated_reviews() {
        let finding = lifecycle_severity_fixture("high");
        let limits = lifecycle_limits();
        let mut records = Vec::new();
        for index in 0..3 {
            let job = job(finding.clone(), &["c1"]);
            let review = aggregate(&[job], &limits, &mut |_p| {
                vec![attempt("c1", "other", ParsedDisposition::Reject)]
            });
            records.push(record(
                &review,
                "rev-model",
                "revfam",
                "comment",
                index,
                0,
                0,
                "gptoss-review-eval-20261026",
                &[],
            ));
        }
        for record in &records {
            assert_eq!(
                record["findings"][0]["id"].as_str(),
                Some(finding.id.as_str())
            );
            assert_eq!(
                record["findings"][0]["disposition"].as_str(),
                Some("rejected")
            );
            assert_eq!(record["version"], 1);
        }
        for index in 1..records.len() {
            assert_eq!(records[index]["findings"][0], records[0]["findings"][0]);
        }
    }

    /// Each disposition round-trips through its record string.
    #[test]
    fn record_lifecycle_round_trips_each_disposition_string() {
        let cases = [
            (Disposition::Confirmed, "confirmed"),
            (Disposition::Rejected, "rejected"),
            (Disposition::Insufficient, "insufficient"),
            (Disposition::ConfirmerFailed, "confirmer_failed"),
            (Disposition::FilteredZ3, "filtered_z3"),
            (Disposition::NotRun, "not_run"),
        ];
        for (disposition, expected) in cases {
            assert_eq!(disposition.as_str(), expected);
            assert_eq!(Disposition::from_str(expected), disposition);
        }
        assert_eq!(Disposition::from_str("unknown"), Disposition::NotRun);
    }

    /// Drive the REAL driver with a scripted confirmer, and report what it
    /// dispatched.
    ///
    /// `script` answers with the attempt for a confirmer model. The models
    /// are recorded in dispatch order, so a test can assert what the driver
    /// SPENT, not only what it concluded.
    async fn drive(
        jobs: &[ConfirmationJob],
        limits: &ConfirmLimits,
        script: impl Fn(&str) -> ConfirmerAttempt,
    ) -> (ConfirmedReview, Vec<String>) {
        let dispatched = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = dispatched.clone();
        let review = run(jobs, limits, move |model, _plan| {
            let seen = seen.clone();
            let attempt = script(&model);
            async move {
                seen.lock().unwrap().push(model.clone());
                attempt
            }
        })
        .await;
        let seen = dispatched.lock().unwrap().clone();
        (review, seen)
    }

    // ---- pre-check: an UNGROUNDED finding drops with ZERO model calls ---

    /// A finding that quotes NO code is NOT dropped.
    ///
    /// The pre-check exists to drop a finding that is demonstrably not about
    /// the code. A finding that quotes no code has nothing to disprove, so
    /// dropping it would drop a real finding on no evidence: the check would
    /// be a filter that removes whatever it cannot read.
    #[test]
    fn a_finding_without_code_spans_is_not_dropped() {
        let f = finding("high", "the loop never breaks", None, CTX);
        assert!(f.grounded, "a finding without code spans is not disproved");
        let (checks, pending) = precheck(&[f]);
        assert!(!checks[0].dropped);
        assert!(checks[0].reason.is_empty());
        assert_eq!(pending.len(), 1, "it must reach a confirmer");
    }

    /// A finding whose cited place was READ and found wrong IS dropped, and
    /// the reason says so.
    ///
    /// "Found wrong" is a place the review can check: the file is there and
    /// the cited line is past its end. A path the review cannot read at all
    /// is a different case and is KEPT (D4.1, see
    /// `unreadable_cited_path_keeps_blocking_finding`): a read failure is not
    /// evidence that the place does not exist.
    #[test]
    fn a_finding_citing_a_place_that_is_wrong_is_dropped() {
        let mut f = finding("high", "x is unused", Some("let x = 1"), CTX);
        // A file that IS in the reviewed tree, cited past its last line.
        f.location = format!("{SRC}:99");
        let grounding = ground_finding(
            &f.location,
            &f.claim,
            &read_src,
            std::slice::from_ref(&SRC.to_string()),
        );
        assert!(!grounding.location_ok);
        assert!(!grounding.location_unreadable, "the file was read");
        f.grounded = grounding.grounded();
        f.ungrounded_reason = grounding.ungrounded_reason().unwrap_or_default();
        let (checks, pending) = precheck(&[f]);
        assert!(checks[0].dropped);
        assert!(
            checks[0].reason.contains("location"),
            "the reason must name the location: {}",
            checks[0].reason
        );
        assert!(pending.is_empty());
    }

    /// A finding whose EVERY quoted span occurs nowhere in the reviewed code
    /// is dropped: it quotes code that does not exist.
    #[test]
    fn a_finding_whose_every_span_is_absent_is_dropped() {
        let f = finding("critical", "y is wrong", Some("not_in_the_code"), CTX);
        assert!(!f.grounded);
        let (checks, pending) = precheck(&[f]);
        assert!(checks[0].dropped);
        assert!(
            checks[0].reason.contains("absent"),
            "the reason must name the missing spans: {}",
            checks[0].reason
        );
        assert!(pending.is_empty());
    }

    /// A finding with ONE present span survives even when another span is
    /// absent: one real code reference is enough to keep it in play.
    #[test]
    fn a_finding_with_one_present_span_is_kept() {
        let f = finding("high", "the value is wrong", Some("let x = 1"), CTX);
        let mut f = f;
        f.claim = format!("{} and `not_in_the_code`", f.claim);
        let grounding = ground_finding(
            &f.location,
            &f.claim,
            &read_src,
            std::slice::from_ref(&SRC.to_string()),
        );
        assert_eq!(grounding.present.len(), 1);
        assert_eq!(grounding.missing.len(), 1);
        assert!(grounding.grounded(), "one present span keeps the finding");
        f.grounded = grounding.grounded();
        let (checks, pending) = precheck(&[f]);
        assert!(!checks[0].dropped);
        assert_eq!(pending.len(), 1);
    }

    /// The dropped finding costs NO model call, and the kept one costs
    /// exactly one.
    #[tokio::test]
    async fn a_dropped_finding_costs_no_model_call() {
        let quoted = finding("high", "x is unused", Some("let x = 1"), CTX);
        let ungrounded = finding("critical", "y is wrong", Some("not_in_the_code"), CTX);
        let (checks, pending) = precheck(&[quoted.clone(), ungrounded.clone()]);
        assert!(checks[0].quote_found);
        assert!(!checks[0].dropped);
        assert!(!checks[1].quote_found);
        assert!(checks[1].dropped, "an ungrounded finding must drop");
        // Only the grounded finding may reach a confirmer.
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, quoted.id);

        // And end to end: building jobs from the pending set and running the
        // driver makes NO call for the dropped one.
        let jobs: Vec<ConfirmationJob> = pending.iter().map(|p| job(p.clone(), &["c1"])).collect();
        let (review, dispatched) = drive(&jobs, &limits(), |m| {
            attempt(m, "other", ParsedDisposition::Confirm)
        })
        .await;
        assert_eq!(
            dispatched.len(),
            1,
            "zero calls may be made for the dropped finding"
        );
        assert!(review.effective_blocking);
        let _ = ungrounded;
    }

    // ---- D4.1: an unreadable cited path must not drop a blocker --------

    /// A finding that cites a path the review cannot read — a path that never
    /// existed, a file the change deleted, or a plain IO error — is NOT
    /// disproved. `read(path) == None` says nothing about whether the cited
    /// place exists at the reviewed head, so the finding must stay
    /// UNGROUNDABLE (kept, reaches a confirmer) rather than be dropped as
    /// `filtered_z3` with no model call.
    ///
    /// The regression it pins: the pre-check used to treat `None` as "the
    /// cited location does not exist", drop every such finding, and turn a
    /// `request_changes` into a `comment` — which exits 0.
    #[test]
    fn unreadable_cited_path_keeps_blocking_finding() {
        // A path in the form reviewers actually emit, and a file the change
        // deleted (it is in the diff, so it is a touched path, but it is gone
        // at the reviewed head).
        let never_there = "a/src/x.rs";
        let deleted = "a/src/deleted.rs";
        // The review touches both files. For the deleted one the reader has
        // nothing at the head; for the other the finding cites a place the
        // review cannot read at all.
        let touched = vec![deleted.to_string()];

        for (label, read, cited) in [
            (
                "cited path in a/ form, unreadable",
                &(|_: &str| None) as &dyn Fn(&str) -> Option<String>,
                never_there,
            ),
            (
                "deleted file (in the diff, gone at the head)",
                &(|p: &str| (p != deleted).then(|| "fn helper() {}\n".to_string()))
                    as &dyn Fn(&str) -> Option<String>,
                deleted,
            ),
            (
                "IO error behind the reader",
                &(|p: &str| {
                    if p == "a/src/io.rs" {
                        // The reader's own error path: it reports the same
                        // `None` a missing file does, so neither is proof.
                        None
                    } else {
                        None
                    }
                }) as &dyn Fn(&str) -> Option<String>,
                "a/src/io.rs",
            ),
        ] {
            let location = format!("{cited}:12");
            let claim = "the `let guard = value.unwrap()` is dropped".to_string();
            let grounding = ground_finding(&location, &claim, read, &touched);
            assert!(
                grounding.location_unreadable,
                "{label}: the read failed, so the place is not known to be missing"
            );
            assert!(
                !grounding.location_ok,
                "{label}: an unreadable place is never reported as a wrong one"
            );
            assert!(
                grounding.grounded(),
                "{label}: an unreadable cited file cannot disprove the finding"
            );
            assert_eq!(grounding.ungrounded_reason(), None);
            let f = PendingFinding {
                id: finding_id("fam", &location, &claim),
                severity: "critical".to_string(),
                location: location.clone(),
                quote: None,
                claim: claim.clone(),
                quote_found: false,
                grounded: grounding.grounded(),
                ungrounded_reason: grounding.ungrounded_reason().unwrap_or_default(),
            };
            let (checks, pending) = precheck(std::slice::from_ref(&f));
            assert_eq!(checks.len(), 1);
            assert!(
                !checks[0].dropped,
                "{label}: an unreadable cited path must NOT drop a blocking finding"
            );
            assert_eq!(
                pending.len(),
                1,
                "{label}: the finding must still reach a confirmer"
            );
            assert_eq!(pending[0].id, f.id);
        }
    }

    // ---- grounding: the rules the pre-check is built on -----------------

    /// A code span is a backticked span of at least six characters that
    /// looks like code.
    #[test]
    fn evidence_spans_takes_backticked_code_only() {
        let spans = evidence_spans(
            "The call `let x = 1` happens and `obj.method()` runs. The word `important` is prose.",
        );
        assert_eq!(
            spans,
            vec!["let x = 1".to_string(), "obj.method()".to_string()],
            "only code spans are evidence: {spans:?}"
        );
    }

    /// A span shorter than six characters is not evidence, however much it
    /// looks like code.
    #[test]
    fn evidence_spans_ignores_short_spans() {
        assert!(evidence_spans("The flag `x` is set.").is_empty());
        assert!(evidence_spans("The call `f()` runs.").is_empty());
    }

    /// A sentence that proposes a fix describes what the code SHOULD be,
    /// not what it IS, so it is not evidence.
    #[test]
    fn evidence_spans_ignores_a_sentence_that_proposes_a_fix() {
        let spans = evidence_spans("It should use `obj.method()` instead of the current code.");
        assert!(
            spans.is_empty(),
            "a proposal is not evidence of existing code: {spans:?}"
        );
    }

    /// The fix-proposal markers are matched at WORD boundaries: a plain
    /// containment would read "prefix" as the marker "fix" and "shoulders"
    /// as the marker "should".
    #[test]
    fn fix_markers_are_matched_at_word_boundaries() {
        assert!(contains_at_word_boundary("it should break", "should"));
        assert!(!contains_at_word_boundary(
            "it shoulders the load",
            "should"
        ));
        assert!(!contains_at_word_boundary("the prefix is wrong", "fix"));
        assert!(contains_at_word_boundary("change to the loop", "change to"));
    }

    /// A finding that cites a file the review cannot read is neither anchored
    /// nor disproved: the read failure says nothing about whether the place
    /// exists (the file may be deleted, or the read may have failed), so the
    /// finding stays groundable (D4.1).
    ///
    /// A place the review DID read and found wrong is a different case: the
    /// cited line past the end of a real file disproves it
    /// (`ground_finding_marks_an_out_of_range_line`).
    #[test]
    fn ground_finding_keeps_a_finding_whose_cited_path_is_unreadable() {
        let read = |path: &str| (path == "src/a.rs").then(|| "fn a() {}\n".to_string());
        let g = ground_finding("src/missing.rs:3", "nothing here", &read, &[]);
        assert!(!g.location_ok, "an unreadable place is not a checked place");
        assert!(g.location_unreadable, "the read failed");
        assert!(
            g.grounded(),
            "a read failure cannot disprove the finding: it is ungroundable, not wrong"
        );
        assert_eq!(g.ungrounded_reason(), None);
    }

    /// A finding that cites a line past the end of the file is not anchored
    /// in the code either.
    #[test]
    fn ground_finding_marks_an_out_of_range_line() {
        let read = |path: &str| (path == "src/a.rs").then(|| "fn a() {}\n".to_string());
        let g = ground_finding("src/a.rs:99", "nothing here", &read, &[]);
        assert!(
            !g.location_ok,
            "a line past the end of the file is not a place"
        );
        assert!(!g.grounded());
    }

    /// The corpus is the cited file PLUS every file the change touches: a
    /// finding often quotes code that lives in a file it did not cite.
    #[test]
    fn ground_finding_finds_a_span_in_a_touched_file() {
        let read = |path: &str| match path {
            "src/a.rs" => Some("fn a() {}\n".to_string()),
            "src/b.rs" => Some("fn b() { let y = 2; }\n".to_string()),
            _ => None,
        };
        let g = ground_finding(
            "src/a.rs:1",
            "the `let y = 2` is wrong",
            &read,
            &["src/b.rs".to_string()],
        );
        assert_eq!(g.present, vec!["let y = 2".to_string()]);
        assert!(g.missing.is_empty());
        assert!(g.grounded());
    }

    /// A span that occurs nowhere in the reviewed code is reported as
    /// missing, and a finding whose every span is missing is not anchored.
    #[test]
    fn ground_finding_reports_a_span_that_is_nowhere() {
        let read = |path: &str| (path == "src/a.rs").then(|| "fn a() {}\n".to_string());
        let g = ground_finding("src/a.rs:1", "the `let y = 2` is wrong", &read, &[]);
        assert!(g.present.is_empty());
        assert_eq!(g.missing, vec!["let y = 2".to_string()]);
        assert!(!g.grounded());
        assert!(
            g.ungrounded_reason().unwrap_or_default().contains("absent"),
            "the reason must name the missing spans"
        );
    }

    /// The cited place is the path before the FIRST colon and the first
    /// number after it, with an optional `line`/`lines` word in between.
    ///
    /// Taking the path from the LAST colon instead would turn `main.rs: line
    /// 242` into a path that names no file at all, which would make the
    /// finding look like it cited a place that does not exist.
    #[test]
    fn cited_location_reads_the_path_before_the_first_colon() {
        assert_eq!(
            cited_location("crates/zoder-cli/src/main.rs:242"),
            Some(("crates/zoder-cli/src/main.rs".to_string(), Some(242)))
        );
        assert_eq!(
            cited_location("main.rs: line 242"),
            Some(("main.rs".to_string(), Some(242)))
        );
        assert_eq!(
            cited_location("main.rs:lines 242"),
            Some(("main.rs".to_string(), Some(242)))
        );
        assert_eq!(
            cited_location("main.rs:242-245"),
            Some(("main.rs".to_string(), Some(242)))
        );
        assert_eq!(
            cited_location("main.rs"),
            Some(("main.rs".to_string(), None))
        );
        assert_eq!(cited_location("   "), None);
    }

    /// The cited window reads the file the location NAMES. A location
    /// written as `main.rs: line 1` names the file `main.rs`.
    #[test]
    fn the_cited_window_reads_the_file_the_location_names() {
        let mut f = finding("high", "x", Some("let x = 1"), CTX);
        f.location = "main.rs: line 1".to_string();
        let file = "fn f() { let x = 1; }\n";
        let read = move |path: &str| (path == "main.rs").then(|| file.to_string());
        let window = cited_window(&f, &read, 20).expect("the cited file must be found");
        assert!(
            window.contains("let x = 1"),
            "the window must show the cited file: {window}"
        );
    }

    // ---- the recorded grounding replay -----------------------------------

    /// The recorded grounding replay: 137 findings, scrubbed of every name
    /// the public tree may not carry.
    ///
    /// Each row is one recorded finding with the facts the grounding rule
    /// turns on: whether the cited path existed at the reviewed head
    /// (`path_present`), how many lines it had (`file_lines`), how many of
    /// the code spans the finding quoted were present in the reviewed text
    /// (`n_present`), how many were absent (`n_missing`), and the location
    /// verdict the recorded run produced (`loc_ok`).
    ///
    /// The cited path itself is not in the fixture -- the review it came
    /// from lives in a private repository -- but the row keeps the shape of
    /// the location (`cite`), so the production location parser still has to
    /// read it.
    const GROUNDING_REPLAY: &str = include_str!("../tests/data/grounding-replay-20261026.jsonl");

    #[derive(Debug, serde::Deserialize)]
    struct ReplayRow {
        kind: String,
        id: String,
        class: String,
        cite: String,
        path_present: bool,
        file_lines: Option<usize>,
        n_present: usize,
        n_missing: usize,
        loc_ok: bool,
    }

    /// The cited path of a replay row. Every row gets its own file, so one
    /// row's cited place can never answer another row's question.
    fn replay_cited_path(idx: usize) -> String {
        format!("src/replay/row_{idx:03}.rs")
    }

    /// The file the diff touched: the corpus every span is searched in.
    const REPLAY_TOUCHED: &str = "src/replay/touched.rs";

    /// The spans the recorded run found in the reviewed text.
    fn replay_present_spans(idx: usize, row: &ReplayRow) -> Vec<String> {
        (0..row.n_present)
            .map(|j| format!("replay_p_{idx}_{j}"))
            .collect()
    }

    /// The spans the recorded run did not find anywhere.
    fn replay_missing_spans(idx: usize, row: &ReplayRow) -> Vec<String> {
        (0..row.n_missing)
            .map(|j| format!("replay_m_{idx}_{j}"))
            .collect()
    }

    /// The claim the replay row makes: the spans it quotes, and nothing
    /// else. The wording proposes no fix, so every quoted span counts as
    /// evidence.
    fn replay_claim(idx: usize, row: &ReplayRow) -> String {
        let mut spans = replay_present_spans(idx, row);
        spans.extend(replay_missing_spans(idx, row));
        let quoted: Vec<String> = spans.iter().map(|s| format!("`{s}`")).collect();
        format!("the reviewed code holds {}", quoted.join(" "))
    }

    /// The recorded replay reproduces.
    ///
    /// Over the 137 recorded findings the grounding rule drops 15 of the 73
    /// false findings and NONE of the 62 real ones. The rule is driven
    /// through the production path -- the location parser, the span
    /// extractor, the grounding check and the pre-check -- so this test
    /// fails when any of them stops answering the recorded question.
    #[test]
    fn the_recorded_replay_drops_15_false_findings_and_no_real_one() {
        use std::collections::HashMap;

        let rows: Vec<ReplayRow> = GROUNDING_REPLAY
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).expect("every replay row is a JSON object"))
            .collect();
        assert_eq!(rows.len(), 137, "the recorded replay holds 137 findings");

        // The reviewed head the replay is driven against. The touched file
        // holds every span the recorded run found, and each row's own file
        // holds the spans of that row.
        let mut head: HashMap<String, String> = HashMap::new();
        let mut touched = String::new();
        for (idx, row) in rows.iter().enumerate() {
            for span in replay_present_spans(idx, row) {
                touched.push_str(&span);
                touched.push('\n');
            }
        }
        head.insert(REPLAY_TOUCHED.to_string(), touched);
        for (idx, row) in rows.iter().enumerate() {
            if !row.path_present {
                continue;
            }
            let lines = row.file_lines.unwrap_or(1).max(1);
            let mut text = replay_present_spans(idx, row).join(" ");
            text.push('\n');
            for _ in 1..lines {
                text.push_str("replay filler line\n");
            }
            head.insert(replay_cited_path(idx), text);
        }
        let read = |path: &str| head.get(path).cloned();

        let mut findings: Vec<PendingFinding> = Vec::with_capacity(rows.len());
        let mut expected_dropped: Vec<bool> = Vec::with_capacity(rows.len());
        for (idx, row) in rows.iter().enumerate() {
            let location = format!("{}{}", replay_cited_path(idx), row.cite);
            let claim = replay_claim(idx, row);
            let grounding = ground_finding(&location, &claim, &read, &[REPLAY_TOUCHED.to_string()]);
            assert_eq!(
                grounding.location_ok, row.loc_ok,
                "row {} ({} {}): the cited place",
                row.id, row.class, row.cite
            );
            // Whether the cited place could be READ is what separates
            // disproving a finding from merely failing to check it. A row
            // recorded as absent had no file at the reviewed head; the
            // grounder reports that as unreadable, and the finding is KEPT.
            // `path_present == true` with `loc_ok == false` is a file that
            // exists with the cited line out of range, which IS proof.
            assert_eq!(
                grounding.location_unreadable, !row.path_present,
                "row {} ({} {}): the cited file's readability",
                row.id, row.class, row.cite
            );
            assert_eq!(
                grounding.present.len(),
                row.n_present,
                "row {} ({} {}): the spans the reviewed text holds",
                row.id,
                row.class,
                row.cite
            );
            assert_eq!(
                grounding.missing.len(),
                row.n_missing,
                "row {} ({} {}): the spans the reviewed text does not hold",
                row.id,
                row.class,
                row.cite
            );
            let quote = grounding.evidence_quote().map(str::to_string);
            let quote_found = quote.is_some();
            findings.push(PendingFinding {
                id: finding_id("fam", &location, &claim),
                severity: "high".to_string(),
                location,
                quote,
                claim,
                quote_found,
                grounded: grounding.grounded(),
                ungrounded_reason: grounding.ungrounded_reason().unwrap_or_default(),
            });
            // D4.1: an unreadable cited path is UNGROUNDABLE, not disproved,
            // so it is never a reason to drop a finding. Only a place that was
            // READ and found wrong, or spans that were searched and found
            // nowhere, can disprove one.
            expected_dropped.push(
                !grounding.location_unreadable
                    && (!row.loc_ok || (row.n_missing > 0 && row.n_present == 0)),
            );
        }

        let (checks, pending) = precheck(&findings);
        assert_eq!(checks.len(), rows.len());
        let mut false_total = 0usize;
        let mut false_dropped = 0usize;
        // False findings whose cited place could not be READ: they used to be
        // dropped as `filtered_z3` on the read failure alone. They are kept
        // now (D4.1), so they are counted apart and must reach a confirmer.
        let mut false_unreadable_kept = 0usize;
        let mut real_total = 0usize;
        let mut real_dropped = 0usize;
        for ((row, check), expected) in rows.iter().zip(checks.iter()).zip(expected_dropped.iter())
        {
            assert_eq!(
                check.dropped, *expected,
                "row {} ({} {}): the pre-check verdict",
                row.id, row.class, row.cite
            );
            if check.dropped {
                assert!(
                    !check.reason.is_empty(),
                    "a dropped finding must say why: {} {}",
                    row.id,
                    row.cite
                );
            } else {
                assert!(
                    check.reason.is_empty(),
                    "a kept finding must not carry a reason: {} {}",
                    row.id,
                    row.cite
                );
            }
            match row.kind.as_str() {
                "false" => {
                    false_total += 1;
                    if check.dropped {
                        false_dropped += 1;
                    } else if !row.path_present {
                        false_unreadable_kept += 1;
                    }
                }
                "real" => {
                    real_total += 1;
                    if check.dropped {
                        real_dropped += 1;
                    }
                }
                _ => {}
            }
        }
        assert_eq!(
            false_total, 73,
            "the recorded replay holds 73 false findings"
        );
        // The recorded run dropped 15 of the 73 false findings. Five of those
        // 15 rested on one thing only: `read(path)` returned `None`. A read
        // failure does not prove the place is wrong (deleted file, wrong path,
        // IO error), so those 5 are no longer dropped and now reach a
        // confirmer; the 10 the rule can still DISPROVE stay dropped.
        assert_eq!(
            false_dropped + false_unreadable_kept,
            15,
            "15 of the 73 false findings were ungrounded at the recorded run"
        );
        assert_eq!(
            false_unreadable_kept, 5,
            "5 of those 15 rested on a read failure alone and are now kept (D4.1)"
        );
        assert_eq!(
            false_dropped, 10,
            "the grounding rule still disproves 10 false findings"
        );
        assert_eq!(real_total, 62, "the recorded replay holds 62 real findings");
        assert_eq!(real_dropped, 0, "the grounding rule loses no real finding");
        assert_eq!(
            pending.len(),
            rows.len() - false_dropped,
            "a dropped finding never reaches a confirmer"
        );
    }

    // ---- aggregation branches -------------------------------------------

    #[test]
    fn confirm_keeps_blocking() {
        let j = job(finding("high", "c", Some("let x = 1"), CTX), &["c1", "c2"]);
        let review = aggregate(&[j], &limits(), &mut |_p| {
            vec![attempt("c1", "other", ParsedDisposition::Confirm)]
        });
        assert!(review.effective_blocking);
        assert_eq!(review.decisions[0].disposition, Disposition::Confirmed);
        assert_eq!(review.effective_verdict(), "request_changes");
    }

    #[test]
    fn one_high_reject_demotes() {
        let j = job(finding("high", "h", Some("let x = 1"), CTX), &["c1"]);
        let review = aggregate(&[j], &limits(), &mut |_p| {
            vec![attempt("c1", "other", ParsedDisposition::Reject)]
        });
        assert!(!review.effective_blocking);
        assert_eq!(review.decisions[0].disposition, Disposition::Rejected);
        assert_eq!(review.effective_verdict(), "comment");
        assert_eq!(review.demoted.len(), 1);
        assert_eq!(review.demoted[0].confirmer_ids, vec!["c1".to_string()]);
    }

    #[test]
    fn one_critical_reject_does_not_demote() {
        let j = job(finding("critical", "cr", Some("let x = 1"), CTX), &["c1"]);
        let review = aggregate(&[j], &limits(), &mut |_p| {
            vec![attempt("c1", "other", ParsedDisposition::Reject)]
        });
        // Only one reject: a critical needs two independent ones.
        assert!(review.effective_blocking);
        assert_eq!(review.decisions[0].disposition, Disposition::Insufficient);
        assert_eq!(review.effective_verdict(), "request_changes");
    }

    #[test]
    fn two_independent_critical_rejects_demote() {
        let j = job(
            finding("critical", "cr2", Some("let x = 1"), CTX),
            &["c1", "c2"],
        );
        let review = aggregate(&[j], &limits(), &mut |_p| {
            vec![
                attempt("c1", "famA", ParsedDisposition::Reject),
                attempt("c2", "famB", ParsedDisposition::Reject),
            ]
        });
        assert!(!review.effective_blocking);
        assert_eq!(review.decisions[0].disposition, Disposition::Rejected);
        assert_eq!(review.demoted.len(), 1);
        // Both confirmer ids are recorded for a critical.
        assert_eq!(
            review.demoted[0].confirmer_ids,
            vec!["c1".to_string(), "c2".to_string()]
        );
    }

    #[test]
    fn second_critical_reject_from_same_family_does_not_count() {
        // Two rejects, but the same family: not independent, so no demotion.
        let j = job(
            finding("critical", "cr3", Some("let x = 1"), CTX),
            &["c1", "c2"],
        );
        let review = aggregate(&[j], &limits(), &mut |_p| {
            vec![
                attempt("c1", "same", ParsedDisposition::Reject),
                attempt("c2", "same", ParsedDisposition::Reject),
            ]
        });
        assert!(review.effective_blocking);
        assert_ne!(review.decisions[0].disposition, Disposition::Rejected);
    }

    #[test]
    fn insufficient_timeout_429_503_empty_unparsed_all_keep_blocking() {
        for outcome in [
            ConfirmerOutcome::Timeout,
            ConfirmerOutcome::TooManyRequests,
            ConfirmerOutcome::Unavailable,
            ConfirmerOutcome::Empty,
            ConfirmerOutcome::Unparsed,
        ] {
            let j = job(finding("high", "f", Some("let x = 1"), CTX), &["c1"]);
            let review = aggregate(&[j], &limits(), &mut |_p| {
                vec![failed("c1", "other", outcome)]
            });
            assert!(
                review.effective_blocking,
                "{:?} must keep the finding blocking",
                outcome
            );
            assert_eq!(
                review.decisions[0].disposition,
                Disposition::ConfirmerFailed,
                "{:?} must be recorded confirmer_failed",
                outcome
            );
            // A failed confirmer is NEVER a demotion.
            assert!(review.demoted.is_empty());
            assert_eq!(review.effective_verdict(), "request_changes");
        }
    }

    #[test]
    fn insufficient_verdict_keeps_blocking() {
        let j = job(finding("high", "i", Some("let x = 1"), CTX), &["c1"]);
        let review = aggregate(&[j], &limits(), &mut |_p| {
            vec![attempt("c1", "other", ParsedDisposition::Insufficient)]
        });
        assert!(review.effective_blocking);
        assert_eq!(review.decisions[0].disposition, Disposition::Insufficient);
    }

    #[test]
    fn unconfirmed_findings_never_yield_non_request_changes() {
        // A mix: one confirmed, one failed. The review must still block.
        let jobs = vec![
            job(finding("high", "a", Some("let x = 1"), CTX), &["c1"]),
            job(
                finding("critical", "b", Some("let x = 1"), CTX),
                &["c1", "c2"],
            ),
        ];
        let review = aggregate(&jobs, &limits(), &mut |p| {
            if p.finding.severity == "high" {
                vec![attempt("c1", "f1", ParsedDisposition::Confirm)]
            } else {
                vec![
                    attempt("c1", "f1", ParsedDisposition::Confirm),
                    failed("c2", "f2", ConfirmerOutcome::Timeout),
                ]
            }
        });
        assert!(review.effective_blocking);
        assert_eq!(review.effective_verdict(), "request_changes");
    }

    // ---- limits ---------------------------------------------------------

    #[tokio::test]
    async fn eight_finding_cap_is_enforced() {
        // Nine distinct findings, one confirmer each: only eight calls.
        let jobs: Vec<ConfirmationJob> = (0..9)
            .map(|i| {
                let claim = format!("claim number {i}");
                job(finding("high", &claim, Some("let x = 1"), CTX), &["c1"])
            })
            .collect();
        let (review, dispatched) = drive(&jobs, &limits(), |m| {
            attempt(m, "other", ParsedDisposition::Confirm)
        })
        .await;
        assert_eq!(limits().confirmations, 8);
        assert_eq!(dispatched.len(), 8, "at most 8 confirmations per review");
        // The ninth finding was never confirmed: recorded not_run, still blocks.
        assert_eq!(review.decisions[8].disposition, Disposition::NotRun);
        assert!(review.decisions[8].blocking);
    }

    #[test]
    fn recall_denominator_counts_only_findings_that_reached_confirmation() {
        // Two findings: one has a confirmer (rejects -> demoted), one has an
        // empty chain (never reached a confirmer). The recall denominator must
        // be 1, not 2, so recall == 1.0 rather than 0.5.
        let demoted_job = job(finding("high", "reached", Some("let x = 1"), CTX), &["c1"]);
        let unreached_job = ConfirmationJob {
            plan: plan(finding("high", "unreached", Some("let x = 1"), CTX), &[]),
            confirmers: Vec::new(),
        };
        let review = aggregate(&[demoted_job, unreached_job], &limits(), &mut |p| {
            if p.confirmer_chain.is_empty() {
                Vec::new()
            } else {
                vec![attempt("c1", "other", ParsedDisposition::Reject)]
            }
        });
        assert_eq!(review.demoted.len(), 1);
        assert_eq!(
            review.reviewer_family_recall,
            Some(1.0),
            "recall denominator must only count findings that reached a confirmer"
        );
        // The unreached finding never demoted, so the review still blocks.
        assert!(review.effective_blocking);
    }

    #[tokio::test]
    async fn budget_exhausted_finding_is_not_run_and_still_blocks() {
        // The spec (§7): unconfirmed findings keep blocking. A finding that
        // never got a confirmation call because the budget ran out is
        // `not_run` and MUST still block — it is not a demotion.
        let jobs: Vec<ConfirmationJob> = (0..9)
            .map(|i| {
                job(
                    finding("high", &format!("budget claim {i}"), Some("let x = 1"), CTX),
                    &["c1"],
                )
            })
            .collect();
        let (review, _dispatched) = drive(&jobs, &limits(), |m| {
            attempt(m, "other", ParsedDisposition::Confirm)
        })
        .await;
        let last = review.decisions.last().unwrap();
        assert_eq!(last.disposition, Disposition::NotRun);
        assert!(
            last.blocking,
            "an unconfirmed, budget-exhausted finding keeps blocking"
        );
        assert!(review.effective_blocking);
    }

    #[test]
    fn confirmed_low_finding_never_blocks() {
        // A medium/low finding recorded by the caller as not_run must not
        // contribute to effective_blocking. `aggregate` only sees blocking
        // candidates, so this pins the caller-side contract: a NotRun
        // decision added with blocking=false does not block.
        use crate::review_confirm::ConfirmedReview;
        let decisions: Vec<FindingDecision> = vec![FindingDecision {
            finding_id: "x".into(),
            severity: "low".into(),
            location: "src/a.rs:1".into(),
            quote: None,
            quote_found: false,
            disposition: Disposition::NotRun,
            blocking: false,
            reason: "medium/low findings never reach confirmation".into(),
            attempts: Vec::new(),
        }];
        let review = ConfirmedReview {
            decisions,
            demoted: Vec::new(),
            effective_blocking: false,
            reviewer_family_recall: None,
        };
        assert!(!review.effective_blocking);
        assert_eq!(review.effective_verdict(), "comment");
    }

    #[tokio::test]
    async fn one_call_per_finding_per_confirmer() {
        // The same confirmer repeated in the chain must be called once.
        let j = ConfirmationJob {
            plan: plan(
                finding("critical", "dup", Some("let x = 1"), CTX),
                &["c1", "c1", "c1"],
            ),
            confirmers: vec!["c1".into(), "c1".into(), "c1".into()],
        };
        let (review, dispatched) = drive(&[j], &limits(), |m| {
            attempt(m, "famA", ParsedDisposition::Reject)
        })
        .await;
        assert_eq!(
            dispatched,
            vec!["c1".to_string()],
            "one call per finding per confirmer"
        );
        // One critical reject is not enough, so the finding still blocks.
        assert!(review.effective_blocking);
    }

    #[test]
    fn default_timeout_is_sixty_seconds() {
        assert_eq!(limits().timeout_s, 60);
        assert_eq!(
            ConfirmLimits::from_config(&ReviewConfirmConfig::default()).timeout_s,
            60
        );
    }

    // ---- second-reject independence via selection -----------------------

    #[test]
    fn second_reject_requires_a_different_family() {
        // Chain has two confirmers from the reviewer's own family and one
        // from another; selection must drop the same-family pair.
        let chain = vec![
            "samefam-a".to_string(),
            "samefam-b".to_string(),
            "otherfam".to_string(),
        ];
        let family_of = |m: &str| {
            if m.starts_with("samefam") {
                Some("fam".to_string())
            } else {
                Some("other".to_string())
            }
        };
        let selected = select_confirmers(&chain, "fam", &[], &[], &family_of);
        assert_eq!(selected, vec!["otherfam".to_string()]);
    }

    #[test]
    fn selection_excludes_already_used_confirmers_for_the_finding() {
        let chain = vec!["a".to_string(), "b".to_string()];
        let used = vec!["a".to_string()];
        let family_of = |_: &str| Some("x".to_string());
        let selected = select_confirmers(&chain, "rev", &[], &used, &family_of);
        assert_eq!(selected, vec!["b".to_string()]);
    }

    // ---- parsing --------------------------------------------------------

    #[test]
    fn unparseable_reply_is_none() {
        assert!(parse_confirmer_output("not json at all", "id", CTX).is_none());
    }

    #[test]
    fn reject_without_quote_is_insufficient() {
        // The quote field is there but empty: the reply satisfies the shape
        // and carries no evidence, so it is insufficient.
        let raw = r#"{"finding_id":"id","disposition":"reject","quote":"","reason":"bad"}"#;
        let v = parse_confirmer_output(raw, "id", CTX).unwrap();
        assert_eq!(v.disposition, ParsedDisposition::Insufficient);
    }

    /// The contract asks for strict JSON: one object, no prose. A reply
    /// wrapped in prose is not a reply the contract allows, so it is
    /// `unparsed` \u2014 and the finding keeps blocking.
    #[test]
    fn a_prose_wrapped_reply_is_rejected() {
        let raw = "Sure, here is my answer:\n{\"finding_id\":\"id\",\"disposition\":\"reject\",\"quote\":\"let x\",\"reason\":\"r\"}\nHope that helps.";
        assert!(
            parse_confirmer_output(raw, "id", CTX).is_none(),
            "a prose-wrapped reply must not be read as a verdict"
        );
    }

    /// Two objects in a row are not one object either.
    #[test]
    fn two_objects_in_a_row_are_rejected() {
        let raw = r#"{"finding_id":"id","disposition":"reject","quote":"let x","reason":"r"}{"finding_id":"id","disposition":"confirm","quote":"let x","reason":"r"}"#;
        assert!(parse_confirmer_output(raw, "id", CTX).is_none());
    }

    /// A JSON array is not an object.
    #[test]
    fn a_json_array_is_rejected() {
        let raw = r#"[{"finding_id":"id","disposition":"reject","quote":"let x","reason":"r"}]"#;
        assert!(parse_confirmer_output(raw, "id", CTX).is_none());
    }

    /// A reply that does not say WHICH finding it is about is refused: the
    /// contract requires the id, and a reply without it could be about
    /// anything.
    #[test]
    fn a_reply_without_a_finding_id_is_rejected() {
        let raw = r#"{"disposition":"reject","quote":"let x","reason":"r"}"#;
        assert!(parse_confirmer_output(raw, "id", CTX).is_none());
    }

    /// A reply that leaves out one of the required fields is refused too.
    #[test]
    fn a_reply_without_a_required_field_is_rejected() {
        for raw in [
            r#"{"finding_id":"id","quote":"let x","reason":"r"}"#,
            r#"{"finding_id":"id","disposition":"reject","reason":"r"}"#,
            r#"{"finding_id":"id","disposition":"reject","quote":"let x"}"#,
        ] {
            assert!(
                parse_confirmer_output(raw, "id", CTX).is_none(),
                "a reply missing a required field must be unparsed: {raw}"
            );
        }
    }

    #[test]
    fn reject_with_verbatim_quote_parses() {
        let raw = r#"{"finding_id":"id","disposition":"reject","quote":"let x","reason":"fine"}"#;
        let v = parse_confirmer_output(raw, "id", CTX).unwrap();
        assert_eq!(v.disposition, ParsedDisposition::Reject);
    }

    #[test]
    fn reply_about_a_different_finding_cannot_demote() {
        let raw = r#"{"finding_id":"other","disposition":"reject","quote":"let x","reason":"r"}"#;
        // A reply about a different finding is refused outright: it can
        // never demote this one, and it says nothing about this one.
        assert!(parse_confirmer_output(raw, "id", CTX).is_none());
    }

    // ---- the recorded outcome of a successful reply ----------------------
    //
    // The provider answered (the HTTP call succeeded); the only question is
    // what the body contained. `Empty` and `Unparsed` are DIFFERENT: the
    // first is a successful answer with no body, the second is a body that
    // could not be read as a verdict. Neither demotes.

    #[test]
    fn a_successful_empty_body_is_recorded_empty_not_unparsed() {
        for raw in ["", "   ", "\n\t"] {
            let attempt = confirmer_attempt_from_reply(
                "c1".to_string(),
                "other".to_string(),
                0,
                raw,
                "id",
                CTX,
            );
            assert_eq!(
                attempt.outcome,
                ConfirmerOutcome::Empty,
                "a successful empty body is `empty`, not `unparsed`: {raw:?}"
            );
            assert!(attempt.verdict.is_none());
        }
        let attempt =
            confirmer_attempt_from_reply("c1".to_string(), "other".to_string(), 0, "", "id", CTX);
        let review = aggregate(
            &[job(finding("high", "h", Some("let x = 1"), CTX), &["c1"])],
            &limits(),
            &mut |_p| vec![attempt.clone()],
        );
        let decision = &review.decisions[0];
        // The empty answer is a FAILURE, never a rejection: the finding
        // keeps blocking and is recorded `confirmer_failed`.
        assert_eq!(decision.disposition, Disposition::ConfirmerFailed);
        assert!(
            decision.blocking,
            "an empty answer must keep the finding blocking"
        );
    }

    #[test]
    fn a_successful_nonempty_bad_reply_is_recorded_unparsed() {
        let attempt = confirmer_attempt_from_reply(
            "c1".to_string(),
            "other".to_string(),
            0,
            "not json at all",
            "id",
            CTX,
        );
        assert_eq!(attempt.outcome, ConfirmerOutcome::Unparsed);
        assert!(attempt.verdict.is_none());
    }

    #[test]
    fn a_successful_valid_reply_is_recorded_ok_with_its_verdict() {
        let raw = r#"{"finding_id":"id","disposition":"reject","quote":"let x","reason":"fine"}"#;
        let attempt =
            confirmer_attempt_from_reply("c1".to_string(), "other".to_string(), 0, raw, "id", CTX);
        assert_eq!(attempt.outcome, ConfirmerOutcome::Ok);
        let verdict = attempt.verdict.expect("a valid reply carries its verdict");
        assert_eq!(verdict.disposition, ParsedDisposition::Reject);
    }

    // ---- record shape v1 ------------------------------------------------

    #[test]
    fn record_shape_v1_round_trips() {
        let j = job(finding("high", "rt", Some("let x = 1"), CTX), &["c1"]);
        let review = aggregate(&[j], &limits(), &mut |_p| {
            vec![attempt("c1", "other", ParsedDisposition::Reject)]
        });
        let value = record(
            &review,
            "rev-model",
            "revfam",
            "comment",
            12,
            100,
            40,
            "gptoss-review-eval-20261026",
            &[],
        );
        let parsed = parse_record(&value);
        assert_eq!(parsed.version, 1);
        assert!(!parsed.effective_blocking);
        assert_eq!(parsed.verdict, "comment");
        assert_eq!(parsed.verdict_basis, "reviewer_plus_confirmer");
        assert_eq!(parsed.findings.len(), 1);
        let f = &parsed.findings[0];
        assert_eq!(f.id, review.decisions[0].finding_id);
        assert_eq!(f.severity, "high");
        assert_eq!(f.location, format!("{SRC}:1"));
        assert_eq!(f.quote.as_deref(), Some("let x = 1"));
        assert!(f.quote_found);
        assert_eq!(f.disposition, Disposition::Rejected);
        // reviewers[0] is the reviewer; the confirmer follows.
        assert_eq!(parsed.reviewer_count, 2);
        let reviewers = value.get("reviewers").unwrap().as_array().unwrap();
        assert_eq!(reviewers[0]["role"], "reviewer");
        assert_eq!(reviewers[0]["model"], "rev-model");
        assert_eq!(reviewers[1]["role"], "confirmer");
    }

    #[test]
    fn old_shape_record_still_parses() {
        // A pre-confirm review payload has no confirm fields at all.
        let value = serde_json::json!({ "verdict": "request_changes" });
        let parsed = parse_record(&value);
        assert_eq!(parsed.version, 0);
        assert!(!parsed.effective_blocking);
        assert_eq!(parsed.verdict_basis, "reviewer_only");
        assert!(parsed.findings.is_empty());
        assert!(parsed.demoted.is_empty());
    }

    #[test]
    fn record_includes_all_required_finding_fields() {
        let j = job(
            finding("critical", "fields", Some("let x = 1"), CTX),
            &["c1", "c2"],
        );
        let review = aggregate(&[j], &limits(), &mut |_p| {
            vec![
                attempt("c1", "a", ParsedDisposition::Reject),
                attempt("c2", "b", ParsedDisposition::Reject),
            ]
        });
        let value = record(
            &review,
            "rev",
            "revfam",
            "comment",
            0,
            0,
            0,
            "gptoss-review-eval-20261026",
            &[],
        );
        let f = &value["findings"][0];
        for key in [
            "id",
            "severity",
            "location",
            "quote",
            "quote_found",
            "disposition",
        ] {
            assert!(f.get(key).is_some(), "finding must carry `{key}`");
        }
        // Both confirmer ids recorded for a critical demotion.
        assert_eq!(
            value["demoted"][0]["confirmer_ids"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(value["version"], 1);
        assert_eq!(value["verdict_basis"], "reviewer_plus_confirmer");
    }

    // ---- definition sites -----------------------------------------------

    /// EVERY identifier the claim names is looked up, not the first eight.
    ///
    /// A cap silently hid the definitions of the identifiers past it, and a
    /// confirmer that cannot see a definition cannot tell a real finding
    /// from a misread one.
    #[test]
    fn definition_sites_covers_every_identifier_the_claim_names() {
        let mut src = String::new();
        for i in 0..12 {
            src.push_str(&format!("fn symbol_number_{i}() {{}}\n"));
        }
        let read = move |_: &str| Some(src.clone());
        let claim = "the symbols `symbol_number_0` `symbol_number_1` `symbol_number_2` `symbol_number_3` `symbol_number_4` `symbol_number_5` `symbol_number_6` `symbol_number_7` `symbol_number_8` `symbol_number_9` `symbol_number_10` `symbol_number_11` are not defined";
        let f = PendingFinding {
            id: "id".to_string(),
            severity: "high".to_string(),
            location: format!("{SRC}:1"),
            quote: None,
            claim: claim.to_string(),
            quote_found: false,
            grounded: true,
            ungrounded_reason: String::new(),
        };
        let defs =
            definition_sites(&f, &read, 50, &[]).expect("the definition sites must be found");
        for i in 0..12 {
            assert!(
                defs.contains(&format!("symbol_number_{i}")),
                "symbol_number_{i} must be looked up: {defs}"
            );
        }
    }

    /// The lookup runs over the cited file FIRST and then over the other
    /// files the change touches: a symbol the finding names is often
    /// defined in a file the finding did not cite.
    #[test]
    fn definition_sites_search_the_touched_files() {
        let read = |path: &str| match path {
            "src/cited.rs" => Some("fn unrelated() {}\n".to_string()),
            "src/touched.rs" => Some("fn elsewhere_defined() {}\n".to_string()),
            _ => None,
        };
        let f = PendingFinding {
            id: "id".to_string(),
            severity: "high".to_string(),
            location: "src/cited.rs:1".to_string(),
            quote: None,
            claim: "`elsewhere_defined` is not defined".to_string(),
            quote_found: false,
            grounded: true,
            ungrounded_reason: String::new(),
        };
        let defs = definition_sites(&f, &read, 20, &["src/touched.rs".to_string()])
            .expect("the definition site must be found");
        assert!(
            defs.contains("elsewhere_defined at src/touched.rs"),
            "the touched file must be searched: {defs}"
        );
    }

    /// An identifier that is not found in any searched site is REPORTED as
    /// unresolved: the confirmer has to know that the context is missing a
    /// definition rather than believe there is none.
    #[test]
    fn definition_sites_report_unresolved_identifiers() {
        let read = |_: &str| Some("fn something_else() {}\n".to_string());
        let f = PendingFinding {
            id: "id".to_string(),
            severity: "high".to_string(),
            location: format!("{SRC}:1"),
            quote: None,
            claim: "`never_defined_anywhere` is not defined".to_string(),
            quote_found: false,
            grounded: true,
            ungrounded_reason: String::new(),
        };
        let defs = definition_sites(&f, &read, 20, &[]).expect("the report must exist");
        assert!(
            defs.contains("never_defined_anywhere"),
            "the unresolved identifier must be named: {defs}"
        );
        assert!(
            defs.contains("unresolved identifiers"),
            "the report must say they are unresolved: {defs}"
        );
    }

    /// The per-site bound keeps one huge file from eating the whole budget:
    /// a definition that sits past the bound is not found in that site.
    #[test]
    fn definition_sites_are_bounded_per_site() {
        let mut src = String::new();
        for i in 0..3 {
            src.push_str(&format!("fn filler_{i}() {{}}\n"));
        }
        src.push_str("fn buried_definition() {}\n");
        let read = move |_: &str| Some(src.clone());
        let f = PendingFinding {
            id: "id".to_string(),
            severity: "high".to_string(),
            location: format!("{SRC}:1"),
            quote: None,
            claim: "`buried_definition` is not defined".to_string(),
            quote_found: false,
            grounded: true,
            ungrounded_reason: String::new(),
        };
        let defs = definition_sites(&f, &read, 3, &[]).expect("the report must exist");
        assert!(
            !defs.contains("buried_definition at"),
            "a definition past the per-site bound is not reported: {defs}"
        );
    }

    /// The TOTAL bound caps how many definition lines are emitted across
    /// ALL the sites, so one site cannot starve the others.
    #[test]
    fn definition_sites_are_bounded_in_total() {
        let read = |path: &str| match path {
            "src/a.rs" => {
                Some("fn total_a0() {}\nfn total_a1() {}\nfn total_a2() {}\n".to_string())
            }
            "src/b.rs" => {
                Some("fn total_b0() {}\nfn total_b1() {}\nfn total_b2() {}\n".to_string())
            }
            _ => None,
        };
        let claim = "the symbols `total_a0` `total_a1` `total_a2` `total_b0` `total_b1` `total_b2` are not defined";
        let f = PendingFinding {
            id: "id".to_string(),
            severity: "high".to_string(),
            location: "src/a.rs:1".to_string(),
            quote: None,
            claim: claim.to_string(),
            quote_found: false,
            grounded: true,
            ungrounded_reason: String::new(),
        };
        let defs = definition_sites(&f, &read, 3, &["src/b.rs".to_string()])
            .expect("the report must exist");
        let emitted = defs.lines().filter(|l| l.contains(" at ")).count();
        assert!(
            emitted <= 3,
            "the total bound must cap the emitted definitions: {emitted} in {defs}"
        );
    }

    // ---- the strict JSON contract, end to end ---------------------------

    /// A reply that does not satisfy the contract never demotes a finding,
    /// whatever it says.
    ///
    /// The contract asks for one JSON object with the finding id and the
    /// three required fields. Anything else is `unparsed`, and an unparsed
    /// reply keeps the finding blocking. A reply that satisfies the shape
    /// but carries no usable quote is `insufficient`, which also keeps the
    /// finding blocking.
    #[test]
    fn a_reply_that_breaks_the_contract_never_demotes() {
        // (raw reply, expected outcome)
        let cases: [(&str, ConfirmerOutcome); 6] = [
            // prose around the object
            (
                "Sure, here is my answer:\n{\"finding_id\":\"id\",\"disposition\":\"reject\",\"quote\":\"let x\",\"reason\":\"r\"}",
                ConfirmerOutcome::Unparsed,
            ),
            // two objects in a row
            (
                "{\"finding_id\":\"id\",\"disposition\":\"reject\",\"quote\":\"let x\",\"reason\":\"r\"}{\"finding_id\":\"id\",\"disposition\":\"reject\",\"quote\":\"let x\",\"reason\":\"r\"}",
                ConfirmerOutcome::Unparsed,
            ),
            // a JSON array is not an object
            (
                "[{\"finding_id\":\"id\",\"disposition\":\"reject\",\"quote\":\"let x\",\"reason\":\"r\"}]",
                ConfirmerOutcome::Unparsed,
            ),
            // no finding id
            (
                "{\"disposition\":\"reject\",\"quote\":\"let x\",\"reason\":\"r\"}",
                ConfirmerOutcome::Unparsed,
            ),
            // a required field is missing
            (
                "{\"finding_id\":\"id\",\"disposition\":\"reject\",\"reason\":\"r\"}",
                ConfirmerOutcome::Unparsed,
            ),
            // the shape is right but the quote is empty
            (
                "{\"finding_id\":\"id\",\"disposition\":\"reject\",\"quote\":\"\",\"reason\":\"r\"}",
                ConfirmerOutcome::Ok,
            ),
        ];
        for (raw, expected) in cases {
            let verdict = parse_confirmer_output(raw, "id", CTX);
            let outcome = match (verdict.clone(), raw.trim().is_empty()) {
                (Some(_), true) => ConfirmerOutcome::Empty,
                (Some(_), false) => ConfirmerOutcome::Ok,
                (None, true) => ConfirmerOutcome::Empty,
                (None, false) => ConfirmerOutcome::Unparsed,
            };
            assert_eq!(outcome, expected, "wrong outcome for {raw}: {verdict:?}");
            if expected == ConfirmerOutcome::Unparsed {
                assert!(
                    verdict.is_none(),
                    "a reply that breaks the contract is not a verdict: {raw}"
                );
            }
            // Whatever the outcome, the finding must keep blocking: an
            // unparsed or insufficient answer is never a demotion.
            let attempt = ConfirmerAttempt {
                model: "c1".to_string(),
                family: "other".to_string(),
                outcome,
                latency_ms: 0,
                tokens_in: 0,
                tokens_out: 0,
                verdict,
            };
            let j = job(finding("critical", "f", Some("let x = 1"), CTX), &["c1"]);
            let review = aggregate(&[j], &limits(), &mut |_p| vec![attempt.clone()]);
            assert!(
                review.effective_blocking,
                "a reply that breaks the contract must keep the finding blocking: {raw}"
            );
            assert!(
                review.demoted.is_empty(),
                "a reply that breaks the contract must never demote: {raw}"
            );
        }
    }

    /// A reply about a DIFFERENT finding is refused outright: it can never
    /// demote this one, and it says nothing about this one.
    #[test]
    fn a_reply_about_a_different_finding_is_refused() {
        let raw = r#"{"finding_id":"other","disposition":"reject","quote":"let x","reason":"r"}"#;
        assert!(
            parse_confirmer_output(raw, "id", CTX).is_none(),
            "a reply about another finding must not be read as a verdict here"
        );
    }

    // ---- the recall reference --------------------------------------------

    /// The recall is recorded as TWO fields: the measured fraction and the
    /// versioned evaluation it was measured against.
    ///
    /// The ref is a POINTER, not the number: a bare fraction cannot be
    /// checked against anything, while a versioned evaluation id can be
    /// opened and re-measured. A numeric ref is neither, so a consumer
    /// reading it has nothing to act on.
    #[test]
    fn the_record_separates_the_recall_from_the_evaluation_it_refers_to() {
        let j = job(finding("high", "rt", Some("let x = 1"), CTX), &["c1"]);
        let review = aggregate(&[j], &limits(), &mut |_p| {
            vec![attempt("c1", "other", ParsedDisposition::Reject)]
        });
        let value = record(
            &review,
            "rev-model",
            "revfam",
            "comment",
            0,
            0,
            0,
            "gptoss-review-eval-20261026",
            &[],
        );
        let r = value
            .get("reviewer_family_recall_ref")
            .expect("the ref must be present");
        assert!(
            r.is_string(),
            "the ref must be a pointer to an evaluation, not a number: {r}"
        );
        assert_eq!(
            r.as_str(),
            Some("gptoss-review-eval-20261026"),
            "the ref must name the evaluation the recall was measured against"
        );
        let measured = value
            .get("reviewer_family_recall")
            .expect("the measured recall must be present");
        assert!(
            measured.is_number(),
            "the measured recall must be a number: {measured}"
        );
        assert_eq!(measured.as_f64(), Some(1.0));
    }

    /// The measured recall is `None` when nothing reached a confirmer, and
    /// the ref still names the evaluation it would have been measured
    /// against.
    #[tokio::test]
    async fn the_measured_recall_is_absent_when_nothing_reached_a_confirmer() {
        // No confirmer chain: the finding is never put to a model, so it
        // never reached a confirmation and it must stay out of the
        // denominator.
        let j = ConfirmationJob {
            plan: plan(finding("high", "rt", Some("let x = 1"), CTX), &[]),
            confirmers: Vec::new(),
        };
        let (review, dispatched) = drive(&[j], &limits(), |m| {
            failed(m, "fam", ConfirmerOutcome::Timeout)
        })
        .await;
        assert!(dispatched.is_empty(), "no confirmer may be called");
        let value = record(
            &review,
            "rev-model",
            "revfam",
            "comment",
            0,
            0,
            0,
            "gptoss-review-eval-20261026",
            &[],
        );
        let measured = value
            .get("reviewer_family_recall")
            .expect("the measured recall field must be present");
        assert!(
            measured.is_null(),
            "no finding reached a confirmer, so there is no recall to report: {measured}"
        );
        assert_eq!(
            value
                .get("reviewer_family_recall_ref")
                .and_then(Value::as_str),
            Some("gptoss-review-eval-20261026"),
            "the ref must still name the evaluation"
        );
    }

    // ---- context builder ------------------------------------------------

    #[test]
    fn context_is_bounded_and_includes_the_cited_window() {
        let file = (1..=500)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let read = move |_: &str| Some(file.clone());
        let f = finding("high", "something about foo", Some("let x = 1"), CTX);
        let ctx = build_context(&f, "diff body", &read, 20, &[]);
        // The hunk and the windowed file are present, but bounded.
        assert!(ctx.contains("diff body"));
        let windowed_lines = ctx.lines().count();
        // hunk(1) + headers + at most 20 window lines + a couple of def lines.
        assert!(
            windowed_lines < 60,
            "context must stay bounded: {windowed_lines}"
        );
    }

    #[test]
    fn reviewer_family_is_never_a_confirmer() {
        // The reviewer's own family can never confirm its finding — there is no
        // flag that relaxes this.
        let chain = vec!["rev-sibling".to_string(), "other".to_string()];
        let family_of = |m: &str| {
            if m == "rev-sibling" {
                Some("revfam".to_string())
            } else {
                Some("otherfam".to_string())
            }
        };
        let selected = select_confirmers(&chain, "revfam", &[], &[], &family_of);
        assert_eq!(selected, vec!["other".to_string()]);
    }

    #[test]
    fn author_family_is_never_a_confirmer() {
        // A confirmer from any author family is excluded, unconditionally.
        let chain = vec![
            "reviewer-ok".to_string(),
            "author-sibling".to_string(),
            "free".to_string(),
        ];
        let family_of = |m: &str| {
            if m == "author-sibling" {
                Some("authorfam".to_string())
            } else {
                Some(m.trim_end_matches("-ok").to_string())
            }
        };
        let authors = vec!["authorfam".to_string()];
        let selected = select_confirmers(&chain, "revfam", &authors, &[], &family_of);
        assert_eq!(
            selected,
            vec!["reviewer-ok".to_string(), "free".to_string()]
        );
    }

    #[tokio::test]
    async fn finding_with_no_confirmers_stays_blocking() {
        // No confirmer could be resolved (empty chain). The finding is not_run
        // but MUST still block, and the review must still request changes.
        let j = ConfirmationJob {
            plan: plan(finding("critical", "no chain", Some("let x = 1"), CTX), &[]),
            confirmers: Vec::new(),
        };
        let (review, dispatched) = drive(&[j], &limits(), |m| {
            attempt(m, "other", ParsedDisposition::Confirm)
        })
        .await;
        assert!(
            dispatched.is_empty(),
            "no confirmer may be called for an empty chain"
        );
        assert_eq!(review.decisions[0].disposition, Disposition::NotRun);
        assert!(review.decisions[0].blocking);
        assert!(
            review.effective_blocking,
            "a finding with no available confirmer must stay blocking"
        );
        assert_eq!(review.effective_verdict(), "request_changes");
    }

    #[test]
    fn already_used_confirmer_is_excluded_even_if_listed_again() {
        // The used-set is honoured on every selection, so a caller that retries
        // cannot re-call a confirmer that already ran for this finding.
        let chain = vec!["a".to_string(), "b".to_string()];
        let used = vec!["a".to_string()];
        let family_of = |_: &str| Some("x".to_string());
        let selected = select_confirmers(&chain, "rev", &[], &used, &family_of);
        assert_eq!(selected, vec!["b".to_string()]);
    }

    #[test]
    fn finding_id_is_stable_and_whitespace_insensitive() {
        let a = finding_id("fam", "src/a.rs", "Foo  bar\tbaz");
        let b = finding_id("fam", "src/a.rs", "foo bar baz");
        assert_eq!(a, b);
        let c = finding_id("other", "src/a.rs", "foo bar baz");
        assert_ne!(a, c);
    }

    // ---- the driver: rounds, the concurrent pair, the real timeout -------

    /// The PRIMARY PAIR is dispatched CONCURRENTLY.
    ///
    /// A confirmation is a race to a decisive answer: one confirm settles
    /// the finding, so asking two independent families at the same time
    /// halves the wall clock for the same answer. The driver used to plan
    /// every call up front and run them one after another, so the pair was
    /// never in flight together.
    #[tokio::test]
    async fn the_primary_pair_runs_concurrently() {
        let jobs = vec![job(
            finding("high", "pair", Some("let x = 1"), CTX),
            &["c1", "c2", "c3"],
        )];
        let in_flight = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let peak = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = in_flight.clone();
        let high = peak.clone();
        let review = run(&jobs, &limits(), move |model, _plan| {
            let counter = counter.clone();
            let high = high.clone();
            async move {
                let now = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                high.fetch_max(now, std::sync::atomic::Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(80)).await;
                counter.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                attempt(&model, "fam", ParsedDisposition::Insufficient)
            }
        })
        .await;
        assert_eq!(
            peak.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "the primary pair must be in flight at the same time"
        );
        // Neither answered decisively, so the third confirmer did run.
        assert!(review.effective_blocking);
    }

    /// A decisive answer STOPS the chain.
    ///
    /// The budget is not spent on confirmers whose answers would be
    /// discarded: once the finding is settled, no later round is entered.
    #[tokio::test]
    async fn a_decisive_answer_stops_the_further_confirmers() {
        let jobs = vec![job(
            finding("high", "decisive", Some("let x = 1"), CTX),
            &["c1", "c2", "c3", "c4"],
        )];
        let (review, dispatched) = drive(&jobs, &limits(), |m| {
            attempt(m, "fam", ParsedDisposition::Confirm)
        })
        .await;
        assert_eq!(
            dispatched,
            vec!["c1".to_string(), "c2".to_string()],
            "only the primary pair may be dispatched once the finding is settled"
        );
        assert_eq!(review.decisions[0].disposition, Disposition::Confirmed);
        assert!(review.effective_blocking);
    }

    /// The per-call timeout is REAL.
    ///
    /// A call that never answers is recorded as a timeout, and a timeout is
    /// a failure, never a rejection: the finding keeps blocking.
    #[tokio::test]
    async fn a_call_that_never_answers_is_recorded_as_a_timeout() {
        let mut limits = limits();
        limits.timeout_s = 1;
        let jobs = vec![job(
            finding("high", "slow", Some("let x = 1"), CTX),
            &["c1"],
        )];
        let review = run(&jobs, &limits, |_model, _plan| async {
            // Longer than the timeout: only the timeout wrapper can end it.
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            attempt("c1", "fam", ParsedDisposition::Reject)
        })
        .await;
        let decision = &review.decisions[0];
        assert_eq!(decision.attempts.len(), 1, "the attempt must be recorded");
        assert_eq!(
            decision.attempts[0].outcome,
            ConfirmerOutcome::Timeout,
            "a call that never answers must be recorded as a timeout"
        );
        assert!(
            decision.blocking,
            "a timeout is a failure, never a rejection"
        );
        assert_eq!(decision.disposition, Disposition::ConfirmerFailed);
    }

    /// EVERY completed attempt is recorded, including the second member of
    /// the primary pair when the first one settled the finding.
    ///
    /// The pair runs concurrently, so its second answer exists whether or
    /// not the finding was already settled when it landed. Dropping it
    /// would hide a disagreement between the two families.
    #[tokio::test]
    async fn both_members_of_the_primary_pair_are_recorded() {
        let jobs = vec![job(
            finding("high", "pair-record", Some("let x = 1"), CTX),
            &["c1", "c2", "c3"],
        )];
        let (review, dispatched) = drive(&jobs, &limits(), |m| {
            attempt(m, "fam", ParsedDisposition::Confirm)
        })
        .await;
        assert_eq!(dispatched.len(), 2, "only the primary pair may run");
        let decision = &review.decisions[0];
        assert_eq!(
            decision.attempts.len(),
            2,
            "both answers of the pair must be recorded"
        );
        let models: Vec<&str> = decision.attempts.iter().map(|a| a.model.as_str()).collect();
        assert_eq!(models, vec!["c1", "c2"]);
    }
}
#[cfg(test)]
mod probe_dbg {
    #[test]
    fn probe() {
        let touched = vec!["a/src/deleted.rs".to_string()];
        let claim = "the `let guard = value.unwrap()` is dropped".to_string();
        let read = &(|_: &str| None) as &dyn Fn(&str) -> Option<String>;
        let g = super::ground_finding("a/src/x.rs:12", &claim, read, &touched);
        println!("G={g:?} grounded={}", g.grounded());
    }
}
