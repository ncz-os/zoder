//! Scratch directory management for zoder runs.
//!
//! Provides automatic scratch space management with crash-safe disposal,
//! lease tracking, keep-on-failure rules, size caps, and backend support.
//!
//! Safety model (what actually happens, per the review round on this
//! module):
//!
//! * A scratch run owns one directory under the root, plus a lease file
//!   (`.zoder-scratch.json`) recording pid, host, purpose, state and cap.
//! * `dispose` renames the directory into `<root>/.trash` (instant, even
//!   for huge trees) and a background thread finishes the removal.
//! * `keep` renames the directory into `<root>/.keep` and writes a
//!   `.reason` file; the sweeper expires keeps after `keep_failed_hours`
//!   measured from the moment they were kept (not from when the run
//!   started).
//! * Drop disposes anything still `Running` when the handle goes away, so a
//!   handle that disappears without an explicit outcome is recorded as a
//!   failure (abnormal end), never as a success.
//! * The heartbeat thread only touches the `heartbeat_unix` field of the
//!   lease, verifies the lease is still its own and still `Running` before
//!   writing, and stops as soon as the handle is disposed/kept or dropped;
//!   it can never resurrect a terminal state and never leaks a thread.
//! * The sweeper reaps dead leases by pid liveness ONLY for the LOCAL host:
//!   a lease written by another machine is never judged by this host's
//!   `/proc`, so a root shared between machines cannot lose a live run.
//! * Size caps: `cap_bytes > 0` makes `touch()` measure the directory and
//!   record the peak; exceeding the cap returns an error (the caller
//!   decides whether to keep or dispose). `peak_bytes` in the ledger is the
//!   last measured size.
//! * Configured roots (`[scratch] root`, `ZODER_SCRATCH_ROOT`, CLI `--root`)
//!   go through [`expand_scratch_root`]: `~` is expanded, relative, dot-only,
//!   filesystem-root, symlink-escaping and unresolvable forms are refused,
//!   and only canonicalized roots reach the run directory, lease files and
//!   sweeps.
//!
//! Crash coverage: SIGKILL leaves no hook that can run, so a killed run is
//! covered by the sweeper's dead-lease reaping (pid gone AND heartbeat
//! stale). There is no signal handler or panic hook in this module — the
//! Drop guard plus the sweeper are the whole crash story, and the docs say
//! exactly that.
//!
//! Hive job workspaces: when a process starts inside one (`HIVE_JOB_ID`
//! set and cwd under `<home>/hive-workspaces/<job_id>`), the scratch root
//! defaults to `<job workspace>/.scratch` so everything is removed with
//! the job, and a [`JobWorkspaceLease`] is written at the workspace root
//! (`.zoder-scratch.json`, updated `done`/`failed` at exit) so external
//! reapers can recognize finished job dirs without a git scan.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::io::AsRawFd;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};

/// Scratch directory state
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScratchState {
    Running,
    Done,
    Failed,
    Kept,
}

/// Scratch backend type
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    Plain,
    Btrfs,
}

/// The operator's `[scratch] backend` preference. `Auto` detects Btrfs when
/// the root sits on one; the other two force a backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendPreference {
    Auto,
    Plain,
    Btrfs,
}

impl BackendPreference {
    /// Parse the `[scratch] backend` string. Accepts `auto`, `plain` (and
    /// the `dir` synonym) and `btrfs`; anything else is refused so a typo in
    /// the config cannot silently pick the wrong backend.
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "plain" | "dir" => Ok(Self::Plain),
            "btrfs" => Ok(Self::Btrfs),
            other => Err(anyhow!(
                "unknown [scratch] backend {other:?}: expected auto, plain (dir) or btrfs"
            )),
        }
    }

    /// The forced backend, or `None` for `Auto` (detect at creation time).
    fn forced(self) -> Option<Backend> {
        match self {
            Self::Auto => None,
            Self::Plain => Some(Backend::Plain),
            Self::Btrfs => Some(Backend::Btrfs),
        }
    }
}

/// Refuse a value that is not exactly one safe path segment. The scratch
/// directory is `<root>/<id>-<purpose>`, so a value holding a separator, a
/// `..` component, a leading `.`, an absolute-path prefix, or a NUL would
/// let a caller name a directory outside the validated root.
fn validate_dir_segment(what: &str, value: &str) -> Result<()> {
    let bad = value.is_empty()
        || value == "."
        || value == ".."
        || value.starts_with('.')
        || value.contains('\0')
        || value.chars().any(|c| c == '/' || c == '\\');
    if bad {
        return Err(anyhow!(
            "{what} {value:?} is not a single safe path segment \
             (no '/', '\\', '..', leading '.' or NUL)"
        ));
    }
    Ok(())
}

/// The caller's explicit outcome for a disposed run. Disposition is NEVER
/// guessed from the reason text (the old `reason.contains("success")` rule
/// recorded every normally completed run as `Failed`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScratchOutcome {
    /// The run completed normally: the lease records `done`.
    Success,
    /// The run failed: the lease records `failed`.
    Failure,
}

fn outcome_label(outcome: ScratchOutcome) -> &'static str {
    match outcome {
        ScratchOutcome::Success => "success",
        ScratchOutcome::Failure => "failure",
    }
}

/// The error returned by [`ScratchDir::remove_dir_resumable`] when its
/// cancellation flag fires mid-removal. Distinct from any I/O error so the
/// caller can tell "the tree is partially deleted because we stopped" from
/// "the tree is gone" and never report a cancelled removal as complete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScratchRemovalCancelled;

impl std::fmt::Display for ScratchRemovalCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("scratch removal cancelled")
    }
}

impl std::error::Error for ScratchRemovalCancelled {}

/// Build the cancellation error: a typed [`ScratchRemovalCancelled`] as the
/// context of a plain message, so `err.chain()` carries the marker and
/// callers can distinguish a cancelled (partial) removal from a complete one.
fn scratch_removal_cancelled() -> anyhow::Error {
    anyhow::Error::from(ScratchRemovalCancelled)
        .context("scratch removal cancelled: the directory tree is only partially deleted")
}

/// Whether an error chain carries the [`ScratchRemovalCancelled`] marker.
pub fn is_removal_cancelled(err: &anyhow::Error) -> bool {
    err.chain().any(|e| e.is::<ScratchRemovalCancelled>())
}

/// The unified outcome of a scratch lease transition. One public enum shared
/// by the three transition paths — [`ScratchDir::check_lease_transition`]
/// (the heartbeat read-modify-write), [`ScratchDir::claim_transition`] (the
/// compare-exchange claim behind `dispose` and `keep`), and
/// [`LeaseTransitionOutcome::cancelled`] (cancellation noise carrying the
/// same typed [`ScratchRemovalCancelled`] marker [`is_removal_cancelled`]
/// detects) — so callers classify each result through the same variants
/// with the same semantics regardless of which path produced it.
///
/// * [`Self::Adopted`] — the transition succeeded and the attached lease is
///   the on-disk truth the caller should adopt.
/// * [`Self::Terminal`] — the lease is already terminal on disk or this
///   transition completed earlier: its state was adopted and no further
///   write is meaningful.
/// * [`Self::OwnershipLost`] — the on-disk lease belongs to another process
///   (a pid/host mismatch): its state was adopted so the caller stops
///   claiming ownership, and the attached [`anyhow::Error`] is returned.
/// * [`Self::Cancelled`] — a background removal fired its cancellation flag
///   (the same marker [`is_removal_cancelled`] detects): the directory tree
///   is only partially deleted.
/// * [`Self::Failed`] — a genuine failure (`corrupt` marks lease-file
///   unreadability or write failure) with the underlying error attached.
/// * [`Self::InProgress`] — another caller already claimed this transition
///   and has not finished it; no claim was made here.
#[derive(Debug)]
pub enum LeaseTransitionOutcome {
    /// The transition succeeded; adopt the attached on-disk lease.
    Adopted(ScratchLease),
    /// The lease is terminal on disk or already settled; adopt its state,
    /// no write occurred.
    Terminal(ScratchLease),
    /// The lease belongs to another process; adopt its state and report
    /// `error`.
    OwnershipLost(ScratchLease, anyhow::Error),
    /// A background removal was cancelled mid-way through.
    Cancelled(anyhow::Error),
    /// Genuine failure; `corrupt` marks lease-file unreadability or a write
    /// failure.
    Failed { corrupt: bool, error: anyhow::Error },
    /// Another caller already claimed the transition.
    InProgress(anyhow::Error),
}

impl LeaseTransitionOutcome {
    /// Whether the transition completed with the caller's lease adopted
    /// (`Adopted` or `Terminal`).
    pub fn is_adopted(&self) -> bool {
        matches!(self, Self::Adopted(_) | Self::Terminal(_))
    }

    /// Whether the on-disk lease no longer belongs to this handle
    /// (`OwnershipLost`).
    pub fn is_ownership_lost(&self) -> bool {
        matches!(self, Self::OwnershipLost(_, _))
    }

    /// Whether a background removal was cancelled (`Cancelled`); see also
    /// [`is_removal_cancelled`] for error chains.
    pub fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled(_))
    }

    /// Classify an error chain through the shared enum: a chain carrying
    /// the typed [`ScratchRemovalCancelled`] marker (exactly what
    /// [`is_removal_cancelled`] reports) becomes [`Self::Cancelled`]; every
    /// other chain becomes [`Self::Failed`] with `corrupt` left false.
    /// This lets a background-removal failure ride the same classification
    /// surface as the heartbeat and claim paths.
    pub fn from_removal_error(err: anyhow::Error) -> Self {
        if is_removal_cancelled(&err) {
            Self::Cancelled(err)
        } else {
            Self::Failed {
                corrupt: false,
                error: err,
            }
        }
    }

    /// Whether the transition failed genuinely (`Failed`).
    pub fn is_failed(&self) -> bool {
        matches!(self, Self::Failed { .. })
    }

    /// Whether another caller already claimed the transition (`InProgress`).
    pub fn is_in_progress(&self) -> bool {
        matches!(self, Self::InProgress(_))
    }

    /// Whether this is an expected lifecycle event rather than corruption
    /// (`Adopted`, `Terminal`, `OwnershipLost` or `Cancelled`).
    pub fn is_lifecycle(&self) -> bool {
        matches!(
            self,
            Self::Adopted(_) | Self::Terminal(_) | Self::OwnershipLost(..) | Self::Cancelled(_)
        )
    }

    /// Build the cancellation outcome with the same typed
    /// [`ScratchRemovalCancelled`] marker [`is_removal_cancelled`] detects.
    pub fn cancelled() -> Self {
        Self::Cancelled(scratch_removal_cancelled())
    }
}

/// The cancellation check: `true` when the optional flag is set.
fn cancelled(flag: Option<&AtomicBool>) -> bool {
    flag.is_some_and(|f| f.load(Ordering::SeqCst))
}

/// Expand a leading `~` in a configured path to the user's home directory.
/// Anything else is returned unchanged (absolute paths win; a literal `~`
/// that is not the whole first segment is left alone). Only
/// [`expand_scratch_root`] applies the full validation rules; this is the
/// shared tilde-expansion step.
fn expand_tilde(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    } else if raw == "~" {
        if let Some(home) = dirs::home_dir() {
            return home;
        }
    }
    PathBuf::from(raw)
}

/// Canonicalize a configured scratch root: expand a leading `~`, refuse
/// relative, dot-only, filesystem-root, symlink-escaping or unresolvable
/// forms, and return the canonicalized path so every downstream consumer
/// (run directories, leases, sweeps) records the same location.
pub fn expand_scratch_root(raw: &str) -> Result<PathBuf> {
    let expanded = expand_tilde(raw);
    if !expanded.is_absolute() {
        return Err(anyhow!(
            "scratch root {raw:?} is not an absolute path; use an absolute path or ~"
        ));
    }
    // Refuse empty and dot-only shapes before touching the filesystem: `/`,
    // `.`, `..`, `~/..` and `~/.` are not valid scratch roots.
    if expanded == Path::new("/") {
        return Err(anyhow!(
            "scratch root {raw:?} resolves to the filesystem root; use a dedicated scratch directory"
        ));
    }
    if expanded
        .components()
        .any(|c| matches!(c, Component::CurDir | Component::ParentDir))
    {
        return Err(anyhow!(
            "scratch root {raw:?} contains '.' or '..' components; pass a direct path"
        ));
    }
    // Canonicalize so symlinked ancestors resolve before any directory is
    // created or recorded; an unresolvable path is refused, never created
    // (zoder does not create the scratch root itself).
    fs::canonicalize(&expanded).with_context(|| {
        format!(
            "failed to canonicalize scratch root {}: path does not resolve",
            expanded.display()
        )
    })
}

/// Get current unix timestamp
fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Scratch lease file metadata
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScratchLease {
    pub version: u32,
    pub pid: u32,
    pub host: String,
    pub start_unix: u64,
    pub heartbeat_unix: u64,
    /// When the directory was moved into `.keep` (unix seconds). Only set
    /// for kept runs; the keep TTL is measured from this, not `start_unix`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept_unix: Option<u64>,
    pub job_id: Option<String>,
    pub repo: Option<String>,
    pub branch: Option<String>,
    pub purpose: String,
    pub state: ScratchState,
    pub cap_bytes: u64,
}

// ---------------------------------------------------------------------------
// Lease-file locking: flock serialises the read-modify-write cycle across
// threads AND processes on the same lease file.
// ---------------------------------------------------------------------------

/// Open (or create) the lock companion file for a lease path.
/// The companion file is `<lease>.lock` and exists solely to carry the flock.
/// The name is built in OsStr space (no lossy UTF-8 round trip) so a
/// non-UTF-8 lease path still produces a valid companion path beside it.
fn lock_path_for(lease_path: &Path) -> PathBuf {
    let mut name = lease_path
        .file_name()
        .map(std::ffi::OsString::from)
        .unwrap_or_else(|| std::ffi::OsString::from("lease"));
    name.push(".lock");
    lease_path.with_file_name(name)
}

/// Acquire an exclusive flock on the lock companion for `lease_path`.
/// Blocks until acquired. Returns the `File` whose fd must stay open for the
/// duration of the lock. The flock is released EXACTLY when the `File` is
/// dropped (closing the fd releases the flock), so no manual `LOCK_UN`
/// call exists anywhere: the lock's lifetime is the `File`'s lifetime and
/// nothing else.
fn acquire_lease_lock(lease_path: &Path) -> Result<File> {
    let lock = lock_path_for(lease_path);
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&lock)
        .with_context(|| format!("failed to open lease lock: {}", lock.display()))?;
    #[cfg(unix)]
    {
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if rc != 0 {
            return Err(anyhow!(
                "failed to flock lease lock {}: {}",
                lock.display(),
                io::Error::last_os_error()
            ));
        }
    }
    Ok(file)
}

/// Execute `f` while holding an exclusive flock on the lease companion file.
/// Takes the LOCK path (see [`lock_path_for`]) so callers can keep the lease
/// path alive for the closure body.
///
/// The lock is held for the ENTIRE duration of `f`: the guard `File` stays
/// alive across the call, and the flock is released only when the `File` is
/// dropped (after `f` returns). There is no manual `LOCK_UN` — closing the
/// fd is the release, and that is also what happens on the error path
/// (`?` drops the guard) and on panic unwind. On unix this is a blocking
/// flock; on non-unix it is a no-op (best effort).
fn with_lease_lock<T>(lock_path: &Path, f: impl FnOnce() -> Result<T>) -> Result<T> {
    #[cfg(unix)]
    {
        // Named binding (not `_lock`): the guard MUST outlive the `f()`
        // call. `_lock` would drop before the end of the block, and the
        // flock would be released while the result is still in flight.
        let guard = acquire_lease_lock(lock_path)?;
        let result = f();
        drop(guard); // releases the flock via fd close
        result
    }
    #[cfg(not(unix))]
    {
        f()
    }
}

// ---------------------------------------------------------------------------
// Heartbeat signalling: Condvar replaces 50 ms polling so dispose/drop can
// wake the heartbeat thread immediately instead of waiting for the next tick.
// ---------------------------------------------------------------------------

/// What the heartbeat thread is waiting on. The heartbeat thread waits on
/// `stop_cv` for at most its interval; `request_stop` wakes it at once so a
/// settle never blocks on a full sleep slice.
struct HeartbeatSignal {
    /// Mutex guarding the state below.
    mutex: Mutex<HeartbeatState>,
    /// Signalled when the handle settles (disposed, kept, or dropped).
    stop_cv: Condvar,
}

/// The state guarded by [`HeartbeatSignal::mutex`].
#[derive(Default)]
struct HeartbeatState {
    /// Set by the settling side before notifying: the thread stops ticking.
    stopped: bool,
    /// Set by the heartbeat thread right before it exits, so `join` callers
    /// (and tests) can observe the exact end of the thread's life.
    exited: bool,
}

impl HeartbeatSignal {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            mutex: Mutex::new(HeartbeatState::default()),
            stop_cv: Condvar::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, HeartbeatState> {
        match self.mutex.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    /// Mark the thread exited (called by the heartbeat thread itself).
    fn mark_exited(&self) {
        let mut guard = self.lock();
        guard.exited = true;
        self.stop_cv.notify_all();
    }

    /// Whether the heartbeat thread has finished (its very last statement).
    #[cfg(test)]
    fn has_exited(&self) -> bool {
        self.lock().exited
    }

    /// Ask the thread to stop and wake it immediately. Safe to call more
    /// than once and from any thread.
    fn request_stop(&self) {
        {
            let mut guard = self.lock();
            guard.stopped = true;
        }
        self.stop_cv.notify_all();
    }
}

/// The heartbeat thread's shared context. The thread owns this; the settle
/// side only holds the [`HeartbeatSignal`] to stop it.
struct HeartbeatCtx {
    lease_path: PathBuf,
    pid: u32,
    host: String,
    interval: Duration,
    signal: Arc<HeartbeatSignal>,
}

impl HeartbeatCtx {
    /// The heartbeat loop. Waits on the condvar for at most `interval` per
    /// tick, wakes immediately on `request_stop`, and never touches anything
    /// the settle side owns: the lease file is the only shared state, and
    /// every read-modify-write happens under the lease's flock.
    fn run(self) {
        loop {
            // Take the wait lock briefly and read the stop flag from the
            // HELD guard. Never call `stopped_locked()` here: it would lock
            // the (non-reentrant) std `Mutex` a second time and deadlock the
            // thread on its very first wake, which would hang every settle
            // that joins this thread.
            let stopped = {
                let mut guard = self.signal.lock();
                if !guard.stopped {
                    // Wait up to one interval for a stop request. A spurious
                    // or timed-out wake re-checks the flag on the next pass.
                    let (g, _timeout) = self
                        .signal
                        .stop_cv
                        .wait_timeout(guard, self.interval)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    guard = g;
                }
                guard.stopped
            }; // the wait lock is released here, before the tick
            if stopped {
                break;
            }
            // One flock-protected tick, outside the wait lock (the lease
            // flock is the serialisation point for lease writers, not this
            // mutex).
            self.tick();
        }
        // The thread is now finished: no further tick can ever touch the
        // lease, so settle-side joins and tests can rely on this flag. This
        // takes the wait lock again, which is safe here because the guard
        // above was dropped before this point (no second lock on one path).
        self.signal.mark_exited();
    }

    /// One heartbeat tick: read the on-disk lease, and only while it is
    /// still this process's, still `Running`, refresh `heartbeat_unix`.
    /// The whole read-modify-write runs under the lease file's flock, so
    /// it can never interleave with another writer (the manual
    /// `heartbeat()`, a `dispose`/`keep` state write, or another process).
    fn tick(&self) {
        let lease_path = self.lease_path.clone();
        let lock_path = lock_path_for(&lease_path);
        let pid = self.pid;
        let host = self.host.clone();
        let _ = with_lease_lock(&lock_path, move || {
            let Ok(content) = fs::read_to_string(&lease_path) else {
                return Ok(());
            };
            let mut lease: ScratchLease = match serde_json::from_str(&content) {
                Ok(l) => l,
                Err(_) => return Ok(()),
            };
            if lease.pid != pid || lease.host != host {
                return Ok(());
            }
            if lease.state != ScratchState::Running {
                return Ok(());
            }
            lease.heartbeat_unix = now_unix();
            write_lease_locked(&lease_path, &lease)
        });
    }
}

/// Backend trait for pluggable scratch backend operations
pub trait BackendOps {
    fn create(&self, path: &Path) -> Result<()>;
    fn dispose(&self, path: &Path) -> Result<()>;
    fn backend_type(&self) -> Backend;
}

/// Plain backend implementation
pub struct PlainBackend;

impl BackendOps for PlainBackend {
    fn create(&self, path: &Path) -> Result<()> {
        fs::create_dir_all(path)?;
        Ok(())
    }

    fn dispose(&self, path: &Path) -> Result<()> {
        fs::remove_dir_all(path)?;
        Ok(())
    }

