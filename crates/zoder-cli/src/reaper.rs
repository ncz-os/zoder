//! Reap the processes an agentic `loop`/`rescue` leaked into the workspace.
//!
//! 2026-10-21 (a fleet host, a fleet job): a `zoder loop` driven through the
//! zeroclaw ACP agent had the agent start 368 `yes` load generators in the
//! background. They ran for ~2 h at load average 376 and survived BOTH the end
//! of the loop and the job runner's 7200 s timeout, because the worker only
//! kills zoder's own process group (`os.killpg`) and those processes belong to
//! the zeroclaw daemon's tool shells — a different tree entirely.
//!
//! So the loop must own its blast radius: on EVERY exit path (success,
//! failure, `--loop-timeout`/`--agent-timeout`, SIGTERM, SIGINT, panic
//! unwind) cancel the agent session first, then kill what the agent left
//! behind, then sweep once more for anything the engine minted while we were
//! killing. `Drop` cannot await, so the panic path sends the cancel over a
//! blocking socket — thinner than the async path, but it lands before the
//! reap, which is the order that matters.
//!
//! Selection is deliberately narrow, because "kill stuff on exit" on a shared
//! host is how you take down somebody else's session:
//!
//! * same uid (`getuid()`) — never another user's processes,
//! * cwd inside the `-C` directory or zoder's own per-run scratch directory
//!   under the temp root — the workspace the agent was given. Never the temp
//!   root itself: on a shared host `/tmp` is everybody's cwd,
//! * not present when the loop began (a pid snapshot taken at scope open) and
//!   started after it (`/proc/<pid>/stat` `starttime`, which no pre-existing
//!   process can fake) — the two together are exact at USER_HZ granularity,
//! * not zoder and not one of zoder's ancestors — never our own tree.
//!
//! That is deliberately the whole ownership test, and it is a judgement call:
//! nothing in /proc says "the agent spawned this". The alternative is the bug
//! this file exists to fix — a leftover process nobody will ever clean up. On a
//! shared host the exposure is bounded to same-uid processes whose cwd is
//! this run's own workspace and that started during this run; `--no-reap` is
//! the escape hatch for anyone who needs that stricter.
//!
//! ## The shared daemon is exempt, by identity
//!
//! Every rule above describes the AGENT's processes, but the zeroclaw daemon
//! is not the agent's: it is one daemon per host that every zoder on the box
//! drives through `<data dir>/daemon.sock`. 2026-10-21 (another fleet host): a
//! `zoder loop` spawned the daemon with no `current_dir` set, so
//! the daemon inherited the JOB's workspace as its cwd. The daemon matched
//! every rule in the list — same uid, cwd inside `-C`, started after the loop
//! began, not an ancestor — so this reaper SIGTERM'd it, killing the agent of
//! every other zoder on the host that was mid-turn.
//!
//! So the daemon is excluded outright, and the exclusion is deliberately made
//! of identity only, never of command-line text:
//!
//! * the process this zoder spawned (recorded by `note_daemon_identity` the
//!   instant the child exists, pid AND start time),
//! * the process recorded for the socket (`<pid> <start_ticks>` in
//!   `<data dir>/daemon.pid`, so a reaper in a *different* zoder process can
//!   spare it too — and re-checked against the live process, so a stale
//!   record whose pid the kernel has since reused spares nobody),
//! * `/proc/<pid>/exe` being the exact daemon binary zoder itself spawns
//!   (`locate_sibling("zeroclaw")`, compared by resolved file). A NAME check
//!   would spare anything called `zeroclaw`, including a copy an agent
//!   dropped in the very workspace being reaped.
//!
//! No argv matching anywhere: a process can be renamed into looking like the
//! daemon (`cp`, a shell called `zeroclaw`), and the daemon's own argv is not
//! a stable identity (`--ephemeral` is optional, the config dir varies). The
//! cost of that rule is stated plainly, because it is a real limit rather than
//! a rounding error: any process running the daemon BINARY is spared, even
//! one an agent started under a different subcommand. Every other arm is an
//! exact identity and does not have that reach; this one is the cross-process
//! fallback, and its failure direction is "spare something" rather than "kill
//! the shared daemon".
//!
//! The daemon's TOOL SHELLS are not exempt. They are what the agent starts —
//! the `yes` generators of that incident — they are not the daemon
//! binary, and they still match every ownership rule, so they are still
//! reaped. (A child that re-execs the daemon binary is, by definition, the
//! daemon, and is spared with it.) And processes the daemon runs for OTHER
//! sessions are still protected by the cwd rule above: another session's
//! leftovers live in another job's workspace, not in `-C`.
//!
//! The neutral spawn that keeps the daemon out of a job directory in the
//! first place lives in the CLI ([`crate::daemon_working_dir`]); the
//! exemption here is what makes that fix defence in depth rather than the
//! only thing standing between a reap and somebody else's agent.
//!
//! Selection is by exact PID only. There is no pattern matching anywhere here:
//! `pkill yes` would kill every `yes` on the host, including one a human
//! started. Where the kernel offers pidfd (5.3+), the selected process is
//! pinned before it is signalled, so a pid recycled mid-teardown cannot put a
//! stranger in front of the signal; older kernels fall back to the identity
//! re-check. Linux-only via `/proc`; a no-op elsewhere.
//!
//! `--no-reap` turns the whole thing off.
//!
//! ## An unreachable engine is not a busy agent
//!
//! 2026-10-22 (a fleet host, a fleet job): at the end of a `zoder loop` every
//! `session/cancel` failed with `connecting to engine at
//! ~/.zoder/data/daemon.sock: No such file or directory (os error 2)`, the same
//! "cancel not acknowledged" line repeated for one session across the cancel
//! passes and all four teardown rounds, and teardown then printed `WARNING:
//! teardown stopped after 4 rounds with the agent still producing work;
//! leftovers may remain`. Nothing was producing work. The engine socket path
//! had ceased to exist — zeroclaw's `EndpointGuard` owns that directory entry
//! and unlinks it when the daemon that bound it stops, and `--ephemeral` (which
//! is how zoder spawns it) stops one second after its last client disconnects,
//! so on a host where a second daemon had also bound that path the entry can be
//! gone while a live daemon keeps listening on an inode no `connect(2)` can
//! name. The reap was correct the whole time; only the CANCEL was talking to
//! something that no longer existed.
//!
//! So the two failures are kept apart. A cancel that fails because the socket
//! does not exist (ENOENT) or nothing is listening on it (ECONNREFUSED) is
//! "engine unreachable": the session died with its daemon, there is nothing to
//! cancel, and it is certainly not work still being produced. It is said once
//! per session, the session is retired from the teardown instead of retried,
//! and it is never counted as evidence that the agent is still going. Every
//! other cancel failure is what "cancel not acknowledged" has always meant: the
//! engine was reached and did not acknowledge.
//!
//! For the same reason the "still producing work" warning is now gated on the
//! final round's reap pass having actually found and signalled new processes.
//! Before this, a teardown that converged perfectly but could not reach the
//! engine still printed it, because the warning fired on "the round counter ran
//! out", not on "the reap found work".

// The /proc based process scan and daemon exemptions are Linux-only; elsewhere
// they compile but have no callers.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use zoder_core::cancel_outcome::{classify_cancel_error, io_error_proves_no_listener};
use zoder_core::CancelOutcome;

/// SIGTERM -> settle -> SIGKILL grace on the normal exit path.
pub(crate) const REAP_GRACE: Duration = Duration::from_millis(1500);
/// Same, but tighter: this path runs inside a signal handler, and `zoder
/// cancel` only allows a worker `CANCEL_TERM_GRACE` to tear down before it
/// escalates to SIGKILL (see `cancel_background_process_group`).
const SIGNAL_REAP_GRACE: Duration = Duration::from_millis(750);
/// Budget for the ACP `session/cancel` handshake before we start killing,
/// PER SESSION.
///
/// Aligned with [`zoder_core::CANCEL_SETTLE_BUDGET`] (5 s), the same window the
/// loop's author-phase watchdog grants one cancel: one connect + initialize +
/// `session/cancel` round trip against a busy shared daemon routinely takes
/// most of this, which is why a whole-phase budget of 750 ms left every session
/// after the first one unasked.
pub(crate) const REAP_CANCEL_BUDGET: Duration = zoder_core::CANCEL_SETTLE_BUDGET;

/// The cancel budget for a deployment profile — per session.
///
/// Fleet takes the settled per-session window ([`REAP_CANCEL_BUDGET`], 5 s).
/// A standalone host has no shared-daemon contention to clear and keeps the
/// longer window its profile already specifies.
///
/// The numeric profile values (1500 ms standalone, 750 ms fleet) were tuned
/// for the old 750 ms phase budget, so neither can be applied as written now
/// that the window is per session: 750 ms IS the value that starved every
/// session after the first. Both are therefore treated as what they actually
/// express — how much LONGER than the base settle window a profile wants to
/// wait — and that surplus is added to [`REAP_CANCEL_BUDGET`]. Standalone
/// (1500 ms) is 750 ms above the old fleet value, so it settles for 5.75 s;
/// fleet takes the 5 s window unchanged.
///
/// Either way the value applies per SESSION, never to the whole phase.
pub(crate) fn cancel_budget_for(mode: zoder_core::config::DeploymentMode) -> Duration {
    budget_for_mode(mode, REAP_CANCEL_BUDGET)
}

/// Derive a per-session cancel budget from a deployment mode and a base
/// window. [`cancel_budget_for`] uses [`REAP_CANCEL_BUDGET`]; the signal path
/// ([`signal_cancel_budget_for`]) starts from a tighter base window but keeps
/// the same profile-surplus arithmetic over the legacy fleet baseline.
fn budget_for_mode(mode: zoder_core::config::DeploymentMode, base: Duration) -> Duration {
    match mode {
        zoder_core::config::DeploymentMode::Fleet => base,
        zoder_core::config::DeploymentMode::Standalone => {
            // The profile numbers are relative to the old fleet phase budget;
            // carry the surplus over that baseline onto the base window. Taking
            // max(fleet, profile) instead would silently give standalone the
            // fleet window, since 1500 ms < 5 s.
            const LEGACY_FLEET_BUDGET_MS: u64 = 750;
            let profile_ms =
                zoder_core::config::ProfileDefaults::for_mode(mode).daemon_cancel_budget_ms();
            base + Duration::from_millis(profile_ms.saturating_sub(LEGACY_FLEET_BUDGET_MS))
        }
    }
}

/// Same, on the signal path (see `SIGNAL_REAP_GRACE`): the tighter fixed base
/// window plus the same standalone profile surplus.
fn signal_cancel_budget_for(mode: zoder_core::config::DeploymentMode) -> Duration {
    budget_for_mode(mode, SIGNAL_CANCEL_BUDGET)
}

/// The fixed shorter cancel window a signalled run starts from (see
/// [`signal_cancel_budget_for`]).
const SIGNAL_CANCEL_BUDGET: Duration = Duration::from_millis(500);

/// Per-session window for the exit-path `session/close` (connect, initialize,
/// close, reply). A settled session closes in milliseconds; an unanswered one
/// is left to the daemon's idle reaper rather than holding the exit.
const CLOSE_BUDGET: Duration = Duration::from_secs(2);

/// Same, on the signal path.
const SIGNAL_CLOSE_BUDGET: Duration = Duration::from_millis(500);
/// Settle time between productive reap passes. A pass that killed something
/// has no reason to believe the work is finished: a shell that backgrounded a
/// child may fork the next one a moment later. Without this, the reap converges
/// on "nothing is alive right now" instead of "nothing more is coming".
const PASS_SETTLE: Duration = Duration::from_millis(250);
/// `TASK_COMM_LEN` from the kernel: 16 bytes, NUL included.
const TASK_COMM_LEN: usize = 16;
/// How many cancel/reap rounds the teardown may take before giving up. Two is
/// the normal case (something to clean, then confirmation there is nothing).
const MAX_TEARDOWN_ROUNDS: usize = 4;
/// How many drain passes the cancel phase may make before giving up.
const MAX_CANCEL_PASSES: usize = 8;
/// Ceiling on the cancel phase's whole-phase wall clock, as a multiple of the
/// per-session window.
///
/// The budget is per SESSION so that every recorded session is asked, but an
/// unbounded N x budget teardown is its own fleet hazard: a host that recorded
/// twenty sessions from one wedged engine would hold teardown for minutes.
/// The cap therefore bounds the phase without ever costing a session its first
/// ask: passes stop early only once the ceiling is passed, and a pass always
/// finishes asking everyone it snapshotted. Twenty windows is generous for any
/// real fleet host (one engine session per job, plus fallbacks) and still keeps
/// teardown in the low minutes.
const CANCEL_PHASE_CAP_WINDOWS: u32 = 20;
/// Read timeout for the blocking cancel used on the `Drop` path.
const BLOCKING_ACK_WAIT: Duration = Duration::from_millis(200);
/// How many scan/signall passes one reap may make before giving up. Each pass
/// only runs when it found something new, so a well-behaved agent converges in
/// two; the bound exists for an agent that forks in a loop.
const MAX_REAP_PASSES: usize = 8;
/// Poll interval while waiting for a signalled process to disappear.
const POLL: Duration = Duration::from_millis(20);
/// How long to wait for a SIGKILLed process to leave the table. SIGKILL is not
/// catchable, so this only covers reaping.
const KILL_WAIT: Duration = Duration::from_millis(500);

/// Session ids this process drove, so the exit path can cancel them even when
/// the loop never reached its own author-timeout cancel. A ghost turn from
/// iteration 1 keeps editing the tree just as hard as one from iteration 9.
static SESSIONS: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// The identity (pid -> start_ticks) of the shared zeroclaw daemon, when THIS
/// zoder process spawned it.
///
/// Recorded the instant `Command::spawn` returns (see
/// `crate::record_daemon_pid`), which is the moment a scope opened earlier
/// cannot yet be looking: its pid snapshot has no daemon in it and its
/// boundary predates the daemon, so every ownership rule in this file selects
/// the daemon. The daemon outlives zoder by design — it serves every
/// concurrent session on the host — so it must never be one of our reap
/// targets.
///
/// The value is the start time, not a bare pid, for the same reason the reap
/// re-checks it before every signal: the kernel recycles pids, and a daemon
/// that dies must not leave a standing permission to spare whoever inherits
/// its number.
static DAEMON_PIDS: std::sync::LazyLock<Mutex<HashMap<u32, u64>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// Pids already reported as spared, so the exemption is announced once per
/// daemon per process instead of on every scan of every teardown round.
static REPORTED_DAEMONS: std::sync::LazyLock<Mutex<HashSet<u32>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashSet::new()));

/// Remember the shared daemon's identity so no reap scope can select it.
/// Called by the CLI immediately after the daemon child is spawned.
pub(crate) fn note_daemon_identity(identity: crate::DaemonIdentity) {
    let (pid, start_ticks) = identity;
    if pid > 1 {
        DAEMON_PIDS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(pid, start_ticks);
    }
}

/// Retract an in-process daemon record, the counterpart of
/// [`note_daemon_identity`]. Correctness does not depend on it — the live
/// check rejects a process that is gone — but a failed spawn should not leave
/// the in-process map and the pid file disagreeing about what exists.
pub(crate) fn forget_daemon_identity(identity: crate::DaemonIdentity) {
    let (pid, start_ticks) = identity;
    let mut daemons = DAEMON_PIDS.lock().unwrap_or_else(|e| e.into_inner());
    // Compare BEFORE removing. `HashMap::remove` is unconditional: removing
    // first and inspecting the return value afterwards would retract a NEWER
    // daemon that inherited this pid, which is the opposite of what "forget
    // this daemon" means.
    if daemons.get(&pid) == Some(&start_ticks) {
        daemons.remove(&pid);
    }
}

/// Is `pid` exempt as "a daemon this process spawned", right now? Test-only
/// seam for the in-process arm of [`daemon_exemption`], which the scan calls
/// directly.
#[cfg(test)]
pub(crate) fn daemon_spared_by_this_process(pid: u32) -> bool {
    spawned_daemon_still_matches(pid)
}

/// The in-process arm: recorded for this pid AND still the same process.
/// The second half is what keeps a dead daemon from leaving a standing
/// exemption behind for whoever the kernel hands its pid to next.
fn spawned_daemon_still_matches(pid: u32) -> bool {
    let recorded = DAEMON_PIDS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&pid)
        .copied();
    match recorded {
        Some(start_ticks) => live_start_ticks(pid) == Some(start_ticks),
        None => false,
    }
}

/// Why a process is exempt from the reap. Every arm is an identity the kernel
/// exposes for the process itself; none of them is its command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DaemonExemption {
    /// The process this zoder process spawned, still running.
    Spawned,
    /// The `(pid, start_ticks)` pair recorded for the socket this reaper
    /// talks to, still matching the live process.
    Recorded,
    /// `/proc/<pid>/exe` resolves to the zeroclaw binary.
    Executable,
}

impl DaemonExemption {
    fn reason(self) -> &'static str {
        match self {
            DaemonExemption::Spawned => "the daemon this zoder spawned",
            DaemonExemption::Recorded => "the pid recorded for the daemon socket",
            DaemonExemption::Executable => "/proc/<pid>/exe is the zeroclaw binary",
        }
    }
}

/// Is this process the shared zeroclaw daemon? Checked for every candidate,
/// on every pass, because a daemon can appear at any time during a run.
///
/// Every arm is re-checked against the LIVE process before it spares
/// anything. A pid on its own is not an identity: the kernel recycles them,
/// and an exemption that outlives the process it was granted to is exactly
/// the "spare a stranger" bug. The pid-file arm cannot be cached in the plan
/// either — the daemon is usually spawned *after* the scope opened, which is
/// the case it exists for — so the record is read once per scan.
fn daemon_exemption(
    pid: u32,
    recorded: &mut Option<Option<crate::DaemonIdentity>>,
    pid_file: &Path,
    daemon_binary: Option<&Path>,
) -> Option<DaemonExemption> {
    if spawned_daemon_still_matches(pid) {
        return Some(DaemonExemption::Spawned);
    }
    if recorded.is_none() {
        *recorded = Some(crate::read_daemon_record(pid_file));
    }
    if let Some(Some((recorded_pid, recorded_ticks))) = *recorded {
        if recorded_pid == pid && live_start_ticks(pid) == Some(recorded_ticks) {
            return Some(DaemonExemption::Recorded);
        }
    }
    // No target means no executable arm: with no daemon binary on this host
    // there is no file to match, and the arm must not fall back to the name.
    if let (Some(exe), Some(binary)) = (process_executable(pid), daemon_binary) {
        if executable_is_zeroclaw(&exe, binary) {
            return Some(DaemonExemption::Executable);
        }
    }
    None
}

/// `(pid, start_ticks)` for a live process, for the CLI to record as the
/// daemon's identity.
///
/// This is the crate's ONLY `/proc/<pid>/stat` reader: the CLI used to keep a
/// second, simpler one, which parsed from the last `)` and would have read the
/// wrong field on a kernel that renders a parenthesized symbol later in the
/// line. One parser means the daemon record and the reap agree on what an
/// identity is, and it inherits the tests that pin the tricky ones.
pub(crate) fn live_identity(pid: u32) -> Option<crate::DaemonIdentity> {
    live_start_ticks(pid).map(|start_ticks| (pid, start_ticks))
}

/// The live process's start time, or `None` if it is gone or unreadable. A
/// single `/proc` read: this is what turns "the record says 1234 started at
/// tick T" into "the process at 1234 still is that one".
///
/// A zombie reads as `None` for the same reason it reads as dead to
/// [`alive`]: it holds its pid and its start time but executes nothing, so
/// there is no daemon there for anybody to be spared from — and the scan
/// skips Z/X before selection anyway.
#[cfg(target_os = "linux")]
pub(crate) fn live_start_ticks(pid: u32) -> Option<u64> {
    let stat = read_stat(pid)?;
    if stat.state == "Z" || stat.state == "X" {
        return None;
    }
    Some(stat.start_ticks)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn live_start_ticks(_pid: u32) -> Option<u64> {
    None
}

/// Announce a spared daemon once. Silently skipping a process that matched
/// every ownership rule would make the reap log claim a clean workspace while
/// a shared daemon sat inside it; the honest form of that is one line naming
/// the pid and the reason.
fn report_spared_daemon(pid: u32, exemption: DaemonExemption) {
    if REPORTED_DAEMONS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(pid)
    {
        crate::oplog!(
            "zoder",
            "[zoder] left shared zeroclaw daemon pid={pid} running ({}); it serves every \
             zoder on this host, not just this run",
            exemption.reason()
        );
    }
}

/// Is `exe` the daemon binary this zoder spawns?
///
/// Not a name, and not a directory. The exemption matches the exact
/// executable zoder would have run (`locate_sibling("zeroclaw")`), so the two
/// ways a name check leaks are both closed: a copy an agent drops in the
/// workspace being reaped, and a different binary that merely happens to be
/// called `zeroclaw` and happens to sit in an install directory.
///
/// What is left is a process that replaced the daemon binary itself, which
/// stops every subsequent zoder run from finding an engine — a far larger
/// side effect than dodging one reap, and not worth defending against here.
fn executable_is_zeroclaw(exe: &Path, daemon_binary: &Path) -> bool {
    same_file(exe, daemon_binary)
}

/// Do two paths name the same file? Canonicalized when both resolve, so a
/// symlinked install (`~/.local/bin/zeroclaw` -> the real binary) and
/// `/proc/<pid>/exe`, which always names the resolved file, compare equal.
/// Falls back to the literal paths when either cannot be canonicalized — a
/// binary that was replaced under a running daemon, for instance, whose
/// `/proc` entry reads `<path> (deleted)`.
fn same_file(a: &Path, b: &Path) -> bool {
    if let (Ok(left), Ok(right)) = (a.canonicalize(), b.canonicalize()) {
        return left == right;
    }
    a == b
}

/// Sessions a cancel has already been sent for, so the async phase, the
/// blocking path and the final sweep never send the same one twice.
static CANCELLED: std::sync::LazyLock<Mutex<HashSet<String>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashSet::new()));

/// Sessions whose turn has already ENDED: the author turn returned, its result
/// was delivered, and there is nothing left for `session/cancel` to stop.
///
/// This is the 2026-11-05 fleet failure. The daemon acknowledges a cancel by
/// sending `turn_complete` for the turn it stopped, and a turn that already
/// ended has no such frame to send: the exit path therefore waited a full
/// settle budget per session for an acknowledgement that could NEVER come,
/// printed `session <id> cancel not acknowledged after N attempt(s) (daemon
/// did not acknowledge session/cancel within 4.99s)`, and the worker read
/// that as a failed job. Every zoder job that DELIVERED its commits ended that way,
/// and finished work landed in needs-review.
///
/// A settled session is not cancelled at all: asking the daemon to stop a turn
/// that is over is not cleanup, it is a guaranteed non-acknowledgement. That is
/// strictly stronger than "ignore the failure", because it also stops the exit
/// path blocking for the budget.
///
/// A session that is NOT in this set is treated exactly as before: cancelled,
/// retried, and -- if the daemon stays silent -- reported as best-effort
/// cleanup. Absence of proof that a turn ended is not proof that it is running,
/// so the pre-existing cancel guarantees stand unchanged.
static SETTLED: std::sync::LazyLock<Mutex<HashSet<String>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashSet::new()));

/// Sessions the daemon has answered a `session/close` for. See
/// [`close_recorded_sessions`]; membership keeps a second exit-path pass (the
/// signal handler after the normal return, or the reverse) from asking again.
static CLOSED: std::sync::LazyLock<Mutex<HashSet<String>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashSet::new()));

/// The one spelling of a session id inside this module.
///
/// Every session set here (`SESSIONS`, `CANCELLED`, `SETTLED`, `UNREACHABLE`,
/// `UNIDENTIFIED_DAEMON`) keys on the SAME trimmed string, and the membership
/// filters (`session_settled`, `engine_unreachable`, `engine_cancelled`,
/// `daemon_unidentified`) trim before comparing. Normalising at every insert
/// AND every comparison makes the invariant structural: it no longer depends on
/// a caller having trimmed first, which is a guarantee no signature states.
fn session_key(id: &str) -> &str {
    id.trim()
}

/// Sessions this process has already found the engine UNREACHABLE for, i.e.
/// whose cancel failed with ENOENT/ECONNREFUSED rather than going unconfirmed.
///
/// Membership is what makes the teardown converge. Retrying such a session is
/// not "being thorough", it is re-asking a socket that is not there: that
/// run burned eight cancel passes and four teardown rounds proving the engine
/// was gone, and then reported the agent as still working. The set is also what
/// keeps the operator's log to one line per session instead of one per attempt.
///
/// Not persisted and never cleared: an engine socket that is absent does not
/// reappear during a teardown, and a session id is unique per engine session.
static UNREACHABLE: std::sync::LazyLock<Mutex<HashSet<String>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashSet::new()));

/// Why a cancel could not be delivered. These are different facts about the
/// world and must never be logged, retried, or counted alike.
///
/// D11 step 10 / D12: this type used to be private to the reaper. It is now
/// [`zoder_core::CancelOutcome`], shared with the loop's author phase, so
/// both callers answer "did the cancel land, and if not, why not?" from the
/// SAME closed set instead of from two different private vocabularies (the
/// reaper's errno-walking classifier and the loop's marker-prefix scan).
///
/// The reaper's own [`UnconfirmedCancelOutcome`] stays here: it carries the
/// ATTEMPT COUNT, which is a fact about this module's retry sequence and has
/// no meaning in the loop.
///
/// Sessions whose cancel was never confirmed and whose daemon could not be
/// identified: the socket answered, but there is no pid record that proves
/// nothing is still running.
///
/// The pid record is written BEST-EFFORT by the spawner -- a daemon with no
/// record is "merely harder for a reaper to recognise" -- so a live daemon
/// with no record is a real shape, not a theoretical one. Such a session is
/// retired from the sweep, because re-asking a daemon that has already refused
/// to answer only burns the teardown budget; but it is NOT proof the session
/// stopped, so it blocks the quiet claim exactly like an unreachable session
/// does: "we cancelled everything" must never be claimed when it is not true.
static UNIDENTIFIED_DAEMON: std::sync::LazyLock<Mutex<HashSet<String>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashSet::new()));

/// Record that a session's daemon could not be identified. Returns true the
/// FIRST time, which is the only time the caller prints.
fn mark_unidentified_daemon(id: &str) -> bool {
    let key = session_key(id);
    if key.is_empty() {
        return false;
    }
    UNIDENTIFIED_DAEMON
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key.to_string())
}

/// How many sessions were left with an unidentified daemon: their cancel was
/// never confirmed and nothing could be stopped by pid.
fn unidentified_daemon_count() -> usize {
    UNIDENTIFIED_DAEMON
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .len()
}

/// Membership test, for the tests that assert a session was left with an
/// unidentified daemon.
#[cfg(test)]
fn daemon_unidentified(id: &str) -> bool {
    UNIDENTIFIED_DAEMON
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(session_key(id))
}

/// Report how many owned scratch roots could not be removed after their
/// non-recursive cleanup pass.
pub(crate) fn report_cleanup_left_roots(count: usize) {
    if count == 0 {
        return;
    }
    crate::oplog!(
        "zoder",
        "[zoder] NOTE: {} owned scratch root(s) were left in place after best-effort \
         cleanup; their contents were not removed recursively",
        count
    );
}

/// Whether the teardown may declare the run quiet.
///
/// Five things have to be true at once: nothing is left to cancel, the reap
/// found no work, no owned scratch root failed cleanup, and no session is
/// left whose stop was never PROVEN. A session whose cancel was never
/// confirmed and whose daemon could not be identified is retired from the
/// sweep, but it is not proof the session stopped -- the pid record is
/// written best-effort, so a live daemon with no record is a real shape. It
/// blocks the quiet claim for the same reason an unreachable session does.
fn teardown_is_quiet(
    pending_sessions_empty: bool,
    outcome_quiet: bool,
    unreachable: usize,
    unidentified: usize,
    cleanup_left_roots: usize,
) -> bool {
    pending_sessions_empty
        && outcome_quiet
        && unreachable == 0
        && unidentified == 0
        && cleanup_left_roots == 0
}

/// Retire a session whose cancel could not be delivered because the engine was
/// unreachable. Returns true the FIRST time, which is the only time the caller
/// prints: "the engine is gone" is a fact about the run, not about the attempt.
fn mark_unreachable(id: &str) -> bool {
    // Same normalisation as `mark_cancelled`; see there.
    let key = session_key(id);
    if key.is_empty() {
        return false;
    }
    UNREACHABLE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key.to_string())
}

/// How many sessions the engine was found unreachable for, whichever cancel
/// phase (async or blocking) found them first. Read from the process-wide set,
/// not from one phase's report, so the teardown's answer does not depend on
/// which phase happened to hit the missing socket.
fn unreachable_session_count() -> usize {
    UNREACHABLE.lock().unwrap_or_else(|e| e.into_inner()).len()
}

/// Membership test, for the tests that assert a session was retired. The
/// production readers iterate the set inside a lock rather than pay for a
/// lookup per id.
#[cfg(test)]
fn engine_unreachable(id: &str) -> bool {
    UNREACHABLE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(session_key(id))
}

/// Record a session id the agent is driving. Fed by the acp-client session
/// observer the moment the engine mints it; the exit path and the signal
/// handler read it back. Both sides trim: `note_session` strips whitespace
/// before storing, and every membership filter (`session_settled`,
/// `engine_unreachable`, `engine_cancelled`) trims before comparing.
///
/// The observer fires once per `session/new`, so seeing an id again means a
/// NEW turn is starting on a resumed session. Any `SETTLED` or `CANCELLED`
/// mark it carries described the turn before this one, so both are cleared
/// here while both locks are held: otherwise a concurrent settle/cancel could
/// land between the two clears and leave the session marked ended when a new
/// turn is running (ZD-16).
///
/// ## Lock ordering contract
///
/// When a function holds more than one session set, acquire them in this
/// order: `CLOSED`, `CANCELLED`, `UNREACHABLE`, `SETTLED`, `SESSIONS`.
/// (`UNIDENTIFIED_DAEMON` is only ever held alone.) `note_session` holds
/// `CANCELLED`, then `SETTLED`, then `SESSIONS`. The cancel pass and
/// `pending_sessions` hold `CANCELLED`, `UNREACHABLE`, `SETTLED`,
/// `SESSIONS`; the close snapshot holds `CLOSED`, `UNREACHABLE`,
/// `SESSIONS`. Single-set helpers (`note_session_settled`,
/// `mark_unreachable`, etc.) hold exactly one.
pub(crate) fn note_session(session_id: &str) {
    let session_id = session_key(session_id);
    if session_id.is_empty() {
        return;
    }
    // Acquire both marks in the documented order before either is removed:
    // CANCELLED, then SETTLED.
    let mut cancelled = CANCELLED.lock().unwrap_or_else(|e| e.into_inner());
    let mut settled = SETTLED.lock().unwrap_or_else(|e| e.into_inner());
    cancelled.remove(session_id);
    settled.remove(session_id);
    let mut seen = SESSIONS.lock().unwrap_or_else(|e| e.into_inner());
    if seen.iter().any(|s| s == session_id) {
        return;
    }
    seen.push(session_id.to_string());
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReapSignal {
    Term,
    Kill,
}

impl ReapSignal {
    fn name(self) -> &'static str {
        match self {
            ReapSignal::Term => "SIGTERM",
            ReapSignal::Kill => "SIGKILL",
        }
    }
}

/// One process the loop killed, for logging and for tests.
#[derive(Debug, Clone)]
pub(crate) struct Reaped {
    pub pid: u32,
    pub comm: String,
    pub cwd: PathBuf,
    pub signal: ReapSignal,
}

/// What "started after the loop began" means, plus where the agent was allowed
/// to work. Resolved once at `ReapGuard::begin` so the boundary cannot drift
/// while the loop runs.
#[derive(Debug, Clone)]
pub(crate) struct ReapPlan {
    roots: Vec<PathBuf>,
    /// The subset of `roots` zoder created, so it can be removed on the way
    /// out. `remove_dir` (not `remove_dir_all`) only ever succeeds on an
    /// empty directory.
    owned_roots: Vec<PathBuf>,
    started_ticks: u64,
    /// pid -> `starttime` for every process that existed when the run began.
    /// `starttime` is truncated to USER_HZ, so a process started a few
    /// milliseconds BEFORE the run can share the boundary tick exactly; this
    /// snapshot is the exact version of "started after the loop began", with
    /// no granularity window at all. The START TIME is stored, not just the
    /// pid, so a pid recycled onto a fresh process after the snapshot is
    /// judged on its own start time and stays eligible.
    preexisting: HashMap<u32, u64>,
    /// Where the shared daemon's pid is recorded (`<data dir>/daemon.pid`).
    /// Re-read on every scan rather than parsed once here, because the daemon
    /// is typically spawned *after* this plan exists.
    daemon_pid_file: PathBuf,
    /// The daemon executable THIS zoder would spawn (`locate_sibling
    /// ("zeroclaw")`). The executable exemption matches this exact file, not
    /// a name and not a directory: a copy an agent drops in the workspace
    /// being reaped is not the daemon, and neither is anything else that
    /// happens to be called `zeroclaw`. `None` when nothing resolves: there
    /// is no daemon binary on this host, so there is no file to match and the
    /// executable arm cannot fire.
    daemon_binary: Option<PathBuf>,
}

impl ReapPlan {
    /// `temp_base` is the system temp root (`TMPDIR`, usually `/tmp`). It is
    /// NOT itself a reap root: on a shared host every unrelated process has a
    /// cwd somewhere under `/tmp`, and "same uid + cwd in /tmp + started
    /// recently" describes all of them. Instead this run gets its own scratch
    /// directory inside it, and that directory is the boundary.
    ///
    /// `daemon_pid_file` and `daemon_binary` are carried in the plan rather
    /// than resolved from the environment here, so the exemption is testable
    /// against fixtures instead of the developer's real `~/.zoder`.
    fn new(
        cwd: &Path,
        temp_base: &Path,
        daemon_pid_file: PathBuf,
        daemon_binary: Option<PathBuf>,
    ) -> Option<Self> {
        // Order matters: the boot-tick boundary is read FIRST and the pid
        // snapshot second, so every process that existed before the boundary
        // is in the snapshot. (The other order leaves a window in which a
        // process started between the two reads is absent from the snapshot
        // AND newer than the boundary — i.e. looks like ours.)
        let started_ticks = boot_ticks()?;
        let preexisting = live_pids();
        let mut roots: Vec<PathBuf> = Vec::new();
        let mut owned_roots: Vec<PathBuf> = Vec::new();
        let workspace = absolute(cwd);
        let temp_abs = absolute(temp_base);
        // Refuse a workspace that IS the shared temp root or an ancestor of
        // it: `zoder loop -C /tmp` would otherwise make every same-uid process
        // on the host with a cwd under /tmp — every other build, every other
        // editor — a kill candidate. `/` and an empty path are refused for the
        // same reason. The run's own scratch dir stays in scope either way.
        let workspace_is_shared_temp = temp_abs.starts_with(&workspace);
        if !workspace.as_os_str().is_empty()
            && workspace.parent().is_some()
            && !workspace_is_shared_temp
        {
            roots.push(workspace);
        } else {
            crate::oplog!(
                "zoder",
                "[zoder] not reaping -C {}: it is the shared temp root (or an ancestor of \
                 it), so a cwd there proves nothing about ownership; only this run's \
                 scratch directory is in scope. Pass --no-reap to silence this.",
                cwd.display()
            );
        }
        if let Some(scratch) = scratch_root(temp_base) {
            roots.push(scratch.clone());
            owned_roots.push(scratch);
        }
        if roots.is_empty() {
            return None;
        }
        Some(ReapPlan {
            roots,
            owned_roots,
            started_ticks,
            preexisting,
            daemon_pid_file,
            daemon_binary,
        })
    }

    fn owns_cwd(&self, cwd: &Path) -> bool {
        self.roots.iter().any(|root| cwd.starts_with(root))
    }

    /// Best-effort cleanup of the per-run scratch directory. Non-recursive, so
    /// this can never delete agent output: if anything is in there the call
    /// simply fails and the directory stays, and the count is reported by the
    /// caller. Called on the normal exit path
    /// ([`RuntimeWatchdog::finish_ok_path`]) and after every watchdog/signal
    /// reap; a `ReapPlan` has no `Drop`, so this is the only cleanup point.
    /// Returns the number of owned roots left in place, counting only roots
    /// that still exist at teardown: a root already removed earlier in the
    /// same teardown (`std::io::ErrorKind::NotFound`) is gone, not left over,
    /// and a second pass must not report it as one.
    pub(crate) fn cleanup_owned_roots(&self) -> usize {
        self.owned_roots
            .iter()
            .filter(|dir| !match std::fs::remove_dir(dir) {
                Ok(()) => true,
                Err(ref err) if err.kind() == std::io::ErrorKind::NotFound => true,
                Err(_) => false,
            })
            .count()
    }
}

fn absolute(path: &Path) -> PathBuf {
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    abs.canonicalize().unwrap_or(abs)
}

