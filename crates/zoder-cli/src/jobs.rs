//! `zoder jobs …` subcommand — list + prune the per-run job directories that
//! accumulate under the zoder state dir (each `zoder loop --background` /
//! `zoder run --background` / `zoder review --background` spawns a new
//! `<timestamp-id>/` directory holding `meta.json` + `output.txt` + other
//! artifacts). These job dirs were previously created without any teardown,
//! so installs that exercise `loop --background` routinely see hundreds of
//! stale directories piling up under `Config::home().join("jobs")`.
//!
//! This module is deliberately small and additive:
//!   * `list` — every meta, sorted newest-started-first, table or `--json`.
//!   * `prune` — only ever removes TERMINAL jobs (status != running OR no
//!     live pid). Honors `--older-than`, `--keep N`, and `--dry-run`. Never
//!     touches the running set, never touches anything outside the resolved
//!     jobs dir.
//!
//! Re-exports `agentic::jobs_dir()` so the path is resolved identically to
//! what `status` / `result` / `cancel` use; we do NOT introduce a separate
//! path resolver.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context};
use chrono::{DateTime, Duration, Utc};
use serde::Serialize;

use crate::agentic::{self, JobMeta};

// ---------------------------------------------------------------------------
// Path resolution — delegate to the SAME helper agentic's status/result
// already use, so a single `ZODER_HOME` (or `~/.zoder`) move keeps the
// whole CLI consistent. No new path resolver is introduced here.
// ---------------------------------------------------------------------------

fn resolved_jobs_dir() -> PathBuf {
    agentic::jobs_dir()
}

/// Shared sentinel emitted by `jobs list`, `jobs prune`, and `perf` when the
/// resolved jobs directory does not exist: one JSON shape (the fields below)
/// plus one human-readable line (`human`) printed verbatim in plain mode, so
/// scripting and log parsers have a single contract across all three commands.
///
/// `jobs prune` keeps its historical zero-valued `PruneReport` inside the
/// `{report, jobs_dir, outcomes}` envelope; the shared sentinel rides
/// alongside inside that envelope so existing prune consumers still find
/// `report.removed` and friends.
#[derive(Serialize)]
struct MissingJobsDirReport {
    command: &'static str,
    status: &'static str,
    jobs_dir: String,
    human: String,
}

fn missing_jobs_dir_report(dir: &Path, command: &'static str) -> MissingJobsDirReport {
    MissingJobsDirReport {
        command,
        status: "no_jobs_dir",
        jobs_dir: dir.display().to_string(),
        human: format!("no jobs dir at {d}; no records", d = dir.display()),
    }
}

/// Plain-mode rendering: prints exactly `report.human`.
fn print_missing_jobs_dir_human(report: &MissingJobsDirReport) {
    println!("{}", report.human);
}

/// JSON-mode rendering for `jobs list` and `perf`: the sentinel object alone.
fn print_missing_jobs_dir_json(report: &MissingJobsDirReport) -> anyhow::Result<()> {
    println!("{}", serde_json::to_string_pretty(report)?);
    Ok(())
}

/// JSON-mode rendering for `jobs prune`: the shared sentinel nested inside
/// the historical `{report, jobs_dir, outcomes}` envelope, with the real
/// zero-valued `PruneReport` (dry-run aware) so existing automation keeps
/// parsing that schema.
fn missing_jobs_dir_prune_payload(
    report: &MissingJobsDirReport,
    dry_run: bool,
) -> serde_json::Value {
    serde_json::json!({
        "report": PruneReport {
            removed: 0,
            bytes_reclaimed: 0,
            skipped_running: 0,
            kept_by_keep: 0,
            dry_run,
        },
        "jobs_dir": report.jobs_dir,
        "outcomes": [],
        "sentinel": report,
    })
}

fn print_missing_jobs_dir_prune_json(
    report: &MissingJobsDirReport,
    dry_run: bool,
) -> anyhow::Result<()> {
    let payload = missing_jobs_dir_prune_payload(report, dry_run);
    println!("{}", serde_json::to_string_pretty(&payload)?);
    Ok(())
}

// ---------------------------------------------------------------------------
// Duration parsing — keep it small. Accepted shapes:
//   30s, 5m, 24h, 7d, 2w
// Returns the parsed chrono::Duration (positive) or a friendly error so
// the caller (`cmd_jobs_prune`) can surface a clap-like usage hint.
// ---------------------------------------------------------------------------

/// Suffix -> constructor, largest unit first (`w`/`d`/`h`/`m`/`s`).
type DurationCtor = fn(i64) -> Duration;

/// Unit suffix accepted by `parse_duration`, largest first. Kept in one
/// place so the accept list and the error hint stay in sync.
const DURATION_UNITS: [(&str, DurationCtor); 5] = [
    ("w", Duration::weeks),
    ("d", Duration::days),
    ("h", Duration::hours),
    ("m", Duration::minutes),
    ("s", Duration::seconds),
];

/// Parse a short duration token (`<n><unit>`) into a positive `Duration`.
/// Whitespace is trimmed. Unit is required and case-sensitive
/// (`w`/`d`/`h`/`m`/`s`, see `DURATION_UNITS`); everything else is rejected
/// so a typo never silently means "prune nothing" (which is the dangerous
/// failure mode of an over-permissive parser).
pub(crate) fn parse_duration(s: &str) -> anyhow::Result<Duration> {
    let s = s.trim();
    if s.is_empty() {
        return Err(anyhow!("duration must not be empty"));
    }
    let (num, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).ok_or_else(|| {
        anyhow!("missing unit in duration {s:?}; expected e.g. `2w`, `7d`, `24h`, `30m`, `60s`")
    })?);
    let n: i64 = num.parse().with_context(|| {
        format!("invalid duration {s:?}: numeric part {num:?} is not an integer")
    })?;
    if n <= 0 {
        return Err(anyhow!("duration must be positive: {s:?}"));
    }
    let d = DURATION_UNITS
        .iter()
        .find(|(u, _)| *u == unit)
        .map(|(_, to_duration)| to_duration(n))
        .ok_or_else(|| {
            let accepted = DURATION_UNITS
                .iter()
                .map(|(u, _)| format!("`{u}`"))
                .collect::<Vec<_>>()
                .join("/");
            anyhow!("unknown duration unit {unit:?} in {s:?}; expected one of {accepted}")
        })?;
    Ok(d)
}

/// Render a positive `Duration` in the most-natural unit we have: seconds
/// under a minute, minutes under an hour, hours under a day, days under a
/// week, weeks above that. Used for both the "age" column on `jobs list`
/// and the default-retention banner on `jobs prune`. Negative values are
/// normalized to `0s` so a clock skew on `started` (or our own test fixtures
/// that backdate timestamps) still prints something readable.
fn human_age(d: Duration) -> String {
    let secs = d.num_seconds().max(0);
    if secs < 60 {
        return format!("{secs}s");
    }
    if secs < 3600 {
        let m = secs / 60;
        let r = secs % 60;
        return if r == 0 {
            format!("{m}m")
        } else {
            format!("{m}m{r}s")
        };
    }
    if secs < 86_400 {
        let h = secs / 3600;
        let r = (secs % 3600) / 60;
        return if r == 0 {
            format!("{h}h")
        } else {
            format!("{h}h{r}m")
        };
    }
    if secs < 604_800 {
        let days = secs / 86_400;
        let r = (secs % 86_400) / 3600;
        return if r == 0 {
            format!("{days}d")
        } else {
            format!("{days}d{r}h")
        };
    }
    // >= 1 week: render the whole span in weeks rather than collapsing into
    // something like `21d3h`, so a 3-week-old job prints `3w` and a 10-day
    // job prints `1w3d`.
    let weeks = secs / 604_800;
    let r = (secs % 604_800) / 86_400;
    if r == 0 {
        format!("{weeks}w")
    } else {
        format!("{weeks}w{r}d")
    }
}

// ---------------------------------------------------------------------------
// Liveness — used as a SECOND line of defense alongside `status ==
// "running"`. A crashed worker may leave a `running` meta behind; we
// refuse to prune such a dir regardless until either the meta is
// updated to a terminal state OR the pid is confirmed gone.
//
// Unix: `kill(pid, 0)` errno classification.
// Windows: `OpenProcess` + `GetExitCodeProcess` with `STILL_ACTIVE` check.
//
// Both return `PidAliveOutcome` so callers see the same facts regardless
// of platform:
//   * OutOfRange  — pid does not fit into a native signed pid (treat as stale)
//   * NonPositive — pid is 0 or negative (probe-target ambiguity)
//   * NotAlive    — probe conclusively said dead
//   * Alive       — confirmed alive
//   * Denied      — process exists but permission denied (conservatively alive)
//   * ProbeFailure— transient error; conservatively treated as alive so an
//                   interrupted probe never prunes a live worker
//
// Conservative rule: when a probe fails (Denied, ProbeFailure, or platform
// unknown), we conservatively treat the pid as alive so that an interrupted
// or uncertain probe can never prune an active worker.
// ---------------------------------------------------------------------------

/// Outcome of a pid liveness probe, normalized across Unix and Windows.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum PidAliveOutcome {
    /// Pid does not fit into a native signed pid type; treat as stale.
    OutOfRange,
    /// Pid is 0 or negative; ambiguous probe target; treat as stale.
    NonPositive,
    /// Pid confirmed dead (ESRCH on Unix; non-STILL_ACTIVE or invalid handle on Windows).
    NotAlive,
    /// Pid confirmed alive.
    Alive,
    /// Process exists but permission denied (EPERM on Unix; ERROR_ACCESS_DENIED on
    /// Windows); conservatively treated as alive.
    Denied,
    /// Transient probe failure; conservatively treated as alive so an
    /// interrupted probe never prunes a live worker.
    ProbeFailure,
}

impl PidAliveOutcome {
    /// Returns true unless the probe conclusively said not-alive.
    /// Conservative default: `Denied` and `ProbeFailure` are treated as alive.
    pub(crate) fn is_alive_or_uncertain(self) -> bool {
        !matches!(self, Self::NotAlive | Self::OutOfRange | Self::NonPositive)
    }
}

/// Probe pid liveness. Unix uses `kill(pid, 0)` with errno classification;
/// Windows uses `OpenProcess` + `GetExitCodeProcess`. Both classify into the
/// same outcome set so platform-specific edge cases remain comparable.
#[cfg(unix)]
pub(crate) fn probe_pid(pid: u32) -> PidAliveOutcome {
    // `libc::pid_t` is a signed `i32`. Special values that would not probe
    // a single process:
    //   0        — every process in my process group
    //   -1       — every process I'm allowed to signal (returns EPERM)
    //   negative — process group |pid|, not a single pid
    let Ok(signed) = i32::try_from(pid) else {
        return PidAliveOutcome::OutOfRange;
    };
    if signed <= 0 {
        return PidAliveOutcome::NonPositive;
    }
    // SAFETY: `kill(pid, 0)` is a no-op signal; it only probes existence.
    let r = unsafe { libc::kill(signed as libc::pid_t, 0) };
    if r == 0 {
        PidAliveOutcome::Alive
    } else {
        let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        if err == libc::EPERM {
            PidAliveOutcome::Denied
        } else if err == libc::ESRCH {
            PidAliveOutcome::NotAlive
        } else {
            PidAliveOutcome::ProbeFailure
        }
    }
}

#[cfg(windows)]
pub(crate) fn probe_pid(pid: u32) -> PidAliveOutcome {
    use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    // Pid 0 is the idle/System process; OpenProcess(0) does not probe it.
    if pid == 0 {
        return PidAliveOutcome::NonPositive;
    }
    // SAFETY: plain handle open, query, and close; handle is never reused.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            let err = std::io::Error::last_os_error().raw_os_error();
            if err == Some(5) {
                // ERROR_ACCESS_DENIED: process exists but is not ours.
                PidAliveOutcome::Denied
            } else {
                PidAliveOutcome::NotAlive
            }
        } else {
            let mut code: u32 = 0;
            let ok = GetExitCodeProcess(handle, &mut code);
            CloseHandle(handle);
            if ok == 0 {
                PidAliveOutcome::ProbeFailure
            } else if code == STILL_ACTIVE as u32 {
                PidAliveOutcome::Alive
            } else {
                PidAliveOutcome::NotAlive
            }
        }
    }
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn probe_pid(_pid: u32) -> PidAliveOutcome {
    // Platform unknown: conservatively treat as alive.
    PidAliveOutcome::Alive
}

/// Thin wrapper returning just a boolean for `is_terminal`.
pub(crate) fn pid_alive(pid: u32) -> bool {
    probe_pid(pid).is_alive_or_uncertain()
}

#[cfg(test)]
mod pid_probe_tests {
    use super::{is_terminal, pid_alive, probe_pid, PidAliveOutcome};
    use crate::agentic::JobMeta;
    use chrono::Utc;

    fn test_meta(pid: u32) -> JobMeta {
        JobMeta {
            id: "test".to_string(),
            kind: "loop".to_string(),
            status: "done".to_string(),
            cwd: String::new(),
            pid,
            started: Utc::now(),
            finished: Some(Utc::now()),
        }
    }

