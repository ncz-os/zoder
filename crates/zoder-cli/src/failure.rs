//! One machine-readable failure contract for `zoder review` and `zoder loop`.
//!
//! # Why this exists
//!
//! Until 2026-10-31 every failure of `zoder review` / `zoder loop` exited `1`
//! with free text on stderr. A fleet worker that drives those commands could
//! not tell a TRANSIENT failure (the provider was down, the engine was
//! unreachable, the budget reset is pending) from a PERMANENT one (the diff is
//! too large to ever review, the reviewer pin names a model that does not
//! exist, the command was misused). The only available signal was a substring
//! match against a human-readable message — brittle, and impossible to keep
//! stable while the prose improved.
//!
//! # The envelope
//!
//! Under `--json` EVERY failure prints exactly one JSON envelope on stdout:
//!
//! ```json
//! {
//!   "ok": false,
//!   "error": {
//!     "code": "reviewers_unavailable",
//!     "class": "transient",
//!     "retry_after_s": 300,
//!     "detail": {
//!       "message": "...",
//!       "reviewers": [ {"model": "m", "err_kind": "Server"} ],
//!       "resets_at": "2026-11-01T00:00:00Z"
//!     }
//!   }
//! }
//! ```
//!
//! * `code` is the SPECIFIC failure ([`FailureCode`], the closed list below).
//!   It is what a caller dispatches on; it never changes meaning.
//! * `class` is the RETRY POLICY the caller applies ([`FailureClass`]): one of
//!   `transient`, `permanent`, `config`, `budget`, `blocked`.
//! * `retry_after_s` is present only when the failure itself says when to come
//!   back (`resets_at` on the engine's budget refusal).
//! * `detail` is a free-form object; the well-known members are `message`
//!   (always present), `reviewers` (per-model `err_kind` — the string form of
//!   `zoder_core::ErrKind` — for `reviewers_unavailable`) and `resets_at`
//!   (for `engine_budget_exceeded`).
//!
//! A failure that happens AFTER a command produced its result keeps the
//! result document and carries the same object as a `failure` member inside
//! it, so stdout stays exactly ONE JSON document (see [`error_envelope`]).
//!
//! # Exit-code contract
//!
//! | code | meaning                                   | example                        |
//! | ---- | ----------------------------------------- | ------------------------------ |
//! | 0    | success (approved / resolved)             | —                              |
//! | 10   | blocked: the review says "no"             | `review_blocked`               |
//! | 20   | transient: retry the same invocation      | `reviewers_unavailable`, `engine_unreachable` |
//! | 30   | budget: wait for the window to reset      | `engine_budget_exceeded`       |
//! | 40   | config / auth / bad input: operator fix   | `no_reviewer_model`, `empty_diff`, `diff_too_large` |
//! | 50   | internal: a bug, or an unclassified error | `internal`                     |
//! | 75   | reserved (oneshot refusal band)           | —                              |
//!
//! Every classified failure is NON-ZERO, so a caller that only tests "did it
//! fail" (the fleet worker) is unaffected by the contract.
//!
//! # Backward compatibility
//!
//! Existing JSON fields are NOT renamed, removed, or reshaped. The failure
//! information is ADDITIVE: a `failure` member is present only on a failure,
//! and every pre-existing field keeps its exact previous meaning.

use std::fmt;

/// The stable, machine-readable classification of a `zoder review` /
/// `zoder loop` failure.
///
/// This is the RETRY POLICY, not the specific failure: several codes share a
/// class (see [`FailureCode::class`]). Five classes, each with one exit code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum FailureClass {
    /// The same invocation may succeed later: the provider was down, the
    /// engine was unreachable, a cancel was unconfirmed. Exit `20`.
    Transient,
    /// The same invocation fails identically and nothing is misconfigured: an
    /// empty diff, a diff that can never fit the budget, a loop that ran out
    /// of iterations, an internal bug. Nothing to fix and nothing to retry, so
    /// this is the `internal` band: exit `50`.
    Permanent,
    /// The invocation or the environment is misconfigured: a bad config, a
    /// reviewer pin naming no model. Exit `40`.
    Config,
    /// A budget window is exhausted. Exit `30`.
    Budget,
    /// Nothing is broken; the review completed and refused the change.
    /// Exit `10`.
    Blocked,
    /// The daemon is at session capacity (`session_limit`, exit `60`). The
    /// same invocation may succeed once a slot frees, but the in-client
    /// backoff already spent the fast retries, so a caller must back off at
    /// the fleet level (cooldown, no retry-budget charge) instead of
    /// hot-looping the same invocation.
    Infrastructure,
}

impl FailureClass {
    /// The STABLE string for this class, as it appears in the envelope.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            FailureClass::Transient => "transient",
            FailureClass::Permanent => "permanent",
            FailureClass::Config => "config",
            FailureClass::Budget => "budget",
            FailureClass::Blocked => "blocked",
            FailureClass::Infrastructure => "infrastructure",
        }
    }

    /// The exit code for this class. Shared by every code in the class.
    ///
    /// [`FailureClass::Permanent`] is the `internal` band (50): the same
    /// invocation fails identically and nothing in the environment is
    /// misconfigured, so an operator has nothing to fix and a retry is
    /// pointless. Only [`FailureClass::Config`] is the operator-fix band (40).
    pub(crate) const fn exit_code(self) -> i32 {
        match self {
            FailureClass::Blocked => EXIT_BLOCKED,
            FailureClass::Transient => EXIT_TRANSIENT,
            FailureClass::Budget => EXIT_BUDGET,
            FailureClass::Config => EXIT_CONFIG,
            FailureClass::Permanent => EXIT_INTERNAL,
            FailureClass::Infrastructure => EXIT_INFRASTRUCTURE,
        }
    }

    /// All classes, in the canonical order used by docs and tests.
    #[cfg(test)]
    pub(crate) const ALL: &'static [FailureClass] = &[
        FailureClass::Transient,
        FailureClass::Permanent,
        FailureClass::Config,
        FailureClass::Budget,
        FailureClass::Blocked,
        FailureClass::Infrastructure,
    ];

    /// Parse a class string back into a class (inverse of [`Self::as_str`]).
    #[cfg(test)]
    pub(crate) fn from_str_exact(s: &str) -> Option<Self> {
        FailureClass::ALL.iter().copied().find(|c| c.as_str() == s)
    }
}

impl fmt::Display for FailureClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

// The exit-code ladder. Named and exported so the doc tests, the golden
// integration test and `docs/EXIT_CODES.md` all read the SAME numbers.
/// Blocked: the review completed and said "no". Nothing to retry.
pub(crate) const EXIT_BLOCKED: i32 = 10;
/// Transient: retry the same invocation later.
pub(crate) const EXIT_TRANSIENT: i32 = 20;
/// Budget: the window is exhausted; wait for `retry_after_s` / `resets_at`.
pub(crate) const EXIT_BUDGET: i32 = 30;
/// Config / auth / unusable input: an operator has to change something.
pub(crate) const EXIT_CONFIG: i32 = 40;
/// Internal: a bug, or a failure the contract does not classify yet.
pub(crate) const EXIT_INTERNAL: i32 = 50;
/// Infrastructure: the daemon is at session capacity. Distinct rung (not
/// transient) so a fleet worker can cool down instead of hot-looping.
pub(crate) const EXIT_INFRASTRUCTURE: i32 = 60;
/// Reserved: the oneshot refusal band. Never assigned to a review/loop code.
///
/// Test-only: the constant exists so the invariant "no failure code ever exits
/// in the reserved band" is asserted rather than assumed.
#[cfg(test)]
pub(crate) const EXIT_RESERVED_ONESHOT: i32 = 75;

/// The exit code the process uses when the failure was never classified.
///
/// It is the INTERNAL band: an unclassified failure is a bug or a gap in the
/// contract, and the caller treats it exactly like `internal` (code `50`),
/// which is also what [`FailureClass::Permanent`] maps to.
pub(crate) const UNCLASSIFIED_EXIT_CODE: i32 = EXIT_INTERNAL;

/// The frozen list of failure CODES.
///
/// Each code is one specific failure worth telling apart. The string is the
/// contract (`error.code` in the envelope, `failure.code` inside a result) and
/// it is frozen in `ZODER_CLI_SURFACE.txt`; [`FailureCode::ALL`] drives the
/// test that proves the frozen table and this enum cannot drift apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(crate) enum FailureCode {
    /// The diff is above the configured review budget (bytes, hunks, chunks).
    DiffTooLarge,
    /// The diff was cut off during acquisition, so the tail was never seen.
    DiffTruncated,
    /// The scope produced no diff: nothing was reviewed, so this is NOT an
    /// approval (a wrong `--base` usually means this).
    EmptyDiff,
    /// No reviewer model could be resolved from `--reviewer`, the agent pin or
    /// `[review].reviewer_model`.
    NoReviewerModel,
    /// No reviewer produced a verdict; `detail.reviewers` names what each
    /// model hit (`Timeout`, `RateLimit`, `Server`, ...).
    ReviewersUnavailable,
    /// The review completed and blocks the change.
    ReviewBlocked,
    /// The loop stopped without resolving the task.
    LoopExhausted,
    /// The reviewer spent its whole output budget (twice) on hidden
    /// reasoning and never produced a verdict. The operator must raise
    /// `max_tokens` or lower the reasoning effort: an identical retry fails
    /// identically, so this is NOT a transient budget window.
    ReviewerBudgetExhausted,
    /// The author turn failed outright (no in-place timeout).
    AuthorFailed,
    /// The author turn hit its wall-clock budget.
    AuthorTimeout,
    /// The author turn stopped producing provider or tool activity.
    NoProgress,
    /// The run was refused by policy (for example the free-only policy).
    PolicyViolation,
    /// The EXTERNAL engine refused for budget; `detail.resets_at` when known.
    EngineBudgetExceeded,
    /// The engine could not be reached at all.
    EngineUnreachable,
    /// The daemon answered `session/new` with -32001 / "session limit"
    /// past the in-client retry budget: it is at session capacity.
    /// Infrastructure class (exit 60), never a model defect.
    SessionLimit,
    /// A cancel was never confirmed by the engine; the worktree is tainted.
    CancelUnconfirmed,
    /// The worktree was left in an unknown state (see `cancel_unconfirmed`).
    WorktreeTainted,
    /// An environment / config problem: an unreadable or invalid config, a
    /// bad `--engine` value, a reviewer pin naming an unbacked model.
    ConfigError,
    /// The invocation itself is wrong (mutually exclusive flags, a scope that
    /// cannot be satisfied, a missing required argument).
    UsageError,
    /// A bug, or a failure this contract does not classify yet.
    Internal,
}

