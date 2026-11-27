//! Who owns the config state under `~/.zoder/data`, and what a LONG-RUNNING
//! daemon must do when somebody else — legitimately — already owns it.
//!
//! The 2026-11-27 incident (CERBERUS): `zoder-daemon.service` restarted 39+
//! times with "another ZeroClaw process owns the config state at
//! ~/.zoder/data" while a job's `zeroclaw daemon --ephemeral --config-dir
//! ~/.zoder` (started by a running `zoder loop`) held the state lock. BOTH
//! processes are legitimate. The service daemon is the one that must yield:
//! the ephemeral daemon serves a live job and will go away on its own, and a
//! service that exits 1 on every start attempt turns "wait a few seconds"
//! into a restart storm.
//!
//! This module is the DECISION the daemon makes in that moment, separated
//! from the daemon's plumbing so it can be tested without a daemon:
//!
//! * the state lock is held by a LIVE daemon that left an EPHEMERAL marker
//!   (the marker names its pid and start time) -> [`StateLockVerdict::HeldByLiveEphemeral`].
//!   The caller yields: exit [`EXIT_TEMPFAIL`] and let systemd retry later.
//! * the state lock is held by anybody else (a live service daemon) ->
//!   [`StateLockVerdict::HeldByOther`]. Nothing can be concluded about how
//!   long that owner lives, so the caller keeps today's behaviour.
//! * the state lock is FREE, or its recorded owner PID is DEAD ->
//!   [`StateLockVerdict::Acquire`]. A stale lock is taken over exactly as
//!   before: a dead owner is not an owner.
//!
//! The file layout has three parts, all next to each other because they are
//! written together:
//!
//! * `<socket dir>/daemons/.lock` — the `flock(2)` the contenders contend on.
//!   It is the same file [`crate::engine_rpc_impl::DaemonLock`] takes, so
//!   the daemon and the clients agree on what "the state lock" is.
//! * `<socket dir>/daemons/.lock.owner` — the OWNER record: the pid and the
//!   boot-relative start tick of the process holding the lock (the same
//!   identity format the daemon record uses). A pid alone is not an
//!   identity and the kernel recycles pids, so a reader re-checks the start
//!   tick before it believes the record.
//! * `<socket dir>/daemons/.lock.ephemeral` — the marker that says the
//!   holder is an ephemeral daemon (one a client spawned for the duration of
//!   its run). It names the same identity as the owner record and is
//!   written BEFORE the lock file content is read, because the decision is
//!   "lock held by the ephemeral daemon named by the marker": the marker is
//!   the provenance, the lock is the fact.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::engine_rpc_impl::DaemonLock;

/// `EX_TEMPFAIL` from BSD `sysexits.h`: "a temporary failure; the user is
/// invited to retry". The daemon exits with this when the config state is
/// legitimately owned by a live ephemeral daemon, and the shipped systemd
/// unit maps it to "retry later" with a growing `RestartSec` instead of a
/// tight restart loop.
pub const EXIT_TEMPFAIL: i32 = 75;

/// How long the daemon probes for the free state lock before it concludes
/// that somebody else holds it. The lock is only ever held for the length of
/// a lease write, so a free lock is free immediately; this budget exists so a
/// momentary contention inside the acquire path (`DaemonLock::exclusive`
/// retries for two seconds) is not misread as ownership.
pub const STATE_LOCK_PROBE_BUDGET: Duration = Duration::from_millis(250);

/// What the daemon decided about the config state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StateLockVerdict {
    /// The state is free, or its recorded owner is dead. Take it over.
    Acquire,
    /// A live ephemeral daemon owns the state. Yield and retry later.
    HeldByLiveEphemeral { pid: u32 },
    /// Somebody else holds the state and nothing says it will go away.
    /// Keep the historical behaviour (the caller's error path).
    HeldByOther,
}

/// The paths that make up the state-lock layout for `socket`.
///
/// `<socket dir>/daemons/` is the lease directory the daemon lock already
/// lives in, so the ownership records share a directory with the thing they
/// describe: a socket in another data directory gets its own records, and
/// nothing has to be re-pointed when `ZEROCLAW_SOCKET` moves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateLockPaths {
    /// `<socket dir>/daemons/`
    pub dir: PathBuf,
    /// `.lock.owner` — pid and start tick of the holder.
    pub owner: PathBuf,
    /// `.lock.ephemeral` — present only while an ephemeral daemon holds it.
    pub ephemeral: PathBuf,
}

impl StateLockPaths {
    /// The layout that belongs to `socket`.
    pub fn for_socket(socket: &Path) -> Self {
        let dir = socket
            .parent()
            .map(|p| p.join("daemons"))
            .unwrap_or_else(|| PathBuf::from("daemons"));
        Self {
            owner: dir.join(".lock.owner"),
            ephemeral: dir.join(".lock.ephemeral"),
            dir,
        }
    }
}

