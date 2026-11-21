//! FB178 — daemon socket lifetime and shared-state races (tests only).
//!
//! The socket is the daemon's only name, so the interesting properties are
//! the ones where a wrong answer unlinks a live daemon's name or lets two
//! readers tear each other's view of the ledger:
//!
//! * a dead socket entry is REPLACED, not trusted, and the path is rebindable
//!   afterwards (a removal that leaves an unusable path is not a cleanup);
//! * something bound but unresponsive is never unlinked (`PossiblyAlive`);
//! * an entry that changed identity between probe and removal is never
//!   unlinked, which is what makes concurrent cleanups safe;
//! * four concurrent readers of the shared ledger file cannot corrupt each
//!   other's view and no write is lost: every `entries_readonly` call is a
//!   whole, parseable snapshot or a structured error (the strict reader
//!   fails closed on a torn trailing line rather than skipping it), never
//!   a panic, a hang, or more rows than were written;
//! * a permission-denied path and an over-long path produce the structured
//!   `PossiblyAlive` outcome with a non-empty reason rather than a panic
//!   (the over-long limit itself is undocumented; see PLAN-FB178).
//!
//! Sockets live in temp dirs under this clone only. No production code is
//! changed and FB172's cancel matrix is out of scope.

#![cfg(unix)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use chrono::{NaiveDateTime, Utc};
use zoder_core::daemon_socket::{
    cleanup_stale_socket_if_dead, remove_stale_socket, socket_identity, StaleSocketOutcome,
};
use zoder_core::{DaemonReadiness, Entry, FinOpsTags, Ledger};