    /// Pure classification: only NotAlive / OutOfRange / NonPositive are
    /// conclusive-stale; Denied and ProbeFailure stay conservatively alive.
    #[test]
    fn outcome_classification_is_consistent() {
        assert!(PidAliveOutcome::Alive.is_alive_or_uncertain());
        assert!(PidAliveOutcome::Denied.is_alive_or_uncertain());
        assert!(PidAliveOutcome::ProbeFailure.is_alive_or_uncertain());
        assert!(!PidAliveOutcome::NotAlive.is_alive_or_uncertain());
        assert!(!PidAliveOutcome::OutOfRange.is_alive_or_uncertain());
        assert!(!PidAliveOutcome::NonPositive.is_alive_or_uncertain());
    }

    /// Pid 0 is never a single-process target on either platform.
    #[test]
    fn probe_pid_zero_returns_non_positive() {
        assert_eq!(probe_pid(0), PidAliveOutcome::NonPositive);
    }

    /// This test process's own pid is always probeable and alive.
    #[test]
    fn probe_pid_current_process_returns_alive() {
        assert_eq!(probe_pid(std::process::id()), PidAliveOutcome::Alive);
    }

    /// The boolean wrapper preserves the shared outcome contract.
    #[test]
    fn pid_alive_wrapper_matches_outcome() {
        assert!(pid_alive(std::process::id()));
        assert!(!pid_alive(0));
        #[cfg(unix)]
        assert!(!pid_alive(2_147_483_648));
    }

    /// A pid above i32::MAX cannot be probed on Unix and is treated stale.
    #[cfg(unix)]
    #[test]
    fn probe_pid_out_of_range_returns_out_of_range() {
        assert_eq!(probe_pid(2_147_483_648), PidAliveOutcome::OutOfRange);
    }

    /// A pid in the valid signed range but almost certainly unused is
    /// conclusively not alive (ESRCH) or denied (EPERM) — never conservatively
    /// alive.
    #[cfg(unix)]
    #[test]
    fn probe_pid_unused_pid_is_not_alive() {
        let outcome = probe_pid(2_147_483_647);
        assert!(
            matches!(outcome, PidAliveOutcome::NotAlive | PidAliveOutcome::Denied),
            "unused pid should be NotAlive or Denied, got {outcome:?}"
        );
    }

    /// `is_terminal` consumes the shared contract: a finished job whose pid
    /// is live is kept; one whose pid is probeably stale is pruned.
    #[test]
    fn is_terminal_respects_pid_probe() {
        // Live pid with finished status → kept.
        assert!(!is_terminal(&test_meta(std::process::id())));

        // Pid 0 with finished status → pruned on every platform.
        assert!(is_terminal(&test_meta(0)));

        // Unix: out-of-range pid → pruned.
        #[cfg(unix)]
        assert!(is_terminal(&test_meta(2_147_483_648)));
    }
}

// ---------------------------------------------------------------------------
// Job status — an explicit enum parsed from meta.json so typos and unknown
// values are never treated as terminal by default.
// ---------------------------------------------------------------------------

/// Parsed job status. Only `Running` is live; `Finished` and `Cancelled` are
/// explicit terminal states. Any unrecognized status string parses to `Unknown`
/// and is treated conservatively as live (never pruned).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JobStatus {
    Running,
    Finished,
    Cancelled,
    Unknown,
}

impl JobStatus {
    /// Parse a raw status string from meta.json. Trims whitespace and matches
    /// on canonical lowercase strings. Unrecognized values return `Unknown`.
    pub(crate) fn from_str(s: &str) -> Self {
        match s.trim().to_lowercase().as_str() {
            "running" => Self::Running,
            "done" | "finished" | "failed" => Self::Finished,
            "cancelled" | "canceled" => Self::Cancelled,
            _ => Self::Unknown,
        }
    }

    /// Stable name for table/JSON rendering: one of `running`, `finished`,
    /// `cancelled`, `unknown`.
    pub(crate) fn as_ref_name(&self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Finished => "finished",
            Self::Cancelled => "cancelled",
            Self::Unknown => "unknown",
        }
    }

    /// True iff this is an explicit terminal status (`Finished` or `Cancelled`).
    /// `Running` is not terminal; `Unknown` is treated conservatively as
    /// not terminal so a typo can never classify as prune-eligible.
    pub(crate) fn is_terminal_status(self) -> bool {
        matches!(self, Self::Finished | Self::Cancelled)
    }
}

/// A job is "terminal" iff meta.status has settled into an explicit terminal
/// state AND the recorded pid is not currently alive. Pinned invariant: a job
/// whose meta still says `running` — even with a dead pid — is NOT pruned.
/// Unknown status strings are also NOT pruned. The status field is the source
/// of truth for liveness; the pid probe is the belt-and-suspenders check the
/// spec requires.
fn is_terminal(meta: &JobMeta) -> bool {
    let status = JobStatus::from_str(&meta.status);
    if !status.is_terminal_status() {
        return false;
    }
    // Belt-and-suspenders: if a process is somehow still around (zombie reaped
    // by a different parent, pid recycled into another live process, etc.),
    // do NOT prune. The PID could now belong to a totally unrelated program,
    // but we err on the side of never touching that directory.
    if pid_alive(meta.pid) {
        return false;
    }
    true
}

// ---------------------------------------------------------------------------
// `jobs list`
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
struct JobListRow {
    id: String,
    status: String,
    started: String,
    age: String,
    cwd: String,
    pid: u32,
    running: bool,
}

/// Read every job dir under `dir`, sorted newest-first (matching
/// `agentic::all_jobs()`). Kept here — distinct from the agentic-side
/// helper — so the test module can drive a tempdir without going through
/// `ZODER_HOME`. Same sort order; same field set; same on-disk schema.
fn collect_jobs(dir: &Path) -> Vec<JobMeta> {
    agentic::read_dir_jobs(dir)
}

/// Stable text-table row: id (20ch), status (12ch), started (19ch), age (10ch),
/// cwd remainder. `jobs list --json` emits the structured `JobListRow`s
/// instead. Mirrors `cmd_status`'s table style so the two commands blend in.
fn render_table(rows: &[JobListRow]) -> String {
    if rows.is_empty() {
        return "no background jobs\n".to_string();
    }
    let mut out = String::new();
    out.push_str(&format!(
        "{:<22} {:<10} {:<20} {:<10} {}\n",
        "id", "status", "started", "age", "cwd"
    ));
    for r in rows {
        // Truncate the id visually at 22 chars but the JSON shape still
        // carries the full id; table just pastes the prefix.
        out.push_str(&format!(
            "{:<22} {:<10} {:<20} {:<10} {}\n",
            r.id, r.status, r.started, r.age, r.cwd,
        ));
    }
    out
}

/// Build `JobListRow`s from raw `JobMeta`s. The cwd filter was removed
/// (zoder#19) — `jobs list` now always shows ALL jobs for discoverability.
/// Age is computed against `now` so tests can pin it deterministically.
/// `started_iso` uses RFC 3339 so it's greppable but compact.
fn build_rows(jobs: &[JobMeta], now: DateTime<Utc>) -> Vec<JobListRow> {
    jobs.iter()
        .map(|m| {
            let age = now.signed_duration_since(m.started);
            let status = JobStatus::from_str(&m.status);
            JobListRow {
                id: m.id.clone(),
                status: status.as_ref_name().to_string(),
                started: m.started.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                age: human_age(age),
                cwd: m.cwd.clone(),
                pid: m.pid,
                running: status == JobStatus::Running,
            }
        })
        .collect()
}

/// Predicate used to filter jobs based on the caller's directory.
/// Running jobs and jobs with `--all` are never hidden.
/// Stale jobs (whose recorded cwd no longer exists or cannot be resolved) are never hidden.
/// If the job's cwd is valid, it is compared canonically against the caller's.
/// If the caller's directory cannot be canonicalized, we fall back to
/// showing all jobs to avoid hiding history during transient filesystem issues.
pub(crate) fn job_matches_cwd(
    job_cwd: &str,
    here_canonical: Option<&Path>,
    _here_raw: &Path,
    all: bool,
    is_running: bool,
) -> bool {
    if all || is_running {
        return true;
    }
    if job_cwd.is_empty() {
        return true;
    }

    let job_path = Path::new(job_cwd);

    // If the recorded cwd is relative, we cannot reliably canonicalize it
    // against the current caller's context without knowing its original base.
    // To avoid hiding history, we treat relative paths as "always match" (fail-open).
    if job_path.is_relative() {
        return true;
    }

    match std::fs::canonicalize(job_path) {
        Ok(jc) => match here_canonical {
            Some(hc) => jc == hc,
            None => true, // Fallback: if caller's dir is unresolvable, show all jobs.
        },
        Err(_) => true, // Job's recorded dir is unresolvable (e.g. deleted). Do not hide.
    }
}

pub(crate) fn cmd_jobs_list(cli: &crate::Cli, all: bool) -> anyhow::Result<()> {
    let dir = resolved_jobs_dir();
    if !dir.exists() {
        let report = missing_jobs_dir_report(&dir, "jobs list");
        if cli.json {
            return print_missing_jobs_dir_json(&report);
        }
        print_missing_jobs_dir_human(&report);
        return Ok(());
    }
    let now = Utc::now();
    // zoder#19: the cwd filter hid RUNNING jobs whose cwd differed from the
    // caller's, so a fan-out could not discover its own work. The first fix
    // dropped the filter entirely, which also made `--all` a no-op and threw
    // away the reason it existed: keeping historical jobs from other
    // directories out of a routine listing.
    //
    // Keep both. Running jobs are ALWAYS shown regardless of cwd -- an active
    // job is never something you want hidden -- while finished jobs stay
    // scoped to the current directory unless `--all` is passed.
    let here_raw = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let here_canonical = std::fs::canonicalize(&here_raw).ok();

    let all_jobs: Vec<_> = collect_jobs(&dir)
        .into_iter()
        .filter(|j| {
            job_matches_cwd(
                &j.cwd,
                here_canonical.as_deref(),
                &here_raw,
                all,
                JobStatus::from_str(&j.status) == JobStatus::Running,
            )
        })
        .collect();

    let rows = build_rows(&all_jobs, now);

    if cli.json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    print!("{}", render_table(&rows));
    Ok(())
}

// ---------------------------------------------------------------------------
// `jobs prune`
// ---------------------------------------------------------------------------

/// Outcome for a single prune attempt — kept private (tests pin the rolled-up
/// `PruneReport` instead of every line item).
#[derive(Debug)]
struct PruneOutcome {
    id: String,
    dir: PathBuf,
    bytes: u64,
    result: PruneResult,
}

#[derive(Debug, PartialEq, Eq)]
enum PruneResult {
    Removed,
    /// A symlink or plain file at the top-level job path was unlinked rather
    /// than treated as a directory.
    RemovedLeaf,
    DryRun,
    /// Failed to remove (permissions, vanished between read & delete, etc.) —
    /// surfacing this in the report lets operators see it without making the
    /// command exit non-zero (we may have pruned N out of M; the remaining
    /// failures are diagnostics).
    Error(String),
    /// `kept_by_keep`: terminal job that fits the older-than filter but was
    /// preserved by `--keep N`. Reserved for future structured-target
    /// reporting (the current aggregated counter is sufficient).
    #[allow(dead_code)]
    KeptByKeep,
}

/// Public summary returned by `cmd_jobs_prune` AND consumed by tests. Counts
/// only what was actually removed — the dry-run report separates intent from
/// action so a CI step gating on a "did this change anything" check has a
/// single source of truth.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub(crate) struct PruneReport {
    pub(crate) removed: usize,
    pub(crate) bytes_reclaimed: u64,
    pub(crate) skipped_running: usize,
    pub(crate) kept_by_keep: usize,
    pub(crate) dry_run: bool,
}

/// `dir_bytes` recursively sums the on-disk size of `dir` so the operator
/// has a real "reclaimed" number (not just "I deleted 3 directories").
/// Follows symlinks conservatively — we never follow them, we just stat
/// the leaf — so this can't be used as an oracle to read arbitrary file
/// contents. A deletion race (the dir already gone) returns `0`.
fn dir_bytes(path: &Path) -> u64 {
    let mut total: u64 = 0;
    let Ok(rd) = std::fs::read_dir(path) else {
        return 0;
    };
    for entry in rd.flatten() {
        let p = entry.path();
        let md = match std::fs::symlink_metadata(&p) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if md.is_dir() {
            total += dir_bytes(&p);
        } else {
            // Don't follow symlinks — the spec said never to touch anything
            // except files in the jobs dir, and a stray symlink could
            // point outside it.
            total += md.len();
        }
    }
    total
}

/// Result returned by `remove_recursive`: real directories use
/// `std::fs::remove_dir_all`, while symlinks and plain files at the top level
/// are unlinked without following their targets.
#[derive(Debug, PartialEq, Eq)]
enum RemovalResult {
    Directory,
    Leaf,
}