/// A process identity: pid plus the boot-relative clock tick it started at.
pub type ProcessIdentity = (u32, u64);

/// Read a process's start tick from `/proc/<pid>/stat`.
///
/// Field 22 (`starttime`) is counted after the `comm` field, which may itself
/// contain spaces or parentheses, so the split is on the LAST `)`.
#[cfg(target_os = "linux")]
pub fn process_start_ticks(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_comm = &stat[stat.rfind(')')? + 1..];
    // After `comm`: state(0) ppid(1) ... starttime is field 22 overall, so
    // index 19 in this tail (state is 3).
    after_comm
        .split_whitespace()
        .nth(19)
        .and_then(|t| t.parse().ok())
}

#[cfg(not(target_os = "linux"))]
pub fn process_start_ticks(_pid: u32) -> Option<u64> {
    None
}

/// True when `pid` names a live (non-zombie) process AND — when `ticks` is
/// given — it is the SAME process that started at `ticks`.
///
/// A pid that has been recycled belongs to a different process, which is
/// exactly the case the start-tick check exists to reject.
pub fn identity_is_live(pid: u32, ticks: Option<u64>) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return false;
        };
        let Some(after_comm) = stat.rfind(')').map(|pos| &stat[pos + 1..]) else {
            return false;
        };
        let state = after_comm.split_whitespace().next().unwrap_or("");
        if state == "Z" || state == "X" || state.is_empty() {
            return false;
        }
        match ticks {
            Some(expected) => process_start_ticks(pid) == Some(expected),
            None => true,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        // No `/proc` to re-check an identity against. Existence is the only
        // question this platform can answer; a stale lock is still taken
        // over because the lock itself, not this probe, is what decides.
        let _ = ticks;
        // `libc` is imported explicitly here rather than resolved through the
        // extern prelude: the import is what makes this arm obviously
        // buildable to a reader who does not have the crate graph in mind.
        #[allow(unused_imports)]
        use libc;
        // SAFETY: `kill(pid, 0)` performs no signal delivery — it only
        // reports whether the pid exists and is signalable. `pid == 0` is
        // rejected above, so this can never target the caller's process
        // group, and no memory is read or written.
        unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
    }
}

/// Parse an owner/marker record: `<pid> <start ticks> [- <ephemeral>]`.
///
/// The two writers use the same body — the identity followed by a
/// provenance word — so one parser serves both.
fn parse_identity_record(body: &str) -> Option<(ProcessIdentity, bool)> {
    let mut fields = body.split_whitespace();
    let pid: u32 = fields.next()?.parse().ok()?;
    let ticks: u64 = fields.next()?.parse().ok()?;
    let ephemeral = fields.any(|f| f == "ephemeral");
    Some(((pid, ticks), ephemeral))
}

/// Write a record atomically (sibling temp file, then `rename`), so a reader
/// never sees a half-written body.
fn write_record_atomically(path: &Path, dir: &Path, body: &str) -> std::io::Result<()> {
    let tmp = dir.join(format!(
        ".{}.{}-tmp",
        path.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "record".to_string()),
        std::process::id()
    ));
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, path)
}

/// Record this process as the state lock's owner, and say whether it is an
/// ephemeral daemon.
///
/// Call this while HOLDING the lock. The marker is deliberately a separate
/// file: the owner record describes whoever is there, and the marker
/// describes why — a service daemon that finds a marker without a matching
/// owner record is looking at debris, not at an owner.
pub fn record_lock_owner(paths: &StateLockPaths, pid: u32, ephemeral: bool) -> std::io::Result<()> {
    std::fs::create_dir_all(&paths.dir)?;
    let ticks = process_start_ticks(pid).unwrap_or(0);
    let body = if ephemeral {
        format!("{pid} {ticks} ephemeral\n")
    } else {
        format!("{pid} {ticks}\n")
    };
    // Order matters: the marker is written BEFORE the owner record, and the
    // ephemeral marker is REMOVED AFTER a non-ephemeral owner record. A
    // reader therefore never pairs a fresh owner with a stale marker.
    if ephemeral {
        write_record_atomically(&paths.ephemeral, &paths.dir, &body)?;
        write_record_atomically(&paths.owner, &paths.dir, &body)
    } else {
        write_record_atomically(&paths.owner, &paths.dir, &body)?;
        match std::fs::remove_file(&paths.ephemeral) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }
}

/// The identity of the lock's recorded owner, if the record is readable.
pub fn read_lock_owner(paths: &StateLockPaths) -> Option<(ProcessIdentity, bool)> {
    let body = std::fs::read_to_string(&paths.owner).ok()?;
    parse_identity_record(&body)
}