/// A directory this run owns, inside the system temp root. Refuses a temp base
/// that is the filesystem root or has no parent: creating `//zoder-reap-...`
/// (or writing anywhere at all) is not an acceptable side effect of a reap
/// scope.
fn scratch_root(temp_base: &Path) -> Option<PathBuf> {
    let base = absolute(temp_base);
    if base.as_os_str().is_empty() || base.parent().is_none() {
        return None;
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    let dir = base.join(format!("zoder-reap-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).ok()?;
    Some(absolute(&dir))
}

/// A process selected for reaping.
#[derive(Debug, Clone)]
struct Candidate {
    pid: u32,
    comm: String,
    cwd: PathBuf,
    /// The `starttime` the selection was made on. Re-checked immediately
    /// before every signal: a pid on its own is not an identity, because the
    /// kernel recycles pids and the grace window is exactly long enough for a
    /// busy host to recycle one.
    start_ticks: u64,
}

/// The loop's reaping scope. Created by `loop`/`rescue` right after the
/// workspace is known and dropped (or finished) on every exit path, including
/// a panic unwinding through it.
pub(crate) struct ReapGuard {
    plan: Option<ReapPlan>,
    finished: bool,
}

/// Translate the negative CLI flag into the guard's positive `enabled`
/// argument. Both loop and rescue use this single decision.
pub(crate) fn enabled_for_cli(cli: &crate::Cli) -> bool {
    !cli.no_reap
}

impl ReapGuard {
    /// Begin reaping for a run rooted at `cwd` (the `-C` directory) whose
    /// scratch space is `tmp`. `enabled=false` (`--no-reap`) yields a guard
    /// that does nothing at all, including no signal handling.
    pub(crate) fn begin(cwd: &Path, tmp: &Path, enabled: bool) -> Self {
        Self::begin_with(
            cwd,
            tmp,
            enabled,
            crate::daemon_pid_file_path(),
            crate::daemon_binary_path(),
        )
    }

    /// [`ReapGuard::begin`] with the daemon-identity inputs supplied by the
    /// caller. Only the tests need this: they must not read (or worse, write)
    /// a developer's real `~/.zoder/data/daemon.pid`, and they need the
    /// executable arm pointed at a fixture binary.
    pub(crate) fn begin_with(
        cwd: &Path,
        tmp: &Path,
        enabled: bool,
        daemon_pid_file: PathBuf,
        daemon_binary: Option<PathBuf>,
    ) -> Self {
        let plan = enabled
            .then(|| ReapPlan::new(cwd, tmp, daemon_pid_file, daemon_binary))
            .flatten();
        if let Some(plan) = plan.as_ref() {
            // Every session the engine mints is recorded the moment it exists,
            // not when its turn returns: a SIGTERM in the middle of a 900 s
            // author turn must be able to cancel THAT turn, and it has not
            // returned yet.
            zoder_core::engine_rpc::set_session_observer(note_session);
            install_signal_handler(plan.clone());
        }
        ReapGuard {
            plan,
            finished: false,
        }
    }

    /// True when this guard will (or did) kill processes.
    #[cfg(test)]
    fn armed(&self) -> bool {
        self.plan.is_some()
    }

    /// Cancel the agent sessions this run drove, THEN reap. Awaiting here is
    /// the point: the cancel stops the daemon from spawning more work while
    /// the scan decides what to kill.
    pub(crate) async fn cancel_then_reap(&mut self, budget: Duration) {
        if self.plan.is_none() || self.finished {
            return;
        }
        cancel_recorded_sessions(&crate::engine_socket_path(), budget).await;
        self.finish();
        close_recorded_sessions(&crate::engine_socket_path(), CLOSE_BUDGET).await;
    }

    /// Reap now. Idempotent, and called from `Drop` so an unwinding panic
    /// still cleans up. See [`teardown_rounds`] for the cancel/reap alternation.
    pub(crate) fn finish(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        let Some(plan) = self.plan.clone() else {
            return;
        };
        teardown_rounds(&plan, REAP_GRACE, &crate::engine_socket_path());
    }
}

/// Grace the reap gives each SIGTERM before escalating to SIGKILL on the
/// watchdog exit path. Tighter than [`REAP_GRACE`] because a watchdog exit is
/// already late and must not add seconds of its own.
pub(crate) const WATCHDOG_REAP_GRACE: Duration = Duration::from_millis(750);

/// How long the watchdog exit may spend on the whole teardown. A hung engine
/// or an uninterruptible child must not turn a diagnostic exit into a second
/// hang, so the signal path bounds [`teardown_rounds`] with this.
pub(crate) const WATCHDOG_TEARDOWN_BUDGET: Duration = Duration::from_secs(3);

/// Hard ceiling on the WHOLE watchdog teardown, from the outside.
///
/// [`WATCHDOG_TEARDOWN_BUDGET`] only bounds the reap and close steps inside
/// [`watchdog_teardown`]; the deployment-profile read that picks the cancel
/// budget can still block indefinitely on a hung config filesystem, and an
/// unbounded wait there would keep the watchdog from ever reaching
/// `process::exit`. One deadline for the whole step is the cancel budget plus
/// the teardown budget for each phase plus a small slack; the watchdog's exit
/// action exits whether or not the teardown finished when it passes.
pub(crate) fn watchdog_teardown_deadline() -> Duration {
    let cancel_budget = cancel_budget_for(deployment_for_reap());
    WATCHDOG_TEARDOWN_BUDGET + WATCHDOG_TEARDOWN_BUDGET + cancel_budget + Duration::from_secs(1)
}

/// Run a teardown future to completion off the caller, but never wait past
/// `deadline`. Returns `true` when the teardown finished inside the deadline,
/// `false` when the deadline cut it off.
///
/// The future runs on its own OS thread with a current-thread runtime of its
/// own, so a blocking call anywhere inside it - a config read on a stuck
/// mount, the deployment lookup - cannot hold the caller. The caller waits on
/// a plain channel with a hard timeout, which is a blocking wait with no
/// runtime and no dependency on anything the teardown touches.
pub(crate) fn run_teardown_bounded<F>(deadline: Duration, teardown: F) -> bool
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            runtime.block_on(teardown);
        }
        // The runtime is dropped here, before the send, so "done" means the
        // teardown finished, not just that its future was polled once.
        let _ = sender.send(());
    });
    receiver.recv_timeout(deadline).is_ok()
}

/// Tear down a run whose watchdog fired, exactly as the SIGTERM path does.
///
/// The loop/review command body never returns when the watchdog expires, so
/// `ReapGuard::cancel_then_reap` (the normal and panic paths) never runs.
/// Without this the agent sessions the run drove stay live and whatever they
/// spawned in the workspace outlives the process — the leak
/// `install_signal_handler` exists to prevent. Cancel the recorded sessions,
/// reap what they left behind, close the sessions; the same order, the same
/// plan, a bounded wait.
pub(crate) async fn watchdog_teardown(plan: Option<ReapPlan>, socket: &Path, budget: Duration) {
    // The deployment profile is read from config files. Load it off the async
    // worker so a blocking read cannot stall the executor on the exit path.
    let cancel_budget = tokio::task::spawn_blocking(|| cancel_budget_for(deployment_for_reap()))
        .await
        .unwrap_or_else(|_| cancel_budget_for(zoder_core::config::DeploymentMode::default()));
    cancel_recorded_sessions(socket, cancel_budget).await;
    if let Some(plan) = plan {
        let socket = socket.to_path_buf();
        // Reaping scans /proc and signals with blocking syscalls; run it off
        // the async worker and join it with the budget so the exit path
        // cannot stall behind a slow scan or an uninterruptible child.
        let (sender, receiver) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            teardown_rounds(&plan, WATCHDOG_REAP_GRACE, &socket);
            let _ = sender.send(());
        });
        if tokio::time::timeout(budget, receiver).await.is_err() {
            crate::oplog!(
                "zoder",
                "[zoder] watchdog teardown did not finish within {} ms; exiting anyway",
                budget.as_millis()
            );
        }
    }
    close_recorded_sessions(socket, WATCHDOG_REAP_GRACE).await;
}

/// Open a reap scope for the watchdog command body without arming a second
/// signal task. The reaper's own SIGTERM handler is the single owner of the
/// signal path; the watchdog only needs the same plan to tear down a run it
/// terminated itself.
pub(crate) fn watchdog_reap_plan(cwd: &Path, tmp: &Path, enabled: bool) -> Option<ReapPlan> {
    enabled
        .then(|| {
            ReapPlan::new(
                cwd,
                tmp,
                crate::daemon_pid_file_path(),
                crate::daemon_binary_path(),
            )
        })
        .flatten()
}

/// Deployment profile for the watchdog's cancel budget. A config-load failure
/// falls back to standalone, whose longer settle window is the safe choice.
fn deployment_for_reap() -> zoder_core::config::DeploymentMode {
    zoder_core::config::Config::load()
        .map(|cfg| cfg.deployment_profile())
        .unwrap_or_default()
}

/// Log every process we killed, by exact pid and command name, so an operator
/// can tell an agent's leftovers apart from anything else on the box. Failures
/// get their own lines: a cleanup that silently did not happen is the failure
/// this whole change exists to stop repeating.
fn log_outcome(outcome: &ReapOutcome) {
    for entry in &outcome.reaped {
        crate::oplog!(
            "zoder",
            "[zoder] reaped orphan pid={} comm={} cwd={} via {}",
            entry.pid,
            entry.comm,
            entry.cwd.display(),
            entry.signal.name()
        );
    }
    for entry in &outcome.skipped {
        crate::oplog!(
            "zoder",
            "[zoder] skipped pid={} comm={}: it exited or the pid was recycled before \
             any signal was sent",
            entry.pid,
            entry.comm
        );
    }
    for entry in &outcome.survivors {
        crate::oplog!(
            "zoder",
            "[zoder] WARNING pid={} comm={} cwd={} survived SIGKILL (uninterruptible \
             sleep?); it was NOT reaped",
            entry.pid,
            entry.comm,
            entry.cwd.display()
        );
    }
    if !outcome.reaped.is_empty() {
        crate::oplog!(
            "zoder",
            "[zoder] reaped {} process(es) left in the workspace by the agent",
            outcome.reaped.len()
        );
    }
}

impl Drop for ReapGuard {
    fn drop(&mut self) {
        if self.plan.is_none() {
            // `--no-reap` means NO cleanup, including this one. A user who
            // asked for the scope to be off must not get a surprise
            // `session/cancel` on the way out.
            return;
        }
        // `Drop` cannot await, so the cancel is sent the blocking way. The
        // ordering the module promises — stop the agent, then kill what it
        // left — holds on this path too, which matters because `Drop` is the
        // path a panic takes and a panic is exactly when a half-finished turn
        // is most likely to still be editing.
        cancel_sessions_blocking(&crate::engine_socket_path(), &pending_sessions());
        self.finish();
    }
}

/// Send `session/cancel` for every session this process drove, so a ghost
/// turn stops editing before we start killing. Best-effort: a turn that
/// already completed never acknowledges a cancel, and that is fine — we reap
/// either way.
///
/// `socket` is passed in rather than resolved from the environment so a test
/// can point this at a path that does not exist, which is that case.
/// Test-only count of cancel attempts that reached the transport, so a test
/// can assert a session was ASKED rather than merely recorded.
#[cfg(test)]
static ATTEMPT_COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

async fn cancel_recorded_sessions(socket: &Path, budget: Duration) {
    // The outcome does not decide anything here: this path is the in-band
    // drain, whose job is to stop the agent. It is kept only for the run's
    // telemetry (`cancel_report`).
    note_exit_cleanup(cancel_recorded_sessions_with_cleanup(socket, budget).await);
}

/// What the exit-path cancels came to across this process, merged with
/// [`merge_cleanup`]; `None` until a teardown ran. Read only by
/// [`cancel_report`].
static EXIT_CLEANUP: Mutex<Option<ExitCleanup>> = Mutex::new(None);

fn note_exit_cleanup(cleanup: ExitCleanup) {
    let mut seen = EXIT_CLEANUP.lock().unwrap_or_else(|e| e.into_inner());
    *seen = Some(seen.map_or(cleanup, |prev| merge_cleanup(prev, cleanup)));
}

/// The session and cancel counts for the `zoder.run/1` event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CancelReport {
    /// `no_session`, `not_needed`, `confirmed` or `unconfirmed`.
    pub outcome: &'static str,
    pub seen: usize,
    pub settled: usize,
    pub cancelled: usize,
    pub unreachable: usize,
}

/// What this process's session cancels came to. Read-only: it changes no
/// teardown decision.
pub(crate) fn cancel_report() -> CancelReport {
    let sessions = SESSIONS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let seen = sessions.len();
    let settled = sessions.iter().filter(|id| session_settled(id)).count();
    let cancelled = {
        let set = CANCELLED.lock().unwrap_or_else(|e| e.into_inner());
        sessions
            .iter()
            .filter(|id| set.contains(session_key(id)))
            .count()
    };
    let unreachable = {
        let set = UNREACHABLE.lock().unwrap_or_else(|e| e.into_inner());
        sessions
            .iter()
            .filter(|id| set.contains(session_key(id)))
            .count()
    };
    let cleanup = *EXIT_CLEANUP.lock().unwrap_or_else(|e| e.into_inner());
    let outcome = match cleanup {
        _ if seen == 0 => "no_session",
        Some(ExitCleanup::Confirmed) => "confirmed",
        Some(ExitCleanup::Unconfirmed) => "unconfirmed",
        Some(ExitCleanup::NothingToDo) => "not_needed",
        // No teardown ran: only a run whose every turn ended needs none.
        None if settled == seen => "not_needed",
        None => "unconfirmed",
    };
    CancelReport {
        outcome,
        seen,
        settled,
        cancelled,
        unreachable,
    }
}

/// [`cancel_recorded_sessions`], also reporting what the CANCEL came to.
///
/// The outcome is data about the CLEANUP, never about the run: the exit code
/// is the loop's result (see [`ExitCleanup`]). The exit path reads it to
/// decide whether the one warning line is warranted; nothing maps it to an
/// exit code.
///
/// Returns the outcome alone. It used to return a `(Vec<String>, ExitCleanup)`
/// whose `Vec` was always empty -- this phase resolves each session through the
/// process-wide `CANCELLED` / `UNREACHABLE` sets rather than handing the caller
/// a list, so the tuple advertised a result that no caller could ever read.
async fn cancel_recorded_sessions_with_cleanup(socket: &Path, budget: Duration) -> ExitCleanup {
    // The budget is PER SESSION, not for the whole phase. A phase budget
    // (750 ms in the fleet profile) was spent by the FIRST session's connect +
    // initialize + cancel round trip, leaving the retry planner a near-zero
    // slice and the remaining sessions never asked at all ("cancel budget
    // exhausted with 1 session(s) left"): a session nobody asked is a session
    // still editing the tree while we tear it down. Each session therefore gets
    // its own window instead.
    //
    // Drain repeatedly: the engine can mint a session while we are cancelling
    // (a fallback transition, a fresh turn), and that session is exactly the
    // one still editing the tree. One snapshot would leave it uncancelled.
    // Bounded as well as time-bounded: a floor alone does not stop a loop whose
    // cancels all fail instantly while the engine keeps minting.
    //
    // Two independent bounds, and they answer different questions:
    // `MAX_CANCEL_PASSES` bounds how many times we re-snapshot, and
    // `CANCEL_PHASE_CAP_WINDOWS` bounds the phase's total wall clock so a host
    // with many sessions cannot hold teardown for minutes. The cap is checked
    // only BETWEEN passes, so a pass that has started asks every session it
    // snapshotted — the ceiling never costs a session its first ask.
    // Both deadlines are on tokio's clock, the clock every wait inside
    // `zoder_core::cancel_session` uses: measured on `std::time::Instant` they
    // drift apart under a paused clock, and the retries were planned from a
    // window that had already been spent (ZD-18).
    let phase_started = tokio::time::Instant::now();
    let phase_cap = budget.saturating_mul(CANCEL_PHASE_CAP_WINDOWS);
    // Every session this phase RETIRES (acknowledged, or proven unreachable)
    // is a session whose turn is not still editing the tree. A session the
    // daemon stayed silent about is the only unconfirmed outcome.
    let mut cleanup = ExitCleanup::NothingToDo;
    for _ in 0..MAX_CANCEL_PASSES {
        if phase_started.elapsed() >= phase_cap {
            break;
        }
        // One lock per pass; a pass covers every session that appeared since
        // the last one.
        let pending: Vec<String> = {
            let cancelled = CANCELLED.lock().unwrap_or_else(|e| e.into_inner());
            let unreachable = UNREACHABLE.lock().unwrap_or_else(|e| e.into_inner());
            // A turn that already ended has nothing to cancel, and the daemon
            // would never acknowledge the ask (2026-11-05). `pending_sessions`
            // applies the same filter.
            let settled = SETTLED.lock().unwrap_or_else(|e| e.into_inner());
            let sessions = SESSIONS.lock().unwrap_or_else(|e| e.into_inner());
            sessions
                .iter()
                .filter(|id| {
                    // Compare on the normalised key: a padded id in SESSIONS
                    // must not slip past a set it is a member of.
                    let key = session_key(id);
                    !cancelled.contains(key) && !unreachable.contains(key) && !settled.contains(key)
                })
                .cloned()
                .collect()
        };
        if pending.is_empty() {
            return cleanup;
        }
        for id in pending {
            // A per-session window, then move on to the next session: this one
            // is asked exactly once here and, if unconfirmed, its own retries
            // run inside this window before the next session gets its own.
            let deadline = tokio::time::Instant::now() + budget;
            let outcome = cancel_session_with_retries(socket, &id, deadline).await;
            cleanup = merge_cleanup(cleanup, outcome);
        }
        // Every session in this pass has now been ASKED at least once. The
        // loop repeats only to catch sessions minted during the pass, and
        // `MAX_CANCEL_PASSES` bounds that; nothing is left unasked by design.
    }
    cleanup
}

/// Release, in the shared daemon, every engine session this run drove.
///
/// S1 (2026-11-07): the daemon keeps a session live across client
/// disconnects, and before this the exit path only ever CANCELLED turns. Every
/// zoder run therefore left its sessions holding slots in the daemon's
/// session map; on a busy host the map filled within ~80 minutes and every
/// `session/new` failed with `Session limit reached (-32001)` until the
/// daemon was restarted.
///
/// Runs after the cancel and the reap, so a turn has already been told to
/// stop. `session/close` drops only the live incarnation; the durable
/// transcript stays, so a later `--session` resume still works. Each session
/// gets its own `per_session` window and is asked at most once per process.
/// Best-effort and silent by design: the exit code is the loop's, a printed
/// line would be read by workers as a failure (see the 2026-11-05 note on
/// [`SETTLED`]), and anything left unconfirmed (no reply, absent engine,
/// SIGKILL before this point) is released by the daemon's idle reaper.
/// Returns how many sessions the daemon confirmed closed.
async fn close_recorded_sessions(socket: &Path, per_session: Duration) -> usize {
    let pending: Vec<String> = {
        let closed = CLOSED.lock().unwrap_or_else(|e| e.into_inner());
        let unreachable = UNREACHABLE.lock().unwrap_or_else(|e| e.into_inner());
        let sessions = SESSIONS.lock().unwrap_or_else(|e| e.into_inner());
        sessions
            .iter()
            .filter(|id| {
                let key = session_key(id);
                !closed.contains(key) && !unreachable.contains(key)
            })
            .cloned()
            .collect()
    };
    let mut confirmed = 0;
    for id in pending {
        let close = zoder_core::engine_rpc::call_rpc(
            socket,
            "session/close",
            serde_json::json!({ "session_id": id }),
        );
        match tokio::time::timeout(per_session, close).await {
            Ok(Ok(_)) => {
                confirmed += 1;
                CLOSED
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(session_key(&id).to_string());
            }
            // The daemon answered with an error (typically "Session not
            // found": it is already gone). Nothing more to ask for.
            Ok(Err(error)) if is_daemon_reply_error(&error) => {
                CLOSED
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(session_key(&id).to_string());
            }
            // Transport failure or no reply within the window: leave it to
            // the daemon's idle reaper.
            Ok(Err(_)) | Err(_) => {}
        }
    }
    confirmed
}

/// Whether a `call_rpc` error is the daemon's own JSON-RPC error reply to the
/// close (it read the request and answered), as opposed to a transport
/// failure, an early EOF, or an `initialize` refusal. `call_rpc` reports a
/// reply error as `engine error on rpc-call: ...`.
fn is_daemon_reply_error(error: &anyhow::Error) -> bool {
    error.to_string().starts_with("engine error on rpc-call")
}

/// Combine two cleanup outcomes. `Unconfirmed` is the only one worth an
/// operator's attention, so it wins over every other outcome.
fn merge_cleanup(a: ExitCleanup, b: ExitCleanup) -> ExitCleanup {
    match (a, b) {
        (_, ExitCleanup::Unconfirmed) | (ExitCleanup::Unconfirmed, _) => ExitCleanup::Unconfirmed,
        (ExitCleanup::NothingToDo, other) | (other, ExitCleanup::NothingToDo) => other,
        (ExitCleanup::Confirmed, ExitCleanup::Confirmed) => ExitCleanup::Confirmed,
    }
}

/// Cancel one session, and retry it while the phase budget allows when the
/// daemon does not confirm the cancel.
///
/// The retry sequence is handed what is LEFT of the phase budget, and the plan
/// (retry count, backoff, per-attempt cap) is derived from that same number:
/// the sequence that runs is therefore the sequence that was planned. Handing
/// it a per-attempt slice of the remainder instead re-plans the sequence from a
/// much smaller number and asks the daemon fewer times than the plan promised
/// — silently, with nothing in the log to show for it.
async fn cancel_session_with_retries(
    socket: &Path,
    id: &str,
    deadline: tokio::time::Instant,
) -> ExitCleanup {
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if remaining.is_zero() {
        // Cut off before the ask reached the wire: it settles nothing, but it
        // is not evidence the daemon ignored us either.
        return ExitCleanup::NothingToDo;
    }
    #[cfg(test)]
    ATTEMPT_COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    match zoder_core::cancel_session(socket, id, remaining).await {
        Ok(()) => {
            crate::oplog!("zoder", "[zoder] cancelled agent session {id}");
            // Only a cancel that actually went out is marked. Marking a
            // failed one hides it from the blocking path and the later
            // teardown rounds, and a session nobody cancelled is a
            // session still editing the tree.
            mark_cancelled(id);
            ExitCleanup::Confirmed
        }
        Err(e) => {
            let outcome = classify_cancel_error(&e);
            match outcome {
                CancelOutcome::EngineUnreachable => {
                    // No engine, no cancel, and above all no live turn: the
                    // session died with the daemon that owned it. Retire it
                    // so no later pass or teardown round asks again, and so
                    // the reap is free to conclude the workspace is quiet.
                    // Said once — an absent socket is a fact about the run,
                    // not about the attempt.
                    if mark_unreachable(id) {
                        crate::oplog!(
                            "zoder",
                            "[zoder] session {id} not cancelled: the engine at {} is \
                         unreachable ({e:#}); it cannot be cancelled from here and may \
                         still run in a daemon that lost its socket; whatever it \
                         leaves in the workspace is still reaped",
                            socket.display()
                        );
                    }
                    ExitCleanup::Confirmed
                }
                CancelOutcome::NotConfirmed => {
                    // One attempt is not an answer: the daemon may be slow,
                    // may have already exited, or the turn may already have
                    // settled (a settled turn never acknowledges a cancel).
                    // Retry briefly, then treat it as best-effort and say
                    // exactly why — never as a reason to stop the run.
                    //
                    // The retries share what is LEFT of the phase budget
                    // rather than a fixed per-attempt cap: this loop is
                    // itself deadline-bounded, and a retry sequence that
                    // outlives the deadline is cut off mid-flight, which
                    // leaves the cancel unsettled — the state this path
                    // exists to prevent.
                    let left = deadline.saturating_duration_since(tokio::time::Instant::now());
                    let settled = if left < RETRY_ATTEMPT_FLOOR {
                        // The window is spent. The planner would still grant
                        // one minimum-length retry, but a 1 ms ask cannot
                        // reach the wire and the daemon was never asked:
                        // counting it made the log claim "2 attempt(s)" for
                        // one real attempt (the 2026-11-04 fleet runs).
                        // Report the one ask that was made.
                        UnconfirmedCancelOutcome::NeverAcknowledged(0)
                    } else {
                        retry_unconfirmed_cancel_within(socket, id, left).await
                    };
                    settle_unconfirmed_cancel(socket, id, settled, &format!("{e:#}")).await;
                    // The daemon was reached and stayed silent (or spoke
                    // without acknowledging): best-effort cleanup, never a
                    // run failure.
                    match settled {
                        UnconfirmedCancelOutcome::Confirmed(_)
                        | UnconfirmedCancelOutcome::DaemonGone(_) => ExitCleanup::Confirmed,
                        UnconfirmedCancelOutcome::NeverAcknowledged(_) => ExitCleanup::Unconfirmed,
                    }
                }
                // `classify_cancel_error` only ever returns the two failure arms
                // (it classifies an ERROR, and a confirmed cancel is not an
                // error). The other two arms are unreachable here, and saying so
                // is what the exhaustiveness check is for: a future arm cannot be
                // added to the shared enum without this match noticing.
                CancelOutcome::Confirmed | CancelOutcome::DeadlineExpired => {
                    unreachable!("classify_cancel_error never returns {outcome}")
                }
            }
        }
    }
}

/// How many times an UNCONFIRMED cancel is re-sent before it is settled
/// best-effort. Three attempts with the delays below cover the three shapes the
/// lost-work incident could produce — a slow daemon, a daemon that had already
/// exited, a turn that had already finished — without spending the teardown
/// budget on one session: ~900 ms of backoff in total, and each attempt is
/// capped by its own settle budget inside `zoder_core::cancel_session`.
const CANCEL_RETRY_ATTEMPTS: usize = 3;
/// Bounded backoff between cancel attempts, indexed by attempt number. It
/// doubles and then stops: the point is to let a busy daemon drain, not to hang.
const CANCEL_RETRY_BACKOFF: [Duration; 3] = [
    Duration::from_millis(150),
    Duration::from_millis(300),
    Duration::from_millis(450),
];
/// Per-attempt budget for a cancel RETRY, deliberately below the whole-phase
/// budget: an unconfirmed cancel means the engine accepted our connection and
/// did not answer, so waiting the full budget again is just a slower way to
/// learn the same thing.
const CANCEL_RETRY_BUDGET: Duration = Duration::from_millis(1500);

/// How much a sequence of timers and timeouts may overshoot the budget it was
/// given. The plan fits the budget exactly; the OS scheduler does not, so a
/// sequence of waits is allowed a small slack and nothing more.
#[cfg_attr(not(test), allow(dead_code))]
const SCHEDULING_SLACK: Duration = Duration::from_millis(100);

/// How long a daemon gets to exit after `SIGTERM` before it is escalated to
/// `SIGKILL`, when its pid is the only handle left. Same order as the ordinary
/// reap grace: enough for an orderly exit, short enough that a wedged daemon
/// cannot hold the run open.
pub(crate) const DAEMON_EXIT_GRACE: Duration = Duration::from_millis(1500);

/// What retrying an unconfirmed cancel settled to. These are different facts
/// about the world and are reported differently; none of them is a reason to
/// discard work or to stop the run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnconfirmedCancelOutcome {
    /// A retry was acknowledged, on retry `n` of [`CANCEL_RETRY_ATTEMPTS`]. The
    /// turn is stopped; nothing else to do. The count travels with the arm so
    /// the settled record can say WHICH retry succeeded instead of guessing.
    Confirmed(usize),
    /// The engine socket lost its listener during the retries (ENOENT /
    /// ECONNREFUSED): the daemon that owned the session is gone, and the
    /// session with it. No retry AFTER that point could have been made, but
    /// the attempt that FOUND it gone was made, so the count travels with the
    /// arm: the settled record says how many cancels were sent, not how many
    /// were planned.
    DaemonGone(usize),
    /// The daemon is there and never acknowledged, after `n` retries. A settled
    /// turn does not ack a cancel and a heavily loaded daemon can outlast every
    /// retry, so this is "could not prove the turn stopped", not "the turn is
    /// running".
    NeverAcknowledged(usize),
}

/// What `<socket dir>/daemon.pid` says about the process that owns `socket`.
/// "No record" and "a record naming a process that is not the daemon" are
/// different facts: in the second case a daemon IS running, it is just not the
/// one the stale record describes, so it is not ours to signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DaemonRecordState {
    /// The record names this live process (pid and start time both match).
    Live(u32),
    /// A record exists, but the pid now belongs to a different process.
    RecycledPid(u32),
    /// No record at all, or one that does not parse.
    Missing,
}

impl DaemonRecordState {
    /// The pid that is safe to signal, if any.
    pub(crate) fn pid(self) -> Option<u32> {
        match self {
            DaemonRecordState::Live(pid) => Some(pid),
            DaemonRecordState::RecycledPid(_) | DaemonRecordState::Missing => None,
        }
    }
}

/// Re-send `session/cancel` for `id` a bounded number of times with backoff,
/// and report what was learned. The FIRST attempt has already failed when the
/// caller gets here.
///
/// An ENOENT/ECONNREFUSED retry ends the sequence immediately: a socket with no
/// listener is a fact no further attempt can change (a stale socket path), so
/// asking again would only burn the budget.
/// The number of retries, the backoff delays, and the per-attempt budget for a
/// sequence given `left` of its phase budget.
///
/// All three shrink together, in that order of preference: the retry COUNT is
/// reduced first (two good attempts beat three where none can reach the wire),
/// then the per-attempt budget and the backoff are split across what is left.
/// Reserving the full nominal backoff first would starve the attempts whenever
/// the phase budget is smaller than the backoff alone — the reap budget is — and
/// an attempt with no time to reach the wire "confirms" nothing: it would report
/// the daemon silent when it was never asked.
///
/// `left` is the TOTAL time the whole sequence may take: normally the whole
/// phase budget, or what is left of it. The plan -- retry count, backoff and
/// per-attempt cap -- is derived from that one number, so the sequence that is
/// planned is the sequence that runs, and it fits inside the caller's deadline
/// instead of being cut off mid-flight.
fn retry_plan(left: Duration) -> (usize, Vec<Duration>, Duration) {
    let nominal_backoff: Duration = CANCEL_RETRY_BACKOFF.iter().copied().sum();
    // How many retries can each get at least the floor of attempt time plus its
    // share of backoff? One is the minimum: "unconfirmed" must still mean asked.
    let floor_total = RETRY_ATTEMPT_FLOOR * CANCEL_RETRY_ATTEMPTS as u32 + nominal_backoff;
    let retries = if left >= floor_total {
        CANCEL_RETRY_ATTEMPTS
    } else {
        let per_retry = RETRY_ATTEMPT_FLOOR + nominal_backoff / CANCEL_RETRY_ATTEMPTS as u32;
        ((left.as_secs_f64() / per_retry.as_secs_f64()).floor() as usize)
            .clamp(1, CANCEL_RETRY_ATTEMPTS)
    };
    // Half of what is left goes to the attempts, half to the backoff — the
    // daemon needs time to drain, and we need time to hear the answer.
    let attempt_total = (left / 2)
        .min(CANCEL_RETRY_BUDGET * retries as u32)
        // One retry is always granted a minimal, non-zero slice even when the
        // per-session budget is already spent: "unconfirmed" must mean the
        // daemon stayed silent to a request that reached it, never that a
        // session was skipped because the clock ran out.
        .max(MIN_ATTEMPT);
    let per_attempt = (attempt_total / retries as u32).clamp(MIN_ATTEMPT, CANCEL_RETRY_BUDGET);
    let backoff_total = left.saturating_sub(per_attempt * retries as u32);
    // Scale the nominal curve down proportionally, preserving its shape.
    let scale = if nominal_backoff.is_zero() {
        0.0
    } else {
        (backoff_total.as_secs_f64() / nominal_backoff.as_secs_f64()).min(1.0)
    };
    let backoff = CANCEL_RETRY_BACKOFF[..retries.min(CANCEL_RETRY_BACKOFF.len())]
        .iter()
        .map(|d| d.mul_f64(scale))
        .collect();
    (retries, backoff, per_attempt)
}

/// The per-attempt budget [`retry_plan`] would use for `left`.
///
/// The caller does NOT hand the retry sequence this number: a per-attempt
/// slice re-plans the sequence from a much smaller one, so the daemon would be
/// asked fewer times than the plan promised. It is kept for the tests that pin
/// the split.
#[cfg_attr(not(test), allow(dead_code))]
fn retry_attempt_budget(left: Duration) -> Duration {
    retry_plan(left).2
}

/// The least time an attempt is given when the budget can afford it.
///
/// The floor is what decides how many retries FIT: each retry needs the floor
/// plus its share of the backoff, so the retry count is reduced first when the
/// budget shrinks. The per-attempt cap is then derived from what is left over
/// the chosen count, and that cap is allowed to fall BELOW the floor when the
/// budget is nearly spent -- a cancel cut off before it reaches the socket
/// teaches us nothing, and "not confirmed" must mean the daemon stayed silent,
/// not that we hung up on it.
///
/// The floor is deliberately small relative to [`CANCEL_RETRY_BACKOFF`]: at a
/// per-session budget of [`REAP_CANCEL_BUDGET`] a floor of one nominal backoff
/// delay would leave room for the FIRST attempt and nothing else, so an
/// unconfirmed cancel would be reported as "asked once" without the retries
/// the three-attempt policy promises.
const RETRY_ATTEMPT_FLOOR: Duration = Duration::from_millis(100);

/// The least an attempt is ever cut to. Above zero on purpose: a cancel handed
/// a zero-length window is cut off before it reaches the socket, which reads as
/// "the daemon stayed silent" when the daemon was never asked.
const MIN_ATTEMPT: Duration = Duration::from_millis(1);

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) async fn retry_unconfirmed_cancel(socket: &Path, id: &str) -> UnconfirmedCancelOutcome {
    retry_unconfirmed_cancel_within(socket, id, CANCEL_RETRY_BUDGET).await
}

/// The same sequence, with the budget supplied by the caller.
///
/// [`retry_unconfirmed_cancel_within`] exists because the caller knows how much
/// of the phase budget is left: a retry that outlives it is cut off by the
/// caller mid-flight, which leaves the cancel unsettled instead of settled. The
/// sequence therefore spends no more than the budget it is given, up to the
/// scheduling slack of the timers it waits on and the one attempt that is
/// ALWAYS made: a budget that is already spent still buys a single
/// minimum-length ask, because "unconfirmed" must mean asked.
///
/// `budget` is the TOTAL time the whole sequence may take, not a per-attempt
/// cap: the plan (retry count, backoff, per-attempt timeout) is derived from
/// it, so the sequence that runs is the sequence that was planned. Handing it a
/// per-attempt slice instead re-plans the sequence from a much smaller number,
/// and the daemon is then asked fewer times than the plan promised.
pub(crate) async fn retry_unconfirmed_cancel_within(
    socket: &Path,
    id: &str,
    budget: Duration,
) -> UnconfirmedCancelOutcome {
    let (retries, backoff, per_attempt) = retry_plan(budget);
    for attempt in 0..retries {
        let delay = backoff
            .get(attempt)
            .copied()
            .unwrap_or_else(|| *backoff.last().unwrap_or(&Duration::ZERO));
        tokio::time::sleep(delay).await;
        match zoder_core::cancel_session(socket, id, per_attempt).await {
            Ok(()) => {
                crate::oplog!(
                    "zoder",
                    "[zoder] session {id} cancel confirmed on retry {}/{}",
                    attempt + 1,
                    retries
                );
                return UnconfirmedCancelOutcome::Confirmed(attempt + 1);
            }
            Err(e) => {
                if classify_cancel_error(&e) == CancelOutcome::EngineUnreachable {
                    // The daemon went away between attempts: nothing is left
                    // to cancel, and no retry can change that.
                    return UnconfirmedCancelOutcome::DaemonGone(attempt + 1);
                }
            }
        }
    }
    UnconfirmedCancelOutcome::NeverAcknowledged(retries)
}

/// What an unconfirmed cancel settled to, for the log and for the tests.
/// `reason` is the exact operator-facing line and is never empty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UnconfirmedCancel {
    pub session_id: String,
    /// Cancel attempts made in total, including the caller's first one.
    pub attempts: usize,
    pub outcome: UnconfirmedCancelOutcome,
    /// The daemon process recorded for this socket, re-checked live.
    ///
    /// Only the paths that had to look for a daemon to stop set it: a cancel
    /// the daemon acknowledged never needs one, and reporting `None` there
    /// says "no daemon was involved", not "no daemon was running".
    pub daemon_pid: Option<u32>,
    /// True when that daemon is no longer running — whether because it was
    /// already gone or because this function stopped it by exact pid.
    pub daemon_stopped: bool,
    pub reason: String,
}