impl FailureCode {
    /// The STABLE string code. Frozen in `ZODER_CLI_SURFACE.txt`.
    pub(crate) const fn code(self) -> &'static str {
        match self {
            FailureCode::DiffTooLarge => "diff_too_large",
            FailureCode::DiffTruncated => "diff_truncated",
            FailureCode::EmptyDiff => "empty_diff",
            FailureCode::NoReviewerModel => "no_reviewer_model",
            FailureCode::ReviewersUnavailable => "reviewers_unavailable",
            FailureCode::ReviewBlocked => "review_blocked",
            FailureCode::LoopExhausted => "loop_exhausted",
            FailureCode::ReviewerBudgetExhausted => "reviewer_budget_exhausted",
            FailureCode::AuthorFailed => "author_failed",
            FailureCode::AuthorTimeout => "author_timeout",
            FailureCode::NoProgress => "no_progress",
            FailureCode::PolicyViolation => "policy_violation",
            FailureCode::EngineBudgetExceeded => "engine_budget_exceeded",
            FailureCode::EngineUnreachable => "engine_unreachable",
            FailureCode::SessionLimit => "session_limit",
            FailureCode::CancelUnconfirmed => "cancel_unconfirmed",
            FailureCode::WorktreeTainted => "worktree_tainted",
            FailureCode::ConfigError => "config",
            FailureCode::UsageError => "usage",
            FailureCode::Internal => "internal",
        }
    }

    /// The retry policy this code carries.
    ///
    /// Every code has exactly ONE documented class and exit code; the table in
    /// `docs/EXIT_CODES.md` is the same table `each_named_code_carries_its_-
    /// documented_class_and_exit_code` pins.
    pub(crate) const fn class(self) -> FailureClass {
        match self {
            FailureCode::ReviewBlocked => FailureClass::Blocked,
            FailureCode::SessionLimit => FailureClass::Infrastructure,
            FailureCode::EngineBudgetExceeded => FailureClass::Budget,
            FailureCode::ReviewersUnavailable
            | FailureCode::AuthorFailed
            | FailureCode::AuthorTimeout
            | FailureCode::NoProgress
            | FailureCode::EngineUnreachable
            | FailureCode::CancelUnconfirmed
            | FailureCode::WorktreeTainted => FailureClass::Transient,
            FailureCode::NoReviewerModel
            | FailureCode::PolicyViolation
            | FailureCode::ConfigError
            | FailureCode::UsageError
            // The reviewer's OUTPUT budget was spent twice without a verdict:
            // the operator must raise `max_tokens` or lower the reasoning
            // effort, so this is an operator fix, NOT a retryable budget
            // window (see `FailureCode::ReviewerBudgetExhausted`).
            | FailureCode::ReviewerBudgetExhausted => FailureClass::Config,
            FailureCode::DiffTooLarge
            | FailureCode::DiffTruncated
            | FailureCode::EmptyDiff
            | FailureCode::LoopExhausted
            | FailureCode::Internal => FailureClass::Permanent,
        }
    }

    /// The process exit code for this failure.
    /// `NoProgress` uses reserved watchdog code 70 while remaining Transient,
    /// so callers can retry it under the ordinary transient retry policy.
    pub(crate) const fn exit_code(self) -> i32 {
        if matches!(self, FailureCode::NoProgress) {
            70
        } else {
            self.class().exit_code()
        }
    }

    /// All codes, in the canonical (documented) order.
    pub(crate) const ALL: &'static [FailureCode] = &[
        FailureCode::ReviewBlocked,
        FailureCode::ReviewersUnavailable,
        FailureCode::DiffTooLarge,
        FailureCode::DiffTruncated,
        FailureCode::EmptyDiff,
        FailureCode::NoReviewerModel,
        FailureCode::LoopExhausted,
        FailureCode::ReviewerBudgetExhausted,
        FailureCode::AuthorFailed,
        FailureCode::AuthorTimeout,
        FailureCode::NoProgress,
        FailureCode::PolicyViolation,
        FailureCode::EngineBudgetExceeded,
        FailureCode::EngineUnreachable,
        FailureCode::SessionLimit,
        FailureCode::CancelUnconfirmed,
        FailureCode::WorktreeTainted,
        FailureCode::ConfigError,
        FailureCode::UsageError,
        FailureCode::Internal,
    ];

    /// Parse a stable code back into a [`FailureCode`] (inverse of
    /// [`Self::code`]). An unknown string is `None`: the list is closed.
    pub(crate) fn from_code(code: &str) -> Option<Self> {
        FailureCode::ALL.iter().copied().find(|c| c.code() == code)
    }
}

impl fmt::Display for FailureCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

/// `(code, class, exit code)` for every failure code.
///
/// Exposed so the documentation test can assert that `docs/EXIT_CODES.md`
/// matches the implementation — the doc and the code cannot drift.
#[cfg(test)]
pub(crate) fn class_exit_codes() -> Vec<(&'static str, &'static str, i32)> {
    FailureCode::ALL
        .iter()
        .map(|c| (c.code(), c.class().as_str(), c.exit_code()))
        .collect()
}

/// A classified failure: the code, the human message, the per-model detail and
/// (when the external engine said so) the moment its budget window resets.
///
/// This is the value every `zoder review` / `zoder loop` failure site
/// returns. It carries no secrets: the message is the same operator-facing
/// text that was already printed to stderr before this contract existed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ClassifiedFailure {
    /// The specific failure (frozen list: [`FailureCode`]).
    pub code: FailureCode,
    /// The operator-facing message. Identical to (or a superset of) the text
    /// that was printed before this contract existed, so no diagnostic is
    /// lost. Always present in `detail.message`.
    pub message: String,
    /// The external engine's budget-reset timestamp, when it reported one.
    /// Mirrored into `detail.resets_at`, and into `retry_after_s` when it
    /// parses; never fabricated.
    pub budget_reset_at: Option<String>,
    /// Per-model reviewer outcomes (`model`, `err_kind`), for
    /// [`FailureCode::ReviewersUnavailable`]. Empty otherwise.
    pub reviewers: Vec<ReviewerOutcome>,
    /// Extra machine-readable members merged into `detail`. Reserved for
    /// detail beyond `message` / `reviewers` / `resets_at`.
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// One reviewer model that could not answer, as the envelope reports it.
///
/// `err_kind` is the typed [`ErrKind`](zoder_core::ErrKind) that zoder-core's
/// provider layer already classifies every call with — this is the first time
/// it is serialized, so a caller can tell a 429 from a 503 from a timeout
/// instead of reading the message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReviewerOutcome {
    pub model: String,
    pub err_kind: String,
}

impl ReviewerOutcome {
    #[cfg(test)]
    pub(crate) fn new(model: impl Into<String>, err_kind: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            err_kind: err_kind.into(),
        }
    }
}

impl ClassifiedFailure {
    /// A classified failure with no reset timestamp and no extra detail.
    pub(crate) fn new(code: FailureCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            budget_reset_at: None,
            reviewers: Vec::new(),
            extra: serde_json::Map::new(),
        }
    }

    /// A classified failure that carries a budget-reset timestamp.
    pub(crate) fn with_budget_reset(
        code: FailureCode,
        message: impl Into<String>,
        reset_at: Option<String>,
    ) -> Self {
        Self {
            code,
            message: message.into(),
            budget_reset_at: reset_at,
            reviewers: Vec::new(),
            extra: serde_json::Map::new(),
        }
    }

    /// Attach the per-model reviewer outcomes (builder style).
    #[cfg(test)]
    pub(crate) fn with_reviewers(mut self, reviewers: Vec<ReviewerOutcome>) -> Self {
        self.reviewers = reviewers;
        self
    }

    /// The retry policy for this failure.
    pub(crate) const fn class(&self) -> FailureClass {
        self.code.class()
    }

    /// The process exit code for this failure.
    pub(crate) const fn exit_code(&self) -> i32 {
        self.code.exit_code()
    }

    /// Seconds a caller should wait before retrying, derived from
    /// `detail.resets_at` when the failure carries one and the timestamp is in
    /// the future. `None` when there is nothing to wait for — never guessed.
    pub(crate) fn retry_after_s(&self, now: chrono::DateTime<chrono::Utc>) -> Option<i64> {
        let reset = self.budget_reset_at.as_deref()?;
        let at = chrono::DateTime::parse_from_rfc3339(reset)
            .ok()?
            .with_timezone(&chrono::Utc);
        let secs = (at - now).num_seconds();
        (secs > 0).then_some(secs)
    }

    /// The `error` object a machine consumer reads.
    ///
    /// Shape (stable, frozen in `ZODER_CLI_SURFACE.txt`):
    /// ```json
    /// {
    ///   "code": "engine_budget_exceeded",
    ///   "class": "budget",
    ///   "retry_after_s": 600,
    ///   "detail": { "message": "...", "resets_at": "2026-11-01T00:00:00Z" }
    /// }
    /// ```
    /// `retry_after_s` and `detail.resets_at` are present ONLY when the engine
    /// reported a reset timestamp; neither is ever fabricated.
    pub(crate) fn to_json(&self) -> serde_json::Value {
        let mut obj = serde_json::json!({
            "code": self.code.code(),
            "class": self.class().as_str(),
        });
        let mut detail = serde_json::Map::new();
        detail.insert(
            "message".into(),
            serde_json::Value::String(self.message.clone()),
        );
        if let Some(reset) = &self.budget_reset_at {
            detail.insert("resets_at".into(), serde_json::Value::String(reset.clone()));
        }
        if !self.reviewers.is_empty() {
            detail.insert(
                "reviewers".into(),
                serde_json::Value::Array(
                    self.reviewers
                        .iter()
                        .map(|r| serde_json::json!({"model": r.model, "err_kind": r.err_kind}))
                        .collect(),
                ),
            );
        }
        for (k, v) in &self.extra {
            detail.insert(k.clone(), v.clone());
        }
        // Mirrored at the TOP level so a shell caller reads the message with a
        // one-key path, and inside `detail` so the detail object is complete
        // on its own.
        obj["detail"] = serde_json::Value::Object(detail);
        if let Some(secs) = self.retry_after_s(chrono::Utc::now()) {
            obj["retry_after_s"] = serde_json::Value::from(secs);
        }
        obj
    }
}