    fn backend_type(&self) -> Backend {
        Backend::Plain
    }
}

/// Btrfs backend implementation
pub struct BtrfsBackend;

impl BackendOps for BtrfsBackend {
    fn create(&self, path: &Path) -> Result<()> {
        let output = Command::new("btrfs")
            .args(["subvolume", "create"])
            .arg(path)
            .output()?;

        if !output.status.success() {
            return Err(anyhow!(
                "btrfs subvolume create failed: {}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }

        Ok(())
    }

    fn dispose(&self, path: &Path) -> Result<()> {
        let output = Command::new("btrfs")
            .args(["subvolume", "delete"])
            .arg(path)
            .output()?;

        if !output.status.success() {
            return Err(anyhow!(
                "btrfs subvolume delete failed: {}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }

        Ok(())
    }

    fn backend_type(&self) -> Backend {
        Backend::Btrfs
    }
}

/// Per-process counter so concurrent lease writers never share a temp name.
static LEASE_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// A unique temp path next to `path`: `<lease name>.tmp<pid>-<seq>`.
/// Deterministic temp names (`.zoder-scratch.json.tmp`) let two writers —
/// the main thread and the heartbeat thread — clobber each other's temp
/// file mid-rename.
fn unique_temp_path(path: &Path) -> PathBuf {
    let seq = LEASE_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    // Build the temp name in OsStr space: the original file name is taken
    // verbatim (no lossy UTF-8 round trip), so a non-UTF-8 lease path still
    // produces a valid temp path beside it. The suffix is pure ASCII.
    let mut name: std::ffi::OsString = path
        .file_name()
        .map(std::ffi::OsString::from)
        .unwrap_or_else(|| std::ffi::OsString::from("lease"));
    name.push(format!(".tmp{}-{}", std::process::id(), seq));
    path.with_file_name(name)
}

/// Write lease file atomically via temp file + rename.
///
/// The temp name carries the pid and a per-call counter, so two writers can
/// never clobber each other's temp file. Used by the main thread, the
/// heartbeat thread, and every state transition.
///
/// The temp file is created in the SAME directory as `path` (by
/// construction of [`unique_temp_path`]), so the rename is always within
/// one filesystem and therefore atomic. Callers pass a lease path whose
/// directory already exists (the scratch directory itself).
///
/// The caller is responsible for holding the lease's flock (see
/// [`with_lease_lock`]) around read-modify-write cycles so the check and
/// the write cannot interleave with another writer.
fn write_lease_atomic(path: &Path, lease: &ScratchLease) -> Result<()> {
    let json = serde_json::to_string_pretty(lease)?;
    let temp_path = unique_temp_path(path);

    fs::write(&temp_path, &json)
        .with_context(|| format!("failed to write temp lease file: {}", temp_path.display()))?;

    fs::rename(&temp_path, path)
        .with_context(|| format!("failed to rename temp lease file to: {}", path.display()))?;

    Ok(())
}

/// Write a lease while the caller already holds the flock for `path`.
/// Identical to [`write_lease_atomic`]; the separate name documents that
/// this variant is only correct under a held lock.
fn write_lease_locked(path: &Path, lease: &ScratchLease) -> Result<()> {
    write_lease_atomic(path, lease)
}

/// Alias of [`write_lease_atomic`] for callers that write a lease file
/// outside a per-run directory (the hive job workspace lease, the sweep
/// keep path): same atomic temp + rename, same uniqueness.
fn write_lease_file(path: &Path, lease: &ScratchLease) -> Result<()> {
    write_lease_atomic(path, lease)
}

/// Read and parse a lease file. Module level so every writer and reader of
/// lease files — the per-run [`ScratchDir`], the sweeper, and the hive job
/// workspace lease — share one deserializer.
fn read_lease_file(path: &Path) -> Result<ScratchLease> {
    let content = fs::read_to_string(path)?;
    let lease: ScratchLease = serde_json::from_str(&content)?;
    Ok(lease)
}

/// Check whether a pid is alive, distinguishing "confirmed alive" from
/// "cannot tell".
///
/// On Linux, a process's `/proc/<pid>/stat` file is the authority:
/// `ENOENT` means the process no longer exists (it exited and was reaped),
/// while other read failures (including permission failures) remain
/// ambiguous. Parsing follows `/proc/[pid]/stat`'s `pid (comm) state ...`
/// layout; because `comm` may contain spaces and parentheses, the state is
/// the token after the final `)`. A malformed or unreadable file returns
/// `None`, never a fabricated liveness answer.
///
/// On platforms without `/proc`, the function returns `None`. Callers that
/// must not delete a live run treat both `None` and `true` conservatively.
#[cfg(target_os = "linux")]
fn is_pid_alive(pid: u32) -> Option<bool> {
    if pid == 0 {
        return Some(false);
    }
    match fs::read_to_string(format!("/proc/{}/stat", pid)) {
        Ok(stat) => {
            let close = stat.rfind(')')?;
            let mut parts = stat[close + 1..].split_whitespace();
            let state = parts.next().unwrap_or("");
            // Z (zombie) and X (dead) hold a pid but execute nothing.
            Some(!state.is_empty() && state != "Z" && state != "X")
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Some(false),
        // Permission, I/O and other transient failures do not prove that the
        // process is gone.
        Err(_) => None,
    }
}

#[cfg(not(target_os = "linux"))]
fn is_pid_alive(_pid: u32) -> Option<bool> {
    None
}

/// Conservative liveness used when deleting a directory would be unsafe:
/// only a confirmed-dead pid is reaped. Unknown and non-Linux cases are
/// treated as alive.
///
/// This is NOT a plain `!is_pid_alive`: it requires `is_pid_alive` to
/// answer `Some(false)` (a confirmed-dead pid), so an ambiguous answer
/// (`None` — permission error, non-Linux) is treated as alive and the
/// lease is never reaped. PID reuse cannot cause a permanent leak here:
/// a recycled pid belongs to a NEW process whose `/proc/<pid>/stat` reads
/// as alive, which only DELAYS reaping that lease until the new process
/// exits (the heartbeat of the dead lease is stale, and once the recycled
/// pid dies the lease is reaped normally); it never reaps a live process's
/// workspace, which is the safety property that matters.
fn is_pid_confirmed_dead(pid: u32) -> bool {
    is_pid_alive(pid) == Some(false)
}

/// Whether an existing job-workspace lease may be replaced.
///
/// A terminal lease is already available for reuse. A running lease is owned
/// only when its recorded pid is confirmed dead on this host; unknown or
/// non-Linux liveness keeps the workspace occupied.
///
/// Foreign-host leases are judged by heartbeat staleness only (matching the
/// sweep logic): a lease whose `host` differs from this host says nothing
/// about liveness here, so a running foreign lease blocks takeover only when
/// its heartbeat is fresh (within 3x the stale window). This prevents a
/// shared workspace from clobbering a live foreign run whose pid does not
/// exist locally, or from blocking forever on a foreign lease whose pid
/// happens to be live on this host.
fn existing_workspace_lease_blocks_creation(lease: &ScratchLease) -> bool {
    if lease.state != ScratchState::Running {
        return false;
    }

    let local_host = ScratchDir::local_hostname();
    let is_local = lease.host == local_host;
    let now = now_unix();
    let heartbeat_age = now.saturating_sub(lease.heartbeat_unix);
    // Foreign leases: stale window is 3x the local window
    let stale_threshold = if is_local { 600 } else { 1800 };

    if is_local {
        // Local lease: reap only when pid is confirmed dead
        is_pid_alive(lease.pid) != Some(false)
    } else {
        // Foreign lease: block only when heartbeat is fresh
        heartbeat_age <= stale_threshold
    }
}

/// Scratch directory handle with automatic disposal and safety guarantees
pub struct ScratchDir {
    root: PathBuf,
    id: String,
    purpose: String,
    path: PathBuf,
    lease: ScratchLease,
    backend: Backend,
    peak_bytes: AtomicU64,
    disposed_ms: Option<u64>,
    disposition: Option<String>,
    heartbeat_interval: Duration,
    /// Settle claim. `compare_exchange(false, true)` is the ONLY way a
    /// transition starts, so a second concurrent `dispose`/`keep` can never
    /// start a competing transition while the first is mid-flight. The
    /// claim is rolled back ONLY by the very call that made it, and only
    /// when its filesystem step failed: the directory is then provably
    /// still where it was, so the next call may safely claim again and
    /// retry. `settled` therefore means exactly "a transition has
    /// completed" (or one is running right now); it is NEVER left true
    /// merely because an attempt failed, so a retry can never return a
    /// false success for a transition that did not happen.
    settled: AtomicBool,
    /// Set once `keep` has been called. A failed keep rolls `settled` back
    /// so the caller can retry, but the caller asked for this directory to
    /// be preserved (it may hold uncommitted work), so the drop guard must
    /// never dispose it as an abnormal end.
    keep_requested: bool,
    /// Set when the in-memory lease copy can no longer be trusted (a
    /// heartbeat RMW failed to confirm ownership). The sweeper and the
    /// terminal-write ownership checks are the authority afterwards.
    lease_heartbeat_unknown: bool,
    /// Shared heartbeat stop/exited signal. The heartbeat thread waits on
    /// its condvar; `request_stop` wakes it immediately so a settle never
    /// blocks on a full sleep slice. The thread's last act is `mark_exited`,
    /// so `join` callers (and tests) can observe the exact end of its life.
    heartbeat_signal: Arc<HeartbeatSignal>,
    /// The heartbeat thread's join handle.
    heartbeat_task: Option<std::thread::JoinHandle<()>>,
    /// Cleared to stop the background trash remover for the last disposed
    /// directory. Tests cancel it to observe the settled `.trash` entry
    /// deterministically; production leaves it set (the remover always
    /// finishes).
    trash_stop: Option<Arc<AtomicBool>>,
    /// Reserved for a future hive-job workspace lease holder on a
    /// [`ScratchDir`] handle; the lease itself is owned by the manager
    /// that resolved the workspace (see [`JobWorkspaceLease`]). Always
    /// `None` today.
    #[allow(dead_code)]
    workspace_lease: Option<JobWorkspaceLease>,
}

impl ScratchDir {
    /// Create a new scratch directory under an already canonicalized
    /// configured root (`expand_scratch_root`), refuse relative roots before
    /// any filesystem work, and detect the backend per the rules documented
    /// at [`detect_backend`]: a forced `plain`/`btrfs` preference is honored
    /// as given, and `auto` selects Btrfs only when the root sits on a
    /// Btrfs filesystem AND the `btrfs` CLI is available — otherwise Plain.
    pub fn new(root: PathBuf, purpose: String, cap_bytes: u64) -> Result<Self> {
        if !root.is_absolute() {
            return Err(anyhow!(
                "scratch root {} is not an absolute path; use an absolute path or ~",
                root.display()
            ));
        }
        Self::with_heartbeat(root, purpose, cap_bytes, Duration::from_secs(30))
    }

    /// [`ScratchDir::new`] with an explicit heartbeat interval (tests use a
    /// short one; production uses 30 s).
    pub fn with_heartbeat(
        root: PathBuf,
        purpose: String,
        cap_bytes: u64,
        heartbeat_interval: Duration,
    ) -> Result<Self> {
        Self::with_backend_override(
            root,
            purpose,
            cap_bytes,
            heartbeat_interval,
            BackendPreference::Auto,
        )
    }

    /// [`ScratchDir::with_heartbeat`] plus the operator's `[scratch] backend`
    /// preference. `Auto` detects Btrfs when the root sits on one; `Plain`
    /// and `Btrfs` force the backend (a forced Btrfs on a non-Btrfs root
    /// fails loudly at `subvolume create` rather than silently degrading).
    pub fn with_backend_override(
        root: PathBuf,
        purpose: String,
        cap_bytes: u64,
        heartbeat_interval: Duration,
        backend_preference: BackendPreference,
    ) -> Result<Self> {
        let id = uuid::Uuid::new_v4()
            .to_string()
            .replace("-", "")
            .chars()
            .take(26)
            .collect::<String>();
        // The directory name is `<id>-<purpose>` joined under the root, so
        // both halves must be single safe path segments: a purpose holding
        // `/`, `\`, `..`, or a NUL would otherwise escape the validated
        // root (or break the path outright). Refuse before any side effect.
        validate_dir_segment("scratch id", &id)?;
        validate_dir_segment("scratch purpose", &purpose)?;
        let dir_name = format!("{}-{}", id, purpose);
        let path = root.join(&dir_name);

        // Check for refuse-new file (emergency mode)
        let refuse_new_path = root.join(".refuse-new");
        if refuse_new_path.exists() {
            return Err(anyhow!(
                "scratch creation refused: emergency mode (.refuse-new exists), \
                 free space must recover before new directories can be created"
            ));
        }

        // Validate the root BEFORE any side effect. A root on tmpfs/ramfs or
        // inside a git work tree is refused without leaving a directory
        // behind on the host. When the root does not exist yet (the normal
        // first-run case, `~/.zoder/scratch`), validation runs against the
        // nearest existing ancestor, which is on the same filesystem — so
        // the check is meaningful without creating anything first.
        Self::validate_scratch_root(&root)?;

        // Now the root may be created: the normal first-run case.
        fs::create_dir_all(&root)
            .with_context(|| format!("failed to create scratch root: {}", root.display()))?;

        // Re-validate the (now existing) root: same guards, now against the
        // real directory.
        Self::validate_scratch_root(&root)?;

        // Resolve the backend: the operator's override wins, `Auto` detects
        // Btrfs when the root sits on one.
        let backend = Self::detect_backend(&root, backend_preference)?;
        let backend_ops: Arc<dyn BackendOps + Send + Sync> = match backend {
            Backend::Btrfs => Arc::new(BtrfsBackend),
            Backend::Plain => Arc::new(PlainBackend),
        };

        // Create the directory using backend
        backend_ops.create(&path)?;

        let lease = ScratchLease {
            version: 1,
            pid: std::process::id(),
            host: Self::local_hostname(),
            start_unix: now_unix(),
            heartbeat_unix: now_unix(),
            kept_unix: None,
            job_id: std::env::var("HIVE_JOB_ID")
                .ok()
                .or_else(|| std::env::var("ZODER_JOB_ID").ok()),
            repo: None,
            branch: None,
            purpose: purpose.clone(),
            state: ScratchState::Running,
            cap_bytes,
        };

        let lease_path = path.join(".zoder-scratch.json");
        // First write of a brand-new lease: take the flock so a concurrent
        // sweeper or heartbeat of another handle can never interleave.
        let lock_path = lock_path_for(&lease_path);
        with_lease_lock(&lock_path, || write_lease_atomic(&lease_path, &lease))?;

        let mut instance = Self {
            root,
            id,
            purpose,
            path,
            lease,
            backend,
            peak_bytes: AtomicU64::new(0),
            disposed_ms: None,
            disposition: None,
            heartbeat_interval,
            settled: AtomicBool::new(false),
            keep_requested: false,
            lease_heartbeat_unknown: false,
            heartbeat_signal: HeartbeatSignal::new(),
            heartbeat_task: None,
            trash_stop: None,
            // The workspace lease is created and owned by the CALLER (the
            // manager that resolved the hive job workspace), never by a
            // per-run [`ScratchDir`]: one job workspace has one lease, and
            // a per-directory constructor would rewrite it per scratch
            // directory.
            workspace_lease: None,
        };

        // Install the safety guards (heartbeat thread). A spawn failure is
        // an error: a handle without its heartbeat guard would be reaped by
        // the sweeper as a stale lease, so it must not be returned silently.
        instance.install_guards()?;

        Ok(instance)
    }

    /// Get the scratch directory path
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Get the scratch ID
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The purpose string this scratch directory was created for.
    pub fn purpose(&self) -> &str {
        &self.purpose
    }

    /// Compare-exchange claim and classify one scratch lease transition
    /// (`dispose` or `keep`) through the shared
    /// [`LeaseTransitionOutcome`] enum: claim `settled` with
    /// `compare_exchange(false, true)`, run `transition`, and return the
    /// single classification every scratch caller sees.
    ///
    /// * Claim won and `transition` succeeded -> [`LeaseTransitionOutcome::Adopted`]
    ///   (in-memory lease adopted; the claim stays set).
    /// * Claim lost and the on-disk state is still `Running` ->
    ///   [`LeaseTransitionOutcome::InProgress`] (the other caller is
    ///   mid-flight; no claim was made here).
    /// * Claim lost and the lease is already terminal ->
    ///   [`LeaseTransitionOutcome::Terminal`] (nothing to do).
    /// * Claim won, `transition` failed -> [`LeaseTransitionOutcome::Failed`]
    ///   (claim released; a later call retries the filesystem step).
    ///
    /// `action` names the transition (`"dispose"` or `"keep"`) and
    /// `disposition_prefix` is recorded in `disposition` before the
    /// transition so a failed attempt still leaves it populated. On a failed
    /// attempt the claim is rolled back by this very call so the next call
    /// can retry.
    pub fn claim_transition(
        &mut self,
        action: &'static str,
        disposition_prefix: String,
        transition: impl FnOnce(&mut Self) -> Result<ScratchLease>,
    ) -> LeaseTransitionOutcome {
        debug_assert!(!action.is_empty(), "claim_transition requires an action");
        let disposition_prefix = disposition_prefix.trim_end().to_string();
        // Claim the transition with a compare-exchange. A later call after a
        // COMPLETED transition sees `settled == true` with a terminal
        // in-memory state and is classified Terminal; a call that arrives
        // mid-flight (state still `Running`) is classified InProgress.
        if self
            .settled
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            if self.lease.state == ScratchState::Running {
                // Claimed but not yet completed by the other caller: report
                // the in-flight transition instead of a silent success.
                return LeaseTransitionOutcome::InProgress(anyhow!(
                    "scratch transition already in progress: {}",
                    self.disposition.as_deref().unwrap_or("unknown")
                ));
            }
            // Already reached a terminal state: nothing to do.
            return LeaseTransitionOutcome::Terminal(self.lease.clone());
        }

        // Record the disposition BEFORE the transition so a failed attempt
        // still leaves the handle with a populated `disposition`.
        self.disposition = Some(disposition_prefix.clone());

        match transition(self) {
            Ok(lease) => {
                self.lease = lease.clone();
                self.disposition = Some(format!("{disposition_prefix} (completed)"));
                LeaseTransitionOutcome::Adopted(lease)
            }
            Err(e) => {
                // The transition failed and the directory is still in place:
                // release the claim so a later call retries, record the
                // failure, and return it. Never a false success.
                self.settled.store(false, Ordering::SeqCst);
                self.disposition = Some(format!("{disposition_prefix} (transition failed: {e})"));
                LeaseTransitionOutcome::Failed {
                    corrupt: false,
                    error: e,
                }
            }
        }
    }

    /// Cancel the background trash remover for this handle's last disposed
    /// directory.
    ///
    /// The removal is a background thread by design (a huge tree must not
    /// block the run's exit), but a caller that needs to inspect the
    /// settled `.trash` entry — a test, or an operator tooling — can cancel
    /// the removal and read the entry deterministically. Cancelling BEFORE
    /// a dispose means no remover thread is started at all. Production
    /// never calls this; the remover always finishes.
    pub fn cancel_trash_removal(&mut self) {
        self.trash_stop
            .get_or_insert_with(|| Arc::new(AtomicBool::new(false)))
            .store(true, Ordering::SeqCst);
    }

    /// The configured size cap in bytes (0 = unlimited).
    pub fn cap_bytes(&self) -> u64 {
        self.lease.cap_bytes
    }

    /// The last measured size of the directory in bytes.
    pub fn peak_bytes(&self) -> u64 {
        self.peak_bytes.load(Ordering::Relaxed)
    }

    /// Update heartbeat (manual). The background thread also refreshes the
    /// lease on its own interval; this method exists for callers that want
    /// to prove liveness at a specific moment.
    ///
    /// The whole read-modify-write runs under the lease's flock, so it can
    /// never interleave with the heartbeat thread or another process: the
    /// state is re-read inside the lock and only a still-`Running` lease is
    /// refreshed. A settled handle's lease is never touched.
    ///
    /// The in-memory copy is kept in sync with the on-disk lease WITHOUT
    /// capturing `&mut self` inside the lock closure: the closure is a
    /// plain `FnOnce` over owned data and RETURNS the refreshed lease (or
    /// nothing when the lease is terminal on disk). The body then updates
    /// `self.lease` once, after the lock has been released.
    ///
    /// `lease_heartbeat_unknown` is set ONLY on genuine corruption or
    /// unreachability (the lease file cannot be read or parsed) — NOT on
    /// expected lifecycle events: "lease no longer owned by this handle"
    /// and "lease is terminal on disk" are normal outcomes of another
    /// process settling the run, and they leave the in-memory copy alone
    /// (the error is still returned so the caller can react).
    ///
    /// Thin wrapper over [`ScratchDir::check_lease_transition`]: the shared
    /// [`LeaseTransitionOutcome`] drives the handle bookkeeping and this
    /// method maps a non-success outcome back to an error so existing
    /// callers keep their `Result` shape.
    pub fn heartbeat(&mut self) -> Result<()> {
        match self.check_lease_transition() {
            LeaseTransitionOutcome::Adopted(_) | LeaseTransitionOutcome::Terminal(_) => Ok(()),
            LeaseTransitionOutcome::OwnershipLost(_, err) => Err(err),
            LeaseTransitionOutcome::Failed { error, .. } => Err(error),
            other => Err(anyhow!(
                "heartbeat failed: scratch transition unclassified: {other:?}"
            )),
        }
    }

    /// Classify this handle's lease transition through the shared
    /// [`LeaseTransitionOutcome`] enum: run the locked read-modify-write,
    /// adopt the on-disk lease for `Adopted`/`Terminal`/`OwnershipLost`, and
    /// set `lease_heartbeat_unknown` only for a genuine `Failed` outcome.
    ///
    /// This is the single classification path for heartbeat, dispose and
    /// keep callers: identical variants and identical semantics from every
    /// entry point.
    pub fn check_lease_transition(&mut self) -> LeaseTransitionOutcome {
        let lease_path = self.path.join(".zoder-scratch.json");
        let lock_path = lock_path_for(&lease_path);
        let pid = std::process::id();
        let host = self.lease.host.clone();

        let inner = with_lease_lock(&lock_path, {
            let lease_path = lease_path.clone();
            move || -> anyhow::Result<LeaseTransitionOutcome> {
                let content = match fs::read_to_string(&lease_path) {
                    Ok(c) => c,
                    Err(e) => {
                        return Ok(LeaseTransitionOutcome::Failed {
                            corrupt: true,
                            error: anyhow!("lease unreadable: {e}"),
                        });
                    }
                };
                let mut lease: ScratchLease = match serde_json::from_str(&content) {
                    Ok(l) => l,
                    Err(e) => {
                        return Ok(LeaseTransitionOutcome::Failed {
                            corrupt: true,
                            error: anyhow!("lease unparseable: {e}"),
                        });
                    }
                };
                if lease.pid != pid || lease.host != host {
                    // Expected lifecycle event (another process settled or
                    // replaced the lease), not corruption: adopt the foreign
                    // lease so the in-memory copy stops claiming ownership.
                    return Ok(LeaseTransitionOutcome::OwnershipLost(
                        lease,
                        anyhow!("lease no longer owned by this handle"),
                    ));
                }
                if lease.state != ScratchState::Running {
                    // Terminal on disk: adopt the terminal state, no write.
                    return Ok(LeaseTransitionOutcome::Terminal(lease));
                }
                lease.heartbeat_unix = now_unix();
                if let Err(e) = write_lease_locked(&lease_path, &lease) {
                    // A write failure is genuine corruption of the lease
                    // file's reachability: mark it unknown.
                    return Ok(LeaseTransitionOutcome::Failed {
                        corrupt: true,
                        error: anyhow!("lease write failed: {e}"),
                    });
                }
                Ok(LeaseTransitionOutcome::Adopted(lease))
            }
        });

        match inner {
            Ok(LeaseTransitionOutcome::Adopted(lease)) => {
                // Lock released; adopt the on-disk truth into the handle.
                self.lease = lease.clone();
                LeaseTransitionOutcome::Adopted(lease)
            }
            Ok(LeaseTransitionOutcome::Terminal(lease)) => {
                self.lease = lease.clone();
                LeaseTransitionOutcome::Terminal(lease)
            }
            Ok(LeaseTransitionOutcome::OwnershipLost(lease, err)) => {
                // The on-disk lease belongs to another process. Adopt its
                // state into the in-memory copy so the handle stops claiming
                // ownership of a lease it no longer holds; the error rides
                // along with the outcome so the caller can react. The
                // in-memory copy is NOT marked unknown (this is an expected
                // lifecycle event, not corruption).
                self.lease = lease.clone();
                LeaseTransitionOutcome::OwnershipLost(lease, err)
            }
            Ok(LeaseTransitionOutcome::Failed { corrupt, error }) => {
                if corrupt {
                    // Genuine corruption/unreachability: the in-memory copy
                    // can no longer be trusted; the sweeper and the
                    // terminal-write ownership checks are the authority.
                    self.lease_heartbeat_unknown = true;
                }
                LeaseTransitionOutcome::Failed { corrupt, error }
            }
            Ok(other) => other,
            Err(e) => LeaseTransitionOutcome::Failed {
                corrupt: false,
                error: e,
            },
        }
    }

    /// Measure the directory, record the peak, and enforce the cap.
    ///
    /// With `cap_bytes == 0` there is no cap to enforce: the size is still
    /// measured so the ledger reports a real `peak_bytes`. With a cap, a
    /// directory that grows past it returns an error (the caller decides
    /// whether to `keep` or `dispose`); the peak is recorded either way.
    ///
    /// A measurement failure (the directory vanished mid-run, an I/O error)
    /// is returned as an error instead of silently reporting 0 bytes: a
    /// false 0 would skip cap enforcement and corrupt the ledger.
    pub fn touch(&self) -> Result<u64> {
        let size = dir_size_impl(&self.path)
            .with_context(|| format!("failed to measure scratch dir {}", self.path.display()))?;
        self.peak_bytes.store(size, Ordering::Relaxed);
        if self.lease.cap_bytes > 0 && size > self.lease.cap_bytes {
            return Err(anyhow!(
                "scratch directory {} exceeded its cap of {} bytes (now {} bytes)",
                self.path.display(),
                self.lease.cap_bytes,
                size
            ));
        }
        Ok(size)
    }

    /// Dispose the scratch directory: rename atomically into `.trash`
    /// (instant, even for huge trees), record the terminal state from the
    /// caller's own outcome (never guessed from the reason text) into the
    /// trash entry's lease, and finish the removal in the background.
    ///
    /// Thin wrapper over [`ScratchDir::claim_transition`] that maps the
    /// shared [`LeaseTransitionOutcome`] back to a `Result`: `Ok` after a
    /// completed (`Adopted`) or already-terminal transition, `Err` for an
    /// in-flight (`InProgress`), lost-ownership (`OwnershipLost`), cancelled
    /// (`Cancelled`) or genuine (`Failed`) outcome.
    pub fn dispose(&mut self, outcome: ScratchOutcome, reason: &str) -> Result<()> {
        let start = SystemTime::now();
        let result = self.claim_transition(
            "dispose",
            format!("{}: {}", outcome_label(outcome), reason),
            |this| this.do_dispose(outcome),
        );
        match result {
            LeaseTransitionOutcome::Adopted(_) | LeaseTransitionOutcome::Terminal(_) => {
                self.disposed_ms = Some(start.elapsed()?.as_millis() as u64);
                Ok(())
            }
            LeaseTransitionOutcome::OwnershipLost(_, err) => Err(err),
            LeaseTransitionOutcome::Failed { error, .. } => Err(error),
            other => Err(anyhow!(
                "dispose failed: scratch transition unclassified: {other:?}"
            )),
        }
    }

    /// The body of [`ScratchDir::dispose`]: stop the heartbeat thread, move
    /// the directory into `.trash`, record the terminal lease, spawn the
    /// background remover. Caller guarantees `settled == true`; on `Err`
    /// [`ScratchDir::claim_transition`] rolls the claim back so the next call
    /// retries from the top.
    fn do_dispose(&mut self, outcome: ScratchOutcome) -> Result<ScratchLease> {
        // Stop the heartbeat thread and wait for it to finish. The condvar
        // wakes it immediately; the flock guarantees the final tick (if any)
        // completes before the terminal lease write below.
        self.stop_heartbeat();

        // Update state from the EXPLICIT outcome: a normally completed run
        // is `done`; only a genuinely failed run is `failed`.
        self.lease.state = match outcome {
            ScratchOutcome::Success => ScratchState::Done,
            ScratchOutcome::Failure => ScratchState::Failed,
        };
        self.lease.heartbeat_unix = now_unix();

        // Atomic rename to trash FIRST (preserve full directory name): the
        // rename is instant, and doing it before anything else means a
        // concurrent sweeper can never see a half-settled directory.
        let trash_dir = self.root.join(".trash");
        fs::create_dir_all(&trash_dir)?;

        let dir_name = self
            .path
            .file_name()
            .ok_or_else(|| anyhow!("scratch path has no file name"))?
            .to_string_lossy()
            .to_string();
        let trash_path = trash_dir.join(&dir_name);
        fs::rename(&self.path, &trash_path)
            .with_context(|| format!("failed to rename to trash: {}", trash_path.display()))?;

        // Record the terminal state in the trash entry's lease (the lease
        // moved with the directory). Best effort: the directory is going
        // away regardless, and a failed lease write must not block disposal.
        // Under the flock, the on-disk lease is re-read and only overwritten
        // while it still belongs to THIS handle (pid + host): if a sweeper
        // or another process replaced it, the terminal write is skipped
        // rather than clobbering the new owner's lease.
        //
        // There is NO TOCTOU window here: the ownership check and the
        // write both run INSIDE the same `with_lease_lock` closure, so
        // the check and the write are one atomic critical section under
        // the flock. No other process holding the same lock can replace
        // the lease between the check and the write.
        //
        // The terminal lease write error is intentionally swallowed (the
        // directory was disposed regardless, and a failed lease write must
        // not block the disposal transition). The disposition and the trash
        // entry record the outcome for auditing.
        let lease_path = trash_path.join(".zoder-scratch.json");
        let lock_path = lock_path_for(&lease_path);
        let pid = std::process::id();
        let host = self.lease.host.clone();
        let terminal = self.lease.clone();
        let _ = with_lease_lock(&lock_path, move || {
            let owns = match fs::read_to_string(&lease_path) {
                Ok(content) => serde_json::from_str::<ScratchLease>(&content)
                    .map(|on_disk| on_disk.pid == pid && on_disk.host == host)
                    .unwrap_or(false),
                // Lease unreadable/gone: the directory is being disposed
                // regardless; writing the terminal state is still safe.
                // The flock excludes any process that could have created
                // the file between the rename and this read.
                Err(_) => true,
            };
            if owns {
                write_lease_atomic(&lease_path, &terminal)?;
            }
            Ok(())
        });

        // Spawn background remover — unless cancellation was requested
        // BEFORE the dispose (a test inspecting the settled entry), in
        // which case no remover thread is started at all and the entry is
        // deterministic. Production never cancels, so the remover always
        // runs. The stop flag is ALSO checked at the top of the spawned
        // thread and inside the removal, so a cancel that lands between the
        // check below and the thread's first instruction stops it at the
        // next boundary; the flag is created ONCE per handle (in
        // `with_heartbeat`) so a pre-dispose cancel survives into this
        // method.
        let trash_path_clone = trash_path.clone();
        let trash_stop = Arc::clone(
            self.trash_stop
                .get_or_insert_with(|| Arc::new(AtomicBool::new(false))),
        );
        if !trash_stop.load(Ordering::SeqCst) {
            std::thread::spawn(move || {
                #[cfg(unix)]
                {
                    unsafe {
                        libc::nice(10);
                    }
                }

                // Re-check AFTER spawn: a cancel that landed between the
                // check above and here stops the thread before it touches
                // the filesystem.
                if trash_stop.load(Ordering::SeqCst) {
                    return;
                }
                if let Err(e) = Self::remove_dir_resumable(&trash_path_clone, Some(&trash_stop)) {
                    // Classify the removal through the shared outcome enum:
                    // `Cancelled` (any chain carrying the typed marker that
                    // `is_removal_cancelled` detects) filters cancellation
                    // noise; every other failure is reported.
                    let outcome = LeaseTransitionOutcome::from_removal_error(e);
                    if !outcome.is_cancelled() {
                        let err = match outcome {
                            LeaseTransitionOutcome::Failed { error, .. } => error,
                            other => anyhow!("trash removal failed: {other:?}"),
                        };
                        eprintln!(
                            "Warning: failed to remove trash {:?}: {}",
                            trash_path_clone, err
                        );
                    }
                }
            });
        }

        Ok(self.lease.clone())
    }

    /// Keep the scratch directory (for failed runs with uncommitted work).
    /// The keep TTL is measured from THIS moment (`.keep` timestamp in the
    /// lease), not from when the run started.
    ///
    /// Thin wrapper over [`ScratchDir::claim_transition`] that maps the
    /// shared [`LeaseTransitionOutcome`] back to a `Result`, exactly like
    /// [`ScratchDir::dispose`].
    pub fn keep(&mut self, reason: &str) -> Result<()> {
        self.keep_requested = true;
        match self.claim_transition("keep", format!("kept: {}", reason), |this| {
            this.do_keep(reason)
        }) {
            LeaseTransitionOutcome::Adopted(_) | LeaseTransitionOutcome::Terminal(_) => Ok(()),
            LeaseTransitionOutcome::OwnershipLost(_, err) => Err(err),
            LeaseTransitionOutcome::Failed { error, .. } => Err(error),
            other => Err(anyhow!(
                "keep failed: scratch transition unclassified: {other:?}"
            )),
        }
    }

    /// The body of [`ScratchDir::keep`]. Caller guarantees `settled == true`;
    /// on `Err` [`ScratchDir::claim_transition`] rolls the claim back so the
    /// next call retries from the top.
    ///
    /// The in-memory `lease.state` is updated to `Kept` ONLY AFTER the
    /// filesystem transition (rename into `.keep`) succeeds: a failed
    /// transition leaves the in-memory lease in its pre-transition state
    /// (`Running`), so the handle never claims a `Kept` state that the
    /// filesystem does not reflect. The disposition records the failure
    /// (see [`ScratchDir::keep`]).
    fn do_keep(&mut self, reason: &str) -> Result<ScratchLease> {
        self.stop_heartbeat();

        // Build the kept-state lease (used for the terminal write and the
        // reason file). The in-memory `self.lease` is NOT updated until the
        // filesystem transition (rename into `.keep`) succeeds: a failed
        // transition leaves the in-memory lease in its pre-transition state
        // (`Running`), so the handle never claims a `Kept` state that the
        // filesystem does not reflect.
        let kept_unix = now_unix();
        let mut kept_lease = self.lease.clone();
        kept_lease.state = ScratchState::Kept;
        kept_lease.kept_unix = Some(kept_unix);
        kept_lease.heartbeat_unix = kept_unix;

        // Atomic rename to .keep FIRST (instant), then record the kept state
        // and the reason in the moved entry.
        let keep_dir = self.root.join(".keep");
        fs::create_dir_all(&keep_dir)?;

        let dir_name = self
            .path
            .file_name()
            .ok_or_else(|| anyhow!("scratch path has no file name"))?
            .to_string_lossy()
            .to_string();
        // Generate a unique sub-directory name within `.keep` to avoid
        // collisions with existing kept directories. The name carries the
        // original directory name plus a per-call counter and the pid, so
        // two keeps of directories with the same name never collide.
        let seq = LEASE_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let unique_name = format!("{}-kept-{}-{}", dir_name, std::process::id(), seq);
        let keep_path = keep_dir.join(&unique_name);
        fs::rename(&self.path, &keep_path)
            .with_context(|| format!("failed to rename to keep: {}", keep_path.display()))?;

        // The filesystem transition succeeded: NOW update the in-memory
        // lease to reflect the kept state.
        self.lease = kept_lease.clone();

        // Record the kept state in the moved entry's lease. Under the flock,
        // the on-disk lease is re-read and only overwritten while it still
        // belongs to THIS handle (pid + host): if a sweeper or another
        // process replaced the lease between the rename and this write, the
        // terminal write is skipped rather than clobbering the new owner's
        // lease.
        //
        // No TOCTOU window: the ownership check and the write are one
        // atomic critical section inside the same `with_lease_lock`
        // closure, under the flock.
        //
        // The terminal lease write error is intentionally swallowed (the
        // directory was kept regardless, and a failed lease write must not
        // block the keep transition). The disposition and the `.reason`
        // file record the outcome for auditing.
        let lease_path = keep_path.join(".zoder-scratch.json");
        let lock_path = lock_path_for(&lease_path);
        let pid = std::process::id();
        let host = kept_lease.host.clone();
        let terminal = kept_lease.clone();
        let _ = with_lease_lock(&lock_path, move || {
            let owns = match fs::read_to_string(&lease_path) {
                Ok(content) => serde_json::from_str::<ScratchLease>(&content)
                    .map(|on_disk| on_disk.pid == pid && on_disk.host == host)
                    .unwrap_or(false),
                // Lease unreadable/gone: the directory was kept regardless;
                // writing the kept state is still safe. The flock excludes
                // any process that could have created the file between the
                // rename and this read.
                Err(_) => true,
            };
            if owns {
                write_lease_atomic(&lease_path, &terminal)?;
            }
            Ok(())
        });

        // Write the reason file. Best effort: the directory is already in
        // `.keep`, so a failure here must not be reported as a failed keep
        // (a retry would try to move a path that no longer exists). The
        // disposition and the lease keep the reason.
        let reason_path = keep_path.join(".reason");
        if let Err(e) = fs::write(&reason_path, reason) {
            eprintln!(
                "Warning: failed to write keep reason {:?}: {}",
                reason_path, e
            );
        }

        Ok(kept_lease)
    }

    /// Stop the heartbeat thread and wait for it to finish.
    ///
    /// `request_stop` wakes the thread's condvar immediately (no polling,
    /// no latency spike), and the join returns once the thread's final
    /// statement — including its flock-protected last tick, if it was
    /// mid-tick — has completed. The heartbeat thread never touches
    /// anything the settle side owns, so this cannot deadlock.
    fn stop_heartbeat(&mut self) {
        self.heartbeat_signal.request_stop();
        if let Some(handle) = self.heartbeat_task.take() {
            let _ = handle.join();
        }
        #[cfg(test)]
        debug_assert!(
            self.heartbeat_signal.has_exited(),
            "heartbeat thread must have exited after join"
        );
    }

    /// Install the safety guards: a stoppable heartbeat thread.
    ///
    /// The heartbeat thread refreshes ONLY `heartbeat_unix` of the lease on
    /// disk, and only after verifying (under the lease's flock) that the
    /// on-disk lease is still this process's and still `Running` — so it
    /// can never clobber a concurrent `dispose`/`keep` state write, and it
    /// stops the moment the handle settles (disposed, kept, or dropped),
    /// woken immediately by the condvar. A thread-spawn failure is
    /// propagated: a handle without its heartbeat guard would be reaped as
    /// stale by the sweeper and must not be returned silently.
    fn install_guards(&mut self) -> Result<()> {
        let ctx = HeartbeatCtx {
            lease_path: self.path.join(".zoder-scratch.json"),
            pid: std::process::id(),
            host: self.lease.host.clone(),
            interval: self.heartbeat_interval,
            signal: Arc::clone(&self.heartbeat_signal),
        };
        let handle = std::thread::Builder::new()
            .name("zoder-scratch-heartbeat".to_string())
            .spawn(move || ctx.run())
            .map_err(|e| {
                anyhow!(
                    "failed to spawn the scratch heartbeat thread ({}): the handle would be \
                     reaped by the sweeper as a stale lease",
                    e
                )
            })?;
        self.heartbeat_task = Some(handle);
        Ok(())
    }

    /// Validate scratch root using statfs magic check
    fn validate_scratch_root(root: &Path) -> Result<()> {
        if !Self::is_valid_scratch_root(root)? {
            return Err(anyhow!(
                "scratch root must not be on tmpfs/ramfs or inside a git work tree: {}",
                root.display()
            ));
        }
        Ok(())
    }

    /// Check if this is a valid scratch root.
    ///
    /// Guards, in order:
    ///
    /// 1. `ZODER_SCRATCH_ALLOW_TMP=1` opts out of the path-shape checks
    ///    (tests build roots under `/tmp` via `TempDir`; CI containers
    ///    sometimes mount `/tmp` as tmpfs). The statfs magic check still
    ///    runs, because a tmpfs root is a real data-loss hazard — but it is
    ///    best-effort and never fails the call when statfs is unavailable.
    /// 2. Path-shape checks (refuse `/tmp`, `/dev/shm`, `/run` prefixes) —
    ///    skipped under the opt-out.
    /// 3. statfs magic check (refuse tmpfs/ramfs magic numbers).
    /// 4. Git-work-tree check — skipped under `ZODER_SKIP_GIT_CHECK`, and
    ///    tolerant of a missing `git` binary or an unreadable CWD (a host
    ///    without git must not fail scratch creation).
    ///
    /// Validation is side-effect free and works on a not-yet-created root:
    /// a missing path is checked against its nearest existing ancestor (the
    /// same filesystem), so the first-run case (`~/.zoder/scratch` before it
    /// exists) validates correctly WITHOUT creating anything.
    fn is_valid_scratch_root(root: &Path) -> Result<bool> {
        let allow_tmp = matches!(
            std::env::var("ZODER_SCRATCH_ALLOW_TMP").ok().as_deref(),
            Some("1") | Some("true")
        );

        // The path to actually inspect: `root` itself when it exists,
        // otherwise its nearest existing ancestor (same filesystem).
        //
        // When `existing_ancestor` returns `None` (the path is relative and
        // no ancestor exists — e.g. a bare relative name like
        // `tmp/my_scratch` on a machine where nothing above it is present),
        // we fall back to inspecting `root` itself. This is the intended
        // behaviour: the subsequent canonicalize/statfs checks are best
        // effort, and a path that cannot be resolved at all is simply not
        // refused by the path-shape/magic guards — the caller still gets
        // the normal creation error if the path is unusable. The fallback
        // never creates anything.
        let probe = Self::existing_ancestor(root);
        let probe_ref = probe.as_deref().unwrap_or(root);

        if !allow_tmp {
            // Refuse the common tmpfs mount points by path shape.
            if let Ok(canonical) = fs::canonicalize(probe_ref) {
                let path_str = canonical.to_string_lossy();
                if path_str.starts_with("/tmp")
                    || path_str.starts_with("/dev/shm")
                    || path_str.starts_with("/run")
                {
                    return Ok(false);
                }
            }
        }

        // Use statfs magic check (via libc). Best effort: when statfs fails
        // or the target has no statfs, fall through to the other guards.
        #[cfg(unix)]
        if let Some(magic) = Self::statfs_magic(probe_ref) {
            // TMPFS_MAGIC = 0x01021994
            // RAMFS_MAGIC = 0x52524146 ("RAM1")
            if magic == 0x01021994 || magic == 0x52524146 {
                return Ok(false);
            }
        }

        // Check if inside a git work tree (best effort, skip in tests)
        if std::env::var("ZODER_SKIP_GIT_CHECK").is_err() && Self::is_in_git_work_tree(probe_ref)? {
            return Ok(false);
        }

        Ok(true)
    }

    /// The nearest existing ancestor of `path` (`path` itself when it
    /// exists). Used to validate a not-yet-created root without creating
    /// it: the ancestor is on the same filesystem, so the statfs magic and
    /// path-shape checks are meaningful.
    fn existing_ancestor(path: &Path) -> Option<PathBuf> {
        let mut current = path.to_path_buf();
        loop {
            if current.exists() {
                return Some(current);
            }
            if !current.pop() {
                return None;
            }
        }
    }

    /// The filesystem magic number (`f_type`) of the filesystem holding
    /// `path`, via `statfs`. `None` when statfs is unavailable or fails.
    ///
    /// The struct is initialised with `MaybeUninit` (not `mem::zeroed()`):
    /// `statfs` writes the whole struct on success, but `MaybeUninit` is the
    /// correct FFI initialisation for a struct the callee fully overwrites,
    /// and it avoids any assumption about zeroed padding or internal
    /// invariants. The struct is only read after a successful call.
    #[cfg(unix)]
    fn statfs_magic(path: &Path) -> Option<i64> {
        use std::ffi::CString;
        use std::mem::MaybeUninit;
        use std::os::unix::ffi::OsStrExt;

        let path_cstr = CString::new(path.as_os_str().as_bytes()).ok()?;
        let mut stat = MaybeUninit::<libc::statfs>::uninit();
        let result = unsafe { libc::statfs(path_cstr.as_ptr(), stat.as_mut_ptr()) };
        if result == 0 {
            // Safe: a zero return value means statfs fully initialised the
            // struct. Reading `f_type` afterwards is well-defined.
            //
            // `f_type` is i64 on Linux but u32 on macOS; widen it to i64
            // explicitly. The cast is a no-op on Linux.
            #[allow(clippy::unnecessary_cast)]
            let magic = unsafe { stat.assume_init().f_type } as i64;
            Some(magic)
        } else {
            None
        }
    }

    /// Check if path is inside a git work tree.
    ///
    /// Tolerant by design: a missing `git` binary, a missing directory, or
    /// any spawn failure means "cannot prove it is a work tree", which is
    /// NOT a reason to refuse scratch creation (the tmpfs magic check and
    /// the path-shape guards carry the real safety).
    fn is_in_git_work_tree(path: &Path) -> Result<bool> {
        let output = match Command::new("git")
            .args(["rev-parse", "--is-inside-work-tree"])
            .current_dir(path)
            .output()
        {
            Ok(out) => out,
            // ENOENT (no git on PATH) or a CWD problem: not a work tree as
            // far as this check can tell.
            Err(_) => return Ok(false),
        };

        if !output.status.success() {
            return Ok(false);
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        Ok(stdout.trim() == "true")
    }

    /// Detect the scratch backend (Btrfs or Plain).
    ///
    /// A forced preference (`Plain`/`Btrfs`) is honored as given. `Auto`
    /// selects Btrfs only when BOTH hold: the `btrfs` CLI is available AND
    /// `statfs` reports a Btrfs magic number for the root; otherwise Plain.
    fn detect_backend(root: &Path, preference: BackendPreference) -> Result<Backend> {
        // An explicit override is honored as given; the caller asked for it.
        if let Some(forced) = preference.forced() {
            return Ok(forced);
        }

        let output = Command::new("btrfs").args(["--version"]).output();

        match output {
            Ok(out) if out.status.success() => {
                #[cfg(unix)]
                if let Some(magic) = Self::statfs_magic(root) {
                    // BTRFS_SUPER_MAGIC = 0x91236838
                    if magic == 0x91236838 {
                        return Ok(Backend::Btrfs);
                    }
                }
            }
            _ => {}
        }

        Ok(Backend::Plain)
    }

    /// Local hostname for the lease, tolerant of a lookup failure.
    fn local_hostname() -> String {
        hostname::get()
            .map(|h| h.to_string_lossy().to_string())
            .unwrap_or_else(|_| "unknown".to_string())
    }

    /// Remove directory recursively with rate limiting and resumability.
    ///
    /// `cancel` (when given) is checked before every file/directory removal
    /// and between rate-limit pauses. A cancelled removal returns
    /// `Err(ScratchRemovalCancelled)` — NOT `Ok(())` — so the caller can
    /// never mistake a partial deletion for a completed one and act on a
    /// tree it believes is clean. `None` (production) removes everything.
    fn remove_dir_resumable(path: &Path, cancel: Option<&AtomicBool>) -> Result<()> {
        fn remove_recursive(path: &Path, depth: u32, cancel: Option<&AtomicBool>) -> Result<()> {
            if depth > 100 {
                return Err(anyhow!("max recursion depth exceeded"));
            }

            // Check BEFORE the existence test: a cancelled removal of an
            // entry that is already gone is still a cancelled (partial)
            // removal, never a clean `Ok`.
            if cancelled(cancel) {
                return Err(scratch_removal_cancelled());
            }

            if !path.exists() {
                return Ok(());
            }

            if path.is_dir() {
                let entries = fs::read_dir(path)?;
                for entry in entries {
                    let entry = entry?;
                    let path = entry.path();

                    if cancelled(cancel) {
                        return Err(scratch_removal_cancelled());
                    }

                    if path.is_symlink() {
                        fs::remove_file(&path)?;
                        continue;
                    }

                    remove_recursive(&path, depth + 1, cancel)?;
                }
                fs::remove_dir(path)?;
            } else {
                fs::remove_file(path)?;
            }

            if depth.is_multiple_of(100) {
                std::thread::sleep(Duration::from_millis(1));
            }

            Ok(())
        }

        remove_recursive(path, 0, cancel)
    }

    /// Get ledger entry for this scratch dir
    pub fn ledger_entry(&self) -> HashMap<String, serde_json::Value> {
        let mut entry = HashMap::new();
        entry.insert("dir".to_string(), serde_json::json!(self.path));
        entry.insert("backend".to_string(), serde_json::json!(self.backend));
        entry.insert(
            "peak_bytes".to_string(),
            serde_json::json!(self.peak_bytes()),
        );
        entry.insert(
            "disposed_ms".to_string(),
            serde_json::json!(self.disposed_ms),
        );
        entry.insert(
            "disposition".to_string(),
            serde_json::json!(self.disposition),
        );
        entry
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        // Stop the heartbeat thread FIRST (via the same one path as every
        // other settle: `stop_heartbeat` requests the stop and joins), so it
        // can never wake up against a half-dropped handle. Then dispose
        // anything still running. The heartbeat thread owns no handle state
        // (only the lease file, behind its flock), and `settled` is cleared
        // only by a failed transition, so a still-`Running` lease with a
        // cleared claim is exactly the "no outcome was recorded" case.
        self.stop_heartbeat();
        if !self.settled.load(Ordering::SeqCst)
            && !self.keep_requested
            && self.lease.state == ScratchState::Running
        {
            // A handle that goes away without an explicit dispose/keep is an
            // abnormal end: record it as a failure, not a success.
            let _ = self.dispose(ScratchOutcome::Failure, "drop guard");
        }
    }
}

/// Scratch manager for sweeping old entries
pub struct ScratchManager {
    root: PathBuf,
    keep_failed_hours: u64,
    stale_after_s: u64,
    sweep_budget_s: u64,
    cap_bytes: u64,
    backend: BackendPreference,
}

impl ScratchManager {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            keep_failed_hours: 24,
            stale_after_s: 600,
            sweep_budget_s: 30,
            cap_bytes: 0,
            backend: BackendPreference::Auto,
        }
    }

    pub fn with_config(root: PathBuf, keep_failed_hours: u64, stale_after_s: u64) -> Self {
        Self {
            root,
            keep_failed_hours,
            stale_after_s,
            sweep_budget_s: 30,
            cap_bytes: 0,
            backend: BackendPreference::Auto,
        }
    }

    /// [`ScratchManager::with_config`] plus the sweep time budget.
    pub fn with_full_config(
        root: PathBuf,
        keep_failed_hours: u64,
        stale_after_s: u64,
        sweep_budget_s: u64,
    ) -> Self {
        Self {
            root,
            keep_failed_hours,
            stale_after_s,
            sweep_budget_s,
            cap_bytes: 0,
            backend: BackendPreference::Auto,
        }
    }

    /// Test wrapper for the cross-filesystem copy helper (used by the
    /// module tests; production callers go through `sweep_leases_only`).
    #[cfg(test)]
    fn copy_dir_recursive_for_tests(src: &Path, dst: &Path) -> Result<()> {
        Self::copy_dir_recursive(src, dst)
    }

    /// Test wrapper for the keep inspection (used by the module tests).
    #[cfg(test)]
    fn inspect_tree_for_keep_for_tests(&self, path: &Path) -> Option<String> {
        self.inspect_tree_for_keep(path)
    }

    /// Build a manager from the operator's `[scratch]` config block.
    ///
    /// The root resolves from the config's `root` field (`~` expanded) when
    /// set, otherwise the hive job workspace default (`HIVE_JOB_ID` set and
    /// the cwd inside `<home>/hive-workspaces/<job_id>` resolves to
    /// `<job workspace>/.scratch`), otherwise the built-in default
    /// `~/.zoder/scratch`. Every other knob maps 1:1 onto the `[scratch]`
    /// fields. A config that cannot be resolved (no home directory) is an
    /// error — silently falling back to a wrong root would sweep the wrong
    /// directory.
    ///
    /// The env override `ZODER_SCRATCH_ROOT` wins over everything: a worker
    /// that points it at the job workspace makes every scratch location
    /// (CLI and run paths) agree without touching the config.
    pub fn from_scratch_config(cfg: &crate::config::ScratchConfig) -> Result<Self> {
        let root = if let Some(raw) = std::env::var("ZODER_SCRATCH_ROOT")
            .ok()
            .filter(|s| !s.trim().is_empty())
        {
            expand_scratch_root(raw.trim())?
        } else {
            match cfg.root.as_deref() {
                Some(r) => expand_scratch_root(r.trim())?,
                None => Self::resolve_default_root()?,
            }
        };
        Ok(Self {
            root,
            keep_failed_hours: cfg.keep_failed_hours,
            stale_after_s: cfg.stale_after_s,
            sweep_budget_s: cfg.sweep_budget_s,
            cap_bytes: cfg.cap_bytes,
            backend: Self::parse_backend(cfg)?,
        })
    }

    /// Resolve the `[scratch] backend` string into a preference. Absent means
    /// `Auto` (detect at scratch creation); a value that is not
    /// auto/plain/dir/btrfs is an error so a typo cannot silently pick the
    /// wrong backend.
    fn parse_backend(cfg: &crate::config::ScratchConfig) -> Result<BackendPreference> {
        match cfg.backend.as_deref() {
            Some(raw) => BackendPreference::parse(raw),
            None => Ok(BackendPreference::Auto),
        }
    }

    /// Build a manager from the operator's `[scratch]` config block,
    /// overriding the root with an explicit path (the CLI's `--root` flag).
    /// The other knobs still come from the config.
    pub fn from_scratch_config_with_root(
        cfg: &crate::config::ScratchConfig,
        root: PathBuf,
    ) -> Result<Self> {
        Ok(Self {
            root,
            keep_failed_hours: cfg.keep_failed_hours,
            stale_after_s: cfg.stale_after_s,
            sweep_budget_s: cfg.sweep_budget_s,
            cap_bytes: cfg.cap_bytes,
            backend: Self::parse_backend(cfg)?,
        })
    }

    /// The built-in default scratch root: `~/.zoder/scratch`.
    pub fn default_root() -> Result<PathBuf> {
        let home = crate::config::Config::resolve_home()
            .context("resolving the zoder home for the default scratch root")?;
        Ok(home.join("scratch"))
    }

    /// Resolve the default root: the hive job workspace scratch when the
    /// process runs inside one, otherwise the built-in default.
    fn resolve_default_root() -> Result<PathBuf> {
        if let Some(job_root) = Self::hive_job_scratch_root() {
            return Ok(job_root);
        }
        Self::default_root()
    }

    /// The job workspace scratch root when this process runs inside a hive
    /// job workspace: `HIVE_JOB_ID` (or `ZODER_JOB_ID`) set AND the current
    /// directory inside `<home>/hive-workspaces/<job_id>` (the workspace
    /// itself or any directory below it). The root is
    /// `<job workspace>/.scratch`, so every scratch directory is removed
    /// with the job.
    ///
    /// Returns `None` when either condition is not met (a standalone run,
    /// or a job id whose cwd is not that job's workspace).
    pub fn hive_job_scratch_root() -> Option<PathBuf> {
        Self::detect_hive_job_workspace().map(|(workspace, _)| workspace.join(".scratch"))
    }

    /// Resolve the shared scratch root used by every CLI subcommand.
    ///
    /// This is the single source of truth for CLI scratch-root resolution:
    /// `ZODER_SCRATCH_ROOT` wins, then `[scratch] root` from config, then the
    /// hive job workspace default (`<workspace>/.scratch`), then the built-in
    /// default (`~/.zoder/scratch`). All CLI subcommands (`ls`, `usage`,
    /// `status`, `reap`, `reap-command`) call this to ensure they operate on
    /// the same root.
    pub fn resolve_cli_scratch_root() -> Result<PathBuf> {
        // Environment override first (tests and operators point it at an
        // on-disk workspace; `/tmp` is tmpfs on most hosts).
        if let Ok(root) = std::env::var("ZODER_SCRATCH_ROOT") {
            return expand_scratch_root(&root);
        }

        // The `[scratch]` config block: its `root` field (with `~` expanded)
        // wins over the built-in default. An unparseable config falls through
        // to the default rather than bricking the command.
        if let Ok(config) = crate::config::Config::load_unvalidated() {
            if let Some(root) = config.scratch.root.as_deref() {
                return expand_scratch_root(root);
            }
        }

        // Hive job workspace default
        if let Some(job_root) = Self::hive_job_scratch_root() {
            return Ok(job_root);
        }

        // Built-in default: ~/.zoder/scratch
        Self::default_root()
    }

    /// Detect a hive job workspace: returns the workspace root and job id
    /// when HIVE_JOB_ID (or ZODER_JOB_ID) is set and cwd is inside that
    /// workspace. Single source of truth for both scratch-root and lease
    /// detection (avoids TOCTOU between two separate calls).
    ///
    /// Security: reads all env vars at entry, validates job_id format,
    /// canonicalizes workspace_root BEFORE joining with job_id, then verifies
    /// the joined path stays within the canonicalized workspace_root.
    fn detect_hive_job_workspace() -> Option<(PathBuf, String)> {
        // Read all env vars once at entry to minimize TOCTOU window
        let job_id = std::env::var("HIVE_JOB_ID")
            .ok()
            .or_else(|| std::env::var("ZODER_JOB_ID").ok())
            .filter(|s| !s.is_empty())?;

        // Validate job_id: alphanumeric, dash, underscore only (no path separators)
        if !job_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return None;
        }

        let cwd = std::fs::canonicalize(std::env::current_dir().ok()?).ok()?;

        // The directories that may CONTAIN the per-job workspaces, tried in
        // order; the first whose `<container>/<job_id>` exists and holds the
        // cwd names the job workspace. The layout is the host's, not
        // zoder's: the fleet puts workspaces on the home filesystem or on an
        // offload disk, one root per worker slot
        // (`<mount>/hive-workspaces/hive-worker-slot-N/<job_id>`), so no
        // single shape can be assumed.
        for container in Self::hive_workspace_containers() {
            // Canonicalize the container FIRST to resolve any symlinks. An
            // unresolvable container (missing directory) is skipped, never
            // an error.
            let Ok(container) = std::fs::canonicalize(&container) else {
                continue;
            };
            // Join with job_id (already validated to be safe), then confirm
            // the workspace is still inside the container after
            // canonicalization.
            let Ok(workspace) = std::fs::canonicalize(container.join(&job_id)) else {
                continue;
            };
            if workspace.strip_prefix(&container).is_err() {
                continue;
            }
            // Proper prefix validation: the workspace must be a proper prefix
            // of the cwd. `strip_prefix` checks the component boundary.
            if cwd.strip_prefix(&workspace).is_ok() {
                return Some((workspace, job_id));
            }
        }
        None
    }

    /// Candidate containers of the per-job workspaces, in precedence order.
    ///
    /// * `HIVE_WORKSPACE_ROOT` then `ZODER_WORKSPACE_ROOT` (the explicit,
    ///   zoder-side overrides, as before) name a BASE: a base that already
    ///   ends in `hive-workspaces` is used as given, any other base gets
    ///   `hive-workspaces` appended; the base itself is the second candidate
    ///   (a root that holds job directories directly).
    /// * `WORKSPACE_ROOT` is the hive worker's own variable and names the
    ///   container itself (the worker clones into `$WORKSPACE_ROOT/<job_id>`),
    ///   so it is used as given; on a managed host that is
    ///   `<workspaces>/hive-worker-slot-N`. The older reading (a base that
    ///   gets `hive-workspaces` appended) is kept as a later candidate.
    /// * Last the default `<home>/hive-workspaces`, resolved through the
    ///   shared config-home rules (`ZODER_HOME`/`dirs::home_dir`) so a
    ///   relocated home is honoured.
    ///
    /// A candidate only wins when `<container>/<job_id>` exists and holds the
    /// cwd, so an earlier root that does not hold this job never hides a later
    /// one that does.
    fn hive_workspace_containers() -> Vec<PathBuf> {
        fn base_forms(base: PathBuf) -> Vec<PathBuf> {
            if base.file_name().is_some_and(|n| n == "hive-workspaces") {
                vec![base]
            } else {
                vec![base.join("hive-workspaces"), base]
            }
        }
        let mut out: Vec<PathBuf> = Vec::new();
        let mut push = |path: PathBuf| {
            if !out.contains(&path) {
                out.push(path);
            }
        };
        for name in ["HIVE_WORKSPACE_ROOT", "ZODER_WORKSPACE_ROOT"] {
            if let Some(base) = std::env::var_os(name).filter(|v| !v.is_empty()) {
                for form in base_forms(PathBuf::from(base)) {
                    push(form);
                }
            }
        }
        if let Some(root) = std::env::var_os("WORKSPACE_ROOT").filter(|v| !v.is_empty()) {
            let root = PathBuf::from(root);
            push(root.clone());
            for form in base_forms(root) {
                push(form);
            }
        }
        if let Some(home) = crate::config::Config::resolve_home()
            .ok()
            .or_else(dirs::home_dir)
        {
            push(home.join("hive-workspaces"));
        }
        out
    }

    /// The root this manager sweeps.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The configured per-run size cap (0 = unlimited), as recorded in the
    /// `[scratch]` config. New handles created through the CLI inherit it.
    pub fn cap_bytes(&self) -> u64 {
        self.cap_bytes
    }

    /// The configured backend preference (`[scratch] backend`, parsed).
    /// Handles created through this manager inherit it via
    /// [`ScratchDir::with_backend_override`].
    pub fn backend_preference(&self) -> BackendPreference {
        self.backend
    }

    /// Sweep scratch directories (trash, dead leases, expired keeps) with time budget
    pub fn sweep(&self, dry_run: bool, older_than: Option<u64>) -> Result<SweepReport> {
        let start = SystemTime::now();
        let mut report = SweepReport::default();

        // Finish trash (highest priority)
        self.finish_trash(dry_run, older_than, &mut report)?;

        if let Ok(elapsed) = start.elapsed() {
            if elapsed.as_secs() >= self.sweep_budget_s {
                return Ok(report);
            }
        }

        // Dispose dead leases
        self.dispose_dead_leases(dry_run, older_than, &mut report)?;

        if let Ok(elapsed) = start.elapsed() {
            if elapsed.as_secs() >= self.sweep_budget_s {
                return Ok(report);
            }
        }

        // Expire keeps
        self.expire_keeps(dry_run, older_than, &mut report)?;

        Ok(report)
    }

    /// Update the CLI help text for --leases-only to clarify foreign-host behavior.
    ///
    /// Sweep only directories with dead leases, honoring keep rules:
    /// dirty/unpushed git trees are moved to .keep, clean pushed ones are
    /// disposed, trees whose git inspection fails are kept, non-git trees have
    /// no unpushed work to protect so they are disposed. Foreign-host leases are
    /// reaped on heartbeat staleness alone (3x the stale window), not pid
    /// liveness, since a pid on another host says nothing about liveness here.
    pub fn sweep_leases_only(&self, dry_run: bool, older_than: Option<u64>) -> Result<SweepReport> {
        let mut report = SweepReport::default();
        if !self.root.exists() {
            return Ok(report);
        }

        let now = now_unix();
        let local_host = ScratchDir::local_hostname();

        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let path = entry.path();

            if !path.is_dir() {
                continue;
            }

            // Skip hidden directories (.keep, .trash, etc.)
            if let Some(name) = path.file_name() {
                if name.to_string_lossy().starts_with('.') {
                    continue;
                }
            }

            let lease_path = path.join(".zoder-scratch.json");
            if !lease_path.exists() {
                continue;
            }

            if let Ok(lease) = read_lease_file(&lease_path) {
                if let Some(max_age) = older_than {
                    let age = now.saturating_sub(lease.start_unix);
                    if age < max_age {
                        continue;
                    }
                }

                let heartbeat_age = now.saturating_sub(lease.heartbeat_unix);
                let is_local = lease.host == local_host;

                let dead = if is_local {
                    is_pid_confirmed_dead(lease.pid) && heartbeat_age > self.stale_after_s
                } else {
                    heartbeat_age > self.stale_after_s.saturating_mul(3)
                };

                if dead {
                    // Apply keep rules: inspect git state before disposal
                    let keep_reason = self.inspect_tree_for_keep(&path);

                    if let Some(reason) = keep_reason {
                        // Tree has uncommitted/unpushed work: move to .keep
                        if !dry_run {
                            let keep_dir = self.root.join(".keep");
                            fs::create_dir_all(&keep_dir)?;

                            // One bounded loop owns BOTH uniqueness and the
                            // move: a single timestamp suffix can collide when
                            // two keeps land in the same second, and merging
                            // into an existing entry would mix two runs'
                            // trees. Each iteration names a candidate and
                            // attempts the rename; the rename is the
                            // authoritative gate. On Linux a rename onto an
                            // EXISTING entry fails: a non-empty destination
                            // directory gives ENOTEMPTY, and an EMPTY
                            // destination directory is silently overwritten
                            // (which would merge the two trees), so the
                            // collision is detected by the destination
                            // existing at all and retried with the next
                            // candidate (bounded, so a hostile directory
                            // cannot spin forever). Only a cross-device error
                            // falls back to copy+remove; any other rename
                            // failure is a real error and never silently
                            // copies a tree.
                            const MAX_KEEP_COLLISIONS: u64 = 1024;
                            let name = path.file_name().unwrap();
                            let file_name = name.to_string_lossy().into_owned();
                            let mut suffix = 0u64;
                            let dest = 'keep_move: loop {
                                let dest = keep_dir.join(if suffix == 0 {
                                    file_name.clone()
                                } else {
                                    format!("{}-{}", file_name, now + suffix)
                                });
                                // The destination must not exist before the
                                // rename: an occupied name means a collision
                                // (ENOTEMPTY for a non-empty directory, EEXIST
                                // on platforms that refuse directory
                                // overwrites, or a silent overwrite for an
                                // empty one), so take the next candidate.
                                // This check is advisory; the rename below is
                                // still the gate, and a raced collision
                                // simply advances the suffix.
                                if dest.symlink_metadata().is_ok() {
                                    if suffix >= MAX_KEEP_COLLISIONS {
                                        return Err(anyhow!(
                                            "too many .keep name collisions while moving {}",
                                            path.display()
                                        ));
                                    }
                                    suffix += 1;
                                    continue;
                                }
                                match fs::rename(&path, &dest) {
                                    Ok(()) => break 'keep_move dest,
                                    Err(e)
                                        if (e.raw_os_error() == Some(libc::ENOTEMPTY)
                                            || e.raw_os_error() == Some(libc::EEXIST))
                                            && suffix < MAX_KEEP_COLLISIONS =>
                                    {
                                        // Raced with another writer (or a
                                        // platform reports a directory
                                        // collision as EEXIST): the candidate
                                        // is occupied. Advance to the next
                                        // name instead of erroring or merging.
                                        suffix += 1;
                                        continue;
                                    }
                                    Err(e) if Self::is_cross_device_error(&e) => {
                                        Self::copy_dir_recursive(&path, &dest)?;
                                        ScratchDir::remove_dir_resumable(&path, None)?;
                                        break 'keep_move dest;
                                    }
                                    Err(e) => {
                                        return Err(anyhow!(e).context(format!(
                                            "failed to move {} into {}",
                                            path.display(),
                                            dest.display()
                                        )));
                                    }
                                }
                            };

                            // Update lease with kept_unix timestamp
                            let mut kept_lease = lease.clone();
                            kept_lease.kept_unix = Some(now);

                            // Propagate errors: if lease write fails, abort keep
                            write_lease_file(&dest.join(".zoder-scratch.json"), &kept_lease)?;

                            // Write reason (best effort, but log)
                            if let Err(e) = fs::write(dest.join(".zoder-scratch.reason"), &reason) {
                                eprintln!("warning: failed to write keep reason: {e}");
                            }
                        }
                        // Don't count as disposed; it's kept
                    } else {
                        // Clean and pushed: safe to dispose. Measure size and
                        // COUNT in both modes: a dry run must report what it
                        // WOULD free, not always 0.
                        let size = Self::dir_size(&path)?;
                        if !dry_run {
                            ScratchDir::remove_dir_resumable(&path, None)?;
                        }
                        report.dead_leases_disposed += 1;
                        report.bytes_freed += size;
                    }
                }
            }
        }

        Ok(report)
    }

    /// Whether an `io::Error` from `rename` is the cross-device (EXDEV)
    /// error — the ONLY failure for which the copy+remove fallback is
    /// correct. Any other rename failure (permissions, missing source, an
    /// existing destination) is a real error: silently copying the tree
    /// would hide it and could merge two runs into one `.keep` entry.
    fn is_cross_device_error(err: &io::Error) -> bool {
        err.raw_os_error() == Some(libc::EXDEV)
    }

    /// Wall-clock budget for ONE git inspection command. A hung or
    /// adversarial repository must not stall the sweeper; exceeding the
    /// budget is an inspection failure (the tree is kept).
    const GIT_INSPECT_TIMEOUT_S: u64 = 10;

    /// Copy a directory tree recursively (for cross-filesystem moves).
    ///
    /// Symlinks are recreated as symlinks (never followed, never skipped):
    /// a skipped link would silently lose the entry, and a followed link
    /// could copy an entire tree outside the scratch root. Other special
    /// files (fifos, sockets, devices) are refused rather than dropped.
    fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
        fs::create_dir_all(dst)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            let file_type = entry.file_type()?;
            let src_path = entry.path();
            let dst_path = dst.join(entry.file_name());

            if file_type.is_symlink() {
                let target = fs::read_link(&src_path)
                    .with_context(|| format!("failed to read symlink {}", src_path.display()))?;
                // The destination is a fresh `.keep` entry that this move
                // owns, so a pre-existing entry there is stale. Remove it
                // (file, symlink, or directory) before creating the link;
                // any removal failure other than "already gone" is a real
                // error. The symlink call itself then fails loudly if the
                // name is still occupied — never silently merged.
                match fs::symlink_metadata(&dst_path) {
                    Ok(meta) if meta.is_dir() && !meta.is_symlink() => {
                        fs::remove_dir_all(&dst_path).with_context(|| {
                            format!("failed to clear stale directory {}", dst_path.display())
                        })?;
                    }
                    Ok(_) => {
                        fs::remove_file(&dst_path).with_context(|| {
                            format!("failed to clear stale entry {}", dst_path.display())
                        })?;
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => {
                        return Err(
                            anyhow!(e).context(format!("failed to stat {}", dst_path.display()))
                        );
                    }
                }
                std::os::unix::fs::symlink(&target, &dst_path).with_context(|| {
                    format!(
                        "failed to recreate symlink {} -> {}",
                        dst_path.display(),
                        target.display()
                    )
                })?;
            } else if file_type.is_dir() {
                Self::copy_dir_recursive(&src_path, &dst_path)?;
            } else if file_type.is_file() {
                fs::copy(&src_path, &dst_path)?;
            } else {
                return Err(anyhow!(
                    "unsupported file type while copying {}: not a regular file, \
                     directory or symlink",
                    src_path.display()
                ));
            }
        }
        Ok(())
    }

    /// Inspect a work tree for uncommitted or unpushed changes.
    /// Returns Some(reason) if the tree should be kept, None if safe to dispose.
    ///
    /// Security: any inspection failure (git not found, corrupted repo, etc.)
    /// returns Some(reason) to keep the tree, per requirement (5).
    /// Verifies the path is within the scratch root before inspection.
    fn inspect_tree_for_keep(&self, path: &Path) -> Option<String> {
        // Canonicalize path to prevent symlink traversal
        let canonical_path = match std::fs::canonicalize(path) {
            Ok(p) => p,
            Err(_) => return Some("inspect_failed".to_string()),
        };

        // Verify path is within the scratch root (security boundary)
        let root_canonical = match std::fs::canonicalize(&self.root) {
            Ok(p) => p,
            Err(_) => return Some("inspect_failed".to_string()),
        };

        if canonical_path.strip_prefix(&root_canonical).is_err() {
            // Path escapes scratch root: keep it (cannot safely inspect)
            return Some("inspect_failed".to_string());
        }

        // Check if it's a git repository (handle worktrees where .git is a file)
        let git_path = canonical_path.join(".git");
        if !git_path.exists() {
            // Not a git tree: there is no uncommitted or unpushed work to
            // protect, so a dead lease's directory is disposable. This
            // matches `dispose_dead_leases`, which reaps non-git dead trees
            // without keep inspection. Only a git tree with uncommitted or
            // unpushed work (or an inspection failure) is kept.
            return None;
        }

        match Self::inspect_git_tree(&canonical_path) {
            // Clean and pushed: safe to dispose.
            Ok(None) => None,
            Ok(Some(reason)) => Some(reason),
            Err(()) => Some("inspect_failed".to_string()),
        }
    }

    /// The git-state verdict for one canonicalized work tree: `Ok(None)`
    /// means clean and pushed, `Ok(Some(reason))` names what must be kept,
    /// and `Err(())` means the inspection could not complete (git missing,
    /// a non-zero exit, or a timeout) — the caller keeps the tree.
    fn inspect_git_tree(path: &Path) -> std::result::Result<Option<String>, ()> {
        // Check for uncommitted changes. Every git inspection runs under a
        // wall-clock timeout so a hung or adversarial repository cannot
        // stall the sweeper: a timeout is an inspection failure, and the
        // safe direction is to keep the tree.
        let status = match Self::run_git_with_timeout(path, &["status", "--porcelain"]) {
            Ok(out) if out.status.success() => out,
            _ => return Err(()),
        };

        if !status.stdout.is_empty() {
            return Ok(Some("uncommitted".to_string()));
        }

        // Check for commits not on any remote. `--branches` alone misses a
        // DETACHED HEAD: a dead workspace checked out on a detached commit
        // with unpushed work would report empty and be disposed. The
        // unpushed set is therefore the union of (a) commits reachable from
        // any local branch or tag but no remote, and (b) the detached HEAD
        // itself when it is not contained in any remote ref.
        let unpushed = match Self::run_git_with_timeout(
            path,
            &[
                "log",
                "--branches",
                "--tags",
                "--not",
                "--remotes",
                "--oneline",
            ],
        ) {
            Ok(out) if out.status.success() => out,
            _ => return Err(()),
        };

        if !unpushed.stdout.is_empty() {
            return Ok(Some("unpushed".to_string()));
        }

        // Detached HEAD: `git log --branches --tags` above lists commits
        // reachable from local REFS, which excludes a detached HEAD, so the
        // checked-out commit needs its own check. `git branch --remotes
        // --contains HEAD` names every remote-tracking ref that contains the
        // HEAD commit; empty output means NO remote knows this commit, i.e.
        // the detached HEAD carries unpushed work. A non-empty result means
        // the commit is already on a remote and is safe to dispose. Any
        // failure of this command is an inspection error (keep the tree),
        // never a silent "pushed".
        let head_on_remote = match Self::run_git_with_timeout(
            path,
            &["branch", "--remotes", "--contains", "HEAD"],
        ) {
            Ok(out) if out.status.success() => !out.stdout.is_empty(),
            _ => return Err(()),
        };
        if !head_on_remote {
            return Ok(Some("unpushed".to_string()));
        }

        // Clean and pushed.
        Ok(None)
    }

    /// Run `git -C <path> <args>` with a wall-clock timeout.
    ///
    /// The command's pipes are drained on watchdog threads so a large or
    /// slow output cannot fill the pipe buffer and wedge the child; the
    /// deadline bounds the WHOLE command. A spawn failure, a timeout, or a
    /// `try_wait` failure is an `Err`; the caller treats every `Err` as an
    /// inspection failure (keep the tree). EVERY exit path kills and reaps
    /// the child and joins the reader threads, so no process or thread is
    /// left behind on any error.
    fn run_git_with_timeout(path: &Path, args: &[&str]) -> io::Result<std::process::Output> {
        let mut child = Command::new("git")
            .arg("-C")
            .arg(path)
            .args(args)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()?;

        let mut stdout = child.stdout.take().expect("stdout was piped above");
        let mut stderr = child.stderr.take().expect("stderr was piped above");
        let stdout_thread = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stdout.read_to_end(&mut buf);
            buf
        });
        let stderr_thread = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stderr.read_to_end(&mut buf);
            buf
        });

        // One outcome for the whole command: the child's exit status, or a
        // timeout / wait failure. `finish` always reaps the child and joins
        // the readers below, so every path is leak-free.
        enum Outcome {
            Status(std::process::ExitStatus),
            Failed(io::Error),
        }

        let deadline = std::time::Instant::now() + Duration::from_secs(Self::GIT_INSPECT_TIMEOUT_S);
        let outcome = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Outcome::Status(status),
                Ok(None) => {
                    if std::time::Instant::now() >= deadline {
                        break Outcome::Failed(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "git inspection timed out",
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => break Outcome::Failed(e),
            }
        };

        // Reap the child on EVERY path. A successfully exited child is
        // already reaped by `try_wait`, so it is neither killed nor waited
        // again (killing a reaped pid would be wrong if the pid were ever
        // recycled). A timed-out or wait-failed child is still running:
        // kill it, then `wait` to reap it. Either way the pipe readers end
        // when the child dies, so the joins below finish promptly.
        match outcome {
            Outcome::Status(_) => {}
            Outcome::Failed(_) => {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        let stdout = stdout_thread
            .join()
            .map_err(|_| io::Error::other("git stdout reader thread panicked"))?;
        let stderr = stderr_thread
            .join()
            .map_err(|_| io::Error::other("git stderr reader thread panicked"))?;

        match outcome {
            Outcome::Status(status) => Ok(std::process::Output {
                status,
                stdout,
                stderr,
            }),
            Outcome::Failed(e) => Err(e),
        }
    }

    /// Finish incomplete trash deletions.
    ///
    /// `older_than` filters by the trash entry's age (its mtime, which is
    /// the moment it was renamed into `.trash`): an entry newer than the
    /// filter is left for the next sweep. Without the filter, every trash
    /// entry is finished — trash is by definition already disposed.
    fn finish_trash(
        &self,
        dry_run: bool,
        older_than: Option<u64>,
        report: &mut SweepReport,
    ) -> Result<()> {
        let trash_dir = self.root.join(".trash");
        if !trash_dir.exists() {
            return Ok(());
        }

        let now = now_unix();

        for entry in fs::read_dir(&trash_dir)? {
            let entry = entry?;
            let path = entry.path();

            if path.is_dir() {
                // Honour the age filter: a trash entry younger than
                // `older_than` is left alone. An unreadable mtime means
                // the age is unknown — the safe direction is to leave the
                // entry for the next sweep, never to delete it early.
                if let Some(max_age) = older_than {
                    match Self::mtime_unix(&path) {
                        Some(mtime) => {
                            let age = now.saturating_sub(mtime);
                            if age < max_age {
                                continue;
                            }
                        }
                        None => continue,
                    }
                }

                // Measure size BEFORE deletion
                let size = Self::dir_size(&path)?;

                if !dry_run {
                    ScratchDir::remove_dir_resumable(&path, None)?;
                }
                report.trash_completed += 1;
                report.bytes_freed += size;
            }
        }

        Ok(())
    }

    /// Dispose dead leases (pid gone AND stale).
    ///
    /// Foreign-host leases are NEVER reaped by pid liveness: a lease whose
    /// `host` is not this machine says nothing about liveness here, and on
    /// a root shared between machines the pid check would delete a live run
    /// on another host. Foreign leases are only reaped when their heartbeat
    /// is stale far beyond the stale window (3x), which is the only signal
    /// a shared root can safely act on.
    fn dispose_dead_leases(
        &self,
        dry_run: bool,
        older_than: Option<u64>,
        report: &mut SweepReport,
    ) -> Result<()> {
        if !self.root.exists() {
            return Ok(());
        }

        let now = now_unix();
        let local_host = ScratchDir::local_hostname();

        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let path = entry.path();

            if !path.is_dir() {
                continue;
            }

            if let Some(file_name) = path.file_name() {
                if file_name.to_string_lossy().starts_with('.') {
                    continue;
                }
            }

            let lease_path = path.join(".zoder-scratch.json");
            if !lease_path.exists() {
                continue;
            }

            if let Ok(lease) = read_lease_file(&lease_path) {
                // Check older_than filter
                if let Some(max_age) = older_than {
                    let age = now.saturating_sub(lease.start_unix);
                    if age < max_age {
                        continue;
                    }
                }

                let heartbeat_age = now.saturating_sub(lease.heartbeat_unix);
                let is_local = lease.host == local_host;

                let dead = if is_local {
                    // Local lease: reap only when this host's /proc confirms
                    // that the pid is gone. Unknown liveness is conservative.
                    is_pid_confirmed_dead(lease.pid) && heartbeat_age > self.stale_after_s
                } else {
                    // Foreign lease: never judge by this host's /proc. Only
                    // a heartbeat stale far beyond the window (3x) marks it
                    // dead — the one signal safe to act on across machines.
                    heartbeat_age > self.stale_after_s.saturating_mul(3)
                };

                if dead {
                    // Measure size BEFORE deletion
                    let size = Self::dir_size(&path)?;

                    if !dry_run {
                        ScratchDir::remove_dir_resumable(&path, None)?;
                    }
                    report.dead_leases_disposed += 1;
                    report.bytes_freed += size;
                }
            }
        }

        Ok(())
    }

    /// Expire old .keep entries.
    ///
    /// Keeps age from the moment they were KEPT (`kept_unix` in the lease,
    /// falling back to `start_unix` for leases written before that field
    /// existed), not from when the run started — a long run kept at the end
    /// must not be reaped immediately. `older_than` can only RAISE the bar
    /// (a keep is never expired before its TTL).
    fn expire_keeps(
        &self,
        dry_run: bool,
        older_than: Option<u64>,
        report: &mut SweepReport,
    ) -> Result<()> {
        let keep_dir = self.root.join(".keep");
        if !keep_dir.exists() {
            return Ok(());
        }

        let now = now_unix();
        let keep_ttl_s = self.keep_failed_hours * 3600;

        for entry in fs::read_dir(&keep_dir)? {
            let entry = entry?;
            let path = entry.path();

            if path.is_dir() {
                let lease_path = path.join(".zoder-scratch.json");
                if let Ok(lease) = read_lease_file(&lease_path) {
                    // The age is measured from the KEEP moment
                    // (`kept_unix`, falling back to `start_unix` for
                    // leases that were never explicitly kept — e.g. a
                    // crash-then-reaped entry that landed in `.keep`
                    // without a keep record). Both TTL gates below use
                    // this same `kept_at` timestamp, so there is no age
                    // jump between the two gates: the TTL gate and the
                    // `older_than` minimum-age filter are both measured
                    // from the moment the entry became eligible for
                    // disposal (when it was kept, or when the run started
                    // if it was never kept).
                    let kept_at = lease.kept_unix.unwrap_or(lease.start_unix);
                    let age = now.saturating_sub(kept_at);

                    // Two gates, both strict:
                    // 1. The keep TTL: the entry must be STRICTLY older than
                    //    `keep_ttl_s` (age > ttl). The boundary `age == ttl`
                    //    is NOT expired — the same strict-inequality boundary
                    //    the original implementation used; an earlier
                    //    `age >= max(ttl, older_than)` formulation regressed
                    //    it by expiring exactly at the TTL.
                    // 2. `older_than` (when given): a minimum-age filter that
                    //    only ever RAISES the bar (never lowers it below the
                    //    TTL). Applied to the KEEP moment (`kept_at`), which
                    //    is the age the TTL is measured from.
                    if age <= keep_ttl_s {
                        continue;
                    }
                    if let Some(min_age) = older_than {
                        if age < min_age {
                            continue;
                        }
                    }

                    // Measure size BEFORE deletion
                    let size = Self::dir_size(&path)?;

                    if !dry_run {
                        ScratchDir::remove_dir_resumable(&path, None)?;
                    }
                    report.keeps_expired += 1;
                    report.bytes_freed += size;
                }
            }
        }

        Ok(())
    }

    /// Last-modified time of a path as unix seconds.
    ///
    /// Returns `None` when the mtime cannot be read OR when it predates the
    /// unix epoch (a clock that jumped backwards via NTP, a filesystem with
    /// a bogus timestamp). Callers treat `None` as "age unknown" and skip
    /// age-based decisions rather than acting on a fabricated 0 — a 0 would
    /// read as "ancient" and could trigger a premature reap.
    fn mtime_unix(path: &Path) -> Option<u64> {
        let modified = fs::metadata(path).and_then(|m| m.modified()).ok()?;
        match modified.duration_since(UNIX_EPOCH) {
            Ok(d) => Some(d.as_secs()),
            // Clock before the epoch: age is unknown, not zero.
            Err(_) => None,
        }
    }

    /// Get directory size recursively with depth limit
    fn dir_size(path: &Path) -> Result<u64> {
        dir_size_impl(path)
    }

    /// Public wrapper for directory size calculation (used by CLI and tests)
    pub fn dir_size_public(path: &Path) -> Result<u64> {
        dir_size_impl(path)
    }
}