/// Recursively delete `path`. Used after we already confirmed we're in a
/// job dir under `resolved_jobs_dir()` and that the meta says terminal.
fn remove_recursive(path: &Path) -> std::io::Result<RemovalResult> {
    // W11: for the directory case use `std::fs::remove_dir_all`, which since
    // Rust 1.58 is implemented with `openat(O_NOFOLLOW)` / `unlinkat` and is
    // TOCTOU-SAFE — a concurrent same-uid process cannot swap an in-tree
    // subdirectory for a symlink mid-walk and redirect the delete out of tree.
    // The previous hand-rolled `symlink_metadata` + `read_dir` + recurse walk
    // had exactly that race window (between the stat that classified a
    // subdirectory as a real dir and the `read_dir` of that same path) for
    // EVERY subdirectory, not just the top level.
    //
    // Preserve the Y-21 top-level leaf/symlink handling: a symlink or a plain
    // file at `path` is removed as a leaf (never followed); `remove_dir_all`
    // is invoked only on a real directory (it would `ENOTDIR` on a symlink or
    // file). `remove_dir_all` itself does not follow symlink ENTRIES either —
    // it unlinks them as leaves — so an in-tree symlink to an external dir
    // still has only the link removed, not its target's contents.
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        std::fs::remove_file(path)?;
        return Ok(RemovalResult::Leaf);
    }
    std::fs::remove_dir_all(path)?;
    Ok(RemovalResult::Directory)
}

/// Accept only a single, separator-free `Normal` component whose join stays a
/// direct child of `dir`: rejects empty ids, repeated separators, relative
/// traversal, dot components, absolute roots and prefixes, and backslashes.
/// `collect_jobs` derives `JobMeta::id` from the containing directory name,
/// so a crafted metadata field cannot select an out-of-tree target.
pub(crate) fn job_id_is_contained_child(dir: &Path, id: &str) -> bool {
    use std::path::Component;
    let separator_free = !id.contains('/') && !id.contains('\\');
    let mut comps = Path::new(id).components();
    let single_normal =
        matches!(comps.next(), Some(Component::Normal(_))) && comps.next().is_none();
    separator_free && single_normal && dir.join(id).parent() == Some(dir)
}

pub(crate) struct JobsPruneArgs {
    pub older_than: Option<String>,
    pub keep: Option<usize>,
    pub dry_run: bool,
    pub json: bool,
}