/// A [`ClassifiedFailure`] carried inside an `anyhow::Error` chain.
///
/// This is the transport: a failure site returns
/// `Err(classified_err(code, msg))` and the dispatcher in `main` recovers the
/// code by walking the error chain. The chain walk is what keeps the
/// classification attached to the error even when an intermediate frame adds
/// `.context(...)` on top of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ClassifiedFailureError(ClassifiedFailure);

impl ClassifiedFailureError {
    pub(crate) fn new(code: FailureCode, message: impl Into<String>) -> Self {
        Self(ClassifiedFailure::new(code, message))
    }

    pub(crate) fn failure(&self) -> &ClassifiedFailure {
        &self.0
    }
}

impl std::fmt::Display for ClassifiedFailureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0.message)
    }
}

impl std::error::Error for ClassifiedFailureError {}

/// Recover the classification from an error chain, if it carries one.
///
/// The chain is walked in order and the FIRST `ClassifiedFailureError` wins:
/// the outermost classification is the one the failure site chose, and any
/// `.context(...)` frame above it is only prose. When no frame carries a
/// classification, the message is matched against the known markers
/// ([`classify_message`]) so an un-annotated failure site still lands on the
/// right code instead of the unclassified bucket.
///
/// Returns `None` when the failure is genuinely unclassifiable; the caller
/// then uses [`UNCLASSIFIED_EXIT_CODE`].
pub(crate) fn classify_error(error: &anyhow::Error) -> Option<ClassifiedFailure> {
    for cause in error.chain() {
        if let Some(classified) = cause.downcast_ref::<ClassifiedFailureError>() {
            return Some(classified.failure().clone());
        }
    }
    // No explicit classification: try to infer one from the message. The
    // whole chain is searched so a context frame that carries the real
    // diagnostic is not missed.
    let chain_text = error
        .chain()
        .map(|c| c.to_string())
        .collect::<Vec<_>>()
        .join(": ");
    classify_message(&chain_text)
        .map(|(code, reset)| ClassifiedFailure::with_budget_reset(code, chain_text.clone(), reset))
}

/// Build an `anyhow::Error` that carries a classified failure.
///
/// The common shape: `return Err(classified_err(FailureCode::EmptyDiff, msg))`.
pub(crate) fn classified_err(code: FailureCode, message: impl Into<String>) -> anyhow::Error {
    anyhow::Error::new(ClassifiedFailureError::new(code, message))
}

/// Build an `anyhow::Error` that carries an already-built classified failure
/// unchanged (reset timestamp, reviewers and extra detail included).
pub(crate) fn classified_failure_err(failure: ClassifiedFailure) -> anyhow::Error {
    anyhow::Error::new(ClassifiedFailureError(failure))
}

/// Build an `engine_budget_exceeded` error that carries the engine's reset
/// timestamp (when it gave one) into the envelope.
pub(crate) fn classified_budget_err(
    message: impl Into<String>,
    reset_at: Option<String>,
) -> anyhow::Error {
    anyhow::Error::new(ClassifiedFailureError(
        ClassifiedFailure::with_budget_reset(FailureCode::EngineBudgetExceeded, message, reset_at),
    ))
}

/// The JSON document a `--json` failure prints when there is NO result
/// object to attach the failure to.
///
/// ```json
/// {
///   "ok": false,
///   "error": {
///     "code": "reviewers_unavailable",
///     "class": "transient",
///     "detail": { "message": "..." }
///   }
/// }
/// ```
///
/// It is the SAME `error` object that [`ClassifiedFailure::to_json`]
/// produces, wrapped in `ok: false`, so a consumer reads identical keys
/// whether the failure travelled inside a result or on its own.
pub(crate) fn error_envelope(failure: &ClassifiedFailure) -> serde_json::Value {
    serde_json::json!({ "ok": false, "error": failure.to_json() })
}

/// Did this process already print (or write) a RESULT object?
///
/// The `--json` contract is one JSON document on stdout. When the command
/// produced a result (the review payload, the loop payload), the failure
/// information is attached to THAT object and nothing else is printed —
/// printing a second document would break every consumer that parses
/// stdout as one JSON value. When NO result exists (the command failed
/// before producing one), the failure is printed as its own envelope.
pub(crate) use std::sync::atomic::{AtomicBool, Ordering};

/// The failure contract's state for ONE run (one command dispatch).
///
/// Both flags describe the CURRENT run only: [`ContractRunState::begin_run`]
/// resets them, so a second run in the same process (an embedding caller,
/// a test) never inherits the previous run's "result already emitted" or
/// contract scope. Within a run they only ever go from `false` to `true`;
/// a loop iteration does not emit a result (the loop emits one document at
/// the end), so there is nothing to reset between iterations.
#[derive(Debug)]
pub(crate) struct ContractRunState {
    scope: AtomicBool,
    emitted: AtomicBool,
}

impl ContractRunState {
    pub(crate) const fn new() -> Self {
        Self {
            scope: AtomicBool::new(false),
            emitted: AtomicBool::new(false),
        }
    }

    /// Start a run: no result emitted yet, and the contract governs it only
    /// when `in_scope` (`zoder review` / `zoder loop`).
    pub(crate) fn begin_run(&self, in_scope: bool) {
        self.emitted.store(false, Ordering::SeqCst);
        self.scope.store(in_scope, Ordering::SeqCst);
    }

    pub(crate) fn mark_result_emitted(&self) {
        self.emitted.store(true, Ordering::SeqCst);
    }

    pub(crate) fn result_was_emitted(&self) -> bool {
        self.emitted.load(Ordering::SeqCst)
    }

    pub(crate) fn in_contract_scope(&self) -> bool {
        self.scope.load(Ordering::SeqCst)
    }
}

/// The process's current run.
static RUN: ContractRunState = ContractRunState::new();

/// Start a run of the CLI dispatcher (`main::run`), resetting the per-run
/// state. `in_scope` is whether the command is one the contract covers
/// (`zoder review` / `zoder loop`).
///
/// The contract is SCOPED: every other command keeps its historical exit
/// codes (`1` for an ordinary failure, `78` for a budget-cap decline) and its
/// historical `--json` output, so a caller of `zoder exec` is not silently
/// moved onto a ladder it never opted into.
pub(crate) fn begin_contract_run(in_scope: bool) {
    RUN.begin_run(in_scope);
}

/// Record that a result object was produced (printed to stdout and/or
/// written to `result.json`) in the current run.
pub(crate) fn mark_result_emitted() {
    RUN.mark_result_emitted();
}

/// Did a result object already reach stdout (or `result.json`) in the
/// current run?
pub(crate) fn result_was_emitted() -> bool {
    RUN.result_was_emitted()
}

/// Does the failure contract govern the current run's exit code and
/// `--json` failure output?
pub(crate) fn in_contract_scope() -> bool {
    RUN.in_contract_scope()
}

/// The code of an arbitrary error message, when one can be inferred.
///
/// This is the RECOGNITION step: it maps the free-text shape of a failure onto
/// the frozen code list. It is deliberately conservative — it only recognizes
/// specific, unambiguous markers that the failure sites in this codebase emit,
/// and it returns `None` for everything else so an unrecognized error stays
/// unclassified (`internal`, exit 50). Markers match as whole words
/// ([`has_word`]), never inside a longer identifier, and a banner such as
/// `usage:` only where it opens a line or an error frame.
///
/// The return value also carries the engine's reset timestamp when the
/// message had one.
pub(crate) fn classify_message(message: &str) -> Option<(FailureCode, Option<String>)> {
    let lower = message.to_ascii_lowercase();
    let code = classify_message_code(&lower)?;
    // Only the engine's budget refusal carries a reset; parse it from the
    // ORIGINAL message (the timestamp is kept verbatim, not lower-cased).
    let reset = if code == FailureCode::EngineBudgetExceeded {
        classify_engine_budget_exceeded(message).and_then(|(_, reset)| reset)
    } else {
        None
    };
    Some((code, reset))
}