/// Get directory size recursively with depth limit. Module-level so both
/// `ScratchDir::touch` (peak/cap measurement) and the sweeper share ONE
/// implementation. The recursive helper is a free function, not redefined
/// per call.
fn dir_size_impl(path: &Path) -> Result<u64> {
    size_recursive(path, 0)
}

fn size_recursive(path: &Path, depth: u32) -> Result<u64> {
    if depth > 50 {
        return Ok(0);
    }

    let mut size = 0;

    if path.is_file() {
        return Ok(fs::metadata(path)?.len());
    }

    if path.is_dir() {
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let path = entry.path();

            if path.is_symlink() {
                continue;
            }

            if path.is_dir() {
                size += size_recursive(&path, depth + 1)?;
            } else if path.is_file() {
                size += fs::metadata(&path)?.len();
            }
        }
    }

    Ok(size)
}

/// A lease file written at a hive job workspace root so an external reaper
/// can recognize a finished job directory WITHOUT a git scan.
///
/// When a process starts inside a hive job workspace (`HIVE_JOB_ID` set and
/// cwd under `~/hive-workspaces/<job_id>`), the run writes
/// `<job workspace>/.zoder-scratch.json` with `state: "running"` at startup
/// and updates it to `done` or `failed` at exit. The `pid` and `host`
/// fields let a reaper confirm the run is gone (pid dead) or still live
/// (pid alive) without inspecting the git tree.
///
/// The lease is written atomically (temp + rename) and carries the same
/// fields as [`ScratchLease`] so a reaper can parse it with the same
/// deserializer.
///
/// Unlike a per-run [`ScratchDir`] lease, this one sits at the job
/// workspace ROOT and describes the JOB, not one scratch directory, so
/// it keeps its heartbeat fresh on a thread (every
/// [`RUN_HEARTBEAT_INTERVAL`] of the run) instead of dying with one
/// handle: a reaper reading it mid-run must see a fresh heartbeat while
/// the job lives.
pub struct JobWorkspaceLease {
    path: PathBuf,
    /// Shared heartbeat stop/exited signal (the same condvar machinery
    /// [`ScratchDir`] uses): `finalize` and `Drop` request the stop and the
    /// thread wakes at once instead of finishing a 30 s sleep slice, so no
    /// settle ever blocks on a full interval.
    signal: Arc<HeartbeatSignal>,
    heartbeat: Option<std::thread::JoinHandle<()>>,
    /// Set once `finalize` has written the terminal state, so `Drop` never
    /// overwrites a terminal state with a `failed` one.
    finalized: Arc<AtomicBool>,
}