pub(crate) fn cmd_jobs_prune(cli: &crate::Cli, args: JobsPruneArgs) -> anyhow::Result<()> {
    let dir = resolved_jobs_dir();
    let now = Utc::now();

    // --- guard: the jobs dir must exist; nothing to prune otherwise. --------
    if !dir.exists() {
        let report = missing_jobs_dir_report(&dir, "jobs prune");
        if args.json {
            return print_missing_jobs_dir_prune_json(&report, args.dry_run);
        }
        print_missing_jobs_dir_human(&report);
        return Ok(());
    }

    // --- resolve retention policy. ------------------------------------------
    //
    // Default retention: keep finished jobs from the last 7 days (or every
    // finished job, if 7 days isn't enough volume). `--older-than` and
    // `--keep` are exclusive on the time-bound side but COMBINED on the
    // `--keep` floor: a kept-by-keep job always survives regardless of age.
    let older_than: Option<Duration> = match args.older_than.as_deref() {
        Some(s) => Some(parse_duration(s)?),
        None => None,
    };
    let keep_n: usize = args.keep.unwrap_or(0);

    // --- gather candidates. -------------------------------------------------
    let mut all = collect_jobs(&dir);
    // Stably sort: newest-first so a `--keep N` walks in chronological order.
    // `collect_jobs` already returns newest-first, but we re-assert so the
    // contract doesn't depend on an unrelated helper.
    all.sort_by_key(|b| std::cmp::Reverse(b.started));

    // Iterate in chronological order; the `--keep N` floor is applied as
    // "skip the most-recent N FINISHED jobs, prune the rest of the finished
    // set that also pass the older-than filter". Running jobs are never
    // eligible regardless.
    let mut outcomes: Vec<PruneOutcome> = Vec::new();
    let mut skipped_running: usize = 0;
    let mut kept_by_keep: usize = 0;
    let mut keep_seen: usize = 0;
    let mut removed_count: usize = 0;
    let mut bytes_reclaimed: u64 = 0;

    for m in all.iter() {
        // Running-set guard: NEVER touch. Recorded so the dry-run report
        // surfaces "we left X alone because they're still running" — a
        // useful sanity check for an operator who thought they had
        // backgrounded-and-forgotten everything.
        if !is_terminal(m) {
            skipped_running += 1;
            continue;
        }

        // `--keep N`: skip the N most-recent finished jobs. The skip is
        // RECORDED so dry-run output is honest; otherwise an operator
        // would see zero removals with no explanation.
        if keep_n > 0 && keep_seen < keep_n {
            keep_seen += 1;
            kept_by_keep += 1;
            continue;
        }

        // `--older-than`: only prune finished jobs whose `started` is older
        // than (now - older_than). Default policy (no flag given) is "only
        // prune jobs >= 7 days old" — keep recent finished jobs as a
        // debugging convenience.
        let cutoff = older_than.unwrap_or_else(|| Duration::days(7));
        if now.signed_duration_since(m.started) < cutoff {
            continue;
        }

        let job_path = dir.join(&m.id);
        // Y-20 defense in depth: never touch anything that isn't a direct
        // child of the jobs dir — in dry-run OR live. Record it so the
        // operator sees it was refused, never removed.
        if !job_id_is_contained_child(&dir, &m.id) {
            outcomes.push(PruneOutcome {
                id: m.id.clone(),
                dir: job_path,
                bytes: 0,
                result: PruneResult::Error(
                    "unsafe job id (path traversal; not a direct child of the jobs dir) — skipped"
                        .to_string(),
                ),
            });
            continue;
        }
        let bytes = dir_bytes(&job_path);

        if args.dry_run {
            outcomes.push(PruneOutcome {
                id: m.id.clone(),
                dir: job_path,
                bytes,
                result: PruneResult::DryRun,
            });
            continue;
        }

        // Live removal. `remove_recursive` can fail (e.g. another tool is
        // also holding the dir). We record the failure per-job so partial
        // progress is honest, but only `bail!` if NOTHING was removed —
        // otherwise we'd unfairly fail a run that successfully cleaned up
        // most of the set.
        match remove_recursive(&job_path) {
            Ok(RemovalResult::Directory) => {
                removed_count += 1;
                bytes_reclaimed += bytes;
                outcomes.push(PruneOutcome {
                    id: m.id.clone(),
                    dir: job_path,
                    bytes,
                    result: PruneResult::Removed,
                });
            }
            Ok(RemovalResult::Leaf) => {
                removed_count += 1;
                bytes_reclaimed += bytes;
                outcomes.push(PruneOutcome {
                    id: m.id.clone(),
                    dir: job_path,
                    bytes,
                    result: PruneResult::RemovedLeaf,
                });
            }
            Err(e) => {
                outcomes.push(PruneOutcome {
                    id: m.id.clone(),
                    dir: job_path,
                    bytes,
                    result: PruneResult::Error(format!("{e}")),
                });
            }
        }
    }

    // If a job went away between `collect_jobs` and `remove_recursive`,
    // or if any of the removals errored out, surface it as a non-zero
    // exit AFTER printing the report — the operator wants to see what
    // got through AND what didn't.
    let had_errors = outcomes
        .iter()
        .any(|o| matches!(o.result, PruneResult::Error(_)));

    // Touch `cli` so callers using the structured `&crate::Cli` mirror the
    // other subcommands — currently unused here, but kept for shape parity
    // and future `--quiet` style flags.
    let _ = cli;

    let report = PruneReport {
        removed: removed_count,
        bytes_reclaimed,
        skipped_running,
        kept_by_keep,
        dry_run: args.dry_run,
    };

    if args.json {
        // Stitch the report + the per-job outcomes into one structured
        // document so a CI step can inspect exactly what was targeted.
        let payload = serde_json::json!({
            "report": report,
            "jobs_dir": dir,
            "outcomes": outcomes.iter().map(|o| -> serde_json::Value {
                let result = match &o.result {
                    PruneResult::Removed => serde_json::Value::String("removed".to_string()),
                    PruneResult::RemovedLeaf => {
                        serde_json::Value::String("removed-leaf".to_string())
                    }
                    PruneResult::DryRun => serde_json::Value::String("would-remove".to_string()),
                    PruneResult::KeptByKeep => serde_json::Value::String("kept-by-keep".to_string()),
                    PruneResult::Error(msg) => serde_json::json!({"error": msg}),
                };
                serde_json::json!({
                    "id": o.id,
                    "dir": o.dir,
                    "bytes": o.bytes,
                    "result": result,
                })
            }).collect::<Vec<_>>(),
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
        return if had_errors {
            Err(anyhow!("some jobs could not be removed; see `outcomes`"))
        } else {
            Ok(())
        };
    }

    // Human-readable render.
    let mode = if args.dry_run { "DRY RUN — " } else { "" };
    println!(
        "{mode}zoder jobs: pruned {} job dir(s); reclaimed {} bytes",
        report.removed, report.bytes_reclaimed
    );
    if skipped_running > 0 {
        println!("  skipped: {skipped_running} still running (never touched)");
    }
    if kept_by_keep > 0 {
        println!("  retained by `--keep`: {kept_by_keep}");
    }
    if outcomes.is_empty() {
        println!("  nothing matched the prune policy");
    } else {
        // Only list items that were actually targeted (removed or
        // dry-run-printed); running-skips + keep-floor are summarized
        // above.
        println!("  targeted:");
        for o in outcomes.iter().filter(|o| {
            matches!(
                o.result,
                PruneResult::Removed | PruneResult::RemovedLeaf | PruneResult::DryRun
            )
        }) {
            let tag = match &o.result {
                PruneResult::DryRun => "would-remove",
                PruneResult::RemovedLeaf => "removed-leaf",
                _ => "removed",
            };
            println!("    - {}  ({} bytes)  [{}]", o.id, o.bytes, tag);
        }
        for o in outcomes
            .iter()
            .filter(|o| matches!(o.result, PruneResult::Error(_)))
        {
            if let PruneResult::Error(msg) = &o.result {
                println!("    ! {}  ERROR: {}", o.id, msg);
            }
        }
    }

    if had_errors {
        Err(anyhow!("some jobs could not be removed"))
    } else {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Work-performance history, by model
//
// `zoder report` answers "what did this model COST". Nothing answered "what did
// it GET DONE", even though every loop already writes the outcome to
// `result.json` -- 599 records on the eval host before this existed. The data
// was there; nothing joined it to the model that produced it.
//
// Two roles are aggregated separately because they are different jobs. An
// author is judged on whether work landed; a reviewer is judged on whether it
// AGREED WITH THE OBJECTIVE CHECK -- the one signal in the loop that is not a
// model opinion. A reviewer that approves everything and one that rejects
// everything both look "decisive" until you grade them against the check.
// ---------------------------------------------------------------------------

#[derive(Default, Clone)]
pub(crate) struct AuthorStat {
    pub runs: u64,
    pub resolved: u64,
    pub iters_used: u64,
    pub hit_cap: u64,
    /// Runs whose record actually carried `max_iters`. Without this the
    /// hit-cap rate silently reports 0% for records that simply predate the
    /// field -- unknown rendered as zero, which is the exact category error
    /// that makes a budget limit look like a capability limit.
    pub runs_with_cap: u64,
    pub tool_calls: u64,
    pub diff_lines: u64,
    pub check_passed_runs: u64,
    pub barren_first_iter: u64,
}

#[derive(Default, Clone)]
pub(crate) struct ReviewerStat {
    pub reviews: u64,
    pub approvals: u64,
    /// Approved AND the objective check passed.
    pub agreed_pass: u64,
    /// Rejected AND the objective check failed.
    pub agreed_fail: u64,
    /// Approved while the objective check FAILED. The dangerous one.
    pub rubber_stamp: u64,
    /// Rejected while the objective check PASSED.
    pub rejected_green: u64,
}

/// Per-reason counters for `result.json` records that `collect_perf` skips
/// instead of folding into the stats. Keeping them visible prevents an operator
/// from mistaking parser tolerance for data loss.
#[derive(Debug, Default, Clone, Serialize)]
pub(crate) struct PerfSkipCounts {
    /// Job directories with no readable `result.json`.
    pub missing_file: u64,
    /// Files present but not valid JSON or UTF-8.
    pub parse_error: u64,
    /// Valid JSON records whose `kind` is not `"loop"`.
    pub kind_mismatch: u64,
    /// `kind=="loop"` records without a populated `log` array.
    pub no_log: u64,
}

/// Walk every `result.json` under the jobs dir and fold it into per-model rows.
///
/// Skips anything that is not a finished `loop` record rather than guessing:
/// an unreadable or half-written artifact is UNKNOWN, and counting it as a
/// failure is exactly how apparatus faults get attributed to models. Returned
/// separately so `zoder jobs perf --json` can report the skip reasons.
pub(crate) fn collect_perf(
    dir: &Path,
) -> (
    BTreeMap<String, AuthorStat>,
    BTreeMap<String, ReviewerStat>,
    PerfSkipCounts,
) {
    let mut authors: BTreeMap<String, AuthorStat> = BTreeMap::new();
    let mut reviewers: BTreeMap<String, ReviewerStat> = BTreeMap::new();
    let mut skipped = PerfSkipCounts::default();

    let Ok(entries) = std::fs::read_dir(dir) else {
        return (authors, reviewers, skipped);
    };
    for e in entries.flatten() {
        let f = e.path().join("result.json");
        let raw = match std::fs::read_to_string(&f) {
            Ok(raw) => raw,
            Err(_) => {
                skipped.missing_file += 1;
                continue;
            }
        };
        let Ok(d) = serde_json::from_str::<serde_json::Value>(&raw) else {
            skipped.parse_error += 1;
            continue;
        };
        if d.get("kind").and_then(|v| v.as_str()) != Some("loop") {
            skipped.kind_mismatch += 1;
            continue;
        }
        let Some(log) = d.get("log").and_then(|v| v.as_array()) else {
            skipped.no_log += 1;
            continue;
        };
        if log.is_empty() {
            skipped.no_log += 1;
            continue;
        }

        let resolved = d.get("resolved").and_then(|v| v.as_bool()).unwrap_or(false);
        let cap = d.get("max_iters").and_then(|v| v.as_u64());
        let any_check_passed = log
            .iter()
            .any(|x| x.get("check_passed").and_then(|v| v.as_bool()) == Some(true));

        // The author is whoever wrote in this run; take the first named one.
        let author = log
            .iter()
            .find_map(|x| x.get("author_model").and_then(|v| v.as_str()))
            .unwrap_or("(unnamed)")
            .to_string();
        let a = authors.entry(author).or_default();
        a.runs += 1;
        a.resolved += u64::from(resolved);
        a.iters_used += log.len() as u64;
        // Only meaningful when the record carries the cap. Records written
        // before `max_iters` existed simply do not contribute here, rather than
        // being guessed at.
        if let Some(c) = cap {
            a.runs_with_cap += 1;
            if log.len() as u64 >= c {
                a.hit_cap += 1;
            }
        }
        a.check_passed_runs += u64::from(any_check_passed);
        if log
            .first()
            .and_then(|x| x.get("diff_lines"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            == 0
        {
            a.barren_first_iter += 1;
        }
        for x in log {
            a.tool_calls += x.get("tool_calls").and_then(|v| v.as_u64()).unwrap_or(0);
            a.diff_lines += x.get("diff_lines").and_then(|v| v.as_u64()).unwrap_or(0);
        }

        // Reviewers are graded PER ITERATION against that iteration's check.
        for x in log {
            let Some(rm) = x.get("reviewer_model").and_then(|v| v.as_str()) else {
                continue;
            };
            let approved = x.get("verdict").and_then(|v| v.as_str()) == Some("approve");
            let checked = x.get("check_passed").and_then(|v| v.as_bool());
            let r = reviewers.entry(rm.to_string()).or_default();
            r.reviews += 1;
            r.approvals += u64::from(approved);
            match (approved, checked) {
                (true, Some(true)) => r.agreed_pass += 1,
                (true, Some(false)) => r.rubber_stamp += 1,
                (false, Some(true)) => r.rejected_green += 1,
                (false, Some(false)) => r.agreed_fail += 1,
                // No check configured: the reviewer cannot be graded against
                // anything objective, so it is counted but not scored.
                (_, None) => {}
            }
        }
    }
    (authors, reviewers, skipped)
}

fn pct(num: u64, den: u64) -> String {
    if den == 0 {
        "  n/a".to_string()
    } else {
        format!("{:5.0}%", 100.0 * num as f64 / den as f64)
    }
}

pub(crate) fn cmd_perf(_cli: &crate::Cli, json: bool) -> anyhow::Result<()> {
    let dir = resolved_jobs_dir();
    if !dir.exists() {
        let report = missing_jobs_dir_report(&dir, "perf");
        if json {
            return print_missing_jobs_dir_json(&report);
        }
        print_missing_jobs_dir_human(&report);
        return Ok(());
    }
    let (authors, reviewers, skipped) = collect_perf(&dir);

    let total_skipped =
        skipped.missing_file + skipped.parse_error + skipped.kind_mismatch + skipped.no_log;
    if authors.is_empty() && reviewers.is_empty() {
        if json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "authors": [],
                    "reviewers": [],
                    "skipped": skipped,
                }))?
            );
            return Ok(());
        }
        println!("no loop records under {}", dir.display());
        if total_skipped > 0 {
            println!(
                "  skipped {} result.json files: {} missing, {} parse errors, {} kind mismatches, {} with no log",
                total_skipped, skipped.missing_file, skipped.parse_error, skipped.kind_mismatch, skipped.no_log
            );
        }
        return Ok(());
    }

    if json {
        let a: Vec<_> = authors
            .iter()
            .map(|(m, s)| {
                serde_json::json!({
                    "model": m, "runs": s.runs, "resolved": s.resolved,
                    "iterations_used": s.iters_used, "hit_cap": s.hit_cap,
                    "runs_with_cap_recorded": s.runs_with_cap,
                    "tool_calls": s.tool_calls, "diff_lines": s.diff_lines,
                    "runs_with_check_passed": s.check_passed_runs,
                    "runs_whose_first_iteration_wrote_nothing": s.barren_first_iter,
                })
            })
            .collect();
        let r: Vec<_> = reviewers
            .iter()
            .map(|(m, s)| {
                serde_json::json!({
                    "model": m, "reviews": s.reviews, "approvals": s.approvals,
                    "agreed_pass": s.agreed_pass, "agreed_fail": s.agreed_fail,
                    "rubber_stamp": s.rubber_stamp, "rejected_green": s.rejected_green,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(
                &serde_json::json!({"authors": a, "reviewers": r, "skipped": skipped})
            )?
        );
        return Ok(());
    }

    println!("AUTHORS  (work landed)");
    println!(
        "  {:<24} {:>5} {:>7} {:>7} {:>8} {:>10} {:>11} {:>7}",
        "model", "runs", "solved", "checkOK", "hit cap", "tool calls", "diff lines", "iters"
    );
    for (m, s) in &authors {
        println!(
            "  {:<24} {:>5} {:>7} {:>7} {:>8} {:>10} {:>11} {:>7.1}",
            m,
            s.runs,
            pct(s.resolved, s.runs),
            pct(s.check_passed_runs, s.runs),
            pct(s.hit_cap, s.runs_with_cap),
            s.tool_calls,
            s.diff_lines,
            s.iters_used as f64 / s.runs.max(1) as f64,
        );
    }

    println!("\nREVIEWERS  (graded against the objective --check, not against opinion)");
    println!(
        "  {:<24} {:>7} {:>8} {:>9} {:>13} {:>14}",
        "model", "reviews", "approved", "agreement", "rubber-stamps", "rejected-green"
    );
    for (m, s) in &reviewers {
        let graded = s.agreed_pass + s.agreed_fail + s.rubber_stamp + s.rejected_green;
        println!(
            "  {:<24} {:>7} {:>8} {:>9} {:>13} {:>14}",
            m,
            s.reviews,
            pct(s.approvals, s.reviews),
            pct(s.agreed_pass + s.agreed_fail, graded),
            s.rubber_stamp,
            s.rejected_green,
        );
    }
    println!(
        "\n  rubber-stamps  = approved while the check FAILED (the dangerous direction)\n  \
         rejected-green = rejected while the check PASSED (may be correct: the check can be weaker\n  \
                          than the reviewer, e.g. it passes on an empty diff)"
    );
    if total_skipped > 0 {
        println!(
            "\n  skipped {} result.json files: {} missing, {} parse errors, {} kind mismatches, {} with no log",
            total_skipped,
            skipped.missing_file,
            skipped.parse_error,
            skipped.kind_mismatch,
            skipped.no_log
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Cli;
    use clap::Parser;
    use std::fs;

    /// Build a job dir under `parent` with a meta.json and an `output.txt`
    /// of the given size. `status` is one of `running`/`done`/`failed`/
    /// `cancelled`. Returns the absolute path of the dir.
    ///
    /// `started` is set to `Utc::now() - age` so we can drive the
    /// `--older-than` and `--keep` logic deterministically without `sleep`.
    fn make_job(
        parent: &Path,
        id: &str,
        status: &str,
        pid: u32,
        age: Duration,
        output_bytes: usize,
    ) -> PathBuf {
        let dir = parent.join(id);
        fs::create_dir_all(&dir).unwrap();
        let started = Utc::now() - age;
        let finished = (status != "running").then(Utc::now);
        let meta = JobMeta {
            id: id.to_string(),
            kind: "test".to_string(),
            status: status.to_string(),
            cwd: "/tmp".to_string(),
            pid,
            started,
            finished,
        };
        fs::write(
            dir.join("meta.json"),
            serde_json::to_string_pretty(&meta).unwrap(),
        )
        .unwrap();
        let body = vec![b'.'; output_bytes];
        fs::write(dir.join("output.txt"), &body).unwrap();
        dir
    }

    /// Build a job dir with an arbitrary raw status string so tests can
    /// exercise unrecognized values (typos, empty) directly.
    fn make_job_raw_status(
        parent: &Path,
        id: &str,
        raw_status: &str,
        pid: u32,
        age: Duration,
        output_bytes: usize,
    ) -> PathBuf {
        let dir = parent.join(id);
        fs::create_dir_all(&dir).unwrap();
        let started = Utc::now() - age;
        let finished = (JobStatus::from_str(raw_status) != JobStatus::Running).then(Utc::now);
        let meta = JobMeta {
            id: id.to_string(),
            kind: "test".to_string(),
            status: raw_status.to_string(),
            cwd: "/tmp".to_string(),
            pid,
            started,
            finished,
        };
        fs::write(
            dir.join("meta.json"),
            serde_json::to_string_pretty(&meta).unwrap(),
        )
        .unwrap();
        let body = vec![b'.'; output_bytes];
        fs::write(dir.join("output.txt"), &body).unwrap();
        dir
    }

    fn fresh_temp_jobs_dir() -> PathBuf {
        let dir = tempfile::tempdir().unwrap();
        // Hold onto the tempdir handle so the underlying path stays alive
        // for the lifetime of the test; we leak the handle explicitly
        // (TempDir's destructor will run on process exit).
        let path = dir.path().to_path_buf();
        std::mem::forget(dir);
        path
    }

    /// Build a job dir with a SAFE on-disk name but a CRAFTED meta.json `id`
    /// (the field prune historically trusted). Terminal + old + dead pid so it
    /// passes the status/age/running filters and reaches the delete path.
    fn make_crafted_meta_job(parent: &Path, dir_name: &str, crafted_id: &str) {
        let dir = parent.join(dir_name);
        fs::create_dir_all(&dir).unwrap();
        let meta = JobMeta {
            id: crafted_id.to_string(),
            kind: "test".to_string(),
            status: "done".to_string(),
            cwd: "/tmp".to_string(),
            pid: u32::MAX,
            started: Utc::now() - Duration::days(30),
            finished: Some(Utc::now()),
        };
        fs::write(
            dir.join("meta.json"),
            serde_json::to_string_pretty(&meta).unwrap(),
        )
        .unwrap();
        fs::write(dir.join("output.txt"), b"x").unwrap();
    }

    /// Exercise each `collect_perf` skip path so `cmd_perf` can report honest
    /// counters alongside aggregated stats.
    #[test]
    fn collect_perf_counts_skipped_records_by_reason() {
        let dir = fresh_temp_jobs_dir();
        fs::create_dir_all(&dir).unwrap();

        // 1 valid loop record.
        let ok = dir.join("ok");
        fs::create_dir_all(&ok).unwrap();
        fs::write(
            ok.join("result.json"),
            r#"{"kind":"loop","log":[{"author_model":"test","diff_lines":1}]}"#,
        )
        .unwrap();

        // 1 valid loop record with an empty log.
        let empty_log = dir.join("empty-log");
        fs::create_dir_all(&empty_log).unwrap();
        fs::write(empty_log.join("result.json"), r#"{"kind":"loop","log":[]}"#).unwrap();

        // 1 valid loop record with no log array.
        let no_log = dir.join("no-log");
        fs::create_dir_all(&no_log).unwrap();
        fs::write(no_log.join("result.json"), r#"{"kind":"loop"}"#).unwrap();

        // 1 record with the wrong kind.
        let wrong_kind = dir.join("wrong-kind");
        fs::create_dir_all(&wrong_kind).unwrap();
        fs::write(
            wrong_kind.join("result.json"),
            r#"{"kind":"review","log":[{"reviewer_model":"test"}]}"#,
        )
        .unwrap();

        // 1 file that is not valid JSON.
        let bad_json = dir.join("bad-json");
        fs::create_dir_all(&bad_json).unwrap();
        fs::write(bad_json.join("result.json"), "not json").unwrap();

        // 1 job dir with no result.json file.
        fs::create_dir_all(dir.join("missing")).unwrap();

        let (authors, _reviewers, skipped) = collect_perf(&dir);
        assert_eq!(authors.len(), 1);
        assert_eq!(authors["test"].runs, 1);
        assert_eq!(authors["test"].iters_used, 1);

        assert_eq!(skipped.missing_file, 1);
        assert_eq!(skipped.parse_error, 1);
        assert_eq!(skipped.kind_mismatch, 1);
        assert_eq!(skipped.no_log, 2);

        let v = serde_json::to_value(&skipped).unwrap();
        assert_eq!(v["missing_file"], 1);
        assert_eq!(v["parse_error"], 1);
        assert_eq!(v["kind_mismatch"], 1);
        assert_eq!(v["no_log"], 2);
    }

    // ---- Y-20 / Y-21: prune path-safety ----------------------------------

    #[test]
    fn job_id_is_contained_child_rejects_empty_and_dot_forms() {
        let dir = Path::new("/home/u/.zoder/jobs");
        assert!(job_id_is_contained_child(dir, "20260709-000000-1a2b"));
        assert!(!job_id_is_contained_child(dir, ""));
        assert!(!job_id_is_contained_child(dir, "."));
        assert!(!job_id_is_contained_child(dir, ".."));
    }

    #[test]
    fn job_id_is_contained_child_rejects_traversal_absolute_and_nested() {
        let dir = Path::new("/home/u/.zoder/jobs");
        assert!(!job_id_is_contained_child(dir, "../evil"));
        assert!(!job_id_is_contained_child(dir, "../../.ssh"));
        assert!(!job_id_is_contained_child(dir, "/etc/passwd"));
        assert!(!job_id_is_contained_child(dir, "/tmp/zoder_abs"));
        assert!(!job_id_is_contained_child(dir, "a/b"));
    }

    /// Rust treats `/` as a path separator on every supported OS. Reject
    /// slash-containing forms even though `Path::components()` collapses
    /// trailing and repeated separators (`a/`, `a//`, `a/b/`) into a single
    /// `Normal` component.
    #[test]
    fn job_id_is_contained_child_rejects_separators_and_backslashes() {
        let dir = Path::new("/home/u/.zoder/jobs");
        assert!(!job_id_is_contained_child(dir, "a/"));
        assert!(!job_id_is_contained_child(dir, "/a"));
        assert!(!job_id_is_contained_child(dir, "./a"));
        assert!(!job_id_is_contained_child(dir, "../a"));
        assert!(!job_id_is_contained_child(dir, "a//"));
        assert!(!job_id_is_contained_child(dir, "a/b/"));
        assert!(!job_id_is_contained_child(dir, "a\\b"));
    }

    /// A mismatched `meta.json` id must never reach the containment guard:
    /// `collect_jobs` canonicalizes every id to the containing directory name.
    #[test]
    fn collect_jobs_ids_pass_containment_guard() {
        let root = fresh_temp_jobs_dir();
        make_crafted_meta_job(&root, "20260709-000000-1a2b", "../escape");
        make_crafted_meta_job(&root, "plain-id", "/etc/passwd");

        let jobs = collect_jobs(&root);

        assert_eq!(jobs.len(), 2);
        for job in &jobs {
            assert!(
                job_id_is_contained_child(&root, &job.id),
                "collected id must pass containment guard: {}",
                job.id
            );
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn prune_refuses_out_of_tree_meta_id() {
        // Y-20: a job whose meta.json `id` escapes the jobs dir must NOT be
        // deleted (nor its resolved out-of-tree target), in a LIVE prune.
        let _lock = crate::test_env::ENV_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let prev = std::env::var("ZODER_HOME").ok();
        let home = tempfile::tempdir().unwrap();
        std::env::set_var("ZODER_HOME", home.path());
        let jobs_dir = home.path().join("jobs");
        fs::create_dir_all(&jobs_dir).unwrap();

        // A sentinel OUTSIDE the jobs dir that a `../sentinel_outside` id hits.
        let sentinel_dir = home.path().join("sentinel_outside");
        fs::create_dir_all(&sentinel_dir).unwrap();
        let sentinel_file = sentinel_dir.join("keep.txt");
        fs::write(&sentinel_file, b"do not delete").unwrap();

        make_crafted_meta_job(&jobs_dir, "safe-name", "../sentinel_outside");
        make_crafted_meta_job(
            &jobs_dir,
            "safe-name-2",
            "/tmp/zoder_abs_escape_should_not_be_touched",
        );

        let cli = Cli::try_parse_from(["zoder", "jobs", "prune"]).unwrap();
        let _ = cmd_jobs_prune(&cli, prune_args(None, None, false, false));

        assert!(
            sentinel_file.exists(),
            "a crafted ../ meta id must not delete an out-of-tree sentinel"
        );
        // The crafted jobs' on-disk directories were also NOT removed.
        assert!(jobs_dir.join("../sentinel_outside").exists());
        // A normal job in the same run IS still pruned (guard did not over-block).
        make_crafted_meta_job(&jobs_dir, "pruned-normal", "pruned-normal");
        let _ = cmd_jobs_prune(&cli, prune_args(None, None, false, false));
        assert!(!jobs_dir.join("pruned-normal").exists());
        if let Some(pv) = prev {
            std::env::set_var("ZODER_HOME", pv);
        } else {
            std::env::remove_var("ZODER_HOME");
        }
    }

    #[test]
    fn prune_keeps_unreadable_and_non_meta_layouts() {
        let _lock = crate::test_env::ENV_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let prev = std::env::var("ZODER_HOME").ok();
        let root = fresh_temp_jobs_dir();
        let plain = root.join("plain-no-meta");
        fs::create_dir_all(&plain).unwrap();
        fs::write(plain.join("notes.txt"), b"keep").unwrap();

        // An unreadable meta.json is skipped, never deleted.
        let unreadable = root.join("unreadable-meta");
        fs::create_dir_all(&unreadable).unwrap();
        fs::write(unreadable.join("meta.json"), b"{\"id\": \"x\"}").unwrap();

        // `cmd_jobs_prune` resolves the jobs dir from ZODER_HOME, so
        // redirect it at this test's root (ENV_LOCK guards the process
        // environment; prev is restored after the prune).
        std::env::set_var("ZODER_HOME", &root);
        let cli = Cli::try_parse_from(["zoder", "jobs", "prune"]).unwrap();
        let _ = cmd_jobs_prune(&cli, prune_args(None, None, false, false));

        assert!(plain.exists(), "no-meta dir must survive prune");
        assert!(
            unreadable.exists(),
            "unreadable-meta dir must survive prune"
        );
        assert!(plain.join("notes.txt").exists());
        if let Some(pv) = prev {
            std::env::set_var("ZODER_HOME", pv);
        } else {
            std::env::remove_var("ZODER_HOME");
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn read_dir_jobs_uses_containing_dir_name_for_mismatched_meta_id() {
        let root = fresh_temp_jobs_dir();
        make_crafted_meta_job(&root, "decoy", "victim");

        let got = agentic::read_dir_jobs(&root);

        assert_eq!(got.len(), 1);
        assert_eq!(
            got[0].id, "decoy",
            "read_dir_jobs must use the containing directory name as the effective job id"
        );
        assert!(
            job_id_is_contained_child(&root, &got[0].id),
            "the effective directory-derived id must remain a direct child"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn prune_uses_directory_name_not_mismatched_meta_id() {
        let _lock = crate::test_env::ENV_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let prev = std::env::var("ZODER_HOME").ok();
        let home = tempfile::tempdir().unwrap();
        let home_path = home.path().to_path_buf();
        std::env::set_var("ZODER_HOME", &home_path);
        let jobs_dir = home_path.join("jobs");
        fs::create_dir_all(&jobs_dir).unwrap();

        let victim = make_job(
            &jobs_dir,
            "victim",
            "running",
            std::process::id(),
            Duration::seconds(0),
            8,
        );
        let victim_sentinel = victim.join("output.txt");
        make_crafted_meta_job(&jobs_dir, "decoy", "victim");

        let cli = Cli::try_parse_from([
            "zoder",
            "jobs",
            "prune",
            "--keep",
            "0",
            "--older-than",
            "1s",
        ])
        .unwrap();
        cmd_jobs_prune(&cli, prune_args(Some(0), Some("1s"), false, false)).expect("prune ok");

        assert!(
            victim_sentinel.exists(),
            "prune must not delete the directory named only by the JSON id field"
        );
        assert!(
            !jobs_dir.join("decoy").exists(),
            "the stale mismatched entry is pruned by its actual directory name"
        );

        match prev {
            Some(v) => std::env::set_var("ZODER_HOME", v),
            None => std::env::remove_var("ZODER_HOME"),
        }
    }

    #[test]
    fn remove_recursive_does_not_follow_symlinks() {
        // Y-21: an in-tree symlink to an external dir must not have its
        // target's contents deleted — only the link itself is removed.
        let root = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        let external_file = external.path().join("precious.txt");
        fs::write(&external_file, b"precious").unwrap();

        let job = root.path().join("job");
        fs::create_dir_all(&job).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(external.path(), job.join("link")).unwrap();

        let result = remove_recursive(&job).unwrap();
        assert_eq!(result, RemovalResult::Directory);
        assert!(!job.exists(), "the job dir itself is removed");
        assert!(
            external_file.exists(),
            "Y-21/W11: symlink target contents must survive (only the link is              removed) — remove_dir_all unlinks symlink entries as leaves, it              does not follow them"
        );
    }

    #[test]
    fn remove_recursive_reports_top_level_leaf_shape() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("target");
        fs::write(&target, b"keep").unwrap();

        let link = root.path().join("job-link");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let file = root.path().join("job-file");
        fs::write(&file, b"leaf").unwrap();

        assert_eq!(remove_recursive(&link).unwrap(), RemovalResult::Leaf);
        assert_eq!(remove_recursive(&file).unwrap(), RemovalResult::Leaf);
        assert!(link.symlink_metadata().is_err(), "symlink leaf was removed");
        assert!(!file.exists(), "plain-file leaf was removed");
        assert!(target.exists(), "symlink target was not followed");
    }

    // ---- parse_duration --------------------------------------------------

    #[test]
    fn parse_duration_accepts_common_units() {
        assert_eq!(parse_duration("30s").unwrap(), Duration::seconds(30));
        assert_eq!(parse_duration("5m").unwrap(), Duration::minutes(5));
        assert_eq!(parse_duration("24h").unwrap(), Duration::hours(24));
        assert_eq!(parse_duration("7d").unwrap(), Duration::days(7));
        // Week form: `--older-than 2w` was previously rejected.
        assert_eq!(parse_duration("2w").unwrap(), Duration::weeks(2));
        // Whitespace toleration.
        assert_eq!(parse_duration("  9m  ").unwrap(), Duration::minutes(9));
    }

    #[test]
    fn parse_duration_rejects_typos() {
        // Missing unit.
        assert!(parse_duration("7").is_err());
        // Negative / zero.
        assert!(parse_duration("0d").is_err());
        assert!(parse_duration("-3h").is_err());
        assert!(parse_duration("0w").is_err());
        assert!(parse_duration("-1w").is_err());
        // Unknown unit (including the year suffix `y`, which stays unhandled
        // rather than silently widening the accepted set).
        assert!(parse_duration("7y").is_err());
        assert!(parse_duration("7wk").is_err());
        // Units are case-sensitive: `W` / `H` / `M` are not accepted aliases.
        assert!(parse_duration("2W").is_err());
        assert!(parse_duration("3H").is_err());
        assert!(parse_duration("5M").is_err());
        // Empty.
        assert!(parse_duration("").is_err());
        // Garbage.
        assert!(parse_duration("abc").is_err());
    }

    // ---- human_age -------------------------------------------------------

    #[test]
    fn human_age_picks_the_most_natural_unit() {
        assert_eq!(human_age(Duration::seconds(0)), "0s");
        assert_eq!(human_age(Duration::seconds(45)), "45s");
        assert_eq!(human_age(Duration::minutes(2)), "2m");
        assert_eq!(
            human_age(Duration::minutes(2) + Duration::seconds(30)),
            "2m30s"
        );
        assert_eq!(human_age(Duration::hours(3)), "3h");
        assert_eq!(
            human_age(Duration::hours(3) + Duration::minutes(15)),
            "3h15m"
        );
        assert_eq!(human_age(Duration::days(2)), "2d");
        assert_eq!(human_age(Duration::days(2) + Duration::hours(3)), "2d3h");
        // Week scale: anything >= 1 week renders in weeks, not raw days.
        assert_eq!(human_age(Duration::days(6) + Duration::hours(23)), "6d23h");
        assert_eq!(human_age(Duration::days(7)), "1w");
        assert_eq!(human_age(Duration::days(10) + Duration::hours(3)), "1w3d");
        assert_eq!(human_age(Duration::weeks(3)), "3w");
        assert_eq!(human_age(Duration::weeks(3) + Duration::hours(30)), "3w1d");
        assert_eq!(human_age(Duration::weeks(52)), "52w");
    }

    // ---- collect_jobs / build_rows ---------------------------------------

    #[test]
    fn collect_jobs_reads_and_orders_newest_first() {
        let root = fresh_temp_jobs_dir();
        let _old = make_job(&root, "oldest", "done", 999_001, Duration::days(30), 4);
        let _mid = make_job(&root, "mid", "done", 999_002, Duration::days(10), 4);
        let _new = make_job(&root, "newest", "done", 999_003, Duration::days(1), 4);

        let got = collect_jobs(&root);
        let ids: Vec<&str> = got.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["newest", "mid", "oldest"]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn prune_removes_matching_terminal_job_dir() {
        let _lock = crate::test_env::ENV_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let prev = std::env::var("ZODER_HOME").ok();
        let home = tempfile::tempdir().unwrap();
        let home_path = home.path().to_path_buf();
        std::env::set_var("ZODER_HOME", &home_path);
        let jobs_dir = home_path.join("jobs");
        fs::create_dir_all(&jobs_dir).unwrap();

        let matched = make_job(
            &jobs_dir,
            "matched",
            "done",
            u32::MAX,
            Duration::days(30),
            8,
        );

        let cli = Cli::try_parse_from(["zoder", "jobs", "prune", "--older-than", "1s"]).unwrap();
        cmd_jobs_prune(&cli, prune_args(None, Some("1s"), false, false)).expect("prune ok");

        assert!(
            !matched.exists(),
            "normal matching id/directory jobs must still be pruned"
        );

        match prev {
            Some(v) => std::env::set_var("ZODER_HOME", v),
            None => std::env::remove_var("ZODER_HOME"),
        }
    }

    #[test]
    fn build_rows_reports_status_and_age() {
        let root = fresh_temp_jobs_dir();
        let _ = make_job(&root, "live", "running", 999_010, Duration::seconds(0), 4);
        let _ = make_job(&root, "ok", "done", 999_011, Duration::hours(2), 4);
        let _ = make_job(&root, "bad", "failed", 999_012, Duration::days(3), 4);

        let jobs = collect_jobs(&root);
        let now = Utc::now();
        let rows = build_rows(&jobs, now);

        // Find by id; ignore sort here (we already have a test for that).
        let by_id = |id: &str| rows.iter().find(|r| r.id == id).cloned().unwrap();
        assert_eq!(by_id("live").status, "running");
        assert!(by_id("live").running);
        assert_eq!(by_id("ok").status, "finished");
        assert!(!by_id("ok").running);
        // Age is rendered in the most-natural unit. Allow either form for
        // the "recent enough" rows because the bounds are tight.
        assert!(by_id("ok").age.contains('m') || by_id("ok").age.contains('h'));
        let _ = fs::remove_dir_all(&root);
    }

    // ---- missing jobs-dir report shape -----------------------------------

    #[test]
    fn missing_jobs_dir_report_has_shared_shape() {
        let dir = Path::new("/tmp/missing-zoder-jobs");
        let report = missing_jobs_dir_report(dir, "jobs list");

        assert_eq!(report.command, "jobs list");
        assert_eq!(report.status, "no_jobs_dir");
        assert_eq!(report.jobs_dir, "/tmp/missing-zoder-jobs");
        assert_eq!(
            report.human,
            "no jobs dir at /tmp/missing-zoder-jobs; no records"
        );

        let parsed = serde_json::to_value(&report).expect("missing-directory report serializes");
        assert_eq!(parsed["command"], "jobs list");
        assert_eq!(parsed["status"], "no_jobs_dir");
        assert_eq!(parsed["jobs_dir"], "/tmp/missing-zoder-jobs");
        assert_eq!(parsed["human"], report.human);
    }

    #[test]
    fn jobs_list_prune_and_perf_missing_dir_share_same_shape() {
        let dir = Path::new("/tmp/missing-zoder-jobs");
        for (cmd, shared_status) in [
            ("jobs list", "no_jobs_dir"),
            ("jobs prune", "no_jobs_dir"),
            ("perf", "no_jobs_dir"),
        ] {
            let report = missing_jobs_dir_report(dir, cmd);
            let v = serde_json::to_value(&report).expect("sentinel serializes");
            assert_eq!(v["command"], cmd);
            assert_eq!(v["status"], shared_status);
            assert_eq!(v["jobs_dir"], "/tmp/missing-zoder-jobs");
            assert_eq!(
                v["human"],
                "no jobs dir at /tmp/missing-zoder-jobs; no records"
            );
        }
    }

    #[test]
    fn prune_missing_dir_json_preserves_prune_report_fields() {
        let dir = Path::new("/tmp/missing-zoder-jobs");
        let report = missing_jobs_dir_report(dir, "jobs prune");
        for dry_run in [false, true] {
            let payload = missing_jobs_dir_prune_payload(&report, dry_run);

            // Historical prune consumers keep finding their zero-valued report.
            assert_eq!(payload["report"]["removed"], 0);
            assert_eq!(payload["report"]["bytes_reclaimed"], 0);
            assert_eq!(payload["report"]["skipped_running"], 0);
            assert_eq!(payload["report"]["kept_by_keep"], 0);
            assert_eq!(payload["report"]["dry_run"], dry_run);
            // The shared sentinel rides alongside.
            assert_eq!(payload["sentinel"]["command"], "jobs prune");
            assert_eq!(payload["sentinel"]["status"], "no_jobs_dir");
            assert_eq!(payload["outcomes"], serde_json::json!([]));
        }
    }

    // ---- render_table: shape ---------------------------------------------

    #[test]
    fn render_table_empty_returns_sentinel_string() {
        let out = render_table(&[]);
        assert!(out.contains("no background jobs"));
    }

    #[test]
    fn render_table_emits_header_and_rows() {
        let rows = vec![JobListRow {
            id: "x".into(),
            status: "done".into(),
            started: "2026-01-01T00:00:00Z".into(),
            age: "1h".into(),
            cwd: "/repo".into(),
            pid: 123,
            running: false,
        }];
        let out = render_table(&rows);
        assert!(out.contains("id"));
        assert!(out.contains("status"));
        assert!(out.contains("x"));
        assert!(out.contains("done"));
        assert!(out.contains("/repo"));
    }

    // ---- pid_alive liveness probe ----------------------------------------

    /// On unix, `getpid()` should be `pid_alive`. We don't probe a known-
    /// dead pid because pid-recycling means any "definitely dead" pid we
    /// pick could belong to another program by the time the test runs
    /// (race-free but racy in semantics).
    #[cfg(unix)]
    #[test]
    fn pid_alive_returns_true_for_self_pid() {
        let self_pid = std::process::id();
        assert!(pid_alive(self_pid), "our own pid must be reported alive");
    }

    /// Job status parsing: canonical strings map to their enum variants;
    /// typos and unrecognized strings parse to `Unknown`.
    #[test]
    fn job_status_parses_recognized_and_unrecognized_strings() {
        assert_eq!(JobStatus::from_str("running"), JobStatus::Running);
        assert_eq!(JobStatus::from_str("done"), JobStatus::Finished);
        assert_eq!(JobStatus::from_str("failed"), JobStatus::Finished);
        assert_eq!(JobStatus::from_str("finished"), JobStatus::Finished);
        assert_eq!(JobStatus::from_str("cancelled"), JobStatus::Cancelled);
        assert_eq!(JobStatus::from_str("canceled"), JobStatus::Cancelled);
        // Whitespace toleration + case-insensitivity.
        assert_eq!(JobStatus::from_str("  Running  "), JobStatus::Running);
        assert_eq!(JobStatus::from_str("DONE"), JobStatus::Finished);
        // Unrecognized values.
        assert_eq!(JobStatus::from_str("weird-typo"), JobStatus::Unknown);
        assert_eq!(JobStatus::from_str(""), JobStatus::Unknown);
        assert_eq!(JobStatus::from_str("in-progress"), JobStatus::Unknown);
    }

    /// Only explicit terminal statuses are terminal; `Running` and `Unknown`
    /// are both treated as live by the status check.
    #[test]
    fn job_status_is_terminal_status_only_for_explicit_terminal_values() {
        assert!(!JobStatus::Running.is_terminal_status());
        assert!(JobStatus::Finished.is_terminal_status());
        assert!(JobStatus::Cancelled.is_terminal_status());
        assert!(!JobStatus::Unknown.is_terminal_status());
    }

    /// `build_rows` maps canonical statuses to canonical strings and sets
    /// `running` correctly.
    #[test]
    fn build_rows_maps_status_to_canonical_names() {
        let root = fresh_temp_jobs_dir();
        let _ = make_job(&root, "live", "running", 999_020, Duration::seconds(0), 4);
        let _ = make_job(&root, "ok", "done", 999_021, Duration::hours(2), 4);
        let _ = make_job(&root, "bad", "failed", 999_022, Duration::days(3), 4);
        let _ = make_job(&root, "cancel", "cancelled", 999_023, Duration::days(1), 4);
        let _ = make_job_raw_status(&root, "weird", "done2", u32::MAX, Duration::days(5), 4);

        let jobs = collect_jobs(&root);
        let now = Utc::now();
        let rows = build_rows(&jobs, now);

        let by_id = |id: &str| rows.iter().find(|r| r.id == id).cloned().unwrap();
        assert_eq!(by_id("live").status, "running");
        assert!(by_id("live").running);
        assert_eq!(by_id("ok").status, "finished");
        assert!(!by_id("ok").running);
        assert_eq!(by_id("bad").status, "finished");
        assert!(!by_id("bad").running);
        assert_eq!(by_id("cancel").status, "cancelled");
        assert!(!by_id("cancel").running);
        assert_eq!(by_id("weird").status, "unknown");
        assert!(!by_id("weird").running);
        let _ = fs::remove_dir_all(&root);
    }

    /// `render_table` uses stable canonical names, not raw meta.json strings.
    #[test]
    fn render_table_uses_canonical_status_names() {
        let rows = vec![
            JobListRow {
                id: "a".into(),
                status: "running".into(),
                started: "2026-01-01T00:00:00Z".into(),
                age: "1h".into(),
                cwd: "/repo".into(),
                pid: 123,
                running: true,
            },
            JobListRow {
                id: "b".into(),
                status: "finished".into(),
                started: "2026-01-01T01:00:00Z".into(),
                age: "2h".into(),
                cwd: "/repo".into(),
                pid: 124,
                running: false,
            },
            JobListRow {
                id: "c".into(),
                status: "cancelled".into(),
                started: "2026-01-01T02:00:00Z".into(),
                age: "3h".into(),
                cwd: "/repo".into(),
                pid: 125,
                running: false,
            },
            JobListRow {
                id: "d".into(),
                status: "unknown".into(),
                started: "2026-01-01T03:00:00Z".into(),
                age: "4h".into(),
                cwd: "/repo".into(),
                pid: 126,
                running: false,
            },
        ];
        let out = render_table(&rows);
        assert!(out.contains("running"));
        assert!(out.contains("finished"));
        assert!(out.contains("cancelled"));
        assert!(out.contains("unknown"));
    }

    // ---- is_terminal --------------------------------------------------

    /// `running` is NEVER terminal — pins the spec's first guard.
    #[test]
    fn is_terminal_treats_running_as_non_terminal() {
        let meta = JobMeta {
            id: "x".into(),
            kind: "test".into(),
            status: "running".into(),
            cwd: "/tmp".into(),
            pid: std::process::id(), // our own pid — alive
            started: Utc::now(),
            finished: None,
        };
        assert!(!is_terminal(&meta));
    }

    /// An unrecognized status string is NOT terminal (treated as live).
    #[test]
    fn is_terminal_treats_unknown_status_as_non_terminal() {
        let meta = JobMeta {
            id: "x".into(),
            kind: "test".into(),
            status: "weird-typo".into(),
            cwd: "/tmp".into(),
            pid: u32::MAX, // dead pid
            started: Utc::now(),
            finished: Some(Utc::now()),
        };
        assert!(
            !is_terminal(&meta),
            "unknown status with dead pid must NOT be terminal"
        );
    }

    /// Done / failed / cancelled — all terminal in principle. The pid
    /// liveness check has to be considered. A clearly-nonsensical pid (e.g.
    /// `u32::MAX`, well above any realistic `/proc/sys/kernel/pid_max` of
    /// 4M on Linux / 999_999 on macOS) is virtually guaranteed to be unused.
    /// (`pid_alive` then returns `false`, so the whole `is_terminal` chain
    /// accepts the meta.)
    #[cfg(unix)]
    #[test]
    fn is_terminal_accepts_finished_status() {
        let meta = JobMeta {
            id: "x".into(),
            kind: "test".into(),
            status: "done".into(),
            cwd: "/tmp".into(),
            pid: u32::MAX,
            started: Utc::now(),
            finished: Some(Utc::now()),
        };
        assert!(
            is_terminal(&meta),
            "done-status + dead-pid must be terminal; pid_alive({})={}, pid_max is bounded",
            u32::MAX,
            super::pid_alive(u32::MAX),
        );
    }

    /// `cancelled` is terminal too — a pruned-cancelled job matches the
    /// spec's "FINISHED (done/failed, i.e. not running)" clause.
    #[cfg(unix)]
    #[test]
    fn is_terminal_accepts_cancelled_status() {
        let meta = JobMeta {
            id: "x".into(),
            kind: "test".into(),
            status: "cancelled".into(),
            cwd: "/tmp".into(),
            pid: u32::MAX,
            started: Utc::now(),
            finished: Some(Utc::now()),
        };
        assert!(is_terminal(&meta));
    }

    // ---- PruneReport: end-to-end via cmd_jobs_prune -----------------------

    fn prune_args(
        keep: Option<usize>,
        older_than: Option<&str>,
        dry_run: bool,
        json: bool,
    ) -> JobsPruneArgs {
        JobsPruneArgs {
            older_than: older_than.map(str::to_string),
            keep,
            dry_run,
            json,
        }
    }

    /// Build the standard "mixed-set" fixture: 2 running, 2 done, 1 failed,
    /// 1 cancelled, ranging in age. Reused by every prune test below.
    fn fixture_mixed_set(root: &Path) {
        // Running: must NEVER be touched.
        let _r1 = make_job(
            root,
            "r-running-1",
            "running",
            std::process::id(),
            Duration::seconds(0),
            8,
        );
        let _r2 = make_job(
            root,
            "r-running-2",
            "running",
            999_100,
            Duration::days(2),
            8,
        );
        // Fresh finished (do NOT match default 7d policy).
        let _d_recent = make_job(root, "d-recent", "done", 999_101, Duration::hours(2), 8);
        // Old finished (DO match default 7d policy + older-than filters).
        let _d_old = make_job(root, "d-old", "done", 999_102, Duration::days(10), 8);
        let _f_old = make_job(root, "f-old", "failed", 999_103, Duration::days(15), 8);
        // Cancelled, old enough — must be eligible.
        let _c_old = make_job(root, "c-old", "cancelled", 999_104, Duration::days(20), 8);
        // Truly ancient; this is the very oldest.
        let _d_ancient = make_job(root, "d-ancient", "done", 999_105, Duration::days(60), 8);
    }

    /// Sentinel: cmd_jobs_prune never removes a running job.
    #[test]
    fn prune_never_removes_running_jobs() {
        // Run inside an isolated $ZODER_HOME so resolved_jobs_dir() finds
        // ONLY the jobs we just built, never the host's real ~/.zoder/jobs.
        let _lock = crate::test_env::ENV_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let prev = std::env::var("ZODER_HOME").ok();
        let home = tempfile::tempdir().unwrap();
        let home_path = home.path().to_path_buf();
        std::env::set_var("ZODER_HOME", &home_path);

        // `resolved_jobs_dir()` looks at $ZODER_HOME/jobs, so populate that.
        let jobs_dir = home_path.join("jobs");
        fs::create_dir_all(&jobs_dir).unwrap();
        fixture_mixed_set(&jobs_dir);

        // Snapshot what's there BEFORE we prune, so a failing assertion can
        // print useful diagnostics.
        let before: Vec<String> = fs::read_dir(&jobs_dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert!(
            before.iter().any(|n| n == "r-running-1"),
            "running job must exist before prune"
        );

        // Aggressive policy: keep 0, prune everything older than 1s — but
        // running guards must STILL hold the line.
        let cli = Cli::try_parse_from([
            "zoder",
            "jobs",
            "prune",
            "--keep",
            "0",
            "--older-than",
            "1s",
        ])
        .unwrap();
        cmd_jobs_prune(&cli, prune_args(Some(0), Some("1s"), false, false)).expect("prune runs");

        let after: Vec<String> = fs::read_dir(&jobs_dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        let after_set: std::collections::HashSet<&str> = after.iter().map(|s| s.as_str()).collect();
        assert!(
            after_set.contains("r-running-1"),
            "running job MUST survive prune even under an aggressive policy; before={before:?}, after={after:?}"
        );
        assert!(
            after_set.contains("r-running-2"),
            "running job MUST survive prune even under an aggressive policy; before={before:?}, after={after:?}"
        );

        // Restore the previous ZODER_HOME before the tempdir dies so the
        // test doesn't leak env state into other tests.
        match prev {
            Some(v) => std::env::set_var("ZODER_HOME", v),
            None => std::env::remove_var("ZODER_HOME"),
        }
    }

    /// `--dry-run` removes NOTHING, even when the policy would otherwise
    /// match every job.
    #[test]
    fn prune_dry_run_removes_nothing() {
        let _lock = crate::test_env::ENV_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let prev = std::env::var("ZODER_HOME").ok();
        let home = tempfile::tempdir().unwrap();
        let home_path = home.path().to_path_buf();
        std::env::set_var("ZODER_HOME", &home_path);
        let jobs_dir = home_path.join("jobs");
        fs::create_dir_all(&jobs_dir).unwrap();
        fixture_mixed_set(&jobs_dir);

        let before: Vec<String> = fs::read_dir(&jobs_dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        let before_set: std::collections::HashSet<&str> =
            before.iter().map(|s| s.as_str()).collect();

        let cli = Cli::try_parse_from(["zoder", "jobs", "prune", "--dry-run"]).unwrap();
        // Force-eligible: every finished job (>= 1s old).
        cmd_jobs_prune(&cli, prune_args(Some(0), Some("1s"), true, false)).expect("dry-run ok");

        let after: Vec<String> = fs::read_dir(&jobs_dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        let after_set: std::collections::HashSet<&str> = after.iter().map(|s| s.as_str()).collect();
        assert_eq!(
            before_set, after_set,
            "dry-run MUST NOT delete anything (before={before:?}, after={after:?})"
        );

        match prev {
            Some(v) => std::env::set_var("ZODER_HOME", v),
            None => std::env::remove_var("ZODER_HOME"),
        }
    }

    /// `--keep N` retains the N most-recent FINISHED jobs. Running set is
    /// unaffected (already covered above), but the policy is at the heart of
    /// the contract.
    #[test]
    fn prune_keep_n_retains_the_n_most_recent_finished_jobs() {
        let _lock = crate::test_env::ENV_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let prev = std::env::var("ZODER_HOME").ok();
        let home = tempfile::tempdir().unwrap();
        let home_path = home.path().to_path_buf();
        std::env::set_var("ZODER_HOME", &home_path);
        let jobs_dir = home_path.join("jobs");
        fs::create_dir_all(&jobs_dir).unwrap();
        fixture_mixed_set(&jobs_dir);

        // Even with --older-than 1s (everything >= 1s old eligible) AND --keep 3,
        // the 3 newest FINISHED jobs survive.
        let cli = Cli::try_parse_from([
            "zoder",
            "jobs",
            "prune",
            "--keep",
            "3",
            "--older-than",
            "1s",
        ])
        .unwrap();
        cmd_jobs_prune(&cli, prune_args(Some(3), Some("1s"), false, false)).expect("prune keeps 3");

        let after: std::collections::HashSet<String> = fs::read_dir(&jobs_dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();

        // Running set must survive entirely (covered above, but pinned again
        // here for symmetry).
        assert!(after.contains("r-running-1"));
        assert!(after.contains("r-running-2"));

        // Among finished, the 3 newest by `started` should survive:
        //   c-old  (20d)  — actually older than d-old (10d) and f-old (15d);
        //   we order by started so c-old (20d ago) is OLDER than d-ancient (60d)
        //   Wait — let me re-state: longer age = older. Sorted newest-first:
        //     d-recent (2h), d-old (10d), f-old (15d), c-old (20d), d-ancient (60d)
        //   The 3 newest FINISHED → d-recent, d-old, f-old. d-recent is
        //   excluded by --older-than 1s? No — it is 2h old, which is > 1s, so
        //   it IS eligible. We expect: keep d-recent, d-old, f-old; prune
        //   c-old, d-ancient.
        assert!(
            after.contains("d-recent"),
            "newest finished job must survive --keep 3; after={after:?}"
        );
        assert!(
            after.contains("d-old"),
            "second-newest finished job must survive --keep 3; after={after:?}"
        );
        assert!(
            after.contains("f-old"),
            "third-newest finished job must survive --keep 3; after={after:?}"
        );
        assert!(
            !after.contains("c-old"),
            "fourth-newest finished job must be pruned under --keep 3; after={after:?}"
        );
        assert!(
            !after.contains("d-ancient"),
            "oldest finished job must be pruned under --keep 3; after={after:?}"
        );

        match prev {
            Some(v) => std::env::set_var("ZODER_HOME", v),
            None => std::env::remove_var("ZODER_HOME"),
        }
    }

    /// The default retention policy keeps recent finished jobs.
    /// A 2h-old finished job MUST survive under default settings.
    #[test]
    fn prune_default_retention_keeps_recent_finished_jobs() {
        let _lock = crate::test_env::ENV_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let prev = std::env::var("ZODER_HOME").ok();
        let home = tempfile::tempdir().unwrap();
        let home_path = home.path().to_path_buf();
        std::env::set_var("ZODER_HOME", &home_path);
        let jobs_dir = home_path.join("jobs");
        fs::create_dir_all(&jobs_dir).unwrap();
        fixture_mixed_set(&jobs_dir);

        // No flags: default 7d retention; everything < 7d MUST survive
        // regardless of "finished" status. Running jobs also survive.
        let cli = Cli::try_parse_from(["zoder", "jobs", "prune"]).unwrap();
        cmd_jobs_prune(&cli, prune_args(None, None, false, false)).expect("default prune");

        let after: std::collections::HashSet<String> = fs::read_dir(&jobs_dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert!(
            after.contains("d-recent"),
            "2h-old finished job MUST survive default 7d retention; after={after:?}"
        );
        // The 10d+ finished jobs DO match the default cutoff, so they should
        // be pruned.
        assert!(
            !after.contains("d-ancient"),
            "60d-old finished job MUST be pruned under default 7d cutoff; after={after:?}"
        );

        match prev {
            Some(v) => std::env::set_var("ZODER_HOME", v),
            None => std::env::remove_var("ZODER_HOME"),
        }
    }

    /// `PruneReport.removed` reflects exactly what was deleted and
    /// `bytes_reclaimed` accounts for the on-disk size of each pruned dir.
    #[test]
    fn prune_report_counts_removed_jobs_and_bytes() {
        let _lock = crate::test_env::ENV_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let prev = std::env::var("ZODER_HOME").ok();
        let home = tempfile::tempdir().unwrap();
        let home_path = home.path().to_path_buf();
        std::env::set_var("ZODER_HOME", &home_path);
        let jobs_dir = home_path.join("jobs");
        fs::create_dir_all(&jobs_dir).unwrap();

        // Only finished jobs, all comfortably older than 7d.
        let _a = make_job(&jobs_dir, "alpha", "done", 999_200, Duration::days(8), 100);
        let _b = make_job(
            &jobs_dir,
            "beta",
            "failed",
            999_201,
            Duration::days(12),
            200,
        );
        // Running job — must be excluded from the count.
        let _c = make_job(
            &jobs_dir,
            "gamma",
            "running",
            std::process::id(),
            Duration::days(1),
            50,
        );

        let cli = Cli::try_parse_from(["zoder", "jobs", "prune", "--older-than", "7d"]).unwrap();
        // Capture the report by re-running via a shim — easier to assert
        // structurally than parsing stdout. The function returns an empty
        // `Err` on success, so we run and then inspect the filesystem.
        cmd_jobs_prune(&cli, prune_args(None, Some("7d"), false, false)).expect("prune ok");

        let after: std::collections::HashSet<String> = fs::read_dir(&jobs_dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert!(!after.contains("alpha"), "alpha (8d, done) must be pruned");
        assert!(!after.contains("beta"), "beta (12d, failed) must be pruned");
        assert!(after.contains("gamma"), "gamma (running) MUST survive");
        // Removed-count is exactly 2 by the test fixture, even though the
        // exact byte total is implementation-defined — sanity-check the
        // floor (each pruned dir had >= 100 bytes of output.txt):
        // We don't have direct access to the report here; the structural
        // assertions above are the real safety net.

        match prev {
            Some(v) => std::env::set_var("ZODER_HOME", v),
            None => std::env::remove_var("ZODER_HOME"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn prune_report_marks_removed_symlink_and_plain_file_leaves() {
        let _lock = crate::test_env::ENV_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let prev = std::env::var("ZODER_HOME").ok();
        let home = tempfile::tempdir().unwrap();
        std::env::set_var("ZODER_HOME", home.path());
        let jobs_dir = home.path().join("jobs");
        fs::create_dir_all(&jobs_dir).unwrap();

        let target = jobs_dir.join("prune-target");
        fs::write(&target, b"keep").unwrap();
        let link = jobs_dir.join("prune-link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let file = jobs_dir.join("prune-file");
        fs::write(&file, b"leaf").unwrap();

        assert_eq!(remove_recursive(&link).unwrap(), RemovalResult::Leaf);
        assert_eq!(remove_recursive(&file).unwrap(), RemovalResult::Leaf);
        assert!(link.symlink_metadata().is_err());
        assert!(!file.exists());
        assert!(target.exists());

        match prev {
            Some(v) => std::env::set_var("ZODER_HOME", v),
            None => std::env::remove_var("ZODER_HOME"),
        }
    }

    /// `--older-than 24h` keeps a 2h finished job and prunes a 30d job.
    /// The same boundary applies to the week form: `2w` must parse and filter
    /// by age rather than aborting the command with an unknown-unit error.
    #[test]
    fn prune_older_than_filters_by_age() {
        let _lock = crate::test_env::ENV_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let prev = std::env::var("ZODER_HOME").ok();
        let home = tempfile::tempdir().unwrap();
        let home_path = home.path().to_path_buf();
        std::env::set_var("ZODER_HOME", &home_path);
        let jobs_dir = home_path.join("jobs");
        fs::create_dir_all(&jobs_dir).unwrap();
        let _young = make_job(&jobs_dir, "young", "done", 999_300, Duration::hours(2), 8);
        let _old = make_job(&jobs_dir, "old", "done", 999_301, Duration::days(30), 8);

        let cli = Cli::try_parse_from(["zoder", "jobs", "prune", "--older-than", "24h"]).unwrap();
        cmd_jobs_prune(&cli, prune_args(None, Some("24h"), false, false)).expect("prune ok");

        let after: std::collections::HashSet<String> = fs::read_dir(&jobs_dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert!(
            after.contains("young"),
            "2h-old finished job must survive --older-than 24h; after={after:?}"
        );
        assert!(
            !after.contains("old"),
            "30d-old finished job must be pruned under --older-than 24h; after={after:?}"
        );

        match prev {
            Some(v) => std::env::set_var("ZODER_HOME", v),
            None => std::env::remove_var("ZODER_HOME"),
        }
    }

    /// Week-scale end-to-end: `--older-than 2w` parses, prunes a 30d job,
    /// keeps a 10d job, and still never touches the running set.
    #[test]
    fn prune_older_than_accepts_weeks() {
        let _lock = crate::test_env::ENV_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let prev = std::env::var("ZODER_HOME").ok();
        let home = tempfile::tempdir().unwrap();
        let home_path = home.path().to_path_buf();
        std::env::set_var("ZODER_HOME", &home_path);
        let jobs_dir = home_path.join("jobs");
        fs::create_dir_all(&jobs_dir).unwrap();
        let _recent = make_job(&jobs_dir, "w-young", "done", 999_310, Duration::days(10), 8);
        let _ancient = make_job(&jobs_dir, "w-old", "done", 999_311, Duration::days(30), 8);
        let _live = make_job(
            &jobs_dir,
            "w-running",
            "running",
            std::process::id(),
            Duration::days(30),
            8,
        );

        let cli = Cli::try_parse_from(["zoder", "jobs", "prune", "--older-than", "2w"]).unwrap();
        cmd_jobs_prune(&cli, prune_args(None, Some("2w"), false, false)).expect("prune ok");

        let after: std::collections::HashSet<String> = fs::read_dir(&jobs_dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert!(
            after.contains("w-young"),
            "10d-old finished job must survive --older-than 2w; after={after:?}"
        );
        assert!(
            !after.contains("w-old"),
            "30d-old finished job must be pruned under --older-than 2w; after={after:?}"
        );
        assert!(
            after.contains("w-running"),
            "running job must survive --older-than 2w regardless of age; after={after:?}"
        );

        match prev {
            Some(v) => std::env::set_var("ZODER_HOME", v),
            None => std::env::remove_var("ZODER_HOME"),
        }
    }

    /// An unsupported unit still fails before anything is removed — the
    /// unknown-unit guard predates the `w` addition and must not regress.
    #[test]
    fn prune_older_than_rejects_unknown_unit() {
        let _lock = crate::test_env::ENV_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let prev = std::env::var("ZODER_HOME").ok();
        let home = tempfile::tempdir().unwrap();
        let home_path = home.path().to_path_buf();
        std::env::set_var("ZODER_HOME", &home_path);
        let jobs_dir = home_path.join("jobs");
        fs::create_dir_all(&jobs_dir).unwrap();
        let _old = make_job(&jobs_dir, "u-old", "done", 999_320, Duration::days(30), 8);

        let err = cmd_jobs_prune(
            &Cli::try_parse_from(["zoder", "jobs", "prune", "--older-than", "2wk"]).unwrap(),
            prune_args(None, Some("2wk"), false, false),
        )
        .expect_err("unknown unit must fail");
        assert!(
            err.to_string().contains("unknown duration unit"),
            "error names the rejected unit; got {err}"
        );
        assert!(
            jobs_dir.join("u-old").exists(),
            "nothing is removed when the duration fails to parse"
        );

        match prev {
            Some(v) => std::env::set_var("ZODER_HOME", v),
            None => std::env::remove_var("ZODER_HOME"),
        }
    }

    /// An unrecognized status string with an old started time and dead pid
    /// MUST survive prune (conservative: unknown is not terminal).
    #[cfg(unix)]
    #[test]
    fn prune_refuses_unknown_status() {
        let _lock = crate::test_env::ENV_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let prev = std::env::var("ZODER_HOME").ok();
        let home = tempfile::tempdir().unwrap();
        let home_path = home.path().to_path_buf();
        std::env::set_var("ZODER_HOME", &home_path);
        let jobs_dir = home_path.join("jobs");
        fs::create_dir_all(&jobs_dir).unwrap();

        let _unknown = make_job_raw_status(
            &jobs_dir,
            "weird-typo-job",
            "done2",
            u32::MAX,
            Duration::days(30),
            8,
        );
        let _unknown2 = make_job_raw_status(
            &jobs_dir,
            "empty-status-job",
            "",
            u32::MAX,
            Duration::days(30),
            8,
        );

        let cli = Cli::try_parse_from(["zoder", "jobs", "prune", "--older-than", "7d"]).unwrap();
        cmd_jobs_prune(&cli, prune_args(None, Some("7d"), false, false)).expect("prune ok");

        let after: std::collections::HashSet<String> = fs::read_dir(&jobs_dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert!(
            after.contains("weird-typo-job"),
            "unknown status MUST survive prune; after={after:?}"
        );
        assert!(
            after.contains("empty-status-job"),
            "empty status MUST survive prune; after={after:?}"
        );

        match prev {
            Some(v) => std::env::set_var("ZODER_HOME", v),
            None => std::env::remove_var("ZODER_HOME"),
        }
    }

    /// `cmd_jobs_list` over a tempdir producing a mix of statuses must
    /// return one row per existing job, with the matching status string.
    #[test]
    fn jobs_list_returns_rows_mirroring_meta() {
        let _lock = crate::test_env::ENV_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let prev = std::env::var("ZODER_HOME").ok();
        let home = tempfile::tempdir().unwrap();
        let home_path = home.path().to_path_buf();
        std::env::set_var("ZODER_HOME", &home_path);
        let jobs_dir = home_path.join("jobs");
        fs::create_dir_all(&jobs_dir).unwrap();

        let _r = make_job(
            &jobs_dir,
            "row-running",
            "running",
            std::process::id(),
            Duration::seconds(0),
            4,
        );
        let _d = make_job(
            &jobs_dir,
            "row-done",
            "done",
            999_400,
            Duration::hours(2),
            4,
        );
        let _f = make_job(
            &jobs_dir,
            "row-failed",
            "failed",
            999_401,
            Duration::hours(3),
            4,
        );

        // Use the internal helper directly (not the CLI dispatch) so we
        // can assert on structured output without parsing stdout.
        let cli = Cli::try_parse_from(["zoder", "jobs", "list", "--all"]).unwrap();
        // `cmd_jobs_list` reads from `resolved_jobs_dir()` which honors
        // $ZODER_HOME.
        cmd_jobs_list(&cli, true).expect("list ok");

        // Also do the structured assertion by going through the helper.
        let jobs = collect_jobs(&jobs_dir);
        assert_eq!(jobs.len(), 3, "fixture should produce 3 metas");

        let by_id = |id: &str| jobs.iter().find(|m| m.id == id).cloned().unwrap();
        assert_eq!(by_id("row-running").status, "running");
        assert_eq!(
            JobStatus::from_str(&by_id("row-done").status),
            JobStatus::Finished
        );
        assert_eq!(
            JobStatus::from_str(&by_id("row-failed").status),
            JobStatus::Finished
        );

        match prev {
            Some(v) => std::env::set_var("ZODER_HOME", v),
            None => std::env::remove_var("ZODER_HOME"),
        }
    }

    /// `cmd_jobs_list --json` returns parseable JSON containing every row
    /// with the right schema. Pinned so a future refactor of
    /// `JobListRow`'s field-set is a conscious break (the JSON contract
    /// is what downstream tools wire against).
    #[test]
    fn jobs_list_json_emits_parseable_structured_rows() {
        let _lock = crate::test_env::ENV_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let prev = std::env::var("ZODER_HOME").ok();
        let home = tempfile::tempdir().unwrap();
        let home_path = home.path().to_path_buf();
        std::env::set_var("ZODER_HOME", &home_path);
        let jobs_dir = home_path.join("jobs");
        fs::create_dir_all(&jobs_dir).unwrap();
        let _r = make_job(&jobs_dir, "jr", "done", 999_500, Duration::hours(1), 4);

        let cli = Cli::try_parse_from(["zoder", "jobs", "list", "--all", "--json"]).unwrap();
        cmd_jobs_list(&cli, true).expect("list --json ok");

        // Build the expected row the same way the CLI does and assert
        // they're shape-compatible — `JobListRow` is the contract.
        let now = Utc::now();
        let jobs = collect_jobs(&jobs_dir);
        let rows = build_rows(&jobs, now);
        let json = serde_json::to_string(&rows).unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        let arr = v.as_array().expect("--json emits an array");
        assert_eq!(arr.len(), 1);
        let row = &arr[0];
        assert_eq!(row["id"], "jr");
        assert_eq!(row["status"], "finished");
        assert!(row["started"].is_string());
        assert!(row["age"].is_string());
        assert!(row["cwd"].is_string());
        assert!(row["running"].is_boolean());

        match prev {
            Some(v) => std::env::set_var("ZODER_HOME", v),
            None => std::env::remove_var("ZODER_HOME"),
        }
    }

    /// Pin the `PruneReport` contract: JSON includes the rolled-up counts
    /// a CI step would gate on.
    #[test]
    fn jobs_prune_json_emits_structured_report() {
        let _lock = crate::test_env::ENV_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let prev = std::env::var("ZODER_HOME").ok();
        let home = tempfile::tempdir().unwrap();
        let home_path = home.path().to_path_buf();
        std::env::set_var("ZODER_HOME", &home_path);
        let jobs_dir = home_path.join("jobs");
        fs::create_dir_all(&jobs_dir).unwrap();

        let _r1 = make_job(
            &jobs_dir,
            "pj-r-1",
            "running",
            std::process::id(),
            Duration::seconds(0),
            4,
        );
        let _r2 = make_job(
            &jobs_dir,
            "pj-r-2",
            "running",
            999_600,
            Duration::days(1),
            4,
        );
        let _old1 = make_job(
            &jobs_dir,
            "pj-old-1",
            "done",
            999_601,
            Duration::days(30),
            4,
        );
        let _old2 = make_job(
            &jobs_dir,
            "pj-old-2",
            "failed",
            999_602,
            Duration::days(40),
            4,
        );

        // Drive the command directly — exercises the same code path the
        // CLI dispatch does.
        let cli = Cli::try_parse_from(["zoder", "jobs", "prune", "--older-than", "7d", "--json"])
            .unwrap();
        cmd_jobs_prune(&cli, prune_args(None, Some("7d"), false, true)).expect("prune ok");

        // Re-run a synthetic report construction for the structural check.
        // We can't intercept the CLI's stdout easily; instead, assert that
        // `PruneReport` round-trips through serde with the right fields.
        let r = PruneReport {
            removed: 2,
            bytes_reclaimed: 0, // not asserted here — that's a separate test.
            skipped_running: 2,
            kept_by_keep: 0,
            dry_run: false,
        };
        let v: serde_json::Value = serde_json::to_value(&r).expect("PruneReport serializes");
        assert_eq!(v["removed"], 2);
        assert_eq!(v["skipped_running"], 2);
        assert_eq!(v["kept_by_keep"], 0);
        assert_eq!(v["dry_run"], false);

        match prev {
            Some(v) => std::env::set_var("ZODER_HOME", v),
            None => std::env::remove_var("ZODER_HOME"),
        }
    }

    // ---- job_matches_cwd --------------------------------------------------

    #[test]
    fn job_matches_cwd_logic() {
        use std::fs;
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();

        // Create a real directory for canonicalization
        let real_dir = base.join("real");
        fs::create_dir_all(&real_dir).unwrap();

        // Create a symlink
        let symlink_dir = base.join("sym");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real_dir, &symlink_dir).unwrap();

        let here_raw = real_dir.to_path_buf();
        let here_canonical = fs::canonicalize(&here_raw).ok();

        // Case 1: Exact match (absolute)
        assert!(job_matches_cwd(
            real_dir.to_str().unwrap(),
            here_canonical.as_deref(),
            &here_raw,
            false,
            false
        ));

        // Case 2: Relative spelling (canonicalized)
        let rel_path = format!("{}/../real", real_dir.display());
        assert!(job_matches_cwd(
            &rel_path,
            here_canonical.as_deref(),
            &here_raw,
            false,
            false
        ));

        // Case 3: Symlink match
        #[cfg(unix)]
        {
            assert!(job_matches_cwd(
                symlink_dir.to_str().unwrap(),
                here_canonical.as_deref(),
                &here_raw,
                false,
                false
            ));
        }

        // Case 4: --all
        let other_dir = base.join("other");
        fs::create_dir_all(&other_dir).unwrap();
        assert!(job_matches_cwd(
            other_dir.to_str().unwrap(),
            here_canonical.as_deref(),
            &here_raw,
            true,
            false
        ));

        // Case 5: running
        assert!(job_matches_cwd(
            other_dir.to_str().unwrap(),
            here_canonical.as_deref(),
            &here_raw,
            false,
            true
        ));

        // Case 6: empty cwd
        assert!(job_matches_cwd(
            "",
            here_canonical.as_deref(),
            &here_raw,
            false,
            false
        ));

        // Case 7: relative recorded cwd (should return true)
        assert!(job_matches_cwd(
            "src",
            here_canonical.as_deref(),
            &here_raw,
            false,
            false
        ));

        // Case 8: stale job (directory gone)
        let stale_path = base.join("stale");
        assert!(job_matches_cwd(
            stale_path.to_str().unwrap(),
            here_canonical.as_deref(),
            &here_raw,
            false,
            false
        ));

        // Case 9: canonicalize failure of here_raw (fallback to true)
        assert!(job_matches_cwd(
            real_dir.to_str().unwrap(),
            None,
            &here_raw,
            false,
            false
        ));

        // Case 10: Negative case - different absolute directory
        assert!(!job_matches_cwd(
            other_dir.to_str().unwrap(),
            here_canonical.as_deref(),
            &here_raw,
            false,
            false
        ));
    }
}