/// The lower-cased-message -> code half of [`classify_message`].
fn classify_message_code(lower: &str) -> Option<FailureCode> {
    // The EXTERNAL engine's budget refusal. Recognised FIRST: it is the most
    // specific marker, and a budget refusal can mention the daemon in its
    // own diagnostics.
    if has_word(lower, BUDGET_EXCEEDED_MARKER) {
        return Some(FailureCode::EngineBudgetExceeded);
    }
    // The daemon is at session capacity. Recognised SECOND (right after the
    // budget refusal): the marker the ACP client emits (`session_limit:`)
    // or the raw daemon shape (`Session limit reached (code -32001)`). The
    // -32001 code alone is NOT matched — the daemon reuses it for unrelated
    // replies such as approval denials (see `is_session_limit_message`).
    if has_word(lower, "session_limit")
        || (has_word(lower, "session limit") && has_word(lower, "32001"))
    {
        return Some(FailureCode::SessionLimit);
    }

    // The diff was cut off during acquisition, so the tail was never seen.
    if has_word(lower, "review diff was truncated during acquisition")
        || has_word(lower, DIFF_TRUNCATED_MARKER)
    {
        return Some(FailureCode::DiffTruncated);
    }

    // Nothing was reviewed, so this is not an approval.
    if has_word(lower, "no changes to review") || has_word(lower, "empty_diff") {
        return Some(FailureCode::EmptyDiff);
    }

    // No reviewer model could be resolved at all.
    if has_word(lower, "no reviewer model resolved")
        || has_word(lower, "no reviewer route matches")
        || has_word(lower, "no_reviewer_model")
    {
        return Some(FailureCode::NoReviewerModel);
    }

    // The diff is larger than the review budget. Only the "above the
    // N-byte limit" shape the size gate emits: "review diff is ... bytes"
    // alone also describes a diff that is NOT too large.
    if has_word(lower, "above the") && has_word(lower, "-byte limit") {
        return Some(FailureCode::DiffTooLarge);
    }

    // The review completed and blocked the change.
    if has_word(lower, "review blocked") || has_word(lower, "requests changes") {
        return Some(FailureCode::ReviewBlocked);
    }

    // The engine never confirmed a cancel: the worktree may be tainted.
    if has_word(lower, "author cancellation unconfirmed")
        || has_word(lower, "cancel not confirmed")
        || has_word(lower, "cancellation deadline expired")
    {
        return Some(FailureCode::CancelUnconfirmed);
    }

    // no_progress is wrapped by reviewer and loop context, so match its
    // explicit marker token anywhere, after more specific review/cancel outcomes.
    if has_word(lower, "no_progress:") {
        return Some(FailureCode::NoProgress);
    }

    // No reviewer produced a verdict.
    if has_word(lower, "reviewers completed")
        || has_word(lower, "review incomplete")
        || has_word(lower, "reviewer_unavailable")
        || has_word(lower, "reviewer refused")
        || has_word(lower, "review refused")
    {
        return Some(FailureCode::ReviewersUnavailable);
    }

    // The author turn hit its wall-clock budget, or failed outright.
    if has_word(lower, "author turn timed out") || has_word(lower, "author timeout") {
        return Some(FailureCode::AuthorTimeout);
    }
    if has_word(lower, "author turn did not finish")
        || has_word(lower, "author_failed")
        || has_word(lower, "author failed")
    {
        return Some(FailureCode::AuthorFailed);
    }

    // The run was refused by policy.
    if has_word(lower, "violated free policy")
        || has_word(lower, "violates the free policy")
        || has_word(lower, "policy violation")
    {
        return Some(FailureCode::PolicyViolation);
    }

    // The loop stopped without resolving.
    if has_word(lower, "loop ended unresolved") || has_word(lower, "loop_exhausted") {
        return Some(FailureCode::LoopExhausted);
    }

    // The agent engine could not be reached.
    if has_word(lower, "connecting to engine")
        || has_word(lower, "daemon not ready")
        || has_word(lower, "daemon exited during startup")
        || has_word(lower, "engine is unavailable")
        || has_word(lower, "engine offline")
        || has_word(lower, "no daemon is running")
    {
        return Some(FailureCode::EngineUnreachable);
    }

    // The invocation was wrong.
    if has_word(lower, "invalid --engine")
        || starts_a_line_or_frame(lower, "usage:")
        || has_word(lower, "mutually exclusive")
        || has_word(lower, "requires --")
        || has_word(lower, "unknown subcommand")
    {
        return Some(FailureCode::UsageError);
    }

    // The environment is misconfigured.
    if has_word(lower, "loading zoder config")
        || has_word(lower, "loading engine")
        // "failed to parse" is a config failure only when what failed to
        // parse is a config; a reviewer response that failed to parse is not.
        || has_word(lower, "failed to parse config")
        || has_word(lower, "failed to parse engine config")
        || has_word(lower, "config error")
        || has_word(lower, "invalid config")
    {
        return Some(FailureCode::ConfigError);
    }

    None
}

/// The marker the EXTERNAL engine prefixes its budget refusal with.
pub(crate) const BUDGET_EXCEEDED_MARKER: &str = "budget_exceeded:";

/// Substring every acquisition-truncation refusal carries.
pub(crate) const DIFF_TRUNCATED_MARKER: &str = "truncated during acquisition";

/// Recognize the EXTERNAL engine's `budget_exceeded:` refusal.
///
/// The engine reports a budget refusal on stderr (or in its terminal turn
/// frame) as text beginning with `budget_exceeded:` and MAY append the moment
/// the budget window resets. Both shapes are recognized:
///
/// ```text
/// budget_exceeded: monthly spend cap reached
/// budget_exceeded: quota exhausted, resets at 2026-11-01T00:00:00Z
/// ```
///
/// Returns the code plus the reset timestamp when the message carried one.
pub(crate) fn classify_engine_budget_exceeded(
    message: &str,
) -> Option<(FailureCode, Option<String>)> {
    // Anchored on its word side: `reviewer_budget_exceeded:` is a different
    // identifier, not the engine's refusal.
    let start = word_matches(&message.to_ascii_lowercase(), BUDGET_EXCEEDED_MARKER).next()?;
    let rest = &message[start + BUDGET_EXCEEDED_MARKER.len()..];
    let line = rest.lines().next().unwrap_or("").trim();
    let reset = extract_reset_timestamp(line);
    Some((FailureCode::EngineBudgetExceeded, reset))
}

/// Pull a reset timestamp out of an engine budget line.
///
/// Recognizes an RFC 3339 timestamp (`2026-11-01T00:00:00Z`,
/// `2026-11-01T00:00:00+00:00`) and a bare date (`2026-11-01`) that follows
/// a `reset`/`resets`/`until` marker. Returns `None` when the line carries
/// no timestamp — the timestamp is never fabricated.
///
/// Every marker is tried in order: a marker followed by something that is not
/// a date (`reset window 30d`) does not hide a real timestamp after a later
/// one.
fn extract_reset_timestamp(line: &str) -> Option<String> {
    let lower = line.to_ascii_lowercase();
    let mut markers: Vec<usize> = ["reset", "resets", "until"]
        .iter()
        .flat_map(|m| word_matches(&lower, m))
        .collect();
    markers.sort_unstable();
    markers
        .into_iter()
        .find_map(|at| reset_timestamp_after(&line[at..]))
}