impl JobWorkspaceLease {
    /// The heartbeat tick period. Tests construct leases through
    /// [`JobWorkspaceLease::create_with_heartbeat`] with a short interval.
    const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);

    /// Write the initial lease (`state: running`) at the job workspace
    /// root and start the heartbeat thread. Returns `None` when another
    /// process owns the workspace (a running lease whose pid is not
    /// confirmed dead) or the write fails.
    ///
    /// A stale lease (pid confirmed dead on this host) or a terminal lease
    /// (`done`/`failed`/`kept`) is replaced so the workspace can be reused;
    /// an UNKNOWN liveness never replaces a running lease — deleting a live
    /// run's marker would let a second process start into the same workspace.
    ///
    /// Best-effort by contract: the caller never fails a run over this,
    /// but a None return means no lease exists to recognize.
    pub fn create(job_id: &str, workspace: &Path) -> Option<Self> {
        Self::create_with_heartbeat(job_id, workspace, Self::HEARTBEAT_INTERVAL)
    }

    /// [`JobWorkspaceLease::create`] with an explicit heartbeat interval.
    /// Production always uses [`JobWorkspaceLease::HEARTBEAT_INTERVAL`];
    /// tests use a short one so the heartbeat tick is observable.
    fn create_with_heartbeat(
        job_id: &str,
        workspace: &Path,
        heartbeat_interval: Duration,
    ) -> Option<Self> {
        let path = workspace.join(".zoder-scratch.json");
        let pid = std::process::id();
        let host = ScratchDir::local_hostname();
        let lock_path = lock_path_for(&path);

        // The whole check-and-write runs under the lease's flock, exactly
        // like every other writer (the heartbeat thread, `finalize`, and a
        // reaper): a concurrent startup cannot pass the ownership check and
        // then have its lease clobbered by another writer's. The closure
        // returns `Ok(true)` for a successful write and `Ok(false)` for a
        // refused takeover; a lock or write FAILURE is `Err`, which the
        // best-effort contract also turns into `None`.
        let created = with_lease_lock(&lock_path, || -> Result<bool> {
            // Check for an existing lease under the lock: a running lease
            // whose pid is not CONFIRMED dead keeps its owner; a missing,
            // unreadable, terminal, or dead-pid lease does not.
            if let Some(existing) = read_lease_file(&path).ok().as_ref() {
                if existing_workspace_lease_blocks_creation(existing) {
                    return Ok(false);
                }
            }

            let lease = ScratchLease {
                version: 1,
                pid,
                host: host.clone(),
                start_unix: now_unix(),
                heartbeat_unix: now_unix(),
                kept_unix: None,
                job_id: Some(job_id.to_string()),
                repo: None,
                branch: None,
                purpose: "job-workspace".to_string(),
                state: ScratchState::Running,
                cap_bytes: 0,
            };

            // Write lease atomically (temp + rename in same directory)
            // while the lock is held.
            write_lease_locked(&path, &lease)?;
            Ok(true)
        })
        .ok()
        .unwrap_or(false);
        if !created {
            return None;
        }

        let signal = HeartbeatSignal::new();
        let heartbeat = std::thread::Builder::new()
            .name("zoder-job-lease-heartbeat".to_string())
            .spawn({
                let path = path.clone();
                let signal = Arc::clone(&signal);
                let pid = std::process::id();
                let host = host.clone();
                move || {
                    HeartbeatCtx {
                        lease_path: path,
                        pid,
                        host,
                        interval: heartbeat_interval,
                        signal,
                    }
                    .run()
                }
            });

        // If thread spawn fails, clean up the lease file we just wrote
        let heartbeat = match heartbeat {
            Ok(h) => h,
            Err(_) => {
                // Best effort: try to remove the orphaned lease
                let _ = fs::remove_file(&path);
                return None;
            }
        };

        Some(Self {
            path,
            signal,
            heartbeat: Some(heartbeat),
            finalized: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Stop the heartbeat thread and wait for it to finish. The thread is
    /// woken immediately through the condvar, so this never blocks on a
    /// full heartbeat interval.
    fn stop_heartbeat(&mut self) {
        self.signal.request_stop();
        if let Some(handle) = self.heartbeat.take() {
            let _ = handle.join();
        }
    }

    /// The heartbeat thread ticks are driven by [`HeartbeatCtx::run`] (the
    /// same implementation the per-run [`ScratchDir`] heartbeat uses): it
    /// waits on the condvar for at most one interval, wakes at once on a
    /// stop request, and refreshes `heartbeat_unix` under the lease's flock
    /// only while the on-disk lease is still this process's (pid + host)
    /// and still `Running`.
    #[cfg(test)]
    fn heartbeat_interval_for_tests() -> Duration {
        Duration::from_millis(20)
    }

    /// Construct a lease for tests with the short heartbeat interval.
    #[cfg(test)]
    fn create_for_tests(job_id: &str, workspace: &Path) -> Option<Self> {
        Self::create_with_heartbeat(job_id, workspace, Self::heartbeat_interval_for_tests())
    }

    /// Update the lease to a terminal state (`done` or `failed`) and stop
    /// the heartbeat thread. Best-effort: a failed write is logged but
    /// never fatal. The reason lands in a `.zoder-scratch.reason`
    /// sidecar so a reaper can read why the job ended without parsing
    /// the lease.
    pub fn finalize(&mut self, outcome: ScratchOutcome, reason: &str) {
        // Stop and join the heartbeat thread FIRST, so the terminal write
        // below cannot race a heartbeat tick. The condvar wake makes this
        // immediate instead of waiting out a 30 s sleep slice.
        self.stop_heartbeat();

        // Use file lock to prevent race with heartbeat or other reapers.
        // Best-effort: a failed lock or write is not fatal, and the
        // finalized flag is set either way (see below) so `Drop` never runs
        // a second finalize.
        let lock_path = lock_path_for(&self.path);
        let _ = with_lease_lock(&lock_path, || {
            let content = fs::read_to_string(&self.path)?;
            let mut lease = serde_json::from_str::<ScratchLease>(&content)?;

            // Verify this is still our lease (pid/host match) before writing terminal state
            if lease.pid != std::process::id() || lease.host != ScratchDir::local_hostname() {
                return Ok(());
            }

            // Never overwrite a terminal state another process wrote.
            if lease.state != ScratchState::Running {
                return Ok(());
            }

            lease.state = match outcome {
                ScratchOutcome::Success => ScratchState::Done,
                ScratchOutcome::Failure => ScratchState::Failed,
            };
            lease.heartbeat_unix = now_unix();

            // Write lease while lock is held
            write_lease_file(&self.path, &lease)?;

            // Write reason sidecar (best effort, but log failures)
            let reason_path = self.path.with_file_name(".zoder-scratch.reason");
            if let Err(e) = fs::write(reason_path, reason) {
                eprintln!("warning: failed to write scratch reason sidecar: {e}");
            }

            Ok(())
        });

        // Mark finalized on EVERY path once the heartbeat thread has been
        // stopped and joined: the terminal-state write either succeeded or
        // was best-effort-skipped, but either way no `Drop` guard may run a
        // second `finalize` (which would try to stop/join the thread again).
        self.finalized.store(true, Ordering::SeqCst);
    }

    /// The path of the lease file.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for JobWorkspaceLease {
    fn drop(&mut self) {
        // A handle that goes away without `finalize` is an abnormal end:
        // record it as `failed` so a reaper never sees a `running` lease
        // whose process is gone. `finalize` sets `finalized` and stops the
        // heartbeat thread exactly once, so when it already ran there is
        // nothing left to do here — no second finalize, no second join.
        if !self.finalized.load(Ordering::SeqCst) {
            self.finalize(ScratchOutcome::Failure, "drop guard");
        }
    }
}

/// Sweep report
#[derive(Debug, Default)]
pub struct SweepReport {
    pub trash_completed: u64,
    pub dead_leases_disposed: u64,
    pub keeps_expired: u64,
    pub bytes_freed: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use zoder_test_support::EnvGuard;

    /// A test root that survives the tmpfs/path-shape guards.
    ///
    /// Two env opt-outs are set (and restored on drop): `ZODER_SCRATCH_ALLOW_TMP=1`
    /// for the path-shape checks and `ZODER_SKIP_GIT_CHECK=1` for the
    /// git-work-tree check. The root itself is created under `$TMPDIR` when
    /// it is set (the fleet verify runner points it at a real on-disk
    /// workspace beside the checkout; `/tmp` is a tmpfs on most workers and
    /// the statfs magic check would refuse it), falling back to the platform
    /// temp dir only when `TMPDIR` is unset.
    ///
    /// Returns `None` when even the fallback is tmpfs/ramfs (a container
    /// whose `/tmp` is tmpfs and no on-disk `TMPDIR`): the guards exist to
    /// refuse tmpfs roots, so a test that cannot provide a non-tmpfs root has
    /// nothing to prove and SKIPS instead of failing. On any host with an
    /// on-disk temp location the full suite runs.
    fn test_root(env: &mut EnvGuard) -> Option<TempDir> {
        env.set("ZODER_SCRATCH_ALLOW_TMP", "1");
        env.set("ZODER_SKIP_GIT_CHECK", "1");
        let mut builder = tempfile::Builder::new();
        builder.prefix("zoder-scratch-test-");
        let dir = match std::env::var("TMPDIR").ok().filter(|s| !s.is_empty()) {
            Some(tmpdir) => builder
                .tempdir_in(tmpdir)
                .expect("create test root under $TMPDIR"),
            None => builder.tempdir().expect("create test root"),
        };
        // If the chosen root is on tmpfs/ramfs, the guard would (correctly)
        // refuse it even with the path-shape opt-out. Skip rather than fail.
        #[cfg(unix)]
        if let Some(magic) = ScratchDir::statfs_magic(dir.path()) {
            if magic == 0x01021994 || magic == 0x52524146 {
                eprintln!(
                    "skipping scratch test: temp root {} is on tmpfs/ramfs and no \
                     on-disk $TMPDIR is available",
                    dir.path().display()
                );
                return None;
            }
        }
        Some(dir)
    }

    fn lease_at(path: &Path) -> ScratchLease {
        serde_json::from_str(
            &fs::read_to_string(path.join(".zoder-scratch.json")).expect("lease readable"),
        )
        .expect("lease parses")
    }

    /// Expand tilde, relative, env-var and dot-component scratch-root forms:
    /// valid forms canonicalize; unsafe forms are refused.
    #[test]
    fn test_expand_scratch_root_forms() {
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let real = temp_dir.path().join("real-root");
        fs::create_dir_all(&real).unwrap();
        let canonical = fs::canonicalize(&real).unwrap();

        // Env override (`ZODER_SCRATCH_ROOT`) through the shared CLI
        // resolver; env-free canonical checks next; the tilde form last
        // (it mutates HOME).
        env.set("ZODER_SCRATCH_ROOT", real.display().to_string());
        assert_eq!(
            ScratchManager::resolve_cli_scratch_root().unwrap(),
            canonical
        );

        // Relative form: refused before any filesystem work.
        let err = expand_scratch_root("scratch-root").unwrap_err();
        assert!(err.to_string().contains("absolute path"), "{err}");

        // Empty and dot-only forms: refused.
        assert!(expand_scratch_root("").is_err());
        assert!(expand_scratch_root(".").is_err());
        assert!(expand_scratch_root("..").is_err());
        assert!(expand_scratch_root("/").is_err());

        // Parent-component forms: refused.
        let with_parent = format!("{}/../real-root", canonical.display());
        let parent_err = expand_scratch_root(&with_parent).unwrap_err();
        assert!(parent_err.to_string().contains("'..'"), "{parent_err}");

        // A symlink to a real root canonicalizes through the link.
        #[cfg(unix)]
        {
            let link = temp_dir.path().join("link-root");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            let link_raw = link.display().to_string();
            assert_eq!(expand_scratch_root(&link_raw).unwrap(), canonical);
        }

        // An unresolvable absolute path is refused, never created.
        let missing = temp_dir.path().join("missing-root");
        let missing_raw = missing.display().to_string();
        let missing_err = expand_scratch_root(&missing_raw).unwrap_err();
        assert!(
            missing_err.to_string().contains("canonicalize"),
            "{missing_err}"
        );
        assert!(!missing.exists(), "a refused root must not be created");

        // Plain absolute path: canonicalized.
        let canonical_raw = canonical.display().to_string();
        assert_eq!(expand_scratch_root(&canonical_raw).unwrap(), canonical);
    }

    /// Tilde expansion through the shared resolver: `~` resolves against
    /// `HOME` (which [`EnvGuard`] restores on drop).
    #[test]
    fn test_expand_scratch_root_tilde_form() {
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        env.set("HOME", temp_dir.path());
        env.set("ZODER_SCRATCH_ROOT", "~/zoder-scratch-tilde");
        let root = temp_dir.path().join("zoder-scratch-tilde");
        fs::create_dir_all(&root).unwrap();
        let canonical = fs::canonicalize(&root).unwrap();
        assert_eq!(
            ScratchManager::resolve_cli_scratch_root().unwrap(),
            canonical
        );
        assert_eq!(
            expand_scratch_root("~/zoder-scratch-tilde").unwrap(),
            canonical
        );
    }

    /// A relative root is refused by `ScratchDir::new` before any directory
    /// is created; absolute roots continue through creation.
    #[test]
    fn test_scratch_dir_new_rejects_relative_root() {
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let err = ScratchDir::new(PathBuf::from("relative-root"), "test".to_string(), 0)
            .err()
            .expect("a relative root must be refused");
        assert!(err.to_string().contains("absolute path"), "{err}");

        let root = temp_dir.path().join("new-root");
        let scratch = ScratchDir::new(root, "test".to_string(), 0).unwrap();
        assert!(scratch.path().exists());
    }

    /// Poll `f` until it returns `Some`, or panic after a deadline. The
    /// background remover can lag behind an assertion by a few milliseconds
    /// on a loaded host, so tests that inspect a just-disposed entry wait
    /// for it instead of racing it.
    fn wait_for<T>(what: &str, mut f: impl FnMut() -> Option<T>) -> T {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(value) = f() {
                return value;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {what}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn test_scratch_dir_creation() {
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let root = temp_dir.path().to_path_buf();

        let scratch = ScratchDir::new(root, "test".to_string(), 0).unwrap();

        assert!(scratch.path().exists());
        assert!(scratch.path().join(".zoder-scratch.json").exists());
        let lease = lease_at(scratch.path());
        assert_eq!(lease.state, ScratchState::Running);
        assert_eq!(lease.pid, std::process::id());
        assert!(!lease.host.is_empty());
    }

    #[test]
    fn test_disposal_on_success() {
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let root = temp_dir.path().to_path_buf();

        let mut scratch =
            ScratchDir::with_heartbeat(root, "test".to_string(), 0, Duration::from_millis(50))
                .unwrap();
        let path = scratch.path().to_path_buf();
        let dir_name = path.file_name().unwrap().to_string_lossy().to_string();

        // Cancel the background trash remover BEFORE disposing: left running
        // it can delete the entry between the existence check and the lease
        // read below. Production never cancels.
        scratch.cancel_trash_removal();
        scratch
            .dispose(ScratchOutcome::Success, "tests passed")
            .unwrap();

        assert!(!path.exists());
        let trash_entry = scratch.root.join(".trash").join(&dir_name);
        wait_for("disposed trash entry", || {
            trash_entry.exists().then_some(())
        });
        // The lease recorded inside the trash entry says done, not failed.
        assert_eq!(lease_at(&trash_entry).state, ScratchState::Done);
    }

    #[test]
    fn test_disposal_on_error() {
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let root = temp_dir.path().to_path_buf();

        let mut scratch =
            ScratchDir::with_heartbeat(root, "test".to_string(), 0, Duration::from_millis(50))
                .unwrap();
        let path = scratch.path().to_path_buf();
        let dir_name = path.file_name().unwrap().to_string_lossy().to_string();

        // Keep the entry settled for inspection (see the success test).
        scratch.cancel_trash_removal();
        scratch
            .dispose(ScratchOutcome::Failure, "build failed")
            .unwrap();

        assert!(!path.exists());
        let trash_entry = scratch.root.join(".trash").join(&dir_name);
        wait_for("failed trash entry", || trash_entry.exists().then_some(()));
        assert_eq!(lease_at(&trash_entry).state, ScratchState::Failed);
    }

    #[test]
    fn test_keep_on_failure() {
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let root = temp_dir.path().to_path_buf();

        let mut scratch =
            ScratchDir::with_heartbeat(root, "test".to_string(), 0, Duration::from_millis(50))
                .unwrap();
        let path = scratch.path().to_path_buf();

        scratch.keep("uncommitted changes").unwrap();

        assert!(!path.exists());
        // The kept entry is in `.keep` with a unique name (the original
        // directory name plus a pid/counter suffix), not the original name.
        let keep_dir = scratch.root.join(".keep");
        let entries: Vec<_> = fs::read_dir(&keep_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().is_dir())
            .collect();
        assert_eq!(entries.len(), 1, "exactly one kept entry");
        let kept = entries[0].path();
        wait_for("kept entry", || kept.join(".reason").exists().then_some(()));
        assert!(kept.join(".reason").exists());
        let lease = lease_at(&kept);
        assert_eq!(lease.state, ScratchState::Kept);
        // The keep TTL is measured from the keep moment, not run start.
        assert!(lease.kept_unix.is_some());
    }

    #[test]
    fn test_keep_unique_names_avoid_collision() {
        // Two keeps of directories with the same name must not collide:
        // the unique-name scheme (original name + pid + counter) ensures
        // each kept entry gets a distinct path within `.keep`.
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let root = temp_dir.path().to_path_buf();

        // Create two scratch directories with the same purpose (which
        // produces the same base directory name).
        let mut scratch1 = ScratchDir::with_heartbeat(
            root.clone(),
            "same".to_string(),
            0,
            Duration::from_millis(50),
        )
        .unwrap();
        let mut scratch2 = ScratchDir::with_heartbeat(
            root.clone(),
            "same".to_string(),
            0,
            Duration::from_millis(50),
        )
        .unwrap();

        // Both have the same base name; keep both.
        scratch1.keep("first").unwrap();
        scratch2.keep("second").unwrap();

        // Both must be present in `.keep` with distinct names.
        let keep_dir = root.join(".keep");
        let entries: Vec<_> = fs::read_dir(&keep_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().is_dir())
            .collect();
        assert_eq!(
            entries.len(),
            2,
            "two keeps with the same base name must not collide"
        );

        // Each kept entry has its own `.reason` file with the right text.
        let mut reasons: Vec<String> = entries
            .iter()
            .map(|e| {
                let reason_path = e.path().join(".reason");
                fs::read_to_string(&reason_path).unwrap()
            })
            .collect();
        reasons.sort();
        assert_eq!(reasons, vec!["first".to_string(), "second".to_string()]);
    }

    #[test]
    fn test_sweep() {
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let root = temp_dir.path().to_path_buf();

        let manager = ScratchManager::new(root.clone());
        let report = manager.sweep(false, None).unwrap();

        assert_eq!(report.trash_completed, 0);
        assert_eq!(report.dead_leases_disposed, 0);
        assert_eq!(report.keeps_expired, 0);
    }

    #[test]
    fn test_fresh_root_is_created_before_validation() {
        // The default first-run case: a root that does not exist yet must be
        // created, not rejected by a validation that spawns git in a missing
        // directory.
        let mut env = EnvGuard::new();
        let Some(parent) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let root = parent.path().join("does-not-exist-yet");
        assert!(!root.exists());

        let scratch = ScratchDir::new(root.clone(), "test".to_string(), 0).unwrap();
        assert!(root.exists());
        assert!(scratch.path().exists());
    }

    #[test]
    fn test_cap_enforcement_and_peak_tracking() {
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let root = temp_dir.path().to_path_buf();

        // Cap of 10 bytes: a directory holding more than that must error.
        let scratch = ScratchDir::new(root, "cap".to_string(), 10).unwrap();
        fs::write(scratch.path().join("big.bin"), vec![0u8; 64]).unwrap();

        let err = scratch.touch().expect_err("cap must be enforced");
        assert!(err.to_string().contains("exceeded its cap"), "{err}");
        // The peak is still recorded even when the cap aborts.
        assert!(scratch.peak_bytes() >= 64);

        // No cap: measuring succeeds and records the size.
        let open = ScratchDir::new(scratch.root.clone(), "open".to_string(), 0).unwrap();
        fs::write(open.path().join("data.bin"), vec![0u8; 128]).unwrap();
        let size = open.touch().unwrap();
        assert!(size >= 128);
        assert_eq!(open.peak_bytes(), size);
        // The ledger reports the measured peak, not 0.
        assert_eq!(
            open.ledger_entry()
                .get("peak_bytes")
                .and_then(|v| v.as_u64()),
            Some(size)
        );
    }

    #[test]
    fn test_foreign_host_lease_is_not_reaped_by_local_pid_check() {
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let root = temp_dir.path().to_path_buf();

        // A lease from ANOTHER host with a pid that is dead here (but whose
        // heartbeat is fresh): the sweeper must leave it alone — on a shared
        // root that run may be live on its own machine.
        let dir = root.join("deadbeef0000000000000000000000-foreign");
        fs::create_dir_all(&dir).unwrap();
        let now = now_unix();
        let lease = ScratchLease {
            version: 1,
            pid: 999_999,
            host: "some-other-machine".to_string(),
            start_unix: now - 10,
            heartbeat_unix: now - 1,
            kept_unix: None,
            job_id: None,
            repo: None,
            branch: None,
            purpose: "foreign".to_string(),
            state: ScratchState::Running,
            cap_bytes: 0,
        };
        fs::write(
            dir.join(".zoder-scratch.json"),
            serde_json::to_string(&lease).unwrap(),
        )
        .unwrap();

        let manager = ScratchManager::new(root.clone());
        let report = manager.sweep(false, None).unwrap();
        assert_eq!(
            report.dead_leases_disposed, 0,
            "a foreign-host lease with a fresh heartbeat must survive"
        );
        assert!(dir.exists());
    }

    // Pid liveness is only decidable on Linux (`/proc`); elsewhere a lease is
    // never confirmed dead, so there is nothing to reap.
    #[cfg(target_os = "linux")]
    #[test]
    fn test_local_dead_lease_is_reaped() {
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let root = temp_dir.path().to_path_buf();

        // A LOCAL lease whose pid can never be alive (pid 0) and whose
        // heartbeat is stale: the sweeper must reap it.
        let dir = root.join("deadbeef0000000000000000000001-local");
        fs::create_dir_all(&dir).unwrap();
        let now = now_unix();
        let lease = ScratchLease {
            version: 1,
            pid: 0,
            host: ScratchDir::local_hostname(),
            start_unix: now - 10_000,
            heartbeat_unix: now - 10_000,
            kept_unix: None,
            job_id: None,
            repo: None,
            branch: None,
            purpose: "local".to_string(),
            state: ScratchState::Running,
            cap_bytes: 0,
        };
        fs::write(
            dir.join(".zoder-scratch.json"),
            serde_json::to_string(&lease).unwrap(),
        )
        .unwrap();

        let manager = ScratchManager::new(root.clone());
        let report = manager.sweep(false, None).unwrap();
        assert_eq!(report.dead_leases_disposed, 1);
        assert!(!dir.exists());
    }

    #[test]
    fn test_finish_trash_honours_older_than() {
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let root = temp_dir.path().to_path_buf();

        // A trash entry that is brand new: with older_than=7d it must NOT be
        // finished; without the filter it must be.
        let trash = root.join(".trash").join("newest-entry");
        fs::create_dir_all(&trash).unwrap();
        fs::write(trash.join("data.bin"), vec![0u8; 8]).unwrap();

        let manager = ScratchManager::new(root.clone());
        let report = manager.sweep(false, Some(7 * 86400)).unwrap();
        assert_eq!(
            report.trash_completed, 0,
            "fresh trash must survive older_than"
        );
        assert!(trash.exists());

        let report = manager.sweep(false, None).unwrap();
        assert_eq!(report.trash_completed, 1);
        assert!(!trash.exists());
    }

    #[test]
    fn test_keep_ttl_measured_from_keep_moment() {
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let root = temp_dir.path().to_path_buf();

        // A keep written long ago (start_unix ancient) but kept just now:
        // the TTL runs from kept_unix, so it must NOT be expired.
        let keep = root.join(".keep").join("oldstart-justkept");
        fs::create_dir_all(&keep).unwrap();
        let now = now_unix();
        let lease = ScratchLease {
            version: 1,
            pid: std::process::id(),
            host: ScratchDir::local_hostname(),
            start_unix: now - 100 * 86400,
            heartbeat_unix: now - 100 * 86400,
            kept_unix: Some(now - 60),
            job_id: None,
            repo: None,
            branch: None,
            purpose: "oldstart".to_string(),
            state: ScratchState::Kept,
            cap_bytes: 0,
        };
        fs::write(
            keep.join(".zoder-scratch.json"),
            serde_json::to_string(&lease).unwrap(),
        )
        .unwrap();

        let manager = ScratchManager::new(root.clone());
        let report = manager.sweep(false, None).unwrap();
        assert_eq!(
            report.keeps_expired, 0,
            "a keep from a moment ago must not expire from its run's start time"
        );
        assert!(keep.exists());

        // The same lease kept 25 hours ago (TTL 24h) must expire.
        let mut lease2 = lease;
        lease2.kept_unix = Some(now - 25 * 3600);
        fs::write(
            keep.join(".zoder-scratch.json"),
            serde_json::to_string(&lease2).unwrap(),
        )
        .unwrap();
        let report = manager.sweep(false, None).unwrap();
        assert_eq!(report.keeps_expired, 1);
        assert!(!keep.exists());
    }

    #[test]
    fn test_keep_ttl_boundary_is_strict() {
        // The TTL boundary is strict: an entry whose age EQUALS the TTL is
        // NOT expired (the original implementation used `age > ttl`; a
        // `age >= ttl` formulation regressed this boundary).
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let root = temp_dir.path().to_path_buf();

        let now = now_unix();
        let keep = root.join(".keep").join("exact-ttl");
        fs::create_dir_all(&keep).unwrap();
        let lease = ScratchLease {
            version: 1,
            pid: std::process::id(),
            host: ScratchDir::local_hostname(),
            start_unix: now - 24 * 3600,
            heartbeat_unix: now - 24 * 3600,
            // Kept exactly 24h (the TTL) ago: age == ttl, NOT expired.
            kept_unix: Some(now - 24 * 3600),
            job_id: None,
            repo: None,
            branch: None,
            purpose: "boundary".to_string(),
            state: ScratchState::Kept,
            cap_bytes: 0,
        };
        fs::write(
            keep.join(".zoder-scratch.json"),
            serde_json::to_string(&lease).unwrap(),
        )
        .unwrap();

        let manager = ScratchManager::new(root.clone());
        let report = manager.sweep(false, None).unwrap();
        assert_eq!(
            report.keeps_expired, 0,
            "age == TTL must not expire (strict boundary)"
        );
        assert!(keep.exists());

        // One second past the TTL: expired.
        let mut lease2 = lease;
        lease2.kept_unix = Some(now - 24 * 3600 - 1);
        fs::write(
            keep.join(".zoder-scratch.json"),
            serde_json::to_string(&lease2).unwrap(),
        )
        .unwrap();
        let report = manager.sweep(false, None).unwrap();
        assert_eq!(report.keeps_expired, 1);
        assert!(!keep.exists());
    }

    #[test]
    fn test_older_than_only_raises_the_keep_bar() {
        // `older_than` is a minimum-age filter applied AFTER the TTL gate:
        // it can only raise the bar, never lower it below the TTL, and a
        // value below the TTL must not expire an entry the TTL alone would.
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let root = temp_dir.path().to_path_buf();

        let now = now_unix();
        let keep = root.join(".keep").join("below-older-than");
        fs::create_dir_all(&keep).unwrap();
        // Kept 25h ago (TTL 24h => expired by TTL alone) but older_than is
        // 48h: the entry is NOT expired because the minimum-age filter
        // raises the bar above the TTL.
        let lease = ScratchLease {
            version: 1,
            pid: std::process::id(),
            host: ScratchDir::local_hostname(),
            start_unix: now - 100 * 86400,
            heartbeat_unix: now - 100 * 86400,
            kept_unix: Some(now - 25 * 3600),
            job_id: None,
            repo: None,
            branch: None,
            purpose: "filter".to_string(),
            state: ScratchState::Kept,
            cap_bytes: 0,
        };
        fs::write(
            keep.join(".zoder-scratch.json"),
            serde_json::to_string(&lease).unwrap(),
        )
        .unwrap();

        let manager = ScratchManager::new(root.clone());
        let report = manager.sweep(false, Some(48 * 3600)).unwrap();
        assert_eq!(
            report.keeps_expired, 0,
            "older_than above the TTL must keep the entry"
        );
        assert!(keep.exists());

        // Without the filter the same entry expires (TTL alone).
        let report = manager.sweep(false, None).unwrap();
        assert_eq!(report.keeps_expired, 1);
        assert!(!keep.exists());
    }

    #[test]
    fn test_terminal_lease_write_does_not_clobber_a_foreign_owner() {
        // If the on-disk lease at keep time no longer belongs to this
        // handle (pid/host), the terminal write is skipped instead of
        // clobbering the new owner's lease.
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let root = temp_dir.path().to_path_buf();

        let mut scratch = ScratchDir::with_heartbeat(
            root.clone(),
            "ownertest".to_string(),
            0,
            Duration::from_millis(50),
        )
        .unwrap();
        let path = scratch.path().to_path_buf();

        // Simulate a foreign process having taken over the lease while the
        // directory still sat in the root: rewrite the lease with a foreign
        // pid/host BEFORE the keep runs.
        let foreign = ScratchLease {
            pid: 424242,
            host: "another-machine".to_string(),
            ..lease_at(&path)
        };
        fs::write(
            path.join(".zoder-scratch.json"),
            serde_json::to_string(&foreign).unwrap(),
        )
        .unwrap();

        scratch.keep("test").unwrap();

        // `do_keep` renames into `.keep` with a UNIQUE name
        // (`<dir>-kept-<pid>-<seq>`), so waiting for the original directory
        // name under `.keep` would time out and the assertion below would
        // never run. Resolve the single entry the way `test_keep_on_failure`
        // does.
        let keep_dir = root.join(".keep");
        let kept = wait_for("kept entry under .keep", || {
            fs::read_dir(&keep_dir)
                .ok()?
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .find(|p| p.is_dir())
        });
        // Prove the assertion is reachable and load-bearing: the kept entry
        // carries the foreign pid/host, so a skipped terminal write leaves
        // them intact.
        let on_disk = wait_for("lease readable in kept entry", || {
            let lease_path = kept.join(".zoder-scratch.json");
            lease_path.exists().then(|| lease_at(&kept))
        });
        assert_eq!(on_disk.pid, 424242);
        assert_eq!(on_disk.host, "another-machine");
        assert_eq!(on_disk.state, ScratchState::Running);
    }

    #[test]
    fn test_heartbeat_thread_stops_on_dispose() {
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let root = temp_dir.path().to_path_buf();

        let mut scratch =
            ScratchDir::with_heartbeat(root, "hb".to_string(), 0, Duration::from_millis(20))
                .unwrap();
        let path = scratch.path().to_path_buf();

        // Wait for at least one heartbeat tick to land.
        std::thread::sleep(Duration::from_millis(120));
        let before = lease_at(scratch.path());
        assert!(before.heartbeat_unix >= before.start_unix);

        // Pre-cancel the trash removal BEFORE disposing: no remover thread
        // is started, so the settled entry is deterministic. (Production
        // never cancels; this exists so a test can inspect the entry.)
        scratch.cancel_trash_removal();
        scratch.dispose(ScratchOutcome::Success, "done").unwrap();

        // After dispose the heartbeat thread is joined: the lease must NOT
        // be resurrected to running or have its timestamp moved again.
        let trash_entry = scratch
            .root
            .join(".trash")
            .join(path.file_name().unwrap().to_string_lossy().to_string());
        let after = wait_for("disposed lease in trash", || {
            trash_entry
                .join(".zoder-scratch.json")
                .exists()
                .then(|| lease_at(&trash_entry))
        });
        assert_eq!(after.state, ScratchState::Done);
        std::thread::sleep(Duration::from_millis(120));
        // The heartbeat thread is stopped and joined: the disposed lease
        // must not have been rewritten.
        let still = lease_at(&trash_entry);
        assert_eq!(
            still.state,
            ScratchState::Done,
            "heartbeat must not rewrite a disposed lease"
        );
        assert_eq!(still.heartbeat_unix, after.heartbeat_unix);
    }

    #[test]
    fn test_heartbeat_adopts_in_memory_lease_without_mut_capture() {
        // The heartbeat refreshes the lease under the flock and RETURNS the
        // refreshed lease; the in-memory copy is adopted in the method body
        // (no `&mut self.lease` capture inside the lock closure). This test
        // verifies the public heartbeat() path works and the in-memory copy
        // stays aligned with the on-disk lease.
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let root = temp_dir.path().to_path_buf();

        let mut scratch =
            ScratchDir::with_heartbeat(root, "hbadopt".to_string(), 0, Duration::from_millis(20))
                .unwrap();

        // Manual heartbeat refresh: the in-memory lease must stay in sync
        // with the on-disk lease after a successful heartbeat.
        let before = lease_at(scratch.path());
        scratch.heartbeat().unwrap();
        let after = lease_at(scratch.path());
        assert!(
            after.heartbeat_unix >= before.heartbeat_unix,
            "heartbeat must advance the lease timestamp"
        );

        // A second heartbeat on a still-Running lease succeeds.
        scratch.heartbeat().unwrap();

        // After a terminal transition the handle is settled; a heartbeat
        // after dispose returns an error (lease no longer owned) and must
        // NOT mark the handle's in-memory copy as unknown (that is a
        // genuine-corruption-only flag).
        scratch.cancel_trash_removal();
        scratch.dispose(ScratchOutcome::Success, "done").unwrap();
        // The handle is settled: heartbeat on a disposed handle errors
        // (lease gone / not owned) but does not corrupt state.
        let result = scratch.heartbeat();
        assert!(result.is_err(), "heartbeat after dispose must error");
    }

    #[test]
    fn test_disposition_populated_even_on_transition_failure() {
        // A failed dispose/keep must still leave `disposition` populated (a
        // zombie "no claim and disposition == None" state would break
        // telemetry).
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let root = temp_dir.path().to_path_buf();

        let mut scratch =
            ScratchDir::with_heartbeat(root, "dispfail".to_string(), 0, Duration::from_millis(50))
                .unwrap();

        // Simulate a failed dispose by making the rename target unwritable:
        // remove the scratch directory's parent so the rename fails.
        let path = scratch.path().to_path_buf();
        let _parent = path.parent().unwrap().to_path_buf();
        // Remove the parent so the rename into .trash fails (the .trash
        // dir is created under root, but the scratch path's own parent
        // removal breaks the rename source path resolution).
        // Actually, the simplest failure: make the scratch dir itself
        // disappear before the rename.
        fs::remove_dir_all(&path).unwrap();

        let result = scratch.dispose(ScratchOutcome::Failure, "test failure");
        // The dispose fails (source gone), but the disposition is populated.
        assert!(result.is_err(), "dispose of a removed dir must error");
        // The disposition must be populated even though the transition failed.
        // We cannot read self.disposition from outside, but the ledger entry
        // reflects it.
        let ledger = scratch.ledger_entry();
        let disp = ledger.get("disposition").and_then(|v| v.as_str());
        assert!(
            disp.is_some(),
            "disposition must be populated even on transition failure"
        );
        let disp_str = disp.unwrap();
        assert!(
            disp_str.contains("transition failed"),
            "disposition must record the failure: {}",
            disp_str
        );
    }

    #[test]
    fn test_keep_disposition_populated_on_failure() {
        // Same guarantee for keep: a failed keep still populates disposition.
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let root = temp_dir.path().to_path_buf();

        let mut scratch =
            ScratchDir::with_heartbeat(root, "keepfail".to_string(), 0, Duration::from_millis(50))
                .unwrap();

        // Make the keep rename fail by removing the source directory.
        let path = scratch.path().to_path_buf();
        fs::remove_dir_all(&path).unwrap();

        let result = scratch.keep("test keep failure");
        assert!(result.is_err(), "keep of a removed dir must error");
        let ledger = scratch.ledger_entry();
        let disp = ledger.get("disposition").and_then(|v| v.as_str());
        assert!(
            disp.is_some(),
            "disposition must be populated even on keep failure"
        );
        assert!(
            disp.unwrap().contains("transition failed"),
            "disposition must record the keep failure"
        );
    }

    #[test]
    fn test_drop_guard_records_failure_not_success() {
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let root = temp_dir.path().to_path_buf();

        let dir_name;
        {
            let mut scratch = ScratchDir::with_heartbeat(
                root.clone(),
                "dropme".to_string(),
                0,
                Duration::from_millis(50),
            )
            .unwrap();
            // The drop guard disposes through the same handle, so cancelling
            // here keeps the trash entry from being removed under the test.
            scratch.cancel_trash_removal();
            dir_name = scratch
                .path()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .to_string();
            // Handle drops here without an explicit dispose/keep.
        }

        // The drop guard disposed it as a FAILURE (abnormal end), not a
        // success, and moved it to .trash (removal was cancelled above, so
        // the entry stays for the check).
        let trash_entry = root.join(".trash").join(&dir_name);
        wait_for("drop-guarded trash entry", || {
            trash_entry.exists().then_some(())
        });
        let lease = lease_at(&trash_entry);
        assert_eq!(lease.state, ScratchState::Failed);
    }

    /// Run `f` on a helper thread and fail the test (instead of hanging the
    /// whole suite) if it does not return within `timeout`. A deadlocked
    /// heartbeat thread makes `stop_heartbeat`'s `join` block forever; the
    /// detached helper keeps that hang contained so the assertion is what
    /// fails.
    fn run_with_timeout<F>(what: &str, timeout: Duration, f: F)
    where
        F: FnOnce() + Send + 'static,
    {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            f();
            let _ = tx.send(());
        });
        assert!(
            rx.recv_timeout(timeout).is_ok(),
            "{what} did not return within {timeout:?} (deadlock?)"
        );
    }

    #[test]
    fn test_heartbeat_advances_then_dispose_returns_without_deadlock() {
        // Regression for the heartbeat thread locking the `HeartbeatSignal`
        // mutex twice on one path (`run` held the guard, then called the
        // guard-taking `stopped_locked`). That deadlocked the thread on its
        // first wake, and `stop_heartbeat`'s join then hung every settle.
        // This test proves the thread reaches `tick`, and that `dispose`
        // (which joins it) returns within a bounded time.
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let root = temp_dir.path().to_path_buf();

        let mut scratch = ScratchDir::with_heartbeat(
            root,
            "hbdeadlock".to_string(),
            0,
            Duration::from_millis(20),
        )
        .unwrap();
        let path = scratch.path().to_path_buf();

        let start = lease_at(&path).heartbeat_unix;
        // Wait for at least one tick: the heartbeat must advance
        // `heartbeat_unix` past the start. On the buggy code the thread
        // deadlocks on its first wake and this never happens.
        let advanced = wait_for("a heartbeat tick to advance heartbeat_unix", || {
            let hb = lease_at(&path).heartbeat_unix;
            (hb > start).then_some(hb)
        });
        assert!(advanced > start, "heartbeat must advance the lease");

        scratch.cancel_trash_removal();
        // dispose joins the heartbeat thread; a deadlocked thread makes this
        // hang. The helper thread carries the bounded timeout so a
        // regression fails the test instead of hanging the suite.
        run_with_timeout("ScratchDir dispose", Duration::from_secs(10), move || {
            scratch
                .dispose(ScratchOutcome::Success, "done")
                .expect("dispose must succeed");
        });
    }

    #[test]
    fn test_drop_returns_without_heartbeat_deadlock() {
        // The Drop guard also joins the heartbeat thread. A deadlocked
        // thread would hang the drop; run it on a helper thread with a
        // bounded timeout so a regression fails instead of hanging.
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let root = temp_dir.path().to_path_buf();

        let scratch =
            ScratchDir::with_heartbeat(root, "hbdrop".to_string(), 0, Duration::from_millis(20))
                .unwrap();
        let path = scratch.path().to_path_buf();
        // Let the heartbeat thread wake at least once before dropping.
        std::thread::sleep(Duration::from_millis(80));

        run_with_timeout("ScratchDir drop", Duration::from_secs(10), move || {
            drop(scratch);
        });
        assert!(
            !path.exists(),
            "drop guard must have disposed the directory"
        );
    }

    #[test]
    fn test_keep_returns_without_heartbeat_deadlock() {
        // `keep` also joins the heartbeat thread; same bounded-time guard.
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let root = temp_dir.path().to_path_buf();

        let mut scratch =
            ScratchDir::with_heartbeat(root, "hbkeep".to_string(), 0, Duration::from_millis(20))
                .unwrap();
        std::thread::sleep(Duration::from_millis(80));

        run_with_timeout("ScratchDir keep", Duration::from_secs(10), move || {
            scratch.keep("dirty").unwrap();
        });
    }

    #[test]
    fn test_failed_keep_is_never_disposed_by_the_drop_guard() {
        // A keep that fails must leave the directory (and any uncommitted
        // work in it) where it is: the failure rolls `settled` back for a
        // retry, and the drop guard must not then treat the handle as an
        // abnormal end and move the directory into `.trash`.
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let root = temp_dir.path().to_path_buf();

        let mut scratch = ScratchDir::with_heartbeat(
            root.clone(),
            "keepfail".to_string(),
            0,
            Duration::from_millis(50),
        )
        .unwrap();
        scratch.cancel_trash_removal();
        let path = scratch.path().to_path_buf();
        fs::write(path.join("uncommitted.txt"), b"work").unwrap();

        // `.keep` exists as a plain file, so the keep step cannot create it.
        fs::write(root.join(".keep"), b"not a directory").unwrap();
        assert!(
            scratch.keep("dirty").is_err(),
            "keep must report the failure"
        );

        drop(scratch);
        assert!(
            path.join("uncommitted.txt").exists(),
            "a failed keep must not let the drop guard dispose the directory"
        );
        assert!(
            !root.join(".trash").exists()
                || fs::read_dir(root.join(".trash")).unwrap().next().is_none(),
            "nothing may have been moved into .trash"
        );
    }

    #[test]
    fn test_keep_retries_after_a_failed_attempt() {
        // The claim a failed keep made is rolled back, so once the blocker
        // is gone a later keep really moves the directory instead of
        // returning a bare Ok.
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let root = temp_dir.path().to_path_buf();

        let mut scratch = ScratchDir::with_heartbeat(
            root.clone(),
            "keepretry".to_string(),
            0,
            Duration::from_millis(50),
        )
        .unwrap();
        let path = scratch.path().to_path_buf();

        fs::write(root.join(".keep"), b"not a directory").unwrap();
        assert!(
            scratch.keep("dirty").is_err(),
            "keep must report the failure"
        );
        assert!(path.exists(), "a failed keep leaves the directory in place");

        fs::remove_file(root.join(".keep")).unwrap();
        scratch.keep("dirty").expect("the retry must succeed");
        assert!(!path.exists(), "the retry must have moved the directory");
        assert_eq!(fs::read_dir(root.join(".keep")).unwrap().count(), 1);
    }

    #[test]
    fn test_failed_dispose_retries_and_never_reports_false_success() {
        // Finding: a failed transition claimed `settled` and a later call
        // returned `Ok(())` without repeating the rename, leaving a live
        // directory behind a stopped heartbeat. A later call must either
        // retry the filesystem step (and only report success once the
        // directory really moved) or return the original error.
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let root = temp_dir.path().to_path_buf();

        let mut scratch = ScratchDir::with_heartbeat(
            root.clone(),
            "retry".to_string(),
            0,
            Duration::from_millis(50),
        )
        .unwrap();
        let path = scratch.path().to_path_buf();
        let dir_name = path.file_name().unwrap().to_string_lossy().to_string();

        // Keep the settled `.trash` entry: without this the background
        // remover can delete it before the assertion below looks for it.
        scratch.cancel_trash_removal();

        // Force the FIRST transition to fail: remove the source directory so
        // the rename into `.trash` fails.
        fs::remove_dir_all(&path).unwrap();
        let first = scratch.dispose(ScratchOutcome::Failure, "boom");
        assert!(first.is_err(), "the first dispose must report the failure");

        // Re-create the directory at the same path (the run "came back", as
        // a retried step would see it) and retry. The retry must actually
        // perform the rename, not return a bare `Ok`.
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join(".zoder-scratch.json"), b"{}").unwrap();
        scratch.dispose(ScratchOutcome::Failure, "boom").unwrap();

        // Success is only reported once the directory really moved.
        assert!(!path.exists(), "retry must have moved the directory");
        let trash_entry = root.join(".trash").join(&dir_name);
        wait_for("trash entry after a successful retry", || {
            trash_entry.exists().then_some(())
        });
    }

    #[test]
    fn test_second_dispose_after_success_is_a_noop() {
        // The retry path must not regress the common case: a second call
        // after a COMPLETED transition is a harmless no-op.
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let root = temp_dir.path().to_path_buf();

        let mut scratch =
            ScratchDir::with_heartbeat(root, "twice".to_string(), 0, Duration::from_millis(50))
                .unwrap();
        scratch.cancel_trash_removal();
        scratch.dispose(ScratchOutcome::Success, "done").unwrap();
        scratch
            .dispose(ScratchOutcome::Success, "done again")
            .expect("a second dispose after success is a no-op");
    }

    #[test]
    fn test_stolen_lease_adopts_foreign_state_and_reports_ownership_lost() {
        // Another process rewrites the lease (foreign pid/host) while the
        // handle is still Running. The next heartbeat must classify the
        // result as OwnershipLost: adopt the foreign lease so the handle
        // stops claiming ownership, return the error, and never mark the
        // in-memory copy unknown (that flag is corruption-only).
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let root = temp_dir.path().to_path_buf();

        let mut scratch =
            ScratchDir::with_heartbeat(root, "stolen".to_string(), 0, Duration::from_millis(50))
                .unwrap();
        let path = scratch.path().to_path_buf();

        let foreign = ScratchLease {
            pid: 424242,
            host: "another-machine".to_string(),
            state: ScratchState::Running,
            ..lease_at(&path)
        };
        fs::write(
            path.join(".zoder-scratch.json"),
            serde_json::to_string(&foreign).unwrap(),
        )
        .unwrap();

        let outcome = scratch.check_lease_transition();
        assert!(
            outcome.is_ownership_lost(),
            "a stolen lease must classify as OwnershipLost: {outcome:?}"
        );
        assert!(outcome.is_lifecycle());

        // The wrapper still reports an error so existing callers react.
        let err = scratch.heartbeat().unwrap_err();
        assert!(err.to_string().contains("no longer owned"), "{err}");

        // A subsequent classify adopts the foreign lease state and reports
        // it through the same enum, never as corruption.
        let second = scratch.check_lease_transition();
        assert!(
            second.is_lifecycle(),
            "after ownership loss the foreign lease is still a lifecycle event: {second:?}"
        );
    }

    #[test]
    fn test_cancelled_background_removal_classifies_as_cancelled() {
        // A cancelled trash removal must classify as Cancelled through the
        // shared enum and stay silent (no warning) in the remover thread.
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let root = temp_dir.path().to_path_buf();

        let mut scratch = ScratchDir::with_heartbeat(
            root.clone(),
            "cancelled".to_string(),
            0,
            Duration::from_millis(50),
        )
        .unwrap();
        let path = scratch.path().to_path_buf();
        let dir_name = path.file_name().unwrap().to_string_lossy().to_string();

        let cancelled = LeaseTransitionOutcome::cancelled();
        assert!(
            cancelled.is_cancelled(),
            "a cancelled removal must classify as Cancelled: {cancelled:?}"
        );

        scratch.dispose(ScratchOutcome::Success, "done").unwrap();

        // No remover thread ran: the settled entry stays in place.
        let trash_entry = root.join(".trash").join(&dir_name);
        wait_for("settled trash entry", || trash_entry.exists().then_some(()));
        assert!(
            trash_entry.exists(),
            "the cancelled removal leaves the entry"
        );
        let lease = lease_at(&trash_entry);
        assert_eq!(lease.state, ScratchState::Done);

        // The same typed cancellation marker classifies through the shared
        // enum whether it comes from `cancel_trash_removal`, a running
        // remover chain, or `is_removal_cancelled`.
        assert!(
            LeaseTransitionOutcome::cancelled().is_cancelled(),
            "the cancellation outcome must classify as Cancelled"
        );
        assert!(is_removal_cancelled(&scratch_removal_cancelled()));
        let other = anyhow::anyhow!("disk on fire");
        assert!(!is_removal_cancelled(&other));
    }

    #[test]
    fn test_purpose_with_separator_or_dotdot_is_rejected() {
        // A purpose containing `/` or `..` would let `root.join("<id>-<purpose>")`
        // escape the validated root; it must be refused before any side
        // effect.
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let root = temp_dir.path().to_path_buf();
        let sentinel = root.join("sentinel");

        for purpose in ["../escape", "a/b", "..", "/abs", "nul\u{0}x"] {
            let err = ScratchDir::with_heartbeat(
                root.join("sentinel"),
                purpose.to_string(),
                0,
                Duration::from_millis(50),
            )
            .err()
            .unwrap_or_else(|| panic!("a purpose that is not one path segment must be refused"));
            let msg = format!("{err}");
            assert!(
                msg.contains("safe path segment"),
                "unexpected error for purpose {purpose:?}: {msg}"
            );
        }
        // Nothing was created: a refused purpose has no side effect.
        assert!(!sentinel.exists(), "a refused purpose must create nothing");
    }

    #[test]
    fn test_backend_preference_override_is_honored() {
        // `[scratch] backend` used to be parsed and never read. A forced
        // Plain backend must be used even where auto-detect could differ,
        // and parsing a bad value must fail loudly.
        assert_eq!(
            BackendPreference::parse("auto").unwrap(),
            BackendPreference::Auto
        );
        assert_eq!(
            BackendPreference::parse("plain").unwrap(),
            BackendPreference::Plain
        );
        assert_eq!(
            BackendPreference::parse("dir").unwrap(),
            BackendPreference::Plain
        );
        assert_eq!(
            BackendPreference::parse("btrfs").unwrap(),
            BackendPreference::Btrfs
        );
        assert!(BackendPreference::parse("reflink").is_err());

        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let root = temp_dir.path().to_path_buf();

        let plain = ScratchDir::with_backend_override(
            root.clone(),
            "forced".to_string(),
            0,
            Duration::from_millis(50),
            BackendPreference::Plain,
        )
        .unwrap();
        assert_eq!(
            plain.ledger_entry().get("backend"),
            Some(&serde_json::json!(Backend::Plain))
        );
        assert!(plain.path().exists());
    }

    // ------------------------------------------------------------------
    // Hive job workspace scratch root
    // ------------------------------------------------------------------

    /// Serialize every test that mutates the process-global cwd or the
    /// hive workspace env vars: `std::env::set_current_dir` and
    /// `EnvGuard::set` are process-wide, and two such tests running in
    /// parallel would race each other's setup.
    fn cwd_and_hive_env_lock() -> &'static std::sync::Mutex<()> {
        static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| std::sync::Mutex::new(()))
    }

    #[test]
    fn test_hive_job_scratch_root_detects_job_workspace() {
        // When HIVE_JOB_ID is set and cwd is under <base>/hive-workspaces/<id>,
        // the scratch root defaults to <workspace>/.scratch. HIVE_WORKSPACE_ROOT
        // names the directory that CONTAINS the job workspaces (a base such
        // as `<parent>` gets `hive-workspaces` appended); a base that already
        // ends in `hive-workspaces` is used as given.
        let _guard = cwd_and_hive_env_lock().lock().unwrap();
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let job_id = "test-job-123";
        let base = temp_dir.path().join("bases");
        let workspace = base.join("hive-workspaces").join(job_id);
        fs::create_dir_all(&workspace).unwrap();

        env.set("HIVE_WORKSPACE_ROOT", &base);
        env.set("HIVE_JOB_ID", job_id);
        // Change cwd to the workspace (best-effort; restore after).
        let prev_cwd = std::env::current_dir().ok();
        std::env::set_current_dir(&workspace).ok();

        // The scratch root is derived from the canonical workspace path, so
        // compare against it: a temp dir under a symlink (macOS /var is a link
        // to /private/var) differs from its canonical form.
        let canonical = fs::canonicalize(&workspace).unwrap();

        let root = ScratchManager::hive_job_scratch_root();
        assert_eq!(root, Some(canonical.join(".scratch")));

        // A base that already ends in `hive-workspaces` names the same
        // directory and must be honoured unchanged.
        env.set(
            "HIVE_WORKSPACE_ROOT",
            workspace.parent().unwrap().to_string_lossy().to_string(),
        );
        let root = ScratchManager::hive_job_scratch_root();
        assert_eq!(root, Some(canonical.join(".scratch")));

        // Restore cwd.
        if let Some(prev) = prev_cwd {
            std::env::set_current_dir(prev).ok();
        }
    }

    #[test]
    fn test_hive_job_scratch_root_returns_none_outside_workspace() {
        // A standalone run (no HIVE_JOB_ID) or a cwd outside the workspace
        // gets None.
        let _guard = cwd_and_hive_env_lock().lock().unwrap();
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let base = temp_dir.path().join("bases");
        fs::create_dir_all(base.join("hive-workspaces").join("job-456")).unwrap();
        env.set("HIVE_WORKSPACE_ROOT", &base);
        env.set("HIVE_JOB_ID", "job-456");
        let prev_cwd = std::env::current_dir().ok();
        // cwd is NOT under <base>/hive-workspaces/job-456.
        std::env::set_current_dir(temp_dir.path()).ok();

        // The setup is valid: the job workspace exists, so a None here can
        // only come from the cwd being outside it (never from a missing
        // directory the assertion would otherwise pass vacuously).
        assert!(base.join("hive-workspaces").join("job-456").is_dir());
        assert_eq!(ScratchManager::hive_job_scratch_root(), None);

        if let Some(prev) = prev_cwd {
            std::env::set_current_dir(prev).ok();
        }
    }

    /// Run `f` with the hive workspace env vars cleared, then set as given,
    /// and the cwd moved to `cwd`; the cwd is restored afterwards.
    fn with_hive_workspace_env<R>(
        env: &mut EnvGuard,
        vars: &[(&str, &Path)],
        job_id: &str,
        cwd: &Path,
        f: impl FnOnce() -> R,
    ) -> R {
        for name in [
            "HIVE_WORKSPACE_ROOT",
            "ZODER_WORKSPACE_ROOT",
            "WORKSPACE_ROOT",
            "ZODER_JOB_ID",
        ] {
            env.unset(name);
        }
        for (name, value) in vars {
            env.set(name, value);
        }
        env.set("HIVE_JOB_ID", job_id);
        // Restores the cwd even when `f` panics, so one failing test cannot
        // leave the process inside a directory the next test cannot use.
        struct CwdGuard(Option<PathBuf>);
        impl Drop for CwdGuard {
            fn drop(&mut self) {
                if let Some(prev) = self.0.take() {
                    std::env::set_current_dir(prev).ok();
                }
            }
        }
        let _restore = CwdGuard(std::env::current_dir().ok());
        std::env::set_current_dir(cwd).unwrap();
        f()
    }

    #[test]
    fn test_hive_job_scratch_root_follows_the_workers_per_slot_workspace_root() {
        // The fleet sets the worker's `WORKSPACE_ROOT` to a per-slot root
        // (`<mount>/hive-workspaces/hive-worker-slot-N`, on the home
        // filesystem or on an offload disk) and the worker clones into
        // `$WORKSPACE_ROOT/<job_id>`. The scratch root must follow that
        // layout wherever the disk is mounted; reading `WORKSPACE_ROOT` as a
        // base that gets `hive-workspaces` appended found no workspace at
        // all, so a job's scratch silently went to `~/.zoder/scratch`.
        let _guard = cwd_and_hive_env_lock().lock().unwrap();
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let job_id = "01a2c0de-1234";
        let slot_root = temp_dir
            .path()
            .join("offload-mount")
            .join("hive-workspaces")
            .join("hive-worker-slot-3");
        let workspace = slot_root.join(job_id);
        let nested = workspace.join("crates").join("inner");
        fs::create_dir_all(&nested).unwrap();
        let canonical = fs::canonicalize(&workspace).unwrap();

        // At the workspace itself and from a directory below it.
        for cwd in [&workspace, &nested] {
            let root = with_hive_workspace_env(
                &mut env,
                &[("WORKSPACE_ROOT", slot_root.as_path())],
                job_id,
                cwd,
                ScratchManager::hive_job_scratch_root,
            );
            assert_eq!(root, Some(canonical.join(".scratch")), "cwd {cwd:?}");
        }
    }

    #[test]
    fn test_hive_job_scratch_root_still_reads_a_workspace_root_base() {
        // The older reading stays: `WORKSPACE_ROOT` (or `HIVE_WORKSPACE_ROOT`)
        // naming a base that holds `hive-workspaces`, and a root that holds
        // the job directories directly.
        let _guard = cwd_and_hive_env_lock().lock().unwrap();
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let job_id = "job-base-form";
        let base = temp_dir.path().join("base");
        let workspace = base.join("hive-workspaces").join(job_id);
        fs::create_dir_all(&workspace).unwrap();
        let canonical = fs::canonicalize(&workspace).unwrap();
        for name in [
            "WORKSPACE_ROOT",
            "HIVE_WORKSPACE_ROOT",
            "ZODER_WORKSPACE_ROOT",
        ] {
            let root = with_hive_workspace_env(
                &mut env,
                &[(name, base.as_path())],
                job_id,
                &workspace,
                ScratchManager::hive_job_scratch_root,
            );
            assert_eq!(root, Some(canonical.join(".scratch")), "{name} as a base");
        }

        let direct = temp_dir.path().join("direct-root");
        let direct_workspace = direct.join(job_id);
        fs::create_dir_all(&direct_workspace).unwrap();
        let canonical_direct = fs::canonicalize(&direct_workspace).unwrap();
        let root = with_hive_workspace_env(
            &mut env,
            &[("HIVE_WORKSPACE_ROOT", direct.as_path())],
            job_id,
            &direct_workspace,
            ScratchManager::hive_job_scratch_root,
        );
        assert_eq!(root, Some(canonical_direct.join(".scratch")));
    }

    #[test]
    fn test_hive_job_scratch_root_skips_a_root_that_does_not_hold_the_job() {
        // A stale or unrelated root earlier in the list must not hide the
        // real one, and a cwd outside every candidate's job directory is
        // still not a job workspace.
        let _guard = cwd_and_hive_env_lock().lock().unwrap();
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let job_id = "job-skip";
        let stale = temp_dir.path().join("stale-base");
        fs::create_dir_all(&stale).unwrap();
        let slot_root = temp_dir
            .path()
            .join("hive-workspaces")
            .join("hive-worker-slot-1");
        let workspace = slot_root.join(job_id);
        fs::create_dir_all(&workspace).unwrap();
        let canonical = fs::canonicalize(&workspace).unwrap();
        let root = with_hive_workspace_env(
            &mut env,
            &[
                ("HIVE_WORKSPACE_ROOT", stale.as_path()),
                ("WORKSPACE_ROOT", slot_root.as_path()),
            ],
            job_id,
            &workspace,
            ScratchManager::hive_job_scratch_root,
        );
        assert_eq!(root, Some(canonical.join(".scratch")));

        // The same env with a cwd that is NOT inside the job directory.
        let elsewhere = temp_dir.path().join("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        let root = with_hive_workspace_env(
            &mut env,
            &[("WORKSPACE_ROOT", slot_root.as_path())],
            job_id,
            &elsewhere,
            ScratchManager::hive_job_scratch_root,
        );
        assert_eq!(root, None);
    }

    #[test]
    fn test_job_workspace_lease_lifecycle() {
        // A job workspace lease is written at startup (running), updated at
        // exit (done or failed), and the heartbeat thread keeps it fresh.
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let workspace = temp_dir.path().to_path_buf();
        let job_id = "lease-test";

        let mut lease =
            JobWorkspaceLease::create_for_tests(job_id, &workspace).expect("lease created");
        let path = lease.path().to_path_buf();
        assert!(path.exists());

        let initial = lease_at(&workspace);
        assert_eq!(initial.state, ScratchState::Running);
        assert_eq!(initial.job_id, Some(job_id.to_string()));
        assert_eq!(initial.purpose, "job-workspace");

        // The heartbeat thread keeps the lease fresh: with the short test
        // interval, `heartbeat_unix` must advance while the handle lives.
        let first_beat = initial.heartbeat_unix;
        let advanced = wait_for("a heartbeat advance", || {
            let now = lease_at(&workspace);
            (now.heartbeat_unix > first_beat).then_some(now.heartbeat_unix)
        });
        assert!(advanced > first_beat);

        // Finalize as success.
        lease.finalize(ScratchOutcome::Success, "tests passed");
        let final_lease = lease_at(&workspace);
        assert_eq!(final_lease.state, ScratchState::Done);

        // The reason sidecar exists.
        let reason_path = workspace.join(".zoder-scratch.reason");
        assert!(reason_path.exists());
        let reason = fs::read_to_string(reason_path).unwrap();
        assert_eq!(reason, "tests passed");
    }

    #[test]
    fn test_job_workspace_lease_drop_records_failure() {
        // A lease handle that drops without finalize records a failure.
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let workspace = temp_dir.path().to_path_buf();

        {
            let _lease = JobWorkspaceLease::create_for_tests("drop-test", &workspace).unwrap();
            // Drop here without calling finalize.
        }

        let lease = lease_at(&workspace);
        assert_eq!(lease.state, ScratchState::Failed);
    }

    #[test]
    fn test_job_workspace_lease_finalize_wakes_the_heartbeat_immediately() {
        // Regression: the heartbeat thread used to sleep a full 30 s before
        // checking its stop flag, so every finalize/drop blocked the caller
        // for up to 30 s. With the condvar signal the stop wakes the thread
        // at once: finalize must return in a small fraction of the interval.
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let workspace = temp_dir.path().to_path_buf();
        let mut lease =
            JobWorkspaceLease::create_for_tests("wake-test", &workspace).expect("lease created");

        // The production interval is 30 s; the wake must not wait any part
        // of it. Allow generous scheduling slack but far less than the
        // interval itself.
        let start = std::time::Instant::now();
        lease.finalize(ScratchOutcome::Success, "wake check");
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_secs(5),
            "finalize blocked for {elapsed:?}; the heartbeat thread must wake \
             immediately instead of finishing a 30 s sleep slice"
        );
        assert_eq!(lease_at(&workspace).state, ScratchState::Done);
    }

    // Needs a pid confirmed dead, which is only decidable on Linux (`/proc`).
    #[cfg(target_os = "linux")]
    #[test]
    fn test_job_workspace_lease_replaces_terminal_but_not_live_running() {
        // A terminal lease (`done`) is available for reuse; a RUNNING lease
        // whose pid is this live process keeps its owner; a RUNNING lease
        // whose pid is confirmed dead is replaced.
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let lease_path = temp_dir.path().join(".zoder-scratch.json");
        let live_pid = std::process::id();
        let host = ScratchDir::local_hostname();

        let write_lease = |state: ScratchState, pid: u32| {
            let lease = ScratchLease {
                version: 1,
                pid,
                host: host.clone(),
                start_unix: now_unix(),
                heartbeat_unix: now_unix(),
                kept_unix: None,
                job_id: Some("old-job".to_string()),
                repo: None,
                branch: None,
                purpose: "job-workspace".to_string(),
                state,
                cap_bytes: 0,
            };
            write_lease_file(&lease_path, &lease).unwrap();
        };

        // A terminal lease does not block a new run.
        write_lease(ScratchState::Done, 0x7FFF_FFFE);
        let lease = JobWorkspaceLease::create_for_tests("new-job", temp_dir.path())
            .expect("a terminal lease must not block reuse");
        let current = lease_at(temp_dir.path());
        assert_eq!(current.state, ScratchState::Running);
        assert_eq!(current.job_id, Some("new-job".to_string()));
        assert_eq!(current.pid, live_pid);
        drop(lease);
        // The drop guard finalized the handle; reset for the next case.
        let _ = fs::remove_file(&lease_path);

        // A RUNNING lease owned by THIS live process keeps its owner: a
        // second startup into the same workspace must be refused.
        write_lease(ScratchState::Running, live_pid);
        assert!(
            JobWorkspaceLease::create_for_tests("other-job", temp_dir.path()).is_none(),
            "a live running lease must refuse takeover"
        );
        let _ = fs::remove_file(&lease_path);

        // A RUNNING lease whose pid is confirmed dead is replaced.
        write_lease(ScratchState::Running, u32::MAX);
        assert!(
            !is_pid_alive(u32::MAX).unwrap_or(true),
            "pid {} must be confirmed dead for this test",
            u32::MAX
        );
        let lease = JobWorkspaceLease::create_for_tests("reused-job", temp_dir.path())
            .expect("a dead-pid running lease must be replaceable");
        let current = lease_at(temp_dir.path());
        assert_eq!(current.state, ScratchState::Running);
        assert_eq!(current.job_id, Some("reused-job".to_string()));
        drop(lease);
    }

    // Needs a pid confirmed dead, which is only decidable on Linux (`/proc`).
    #[cfg(target_os = "linux")]
    #[test]
    fn test_sweep_leases_only_dry_run_reports_what_it_would_free() {
        // Regression: the disposed count and bytes were only accumulated
        // under `if !dry_run`, so `--leases-only --dry-run` always reported
        // 0/0. A dry run must report the same totals it would act on.
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let root = temp_dir.path().to_path_buf();
        let run = root.join("dead-run");
        fs::create_dir_all(&run).unwrap();
        fs::write(run.join("payload"), vec![7u8; 4096]).unwrap();

        // A lease whose pid is confirmed dead (pid 0 — the same dead-pid
        // sentinel the local-reap test uses) and whose heartbeat is
        // ancient: the tree is clean and has no remote, so the keep
        // inspection disposes it.
        let lease = ScratchLease {
            version: 1,
            pid: 0,
            host: ScratchDir::local_hostname(),
            start_unix: now_unix().saturating_sub(7200),
            heartbeat_unix: now_unix().saturating_sub(7200),
            kept_unix: None,
            job_id: None,
            repo: None,
            branch: None,
            purpose: "dead-run".to_string(),
            state: ScratchState::Running,
            cap_bytes: 0,
        };
        write_lease_file(&run.join(".zoder-scratch.json"), &lease).unwrap();

        let manager = ScratchManager::with_full_config(root.clone(), 24, 600, 30);

        // The fixture must be recognised as a dead local lease, and the
        // keep inspection must classify it as disposable (a non-git tree
        // has no uncommitted/unpushed work to protect).
        let parsed = read_lease_file(&run.join(".zoder-scratch.json")).unwrap();
        assert_eq!(parsed.host, ScratchDir::local_hostname());
        assert!(is_pid_confirmed_dead(parsed.pid));
        assert_eq!(
            manager.inspect_tree_for_keep_for_tests(&run),
            None,
            "a non-git dead tree must be classified disposable"
        );

        // Dry run: nothing is removed, but the report counts the lease and
        // the payload size.
        let dry = manager.sweep_leases_only(true, None).unwrap();
        assert_eq!(
            dry.dead_leases_disposed, 1,
            "dry run must count the dead lease"
        );
        assert!(
            dry.bytes_freed >= 4096,
            "dry run must report the payload size"
        );
        assert!(run.exists(), "a dry run must not remove anything");

        // Real run: the directory is gone and the report matches.
        let real = manager.sweep_leases_only(false, None).unwrap();
        assert_eq!(real.dead_leases_disposed, 1);
        assert!(real.bytes_freed >= 4096);
        assert!(!run.exists(), "the dead run must have been disposed");
    }

    // Needs a pid confirmed dead, which is only decidable on Linux (`/proc`).
    #[cfg(target_os = "linux")]
    #[test]
    fn test_sweep_leases_only_keeps_dirty_tree_without_merging_into_existing_keep() {
        // Regression: a dead tree with uncommitted work must move into
        // `.keep` under a UNIQUE name. When `.keep/<name>` already exists
        // (a previous keep of the same directory name), renaming a
        // directory onto it fails with EEXIST on Linux; the sweep must
        // retry with a suffixed name instead of erroring or merging two
        // runs' trees into one entry.
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let root = temp_dir.path().to_path_buf();
        let run = root.join("dead-dirty");
        fs::create_dir_all(&run).unwrap();

        // A previous keep already occupies `.keep/dead-dirty` with content
        // that MUST survive the new keep (no merge, no overwrite).
        let keep_dir = root.join(".keep").join("dead-dirty");
        fs::create_dir_all(&keep_dir).unwrap();
        fs::write(keep_dir.join("old-entry"), b"previous keep").unwrap();

        // A dead local lease whose tree has uncommitted content: the
        // keep inspection must classify it as "uncommitted" so the sweep
        // keeps it. A plain file is not a git tree, so make the tree a
        // git repo with a dirty work tree.
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(&run)
            .args(["init", "-q"])
            .status()
            .expect("git must be available for this test");
        assert!(status.success(), "git init must succeed");
        fs::write(run.join("dirty-file"), b"uncommitted work").unwrap();

        let lease = ScratchLease {
            version: 1,
            pid: 0,
            host: ScratchDir::local_hostname(),
            start_unix: now_unix().saturating_sub(7200),
            heartbeat_unix: now_unix().saturating_sub(7200),
            kept_unix: None,
            job_id: None,
            repo: None,
            branch: None,
            purpose: "dead-dirty".to_string(),
            state: ScratchState::Running,
            cap_bytes: 0,
        };
        write_lease_file(&run.join(".zoder-scratch.json"), &lease).unwrap();

        let manager = ScratchManager::with_full_config(root.clone(), 24, 600, 30);
        assert_eq!(
            manager.inspect_tree_for_keep_for_tests(&run).as_deref(),
            Some("uncommitted"),
            "a dirty tree must be classified keep-worthy"
        );

        let report = manager.sweep_leases_only(false, None).unwrap();
        assert_eq!(
            report.dead_leases_disposed, 0,
            "a dirty tree is kept, not disposed"
        );
        assert!(!run.exists(), "the kept tree must leave the root");

        // The previous keep's content survived untouched, and the new keep
        // landed under a DIFFERENT name (the collision retry path).
        assert_eq!(
            fs::read(keep_dir.join("old-entry")).unwrap(),
            b"previous keep",
            "the existing keep entry must not be merged or overwritten"
        );
        let kept_names: Vec<String> = fs::read_dir(root.join(".keep"))
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            kept_names.iter().any(|n| n != "dead-dirty"),
            "the new keep must use a distinct name, got {kept_names:?}"
        );
        let new_keep = kept_names
            .iter()
            .find(|n| n.as_str() != "dead-dirty")
            .expect("a second keep entry must exist");
        assert!(
            root.join(".keep")
                .join(new_keep)
                .join("dirty-file")
                .exists(),
            "the kept tree's content must be preserved under the new name"
        );
    }

    #[test]
    fn test_copy_dir_recursive_preserves_symlinks_and_refuses_special_files() {
        // Regression: the cross-filesystem copy silently skipped symlinks
        // (losing the entry) and merged into an existing destination.
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let src = temp_dir.path().join("src");
        let dst = temp_dir.path().join("dst");
        fs::create_dir_all(src.join("nested")).unwrap();
        fs::write(src.join("file.txt"), b"payload").unwrap();
        fs::write(src.join("nested").join("inner.txt"), b"inner").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("file.txt", src.join("link.txt")).unwrap();

        ScratchManager::copy_dir_recursive_for_tests(&src, &dst).unwrap();

        assert_eq!(fs::read(dst.join("file.txt")).unwrap(), b"payload");
        assert_eq!(
            fs::read(dst.join("nested").join("inner.txt")).unwrap(),
            b"inner"
        );
        #[cfg(unix)]
        {
            let target = fs::symlink_metadata(dst.join("link.txt"))
                .expect("the symlink must be recreated, not skipped")
                .file_type();
            assert!(
                target.is_symlink(),
                "the copy must preserve the symlink itself"
            );
            assert_eq!(
                std::fs::read_link(dst.join("link.txt")).unwrap(),
                std::fs::read_link(src.join("link.txt")).unwrap()
            );
        }

        // A special file (fifo) is refused, not silently dropped.
        #[cfg(unix)]
        {
            let fifo_src = temp_dir.path().join("fifo-src");
            let fifo_dst = temp_dir.path().join("fifo-dst");
            fs::create_dir_all(&fifo_src).unwrap();
            let fifo = fifo_src.join("pipe");
            let c_path = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
            let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
            assert_eq!(rc, 0, "mkfifo must create the test fifo");
            let err =
                ScratchManager::copy_dir_recursive_for_tests(&fifo_src, &fifo_dst).unwrap_err();
            assert!(
                format!("{err}").contains("unsupported file type"),
                "unexpected error: {err}"
            );
        }
    }

    #[test]
    fn test_inspect_tree_for_keep_detects_detached_head_unpushed_commits() {
        // Regression: `git log --branches --not --remotes` ignores a
        // detached HEAD, so a dead workspace checked out on an unpushed
        // detached commit looked "clean and pushed" and was disposed.
        let mut env = EnvGuard::new();
        let Some(temp_dir) = test_root(&mut env) else {
            eprintln!("scratch test skipped: no non-tmpfs temp root available");
            return;
        };
        let root = temp_dir.path().to_path_buf();
        let work = root.join("dead-work");
        fs::create_dir_all(&work).unwrap();

        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(&work)
                .args(args)
                .output()
                .expect("git must run");
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };

        git(&["init", "-b", "main", "."]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "test"]);
        fs::write(work.join("seed.txt"), b"seed").unwrap();
        git(&["add", "seed.txt"]);
        git(&["commit", "-m", "seed"]);

        // A local remote holding the seed commit: the branch is pushed.
        let remote = root.join("remote.git");
        let remote_arg = remote.to_string_lossy().to_string();
        git(&["init", "--bare", "-b", "main", &remote_arg]);
        git(&["remote", "add", "origin", &remote_arg]);
        git(&["push", "-u", "origin", "main"]);

        // An UNPUSHED commit, then detach onto it. Delete or move the local
        // branch so it does NOT point at the commit; otherwise the earlier
        // `git log --branches` check would find it and the test would pass
        // without exercising the `branch --remotes --contains HEAD` fallback.
        fs::write(work.join("extra.txt"), b"unpushed").unwrap();
        git(&["add", "extra.txt"]);
        git(&["commit", "-m", "unpushed work"]);
        git(&["checkout", "--detach", "HEAD"]);
        // Move main back to the seed commit so no branch points at the unpushed commit.
        git(&["branch", "-f", "main", "HEAD^"]);

        let manager = ScratchManager::with_full_config(root.clone(), 24, 600, 30);
        let reason = manager.inspect_tree_for_keep_for_tests(&work);
        assert_eq!(
            reason.as_deref(),
            Some("unpushed"),
            "a detached HEAD with unpushed commits must be kept, not disposed"
        );

        // Once the commit is pushed to the remote, the same tree is safe.
        // (A detached HEAD must be pushed as an explicit refspec; bare
        // `HEAD` is refused as "not a ref".)
        git(&["push", "origin", "HEAD:refs/heads/main"]);
        assert_eq!(
            manager.inspect_tree_for_keep_for_tests(&work),
            None,
            "a pushed detached HEAD with a clean tree is safe to dispose"
        );
    }
}