/// Settle a cancel that was never confirmed: state the precise reason, and —
/// when the daemon that owns `socket` is known and still running and will not
/// answer — stop it by exact pid so no session outlives the only process that
/// could still be running it.
///
/// This NEVER fails the run and NEVER touches the worktree. The lost-work incident
/// incident lost a job's edits because an unconfirmed cancel aborted the loop
/// before the tree was captured and committed: the worktree is the product, the
/// cancel is cleanup, and cleanup does not get a veto over the product.
pub(crate) async fn settle_unconfirmed_cancel(
    socket: &Path,
    id: &str,
    outcome: UnconfirmedCancelOutcome,
    first_error: &str,
) -> UnconfirmedCancel {
    let mut settled = UnconfirmedCancel {
        session_id: id.to_string(),
        // The caller's failure IS attempt 1; `retry_unconfirmed_cancel` reports
        // how many of its own attempts it spent before giving up, so the total
        // is exact for every outcome instead of a constant that is only right
        // for the retry-exhausted case.
        attempts: 1 + match outcome {
            UnconfirmedCancelOutcome::Confirmed(attempts)
            | UnconfirmedCancelOutcome::NeverAcknowledged(attempts) => attempts,
            UnconfirmedCancelOutcome::DaemonGone(attempts) => attempts,
        },
        outcome,
        daemon_pid: None,
        daemon_stopped: false,
        reason: String::new(),
    };
    // A session counts as cancelled only when nothing of it can still be
    // running: the daemon acknowledged the cancel, the daemon that owned it is
    // gone, or it was stopped by exact pid. A daemon that is still live and
    // never acknowledged the cancel must stay pending, so the final sweep
    // reports it — "we cancelled everything" must never be claimed when it is
    // not true.
    let mut daemon_still_running = false;
    if let UnconfirmedCancelOutcome::Confirmed(attempts) = outcome {
        // The daemon answered, so this session is settled: do not ask again.
        mark_cancelled(id);
        settled.reason = format!(
            "session {id} cancel confirmed on retry {attempts} of a previously unconfirmed one"
        );
        return settled;
    }
    // Distinguish "the record names nobody" from "there is no record at all":
    // a recycled pid is a live daemon, just not the one that owned the session,
    // and an operator reading "no live daemon pid is recorded" would be told
    // the opposite of what happened.
    let record = daemon_record_state(socket);
    let daemon_pid = record.pid();
    settled.daemon_pid = daemon_pid;
    if let DaemonRecordState::Live(pid) = record {
        // A daemon that other live zoder processes are still using is NOT
        // ours to stop, even when it is the recorded daemon for this socket:
        // an unacknowledged cancel here is a problem with THIS session, and
        // the remedy is to abandon the session (and reap the workspace
        // processes, as below), not to kill the shared engine out from under
        // every sibling loop on the host. The lease directory is the source
        // of truth for "who is using it", each lease checked by liveness, so
        // the decision is made from state, not from timing.
        //
        // WHO may stop it is a second, separate question, and the leases do
        // not answer it: the lease order says who arrived first, which is not
        // the same as who STARTED the daemon. The ownership record does
        // answer it, and it is written by the spawner — the only process that
        // can know. So the decision reads both: the leases say whether
        // anybody else is using the daemon, the record says whether it is
        // ours to stop at all.
        //
        // The whole decision AND the signal happen under the EXCLUSIVE
        // daemon lock, and a client registers itself under the SAME lock
        // (shared). That closes the window in which a sibling could take a
        // lease between the census and the signal: a client that is
        // registering itself is either already in the census we read, or it
        // is still blocked on the lock and is therefore not yet talking to
        // the daemon.
        let lock = zoder_core::DaemonLock::exclusive(socket).ok();
        let authority = match &lock {
            Some(_) => {
                let leases = zoder_core::read_daemon_leases(socket);
                let owner = crate::read_daemon_owner(&crate::daemon_record_path_next_to(socket));
                // The record is only a claim; `/proc` decides, exactly as it
                // does for the daemon identity itself.
                let owner_is_alive = owner
                    .map(|o| live_start_ticks(o.pid) == Some(o.start_ticks))
                    .unwrap_or(false);
                zoder_core::daemon_stop_authority(
                    &leases,
                    std::process::id(),
                    owner,
                    owner_is_alive,
                    zoder_core::DAEMON_LEASE_TTL,
                )
            }
            // The lock could not be taken: the census cannot be trusted, so
            // the daemon is left running. Every failure of this mechanism
            // must leave a shared daemon alone.
            None => zoder_core::DaemonStopAuthority::NotAuthorized,
        };
        if authority == zoder_core::DaemonStopAuthority::NotAuthorized {
            // Not ours to stop: either another live client is using it, or
            // we cannot prove that nobody is. The daemon is (by definition)
            // still running.
            settled.daemon_stopped = false;
            daemon_still_running = true;
        } else {
            // The identity is `(pid, start_ticks)`, and the START TIME is
            // re-read immediately before every signal. Between the check
            // above and the signal the daemon could exit and the kernel could
            // hand its pid to an unrelated process; signalling on the bare
            // pid would then kill a stranger. Re-reading the start time makes
            // the window as small as the syscall allows, and a mismatch means
            // the pid is no longer the daemon, so nothing is signalled.
            let expected = live_start_ticks(pid);
            let signalled = signal_if_same_process(pid, expected, libc_sigterm());
            // The lock is released BEFORE the wait for the daemon to exit:
            // a client must never be blocked behind our grace period, and by
            // now the signal has already been sent.
            drop(lock);
            if signalled {
                let deadline = Instant::now() + DAEMON_EXIT_GRACE;
                while alive(pid) && Instant::now() < deadline {
                    tokio::time::sleep(POLL).await;
                }
                // Escalate only to the SAME process that ignored the SIGTERM.
                if alive(pid) {
                    signal_if_same_process(pid, expected, libc_sigkill());
                }
                settled.daemon_stopped = !alive(pid);
                // A daemon that is still alive after SIGKILL is still running
                // the turn: the session is NOT settled and must stay pending.
                daemon_still_running = !settled.daemon_stopped;
            } else {
                // The pid was recycled before the signal: nothing was sent,
                // so nothing was stopped and nothing may be claimed.
                settled.daemon_stopped = false;
            }
        }
    }
    // The session is settled only when there is EVIDENCE that nothing of it
    // can still be running: the daemon acknowledged it, the daemon that owned
    // it is gone (its pid was recycled), or it was stopped by exact pid. A
    // daemon that is still live and never acknowledged the cancel keeps the
    // session PENDING, so the final sweep reports it.
    //
    // A MISSING record is not that evidence: it says only that no pid file was
    // found, and the record is written BEST-EFFORT by the spawner, so a live
    // daemon with no record is a real shape. The session is still retired from
    // the sweep -- re-asking a daemon that has already refused to answer only
    // burns the teardown budget -- but it is recorded as possibly-still-running
    // so the teardown does not claim the run was quiet.
    match outcome {
        UnconfirmedCancelOutcome::NeverAcknowledged(_) => {
            if !daemon_still_running {
                mark_cancelled(id);
                if matches!(record, DaemonRecordState::Missing) {
                    mark_unidentified_daemon(id);
                }
            }
        }
        UnconfirmedCancelOutcome::DaemonGone(_) => {
            // The socket lost its listener during the retries, so the daemon
            // that owned the session is gone -- unless a recorded daemon
            // survived the signal, which keeps the session pending.
            if !daemon_still_running {
                mark_cancelled(id);
            }
        }
        // Settled by the early return above.
        UnconfirmedCancelOutcome::Confirmed(_) => {}
    }
    // Every arm yields the operator-facing cause as a String so the record and
    // the log carry the same text.
    let cause: String = match outcome {
        // Settled by the early return above; this arm completes the match
        // without an `unreachable!()` claim, and still yields a usable reason.
        UnconfirmedCancelOutcome::Confirmed(attempts) => {
            format!("cancel confirmed on retry {attempts} of an unconfirmed one")
        }
        UnconfirmedCancelOutcome::DaemonGone(_) => {
            "the engine socket lost its listener during the \
             retries, so the daemon that owned the session is gone and the turn with it"
                .to_string()
        }
        UnconfirmedCancelOutcome::NeverAcknowledged(_) if settled.daemon_stopped => {
            "the daemon never acknowledged it and was stopped by pid, which ends any turn it \
             was still running"
                .to_string()
        }
        UnconfirmedCancelOutcome::NeverAcknowledged(_)
            if !settled.daemon_stopped && record.pid().is_some() =>
        {
            // The daemon is still running and was deliberately spared. Either
            // another live zoder process is using it, or this session could
            // not establish that it was the only one — and a daemon that
            // somebody else may be using must not be torn down on the
            // strength of a guess. This session is abandoned (and the
            // workspace reaped) instead.
            "the daemon never acknowledged it, but it is still running and this session could \
             not establish that it was the only user of it, so it was left running and this \
             session was abandoned"
                .to_string()
        }
        UnconfirmedCancelOutcome::NeverAcknowledged(_) => match record {
            DaemonRecordState::Live(_) => {
                "the daemon never acknowledged it and could not be stopped by pid".to_string()
            }
            // A live daemon IS running here — it is simply not the process the
            // (stale) record describes, so it is not ours to kill. Saying "no
            // live daemon is recorded" would state the opposite of the truth.
            DaemonRecordState::RecycledPid(pid) => format!(
                "the daemon never acknowledged it, and the recorded daemon pid {pid} now belongs \
                 to a different process (the record is stale), so no daemon was stopped"
            ),
            DaemonRecordState::Missing => "the daemon never acknowledged it (a turn that already \
                 settled does not ack a cancel, and a slow daemon can outlast every retry) and no \
                 daemon record exists for this socket, so there is no process to stop"
                .to_string(),
        },
    };
    let attempts = settled.attempts;
    finish(
        settled,
        format!(
            "session {id} cancel not acknowledged after {attempts} attempt(s) ({first_error}); \
             {cause}. Treated as best-effort cleanup: the worktree is preserved, not discarded, \
             and whatever the agent left running in the workspace is still reaped"
        ),
    )
}

/// Set the operator-facing reason, log it once, and hand the record back.
///
/// Said at WARN level, not as an error. The 2026-11-05 fleet failure was a
/// finished run whose exit-path cancel went unanswered and whose LAST line --
/// this one -- the worker read as a job failure. A cancel is cleanup; the run's
/// result is the loop's, and the wording here says so out loud.
///
/// The wording deliberately does NOT contain the phrase `cancel not
/// confirmed`: `failure::classify_message` maps that exact phrase onto
/// `FailureCode::CancelUnconfirmed` (exit 20) whenever it finds it in an
/// error chain, and a cleanup line that reads as a failure code is exactly
/// how the exit path took over the run's result. Log scrapers key on `cancel
/// not acknowledged` plus the session id here instead.
fn finish(mut settled: UnconfirmedCancel, reason: String) -> UnconfirmedCancel {
    settled.reason = reason;
    crate::oplog!("zoder", "[zoder] WARNING: {}", settled.reason);
    settled
}

/// The daemon identity recorded for `socket`'s data directory, re-checked
/// against the live process so a stale record whose pid the kernel recycled
/// names nobody.
///
/// This reads the SAME `<data dir>/daemon.pid` record, with the same
/// `(pid, start_ticks)` contract, that the spawner writes and the reaper's
/// daemon exemption already honours: "which process owns this socket" has one
/// answer in this crate, not two.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn daemon_pid_for_socket(socket: &Path) -> Option<u32> {
    daemon_record_state(socket).pid()
}

/// What the `<data dir>/daemon.pid` record next to `socket` says, with the live
/// process re-checked so a recycled pid is reported as recycled rather than as
/// "no daemon".
///
/// This reads the SAME record, with the same `(pid, start_ticks)` contract, that
/// the spawner writes and the reaper's daemon exemption already honours: "which
/// process owns this socket" has one answer in this crate, not two.
pub(crate) fn daemon_record_state(socket: &Path) -> DaemonRecordState {
    let Some((pid, start_ticks)) =
        crate::read_daemon_record(&crate::daemon_record_path_next_to(socket))
    else {
        return DaemonRecordState::Missing;
    };
    // The record is only a claim; `/proc` decides. A reused pid presents a
    // different start time and names nobody.
    if live_start_ticks(pid) != Some(start_ticks) {
        return DaemonRecordState::RecycledPid(pid);
    }
    DaemonRecordState::Live(pid)
}

/// Session ids that were never cancelled AND are not already known to be
/// unreachable — used for the final sweep and for the report, so "we cancelled
/// everything" is never claimed when it is not true, and so an unreachable
/// engine cannot keep the teardown spinning. Newest first: the session minted
/// last is the one still editing.
///
/// A session whose turn already SETTLED is not pending either: there is
/// nothing to cancel, and asking would only cost the settle budget and print a
/// `cancel not confirmed` line the worker reads as a failure (2026-11-05).
fn pending_sessions() -> Vec<String> {
    let cancelled = CANCELLED.lock().unwrap_or_else(|e| e.into_inner());
    let unreachable = UNREACHABLE.lock().unwrap_or_else(|e| e.into_inner());
    let settled = SETTLED.lock().unwrap_or_else(|e| e.into_inner());
    SESSIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .rev()
        .filter(|id| {
            // Same normalised comparison as the async filter above; both read
            // the same raw ids and must agree on what is pending.
            let key = session_key(id);
            !cancelled.contains(key) && !unreachable.contains(key) && !settled.contains(key)
        })
        .cloned()
        .collect()
}

fn mark_cancelled(id: &str) {
    // `session_key`, not the raw id: `note_session_settled` trims, and the two
    // sets are read against each other, so they must key identically.
    let key = session_key(id);
    if key.is_empty() {
        return;
    }
    CANCELLED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key.to_string());
}

/// The loop's own author-phase cancel for `id` was acknowledged by the
/// daemon. Record it here so the exit path does not ask again: a second
/// `session/cancel` for a turn the daemon has already ended is never
/// acknowledged, so it cost one settle budget per session and printed a
/// `cancel not confirmed` line for a cancel that had in fact been confirmed.
/// Record that a session's turn ended cleanly (`note_session_settled`) or was
/// acknowledged cancelled (`note_session_cancelled`). Both trim first.
pub(crate) fn note_session_cancelled(id: &str) {
    mark_cancelled(id);
}

/// The turn on `id` has ENDED: it returned, its result was delivered, and its
/// settled mark is recorded (trimmed) in [`SETTLED`].
pub(crate) fn note_session_settled(id: &str) {
    let key = session_key(id);
    if key.is_empty() {
        return;
    }
    SETTLED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key.to_string());
}

/// Is `id` settled or cancelled? Same normalisation as [`session_key`]: callers
/// pass raw ids and this boundary trims before it compares.
fn session_settled(id: &str) -> bool {
    let key = session_key(id);
    SETTLED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(key)
}

/// Membership test, for the tests that assert a session was retired by an
/// acknowledged cancel. The production readers iterate the set inside a lock
/// rather than pay for a lookup per id.
#[cfg(test)]
fn engine_cancelled(id: &str) -> bool {
    CANCELLED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(session_key(id))
}

/// Fire-and-forget `session/cancel` over a blocking socket, for the one exit
/// path that cannot await: `Drop` during a panic unwind. It sends the cancel
/// notification for every session this run drove, reads briefly for the ack,
/// and returns. Ordering (cancel, then reap) is preserved because both happen
/// here, in order, on the same thread.
///
/// This is deliberately a thinner operation than [`zoder_core::cancel_session`]:
/// on a panicking path the goal is to make the daemon stop editing, not to
/// prove it acknowledged.
///
/// Returns the sessions this call found the engine unreachable for, so the
/// teardown can report "the engine was gone" from data instead of from the log.
/// A missing socket is no longer a silent `continue`: it is the absent-socket
/// condition, and the operator needs to see it stated once rather than inferred
/// from an absence. A session that was already retired is not even attempted,
/// so this list holds each id at most once per process.
fn cancel_sessions_blocking(socket: &Path, ids: &[String]) -> Vec<String> {
    cancel_sessions_blocking_with_cleanup(socket, ids).0
}

/// [`cancel_sessions_blocking`], also reporting what the CANCEL came to.
///
/// The exit path needs both facts and they are different questions: which
/// sessions were unreachable (a fact about the engine), and whether any cancel
/// went unanswered (a fact about the cleanup, and NOT about the run -- see
/// [`ExitCleanup`]).
fn cancel_sessions_blocking_with_cleanup(
    socket: &Path,
    ids: &[String],
) -> (Vec<String>, ExitCleanup) {
    let mut unreachable: Vec<String> = Vec::new();
    let mut cleanup = ExitCleanup::NothingToDo;
    // A cancel the daemon answered is `Confirmed`; one it ignored is
    // `Unconfirmed`, and `Unconfirmed` outranks every other outcome because it
    // is the only one worth an operator's attention.
    //
    // `NothingToDo` ranks BELOW `Confirmed`: it means "this step sent nothing",
    // so it must never overwrite a real result from an earlier session. Both
    // arguments are read -- an earlier version ignored its first, which is how
    // a connect failure came to be reported as a confirmed cancel.
    fn note(outcome: ExitCleanup, cleanup: &mut ExitCleanup) {
        *cleanup = merge_cleanup(*cleanup, outcome);
    }
    #[cfg(unix)]
    {
        use std::io::Read;
        use std::os::unix::net::UnixStream;
        for id in ids {
            {
                // A session already cancelled OR already retired as
                // unreachable is settled: asking again can only re-print a
                // verdict this process has already reached. `pending_sessions`
                // filters both out; this is the backstop for a caller holding a
                // stale list, and it is what keeps a second report impossible.
                let cancelled = CANCELLED.lock().unwrap_or_else(|e| e.into_inner());
                let unreachable = UNREACHABLE.lock().unwrap_or_else(|e| e.into_inner());
                if cancelled.contains(id) || unreachable.contains(id) {
                    continue;
                }
                // A turn that already ended is not cancelled: the daemon has
                // no turn to stop and would never acknowledge, which is the
                // 2026-11-05 exit-50 shape. `pending_sessions` filters these
                // out; this is the backstop for a caller holding a stale list.
                drop(cancelled);
                drop(unreachable);
                if session_settled(id) {
                    continue;
                }
            }
            let mut stream = match UnixStream::connect(socket) {
                Ok(stream) => stream,
                Err(error) => {
                    // No daemon, no cancel: nothing is left editing. ENOENT /
                    // ECONNREFUSED PROVE that and retire the session, so no
                    // later round asks again; anything else leaves the engine
                    // unproven and the session stays pending.
                    if io_error_proves_no_listener(&error) && mark_unreachable(id) {
                        crate::oplog!(
                            "zoder",
                            "[zoder] session {id} not cancelled: the engine at {} is \
                             unreachable ({error}); it cannot be cancelled from here and may \
                             still run in a daemon that lost its socket; whatever it \
                             leaves in the workspace is still reaped",
                            socket.display()
                        );
                        unreachable.push(id.clone());
                        // NOT `Confirmed`: the connect never reached the
                        // daemon, so no cancel was put on the wire and
                        // nothing was acknowledged. The session is retired
                        // from later rounds because there is no daemon left
                        // to ask -- but retiring it is not the same as
                        // cancelling it, and claiming a confirmation here
                        // would report a cleanup success that never happened.
                        note(ExitCleanup::NothingToDo, &mut cleanup);
                    }
                    continue;
                }
            };
            let _ = stream.set_read_timeout(Some(BLOCKING_ACK_WAIT));
            let _ = stream.set_write_timeout(Some(BLOCKING_ACK_WAIT));
            let initialized = send_frame(
                &mut stream,
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": "init",
                    "method": "initialize",
                    "params": { "protocol_version": zoder_core::engine_rpc::ACP_PROTOCOL_VERSION },
                }),
            )
            .is_ok();
            if !initialized {
                continue;
            }
            // The daemon wants an initialize round trip before anything else.
            let mut handshake = [0u8; 4096];
            let _ = stream.read(&mut handshake);
            let sent = send_frame(
                &mut stream,
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "session/cancel",
                    "params": { "session_id": id },
                }),
            )
            .is_ok();
            if sent {
                let mut ack = [0u8; 4096];
                let read = stream.read(&mut ack).unwrap_or(0);
                // A read that returned bytes is the daemon speaking: it is the
                // `turn_complete` for the turn this cancel stopped, or an error
                // reply saying there was no turn left. A zero-length read is
                // EOF, and a timeout is silence: neither is an answer.
                if read > 0 {
                    crate::oplog!(
                        "zoder",
                        "[zoder] cancelled agent session {id} (blocking, best effort)"
                    );
                    note(ExitCleanup::Confirmed, &mut cleanup);
                } else {
                    // Reached the daemon, heard nothing. Best-effort cleanup:
                    // WARN, with the wording that says a settled turn does this
                    // too, and never an error -- the run's exit code is the
                    // loop's result and this must not touch it.
                    crate::oplog!(
                        "zoder",
                        "[zoder] WARNING: session {id} was asked to cancel on the way out and \
                         the daemon did not ack within {BLOCKING_ACK_WAIT:?}; the session has \
                         already settled or the daemon is still finishing its turn. This is \
                         best-effort cleanup and does not change the run's result"
                    );
                    note(ExitCleanup::Unconfirmed, &mut cleanup);
                }
                // Only a cancel that reached the socket counts. A session we
                // failed to tell about stays pending, so a later round tries
                // again rather than pretending the agent was stopped.
                mark_cancelled(id);
            } else {
                crate::oplog!(
                    "zoder",
                    "[zoder] could not deliver a cancel for session {id}"
                );
                note(ExitCleanup::Unconfirmed, &mut cleanup);
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (socket, ids);
    }
    (unreachable, cleanup)
}

/// Write one NDJSON frame. Used by the blocking cancel only.
#[cfg(unix)]
fn send_frame(
    stream: &mut std::os::unix::net::UnixStream,
    frame: serde_json::Value,
) -> std::io::Result<()> {
    use std::io::Write;
    // Serialization of a fixed literal cannot realistically fail, but if it
    // did, sending an empty line would hand the daemon a malformed frame. Fail
    // the write instead.
    let mut line = serde_json::to_string(&frame)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    line.push('\n');
    stream.write_all(line.as_bytes())
}

/// What one reap pass did. `survivors` and `skipped` exist so the log tells
/// the truth: a process we failed to kill, or one whose pid was recycled under
/// us, is reported as such instead of being counted as reaped.
#[derive(Debug, Default)]
struct ReapOutcome {
    reaped: Vec<Reaped>,
    /// Signalled and still running when the pass ended.
    survivors: Vec<Reaped>,
    /// Selected, then found gone (or replaced) before we could signal.
    skipped: Vec<Reaped>,
}

impl ReapOutcome {
    /// Nothing selected, nothing signalled, nothing left: the workspace is
    /// clean as far as this reaper can tell.
    fn quiet(&self) -> bool {
        self.reaped.is_empty() && self.skipped.is_empty() && self.survivors.is_empty()
    }

    /// This pass found new processes AND signalled them. That is the only
    /// evidence the reap has that the agent is still producing work: a pass
    /// that selected nothing found nothing, no matter what the cancel phase
    /// was doing. `skipped` alone does not count — those processes were gone
    /// before any signal, so they are not work being produced.
    fn signalled_new_work(&self) -> bool {
        !self.reaped.is_empty() || !self.survivors.is_empty()
    }
}

/// What the EXIT-PATH cancel came to, kept as data rather than inferred from
/// the log. Deliberately has no "failed the run" member: a cancel is cleanup,
/// and cleanup does not decide the exit code (see [`TeardownReport`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum ExitCleanup {
    /// Nothing was asked: every session this run drove had already settled,
    /// or there was nothing recorded. The 2026-11-05 incident's fixed shape.
    #[default]
    NothingToDo,
    /// Every session asked was acknowledged, or retired for a reason that
    /// proves no turn is left (an unreachable engine, a daemon that is gone).
    Confirmed,
    /// The daemon was reached and stayed silent about at least one session.
    /// Reported at WARN level as best-effort cleanup; never an error, never a
    /// run failure.
    Unconfirmed,
}

/// What a teardown concluded, kept as data so the log and the tests read the
/// same thing instead of the tests scraping stderr.
#[derive(Debug, Default, PartialEq, Eq)]
struct TeardownReport {
    /// How many cancel/reap rounds actually ran. That bug cost four of
    /// them proving an absent socket was absent.
    rounds: usize,
    /// Sessions whose cancel could not be delivered because the engine socket
    /// was not there. Deduplicated by the callers, so this is one entry per
    /// session and never per attempt.
    unreachable_sessions: Vec<String>,
    /// The final round's reap pass found and signalled new processes, i.e. the
    /// agent really was still producing work when teardown ran out of rounds.
    /// False for a teardown whose only unfinished business was a cancel the
    /// engine could not receive.
    producing_work: bool,
    /// What the exit-path CANCEL came to. Read by the log and the tests; it is
    /// not an exit code and nothing maps it to one.
    exit_cleanup: ExitCleanup,
    /// Owned scratch roots that could not be removed at reap time. Updated
    /// after every round so the value is always the latest pass, not a stale
    /// first round.
    cleanup_left_roots: usize,
}

impl TeardownReport {
    /// Is the cleanup quiet? True when nothing was asked (every session had
    /// settled) or every cancel was confirmed. A teardown whose only news is
    /// an unacknowledged cancel is not quiet, but it is still not a failure.
    ///
    /// Test-only: production already logs at warn level from the cancel
    /// itself, and this is the assertion surface for that behaviour.
    #[cfg(test)]
    fn exit_cleanup_silent(&self) -> bool {
        self.exit_cleanup != ExitCleanup::Unconfirmed
    }

    /// The one question the exit code must never be answered from. Always
    /// false: an unacknowledged cancel is best-effort cleanup, and the run's
    /// exit code is the LOOP's result. Kept as a method so the invariant is
    /// asserted by a test instead of living in a comment.
    #[cfg(test)]
    fn cleanup_failed_the_run(&self) -> bool {
        false
    }
}

/// Cancel and reap, alternating, until a round does neither.
///
/// Every exit path funnels through here — the normal return, the `Drop` during
/// a panic unwind, and the SIGTERM/SIGINT handler — because they must not be
/// allowed to drift apart. The alternation exists because reaping takes
/// seconds: the engine can mint a session during it and that session can fork
/// children after the last scan, so one cancel followed by one reap is not a
/// teardown.
///
/// `socket` is a parameter for the same reason [`cancel_sessions_blocking`]'s
/// is: the absent-socket path is only reachable by pointing a test
/// at a path that does not exist, and a test must not mutate `ZEROCLAW_SOCKET`
/// to arrange that.
fn teardown_rounds(plan: &ReapPlan, grace: Duration, socket: &Path) -> TeardownReport {
    let mut report = TeardownReport::default();
    for round in 0..MAX_TEARDOWN_ROUNDS {
        let cancelled = pending_sessions();
        let (unreachable, cleanup) = cancel_sessions_blocking_with_cleanup(socket, &cancelled);
        // The cancel's outcome is fixed by the FIRST round: later rounds only
        // see what the first one left pending, so letting them overwrite it
        // would turn an unanswered cancel into a quiet teardown just because
        // its session was retired from the sweep.
        if report.rounds == 0 {
            report.exit_cleanup = cleanup;
            note_exit_cleanup(cleanup);
        }
        let outcome = reap(plan, grace);
        log_outcome(&outcome);
        report.rounds += 1;
        report.unreachable_sessions.extend(unreachable);
        // Convergence is "nothing left to cancel AND nothing left to kill",
        // and both halves are read AFTER this round's work rather than from the
        // snapshot taken before it: a cancel this round delivered and a session
        // the engine minted during the reap both have to count, or the loop
        // either runs a pointless round or exits without seeing a new session.
        // An unreachable session is retired from the CANCEL (it kept
        // re-sending a cancel no socket could carry), but it is not proof the
        // session stopped: its daemon may still run on a socket inode nothing
        // can name. So it also blocks early convergence, and the loop keeps
        // reaping for every remaining round instead of declaring the run quiet.
        // The cleanup pass runs once per round, before the convergence check,
        // so a root the engine recreates during a later round is still seen.
        // It is idempotent (see [`ReapPlan::cleanup_owned_roots`]): a root
        // removed in an earlier round is gone (NotFound) and never counted
        // again, so repeating the pass cannot inflate the count.
        let cleanup_left_roots = plan.cleanup_owned_roots();
        report.cleanup_left_roots = cleanup_left_roots;
        report_cleanup_left_roots(cleanup_left_roots);
        if teardown_is_quiet(
            pending_sessions().is_empty(),
            outcome.quiet(),
            unreachable_session_count(),
            unidentified_daemon_count(),
            cleanup_left_roots,
        ) {
            return report;
        }
        // The warning is about WORK, so it is gated on work: the final round's
        // reap pass having found and signalled something new. Running out of
        // rounds while the cancel was talking to a dead socket is not evidence
        // of anything, and saying so was the second half of that
        // mis-report.
        if round + 1 == MAX_TEARDOWN_ROUNDS {
            report.producing_work = outcome.signalled_new_work();
            if report.producing_work {
                crate::oplog!(
                    "zoder",
                    "[zoder] WARNING: teardown stopped after {MAX_TEARDOWN_ROUNDS} rounds \
                     with the agent still producing work; leftovers may remain"
                );
            }
        }
    }
    let unreachable = unreachable_session_count();
    if unreachable > 0 {
        crate::oplog!(
            "zoder",
            "[zoder] WARNING: {} session(s) could not be cancelled because the engine socket \
             at {} is gone; they may still run in a daemon that lost its socket. The \
             workspace was reaped for all {MAX_TEARDOWN_ROUNDS} rounds, but work started \
             after this teardown is not covered",
            unreachable,
            socket.display()
        );
    }
    let cleanup_left_roots = plan.cleanup_owned_roots();
    report.cleanup_left_roots = cleanup_left_roots;
    report_cleanup_left_roots(cleanup_left_roots);
    report
}

/// A pidfd pins ONE process identity. Once it is open, every signal sent
/// through it reaches that process and nothing else — if the pid is recycled
/// in the meantime, the signal is simply refused (ESRCH) instead of landing on
/// a stranger. This is what makes "check identity, then signal" atomic
/// instead of merely adjacent. Kernels without pidfd (pre-5.3) fall back to
/// plain pid signalling, where the identity re-check is all we have.
struct PidFd {
    fd: i32,
}

impl PidFd {
    #[cfg(target_os = "linux")]
    fn open(pid: u32) -> Option<Self> {
        // SAFETY: pidfd_open takes (pid, flags) and returns a new fd or -1.
        let fd = unsafe {
            libc::syscall(
                libc::SYS_pidfd_open as libc::c_long,
                pid as libc::pid_t,
                0 as libc::c_uint,
            )
        };
        if fd < 0 {
            return None;
        }
        Some(PidFd {
            fd: fd as libc::c_int,
        })
    }

    #[cfg(not(target_os = "linux"))]
    fn open(_pid: u32) -> Option<Self> {
        None
    }

    /// Send `sig` to the pinned process. `sig == 0` is the liveness probe: it
    /// succeeds while the process is alive and fails with ESRCH once it is
    /// gone, which is exactly the check the reap loop needs.
    #[cfg(target_os = "linux")]
    fn signal(&self, sig: i32) -> bool {
        // SAFETY: pidfd_send_signal takes (pidfd, sig, info, flags).
        unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal as libc::c_long,
                self.fd as libc::c_long,
                sig as libc::c_int,
                std::ptr::null::<libc::siginfo_t>(),
                0 as libc::c_uint,
            ) == 0
        }
    }

    #[cfg(not(target_os = "linux"))]
    fn signal(&self, _sig: i32) -> bool {
        false
    }

    fn alive(&self) -> bool {
        self.signal(0)
    }
}

#[cfg(target_os = "linux")]
impl Drop for PidFd {
    fn drop(&mut self) {
        // SAFETY: `fd` is owned by this struct and closed exactly once.
        unsafe {
            libc::close(self.fd);
        }
    }
}

/// A selected process plus, when the kernel supports it, a pinned identity.
struct Target {
    candidate: Candidate,
    pin: Option<PidFd>,
}

impl Target {
    fn deliver(&self, sig: i32) {
        match self.pin.as_ref() {
            Some(pin) => {
                pin.signal(sig);
            }
            // No pidfd: fall back to the pid, having just confirmed identity.
            None => signal(self.candidate.pid, sig),
        }
    }

    /// "Still able to run". The pin is authoritative about WHICH process this
    /// is; `/proc` is authoritative about whether a task can still run at all
    /// (a zombie holds both its pid and its pidfd but executes nothing).
    fn alive(&self) -> bool {
        match self.pin.as_ref() {
            Some(pin) => pin.alive() && alive(self.candidate.pid),
            None => alive(self.candidate.pid),
        }
    }
}

/// SIGTERM, grace, SIGKILL — by exact PID, never by name or pattern.
fn reap(plan: &ReapPlan, grace: Duration) -> ReapOutcome {
    let uid = current_uid();
    let mut outcome = ReapOutcome::default();
    // Keyed by pid AND start time: a pid recycled onto a process that appeared
    // during this reap is a different process and must not be written off as
    // "already handled".
    let mut seen: HashSet<(u32, u64)> = HashSet::new();
    // Keep scanning until a pass finds nothing new: a parent can fork again
    // while the previous pass is still signalling, and a fixed two-pass loop
    // leaves the last descendants behind. Bounded so an agent that forks
    // forever cannot stall teardown.
    let mut bounded_out = false;
    for _ in 0..MAX_REAP_PASSES {
        let candidates: Vec<Candidate> = scan(plan)
            .into_iter()
            .filter(|c| seen.insert((c.pid, c.start_ticks)))
            .collect();
        if candidates.is_empty() {
            break;
        }
        let mut targets: Vec<Target> = Vec::new();
        for candidate in &candidates {
            // Pin FIRST, then validate. The order is the whole point: if the
            // pid was recycled between the scan and here, the pin now holds the
            // REPLACEMENT, and the identity check below reads /proc for that
            // same pid, sees a start time that is not ours, and drops the pin
            // without signalling. Pinning after the check would leave exactly
            // that window open.
            let pin = PidFd::open(candidate.pid);
            if confirm_identity(candidate, uid) != Identity::Same {
                // Gone, or the pid belongs to somebody else. No signal was sent,
                // and the log must not claim otherwise.
                #[cfg_attr(not(target_os = "linux"), allow(clippy::drop_non_drop))]
                drop(pin);
                outcome.skipped.push(entry(candidate, ReapSignal::Term));
                continue;
            }
            targets.push(Target {
                candidate: candidate.clone(),
                pin,
            });
        }
        if targets.is_empty() {
            continue;
        }
        for target in &targets {
            target.deliver(libc_sigterm());
        }
        // Counts targets we signalled, not targets we killed: a survivor is
        // still evidence that the agent is producing work.
        let mut signalled_this_pass = 0usize;
        let deadline = Instant::now() + grace;
        while targets.iter().any(Target::alive) && Instant::now() < deadline {
            std::thread::sleep(POLL);
        }
        for target in &targets {
            let mut record = entry(&target.candidate, ReapSignal::Term);
            // "Gone" and "its pid now belongs to somebody else" mean the same
            // thing here: the process we selected is no longer running, and it
            // died because we asked it to. A process that obeyed SIGTERM is
            // gone from /proc, which must NOT be reported as skipped.
            signalled_this_pass += 1;
            if !target.alive() || confirm_identity(&target.candidate, uid) != Identity::Same {
                // "Gone" includes "the pid was recycled while we waited": either
                // way the process we selected is no longer running. Without a
                // pidfd, this identity check is what stops the SIGKILL below
                // from landing on the replacement.
                outcome.reaped.push(record);
                continue;
            }
            target.deliver(libc_sigkill());
            let kill_deadline = Instant::now() + KILL_WAIT;
            while target.alive() && Instant::now() < kill_deadline {
                std::thread::sleep(POLL);
            }
            record.signal = ReapSignal::Kill;
            // SIGKILL is uncatchable, so "still here" means the kernel is
            // holding it (uninterruptible sleep, a wedged D-state task) — a
            // real, visible failure rather than a silent success claim.
            if target.alive() {
                outcome.survivors.push(record);
            } else {
                outcome.reaped.push(record);
            }
        }
        if signalled_this_pass > 0 {
            // Let whatever the agent forks next appear before we decide the
            // workspace is clean.
            std::thread::sleep(PASS_SETTLE);
        }
        bounded_out = !scan(plan)
            .iter()
            .all(|c| seen.contains(&(c.pid, c.start_ticks)));
    }
    if bounded_out {
        // Say so rather than pretending the workspace is clean: something is
        // still forking faster than the passes can catch it.
        crate::oplog!(
            "zoder",
            "[zoder] WARNING: stopped after {MAX_REAP_PASSES} reap passes with candidates \
             still appearing; the agent may still be forking new processes"
        );
    }
    outcome
}