/// The identity an ephemeral marker names, if a marker is present.
pub fn read_ephemeral_marker(paths: &StateLockPaths) -> Option<ProcessIdentity> {
    let body = std::fs::read_to_string(&paths.ephemeral).ok()?;
    let (identity, _) = parse_identity_record(&body)?;
    Some(identity)
}

/// The live ephemeral owner: the identity the marker names, PROVIDED it is
/// alive and still the process the tick names, AND the owner record names
/// the same process.
///
/// Both halves have to agree. The marker alone is provenance, the owner
/// record alone is a claim; only together do they say "the lock is held by
/// the ephemeral daemon whose marker this is".
pub fn live_ephemeral_owner(paths: &StateLockPaths) -> Option<u32> {
    let (marker_pid, marker_ticks) = read_ephemeral_marker(paths)?;
    if !identity_is_live(marker_pid, Some(marker_ticks)) {
        return None;
    }
    match read_lock_owner(paths) {
        Some(((owner_pid, owner_ticks), _)) if owner_pid == marker_pid => {
            if identity_is_live(owner_pid, Some(owner_ticks)) {
                Some(owner_pid)
            } else {
                None
            }
        }
        // No owner record (or one that names somebody else): the marker is
        // debris left by a daemon that has since been replaced.
        _ => None,
    }
}

/// Decide what a daemon should do about the config state at `socket`.
///
/// `directive` is the `ZODER_STATE_LOCK_YIELD` override: `Some(true)` forces
/// the historical behaviour (never yield) and `Some(false)` records that the
/// operator wants no override. Anything else keeps the default, which is the
/// fix.
pub fn decide_state_lock(
    socket: &Path,
    probe_budget: Duration,
    directive: Option<bool>,
) -> StateLockVerdict {
    let paths = StateLockPaths::for_socket(socket);
    match DaemonLock::try_exclusive(socket, probe_budget) {
        Ok(lock) => {
            // The lock is free. A previous holder's records are debris; drop
            // them so the next reader cannot mistake them for a live owner.
            let _ = std::fs::remove_file(&paths.owner);
            let _ = std::fs::remove_file(&paths.ephemeral);
            drop(lock);
            StateLockVerdict::Acquire
        }
        Err(_) => {
            // Somebody holds it. Is that a live ephemeral daemon?
            if directive == Some(true) {
                return StateLockVerdict::HeldByOther;
            }
            match live_ephemeral_owner(&paths) {
                Some(pid) => StateLockVerdict::HeldByLiveEphemeral { pid },
                None => {
                    // A dead owner's lock is released by the kernel the
                    // moment its last descriptor closes, so "held" here and
                    // "owner dead" can overlap only in the window between a
                    // process dying and the release; the lock is the fact,
                    // the record is the claim. Debris with a dead owner is
                    // cleaned so a later reader does not see it.
                    if let Some(((pid, ticks), _)) = read_lock_owner(&paths) {
                        if !identity_is_live(pid, Some(ticks)) {
                            let _ = std::fs::remove_file(&paths.owner);
                            let _ = std::fs::remove_file(&paths.ephemeral);
                        }
                    }
                    StateLockVerdict::HeldByOther
                }
            }
        }
    }
}