/// A temp dir under the clone, so a socket never lands outside the tree.
struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    fn new(_tag: &str) -> Self {
        // Short on purpose: the socket path must stay under SUN_LEN, and the
        // over-long arm builds its own name from this base.
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        let root = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join("t")
            .join(format!("{}-{n}", std::process::id()));
        std::fs::create_dir_all(&root).expect("scratch dir");
        Self { dir: root }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // Best effort: a chmod 000 arm below would otherwise leak the tree.
        let _ = std::fs::set_permissions(
            &self.dir,
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        );
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

use std::os::unix::fs::PermissionsExt;

fn entry(seq: usize) -> Entry {
    Entry {
        ts_utc: NaiveDateTime::parse_from_str("2026-11-04 12:00:00", "%Y-%m-%d %H:%M:%S")
            .expect("timestamp")
            .and_utc()
            .with_timezone(&Utc),
        provider: "default".into(),
        model: format!("reader/{seq}"),
        host: "reader".into(),
        tokens_in: 1,
        tokens_out: 1,
        cost_usd: 0.0,
        cost_unknown: false,
        calls: 1,
        violation: None,
        tags: FinOpsTags::default(),
        billing: None,
        estimated_cost_usd: None,
    }
}

async fn bind(path: &Path) -> tokio::net::UnixListener {
    tokio::net::UnixListener::bind(path).expect("bind unix socket")
}

#[tokio::test]
async fn a_dead_socket_is_removed_and_the_path_stays_usable() {
    let scratch = Scratch::new("dead");
    let socket = scratch.path("daemon.sock");

    // Bind and drop: the entry stays on disk, the listener is gone. This is
    // exactly the state a crashed daemon leaves behind.
    drop(bind(&socket).await);
    assert!(
        socket_identity(&socket).is_some(),
        "fixture: entry must remain"
    );

    let outcome = cleanup_stale_socket_if_dead(&socket).await;
    assert_eq!(
        outcome,
        StaleSocketOutcome::Removed,
        "dead entry must be replaced"
    );
    assert!(!socket.exists(), "a removed socket entry must be gone");

    // Replaced, not merely deleted: the respawn must be able to bind the same
    // name again, otherwise the cleanup has traded one outage for another.
    let listener = bind(&socket).await;
    assert!(socket_identity(&socket).is_some());
    drop(listener);
}

#[tokio::test]
async fn a_bound_but_unresponsive_daemon_is_never_unlinked() {
    let scratch = Scratch::new("alive");
    let socket = scratch.path("daemon.sock");
    let listener = bind(&socket).await;
    let before = socket_identity(&socket).expect("identity");

    // Nothing ever answers on this listener: the probe must not conclude
    // "stale" from silence alone.
    let outcome = cleanup_stale_socket_if_dead(&socket).await;
    match outcome {
        StaleSocketOutcome::PossiblyAlive { ref reason } => {
            assert!(!reason.is_empty(), "PossiblyAlive must carry a reason");
        }
        other => panic!("unresponsive listener must stay: got {other:?}"),
    }
    assert_eq!(
        socket_identity(&socket),
        Some(before),
        "identity must not change"
    );
    assert!(socket.exists());
    drop(listener);
}

#[tokio::test]
async fn an_entry_that_changed_identity_is_never_unlinked() {
    let scratch = Scratch::new("identity");
    let socket = scratch.path("daemon.sock");
    let listener = bind(&socket).await;
    let current = socket_identity(&socket).expect("identity");

    // The probe saw some other entry; a daemon has bound the path since. The
    // removal must refuse even though the path is a perfectly good socket.
    assert!(
        !remove_stale_socket(&socket, Some((current.0, current.1.wrapping_add(1)))),
        "a changed entry must never be unlinked"
    );
    assert_eq!(
        socket_identity(&socket),
        Some(current),
        "the live entry must survive"
    );

    // And with the true identity it does remove, so the guard above is not
    // vacuous: it is the identity comparison that saved the socket.
    assert!(
        remove_stale_socket(&socket, Some(current)),
        "matching identity removes"
    );
    drop(listener);
}

#[tokio::test]
async fn a_missing_entry_is_not_an_error() {
    let scratch = Scratch::new("missing");
    let short = scratch.path("gone.sock");
    // A path that names nothing is the deadest thing there is: the kernel
    // answers `NotFound`, which the probe classifies as `TrulyStale`. The
    // identity captured before the probe is `None` for the same reason, so
    // the re-check in `remove_stale_socket` fails on the absent entry and
    // NOTHING is reported as removed.
    let outcome = cleanup_stale_socket_if_dead(&short).await;
    assert!(
        !matches!(outcome, StaleSocketOutcome::Removed),
        "nothing existed, so nothing can have been removed: got {outcome:?}"
    );
    assert!(!short.exists());

    // Idempotent: the second cleanup makes the same answer on the same absent
    // path, which is what makes a respawn loop safe. A removal that "succeeds"
    // twice is the bug this pins.
    assert_eq!(
        cleanup_stale_socket_if_dead(&short).await,
        outcome,
        "a repeated cleanup of an absent entry must not change its answer"
    );

    // The fixture trap recorded in PLAN-FB178: a name long enough to push the
    // whole path past SUN_LEN is NOT the missing-entry state. The connect
    // fails with `InvalidInput` before the kernel ever looks the name up, the
    // probe reports `PossiblyAlive`, and the cleanup must not claim a removal.
    let long = scratch.path(&format!("{}.sock", "n".repeat(180)));
    assert!(!long.exists(), "fixture: the long path must not exist");
    let outcome = cleanup_stale_socket_if_dead(&long).await;
    match outcome {
        StaleSocketOutcome::PossiblyAlive { ref reason } => {
            assert!(
                !reason.is_empty(),
                "an over-long path must be explained, not swallowed"
            );
        }
        other => {
            panic!("an unusable (over-long) path must not reach a cleanup decision: got {other:?}")
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_readers_of_the_shared_ledger_see_whole_snapshots() {
    let scratch = Scratch::new("ledger");
    let path = scratch.path("ledger.jsonl");
    let led = Arc::new(Ledger::new(&path));

    let writes = 200usize;
    let readers = 4usize;
    let done = Arc::new(AtomicBool::new(false));
    let torn = Arc::new(AtomicUsize::new(0));
    let reads = Arc::new(AtomicUsize::new(0));

    let writer = {
        let led = Arc::clone(&led);
        let done = Arc::clone(&done);
        std::thread::spawn(move || {
            for seq in 0..writes {
                led.record(&entry(seq)).expect("record");
            }
            done.store(true, Ordering::SeqCst);
        })
    };

    let mut handles = Vec::new();
    for _ in 0..readers {
        let led = Arc::clone(&led);
        let done = Arc::clone(&done);
        let torn = Arc::clone(&torn);
        let reads = Arc::clone(&reads);
        handles.push(std::thread::spawn(move || {
            while !done.load(Ordering::SeqCst) {
                match led.entries_readonly() {
                    // A snapshot must be whole: the strict reader fails
                    // closed (Err) on a torn trailing line rather than
                    // skipping it, so a racing append surfaces as a
                    // structured error, never as extra rows.
                    Ok(entries) => {
                        if entries.len() > writes {
                            torn.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                    // A structured error is allowed (the reader may race a
                    // concurrent append and see a torn trailing line); a
                    // panic is not, and neither is a hang — this loop is
                    // bounded by the writer finishing.
                    Err(_) => {}
                }
                reads.fetch_add(1, Ordering::SeqCst);
            }
        }));
    }

    writer.join().expect("writer thread");
    for handle in handles {
        handle.join().expect("reader thread must not panic");
    }

    assert_eq!(
        torn.load(Ordering::SeqCst),
        0,
        "a reader saw more rows than were written"
    );
    assert!(
        reads.load(Ordering::SeqCst) > 0,
        "no reader made progress at all"
    );
    let final_entries = led.entries_readonly().expect("final read");
    assert_eq!(
        final_entries.len(),
        writes,
        "no write may be lost to a racing reader"
    );
}

#[tokio::test]
async fn a_permission_denied_path_is_reported_not_panicked() {
    let scratch = Scratch::new("perm");
    let locked = scratch.path("locked");
    std::fs::create_dir_all(&locked).expect("dir");
    let socket = locked.join("daemon.sock");

    let mut perms = std::fs::symlink_metadata(&locked)
        .expect("metadata")
        .permissions();
    perms.set_mode(0o000);
    std::fs::set_permissions(&locked, perms).expect("chmod 000");

    // Running as root makes the permission bit meaningless; skip honestly
    // rather than assert something the platform will not enforce.
    if std::fs::read_dir(&locked).is_ok() {
        eprintln!("skipping: running with privileges that ignore mode 000");
        return;
    }

    let readiness = zoder_core::probe_ready(&socket, Duration::from_secs(1)).await;
    match readiness {
        DaemonReadiness::PossiblyAlive { ref reason } => {
            assert!(
                !reason.is_empty(),
                "the reason must be structured and non-empty"
            );
        }
        other => panic!("permission denial must not read as stale: got {other:?}"),
    }
    // The same path through the cleanup: no panic, and nothing removed
    // because nothing could be established.
    let outcome = cleanup_stale_socket_if_dead(&socket).await;
    assert!(
        matches!(
            outcome,
            StaleSocketOutcome::NotRemoved | StaleSocketOutcome::PossiblyAlive { .. }
        ),
        "permission denial must not remove anything: got {outcome:?}"
    );
}

#[tokio::test]
async fn an_over_long_socket_path_gives_a_structured_error() {
    let scratch = Scratch::new("long");
    // Comfortably past sun_path on Linux (108) and macOS (104).
    let socket = scratch.path(&"n".repeat(200));

    let readiness = zoder_core::probe_ready(&socket, Duration::from_secs(1)).await;
    match readiness {
        DaemonReadiness::PossiblyAlive { ref reason } => {
            assert!(
                !reason.is_empty(),
                "the over-long path must be explained, not swallowed"
            );
        }
        other => panic!("an over-long path must not read as stale: got {other:?}"),
    }
    let outcome = cleanup_stale_socket_if_dead(&socket).await;
    // Not `Removed` (nothing here was cleaned up), and never the `NotRemoved`
    // the dead-entry arm produces either: an unusable path never reached the
    // removal code at all.
    match outcome {
        StaleSocketOutcome::PossiblyAlive { ref reason } => {
            assert!(
                !reason.is_empty(),
                "the cleanup must pass the probe's explanation through"
            );
        }
        other => panic!("an unusable path must not report a cleanup decision: got {other:?}"),
    }
    assert!(!socket.exists());
}

#[test]
fn a_ledger_file_with_a_crash_torn_tail_is_read_tolerantly() {
    let scratch = Scratch::new("torn");
    let path = scratch.path("ledger.jsonl");
    let led = Ledger::new(&path);
    led.record(&entry(0)).expect("record");

    // A crash mid-append leaves a partial final line. Readers must tolerate it
    // and still see every complete row, which is the shared-state half of the
    // ledger race.
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .expect("open");
    file.write_all(br#"{"ts_utc":"2026-11-04T12:00:0"#)
        .expect("partial write");
    file.flush().expect("flush");

    let entries = led.entries().expect("tolerant read");
    assert_eq!(
        entries.len(),
        1,
        "the partial line must be skipped, not fatal"
    );
}