fn entry(target: &Candidate, signal: ReapSignal) -> Reaped {
    Reaped {
        pid: target.pid,
        comm: target.comm.clone(),
        cwd: target.cwd.clone(),
        signal,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Identity {
    /// The process we selected is still the process at this pid.
    Same,
    /// It exited (nothing to signal) or the pid was recycled onto another
    /// process, which is NOT ours to kill.
    Recycled,
}

/// Re-check, immediately before signalling, that the pid still belongs to the
/// process the scan selected. `starttime` is the identity: no process can
/// inherit another one's start time, so a mismatch means the pid was reused
/// and the new tenant must not be signalled on the old one's behalf.
fn confirm_identity(target: &Candidate, uid: u32) -> Identity {
    match read_stat(target.pid) {
        Some(stat) if stat.start_ticks == target.start_ticks => {
            if stat.state == "Z" || stat.state == "X" || proc_uid(target.pid) != Some(uid) {
                Identity::Recycled
            } else {
                Identity::Same
            }
        }
        // No stat at all: it exited. Signalling a pid that may since have been
        // recycled is exactly the mistake this check exists to prevent.
        _ => Identity::Recycled,
    }
}

#[cfg(target_os = "linux")]
fn current_uid() -> u32 {
    unsafe { libc::getuid() }
}

#[cfg(not(target_os = "linux"))]
fn current_uid() -> u32 {
    0
}

/// SIGTERM/SIGINT while a loop is running: cancel the session, reap, exit.
/// Without this the signal kills zoder outright — no cancel, no reap, and the
/// agent's children are reparented to init (ppid 1) exactly as in that
/// incident.
#[cfg(not(unix))]
fn install_signal_handler(_plan: ReapPlan) {}

/// Completion signals shared between the reaper's SIGTERM/SIGINT handler and
/// the runtime watchdog's SIGTERM observer. They hand off in both directions so
/// the diagnostic dump is always written before the process exits, without a
/// fire-and-forget notify racing `std::process::exit`:
///
/// * the reaper runs its cleanup, then publishes the exit code and fires
///   `REAPER_CLEANUP_DONE`;
/// * the watchdog emits its dump, then fires `WATCHDOG_DUMP_DONE`;
/// * the reaper waits (bounded) for `WATCHDOG_DUMP_DONE` before `exit`, so the
///   watchdog's diagnostic cannot be lost to a fast reaper exit;
/// * if no reaper handler is installed, the watchdog's own bounded wait on
///   `REAPER_CLEANUP_DONE` times out and it exits itself with the agreed code.
static REAPER_CLEANUP_DONE: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// Dump-complete state that survives notification ordering. `Notify::notify_waiters`
/// stores no permit: on SIGTERM the watchdog dumps fast and the reaper cleans up
/// slowly, so a `notify_waiters` fired before the reaper registers its waiter is
/// lost and the reaper waits the full timeout for nothing. The `AtomicBool` below
/// is checked after registering (and before), and `notify_one` stores one permit,
/// so both orderings — signal before wait, wait before signal — complete promptly.
static WATCHDOG_DUMP_DONE: tokio::sync::Notify = tokio::sync::Notify::const_new();
static WATCHDOG_DUMP_DONE_FLAG: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
/// A watchdog dump for a signal is in flight: set before the dump starts, cleared
/// once it is published. The reaper handler only waits for the dump when this is
/// set, so a plain SIGTERM with no runtime watchdog never pays the timeout.
///
/// It is also set as soon as an ENABLED watchdog is installed
/// ([`note_watchdog_installed`]): the handler can reach its wait before the
/// watchdog's own signal task has run, and the dump would be lost if a plain
/// SIGTERM saw no dump owed yet. A command with no watchdog (the default) never
/// sets it, so that SIGTERM path still never waits.
static WATCHDOG_DUMP_PENDING: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
/// An enabled watchdog exists for this process for the rest of its life, so the
/// reaper handler must wait (bounded) for its dump on a signal even before the
/// watchdog's signal task has run. Set once at install; never cleared.
static WATCHDOG_ENABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The exit code the reaper's handler decided for the observed signal, if any.
/// Published before `REAPER_CLEANUP_DONE` fires so a watcher reads a coherent
/// code.
static SIGNAL_EXIT_CODE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

/// Wait until the reaper's signal handler has finished its cleanup, bounded by
/// `timeout`. Returns true when the cleanup completed, false on timeout (which
/// also covers "no reaper handler is installed"). The caller must still act on
/// the result: a teardown that never finishes cannot keep the process alive.
pub(crate) async fn wait_for_signal_teardown(timeout: std::time::Duration) -> bool {
    tokio::time::timeout(timeout, REAPER_CLEANUP_DONE.notified())
        .await
        .is_ok()
}

/// The exit code the reaper's signal handler decided, if it ran. Zero means the
/// handler has not published a code yet.
pub(crate) fn signal_exit_code() -> Option<i32> {
    let code = SIGNAL_EXIT_CODE.load(std::sync::atomic::Ordering::Acquire);
    (code != 0).then_some(code)
}

/// The watchdog is about to write a diagnostic dump for `SIGTERM`. Set before
/// the dump starts, so the reaper's handler knows a dump is actually pending and
/// only then waits for it.
pub(crate) fn begin_watchdog_dump() {
    WATCHDOG_DUMP_PENDING.store(true, std::sync::atomic::Ordering::Release);
}

/// Whether a watchdog dump for a signal is still in flight. Asserted by the
/// tests that pin the owed/announced transitions.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn watchdog_dump_pending() -> bool {
    WATCHDOG_DUMP_PENDING.load(std::sync::atomic::Ordering::Acquire)
}

/// An enabled runtime watchdog is being installed. Mark the dump owed from the
/// start, so a SIGTERM that reaches the reaper handler before the watchdog's own
/// signal task has run still waits (bounded) for the dump instead of exiting
/// first and losing it.
pub(crate) fn note_watchdog_installed() {
    WATCHDOG_ENABLED.store(true, std::sync::atomic::Ordering::Release);
    WATCHDOG_DUMP_PENDING.store(true, std::sync::atomic::Ordering::Release);
}

/// Whether an enabled watchdog was installed. The reaper handler reads this
/// through [`watchdog_dump_owed`]; asserted directly by the tests.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn watchdog_enabled() -> bool {
    WATCHDOG_ENABLED.load(std::sync::atomic::Ordering::Acquire)
}

/// The command finished normally, so no diagnostic is owed any more. Called on
/// the normal-return path, where the watchdog never fired.
pub(crate) fn clear_watchdog_dump_owed() {
    WATCHDOG_DUMP_PENDING.store(false, std::sync::atomic::Ordering::Release);
}

/// Whether the reaper handler must wait (bounded) for a watchdog dump: an
/// enabled watchdog exists and its dump has not been announced yet.
pub(crate) fn watchdog_dump_owed() -> bool {
    WATCHDOG_ENABLED.load(std::sync::atomic::Ordering::Acquire)
        && WATCHDOG_DUMP_PENDING.load(std::sync::atomic::Ordering::Acquire)
}

/// The watchdog announces it has written its diagnostic dump. The reaper waits
/// on this (bounded) before exiting so the dump can never be truncated.
///
/// The flag is set BEFORE the notify and checked by the waiter before it parks,
/// so the announcement is not lost whichever side runs first; `notify_one` also
/// stores one permit for a waiter that has not registered yet.
pub(crate) fn notify_watchdog_dumped() {
    WATCHDOG_DUMP_DONE_FLAG.store(true, std::sync::atomic::Ordering::Release);
    WATCHDOG_DUMP_PENDING.store(false, std::sync::atomic::Ordering::Release);
    WATCHDOG_DUMP_DONE.notify_one();
}

/// Wait (bounded) for the watchdog to announce its dump. Called by the reaper
/// handler after its cleanup and before `exit`. Returns promptly when the dump
/// was already announced (either ordering), so a fast watchdog never costs the
/// reaper the whole timeout.
async fn wait_for_watchdog_dump(timeout: std::time::Duration) {
    use std::sync::atomic::Ordering;
    if WATCHDOG_DUMP_DONE_FLAG.load(Ordering::Acquire) {
        return;
    }
    // Register the waiter BEFORE the second check: a notify that lands between
    // the check and the `.await` is held as a permit (`notify_one`), so the wait
    // still returns immediately. If the dump completed just now, the flag
    // short-circuits the wait instead.
    let notified = WATCHDOG_DUMP_DONE.notified();
    if WATCHDOG_DUMP_DONE_FLAG.load(Ordering::Acquire) {
        return;
    }
    let _ = tokio::time::timeout(timeout, notified).await;
}

#[cfg(unix)]
fn install_signal_handler(plan: ReapPlan) {
    use std::sync::Arc;
    use tokio::signal::unix::{signal, SignalKind};
    let plan = Arc::new(plan);
    if tokio::runtime::Handle::try_current().is_err() {
        return;
    }
    // Exactly one handler per process. Two armed guards would otherwise leave
    // two tasks racing on the same signal, and the second `std::process::exit`
    // would truncate the first one's teardown. A zoder process runs one
    // loop/rescue, so the first armed scope owns the signal path.
    static INSTALLED: std::sync::OnceLock<()> = std::sync::OnceLock::new();
    if INSTALLED.set(()).is_err() {
        return;
    }
    // Register the streams HERE, not inside the spawned task: a task that has
    // not been polled yet has not installed the handler, and a SIGTERM landing
    // in that window would take the default disposition — die immediately, no
    // cancel, no reap, children reparented to init. That window is exactly the
    // failure this change exists to close.
    // A half-installed handler is worse than none: once tokio has claimed a
    // signal, the default disposition is gone, so returning early would leave
    // SIGTERM swallowed with nothing behind it. Whatever registers gets a
    // task.
    let term = match signal(SignalKind::terminate()) {
        Ok(s) => Some(s),
        Err(e) => {
            crate::oplog!(
                "zoder",
                "[zoder] SIGTERM handler unavailable ({e}); a signalled run will not reap"
            );
            None
        }
    };
    let intr = match signal(SignalKind::interrupt()) {
        Ok(s) => Some(s),
        Err(e) => {
            crate::oplog!(
                "zoder",
                "[zoder] SIGINT handler unavailable ({e}); Ctrl-C will not reap"
            );
            None
        }
    };
    if term.is_none() && intr.is_none() {
        crate::oplog!(
            "zoder",
            "[zoder] no signal handler could be installed; reaping is signal-blind"
        );
        return;
    }
    tokio::spawn(async move {
        let (name, code) = match (term, intr) {
            (Some(mut term), Some(mut intr)) => {
                tokio::select! {
                    _ = term.recv() => ("SIGTERM", 143),
                    _ = intr.recv() => ("SIGINT", 130),
                }
            }
            (Some(mut term), None) => {
                term.recv().await;
                ("SIGTERM", 143)
            }
            (None, Some(mut intr)) => {
                intr.recv().await;
                ("SIGINT", 130)
            }
            (None, None) => return,
        };
        crate::oplog!(
            "zoder",
            "[zoder] {name} received: cancelling the agent session and reaping \
             workspace processes before exit"
        );
        // Same teardown as every other exit path, with the shorter budgets a
        // signalled run can afford, derived from the same budget source as the
        // exit path so a profile change reaches every path together. One cancel
        // followed by one scan is not a teardown: the engine can mint a session
        // while the reap is running.
        cancel_recorded_sessions(
            &crate::engine_socket_path(),
            signal_cancel_budget_for(deployment_for_reap()),
        )
        .await;
        teardown_rounds(&plan, SIGNAL_REAP_GRACE, &crate::engine_socket_path());
        close_recorded_sessions(&crate::engine_socket_path(), SIGNAL_CLOSE_BUDGET).await;
        // Publish the decided code, then hand off in both directions: the
        // watchdog observer writes its diagnostic dump, and we wait (bounded)
        // for it before exiting so the dump is never truncated. This is a
        // deterministic hand-off, not a fire-and-forget notify racing `exit`.
        SIGNAL_EXIT_CODE.store(code, std::sync::atomic::Ordering::Release);
        REAPER_CLEANUP_DONE.notify_waiters();
        // Only wait when a runtime watchdog actually has a dump owed for this
        // signal. With no watchdog installed (the default, and every command
        // that never selects one) nothing marks it owed, so a plain SIGTERM is
        // not delayed by the hand-off timeout. An enabled watchdog marks the
        // dump owed at install, so a handler that runs before the watchdog's
        // own signal task still waits here instead of exiting first.
        if watchdog_dump_owed() {
            wait_for_watchdog_dump(std::time::Duration::from_secs(5)).await;
        }
        std::process::exit(code);
    });
}

// ---------------------------------------------------------------------------
// /proc access. Linux only; everything above is a no-op elsewhere.
// ---------------------------------------------------------------------------

struct ProcStat {
    state: String,
    comm: String,
    ppid: u32,
    start_ticks: u64,
}

/// Parse `/proc/<pid>/stat`. Field 2 (`comm`) is parenthesized and may itself
/// contain spaces AND parentheses, so the closing paren cannot be found with
/// `rfind(')')`: a process named `foo)bar` would end the parse early. The
/// closing paren is the first one followed by the state field — a single
/// letter from `/proc`'s state set followed by whitespace.
/// Parse `/proc/<pid>/stat`. Field 2 (`comm`) is parenthesized and may contain
/// spaces AND parentheses, so the closing paren has to be found without
/// assuming a well-behaved command name:
///
/// * the LAST `)` followed by the state field wins. That is correct when comm
///   itself contains `)` (`42 (worker) R) S 7 ...` — the embedded `)` is
///   followed by `) S`, which is not a state field, and the real close is the
///   final candidate.
/// * the FIRST such `)` is the fallback, for the other direction: a kernel that
///   renders `wchan` symbolically puts a paren later in the line.
/// * a candidate must have the state field (one letter from /proc's state set)
///   followed by whitespace AND enough remaining fields to reach `starttime`.
fn parse_stat(raw: &str) -> Option<ProcStat> {
    let open = raw.find('(')?;
    let after_open = raw.get(open + 1..)?;
    let close = after_open
        .char_indices()
        .rev()
        .find(|(i, c)| *c == ')' && valid_stat_tail(&after_open[i + 1..]))
        .map(|(i, _)| i)?;
    let comm = after_open.get(..close)?.to_string();
    // The kernel caps a command name at TASK_COMM_LEN (16 bytes including the
    // NUL), i.e. 15 visible characters. That bound is what makes the backward
    // search safe: a comm could only fool it by containing `) S ` plus twenty
    // numeric fields, which cannot fit. A longer "comm" means the line is not
    // a stat line at all.
    if comm.len() > TASK_COMM_LEN - 1 {
        return None;
    }
    let rest = after_open.get(close + 1..)?;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    // `fields[0]` is stat field 3 (state), so stat field N is `fields[N - 3]`.
    let state = fields.first()?.to_string();
    let ppid = fields.get(1)?.parse().ok()?;
    let start_ticks = fields.get(19)?.parse().ok()?;
    Some(ProcStat {
        state,
        comm,
        ppid,
        start_ticks,
    })
}

/// Does the text after a candidate `)` start a plausible stat tail?
fn valid_stat_tail(tail: &str) -> bool {
    const STATES: &str = "RSDZTtWXxKPI";
    let tail = tail.trim_start();
    let mut chars = tail.chars();
    let Some(state) = chars.next() else {
        return false;
    };
    STATES.contains(state)
        && chars.as_str().starts_with(' ')
        && tail.split_whitespace().count() >= 20
}

#[cfg(target_os = "linux")]
fn read_stat(pid: u32) -> Option<ProcStat> {
    let raw = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_stat(&raw)
}

/// Real uid of `pid`, from `/proc/<pid>/status`. Compared against `getuid()`
/// so we never touch another user's processes — including root's.
#[cfg(target_os = "linux")]
fn proc_uid(pid: u32) -> Option<u32> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    for line in status.lines() {
        let Some(rest) = line.strip_prefix("Uid:") else {
            continue;
        };
        return rest.split_whitespace().next()?.parse().ok();
    }
    None
}

/// Our own pid and every ancestor, up to pid 1. A reaper that cannot exclude
/// itself is a foot-gun: `/proc/<self>/cwd` is the workspace.
#[cfg(target_os = "linux")]
fn protected_pids() -> HashSet<u32> {
    let mut protected = HashSet::new();
    let mut cursor = std::process::id();
    loop {
        if cursor <= 1 || !protected.insert(cursor) {
            break;
        }
        let Some(stat) = read_stat(cursor) else {
            break;
        };
        if stat.ppid == cursor {
            break;
        }
        cursor = stat.ppid;
    }
    protected
}

/// The boot-relative clock-tick instant of "now". `/proc/uptime` is seconds
/// since boot and `USER_HZ` ticks per second, so this is the same clock as
/// `/proc/<pid>/stat`'s `starttime` and the two compare directly — no boot
/// time, no wall clock, nothing to drift.
#[cfg(target_os = "linux")]
fn boot_ticks() -> Option<u64> {
    let uptime: f64 = std::fs::read_to_string("/proc/uptime")
        .ok()?
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if hz <= 0 {
        return None;
    }
    let ticks = uptime * hz as f64;
    if ticks <= 0.0 {
        return None;
    }
    Some(ticks as u64)
}

/// Every live process right now, as pid -> `starttime`. Read once per run.
#[cfg(target_os = "linux")]
fn live_pids() -> HashMap<u32, u64> {
    let mut pids = HashMap::new();
    if let Ok(entries) = std::fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<u32>().ok())
            else {
                continue;
            };
            if pid <= 1 {
                continue;
            }
            if let Some(stat) = read_stat(pid) {
                pids.insert(pid, stat.start_ticks);
            }
        }
    }
    pids
}

#[cfg(not(target_os = "linux"))]
fn live_pids() -> HashMap<u32, u64> {
    HashMap::new()
}

/// Every process the loop may kill. Ordered by pid so the log is stable.
#[cfg(target_os = "linux")]
fn scan(plan: &ReapPlan) -> Vec<Candidate> {
    let uid = current_uid();
    let protected = protected_pids();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut found: Vec<Candidate> = Vec::new();
    // Resolved once per scan, not once per pid: the pid file is a single read
    // for the whole table, and only when something could actually match.
    let mut recorded_daemon = None;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Ok(pid) = name.parse::<u32>() else {
            continue;
        };
        // pid 1 is init; `protected` covers zoder itself and its ancestors.
        if pid <= 1 || protected.contains(&pid) {
            continue;
        }
        // The shared zeroclaw daemon is not this run's to kill, however it
        // came to match the rules below: it serves every zoder on the host.
        // Checked by identity only (spawned pid, recorded pid, executable).
        if let Some(exemption) = daemon_exemption(
            pid,
            &mut recorded_daemon,
            &plan.daemon_pid_file,
            plan.daemon_binary.as_deref(),
        ) {
            report_spared_daemon(pid, exemption);
            continue;
        }
        let Some(stat) = read_stat(pid) else {
            continue;
        };
        // A zombie is already dead and only holds a pid slot until its parent
        // reaps it. Signalling one does nothing.
        if stat.state == "Z" || stat.state == "X" {
            continue;
        }
        // Started before the loop did: not ours to kill, however it got a cwd
        // inside the workspace. Both checks are needed, and neither alone is
        // exact: `starttime` is truncated to USER_HZ (so a process started a
        // few ms before the run can share the boundary tick), and the pid
        // snapshot is taken once (so a pid recycled onto a fresh process after
        // the snapshot is caught by the tick test).
        // The snapshot only speaks for processes that were ALREADY OLD when
        // the boundary was read. A process the snapshot caught after that read
        // belongs to this run and stays eligible.
        //
        // The boundary tick itself is the ambiguous case: `starttime` has
        // 10 ms granularity, so a process that started microseconds before the
        // run and one that started microseconds after it share a tick. The tie
        // breaks toward INCLUSION, because the failure mode being fixed is a
        // leak nobody will ever clean up, while the cost of the other side is
        // one same-uid process in this workspace that started within 10 ms of
        // the run - which, in practice, is an agent child anyway.
        let same_process_as_at_scope_open = plan
            .preexisting
            .get(&pid)
            .is_some_and(|seen| *seen == stat.start_ticks && *seen < plan.started_ticks);
        if stat.start_ticks < plan.started_ticks || same_process_as_at_scope_open {
            continue;
        }
        if proc_uid(pid) != Some(uid) {
            continue;
        }
        // An unreadable cwd means we cannot prove it is ours. Never guess.
        let Ok(cwd) = std::fs::read_link(format!("/proc/{pid}/cwd")) else {
            continue;
        };
        let cwd = strip_deleted_suffix(&cwd);
        if !plan.owns_cwd(&cwd) {
            continue;
        }
        found.push(Candidate {
            pid,
            comm: stat.comm,
            cwd,
            start_ticks: stat.start_ticks,
        });
    }
    found.sort_by_key(|c| c.pid);
    found
}

/// A deleted directory shows up as `/path/to/dir (deleted)` in
/// `/proc/<pid>/cwd`; strip the suffix so the path still compares as itself.
#[cfg(target_os = "linux")]
fn strip_deleted_suffix(path: &Path) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path.to_path_buf();
    };
    match text.strip_suffix(" (deleted)") {
        Some(stripped) => PathBuf::from(stripped),
        None => path.to_path_buf(),
    }
}

/// `/proc/<pid>/exe`, with the "(deleted)" suffix a replaced binary leaves
/// behind stripped — an install that swaps the file out from under a running
/// daemon must not stop that daemon from being recognised.
///
/// An unreadable link (a process that dropped `dumpable`, a pid mid-exit)
/// reads as "no executable", which is the safe answer here only because the
/// other two arms still apply.
#[cfg(target_os = "linux")]
fn process_executable(pid: u32) -> Option<PathBuf> {
    let raw = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    Some(strip_deleted_suffix(&raw))
}

#[cfg(not(target_os = "linux"))]
fn process_executable(_pid: u32) -> Option<PathBuf> {
    None
}

/// Alive means "can still run": a missing pid, or one in Z/X state, is dead.
/// `kill(pid, 0)` says a zombie is alive, which would make every reap burn
/// the full grace waiting for a reap that may never come.
#[cfg(target_os = "linux")]
fn alive(pid: u32) -> bool {
    match read_stat(pid) {
        Some(stat) => stat.state != "Z" && stat.state != "X",
        None => false,
    }
}

#[cfg(target_os = "linux")]
fn libc_sigterm() -> i32 {
    libc::SIGTERM
}

#[cfg(target_os = "linux")]
fn libc_sigkill() -> i32 {
    libc::SIGKILL
}

/// Send `sig` to `pid` only if that pid is STILL the process with `expected`
/// start time, and report whether anything was sent.
///
/// A pid is not a process identity: between reading a record and signalling it
/// the target can exit and the kernel can reuse the number. Comparing the start
/// time immediately before the `kill(2)` closes that window to the syscall, so
/// a recycled pid is never signalled.
///
/// Returns `false` when the process is gone or was replaced — in both cases
/// there is nothing of ours left to signal.
#[cfg(target_os = "linux")]
fn send_if_identity(pid: u32, expected: Option<u64>, send: impl FnOnce(u32)) -> bool {
    let Some(expected) = expected else {
        return false;
    };
    if live_start_ticks(pid) != Some(expected) {
        return false;
    }
    send(pid);
    true
}

/// Send `sig` to `pid` only if that pid is STILL the process with `expected`
/// start time, and report whether anything was sent.
///
/// A pid is not a process identity: between reading a record and signalling it
/// the target can exit and the kernel can reuse the number. Comparing the start
/// time immediately before the `kill(2)` closes that window to the syscall, so
/// a recycled pid is never signalled.
///
/// Returns `false` when the process is gone or was replaced — in both cases
/// there is nothing of ours left to signal.
#[cfg(target_os = "linux")]
pub(crate) fn signal_if_same_process(pid: u32, expected: Option<u64>, sig: i32) -> bool {
    send_if_identity(pid, expected, |pid| unsafe {
        libc::kill(pid as libc::pid_t, sig);
    })
}

#[cfg(target_os = "linux")]
fn signal(pid: u32, sig: i32) {
    // Exact pid, always. There is no `pkill`/`pgrep` fallback anywhere here:
    // a name pattern would match processes this loop never started.
    unsafe {
        libc::kill(pid as libc::pid_t, sig);
    }
}

// --------------------------------------------------------------------------
// Non-Linux: no /proc, so nothing is ever selected and `reap` finds no
// candidates. The module still has to COMPILE there — every helper the shared
// code path calls needs an arm, or the crate breaks the moment someone builds
// zoder on a mac. `confirm_identity` returning `Recycled` is the safe answer:
// with no candidates there is nothing to signal anyway.
// --------------------------------------------------------------------------

#[cfg(not(target_os = "linux"))]
fn read_stat(_pid: u32) -> Option<ProcStat> {
    None
}

#[cfg(not(target_os = "linux"))]
fn proc_uid(_pid: u32) -> Option<u32> {
    None
}

#[cfg(not(target_os = "linux"))]
fn boot_ticks() -> Option<u64> {
    None
}

#[cfg(not(target_os = "linux"))]
fn scan(_plan: &ReapPlan) -> Vec<Candidate> {
    Vec::new()
}

#[cfg(not(target_os = "linux"))]
fn alive(_pid: u32) -> bool {
    false
}

#[cfg(not(target_os = "linux"))]
fn libc_sigterm() -> i32 {
    0
}

#[cfg(not(target_os = "linux"))]
fn libc_sigkill() -> i32 {
    0
}

#[cfg(not(target_os = "linux"))]
fn signal(_pid: u32, _sig: i32) {}

/// No `/proc`, so no start time to compare: nothing is ever signalled here.
/// With no identity check to satisfy, it is always `false` regardless of the
/// requested pid, expected ticks, or signal number.
#[cfg(not(target_os = "linux"))]
pub(crate) fn signal_if_same_process(_pid: u32, _expected: Option<u64>, _sig: i32) -> bool {
    false
}

/// Check the recorded identity before signalling, without performing the
/// `kill` itself: refuses any signal when `live_start_ticks` cannot confirm
/// the expected start time. Used by the non-Linux test module to exercise
/// the same refusal logic the production `signal_if_same_process` applies.
#[cfg(all(test, not(target_os = "linux")))]
fn signal_if_same_process_without_kill(pid: u32, expected: Option<u64>) -> bool {
    let Some(expected_ticks) = expected else {
        return false;
    };
    if live_start_ticks(pid) != Some(expected_ticks) {
        return false;
    }
    true
}

#[cfg(all(test, not(target_os = "linux")))]
mod non_linux {
    use super::*;

    #[test]
    fn the_wrapper_is_always_false_without_proc() {
        assert!(!signal_if_same_process(7, Some(1234), 0));
        assert!(!signal_if_same_process(7, None, 0));
        assert!(!signal_if_same_process(7, Some(42), 15));
    }

    #[test]
    fn identity_guard_refuses_everything_without_proc() {
        assert!(!signal_if_same_process_without_kill(7, Some(1234)));
        assert!(!signal_if_same_process_without_kill(7, None));
        assert_eq!(live_start_ticks(7), None);
    }
}