/// The one-line log a yielding daemon writes, naming the owner it yielded to.
pub fn yield_line(pid: u32) -> String {
    format!(
        "another ZeroClaw process owns the config state (live ephemeral daemon pid {pid}); \
         yielding with EX_TEMPFAIL ({EXIT_TEMPFAIL}) and retrying later"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_socket(tag: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let data = dir.path().join(tag).join("data");
        std::fs::create_dir_all(&data).expect("data dir");
        let socket = data.join("daemon.sock");
        (dir, socket)
    }

    /// The live-ephemeral case: the lock is held, the owner record and the
    /// marker both name a live process -> the daemon must NOT take over.
    #[test]
    fn lock_held_by_live_ephemeral_owner_is_yielded() {
        let (_dir, socket) = scratch_socket("live");
        let holder = DaemonLock::exclusive(&socket).expect("hold the state lock");
        let paths = StateLockPaths::for_socket(&socket);
        // The "ephemeral daemon" is this test process, which is alive and
        // has a start tick; what matters is identity and liveness, not which
        // binary it is.
        record_lock_owner(&paths, std::process::id(), true).expect("record the ephemeral owner");

        let verdict = decide_state_lock(&socket, Duration::from_millis(50), None);
        assert_eq!(
            verdict,
            StateLockVerdict::HeldByLiveEphemeral {
                pid: std::process::id()
            },
            "a live ephemeral owner must be yielded to, never taken over"
        );
        // No takeover: the holder still holds it.
        assert!(
            DaemonLock::try_exclusive(&socket, Duration::from_millis(50)).is_err(),
            "the yielding daemon must not have taken the lock"
        );
        drop(holder);
    }

    /// The stale case: the lock is held, but the recorded owner PID is dead.
    /// The daemon takes over as today.
    #[test]
    fn lock_whose_owner_is_dead_is_taken_over() {
        let (_dir, socket) = scratch_socket("stale");
        let paths = StateLockPaths::for_socket(&socket);
        std::fs::create_dir_all(&paths.dir).expect("lease dir");
        // A pid that cannot be running: spawn and reap a child first.
        let dead_pid = {
            let child = std::process::Command::new("true")
                .spawn()
                .expect("spawn a short-lived child");
            let pid = child.id();
            let mut child = child;
            child.wait().expect("reap the child");
            pid
        };
        record_lock_owner(&paths, dead_pid, true).expect("record the dead owner");
        // No lock file is held at all: the owner's descriptor is gone, which
        // is exactly what happens when its process dies.
        let verdict = decide_state_lock(&socket, Duration::from_millis(50), None);
        assert_eq!(verdict, StateLockVerdict::Acquire);
        assert!(
            !paths.owner.exists() && !paths.ephemeral.exists(),
            "the dead owner's debris must be cleared on takeover"
        );
    }

    /// A live owner that left NO ephemeral marker is a service daemon: the
    /// decision must not invent a yield for it.
    #[test]
    fn lock_held_by_live_service_is_not_yielded() {
        let (_dir, socket) = scratch_socket("service");
        let holder = DaemonLock::exclusive(&socket).expect("hold the state lock");
        let paths = StateLockPaths::for_socket(&socket);
        record_lock_owner(&paths, std::process::id(), false).expect("record the service owner");
        assert_eq!(
            decide_state_lock(&socket, Duration::from_millis(50), None),
            StateLockVerdict::HeldByOther
        );
        drop(holder);
    }

    /// The override forces the historical behaviour, so a fleet host that
    /// cannot upgrade the unit in lockstep is not surprised.
    #[test]
    fn yield_directive_forces_the_historical_behaviour() {
        let (_dir, socket) = scratch_socket("directive");
        let holder = DaemonLock::exclusive(&socket).expect("hold the state lock");
        let paths = StateLockPaths::for_socket(&socket);
        record_lock_owner(&paths, std::process::id(), true).expect("record the ephemeral owner");
        assert_eq!(
            decide_state_lock(&socket, Duration::from_millis(50), Some(true)),
            StateLockVerdict::HeldByOther
        );
        drop(holder);
    }

    /// A free lock is acquired and any previous owner's records are cleared.
    #[test]
    fn free_lock_is_acquired_and_debris_is_cleared() {
        let (_dir, socket) = scratch_socket("free");
        let paths = StateLockPaths::for_socket(&socket);
        std::fs::create_dir_all(&paths.dir).expect("lease dir");
        std::fs::write(&paths.owner, "424242 1\n").expect("stale owner record");
        std::fs::write(&paths.ephemeral, "424242 1 ephemeral\n").expect("stale marker");
        assert_eq!(
            decide_state_lock(&socket, Duration::from_millis(50), None),
            StateLockVerdict::Acquire
        );
        assert!(!paths.owner.exists(), "stale owner record must be cleared");
        assert!(!paths.ephemeral.exists(), "stale marker must be cleared");
    }

    /// A marker whose owner record is missing (debris after a crash) must
    /// not produce a yield: the yield names an owner, and there is none.
    #[test]
    fn marker_without_owner_record_is_debris_not_an_owner() {
        let (_dir, socket) = scratch_socket("debris");
        let holder = DaemonLock::exclusive(&socket).expect("hold the state lock");
        let paths = StateLockPaths::for_socket(&socket);
        std::fs::create_dir_all(&paths.dir).expect("lease dir");
        let ticks = process_start_ticks(std::process::id()).unwrap_or(0);
        std::fs::write(
            &paths.ephemeral,
            format!("{} {ticks} ephemeral\n", std::process::id()),
        )
        .expect("write the marker");
        assert_eq!(
            decide_state_lock(&socket, Duration::from_millis(50), None),
            StateLockVerdict::HeldByOther
        );
        drop(holder);
    }

    /// The yield line names the owner and the exit status, in one line.
    #[test]
    fn yield_line_names_the_owner_pid_and_status() {
        let line = yield_line(4242);
        assert!(
            line.contains("4242"),
            "the line must name the owner: {line}"
        );
        assert!(line.contains("75"), "the line must name the status: {line}");
        assert_eq!(line.lines().count(), 1, "one line: {line}");
    }
}