/// The first date-shaped token in `tail`, without trailing punctuation.
fn reset_timestamp_after(tail: &str) -> Option<String> {
    let token: String = tail
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(|c| {
            c.is_ascii_digit()
                || *c == '-'
                || *c == ':'
                || *c == 'T'
                || *c == 'Z'
                || *c == '+'
                || *c == '.'
        })
        .collect();
    // `.`, `:`, `-` and `+` are legal INSIDE an instant but never end one; a
    // trailing one is the engine's sentence punctuation.
    let token = token.trim_end_matches(['.', ':', '-', '+']);
    // Only a `YYYY-MM-DD`-led token is a reset; a count (`30`, `5`) after a
    // marker is not, and is never turned into one.
    let b = token.as_bytes();
    let date_led = b.len() >= 10
        && b[..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[7] == b'-'
        && b[8..10].iter().all(u8::is_ascii_digit);
    if !date_led {
        return None;
    }
    // A bare date is the common shape; keep it verbatim so the consumer
    // decides how to parse it. A full RFC 3339 instant is kept verbatim too.
    Some(token.to_string())
}

/// Does `b` continue a word (so a marker touching it is part of a longer
/// word, like `reset` inside `preset` or `budget_exceeded:` inside
/// `reviewer_budget_exceeded:`)?
fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Byte offsets of every occurrence of `needle` in `haystack` that is not
/// part of a longer word. The boundary is checked only on a side where the
/// needle itself starts / ends with a word character, so `-byte limit` or
/// `budget_exceeded:` still anchor on their word side.
fn word_matches<'a>(haystack: &'a str, needle: &'a str) -> impl Iterator<Item = usize> + 'a {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    let check_before = n.first().is_some_and(|b| is_word_byte(*b));
    let check_after = n.last().is_some_and(|b| is_word_byte(*b));
    haystack
        .match_indices(needle)
        .map(|(i, _)| i)
        .filter(move |&i| {
            let end = i + n.len();
            (!check_before || i == 0 || !is_word_byte(h[i - 1]))
                && (!check_after || end >= h.len() || !is_word_byte(h[end]))
        })
}

/// Does `haystack` contain `needle` as a whole word / phrase?
fn has_word(haystack: &str, needle: &str) -> bool {
    word_matches(haystack, needle).next().is_some()
}

/// Does `needle` open the message, a line, or an error-chain frame (the
/// `": "` [`classify_error`] joins frames with)? A banner like `usage:` is
/// only a banner there; mid-sentence (`token usage: 1200`) it is prose.
fn starts_a_line_or_frame(haystack: &str, needle: &str) -> bool {
    word_matches(haystack, needle).any(|i| {
        let before = haystack[..i].trim_end_matches([' ', '\t']);
        before.is_empty() || before.ends_with('\n') || before.ends_with(':')
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- the frozen code list -------------------------------------------

    /// The exact list, in order. This is the contract: a code is added or
    /// removed only together with this test, `docs/EXIT_CODES.md` and
    /// `ZODER_CLI_SURFACE.txt`.
    #[test]
    fn the_code_list_is_exactly_the_frozen_one() {
        let codes: Vec<&str> = FailureCode::ALL.iter().map(|c| c.code()).collect();
        assert_eq!(
            codes,
            vec![
                "review_blocked",
                "reviewers_unavailable",
                "diff_too_large",
                "diff_truncated",
                "empty_diff",
                "no_reviewer_model",
                "loop_exhausted",
                "reviewer_budget_exhausted",
                "author_failed",
                "author_timeout",
                "no_progress",
                "policy_violation",
                "engine_budget_exceeded",
                "engine_unreachable",
                "session_limit",
                "cancel_unconfirmed",
                "worktree_tainted",
                "config",
                "usage",
                "internal",
            ]
        );
    }

    #[test]
    fn every_code_is_unique() {
        let mut codes: Vec<&str> = FailureCode::ALL.iter().map(|c| c.code()).collect();
        let before = codes.len();
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(before, codes.len(), "failure codes must be unique");
    }

    #[test]
    fn every_code_round_trips_back_to_its_code() {
        for c in FailureCode::ALL {
            assert_eq!(FailureCode::from_code(c.code()), Some(*c));
        }
        assert_eq!(FailureCode::from_code("not_a_code"), None);
        assert_eq!(FailureCode::from_code(""), None);
    }

    #[test]
    fn the_six_classes_are_the_documented_six() {
        let classes: Vec<&str> = FailureClass::ALL.iter().map(|c| c.as_str()).collect();
        assert_eq!(
            classes,
            vec![
                "transient",
                "permanent",
                "config",
                "budget",
                "blocked",
                "infrastructure"
            ]
        );
        for c in FailureClass::ALL {
            assert_eq!(FailureClass::from_str_exact(c.as_str()), Some(*c));
        }
        assert_eq!(FailureClass::from_str_exact("fatal"), None);
    }

    #[test]
    fn wrapped_no_progress_is_classified_before_review_incomplete_with_exit_70() {
        let message = "review incomplete: reviewer glm: no_progress: idle";
        let (code, _) = classify_message(message).expect("wrapped no_progress is recognized");
        let classified = ClassifiedFailure::new(code, message);
        assert_eq!(code, FailureCode::NoProgress);
        assert_eq!(classified.class(), FailureClass::Transient);
        assert_eq!(classified.exit_code(), 70);
    }

    #[test]
    fn every_class_has_its_documented_exit_code() {
        assert_eq!(FailureClass::Blocked.exit_code(), 10);
        assert_eq!(FailureClass::Transient.exit_code(), 20);
        assert_eq!(FailureClass::Budget.exit_code(), 30);
        assert_eq!(FailureClass::Config.exit_code(), 40);
        // A permanent failure is the `internal` band: nothing to fix, nothing
        // to retry, so it shares 50 with `internal` and the unclassified
        // fallback.
        assert_eq!(FailureClass::Permanent.exit_code(), 50);
        // Session capacity is its own rung: a fleet worker cools down on 60
        // instead of hot-looping a transient retry or charging a budget.
        assert_eq!(FailureClass::Infrastructure.exit_code(), 60);
        assert_eq!(EXIT_INFRASTRUCTURE, 60);
        // 0 and 75 are outside the class ladder: 0 is success and 75 is
        // reserved for the oneshot refusal band, never a review/loop class.
        for c in FailureClass::ALL {
            assert_ne!(c.exit_code(), 0);
            assert_ne!(c.exit_code(), EXIT_RESERVED_ONESHOT);
        }
        // Every ladder rung below 75 has exactly one class that uses it, with
        // one deliberate exception: 50 is the `permanent`/`internal` band, so
        // `Permanent` shares it with the unclassified fallback by design.
        for n in [
            EXIT_BLOCKED,
            EXIT_TRANSIENT,
            EXIT_BUDGET,
            EXIT_CONFIG,
            EXIT_INFRASTRUCTURE,
        ] {
            let users: Vec<&str> = FailureClass::ALL
                .iter()
                .filter(|c| c.exit_code() == n)
                .map(|c| c.as_str())
                .collect();
            assert_eq!(
                users.len(),
                1,
                "exit {n} must belong to exactly one class: {users:?}"
            );
        }
        let internal_users: Vec<&str> = FailureClass::ALL
            .iter()
            .filter(|c| c.exit_code() == EXIT_INTERNAL)
            .map(|c| c.as_str())
            .collect();
        assert_eq!(
            internal_users,
            vec!["permanent"],
            "exit 50 is the permanent/internal band and only `permanent` may \
             write it; `internal` reaches it through FailureCode::Internal"
        );
        assert_eq!(EXIT_INTERNAL, 50);
        assert_eq!(EXIT_RESERVED_ONESHOT, 75);
    }

    #[test]
    fn unclassified_failures_exit_the_internal_code() {
        assert_eq!(UNCLASSIFIED_EXIT_CODE, 50);
        assert_eq!(FailureCode::Internal.exit_code(), UNCLASSIFIED_EXIT_CODE);
    }

    #[test]
    fn only_transient_is_retryable() {
        // `retryable` is `class == Transient` by construction. Assert that
        // invariant directly instead of hand-negating the other variants, so
        // a new class defaulting to retryable still fails this test.
        //
        // The retryable CODES are exactly the documented transient ones: a
        // code that moves into (or out of) the transient class changes what
        // a caller retries, so it must change this list too.
        let retryable: Vec<&str> = FailureCode::ALL
            .iter()
            .filter(|c| c.class() == FailureClass::Transient)
            .map(|c| c.code())
            .collect();
        assert_eq!(
            retryable,
            vec![
                "reviewers_unavailable",
                "author_failed",
                "author_timeout",
                "no_progress",
                "engine_unreachable",
                "cancel_unconfirmed",
                "worktree_tainted",
            ],
            "the retryable codes are exactly the transient ones"
        );
        assert_eq!(
            FailureClass::ALL
                .iter()
                .filter(|c| **c == FailureClass::Transient)
                .count(),
            1,
            "exactly one class is the retryable one"
        );
        // The class-level predicate is exactly the Transient test.
        for c in FailureClass::ALL {
            assert_eq!(
                *c == FailureClass::Transient,
                c.as_str() == "transient" && c.exit_code() == EXIT_TRANSIENT,
                "{c}"
            );
        }
    }

    // ---- the named classifications --------------------------------------

    /// The class/exit-code table `docs/EXIT_CODES.md` publishes, asserted
    /// against the implementation for EVERY named code.
    ///
    /// The `expected` list is the contract. It must stay exhaustive over
    /// [`FailureCode::ALL`] — the trailing assertion fails when a code is
    /// added without a documented class and exit code, so the table cannot
    /// silently drift from the enum (decision D3: codes 0/10/20/30/40/50/60/75,
    /// classes transient/permanent/config/budget/blocked/infrastructure).
    #[test]
    fn each_named_code_carries_its_documented_class_and_exit_code() {
        let expected = [
            (FailureCode::ReviewBlocked, FailureClass::Blocked, 10),
            (
                FailureCode::ReviewersUnavailable,
                FailureClass::Transient,
                20,
            ),
            (FailureCode::DiffTooLarge, FailureClass::Permanent, 50),
            (FailureCode::DiffTruncated, FailureClass::Permanent, 50),
            (FailureCode::EmptyDiff, FailureClass::Permanent, 50),
            (FailureCode::NoReviewerModel, FailureClass::Config, 40),
            (FailureCode::LoopExhausted, FailureClass::Permanent, 50),
            (
                FailureCode::ReviewerBudgetExhausted,
                FailureClass::Config,
                40,
            ),
            (FailureCode::AuthorFailed, FailureClass::Transient, 20),
            (FailureCode::AuthorTimeout, FailureClass::Transient, 20),
            (FailureCode::NoProgress, FailureClass::Transient, 70),
            (FailureCode::PolicyViolation, FailureClass::Config, 40),
            (FailureCode::EngineBudgetExceeded, FailureClass::Budget, 30),
            (FailureCode::EngineUnreachable, FailureClass::Transient, 20),
            (FailureCode::SessionLimit, FailureClass::Infrastructure, 60),
            (FailureCode::CancelUnconfirmed, FailureClass::Transient, 20),
            (FailureCode::WorktreeTainted, FailureClass::Transient, 20),
            (FailureCode::ConfigError, FailureClass::Config, 40),
            (FailureCode::UsageError, FailureClass::Config, 40),
            (FailureCode::Internal, FailureClass::Permanent, 50),
        ];
        for (code, class, exit) in expected {
            assert_eq!(code.class(), class, "{code}");
            assert_eq!(code.exit_code(), exit, "{code}");
            // The exit code is never an ad-hoc literal: it is the one its
            // class documents.
            if code != FailureCode::NoProgress {
                assert_eq!(code.exit_code(), class.exit_code(), "{code}");
            }
        }
        assert_eq!(
            expected.len(),
            FailureCode::ALL.len(),
            "every code in FailureCode::ALL needs a documented class and exit code"
        );
        for code in FailureCode::ALL {
            assert!(
                expected.iter().any(|(c, _, _)| c == code),
                "{code} is missing from the documented table"
            );
        }
        // Only success is 0 and 75 is reserved: no named code may borrow them.
        for (code, _, exit) in expected {
            assert_ne!(exit, 0, "{code}");
            assert_ne!(exit, EXIT_RESERVED_ONESHOT, "{code}");
        }
    }

    // ---- the JSON envelope ----------------------------------------------

    #[test]
    fn the_envelope_is_ok_false_with_code_class_and_detail() {
        let f = ClassifiedFailure::new(FailureCode::ReviewersUnavailable, "0/1 reviewers");
        let env = error_envelope(&f);
        assert_eq!(env["ok"], false);
        assert_eq!(env["error"]["code"], "reviewers_unavailable");
        assert_eq!(env["error"]["class"], "transient");
        assert_eq!(env["error"]["detail"]["message"], "0/1 reviewers");
        assert!(
            env["error"].get("retry_after_s").is_none(),
            "retry_after_s must never be fabricated: {env}"
        );
    }

    #[test]
    fn the_envelope_lists_the_per_model_err_kind() {
        let f = ClassifiedFailure::new(FailureCode::ReviewersUnavailable, "all failed")
            .with_reviewers(vec![
                ReviewerOutcome::new("a/one", "Timeout"),
                ReviewerOutcome::new("b/two", "Server"),
            ]);
        let env = error_envelope(&f);
        let reviewers = env["error"]["detail"]["reviewers"]
            .as_array()
            .expect("reviewers must be an array");
        assert_eq!(reviewers[0]["model"], "a/one");
        assert_eq!(reviewers[0]["err_kind"], "Timeout");
        assert_eq!(reviewers[1]["err_kind"], "Server");
    }

    #[test]
    fn the_engine_budget_reset_reaches_detail_and_retry_after_s() {
        // A reset far in the future: the retry hint must be positive, and its
        // value must be derived from resets_at, not guessed.
        let reset = (chrono::Utc::now() + chrono::Duration::seconds(600))
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string();
        let f = ClassifiedFailure::with_budget_reset(
            FailureCode::EngineBudgetExceeded,
            "budget_exceeded: month limit",
            Some(reset.clone()),
        );
        let env = error_envelope(&f);
        assert_eq!(env["error"]["class"], "budget");
        assert_eq!(env["error"]["code"], "engine_budget_exceeded");
        assert_eq!(env["error"]["detail"]["resets_at"], reset);
        let secs = env["error"]["retry_after_s"]
            .as_i64()
            .expect("a future reset must produce retry_after_s");
        assert!((590..=601).contains(&secs), "retry_after_s = {secs}");
    }

    #[test]
    fn a_reset_in_the_past_yields_no_retry_after() {
        let f = ClassifiedFailure::with_budget_reset(
            FailureCode::EngineBudgetExceeded,
            "budget_exceeded: month limit",
            Some("2000-01-01T00:00:00Z".into()),
        );
        assert_eq!(f.retry_after_s(chrono::Utc::now()), None);
        assert!(error_envelope(&f)["error"].get("retry_after_s").is_none());
    }

    // ---- the engine's budget refusal ------------------------------------

    #[test]
    fn engine_budget_exceeded_text_is_recognized() {
        let (code, reset) =
            classify_engine_budget_exceeded("budget_exceeded: monthly spend cap reached")
                .expect("the engine's budget refusal must be recognized");
        assert_eq!(code, FailureCode::EngineBudgetExceeded);
        assert_eq!(reset, None);
    }

    #[test]
    fn engine_budget_exceeded_text_carries_the_reset_timestamp() {
        let (code, reset) = classify_engine_budget_exceeded(
            "budget_exceeded: zoder engine spend cap reached ($170 of $100); resets \
             2026-11-01T00:00:00Z",
        )
        .expect("the engine's budget refusal must be recognized");
        assert_eq!(code, FailureCode::EngineBudgetExceeded);
        assert_eq!(reset.as_deref(), Some("2026-11-01T00:00:00Z"));
    }

    /// Review (muse-spark-1.3, low): a timestamp that ends the engine's
    /// sentence must not keep the sentence's punctuation, or `resets_at`
    /// stops being RFC 3339 and `retry_after_s` silently disappears. A
    /// fractional-seconds `.` inside the instant is kept.
    #[test]
    fn the_reset_timestamp_drops_trailing_punctuation() {
        for (line, want) in [
            (
                "quota exhausted, resets at 2099-11-01T00:00:00Z.",
                "2099-11-01T00:00:00Z",
            ),
            (
                "quota exhausted, resets at 2099-11-01T00:00:00Z:",
                "2099-11-01T00:00:00Z",
            ),
            ("cap reached until 2099-11-01.", "2099-11-01"),
            ("cap reached until 2099-11-01-", "2099-11-01"),
            (
                "resets 2099-11-01T00:00:00.5+00:00.",
                "2099-11-01T00:00:00.5+00:00",
            ),
        ] {
            let (_, reset) = classify_engine_budget_exceeded(&format!("budget_exceeded: {line}"))
                .expect("the engine's budget refusal must be recognized");
            assert_eq!(reset.as_deref(), Some(want), "line: {line:?}");
        }
        let f = ClassifiedFailure::with_budget_reset(
            FailureCode::EngineBudgetExceeded,
            "budget_exceeded",
            classify_engine_budget_exceeded("budget_exceeded: resets at 2099-11-01T00:00:00Z.")
                .and_then(|(_, reset)| reset),
        );
        assert!(
            f.retry_after_s(chrono::Utc::now()).is_some(),
            "a sentence-final reset must still yield retry_after_s"
        );
    }

    /// Review (DeepSeek, medium): a `reset` marker that is not followed by a
    /// date (a window length, say) must not hide the real reset timestamp
    /// later in the line, and punctuation around the instant is not part of
    /// it.
    #[test]
    fn the_reset_timestamp_is_found_past_a_non_date_marker() {
        for (line, want) in [
            (
                "cap reached; reset window 30d; resets at 2099-11-01T00:00:00Z.",
                "2099-11-01T00:00:00Z",
            ),
            (
                "cap reached (resets at 2099-11-01T00:00:00Z);",
                "2099-11-01T00:00:00Z",
            ),
            (
                "try again until 5 retries, resets 2099-11-01!",
                "2099-11-01",
            ),
        ] {
            let (_, reset) = classify_engine_budget_exceeded(&format!("budget_exceeded: {line}"))
                .expect("the engine's budget refusal must be recognized");
            assert_eq!(reset.as_deref(), Some(want), "line: {line:?}");
        }
        // Digits after a marker that are not a date are never a reset.
        let (_, reset) =
            classify_engine_budget_exceeded("budget_exceeded: resets in 30 minutes").unwrap();
        assert_eq!(reset, None);
    }

    #[test]
    fn engine_budget_exceeded_is_recognized_inside_a_longer_message() {
        let (code, _) = classify_engine_budget_exceeded(
            "zoder: error: turn failed: budget_exceeded: spend cap reached",
        )
        .expect("the engine's budget refusal must be recognized anywhere");
        assert_eq!(code, FailureCode::EngineBudgetExceeded);
    }

    #[test]
    fn a_message_without_the_engine_budget_marker_is_not_a_budget_failure() {
        assert!(classify_engine_budget_exceeded("all good").is_none());
        assert!(classify_engine_budget_exceeded("budget exceeded").is_none());
    }

    // ---- message recognition --------------------------------------------

    // ---- per-run state ------------------------------------------------------

    /// Review (Muse, medium): the "result emitted" and "contract scope" flags
    /// were process-global with no reset, so a second run in the same
    /// process inherited the first run's flags: a review that failed BEFORE
    /// producing a result printed no envelope at all (run 1's result
    /// suppressed it), and a non-contract command was moved onto the
    /// contract ladder. Each run now starts from a clean state.
    ///
    /// Uses a private [`ContractRunState`] (the process-global one is shared
    /// with every concurrently running test) driven exactly as `main::run`
    /// drives the global one.
    #[test]
    fn two_sequential_runs_in_one_process_classify_independently() {
        let state = ContractRunState::new();

        // Run 1: `zoder review` produced its result, then failed.
        state.begin_run(true);
        state.mark_result_emitted();
        let run1 = classify_error(&classified_err(FailureCode::DiffTruncated, "truncated"))
            .expect("run 1 is classified");
        assert_eq!(run1.code, FailureCode::DiffTruncated);
        assert!(state.in_contract_scope());
        assert!(state.result_was_emitted());

        // Run 2: `zoder exec`, outside the contract.
        state.begin_run(false);
        assert!(
            !state.in_contract_scope(),
            "a non-contract run must not inherit run 1's scope"
        );
        assert!(!state.result_was_emitted());

        // Run 3: `zoder review` failing BEFORE any result: it must print its
        // own envelope, classified from ITS error alone.
        state.begin_run(true);
        assert!(state.in_contract_scope());
        assert!(
            !state.result_was_emitted(),
            "run 1's result must not suppress run 3's standalone envelope"
        );
        let run3 = classify_error(&classified_err(FailureCode::EmptyDiff, "empty_diff: none"))
            .expect("run 3 is classified");
        assert_eq!(run3.code, FailureCode::EmptyDiff);
        assert_ne!(run3.code, run1.code);
    }

    /// Review (Muse, medium): bare substring matching misclassified
    /// unrelated text. Each marker below used to fire inside a message that
    /// is NOT that failure; every one of them must now stay unclassified.
    #[test]
    fn a_marker_inside_unrelated_text_does_not_classify() {
        for (message, wrong) in [
            // `budget_exceeded:` inside a longer identifier is not the
            // external engine's refusal.
            (
                "reviewer_budget_exceeded: output budget spent twice",
                FailureCode::EngineBudgetExceeded,
            ),
            // `empty_diff` inside a longer identifier is not an empty diff.
            (
                "config key allow_empty_diff ignored",
                FailureCode::EmptyDiff,
            ),
            // `usage:` that is not a usage banner (line / frame start).
            (
                "reviewer reported token usage: 1200 tokens",
                FailureCode::UsageError,
            ),
            // `failed to parse` that is not about configuration.
            (
                "failed to parse the reviewer response as json",
                FailureCode::ConfigError,
            ),
            // `review diff is ... byte` that is not above any limit.
            (
                "review diff is 0 bytes after exclusions",
                FailureCode::DiffTooLarge,
            ),
        ] {
            let got = classify_message(message).map(|(code, _)| code);
            assert_ne!(got, Some(wrong), "{message:?} must not read as {wrong}");
            assert_eq!(got, None, "{message:?} must stay unclassified");
        }
        assert!(
            classify_engine_budget_exceeded("reviewer_budget_exceeded: spent").is_none(),
            "a longer identifier is not the engine's budget marker"
        );
    }

    /// Review (Muse, medium): `reset` inside `preset` is not a reset marker,
    /// so the date after it is not a reset timestamp.
    #[test]
    fn a_reset_marker_inside_a_word_is_not_a_reset() {
        let (code, reset) =
            classify_engine_budget_exceeded("budget_exceeded: plan preset 2099-11-01 applies")
                .expect("the refusal itself is recognized");
        assert_eq!(code, FailureCode::EngineBudgetExceeded);
        assert_eq!(reset, None, "`preset` must not read as `reset`");
    }

    /// The tightened markers still recognize their real shapes.
    #[test]
    fn the_anchored_markers_still_recognize_their_real_shapes() {
        for (message, want) in [
            ("Usage: zoder review [OPTIONS]", FailureCode::UsageError),
            (
                "bad flags: usage: zoder loop <TASK>",
                FailureCode::UsageError,
            ),
            (
                "failed to parse engine config at /x: bad toml",
                FailureCode::ConfigError,
            ),
            (
                "turn failed: budget_exceeded: cap",
                FailureCode::EngineBudgetExceeded,
            ),
            ("(budget_exceeded: cap)", FailureCode::EngineBudgetExceeded),
            (
                "empty_diff: no changes to review (x)",
                FailureCode::EmptyDiff,
            ),
        ] {
            assert_eq!(
                classify_message(message).map(|(code, _)| code),
                Some(want),
                "{message:?}"
            );
        }
    }

    #[test]
    fn an_unrecognized_message_stays_unclassified() {
        assert!(classify_message("something entirely unexpected happened").is_none());
    }

    /// FB110: the daemon reuses -32001 for unrelated replies (approval
    /// denials), so the code alone never classifies session capacity.
    #[test]
    fn approval_denial_32001_is_not_session_capacity() {
        assert!(classify_message("user denied approval (code -32001)").is_none());
        assert!(classify_message("session limit reached").is_none());
    }

    /// Refresh (2026-11-07): the exit-path cleanup wording
    /// (`hv/zoder-exitpath-cancel-20261105-r1`) deliberately says
    /// `cancel not acknowledged`, not `cancel not confirmed`. Pin the
    /// integration: the new cleanup wording must NOT classify as a run
    /// failure, while the genuine unconfirmed-cancel marker still does.
    #[test]
    fn the_exit_path_cleanup_wording_does_not_read_as_a_cancel_failure() {
        // The reaper's settle line (reaper.rs, `finish`): a cleanup warning
        // for a turn that already ended. It must stay unclassified.
        let cleanup = "session aaaa-bbbb cancel not acknowledged after 4 attempt(s) \
                       (daemon did not acknowledge session/cancel within 4.99s); \
                       the engine never acknowledged. Treated as best-effort \
                       cleanup: the worktree is preserved, not discarded";
        assert!(
            classify_message(cleanup).is_none(),
            "a cleanup line must not carry the phrase the exit-code classifier \
             keys on as a run failure: {cleanup:?}"
        );

        // The genuine marker the classifier is built around still lands.
        let (code, _) = classify_message("cancel not confirmed")
            .expect("the classifier's own marker must still be recognized");
        assert_eq!(code, FailureCode::CancelUnconfirmed);
    }

    /// FB110: the new code round-trips through the envelope with its own
    /// class and rung.
    #[test]
    fn session_limit_envelope_carries_infrastructure_class_and_exit_60() {
        let f = ClassifiedFailure::new(FailureCode::SessionLimit, "session_limit: full");
        assert_eq!(f.class(), FailureClass::Infrastructure);
        assert_eq!(f.exit_code(), 60);
        let env = error_envelope(&f);
        assert_eq!(env["error"]["code"], "session_limit");
        assert_eq!(env["error"]["class"], "infrastructure");
    }

    #[test]
    fn the_recognized_markers_land_on_their_codes() {
        let cases = [
            (
                "loading zoder config to locate sessions dir: boom",
                FailureCode::ConfigError,
            ),
            ("invalid --engine: nope", FailureCode::UsageError),
            (
                "review diff is 900000 bytes, above the 400000-byte limit",
                FailureCode::DiffTooLarge,
            ),
            (
                "the review diff was truncated during acquisition at 1048576 bytes",
                FailureCode::DiffTruncated,
            ),
            (
                "empty_diff: no changes to review (main)",
                FailureCode::EmptyDiff,
            ),
            (
                "no reviewer model resolved for --reviewer x",
                FailureCode::NoReviewerModel,
            ),
            (
                "review blocked: aggregate verdict `request_changes`",
                FailureCode::ReviewBlocked,
            ),
            (
                "review failed: 0/1 reviewers completed (all errors)",
                FailureCode::ReviewersUnavailable,
            ),
            (
                "author cancellation unconfirmed: session x not confirmed",
                FailureCode::CancelUnconfirmed,
            ),
            (
                "loop ended unresolved after 3 iteration(s)",
                FailureCode::LoopExhausted,
            ),
            (
                "author turn timed out after 900s",
                FailureCode::AuthorTimeout,
            ),
            ("no_progress: idle", FailureCode::NoProgress),
            (
                "no_progress: idle; author cancellation unconfirmed",
                FailureCode::CancelUnconfirmed,
            ),
            (
                "no_progress: idle; author cancellation unconfirmed: cancel transport failed",
                FailureCode::CancelUnconfirmed,
            ),
            (
                "no_progress: idle; cancellation deadline expired: settled signal timed out",
                FailureCode::CancelUnconfirmed,
            ),
            (
                "review blocked: provider output quoted `no_progress: idle`",
                FailureCode::ReviewBlocked,
            ),
            (
                "review blocked: provider output quoted author cancellation unconfirmed",
                FailureCode::ReviewBlocked,
            ),
            (
                "author cancellation unconfirmed: provider output quoted no_progress: idle",
                FailureCode::CancelUnconfirmed,
            ),
            (
                "review incomplete: reviewer glm: no_progress: idle",
                FailureCode::NoProgress,
            ),
            ("author turn did not finish", FailureCode::AuthorFailed),
            (
                "loop author turn violated free policy (use --allow-paid to permit)",
                FailureCode::PolicyViolation,
            ),
            (
                "budget_exceeded: month limit",
                FailureCode::EngineBudgetExceeded,
            ),
            (
                "connecting to engine at /run/x.sock: No such file or directory",
                FailureCode::EngineUnreachable,
            ),
            (
                "session_limit: daemon session capacity reached after 6 tries \
                 (session/new answered Session limit reached (code -32001)); \
                 not retrying further",
                FailureCode::SessionLimit,
            ),
            (
                "session/new resume failed: Session limit reached (code -32001)",
                FailureCode::SessionLimit,
            ),
        ];
        for (msg, want) in cases {
            let (code, _) =
                classify_message(msg).unwrap_or_else(|| panic!("{msg:?} must be recognized"));
            assert_eq!(code, want, "{msg:?}");
        }
    }

    /// Review (muse-spark-1.3, high): message recognition must KEEP the
    /// engine's reset timestamp, not discard it, so an un-annotated budget
    /// refusal still tells the caller when to come back.
    #[test]
    fn message_recognition_keeps_the_engine_budget_reset() {
        let (code, reset) = classify_message(
            "turn failed: Budget_Exceeded: quota exhausted, resets at 2099-11-01T00:00:00Z",
        )
        .expect("the engine's budget refusal must be recognized");
        assert_eq!(code, FailureCode::EngineBudgetExceeded);
        assert_eq!(reset.as_deref(), Some("2099-11-01T00:00:00Z"));

        // Through `classify_error`, the timestamp reaches the failure, its
        // envelope's `detail.resets_at` and `retry_after_s`.
        let err =
            anyhow::anyhow!("budget_exceeded: quota exhausted, resets at 2099-11-01T00:00:00Z")
                .context("loop author turn");
        let f = classify_error(&err).expect("the message must be recognized");
        assert_eq!(f.code, FailureCode::EngineBudgetExceeded);
        assert_eq!(f.budget_reset_at.as_deref(), Some("2099-11-01T00:00:00Z"));
        let env = error_envelope(&f);
        assert_eq!(env["error"]["detail"]["resets_at"], "2099-11-01T00:00:00Z");
        assert!(env["error"]["retry_after_s"].as_i64().unwrap_or(0) > 0);

        // A refusal without a timestamp, and any other code, carry none.
        assert_eq!(
            classify_message("budget_exceeded: month limit"),
            Some((FailureCode::EngineBudgetExceeded, None))
        );
        assert_eq!(
            classify_message("loop ended unresolved after 2 iteration(s); resets at 2099-11-01"),
            Some((FailureCode::LoopExhausted, None))
        );
    }

    // ---- carrying a code through an anyhow chain ------------------------

    #[test]
    fn a_classified_error_keeps_its_code_through_a_context_frame() {
        let err = classified_err(FailureCode::DiffTruncated, "diff is partial")
            .context("while preparing the review");
        let recovered = classify_error(&err).expect("the code must survive the chain");
        assert_eq!(recovered.code, FailureCode::DiffTruncated);
        assert_eq!(recovered.message, "diff is partial");
        assert_eq!(recovered.exit_code(), 50);
    }

    #[test]
    fn an_unclassified_error_falls_back_to_message_recognition() {
        let err = anyhow::anyhow!("review failed: 0/1 reviewers completed (all errors)");
        let recovered = classify_error(&err).expect("the message must be recognized");
        assert_eq!(recovered.code, FailureCode::ReviewersUnavailable);
    }

    #[test]
    fn a_genuinely_unrecognizable_error_stays_unclassified() {
        let err = anyhow::anyhow!("something entirely unexpected happened");
        assert!(classify_error(&err).is_none());
    }

    #[test]
    fn a_budget_error_carries_its_reset_timestamp_through_the_chain() {
        let err = classified_budget_err(
            "budget_exceeded: quota exhausted",
            Some("2099-11-01T00:00:00Z".to_string()),
        );
        let recovered = classify_error(&err).expect("the code must survive the chain");
        assert_eq!(recovered.code, FailureCode::EngineBudgetExceeded);
        assert_eq!(
            recovered.budget_reset_at.as_deref(),
            Some("2099-11-01T00:00:00Z")
        );
        assert_eq!(recovered.exit_code(), 30);
        // `budget` is not the transient class, so it is not retryable as-is.
        assert_ne!(recovered.code.class(), FailureClass::Transient);
        assert!(recovered.retry_after_s(chrono::Utc::now()).is_some());
    }

    // ---- the documentation cannot drift from the code -------------------

    /// `docs/EXIT_CODES.md` is the published contract. Every code, class and
    /// exit code it documents MUST match the implementation, and every code in
    /// the implementation MUST be on the SAME line as its exit code, so the
    /// table cannot pair a code with the wrong number.
    #[test]
    fn the_exit_code_document_matches_the_implementation() {
        let doc = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/EXIT_CODES.md"),
        )
        .expect("docs/EXIT_CODES.md must exist: it is the published contract");

        for (code, class, exit) in class_exit_codes() {
            let line = doc
                .lines()
                .find(|l| l.contains(&format!("`{code}`")))
                .unwrap_or_else(|| panic!("docs/EXIT_CODES.md has no line for {code:?}"));
            assert!(
                line.contains(&format!("`{exit}`")) || line.contains(&format!(" {exit} ")),
                "docs/EXIT_CODES.md must pair {code:?} with exit {exit} on the same line: {line:?}"
            );
            assert!(
                line.contains(class),
                "docs/EXIT_CODES.md must state the class {class:?} for {code:?}: {line:?}"
            );
        }
        // Every class and every ladder number is documented.
        for c in FailureClass::ALL {
            assert!(doc.contains(c.as_str()), "docs must document class {c}");
        }
        for n in [0, 10, 20, 30, 40, 50, 60, 75] {
            assert!(doc.contains(&n.to_string()), "docs must document exit {n}");
        }
    }

    /// The documented constants and budgets in `docs/CONCURRENCY.md` and
    /// `docs/PROFILES.md` must match the values in the source, and every
    /// failure code `docs/EXIT_CODES.md` lists as assigned to a failure site
    /// must either be emitted in production code or be marked reserved.
    ///
    /// The docs are read with `include_str!` (relative to `crates/zoder-cli`),
    /// so the assertions run at compile time against the exact tree being
    /// built: if the docs drift from the constants, the build fails.
    #[test]
    fn documented_values_and_emission_sites_match_the_code() {
        // Relative to this source file (crates/zoder-cli/src/failure.rs):
        // ../../../docs/ resolves to the repository docs/ directory.
        let concurrency_doc = include_str!("../../../docs/CONCURRENCY.md");
        let profiles_doc = include_str!("../../../docs/PROFILES.md");
        let exit_codes_doc = include_str!("../../../docs/EXIT_CODES.md");

        // 1. Hosted-route idle-watchdog windows (CONCURRENCY.md table).
        // The source aliases the hosted constants to the self-hosted defaults
        // (600s / 180s in crates/acp-client/src/lib.rs). The table must carry
        // those values in the hosted column and must not claim a shorter pair.
        assert!(
            concurrency_doc.contains("| **600s** | **600s** |"),
            "CONCURRENCY.md idle table must carry 600s for the hosted first_event window"
        );
        assert!(
            concurrency_doc.contains("| **180s** | **180s** |"),
            "CONCURRENCY.md idle table must carry 180s for the hosted between_events window"
        );
        // The stale table carried bare `60s` cells in the hosted column, e.g.
        // `| \`first_event\` | **600s** | 60s |`. Check the exact stale rows so
        // the scan is scoped to the idle-watchdog table and does not
        // false-positive on an unrelated `60s` mention elsewhere in the doc.
        for stale in [
            "| `first_event` | **600s** | 60s |",
            "| `between_events` | **180s** | 60s |",
        ] {
            assert!(
                !concurrency_doc.contains(stale),
                "CONCURRENCY.md idle table still carries a stale hosted 60s row: {stale:?}"
            );
        }

        // 2. `session/cancel` settle budget (PROFILES.md table).
        // reaper::cancel_budget_for returns REAP_CANCEL_BUDGET (5 s) for fleet
        // and 5.75 s (5 s + the 750 ms profile surplus) for standalone.
        let cancel_row = profiles_doc
            .lines()
            .find(|l| l.contains("session/cancel"))
            .expect("PROFILES.md must carry a session/cancel settle-budget row");
        assert!(
            cancel_row.contains("5.75 s"),
            "PROFILES.md must state the standalone settle budget is 5.75 s: {cancel_row:?}"
        );
        assert!(
            cancel_row.contains("5 s"),
            "PROFILES.md must state the fleet settle budget is 5 s: {cancel_row:?}"
        );
        // The budget columns (standalone and fleet) must carry the real values
        // (5.75 s / 5 s), not the legacy `1500 ms` / `750 ms` pair. Reject only
        // pure legacy value cells (`"1500 ms"` / `"750 ms"`); the explanation
        // may legitimately mention the `750 ms` profile surplus.
        for cell in cancel_row.split('|') {
            let trimmed = cell.trim();
            if trimmed == "1500 ms" || trimmed == "750 ms" {
                panic!(
                    "PROFILES.md cancel-budget row must not carry a legacy budget cell: {cancel_row:?} (offending cell: {trimmed:?})"
                );
            }
        }

        // 3. The shared-daemon accessor is consulted in production (PROFILES.md).
        // agentic.rs reads profile_defaults().shared_daemon() for the
        // unconfirmed-cancel abort threshold; terse I/O and update pulling
        // remain hook-only.
        assert!(
            profiles_doc.contains("shared_daemon") && profiles_doc.contains("consulted"),
            "PROFILES.md must say the shared_daemon accessor is consulted"
        );
        assert!(
            profiles_doc.contains("hook-only"),
            "PROFILES.md must say the remaining accessors (terse I/O, update pulling) are hook-only"
        );
        assert!(
            !profiles_doc.contains(
                "not yet consulted by any production path. Accessor hooks for terse I/O, shared"
            ),
            "PROFILES.md must not claim all three accessors are unconsulted"
        );

        // 4. The health-probe constant name (CONCURRENCY.md).
        assert!(
            concurrency_doc.contains("PROBE_PING_TIMEOUT_SECS"),
            "CONCURRENCY.md must name the probe constant PROBE_PING_TIMEOUT_SECS"
        );
        assert!(
            !concurrency_doc.contains("PROBE_PING_TIMEOUT_S`"),
            "CONCURRENCY.md must not cite the stale name PROBE_PING_TIMEOUT_S"
        );

        // 5. Every failure code the doc assigns to a failure site must be either
        //    emitted in production code or marked reserved on that line.
        // worktree_tainted is reserved (no emission site); every other assigned
        // code must have a production emission site outside failure.rs.
        let reserved = ["worktree_tainted"];
        let assigned_codes: &[&str] = &[
            "empty_diff",
            "config",
            "reviewers_unavailable",
            "review_blocked",
            "reviewer_budget_exhausted",
            "no_reviewer_model",
            "policy_violation",
            "cancel_unconfirmed",
            "loop_exhausted",
            "diff_too_large",
            "diff_truncated",
            "engine_unreachable",
            "session_limit",
            "engine_budget_exceeded",
            "usage",
            "worktree_tainted",
        ];
        let src_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        for code in assigned_codes {
            // The failure-site table writes code names in backticks
            // (e.g. `` `worktree_tainted` (reserved) ``); match both the bare
            // and the backtick-wrapped form.
            let quoted = format!("`{code}`");
            let row = exit_codes_doc
                .lines()
                .find(|l| l.starts_with('|') && (l.contains(code) || l.contains(&quoted)))
                .unwrap_or_else(|| {
                    panic!("EXIT_CODES.md failure-site table has no row for {code}")
                });
            let reserved_on_row = reserved.iter().any(|r| r == code)
                && (row.contains("reserved") || row.contains("Reserved"));
            if reserved_on_row {
                continue;
            }
            // Non-reserved: the code must be emitted in production code outside
            // failure.rs (the vocabulary file). Scan the crate sources for a
            // FailureCode reference; a reserved-but-unmarked row is a failure.
            let emitted = walk_src_for_code(&src_dir, code);
            assert!(
                emitted,
                "EXIT_CODES.md assigns {code} to a failure site but production code never emits it; mark it reserved"
            );
        }
    }

    /// Recursively scan `.rs` files under `root` for a `FailureCode::<Name>`
    /// reference, skipping the vocabulary file (`src/failure.rs` relative to
    /// the crate manifest, i.e. this file) but not other `failure.rs` files
    /// that might carry production emission sites.
    ///
    /// Both the walked path and the vocabulary path are canonicalized so the
    /// comparison holds regardless of whether `root` was passed relative or
    /// absolute.
    fn walk_src_for_code(root: &std::path::Path, code: &str) -> bool {
        let vocabulary = std::fs::canonicalize(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/failure.rs"),
        )
        .expect("the vocabulary file failure.rs must exist in this crate");
        // PascalCase the code string: `cancel_unconfirmed` -> `CancelUnconfirmed`.
        let mut variant = String::new();
        for part in code.split('_') {
            let mut chars = part.chars();
            if let Some(first) = chars.next() {
                variant.push(first.to_ascii_uppercase());
            }
            variant.push_str(&chars.collect::<String>());
        }
        let needle = format!("FailureCode::{variant}");
        let mut found = false;
        let mut stack = vec![root.to_path_buf()];
        let mut seen_dirs: Vec<std::path::PathBuf> = Vec::new();
        while let Some(dir) = stack.pop() {
            if !seen_dirs.iter().any(|p| p == &dir) {
                seen_dirs.push(dir.clone());
            } else {
                continue;
            }
            let entries = match std::fs::read_dir(&dir) {
                Ok(e) => e,
                Err(_) => continue,
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                    // Skip only the vocabulary file (src/failure.rs in this
                    // crate); other failure.rs files may emit codes.
                    if let Ok(canon) = std::fs::canonicalize(&path) {
                        if canon == vocabulary {
                            continue;
                        }
                    }
                    if let Ok(content) = std::fs::read_to_string(&path) {
                        if content.contains(&needle) {
                            found = true;
                            break;
                        }
                    }
                }
            }
            if found {
                break;
            }
        }
        found
    }
}