// ---------------------------------------------------------------------------
// Regression tests: the 2026-10-21 shared-host orphan incident.
// All Linux-only: they read /proc and spawn real processes.
// ---------------------------------------------------------------------------

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::process::Command;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;

    /// These tests spawn real processes under real roots, and `cargo test`
    /// runs a crate's tests in parallel threads inside ONE process: without
    /// this lock one test's reap scope would select another test's fixture.
    static REAP_TEST_LOCK: Mutex<()> = Mutex::new(());

    /// Holds [`REAP_TEST_LOCK`] and owns the reaper's process-global session
    /// registries for one reaper test: they are cleared when the lock is taken
    /// and again when the guard drops (including on panic, before the lock is
    /// released). A reaper test therefore never starts from a session an
    /// EARLIER test left behind, which is what made the teardown tests
    /// order-dependent under `--shuffle`. This serializes reaper-module tests
    /// only: a test in another module that drives a session through the
    /// installed session observer does not take this lock, so a session it
    /// notes WHILE a reaper test runs is not excluded.
    pub(super) struct ReapTestGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl Drop for ReapTestGuard {
        fn drop(&mut self) {
            reset_reaper_globals();
        }
    }

    pub(super) fn reap_test_lock() -> ReapTestGuard {
        let lock = REAP_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_reaper_globals();
        ReapTestGuard { _lock: lock }
    }

    /// Clear every session registry and the attempt counter. Only call with
    /// [`REAP_TEST_LOCK`] held (via [`reap_test_lock`]).
    fn reset_reaper_globals() {
        SESSIONS.lock().unwrap_or_else(|e| e.into_inner()).clear();
        CANCELLED.lock().unwrap_or_else(|e| e.into_inner()).clear();
        UNREACHABLE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        UNIDENTIFIED_DAEMON
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        SETTLED.lock().unwrap_or_else(|e| e.into_inner()).clear();
        CLOSED.lock().unwrap_or_else(|e| e.into_inner()).clear();
        ATTEMPT_COUNTER.store(0, std::sync::atomic::Ordering::SeqCst);
    }

    /// Clear the watchdog hand-off state. The module below (the fault harness,
    /// a sibling of this one) holds these states for its own tests, so they are
    /// reset for every reaper test rather than only in the watchdog tests.
    ///
    /// Async, and drained on the CALLER's runtime: building a fresh runtime
    /// here and `block_on`-ing the drain panicked with "Cannot start a runtime
    /// from within a runtime" whenever the caller was itself a `#[tokio::test]`
    /// (which every call site is). `notified()` with a zero timeout polls for
    /// the permit once and drops it, so a stale `notify_one` permit from a
    /// previous test cannot release the next test's wait.
    async fn reset_watchdog_dump_state() {
        WATCHDOG_DUMP_DONE_FLAG.store(false, Ordering::Release);
        WATCHDOG_DUMP_PENDING.store(false, Ordering::Release);
        WATCHDOG_ENABLED.store(false, Ordering::Release);
        // `Notify::notify_one` keeps one permit for a waiter that has not
        // registered yet. Clearing only the flag would let the NEXT test's wait
        // return on that stale permit even if its dumper never notifies, so
        // drain it: `notified()` with a zero timeout polls for the permit once
        // and drops it.
        let _ = tokio::time::timeout(Duration::from_millis(0), WATCHDOG_DUMP_DONE.notified()).await;
    }

    #[test]
    fn fleet_cancel_budget_is_the_unchanged_constant_and_standalone_is_longer() {
        use zoder_core::config::DeploymentMode;
        assert_eq!(cancel_budget_for(DeploymentMode::Fleet), REAP_CANCEL_BUDGET);
        assert!(
            cancel_budget_for(DeploymentMode::Standalone) > REAP_CANCEL_BUDGET,
            "a standalone host gets a longer cancel settle window"
        );
    }

    /// The profile numbers are expressed against the old 750 ms phase budget,
    /// so the standalone window is the settled per-session window PLUS the
    /// profile's surplus (1500 - 750 = 750 ms) = 5.75 s. Pinned exactly: a
    /// `max()` of the two would collapse standalone onto the fleet window and
    /// lose the documented "standalone can afford longer" ordering.
    #[test]
    fn standalone_cancel_budget_is_the_fleet_window_plus_the_profile_surplus() {
        use zoder_core::config::DeploymentMode;
        assert_eq!(
            cancel_budget_for(DeploymentMode::Standalone),
            zoder_core::CANCEL_SETTLE_BUDGET + Duration::from_millis(750)
        );
        assert_eq!(
            cancel_budget_for(DeploymentMode::Fleet),
            zoder_core::CANCEL_SETTLE_BUDGET,
            "the fleet window is the settle budget itself, not a derived value"
        );
    }

    /// Both paths derive from one budget source with one surplus rule: Fleet
    /// keeps its base window unchanged; Standalone adds the profile's surplus
    /// over the legacy 750 ms baseline (1500 - 750 = 750 ms) onto whatever base
    /// it starts from. Pinned per mode x base so neither path can drift.
    #[test]
    fn signal_and_exit_budgets_share_the_profile_surplus_rule() {
        use zoder_core::config::DeploymentMode;
        // Fleet: unchanged base window on both paths.
        assert_eq!(
            signal_cancel_budget_for(DeploymentMode::Fleet),
            SIGNAL_CANCEL_BUDGET
        );
        assert_eq!(cancel_budget_for(DeploymentMode::Fleet), REAP_CANCEL_BUDGET);
        // Standalone: base + 750 ms surplus on both paths.
        assert_eq!(
            signal_cancel_budget_for(DeploymentMode::Standalone),
            SIGNAL_CANCEL_BUDGET + Duration::from_millis(750)
        );
        assert_eq!(
            cancel_budget_for(DeploymentMode::Standalone),
            REAP_CANCEL_BUDGET + Duration::from_millis(750)
        );
    }

    struct Workspace {
        _dir: tempfile::TempDir,
        cd: PathBuf,
        tmp_root: PathBuf,
    }

    impl Workspace {
        fn new() -> Self {
            let dir = tempfile::tempdir().expect("tempdir");
            let cd = dir.path().join("workspace");
            let tmp_root = dir.path().join("scratch");
            let outside = dir.path().join("elsewhere");
            std::fs::create_dir_all(&cd).expect("workspace dir");
            std::fs::create_dir_all(&tmp_root).expect("scratch dir");
            std::fs::create_dir_all(&outside).expect("outside dir");
            Workspace {
                _dir: dir,
                cd,
                tmp_root,
            }
        }

        fn outside(&self) -> PathBuf {
            self._dir.path().join("elsewhere")
        }

        /// A daemon-pid file that does NOT exist, for plans whose tests are
        /// about something else. The developer's real `~/.zoder/data/
        /// daemon.pid` must never decide whether a fixture is a candidate.
        fn daemon_pid_file(&self) -> PathBuf {
            self._dir.path().join("absent-daemon.pid")
        }

        /// The tempdir root itself — where fixture binaries are installed. It
        /// is deliberately NOT a reap root, so a fixture executable parked
        /// here can never be mistaken for the workspace. It doubles as the
        /// fixture "install directory" the executable exemption trusts.
        fn root(&self) -> PathBuf {
            self._dir.path().to_path_buf()
        }

        /// The daemon binary the fixture installs, which the executable arm
        /// is pointed at. Pointing the plan at the tempdir copy keeps the
        /// test hermetic: nothing is written to, or read from, the
        /// developer's actual `~/.local/bin`.
        fn daemon_binary(&self) -> PathBuf {
            self.root().join("zeroclaw")
        }

        /// Open a guard whose daemon-identity inputs are fixtures rather than
        /// this machine's real `~/.zoder`.
        fn begin(&self) -> ReapGuard {
            ReapGuard::begin_with(
                &self.cd,
                &self.tmp_root,
                true,
                self.daemon_pid_file(),
                Some(self.daemon_binary()),
            )
        }
    }

    /// Install a REAL executable named `zeroclaw`.
    ///
    /// A symlink would not do: `/proc/<pid>/exe` resolves to the file the
    /// kernel actually executed, so a link called `zeroclaw` still reads as
    /// whatever it points at. Copying the binary is what makes the
    /// executable-identity arm see in a test exactly what it sees in
    /// production.
    ///
    /// The source is `/bin/sh` on purpose. `/bin/sleep` on some hosts is a
    /// symlink into a multi-call `coreutils` binary that dispatches on
    /// argv[0]: copied to `zeroclaw` it prints "unknown program" and exits,
    /// which is a fixture that dies on its own and tests nothing. `dash` runs
    /// the same whatever it is called.
    fn install_fake_zeroclaw(root: &Path, source: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let exe = root.join("zeroclaw");
        std::fs::copy(source, &exe).unwrap_or_else(|e| panic!("copy {source} to {exe:?}: {e}"));
        let mut perms = std::fs::metadata(&exe)
            .expect("stat the copy")
            .permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&exe, perms).expect("make the copy executable");
        exe
    }

    /// A shell body that backgrounds one long-lived child, records its pid, and
    /// then stays alive — so the "daemon" is still running (and still the
    /// parent of an agent leftover) when the reap does its scan.
    fn daemon_script(pidfile: &Path) -> String {
        format!("sleep 600 & echo $! > {}; wait", pidfile.display())
    }

    /// A daemon fixture that has NO child of its own inside the reap roots: the
    /// one helper it runs is moved to `helper_cwd` (outside `-C`) before it
    /// execs. That is what a shared daemon actually looks like — its own
    /// machinery lives outside the job workspace — and it keeps the fixture
    /// alive across the reap, so a test can assert the daemon SURVIVED rather
    /// than infer it from a selection list.
    fn neutral_daemon_script(pidfile: &Path, helper_cwd: &Path) -> String {
        format!(
            "( cd '{}' && exec sleep 600 ) & echo $! > {}; wait",
            helper_cwd.display(),
            pidfile.display()
        )
    }

    /// Spawn the daemon fixture with its cwd in `cwd`, and wait until the whole
    /// shape is up: the daemon running in `cwd`, its helper recorded, the
    /// helper out in `helper_cwd`. Returns (daemon, helper).
    #[cfg(target_os = "linux")]
    fn spawn_fake_daemon(
        exe: &Path,
        cwd: &Path,
        helper_cwd: &Path,
        pidfile: &Path,
    ) -> (std::process::Child, u32) {
        let daemon = Command::new(exe)
            .arg("-c")
            .arg(neutral_daemon_script(pidfile, helper_cwd))
            .current_dir(cwd)
            .spawn()
            .expect("spawn the fake daemon");
        let daemon_pid = daemon.id();
        let helper = read_pidfile(pidfile);
        wait_until(
            || {
                alive(daemon_pid)
                    && alive(helper)
                    && proc_cwd(helper).as_deref() == Some(helper_cwd)
            },
            "the fake daemon and its out-of-scope helper to settle",
        );
        (daemon, helper)
    }

    fn read_pidfile(path: &Path) -> u32 {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(raw) = std::fs::read_to_string(path) {
                if let Ok(pid) = raw.trim().parse::<u32>() {
                    return pid;
                }
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {} to name a pid",
                path.display()
            );
            std::thread::sleep(POLL);
        }
    }

    /// Spawn a long-lived child with its cwd inside `cwd` and return its pid.
    /// The caller owns it and must `kill_exact` it unless the reaper took it.
    // The fixtures are deliberately NOT waited on: a reaped child stays a
    // zombie until its parent reaps it, and this test process is about to
    // exit. Waiting here would race the reaper for the very process the test
    // is trying to observe.
    #[allow(clippy::zombie_processes)]
    fn spawn_sleeper(cwd: &Path) -> u32 {
        let child = Command::new("/bin/sleep")
            .arg("600")
            .current_dir(cwd)
            .spawn()
            .expect("spawn sleep fixture");
        child.id()
    }

    /// A process that refuses to die politely: the reaper must escalate.
    #[allow(clippy::zombie_processes)]
    fn spawn_sigterm_ignoring(cwd: &Path) -> u32 {
        let child = Command::new("/bin/sh")
            .arg("-c")
            .arg("trap '' TERM; exec sleep 600")
            .current_dir(cwd)
            .spawn()
            .expect("spawn SIGTERM-ignoring fixture");
        child.id()
    }

    fn wait_until<F: FnMut() -> bool>(mut cond: F, what: &str) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if cond() {
                return;
            }
            std::thread::sleep(POLL);
        }
        panic!("timed out waiting for {what}");
    }

    /// `/proc/<pid>/cwd`, the way the reaper and the incident both see it.
    #[cfg(target_os = "linux")]
    fn proc_cwd(pid: u32) -> Option<PathBuf> {
        std::fs::read_link(format!("/proc/{pid}/cwd"))
            .ok()
            .map(|cwd| strip_deleted_suffix(&cwd))
    }

    /// Kill a fixture this test created, by exact pid. Never by name.
    fn kill_exact(pid: u32) {
        signal(pid, libc_sigkill());
        let deadline = Instant::now() + KILL_WAIT;
        while alive(pid) && Instant::now() < deadline {
            std::thread::sleep(POLL);
        }
    }

    /// The incident, end to end: a "fake agent" starts a detached child in the
    /// `-C` workspace and exits, so the child is orphaned (reparented away
    /// from the run) exactly like the 368 `yes` generators left on a shared host. It must
    /// be SELECTED while it is still running (i.e. nothing else would have
    /// killed it) and GONE once the loop's reap scope closes.
    #[test]
    fn fake_agent_detached_child_in_cd_is_reaped_and_would_otherwise_leak() {
        let _lock = reap_test_lock();
        let ws = Workspace::new();
        let mut guard = ws.begin();
        assert!(guard.armed(), "Linux plan should be armed");

        // The fake agent: spawn a detached child in the workspace, record it,
        // then exit — leaving the child orphaned.
        let pidfile = ws.cd.join("agent-child.pid");
        let script = format!("sleep 600 & echo $! > {}; exit 0", pidfile.display());
        let status = Command::new("/bin/sh")
            .arg("-c")
            .arg(&script)
            .current_dir(&ws.cd)
            .status()
            .expect("run fake agent");
        assert!(status.success(), "fake agent should exit cleanly");

        let raw = std::fs::read_to_string(&pidfile).expect("fake agent wrote its child pid");
        let orphan: u32 = raw.trim().parse().expect("pid file holds a pid");
        wait_until(|| alive(orphan), "the orphaned child to be running");
        let Some(stat) = read_stat(orphan) else {
            kill_exact(orphan);
            panic!("orphan {orphan} disappeared");
        };
        assert_ne!(
            stat.ppid,
            std::process::id(),
            "fixture is meant to be orphaned, not a direct child of the test"
        );

        let plan = guard.plan.clone().expect("armed guard has a plan");
        let selected: Vec<u32> = scan(&plan).iter().map(|c| c.pid).collect();
        assert!(
            selected.contains(&orphan),
            "the leaked child must be selectable while it still runs (before the fix \
             nothing killed it and it survived the loop)"
        );

        guard.finish();

        assert!(
            !alive(orphan),
            "reap must SIGTERM/SIGKILL the orphaned child by exact pid"
        );
        assert!(
            !scan(&plan).iter().any(|c| c.pid == orphan),
            "the reaped pid must leave the candidate set"
        );
    }

    /// A process whose cwd is outside the loop's roots is never ours, however
    /// it got there: another agent's session, an editor, a shell on this host.
    #[test]
    fn process_outside_the_cd_is_never_touched() {
        let _lock = reap_test_lock();
        let ws = Workspace::new();
        let mut guard = ws.begin();
        let outsider = spawn_sleeper(&ws.outside());
        wait_until(|| alive(outsider), "the outsider fixture to be running");

        let plan = guard.plan.clone().expect("armed guard has a plan");
        assert!(
            !scan(&plan).iter().any(|c| c.pid == outsider),
            "a cwd outside the -C dir and the temp root must not be selected"
        );
        guard.finish();
        assert!(alive(outsider), "an outside process must survive the reap");

        kill_exact(outsider);
    }

    /// A process that started before the loop did is not the loop's to kill,
    /// even with its cwd inside the workspace.
    #[test]
    fn process_started_before_the_loop_is_never_touched() {
        let _lock = reap_test_lock();
        let ws = Workspace::new();
        let predates = spawn_sleeper(&ws.cd);
        wait_until(|| alive(predates), "the pre-loop fixture to be running");
        // `starttime` has USER_HZ granularity (10 ms); clear it so the
        // boundary cannot be mistaken for "started after".
        std::thread::sleep(Duration::from_millis(150));

        let mut guard = ws.begin();
        let plan = guard.plan.clone().expect("armed guard has a plan");
        assert!(
            !scan(&plan).iter().any(|c| c.pid == predates),
            "a process that predates the loop must not be selected"
        );
        guard.finish();
        assert!(
            alive(predates),
            "a pre-loop process must survive the reap even with its cwd in -C"
        );

        kill_exact(predates);
    }

    /// The run's OWN scratch directory under the temp root is in scope: an
    /// agent that scatters work into zoder's scratch area leaves processes
    /// there too.
    #[test]
    fn process_in_this_runs_scratch_dir_is_reaped() {
        let _lock = reap_test_lock();
        let ws = Workspace::new();
        let mut guard = ws.begin();
        let scratch = guard
            .plan
            .as_ref()
            .and_then(|p| p.owned_roots.first().cloned())
            .expect("the plan owns a scratch dir");
        let in_scratch = spawn_sleeper(&scratch);
        wait_until(|| alive(in_scratch), "the scratch fixture to be running");

        guard.finish();
        assert!(
            !alive(in_scratch),
            "a scratch-dir process from this run is ours"
        );

        if alive(in_scratch) {
            kill_exact(in_scratch);
        }
    }

    /// The SYSTEM temp root is NOT a reap root. On a shared host every
    /// unrelated process has a cwd somewhere under `/tmp`; selecting on that
    /// would make "someone else's build" a kill candidate.
    #[test]
    fn a_process_in_the_shared_temp_root_is_not_reaped() {
        let _lock = reap_test_lock();
        let ws = Workspace::new();
        let mut guard = ws.begin();
        let bystander = spawn_sleeper(&ws.tmp_root);
        wait_until(|| alive(bystander), "the bystander fixture to be running");

        let plan = guard.plan.clone().expect("armed guard has a plan");
        assert!(
            !scan(&plan).iter().any(|c| c.pid == bystander),
            "a cwd in the shared temp root is not evidence of ownership"
        );
        guard.finish();
        assert!(alive(bystander), "a temp-root bystander must survive");

        kill_exact(bystander);
    }

    /// SIGTERM is a request. A process that traps it must still die.
    #[test]
    fn sigterm_ignoring_process_is_escalated_to_sigkill() {
        let _lock = reap_test_lock();
        let ws = Workspace::new();
        let plan = ReapPlan::new(
            &ws.cd,
            &ws.tmp_root,
            ws.daemon_pid_file(),
            Some(ws.daemon_binary()),
        )
        .expect("plan");
        let stubborn = spawn_sigterm_ignoring(&ws.cd);
        wait_until(
            || read_stat(stubborn).is_some_and(|stat| stat.comm == "sleep"),
            "the SIGTERM-ignoring fixture to exec sleep",
        );
        assert_eq!(
            read_stat(stubborn).map(|stat| stat.comm),
            Some("sleep".to_string()),
            "the fixture must have no child that can outlive a killed shell"
        );

        let outcome = reap(&plan, Duration::from_millis(200));
        let entry = outcome
            .reaped
            .iter()
            .find(|r| r.pid == stubborn)
            .expect("stubborn process is reported as reaped");
        assert_eq!(
            entry.signal,
            ReapSignal::Kill,
            "a process that ignores SIGTERM must be escalated to SIGKILL"
        );
        assert!(
            entry.comm.contains("sh") || entry.comm.contains("sleep"),
            "comm is logged so an operator can identify the victim: {}",
            entry.comm
        );
        assert!(!alive(stubborn), "the stubborn process must be gone");

        if alive(stubborn) {
            kill_exact(stubborn);
        }
    }

    /// `--no-reap` is a real opt-out, not a no-op flag.
    #[test]
    fn no_reap_leaves_the_agent_children_running() {
        let _lock = reap_test_lock();
        let ws = Workspace::new();
        let mut guard = ReapGuard::begin_with(
            &ws.cd,
            &ws.tmp_root,
            false,
            ws.daemon_pid_file(),
            Some(ws.daemon_binary()),
        );
        assert!(!guard.armed(), "--no-reap must not arm a plan");
        let leaked = spawn_sleeper(&ws.cd);
        wait_until(|| alive(leaked), "the fixture to be running");

        guard.finish();
        assert!(alive(leaked), "--no-reap must leave the child alone");

        kill_exact(leaked);
    }

    /// Every exit path funnels through `Drop`, including an early `?` or a
    /// panic unwinding out of the loop body.
    #[test]
    fn dropping_the_guard_reaps_without_an_explicit_finish() {
        let _lock = reap_test_lock();
        let ws = Workspace::new();
        let leaked = {
            let _guard = ws.begin();
            let leaked = spawn_sleeper(&ws.cd);
            wait_until(|| alive(leaked), "the fixture to be running");
            // `_guard` leaves scope here with no `finish()` call.
            leaked
        };
        assert!(
            !alive(leaked),
            "Drop must reap so a panic/early-return path cannot leak"
        );
    }

    /// A reaper that can select itself is a foot-gun; `/proc/self/cwd` is the
    /// workspace. zoder and every ancestor must be excluded outright.
    #[cfg(target_os = "linux")]
    #[test]
    fn scan_never_selects_zoder_itself_or_its_ancestors() {
        let _lock = reap_test_lock();
        let ws = Workspace::new();
        let guard = ws.begin();
        let plan = guard.plan.clone().expect("armed guard has a plan");
        let selected: Vec<u32> = scan(&plan).iter().map(|c| c.pid).collect();
        let protected = protected_pids();

        assert!(
            !selected.contains(&std::process::id()),
            "zoder itself must never be a reap candidate"
        );
        assert!(
            !selected.contains(&1),
            "init must never be a reap candidate"
        );
        for pid in &protected {
            assert!(
                !selected.contains(pid),
                "ancestor {pid} must never be a reap candidate"
            );
        }
    }

    /// `comm` may contain spaces AND parentheses, so the closing paren of
    /// field 2 cannot be found with `rfind(')')`: a process named `foo)bar`
    /// would end the parse early and every later field would be garbage —
    /// including `starttime`, which is what decides what gets reaped.
    ///
    /// `od d) dxx (yy` is deliberately not a fixture reused anywhere else in
    /// the crate: an expected value that appears once makes a failing assert
    /// unambiguous.
    #[test]
    fn stat_parser_handles_a_comm_with_spaces_and_parens() {
        // Fields 3..22 of a real line: state ppid pgrp session tty_nr tpgid
        // flags minflt cminflt majflt cmajflt utime stime cutime cstime
        // priority nice num_threads itrealvalue starttime.
        let raw = "42 (od d) dxx (yy) S 7 7 7 0 -1 4194304 100 0 0 0 1 2 3 4 20 0 1 0 424242 1 2 3";
        let stat = parse_stat(raw).expect("parse");
        let expected = "od d) dxx (yy";
        assert_eq!(stat.comm, expected, "comm keeps its embedded parens");
        assert_eq!(stat.state, "S", "state is field 3");
        assert_eq!(stat.ppid, 7, "ppid is field 4");
        assert_eq!(stat.start_ticks, 424242, "starttime is field 22");
        // A plain comm must still parse, and a comm holding a paren must not
        // truncate the line.
        let plain = parse_stat("77 (sleep) S 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20")
            .expect("parse plain");
        assert_eq!(plain.comm, "sleep");
        assert_eq!(plain.start_ticks, 20, "starttime still lines up");
    }

    /// A pid is not an identity: the kernel recycles them. Selection records
    /// `starttime`, and every signal re-checks it, so a pid that changed hands
    /// between the scan and the signal is SKIPPED, never signalled.
    #[test]
    fn a_recycled_pid_is_skipped_instead_of_signalled() {
        let _lock = reap_test_lock();
        let ws = Workspace::new();
        let bystander = spawn_sleeper(&ws.cd);
        wait_until(|| alive(bystander), "the fixture to be running");

        // A candidate that claims this pid but a DIFFERENT start time is what
        // a recycled pid looks like from the reaper's side.
        let real = read_stat(bystander).expect("stat");
        let impostor = Candidate {
            pid: bystander,
            comm: real.comm.clone(),
            cwd: ws.cd.clone(),
            start_ticks: real.start_ticks.wrapping_add(1),
        };
        assert_eq!(
            confirm_identity(&impostor, current_uid()),
            Identity::Recycled,
            "a pid whose start time changed is NOT the process we selected"
        );
        let genuine = Candidate {
            start_ticks: real.start_ticks,
            ..impostor.clone()
        };
        assert_eq!(
            confirm_identity(&genuine, current_uid()),
            Identity::Same,
            "the same start time is the same process"
        );
        // A wrong uid must not pass either: uid is re-read, not remembered.
        assert_eq!(
            confirm_identity(&genuine, current_uid().wrapping_add(1)),
            Identity::Recycled,
            "the uid is re-validated from /proc, not trusted from the scan"
        );

        assert!(
            alive(bystander),
            "no signal may be sent to a mismatched pid"
        );
        kill_exact(bystander);
    }

    /// The per-run scratch dir zoder created must not be left behind in the
    /// system temp root.
    #[test]
    fn the_scratch_dir_is_removed_when_the_scope_closes() {
        let _lock = reap_test_lock();
        let ws = Workspace::new();
        let scratch = {
            let mut guard = ws.begin();
            let scratch = guard
                .plan
                .as_ref()
                .and_then(|p| p.owned_roots.first().cloned())
                .expect("a scratch dir");
            assert!(
                scratch.is_dir(),
                "the scratch dir exists while the run does"
            );
            assert_eq!(
                guard
                    .plan
                    .as_ref()
                    .expect("armed guard has a plan")
                    .cleanup_owned_roots(),
                0,
                "an empty owned scratch root is removed"
            );
            guard.finished = true;
            scratch
        };
        assert!(
            !scratch.exists(),
            "zoder's own scratch dir must not outlive the run"
        );
    }

    /// A non-empty owned scratch root stays in place, and the cleanup count
    /// records it rather than treating a skipped removal as success.
    #[test]
    fn a_non_empty_owned_scratch_root_is_counted_and_kept() {
        let _lock = reap_test_lock();
        let ws = Workspace::new();
        let mut guard = ws.begin();
        let plan = guard.plan.clone().expect("armed guard has a plan");
        let scratch = plan
            .owned_roots
            .first()
            .cloned()
            .expect("an owned scratch dir");
        std::fs::write(scratch.join("agent-output.txt"), b"keep").expect("scratch fixture");

        assert_eq!(
            plan.cleanup_owned_roots(),
            1,
            "a non-empty owned root left in place is reported"
        );
        assert!(scratch.is_dir(), "the scratch root remains");
        assert!(
            scratch.join("agent-output.txt").is_file(),
            "cleanup is non-recursive and leaves agent output in place"
        );

        guard.finished = true;
    }

    /// When a cleanup error prevents an owned scratch root from being removed,
    /// cleanup reports the root instead of claiming it disappeared.
    #[test]
    fn a_cleanup_failure_is_counted_and_kept() {
        let _lock = reap_test_lock();
        let ws = Workspace::new();
        let mut guard = ws.begin();
        let plan = guard.plan.clone().expect("armed guard has a plan");
        let scratch = plan
            .owned_roots
            .first()
            .cloned()
            .expect("an owned scratch dir");

        assert!(std::fs::remove_dir(&scratch).is_ok());
        std::fs::File::create(&scratch).expect("create scratch fixture");

        assert_eq!(
            plan.cleanup_owned_roots(),
            1,
            "a root that cannot be removed is reported"
        );
        assert!(scratch.is_file(), "the scratch root remains");

        guard.finished = true;
    }

    /// A second cleanup pass after a successful removal reports zero: a root
    /// that is already gone is not left over.
    #[test]
    fn a_second_cleanup_pass_after_a_removal_reports_zero() {
        let _lock = reap_test_lock();
        let ws = Workspace::new();
        let mut guard = ws.begin();
        let plan = guard.plan.clone().expect("armed guard has a plan");
        let scratch = plan
            .owned_roots
            .first()
            .cloned()
            .expect("an owned scratch dir");

        assert_eq!(
            plan.cleanup_owned_roots(),
            0,
            "an empty owned scratch root is removed by the first pass"
        );
        assert!(
            !scratch.exists(),
            "the scratch root is gone after the first pass"
        );
        assert_eq!(
            plan.cleanup_owned_roots(),
            0,
            "the second pass must not count the already-removed root as left over"
        );

        guard.finished = true;
    }

    /// `zoder loop -C /tmp` must not turn every other process on the host with
    /// a cwd in /tmp into a kill candidate: the shared temp root is refused as
    /// a workspace root, and only this run's scratch dir remains in scope.
    #[test]
    fn a_workspace_that_is_the_shared_temp_root_is_refused() {
        let _lock = reap_test_lock();
        let ws = Workspace::new();
        let bystander = spawn_sleeper(&ws.tmp_root);
        wait_until(|| alive(bystander), "the bystander fixture to be running");

        // Same directory passed as both the workspace and the temp base.
        let plan = ReapPlan::new(
            &ws.tmp_root,
            &ws.tmp_root,
            ws.daemon_pid_file(),
            Some(ws.daemon_binary()),
        )
        .expect("plan");
        assert!(
            !plan.owns_cwd(&ws.tmp_root),
            "-C <temp root> must not make the shared temp root a reap root"
        );
        assert!(
            plan.roots.len() == 1 && plan.owned_roots.len() == 1,
            "only the run's own scratch dir may remain in scope"
        );
        let outcome = reap(&plan, Duration::from_millis(50));
        assert!(
            !outcome.reaped.iter().any(|r| r.pid == bystander),
            "an unrelated process in /tmp must not be reaped"
        );
        assert!(alive(bystander), "the bystander survives");

        kill_exact(bystander);
    }

    /// A daemon socket that accepts connections and never answers. Every
    /// cancel attempt against it therefore burns its whole window, which is
    /// what makes a phase-wide budget (the old behaviour) starve the sessions
    /// after the first one.
    fn silent_daemon(dir: &Path) -> PathBuf {
        let socket = dir.join("silent-daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind silent daemon");
        // Accept forever and answer nothing: hold the connections open so a
        // cancel attempt blocks on its read until its own deadline.
        tokio::spawn(async move {
            let mut held = Vec::new();
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => held.push(stream),
                    Err(_) => return,
                }
            }
        });
        socket
    }

    /// Every session recorded must be ASKED at least once, even when the
    /// first session's attempt consumes the whole budget. The old phase-wide
    /// budget stopped as soon as it was spent, leaving the remaining sessions
    /// never asked ("cancel budget exhausted with N session(s) left"): a
    /// session nobody asked is a session still editing the tree while the
    /// workspace is torn down under it.
    // Pinned to a current-thread runtime: the std mutex guard is held across
    // the await (see the_async_cancel_phase_retires_an_unreachable_session).
    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::await_holding_lock)]
    async fn every_recorded_session_is_asked_at_least_once() {
        // Held for the WHOLE test: ATTEMPT_COUNTER and SESSIONS are process
        // globals, and a sibling's reset or extra session between our
        // note_session and the count corrupts the assertion.
        let _lock = reap_test_lock();
        let ids = ["asked-once-a", "asked-once-b", "asked-once-c"];
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = silent_daemon(dir.path());
        for id in ids {
            note_session(id);
        }
        let recorded = SESSIONS.lock().unwrap_or_else(|e| e.into_inner()).len();
        assert!(
            recorded >= ids.len(),
            "fixture: sessions recorded = {recorded}"
        );
        // A tiny budget: the FIRST session's connect+read spends it all. Only
        // per-session budgeting still asks the other two.
        cancel_recorded_sessions(&socket, Duration::from_millis(30)).await;
        let attempts = ATTEMPT_COUNTER.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            attempts >= ids.len(),
            "every recorded session must be asked at least once: {attempts} attempt(s) for {} sessions",
            ids.len()
        );
        // The registries are reset by the guard's Drop (also on panic).
    }

    /// Two live sessions each get their own full settle window: the phase
    /// covers both instead of spending the first session's attempt on the
    /// whole fleet. With a phase-wide budget only the first would be asked.
    // Pinned to a current-thread runtime: the std mutex guard is held across
    // the await (see the_async_cancel_phase_retires_an_unreachable_session).
    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::await_holding_lock)]
    async fn fleet_budget_covers_two_sessions() {
        // Held for the WHOLE test: ATTEMPT_COUNTER and SESSIONS are process
        // globals, and a sibling's reset or extra session between our
        // note_session and the count corrupts the assertion.
        let _lock = reap_test_lock();
        let ids = ["fleet-budget-1", "fleet-budget-2"];
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = silent_daemon(dir.path());
        for id in ids {
            note_session(id);
        }
        let started = Instant::now();
        cancel_recorded_sessions(&socket, Duration::from_millis(40)).await;
        let elapsed = started.elapsed();
        let attempts = ATTEMPT_COUNTER.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            attempts >= 2,
            "both sessions must be asked; only {attempts} attempt(s) were made"
        );
        // Two per-session windows, not one: the phase is bounded by the sum.
        assert!(
            elapsed >= Duration::from_millis(40),
            "the phase must give the second session its own window, not stop after the first"
        );
        // The registries are reset by the guard's Drop (also on panic).
    }

    /// The phase ceiling is checked BETWEEN passes, so it can never cost a
    /// session its first ask: one pass over three silent sessions asks all
    /// three even when the whole cap is far shorter than three windows.
    // Pinned to a current-thread runtime: the std mutex guard is held across
    // the await (see the_async_cancel_phase_retires_an_unreachable_session).
    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::await_holding_lock)]
    async fn cancel_phase_cap_does_not_truncate_the_first_pass() {
        // Held for the WHOLE test (see every_recorded_session_is_asked_at_least_once).
        let _lock = reap_test_lock();
        let ids = ["capped-a", "capped-b", "capped-c"];
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = silent_daemon(dir.path());
        for id in ids {
            note_session(id);
        }
        cancel_recorded_sessions(&socket, Duration::from_millis(10)).await;
        let attempts = ATTEMPT_COUNTER.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            attempts >= ids.len(),
            "the first pass must ask all {} sessions before any phase ceiling applies; \
             only {attempts} attempt(s) were made",
            ids.len()
        );
        // The registries are reset by the guard's Drop (also on panic).
    }

    /// The panic-unwind and signal teardown use this list to send blocking
    /// cancels. A pass limit must not silently become a session limit.
    #[test]
    fn pending_sessions_includes_every_uncancelled_session() {
        let _lock = reap_test_lock();
        let ids: Vec<String> = (0..65).map(|i| format!("pending-cap-probe-{i}")).collect();
        for id in &ids {
            note_session(id);
        }
        let pending = pending_sessions();
        for id in &ids {
            assert!(pending.contains(id), "teardown omitted session {id}");
        }
        SESSIONS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|id| !ids.contains(id));
    }

    /// ZD-16: a session id the engine hands back AGAIN (a resumed session on
    /// the next loop iteration) is running a NEW turn. The previous turn's
    /// "settled" or "cancel acknowledged" mark described that earlier turn
    /// only, so it must not survive the re-mint: a run killed mid-turn has
    /// to cancel the resumed session at exit, or the daemon keeps editing
    /// the tree after zoder is gone.
    #[test]
    fn a_resumed_settled_session_is_pending_again() {
        let _lock = reap_test_lock();
        let id = "zd16-resumed-settled";
        note_session(id);
        note_session_settled(id);
        assert!(
            !pending_sessions().contains(&id.to_string()),
            "precondition: a settled turn is not cancelled at exit"
        );
        // Iteration 2 resumes the same engine session: the observer reports
        // the id again the moment the daemon answers `session/new`.
        note_session(id);
        assert!(
            pending_sessions().contains(&id.to_string()),
            "a resumed session runs a new turn and must be cancelled at exit"
        );
        assert!(
            !session_settled(id),
            "the stale settled mark must be cleared"
        );
        // No manual cleanup: the `reap_test_lock()` guard clears SESSIONS,
        // SETTLED and CANCELLED when it drops, also on panic.
    }

    /// ZD-16: same for a session whose earlier author-phase cancel the daemon
    /// acknowledged. The acknowledgement covered the turn it stopped; a turn
    /// started later on the same id has never been cancelled.
    #[test]
    fn a_resumed_cancelled_session_is_pending_again() {
        let _lock = reap_test_lock();
        let id = "zd16-resumed-cancelled";
        note_session(id);
        note_session_cancelled(id);
        assert!(
            !pending_sessions().contains(&id.to_string()),
            "precondition: an acknowledged cancel is not re-sent"
        );
        note_session(id);
        assert!(
            pending_sessions().contains(&id.to_string()),
            "a resumed session runs a new turn and must be cancelled at exit"
        );
        assert!(
            !engine_cancelled(id),
            "the stale cancelled mark must be cleared"
        );
        // No manual cleanup: the `reap_test_lock()` guard clears SESSIONS,
        // SETTLED and CANCELLED when it drops, also on panic.
    }

    /// A process from a tick BEFORE the run began is never ours, even with its
    /// cwd inside the workspace. This is the boundary the pid snapshot draws,
    /// and it is the half of the granularity problem that can be decided.
    #[test]
    fn a_process_from_an_earlier_tick_is_never_a_candidate() {
        let _lock = reap_test_lock();
        let ws = Workspace::new();
        let older = spawn_sleeper(&ws.cd);
        wait_until(|| alive(older), "the fixture to be running");
        // Clear the tick granularity so the fixture is unambiguously older
        // than the boundary the guard is about to take.
        std::thread::sleep(Duration::from_millis(150));
        let mut guard = ws.begin();
        let plan = guard.plan.clone().expect("armed guard has a plan");
        let start = read_stat(older).map(|s| s.start_ticks).unwrap_or(0);
        assert!(
            start < plan.started_ticks,
            "the fixture must be strictly older than the boundary for this test to mean anything"
        );
        assert!(
            plan.preexisting.contains_key(&older),
            "the snapshot records pid -> start time, not just the pid"
        );
        assert!(
            !scan(&plan).iter().any(|c| c.pid == older),
            "a process from an earlier tick is never selected"
        );
        guard.finish();
        assert!(alive(older), "and it must survive the reap");

        kill_exact(older);
    }

    /// When the kernel supports pidfd, a selected process is pinned before it
    /// is signalled: the fd survives the process's death, refuses signals once
    /// it is gone, and reports liveness without consulting /proc. That is what
    /// makes "check identity then signal" atomic instead of merely adjacent.
    #[test]
    fn a_pinned_target_reports_its_own_lifecycle() {
        let _lock = reap_test_lock();
        let ws = Workspace::new();
        // Spawned by a shell that exits, so the fixture is reparented to init:
        // when it dies it disappears instead of waiting as a zombie for this
        // test to reap it.
        let pidfile = ws.cd.join("pin-target.pid");
        let status = Command::new("/bin/sh")
            .arg("-c")
            .arg(format!(
                "sleep 600 & echo $! > {}; exit 0",
                pidfile.display()
            ))
            .current_dir(&ws.cd)
            .status()
            .expect("run the fixture shell");
        assert!(status.success(), "the fixture shell exits cleanly");
        let victim: u32 = std::fs::read_to_string(&pidfile)
            .expect("fixture pid file")
            .trim()
            .parse()
            .expect("fixture pid is a number");
        wait_until(|| alive(victim), "the fixture to be running");
        let Some(pin) = PidFd::open(victim) else {
            // Kernel without pidfd (pre-5.3): the fallback path is pid
            // signalling, which the other tests already cover.
            eprintln!("[test] pidfd unsupported on this kernel; skipping");
            kill_exact(victim);
            return;
        };
        assert!(pin.alive(), "a pinned live process reports alive");
        assert!(pin.signal(0), "signal 0 is the liveness probe");
        assert!(
            pin.signal(libc::SIGTERM),
            "the pinned process is signallable"
        );
        wait_until(|| !pin.alive(), "the pinned process to die from SIGTERM");
        assert!(
            !pin.alive(),
            "the pin keeps reporting the truth after the process is gone"
        );
        assert!(
            !pin.signal(libc::SIGTERM),
            "a pin for a dead process refuses further signals"
        );

        if alive(victim) {
            kill_exact(victim);
        }
    }

    /// A command name may contain a paren followed by a state-looking token
    /// (`worker) R`). Splitting on the FIRST such paren shifts every later
    /// field by one and reads `starttime` from the wrong column — which
    /// silently changes WHICH processes the reaper is allowed to kill.
    #[test]
    fn stat_parser_survives_a_comm_that_ends_with_a_state_like_token() {
        // comm is `worker) R`: the line is `42 (worker) R) S 7 7 ...`.
        let raw = "42 (worker) R) S 7 7 7 0 -1 4194304 100 0 0 0 1 2 3 4 20 0 1 0 424242 1 2 3";
        let stat = parse_stat(raw).expect("parse");
        assert_eq!(stat.comm, "worker) R", "comm keeps the embedded paren");
        assert_eq!(
            stat.state, "S",
            "state is the REAL state field, not the comm's"
        );
        assert_eq!(stat.ppid, 7, "ppid is field 4");
        assert_eq!(stat.start_ticks, 424242, "starttime is field 22");
    }

    /// A parent can fork again while the reap is still signalling the previous
    /// generation. The reap keeps scanning until a pass finds nothing new, so
    /// the late descendant is not left behind.
    // The fixture is deliberately not waited on: the point is to reap it
    // mid-flight, and waiting would race the reap for its own subject.
    #[allow(clippy::zombie_processes)]
    #[test]
    fn a_descendant_forked_during_the_reap_is_still_reaped() {
        let _lock = reap_test_lock();
        let ws = Workspace::new();
        let plan = ReapPlan::new(
            &ws.cd,
            &ws.tmp_root,
            ws.daemon_pid_file(),
            Some(ws.daemon_binary()),
        )
        .expect("plan");
        // A parent that forks one child, then forks another ~200ms later —
        // after the first child has been signalled, i.e. mid-pass.
        let pidfile = ws.cd.join("forker-pids");
        // The parent runs OUTSIDE the reap roots so the reap cannot kill it
        // before it forks; its children run inside -C, which is what makes
        // them candidates. Child two appears 150 ms in, i.e. while the reap's
        // grace window is open.
        // The second child is forked only AFTER the first one is gone, i.e.
        // after the reap has killed it: "forked during the reap" becomes a
        // fact rather than a hope about poll timing.
        let script = format!(
            "(cd {ws}; exec sleep 600) & echo $! >> {f}; first=$!; \
             while kill -0 $first 2>/dev/null; do sleep 0.02; done; \
             (cd {ws}; exec sleep 600) & echo $! >> {f}; wait",
            ws = ws.cd.display(),
            f = pidfile.display()
        );
        let forker = Command::new("/bin/sh")
            .arg("-c")
            .arg(&script)
            .current_dir(ws.outside())
            .spawn()
            .expect("run the forking fixture");
        let forker_pid = forker.id();
        // Wait for the FIRST child only: the fixture forks its second child
        // 150 ms later, which lands inside the reap's grace window below. A
        // test that waited for both children up front would pass even if the
        // reaper only ever scanned once.
        let mut first_pids: Vec<u32> = Vec::new();
        wait_until(
            || {
                first_pids = std::fs::read_to_string(&pidfile)
                    .map(|text| {
                        text.lines()
                            .filter_map(|line| line.trim().parse().ok())
                            .collect::<Vec<u32>>()
                    })
                    .unwrap_or_default();
                !first_pids.is_empty()
            },
            "the fixture to fork its first child",
        );
        let outcome = reap(&plan, Duration::from_millis(400));
        // Both generations, including the one forked mid-reap.
        let mut pids = first_pids;
        wait_until(
            || {
                pids = std::fs::read_to_string(&pidfile)
                    .map(|text| {
                        text.lines()
                            .filter_map(|line| line.trim().parse().ok())
                            .collect::<Vec<u32>>()
                    })
                    .unwrap_or_default();
                pids.len() >= 2
            },
            "the fixture to fork its second child",
        );
        assert_eq!(pids.len(), 2, "the fixture forked two children");
        let reaped: Vec<u32> = outcome.reaped.iter().map(|r| r.pid).collect();
        for pid in &pids {
            assert!(
                reaped.contains(pid),
                "child {pid} must be reaped (reaped: {reaped:?})"
            );
            assert!(!alive(*pid), "child {pid} must be gone");
        }
        for pid in pids.iter().copied().chain([forker_pid]) {
            if alive(pid) {
                kill_exact(pid);
            }
        }
    }

    /// The `Drop` path cannot await, so it sends the cancel over a blocking
    /// socket. Prove the frame that lands on the wire is a real
    /// `session/cancel` for the session we drove — a broken hand-rolled
    /// handshake would silently cancel nothing.
    #[test]
    fn the_blocking_cancel_sends_a_real_cancel_frame() {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;

        let _lock = reap_test_lock();
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("engine.sock");
        let listener = UnixListener::bind(&socket).expect("bind fake daemon");
        let seen: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = seen.clone();
        let server = std::thread::spawn(move || {
            let Ok((stream, _)) = listener.accept() else {
                return;
            };
            let mut writer = stream.try_clone().expect("clone stream");
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            // initialize -> reply; session/cancel -> record.
            for _ in 0..2 {
                line.clear();
                if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                    return;
                }
                let frame: serde_json::Value = match serde_json::from_str(line.trim()) {
                    Ok(f) => f,
                    Err(_) => return,
                };
                let method = frame.get("method").and_then(|m| m.as_str()).unwrap_or("");
                if method == "initialize" {
                    let _ =
                        writer.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":\"init\",\"result\":{}}\n");
                } else {
                    sink.lock().unwrap_or_else(|e| e.into_inner()).push(frame);
                    let _ = writer.write_all(
                        b"{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\"params\":{\"type\":\"turn_complete\",\"session_id\":\"blocking-probe\"}}\n",
                    );
                }
            }
        });

        note_session("blocking-probe");
        // The socket is passed in rather than reached through the environment:
        // a test that mutates ZEROCLAW_SOCKET races every other test in the
        // binary that reads it.
        cancel_sessions_blocking(&socket, &pending_sessions());
        server.join().expect("fake daemon thread");

        let seen = seen.lock().unwrap_or_else(|e| e.into_inner());
        let cancel = seen
            .iter()
            .find(|f| f.get("method").and_then(|m| m.as_str()) == Some("session/cancel"))
            .expect("a session/cancel frame must reach the daemon");
        assert_eq!(
            cancel
                .pointer("/params/session_id")
                .and_then(|v| v.as_str()),
            Some("blocking-probe"),
            "the cancel must name the session this run drove"
        );
        // Leave the shared session list clean for the other tests.
        SESSIONS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|id| id != "blocking-probe");
        CANCELLED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove("blocking-probe");
    }

    /// A socket path under a tempdir that was never created. The
    /// failure had no listener AND no entry, so both "no engine" branches of
    /// the classifier have to be exercised; this is the ENOENT one.
    fn absent_socket(dir: &tempfile::TempDir, name: &str) -> PathBuf {
        dir.path().join(name)
    }

    /// Forget everything a test told the global registries, so one test's
    /// unreachable session cannot leak into the next one's teardown.
    fn forget_session(id: &str) {
        let key = session_key(id);
        SESSIONS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|s| s != key);
        CANCELLED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key);
        UNREACHABLE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key);
        SETTLED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key);
        UNIDENTIFIED_DAEMON
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(key);
    }

    /// Only a "no listener exists" errno proves the engine is gone. Every
    /// other failure leaves the engine unproven and the session live.
    #[test]
    fn only_no_listener_errnos_count_as_engine_unreachable() {
        let missing = std::io::Error::from(std::io::ErrorKind::NotFound);
        let refused = std::io::Error::from(std::io::ErrorKind::ConnectionRefused);
        for (error, expected) in [
            (missing, CancelOutcome::EngineUnreachable),
            (refused, CancelOutcome::EngineUnreachable),
            (
                std::io::Error::from(std::io::ErrorKind::PermissionDenied),
                CancelOutcome::NotConfirmed,
            ),
            (
                std::io::Error::from(std::io::ErrorKind::TimedOut),
                CancelOutcome::NotConfirmed,
            ),
        ] {
            assert_eq!(classify_cancel_error(&anyhow::Error::new(error)), expected);
        }
        // The `io::Error` is wrapped by transport context in production, so
        // the classifier must read the CHAIN, not the top-level message.
        let wrapped = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::NotFound))
            .context("connecting to engine at /nowhere/daemon.sock");
        assert_eq!(
            classify_cancel_error(&wrapped),
            CancelOutcome::EngineUnreachable,
            "a transport-wrapped ENOENT must still read as an unreachable engine"
        );
        assert_eq!(
            classify_cancel_error(&anyhow::anyhow!("daemon did not acknowledge")),
            CancelOutcome::NotConfirmed,
            "a handshake failure is the ordinary unconfirmed cancel"
        );
    }

    /// The async cancel phase can be the one that meets the missing socket:
    /// it retires the session before the blocking phase runs, so the blocking
    /// phase reports nothing. The teardown must still treat that session as
    /// possibly running, whichever phase found it.
    #[test]
    fn a_session_the_async_phase_retired_still_keeps_the_reap_running() {
        let _lock = reap_test_lock();
        let ws = Workspace::new();
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = absent_socket(&dir, "engine.sock");
        let id = "unreachable-async-first-probe";
        note_session(id);
        assert!(mark_unreachable(id), "the async phase retires it first");

        let plan = ReapPlan::new(
            &ws.cd,
            &ws.tmp_root,
            ws.daemon_pid_file(),
            Some(ws.daemon_binary()),
        )
        .expect("a reap plan for a real workspace");
        let report = teardown_rounds(&plan, Duration::from_millis(50), &socket);

        assert!(
            report.unreachable_sessions.is_empty(),
            "the blocking phase had nothing left to report"
        );
        assert_eq!(
            report.rounds, MAX_TEARDOWN_ROUNDS,
            "a session retired by the async phase may still be running too"
        );
        forget_session(id);
    }

    /// 2026-10-22 (a fleet host, a fleet job): the engine socket path no
    /// longer existed, yet the teardown ran all four rounds, repeated the same
    /// "cancel not acknowledged" line for one session, and then reported the agent
    /// as still producing work. The cancel is not retried (one unreachable
    /// line per session) and the producing-work warning does not fire; the
    /// reap still runs every round, because an unreachable session may still
    /// be running in a daemon that lost its socket.
    #[test]
    fn a_missing_engine_socket_is_not_retried_but_keeps_the_reap_running() {
        let _lock = reap_test_lock();
        let ws = Workspace::new();
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = absent_socket(&dir, "engine.sock");
        assert!(
            !socket.exists(),
            "the fixture must be a path that does not exist"
        );
        let ids = ["unreachable-probe-a", "unreachable-probe-b"];
        for id in ids {
            note_session(id);
        }

        let plan = ReapPlan::new(
            &ws.cd,
            &ws.tmp_root,
            ws.daemon_pid_file(),
            Some(ws.daemon_binary()),
        )
        .expect("a reap plan for a real workspace");
        let report = teardown_rounds(&plan, Duration::from_millis(50), &socket);

        assert_eq!(
            report.rounds, MAX_TEARDOWN_ROUNDS,
            "an unreachable session may still be running, so the reap must not stop early"
        );
        for id in ids {
            assert!(
                report.unreachable_sessions.contains(&id.to_string()),
                "session {id} must be reported as engine-unreachable, not as a live turn"
            );
            assert!(
                !pending_sessions().contains(&id.to_string()),
                "session {id} must not be offered to a later round"
            );
        }
        assert!(
            !report.producing_work,
            "an absent engine socket is not the agent still producing work"
        );
        for id in ids {
            forget_session(id);
        }
    }

    /// The unreachable verdict is a fact about the run, not about the attempt:
    /// one line per session however many rounds, passes or paths ask. (The
    /// that run carried the same session line once per round.)
    #[test]
    fn an_unreachable_session_is_said_once_no_matter_how_often_it_is_asked() {
        let _lock = reap_test_lock();
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = absent_socket(&dir, "engine.sock");
        note_session("unreachable-once-probe");

        assert!(
            mark_unreachable("unreachable-once-probe"),
            "the first unreachable failure is the one worth reporting"
        );
        for _ in 0..5 {
            assert!(
                !mark_unreachable("unreachable-once-probe"),
                "a second report of the same absent socket is noise, not news"
            );
        }
        // Handed the id DIRECTLY, not through `pending_sessions()`: the point
        // is that even a caller which still holds a stale id gets no second
        // report out of it.
        let reported = cancel_sessions_blocking(&socket, &["unreachable-once-probe".to_string()]);
        assert!(
            !reported.contains(&"unreachable-once-probe".to_string()),
            "a session already reported must not be reported again"
        );
        forget_session("unreachable-once-probe");
    }

    /// The async cancel phase retires an unreachable session too, or the signal
    /// path and the panic path would still ask it once each.
    ///
    /// The lock is deliberately held across the await, against the usual lint:
    /// `cancel_recorded_sessions` reads the PROCESS-WIDE session list, so
    /// without the lock this test could pick up a concurrent reaper test's
    /// session and retire it, failing that test at random. `#[tokio::test]` is
    /// a current-thread runtime and this guard never moves between threads, so
    /// holding a `std::sync::Mutex` across an await is sound here; the lint
    /// exists for `Send` futures on multi-threaded runtimes, which this is not.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn the_async_cancel_phase_retires_an_unreachable_session() {
        let _lock = reap_test_lock();
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = absent_socket(&dir, "engine.sock");
        note_session("async-unreachable-probe");

        cancel_recorded_sessions(&socket, REAP_CANCEL_BUDGET).await;

        assert!(
            engine_unreachable("async-unreachable-probe"),
            "an ENOENT cancel must retire the session"
        );
        assert!(
            !pending_sessions().contains(&"async-unreachable-probe".to_string()),
            "a retired session must not be offered to the blocking path or a later round"
        );
        forget_session("async-unreachable-probe");
    }

    /// A daemon that refuses the handshake.
    ///
    /// Every connection is counted and the initialize request is answered with
    /// an error, so a cancel fails at once instead of burning the whole settle
    /// budget. The phase budget therefore survives the first attempt, which is
    /// what makes the retry sequence the only thing that decides how many
    /// times the daemon is asked.
    fn spawn_refusing_cancel_daemon(
        socket: &Path,
    ) -> (
        SilentCancelDaemon,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use std::os::unix::net::UnixListener;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let listener = UnixListener::bind(socket).expect("bind the refusing daemon");
        listener
            .set_nonblocking(true)
            .expect("make the refusing daemon listener non-blocking");
        let connections = std::sync::Arc::new(AtomicUsize::new(0));
        let seen = connections.clone();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stopping = stop.clone();
        let handle = std::thread::spawn(move || {
            while !stopping.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        // macOS and BSD hand an accepted stream the listener's non-blocking mode;
                        // the fixture reads it with a blocking timeout.
                        let _ = stream.set_nonblocking(false);
                        seen.fetch_add(1, Ordering::SeqCst);
                        {
                            use std::io::{BufRead, BufReader, Write};
                            // The request is read BEFORE the refusal is
                            // written. A reply that races the client's own
                            // write can arrive while the client is still
                            // sending, and the id in the reply has to be the
                            // one the client sent or the refusal is not an
                            // answer to anything.
                            let mut writer = stream.try_clone().expect("clone the stream");
                            let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                            let mut reader = BufReader::new(stream);
                            let mut line = String::new();
                            let mut id = "\"init\"".to_string();
                            match reader.read_line(&mut line) {
                                Ok(0) | Err(_) => {}
                                Ok(_) => {
                                    if let Ok(frame) =
                                        serde_json::from_str::<serde_json::Value>(line.trim())
                                    {
                                        if let Some(requested) = frame.get("id") {
                                            id = requested.to_string();
                                        }
                                    }
                                }
                            }
                            let refusal = format!(
                                "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"error\":{{\"code\":-32000,\"message\":\"refused\"}}}}\n"
                            );
                            let _ = writer.write_all(refusal.as_bytes());
                            let _ = writer.flush();
                        }
                        // Give the client time to read the refusal before the
                        // socket goes away: a closed connection would look like
                        // a crash, not a refusal.
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => return,
                }
            }
        });
        (
            SilentCancelDaemon {
                handle: Some(handle),
                stop,
            },
            connections,
        )
    }

    /// The retry sequence that RUNS must be the sequence that was PLANNED for
    /// the budget the caller had left.
    ///
    /// The caller used to hand the sequence a per-attempt SLICE of what was
    /// left, so the plan was re-derived from a much smaller number and the
    /// daemon was asked fewer times than the plan promised -- silently, with
    /// nothing anywhere to show for it. This pins the two to each other.
    #[tokio::test]
    async fn the_executed_cancel_sequence_is_the_planned_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("engine.sock");
        let (daemon, connections) = spawn_refusing_cancel_daemon(&socket);

        // A budget whose plan asks for more than one retry: with a small budget
        // both the old handoff and the new one plan a single retry, so the
        // difference cannot be seen.
        let budget = Duration::from_millis(2000);
        let (planned_retries, _, _) = retry_plan(budget);
        assert!(
            planned_retries > 1,
            "the probe needs a budget whose plan has more than one retry: {planned_retries}"
        );

        let started = tokio::time::Instant::now();
        cancel_session_with_retries(&socket, "planned-sequence-probe", started + budget).await;
        let elapsed = started.elapsed();

        // The caller's own attempt, then exactly the planned retries.
        assert_eq!(
            connections.load(std::sync::atomic::Ordering::SeqCst),
            1 + planned_retries,
            "the loop must ask the daemon exactly as many times as the plan promised"
        );
        // And the whole sequence still fits inside the budget it was given.
        // The bound is the budget ITSELF, not the budget plus a grace: a
        // fixture that refused SLOWLY would cost a full per-attempt budget per
        // attempt, which is more than the whole budget allows. So this
        // assertion is also what proves the fixture refused fast -- without it
        // the retry count above would prove nothing.
        assert!(
            elapsed <= budget,
            "the cancel sequence must fit inside the budget it was handed: took {elapsed:?}"
        );

        drop(daemon);
    }

    /// A per-attempt slice of the remaining budget re-plans a SHORTER
    /// sequence.
    ///
    /// This is the difference between a plan and the sequence that runs: a
    /// slice re-plans the sequence from a much smaller number, and the daemon
    /// is then asked fewer times than the plan promised. The HANDOFF is pinned
    /// by the test above, which counts the asks the daemon actually received;
    /// this one pins the arithmetic that made the two differ.
    #[test]
    fn a_per_attempt_slice_re_plans_a_shorter_sequence() {
        // The remainder is derived from the constants rather than written
        // down, so the property is about the PLAN and not about one number:
        // a remainder large enough for the whole plan, whose per-attempt slice
        // is too small to plan the whole plan again.
        let left = CANCEL_RETRY_BUDGET * CANCEL_RETRY_ATTEMPTS as u32;
        let (planned, _, _) = retry_plan(left);
        assert_eq!(
            planned, CANCEL_RETRY_ATTEMPTS,
            "a two-second remainder plans the full number of retries"
        );
        // The per-attempt slice of that remainder re-plans a SHORTER sequence:
        // this is exactly what the caller used to hand over, and it is why the
        // daemon was asked fewer times than the plan promised.
        let (shortened, _, _) = retry_plan(retry_attempt_budget(left));
        assert!(
            shortened < planned,
            "a per-attempt slice must re-plan a shorter sequence: {shortened} < {planned}"
        );
    }

    /// A session whose cancel was never confirmed and whose daemon could not
    /// be identified is retired from the sweep -- but the teardown must not
    /// claim the run was quiet.
    ///
    /// The pid record is written best-effort by the spawner, so a live daemon
    /// with no record is a real shape. Retiring the session stops the teardown
    /// from asking a daemon that has already refused to answer; recording it
    /// as unidentified is what keeps the teardown from reporting that
    /// everything was cancelled while something may still be editing the tree.
    #[tokio::test]
    // The suite lock is held across an await on purpose: the reaper reads
    // the PROCESS-WIDE session list, so without it this test could pick up a
    // concurrent reaper test's session and fail that test at random.
    // `#[tokio::test]` is a current-thread runtime and the guard never moves
    // between threads, so the lock is sound here.
    #[allow(clippy::await_holding_lock)]
    async fn an_unidentified_daemon_is_retired_but_not_counted_as_handled() {
        let _lock = reap_test_lock();
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("engine.sock");
        let (server, _attempts) =
            spawn_silent_cancel_daemon(&socket, std::sync::Arc::new(Mutex::new(Vec::new())));
        note_session("unidentified-probe");

        let outcome = retry_unconfirmed_cancel(&socket, "unidentified-probe").await;
        let _settled = settle_unconfirmed_cancel(
            &socket,
            "unidentified-probe",
            outcome,
            "daemon did not acknowledge session/cancel within the budget",
        )
        .await;

        assert_eq!(
            outcome,
            UnconfirmedCancelOutcome::NeverAcknowledged(CANCEL_RETRY_ATTEMPTS),
            "a daemon that accepts every cancel and answers none is never acknowledged"
        );
        assert!(
            !pending_sessions().contains(&"unidentified-probe".to_string()),
            "a settled session must not be offered to the sweep again"
        );
        assert!(
            daemon_unidentified("unidentified-probe"),
            "a session with no identifiable daemon must be recorded as possibly still running"
        );
        assert_eq!(
            unidentified_daemon_count(),
            1,
            "count recorded marks directly rather than intersecting them with SESSIONS"
        );

        forget_session("unidentified-probe");
        assert_eq!(
            unidentified_daemon_count(),
            0,
            "forget_session must clear the mark from the count"
        );
        drop(server);
    }

    /// The cancel pass and the teardown snapshot read the mark sets while the
    /// observer and the cancel notifiers keep writing them. Hammer all three
    /// sides at once: a lock-order violation would deadlock here and hang the
    /// suite instead of passing quietly.
    ///
    /// The assertions are deterministic, not probabilistic. The seeded live
    /// sessions are never marked by any thread, so every teardown snapshot
    /// taken during the race must still list them as pending, and
    /// `teardown_is_quiet` must never call such a snapshot quiet: a live
    /// session with no mark is work the teardown has not proven stopped.
    #[test]
    fn live_unmarked_sessions_keep_teardown_from_going_quiet() {
        let _lock = reap_test_lock();
        let seeds = ["quiet-race-0", "quiet-race-1", "quiet-race-2"];
        for seed in seeds {
            note_session(seed);
        }
        // A session the cancel phase retires while the teardown reads: it
        // exercises the cancel/teardown interleaving without touching the
        // seeds, so the seeds stay pending whatever the schedule is.
        note_session("quiet-race-doomed");

        // The engine keeps minting sessions while the teardown runs: fresh
        // ids only, so this thread grows `SESSIONS` and never marks a seed.
        let observer = std::thread::spawn(|| {
            for round in 0..50 {
                for slot in 0..4 {
                    note_session(&format!("quiet-race-minted-{round}-{slot}"));
                }
                std::thread::yield_now();
            }
        });
        // The cancel phase keeps recording outcomes for its own session:
        // every mark set, so the teardown reads race every writer.
        let canceller = std::thread::spawn(|| {
            for _ in 0..200 {
                note_session_settled("quiet-race-doomed");
                note_session_cancelled("quiet-race-doomed");
                mark_unreachable("quiet-race-doomed");
                mark_unidentified_daemon("quiet-race-doomed");
                std::thread::yield_now();
            }
        });

        // The teardown side: snapshot and judge, the way the exit path does.
        for _ in 0..200 {
            let pending = pending_sessions();
            for seed in seeds {
                assert!(
                    pending.iter().any(|id| id == seed),
                    "a live unmarked session must stay pending under concurrent observers: {pending:?}"
                );
            }
            assert!(
                !teardown_is_quiet(
                    pending.is_empty(),
                    true,
                    unreachable_session_count(),
                    unidentified_daemon_count(),
                    0
                ),
                "teardown must not report quiet while a live session is unmarked"
            );
            std::thread::yield_now();
        }

        observer.join().expect("observer");
        canceller.join().expect("canceller");

        for seed in seeds {
            forget_session(seed);
        }
        forget_session("quiet-race-doomed");
        for round in 0..50 {
            for slot in 0..4 {
                forget_session(&format!("quiet-race-minted-{round}-{slot}"));
            }
        }
    }

    /// A resumed observer callback clears the previous turn's marks even when
    /// the cancel notifiers are writing them at the same time. The hammering
    /// exercises the interleavings; the final `note_session` is the re-observe
    /// itself, so afterwards the session must be pending and unmarked whatever
    /// the schedule was.
    #[test]
    fn resumed_observer_drops_stale_turn_marks_under_concurrent_cancel() {
        let _lock = reap_test_lock();
        let id = "  resume-clear  ";
        let key = id.trim().to_string();

        // Seed: turn ran, settled, was acknowledged cancelled, and recorded.
        note_session(&key);
        note_session_settled(&key);
        note_session_cancelled(&key);
        assert!(session_settled(&key));
        assert!(engine_cancelled(&key));

        let observer = std::thread::spawn({
            let id = id.to_string();
            move || {
                for _ in 0..100 {
                    note_session(&id);
                    std::thread::yield_now();
                }
            }
        });
        let notifier = std::thread::spawn({
            let key = key.clone();
            move || {
                for _ in 0..100 {
                    note_session_settled(&key);
                    note_session_cancelled(&key);
                    std::thread::yield_now();
                }
            }
        });

        observer.join().expect("observer");
        notifier.join().expect("notifier");

        // The re-observe that ends the race clears both stale marks: the new
        // turn is running, so nothing about it is settled or cancelled yet.
        note_session(&key);
        assert!(
            pending_sessions().contains(&key),
            "a resumed session must be pending after its marks are cleared"
        );
        assert!(
            !session_settled(&key),
            "a resumed session must not stay settled"
        );
        assert!(
            !engine_cancelled(&key),
            "a resumed session must not stay cancelled"
        );

        forget_session(&key);
    }

    /// The teardown may only declare the run quiet when nothing is left whose
    /// stop was never proven.
    #[test]
    fn an_unidentified_daemon_blocks_the_quiet_claim() {
        assert!(
            teardown_is_quiet(true, true, 0, 0, 0),
            "a teardown with nothing left to cancel and nothing unproven is quiet"
        );
        assert!(
            !teardown_is_quiet(true, true, 0, 1, 0),
            "a session with an unidentified daemon must block the quiet claim"
        );
        assert!(
            !teardown_is_quiet(true, true, 1, 0, 0),
            "an unreachable session must block the quiet claim"
        );
        assert!(
            !teardown_is_quiet(false, true, 0, 0, 0),
            "a session still waiting to be cancelled must block the quiet claim"
        );
        assert!(
            !teardown_is_quiet(true, true, 0, 0, 1),
            "an owned scratch root left in place must block the quiet claim"
        );
    }

    // -----------------------------------------------------------------------
    // the lost-work incident: a `zoder loop`
    // died with `session <id> cancel not confirmed (daemon did not ...)`. The
    // unconfirmed cancel was FATAL, so the loop never captured or committed the
    // edits the author had already written: 0 commits, 0 files, hours of work
    // discarded. The cancel is cleanup; the tree is the product.
    // -----------------------------------------------------------------------

    /// The retry sequence must FIT the phase budget, not merely be bounded:
    /// a retry cut off by the caller's deadline leaves the cancel unsettled,
    /// which is the state this whole path exists to prevent.
    ///
    /// The measured worst case is one silent daemon (every attempt burns its
    /// full per-attempt budget) retried inside a budget that has actually run
    /// out, which is the tightest the sequence ever gets.
    #[tokio::test]
    // The suite lock is held across an await on purpose: the reaper reads
    // the PROCESS-WIDE session list, so without it this test could pick up a
    // concurrent reaper test's session and fail that test at random.
    // `#[tokio::test]` is a current-thread runtime and the guard never moves
    // between threads, so the lock is sound here.
    #[allow(clippy::await_holding_lock)]
    async fn the_retry_sequence_fits_the_phase_budget_it_is_given() {
        let _lock = reap_test_lock();
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("engine.sock");
        let (server, _attempts) =
            spawn_silent_cancel_daemon(&socket, std::sync::Arc::new(Mutex::new(Vec::new())));
        note_session("budget-probe");

        // A phase budget far smaller than the default per-attempt cap: the
        // retries must shrink to fit it rather than overrun and be cut off.
        let given = REAP_CANCEL_BUDGET;
        let per_attempt = retry_attempt_budget(given);
        assert!(
            per_attempt <= given,
            "no single retry may claim more than the whole budget: {per_attempt:?} > {given:?}"
        );
        let started = Instant::now();
        // The sequence is handed the WHOLE remaining budget, not a slice of it:
        // the plan is derived from that number, so the sequence that runs is
        // the sequence that was planned.
        let _ = retry_unconfirmed_cancel_within(&socket, "budget-probe", given).await;
        let elapsed = started.elapsed();
        // The bound is the budget plus a small scheduling allowance, NOT the
        // daemon-exit grace: a grace-sized allowance would let the sequence
        // overrun the budget it was handed by most of its length and still
        // pass, which is the one thing this test exists to catch.
        assert!(
            elapsed <= given + SCHEDULING_SLACK,
            "the retry sequence must finish inside the budget it was handed \
             ({given:?}), not run past it: took {elapsed:?}"
        );

        forget_session("budget-probe");
        drop(server);
    }

    /// A cancel the LOOP already had acknowledged is settled for the exit path
    /// too: the session is retired from the teardown's pending list, so the
    /// daemon is not asked to cancel a turn it has already ended (which it
    /// never acknowledges, and which printed a `cancel not acknowledged` line
    /// for a cancel that was in fact confirmed).
    #[test]
    fn a_confirmed_loop_cancel_retires_the_session_from_the_exit_path() {
        let _lock = reap_test_lock();
        note_session("loop-confirmed");
        assert!(
            pending_sessions().iter().any(|id| id == "loop-confirmed"),
            "a recorded session is pending until something settles it"
        );
        note_session_cancelled("loop-confirmed");
        assert!(
            !pending_sessions().iter().any(|id| id == "loop-confirmed"),
            "a session the loop's cancel confirmed must not be asked again at exit"
        );
        forget_session("loop-confirmed");
    }

    /// The fleet log line `cancel not acknowledged after 2 attempt(s) (... within
    /// 4.999999932s)`: the first attempt had burnt the whole per-session
    /// window, so the "retry" the planner granted was a 1 ms ask that could
    /// not reach the wire. The daemon is asked ONCE and the record says so.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_spent_cancel_window_counts_one_attempt_not_a_sham_retry() {
        let _lock = reap_test_lock();
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("engine.sock");
        let (server, attempts) =
            spawn_silent_cancel_daemon(&socket, std::sync::Arc::new(Mutex::new(Vec::new())));
        note_session("spent-window");
        let window = Duration::from_millis(150);
        cancel_session_with_retries(
            &socket,
            "spent-window",
            tokio::time::Instant::now() + window,
        )
        .await;
        // Let the daemon thread count the connection(s) it served.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a spent window must not fake a second attempt the daemon could not hear"
        );
        forget_session("spent-window");
        drop(server);
    }

    /// The budget split degrades sanely at both ends: a healthy deadline still
    /// gets a full-length attempt, and a nearly spent one still gets enough to
    /// reach the wire (never zero, which would "confirm" nothing).
    #[test]
    fn the_retry_budget_fits_the_deadline_at_both_ends() {
        assert_eq!(
            retry_attempt_budget(Duration::from_secs(60)),
            CANCEL_RETRY_BUDGET,
            "a generous deadline must not make a retry wait longer than one cancel"
        );
        // With NOTHING left, a retry still gets a non-zero slice — enough to
        // reach the wire — but it must not be inflated to the floor, because
        // that would push the sequence past a deadline that has already expired.
        let spent_deadline = retry_attempt_budget(Duration::ZERO);
        assert!(
            spent_deadline > Duration::ZERO && spent_deadline < RETRY_ATTEMPT_FLOOR,
            "an exhausted deadline gets a minimal but non-zero attempt: {spent_deadline:?}"
        );
        let tight = retry_attempt_budget(REAP_CANCEL_BUDGET);
        assert!(
            tight >= RETRY_ATTEMPT_FLOOR && tight <= CANCEL_RETRY_BUDGET,
            "a tight budget lands between the floor and the cap: {tight:?}"
        );
        // The plan must agree with itself: attempts plus scaled backoff cannot
        // exceed the phase budget it targets, in either half.
        let (retries, scaled_backoff, planned) = retry_plan(REAP_CANCEL_BUDGET);
        assert_eq!(planned, tight, "the plan and the accessor must agree");
        assert_eq!(
            scaled_backoff.len(),
            retries,
            "the scaled curve keeps one delay per retry"
        );
        assert!(
            (1..=CANCEL_RETRY_ATTEMPTS).contains(&retries),
            "a retry count always fits the bounded range: {retries}"
        );
        let spent: Duration =
            planned * retries as u32 + scaled_backoff.iter().copied().sum::<Duration>();
        assert!(
            spent <= REAP_CANCEL_BUDGET,
            "the split plus its scaled backoff must fit the budget it targets: \
             {spent:?} > {REAP_CANCEL_BUDGET:?}"
        );
    }

    /// A pid is not a process identity. A signal is sent ONLY when the start
    /// time still matches, so a pid recycled between the record check and the
    /// signal cannot take a stranger down with it.
    #[test]
    fn a_recycled_pid_is_never_signalled() {
        let _lock = reap_test_lock();
        let dir = tempfile::tempdir().expect("tempdir");
        let bystander = spawn_sleeper(dir.path());
        let real = crate::reaper::live_start_ticks(bystander).expect("the fixture is live");

        // Wrong start time => the pid now names someone else => no signal.
        assert!(
            !signal_if_same_process(bystander, Some(real.wrapping_add(1)), libc_sigterm()),
            "a mismatched start time must send nothing"
        );
        assert!(
            alive(bystander),
            "the bystander must survive a signal aimed at a recycled pid"
        );

        // No start time at all => nothing to compare => no signal.
        assert!(
            !signal_if_same_process(bystander, None, libc_sigterm()),
            "an unknown identity must send nothing"
        );
        assert!(alive(bystander), "the bystander must still survive");

        // The REAL identity DOES signal: the guard must not disarm the reap.
        assert!(
            signal_if_same_process(bystander, Some(real), libc_sigterm()),
            "a matching start time must be signalled"
        );
        let deadline = Instant::now() + DAEMON_EXIT_GRACE;
        while alive(bystander) && Instant::now() < deadline {
            std::thread::sleep(POLL);
        }
        if alive(bystander) {
            kill_exact(bystander);
        }
    }

    /// A fake daemon for the unconfirmed-cancel tests.
    ///
    /// `ack` decides, per CANCEL attempt, what the daemon does: `true` answers
    /// with `turn_complete` (acknowledged), `false` accepts the cancel and
    /// says NOTHING (the slow/settled/hung shapes). Every received frame is
    /// recorded so a test can count the attempts that really reached the wire.
    /// The listener serves every connection until the fixture is dropped, so
    /// the retry loop sees the same daemon each time — which is the point.
    fn spawn_silent_cancel_daemon(
        socket: &Path,
        ack: std::sync::Arc<std::sync::Mutex<Vec<bool>>>,
    ) -> (
        SilentCancelDaemon,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use std::os::unix::net::UnixListener;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let listener = UnixListener::bind(socket).expect("bind the fake daemon");
        let attempts = std::sync::Arc::new(AtomicUsize::new(0));
        let seen = attempts.clone();
        // Non-blocking accept, so the thread can notice a shutdown request even
        // when no client ever connects: a blocked `incoming()` would outlive
        // the test that owns it.
        listener
            .set_nonblocking(true)
            .expect("make the fake daemon listener non-blocking");
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stopping = stop.clone();
        // Serves connections until it is told to stop; every cancel it accepts
        // is counted, and only the attempts `ack` says are answered.
        let handle = std::thread::spawn(move || {
            while !stopping.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        // macOS and BSD hand an accepted stream the listener's non-blocking mode;
                        // the fixture reads it with a blocking timeout.
                        let _ = stream.set_nonblocking(false);
                        let _ = serve_one_cancel_stream(stream, &ack, &seen);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => return,
                }
            }
        });
        (
            SilentCancelDaemon {
                handle: Some(handle),
                stop,
            },
            attempts,
        )
    }

    /// Handle one accepted connection: read frames, answer what `ack` allows.
    fn serve_one_cancel_stream(
        stream: std::os::unix::net::UnixStream,
        ack: &std::sync::Mutex<Vec<bool>>,
        seen: &std::sync::atomic::AtomicUsize,
    ) -> std::io::Result<()> {
        use std::io::{BufRead, BufReader, Write};
        use std::sync::atomic::Ordering;

        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let mut writer = stream.try_clone()?;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let Ok(frame) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
                continue;
            };
            match frame.get("method").and_then(|m| m.as_str()).unwrap_or("") {
                "initialize" => {
                    let _ =
                        writer.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":\"init\",\"result\":{}}\n");
                }
                "session/cancel" => {
                    let n = seen.fetch_add(1, Ordering::SeqCst);
                    let answer = ack
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(n)
                        .copied()
                        .unwrap_or(false);
                    if answer {
                        let _ = writer.write_all(
                            b"{\"jsonrpc\":\"2.0\",\"method\":\"session/update\",\
                              \"params\":{\"type\":\"turn_complete\"}}\n",
                        );
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// The fake daemon's thread, joined on drop so no test can leak it.
    struct SilentCancelDaemon {
        handle: Option<std::thread::JoinHandle<()>>,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    impl Drop for SilentCancelDaemon {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            if let Some(handle) = self.handle.take() {
                // Bounded: the thread polls every 5 ms and is never awaited
                // while it could block on a client.
                let _ = handle.join();
            }
        }
    }

    /// Write a `<data dir>/daemon.pid` record for `pid` that can NEVER match:
    /// the start time is the live process's own, minus one. Deriving it this way
    /// (rather than hardcoding a tick such as 1) makes "the record is stale" a
    /// proven fact instead of an assumption about where the process started in
    /// the boot timeline.
    fn record_a_stale_daemon_for_socket(socket: &Path, pid: u32) -> u64 {
        let live = crate::reaper::live_start_ticks(pid).expect("the fixture is live");
        // Any tick other than the live one proves the record is stale.
        // `wrapping_add` avoids an arithmetic edge case at u64::MAX.
        let impossible = live.wrapping_add(1);
        assert_ne!(
            impossible, live,
            "the stale tick must differ from the live one"
        );
        std::fs::write(
            socket.with_file_name("daemon.pid"),
            format!("{pid} {impossible}\n"),
        )
        .expect("write a stale daemon record");
        impossible
    }

    /// Write the `<data dir>/daemon.pid` record for `pid`, exactly the way the
    /// spawner writes it, so `daemon_pid_for_socket` reads what production
    /// reads.
    fn record_daemon_for_socket(socket: &Path, pid: u32) {
        let start = crate::reaper::live_start_ticks(pid).expect("the fixture is live");
        std::fs::write(
            socket.with_file_name("daemon.pid"),
            format!("{pid} {start}\n"),
        )
        .expect("write the daemon record");
    }

    /// Register THIS process as a consumer of the daemon behind `socket`,
    /// exactly as the production client does before it talks to the daemon.
    ///
    /// The stop decision reads the census of consumers, so a test that wants
    /// the daemon to be stopped has to be a client: a process that never
    /// registered cannot prove that nobody else is using the daemon, and
    /// the decision fails closed for it.
    fn acquire_lease_for(socket: &Path, daemon_pid: u32) {
        zoder_core::acquire_daemon_lease(socket, std::process::id(), daemon_pid)
            .expect("record this client's lease");
    }

    /// The incident, in its most common shape: the daemon is slow (or the turn
    /// already finished) and never acknowledges the cancel.
    ///
    /// Before the fix this was the FATAL path — the loop aborted with "cancel
    /// not confirmed" and the author's edits were never reported. After it:
    /// three bounded retries reach the wire, the cancel is settled as
    /// best-effort with a reason that names the retries AND the missing
    /// acknowledgement, and the session is retired so nothing re-asks.
    #[tokio::test]
    // The suite lock is held across an await on purpose: the reaper reads
    // the PROCESS-WIDE session list, so without it this test could pick up a
    // concurrent reaper test's session and fail that test at random.
    // `#[tokio::test]` is a current-thread runtime and the guard never moves
    // between threads, so the lock is sound here.
    #[allow(clippy::await_holding_lock)]
    async fn an_unconfirmed_cancel_is_retried_then_settled_best_effort() {
        let _lock = reap_test_lock();
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("engine.sock");
        let (server, attempts) =
            spawn_silent_cancel_daemon(&socket, std::sync::Arc::new(Mutex::new(Vec::new())));
        note_session("unconfirmed-probe");

        let started = Instant::now();
        let outcome = retry_unconfirmed_cancel(&socket, "unconfirmed-probe").await;
        let elapsed = started.elapsed();
        let settled = settle_unconfirmed_cancel(
            &socket,
            "unconfirmed-probe",
            outcome,
            "daemon did not acknowledge session/cancel within 1.5s",
        )
        .await;

        assert_eq!(
            outcome,
            UnconfirmedCancelOutcome::NeverAcknowledged(CANCEL_RETRY_ATTEMPTS),
            "a daemon that accepts every cancel and answers none is never acknowledged"
        );
        assert_eq!(
            settled.attempts,
            1 + CANCEL_RETRY_ATTEMPTS,
            "the first attempt plus every bounded retry must reach the wire"
        );
        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            CANCEL_RETRY_ATTEMPTS,
            "the fixture must have seen one session/cancel per retry, not a cached answer"
        );
        assert!(
            elapsed <= Duration::from_secs(20),
            "the retry loop must be bounded, not open-ended: took {elapsed:?}"
        );
        assert!(
            !settled.daemon_stopped,
            "no daemon pid was recorded for this socket, so nothing could be stopped"
        );
        assert_eq!(settled.daemon_pid, None);
        assert!(
            settled
                .reason
                .contains("cancel not acknowledged after 4 attempt(s)"),
            "the reason must count the attempts: {}",
            settled.reason
        );
        assert!(
            !settled.reason.contains("cancel not confirmed"),
            "a cleanup line must not carry the phrase the exit-code classifier \
             keys on as a run failure: {}",
            settled.reason
        );
        assert!(
            settled.reason.contains("never acknowledged"),
            "the reason must name the unacknowledged cancel: {}",
            settled.reason
        );
        assert!(
            settled
                .reason
                .contains("worktree is preserved, not discarded"),
            "the reason must say the work is not being thrown away: {}",
            settled.reason
        );
        assert!(
            !pending_sessions().contains(&"unconfirmed-probe".to_string()),
            "a settled cancel must be retired: nothing may re-ask it and fail the run again"
        );

        forget_session("unconfirmed-probe");
        drop(server);
    }

    /// A daemon that answers a LATER attempt (slow, not dead) is confirmed, and
    /// the session is reported as stopped rather than as unconfirmed.
    #[tokio::test]
    // The suite lock is held across an await on purpose: the reaper reads
    // the PROCESS-WIDE session list, so without it this test could pick up a
    // concurrent reaper test's session and fail that test at random.
    // `#[tokio::test]` is a current-thread runtime and the guard never moves
    // between threads, so the lock is sound here.
    #[allow(clippy::await_holding_lock)]
    async fn a_slow_daemon_is_confirmed_on_a_bounded_retry() {
        let _lock = reap_test_lock();
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("engine.sock");
        // First retry silent, second retry acks: exactly the "daemon was busy"
        // shape the incident left unproven.
        let (server, attempts) =
            spawn_silent_cancel_daemon(&socket, std::sync::Arc::new(Mutex::new(vec![false, true])));
        note_session("slow-daemon-probe");

        let outcome = retry_unconfirmed_cancel(&socket, "slow-daemon-probe").await;
        let settled =
            settle_unconfirmed_cancel(&socket, "slow-daemon-probe", outcome, "first not confirmed")
                .await;

        assert_eq!(
            outcome,
            UnconfirmedCancelOutcome::Confirmed(2),
            "a daemon that acks only the SECOND retry reports retry 2 (the counter is sealed \
             on the retry that succeeded, not on the first one)"
        );
        assert_eq!(
            settled.attempts, 3,
            "a cancel confirmed on retry 2 is three attempts (the caller's first + both \
             retries) — the count must be measured, never assumed"
        );
        assert!(
            settled.reason.contains("confirmed on retry 2 "),
            "the reason must name WHICH retry worked: {}",
            settled.reason
        );
        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "the retry must stop as soon as the daemon acknowledges"
        );
        assert!(!pending_sessions().contains(&"slow-daemon-probe".to_string()));

        forget_session("slow-daemon-probe");
        drop(server);
    }

    /// The daemon EXITED between the first cancel and the retries. The socket
    /// entry is gone, so the session died with it: that is a fact to report, not
    /// three more attempts against a path that does not exist (a stale socket
    /// path, applied to the retry path).
    #[tokio::test]
    // The suite lock is held across an await on purpose: the reaper reads
    // the PROCESS-WIDE session list, so without it this test could pick up a
    // concurrent reaper test's session and fail that test at random.
    // `#[tokio::test]` is a current-thread runtime and the guard never moves
    // between threads, so the lock is sound here.
    #[allow(clippy::await_holding_lock)]
    async fn a_daemon_that_exited_during_the_retries_is_reported_as_gone() {
        let _lock = reap_test_lock();
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("engine.sock");
        let (server, attempts) =
            spawn_silent_cancel_daemon(&socket, std::sync::Arc::new(Mutex::new(Vec::new())));
        // The daemon dies before any retry: the socket entry is unlinked.
        // The listener behind it is still bound to the now-unlinked path --
        // that is what "the daemon died without closing the socket" looks
        // like from here, and it is why the outcome is reported as gone rather
        // than as unconfirmed.
        std::fs::remove_file(&socket).expect("unlink the socket the way EndpointGuard does");
        note_session("exited-daemon-probe");

        let started = Instant::now();
        let outcome = retry_unconfirmed_cancel(&socket, "exited-daemon-probe").await;
        let settled = settle_unconfirmed_cancel(
            &socket,
            "exited-daemon-probe",
            outcome,
            "first not confirmed",
        )
        .await;

        assert_eq!(outcome, UnconfirmedCancelOutcome::DaemonGone(1));
        assert!(
            settled.reason.contains("lost its listener"),
            "the reason must name the vanished engine: {}",
            settled.reason
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "a gone daemon is not retried: the first ENOENT retry ends the sequence"
        );
        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "no cancel can reach a socket that does not exist"
        );

        forget_session("exited-daemon-probe");
        drop(server);
    }

    /// The session ALREADY FINISHED (its turn completed before the cancel
    /// arrived), so the daemon has nothing to acknowledge. With a recorded
    /// daemon pid the process is the last handle we hold: it is stopped by
    /// EXACT pid, and the report says so — the session cannot outlive the
    /// daemon that owns it.
    ///
    /// The client has to be a REGISTERED consumer of the daemon for the stop
    /// to be authorised: the decision is made from the census of consumers
    /// (is anybody else using this daemon?) and from the ownership record
    /// (is it ours to stop?). A client that never registered cannot prove
    /// that nobody else is using the daemon, so it fails closed — which is
    /// what the companion test below pins.
    #[tokio::test]
    // The suite lock is held across an await on purpose: the reaper reads
    // the PROCESS-WIDE session list, so without it this test could pick up a
    // concurrent reaper test's session and fail that test at random.
    // `#[tokio::test]` is a current-thread runtime and the guard never moves
    // between threads, so the lock is sound here.
    #[allow(clippy::await_holding_lock)]
    // The stand-in daemon is a real process that this test stops BY EXACT PID,
    // on purpose: waiting for it is not what the test is about, and the child
    // is gone by the time the pid is checked. It stays an unwaited zombie
    // until this test process exits, so zombie_processes is allowed here too.
    #[allow(clippy::zombie_processes)]
    async fn a_silent_daemon_is_stopped_by_exact_pid_as_the_last_resort() {
        let _lock = reap_test_lock();
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("engine.sock");

        // Stand-in daemon: a real process that ignores the socket entirely and
        // exits on its own long after any test budget, so a panic before the
        // cleanup below cannot orphan it and a slow settle cannot race the
        // fixture's own exit. The fix still has to stop it by pid; this only
        // bounds the damage if the fix regresses.
        let daemon = Command::new("/bin/sleep")
            .arg("300")
            .spawn()
            .expect("spawn the daemon fixture");
        let daemon_pid = daemon.id();
        let (server, _attempts) =
            spawn_silent_cancel_daemon(&socket, std::sync::Arc::new(Mutex::new(Vec::new())));
        record_daemon_for_socket(&socket, daemon_pid);
        // This process is a real client of the daemon: it registered itself
        // before it used it, and it is the only one.
        acquire_lease_for(&socket, daemon_pid);
        note_session("settled-session-probe");
        wait_until(|| alive(daemon_pid), "the daemon fixture to be running");

        assert_eq!(
            daemon_pid_for_socket(&socket),
            Some(daemon_pid),
            "precondition: the record names the live fixture"
        );
        let outcome = retry_unconfirmed_cancel(&socket, "settled-session-probe").await;
        let settled = settle_unconfirmed_cancel(
            &socket,
            "settled-session-probe",
            outcome,
            "first not confirmed",
        )
        .await;

        assert_eq!(
            outcome,
            UnconfirmedCancelOutcome::NeverAcknowledged(CANCEL_RETRY_ATTEMPTS)
        );
        assert_eq!(settled.daemon_pid, Some(daemon_pid));
        assert!(
            settled.daemon_stopped,
            "the daemon that would not acknowledge the cancel must be stopped by pid"
        );
        assert!(
            !alive(daemon_pid),
            "the exact pid named by the record must be gone"
        );
        assert!(
            settled.reason.contains("stopped by pid"),
            "the reason must say how the session was ended: {}",
            settled.reason
        );

        // Belt and braces on a failed assertion: never leave the fixture
        // behind. It is not ours to keep, so it is killed by exact pid.
        if alive(daemon_pid) {
            kill_exact(daemon_pid);
        }
        forget_session("settled-session-probe");
        drop(server);
    }

    /// A client that never REGISTERED may not stop the daemon, even when it
    /// is the only process on the host and the daemon will not answer.
    ///
    /// This is the fail-closed half of the decision, and it is the half that
    /// the old "no lease means stop it by pid" rule got wrong: a client whose
    /// lease write failed cannot prove that nobody else is using the daemon,
    /// and a daemon that somebody else IS using must not be torn down.
    #[tokio::test]
    // The suite lock is held across an await on purpose: the reaper reads
    // the PROCESS-WIDE session list, so without it this test could pick up a
    // concurrent reaper test's session and fail that test at random.
    // `#[tokio::test]` is a current-thread runtime and the guard never moves
    // between threads, so the lock is sound here.
    #[allow(clippy::await_holding_lock)]
    // The stand-in daemon is a real process, killed by exact pid at the end
    // of the test: the point of the test is that the REAPER leaves it alone.
    // It stays an unwaited zombie until this test process exits, so
    // zombie_processes is allowed here too.
    #[allow(clippy::zombie_processes)]
    async fn a_daemon_no_client_can_prove_is_alone_is_left_running() {
        let _lock = reap_test_lock();
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("engine.sock");

        let daemon = Command::new("/bin/sleep")
            .arg("300")
            .spawn()
            .expect("spawn the daemon fixture");
        let daemon_pid = daemon.id();
        let (server, _attempts) =
            spawn_silent_cancel_daemon(&socket, std::sync::Arc::new(Mutex::new(Vec::new())));
        record_daemon_for_socket(&socket, daemon_pid);
        // NO lease: this process never registered itself as a consumer.
        note_session("unregistered-client-probe");
        wait_until(|| alive(daemon_pid), "the daemon fixture to be running");

        let outcome = retry_unconfirmed_cancel(&socket, "unregistered-client-probe").await;
        let settled = settle_unconfirmed_cancel(
            &socket,
            "unregistered-client-probe",
            outcome,
            "first not confirmed",
        )
        .await;

        assert_eq!(settled.daemon_pid, Some(daemon_pid));
        assert!(
            !settled.daemon_stopped,
            "a client that never registered cannot prove the daemon is alone, so it must not stop it"
        );
        assert!(alive(daemon_pid), "the daemon must be left running");
        assert!(
            settled.reason.contains("left running"),
            "the reason must say the daemon was left running: {}",
            settled.reason
        );

        // Belt and braces on a failed assertion: never leave the fixture
        // behind.
        if alive(daemon_pid) {
            kill_exact(daemon_pid);
        }
        forget_session("unregistered-client-probe");
        drop(server);
    }

    /// A daemon record whose pid the kernel has since reused names nobody: the
    /// helper must refuse it rather than signal a stranger. This is the one
    /// dangerous direction, so it is pinned separately.
    #[test]
    fn a_stale_daemon_record_stops_no_process() {
        let _lock = reap_test_lock();
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("engine.sock");
        let bystander = spawn_sleeper(dir.path());
        // A record for the bystander's pid but a start time it provably does
        // not have: the live process is not the one the record describes.
        record_a_stale_daemon_for_socket(&socket, bystander);

        assert_eq!(
            daemon_pid_for_socket(&socket),
            None,
            "a record whose start time does not match the live process names nobody"
        );
        assert!(
            alive(bystander),
            "the bystander must not have been signalled"
        );
        kill_exact(bystander);
    }

    /// The fixture harness for the start-tick identity guard: record a live
    /// process's identity, then check what a stale record and a live record
    /// resolve to.
    #[test]
    fn stale_socket_records_name_nobody_and_live_records_name_the_pid() {
        let _lock = reap_test_lock();
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("engine.sock");
        let fixture = spawn_sleeper(dir.path());
        wait_until(|| alive(fixture), "the fixture to be running");

        record_a_stale_daemon_for_socket(&socket, fixture);
        assert_eq!(
            daemon_record_state(&socket),
            DaemonRecordState::RecycledPid(fixture),
            "a record whose start tick does not match names a recycled pid"
        );
        assert_eq!(
            daemon_pid_for_socket(&socket),
            None,
            "a stale record must name nobody"
        );

        record_daemon_for_socket(&socket, fixture);
        assert_eq!(
            daemon_record_state(&socket),
            DaemonRecordState::Live(fixture),
            "a record that still matches the live process names it"
        );
        assert_eq!(daemon_pid_for_socket(&socket), Some(fixture));

        kill_exact(fixture);
    }

    /// A STALE record is not an ABSENT one. When the recorded pid now belongs to
    /// a different process there is still a daemon alive somewhere — it is just
    /// not the one the record describes — so the settle line must say the record
    /// is stale and that no daemon was stopped, instead of claiming "no live
    /// daemon pid is recorded ... so it is left running", which states the
    /// opposite of what happened.
    #[tokio::test]
    // The suite lock is held across an await on purpose: the reaper reads
    // the PROCESS-WIDE session list, so without it this test could pick up a
    // concurrent reaper test's session and fail that test at random.
    // `#[tokio::test]` is a current-thread runtime and the guard never moves
    // between threads, so the lock is sound here.
    #[allow(clippy::await_holding_lock)]
    async fn a_stale_daemon_record_is_reported_as_stale_not_absent() {
        let _lock = reap_test_lock();
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("engine.sock");
        let bystander = spawn_sleeper(dir.path());
        let stale_ticks = record_a_stale_daemon_for_socket(&socket, bystander);
        assert_ne!(
            crate::reaper::live_start_ticks(bystander),
            Some(stale_ticks),
            "the record must be stale against the LIVE start time, not merely odd"
        );
        note_session("stale-record-probe");

        assert_eq!(
            daemon_record_state(&socket),
            DaemonRecordState::RecycledPid(bystander),
            "a record whose start time does not match names a recycled pid"
        );

        let settled = settle_unconfirmed_cancel(
            &socket,
            "stale-record-probe",
            UnconfirmedCancelOutcome::NeverAcknowledged(CANCEL_RETRY_ATTEMPTS),
            "first not confirmed",
        )
        .await;

        assert!(
            settled.reason.contains("record is stale"),
            "the stale record must be named as stale: {}",
            settled.reason
        );
        assert!(
            !settled.reason.contains("no live daemon pid is recorded"),
            "a stale record must not be reported as an absent one: {}",
            settled.reason
        );
        assert!(!settled.daemon_stopped, "nothing may be stopped by pid");
        assert_eq!(settled.daemon_pid, None);
        assert!(
            alive(bystander),
            "the bystander behind the recycled pid must not be signalled"
        );

        forget_session("stale-record-probe");
        kill_exact(bystander);
    }

    /// An ABSENT record says exactly that, and differs from the stale case.
    #[tokio::test]
    // The suite lock is held across an await on purpose: the reaper reads
    // the PROCESS-WIDE session list, so without it this test could pick up a
    // concurrent reaper test's session and fail that test at random.
    // `#[tokio::test]` is a current-thread runtime and the guard never moves
    // between threads, so the lock is sound here.
    #[allow(clippy::await_holding_lock)]
    async fn an_absent_daemon_record_is_reported_as_absent() {
        let _lock = reap_test_lock();
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("engine.sock");
        note_session("absent-record-probe");

        assert_eq!(daemon_record_state(&socket), DaemonRecordState::Missing);
        let settled = settle_unconfirmed_cancel(
            &socket,
            "absent-record-probe",
            UnconfirmedCancelOutcome::NeverAcknowledged(CANCEL_RETRY_ATTEMPTS),
            "first not confirmed",
        )
        .await;
        assert!(
            settled.reason.contains("no daemon record exists"),
            "an absent record must be named as absent: {}",
            settled.reason
        );
        assert!(
            !settled.reason.contains("record is stale"),
            "an absent record must not be reported as stale: {}",
            settled.reason
        );

        forget_session("absent-record-probe");
    }

    /// The warning still fires when it is true, and only for what a signal
    /// proves. A pass that killed something, or signalled something that
    /// outlived the grace, is work the agent was still producing; a pass that
    /// selected nothing found nothing, and a pass whose targets were already
    /// gone signalled nothing. The fix removes a false positive; it does not
    /// disarm the alarm.
    #[test]
    fn only_a_pass_that_signalled_new_processes_counts_as_producing_work() {
        let entry = Reaped {
            pid: 4242,
            comm: "sleep".to_string(),
            cwd: PathBuf::from("/tmp/nowhere-in-particular"),
            signal: ReapSignal::Term,
        };
        let killed = ReapOutcome {
            reaped: vec![entry.clone()],
            ..Default::default()
        };
        assert!(
            killed.signalled_new_work(),
            "a pass that killed the agent's leftover IS the agent producing work"
        );
        let survived = ReapOutcome {
            survivors: vec![entry.clone()],
            ..Default::default()
        };
        assert!(
            survived.signalled_new_work(),
            "a process we signalled and could not kill is still producing work"
        );
        assert!(
            !ReapOutcome::default().signalled_new_work(),
            "an empty pass found nothing"
        );
        let vanished = ReapOutcome {
            skipped: vec![entry],
            ..Default::default()
        };
        assert!(
            !vanished.signalled_new_work(),
            "a target that was gone before any signal is not work being produced"
        );
    }

    /// A converged teardown that really did kill something must still reap it,
    /// and must not dress the kill up as an unfinished teardown. This is the
    /// positive control for the missing-socket test above: the reap half of the
    /// teardown is untouched by the change.
    #[test]
    fn a_teardown_with_a_leftover_still_reaps_it_and_converges_in_one_round() {
        let _lock = reap_test_lock();
        let ws = Workspace::new();
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = absent_socket(&dir, "engine.sock");
        // The plan FIRST: a fixture that existed when the scope opened is not
        // ours, which is the whole ownership test.
        let plan = ReapPlan::new(
            &ws.cd,
            &ws.tmp_root,
            ws.daemon_pid_file(),
            Some(ws.daemon_binary()),
        )
        .expect("a reap plan for a real workspace");
        let leftover = spawn_sleeper(&ws.cd);
        wait_until(|| alive(leftover), "the fixture to be running");

        let report = teardown_rounds(&plan, Duration::from_millis(50), &socket);

        assert_eq!(
            report.rounds, 2,
            "kill, then a confirming round that finds nothing: the normal two rounds"
        );
        assert!(
            !report.producing_work,
            "a teardown that converged did not run out of rounds while working"
        );
        assert!(
            !alive(leftover),
            "the leftover must actually be reaped on the way past"
        );
    }

    /// `--no-reap` really means off, including on the `Drop` path: no cancel,
    /// no reap, no signal handlers. A user who asked for the scope to be off
    /// must not get a surprise `session/cancel` on the way out.
    #[test]
    fn no_reap_sends_no_cancel_on_drop() {
        let _lock = reap_test_lock();
        let ws = Workspace::new();
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("engine.sock");
        // Anything that opens this socket proves a cancel went out.
        let listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind");
        note_session("no-reap-probe");
        {
            let guard = ReapGuard::begin(&ws.cd, &ws.tmp_root, false);
            assert!(!guard.armed(), "--no-reap leaves the guard disarmed");
            // Dropping here must not touch the engine.
        }
        listener.set_nonblocking(true).expect("nonblocking");
        assert!(
            listener.accept().is_err(),
            "--no-reap must not open a connection to the engine on Drop"
        );
        SESSIONS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|id| id != "no-reap-probe");
    }

    /// A root of `/` would select every process on the host. Refuse it.
    #[test]
    fn a_root_of_slash_arms_nothing() {
        assert!(
            ReapPlan::new(
                Path::new("/"),
                Path::new("/"),
                PathBuf::from("/nonexistent/daemon.pid"),
                Some(PathBuf::from("/nonexistent/zeroclaw")),
            )
            .is_none(),
            "a / root must not produce a reap plan"
        );
    }

    /// The workspace and this run's scratch dir are in scope; the shared temp
    /// root, anything else, and `/` are not.
    #[test]
    fn plan_covers_the_cd_directory_and_this_runs_scratch_dir_only() {
        let ws = Workspace::new();
        let plan = ReapPlan::new(
            &ws.cd,
            &ws.tmp_root,
            ws.daemon_pid_file(),
            Some(ws.daemon_binary()),
        )
        .expect("plan");
        assert!(plan.owns_cwd(&ws.cd.join("src/lib.rs")));
        let scratch = plan
            .owned_roots
            .first()
            .expect("a dedicated scratch dir under the temp root");
        assert!(
            scratch.starts_with(&ws.tmp_root),
            "the scratch dir belongs inside the temp base"
        );
        assert!(
            plan.owns_cwd(&scratch.join("scratch.index")),
            "the run's own scratch dir is in scope"
        );
        assert!(
            !plan.owns_cwd(&ws.tmp_root),
            "the shared temp root itself must NOT be a reap root"
        );
        assert!(!plan.owns_cwd(&ws.outside()));
        assert!(!plan.owns_cwd(Path::new("/")));
    }

    /// The CLI flag has to exist on the subcommand, not just on the root.
    #[test]
    fn no_reap_is_a_real_cli_flag() {
        use clap::Parser;
        let on_loop = crate::Cli::try_parse_from(["zoder", "loop", "--no-reap"])
            .expect("loop accepts --no-reap");
        assert!(on_loop.no_reap, "--no-reap must set the flag");
        let on_rescue = crate::Cli::try_parse_from(["zoder", "rescue", "fix", "--no-reap"])
            .expect("rescue accepts --no-reap");
        assert!(on_rescue.no_reap, "global flag reaches rescue too");
        let default =
            crate::Cli::try_parse_from(["zoder", "loop", "task"]).expect("loop without the flag");
        assert!(!default.no_reap, "reaping is ON by default");
        assert!(enabled_for_cli(&default), "loop must reap by default");
        assert!(
            !enabled_for_cli(&on_loop),
            "--no-reap must disable loop reaping"
        );
        assert!(
            !enabled_for_cli(&on_rescue),
            "--no-reap must disable rescue reaping"
        );
    }

    /// The reap is silent when there is nothing to reap: no noise on a normal
    /// run that cleaned up after itself.
    #[test]
    fn a_clean_run_reaps_nothing() {
        let _lock = reap_test_lock();
        let ws = Workspace::new();
        let plan = ReapPlan::new(
            &ws.cd,
            &ws.tmp_root,
            ws.daemon_pid_file(),
            Some(ws.daemon_binary()),
        )
        .expect("plan");
        let outcome = reap(&plan, Duration::from_millis(50));
        assert!(
            outcome.reaped.is_empty() && outcome.skipped.is_empty() && outcome.survivors.is_empty(),
            "an empty workspace must produce no reaped, skipped or surviving processes"
        );
    }

    // -----------------------------------------------------------------------
    // The shared zeroclaw daemon (2026-10-21, a fleet job).
    // -----------------------------------------------------------------------

    /// The incident, at the reap scope. A `zeroclaw` daemon sits inside `-C`,
    /// same uid, started after the loop began — so every ownership rule in
    /// this file selects it — and an ordinary leftover sits right beside it.
    /// The daemon must survive; the leftover must not.
    ///
    /// Both fixtures are spawned AFTER the scope opens on purpose: a daemon
    /// that predated the loop would be spared by the start-time rule alone,
    /// which is exactly the loophole that let this through in the first
    /// place.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_shared_daemon_in_the_workspace_is_spared_and_an_ordinary_leftover_is_still_reaped() {
        let _lock = reap_test_lock();
        let ws = Workspace::new();
        let mut guard = ws.begin();
        let plan = guard.plan.clone().expect("armed guard has a plan");

        let daemon_exe = install_fake_zeroclaw(&ws.root(), "/bin/sh");
        let (mut daemon, helper) = spawn_fake_daemon(
            &daemon_exe,
            &ws.cd,
            &ws.outside(),
            &ws.cd.join("daemon-helper.pid"),
        );
        let daemon_pid = daemon.id();
        let leftover = spawn_sleeper(&ws.cd);
        wait_until(|| alive(leftover), "the ordinary fixture to be running");
        assert!(
            process_executable(daemon_pid)
                .is_some_and(|exe| executable_is_zeroclaw(&exe, &ws.daemon_binary())),
            "precondition: /proc/<pid>/exe must name the daemon, or this test proves nothing"
        );
        assert_eq!(
            proc_cwd(daemon_pid).as_deref(),
            Some(ws.cd.as_path()),
            "precondition: the daemon sits INSIDE -C, which is the whole incident"
        );

        let selected: Vec<u32> = scan(&plan).iter().map(|c| c.pid).collect();
        assert!(
            selected.contains(&leftover),
            "an ordinary leftover in -C started during the loop is ours to reap"
        );
        assert!(
            !selected.contains(&daemon_pid),
            "the shared daemon matches every ownership rule and must still be spared"
        );

        guard.finish();
        assert!(
            alive(daemon_pid),
            "SIGTERM'ing the shared daemon kills the agent of every other zoder on this host"
        );
        assert!(
            !alive(leftover),
            "the exemption is the daemon itself, not everything in the workspace"
        );

        kill_exact(daemon_pid);
        kill_exact(helper);
        let _ = daemon.wait();
        kill_exact(leftover);
    }

    /// Identity beats evidence. A daemon this process spawned is spared even
    /// when nothing about it looks like zeroclaw — which is the window
    /// between `spawn` returning and the executable being inspectable, and the
    /// window that matters, because that is when the reaper's first scan runs
    /// in a signal teardown.
    #[test]
    fn the_pid_this_zoder_spawned_is_spared_whatever_its_executable_is() {
        let _lock = reap_test_lock();
        let ws = Workspace::new();
        let mut guard = ws.begin();
        let plan = guard.plan.clone().expect("armed guard has a plan");
        let daemon = spawn_sleeper(&ws.cd);
        wait_until(|| alive(daemon), "the spawned fixture to be running");
        assert!(
            !process_executable(daemon)
                .is_some_and(|exe| executable_is_zeroclaw(&exe, &ws.daemon_binary())),
            "precondition: this fixture is /bin/sleep, not the zeroclaw binary"
        );

        let identity = (
            daemon,
            live_start_ticks(daemon).expect("a live fixture has a start time"),
        );
        note_daemon_identity(identity);
        assert!(daemon_spared_by_this_process(daemon));
        assert!(
            !scan(&plan).iter().any(|c| c.pid == daemon),
            "the pid this process handed out from spawn() is exempt by identity"
        );

        guard.finish();
        assert!(
            alive(daemon),
            "our own daemon child must survive our own reap"
        );

        // …and the exemption dies with it: a record for a pid whose process is
        // gone must not spare whoever the kernel hands that number to next.
        kill_exact(daemon);
        assert!(
            !daemon_spared_by_this_process(daemon),
            "a dead daemon must not leave a standing exemption behind"
        );
    }

    /// The cross-process arm: zoder records the daemon's identity next to the
    /// socket, so a reap scope in a DIFFERENT zoder process (another job's
    /// loop, while that job's daemon is serving it) can spare it too. Only
    /// the record is involved here — the fixture's executable is `sleep`.
    #[test]
    fn the_daemon_recorded_for_the_socket_is_spared_in_another_zoder_process() {
        let _lock = reap_test_lock();
        let ws = Workspace::new();
        let pidfile = ws.root().join("daemon.pid");
        // Scope FIRST, daemon second — twice over: `plan` reads the record
        // that will name the daemon, `without_record` reads a pid file that
        // does not exist. A fixture that predates a scope is excluded by the
        // start-time rule whatever the record says, so both scopes have to be
        // open before the fixture is spawned or the assertions prove nothing.
        let plan = ReapPlan::new(
            &ws.cd,
            &ws.tmp_root,
            pidfile.clone(),
            Some(ws.daemon_binary()),
        )
        .expect("plan");
        let without_record = ReapPlan::new(
            &ws.cd,
            &ws.tmp_root,
            ws.daemon_pid_file(),
            Some(ws.daemon_binary()),
        )
        .expect("plan");
        let daemon = spawn_sleeper(&ws.cd);
        wait_until(|| alive(daemon), "the recorded fixture to be running");
        let identity = (
            daemon,
            live_start_ticks(daemon).expect("a live fixture has a start time"),
        );
        std::fs::write(&pidfile, format!("{} {}\n", identity.0, identity.1))
            .expect("record the daemon identity");
        assert_eq!(crate::read_daemon_record(&pidfile), Some(identity));

        assert!(
            !scan(&plan).iter().any(|c| c.pid == daemon),
            "the daemon recorded for the socket must be spared by another process's reap"
        );
        // …and the fixture is genuinely eligible, so the assertion above is
        // about the record and not about a process nobody would have reaped:
        // a scope that never saw a record treats it as an ordinary candidate.
        assert!(
            scan(&without_record).iter().any(|c| c.pid == daemon),
            "precondition: with no record at all this fixture is an ordinary reap candidate"
        );

        kill_exact(daemon);
    }

    /// A record the kernel has outgrown must spare nobody. The daemon died,
    /// nobody cleared `<data dir>/daemon.pid`, and the pid has since been
    /// handed to an ordinary agent leftover in this workspace: honouring the
    /// stale record would spare a stranger, which is the one thing an
    /// identity-based exemption must never do.
    #[test]
    fn a_stale_daemon_record_spares_nobody_after_the_pid_is_reused() {
        let _lock = reap_test_lock();
        let ws = Workspace::new();
        let pidfile = ws.root().join("daemon.pid");
        // The scope opens FIRST: a process that already existed when it did
        // would be spared by the start-time rule, and this test would prove
        // nothing about the stale record.
        let plan = ReapPlan::new(
            &ws.cd,
            &ws.tmp_root,
            pidfile.clone(),
            Some(ws.daemon_binary()),
        )
        .expect("plan");
        let stranger = spawn_sleeper(&ws.cd);
        wait_until(|| alive(stranger), "the fixture to be running");
        let live = live_start_ticks(stranger).expect("a live fixture has a start time");
        // Same pid, a start time that is demonstrably not this process's.
        std::fs::write(&pidfile, format!("{} {}\n", stranger, live.wrapping_add(1)))
            .expect("record a stale identity");

        assert!(
            scan(&plan).iter().any(|c| c.pid == stranger),
            "a record whose start time does not match the live process is a recycled pid, \
             not the daemon: the process it now names must stay reapable"
        );
        reap(&plan, Duration::from_millis(50));
        assert!(!alive(stranger), "the recycled-pid stranger is reaped");

        if alive(stranger) {
            kill_exact(stranger);
        }
    }

    /// The fixture harness for the start-tick guard: record a live process's
    /// identity at one tick, then check the exemption when the record's tick
    /// matches and when it does not.
    #[test]
    fn daemon_exemption_records_and_refuses_stale_ticks() {
        let _lock = reap_test_lock();
        let dir = tempfile::tempdir().expect("tempdir");
        let pidfile = dir.path().join("daemon.pid");
        let fixture = spawn_sleeper(dir.path());
        wait_until(|| alive(fixture), "the fixture to be running");
        let live_tick = live_start_ticks(fixture).expect("the fixture is live");

        // The exempting record: live pid, live tick.
        std::fs::write(&pidfile, format!("{fixture} {live_tick}\n"))
            .expect("record the live identity");
        let mut recorded = None;
        let fake = install_fake_zeroclaw(dir.path(), "/bin/sh");
        assert_eq!(
            daemon_exemption(fixture, &mut recorded, &pidfile, Some(&fake)),
            Some(DaemonExemption::Recorded),
            "a record whose start tick matches the live process must exempt it"
        );

        // The stale record: the same pid, a tick it does not have. The live
        // process stays exempt from nothing by this record — the exemption
        // must not fire, and the fixture must survive.
        std::fs::write(
            &pidfile,
            format!("{fixture} {}\n", live_tick.wrapping_add(1)),
        )
        .expect("record a stale tick");
        let mut recorded = None;
        assert_eq!(
            daemon_exemption(fixture, &mut recorded, &pidfile, Some(&fake)),
            None,
            "a record whose start tick does not match must spare nobody"
        );
        assert!(
            alive(fixture),
            "a stale record must not exempt, kill, or otherwise disturb the fixture"
        );

        kill_exact(fixture);
    }

    /// Zombie states Z/X read as dead: `alive()` returns false even though
    /// the pid still exists in the process table.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_zombie_or_dead_state_reads_as_not_alive() {
        let _lock = reap_test_lock();
        let dir = tempfile::tempdir().expect("tempdir");
        let child = spawn_sleeper(dir.path());
        wait_until(|| alive(child), "the fixture to be running");
        assert!(alive(child));

        // Kill it; until the test reaps it, it is a zombie (Z).
        kill_exact(child);
        // After kill_exact, the process is gone. If it were still a zombie,
        // alive() would still return false because zombie_processes would
        // have been allowed. Instead, assert the state directly:
        if let Some(stat) = read_stat(child) {
            assert!(
                stat.state == "Z" || stat.state == "X",
                "a killed fixture must be Z, X, or gone: {:?}",
                stat.state
            );
        }
    }

    /// A pid file that is empty, non-numeric, names init/pid 0, or carries a
    /// pid with no start time spares nobody: it must not be able to silence
    /// the reap wholesale, and a pid-only record is refused for the same
    /// reason a stale one is — it cannot be checked against anything.
    #[test]
    fn a_garbage_daemon_record_spares_nobody() {
        let _lock = reap_test_lock();
        let ws = Workspace::new();
        let pidfile = ws.root().join("daemon.pid");
        // Scope first, fixture second, so the fixture is reapable for the
        // reason under test and not because it predates the run.
        let plan = ReapPlan::new(
            &ws.cd,
            &ws.tmp_root,
            pidfile.clone(),
            Some(ws.daemon_binary()),
        )
        .expect("plan");
        let leftover = spawn_sleeper(&ws.cd);
        wait_until(|| alive(leftover), "the fixture to be running");
        let live = live_start_ticks(leftover).expect("a live fixture has a start time");
        for junk in [
            "",
            "   ",
            "not-a-pid",
            "0",
            "1",
            "-5",
            "4294967296",
            &format!("{leftover}"),
            &format!("{leftover} not-a-tick"),
            &format!("{leftover} 0 1 2 3"),
        ] {
            std::fs::write(&pidfile, format!("{junk}\n")).expect("write junk");
            assert_eq!(
                crate::read_daemon_record(&pidfile),
                None,
                "{junk:?} must not parse as a daemon identity"
            );
        }
        // A record naming a live pid with its REAL start time does parse —
        // and is honoured, which is what makes the refusals above meaningful.
        std::fs::write(&pidfile, format!("{leftover} {live}\n")).expect("write junk");
        assert_eq!(crate::read_daemon_record(&pidfile), Some((leftover, live)));

        std::fs::write(&pidfile, "0 12345\n").expect("write junk");
        assert!(
            scan(&plan).iter().any(|c| c.pid == leftover),
            "an unusable daemon record must not turn the reap off"
        );

        reap(&plan, Duration::from_millis(50));
        assert!(!alive(leftover), "an ordinary leftover is still reaped");
        kill_exact(leftover);
    }

    /// The daemon's CHILDREN are not exempt. They are the tool shells the
    /// agent starts — the 368 `yes` generators of that incident — so a
    /// blanket "skip the daemon's subtree" exemption would undo the reaper
    /// while fixing this.
    #[test]
    fn the_shared_daemons_own_children_in_the_workspace_are_still_reaped() {
        let _lock = reap_test_lock();
        let ws = Workspace::new();
        let guard = ws.begin();
        let plan = guard.plan.clone().expect("armed guard has a plan");

        let daemon_exe = install_fake_zeroclaw(&ws.root(), "/bin/sh");
        let pidfile = ws.cd.join("daemon-child.pid");
        let mut daemon = Command::new(&daemon_exe)
            .arg("-c")
            .arg(daemon_script(&pidfile))
            .current_dir(&ws.cd)
            .spawn()
            .expect("spawn the fake daemon");
        let daemon_pid = daemon.id();
        let agent_child = read_pidfile(&pidfile);
        wait_until(
            || alive(daemon_pid) && alive(agent_child),
            "the daemon and its agent child to be running",
        );

        let selected: Vec<u32> = scan(&plan).iter().map(|c| c.pid).collect();
        assert!(
            !selected.contains(&daemon_pid),
            "the daemon process itself is spared"
        );
        assert!(
            selected.contains(&agent_child),
            "the tool shell the agent started is an ordinary orphan and must be reaped"
        );

        let outcome = reap(&plan, Duration::from_millis(50));
        assert!(
            !alive(agent_child),
            "the daemon's leftovers in the workspace are exactly what the reap is for"
        );
        // The daemon is not merely spared from selection: it appears in no
        // reap outcome at all, not even as a survivor or a recycled skip.
        for entry in outcome
            .reaped
            .iter()
            .chain(outcome.skipped.iter())
            .chain(outcome.survivors.iter())
        {
            assert_ne!(
                entry.pid, daemon_pid,
                "the daemon must never be signalled, not even to find out it is gone"
            );
        }
        // The fixture daemon exits of its own accord once its last child is
        // gone, which is why its survival is asserted in
        // `a_shared_daemon_in_the_workspace_is_spared_and_...` instead.

        kill_exact(daemon_pid);
        let _ = daemon.wait();
    }

    /// …and the other direction: a process the daemon runs for SOMEONE ELSE
    /// is not ours. Its cwd is another job's workspace, which is outside
    /// `-C`, so the ownership test never reaches it — the exemption is not
    /// what protects it, and the reap must not start treating the daemon's
    /// whole subtree as fair game because of this fix.
    #[test]
    fn a_leftover_of_another_session_served_by_the_same_daemon_is_untouched() {
        let _lock = reap_test_lock();
        let ws = Workspace::new();
        let mut guard = ws.begin();
        let plan = guard.plan.clone().expect("armed guard has a plan");

        let daemon_exe = install_fake_zeroclaw(&ws.root(), "/bin/sh");
        let pidfile = ws.outside().join("other-session.pid");
        let mut daemon = Command::new(&daemon_exe)
            .arg("-c")
            .arg(daemon_script(&pidfile))
            .current_dir(ws.outside())
            .spawn()
            .expect("spawn the fake daemon");
        let daemon_pid = daemon.id();
        let other_sessions_leftover = read_pidfile(&pidfile);
        // …and one ordinary leftover of OUR OWN, so the run proves both halves
        // at once: the reap still works (this one dies) and it stops at the
        // boundary of this run's workspace (the other session's survives).
        // Without it, an implementation that blanket-spared the daemon's whole
        // subtree would pass this test.
        let ours = spawn_sleeper(&ws.cd);
        wait_until(
            || alive(daemon_pid) && alive(other_sessions_leftover) && alive(ours),
            "the daemon, the other session's leftover and our own to be running",
        );

        let selected: Vec<u32> = scan(&plan).iter().map(|c| c.pid).collect();
        assert!(
            !selected.contains(&daemon_pid) && !selected.contains(&other_sessions_leftover),
            "neither the daemon nor another session's leftover is in this run's scope"
        );
        assert!(
            selected.contains(&ours),
            "precondition: our own leftover in -C is a candidate, so the reap is armed"
        );

        guard.finish();
        assert!(
            alive(other_sessions_leftover),
            "a concurrent session's agent must not be killed by our teardown"
        );
        assert!(!alive(ours), "and our own workspace is still reaped");

        kill_exact(daemon_pid);
        kill_exact(other_sessions_leftover);
        kill_exact(ours);
        let _ = daemon.wait();
    }

    /// Executable identity is the exact binary, not a name and not a directory.
    /// A copy an agent drops in the workspace being reaped is the realistic
    /// leak for a name check, and it is exactly the process that must be reaped.
    #[test]
    fn the_executable_arm_matches_the_daemon_binary_and_not_its_name() {
        let dir = tempfile::tempdir().expect("tempdir");
        let installed = dir.path().join("zeroclaw");
        let link = dir.path().join("zeroclaw-link");
        let decoy_dir = dir.path().join("workspace");
        let decoy = decoy_dir.join("zeroclaw");
        let other = dir.path().join("zeroclaw.bak-20261011");
        std::fs::create_dir_all(&decoy_dir).expect("decoy dir");
        for path in [&installed, &decoy, &other] {
            std::fs::write(path, b"#!/bin/sh\nexit 0\n").expect("fixture binary");
        }
        std::os::unix::fs::symlink(&installed, &link).expect("symlinked install");

        assert!(executable_is_zeroclaw(&installed, &installed));
        // A symlinked install (`~/.local/bin/zeroclaw` -> the real binary) names
        // the same FILE, and /proc/<pid>/exe always names the resolved file.
        assert!(executable_is_zeroclaw(&link, &installed));
        // Right name, different file: an agent's copy in its own workspace.
        assert!(!executable_is_zeroclaw(&decoy, &installed));
        assert!(!executable_is_zeroclaw(&other, &installed));
        assert!(!executable_is_zeroclaw(Path::new("zeroclaw"), &installed));
        assert!(!executable_is_zeroclaw(Path::new("/"), &installed));
    }

    /// The executable arm spares the daemon by the exact file the spawn
    /// resolves. With no target there is nothing to spare it BY: the arm
    /// must not fall back to the name, and it must spare nothing at all.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_executable_arm_needs_a_target() {
        let dir = tempfile::tempdir().expect("tempdir");
        let installed = install_fake_zeroclaw(dir.path(), "/bin/sh");
        let (mut daemon, helper) = spawn_fake_daemon(
            &installed,
            dir.path(),
            dir.path(),
            &dir.path().join("helper.pid"),
        );
        let pid = daemon.id();
        let absent = dir.path().join("absent-daemon.pid");

        let mut recorded = None;
        assert_eq!(
            daemon_exemption(pid, &mut recorded, &absent, Some(&installed)),
            Some(DaemonExemption::Executable),
            "the executable arm must spare the daemon binary itself"
        );

        let mut recorded = None;
        assert_eq!(
            daemon_exemption(pid, &mut recorded, &absent, None),
            None,
            "an exemption with no target must spare nothing by path"
        );

        kill_exact(helper);
        let _ = daemon.kill();
        let _ = daemon.wait();
    }

    /// The exit path as a test can drive it: the same
    /// [`cancel_sessions_blocking_with_cleanup`] -> [`teardown_rounds`]
    /// sequence [`cancel_then_reap`] and `Drop` run, pointed at a fixture
    /// socket instead of the engine's.
    ///
    /// The point of driving the real sequence rather than the cancel alone is
    /// that the incident was about the WHOLE exit path: the cancel, the reap
    /// that follows it, and which of the two the run's result is read from.
    async fn cancel_exit_path(ws: &Workspace, socket: &Path, budget: Duration) -> TeardownReport {
        // What `cancel_then_reap` does first. Settled sessions are filtered
        // out of its snapshot before it asks anyone; that is the behaviour
        // under test.
        let async_cleanup = cancel_recorded_sessions_with_cleanup(socket, budget).await;
        // What `ReapGuard::finish` does next. The guard is built and then
        // disarmed by hand so its own `Drop` (which would run a SECOND
        // teardown) cannot fire: `finish` is what the caller measures.
        let mut guard = ReapGuard::begin_with(
            &ws.cd,
            &ws.tmp_root,
            true,
            ws.daemon_pid_file(),
            Some(ws.daemon_binary()),
        );
        let plan = guard.plan.clone().expect("an armed guard has a plan");
        guard.finished = true;
        let mut report = teardown_rounds(&plan, Duration::from_millis(50), socket);
        report.exit_cleanup = merge_cleanup(report.exit_cleanup, async_cleanup);
        report
    }

    // -----------------------------------------------------------------------
    // The exit-path cancel for a run that already FINISHED.
    //
    // Measured 2026-11-05 (every Hive zoder job that delivered its commits):
    // the run's last words were
    //   `[zoder] session <id> cancel not acknowledged after N attempt(s)
    //    (daemon did not acknowledge session/cancel within 4.99s)`
    // repeated once per session, and the process exited 50. A turn that has
    // ALREADY ended -- completed, result delivered -- is never acknowledged by
    // the daemon (there is no turn left to cancel), so the exit path waited a
    // full settle budget per session, said "not confirmed", and the Hive
    // worker read the run as a failure. Finished work landed in needs-review.
    //
    // The exit path now asks a session whose turn already SETTLED nothing at
    // all, and reports an unacknowledged cancel for an unsettled session as
    // best-effort cleanup at warn level. The exit code is the loop's own
    // result and never the cleanup's outcome.
    // -----------------------------------------------------------------------

    /// A settled session is never asked: the exit path sees a completed turn,
    /// skips the cancel, and returns at once instead of blocking for the
    /// settle budget. This is the incident's second half -- the blocking
    /// `Drop` path is the one that ran it.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_settled_session_is_not_asked_to_cancel_on_the_exit_path() {
        let _lock = reap_test_lock();
        let ws = Workspace::new();
        let socket = ws.cd.join("engine.sock");
        let (server, attempts) =
            spawn_silent_cancel_daemon(&socket, std::sync::Arc::new(Mutex::new(Vec::new())));
        note_session("settled-turn");
        note_session_settled("settled-turn");

        let started = Instant::now();
        let report = cancel_exit_path(&ws, &socket, REAP_CANCEL_BUDGET).await;
        let elapsed = started.elapsed();

        // The daemon thread counts the connections it served.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a turn that already ended must not be asked to cancel"
        );
        assert!(
            report.exit_cleanup_silent(),
            "a settled session is not a failed cleanup: {report:?}"
        );
        // The full teardown still runs (it reaps whatever the agent left), so
        // the bound is the teardown's own grace, NOT the cancel budget the
        // old code spent on a session that had nothing to cancel.
        assert!(
            elapsed < REAP_CANCEL_BUDGET,
            "a settled session must not cost the settle budget: {elapsed:?}"
        );
        forget_session("settled-turn");
        drop(server);
    }

    /// The mirror case, and the one that must not regress: a session whose
    /// turn never settled is still asked. The daemon acknowledges here, so the
    /// cancel is confirmed exactly as before.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn an_unsettled_session_is_still_cancelled_and_an_ack_confirms_it() {
        let _lock = reap_test_lock();
        let ws = Workspace::new();
        let socket = ws.cd.join("engine.sock");
        let ack = std::sync::Arc::new(Mutex::new(Vec::new()));
        ack.lock().unwrap_or_else(|e| e.into_inner()).push(true);
        let (server, attempts) = spawn_silent_cancel_daemon(&socket, ack);
        note_session("unsettled-acked");

        let report = cancel_exit_path(&ws, &socket, REAP_CANCEL_BUDGET).await;

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "an unsettled session must still be asked exactly once here"
        );
        assert!(
            report.exit_cleanup_silent(),
            "a confirmed cancel is quiet: {report:?}"
        );
        assert!(
            engine_cancelled("unsettled-acked"),
            "the confirmed cancel must retire the session"
        );
        forget_session("unsettled-acked");
        drop(server);
    }

    /// The shape the fleet measured: an unsettled session whose daemon never
    /// acknowledges. The cancel is best-effort cleanup -- it may say so, at
    /// warn level and with the settled-or-did-not-ack wording -- but it must
    /// never be reported as an error-level failure and must never touch the
    /// exit code.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn an_unsettled_session_whose_cancel_is_never_acked_is_a_warning_only() {
        let _lock = reap_test_lock();
        let ws = Workspace::new();
        let socket = ws.cd.join("engine.sock");
        let (server, attempts) =
            spawn_silent_cancel_daemon(&socket, std::sync::Arc::new(Mutex::new(Vec::new())));
        note_session("unsettled-silent");

        let report = cancel_exit_path(
            &ws,
            &socket,
            // A window short enough to spend, so the test does not wait out
            // the production budget for a daemon that will never answer.
            Duration::from_millis(150),
        )
        .await;

        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            attempts.load(std::sync::atomic::Ordering::SeqCst) >= 1,
            "the daemon must still be asked before the cancel is written off"
        );
        // The cleanup outcome is NOT a run failure. The line that says so is
        // the one this test exists to stop: the fleet's exit code came from it.
        assert!(
            !report.cleanup_failed_the_run(),
            "an unacknowledged cancel is cleanup, never a run failure: {report:?}"
        );
        assert_eq!(
            report.exit_cleanup,
            ExitCleanup::Unconfirmed,
            "an unanswered cancel is reported as unconfirmed cleanup: {report:?}"
        );
        assert!(
            !report.exit_cleanup_silent(),
            "an unanswered cancel is worth ONE warning line: {report:?}"
        );
        forget_session("unsettled-silent");
        drop(server);
    }

    /// The incident's exit-code door: a CLEANUP line reaching the error
    /// classifier.
    ///
    /// The 2026-11-05 exit codes came from the reaper's unconfirmed-cancel
    /// line being classified as the run's failure. The settled-session path no
    /// longer prints it, and the unsettled best-effort line no longer carries
    /// the phrase `classify_message` keys on. Pin BOTH halves against the
    /// classifier the process exit code is read from, so neither half can
    /// re-introduce a line that classifies as a run failure:
    ///
    /// * the best-effort cleanup line names the unacknowledged cancel but must
    ///   classify as NOTHING (or at most a code that is not the cleanup's own
    ///   invention) — it is WARN-level cleanup, not the loop's result;
    /// * an in-band author cancel that genuinely was never acknowledged (the
    ///   loop's OWN cancel of a timed-out turn) still classifies as
    ///   `CancelUnconfirmed`, because THERE it is a fact about the run.
    #[test]
    fn a_cleanup_line_never_classifies_as_the_runs_failure_but_an_in_band_cancel_does() {
        let _lock = reap_test_lock();
        // The exact line the exit path prints for an unsettled session whose
        // daemon never acknowledged (see `settle_unconfirmed_cancel`).
        let cleanup_line = "session aaaa-bbbb cancel not acknowledged after 3 attempt(s) \
                            (daemon did not acknowledge session/cancel within 4.99s); the \
                            daemon never acknowledged it (a turn that already settled does not \
                            ack a cancel, and a slow daemon can outlast every retry) and no \
                            daemon record exists for this socket, so there is no process to \
                            stop. Treated as best-effort cleanup: the worktree is preserved, \
                            not discarded, and whatever the agent left running in the \
                            workspace is still reaped";
        assert!(
            !crate::failure::classify_message(cleanup_line)
                .is_some_and(|(code, _)| code == crate::failure::FailureCode::CancelUnconfirmed),
            "a cleanup line must never classify as the run's failure: {cleanup_line}"
        );
        // And it must not classify as ANY run failure at all: the cleanup's
        // job is done by the time the loop's result exists.
        let cleanup_classification = crate::failure::classify_message(cleanup_line);
        assert!(
            cleanup_classification.is_none(),
            "a cleanup line must not classify as any failure: {cleanup_line:?} -> \
             {cleanup_classification:?}"
        );

        // The in-band counterpart, where the unacknowledged cancel IS a fact
        // about the run: the loop's own watchdog cancel of a timed-out turn.
        const UNCONFIRMED_MARKER: &str = crate::agentic::AUTHOR_CANCEL_UNCONFIRMED_MARKER;
        let in_band = format!("{UNCONFIRMED_MARKER}cancellation deadline exceeded");
        assert_eq!(
            crate::failure::classify_message(&in_band),
            Some((crate::failure::FailureCode::CancelUnconfirmed, None)),
            "the loop's own unconfirmed author cancel must still classify as a run failure"
        );
    }

    /// The cleanup outcome is data, and NOTHING about it may reach the exit
    /// code. The incident's exit 50 came from the unconfirmed-cancel path, so
    /// the shape that must be impossible is "the loop resolved and the process
    /// still failed". This pins the invariant on the classification the loop
    /// itself uses: a resolved run has NO failure, so nothing the reaper
    /// records as best-effort cleanup can supply one.
    #[test]
    fn the_exit_code_is_the_loop_result_never_the_cleanup_outcome() {
        let _lock = reap_test_lock();
        // A resolved loop has no failure to classify, whatever its teardown
        // went through: the exit code follows from `resolved` alone.
        let report = TeardownReport {
            exit_cleanup: ExitCleanup::Unconfirmed,
            ..TeardownReport::default()
        };
        assert!(
            !report.cleanup_failed_the_run(),
            "the resolved-run teardown is cleanup, not a failure: {report:?}"
        );
        // And a CONFIRMED teardown is equally silent: the cleanup's job is to
        // stop the agent, and a success there is not news either.
        let confirmed = TeardownReport {
            exit_cleanup: ExitCleanup::Confirmed,
            ..TeardownReport::default()
        };
        assert!(
            confirmed.exit_cleanup_silent() && !confirmed.cleanup_failed_the_run(),
            "a confirmed cleanup is quiet: {confirmed:?}"
        );
        // A deadline-reached run is a fact about the LOOP, and no teardown
        // outcome can stand in for it. The two live in different places: the
        // loop's `deadline_hit` decides its own code, and this report carries
        // no deadline field at all.
        let overdue = TeardownReport {
            exit_cleanup: ExitCleanup::Confirmed,
            producing_work: false,
            ..TeardownReport::default()
        };
        assert!(
            overdue.exit_cleanup_silent() && !overdue.cleanup_failed_the_run(),
            "a clean teardown of a deadline-reached run still reports the deadline: {overdue:?}"
        );
    }

    /// A connect failure is NOT a confirmed cancel.
    ///
    /// The engine being UNREACHABLE retires the session from later rounds --
    /// there is no daemon left to ask -- but it proves nothing was cancelled.
    /// Recording `Confirmed` there told the report that a cancel had been
    /// acknowledged when none was ever put on the wire: a silent lie in the
    /// only field the exit-path log reads. `NothingToDo` is the honest value:
    /// no cancel was sent, so the cleanup has nothing to report.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn an_unreachable_engine_does_not_report_a_confirmed_cancel() {
        let _lock = reap_test_lock();
        let ws = Workspace::new();
        // No listener is ever bound here, so `connect` fails with ENOENT --
        // the errno that PROVES no daemon is listening.
        let socket = ws.cd.join("no-such-engine.sock");
        note_session("unreachable-session");

        let (_, cleanup) =
            cancel_sessions_blocking_with_cleanup(&socket, &["unreachable-session".into()]);

        assert_eq!(
            cleanup,
            ExitCleanup::NothingToDo,
            "an unreachable engine sent no cancel, so nothing was confirmed: {cleanup:?}"
        );
        assert!(
            !engine_cancelled("unreachable-session"),
            "a session we never reached must not be recorded as cancelled"
        );
        forget_session("unreachable-session");
    }

    /// The settled lookup accepts the same spellings the recorder does.
    ///
    /// `note_session_settled` trims before it inserts; `session_settled` read
    /// the raw string. A caller that passed the id with the whitespace the
    /// recorder stripped would miss a session that IS settled -- and then ask
    /// the daemon to cancel a turn that already ended, which is the very
    /// 2026-11-05 wait this fix exists to remove. One normalisation, applied
    /// on both sides.
    #[test]
    fn a_settled_lookup_tolerates_the_same_whitespace_the_recorder_trims() {
        let _lock = reap_test_lock();
        note_session_settled("  padded-session \n");
        assert!(
            session_settled("padded-session"),
            "an id recorded with padding must be found by its clean spelling"
        );
        assert!(
            session_settled("  padded-session \n"),
            "and by the padded spelling, since the lookup normalises too"
        );
        SETTLED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove("padded-session");
    }

    /// Every session filter is defended against a padded id, not just the ones
    /// fed by `note_session`.
    ///
    /// `note_session` trims, so `SESSIONS` holds clean ids today -- but the
    /// filters compared a raw id against sets whose members come from FOUR
    /// different recorders, and only some of them normalised. A single recorder
    /// that stored padding (as `mark_unreachable` and `mark_cancelled` did)
    /// would make a settled session slip through, be asked to cancel a turn
    /// that already ended, and spend the full settle budget printing the
    /// 2026-11-05 line. This pins the invariant at the point of comparison, so
    /// it holds for a recorder that regresses -- which is what these fields
    /// are: an internal boundary, not a guarantee the caller can see.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_padded_id_in_the_session_list_is_still_filtered_everywhere() {
        let _lock = reap_test_lock();
        let ws = Workspace::new();
        let socket = ws.cd.join("engine.sock");
        let (server, attempts) =
            spawn_silent_cancel_daemon(&socket, std::sync::Arc::new(Mutex::new(Vec::new())));

        // Bypass `note_session` and plant padding the recorder would strip.
        SESSIONS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push("  padded-settled \n".to_string());
        note_session_settled("padded-settled");

        // 1. The exit-path snapshot.
        assert!(
            !pending_sessions()
                .iter()
                .any(|id| id.trim() == "padded-settled"),
            "a settled session must not be pending, whatever padding its id carries"
        );

        // 2. The whole exit path, which is what the fleet measures.
        let report = cancel_exit_path(&ws, &socket, REAP_CANCEL_BUDGET).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a settled session must not be asked to cancel, padding or not"
        );
        assert!(
            report.exit_cleanup_silent(),
            "and it must not turn the cleanup into a failure: {report:?}"
        );

        SESSIONS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|id| id.trim() != "padded-settled");
        SETTLED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove("padded-settled");
        drop(server);
    }

    /// The five sets (`SESSIONS`, `CANCELLED`, `SETTLED`, `UNREACHABLE`,
    /// `UNIDENTIFIED_DAEMON`) all normalise the id the same way: trimmed before
    /// insert, so one session has one spelling in every set.
    #[test]
    fn every_session_set_normalises_the_id_the_same_way() {
        let _lock = reap_test_lock();
        note_session("  normalise-me \t");
        note_session_settled("  normalise-me \t");
        mark_cancelled("  normalise-me \t");
        assert!(mark_unreachable("  normalise-me \t"));
        assert!(mark_unidentified_daemon("  normalise-me \t"));

        let cancelled = CANCELLED.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let unreachable = UNREACHABLE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let settled = SETTLED.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let unidentified = UNIDENTIFIED_DAEMON
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let sessions = SESSIONS.lock().unwrap_or_else(|e| e.into_inner()).clone();

        for (name, set) in [
            ("CANCELLED", &cancelled),
            ("UNREACHABLE", &unreachable),
            ("SETTLED", &settled),
            ("UNIDENTIFIED_DAEMON", &unidentified),
        ] {
            assert!(
                set.contains("normalise-me"),
                "{name} must hold the trimmed id, not {:?}",
                set.iter()
                    .filter(|s| s.contains("normalise"))
                    .collect::<Vec<_>>()
            );
            assert!(
                !set.iter().any(|s| s != s.trim()),
                "{name} must not hold a padded id"
            );
        }
        assert!(
            sessions.iter().any(|s| s == "normalise-me"),
            "SESSIONS must hold the trimmed id"
        );
        assert_eq!(unreachable_session_count(), 1);
        assert_eq!(unidentified_daemon_count(), 1);

        forget_session("normalise-me");
        assert!(
            !session_settled("normalise-me"),
            "and `forget_session` clears SETTLED"
        );
        assert!(
            !daemon_unidentified("normalise-me"),
            "and UNIDENTIFIED_DAEMON"
        );
        assert_eq!(unreachable_session_count(), 0);
        assert_eq!(unidentified_daemon_count(), 0);
        assert!(!engine_cancelled("normalise-me"), "and CANCELLED");
        assert!(!engine_unreachable("normalise-me"), "and UNREACHABLE");
        assert!(
            !SESSIONS
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .any(|s| s == "normalise-me"),
            "and SESSIONS"
        );
    }

    /// The async exit path's own snapshot excludes settled sessions.
    ///
    /// `pending_sessions` and the inline filter in
    /// `cancel_recorded_sessions_with_cleanup` are two separate expressions
    /// that must agree; a reader auditing only one can conclude the other is
    /// unfiltered. This drives the real function against a fake daemon that
    /// answers every cancel and asserts it was never asked about a settled
    /// session -- the ask is counted at the socket, not inferred from the
    /// report, so an implementation that sent it and then hid it still fails.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn the_async_exit_path_snapshot_excludes_a_settled_session() {
        let _lock = reap_test_lock();
        let ws = Workspace::new();
        let socket = ws.cd.join("engine.sock");
        // Ack every attempt: if the settled session were asked, the daemon
        // would answer and the attempt counter would prove it.
        let (server, attempts) =
            spawn_silent_cancel_daemon(&socket, std::sync::Arc::new(Mutex::new(vec![true])));

        note_session("settled-only");
        note_session_settled("settled-only");

        let cleanup = cancel_recorded_sessions_with_cleanup(&socket, REAP_CANCEL_BUDGET).await;
        tokio::time::sleep(Duration::from_millis(100)).await;

        assert_eq!(
            attempts.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the async snapshot must filter a settled session before asking the daemon"
        );
        assert_eq!(
            cleanup,
            ExitCleanup::NothingToDo,
            "nothing was asked, so nothing was confirmed: {cleanup:?}"
        );
        assert!(
            !engine_cancelled("settled-only"),
            "a settled session must not be recorded as cancelled"
        );

        forget_session("settled-only");
        SETTLED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove("settled-only");
        drop(server);
    }

    // -----------------------------------------------------------------------
    // S1 (2026-11-07): the shared daemon's session map filled up because no
    // zoder run ever CLOSED its sessions. The exit path cancelled unsettled
    // turns but left every session live in the daemon, which keeps sessions
    // across disconnects; after ~80 min on a 12-worker host every
    // `session/new` failed with `Session limit reached (-32001)`.
    // -----------------------------------------------------------------------

    /// A fixture daemon that answers `initialize`, records the next request
    /// on each connection, and replies `{closed: true}` unless `silent`.
    fn spawn_close_daemon(
        socket: &Path,
        connections: usize,
        silent: bool,
    ) -> (
        std::thread::JoinHandle<()>,
        std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    ) {
        use std::io::{BufRead, BufReader, Write};
        use std::os::unix::net::UnixListener;
        let listener = UnixListener::bind(socket).expect("bind close daemon");
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = seen.clone();
        let server = std::thread::spawn(move || {
            for _ in 0..connections {
                let Ok((stream, _)) = listener.accept() else {
                    return;
                };
                let mut writer = stream.try_clone().expect("clone stream");
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                for _ in 0..2 {
                    line.clear();
                    if reader.read_line(&mut line).is_err() || line.trim().is_empty() {
                        break;
                    }
                    let frame: serde_json::Value =
                        serde_json::from_str(line.trim()).expect("client sends JSON");
                    let id = frame["id"].clone();
                    if frame["method"] == "initialize" {
                        let reply = serde_json::json!({"jsonrpc": "2.0", "id": id, "result": {}});
                        let _ = writer.write_all(format!("{reply}\n").as_bytes());
                        continue;
                    }
                    let session = frame["params"]["session_id"].clone();
                    sink.lock().unwrap_or_else(|e| e.into_inner()).push(frame);
                    if !silent {
                        let reply = serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {"session_id": session, "closed": true},
                        });
                        let _ = writer.write_all(format!("{reply}\n").as_bytes());
                    }
                }
                if silent {
                    // Hold the connection open past the client's budget.
                    std::thread::sleep(Duration::from_millis(600));
                }
            }
        });
        (server, seen)
    }

    /// Every session the run drove is released in the daemon on the exit
    /// path: settled turns, cancelled turns, all of them, each exactly once.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn the_exit_path_closes_every_session_it_drove() {
        let _lock = reap_test_lock();
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("engine.sock");
        let (server, seen) = spawn_close_daemon(&socket, 2, false);
        note_session("finished-turn");
        note_session_settled("finished-turn");
        note_session("cancelled-turn");
        mark_cancelled("cancelled-turn");

        let closed = close_recorded_sessions(&socket, Duration::from_secs(5)).await;
        server.join().expect("close daemon thread");
        assert_eq!(closed, 2, "both sessions must be confirmed closed");
        let seen = seen.lock().unwrap_or_else(|e| e.into_inner());
        let mut asked: Vec<&str> = seen
            .iter()
            .map(|f| {
                assert_eq!(f["method"], "session/close", "{f}");
                f["params"]["session_id"].as_str().expect("session id")
            })
            .collect();
        asked.sort_unstable();
        assert_eq!(asked, vec!["cancelled-turn", "finished-turn"]);
        drop(seen);

        // A second exit-path pass (signal handler after the normal path, or
        // the other way round) must not ask again.
        let again = close_recorded_sessions(&socket, Duration::from_millis(200)).await;
        assert_eq!(again, 0);
    }

    /// The close is best-effort and bounded: a daemon that never answers
    /// costs at most the per-session budget, and an absent engine socket
    /// costs nothing. Neither prints or fails the run; the daemon's idle
    /// reaper releases whatever was not confirmed.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn the_exit_path_close_is_bounded_and_quiet_when_unanswered() {
        let _lock = reap_test_lock();
        let dir = tempfile::tempdir().expect("tempdir");
        let socket = dir.path().join("engine.sock");
        let (server, seen) = spawn_close_daemon(&socket, 1, true);
        note_session("silent-close");

        let started = Instant::now();
        let closed = close_recorded_sessions(&socket, Duration::from_millis(300)).await;
        assert_eq!(closed, 0);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "an unanswered close must not hold the exit path: {:?}",
            started.elapsed()
        );
        server.join().expect("close daemon thread");
        assert_eq!(seen.lock().unwrap_or_else(|e| e.into_inner()).len(), 1);

        let missing = dir.path().join("absent.sock");
        note_session("no-engine");
        let started = Instant::now();
        assert_eq!(
            close_recorded_sessions(&missing, Duration::from_secs(5)).await,
            0
        );
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    /// The SIGTERM hand-off must be a two-way rendezvous so the watchdog's
    /// diagnostic is never truncated by a fast reaper exit: the reaper waits
    /// (bounded) for the watchdog's dump-complete signal, and the watchdog
    /// waits (bounded) for the reaper's cleanup-complete signal. Exercise both
    /// waits against the module-global signals, in order.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn signal_handoff_is_a_two_way_rendezvous() {
        let _slot = reap_test_lock();
        // The watchdog-side wait must return once the reaper publishes its
        // cleanup-complete signal, and the published code must be readable.
        {
            let waiter =
                tokio::spawn(async { wait_for_signal_teardown(Duration::from_secs(2)).await });
            tokio::task::yield_now().await;
            SIGNAL_EXIT_CODE.store(143, std::sync::atomic::Ordering::Release);
            REAPER_CLEANUP_DONE.notify_waiters();
            assert!(
                waiter.await.expect("waiter task"),
                "the watchdog must observe the reaper's cleanup-complete signal"
            );
            assert_eq!(signal_exit_code(), Some(143));
        }

        reset_watchdog_dump_state().await;
        // The reaper-side wait must return once the watchdog announces its
        // dump. Without the notify the wait would block to its timeout, so the
        // elapsed check proves the notify path is wired.
        let started = std::time::Instant::now();
        {
            let dumper = tokio::spawn(async {
                tokio::time::sleep(Duration::from_millis(20)).await;
                notify_watchdog_dumped();
            });
            wait_for_watchdog_dump(Duration::from_secs(2)).await;
            dumper.await.expect("dumper task");
        }
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the reaper must proceed as soon as the watchdog dumps, not at the timeout"
        );
    }

    /// `Notify::notify_waiters` stores no permit: a dump that lands before the
    /// reaper registers its waiter was lost, and the reaper then waited the full
    /// timeout. Both orderings — dump then wait, wait then dump — must return
    /// well under the timeout.
    ///
    /// The reset drains the permit Ordering A stores, so Ordering B can only
    /// return on Ordering B's own notify. Ordering B also proves the wait was
    /// still pending before the dumper ran, so a wait that returned on a stale
    /// permit (or skipped the notify) fails here.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn watchdog_dump_notification_survives_both_orderings() {
        let _slot = reap_test_lock();

        // Ordering A: the watchdog dumps BEFORE the reaper waits.
        reset_watchdog_dump_state().await;
        notify_watchdog_dumped();
        let started = std::time::Instant::now();
        wait_for_watchdog_dump(Duration::from_secs(5)).await;
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "dump-before-wait must not wait the timeout, got {:?}",
            started.elapsed()
        );

        // Ordering B: the reaper waits FIRST, then the watchdog dumps. The
        // reset drains Ordering A's permit, so only a real notify can release
        // this wait.
        reset_watchdog_dump_state().await;
        assert!(
            !WATCHDOG_DUMP_DONE_FLAG.load(Ordering::Acquire),
            "the reset cleared the done flag"
        );
        let started = std::time::Instant::now();
        // The dumper records that it is about to notify, so the test can prove
        // the wait was still pending when it started.
        let dumper_notified = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let dumper_flag = Arc::clone(&dumper_notified);
        let dumper = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            dumper_flag.store(true, Ordering::Release);
            notify_watchdog_dumped();
        });
        let waiter = tokio::spawn(async { wait_for_watchdog_dump(Duration::from_secs(5)).await });
        // Give the waiter time to register and park. The dumper has not run, so
        // a waiter that already finished returned on a stale permit.
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !waiter.is_finished(),
            "the wait must still be pending before the dumper notifies"
        );
        assert!(
            !dumper_notified.load(Ordering::Acquire),
            "the dumper must not have notified yet"
        );
        waiter.await.expect("waiter task");
        dumper.await.expect("dumper task");
        assert!(
            dumper_notified.load(Ordering::Acquire),
            "the wait returned without the dumper notifying"
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "wait-before-dump must return on the dump, got {:?}",
            started.elapsed()
        );
        assert!(
            started.elapsed() >= Duration::from_millis(50),
            "the wait must have blocked until the dumper ran, got {:?}",
            started.elapsed()
        );
    }

    /// Defect 4: with no watchdog installed (the default) nothing marks a dump
    /// owed, so the reaper's handler must not wait the hand-off timeout on a
    /// plain SIGTERM. Installed-watchdog coverage is in
    /// `reaper_waits_for_a_dump_when_an_enabled_watchdog_is_installed`.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn no_watchdog_pending_means_no_dump_wait() {
        let _slot = reap_test_lock();
        reset_watchdog_dump_state().await;
        assert!(
            !watchdog_dump_pending(),
            "no watchdog dump is in flight by default"
        );
        assert!(!watchdog_enabled(), "no watchdog is installed by default");
        // The gated wait the handler performs: nothing is owed, so it is
        // skipped entirely and is immediate.
        let started = std::time::Instant::now();
        if watchdog_dump_owed() {
            wait_for_watchdog_dump(Duration::from_secs(5)).await;
        }
        assert!(
            started.elapsed() < Duration::from_millis(250),
            "a SIGTERM with no watchdog must not pay the dump wait, got {:?}",
            started.elapsed()
        );

        // Once a watchdog owes a dump, the gate opens; once it is announced,
        // it closes again.
        note_watchdog_installed();
        assert!(watchdog_dump_owed());
        begin_watchdog_dump();
        assert!(watchdog_dump_pending());
        notify_watchdog_dumped();
        assert!(!watchdog_dump_pending());
        assert!(!watchdog_dump_owed());
    }

    /// Defect 3: once the claim is lost to an expiry, the SIGTERM handler must
    /// stand down and publish dump-done, so the reaper does not wait the full
    /// timeout for a dump it must not itself write.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn expiry_then_sigterm_publishes_dump_done() {
        use crate::runtime_watchdog::{SIGTERM_EXIT_CODE, WATCHDOG_EXIT_CODE};
        let _slot = reap_test_lock();

        // Nothing resolves the reaper's cleanup wait in this test, so the
        // stand-down handler is bounded by a short hand-off timeout instead of
        // the production one.
        let build_watchdog = || {
            crate::runtime_watchdog::RuntimeWatchdog::new(
                crate::runtime_watchdog::WatchdogConfig::new(Some(Duration::from_secs(60)), None),
                "test",
            )
        };

        // A runtime/idle expiry claimed the exit first and has already
        // published dump-done from the timer thread.
        reset_watchdog_dump_state().await;
        note_watchdog_installed();
        let expired = build_watchdog();
        assert!(expired.claim_exit(WATCHDOG_EXIT_CODE));
        notify_watchdog_dumped();
        let exit = tokio::time::timeout(
            Duration::from_secs(2),
            crate::runtime_watchdog::handle_sigterm_bounded_for_test(
                &expired,
                Duration::from_millis(50),
            ),
        )
        .await
        .expect("a settled dump must not make the handler hang");
        // The expiry owns the first decision: the handler must stand down
        // instead of exiting 143 over the claimed 71 and cutting the expiry's
        // ledger append short.
        assert_eq!(
            exit, None,
            "an expiry that claimed the exit makes the SIGTERM handler stand down"
        );
        assert_eq!(
            expired.decided_exit_code(),
            Some(WATCHDOG_EXIT_CODE),
            "the expiry's claim is never overwritten"
        );
        let started = std::time::Instant::now();
        wait_for_watchdog_dump(Duration::from_secs(5)).await;
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "the reaper must not wait after an expiry already dumped, got {:?}",
            started.elapsed()
        );

        // A SIGTERM claimed the exit first: the handler writes its dump and
        // publishes dump-done itself.
        reset_watchdog_dump_state().await;
        note_watchdog_installed();
        let signalled = build_watchdog();
        let exit = tokio::time::timeout(
            Duration::from_secs(2),
            crate::runtime_watchdog::handle_sigterm_bounded_for_test(
                &signalled,
                Duration::from_millis(50),
            ),
        )
        .await
        .expect("the hand-off timeout bounds the handler");
        assert_eq!(exit, Some(SIGTERM_EXIT_CODE));
        assert!(
            WATCHDOG_DUMP_DONE_FLAG.load(Ordering::Acquire),
            "the handler must publish dump-done after writing its own dump"
        );
    }

    /// Defect 1: the watchdog exit action must exit within the deadlined
    /// teardown even when the teardown blocks forever.
    #[test]
    fn teardown_bounded_by_the_deadline_returns_when_it_blocks_forever() {
        let deadline = Duration::from_millis(150);
        let started = std::time::Instant::now();
        let finished = run_teardown_bounded(deadline, std::future::pending::<()>());
        let elapsed = started.elapsed();
        assert!(!finished, "a teardown that blocks forever must be cut off");
        assert!(
            elapsed >= deadline && elapsed < deadline + Duration::from_secs(1),
            "the bound must hold at the deadline plus slack, got {elapsed:?}"
        );
    }

    /// Defect 1: a teardown that finishes inside the deadline reports so, and
    /// the deadline still has room for the whole cancel + reap + close budget.
    #[test]
    fn teardown_bounded_reports_a_finishing_teardown() {
        let finished = run_teardown_bounded(Duration::from_secs(5), async {
            tokio::time::sleep(Duration::from_millis(20)).await;
        });
        assert!(
            finished,
            "a teardown that finishes inside the deadline is done"
        );
        assert!(
            watchdog_teardown_deadline() >= WATCHDOG_TEARDOWN_BUDGET + REAP_CANCEL_BUDGET,
            "the whole-teardown deadline covers the phases it bounds"
        );
    }

    /// Defect 4: with an enabled watchdog installed but its signal task not yet
    /// run, the reaper handler must still wait for the dump; with no watchdog it
    /// must not wait at all.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn reaper_waits_for_a_dump_when_an_enabled_watchdog_is_installed() {
        let _slot = reap_test_lock();
        reset_watchdog_dump_state().await;
        assert!(
            !watchdog_dump_owed(),
            "no watchdog is installed, so no dump is owed"
        );

        // An enabled watchdog is installed. Its own signal task has not run, so
        // the dump has not been written or announced; the handler must still
        // treat it as owed.
        note_watchdog_installed();
        assert!(watchdog_enabled());
        assert!(
            watchdog_dump_owed(),
            "an enabled watchdog owes a dump before its signal task runs"
        );

        // The gated wait the handler performs: with the dump still owed it
        // waits, and the announce releases it promptly.
        let started = std::time::Instant::now();
        let dumper = tokio::spawn(async {
            tokio::time::sleep(Duration::from_millis(40)).await;
            notify_watchdog_dumped();
        });
        let waited = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            if watchdog_dump_owed() {
                wait_for_watchdog_dump(std::time::Duration::from_secs(5)).await;
            }
        })
        .await;
        assert!(
            waited.is_ok(),
            "the handler must return once the dump lands, not hang"
        );
        dumper.await.expect("dumper task");
        assert!(
            started.elapsed() >= Duration::from_millis(30),
            "the handler must have waited for the dump, got {:?}",
            started.elapsed()
        );

        // After the announce nothing is owed; a normal finish clears it too.
        assert!(!watchdog_dump_owed());
        reset_watchdog_dump_state().await;
        note_watchdog_installed();
        assert!(watchdog_dump_owed());
        clear_watchdog_dump_owed();
        assert!(
            !watchdog_dump_owed(),
            "a command that finished normally owes no dump"
        );
    }
}

// Fault-injection harness (ZD-20); it shares the test lock above.
#[cfg(all(test, target_os = "linux"))]
#[path = "reaper_fault_tests.rs"]
mod reaper_fault_tests;
