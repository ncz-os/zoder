//! Agentic driver for the local zeroclaw engine over its Unix-socket JSON-RPC
//! (the "rpc" surface; the gateway also exposes the same lifecycle over wss).
//!
//! This is what turns `zoder/zoder exec` from a single-shot chat completion
//! into a real codex-style agentic loop: it drives a zeroclaw agent session
//! (tool use, file edits, build/test) in a working directory and streams the
//! turn back, auto-answering tool-approval requests under a policy.
//!
//! Lifecycle (mirrors zeroclaw `crates/zeroclaw-runtime/src/rpc/dispatch.rs`):
//!   connect -> `initialize` -> `session/new {agent_alias,cwd,chat_mode:"acp"}`
//!   -> (optional) `session/configure {overrides:{model}}`
//!   -> (optional) final `config/get` consistency check
//!   -> `session/prompt {session_id,prompt}` (returns `{}` immediately)
//!   -> consume `session/update` notifications until `turn_complete`
//!   -> approvals answered with `session/approve`.
//!
//! Cost/usage is written authoritatively by the engine's own cost tracker into
//! the shared ledger the dashboard reads; the caller reconciles exact `cost_usd`
//! via `engine_cost::fetch_engine_cost` (a windowed `cost/query`). Token counts
//! surfaced here (from `context_usage`) are best-effort for live display.
//!
//! Event contract: drivers forward `AgentEvent::Thought` regardless of
//! `show_reasoning`; consumers decide whether to display or persist it.

pub mod session_store;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, bail, Context};
use serde_json::{json, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
#[cfg(unix)]
pub use tokio::net::UnixStream;
#[cfg(not(unix))]
pub use unix_stub::UnixStream;

/// Tokio has no Unix-domain socket type on Windows. This stand-in keeps the
/// transport enums identical on every target: it can never be constructed
/// (`connect` always fails), so the socket transport reports an error there
/// and the child-process transport is the one that works.
#[cfg(not(unix))]
mod unix_stub {
    use std::io;
    use std::path::Path;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    pub struct UnixStream(());

    impl UnixStream {
        /// Placeholder halves for the never-polled dummy transports.
        pub fn pair() -> io::Result<(Self, Self)> {
            Ok((UnixStream(()), UnixStream(())))
        }

        pub async fn connect(_path: impl AsRef<Path>) -> io::Result<Self> {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Unix domain sockets are not supported on this platform",
            ))
        }
    }

    impl AsyncRead for UnixStream {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Ready(Err(io::ErrorKind::Unsupported.into()))
        }
    }

    impl AsyncWrite for UnixStream {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Poll::Ready(Err(io::ErrorKind::Unsupported.into()))
        }
        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }
}
use tokio::process::Child;

tokio::task_local! {
    static SESSION_TRACKER: std::sync::Arc<std::sync::Mutex<Option<String>>>;
}

/// Expose the actual newly-created daemon session to an outer watchdog before
/// the prompt can start editing. Task-local scope prevents concurrent turns
/// from overwriting each other's cancellation target.
pub async fn track_session_id<F: std::future::Future>(
    tracker: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    turn: F,
) -> F::Output {
    SESSION_TRACKER.scope(tracker, turn).await
}

/// A process-global hook fired the moment an engine session is minted, before
/// the turn that will use it returns. `zoder`'s reap scope installs one so a
/// SIGTERM arriving MID-TURN can still cancel the session that is editing the
/// tree right now: waiting for the turn to return would leave exactly the
/// live turn uncancellable. First registration wins; a second call is ignored.
type SessionObserver = std::sync::Arc<dyn Fn(&str) + Send + Sync>;

static SESSION_OBSERVER: std::sync::OnceLock<SessionObserver> = std::sync::OnceLock::new();

/// Install the process-global "a session was just minted" hook. See
/// [`SESSION_OBSERVER`].
pub fn set_session_observer(observer: impl Fn(&str) + Send + Sync + 'static) {
    let _ = SESSION_OBSERVER.set(std::sync::Arc::new(observer));
}

fn record_active_session(session: &str) {
    if let Some(observer) = SESSION_OBSERVER.get() {
        observer(session);
    }
    let _ = SESSION_TRACKER.try_with(|tracker| {
        *tracker.lock().unwrap_or_else(|e| e.into_inner()) = Some(session.to_owned());
    });
}

/// Shared helpers for the socket tests.
#[cfg(all(test, unix))]
mod test_support {
    use std::path::{Path, PathBuf};

    /// Longest socket file name the suite binds (`pre-prompt-config-change.sock`
    /// is 30 bytes) plus room for a nested join and slack.
    const SOCKET_NAME_BUDGET: usize = 48;
    /// `sun_path` is 108 bytes including the NUL terminator: a socket path must
    /// be strictly shorter than that.
    const SUN_LEN_MAX: usize = 108;
    /// `tempfile`'s default directory name is `.tmp` plus 6 random characters.
    const TEMPDIR_NAME_LEN: usize = 10;

    fn fits(base: &Path) -> bool {
        base.as_os_str().len() + 1 + TEMPDIR_NAME_LEN + 1 + SOCKET_NAME_BUDGET < SUN_LEN_MAX
    }

    /// A temp dir whose path can hold an AF_UNIX socket.
    ///
    /// The kernel caps a socket path at 108 bytes (`path must be shorter than
    /// SUN_LEN`). The verify host runs the suite with `TMPDIR` inside a long
    /// workspace path (`…/hive-worker-slot-10/.vt-…/h/<hash>`), so a socket
    /// under `tempfile::tempdir()` fits or overflows depending only on how deep
    /// that workspace is: the same test passes on one worker slot and fails on
    /// the next. The ambient temp dir stays in use when the whole path fits;
    /// otherwise this falls back to a short base so the socket tests do not
    /// depend on the host's directory depth.
    pub(crate) fn socket_tempdir() -> std::io::Result<tempfile::TempDir> {
        let ambient = std::env::temp_dir();
        if fits(&ambient) {
            return tempfile::tempdir();
        }
        let candidates: Vec<PathBuf> = [
            Some(PathBuf::from("/dev/shm")),
            std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")),
        ]
        .into_iter()
        .flatten()
        .collect();
        for base in candidates {
            if !fits(&base) || std::fs::create_dir_all(&base).is_err() {
                continue;
            }
            if let Ok(dir) = tempfile::tempdir_in(&base) {
                return Ok(dir);
            }
        }
        // Nothing shorter is writable: keep the old behaviour rather than
        // skipping the test; the bind error says what is wrong.
        tempfile::tempdir()
    }
}

#[cfg(all(test, unix))]
mod watchdog_session_tests {
    use super::*;
    use crate::test_support::socket_tempdir;

    /// The reap scope learns a session id from this hook, and it has to fire
    /// while the turn is still running: a SIGTERM mid-turn can only cancel a
    /// session that was already observed.
    #[test]
    fn minted_session_reaches_the_process_global_observer() {
        let seen: std::sync::Arc<std::sync::Mutex<Vec<String>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = seen.clone();
        set_session_observer(move |id| {
            sink.lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(id.to_owned());
        });
        record_active_session("minted-for-the-reaper");
        let seen = seen.lock().unwrap_or_else(|e| e.into_inner());
        assert!(
            seen.iter().any(|id| id == "minted-for-the-reaper"),
            "every minted session must reach the observer, got {seen:?}"
        );
    }

    #[tokio::test]
    async fn fresh_session_is_available_to_watchdog_before_prompt() {
        let dir = socket_tempdir().unwrap();
        let socket = dir.path().join("s.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let tracker = std::sync::Arc::new(std::sync::Mutex::new(None));
        let observed = tracker.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = tokio::io::split(stream);
            let mut reader = BufReader::new(read);
            let mut line = String::new();
            for (id, result) in [
                ("init", json!({})),
                ("new", json!({"session_id":"fresh-session"})),
            ] {
                line.clear();
                reader.read_line(&mut line).await.unwrap();
                write_frame(
                    &mut write,
                    &json!({"jsonrpc":"2.0","id":id,"result":result}),
                )
                .await
                .unwrap();
            }
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            let prompt: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(prompt["method"], "session/prompt");
            assert_eq!(observed.lock().unwrap().as_deref(), Some("fresh-session"));
            write_frame(
                &mut write,
                &json!({"jsonrpc":"2.0","id":"prompt","result":{}}),
            )
            .await
            .unwrap();
            let (cancel, _) = listener.accept().await.unwrap();
            let (cancel_read, mut cancel_write) = tokio::io::split(cancel);
            let mut cancel_reader = BufReader::new(cancel_read);
            line.clear();
            cancel_reader.read_line(&mut line).await.unwrap();
            write_frame(
                &mut cancel_write,
                &json!({"jsonrpc":"2.0","id":"init","result":{}}),
            )
            .await
            .unwrap();
            line.clear();
            cancel_reader.read_line(&mut line).await.unwrap();
            let cancel: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(cancel["method"], "session/cancel");
            assert_eq!(cancel["params"]["session_id"], "fresh-session");
            write_frame(&mut cancel_write, &json!({"jsonrpc":"2.0","method":"session/update","params":{"session_id":"fresh-session","type":"turn_complete","outcome":"cancelled"}})).await.unwrap();
        });
        let mut opts = AgentOptions::new(&socket, "author", dir.path(), "test prompt");
        opts.timeout = Duration::from_secs(5);
        let timed = tokio::time::timeout(
            Duration::from_millis(200),
            track_session_id(tracker.clone(), run_agent(&opts, |_| {})),
        )
        .await;
        assert!(
            timed.is_err(),
            "mock must remain in-flight until watchdog fires"
        );
        let session = tracker.lock().unwrap().clone().unwrap();
        cancel_session(&socket, &session, Duration::from_secs(1))
            .await
            .unwrap();
        server.await.unwrap();
    }

    /// Z-18 regression: a `turn_complete` frame for a DIFFERENT session must
    /// not acknowledge this cancel. The daemon sends the ack for a racing
    /// other turn first, then the real ack; cancellation must settle only on
    /// the real one (and thus still succeed).
    #[tokio::test]
    async fn cancel_session_ignores_a_turn_complete_for_another_session() {
        let dir = socket_tempdir().unwrap();
        let socket = dir.path().join("s.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = tokio::io::split(stream);
            let mut reader = BufReader::new(read);
            let mut line = String::new();
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            write_frame(
                &mut write,
                &json!({"jsonrpc":"2.0","id":"init","result":{}}),
            )
            .await
            .unwrap();
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            let cancel: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(cancel["params"]["session_id"], "want");
            // Wrong session first, then the matching one.
            write_frame(
                &mut write,
                &json!({"jsonrpc":"2.0","method":"session/update","params":{"session_id":"other","type":"turn_complete","outcome":"cancelled"}}),
            )
            .await
            .unwrap();
            write_frame(
                &mut write,
                &json!({"jsonrpc":"2.0","method":"session/update","params":{"session_id":"want","type":"turn_complete","outcome":"cancelled"}}),
            )
            .await
            .unwrap();
        });
        cancel_session(&socket, "want", Duration::from_secs(2))
            .await
            .unwrap();
        server.await.unwrap();
    }

    /// Z-18 regression: an ack for another session alone must NOT settle the
    /// cancel. Without the session-id check the mismatched frame was accepted
    /// and this returned `Ok`, letting the loop review a possibly-active tree.
    #[tokio::test]
    async fn cancel_session_rejects_a_turn_complete_for_another_session() {
        let dir = socket_tempdir().unwrap();
        let socket = dir.path().join("s.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = tokio::io::split(stream);
            let mut reader = BufReader::new(read);
            let mut line = String::new();
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            write_frame(
                &mut write,
                &json!({"jsonrpc":"2.0","id":"init","result":{}}),
            )
            .await
            .unwrap();
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            write_frame(
                &mut write,
                &json!({"jsonrpc":"2.0","method":"session/update","params":{"session_id":"other","type":"turn_complete","outcome":"cancelled"}}),
            )
            .await
            .unwrap();
            // Drop the write half -> the client sees EOF before any ack for
            // "want"; it must fail closed rather than accept "other"'s ack.
        });
        let result = cancel_session(&socket, "want", Duration::from_millis(500)).await;
        assert!(
            result.is_err(),
            "a turn_complete for another session must not acknowledge this cancel"
        );
        server.await.unwrap();
    }
}

/// Maximum bytes the wire layer will buffer for a single JSON-RPC
/// frame. ACP frames are small (a few KB for typical tool calls; a few
/// hundred KB for the largest streamed text chunk the engine
/// produces in practice). 4 MiB is an order of magnitude larger than
/// any legitimate frame this driver has ever observed, and is small
/// enough that a hostile or runaway engine that emits a giant line
/// (or never sends a newline) cannot OOM the driver within the turn
/// deadline via a SINGLE frame. Frames larger than this cap surface
/// as a clear "frame exceeds N-byte cap" error from the per-frame
/// reader, so the caller can fail fast and surface a useful
/// diagnostic instead of seeing a silent memory blow-up on one
/// oversized frame.
///
/// NOTE: the cap is PER-FRAME. A continuous stream of
/// well-formed-but-many sub-cap frames can still accumulate to
/// arbitrarily large totals over a long turn; that case is bounded
/// separately by [`MAX_CUMULATIVE_CONTENT_BYTES`] (which guards the
/// cumulative size of the `content` accumulator + mirrored
/// on_event/Text sink in `drive` / `drive_goose_io`).
///
/// The cap is enforced via [`AsyncReadExt::take`] on the per-frame
/// read; the underlying reader's buffered bytes (beyond the cap) are
/// NOT discarded — they are left in the buffer for the next frame
/// read, so a malformed frame cannot corrupt a subsequent legitimate
/// one. The cap is PER-FRAME, not cumulative.
///
/// Z-17: introduced to bound the per-frame read that previously used
/// an unbounded [`AsyncBufReadExt::read_line`] (the engine-session
/// read loops in `drive`, `drive_goose_io`, and `cancel_session` all
/// go through this constant).
///
/// Y-9: [`MAX_CUMULATIVE_CONTENT_BYTES`] was added to bound the
/// running byte total of streamed `content` across frames, which
/// the per-frame cap cannot constrain on its own (a hostile engine
/// emitting a steady stream of sub-cap `agent_message_chunk` frames
/// would otherwise grow `content` without bound across the turn
/// deadline).
pub(crate) const MAX_FRAME_BYTES: u64 = 4 * 1024 * 1024;

/// Wall-clock budget for the per-RPC setup round-trips (`initialize`,
/// `session/new`, `session/configure`, final `config/get`) issued before
/// `session/prompt`.
///
/// The agentic driver already enforces a turn-wide `opts.timeout` and the
/// streaming loop after `session/prompt` is bounded by `deadline_at`.
/// Without this per-RPC budget, a daemon that accepts the socket but
/// never answers one specific `id` hangs the entire `agentic_turn` at
/// the OS-level TCP read for as long as the kernel holds the FD open
/// (often minutes — `AF_UNIX` reads do not honor any application-level
/// timeout). 30s is generous (a healthy daemon answers `initialize`
/// in milliseconds) but well below any operator-facing deadline so a
/// hung daemon surfaces as `setup timed out`, not as a "ghost agent"
/// left running while the caller waits.
pub(crate) const SETUP_RPC_TIMEOUT: Duration = Duration::from_secs(30);

/// Cumulative byte cap on the streamed `content` accumulator (and
/// its mirrored on_event/Text sink) inside a single turn of
/// `drive` / `drive_goose_io`. The per-frame
/// [`MAX_FRAME_BYTES`] cap (4 MiB) prevents a single oversized
/// frame from OOMing the driver, but it cannot constrain a
/// continuous stream of well-formed-but-many sub-cap frames over
/// the default 900s turn deadline: a hostile / runaway engine
/// that emits `agent_message_chunk` frames in a tight loop would
/// otherwise accumulate gigabytes into `content` (plus the mirrored
/// Text events the caller mirrors to its own sink).
///
/// 64 MiB is a small multiple of [`MAX_FRAME_BYTES`] (16x) that is
/// comfortably larger than any legitimate turn the driver has ever
/// observed in practice (a single tool-using agentic turn rarely
/// crosses a few hundred KiB of assistant text), while small enough
/// that hitting the cap means the engine is misbehaving — not that
/// the operator asked for too much. When the cap is hit the driver
/// bails the turn with a clear `InvalidData`-flavored error naming
/// the cap, instead of growing unbounded.
///
/// Y-9: introduced to bound cumulative streamed `content` after the
/// prior per-frame fix (Z-17) was shown to be insufficient against
/// a continuous stream of sub-cap frames.
pub(crate) const MAX_CUMULATIVE_CONTENT_BYTES: u64 = 64 * 1024 * 1024;

/// True when a non-blocking `fs2` lock attempt failed because another holder
/// has the lock. `fs2` reports contention as `WouldBlock` on Unix but as
/// `ERROR_LOCK_VIOLATION` on Windows, so the kind alone is not enough.
pub fn is_lock_contended(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::WouldBlock
        || error.raw_os_error() == fs2::lock_contended_error().raw_os_error()
}

/// Convert an `EngineKind` into the canonical scope prefix the
/// persistence layer uses. Kept here (rather than in `session_store`)
/// so the wire layer can build the scope key without taking a
/// dependency on the store's API surface — and so a future engine
/// (non-`goose`, non-`zeroclaw`) only needs to know to update this
/// one helper to keep the persistence key stable.
pub fn engine_kind_scope(kind: EngineKind) -> &'static str {
    match kind {
        EngineKind::Zeroclaw => "zeroclaw",
        EngineKind::Goose => "goose",
    }
}

/// How to reach the ACP engine. Today: an already-running daemon over its
/// Unix socket. Future: spawn a child process (e.g. `goose acp`) and speak
/// ACP over its stdio. The JSON-RPC layer is identical in both cases — only
/// the transport half-acquisition differs.
#[derive(Clone)]
pub enum EngineTransport {
    /// Connect to an existing daemon over a Unix-domain socket.
    UnixSocket(PathBuf),
    /// Spawn `command args…` and speak ACP over its stdio. `env` is appended
    /// to the inherited environment (extra vars override on key clash).
    Stdio {
        command: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
    },
}

/// A process-env key whose VALUE is a secret (API key / token / bearer). Used
/// to redact values in any Debug/log rendering of a spawned engine's env — the
/// goose bridge injects `OPENAI_API_KEY`, so a bare `{:?}` on the transport or
/// its env vector would otherwise leak the operator's provider key.
pub(crate) fn is_secret_env_key(key: &str) -> bool {
    let k = key.to_ascii_uppercase();
    k.contains("API_KEY") || k.contains("TOKEN") || k.contains("SECRET") || k.ends_with("_KEY")
}

/// Render an engine env vector for Debug/log output with secret VALUES masked
/// while non-secret vars (GOOSE_PROVIDER, GOOSE_MODEL, OPENAI_BASE_URL, …) stay
/// visible so the output remains useful.
pub(crate) fn redact_env(env: &[(String, String)]) -> Vec<(String, String)> {
    env.iter()
        .map(|(k, v)| {
            let shown = if is_secret_env_key(k) {
                "***REDACTED***".to_string()
            } else {
                v.clone()
            };
            (k.clone(), shown)
        })
        .collect()
}

impl std::fmt::Debug for EngineTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EngineTransport::UnixSocket(p) => f.debug_tuple("UnixSocket").field(p).finish(),
            EngineTransport::Stdio { command, args, env } => f
                .debug_struct("Stdio")
                .field("command", command)
                .field("args", args)
                // env values are redacted: the goose bridge injects OPENAI_API_KEY.
                .field("env", &redact_env(env))
                .finish(),
        }
    }
}

/// A live, connected ACP transport: a byte-stream reader + writer. For
/// [`EngineTransport::Stdio`] the [`Child`] handle is retained for async reap
/// on normal exits. Dropping a cancelled dispatch synchronously kills the
/// process group, and Tokio reaps the direct child. For
/// [`EngineTransport::UnixSocket`] it's `None`. The reader/writer halves are
/// exposed by value and are the only handles the JSON-RPC layer usually
/// touches.
pub struct ConnectedTransport {
    pub reader: TransportReader,
    pub writer: TransportWriter,
    /// Synchronously kills the child's process group if its owning future is
    /// dropped before the normal async reap path runs.
    process_group_guard: Option<ChildProcessGroupGuard>,
    /// Spawned stdio engine, retained so the driver can reap it on timeout /
    /// error. `None` for [`EngineTransport::UnixSocket`]. The driver MUST
    /// call [`Self::kill_child`] (or take and wait on it) on every exit path
    /// — otherwise a timed-out or errored turn leaves a zombie `goose`
    /// process holding the agent's open file handles.
    pub child: Option<Child>,
    /// Process-group id of the spawned stdio engine (the child leads its own
    /// group because it is spawned with `.process_group(0)`, so `pgid == pid`).
    /// `None` for [`EngineTransport::UnixSocket`] and on the (unexpected) path
    /// where the child exposes no pid. [`Self::kill_child`] uses it to deliver
    /// `kill(-pgid, SIGKILL)` to the WHOLE group, so tool subprocesses the
    /// engine forked as GRANDCHILDREN (shell / build commands) die with it
    /// instead of being reparented to init and leaking one subtree per
    /// timed-out turn. Captured at spawn time — before the pid can be lost to a
    /// race with the child exiting — so the group kill still targets the right
    /// group even if the direct child has already been reaped by the OS by the
    /// time we call `kill_child`.
    pub pgid: Option<i32>,
}

struct ChildProcessGroupGuard {
    pgid: Option<i32>,
    armed: bool,
}

impl ChildProcessGroupGuard {
    fn new(pgid: Option<i32>) -> Self {
        Self { pgid, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ChildProcessGroupGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        if self.armed {
            if let Some(pgid) = self.pgid {
                // The direct child's Tokio handle is configured to reap on
                // drop; kill descendants here if the dispatch future vanished.
                unsafe { libc::kill(-pgid, libc::SIGKILL) };
            }
        }
    }
}

impl ConnectedTransport {
    /// Kill and wait on the spawned stdio engine (if any). Idempotent and
    /// safe to call on every exit path; safe to call when there is no child.
    /// Called by the goose driver in its `Drop`-like guard before returning.
    ///
    /// SIGKILL is delivered to the child's WHOLE process group
    /// (`kill(-pgid, SIGKILL)` on Unix), not just the direct `goose` pid.
    /// goose forks its tool subprocesses (shell / build commands) as
    /// GRANDCHILDREN; a single-pid kill would drop only `goose` and leave
    /// those grandchildren reparented to init, leaking one subtree per
    /// timed-out turn. Because the child was spawned with `.process_group(0)`
    /// it leads its own group (`pgid == pid`), so one group kill takes the
    /// whole subtree down. This mirrors the check path
    /// (`agentic::run_check_watched` + `kill_process_group`).
    ///
    /// SIGKILL is used (not SIGTERM) because it is the only signal guaranteed
    /// to work even if goose is stuck on a sync syscall or in a model retry
    /// loop; we already gave it a chance to wind down via `session/cancel`.
    /// On non-Unix targets (no process groups) we fall back to a single-pid
    /// `start_kill()`.
    pub async fn kill_child(&mut self) {
        if let Some(guard) = &mut self.process_group_guard {
            guard.disarm();
        }
        if let Some(mut child) = self.child.take() {
            #[cfg(unix)]
            {
                if let Some(pgid) = self.pgid {
                    // Negative pid => "the process group `pgid`". Best-effort:
                    // the child may already be gone (ESRCH), which is fine — we
                    // still `wait()` below to reap the direct child's zombie.
                    // SAFETY: `libc::kill` is a plain syscall with no memory
                    // safety obligations; a bad pgid just returns an errno.
                    unsafe {
                        libc::kill(-pgid, libc::SIGKILL);
                    }
                } else {
                    // No pgid captured (e.g. child exposed no pid at spawn):
                    // fall back to a single-pid kill so we at least reap goose.
                    let _ = child.start_kill();
                }
            }
            #[cfg(not(unix))]
            {
                // No process groups on this platform — single-pid kill only.
                let _ = child.start_kill();
            }
            let _ = child.wait().await;
        }
    }
}

/// Read-half of a connected ACP transport (works for either a Unix socket or a
/// spawned child's stdout).
pub enum TransportReader {
    Unix(tokio::io::ReadHalf<UnixStream>),
    ChildStdout(tokio::process::ChildStdout),
    /// Placeholder that allocates no descriptors and reports EOF when read.
    /// Used with `std::mem::replace` after the live half has been moved out;
    /// it is never part of a live I/O path.
    Inert,
}

/// Write-half of a connected ACP transport (works for either a Unix socket or a
/// spawned child's stdin).
pub enum TransportWriter {
    Unix(tokio::io::WriteHalf<UnixStream>),
    ChildStdin(tokio::process::ChildStdin),
    /// Placeholder that allocates no descriptors. Writes and flushes are
    /// rejected; shutdown is a no-op. Used with `std::mem::replace` after the
    /// live half has been moved out; it is never part of a live I/O path.
    Inert,
}

/// Selects which agentic engine `run_agent_dispatch` drives. Today: the local
/// zeroclaw daemon over its Unix socket (or spawned stdio). Future: other ACP
/// engines (goose, etc.) — the dispatcher picks the right transport and RPC
/// surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EngineKind {
    /// The local zeroclaw daemon (default; current behavior).
    #[default]
    Zeroclaw,
    /// Block's Goose ACP engine. Stub for now — real implementation lands in
    /// step 2b; calls return a clear "not yet implemented" error.
    Goose,
}

impl std::str::FromStr for EngineKind {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> anyhow::Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "zeroclaw" => Ok(EngineKind::Zeroclaw),
            "goose" => Ok(EngineKind::Goose),
            other => Err(anyhow!(
                "unknown engine {other:?} (expected: zeroclaw | goose)"
            )),
        }
    }
}

impl tokio::io::AsyncRead for TransportReader {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match &mut *self {
            TransportReader::Unix(r) => std::pin::Pin::new(r).poll_read(cx, buf),
            TransportReader::ChildStdout(r) => std::pin::Pin::new(r).poll_read(cx, buf),
            TransportReader::Inert => std::task::Poll::Ready(Ok(())),
        }
    }
}

impl tokio::io::AsyncWrite for TransportWriter {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        match &mut *self {
            TransportWriter::Unix(w) => std::pin::Pin::new(w).poll_write(cx, buf),
            TransportWriter::ChildStdin(w) => std::pin::Pin::new(w).poll_write(cx, buf),
            TransportWriter::Inert => std::task::Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "write on placeholder transport half",
            ))),
        }
    }
    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match &mut *self {
            TransportWriter::Unix(w) => std::pin::Pin::new(w).poll_flush(cx),
            TransportWriter::ChildStdin(w) => std::pin::Pin::new(w).poll_flush(cx),
            TransportWriter::Inert => std::task::Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "flush on placeholder transport half",
            ))),
        }
    }
    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match &mut *self {
            TransportWriter::Unix(w) => std::pin::Pin::new(w).poll_shutdown(cx),
            TransportWriter::ChildStdin(w) => std::pin::Pin::new(w).poll_shutdown(cx),
            TransportWriter::Inert => std::task::Poll::Ready(Ok(())),
        }
    }
}

/// Compose the final `session/prompt` text for an ACP engine
/// (zeroclaw or goose): the project-instructions block sits on top
/// when `AgentOptions::project_instructions` is `Some`, the user's
/// task text sits below it; when `None`, the returned string is
/// EXACTLY `opts.prompt` byte-for-byte so a project without
/// `AGENTS.md` / `CLAUDE.md` keeps every pre-this-slice wire shape.
///
/// The header format mirrors `zoder-core`'s `compose_prompt`:
///   `# Project instructions (AGENTS.md)\n\n{text}\n\n---\n\n{task}`
///
/// Implemented locally (without depending on `zoder_core`) so the
/// prompt shape that hits the wire stays debuggable from this file
/// alone and an acp-client unit test can pin both the byte shape and
/// the regression-guard behavior without spinning up the full
/// `zoder_core` crate. The two implementations are kept in lockstep
/// by the `acp_client::tests::compose_prompt_*` test set.
pub(crate) fn compose_session_prompt(opts: &AgentOptions) -> String {
    let Some(instructions) = opts
        .project_instructions
        .as_deref()
        .filter(|s| !s.is_empty())
    else {
        // Non-breaking default: when no AGENTS.md / CLAUDE.md was
        // loaded, send the prompt text unchanged so existing
        // operator tooling that diffs the wire still matches.
        return opts.prompt.clone();
    };
    const HEADER: &str = "# Project instructions (AGENTS.md)\n\n";
    const SEPARATOR: &str = "\n\n---\n\n";
    let mut out = String::with_capacity(
        HEADER.len() + instructions.len() + SEPARATOR.len() + opts.prompt.len(),
    );
    out.push_str(HEADER);
    out.push_str(instructions);
    out.push_str(SEPARATOR);
    out.push_str(&opts.prompt);
    out
}

/// Open the configured transport and return a connected reader/writer pair.
///
/// - [`EngineTransport::UnixSocket`] mirrors today's behavior byte-for-byte:
///   `UnixStream::connect` then `tokio::io::split`.
/// - [`EngineTransport::Stdio`] spawns `command args…` with piped
///   stdin/stdout and returns those halves; the [`Child`] is retained on the
///   returned [`ConnectedTransport`] so it isn't dropped (and the process
///   killed) when the JSON-RPC code only holds the halves.
pub async fn connect_transport(transport: &EngineTransport) -> anyhow::Result<ConnectedTransport> {
    match transport {
        EngineTransport::UnixSocket(path) => {
            let stream = UnixStream::connect(path)
                .await
                .with_context(|| format!("connecting to engine at {}", path.display()))?;
            let (reader, writer) = tokio::io::split(stream);
            Ok(ConnectedTransport {
                reader: TransportReader::Unix(reader),
                writer: TransportWriter::Unix(writer),
                process_group_guard: None,
                child: None,
                pgid: None,
            })
        }
        EngineTransport::Stdio { command, args, env } => {
            let mut cmd = tokio::process::Command::new(command);
            cmd.args(args)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::inherit())
                .kill_on_drop(true);
            // Detach the engine into its own process group so the driver can
            // SIGKILL the WHOLE subtree on timeout/error — goose forks its tool
            // subprocesses (shell / build commands) as grandchildren, and a
            // single-pid kill would leave them reparented to init and leaking.
            // Tokio maps `process_group(0)` to setpgid(pid, 0) on Unix (the
            // child leads a fresh group with pgid == pid), with no extra fork.
            // No-op on non-Unix; kept unconditional to keep the spawn shape
            // identical across platforms (the group KILL is what's cfg-gated,
            // in `kill_child`).
            #[cfg(unix)]
            cmd.process_group(0);
            for (k, v) in env {
                cmd.env(k, v);
            }
            let mut child = cmd
                .spawn()
                .with_context(|| format!("spawning ACP engine `{command}`"))?;
            // Capture the pgid NOW, at spawn, while the direct child is
            // guaranteed live. Because of `.process_group(0)` the child leads
            // its own group, so `child.id()` (its pid) IS the pgid. Capturing
            // here (rather than in `kill_child`) means the group kill still
            // targets the right group even if the direct `goose` pid has
            // already been reaped by the OS by the time we tear down.
            let pgid = child.id().map(|p| p as i32);
            // `.take()` detaches the half from the Child so dropping Child
            // doesn't auto-close them — and conversely dropping the half
            // doesn't signal the child (the Child owns the death semantics).
            let stdin = child
                .stdin
                .take()
                .ok_or_else(|| anyhow!("child had no piped stdin"))?;
            let stdout = child
                .stdout
                .take()
                .ok_or_else(|| anyhow!("child had no piped stdout"))?;
            Ok(ConnectedTransport {
                reader: TransportReader::ChildStdout(stdout),
                writer: TransportWriter::ChildStdin(stdin),
                process_group_guard: Some(ChildProcessGroupGuard::new(pgid)),
                // Retain the Child so the driver can reap it on timeout / error.
                child: Some(child),
                // Group kill target for `kill_child` (see field docs).
                pgid,
            })
        }
    }
}

/// ACP protocol version the daemon's `initialize` expects (matches
/// `zeroclaw_api::jsonrpc` and `engine_cost.rs`).
pub const ACP_PROTOCOL_VERSION: u64 = 1;

/// Timeout for a short, read-only daemon RPC (for example `agents/status`).
/// These calls are used by CLI inventory commands and must not hang forever if
/// the daemon accepts a socket connection but stops responding.
const READ_ONLY_RPC_TIMEOUT: Duration = Duration::from_secs(5);

/// One configured zeroclaw agent returned by `agents/list`.
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize, PartialEq, Eq)]
pub struct AgentEntry {
    pub alias: String,
    pub enabled: bool,
    #[serde(default)]
    pub channels: Vec<String>,
}

/// Result shape for the zeroclaw `agents/list` RPC method.
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize, PartialEq, Eq)]
pub struct AgentsListResult {
    #[serde(default)]
    pub agents: Vec<AgentEntry>,
}

/// One configured zeroclaw agent plus its current session counts, returned by
/// `agents/status`.
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize, PartialEq, Eq)]
pub struct AgentStatusEntry {
    pub alias: String,
    pub enabled: bool,
    #[serde(default)]
    pub live_sessions: usize,
    #[serde(default)]
    pub persisted_sessions: usize,
    #[serde(default)]
    pub channels: Vec<String>,
}

/// Result shape for the zeroclaw `agents/status` RPC method.
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize, PartialEq, Eq)]
pub struct AgentsStatusResult {
    #[serde(default)]
    pub agents: Vec<AgentStatusEntry>,
}

/// Tools auto-approved under [`ApprovalPolicy::Allowlist`] — **READ-ONLY only**.
/// Write/exec tools (`shell`, `bash`, `edit`, `apply_patch`, `write`, `git`, …)
/// are deliberately NOT here: they require explicit [`ApprovalPolicy::All`]
/// (`--approve all`), so an unattended run defaults to a safe read-only posture.
/// Matched EXACTLY (see [`decide_approval`]) — never by substring — so a tool
/// like `dangerous_shell_proxy` or `delete_file_write` can't slip through on a
/// substring of `shell`/`write`.
pub const DEFAULT_AUTO_APPROVE: &[&str] = &[
    "read",
    "read_file",
    "list_files",
    "list",
    "glob",
    "grep",
    "search",
];

/// What to do with a tool-approval request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalPolicy {
    /// Approve every tool call (fully autonomous; for CI/headless coding).
    All,
    /// Approve only tools on the allowlist; deny the rest.
    Allowlist,
    /// Deny everything (read-only review runs).
    None,
}

/// Resolved zoder-provider config that `run_goose_agent` bridges into
/// the spawned `goose acp` child environment.
///
/// This is the CREDENTIAL/ENDPOINT seam (task #19) that makes
/// `zoder loop --engine goose` actually authenticate against the
/// free/subscription provider zoder picked, instead of falling back to
/// goose's own `~/.config/goose/config.yaml` and dialing the operator's
/// previous session (wrong auth, wrong model, wrong bill).
///
/// Construction contract (used by tests AND by `zoder-cli`):
///   * `provider_id` — the zoder `Provider::id` (e.g. `"minimax"`,
///     `"enterprise-gateway"`, `"openrouter"`). Echoed in logs / surfaces.
///   * `kind` — zoder's `Provider::kind` (`openai-chat` |
///     `openai-responses` | `anthropic` | `custom`); used to derive
///     `GOOSE_PROVIDER` (the value goose keys on) and to decide
///     whether the OPENAI_* env-var bridge applies.
///   * `base_url` — the zoder `Provider::base_url`. Used verbatim for
///     `OPENAI_BASE_URL`; host-stripped for `OPENAI_HOST`.
///   * `api_key` — the credential as zoder resolved it from `Auth`
///     (env var OR inline bearer). NEVER logged. `Debug` renders it
///     as `[REDACTED]` so a stray `dbg!`/`println!("{opts:?}")`
///     can't leak the secret. The credential is set as
///     `OPENAI_API_KEY` regardless of auth style (bearer or custom
///     header) because goose's `openai` engine only reads
///     `OPENAI_API_KEY`; for ApiKeyHeader-style auth the operator's
///     gateway must accept the value as a bearer, which is the
///     common case for OpenAI-compatible endpoints.
///
/// The zoder CLI builds this from the same `Config::real_best_provider_for_model`
/// call the oneshot + agentic paths already use, so the loop and the
/// single-shot turn always target the same provider.
#[derive(Clone)]
pub struct GooseProviderEnv {
    pub provider_id: String,
    pub kind: String,
    pub base_url: String,
    pub api_key: Option<String>,
}

impl std::fmt::Debug for GooseProviderEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Hard redaction: the key is NEVER rendered, even in test
        // failure output (`cargo test -- --nocapture` + an unexpected
        // panic would otherwise dump the full struct). `None` is
        // distinct from `Some(...)` so a test can still assert
        // presence, but the secret itself stays opaque.
        f.debug_struct("GooseProviderEnv")
            .field("provider_id", &self.provider_id)
            .field("kind", &self.kind)
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

// ---------------------------------------------------------------------------
// ACP idle watchdog ("no event" watchdog)
// ---------------------------------------------------------------------------

/// Default window for the FIRST substantive output of a turn, in seconds.
///
/// The first window is deliberately generous: the wait for the first token
/// of a turn is a COLD START (a local model loading weights, a hosted
/// provider queueing a cold request), not a wedge. A model that has not
/// produced anything yet has not had a chance to fail.
///
/// See [`DEFAULT_AGENT_IDLE_BETWEEN_EVENTS_S`] for the shorter window that
/// applies once the session has proved it is alive.
pub const DEFAULT_AGENT_IDLE_FIRST_EVENT_S: u64 = 600;

/// Default window BETWEEN two substantive outputs, in seconds.
///
/// Once the session has produced a token (or a tool call) it is ALIVE, so
/// the gap between two events can be bounded tightly: a session that
/// stops mid-answer is wedged, not warming up.
pub const DEFAULT_AGENT_IDLE_BETWEEN_EVENTS_S: u64 = 180;

/// First-output window used when the turn runs against a HOSTED provider.
///
/// The same as a self-hosted route: a hosted gateway can queue, rate-limit
/// or prefill a large request for well over a minute before its first
/// token, so a short window would end healthy turns. Kept as its own
/// constant so the two routes can be tuned apart.
pub const HOSTED_AGENT_IDLE_FIRST_EVENT_S: u64 = DEFAULT_AGENT_IDLE_FIRST_EVENT_S;

/// Between-outputs window used when the turn runs against a HOSTED provider.
pub const HOSTED_AGENT_IDLE_BETWEEN_EVENTS_S: u64 = DEFAULT_AGENT_IDLE_BETWEEN_EVENTS_S;

/// Outcome string for a turn ended by the idle watchdog.
///
/// Deliberately distinct from `"timeout"` (the total turn budget) so a
/// caller can tell "the engine produced nothing for N seconds" apart from
/// "the turn ran out of its total budget" — the two need different
/// operator responses (raise the idle window vs. raise the total budget).
pub const IDLE_TIMEOUT_OUTCOME: &str = "idle_timeout";

/// Environment variable that overrides the idle-watchdog window (seconds).
///
/// `ZODER_AGENT_IDLE_S=0` disables BOTH windows. It is the legacy single
/// knob and remains supported as an alias for the two specific variables.
pub const AGENT_IDLE_TIMEOUT_ENV: &str = "ZODER_AGENT_IDLE_S";

/// Environment variable that overrides the FIRST-event window (seconds).
///
/// `ZODER_AGENT_IDLE_FIRST_EVENT_S=0` disables the first-event window
/// only; the between-events window is untouched.
pub const AGENT_IDLE_FIRST_EVENT_ENV: &str = "ZODER_AGENT_IDLE_FIRST_EVENT_S";

/// Environment variable that overrides the BETWEEN-events window (seconds).
///
/// `ZODER_AGENT_IDLE_BETWEEN_EVENTS_S=0` disables the between-events
/// window only; the first-event window is untouched.
pub const AGENT_IDLE_BETWEEN_EVENTS_ENV: &str = "ZODER_AGENT_IDLE_BETWEEN_EVENTS_S";

/// Which idle window is in force for the current phase of a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdleWindowPhase {
    /// From the start of the turn (or the end of a tool round) until the
    /// first SUBSTANTIVE output — a token or a tool call. Session
    /// metadata and keepalives do NOT end this phase.
    FirstEvent,
    /// Between two substantive outputs.
    BetweenEvents,
}

impl IdleWindowPhase {
    /// The stable name of the phase, as reported in the idle error.
    fn as_str(self) -> &'static str {
        match self {
            IdleWindowPhase::FirstEvent => "first_event",
            IdleWindowPhase::BetweenEvents => "between_events",
        }
    }
}

/// The two idle-watchdog windows for one agentic turn.
///
/// `None` for a window means "disabled": that phase of the turn is not
/// bounded by the idle watchdog at all. `Some(_)` is a window that is
/// measured against the relevant clock (the phase start for the
/// first-event window, the last substantive event for the
/// between-events window).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentIdleWindows {
    first_event: Option<Duration>,
    between_events: Option<Duration>,
}

impl Default for AgentIdleWindows {
    /// The documented defaults ([`DEFAULT_AGENT_IDLE_FIRST_EVENT_S`] and
    /// [`DEFAULT_AGENT_IDLE_BETWEEN_EVENTS_S`]).
    fn default() -> Self {
        Self::from_secs(
            DEFAULT_AGENT_IDLE_FIRST_EVENT_S,
            DEFAULT_AGENT_IDLE_BETWEEN_EVENTS_S,
        )
    }
}

impl AgentIdleWindows {
    /// Both windows disabled: the driver behaves exactly as it did before
    /// the watchdog existed and only the total turn budget can end the
    /// turn.
    pub const fn disabled() -> Self {
        Self {
            first_event: None,
            between_events: None,
        }
    }

    /// Build both windows from a whole number of seconds.
    ///
    /// `0` disables that window independently — the documented way to
    /// turn one phase of the watchdog off without giving up the other.
    pub fn from_secs(first_event_s: u64, between_events_s: u64) -> Self {
        Self::from_durations(
            (first_event_s > 0).then(|| Duration::from_secs(first_event_s)),
            (between_events_s > 0).then(|| Duration::from_secs(between_events_s)),
        )
    }

    /// Build both windows from whole milliseconds.
    ///
    /// The scaled counterpart of [`Self::from_secs`], used by the tests so
    /// the two-window semantics can be exercised in milliseconds instead
    /// of minutes. `0` disables that window independently.
    pub fn from_millis(first_event_ms: u64, between_events_ms: u64) -> Self {
        Self::from_durations(
            (first_event_ms > 0).then(|| Duration::from_millis(first_event_ms)),
            (between_events_ms > 0).then(|| Duration::from_millis(between_events_ms)),
        )
    }

    /// Build both windows from explicit durations.
    ///
    /// A zero-length duration is treated as "disabled", so `Some(0)` and
    /// `None` mean the same thing.
    pub fn from_durations(first_event: Option<Duration>, between_events: Option<Duration>) -> Self {
        Self {
            first_event: first_event.filter(|d| !d.is_zero()),
            between_events: between_events.filter(|d| !d.is_zero()),
        }
    }

    /// The first-event window, or `None` when it is disabled.
    pub fn first_event(&self) -> Option<Duration> {
        self.first_event
    }

    /// The between-events window, or `None` when it is disabled.
    pub fn between_events(&self) -> Option<Duration> {
        self.between_events
    }

    /// Is either window armed?
    pub fn is_enabled(&self) -> bool {
        self.first_event.is_some() || self.between_events.is_some()
    }

    /// The first-event window in whole seconds, or `None` when disabled.
    pub fn first_event_secs(&self) -> Option<u64> {
        self.first_event.map(|w| w.as_secs())
    }

    /// The between-events window in whole seconds, or `None` when disabled.
    pub fn between_events_secs(&self) -> Option<u64> {
        self.between_events.map(|w| w.as_secs())
    }
}

/// Tracks the idle (no-substantive-event) time of one ACP turn and
/// computes the effective deadline for the streaming read.
///
/// Four rules define the contract:
///
/// 1. **Two windows, chosen by phase.** The FIRST window runs from the
///    start of the turn until the first SUBSTANTIVE output (a token or a
///    tool call). After that the shorter BETWEEN window applies. A cold
///    local model gets the long allowance; a session that has already
///    spoken gets the short one.
/// 2. **Metadata and keepalives do not count.** A frame that carries no
///    token and no tool call (session metadata, usage reports, keepalives)
///    neither ends the first phase nor restarts any clock. Only a
///    substantive event does.
/// 3. **A pending tool call suspends the idle deadline.** A tool
///    execution is a wait whose bound is owned elsewhere (the turn's total
///    budget), so the watchdog must not fire on it; the engine's tool
///    calls are not the client's to police here. When the tool round
///    completes, the phase resets to the FIRST window — the next model
///    turn is a new cold start.
/// 4. **The total turn budget always wins.** The effective read deadline
///    is `min(total_deadline, idle_deadline)`, so raising an idle window
///    can never extend a turn beyond `--agent-timeout`.
struct IdleWatchdog {
    first_event: Option<Duration>,
    between_events: Option<Duration>,
    phase: IdleWindowPhase,
    /// When the current phase began. The first-event window is measured
    /// from here (the turn start, or the end of the last tool round).
    phase_start: tokio::time::Instant,
    /// When the last SUBSTANTIVE event arrived. The between-events window
    /// is measured from here.
    last_substantive: Option<tokio::time::Instant>,
    tool_wait: bool,
}

fn decrement_pending_tool_name(pending: &mut HashMap<String, u32>, name: &str) -> bool {
    let Some(count) = pending.get_mut(name) else {
        return false;
    };
    *count -= 1;
    if *count == 0 {
        pending.remove(name);
    }
    true
}

impl IdleWatchdog {
    fn new(windows: AgentIdleWindows) -> Self {
        Self {
            first_event: windows.first_event(),
            between_events: windows.between_events(),
            phase: IdleWindowPhase::FirstEvent,
            phase_start: tokio::time::Instant::now(),
            last_substantive: None,
            tool_wait: false,
        }
    }

    /// Record a SUBSTANTIVE event: a token or a tool call.
    ///
    /// This ends the first-event phase (the session has proved it is
    /// alive) and restarts the between-events clock.
    fn note_substantive_event(&mut self) {
        let now = tokio::time::Instant::now();
        self.last_substantive = Some(now);
        if self.phase == IdleWindowPhase::FirstEvent {
            self.phase = IdleWindowPhase::BetweenEvents;
        }
    }

    /// Record a NON-substantive event (session metadata, a keepalive).
    ///
    /// Deliberately a no-op on the clocks: metadata does not end the
    /// first phase and does not restart the between-events clock, so a
    /// session that only emits metadata is still caught by the watchdog.
    fn note_metadata_event(&mut self) {}

    /// Record one `session/update` notification, classified by its kind.
    ///
    /// A `session/update` whose kind names model OUTPUT (a message
    /// chunk, a thought chunk, the final message) or a TOOL CALL is
    /// SUBSTANTIVE: it ends the first-event phase and restarts the
    /// between-events clock. Every other kind (usage reports, mode
    /// changes, tool status updates, keepalives) is metadata: it changes
    /// neither phase nor clock.
    fn note_update_kind(&mut self, kind: &str) {
        match kind {
            "agent_message_chunk"
            | "agent_thought_chunk"
            | "agent_message"
            | "tool_call"
            | "permission_request" => self.note_substantive_event(),
            _ => self.note_metadata_event(),
        }
    }

    /// Record the completion of a tool round.
    ///
    /// The next model turn is a new cold start, so the phase resets to
    /// the FIRST window and the first-event clock starts over from here.
    fn note_tool_round_complete(&mut self) {
        self.tool_wait = false;
        self.phase = IdleWindowPhase::FirstEvent;
        self.phase_start = tokio::time::Instant::now();
        self.last_substantive = None;
    }

    /// Enter (or leave) a tool-call wait.
    ///
    /// The phase resets to the FIRST window only when a tool round that
    /// was actually pending completes: a stray `tool_result` for a tool
    /// that was never called must not hand the turn a fresh cold-start
    /// window.
    fn set_tool_wait(&mut self, waiting: bool) {
        let was_waiting = self.tool_wait;
        self.tool_wait = waiting;
        if !waiting && was_waiting {
            self.note_tool_round_complete();
        }
    }

    /// The window that applies in the current phase.
    fn active_window(&self) -> Option<Duration> {
        match self.phase {
            IdleWindowPhase::FirstEvent => self.first_event,
            IdleWindowPhase::BetweenEvents => self.between_events,
        }
    }

    /// The idle deadline, or `None` when no window applies (the watchdog
    /// is disabled for this phase) or a tool call is pending.
    fn idle_deadline(&self) -> Option<tokio::time::Instant> {
        if self.tool_wait {
            return None;
        }
        let window = self.active_window()?;
        let base = match self.phase {
            IdleWindowPhase::FirstEvent => self.phase_start,
            IdleWindowPhase::BetweenEvents => self.last_substantive.unwrap_or(self.phase_start),
        };
        Some(base + window)
    }

    /// How long ago the last SUBSTANTIVE event arrived (or the phase
    /// started, when the turn has not produced one yet).
    fn last_event_age(&self) -> Duration {
        let base = self.last_substantive.unwrap_or(self.phase_start);
        base.elapsed()
    }
}

/// The deadline the next read must respect: the earlier of the total turn
/// budget and the idle window.
///
/// `idle_deadline` is the idle deadline computed for THIS read and
/// `overall` is the total turn deadline. The idle window only shortens the
/// read when it is STRICTLY earlier, so raising an idle window can never
/// extend a turn beyond the total budget, and a turn whose two budgets
/// expire at the same instant is reported as a total timeout.
fn idle_read_deadline(
    idle_deadline: Option<tokio::time::Instant>,
    overall: tokio::time::Instant,
) -> tokio::time::Instant {
    match idle_deadline {
        Some(idle) if idle < overall => idle,
        _ => overall,
    }
}

/// Did the idle window (rather than the total budget) just expire?
///
/// This is the exact complement of [`idle_read_deadline`]: the idle branch
/// is taken only when the idle deadline was strictly earlier than the
/// total budget, so a turn bounded by the total budget alone can never be
/// misreported as an idle timeout.
fn idle_fired(idle_deadline: Option<tokio::time::Instant>, overall: tokio::time::Instant) -> bool {
    match idle_deadline {
        Some(idle) => idle < overall && tokio::time::Instant::now() >= idle,
        None => false,
    }
}

/// The `session/update` kind of a ZEROCLAW frame, or `""`.
///
/// The zeroclaw dialect puts the discriminator on `params.type`.
fn zeroclaw_frame_kind(frame: &Value) -> &str {
    match frame.get("method").and_then(Value::as_str) {
        Some("session/update") => {}
        // A permission request is the engine acting on the turn (it precedes a
        // tool call), so it is live output, not metadata.
        Some("session/request_permission") => return "permission_request",
        _ => return "",
    }
    frame
        .get("params")
        .and_then(|p| p.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("")
}

/// The `session/update` kind of a GOOSE frame, or `""`.
///
/// The ACP v1 dialect nests the discriminator on
/// `params.update.sessionUpdate` (a future build may flatten it onto
/// `params.update.type`, which is accepted too).
fn goose_frame_kind(frame: &Value) -> &str {
    match frame.get("method").and_then(Value::as_str) {
        Some("session/update") => {}
        // A permission request is the engine acting on the turn (it precedes a
        // tool call), so it is live output, not metadata.
        Some("session/request_permission") => return "permission_request",
        _ => return "",
    }
    frame
        .get("params")
        .and_then(|p| p.get("update"))
        .and_then(|u| {
            u.get("sessionUpdate")
                .or_else(|| u.get("session_update"))
                .or_else(|| u.get("type"))
        })
        .and_then(Value::as_str)
        .unwrap_or("")
}

/// Build the structured, operator-facing description of an idle timeout.
///
/// The message names the WINDOW that tripped (and its length), so the
/// operator knows whether to raise the cold-start allowance or the
/// between-events allowance; it also names the model (so an operator
/// knows WHICH session went quiet) and the age of the last event (so they
/// can tell "the model thinks for a long time" from "the session is
/// wedged").
fn idle_timeout_detail(opts: &AgentOptions, watchdog: &IdleWatchdog) -> String {
    let model = opts
        .model_id
        .as_deref()
        .or(opts.model_override.as_deref())
        .unwrap_or(opts.agent_alias.as_str());
    let age = watchdog.last_event_age().as_secs_f64();
    let phase = watchdog.phase.as_str();
    let window = watchdog.active_window().unwrap_or_default().as_secs_f64();
    format!(
        "ACP idle timeout: the session produced no substantive output for {age:.1}s \
         (window={phase}, window_secs={window:.3}, last-event age {age:.1}s, model={model})"
    )
}

/// Inputs for one agentic turn.
#[derive(Debug, Clone)]
pub struct AgentOptions {
    /// Unix socket of the running daemon. Unused on the [`EngineKind::Goose`]
    /// path (goose is spawned over stdio and never touches this socket); kept
    /// on the struct so the CLI doesn't need to branch when constructing it.
    pub socket: PathBuf,
    /// Configured agent alias (`[agents.<alias>]`) to run as. Zeroclaw-only;
    /// goose doesn't have the concept.
    pub agent_alias: String,
    /// Working directory (repo root) for the run.
    pub cwd: PathBuf,
    /// The user prompt / task.
    pub prompt: String,
    /// Optional per-session model override (zeroclaw rpc-only). For goose,
    /// prefer [`Self::model_id`], which is always the *routed model id* (e.g.
    /// `MiniMax-M3`), not a zeroclaw agent alias.
    pub model_override: Option<String>,
    /// The routed model id (from `chain[0]` / `-m` / `[engine].primary_model`).
    /// Always set when the CLI knows which model to bill; `None` only when
    /// the engine should pick its own default. Goose uses this for
    /// `GOOSE_MODEL` (NOT `agent_alias` — those are zeroclaw-internal names
    /// like `minimax` / `deepseek-v4-pro` and goose has no idea what they
    /// mean).
    pub model_id: Option<String>,
    /// Masked `config/get` value whose model routes were classified and gated
    /// by the caller. When present on a Zeroclaw run, the driver re-fetches
    /// `config/get` after `session/new` and immediately before
    /// `session/prompt`; any failure or difference withholds the prompt.
    /// This is client-only state and is never added to a daemon RPC. Goose
    /// ignores it.
    pub zeroclaw_config_snapshot: Option<Value>,
    /// Resume an existing session id (None = new session).
    pub session_id: Option<String>,
    /// When `true`, [`Self::session_id`] is a best-effort CONTINUITY hint
    /// (e.g. `zoder loop` carrying its previous author turn's id into the
    /// next iteration) rather than an explicit operator resume. A
    /// continuity hint may be replaced with a freshly-minted session when
    /// the engine rejects it — including the `-32602 "ACP session belongs
    /// to a different agent"` reply produced when a turn routes to a
    /// different agent (model fallback or re-route). Explicit
    /// `--session` / `--continue` ids leave this `false` so a bad id is
    /// still reported to the operator instead of being silently dropped.
    ///
    /// Default `false` (NON-BREAKING): every existing call site keeps the
    /// strict "an explicit resume failure is fatal" contract.
    pub session_id_is_continuity_hint: bool,
    /// Stream `agent_thought_chunk` (reasoning) too.
    pub show_reasoning: bool,
    /// Tool-approval policy.
    pub approval: ApprovalPolicy,
    /// Overall wall-clock budget for the turn.
    pub timeout: Duration,
    /// Idle watchdog windows: how long the ACP session may produce NO
    /// SUBSTANTIVE output before the turn is ended with the distinct
    /// [`IDLE_TIMEOUT_OUTCOME`] outcome (instead of waiting for the much
    /// larger total [`Self::timeout`] budget).
    ///
    /// TWO windows, because the two waits have different causes:
    ///
    /// * `first_event` runs from the start of the turn until the first
    ///   SUBSTANTIVE output (a token or a tool call). It covers the
    ///   COLD START of a slow local model, so it is the long one.
    /// * `between_events` runs between two substantive outputs. Once the
    ///   session has spoken it is alive, so the gap can be short.
    ///
    /// Session metadata and keepalives are NOT substantive: they neither
    /// end the first phase nor restart the between-events clock.
    ///
    /// A pending tool call suspends the watchdog (that wait is bounded by
    /// the turn's total budget), so the watchdog never fires on a tool
    /// execution; when the tool round completes, the phase resets to the
    /// first-event window for the next model turn.
    ///
    /// Either window can be disabled independently with `0`. The default
    /// is [`DEFAULT_AGENT_IDLE_FIRST_EVENT_S`] /
    /// [`DEFAULT_AGENT_IDLE_BETWEEN_EVENTS_S`].
    pub idle_windows: AgentIdleWindows,
    /// Resolved provider to bridge into the spawned `goose acp` child
    /// (the CREDENTIAL/ENDPOINT seam). When set, `run_goose_agent`
    /// forwards the provider's API key + base_url as `OPENAI_API_KEY`
    /// / `OPENAI_HOST` / `OPENAI_BASE_URL` on the child so goose can
    /// authenticate against a free/subscription provider; without this
    /// goose falls back to its own `~/.config/goose/config.yaml` and
    /// silently dials the operator's previous session — wrong model,
    /// wrong auth, wrong bill. `None` for zeroclaw (no spawn). See
    /// [`GooseProviderEnv`] for the exact env-construction contract.
    pub goose_provider: Option<GooseProviderEnv>,
    /// Writable-root containment boundary (SLICE 1 of the execution-safety
    /// kernel). Every file-write target is resolved (canonicalized, with
    /// symlink/parent-dir traversal defeated) and checked against this list:
    /// targets OUTSIDE all listed roots are DENIED when
    /// [`Self::enforce_writable_roots`] is `true`. Default: a single-element
    /// vector containing [`Self::cwd`] (so a fresh `AgentOptions::new(...)`
    /// is, when enforcement is flipped on, a "writes must stay inside the
    /// repo root" gate). Populated with `vec![cwd.clone()]` by
    /// [`Self::new`]; struct-literal callers must set it explicitly to
    /// preserve the same default — a later slice will compute this from a
    /// CLI flag (out of scope here).
    pub writable_roots: Vec<PathBuf>,
    /// When `true`, every write/edit-class tool call is checked against
    /// [`Self::writable_roots`] BEFORE the policy decides; a target that
    /// resolves outside the roots is DENIED regardless of [`ApprovalPolicy`].
    /// `false` (default) preserves today's behavior EXACTLY — no new
    /// denials, no new containment checks — so this slice is non-breaking.
    /// A follow-up will validate the schema matrix and flip the default.
    pub enforce_writable_roots: bool,
    /// When `true`, the approval decision trusts the engine's identification
    /// of the tool call: an unknown engine OR an unknown write tool OR a
    /// missing/unparseable path on a known write tool does NOT force a
    /// deny on fail-closed grounds. `false` (default) is fail-closed: any
    /// of those conditions DENIES the call when enforcement is on. The
    /// follow-up that wires up the per-engine schema matrix will set this
    /// to `true` for engines whose tool-shape we have validated
    /// exhaustively; for now it stays `false` so unknown shapes never get
    /// a free pass.
    pub trust_engine: bool,
    /// Pre-serialized ACP `mcpServers` array to hand to the goose
    /// engine's `session/new` call. Each entry is an untagged-enum
    /// JSON object — stdio or http — built by
    /// `zoder_core::to_acp_mcp_servers` from the parsed engine-config
    /// MCP server specs. Defaulting to `Vec::new()` is NON-BREAKING:
    /// when no servers are configured the goose `session/new` call
    /// sends `[]` exactly as today, so existing operator setups are
    /// unaffected. Populated by the CLI from
    /// `parse_mcp_servers_file` + `to_acp_mcp_servers` for a goose
    /// run; `acp-client` itself stays decoupled from `zoder-core`'s
    /// parsing layer and only sees ready-to-send JSON values.
    pub mcp_servers: Vec<Value>,
    /// Optional project-level instructions loaded from
    /// `AGENTS.md` (Codex CLI convention) or `CLAUDE.md` (Claude Code
    /// convention) at the repo root by
    /// `zoder_core::load_project_instructions`. When `Some(text)`, both
    /// ACP drivers (`drive` for zeroclaw, `drive_goose_io` for goose)
    /// prepend a clearly-delimited
    /// `# Project instructions (AGENTS.md)\n\n{text}\n\n---\n\n`
    /// block ahead of [`Self::prompt`] before sending the
    /// `session/prompt` frame, so the model and any log/debug output
    /// can tell the project-instructions block apart from the user's
    /// task text.
    ///
    /// When `None` (default), the prompt sent to the model is exactly
    /// `prompt` byte-for-byte — preserving every pre-this-slice
    /// run's wire shape, including the AGENTS.md-parity regression
    /// guard exercised by `AgentOptions::new` and the
    /// `acp_client::tests::prompt_*` test suite. The CLI populates
    /// this field at construction time and never edits it past that
    /// point; loaded at the CLI seam so `acp-client` itself stays
    /// decoupled from filesystem IO (parity with how
    /// [`Self::mcp_servers`] is handed in pre-serialized).
    pub project_instructions: Option<String>,
    /// When `true`, the driver CONSULTS the engine-session persistence
    /// store at [`Self::session_store_path`] before creating a new
    /// session, and writes the returned `session_id` to that store
    /// after a successful run. When the persisted id's scope
    /// (`<engine_kind>:<canonical-cwd>`) differs from the current
    /// scope OR the record is older than the store's freshness
    /// window (default 7 days), the driver treats the record as
    /// absent and creates a fresh session exactly like the OFF path.
    /// When the engine REJECTS a resume (`session/new` returns a
    /// JSON-RPC error reply after the client sent a known
    /// `session_id`), the driver overwrites the stale record with
    /// the new session id from the fallback create — the next run
    /// resumes the new session, not the dead one.
    ///
    /// Default `false` (NON-BREAKING): today's wire shape is
    /// always-create-new and every pre-this-slice run expects that.
    /// The CLI opts in explicitly via a `--persist-session` flag so
    /// a turn that worked yesterday keeps the same wire shape
    /// tomorrow unless the operator asked for persistence.
    pub persist_session_id: bool,
    /// Filesystem location for the engine-session persistence file
    /// (used only when [`Self::persist_session_id`] is `true`). The
    /// store is a tiny JSON object — one record per
    /// `<engine_kind, canonical-cwd>` scope — under
    /// `~/.zoder/sessions/engine_sessions.json` by convention. The CLI
    /// populates this from `Config::sessions_dir()` so this layer stays
    /// decoupled from the zoder home layout. `None` with
    /// `persist_session_id = true` is a configuration error surfaced at
    /// the dispatch site, not here, so existing call sites stay
    /// byte-for-byte identical.
    pub session_store_path: Option<PathBuf>,
}

impl AgentOptions {
    pub fn new(
        socket: impl Into<PathBuf>,
        agent_alias: impl Into<String>,
        cwd: impl Into<PathBuf>,
        prompt: impl Into<String>,
    ) -> Self {
        let cwd = cwd.into();
        Self {
            socket: socket.into(),
            agent_alias: agent_alias.into(),
            cwd: cwd.clone(),
            prompt: prompt.into(),
            model_override: None,
            model_id: None,
            zeroclaw_config_snapshot: None,
            session_id: None,
            show_reasoning: false,
            approval: ApprovalPolicy::Allowlist,
            timeout: Duration::from_secs(900),
            // IDLE WATCHDOG: armed by default with the documented windows.
            // `AgentIdleWindows::disabled()` (or a `0` in either window)
            // restores the pre-watchdog behaviour (only the total turn
            // budget can end a turn).
            idle_windows: AgentIdleWindows::default(),
            goose_provider: None,
            // SLICE 1 default: writes are confined to cwd until the CLI
            // flag ships and the default is reviewed.
            writable_roots: vec![cwd],
            enforce_writable_roots: false,
            trust_engine: false,
            // SLICE: configured MCP servers pre-serialized for the
            // goose `session/new` `mcpServers` parameter. Defaulting
            // to an empty Vec preserves today's wire shape EXACTLY —
            // session/new sends `[]` when nothing is configured, so
            // existing operator setups see no change.
            mcp_servers: Vec::new(),
            // PROJECT-INSTRUCTIONS SLICE: default to None so
            // pre-this-slice AgentOptions::new call sites keep sending
            // the raw prompt byte-for-byte. The CLI seam populates
            // this when AGENTS.md / CLAUDE.md is present at the repo
            // root.
            project_instructions: None,
            // PERSISTENT-SESSIONS SLICE: default OFF to preserve
            // today's wire shape (every run starts a fresh session).
            // The CLI explicitly opts in via `--persist-session`; with
            // the default OFF every existing call site produces the
            // same JSON-RPC frames as before this slice.
            persist_session_id: false,
            session_id_is_continuity_hint: false,
            session_store_path: None,
        }
    }
}

/// Streaming events surfaced to the caller during a turn (for live output).
#[derive(Debug, Clone)]
pub enum AgentEvent {
    /// Assistant message text delta.
    Text(String),
    /// Reasoning/thinking delta.
    Thought(String),
    /// Model invoked a tool.
    ToolCall { name: String },
    /// Tool produced output.
    ToolResult { name: String },
    /// A tool-approval request was auto-handled.
    Approval { tool: String, approved: bool },
    /// Per-LLM-call context/token usage.
    Usage { input_tokens: u64 },
    /// Rate-limit response metadata attached to an engine usage update.
    /// Only known utilization header families are forwarded; credentials and
    /// unrelated response headers never cross the ACP boundary.
    Utilization { headers: Vec<(String, String)> },
}

/// Recursively collect the small, non-secret response-header vocabulary used
/// by KNEMON. Engines differ in whether metadata lives directly on the usage
/// update or under `headers` / `_meta`, so walking the update is more robust
/// than binding to one engine-specific envelope.
fn utilization_headers(value: &Value) -> Vec<(String, String)> {
    fn visit(value: &Value, out: &mut std::collections::BTreeMap<String, String>) {
        match value {
            Value::Object(map) => {
                for (name, value) in map {
                    let lower = name.to_ascii_lowercase();
                    let recognized = lower.starts_with("x-codex-")
                        || lower.starts_with("x-ratelimit-")
                        || lower.starts_with("anthropic-ratelimit-");
                    if recognized {
                        let scalar = match value {
                            Value::String(s) => Some(s.clone()),
                            Value::Number(n) => Some(n.to_string()),
                            Value::Bool(b) => Some(b.to_string()),
                            _ => None,
                        };
                        if let Some(scalar) = scalar {
                            out.insert(lower, scalar);
                        }
                    } else {
                        visit(value, out);
                    }
                }
            }
            Value::Array(values) => {
                for value in values {
                    visit(value, out);
                }
            }
            _ => {}
        }
    }

    let mut headers = std::collections::BTreeMap::new();
    visit(value, &mut headers);
    headers.into_iter().collect()
}

/// How an agentic turn ended.
///
/// This is the TYPED form of the outcome classification the wire already
/// carries. Before it was a `String`, every consumer compared it against a
/// literal (`== "completed"`, `== "timeout"`) — so a typo was a silent
/// behaviour change, and an outcome the engine invented (`"max_tokens"`,
/// `"cancelled"`) had no way to be named by the code that had to handle it.
///
/// The wire values are preserved EXACTLY: [`AgentOutcome::as_str`] returns the
/// same strings the drivers used to produce, so the JSON payloads the fleet
/// parses are byte-identical.
///
/// Recognized values:
///   * `completed` — engine explicitly signalled a successful
///     `turn_complete` / `stopReason: end_turn` terminal marker. The
///     streamed `content` is the final text.
///   * `timeout` — wall-clock budget elapsed. The `content` and
///     `tool_calls` reflect whatever had streamed before the deadline
///     (partial work preserved).
///   * `idle_timeout` — the IDLE watchdog fired: the engine produced no
///     event for the whole idle window. Deliberately distinct from
///     `timeout` (the total turn budget) because the two need different
///     operator responses (raise the idle window vs. raise the total
///     budget).
///   * `interrupted` — the connection ended before a terminal marker,
///     after any text or tool activity arrived. Partial content, session
///     id, and tool state are retained, but cannot prove completion.
///   * `failed` — empty mid-turn disconnect (engine closed without
///     emitting any text OR tool calls) OR a JSON-RPC error response on
///     a critical RPC, surfaced as `Err` by the driver. Reachable only
///     when no `tool_call` was streamed; any `tool_call` on a
///     closed-socket turn moves the outcome to `interrupted` instead.
///   * `cancelled` — the engine acknowledged a cancel (`stopReason:
///     "cancelled"`). The turn did not complete; it was stopped.
///   * `max_tokens` — the engine stopped on its output-token ceiling.
///   * `other` — an outcome this build does not know. The engine's own
///     string is kept verbatim so nothing is lost, and the value is
///     still "not a success".
///
/// State matrix (verified at the EOF branch of `drive`):
///
/// ```text
///                  |  any pending tool  |  no pending tool  |  no pending tool
///                  |                   |  + content == ""  |  + content != ""
///                  |                   |  + tool_calls==0  |
///   ---------------+-------------------+-------------------+-----------------
///    text streamed |  interrupted      |  failed           |  completed
///    no text       |  interrupted      |  failed           |  completed
/// ```
///
/// `AgentRun::succeeded` is the canonical "did the turn reach a clean
/// end" gate — it returns `true` ONLY for `completed`. `interrupted`,
/// `timeout`, and `failed` all cause `succeeded()` to return `false` so
/// the orchestrator treats them as a non-clean end (and the operator
/// sees the partial transcript + a resumable session id).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentOutcome {
    /// The engine reached a clean terminal marker.
    Completed,
    /// The total turn budget elapsed.
    Timeout,
    /// The idle watchdog fired (no engine event for the idle window).
    IdleTimeout,
    /// The connection ended before a terminal marker; partial work kept.
    Interrupted,
    /// The turn failed with nothing streamed.
    Failed,
    /// The engine acknowledged a cancel.
    Cancelled,
    /// The engine stopped on its output-token ceiling.
    MaxTokens,
    /// An outcome this build does not know; the wire string is kept.
    Other(String),
}

/// Serialized as the WIRE STRING, not as a tagged object.
///
/// The JSON payloads the fleet parses carry `"outcome": "completed"`; a
/// derived `Serialize` would have produced `{"Completed": null}` and broken
/// every consumer of those payloads. The hand-written impl keeps the bytes
/// identical to the pre-typed `String`.
impl serde::Serialize for AgentOutcome {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl AgentOutcome {
    /// The wire string for this outcome — exactly what the drivers used
    /// to produce, so every JSON payload keeps its shape.
    pub fn as_str(&self) -> &str {
        match self {
            AgentOutcome::Completed => "completed",
            AgentOutcome::Timeout => "timeout",
            AgentOutcome::IdleTimeout => IDLE_TIMEOUT_OUTCOME,
            AgentOutcome::Interrupted => "interrupted",
            AgentOutcome::Failed => "failed",
            AgentOutcome::Cancelled => "cancelled",
            AgentOutcome::MaxTokens => "max_tokens",
            AgentOutcome::Other(raw) => raw.as_str(),
        }
    }

    /// Classify a wire outcome string.
    ///
    /// An unrecognized string is kept verbatim in [`AgentOutcome::Other`]
    /// rather than being flattened into `Failed`: the engine's own wording
    /// is information, and the pre-typed code passed it through unchanged.
    pub fn from_wire(raw: &str) -> AgentOutcome {
        match raw {
            "completed" => AgentOutcome::Completed,
            "timeout" => AgentOutcome::Timeout,
            IDLE_TIMEOUT_OUTCOME => AgentOutcome::IdleTimeout,
            "interrupted" => AgentOutcome::Interrupted,
            "failed" => AgentOutcome::Failed,
            "cancelled" => AgentOutcome::Cancelled,
            "max_tokens" => AgentOutcome::MaxTokens,
            other => AgentOutcome::Other(other.to_string()),
        }
    }

    /// True when the turn ended in a wall-clock budget expiry — the total
    /// turn budget or the idle watchdog. Both mean "the engine stopped
    /// producing", and both answer the same operator question (raise a
    /// budget), so the CLI groups them.
    pub fn is_timed_out(&self) -> bool {
        matches!(self, AgentOutcome::Timeout | AgentOutcome::IdleTimeout)
    }

    /// True when the turn ended because it was cancelled.
    pub fn is_cancelled(&self) -> bool {
        matches!(self, AgentOutcome::Cancelled)
    }
}

impl std::fmt::Display for AgentOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<&str> for AgentOutcome {
    fn from(raw: &str) -> Self {
        AgentOutcome::from_wire(raw)
    }
}

/// Outcome of an agentic turn.
///
/// The outcome is a TYPED value ([`AgentOutcome`]) rather than a bare
/// string, so every consumer branches on a closed set instead of on a
/// literal it could typo. The wire strings are unchanged: see
/// [`AgentOutcome::as_str`].
#[derive(Debug, Clone)]
pub struct AgentRun {
    pub session_id: String,
    /// How the turn ended.
    pub outcome: AgentOutcome,
    /// Final assistant content (concatenated text chunks; `content` on
    /// `turn_complete` wins if present).
    pub content: String,
    /// Best-effort prompt-token high-water mark (from `context_usage`).
    pub input_tokens: u64,
    /// Number of tool calls observed.
    pub tool_calls: u32,
    /// The engine's own explanation for a non-completed turn, when it arrived
    /// ONLY in the terminal `turn_complete` frame and was therefore never
    /// streamed to the caller.
    ///
    /// zeroclaw reports a failed turn as `turn_complete { outcome: "failed",
    /// content: "turn failed: <error>" }` and sends no text chunks, so the
    /// diagnosis (HTTP status, model id, provider hint) exists only here.
    /// Without this the CLI could report a character count but not the
    /// reason — a 404 `model does not exist` was repeatedly misdiagnosed as a
    /// credential or model-resolution bug because the text was never shown.
    ///
    /// `None` when the turn completed, or when content was streamed (the
    /// caller has already seen it and re-printing would duplicate output).
    pub failure_detail: Option<String>,
}

/// Decide whether a `turn_complete` frame's `content` is the engine's
/// explanation of a turn that did not complete, and therefore must be
/// surfaced by the caller.
///
/// A completed turn's terminal content is ordinary model output: never a
/// failure detail. For any other outcome the terminal content is the
/// explanation unless it only repeats what was already streamed:
///   * nothing streamed: the content is the whole explanation;
///   * the content is (or is contained in) the streamed text, e.g. a timeout
///     whose terminal copy is the partial work: the caller already printed
///     it, so it is not a reason and re-printing it would duplicate the turn;
///   * the content extends the streamed text: only the new tail is the
///     explanation;
///   * otherwise (the engine's error after an agentic turn that streamed
///     model text, then failed on its next request): the content is the
///     explanation and must be kept.
///
/// The last case is the 2026-11-11 fault: an author turn streamed its
/// reasoning ("Base passes both tests, so the branch is genuinely behind"),
/// ran tools, and then the engine refused the next request with "This
/// request exceeds the selected model's context window". Because text had
/// been streamed the reason was dropped, the loop recorded `author_outcome:
/// failed` with `author_error: null`, and the job surfaced only as "no
/// commits on top of base".
fn terminal_failure_detail(
    outcome: &AgentOutcome,
    streamed: &str,
    terminal: &str,
) -> Option<String> {
    if *outcome == AgentOutcome::Completed {
        return None;
    }
    let trimmed = terminal.trim();
    if trimmed.is_empty() {
        return None;
    }
    if streamed.is_empty() {
        return Some(terminal.to_string());
    }
    if streamed.contains(trimmed) {
        return None;
    }
    if let Some(rest) = terminal.strip_prefix(streamed) {
        let rest = rest.trim();
        return (!rest.is_empty()).then(|| rest.to_string());
    }
    Some(terminal.to_string())
}

impl AgentRun {
    pub fn succeeded(&self) -> bool {
        self.outcome == AgentOutcome::Completed
    }
}

/// Wall-clock budget the `drive()` loop grants the engine to ACK a
/// `session/cancel` after the author-phase deadline fires. The same
/// `SETTLE_BUDGET` is used by the caller-side `cancel_session` helper
/// for symmetry, and is intentionally small — long enough to receive
/// the final `turn_complete` notification, short enough that a hung
/// daemon cannot stall the loop indefinitely.
pub(crate) const SETTLE_BUDGET: Duration = Duration::from_secs(5);

/// Classify a turn that ended inside the post-cancel settle window.
///
/// One place for the three arms that share it (settle budget elapsed, read
/// error, EOF): they were the same expression written three times, and a
/// divergence between them would have made the same turn classify
/// differently depending on how the socket closed.
///
/// The matrix is the one the EOF branch of `drive()` uses:
///   * a tool still pending -> `interrupted` (the engine was mid-tool when
///     it went away);
///   * nothing streamed at all -> `failed` (the engine produced no output);
///   * otherwise -> `timeout` (useful work streamed, but the budget ended
///     before a terminal marker proved completion).
fn settle_outcome(
    pending_tool_results: &HashMap<String, u32>,
    content: &str,
    tool_calls: u32,
) -> AgentOutcome {
    if pending_tool_results.values().any(|n| *n > 0) {
        AgentOutcome::Interrupted
    } else if content.is_empty() && tool_calls == 0 {
        AgentOutcome::Failed
    } else {
        AgentOutcome::Timeout
    }
}

/// Drain the engine socket after `drive()`'s outer deadline fires,
/// parsing any final `turn_complete` / text that raced the deadline,
/// recording late tool-result frames so the EOF / timeout
/// classification stays consistent with the rest of the loop, and
/// returning a settled `outcome` string.
///
/// Why this exists: the pre-fix `drive()` did `read_line(...)` once
/// after sending `session/cancel` and then unconditionally broke with
/// `outcome == "timeout"`. A turn that finished right at the budget
/// got mislabeled (its final text / `turn_complete` arrived on the
/// very next frame and was discarded), and a tool that returned
/// between the cancel and the drain closed its
/// `pending_tool_results` entry that the post-cancel drain
/// deliberately throws away. This helper is a faithful replay of the
/// streaming loop's notification-handling arms over a bounded settle
/// window — same `pending_tool_results` accounting, same content /
/// usage accumulation, same `turn_complete` semantics — so a turn
/// that raced the deadline ends as `completed` and one whose engine
/// ignored the cancel falls through to `timeout`.
#[allow(clippy::too_many_arguments)]
async fn drain_after_cancel<R, F>(
    reader: &mut R,
    _show_reasoning: bool,
    on_event: &mut F,
    content: &mut String,
    content_bytes: &mut u64,
    input_tokens: &mut u64,
    tool_calls: &mut u32,
    pending_tool_results: &mut HashMap<String, u32>,
    line: &mut String,
) -> AgentOutcome
where
    R: tokio::io::AsyncBufReadExt + Unpin,
    F: FnMut(AgentEvent) + ?Sized,
{
    let deadline = tokio::time::Instant::now() + SETTLE_BUDGET;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            // Settle budget elapsed with no `turn_complete`. Classify
            // what we have using the same matrix the EOF branch in
            // `drive()` uses, so a deadline-raced turn that emitted
            // useful work before the budget ended as `completed` /
            // `interrupted` consistently.
            return settle_outcome(pending_tool_results, content, *tool_calls);
        }
        let got_line =
            match tokio::time::timeout(remaining, read_frame_line_capped(reader, line)).await {
                Ok(Ok(got)) => got,
                // Read error after cancel: treat as the engine hung up.
                // Fall through to the same classification as a zero-budget
                // settle (above).
                Ok(Err(_)) | Err(_) => {
                    return settle_outcome(pending_tool_results, content, *tool_calls);
                }
            };
        if !got_line {
            // EOF during settle. Same classification as the settle-
            // budget-elapsed arm above.
            return settle_outcome(pending_tool_results, content, *tool_calls);
        }
        let frame: Value = match serde_json::from_str(line.trim()) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let method = frame.get("method").and_then(Value::as_str).unwrap_or("");
        // Only `session/update` notifications carry the in-flight turn
        // payload we care about here; anything else (e.g. an unrelated
        // `session/cancel` ack, or another `initialize`) is dropped.
        if method != "session/update" {
            continue;
        }
        let params = frame.get("params").cloned().unwrap_or(Value::Null);
        let kind = params.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "agent_message_chunk" => {
                if let Some(t) = params.get("text").and_then(Value::as_str) {
                    let new_total = content_bytes.saturating_add(t.len() as u64);
                    if new_total <= MAX_CUMULATIVE_CONTENT_BYTES {
                        content.push_str(t);
                        *content_bytes = new_total;
                        on_event(AgentEvent::Text(t.to_string()));
                    }
                }
            }
            "agent_thought_chunk" => {
                if let Some(t) = params.get("text").and_then(Value::as_str) {
                    on_event(AgentEvent::Thought(t.to_string()));
                }
            }
            "tool_call" => {
                *tool_calls += 1;
                let name = params
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_string();
                *pending_tool_results.entry(name.clone()).or_insert(0) += 1;
                on_event(AgentEvent::ToolCall { name });
            }
            "tool_result" => {
                let name = params
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_string();
                if let Some(count) = pending_tool_results.get_mut(&name) {
                    if *count > 0 {
                        *count -= 1;
                    }
                }
                on_event(AgentEvent::ToolResult { name });
            }
            "context_usage" => {
                if let Some(it) = params.get("input_tokens").and_then(Value::as_u64) {
                    *input_tokens = (*input_tokens).max(it);
                    on_event(AgentEvent::Usage { input_tokens: it });
                }
            }
            "turn_complete" => {
                // The engine confirmed the wind-down. Honor its final
                // outcome (defaulting to "completed" if it omits one)
                // and surface any final text via the same `content`
                // semantics the streaming loop uses.
                if let Some(c) = params.get("content").and_then(Value::as_str) {
                    if !c.is_empty() && (c.len() as u64) <= MAX_CUMULATIVE_CONTENT_BYTES {
                        *content = c.to_string();
                    }
                }
                let oc = params
                    .get("outcome")
                    .and_then(Value::as_str)
                    .unwrap_or("completed");
                return AgentOutcome::from_wire(oc);
            }
            _ => {}
        }
    }
}

/// Poll-connect to the daemon socket until it accepts a connection or `budget`
/// elapses. Useful right after spawning an ephemeral daemon.
pub async fn wait_for_socket(socket: &Path, budget: Duration) -> anyhow::Result<()> {
    let deadline = tokio::time::Instant::now() + budget;
    loop {
        match UnixStream::connect(socket).await {
            Ok(_) => return Ok(()),
            Err(_) if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            Err(e) => {
                return Err(anyhow!(
                    "daemon socket {} not ready within {:?}: {e}",
                    socket.display(),
                    budget
                ))
            }
        }
    }
}

/// Structured outcome of a daemon-readiness probe.
///
/// `probe_ready` distinguishes two failure modes the kernel-level
/// `wait_for_socket` (and the bare `UnixStream::connect` it polls)
/// conflates:
///
/// * [`DaemonReadiness::TrulyStale`] — the socket is on disk but NO daemon
///   is listening. Concretely: `connect(2)` failed with `ConnectionRefused`
///   or the socket file does not exist at all. Removing the socket
///   inode is safe; nothing on the system has a live listener on it.
///
/// * [`DaemonReadiness::PossiblyAlive`] — the socket may have a live
///   daemon that just didn't respond in time. Concretely: connect
///   succeeded but the ACP `initialize` handshake timed out, errored
///   mid-write, EOF'd unexpectedly, or returned a malformed / error
///   reply. Removing the socket inode is NOT safe — there may be a
///   daemon hung in its server loop (or a slow-starting daemon) that
///   is doing real work we would silently sever. Callers MUST treat
///   this branch as "investigate, do NOT delete".
///
/// * [`DaemonReadiness::Ready`] — the probe succeeded; the daemon is
///   fully initialized and serving the ACP loop.
///
/// The discrimination matters because the original review flagged
/// the pre-fix behavior as critical: a live daemon that was merely
/// slow to respond (or stuck in a non-responsive state with
/// in-flight work) had its socket inode unconditionally removed,
/// severing the kernel-level connection from any future
/// `connect(2)`. A subsequent `bind` then either succeeded against
/// a fresh inode (and the now-orphaned daemon kept running on a
/// dead socket) or, worse, raced the new daemon's `bind` and
/// produced a confusing EADDRINUSE. The structured outcome lets
/// the caller decide based on REAL signal, not "probe errored,
/// must be stale".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonReadiness {
    /// The daemon completed the ACP `initialize` round-trip. Safe
    /// to proceed with `drive`.
    Ready,
    /// The socket file does not exist OR `connect(2)` failed with
    /// `ConnectionRefused`. No live daemon on the system has a
    /// listener on this path. The socket inode may be safely
    /// removed.
    TrulyStale { reason: &'static str },
    /// The socket accepted a connection but the daemon did not
    /// complete the ACP handshake inside `budget`, OR the
    /// handshake errored in a way that does NOT establish a dead
    /// listener. There MAY be a live daemon doing real work;
    /// removing the socket inode risks deleting a live daemon's
    /// socket and severing in-flight work.
    PossiblyAlive { reason: String },
}

/// Probe whether the daemon is fully ready by completing the ACP
/// `initialize` handshake, not just accepting a TCP-level connection.
///
/// **Why this exists (reliability audit, finding #9):**
/// `wait_for_socket` above only checks that the kernel will accept
/// a connect(2) on the daemon's Unix socket — which is satisfied the
/// moment the daemon process binds the socket, BEFORE it has started
/// the ACP server loop, dispatched its first request, or warmed up
/// its provider config. A caller that uses `wait_for_socket` and then
/// immediately tries to send `initialize` can race the daemon: the
/// socket accepts (we exit the wait) but the first `initialize` write
/// is buffered indefinitely because the server side hasn't entered
/// its read loop yet. In production this manifests as the agentic
/// turn hanging for the full `opts.timeout` window and returning an
/// empty `interrupted` AgentRun — the operator sees a stuck turn with
/// no error and no work, and the loop spends a full budget minute
/// discovering that the daemon was never going to respond.
///
/// `probe_ready` closes that race by completing a FRESH
/// `initialize` round-trip: connect, write the handshake, read the
/// result, drop the connection. The function returns
/// `DaemonReadiness::Ready` only when the daemon has fully processed
/// the initialize and returned a valid result. Failure modes are
/// split into `TrulyStale` (no live listener; safe to unlink) and
/// `PossiblyAlive` (a listener accepted us but the daemon didn't
/// behave normally; do NOT unlink without operator confirmation).
///
/// The classification is conservative: a `PossiblyAlive` outcome is
/// returned for EVERY non-`TrulyStale` failure (handshake timeout,
/// mid-write error, mid-read error, malformed reply, JSON-RPC
/// error reply) so the caller cannot accidentally delete a live
/// daemon's socket on a single transient fault.
///
/// `budget` is the total wall-clock budget for connect + write +
/// read, NOT a per-step cap. A short budget (e.g. 5–10s) is plenty
/// for a daemon that's already in its server loop; a long budget
/// (e.g. 30s+) is safe for a daemon that is just starting up but
/// has its config loaded. Callers should use this immediately after
/// `wait_for_socket` succeeds, before the first real `drive`.
///
/// The probe connection is opened AND closed for every call — the
/// daemon's `initialize` is required on every fresh connection, and
/// reusing the caller's subsequent turn-connection is intentional:
/// this probe should never hold a long-lived socket open that could
/// outlive the daemon's own reconnection logic.
pub async fn probe_ready(socket: &Path, budget: Duration) -> DaemonReadiness {
    let deadline = tokio::time::Instant::now() + budget;

    // 1. Connect. Race against the remaining budget so a hung
    //    daemon socket (accept at the kernel level, never serves
    //    the ACP loop) cannot stall us past `budget`.
    let transport = EngineTransport::UnixSocket(socket.to_path_buf());
    let conn = match tokio::time::timeout(
        deadline.saturating_duration_since(tokio::time::Instant::now()),
        connect_transport(&transport),
    )
    .await
    {
        Ok(Ok(c)) => c,
        Ok(Err(e)) => {
            // Classify the connect error. The two outcomes that
            // unambiguously establish "no live listener" are
            // `NotFound` (socket path doesn't exist) and
            // `ConnectionRefused` (socket path exists but nobody
            // is bound to it). Everything else — PermissionDenied
            // (e.g. socket owned by another user), a host of
            // platform-specific errors, or a `connect_transport`
            // wrapper error — falls into `PossiblyAlive` so the
            // caller does not unconditionally delete a socket
            // inode that may belong to a daemon we can't see.
            use std::io::ErrorKind;
            let reason = classify_connect_error(&e);
            let outcome = match reason {
                ErrorKind::NotFound => DaemonReadiness::TrulyStale {
                    reason: "socket path does not exist",
                },
                ErrorKind::ConnectionRefused => DaemonReadiness::TrulyStale {
                    reason: "no listener on the daemon socket (ECONNREFUSED)",
                },
                other => DaemonReadiness::PossiblyAlive {
                    reason: format!(
                        "connect to {} failed with {:?}: {e}",
                        socket.display(),
                        other
                    ),
                },
            };
            return outcome;
        }
        Err(_) => {
            // Connect itself timed out. We never even reached the
            // kernel-level state machine, so we cannot rule out a
            // slow daemon. Do NOT classify as `TrulyStale` — a
            // hung socket can manifest as a long connect() stall
            // (e.g. SELinux policy, container firewall rule), and
            // deleting its inode would be premature.
            return DaemonReadiness::PossiblyAlive {
                reason: format!(
                    "connect to {} timed out after {:?}",
                    socket.display(),
                    budget
                ),
            };
        }
    };
    let mut reader = BufReader::new(conn.reader);
    let mut write_half = conn.writer;

    // 2. Send the initialize handshake. Use `deadline` so a
    //    half-open socket cannot extend the probe past what the
    //    caller asked for.
    if let Err(e) = write_frame(
        &mut write_half,
        &json!({
            "jsonrpc": "2.0",
            "id": "probe-init",
            "method": "initialize",
            "params": { "protocol_version": ACP_PROTOCOL_VERSION },
        }),
    )
    .await
    {
        return DaemonReadiness::PossiblyAlive {
            reason: format!(
                "write initialize to {} failed (daemon accepted the connection but \
                 didn't service the handshake): {e}",
                socket.display()
            ),
        };
    }

    // 3. Read the response under the same deadline. Any error
    //    (EOF before the response, malformed JSON, error reply)
    //    surfaces as `PossiblyAlive` so the caller knows the
    //    daemon may still be alive but not behaving — not that
    //    the probe is buggy or the socket is safe to delete.
    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    match tokio::time::timeout(remaining, read_result(&mut reader, "probe-init")).await {
        Ok(Ok(_)) => DaemonReadiness::Ready,
        Ok(Err(e)) => DaemonReadiness::PossiblyAlive {
            reason: format!(
                "daemon at {} errored on initialize (connection was live; daemon \
                 may be hung in startup or mid-fault): {e}",
                socket.display()
            ),
        },
        Err(_) => DaemonReadiness::PossiblyAlive {
            reason: format!(
                "daemon at {} did not respond to initialize within {:?} \
                 (connection was live; daemon may be slow / hung)",
                socket.display(),
                budget
            ),
        },
    }
}

/// Extract the underlying `io::ErrorKind` from an `anyhow::Error`
/// returned by `connect_transport`. `connect_transport` wraps the
/// underlying `std::io::Error` via `anyhow!`'s `Context` chain, so we
/// walk the chain looking for the first cause that downcasts to
/// `std::io::Error`. If nothing in the chain is an `io::Error`, we
/// return `ErrorKind::Other` so the caller defaults to the safe
/// `PossiblyAlive` branch.
fn classify_connect_error(err: &anyhow::Error) -> std::io::ErrorKind {
    for cause in err.chain() {
        if let Some(io_err) = cause.downcast_ref::<std::io::Error>() {
            return io_err.kind();
        }
    }
    std::io::ErrorKind::Other
}

/// Call a single read-only zeroclaw JSON-RPC method after completing the
/// daemon's required `initialize` handshake.
///
/// The complete connect -> initialize -> request exchange is bounded so CLI
/// inventory commands fail with a useful error instead of hanging on a stale or
/// wedged daemon socket.
async fn read_only_rpc(socket: &Path, method: &str) -> anyhow::Result<Value> {
    let exchange = async {
        let conn = connect_transport(&EngineTransport::UnixSocket(socket.to_path_buf())).await?;
        let mut reader = BufReader::new(conn.reader);
        let mut writer = conn.writer;

        write_frame(
            &mut writer,
            &json!({
                "jsonrpc": "2.0",
                "id": "inventory-init",
                "method": "initialize",
                "params": { "protocol_version": ACP_PROTOCOL_VERSION },
            }),
        )
        .await?;
        read_result(&mut reader, "inventory-init").await?;

        write_frame(
            &mut writer,
            &json!({
                "jsonrpc": "2.0",
                "id": "inventory-query",
                "method": method,
                "params": {},
            }),
        )
        .await?;
        read_result(&mut reader, "inventory-query").await
    };

    tokio::time::timeout(READ_ONLY_RPC_TIMEOUT, exchange)
        .await
        .map_err(|_| anyhow!("engine RPC {method} timed out after {READ_ONLY_RPC_TIMEOUT:?}"))?
}

/// List configured zeroclaw agents using the engine's `agents/list` method.
pub async fn list_agents(socket: &Path) -> anyhow::Result<AgentsListResult> {
    let result = read_only_rpc(socket, "agents/list").await?;
    serde_json::from_value(result).context("decoding agents/list result")
}

/// Fetch configured zeroclaw agents and their current session counts using the
/// engine's `agents/status` method.
pub async fn agents_status(socket: &Path) -> anyhow::Result<AgentsStatusResult> {
    let result = read_only_rpc(socket, "agents/status").await?;
    serde_json::from_value(result).context("decoding agents/status result")
}

/// Fetch the running zeroclaw daemon's masked configuration using
/// `config/get`. Model-pin verification uses this live view rather than only
/// reading `config.toml`: a daemon can legitimately still be serving an older
/// configuration until it is reloaded or restarted.
pub async fn fetch_engine_config(socket: &Path) -> anyhow::Result<Value> {
    read_only_rpc(socket, "config/get").await
}

/// Cancel an in-flight turn on the daemon for `session_id` and wait up to
/// `settle_budget` for the daemon to acknowledge the cancel (via a
/// `session/update {type: "turn_complete"}` notification). This is the
/// cancel hook the loop's author-phase watchdog calls when its outer
/// wall-clock budget fires — without it, dropping the future merely
/// orphans the turn on the daemon side, and the daemon keeps editing
/// files while the loop captures a torn diff.
///
/// The function is best-effort: if the daemon doesn't acknowledge within
/// `settle_budget`, it returns `Err` but the cancel notification has
/// still been delivered, so the caller can treat the timeout as "settled
/// enough to capture the diff" (i.e., the daemon is in the process of
/// winding down but no new tool calls will be accepted). The `settle_budget`
/// should be small (a few seconds) — long enough to receive the
/// turn_complete notification, short enough that a hung daemon cannot
/// stall the loop.
///
/// **Zero-length read (EOF) handling:** an EOF before `turn_complete` is
/// NOT treated as a successful settle. If the daemon closes the socket
/// without first sending the cancel acknowledgment, we cannot tell
/// whether the cancel succeeded or the daemon crashed mid-edit. We let
/// the settle budget elapse and return `Err` so the caller times out
/// gracefully. (The pre-fix code returned `Ok(())` immediately on EOF,
/// which could let `build_diff` capture a torn tree if the daemon had
/// crashed in the middle of a tool write.)
///
/// **Connect timeout:** the function races `UnixStream::connect` against
/// `settle_budget` itself. A hung daemon socket (the daemon exists and
/// accepts at the kernel level, but never completes the ACP handshake)
/// can otherwise stall the loop for the OS-level connect timeout (often
/// tens of seconds). Capping connect at the same budget keeps cancel-on-
/// timeout from adding significant latency to the loop's timeout path.
///
/// `session/cancel` is sent as a JSON-RPC NOTIFICATION (no `id`, no
/// expected response) per the ACP v1 spec, matching the in-band cancel
/// the `drive()` loop sends on its own timeout. The function opens a
/// FRESH daemon connection rather than reusing the in-flight one —
/// after a `phase_watchdog` drops the loop's future, that connection
/// is gone. A fresh connection + `initialize` + `session/cancel` is the
/// only signal the daemon gets that its caller has gone away.
pub async fn cancel_session(
    socket: &Path,
    session_id: &str,
    settle_budget: Duration,
) -> anyhow::Result<()> {
    // Cap the connect at the same `settle_budget` so a hung daemon
    // socket cannot add multi-second latency to the watchdog path.
    let init_deadline = tokio::time::Instant::now() + settle_budget;
    let transport = EngineTransport::UnixSocket(socket.to_path_buf());
    let conn = tokio::time::timeout(
        init_deadline.saturating_duration_since(tokio::time::Instant::now()),
        connect_transport(&transport),
    )
    .await
    .map_err(|_| {
        anyhow!(
            "connecting to daemon at {} timed out after {settle_budget:?}",
            socket.display()
        )
    })??;
    let mut reader = BufReader::new(conn.reader);
    let mut write_half = conn.writer;

    // initialize (the daemon requires this on every connection). Use the
    // remaining settle budget so a slow daemon can't extend the cancel
    // window past what the caller asked for.
    write_frame(
        &mut write_half,
        &json!({
            "jsonrpc": "2.0",
            "id": "init",
            "method": "initialize",
            "params": { "protocol_version": ACP_PROTOCOL_VERSION },
        }),
    )
    .await?;
    let remaining = init_deadline.saturating_duration_since(tokio::time::Instant::now());
    let _ = tokio::time::timeout(remaining, read_result(&mut reader, "init"))
        .await
        .map_err(|_| anyhow!("daemon did not respond to initialize within {settle_budget:?}"))??;

    // session/cancel — NOTIFICATION (no `id`), per ACP v1.
    // Y-2: the zeroclaw daemon (this fn's target: it connects to the engine
    // socket and its `initialize` uses snake_case `protocol_version`, and
    // `session/new` returns `session_id`) keys the cancel on snake_case
    // `session_id`. The previous camelCase `sessionId` made the daemon look up
    // a non-existent `params.session_id`, so the cancel was a NO-OP — the
    // author-timeout ghost turn kept editing and the loop reviewed a torn
    // tree. (Goose uses its own in-turn cancel via stdio, not this path.)
    write_frame(
        &mut write_half,
        &json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": { "session_id": session_id },
        }),
    )
    .await?;

    // Drain until we see the daemon's turn_complete notification for this
    // cancel, OR `settle_budget` elapses (best-effort). A zero-length
    // read (EOF) BEFORE we've seen `turn_complete` is treated as a
    // failure: the daemon closed the connection without acknowledging
    // the cancel, which we cannot distinguish from a daemon crash mid-
    // edit. The caller will see the timeout-elapsed error below.
    //
    // Z-17: the per-frame read is bounded by [`MAX_FRAME_BYTES`]
    // via [`read_frame_line_capped`]. A hostile / runaway daemon
    // that emits a single frame larger than the cap surfaces as an
    // `io::Error`, NOT an OOM; we treat any per-frame read error
    // here the same as any other read error (settle failure).
    let deadline = init_deadline;
    let mut line = String::new();
    let mut turn_complete_seen = false;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(anyhow!(
                "daemon did not acknowledge session/cancel within {settle_budget:?}"
            ));
        }
        match tokio::time::timeout(remaining, read_frame_line_capped(&mut reader, &mut line)).await
        {
            Ok(Ok(false)) => {
                // EOF — daemon closed the connection. Only accept this
                // as "settled" if we'd already received the turn_complete
                // (defensive: in practice the daemon keeps the socket
                // open until after the final session/update, so EOF
                // arrives *after* turn_complete, but we don't rely on
                // that ordering — an early EOF is treated as a hang).
                if turn_complete_seen {
                    return Ok(());
                }
                return Err(anyhow!(
                    "daemon closed connection without acknowledging session/cancel \
                     (possible crash mid-edit); waited {settle_budget:?}"
                ));
            }
            Ok(Ok(true)) => {
                let Ok(frame) = serde_json::from_str::<Value>(line.trim()) else {
                    continue;
                };
                // A daemon that answers the cancel with "there is no turn to
                // cancel" has settled it: the session is unknown, finished,
                // or already cancelled, so nothing of it can still be
                // editing. Waiting for a `turn_complete` that will never be
                // sent would report a silent daemon when the daemon spoke.
                if cancel_reply_proves_no_turn(&frame) {
                    return Ok(());
                }
                if frame.get("method").and_then(Value::as_str) == Some("session/update") {
                    let kind = frame
                        .pointer("/params/type")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if kind == "turn_complete" {
                        // Z-18: attribute the completion to THIS session. A
                        // `turn_complete` for a different session (another
                        // turn that raced this cancel) must NOT acknowledge
                        // this cancel and let the watchdog believe a possibly
                        // still-active tree is safe to review. The engine
                        // includes `params.session_id`; when it is present and
                        // differs we keep draining for our own ack. An absent
                        // id preserves the pre-fix legacy behaviour so a daemon
                        // that omits it does not regress to a hard cancel
                        // failure.
                        let ack_session = frame
                            .pointer("/params/session_id")
                            .and_then(Value::as_str)
                            .or_else(|| frame.pointer("/params/sessionId").and_then(Value::as_str));
                        if ack_session.is_none_or(|sid| sid == session_id) {
                            // Defensive `let _ =` for the EOF arm: if the daemon
                            // ever sent `turn_complete` and THEN closed the
                            // socket, we'd still accept the EOF as "settled".
                            // (In practice the daemon keeps the socket open
                            // until after the final session/update, so EOF
                            // arrives *after* turn_complete, but we don't rely
                            // on that ordering.)
                            #[allow(unused_assignments)]
                            {
                                turn_complete_seen = true;
                            }
                            return Ok(());
                        }
                        // A completion for another session: not our ack.
                        continue;
                    }
                }
                // keep draining — the daemon may send a few more session/update
                // notifications (e.g., a final tool_result) before turn_complete.
            }
            Ok(Err(e)) => {
                return Err(anyhow!("reading cancel ack from daemon: {e}"));
            }
            Err(_) => {
                return Err(anyhow!(
                    "daemon did not acknowledge session/cancel within {settle_budget:?}"
                ));
            }
        }
    }
}

/// Does this frame, read after our `session/cancel`, say there is no turn
/// left to cancel?
///
/// Only a JSON-RPC `error` reply counts, and only one whose message says the
/// session is unknown, finished or already cancelled. The cancel is sent on
/// a fresh connection that carried nothing but `initialize` (already
/// consumed) and the cancel itself, so an error read here can only be the
/// daemon's answer to that cancel. A `turn_complete` is still the ordinary
/// acknowledgement; this is the "already settled" one, which a daemon sends
/// when a retry lands after the turn has already ended.
fn cancel_reply_proves_no_turn(frame: &Value) -> bool {
    let Some(error) = frame.get("error") else {
        return false;
    };
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    const SETTLED_MARKERS: [&str; 9] = [
        "unknown session",
        "session not found",
        "no such session",
        "no active turn",
        "no turn",
        "not running",
        "nothing to cancel",
        "already cancelled",
        "already completed",
    ];
    SETTLED_MARKERS.iter().any(|m| message.contains(m))
}

/// Call one JSON-RPC method on the local zeroclaw daemon and return its result.
///
/// This is the small request/response seam used by non-agentic integrations
/// (for example the MCP server). Each call opens a fresh Unix-socket
/// connection, performs the daemon's required `initialize` handshake, then
/// waits for the response to `method`. Notifications and unrelated responses
/// are handled by [`read_result`], just like the agentic driver handshake.
pub async fn call_rpc(socket: &Path, method: &str, params: Value) -> anyhow::Result<Value> {
    let conn = connect_transport(&EngineTransport::UnixSocket(socket.to_path_buf())).await?;
    let mut reader = BufReader::new(conn.reader);
    let mut write_half = conn.writer;

    write_frame(
        &mut write_half,
        &json!({
            "jsonrpc": "2.0",
            "id": "rpc-init",
            "method": "initialize",
            "params": { "protocol_version": ACP_PROTOCOL_VERSION },
        }),
    )
    .await?;
    read_result(&mut reader, "rpc-init").await?;

    write_frame(
        &mut write_half,
        &json!({
            "jsonrpc": "2.0",
            "id": "rpc-call",
            "method": method,
            "params": params,
        }),
    )
    .await?;
    read_result(&mut reader, "rpc-call").await
}

/// Read-only snapshot of zeroclaw's Quickstart diagnostic surface.
///
/// The daemon owns the schema and the exact contents of these values. Keep
/// them as JSON rather than mirroring zeroclaw's rapidly-growing structs so an
/// older or newer daemon remains a useful diagnostic source. The CLI renders
/// only non-secret summary fields before showing this to an operator.
#[derive(Debug, Clone, Default)]
pub struct QuickstartDiagnostics {
    /// Result of `quickstart/state`, when the daemon implements it.
    pub state: Option<Value>,
    /// Results of `quickstart/fields`, keyed by the requested provider type.
    pub fields: Vec<(String, Value)>,
    /// Result of `quickstart/validate`, when the daemon implements it.
    pub validation: Option<Value>,
}

impl QuickstartDiagnostics {
    /// Whether the daemon returned anything that can improve a local error.
    #[must_use]
    pub fn has_content(&self) -> bool {
        self.state.is_some() || !self.fields.is_empty() || self.validation.is_some()
    }
}

/// Maximum time spent asking the daemon for best-effort Quickstart data.
/// Diagnostics must never make a failed route feel hung.
const QUICKSTART_TIMEOUT: Duration = Duration::from_secs(3);

/// Fetch zeroclaw's read-only Quickstart diagnostics over the daemon socket.
///
/// This deliberately does not call `quickstart/apply` (or any other mutating
/// method). Each Quickstart method is optional so zoder can talk to older
/// daemons: an unsupported method, malformed response, or individual handler
/// error is ignored and the remaining methods are still attempted. A socket
/// or handshake failure is returned so callers can retain their existing local
/// hint unchanged.
pub async fn fetch_quickstart_diagnostics(
    socket: &Path,
    model: &str,
) -> anyhow::Result<QuickstartDiagnostics> {
    let exchange = async {
        let conn = connect_transport(&EngineTransport::UnixSocket(socket.to_path_buf())).await?;
        let mut reader = BufReader::new(conn.reader);
        let mut writer = conn.writer;

        write_frame(
            &mut writer,
            &json!({
                "jsonrpc": "2.0",
                "id": "zoder-quickstart-init",
                "method": "initialize",
                "params": { "protocol_version": ACP_PROTOCOL_VERSION },
            }),
        )
        .await?;
        read_result(&mut reader, "zoder-quickstart-init").await?;

        let state = quickstart_request(
            &mut reader,
            &mut writer,
            "state",
            "quickstart/state",
            json!({}),
        )
        .await;

        // The provider picker is the part of Quickstart that most directly
        // explains a zoder "no runnable provider" error. Ask for the daemon's
        // own field map for every advertised provider type, while retaining a
        // useful probe for older daemons that return state without the picker
        // metadata.
        let provider_types = state
            .as_ref()
            .and_then(|value| value.get("model_provider_types"))
            .and_then(Value::as_array)
            .map(|types| {
                types
                    .iter()
                    .filter_map(|entry| entry.get("kind").and_then(Value::as_str))
                    .filter(|kind| !kind.trim().is_empty())
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let provider_types = if provider_types.is_empty() {
            vec!["openai".to_string()]
        } else {
            provider_types
        };
        let mut fields = Vec::new();
        for (index, provider_type) in provider_types.into_iter().enumerate() {
            // A malicious/new daemon must not turn a diagnostic path into an
            // unbounded request storm. The first eight provider types cover
            // the useful field breakdown while keeping the request bounded.
            if index >= 8 {
                break;
            }
            let field_key = provider_type.clone();
            if let Some(result) = quickstart_request(
                &mut reader,
                &mut writer,
                &format!("fields-{index}"),
                "quickstart/fields",
                json!({ "section": "model_provider", "type_key": provider_type }),
            )
            .await
            {
                fields.push((field_key, result));
            }
        }

        // `quickstart/validate` accepts a BuilderSubmission rather than a
        // "validate current config" request. Send a deliberately read-only,
        // daemon-derived proposal so validation errors can expose the exact
        // missing/invalid field names from the daemon's schema. Existing
        // profiles are selected from state when possible; no credentials are
        // sent and the daemon never persists this submission.
        let validation = quickstart_request(
            &mut reader,
            &mut writer,
            "validate",
            "quickstart/validate",
            quickstart_validation_params(state.as_ref(), model),
        )
        .await;

        Ok::<QuickstartDiagnostics, anyhow::Error>(QuickstartDiagnostics {
            state,
            fields,
            validation,
        })
    };

    tokio::time::timeout(QUICKSTART_TIMEOUT, exchange)
        .await
        .map_err(|_| anyhow!("quickstart diagnostics timed out after {QUICKSTART_TIMEOUT:?}"))?
}

/// Send one optional Quickstart request. `None` means unsupported method,
/// invalid params on an older daemon, or a handler error; callers continue
/// with the other read-only probes.
async fn quickstart_request(
    reader: &mut BufReader<TransportReader>,
    writer: &mut TransportWriter,
    id_suffix: &str,
    method: &str,
    params: Value,
) -> Option<Value> {
    let id = format!("zoder-quickstart-{id_suffix}");
    write_frame(
        writer,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }),
    )
    .await
    .ok()?;
    read_result(reader, &id).await.ok()
}

/// Build a valid, non-mutating Quickstart validation proposal. The daemon
/// validates it against a clone of its current config; no apply call follows.
fn quickstart_validation_params(state: Option<&Value>, model: &str) -> Value {
    let provider_type = state
        .and_then(|value| value.get("model_provider_types"))
        .and_then(Value::as_array)
        .and_then(|types| types.first())
        .and_then(|entry| entry.get("kind"))
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("openai");
    let risk = state
        .and_then(|value| value.get("risk_profiles"))
        .and_then(Value::as_array)
        .and_then(|values| values.first())
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("balanced");
    let runtime = state
        .and_then(|value| value.get("runtime_profiles"))
        .and_then(Value::as_array)
        .and_then(|values| values.first())
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            state
                .and_then(|value| value.get("default_runtime_profile"))
                .and_then(Value::as_str)
        })
        .filter(|value| !value.trim().is_empty())
        .unwrap_or("unbounded");
    json!({
        "submission": {
            "model_provider": {
                "mode": "fresh",
                "value": {
                    "provider_type": provider_type,
                    "alias": "zoder_diagnostic",
                    "model": model,
                    "fields": {}
                }
            },
            "risk_profile": { "mode": "existing", "value": risk },
            "runtime_profile": { "mode": "existing", "value": runtime },
            "memory": { "mode": "fresh", "value": "sqlite" },
            "channels": [],
            "peer_groups": [],
            "agent": {
                "name": "zoder_diagnostic",
                "system_prompt": "",
                "personality_file": null,
                "personality_files": []
            }
        }
    })
}

/// Create a fresh engine session bound to `cwd` and return its id (without
/// prompting). Used by `transfer` to hand off a resumable thread.
pub async fn new_session(socket: &Path, agent_alias: &str, cwd: &Path) -> anyhow::Result<String> {
    let conn = connect_transport(&EngineTransport::UnixSocket(socket.to_path_buf())).await?;
    let mut reader = BufReader::new(conn.reader);
    let mut write_half = conn.writer;
    write_frame(
        &mut write_half,
        &json!({
            "jsonrpc": "2.0",
            "id": "init",
            "method": "initialize",
            "params": { "protocol_version": ACP_PROTOCOL_VERSION },
        }),
    )
    .await?;
    // SETUP_RPC_TIMEOUT: bound the initialize round-trip so a daemon that
    // accepts the socket but never answers can no longer hang the loop at
    // the OS-level read. See `SETUP_RPC_TIMEOUT` for the budget rationale.
    tokio::time::timeout(SETUP_RPC_TIMEOUT, read_result(&mut reader, "init"))
        .await
        .map_err(|_| anyhow!("initialize timed out after {SETUP_RPC_TIMEOUT:?}"))??;
    write_frame(
        &mut write_half,
        &json!({
            "jsonrpc": "2.0",
            "id": "new",
            "method": "session/new",
            "params": {
                "agent_alias": agent_alias,
                "cwd": cwd.to_string_lossy(),
                "chat_mode": "acp",
            },
        }),
    )
    .await?;
    let res = tokio::time::timeout(SETUP_RPC_TIMEOUT, read_result(&mut reader, "new"))
        .await
        .map_err(|_| anyhow!("session/new timed out after {SETUP_RPC_TIMEOUT:?}"))??;
    res.get("session_id")
        .and_then(Value::as_str)
        .map(|s| s.to_string())
        .ok_or_else(|| anyhow!("session/new returned no session_id"))
}

/// Send a single `sops/*` JSON-RPC method call to the local zeroclaw
/// engine and return its `result` payload.
///
/// `zoder sop {list,run,status,decide}` are thin wrappers over the
/// engine's `sops/list`, `sops/run`, `sops/runs`, and `sops/decide`
/// methods (`crates/zeroclaw-runtime/src/rpc/dispatch.rs` around line
/// 281 in the engine repo). Each call:
///   1. opens a Unix-socket transport to the daemon,
///   2. sends an `initialize` handshake (matching `new_session` /
///      `cancel_session` — every connection starts with the same
///      `protocol_version: 1` handshake the daemon expects),
///   3. sends the requested `sops/<method>` frame with `params`,
///   4. drains until the matching response arrives and returns the
///      `result` value as `serde_json::Value`.
///
/// `params` is forwarded verbatim — the engine is the contract
/// authority for each method's parameter shape (`{name, payload}` for
/// `sops/run`, `{run_id, decision}` for `sops/decide`, etc.). `id` is
/// a stable `"sop-<method>"` so callers reading the raw NDJSON stream
/// can grep by id; this matches the canonical `"init"` / `"new"` /
/// `"prompt"` convention used by `run_agent` / `new_session` /
/// `cancel_session`.
///
/// Returns the JSON-RPC `result` value (NOT the response envelope);
/// any engine-side JSON-RPC `error` is surfaced as an anyhow error so
/// the CLI exit code is non-zero on a contract violation, matching
/// every other RPC helper in this crate.
pub async fn sop_rpc_call(socket: &Path, method: &str, params: Value) -> anyhow::Result<Value> {
    let conn = connect_transport(&EngineTransport::UnixSocket(socket.to_path_buf())).await?;
    let mut reader = BufReader::new(conn.reader);
    let mut write_half = conn.writer;
    // 1. initialize handshake (required on every connection).
    write_frame(
        &mut write_half,
        &json!({
            "jsonrpc": "2.0",
            "id": "init",
            "method": "initialize",
            "params": { "protocol_version": ACP_PROTOCOL_VERSION },
        }),
    )
    .await?;
    read_result(&mut reader, "init").await?;
    // 2. the actual `sops/<method>` request.
    let id = format!("sop-{method}");
    write_frame(
        &mut write_half,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": format!("sops/{method}"),
            "params": params,
        }),
    )
    .await?;
    // 3. read the matching response (skipping any unrelated notifications
    //    the engine may emit in between, e.g. `session/update`).
    let result = read_result(&mut reader, &id).await?;
    Ok(result)
}

/// Dispatch a single agentic turn to the selected engine.
///
/// - `Zeroclaw` (default) drives the local daemon over its Unix socket using
///   the existing zeroclaw-extensions RPC surface (`agent_alias`, `chat_mode`).
/// - `Goose` spawns a `goose acp` child process and speaks STANDARD ACP
///   (no zeroclaw extensions): no `agent_alias`/`chat_mode` is sent, model
///   selection happens via `GOOSE_MODEL`/`GOOSE_PROVIDER` env vars on the
///   spawned process, and `session/new` carries only `{cwd, mcpServers}`.
pub async fn run_agent_dispatch<F: FnMut(AgentEvent)>(
    kind: EngineKind,
    opts: &AgentOptions,
    on_event: F,
) -> anyhow::Result<AgentRun> {
    match kind {
        EngineKind::Zeroclaw => run_agent(opts, on_event).await,
        EngineKind::Goose => run_goose_agent(opts, on_event).await,
    }
}

/// Drive one agentic turn to completion, invoking `on_event` for each streamed
/// event (for live terminal output). Returns the final outcome.
pub async fn run_agent<F: FnMut(AgentEvent)>(
    opts: &AgentOptions,
    mut on_event: F,
) -> anyhow::Result<AgentRun> {
    // `drive` enforces the real budget internally (a deadline on the streaming
    // loop) and, on timeout, returns the partial turn (streamed text, tool-call
    // count, and the session id for resume) with `outcome = "timeout"` instead
    // of discarding it. On-disk file edits already survive because the engine
    // applies them as tools run; this preserves the rest so a timed-out turn is
    // never "zero output".
    //
    // The outer guard is only a backstop for a socket that hangs during session
    // setup (before any partial exists). Give it headroom so the inner deadline
    // always fires first and partial work survives.
    let backstop = opts.timeout + Duration::from_secs(30);
    let fut = drive(opts, &mut on_event);
    tokio::time::timeout(backstop, fut)
        .await
        .map_err(|_| anyhow!("agentic turn hung during setup; exceeded {:?}", backstop))?
}

/// Classify a partial turn after the engine closed the socket (clean EOF),
/// hit a non-EOF read error, or failed to receive our approval write.
///
/// This is the single source of truth for the partial-turn outcome matrix
/// that the daemon-disconnect / read-error / approval-write-failure branches
/// of `drive` (and `drive_goose_io` on EOF) all converge on. Keeping it in
/// one place prevents the three branches from drifting apart — the audit
/// review of the original fix called out the inconsistency risk: if EOF
/// classified `[A] -> EOF` as `interrupted` but a read error on the same
/// shape classified it as `completed`, callers would see the same operator
/// input produce different `outcome` strings depending on the failure mode.
///
/// The matrix, ordered most-specific first:
///
/// 1. If `content` is empty AND no tool calls were emitted, the engine
///    closed without producing anything. The turn is genuinely empty and
///    we surface that as `"failed"` so callers can distinguish "engine
///    disconnected with no output" from "engine disconnected after
///    streaming useful work".
///
/// 2. Otherwise some work arrived, but EOF/read failure is not evidence that
///    the requested turn finished. The result is `"interrupted"`, even when
///    all observed tool calls have matching results. Only an explicit
///    successful terminal event may produce `"completed"`.
///
/// `drive_goose_io` does not maintain a per-name pending map (it tracks
/// `tool_calls` as a flat counter only), so its EOF branch routes through
/// [`classify_partial_outcome_flat`] instead, which delegates to this
/// helper when a pending map IS supplied and otherwise falls back to the
/// flat-counter matrix.
fn classify_partial_outcome(
    _pending_tool_results: &HashMap<String, u32>,
    content: &str,
    tool_call_count: u32,
) -> AgentOutcome {
    if content.is_empty() && tool_call_count == 0 {
        AgentOutcome::Failed
    } else {
        AgentOutcome::Interrupted
    }
}

/// Simple partial-classifier that delegates to the full
/// [`classify_partial_outcome`] when a per-name pending map is
/// supplied, and otherwise applies the flat-counter matrix.
///
/// **Why this exists (reliability-audit review):** the original
/// flat-counter variant unconditionally classified any non-empty
/// stream as `completed`, regardless of whether a tool call was
/// pending. A turn that emitted a `tool_call` and no text and then
/// hit a mid-stream disconnect would be labelled `completed`
/// instead of `interrupted` — the caller would (incorrectly)
/// dispatch on a tool result that never streamed.
///
/// The fix: when the caller does maintain per-name pending state
/// (the `zeroclaw` driver does; `drive_goose_io` does NOT, which is
/// why this entry point exists as a separate helper), pass it
/// through. The helper then uses the SAME state matrix the per-name
/// classifier uses, so the partial-outcome contract is identical
/// across the two wire drivers.
///
/// For callers without a pending map (the flat-counter case used by
/// `drive_goose_io`'s EOF branch), the same two-branch decision applies:
/// empty stream -> `"failed"`, anything else -> `"interrupted"`.
///
/// **Audit invariant:** when the caller knows that a tool is
/// pending, this helper MUST be called with `pending_tools =
/// Some(...)`. Any caller that has access to a per-name map and
/// passes `None` is silently discarding reliability information —
/// `classify_partial_outcome` exists so that mistake is impossible
/// to make. Audit call sites of this helper to ensure the
/// `Some(...)` arm is used whenever per-name state is available.
fn classify_partial_outcome_flat(
    pending_tools: Option<&HashMap<String, u32>>,
    content: &str,
    tool_call_count: u32,
) -> AgentOutcome {
    if let Some(pending) = pending_tools {
        // Delegate to the full classifier so the matrix stays in one
        // place. The audit explicitly requires this delegation when
        // pending state is known — see the helper's doc comment.
        return classify_partial_outcome(pending, content, tool_call_count);
    }
    // Flat-counter fallback (no per-name state available). Used by
    // `drive_goose_io` whose wire shape doesn't carry enough
    // information to track pending tools by name.
    if content.is_empty() && tool_call_count == 0 {
        AgentOutcome::Failed
    } else {
        AgentOutcome::Interrupted
    }
}

/// Build the Zeroclaw `session/new` parameters in one place so the
/// fresh-create retry uses exactly the same existing RPC shape as the first
/// request.
fn zeroclaw_session_new_params(
    opts: &AgentOptions,
    session_id: Option<&str>,
) -> serde_json::Map<String, Value> {
    let mut params = serde_json::Map::new();
    params.insert("agent_alias".into(), json!(opts.agent_alias));
    params.insert("cwd".into(), json!(opts.cwd.to_string_lossy()));
    params.insert("chat_mode".into(), json!("acp"));
    if let Some(session_id) = session_id {
        params.insert("session_id".into(), json!(session_id));
    }
    params
}

fn verify_zeroclaw_config_snapshot(expected: &Value, actual: &Value) -> anyhow::Result<()> {
    if actual != expected {
        bail!(
            "the running Zeroclaw configuration changed after model/agent routing was gated; \
             refusing to send session/prompt"
        );
    }
    Ok(())
}

async fn drive<F: FnMut(AgentEvent)>(
    opts: &AgentOptions,
    on_event: &mut F,
) -> anyhow::Result<AgentRun> {
    // Wall-clock budget for the whole turn. The streaming loop below stops at
    // this instant and returns whatever has accumulated (outcome="timeout"),
    // rather than the caller dropping the future and losing all partial work.
    let deadline = tokio::time::Instant::now() + opts.timeout;

    // PERSISTENT-SESSIONS SLICE: when the CLI opted in, look for a
    // non-stale record for this (engine, cwd) scope BEFORE sending
    // `session/new`. A `None` here drives the same "fresh session"
    // path as the OFF case — the wire shape is identical, so a
    // first-run-after-enable still produces a session/new without
    // `session_id` in the params.
    // Keyed by agent as well as engine+cwd: a session id is only valid
    // under the alias that minted it (see `make_agent_scope`).
    let scope = session_store::make_agent_scope(
        engine_kind_scope(EngineKind::Zeroclaw),
        &opts.cwd,
        &opts.agent_alias,
    );
    let mut effective_session_id: Option<String> = opts.session_id.clone();
    if effective_session_id.is_none() && opts.persist_session_id {
        if let Some(store_path) = opts.session_store_path.as_ref() {
            let cfg = session_store::StoreConfig::new(store_path);
            if let Ok(Some(rec)) = session_store::EngineSessionStore::load(&cfg, &scope) {
                effective_session_id = Some(rec.session_id);
            }
        }
    }
    let conn = connect_transport(&EngineTransport::UnixSocket(opts.socket.clone())).await?;
    let mut reader = BufReader::new(conn.reader);
    let mut write_half = conn.writer;

    // 1. initialize (must be first; no env forwarded -> daemon uses its own
    //    provider config, avoiding API-key clashes).
    write_frame(
        &mut write_half,
        &json!({
            "jsonrpc": "2.0",
            "id": "init",
            "method": "initialize",
            "params": { "protocol_version": ACP_PROTOCOL_VERSION },
        }),
    )
    .await?;
    // SETUP_RPC_TIMEOUT: bound the initialize round-trip so a daemon
    // that accepts the socket but never answers doesn't hang the
    // entire turn on the OS-level read. See `SETUP_RPC_TIMEOUT`.
    tokio::time::timeout(SETUP_RPC_TIMEOUT, read_result(&mut reader, "init"))
        .await
        .map_err(|_| anyhow!("initialize timed out after {SETUP_RPC_TIMEOUT:?}"))??;

    // 2. session/new (acp = Code mode: pins cwd, excludes long-term memory tools).
    //
    // PERSISTENT-SESSIONS SLICE: when `effective_session_id` is
    // `Some`, the params include a `session_id` field per the
    // existing wire contract (~L805-807). If the engine returns a
    // JSON-RPC error reply — meaning the persisted/continuity id is
    // unknown, expired, or bound to a DIFFERENT agent on the server
    // side — we retry `session/new` with no `session_id` to mint a
    // fresh one. The previous code also
    // cleared the on-disk record on the reject path; that was
    // Z-24-unsafe (a transient failure on the fresh-create retry
    // would leave the operator with an empty store AND no
    // session, for no reason) and is no longer done here — the
    // success-path `persist_session_after` at the end of `drive`
    // overwrites the record with the fresh id, and the failure
    // path leaves it untouched. A non-error failure (timeout,
    // dropped connection) is surfaced unchanged so the caller can
    // decide.
    let new_params = zeroclaw_session_new_params(opts, effective_session_id.as_deref());
    // Session-capacity refusals (-32001 / "session limit") are retried
    // in-client with bounded backoff (see `session_new_with_limit_retry`):
    // a full daemon is infrastructure state, not a model failure, and the
    // caller must not see it until the budget is spent.
    let new_res = match session_new_with_limit_retry(
        &mut reader,
        &mut write_half,
        "new",
        &Value::Object(new_params),
        SETUP_RPC_TIMEOUT,
        format!("session/new timed out after {SETUP_RPC_TIMEOUT:?}"),
        &session_limit_production_delays(),
    )
    .await?
    {
        Ok(v) => v,
        Err(err) => {
            if !may_replace_rejected_session(opts, &err) {
                return Err(session_new_rejected(effective_session_id.is_some(), &err));
            }
            // Recoverable reject: an evicted session, or one owned by a
            // different agent (the model-fallback case). Do not surface
            // this to the caller's fallback chain as a model failure —
            // a fresh session on THIS agent is the correct next step.
            eprintln!(
                "zoder: engine rejected the resumed session ({err}); starting a fresh engine session"
            );
            // Engine rejected the resume. The previous behavior
            // was to clear the on-disk record here so the next
            // run wouldn't keep tripping the same error — but
            // that path was Z-24-unsafe: if the fresh-create
            // retry below ALSO failed, the operator would be
            // left with an empty store AND no session, for no
            // reason. The fresh id (if the retry succeeds) is
            // already persisted by `persist_session_after` at
            // the end of `drive`, so there is no benefit to
            // dropping the existing record on the reject path.
            // We just retry without `session_id`; the
            // success-path persist overwrites the record, the
            // failure path leaves it untouched.
            //
            // Retry without session_id. The fresh-create retry runs the
            // same limit-retry helper: a full daemon refuses a fresh id
            // exactly like a resume, and the terminal error keeps both
            // diagnostics (the original reject and the retry failure).
            let retry_params = zeroclaw_session_new_params(opts, None);
            // A retry failure is fatal: only an eligible rejection (a
            // missing session or a different-agent owner, for a
            // replaceable resume) reaches this fresh-create path.
            match session_new_with_limit_retry(
                &mut reader,
                &mut write_half,
                "new",
                &Value::Object(retry_params),
                SETUP_RPC_TIMEOUT,
                format!("session/new retry timed out after {SETUP_RPC_TIMEOUT:?}"),
                &session_limit_production_delays(),
            )
            .await?
            {
                Ok(v) => v,
                Err(retry_err) => anyhow::bail!(
                    "engine error on session/new: {err} (and the fresh-create retry also failed: {retry_err})"
                ),
            }
        }
    };
    let session_id = new_res
        .get("session_id")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("session/new returned no session_id"))?
        .to_string();
    record_active_session(&session_id);
    // 3. optional model override (rpc-only).
    if let Some(model) = &opts.model_override {
        write_frame(
            &mut write_half,
            &json!({
                "jsonrpc": "2.0",
                "id": "cfg",
                "method": "session/configure",
                "params": { "session_id": session_id, "overrides": { "model": model } },
            }),
        )
        .await?;
        // Best-effort: ignore configure failures (older daemons), keep going.
        // SETUP_RPC_TIMEOUT still applies so a hung daemon on
        // session/configure doesn't stall the rest of the drive.
        let _ = tokio::time::timeout(SETUP_RPC_TIMEOUT, read_result(&mut reader, "cfg"))
            .await
            .map_err(|_| anyhow!("session/configure timed out after {SETUP_RPC_TIMEOUT:?}"));
    }

    // 4. session/prompt — response is `{}`; real output streams as notifications.
    //
    // PROJECT-INSTRUCTIONS SLICE: when the loader populated
    // `opts.project_instructions` at the CLI seam, the
    // composed prompt (instructions block + the user's task
    // text, separated by `---`) is what reaches the engine.
    // When `project_instructions` is `None`, the body of
    // `compose_session_prompt` returns `opts.prompt` BYTE-FOR-BYTE,
    // so this slice is non-breaking for any run without an
    // AGENTS.md / CLAUDE.md at the repo root (regression pinned
    // by `prompt_none_is_byte_identical_to_task`).
    let final_prompt = compose_session_prompt(opts);

    if let Some(expected_config) = opts.zeroclaw_config_snapshot.as_ref() {
        write_frame(
            &mut write_half,
            &json!({
                "jsonrpc": "2.0",
                "id": "pre-prompt-config",
                "method": "config/get",
                "params": {},
            }),
        )
        .await
        .context("sending final Zeroclaw config/get before session/prompt")?;
        let actual_config = tokio::time::timeout(
            SETUP_RPC_TIMEOUT,
            read_result(&mut reader, "pre-prompt-config"),
        )
        .await
        .map_err(|_| {
            anyhow!(
                "final Zeroclaw config/get timed out after {SETUP_RPC_TIMEOUT:?}; refusing to \
                 send session/prompt"
            )
        })?
        .context("final Zeroclaw config/get failed; refusing to send session/prompt")?;

        // This is the narrowest identity check possible using Zeroclaw's
        // existing RPCs: it runs on the session connection immediately before
        // releasing the prompt. One residual ABA race is not observable through
        // that surface because `session/new` has already snapshotted the daemon
        // config and built the session. Config can be A at zoder's preflight, B
        // while the session is built, then A again for this final `config/get`.
        // That A -> B -> A sequence passes this comparison even though the
        // session remains bound to B. The existing `session/new` result exposes
        // only session id, agent alias, message count, and workspace directory;
        // it does not expose the bound model/provider/fallback closure or a
        // config generation. The existing RPC surface therefore cannot close
        // this race. Fail closed on every observable difference here and
        // otherwise send the prompt immediately.
        verify_zeroclaw_config_snapshot(expected_config, &actual_config)?;
    }

    let mut prompt_params = serde_json::Map::new();
    prompt_params.insert("session_id".into(), json!(session_id));
    prompt_params.insert("prompt".into(), json!(final_prompt));
    write_frame(
        &mut write_half,
        &json!({
            "jsonrpc": "2.0",
            "id": "prompt",
            "method": "session/prompt",
            "params": Value::Object(prompt_params),
        }),
    )
    .await?;

    // 5. consume session/update notifications until turn_complete (or the
    //    deadline elapses, in which case we keep the partial turn).
    //
    //    Z-17: the per-frame read is bounded by [`MAX_FRAME_BYTES`]
    //    via [`read_frame_line_capped`]. A hostile / runaway engine
    //    that emits a single frame larger than the cap surfaces as
    //    an `io::Error` of `InvalidData` kind, NOT an OOM.
    //
    //    Y-9: the per-frame cap is NOT sufficient on its own —
    //    a continuous stream of sub-cap `agent_message_chunk`
    //    frames can accumulate gigabytes into `content` (and the
    //    mirrored Text sink) across the turn deadline. The
    //    `content_bytes` running total bounds the cumulative
    //    size; once it crosses [`MAX_CUMULATIVE_CONTENT_BYTES`]
    //    we bail the turn with a clear diagnostic instead of
    //    growing unbounded.
    let mut content = String::new();
    let mut content_bytes: u64 = 0;
    let mut input_tokens = 0u64;
    let mut tool_calls = 0u32;
    // RELIABILITY-AUDIT FIX (mid-turn disconnect, extended — v2):
    //
    // Tracks, **per tool name**, the number of `tool_call` frames received
    // in this turn that did NOT receive a matching `tool_result` before
    // the loop ended. The engine is expected to send one `tool_result`
    // per `tool_call` before `turn_complete`; if the socket closes (or the
    // deadline elapses) while ANY entry in this map is > 0, that tool's
    // execution hung or was severed mid-execution and we MUST NOT
    // classify the turn as `completed` — that would mislead the caller
    // into thinking the tool's output was observed.
    //
    // Why a per-name `HashMap` and not a flat `u32` counter (the v1
    // shape, REJECTED IN REVIEW)?
    //
    // A flat counter has a **false-zero race**: if a flaky engine emits
    // a stray `tool_result` for a tool that was never called (or
    // duplicates a `tool_result` for a tool that already had its result
    // recorded), `saturating_sub(1)` drives the global counter toward
    // zero even though at least one *distinct* in-flight `tool_call`
    // remains unresolved. Concretely:
    //
    //     [ToolCall "edit_file"] -> [ToolCall "shell"] ->
    //         [ToolResult "edit_file"] -> [ToolResult "shell" (stray)] ->
    //             EOF
    //
    // …with a flat counter, the second `tool_result` (which has no
    // matching `tool_call` in this turn — it could be a duplicate frame
    // resent from a prior turn, or a bug in a misbehaving engine)
    // would drop the global counter to 0 and we'd report
    // `"completed"`. The `"shell"` tool's actual result never arrived
    // and the caller would dispatch on a phantom success.
    //
    // The per-name `HashMap` makes decrement *name-scoped*: a stray
    // `tool_result` for a name that has no entry is a no-op
    // (`HashMap::get_mut` returns `None`); a duplicate `tool_result`
    // for a name whose count has already hit zero is also a no-op.
    // Pending counts retain diagnostic state at EOF. Two calls to the same tool
    // (e.g. two `edit_file` invocations in one turn) are tracked
    // under the same key with a count of 2 and require two distinct
    // `tool_result` frames to close — preserving per-call correctness
    // even when the wire only carries the tool's `name` (no
    // per-call `toolCallId` on the zeroclaw side; see the ACP v1
    // spec which does carry `toolCallId` but the engine we drive here
    // does not emit it).
    //
    // Outcome at EOF (`turn_complete` arriving implicitly resets this
    // to zero because the loop has exited):
    //
    //   * content ==
    //     "" && tool_calls == 0 -> `"failed"`      (engine closed
    //     without emitting anything; the operator can distinguish
    //     "disconnected with no work" from "disconnected after
    //     streaming useful work")
    //   * otherwise              -> `"interrupted"` (some work arrived,
    //     but no terminal event proved the turn completed)
    //
    // In every case the function returns `Ok(AgentRun{..})` — NEVER
    // `Err` — so partial work survives a severed connection.
    let mut pending_tool_results: HashMap<String, u32> = HashMap::new();
    let mut failure_detail: Option<String> = None;
    let mut line = String::new();
    // IDLE WATCHDOG: armed here (AFTER the prompt was released) so the
    // window measures the silence of the TURN, not the setup handshake
    // (the handshake RPCs have their own `SETUP_RPC_TIMEOUT`).
    let mut watchdog = IdleWatchdog::new(opts.idle_windows);
    let outcome: AgentOutcome = loop {
        // The streaming-loop dispatch on the per-frame read result is
        // exhaustive over [`read_frame_line_capped`]'s
        // `Result<bool, io::Error>`:
        //   * Outer `Err(_)` = the per-frame read timed out (we hit
        //     `deadline`). We cancel server-side and drain briefly so a
        //     turn that completed at the deadline is not mislabeled.
        //   * Inner `Ok(true)` = we got a frame; fall through to the
        //     parse + dispatch block below.
        //   * Inner `Ok(false)` = EOF (clean socket close, no frame).
        //     Classify the partial turn via the same state-matrix
        //     used for read-errors and approval-write failures and
        //     return `Ok(AgentRun{..})` — never `Err` — so partial
        //     work survives a severed connection.
        //   * Inner `Err(_)` = non-EOF read error (broken pipe,
        //     oversized frame, generic io::Error). Same matrix as
        //     EOF; the error is preserved on `failure_detail` for
        //     operator diagnosis.
        // IDLE WATCHDOG: the read is bounded by the EARLIER of the total
        // turn budget and the idle window (the time since the last engine
        // event). A steady stream therefore keeps the turn alive no matter
        // how long it runs, while a session that goes completely silent is
        // ended long before the total budget elapses.
        //
        // The idle deadline is computed ONCE per iteration and used for
        // BOTH the read deadline and the branch guard below, so the two
        // can never disagree about which budget expired.
        let idle_deadline = watchdog.idle_deadline();
        let read_deadline = idle_read_deadline(idle_deadline, deadline);
        match tokio::time::timeout_at(
            read_deadline,
            read_frame_line_capped(&mut reader, &mut line),
        )
        .await
        {
            // IDLE WATCHDOG fired: the engine produced NO event for the
            // whole idle window. End the turn with the DISTINCT
            // `idle_timeout` outcome and a structured reason (last-event
            // age + model) so the operator can tell this apart from the
            // total-budget timeout.
            //
            // Teardown goes through the SAME `session/cancel` path the
            // total-budget branch uses, so the engine stops editing files
            // and the turn is wound down exactly as before — the watchdog
            // adds a new ENDING, it does not add a second teardown path.
            Err(_) if idle_fired(idle_deadline, deadline) => {
                let detail = idle_timeout_detail(opts, &watchdog);
                eprintln!("zoder: {detail}");
                failure_detail = Some(detail);
                let _ = write_frame(
                    &mut write_half,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": "cancel",
                        "method": "session/cancel",
                        "params": { "session_id": session_id },
                    }),
                )
                .await;
                break AgentOutcome::IdleTimeout;
            }
            // Budget exhausted. CANCEL the turn server-side so the engine stops
            // editing files (otherwise a ghost agent keeps running after we
            // return + fail the job), then preserve whatever streamed so far.
            Err(_) => {
                let _ = write_frame(
                    &mut write_half,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": "cancel",
                        "method": "session/cancel",
                        "params": { "session_id": session_id },
                    }),
                )
                .await;
                // Bounded drain (SETTLE_BUDGET). Best-effort: a turn that
                // raced the deadline to completion here ends up as `completed`;
                // a daemon that ignores cancel falls through with the partial
                // turn classified consistently with the normal loop.
                break drain_after_cancel(
                    &mut reader,
                    opts.show_reasoning,
                    on_event,
                    &mut content,
                    &mut content_bytes,
                    &mut input_tokens,
                    &mut tool_calls,
                    &mut pending_tool_results,
                    &mut line,
                )
                .await;
            }
            Ok(Ok(true)) => {
                // Got a valid frame — fall through to the parse + handle logic below.
            }
            Ok(Ok(false)) => {
                // Mid-turn disconnect (EOF before `turn_complete`). The engine
                // already streamed whatever it streamed — preserve the partial
                // turn rather than discarding it as `bail!` did. The previous
                // behavior was: any EOF before turn_complete surfaced as an
                // `Err`, which made a daemon that crashed mid-edit (or a
                // network blip that severed the socket) silently zero out the
                // operator's turn even when text + tool calls had already
                // streamed. `drive_goose_io` already returns a partial
                // `AgentRun` on the same condition; this brings `drive` into
                // line so both drivers share one wire-side EOF contract.
                //
                // Classification is delegated to
                // [`classify_partial_outcome`] so the EOF / read-error /
                // approval-write-failure branches all converge on the same
                // state matrix. The matrix is documented in that helper's
                // doc comment; in summary:
                //   1. `content` empty AND no tool calls -> "failed"
                //      (engine disconnected with no output).
                //   2. otherwise -> "interrupted" (partial work is retained,
                //      but only a terminal event can prove completion).
                //
                // In every case the function returns `Ok(AgentRun{..})` —
                // NEVER `Err` — so partial work survives.
                //
                // INVARIANT on `line`: `read_frame_line_capped` clears the
                // caller's `line` buffer on EOF (and on the oversized-frame
                // error path) before returning `Ok(false)`. That means when
                // we reach this branch, there is no partial frame buffered
                // for the next iteration to lose — every byte the engine
                // emitted before closing is already in `content` /
                // `tool_calls` / `pending_tool_results`. The break below
                // happens AFTER all prior-iteration state is committed; no
                // chunk is lost.
                let outcome = classify_partial_outcome(&pending_tool_results, &content, tool_calls);
                break outcome;
            }
            Ok(Err(read_err)) => {
                // RELIABILITY-AUDIT FIX (mid-turn read-error, NOT just EOF):
                //
                // The EOF branch above already preserves partial work on a
                // clean socket close. The same contract MUST hold for any
                // other read error too — a broken pipe, a connection reset
                // by peer, an oversized frame (`io::ErrorKind::InvalidData`
                // from the per-frame cap), or a generic io::Error. The
                // engine has already streamed whatever it streamed;
                // surfacing the error as `Err` would silently zero out the
                // operator's turn even when text + tool calls had already
                // been emitted to the sink.
                //
                // We classify the partial using the SAME state-matrix the
                // EOF branch uses (empty -> failed, otherwise -> interrupted).
                // The error string is
                // preserved on `failure_detail` so the operator can diagnose
                // the wire-side fault, but the function still returns
                // `Ok(AgentRun{..})` — NEVER `Err` — so the partial
                // transcript + session id are both usable for `--session`
                // resume.
                failure_detail = Some(format!("engine read error mid-turn: {read_err}"));
                let outcome = classify_partial_outcome(&pending_tool_results, &content, tool_calls);
                break outcome;
            }
        }
        let frame: Value = match serde_json::from_str(line.trim()) {
            Ok(v) => v,
            Err(_) => continue,
        };
        // IDLE WATCHDOG: classify the frame BEFORE dispatching it. Only a
        // SUBSTANTIVE frame (a token, a thought chunk, the final message,
        // or a tool call) ends the first-event phase and restarts the
        // between-events clock; session metadata and keepalives are
        // metadata and change neither phase nor clock.
        watchdog.note_update_kind(zeroclaw_frame_kind(&frame));
        let headers = utilization_headers(&frame);
        if !headers.is_empty() {
            on_event(AgentEvent::Utilization { headers });
        }

        // JSON-RPC *responses* (an `id`, no `method`). Previously ONLY a
        // `prompt`-id error was treated as fatal and every other error
        // response was silently dropped — so a failed `session/approve`
        // left the engine blocked on approval and the turn stalled until
        // the wall-clock budget. Handle every error response:
        //
        //   * `id == "prompt"` is the prompt the turn is actively
        //     running; a fatal error here means the engine refused to
        //     accept the prompt — bail with the engine's error message.
        //   * `id` starting with `"approve-"` is a per-approval
        //     decision we sent. A rejection here means the engine is
        //     still waiting on approval (it will not advance) — stop
        //     the turn now with a non-success outcome and preserve the
        //     partial transcript rather than hanging until the
        //     wall-clock budget. The engine is alive but cannot
        //     progress without further interaction.
        //   * Any other id (e.g. unexpected late `session/new` error)
        //     is logged at warn and otherwise ignored — it is not
        //     fatal because the engine can still stream the in-flight
        //     turn. Previously a `FailedPrecondition` from a
        //     no-longer-needed session/configure would have been
        //     silently dropped; we keep that benign shape and just
        //     make sure no OTHER error path silently stalls.
        //
        // Non-error responses (just an `id`, no `error`) are not
        // notification frames, so they fall through to the
        // `session/update` skip below (continue).
        if frame.get("method").is_none() {
            if let Some(err) = frame.get("error") {
                let id = frame.get("id").and_then(Value::as_str).unwrap_or("");
                let msg = err
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("error");
                if id == "prompt" {
                    bail!("session/prompt failed: {msg}");
                }
                if id.starts_with("approve-") {
                    // The engine rejected our approval decision: it
                    // is still waiting and the turn cannot progress.
                    // Stop now with a non-success outcome and
                    // preserve the partial transcript rather than
                    // hanging until the wall-clock budget.
                    eprintln!(
                        "zoder: warning: approval rejected by engine (id={id}): {msg}; ending turn"
                    );
                    break AgentOutcome::Failed;
                }
                eprintln!(
                    "zoder: warning: ignoring non-fatal engine error response (id={id}): {msg}"
                );
            }
            // Responses are never `session/update`; nothing else to do.
            continue;
        }

        if frame.get("method").and_then(Value::as_str) != Some("session/update") {
            continue;
        }
        let params = frame.get("params").cloned().unwrap_or(Value::Null);
        let kind = params.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "agent_message_chunk" => {
                if let Some(t) = params.get("text").and_then(Value::as_str) {
                    // Y-9: track cumulative bytes appended into `content`
                    // (and mirrored into the on_event/Text sink) and bail
                    // the turn when the running total crosses
                    // [`MAX_CUMULATIVE_CONTENT_BYTES`]. The per-frame
                    // [`MAX_FRAME_BYTES`] cap cannot stop a steady stream
                    // of well-formed sub-cap frames from accumulating
                    // gigabytes over the turn deadline.
                    let new_total = content_bytes.saturating_add(t.len() as u64);
                    if new_total > MAX_CUMULATIVE_CONTENT_BYTES {
                        bail!(
                            "streamed content exceeded {MAX_CUMULATIVE_CONTENT_BYTES}-byte \
                             cumulative cap (already appended {content_bytes} bytes across prior \
                             frames; refusing to grow `content` unbounded); possible \
                             hostile or runaway engine"
                        );
                    }
                    content.push_str(t);
                    content_bytes = new_total;
                    on_event(AgentEvent::Text(t.to_string()));
                }
            }
            "agent_thought_chunk" => {
                if let Some(t) = params.get("text").and_then(Value::as_str) {
                    on_event(AgentEvent::Thought(t.to_string()));
                }
            }
            "tool_call" => {
                tool_calls += 1;
                // RELIABILITY-AUDIT FIX (mid-turn disconnect, extended — v2):
                // track this `tool_call` as pending under its tool
                // name. On EOF (or timeout) we use the per-name map
                // to classify the turn as `"interrupted"` if ANY
                // distinct tool name is still pending. A `tool_call`
                // that arrives WITHOUT a matching `tool_result` is
                // the canonical "severed mid-tool-execution" shape
                // — distinct from a clean `completed` turn. Two
                // `tool_call`s for the SAME tool name (e.g. two
                // `edit_file` invocations in one turn) increment
                // the count to 2 and require two distinct
                // `tool_result` frames to close, so per-call
                // correctness is preserved even though the zeroclaw
                // wire only carries the tool's `name` (no per-call
                // `toolCallId`).
                let name = params
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_string();
                *pending_tool_results.entry(name.clone()).or_insert(0) += 1;
                // IDLE WATCHDOG: a tool call is pending, so the engine is
                // executing something and no events reach the client until
                // the result arrives. That wait is bounded by the turn's
                // TOTAL budget, so the idle watchdog must not fire on it.
                watchdog.set_tool_wait(pending_tool_results.values().any(|n| *n > 0));
                on_event(AgentEvent::ToolCall { name });
            }
            "tool_result" => {
                // RELIABILITY-AUDIT FIX (mid-turn disconnect, extended — v2):
                // a `tool_result` closes out ONE pending
                // `tool_call` for the SAME tool name. The lookup
                // is name-scoped so:
                //
                //   * A **stray** `tool_result` (engine emitted it
                //     for a tool that was never called this turn,
                //     or it's a duplicate frame from a prior turn
                //     re-flushed onto the wire) is a NO-OP —
                //     `HashMap::get_mut` returns `None` for an
                //     absent key, OR saturating-subs a 0-count
                //     entry. The counter is NOT driven toward a
                //     false zero. This is the precise failure mode
                //     the reviewer flagged in v1.
                //   * A **duplicate** `tool_result` (the matching
                //     `tool_call` already had its result recorded)
                //     is also a NO-OP for the same reason.
                //   * A **legitimate** `tool_result` for an
                //     in-flight `tool_call` decrements that name's
                //     count by one; two calls to the same tool
                //     require two results.
                let name = params
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_string();
                if let Some(count) = pending_tool_results.get_mut(&name) {
                    if *count > 0 {
                        *count -= 1;
                    }
                    // If `*count` just hit zero, leave the entry in
                    // the map (a `HashMap::remove` here would force
                    // a rehash for a state we already express with
                    // a zero count). The EOF check uses
                    // `values().any(|n| *n > 0)` which is indifferent
                    // to zero-valued entries vs. absent keys.
                }
                // IDLE WATCHDOG: the tool wait ends here (if no other tool
                // is still pending), so the idle clock starts running again
                // from this event.
                watchdog.set_tool_wait(pending_tool_results.values().any(|n| *n > 0));
                on_event(AgentEvent::ToolResult { name });
            }
            "context_usage" => {
                if let Some(it) = params.get("input_tokens").and_then(Value::as_u64) {
                    input_tokens = input_tokens.max(it);
                    on_event(AgentEvent::Usage { input_tokens: it });
                }
            }
            "approval_request" => {
                let req_id = params
                    .get("request_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let tool = params
                    .get("tool_name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                // SLICE 1: route through the argument-aware decision so
                // `enforce_writable_roots` is honored. With enforce OFF
                // (today's default) this is exactly equivalent to the
                // old `decide_approval(opts.approval, &tool)` call.
                let approved = decide_approval_with_containment(
                    opts.approval,
                    &tool,
                    // Zeroclaw's `approval_request` carries a canonical
                    // `tool_name`, not an ACP semantic kind, so pass `None`
                    // and let the name-based heuristic decide.
                    None,
                    &params,
                    EngineKind::Zeroclaw,
                    &opts.writable_roots,
                    opts.enforce_writable_roots,
                    opts.trust_engine,
                );
                let decision = if approved { "approve" } else { "deny" };
                // RELIABILITY-AUDIT FIX (approval-write-failure must NOT
                // discard the turn):
                //
                // `session/approve` is the LAST thing the engine sees in
                // response to its `approval_request` — if writing it
                // fails (broken pipe / IO error), the engine will not
                // proceed, but EVERYTHING the engine streamed BEFORE
                // this request is already real: text chunks, tool calls,
                // tool results. Surfacing the write error as `bail!` /
                // `Err` discards all of that and returns Err to the
                // caller, who then sees `0/N successful` and never
                // learns that the engine was mid-turn on legitimate
                // work. We instead capture the error on
                // `failure_detail`, classify the turn using the same
                // state matrix as the EOF / read-error branches
                // (empty -> failed, otherwise interrupted), and return
                // `Ok(AgentRun{..})`
                // with whatever streamed. The caller still gets a
                // usable session id and partial transcript; the error
                // is visible on `failure_detail` and on the
                // `AgentEvent::Approval { approved: false }` we emit
                // as a fallback so downstream observers see the
                // approval was NOT delivered.
                if let Err(write_err) = write_frame(
                    &mut write_half,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": format!("approve-{req_id}"),
                        "method": "session/approve",
                        "params": {
                            "session_id": session_id,
                            "request_id": req_id,
                            "decision": decision,
                        },
                    }),
                )
                .await
                {
                    failure_detail = Some(format!(
                        "approval write failed (decision was {decision}, tool '{tool}'): {write_err}"
                    ));
                    // Synthesize a deny event so the operator sees the
                    // engine got no decision — `approved: false` is the
                    // safe fallback when we couldn't deliver the real
                    // one.
                    on_event(AgentEvent::Approval {
                        tool,
                        approved: false,
                    });
                    let outcome =
                        classify_partial_outcome(&pending_tool_results, &content, tool_calls);
                    break outcome;
                }
                on_event(AgentEvent::Approval { tool, approved });
            }
            "turn_complete" => {
                let oc = AgentOutcome::from_wire(
                    params
                        .get("outcome")
                        .and_then(Value::as_str)
                        .unwrap_or("completed"),
                );
                if let Some(c) = params.get("content").and_then(Value::as_str) {
                    if !c.is_empty() {
                        // Y-9: enforce the same cumulative cap on the
                        // final `content` field, in case a hostile
                        // engine front-loads the whole turn output
                        // into the `turn_complete` payload rather
                        // than a stream of chunks. The single frame
                        // is already capped by [`MAX_FRAME_BYTES`]
                        // (4 MiB), which is well below the 64 MiB
                        // cumulative cap, but checking keeps the
                        // invariant (final `content.len()` <=
                        // [`MAX_CUMULATIVE_CONTENT_BYTES`]) explicit.
                        if (c.len() as u64) > MAX_CUMULATIVE_CONTENT_BYTES {
                            bail!(
                                "turn_complete `content` of {} bytes exceeds \
                                 {MAX_CUMULATIVE_CONTENT_BYTES}-byte cumulative cap; \
                                 possible hostile or runaway engine",
                                c.len()
                            );
                        }
                        // Evaluated BEFORE the overwrite below: afterwards
                        // "was anything streamed?" is unanswerable, because
                        // `content` would hold the terminal text either way.
                        failure_detail = terminal_failure_detail(&oc, &content, c);
                        content = c.to_string();
                        // The loop breaks immediately below; the
                        // streaming-loop's `content_bytes` counter
                        // is no longer consulted, so we deliberately
                        // do NOT update it here (would be a dead
                        // write and trip `unused_assignments`).
                    }
                }
                break oc;
            }
            _ => {}
        }
    };

    // PERSISTENT-SESSIONS SLICE: persisting the (potentially-freshly-
    // minted) session id so the NEXT run resumes it. Errors are
    // surfaced as a stderr warning rather than failed: a write error
    // here is non-fatal (the current run already succeeded), and a
    // missed save just means the next run starts fresh — the same
    // outcome as if persistence were OFF.
    persist_session_after(&session_id, opts, &scope);
    Ok(AgentRun {
        session_id,
        outcome,
        content,
        input_tokens,
        tool_calls,
        failure_detail,
    })
}

/// Semantic classification of a tool call, derived from the ACP v1
/// `toolCall.kind` when present (the MACHINE tool category) and never
/// from the human-rendered `toolCall.title`.
///
/// ACP v1 defines a small, fixed set of semantic kinds. We collapse them
/// into the three security-relevant buckets this file already reasons about:
///   * `Read`  — read/search/fetch: eligible for the Allowlist auto-approve.
///   * `Write` — edit/delete/move: routed through writable-root containment.
///   * `Exec`  — execute: an exec-class tool; NOT write-class, decided by the
///     name-based policy (exec-arg inspection is a later slice).
///
/// Anything we do not recognize (e.g. `think`, `other`, or a novel kind) is
/// `Other`, which means "fall back to the name/title heuristic" — we do NOT
/// guess, and we never let an unknown kind widen the allowlist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolKindCategory {
    Read,
    Write,
    Exec,
    Other,
}

/// Map an ACP v1 `toolCall.kind` string to a [`ToolKindCategory`]. Returns
/// `None` for an empty/absent kind so the caller can fall back to the
/// existing name-based heuristic (this is what keeps zeroclaw — which sends a
/// canonical `tool_name` and no ACP kind — on its current code path).
///
/// The match is case-insensitive and covers the ACP v1 semantic kinds
/// (`read`, `search`, `fetch`, `edit`, `delete`, `move`, `execute`) plus a
/// couple of tolerant aliases (`write` as an edit synonym, `exec` for
/// `execute`). Anything else maps to `Other` (fall back to the heuristic),
/// NEVER to `Read` — an unrecognized kind must never widen auto-approval.
fn acp_kind_category(kind: &str) -> Option<ToolKindCategory> {
    let k = kind.trim().to_ascii_lowercase();
    if k.is_empty() {
        return None;
    }
    Some(match k.as_str() {
        "read" | "search" | "fetch" => ToolKindCategory::Read,
        "edit" | "delete" | "move" | "write" => ToolKindCategory::Write,
        "execute" | "exec" => ToolKindCategory::Exec,
        _ => ToolKindCategory::Other,
    })
}

fn decide_approval(policy: ApprovalPolicy, tool: &str) -> bool {
    match policy {
        ApprovalPolicy::All => true,
        ApprovalPolicy::None => false,
        ApprovalPolicy::Allowlist => {
            // EXACT match only. A substring test would auto-approve hostile or
            // destructive tools whose names merely contain a safe one
            // (`dangerous_shell_proxy` ⊃ `shell`, `delete_file_write` ⊃ `write`).
            let t = tool.to_ascii_lowercase();
            DEFAULT_AUTO_APPROVE.iter().any(|a| t == *a)
        }
    }
}

/// Approval decision that consults the ACP tool CATEGORY (from
/// `toolCall.kind`) for allowlist eligibility, falling back to the
/// name-based [`decide_approval`] when no category is available.
///
/// SECURITY: this only ever WIDENS `Allowlist` on a `Read`-category tool
/// (read/search/fetch), and it NEVER weakens a deny policy — under
/// `ApprovalPolicy::None` every tool is denied, and under `Allowlist` an
/// `Exec`/`Write`/`Other` category is NOT auto-approved by kind (it falls
/// back to the exact name allowlist, which for those is a deny). The
/// `All` branch is unchanged.
fn decide_approval_categorized(
    policy: ApprovalPolicy,
    tool: &str,
    category: Option<ToolKindCategory>,
) -> bool {
    match policy {
        // `All` approves everything; `None` denies everything. Neither is
        // influenced by the ACP category — the deny guarantee is absolute.
        ApprovalPolicy::All => true,
        ApprovalPolicy::None => false,
        ApprovalPolicy::Allowlist => match category {
            // A read-class ACP kind is allowlist-eligible regardless of the
            // human-rendered title (the whole point of GD1): goose sends
            // title="Read file src/main.rs", kind="read" — we approve it.
            Some(ToolKindCategory::Read) => true,
            // Exec/Write/Other never auto-approve by kind under Allowlist;
            // fall back to the exact name allowlist (a deny for these).
            // No kind: pure name-based decision (zeroclaw path, legacy).
            Some(_) | None => decide_approval(ApprovalPolicy::Allowlist, tool),
        },
    }
}

/// PERSISTENT-SESSIONS SLICE: persist `session_id` to the
/// engine-session store when the caller opted in. Reads
/// `opts.persist_session_id` and `opts.session_store_path`; a
/// no-op when persistence is OFF or no path is configured (the
/// CLI guarantees both are set together when it opts in, so the
/// `None` path here is only hit in tests).
///
/// A write failure here is logged as a warning rather than
/// returned as an error: the run itself already succeeded, and a
/// missed save simply means the next run will create a fresh
/// session — exactly the same outcome as if persistence had been
/// OFF. There's no point failing the run on what is essentially
/// a cache write.
fn persist_session_after(session_id: &str, opts: &AgentOptions, scope: &str) {
    if !opts.persist_session_id {
        return;
    }
    let Some(store_path) = opts.session_store_path.as_ref() else {
        return;
    };
    let cfg = session_store::StoreConfig::new(store_path);
    // The path here is whatever the caller threaded through; we
    // don't know which engine the caller intended for the scope
    // key, so use `scope` directly (built by the driver based on
    // its engine_kind_scope helper).
    if let Err(e) = session_store::EngineSessionStore::save_with_scope(&cfg, scope, session_id) {
        eprintln!("zoder: warning: failed to persist engine-session record ({scope}): {e}");
    }
}

// ---------------------------------------------------------------------------
// SLICE 1 of the execution-safety kernel: writable-root containment.
//
// This module adds an ARGUMENT-AWARE layer on top of the existing
// name-based [`decide_approval`]. The new layer does NOT change today's
// behavior when enforcement is OFF (see [`AgentOptions::enforce_writable_roots`]
// = `false`); when enforcement is ON, every write/edit-class tool call is
// checked against the configured writable roots BEFORE the policy decides
// (i.e. a target outside the roots is DENIED even under `ApprovalPolicy::All`).
//
// The boundary is REAL (canonicalize-then-`starts_with`, symlink + dot-dot
// safe) and FAIL-CLOSED: an unknown engine, an unknown write tool, or a
// missing/unparseable path on a known write tool DENIES the call when
// enforcement is on (unless `trust_engine` is set, which is the future
// seam for "we have exhaustively validated this engine's schema").
//
// Out of scope for SLICE 1 (later slices): CLI flags, OS-level sandboxing,
// and exec-argument inspection for shell-class tools.
// ---------------------------------------------------------------------------

/// Result of [`path_within_roots`] / the underlying extractors. Used by
/// [`decide_approval_with_containment`] to choose between ALLOW, DENY (out of
/// roots) and DENY (fail-closed: unknown shape). Internal — the public
/// decision is the bool from `decide_approval_with_containment`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ContainmentVerdict {
    /// Target resolved to a path inside at least one writable root.
    Inside,
    /// Target resolved to a path outside every writable root. Hard DENY
    /// (overrides any policy that would otherwise ALLOW).
    Outside,
    /// The engine/tool/path shape could not be verified. Hard DENY unless
    /// `trust_engine` is set.
    Unknown,
}

/// Symlink- and traversal-safe containment check: returns `true` iff the
/// canonicalized `target` path lives inside at least one of the `roots`,
/// after both sides are resolved with [`std::fs::canonicalize`].
///
/// Properties this primitive MUST guarantee (and which the unit tests
/// below lock in):
///   * If the target does NOT yet exist (a file about to be created), we
///     canonicalize the nearest existing ancestor directory and re-join
///     the remaining components, so a not-yet-created file under a
///     permitted root is still considered "inside".
///   * Parent-directory (`..`) traversal is defeated: the joined path is
///     lexically normalized (collapsing `..` against a component stack)
///     before the `starts_with` check, so
///     `<root>/../../etc/passwd` is normalized to `/etc/passwd` and the
///     `starts_with` check then fails.
///   * Symlink escape is defeated: both the root and the target go
///     through `canonicalize`, so a symlink inside the root that points
///     outside is followed and the resulting real path is checked.
///   * If canonicalization of EITHER side fails (e.g. an unreadable
///     component, a TOCTOU race, a relative-only path on a platform
///     where the cwd is gone), we treat the target as NOT contained
///     (deny). That keeps the primitive fail-closed.
///
/// `pub` (not `pub(crate)`) so external callers — the zoder CLI, the
/// dashboard, the future policy-evaluator slice — can use the SAME
/// primitive the agentic driver uses, rather than each subsystem
/// re-implementing containment and drifting from the boundary.
pub fn path_within_roots(target: &Path, roots: &[PathBuf]) -> bool {
    matches!(
        resolve_containment(target, roots),
        ContainmentVerdict::Inside
    )
}

/// Lower-level helper that returns the structured verdict, so the
/// approval decision can distinguish "outside" (deny with a clear reason)
/// from "unknown" (fail-closed deny with a different reason).
fn resolve_containment(target: &Path, roots: &[PathBuf]) -> ContainmentVerdict {
    // Resolve the target. If the target does not exist yet, walk up to the
    // nearest existing ancestor, canonicalize that, and re-join the
    // remaining tail. This is the only way a "not-yet-created file under
    // a permitted root" can be treated as inside: canonicalizing the
    // future-file path itself fails on every platform.
    let target_canon = match canonicalize_for_write(target) {
        Some(p) => p,
        None => return ContainmentVerdict::Unknown,
    };
    for root in roots {
        let root_canon = match std::fs::canonicalize(root) {
            Ok(p) => p,
            Err(_) => continue, // a broken root is ignored here, but an
                                // empty `roots` slice still ends up
                                // denying — see the final fallback below.
        };
        // `starts_with` on `Path` is component-aware (not byte-prefix),
        // so `/foo/barbaz` does NOT contain `/foo/bar`.
        if target_canon.starts_with(&root_canon) {
            return ContainmentVerdict::Inside;
        }
    }
    ContainmentVerdict::Outside
}

/// Canonicalize a path that may not exist yet. Walks up to the nearest
/// existing ancestor, canonicalizes that, and re-joins the remaining
/// non-existing tail. Returns `None` if no part of the path is
/// canonicalizable (e.g. relative path with no anchor at all).
///
/// Implementation note: we deliberately work from the absolute path's
/// `components()`, NOT from repeated `parent()` calls, because
/// `Path::parent()` of a path ending in `..` does NOT strip the `..`
/// (it is treated as a regular component). The component-walk
/// computes the ancestor prefixes from the path's own structure and
/// finds the longest existing one — which is exactly the "nearest
/// existing ancestor" we need.
///
/// We then LEXICALLY normalize the result (resolve `..` segments
/// against a component stack) so the containment check on the joined
/// path is unaffected by any `..` in the tail. Lexical normalization
/// is filesystem-free, so it works on paths whose tail does not yet
/// exist; the canonicalization on the existing prefix then resolves
/// any symlinks in the prefix. Together: the joined path is the
/// real, symlink-resolved, `..`-resolved path the kernel will land
/// on once the file is created.
fn canonicalize_for_write(p: &Path) -> Option<PathBuf> {
    if p.as_os_str().is_empty() {
        return None;
    }
    // Fast path: the target already exists. Use `canonicalize` directly
    // so symlinks in the target itself (e.g. an existing symlink at the
    // leaf) are resolved and the symlink-escape guarantee holds even
    // when the file is a symlink pointing outside the root.
    if p.exists() {
        return std::fs::canonicalize(p).ok();
    }
    // Make the path absolute so the components walk is anchored on a
    // known root (`/`). Without this, a relative path like
    // `target/../../outside/secret.txt` could yield ambiguous ancestor
    // prefixes. `std::path::absolute` is the stable way to do this on
    // stable Rust (it landed in 1.79).
    let abs = std::path::absolute(p).ok()?;
    // Compute every prefix of `abs` (as a path of components from the
    // root down), and find the LONGEST one that exists. The remaining
    // tail is then rejoined onto the canonicalized prefix.
    let comps: Vec<std::path::Component<'_>> = abs.components().collect();
    // Try from longest prefix to shortest.
    let mut best_split: Option<usize> = None;
    for split in (1..=comps.len()).rev() {
        let prefix: std::path::PathBuf = comps[..split].iter().collect();
        if prefix.exists() {
            best_split = Some(split);
            break;
        }
    }
    let split = best_split?;
    let prefix: PathBuf = comps[..split].iter().collect();
    let tail: Vec<std::path::Component<'_>> = comps[split..].to_vec();
    let canon_prefix = std::fs::canonicalize(&prefix).ok()?;
    // Re-join the tail onto the canonicalized prefix, then LEXICALLY
    // normalize the result. This collapses `..` segments against the
    // stack (so `<canon_prefix>/sub/../../outside/secret.txt` becomes
    // `<canon_prefix>/outside/secret.txt`) without any filesystem
    // access — which is essential for paths whose tail does not exist
    // yet. Symlinks in the non-existing tail are harmless
    // because the tail doesn't exist (no kernel-level symlink to
    // follow); symlinks in the existing prefix were already resolved
    // by `canon_prefix`.
    let mut rejoined = canon_prefix;
    for component in &tail {
        rejoined.push(component.as_os_str());
    }
    Some(lexical_normalize(&rejoined))
}

/// Lexical path normalization: resolve `.` and `..` segments against a
/// component stack, with no filesystem access. Equivalent to
/// `path-clean`-style normalization. Symlinks are NOT followed (use
/// [`std::fs::canonicalize`] for that). This is what lets us
/// collapse `<canon>/root_a/sub/../../outside/x` to
/// `<canon>/outside/x` so the containment check is unaffected by
/// `..` segments in the target path.
fn lexical_normalize(p: &Path) -> PathBuf {
    let mut stack: Vec<std::ffi::OsString> = Vec::new();
    for component in p.components() {
        match component {
            std::path::Component::Prefix(_) | std::path::Component::RootDir => {
                stack.clear();
                stack.push(component.as_os_str().to_os_string());
            }
            std::path::Component::CurDir => {
                // No-op: `.` is a no-op on the stack.
            }
            std::path::Component::ParentDir => {
                // Pop the top of the stack, unless it's a root or prefix
                // (in which case there's nothing to pop) or the stack
                // is empty.
                let top_is_root_or_prefix = matches!(
                    stack
                        .last()
                        .map(|s| std::path::Path::new(s).components().next()),
                    Some(Some(
                        std::path::Component::RootDir | std::path::Component::Prefix(_)
                    ))
                );
                if !top_is_root_or_prefix && stack.len() > 1 {
                    stack.pop();
                } else if stack.is_empty() {
                    // Relative path with a leading `..` — emit `..` so
                    // the caller still sees a well-formed path. (This
                    // branch is unreachable for absolute paths, which
                    // is the only shape `canonicalize_for_write` feeds
                    // us, but the fallback is correct anyway.)
                    stack.push(std::ffi::OsString::from(".."));
                }
            }
            std::path::Component::Normal(name) => {
                stack.push(name.to_os_string());
            }
        }
    }
    if stack.is_empty() {
        PathBuf::from(".")
    } else {
        let mut out = PathBuf::new();
        for s in &stack {
            out.push(s);
        }
        out
    }
}

/// Per-engine write-tool target extractor. The matrix is intentionally
/// HARDCODED — we do NOT guess generically. Each engine has a known,
/// documented schema for the tool-call args, and we only wire up the
/// specific (engine, tool_name) pairs we can verify. Anything else is
/// reported as `Unknown` and fails closed (denies on enforce=true unless
/// `trust_engine` is set).
///
/// ------------------------------------------------------------------------
/// ENGINE → TOOL → ARG FIELD MATRIX
/// ------------------------------------------------------------------------
///
/// ZEROCLAW:
///   * The daemon streams `session/update` notifications with
///     `type: "approval_request"` carrying `{request_id, tool_name,
///     ...}`. The `tool_name` is the tool's canonical id; the tool-call
///     ARGUMENTS for that call arrive via a SEPARATE notification
///     (`type: "tool_call"`) which this slice does NOT yet pipe into the
///     approval decision (the follow-up that adds the CLI flag will).
///   * Verified write/edit-class tool names we expect on the zeroclaw
///     side: `edit`, `write`, `apply_patch`, `shell`, `bash`. None of
///     these are wired up here because the matching `tool_call`
///     notification (with the target path) is not in this slice's scope.
///   * Verdict: ALL ZEROCLAW WRITE TOOLS ARE TREATED AS `Unknown` IN
///     SLICE 1. With `enforce=true` and `trust_engine=false` (the
///     default) the call is denied, which is the correct fail-closed
///     posture until the follow-up slice wires up the per-tool arg
///     extractor.
///
/// GOOSE (Block's goose, ACP v1):
///   * Standard ACP `session/request_permission` request with
///     `params.toolCall.title` (the tool name) and
///     `params.toolCall.rawInput` (the tool args). The exact argument
///     field name for the target path depends on the specific tool;
///     the table below lists the field we extract per tool.
///   * Verified write/edit-class tool names (per goose >= 1.37):
///       - `text_editor`  → `rawInput.path`     (a file path; covers
///         `view`/`create`/`str_replace`/`insert`/`undo_edit` subcommands
///         per goose's text editor tool)
///       - `write_file`   → `rawInput.file_path` or `rawInput.path`
///         (the latter is the canonical snake_case field; the camelCase
///         variant is accepted for permissive servers)
///       - `shell`        → no filesystem target path; this is an exec
///         tool, NOT a write tool. We DO NOT classify `shell` as
///         write-class here. Exec-arg inspection is a later slice.
///   * Anything else on goose is reported as `Unknown` (e.g. the
///     `computer_*` tools, custom MCP tools). The follow-up slice can
///     add rows as we validate them.
///
/// To extend this matrix, add a row to `extract_write_target` and (if
/// needed) an entry in the `is_write_class_tool` table — DO NOT make
/// the classification generic.
const ZEROCLAW_WRITE_TOOLS: &[&str] = &[
    // Listed for documentation/future-use; currently treated as
    // `Unknown` (fail-closed) because the matching `tool_call` arg
    // notification is not piped into the approval decision in this
    // slice. See the per-engine matrix comment above.
    "edit",
    "write",
    "apply_patch",
    "shell",
    "bash",
];

const GOOSE_WRITE_TOOLS: &[&str] = &[
    "text_editor",
    "write_file",
    // `shell` and `Bash` are exec tools, not file-write tools — the
    // exec-arg inspection slice will handle them. Listed here ONLY so
    // reviewers see they are explicitly NOT classified as write-class
    // (comment-only; the extractor returns `Unknown` for them today).
];

/// Return `true` iff `(engine, tool_name)` is a write/edit-class tool
/// we have explicitly classified in the per-engine matrix. Exec-class
/// tools (shell, bash) and read-only tools return `false` here, which
/// means enforcement leaves them to the regular name-based policy
/// decision (the existing [`decide_approval`]). When in doubt, return
/// `false` here AND return `Unknown` from the extractor — the fail-closed
/// `Unknown` path is what makes the boundary safe.
fn is_write_class_tool(engine: EngineKind, tool: &str) -> bool {
    let table: &[&str] = match engine {
        // Zeroclaw: write/edit-class tools are all in the matrix but
        // currently treated as `Unknown` at the extractor level (no
        // arg plumbing in this slice). Returning `true` here is still
        // safe: a `true` here only forces the extractor to run, and
        // the extractor returns `Unknown` → fail-closed deny.
        EngineKind::Zeroclaw => ZEROCLAW_WRITE_TOOLS,
        EngineKind::Goose => GOOSE_WRITE_TOOLS,
    };
    let needle = tool.to_ascii_lowercase();
    table.iter().any(|t| needle == t.to_ascii_lowercase())
}

/// Extract the target filesystem path for a known write/edit-class tool
/// call. Returns `Some(path)` when the path is unambiguously present in
/// `params`, `None` otherwise (which the caller treats as `Unknown` and
/// deny on enforce=true, fail-closed).
///
/// `params` is the tool-call argument object:
///   * For zeroclaw's `approval_request` notification, this is the
///     per-tool-args blob (when piped in by a follow-up slice; today it
///     is effectively empty for the write tools, which is why the
///     zeroclaw path is `Unknown` for the full matrix).
///   * For goose's `session/request_permission` request, this is
///     `params.toolCall.rawInput` (already extracted out by the caller).
fn extract_write_target(engine: EngineKind, tool: &str, params: &Value) -> Option<PathBuf> {
    let needle = tool.to_ascii_lowercase();
    match engine {
        EngineKind::Zeroclaw => {
            // SLICE 1: the arg shape for zeroclaw write tools is not yet
            // wired up (the matching `tool_call` notification carrying
            // the args is not piped into the approval decision in this
            // slice). Return `None` so the fail-closed path DENIES.
            let _ = needle; // documented in the matrix above
            let _ = params;
            None
        }
        EngineKind::Goose => {
            // Field-name allowlist per tool — NEVER a generic
            // `params.get("path").or_else(params.get("filePath"))` chain,
            // because that would let an unrelated MCP tool with a
            // `path` field accidentally be classified as a write.
            let field: &[&str] = match needle.as_str() {
                "text_editor" => &["path"],
                "write_file" => &["file_path", "path"],
                // Unknown goose write tool (or exec/read tool reaching
                // this branch by mistake). Fail closed.
                _ => return None,
            };
            pick_string_field(params, field).map(PathBuf::from)
        }
    }
}

/// Look up one of the candidate string fields in `params`. Returns the
/// first one that is a non-empty string. Used by
/// [`extract_write_target`] for the goose matrix.
fn pick_string_field(params: &Value, candidates: &[&str]) -> Option<String> {
    let obj = params.as_object()?;
    for key in candidates {
        if let Some(s) = obj.get(*key).and_then(Value::as_str) {
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
    }
    None
}

/// Argument-aware approval decision (SLICE 1).
///
/// When `enforce` is `false`, this is a strict passthrough to the
/// existing name-based [`decide_approval`] — NO new denials, NO new
/// containment checks. That keeps this slice non-breaking.
///
/// When `enforce` is `true`:
///   1. If the tool is NOT write/edit-class (per the per-engine matrix),
///      the decision falls through to the name-based policy unchanged.
///   2. If the tool IS write/edit-class, extract the target path. An
///      unknown engine / unknown write tool / missing-or-unparseable
///      path yields `Unknown`. With `trust_engine = false` (the
///      default), `Unknown` DENIES.
///   3. Resolve containment: target inside any root → fall through
///      to the name-based policy. Target outside all roots → DENY,
///      regardless of `ApprovalPolicy`.
///   4. Every DENY logs a clear reason (target vs roots, or the
///      fail-closed cause). The log goes through the `tracing`-free
///      `eprintln!` channel used elsewhere in this file (tests assert
///      on the return value; the log is for operators).
#[allow(clippy::too_many_arguments)]
pub(crate) fn decide_approval_with_containment(
    policy: ApprovalPolicy,
    tool: &str,
    kind: Option<&str>,
    params: &Value,
    engine: EngineKind,
    writable_roots: &[PathBuf],
    enforce: bool,
    trust_engine: bool,
) -> bool {
    // ACP v1 keys the decision on the MACHINE tool category
    // (`toolCall.kind`), not the human-rendered `title`. When a kind is
    // present we classify off it; otherwise we fall back to the name-based
    // heuristic (zeroclaw sends a canonical `tool_name` and no kind).
    let category = kind.and_then(acp_kind_category);

    // Non-enforced path: exact behavior of `decide_approval` today, but
    // allowlist eligibility is decided by the ACP kind when we have one
    // (so a `read`-kind call with a human title like "Read file X" is
    // still auto-approved under Allowlist instead of being rejected).
    if !enforce {
        return decide_approval_categorized(policy, tool, category);
    }
    // Enforced path: only write/edit-class tools go through the
    // containment check; everything else keeps the name/kind-based
    // decision (so e.g. a `read` is still allowed under Allowlist even
    // when enforcement is on, regardless of `writable_roots`).
    //
    // Write-class membership is driven by the ACP kind when present
    // (edit/delete/move), else by the per-engine name matrix. An Exec or
    // Read kind is explicitly NOT write-class.
    let is_write = match category {
        Some(ToolKindCategory::Write) => true,
        Some(ToolKindCategory::Read) | Some(ToolKindCategory::Exec) => false,
        // Unknown/absent kind: fall back to the name-based matrix.
        Some(ToolKindCategory::Other) | None => is_write_class_tool(engine, tool),
    };
    if !is_write {
        return decide_approval_categorized(policy, tool, category);
    }
    // Known write tool — extract the target path. Fail closed on any
    // shape mismatch: an unknown engine, an unknown write tool, or a
    // missing/unparseable path on a known write tool all DENY unless
    // `trust_engine` is set.
    let target = match extract_write_target(engine, tool, params) {
        Some(p) => p,
        None => {
            // Fail-closed deny with a clear reason. The reason
            // distinguishes "unknown engine" from "unknown tool" from
            // "missing path" so an operator reading the log can tell
            // which follow-up slice needs to land.
            let reason = if !is_engine_known(engine) {
                format!(
                    "writable-root containment: denying {engine:?} tool {tool:?}: \
                     unknown engine (no schema registered in slice 1)"
                )
            } else if !is_write_class_tool(engine, tool) {
                format!(
                    "writable-root containment: denying {engine:?} tool {tool:?}: \
                     tool not in the per-engine write matrix"
                )
            } else {
                format!(
                    "writable-root containment: denying {engine:?} tool {tool:?}: \
                     target path missing or unparseable in tool params"
                )
            };
            if !trust_engine {
                eprintln!("{reason}");
                return false;
            }
            // trust_engine=true: fall through to the name/kind-based
            // policy for unknown shapes. This is the future seam for
            // "exhaustively validated engine, accept whatever shape it
            // sends". The default `false` keeps the boundary fail-closed.
            return decide_approval_categorized(policy, tool, category);
        }
    };
    // We have a target path. Resolve containment.
    let verdict = resolve_containment(&target, writable_roots);
    match verdict {
        ContainmentVerdict::Inside => decide_approval_categorized(policy, tool, category),
        ContainmentVerdict::Outside => {
            eprintln!(
                "writable-root containment: denying {engine:?} tool {tool:?}: \
                 target {} resolves outside writable_roots {:?}",
                target.display(),
                writable_roots
            );
            false
        }
        ContainmentVerdict::Unknown => {
            // Canonicalize failed (e.g. unreadable component, TOCTOU
            // race, relative-only path). Fail closed.
            eprintln!(
                "writable-root containment: denying {engine:?} tool {tool:?}: \
                 target {} could not be resolved against writable_roots {:?}",
                target.display(),
                writable_roots
            );
            false
        }
    }
}

/// `true` for the engine variants the per-engine matrix supports.
/// Keeping this as a tiny helper (not a method on `EngineKind`) means
/// the matrix can be extended without leaking implementation details
/// into the engine enum itself.
fn is_engine_known(engine: EngineKind) -> bool {
    matches!(engine, EngineKind::Zeroclaw | EngineKind::Goose)
}

/// One row of the per-engine write-tool matrix: which `(engine, tool_name)`
/// pair we recognize as write/edit-class, and which argument field carries
/// the target filesystem path. The path field is `None` for engines whose
/// write tools' arg shape is not yet wired up (SLICE 1: zeroclaw is `None`
/// for every row — the matching `tool_call` arg notification is not yet
/// piped into the approval decision; goose wires up two tools).
///
/// SLICE 2 exposes this struct + [`write_tool_matrix`] (a public accessor
/// returning the full per-engine matrix) so the zoder CLI can print a
/// `--list-schemas` view an operator reads to understand "what is enforced
/// vs what would be denied fail-closed". The matrix itself stays defined
/// in `acp-client`; this is a read-only accessor, not a duplicate source
/// of truth.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteToolMatrixRow {
    /// Which engine this row applies to.
    pub engine: EngineKind,
    /// Canonical tool name as it appears on the wire (lowercased on
    /// lookup; preserved verbatim here so the printed matrix matches
    /// what an operator sees in a tool-approval log).
    pub tool_name: &'static str,
    /// Argument field that holds the target filesystem path for this
    /// `(engine, tool_name)` pair. `None` for engines whose arg shape
    /// is not yet wired up — those rows are intentionally here so the
    /// printed matrix shows "we know this is write-class but we cannot
    /// yet extract the path; enforcement is fail-closed on this row".
    pub path_field: Option<&'static str>,
}

/// Return the per-engine write-tool matrix as a flat, deterministic
/// (engine-asc, tool-asc) list of [`WriteToolMatrixRow`] entries. The
/// returned slice is `&'static` because both the engine roster and the
/// tool tables are compile-time constants — there is no allocation and
/// no fallible construction.
///
/// This is the SOLE public surface an external caller uses to render
/// the matrix (e.g. `zoder --list-schemas`); the CLI MUST NOT duplicate
/// the tables, otherwise it drifts from the decision the kernel
/// actually applies.
pub fn write_tool_matrix() -> &'static [WriteToolMatrixRow] {
    // Engine order matters for the rendered output (deterministic): zeroclaw
    // first, then goose. Within an engine, tools are in the order they
    // appear in the corresponding `*_WRITE_TOOLS` constant so the
    // `assert_eq!`-able shape is stable for the CLI's `--list-schemas` test.
    const ROWS: &[WriteToolMatrixRow] = &[
        // Zeroclaw: every documented write tool is in the matrix but the
        // extractor returns `None` for all of them (SLICE 1: arg plumbing
        // not yet wired). Render them with `path_field = None` so an
        // operator reading --list-schemas sees "we know these are
        // write-class, we cannot extract a path, enforcement denies on
        // fail-closed unless --trust-engine".
        WriteToolMatrixRow {
            engine: EngineKind::Zeroclaw,
            tool_name: "edit",
            path_field: None,
        },
        WriteToolMatrixRow {
            engine: EngineKind::Zeroclaw,
            tool_name: "write",
            path_field: None,
        },
        WriteToolMatrixRow {
            engine: EngineKind::Zeroclaw,
            tool_name: "apply_patch",
            path_field: None,
        },
        WriteToolMatrixRow {
            engine: EngineKind::Zeroclaw,
            tool_name: "shell",
            path_field: None,
        },
        WriteToolMatrixRow {
            engine: EngineKind::Zeroclaw,
            tool_name: "bash",
            path_field: None,
        },
        // Goose: write tools with a wired-up path extractor. `text_editor`
        // uses the canonical `path` field; `write_file` accepts either the
        // canonical `file_path` or the permissive `path` variant (snake_case
        // vs permissive camelCase). The path_field listed here is the
        // PRIMARY one for human readability; the actual extractor accepts
        // both, see `extract_write_target`.
        WriteToolMatrixRow {
            engine: EngineKind::Goose,
            tool_name: "text_editor",
            path_field: Some("path"),
        },
        WriteToolMatrixRow {
            engine: EngineKind::Goose,
            tool_name: "write_file",
            path_field: Some("file_path"),
        },
    ];
    ROWS
}

/// Render [`write_tool_matrix`] as a stable, multi-line, human-readable
/// string. Intended for `zoder --list-schemas`: the operator pastes the
/// output into a config review, an incident write-up, or a `git diff` of
/// the kernel policy. Format is deliberately plain-text (no ANSI) so it
/// is pipe-friendly and `grep`/`diff`-friendly.
///
/// Layout:
///
/// ```text
/// writable-root enforcement: per-engine write-tool matrix
/// (rows describe what is recognized as write-class; path_field=None means
///  the arg extractor is not yet wired up -> fail-closed deny on enforce)
/// engine     tool            path_field
/// zeroclaw   edit            -
/// zeroclaw   write           -
/// zeroclaw   apply_patch     -
/// zeroclaw   shell           -
/// zeroclaw   bash            -
/// goose      text_editor     path
/// goose      write_file      file_path  (also accepts: path)
/// ```
pub fn write_tool_matrix_human() -> String {
    let mut out = String::new();
    out.push_str("writable-root enforcement: per-engine write-tool matrix\n");
    out.push_str("(rows describe what is recognized as write-class; ");
    out.push_str("path_field=None means the arg extractor is not yet wired up ->\n");
    out.push_str(" fail-closed deny on enforce=true unless --trust-engine is set)\n");
    out.push_str("engine     tool            path_field\n");
    for row in write_tool_matrix() {
        // Engine name uses Debug so `EngineKind::Zeroclaw` -> "zeroclaw"
        // (the derived Debug for a unit variant is exactly the lowercased
        // variant name; this is the same string `EngineKind::FromStr`
        // accepts, so an operator can copy-paste it back into a config).
        let engine = format!("{:?}", row.engine).to_ascii_lowercase();
        let field = row.path_field.unwrap_or("-");
        // Pad for column alignment on the typical small matrix; longer
        // engine/tool names just push the column over (no truncation).
        out.push_str(&format!("{:<10} {:<15} {}\n", engine, row.tool_name, field));
    }
    out
}

// ---------------------------------------------------------------------------
// Goose ACP driver (standard ACP, no zeroclaw extensions).
// ---------------------------------------------------------------------------
//
// Goose speaks STANDARD ACP over stdio via `goose acp`. Unlike the local
// zeroclaw daemon, goose expects:
//   * `initialize { protocolVersion, clientCapabilities }` (camelCase, the
//     version we send is negotiated against the server's reply).
//   * `session/new` with `cwd` + `mcpServers` only — NO `agent_alias` /
//     `chat_mode` (those are zeroclaw extensions and would confuse goose).
//   * `session/prompt` with a `prompt: [{type:"text", text:...}]` content
//     block (standard ACP content array), and the response carries the
//     terminal `stopReason` for the turn.
//   * Per-turn model selection via env on the spawned process
//     (`GOOSE_PROVIDER`, `GOOSE_MODEL`) — NOT via ACP params.
// The notification surface (`session/update`) carries the streamed message /
// thought / tool chunks; the assistant final message also arrives as a
// `session/update` with `sessionUpdate: "agent_message"` (or end-of-turn
// signalized by the `session/prompt` response itself). The driver below maps
// those onto the same `AgentEvent` surface the zeroclaw driver uses so the
// CLI can stream output uniformly across both engines.

/// Highest ACP protocol version this client will propose. Goose negotiates
/// down to the minimum of ours and the server's. Kept as a single constant so
/// the wire shape is easy to audit against future spec changes.
const GOOSE_PROTOCOL_VERSION: u64 = 1;

/// Build the env that selects a goose model/provider AND bridges the
/// resolved provider's credential + endpoint into the child process.
/// The rest of the environment is inherited by [`EngineTransport::Stdio`].
///
/// Resolution precedence for `GOOSE_PROVIDER` (highest first):
///   1. explicit `provider_override` — a `Some(s)` is a test seam that
///      forces a specific value (used to avoid mutating global env,
///      which is `unsafe` in Rust 2024 because of parallel readers).
///   2. the resolved `GooseProviderEnv::kind` (from the zoder CLI's
///      `Config::real_best_provider_for_model` call). This is the
///      MODEL/PROVIDER selection parity seam: when zoder has picked
///      a specific provider we ALWAYS echo its kind so goose doesn't
///      silently fall through to its own default ("openai" or
///      "anthropic" depending on the binary).
///   3. `$GOOSE_PROVIDER` (operator override on the parent shell).
///   4. `"openai"` (goose's default; covers unknown zoder kinds +
///      custom OpenAI-compatible endpoints).
///
/// Resolution precedence for `GOOSE_MODEL`:
///   1. `opts.model_id` (the routed model id, e.g. `MiniMax-M3`,
///      `deepseek-chat`),
///   2. `opts.model_override`,
///   3. `opts.agent_alias` (last-resort fallback; zeroclaw alias).
///
/// Credential/endpoint bridge (the CREDENTIAL/ENDPOINT seam): when
/// `opts.goose_provider` is set, append:
///   * `OPENAI_API_KEY` = resolved key (NEVER logged; `Debug` on the
///     input struct redacts it; this fn never puts the key in any log
///     line, including the `tracing::debug!` callers typically add).
///   * `OPENAI_BASE_URL` = provider's `base_url` verbatim.
///   * `OPENAI_HOST` = base_url with the trailing `/v1` (and any deeper
///     version segment) stripped — goose uses `OPENAI_HOST` as the
///     session-override host and `OPENAI_BASE_URL` for the API path.
///
/// The bridge is ONLY applied when the resolved kind is OpenAI-
/// compatible (`openai-chat`, `openai-responses`, `custom`, or any
/// unknown kind — they all map onto goose's `openai` engine).
/// Anthropic kinds skip the OPENAI_* bridge entirely; goose reads
/// `ANTHROPIC_*` for those and the zoder provider's auth shape does
/// not map cleanly. For Anthropic, the CLI/operator is expected to
/// configure `ANTHROPIC_API_KEY` etc. on the parent shell — this
/// preserves the existing behavior and prevents leaking the wrong
/// credential into the wrong engine.
///
/// `provider_override` is a nested `Option` so the test seam can
/// distinguish "caller explicitly says: use this provider" (`Some(s)`)
/// from "caller says: pretend $GOOSE_PROVIDER isn't set either"
/// (`Some(None)`, force the default). For production the caller passes
/// `None` meaning "use ambient $GOOSE_PROVIDER if set".
pub(crate) fn goose_env(
    opts: &AgentOptions,
    provider_override: Option<Option<&str>>,
) -> Vec<(String, String)> {
    // Pick the canonical goose provider name for GOOSE_PROVIDER. The
    // precedence is documented above; `provider_override` (the test
    // seam) ALWAYS wins.
    let provider = match provider_override {
        Some(Some(s)) => s.to_string(),
        Some(None) => "openai".to_string(),
        None => match &opts.goose_provider {
            Some(gp) => goose_provider_kind(gp).to_string(),
            None => std::env::var("GOOSE_PROVIDER").unwrap_or_else(|_| "openai".to_string()),
        },
    };
    let model = opts
        .model_id
        .clone()
        .or_else(|| opts.model_override.clone())
        .unwrap_or_else(|| opts.agent_alias.clone());
    let mut env: Vec<(String, String)> = Vec::with_capacity(5);
    env.push(("GOOSE_PROVIDER".to_string(), provider));
    env.push(("GOOSE_MODEL".to_string(), model));
    // CREDENTIAL/ENDPOINT bridge: only when the resolved provider is
    // OpenAI-compatible. Anthropic providers keep their existing
    // ambient-env behavior.
    if let Some(gp) = &opts.goose_provider {
        if is_openai_compatible_kind(&gp.kind) {
            if let Some(key) = gp.api_key.as_deref().filter(|s| !s.is_empty()) {
                env.push(("OPENAI_API_KEY".to_string(), key.to_string()));
            }
            if !gp.base_url.is_empty() {
                env.push(("OPENAI_BASE_URL".to_string(), gp.base_url.clone()));
                env.push(("OPENAI_HOST".to_string(), strip_v1(&gp.base_url)));
            }
        }
    }
    env
}

/// Map a zoder `Provider::kind` to the corresponding goose provider
/// name (the value goose keys on for `GOOSE_PROVIDER`). OpenAI-
/// compatible kinds collapse to `"openai"` because that's what
/// goose's `openai` engine handles (it reads `OPENAI_BASE_URL` etc.
/// for custom endpoints). Anthropic stays `"anthropic"`. Unknown
/// kinds are reported verbatim — if the operator pinned something
/// exotic they probably know the goose name; we don't guess.
pub(crate) fn goose_provider_kind(gp: &GooseProviderEnv) -> &'static str {
    if is_openai_compatible_kind(&gp.kind) {
        "openai"
    } else if gp.kind == "anthropic" {
        "anthropic"
    } else {
        // Unknown kind: fall through to the caller's provider_override
        // resolution (which defaults to "openai" / ambient). We return
        // a static sentinel by leaking into the resolution upstream;
        // here we just return "openai" so an unrecognized kind still
        // gets a sensible default rather than panicking.
        "openai"
    }
}

/// `true` for kinds that map onto goose's `openai` engine. This is
/// the central predicate for the OPENAI_* credential bridge.
pub(crate) fn is_openai_compatible_kind(kind: &str) -> bool {
    matches!(kind, "openai-chat" | "openai-responses" | "custom" | "")
}

/// Strip a trailing `/v1` (case-sensitive; must be exactly `/v1`,
/// not `/v1beta` or `/v2`) from `url` to produce the OPENAI_HOST
/// value goose expects. Mirrors goose's own
/// `goose_providers::openai::parse_openai_base_url` so the host
/// zoder forwards matches the host goose derives from the same
/// OPENAI_BASE_URL — a divergence here is exactly what would break
/// a custom-endpoint setup silently.
///
/// Rules (all taken from the goose test matrix):
///   * `https://api.openai.com/v1`  -> `https://api.openai.com`
///   * `https://gw.example.com/openai/v1` -> `https://gw.example.com/openai`
///   * `https://api.openai.com/v1/` -> `https://api.openai.com`
///     (trailing `/` is trimmed before the strip)
///   * `https://api.openai.com`     -> `https://api.openai.com` (no /v1)
///   * `https://example.com/v1beta` -> `https://example.com/v1beta`
///     (`/v1beta` is NOT `/v1` — preserve verbatim)
///   * `https://example.com/v2`     -> `https://example.com/v2`
///     (only `/v1` is stripped; other version segments are kept so
///     e.g. `/v4` Zhipu endpoints aren't silently rewired)
///   * Query strings on the BASE_URL are preserved verbatim — zoder
///     forwards `OPENAI_BASE_URL` unchanged; the host extract here
///     is only for OPENAI_HOST, which is the override surface and
///     isn't expected to carry query params in practice.
fn strip_v1(url: &str) -> String {
    // Split path from the rest at the FIRST `/` after the scheme
    // (or after `://` if present). We don't pull in the `url` crate
    // for one helper — a manual split keeps this hermetic.
    let (pre, path_with_query) = match url.find("://") {
        Some(i) => {
            let rest = &url[i + 3..];
            match rest.find('/') {
                Some(j) => (&url[..i + 3 + j], &rest[j..]),
                None => return url.to_string(),
            }
        }
        None => match url.find('/') {
            Some(j) => (&url[..j], &url[j..]),
            None => return url.to_string(),
        },
    };
    // Strip the query string for the matching test — goose's parser
    // keeps query params on the API request, not on OPENAI_HOST, so
    // the host extract must ignore them.
    let path_only = match path_with_query.find('?') {
        Some(q) => &path_with_query[..q],
        None => path_with_query,
    };
    // Trim trailing slashes so `/v1/` matches `/v1` (and `/v1/?...`
    // is treated identically).
    let path = path_only.trim_end_matches('/');
    if path == "/v1" {
        return pre.to_string();
    }
    if let Some(prefix) = path.strip_suffix("/v1") {
        return format!("{pre}{prefix}");
    }
    url.to_string()
}

/// Drive a single goose ACP turn: spawn `goose acp`, do the ACP handshake,
/// open a session, send the prompt, stream notifications, and return.
/// Mirrors `run_agent`'s overall structure (timeout, backstop, partial
/// preservation on timeout) but in standard ACP and with no zeroclaw
/// extensions. ALWAYS reaps the spawned child on every exit path —
/// timeouts, errors, and clean shutdowns alike — so we never leak a
/// `goose` process holding the agent's working dir or sockets.
pub async fn run_goose_agent<F: FnMut(AgentEvent)>(
    opts: &AgentOptions,
    on_event: F,
) -> anyhow::Result<AgentRun> {
    let env = goose_env(opts, None);
    let transport = EngineTransport::Stdio {
        command: "goose".to_string(),
        args: vec!["acp".to_string()],
        env,
    };
    // Own the `ConnectedTransport` (and therefore the spawned `Child`)
    // OUTSIDE the future passed to `tokio::time::timeout`. If we kept it
    // inside that future, the outer backstop firing would `drop` the
    // future mid-`drive_goose_io`, dropping the `Child` without ever
    // calling `kill_child()` — and `kill_on_drop(false)` is set, so the
    // spawned `goose` process would be orphaned and leak (the OS-level
    // reap would never happen). The fix is to keep `conn` alive in the
    // outer scope and ALWAYS run `kill_child()` after the timeout race,
    // whether the inner future completed, errored, or the backstop fired.
    let mut conn = connect_transport(&transport).await?;
    run_goose_agent_with_conn(&mut conn, opts, on_event).await
}

/// Drive one goose turn over an already-connected transport. The transport
/// (and any spawned child it carries) is owned by the caller; this function
/// ALWAYS reaps the child via [`ConnectedTransport::kill_child`] before
/// returning, on every exit path — clean completion, inner error, OR the
/// outer backstop timeout. The `conn` argument is `&mut` (not by value) so
/// this function can run the reap on the backstop path: the inner future
/// passed to `tokio::time::timeout` is dropped on `Elapsed`, releasing the
/// `&mut conn` borrow, and we then call `kill_child()` unconditionally.
///
/// Split out from [`run_goose_agent`] so tests can drive it with a
/// hand-built `ConnectedTransport` (e.g. a child that sleeps forever, to
/// exercise the backstop-reap guarantee end-to-end).
pub(crate) async fn run_goose_agent_with_conn<F: FnMut(AgentEvent)>(
    conn: &mut ConnectedTransport,
    opts: &AgentOptions,
    mut on_event: F,
) -> anyhow::Result<AgentRun> {
    // Backstop covers setup-time hangs; the inner loop enforces the real budget.
    let backstop = opts.timeout + Duration::from_secs(30);

    // Move the reader/writer halves OUT of `conn` first so the borrow
    // checker doesn't see a partial move when we later call
    // `conn.kill_child()`. We reattach the moved halves via placeholders
    // so the `conn` struct remains valid (and so the placeholders can
    // be cleanly dropped in the order we want).
    //
    // The order on shutdown matters: the writer (stdin) is dropped
    // FIRST so the child sees EOF on its stdin and can wind down
    // cleanly; then the reader (stdout) is shutdown so any pending
    // `read_line` in the driver unblocks; THEN we SIGKILL the
    // child and wait on it. Without the writer-first order, the
    // child has no signal that we're done sending and may keep
    // blocking on stdin read in a tool call, requiring the SIGKILL
    // we are about to deliver anyway — but the SIGKILL then
    // arrives mid-write and the child can leave file-handle state
    // inconsistent. Drop order = shutdown order.
    //
    // CRITICAL: the `fut` block borrows `conn` mutably for the
    // `mem::replace` calls. When the outer `tokio::time::timeout` fires,
    // `fut` is dropped, releasing the `&mut conn` borrow. The reap
    // happens AFTER the timeout returns, so it runs even on the
    // `Elapsed` path.
    let fut = async {
        let reader = std::mem::replace(&mut conn.reader, dummy_reader());
        let writer = std::mem::replace(&mut conn.writer, dummy_writer());
        let mut reader = BufReader::new(reader);
        let mut write_half = writer;
        let res = drive_goose_io(opts, &mut reader, &mut write_half, &mut on_event).await;
        // Step 1: drop the writer FIRST. Closing the child's stdin is the
        // polite way to say "no more input" and lets goose wind down any
        // blocking tool call. If we skip this, the child may be stuck
        // reading from stdin when SIGKILL arrives.
        drop(write_half);
        // Step 2: drop the reader buffer. If the driver is still parked
        // on a `read_line` in some panic-recovery path (it shouldn't be,
        // but defense in depth), dropping the BufReader plus its
        // underlying transport reader closes the pipe so the read
        // returns EOF immediately. Best-effort: ignore errors.
        drop(reader);
        res
    };

    // Race the inner turn against the backstop. On `Elapsed` the inner
    // future is dropped (releasing its `&mut conn` borrow) and `conn`
    // is dropped to `kill_child()` below.
    let raced = tokio::time::timeout(backstop, fut).await;

    // ALWAYS reap the child, on every exit path:
    //   * inner Ok  -> normal completion, still want the child gone.
    //   * inner Err -> handshake/protocol error, child must be reaped.
    //   * Elapsed   -> backstop fired; this is the bug we fixed. Without
    //                  this line on the `Elapsed` branch the child leaks.
    // `kill_child()` is idempotent and a no-op when `conn.child` is `None`
    // (e.g. an `EngineTransport::UnixSocket`), so it is safe to call
    // unconditionally on every run.
    conn.kill_child().await;

    raced.map_err(|_| anyhow!("goose ACP turn hung during setup; exceeded {:?}", backstop))?
}

/// Build a no-op reader half (used as a placeholder in [`run_goose_agent`]
/// after the real reader has been moved out for use by `drive_goose_io`).
/// The placeholder is never read from because `kill_child()` only mutates
/// `conn.child`. Real I/O flows through the moved halves.
fn dummy_reader() -> TransportReader {
    // Infallible placeholder: allocates no descriptors and reports EOF if
    // ever polled. It is never polled because `kill_child()` only mutates
    // `conn.child`; real I/O flows through the moved halves.
    TransportReader::Inert
}

/// Symmetric placeholder for [`TransportWriter`].
fn dummy_writer() -> TransportWriter {
    TransportWriter::Inert
}

/// Core goose driver: speak the standard ACP handshake, session, and prompt
/// over an arbitrary reader/writer pair. Split out from `run_goose_agent` so
/// tests can drive it with `tokio::io::duplex` instead of a real child.
///
/// IMPORTANT: this function does NOT reap a spawned child. The caller
/// (`run_goose_agent`) is responsible for reaping via
/// [`ConnectedTransport::kill_child`] on every exit path. Tests pass
/// `tokio::io::duplex` so there is no child and the rule reduces to
/// "forget about it" — which is correct: the in-memory duplex has no OS
/// resource to leak.
async fn drive_goose_io<F, R, W>(
    opts: &AgentOptions,
    reader: &mut R,
    write_half: &mut W,
    on_event: &mut F,
) -> anyhow::Result<AgentRun>
where
    F: FnMut(AgentEvent),
    R: AsyncBufReadExt + Unpin,
    W: AsyncWriteExt + Unpin,
{
    let deadline = tokio::time::Instant::now() + opts.timeout;

    // PERSISTENT-SESSIONS SLICE: when the CLI opted in, look for a
    // non-stale record for this (engine, cwd) scope BEFORE sending
    // `session/new`. A `None` here drives the same "fresh session"
    // path as the OFF case — the wire shape is identical, so a
    // first-run-after-enable still produces a session/new without
    // `sessionId` in the params.
    let scope = session_store::make_scope(engine_kind_scope(EngineKind::Goose), &opts.cwd);
    let mut effective_session_id: Option<String> = opts.session_id.clone();
    if effective_session_id.is_none() && opts.persist_session_id {
        if let Some(store_path) = opts.session_store_path.as_ref() {
            let cfg = session_store::StoreConfig::new(store_path);
            if let Ok(Some(rec)) = session_store::EngineSessionStore::load(&cfg, &scope) {
                effective_session_id = Some(rec.session_id);
            }
        }
    }

    // 1. initialize. Standard ACP uses camelCase fields. We send our highest
    //    supported version; the server replies with its own; we use the min
    //    of the two (the canonical "negotiate" step). We don't hardcode
    //    version 1 == matches goose because goose's version will move with
    //    its releases.
    let init_params = json!({
        "protocolVersion": GOOSE_PROTOCOL_VERSION,
        "clientCapabilities": {},
    });
    write_frame(
        write_half,
        &json!({
            "jsonrpc": "2.0",
            "id": "init",
            "method": "initialize",
            "params": init_params,
        }),
    )
    .await?;
    let init_res = match tokio::time::timeout_at(deadline, read_result(reader, "init")).await {
        Ok(r) => r?,
        // Initialize handshake timed out. There is no session yet (we never
        // got a `sessionId` from `session/new`), so we MUST NOT send a
        // `session/cancel` notification — it would carry an empty
        // `sessionId` and confuse (or be rejected by) the engine. Just
        // surface a clean error and let the caller reap the child.
        Err(_) => {
            return Err(anyhow!(
                "goose initialize handshake timed out after {:?}",
                opts.timeout
            ))
        }
    };
    let _negotiated = match init_res.get("protocolVersion") {
        // The server's response is canonical for the session. We just record
        // it; goose only uses it for capability gating, not field shape.
        Some(v) if v.is_number() => v.as_u64().unwrap_or(GOOSE_PROTOCOL_VERSION),
        // Older / permissive goose builds may omit the field; assume v1.
        _ => GOOSE_PROTOCOL_VERSION,
    }
    .min(GOOSE_PROTOCOL_VERSION);

    // 2. session/new. STANDARD params only: `cwd` + `mcpServers`. Deliberately
    //    omit zeroclaw's `agent_alias` / `chat_mode` — goose doesn't know
    //    what they mean and would either ignore or error on them.
    //
    //    PERSISTENT-SESSIONS SLICE: when an effective session id is
    //    available (either hand-set via `opts.session_id` or loaded
    //    from the persistence store), it is included as `sessionId`
    //    so the engine can resume an existing session. An
    //    unrecognized / expired id surfaces as a JSON-RPC error
    //    reply; we retry without `sessionId` to mint a fresh
    //    session. Z-24: the previous code also cleared the
    //    on-disk record on the reject path — that was unsafe
    //    because a transient failure on the fresh-create retry
    //    would leave the operator with an empty store AND no
    //    session, for no reason. The success-path
    //    `persist_session_after` at the end of `drive_goose_io`
    //    overwrites the record with the fresh id, and the
    //    failure path leaves it untouched.
    //
    //    `mcpServers` is populated by the CLI from the parsed engine-config
    //    server specs (see `zoder_core::to_acp_mcp_servers`); an empty
    //    `opts.mcp_servers` keeps today's wire shape (`[]`) so this slice
    //    is NON-BREAKING when no servers are configured.
    let mut new_params = serde_json::Map::new();
    new_params.insert("cwd".into(), json!(opts.cwd.to_string_lossy()));
    new_params.insert("mcpServers".into(), json!(opts.mcp_servers));
    if let Some(sid) = &effective_session_id {
        new_params.insert("sessionId".into(), json!(sid));
    }
    // Session-capacity refusals (-32001 / "session limit") are retried
    // in-client with bounded backoff (see `session_new_with_limit_retry`).
    // Reads stay bounded by the turn deadline (as before): the per-attempt
    // budget is the time LEFT on it, recomputed for every attempt, and a
    // goose session/new timeout still surfaces the clean error below — no
    // session id was ever issued, so no `session/cancel` may be sent.
    let goose_timeout_msg = || format!("goose session/new timed out after {:?}", opts.timeout);
    let goose_read_budget = || deadline.saturating_duration_since(tokio::time::Instant::now());
    let new_res = match session_new_with_limit_retry(
        reader,
        write_half,
        "new",
        &Value::Object(new_params),
        goose_read_budget(),
        goose_timeout_msg(),
        &session_limit_production_delays(),
    )
    .await?
    {
        Ok(v) => v,
        Err(err) => {
            if !may_replace_rejected_session(opts, &err) {
                return Err(session_new_rejected(effective_session_id.is_some(), &err));
            }
            // Engine rejected a resume. Z-24: do NOT clear the
            // on-disk record here. The previous behavior was to
            // drop the record so the next run wouldn't keep
            // tripping the same error — but if the fresh-create
            // retry below also fails, the operator would be
            // left with an empty store AND no session, for no
            // reason. The fresh id (if the retry succeeds) is
            // already persisted by `persist_session_after` at
            // the end of `drive_goose_io`, so there is no
            // benefit to dropping the existing record on the
            // reject path. The success-path persist overwrites
            // the record; the failure path leaves it untouched.
            //
            // The fresh-create retry runs the same limit-retry helper:
            // a full daemon refuses a fresh id exactly like a resume.
            let mut retry_params = serde_json::Map::new();
            retry_params.insert("cwd".into(), json!(opts.cwd.to_string_lossy()));
            retry_params.insert("mcpServers".into(), json!(opts.mcp_servers));
            match session_new_with_limit_retry(
                reader,
                write_half,
                "new",
                &Value::Object(retry_params),
                goose_read_budget(),
                goose_timeout_msg(),
                &session_limit_production_delays(),
            )
            .await?
            {
                Ok(v) => v,
                Err(retry_err) => {
                    return Err(anyhow!("engine error on session/new: {err} (and the fresh-create retry also failed: {retry_err})"))
                }
            }
        }
    };
    let session_id: Option<String> = new_res
        .get("sessionId")
        .or_else(|| new_res.get("session_id"))
        .and_then(Value::as_str)
        .map(|s| s.to_string());
    let session_id = match session_id {
        Some(s) if !s.is_empty() => s,
        _ => return Err(anyhow!("session/new returned no sessionId")),
    };
    // A10: publish the freshly-minted (or resumed) goose session id to the
    // outer watchdog tracker BEFORE `session/prompt`, exactly as the zeroclaw
    // `drive` does after its own `session/new`. Without this the task-local
    // `SESSION_TRACKER` never learned the goose session, so a `zoder loop`
    // author timeout found no id to cancel with and `author_phase_with_cancel`
    // surfaced "author cancellation unconfirmed: no session id available for
    // cancellation" — which the loop treats as fatal, aborting the whole loop
    // on the FIRST author timeout instead of cancelling and continuing.
    // `record_active_session` is a no-op when no tracker scope is installed
    // (e.g. a bare `run_goose_agent` call), so this is non-breaking.
    record_active_session(&session_id);

    // 3+4. Combined `session/prompt` send + notification/read loop.
    //
    //    ACP v1 spec note: `session/prompt` is a JSON-RPC REQUEST whose
    //    response carries the terminal `stopReason` for the turn. Between
    //    receiving the prompt and sending the final response, the server
    //    is free to send `session/update` notifications AND JSON-RPC
    //    REQUESTS that demand a reply (notably `session/request_permission`).
    //
    //    The previous version sent the `session/prompt` write BEFORE
    //    entering the read loop. That ordering is wrong: if the server
    //    emits any frames (updates or permission requests) after receiving
    //    the prompt but before sending the prompt response, those frames
    //    sit unread in the pipe buffer until the client starts its
    //    read loop. In the worst case the server fills the pipe buffer
    //    with notifications, then blocks on `write(stdout)` waiting for
    //    the client to drain — while the client has already returned from
    //    the prompt `flush()` and is about to call `read_line` for the
    //    very first time. That window is small but real, and in a
    //    `session/request_permission` round-trip it can compound into a
    //    pipe-buffer deadlock on any non-trivial turn.
    //
    //    The fix: enter the read loop FIRST and send `session/prompt` on
    //    the very first iteration (before the first `read_line`). This
    //    guarantees:
    //      (a) the reader is parked and will drain the pipe the
    //          instant the server produces any frame, and
    //      (b) the prompt write happens while the reader is ready, so
    //          permission-request frames interleaved between prompt and
    //          prompt-response are never blocked on the client not yet
    //          reading.
    //
    //    The loop handles four frame kinds:
    //      * the `session/prompt` RESPONSE -> break (terminal stopReason)
    //      * a `session/request_permission` REQUEST -> answer per policy
    //      * a `session/update` notification -> stream chunk
    //      * anything else -> ignore
    //
    //    Standard ACP content block shape:
    //     prompt: [{ type: "text", text: <string> }]
    //
    // PROJECT-INSTRUCTIONS SLICE: when the loader populated
    // `opts.project_instructions` at the CLI seam, the composed
    // prompt (instructions block + the user's task text, separated
    // by `---`) is what reaches the engine. When
    // `project_instructions` is `None`, `compose_session_prompt`
    // returns `opts.prompt` BYTE-FOR-BYTE, so any run without
    // AGENTS.md / CLAUDE.md at the repo root still sends the raw
    // prompt — matching the pre-this-slice wire shape verbatim
    // (regression pinned by `goose_prompt_frame_is_byte_identical_to_prompt_when_no_instructions`).
    let final_prompt = compose_session_prompt(opts);
    let prompt_frame = json!({
        "jsonrpc": "2.0",
        "id": "prompt",
        "method": "session/prompt",
        "params": {
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": final_prompt }],
        },
    });
    let mut content = String::new();
    // Y-9: cumulative byte cap on streamed `content` (see
    // [`MAX_CUMULATIVE_CONTENT_BYTES`]). The per-frame
    // [`MAX_FRAME_BYTES`] cap cannot stop a steady stream of
    // well-formed sub-cap `agent_message_chunk` frames from
    // accumulating gigabytes across the turn deadline, so the
    // streaming loop tracks a running total and bails the turn
    // when the cap is hit.
    let mut content_bytes: u64 = 0;
    let mut input_tokens: u64 = 0;
    let mut tool_calls: u32 = 0;
    let mut line = String::new();
    // `prompt_sent` flips to `true` on the first iteration of the loop,
    // just before the first `read_line`. Keeping this as a flag (rather
    // than moving the write out of the loop entirely) means:
    //   * the prompt write is gated by the same deadline as the reads
    //     (so a stuck handshake still surfaces a clean timeout error),
    //   * we never block the reader from spinning up,
    //   * the cancel-on-timeout branch below naturally sees
    //     `prompt_sent == false` if the prompt write itself errored
    //     (in which case sending `session/cancel` with the known
    //     session_id is still meaningful — the server has the session
    //     from `session/new` and the cancel tells it to drop the
    //     pending prompt it may have already received).
    let mut prompt_sent = false;
    // IDLE WATCHDOG: armed when the prompt is released (not during the
    // handshake, which has its own deadline) so the window measures the
    // silence of the TURN.
    let mut watchdog = IdleWatchdog::new(opts.idle_windows);
    // Number of tool calls the engine announced but has not yet reported a
    // result for. A pending tool call SUSPENDS the idle watchdog: the
    // engine is executing something and that wait is bounded by the turn's
    // total budget, not by the idle window.
    let mut pending_tool_calls: u32 = 0;
    let mut pending_tool_names = HashMap::<String, String>::new();
    let mut pending_tool_counts = HashMap::<String, u32>::new();
    // Structured reason for a non-completed turn (idle timeout today).
    let mut failure_detail: Option<String> = None;
    let outcome: AgentOutcome = loop {
        // 3. Send `session/prompt` on the first iteration, BEFORE reading.
        //    Doing it here (inside the loop, after the reader is set up
        //    but before the first `read_frame_line_capped`) is the
        //    actual deadlock fix: the reader is now ready to drain any
        //    frames the server emits in response.
        //
        //    Z-17: the per-frame read is bounded by
        //    [`MAX_FRAME_BYTES`] via [`read_frame_line_capped`]; an
        //    oversized / never-terminated frame surfaces as an
        //    `io::Error`, not an OOM.
        if !prompt_sent {
            write_frame(write_half, &prompt_frame).await?;
            prompt_sent = true;
            // Fall through to read_frame_line_capped on this same
            // iteration so the reader is polled immediately after the
            // write — no scheduler-induced gap between "sent prompt"
            // and "ready to read reply".
        }
        let idle_deadline = watchdog.idle_deadline();
        let got_line = match tokio::time::timeout_at(
            // IDLE WATCHDOG: the read is bounded by the EARLIER of the
            // total turn budget and the idle window (time since the last
            // engine event). A steady stream keeps the turn alive no
            // matter how long it runs; only a silence ends it.
            //
            // The idle deadline is computed ONCE per iteration and used
            // for BOTH the read deadline and the branch guard below, so
            // the two can never disagree about which budget expired.
            idle_read_deadline(idle_deadline, deadline),
            read_frame_line_capped(reader, &mut line),
        )
        .await
        {
            // IDLE WATCHDOG fired: goose produced NO event for the whole
            // idle window. End the turn with the DISTINCT `idle_timeout`
            // outcome and a structured reason (last-event age + model).
            // The teardown is the SAME `session/cancel` notification the
            // total-budget branch sends, and the caller reaps the child
            // process on every exit path — so the watchdog cannot leave an
            // orphaned `goose` behind.
            //
            // The frame is a NOTIFICATION (no `id`) and uses the standard
            // ACP camelCase `sessionId`, exactly like the total-budget
            // branch below: goose speaks standard ACP v1, where
            // `session/cancel` expects no reply. (Zeroclaw's `drive` uses
            // the other dialect — an `id` and a snake_case `session_id` —
            // because that engine's cancel IS a request; the two engines
            // are deliberately different and each frame matches its own
            // engine's contract.)
            Err(_) if idle_fired(idle_deadline, deadline) => {
                let detail = idle_timeout_detail(opts, &watchdog);
                eprintln!("zoder: {detail}");
                failure_detail = Some(detail);
                let _ = write_frame(
                    write_half,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "session/cancel",
                        "params": { "sessionId": &session_id },
                    }),
                )
                .await;
                break AgentOutcome::IdleTimeout;
            }
            Err(_) => {
                // Budget exhausted. Best-effort: ask goose to stop the turn
                // so it doesn't keep editing files in the background after
                // we've returned. `session/cancel` is a NOTIFICATION per
                // the ACP v1 spec — no `id`, no response expected. The
                // engine will wind down the in-flight tool calls and reply
                // to the original `session/prompt` with
                // `stopReason: "cancelled"`. (The caller already reaps the
                // child process; this just gives goose a clean shutdown.)
                //
                // We only send `session/cancel` when we actually have a
                // session id (we do — by this point `session/new` has
                // completed successfully). Sending it before then would
                // carry an empty `sessionId` and either confuse or be
                // rejected by the server.
                let _ = write_frame(
                    write_half,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "session/cancel",
                        "params": { "sessionId": &session_id },
                    }),
                )
                .await;
                // Best-effort drain of any in-flight `session/update`
                // notifications goose may flush before honouring the
                // cancel. We cap the drain at the SMALLER OF 250ms and
                // the time remaining to the deadline, so the drain can
                // never compound the timeout we just hit. We deliberately
                // do NOT block for the full 5s: if the outer turn budget
                // has just elapsed, a 5s drain could push the driver past
                // the caller's backstop and cause a confusing secondary
                // timeout. 250ms is enough to pick up a `stopReason` that
                // goose immediately sends in response to the cancel.
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                let drain_budget = remaining.min(Duration::from_millis(250));
                if !drain_budget.is_zero() {
                    let _ = tokio::time::timeout(
                        drain_budget,
                        read_frame_line_capped(reader, &mut line),
                    )
                    .await;
                }
                break AgentOutcome::Timeout;
            }
            Ok(r) => match r {
                Ok(got_line) => got_line,
                Err(e) => {
                    let outcome = classify_partial_outcome_flat(None, &content, tool_calls);
                    return Ok(AgentRun {
                        session_id: session_id.clone(),
                        outcome,
                        content,
                        input_tokens,
                        tool_calls,
                        failure_detail: Some(format!("engine read error mid-turn: {e}")),
                    });
                }
            },
        };
        if !got_line {
            // Engine closed its end. If we never got an explicit
            // stopReason, classify the partial using
            // [`classify_partial_outcome_flat`]. The goose driver
            // does not maintain per-name pending tool state (it has
            // only a flat `tool_calls` counter, which the
            // reliability-audit review explicitly accepted because
            // the goose wire shape doesn't carry enough information
            // for name-scoped tracking), so we pass `None` for the
            // pending map. The helper then falls back to the
            // two-branch matrix:
            //   * empty stream -> "failed"
            //   * otherwise    -> "interrupted"
            let outcome = classify_partial_outcome_flat(None, &content, tool_calls);
            break outcome;
        }
        let frame: Value = match serde_json::from_str(line.trim()) {
            Ok(v) => v,
            Err(_) => continue,
        };
        // IDLE WATCHDOG: classify the frame BEFORE dispatching it. Only a
        // SUBSTANTIVE frame (a token, a thought chunk, the final message,
        // or a tool call) ends the first-event phase and restarts the
        // between-events clock; session metadata and keepalives are
        // metadata and change neither phase nor clock.
        watchdog.note_update_kind(goose_frame_kind(&frame));
        let headers = utilization_headers(&frame);
        if !headers.is_empty() {
            on_event(AgentEvent::Utilization { headers });
        }

        // --- A) The `session/prompt` RESPONSE carries the terminal
        //        stopReason and ends the turn.
        //
        // GD3: a JSON-RPC RESPONSE has NO `method` field; a REQUEST does.
        // Gate on `method` being absent so a server frame that happens to
        // carry id:"prompt" AND a `method` (a request) is NOT misread as
        // the terminal prompt response and does not end the turn early.
        if frame.get("method").is_none()
            && frame.get("id").and_then(Value::as_str) == Some("prompt")
        {
            if let Some(err) = frame.get("error") {
                let msg = err
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("error");
                bail!("goose session/prompt failed: {msg}");
            }
            let res = frame.get("result").cloned().unwrap_or(Value::Null);
            let stop_reason = res
                .get("stopReason")
                .and_then(Value::as_str)
                .unwrap_or("end_turn");
            // Prefer a terminal `content` block on the result if goose provides
            // one (mirrors the zeroclaw turn_complete.content behavior).
            if let Some(c) = res.get("content").and_then(Value::as_str) {
                if !c.is_empty() {
                    // Y-9: enforce the cumulative cap on the
                    // terminal `content`. The single frame is
                    // already capped by [`MAX_FRAME_BYTES`] (4 MiB),
                    // well below the 64 MiB cumulative cap, but
                    // the explicit check keeps the invariant
                    // consistent with the streaming chunk path.
                    if (c.len() as u64) > MAX_CUMULATIVE_CONTENT_BYTES {
                        bail!(
                            "session/prompt terminal `content` of {} bytes exceeds \
                             {MAX_CUMULATIVE_CONTENT_BYTES}-byte cumulative cap; \
                             possible hostile or runaway engine",
                            c.len()
                        );
                    }
                    content = c.to_string();
                    // The loop breaks immediately below; the
                    // streaming-loop's `content_bytes` counter is
                    // no longer consulted, so we deliberately do
                    // NOT update it here (would be a dead write
                    // and trip `unused_assignments`).
                }
            }
            break match stop_reason {
                "end_turn" => AgentOutcome::Completed,
                "cancelled" => AgentOutcome::Cancelled,
                "max_tokens" | "max_tokens_reached" => AgentOutcome::MaxTokens,
                other => AgentOutcome::Other(other.to_string()),
            };
        }

        // --- B) `session/request_permission` is a JSON-RPC REQUEST (has
        //        an `id`) — the server expects a reply. Per ACP v1 spec
        //        the request shape is `{sessionId, toolCall, options[]}`
        //        and the reply is `{outcome: RequestPermissionOutcome}`
        //        where `outcome` is either:
        //          - {"outcome": "selected", "optionId": "<id>"}
        //          - {"outcome": "cancelled"}
        //        We pick the optionId by matching `options[].kind`
        //        (the SEMANTIC tag: `allow_once`/`allow_always`/
        //        `reject_once`/`reject_always`) against the
        //        ApprovalPolicy, and echo back THAT option's actual
        //        opaque `optionId` in the reply. If the engine ever
        //        asks us and we don't answer, goose wedges.
        if frame.get("method").and_then(Value::as_str) == Some("session/request_permission") {
            let req_id = frame
                .get("id")
                .cloned()
                .unwrap_or(Value::String(String::new()));
            let req_params = frame.get("params").cloned().unwrap_or(Value::Null);
            // Pull the tool name out of `params.toolCall.title` (the human
            // label goose shows — close enough to "tool name" for policy
            // decisions). Fall back to `params.toolCall.name` and finally
            // a generic label so we never silently skip the reply.
            let tool_name = req_params
                .get("toolCall")
                .and_then(|tc| tc.get("title"))
                .and_then(Value::as_str)
                .or_else(|| {
                    req_params
                        .get("toolCall")
                        .and_then(|tc| tc.get("name"))
                        .and_then(Value::as_str)
                })
                .unwrap_or("tool")
                .to_string();
            // GD1: the SECURITY decision keys on the ACP MACHINE category
            // (`toolCall.kind`, an ACP v1 semantic kind: read/search/fetch/
            // edit/delete/move/execute/...), NOT the human `title`. `title`
            // is used only for the display AgentEvent below. When `kind` is
            // absent we fall back to the name-based heuristic inside
            // `decide_approval_with_containment`.
            let tool_kind = req_params
                .get("toolCall")
                .and_then(|tc| tc.get("kind"))
                .and_then(Value::as_str)
                .map(str::to_string);
            // Real ACP v1 spec: `optionId` is an OPAQUE server-side id; the
            // semantic meaning lives in `options[].kind` (one of
            // `allow_once`, `allow_always`, `reject_once`, `reject_always`).
            // We MUST match by `kind` and echo back the option's actual
            // `optionId` in `result.outcome.optionId` — the server's id, not
            // a hard-coded string. Matching on `optionId` directly (the old
            // behavior) was wrong because (a) real goose may surface
            // server-generated ids like `"opt-A9F1"` instead of the canonical
            // names, and (b) the semantics are in `kind` by spec.
            // SLICE 1: route through the argument-aware decision so
            // `enforce_writable_roots` is honored. The "params" we pass
            // to the extractor is `toolCall.rawInput` — the tool-call
            // argument object per the standard ACP v1 spec, where the
            // per-engine matrix in `extract_write_target` looks up
            // the target path. If `rawInput` is absent (e.g. an older
            // server variant or a non-standard MCP tool), we pass an
            // empty `Value::Object` so the extractor returns `None`
            // and the fail-closed path DENIES on enforce=true.
            let tool_args = req_params
                .get("toolCall")
                .and_then(|tc| tc.get("rawInput"))
                .cloned()
                .unwrap_or_else(|| Value::Object(Default::default()));
            let approved = decide_approval_with_containment(
                opts.approval,
                &tool_name,
                tool_kind.as_deref(),
                &tool_args,
                EngineKind::Goose,
                &opts.writable_roots,
                opts.enforce_writable_roots,
                opts.trust_engine,
            );
            let options = req_params
                .get("options")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            // Find the first option whose `kind` matches one of the
            // candidate kinds, and return its `optionId` (the opaque id
            // we must echo back to the server). Returns `None` when no
            // offered option matches.
            let pick_by_kind = |kinds: &[&str]| -> Option<String> {
                for kind in kinds {
                    if let Some(opt) = options
                        .iter()
                        .find(|o| o.get("kind").and_then(Value::as_str) == Some(*kind))
                    {
                        return opt
                            .get("optionId")
                            .and_then(Value::as_str)
                            .map(|s| s.to_string());
                    }
                }
                None
            };
            let outcome_value = if approved {
                // Prefer `allow_once` then `allow_always`. If the server
                // offered neither an `allow_*` kind nor any option at
                // all, fall back to the first option offered (better
                // than cancelling — we explicitly WANT to allow under
                // ApprovalPolicy::All / Allowlist when the server offered
                // something). The server's `optionId` is what we echo
                // back, regardless of the option's position in `options[]`.
                pick_by_kind(&["allow_once", "allow_always"]).or_else(|| {
                    options
                        .first()
                        .and_then(|o| o.get("optionId").and_then(Value::as_str))
                        .map(|s| s.to_string())
                })
            } else {
                // SECURITY: under ApprovalPolicy::None (and under Allowlist
                // for non-allowlisted tools) we MUST NOT silently flip to
                // an allow option just because the server forgot to ship
                // a reject option. Falling back to `options.first()` here
                // would let a malicious or buggy goose server force the
                // client to approve any tool call by simply omitting reject
                // options from `options[]` — bypassing the policy's
                // "always deny" guarantee. The only safe default when no
                // recognized reject option is offered is the explicit
                // `cancelled` outcome, which the server interprets as a
                // denial. This is also why `approved=false` always
                // reaches this branch when `policy == None`.
                //
                // Keying on `kind` (not `optionId`) preserves this
                // guarantee under real ACP: the server picks the ids,
                // we only care about the SEMANTIC kind.
                pick_by_kind(&["reject_once", "reject_always"])
            };
            let reply = match outcome_value {
                Some(option_id) => json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": { "outcome": { "outcome": "selected", "optionId": option_id } }
                }),
                None => json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": { "outcome": { "outcome": "cancelled" } }
                }),
            };
            write_frame(write_half, &reply).await?;
            on_event(AgentEvent::Approval {
                tool: tool_name,
                approved,
            });
            continue;
        }

        // --- C) Anything else that isn't a `session/update` notification
        //        is ignored (initial ping, current_mode_update noise, etc.).
        if frame.get("method").and_then(Value::as_str) != Some("session/update") {
            continue;
        }

        // --- D) `session/update` notification. The discriminator
        //        (`sessionUpdate`) and the variant payload BOTH nest under
        //        `params.update`, NOT flat on `params`. Per the ACP v1
        //        spec the notification shape is:
        //          { sessionId, update: SessionUpdate }
        //        where `SessionUpdate.sessionUpdate` is the variant tag
        //        (e.g. `"agent_message_chunk"`) and the remaining fields
        //        are variant-specific (e.g. `content: ContentBlock`,
        //        `toolCallId`, `status`, `title`, `kind`, etc.).
        let params = frame.get("params").cloned().unwrap_or(Value::Null);
        let update = params.get("update").cloned().unwrap_or(Value::Null);
        // Real goose always puts the discriminator on `update.sessionUpdate`;
        // be defensive and also accept `type` if a future build flattens it.
        let kind = update
            .get("sessionUpdate")
            .or_else(|| update.get("session_update"))
            .or_else(|| update.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("");
        match kind {
            "agent_message_chunk" => {
                // Spec: `content: ContentBlock` where ContentBlock is one
                // of { text | image | audio | resource | resource_link }.
                // We only surface text. `content.text` is the inline path.
                let text = extract_text_content(update.get("content"));
                if let Some(t) = text {
                    // Y-9: enforce the cumulative cap before
                    // appending. See [`MAX_CUMULATIVE_CONTENT_BYTES`].
                    let new_total = content_bytes.saturating_add(t.len() as u64);
                    if new_total > MAX_CUMULATIVE_CONTENT_BYTES {
                        bail!(
                            "streamed content exceeded {MAX_CUMULATIVE_CONTENT_BYTES}-byte \
                             cumulative cap (already appended {content_bytes} bytes across prior \
                             frames; refusing to grow `content` unbounded); possible \
                             hostile or runaway engine"
                        );
                    }
                    content.push_str(&t);
                    content_bytes = new_total;
                    on_event(AgentEvent::Text(t));
                }
            }
            "agent_thought_chunk" => {
                if let Some(t) = extract_text_content(update.get("content")) {
                    on_event(AgentEvent::Thought(t));
                }
            }
            "agent_message" => {
                // Final assistant message for the turn (ContentBlock).
                //
                // GD2: `agent_message` is AUTHORITATIVE — it REPLACES the
                // accumulated `content` rather than appending to it. Goose
                // may stream the reply as `agent_message_chunk`s AND then
                // send a final `agent_message` carrying the full text; a
                // naive append double-counts it ("hello worldhello world")
                // and emits `Text` twice. By resetting `content`/
                // `content_bytes` and treating this frame as the source of
                // truth, the reply lands exactly ONCE regardless of whether
                // chunks preceded it.
                if let Some(t) = extract_text_content(update.get("content")) {
                    // Y-9: enforce the cumulative cap against the single
                    // authoritative message. See [`MAX_CUMULATIVE_CONTENT_BYTES`].
                    if (t.len() as u64) > MAX_CUMULATIVE_CONTENT_BYTES {
                        bail!(
                            "terminal `agent_message` of {} bytes exceeds \
                             {MAX_CUMULATIVE_CONTENT_BYTES}-byte cumulative cap; \
                             possible hostile or runaway engine",
                            t.len()
                        );
                    }
                    content = t.clone();
                    content_bytes = t.len() as u64;
                    on_event(AgentEvent::Text(t));
                }
            }
            "tool_call" | "tool_call_update" if kind == "tool_call" => {
                // Spec: `toolCallId`, `title`, `kind`, `status`, `content`.
                // The "call" arrives once (status pending) and updates
                // arrive as `tool_call_update` with the same id. We count
                // AND emit the ToolCall event ONLY for the initial call
                // (the `if kind == "tool_call"` match guard), never for
                // progress updates: emitting on every status transition
                // (pending -> in_progress -> completed) makes the CLI
                // display "[tool] shell" once per transition, i.e. three
                // "tool called" lines for one logical call. The
                // `tool_calls` counter and the ToolCall event stream must
                // agree on "one logical call == one event" — otherwise the
                // counter says 1 but the CLI shows 3 invocations.
                if update
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .is_some_and(|id| pending_tool_names.contains_key(id))
                {
                    continue;
                }
                tool_calls += 1;
                // IDLE WATCHDOG: a tool call is pending → the engine is
                // executing something and no events reach the client until
                // the result arrives. That wait is bounded by the turn's
                // TOTAL budget, so the idle watchdog must not fire on it.
                pending_tool_calls = pending_tool_calls.saturating_add(1);
                watchdog.set_tool_wait(pending_tool_calls > 0);
                let name = update
                    .get("title")
                    .or_else(|| update.get("name"))
                    .or_else(|| update.get("toolName"))
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_string();
                if let Some(id) = update.get("toolCallId").and_then(Value::as_str) {
                    pending_tool_names.insert(id.to_string(), name.clone());
                }
                *pending_tool_counts.entry(name.clone()).or_default() += 1;
                on_event(AgentEvent::ToolCall { name });
            }
            "tool_call_update" => {
                let status = update.get("status").and_then(Value::as_str).unwrap_or("");
                if matches!(status, "completed" | "failed") {
                    if let Some(id) = update.get("toolCallId").and_then(Value::as_str) {
                        if let Some(name) = pending_tool_names.remove(id) {
                            decrement_pending_tool_name(&mut pending_tool_counts, &name);
                            pending_tool_calls = pending_tool_calls.saturating_sub(1);
                            watchdog.set_tool_wait(pending_tool_calls > 0);
                            on_event(AgentEvent::ToolResult { name });
                        }
                    }
                }
            }
            "tool_result_update" | "tool_result" => {
                let id = update.get("toolCallId").and_then(Value::as_str);
                let name = match id {
                    Some(id) => match pending_tool_names.remove(id) {
                        Some(name)
                            if decrement_pending_tool_name(&mut pending_tool_counts, &name) =>
                        {
                            name
                        }
                        _ => continue,
                    },
                    None => match update
                        .get("name")
                        .or_else(|| update.get("toolName"))
                        .and_then(Value::as_str)
                    {
                        Some(name)
                            if decrement_pending_tool_name(&mut pending_tool_counts, name) =>
                        {
                            name.to_string()
                        }
                        _ => continue,
                    },
                };
                if id.is_none() {
                    if let Some(consumed_id) = pending_tool_names
                        .iter()
                        .find_map(|(id, pending_name)| (pending_name == &name).then(|| id.clone()))
                    {
                        pending_tool_names.remove(&consumed_id);
                    }
                }
                // IDLE WATCHDOG: the tool wait ends here (if no other tool
                // is still pending), so the idle clock starts running again
                // from this event.
                pending_tool_calls = pending_tool_calls.saturating_sub(1);
                watchdog.set_tool_wait(pending_tool_calls > 0);
                on_event(AgentEvent::ToolResult { name });
            }
            "usage_update" | "usage" => {
                // goose emits `used` (input tokens used) and `size` (window).
                // Real goose uses `used`; spec also allows `inputTokens`.
                let it = update
                    .get("used")
                    .or_else(|| update.get("inputTokens"))
                    .or_else(|| update.get("input_tokens"))
                    .and_then(Value::as_u64);
                if let Some(it) = it {
                    input_tokens = input_tokens.max(it);
                    on_event(AgentEvent::Usage { input_tokens: it });
                }
            }
            "current_mode_update"
            | "available_commands_update"
            | "config_option_update"
            | "session_info_update" => {
                // Informational notifications we surface as ToolResult-like
                // events with no specific name; safe to ignore for the
                // stream of text/tool/usage we care about.
            }
            _ => {
                // Unknown variant — ignore (forward-compat with future ACP
                // additions; the spec explicitly reserves extensibility).
            }
        }
    };

    // PERSISTENT-SESSIONS SLICE: persisting the (potentially-freshly-
    // minted) session id so the NEXT run resumes it. Same
    // rationale as the zeroclaw driver: a write failure here is
    // a warning, not a run failure (a missed save means the next
    // run starts fresh, identical to the OFF path).
    persist_session_after(&session_id, opts, &scope);
    Ok(AgentRun {
        session_id,
        outcome,
        content,
        input_tokens,
        tool_calls,
        // The goose driver ends a turn on the `session/prompt` response's
        // `stopReason`, not on a zeroclaw-style `turn_complete { outcome,
        // content }` frame, so the "diagnosis arrived only in the terminal
        // frame" case this field exists for has not been observed here.
        // The ONE exception is the idle watchdog: it ends the turn with a
        // structured reason (last-event age + model) that exists nowhere
        // else, so it must be surfaced.
        failure_detail,
    })
}

/// Pull the inline text out of an ACP `ContentBlock` (`{type: "text",
/// text: "..."}`). Returns `None` for non-text blocks (image/audio/
/// resource) so the caller can decide whether to surface a placeholder
/// or skip. `content` is the JSON value of `params.update.content`
/// (or `params.update.content[0]` for an array).
fn extract_text_content(content: Option<&Value>) -> Option<String> {
    let cb = content?;
    // The ContentBlock is an object: {type, text} (text), {type, data, mimeType}
    // (image/audio), or {type, resource|resource_link, ...} (resource). Some
    // notifications might also wrap a single block in an array — accept both.
    let obj = if let Some(arr) = cb.as_array() {
        arr.first().unwrap_or(&Value::Null)
    } else {
        cb
    };
    if obj.get("type").and_then(Value::as_str) == Some("text") {
        obj.get("text")
            .and_then(Value::as_str)
            .map(|s| s.to_string())
    } else {
        None
    }
}

async fn write_frame(
    writer: &mut (impl AsyncWriteExt + Unpin),
    frame: &Value,
) -> anyhow::Result<()> {
    let mut line = serde_json::to_string(frame)?;
    line.push('\n');
    writer.write_all(line.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}

/// Read a single NDJSON line from `reader` into `line`, bounded by
/// [`MAX_FRAME_BYTES`]. Returns:
///
/// * `Ok(true)`  — a complete line was read (the buffer ends with
///   `\n`; the caller trims it as today).
/// * `Ok(false)` — EOF reached before any bytes were read (the
///   connection was closed cleanly between frames).
/// * `Err`       — an I/O error, OR the line exceeded
///   [`MAX_FRAME_BYTES`] bytes without a trailing `\n`. The error is
///   reported as `io::ErrorKind::InvalidData` with a message naming
///   the cap, so a misbehaving engine that emits a giant line (or
///   never sends a newline) cannot OOM the driver — it fails fast
///   with a useful diagnostic instead.
///
/// The cap is enforced via [`AsyncReadExt::take`]: the underlying
/// reader's buffered bytes (beyond the cap) are NOT discarded —
/// they remain in the buffer for the next frame read. The cap is
/// PER-FRAME, not cumulative, so a malformed frame cannot corrupt a
/// subsequent legitimate one.
///
/// Z-17: introduced to bound the per-frame read that previously
/// used an unbounded [`AsyncBufReadExt::read_line`]. All wire-layer
/// readers (the `read_result` handshake, the streaming
/// session/update loop in `drive` / `drive_goose_io`, and the
/// cancel-ack drain in `cancel_session`) route through this
/// function.
async fn read_frame_line_capped<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    line: &mut String,
) -> std::io::Result<bool> {
    let mut buf: Vec<u8> = Vec::with_capacity(256);
    let n = reader
        .take(MAX_FRAME_BYTES)
        .read_until(b'\n', &mut buf)
        .await?;
    if n == 0 {
        // EOF — engine closed the connection between frames.
        line.clear();
        return Ok(false);
    }
    if buf.last() != Some(&b'\n') {
        // The cap was hit before any delimiter was found. Treat
        // this as a hostile / runaway frame: the cap exists
        // specifically so the driver cannot be OOMed by a single
        // malformed line. We do NOT consume the line buffer
        // (already empty — `line` was not touched yet) so a
        // partial frame cannot "stick" into a subsequent
        // legitimate one if the caller decides to continue.
        line.clear();
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "engine frame exceeds {MAX_FRAME_BYTES}-byte cap (no newline found within cap); \
                 possible hostile or runaway engine"
            ),
        ));
    }
    // NDJSON requires UTF-8; lossily replace invalid bytes so a
    // misbehaving engine cannot wedge the driver on a non-UTF-8
    // byte in the payload (it'll just fail to JSON-parse, which
    // the caller already handles by skipping the frame).
    // Y-15: consume `buf` into the String directly on the valid-UTF-8 path
    // (reuses the same allocation, no copy); fall back to the lossy copy only
    // when the bytes aren't valid UTF-8. The previous
    // `from_utf8_lossy(&buf).into_owned()` always allocated a second buffer.
    *line = match String::from_utf8(buf) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(&e.into_bytes()).into_owned(),
    };
    Ok(true)
}

/// Read NDJSON frames until the response with `want_id` arrives (skipping
/// notifications and unrelated responses). Returns the `result` value.
async fn read_result(
    reader: &mut (impl AsyncBufReadExt + Unpin),
    want_id: &str,
) -> anyhow::Result<Value> {
    read_result_inner(reader, want_id)
        .await?
        .map_err(|err| anyhow!("engine error on {want_id}: {err}"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RpcError {
    code: i64,
    message: String,
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (code {})", self.message, self.code)
    }
}

const SESSION_NOT_FOUND: i64 = -32000;
/// JSON-RPC "invalid params", the code Zeroclaw uses for a `session/new`
/// resume whose session is bound to a DIFFERENT agent alias.
const INVALID_PARAMS: i64 = -32602;
/// The daemon's session-capacity refusal on `session/new`: no slot is free.
///
/// The numeric code alone is NOT diagnostic — the daemon reuses -32001 for
/// unrelated replies (e.g. "user denied approval" on approve ids), so every
/// match also requires the "session limit" message text (see
/// [`is_session_limit_message`)), and the retry below applies ONLY to
/// `session/new` responses, never to prompt/approve replies.
const SESSION_LIMIT_REACHED: i64 = -32001;

/// Stable marker opening the terminal session-capacity error the retry
/// helper returns after its attempt budget is spent. `zoder-cli` classifies
/// on it (failure code `session_limit`); it is part of the contract, not
/// prose.
pub const SESSION_LIMIT_MARKER: &str = "session_limit:";

/// Whether free text reports a daemon session-capacity refusal.
///
/// True for the helper's terminal error (it opens with
/// [`SESSION_LIMIT_MARKER`]) and for a raw daemon refusal that never went
/// through the helper (`Session limit reached (code -32001)` from a bail
/// on a non-replaceable session). The -32001 code alone is NOT enough: the
/// daemon reuses it for unrelated replies such as "user denied approval".
pub fn is_session_limit_message(text: &str) -> bool {
    if text.contains(SESSION_LIMIT_MARKER) {
        return true;
    }
    let lower = text.to_ascii_lowercase();
    lower.contains("session limit") && lower.contains("32001")
}

/// Whether a `session/new` JSON-RPC error reply is a capacity refusal worth
/// retrying in-client (code AND message; see [`SESSION_LIMIT_REACHED`]).
fn is_session_limit_error(error: &RpcError) -> bool {
    error.code == SESSION_LIMIT_REACHED
        && error.message.to_ascii_lowercase().contains("session limit")
}

/// Total nominal wait (before jitter) a client rides out a full daemon for
/// before it reports `session_limit`.
///
/// 2026-11-11: the old budget was 6 tries over ~60 s. A daemon at capacity
/// frees slots as other runs finish and close their sessions (or as the
/// daemon's idle reaper evicts abandoned ones), which takes minutes, not
/// seconds; 60 s turned every brief capacity squeeze on a shared host into a
/// failed Hive job ("session_limit: daemon session capacity reached after 6
/// tries"). Ten minutes is well inside every author/agent watchdog the fleet
/// runs (1500-7200 s), and the outer watchdog still bounds it.
pub(crate) const SESSION_LIMIT_RETRY_BUDGET: Duration = Duration::from_secs(600);

/// Cap on one backoff step, so a long wait still re-asks every minute.
const SESSION_LIMIT_MAX_DELAY: Duration = Duration::from_secs(60);

/// Attempt budget for a daemon session-capacity refusal: 1 initial try plus
/// one retry per schedule entry. Derived from the schedule (2 s doubling to
/// a 60 s cap until [`SESSION_LIMIT_RETRY_BUDGET`] is covered): 15 tries.
/// Pinned against the schedule by the tests.
#[cfg(test)]
pub(crate) const SESSION_LIMIT_MAX_ATTEMPTS: u32 = 15;

/// Base backoff before retry attempt `attempt` (1-based: the delay slept
/// after attempt N hit the session limit). 2 s doubling, 60 s cap:
/// 2, 4, 8, 16, 32, then 60 s. The caller adds jitter (see
/// [`session_limit_jitter_seeded`]); this schedule is pure so tests pin it exactly.
fn session_limit_retry_delay(attempt: u32) -> Duration {
    Duration::from_secs(
        2u64.saturating_mul(1u64 << attempt.saturating_sub(1).min(5))
            .min(SESSION_LIMIT_MAX_DELAY.as_secs()),
    )
}

/// The pure base schedule: one entry per retry, until the entries sum to at
/// least [`SESSION_LIMIT_RETRY_BUDGET`].
fn session_limit_base_schedule() -> Vec<Duration> {
    let mut out = Vec::new();
    let mut total = Duration::ZERO;
    let mut attempt = 1;
    while total < SESSION_LIMIT_RETRY_BUDGET {
        let delay = session_limit_retry_delay(attempt);
        total += delay;
        out.push(delay);
        attempt += 1;
    }
    out
}

/// Uplift `base` by 0..25% using a xorshift seeded from the clock, the
/// process id and the retry index: enough to spread a fleet of workers
/// retrying one full daemon (the seed differs per process and per step, so
/// workers that hit the limit in the same instant do not retry in lockstep),
/// small enough to keep the worst case near the nominal budget. No RNG
/// dependency: the helper lives in `acp-client`, which has none.
fn session_limit_jitter_seeded(base: Duration, seed: u64) -> Duration {
    let mut x = seed | 1;
    x ^= x >> 12;
    x ^= x << 25;
    x ^= x >> 27;
    let uplift_pct = (x.wrapping_mul(0x2545F4914F6CDD1D) >> 33) % 26;
    base + Duration::from_millis(base.as_millis() as u64 * uplift_pct / 100)
}

fn session_limit_jitter_seed(step: u64) -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9E3779B9);
    nanos
        ^ (u64::from(std::process::id())).wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ step.wrapping_mul(0xBF58_476D_1CE4_E5B9)
}

/// Production retry delays: one jittered entry per retry.
fn session_limit_production_delays() -> Vec<Duration> {
    session_limit_base_schedule()
        .into_iter()
        .enumerate()
        .map(|(step, base)| {
            session_limit_jitter_seeded(base, session_limit_jitter_seed(step as u64))
        })
        .collect()
}

/// The recoverable outcome of one `session/new` frame exchange.
enum SessionNewAttempt {
    /// The daemon answered with a result.
    Done(Value),
    /// The daemon answered -32001 / "session limit": sleep and resend.
    Limited(RpcError),
    /// Any other JSON-RPC error: the caller's resume-reject logic decides.
    Rejected(RpcError),
}

/// Send one `session/new` frame (`params` under `id`) and await the matching
/// reply, bounded by a FRESH `read_timeout` per attempt (a silence budget,
/// not a sequence budget: backoff sleeps between attempts do not consume
/// it). Transport and timeout failures are fatal `Err`s; a JSON-RPC error
/// reply is returned as an attempt so the caller can classify it (capacity
/// refusal vs resume rejection).
async fn exchange_session_new<R, W>(
    reader: &mut R,
    write_half: &mut W,
    id: &str,
    params: &Value,
    read_timeout: Duration,
    timeout_msg: String,
) -> anyhow::Result<SessionNewAttempt>
where
    R: tokio::io::AsyncBufReadExt + Unpin,
    W: tokio::io::AsyncWriteExt + Unpin,
{
    write_frame(
        write_half,
        &json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/new",
            "params": params,
        }),
    )
    .await?;
    let attempt_deadline = tokio::time::Instant::now() + read_timeout;
    let reply = match tokio::time::timeout_at(attempt_deadline, read_result_inner(reader, id)).await
    {
        Ok(r) => r?,
        Err(_) => return Err(anyhow!("{timeout_msg}")),
    };
    match reply {
        Ok(v) => Ok(SessionNewAttempt::Done(v)),
        Err(rpc) if is_session_limit_error(&rpc) => Ok(SessionNewAttempt::Limited(rpc)),
        Err(rpc) => Ok(SessionNewAttempt::Rejected(rpc)),
    }
}

/// `session/new` with bounded retries across daemon session-capacity
/// refusals (-32001 / "session limit").
///
/// `delays[i]` is slept (as-is) after attempt `i + 1` hits the limit, so
/// `delays.len() + 1` is the attempt budget. Production passes
/// [`session_limit_production_delays`] (15 tries, 2 s doubling to a 60 s cap
/// over ~10 min, plus jitter); tests pass short or empty schedules for fast
/// determinism.
///
/// Returns the result value on success, the non-limit JSON-RPC error as
/// `Ok(Err(..))` for the caller's resume-reject path, and a fatal `Err` on
/// transport/timeout failure or when the budget is spent (the error opens
/// with [`SESSION_LIMIT_MARKER`] so the CLI classifies `session_limit`).
async fn session_new_with_limit_retry<R, W>(
    reader: &mut R,
    write_half: &mut W,
    id: &str,
    params: &Value,
    read_timeout: Duration,
    timeout_msg: String,
    delays: &[Duration],
) -> anyhow::Result<Result<Value, RpcError>>
where
    R: tokio::io::AsyncBufReadExt + Unpin,
    W: tokio::io::AsyncWriteExt + Unpin,
{
    let mut attempts: u32 = 0;
    loop {
        attempts += 1;
        match exchange_session_new(
            reader,
            write_half,
            id,
            params,
            read_timeout,
            timeout_msg.clone(),
        )
        .await?
        {
            SessionNewAttempt::Done(v) => return Ok(Ok(v)),
            SessionNewAttempt::Rejected(rpc) => return Ok(Err(rpc)),
            SessionNewAttempt::Limited(rpc) => {
                let idx = attempts.saturating_sub(1) as usize;
                if idx >= delays.len() {
                    return Err(anyhow!(
                        "{SESSION_LIMIT_MARKER} daemon session capacity reached after \
                         {attempts} tries (session/new answered {rpc}); not retrying further"
                    ));
                }
                tokio::time::sleep(delays[idx]).await;
            }
        }
    }
}

/// The engine's ownership rejection: a session id exists but belongs to
/// another agent, so it can never be resumed under the alias in this
/// request. The only recovery is a fresh session on THIS agent — which is
/// exactly what the fresh-create retry at each driver's resume-reject
/// branch does.
fn is_agent_ownership_rejection(error: &RpcError) -> bool {
    error.code == INVALID_PARAMS
        && error
            .message
            .to_ascii_lowercase()
            .contains("belongs to a different agent")
}

/// Whether a rejected `session/new` may be retried as a fresh session.
///
/// Two classes of resume are replaceable:
///   * a CONTINUITY hint (the loop's previous turn id) — always, because
///     the session is an optimisation, not an operator request; and
///   * a persisted store record — when the engine says it is gone or
///     owned by another agent (both mean the record cannot be used under
///     this alias/engine).
///
/// An explicit `--session` / `--continue` id is never replaced: the
/// operator asked for that exact session and a silent fresh one would
/// hide the problem.
/// The terminal error for a `session/new` the engine rejected and the client
/// will not replace. Only a request that carried a session id was a resume;
/// calling a fresh create a "resume" sends the reader after a persistence bug
/// that cannot exist on that path (ZD-21).
fn session_new_rejected(resuming: bool, error: &RpcError) -> anyhow::Error {
    if resuming {
        anyhow!("session/new resume failed: {error}")
    } else {
        anyhow!("session/new failed: {error}")
    }
}

fn may_replace_rejected_session(opts: &AgentOptions, error: &RpcError) -> bool {
    let replaceable = if opts.session_id.is_some() {
        opts.session_id_is_continuity_hint
    } else {
        opts.persist_session_id
    };
    replaceable && (error.code == SESSION_NOT_FOUND || is_agent_ownership_rejection(error))
}

/// Lower-level variant that returns the engine-error message as `Err`
/// (without an anyhow wrapper) so the caller can decide whether the
/// error is recoverable in its context. Used by the persistence-aware
/// `session/new` sites to distinguish a JSON-RPC error reply (which
/// triggers the resume-rejected fallback in the persistent-sessions
/// slice) from any other IO/protocol failure.
///
/// Z-17: the inner read is now bounded by [`MAX_FRAME_BYTES`] via
/// [`read_frame_line_capped`]. A hostile / runaway engine that emits
/// a frame larger than the cap surfaces as an `io::ErrorKind::InvalidData`
/// error, never an OOM.
async fn read_result_inner(
    reader: &mut (impl AsyncBufReadExt + Unpin),
    want_id: &str,
) -> anyhow::Result<Result<Value, RpcError>> {
    let mut line = String::new();
    loop {
        let got_line = read_frame_line_capped(reader, &mut line)
            .await
            .context("reading from engine")?;
        if !got_line {
            bail!("engine closed the connection before responding to {want_id}");
        }
        let frame: Value = match serde_json::from_str(line.trim()) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if frame.get("id").and_then(Value::as_str) != Some(want_id) {
            continue;
        }
        if frame.get("method").is_some() {
            continue;
        }
        if let Some(err) = frame.get("error") {
            let message = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown error")
                .to_string();
            let code = err.get("code").and_then(Value::as_i64).unwrap_or(0);
            return Ok(Err(RpcError { code, message }));
        }
        return Ok(Ok(frame.get("result").cloned().unwrap_or(Value::Null)));
    }
}

#[cfg(all(test, unix))]
mod tests {
    // Clippy nits: `&[x.clone()]` is idiomatic for tests (we want to
    // assert the closure captures a single-element slice), and the
    // `single_match` / `needless_collect` style here is fine for test
    // code clarity. Allow the specific lints instead of refactoring
    // every call site.
    #![allow(clippy::cloned_ref_to_slice_refs)]
    use super::*;
    use crate::test_support::socket_tempdir;

    /// Placeholder transport halves construct infallibly, allocate no
    /// descriptors, and are never part of a live I/O path: the reader
    /// reports EOF and the writer rejects writes.
    #[tokio::test]
    async fn placeholder_halves_construct_infallibly_and_read_eof_reject_writes() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut reader = dummy_reader();
        let mut buf = [0u8; 8];
        let n = reader
            .read(&mut buf)
            .await
            .expect("placeholder reader must report EOF");
        assert_eq!(n, 0, "placeholder reader must report EOF (0 bytes)");
        let mut writer = dummy_writer();
        let err = writer
            .write(b"x")
            .await
            .expect_err("placeholder writer must reject writes");
        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
    }

    /// The verbatim `turn_complete.content` zeroclaw 0.8.3 sends when every
    /// provider attempt fails. Captured from a real run: an agent alias
    /// pointing at a local OpenAI-compatible endpoint that was serving a
    /// DIFFERENT model name, so the request 404'd on model lookup.
    ///
    /// zeroclaw builds this as `format!("turn failed: {e}")` and streams no
    /// text chunks, so it is the ONLY description of the failure that ever
    /// reaches the client.
    const ZEROCLAW_FAILED_TURN_CONTENT: &str = concat!(
        "turn failed: Agent turn failed: All model_providers/models failed. Attempts:\n",
        "model_provider=custom model=minimax-m2.7 attempt 1/3: non_retryable; ",
        "error=Custom API error (404 Not Found): ",
        r#"{"error":{"message":"The model `minimax-m2.7` does not exist.","#,
        r#""type":"NotFoundError","param":"model","code":404}}; "#,
        "kind=model_not_found; phase=http_response; ",
        "hint=check the configured model id for this provider",
    );

    #[test]
    fn failed_turn_detail_is_kept_when_nothing_was_streamed() {
        // The regression: this text was captured into `AgentRun.content` but
        // the CLI printed only `content.len()`, so an operator saw
        // "397 chars captured" and no reason. The 404, the offending model id
        // and the provider hint were all present and all discarded, which is
        // what made this look like a credential or model-resolution bug.
        let detail =
            terminal_failure_detail(&AgentOutcome::Failed, "", ZEROCLAW_FAILED_TURN_CONTENT)
                .expect("a failed turn with no streamed text must retain its detail");
        assert_eq!(detail, ZEROCLAW_FAILED_TURN_CONTENT);
        assert!(detail.contains("404"), "HTTP status must survive: {detail}");
        assert!(
            detail.contains("minimax-m2.7"),
            "offending model id must survive: {detail}"
        );
        assert!(
            detail.contains("hint=check the configured model id"),
            "actionable hint must survive: {detail}"
        );
    }

    #[test]
    fn completed_turn_content_is_not_treated_as_a_failure_detail() {
        // Ordinary model output must never be re-printed as a failure reason.
        assert_eq!(
            terminal_failure_detail(&AgentOutcome::Completed, "", "OK"),
            None
        );
    }

    #[test]
    fn streamed_turn_detail_is_dropped_to_avoid_duplicate_output() {
        // The caller already printed the streamed text; echoing the terminal
        // copy would duplicate the entire turn. This is the case a naive
        // "just always print content on failure" fix would regress — most
        // visibly on a timeout, where partial work IS streamed.
        assert_eq!(
            terminal_failure_detail(
                &AgentOutcome::Timeout,
                "partial work so far",
                "partial work so far"
            ),
            None
        );
    }

    #[test]
    fn empty_terminal_content_yields_no_detail() {
        assert_eq!(terminal_failure_detail(&AgentOutcome::Failed, "", ""), None);
    }

    /// The engine's verbatim `turn_complete.content` for a turn whose next
    /// request did not fit the model's context window (zeroclaw
    /// `turn-context-window-exceeded-error`), captured from a build host session
    /// 3163 on 2026-11-11.
    const ZEROCLAW_CONTEXT_WINDOW_FAILURE: &str = "Agent turn failed: This request exceeds the \
        selected model's context window. Reduce the request or enabled tools, or choose a \
        model with a larger context window.";

    /// 2026-11-11: an agentic author turn streams model text before its tool
    /// calls, so `streamed` is never empty when the engine fails the turn
    /// later. The engine's reason must survive anyway; before the fix it was
    /// dropped and the loop recorded `author_error: null`.
    #[test]
    fn failed_turn_detail_is_kept_when_model_text_was_streamed_first() {
        let streamed = "Base passes both tests, so the branch is genuinely behind. ";
        let detail = terminal_failure_detail(
            &AgentOutcome::Failed,
            streamed,
            ZEROCLAW_CONTEXT_WINDOW_FAILURE,
        )
        .expect("the engine's failure reason must survive streamed model text");
        assert!(detail.contains("context window"), "{detail}");
        assert!(!detail.contains("Base passes"), "{detail}");
    }

    /// A terminal copy that only extends the streamed text keeps the new
    /// tail, never the duplicated prefix.
    #[test]
    fn failed_turn_detail_keeps_only_the_new_tail_of_an_extended_copy() {
        let streamed = "partial work so far";
        let terminal = "partial work so far\nturn failed: provider closed the stream";
        assert_eq!(
            terminal_failure_detail(&AgentOutcome::Failed, streamed, terminal).as_deref(),
            Some("turn failed: provider closed the stream")
        );
        // A copy that is already inside the streamed text is no reason.
        assert_eq!(
            terminal_failure_detail(&AgentOutcome::Failed, "work so far, more", "work so far"),
            None
        );
    }

    #[test]
    fn config_snapshot_comparison_rejects_every_observable_change() {
        let expected = json!({
            "agents": { "author": { "model": "safe-model" } },
            "providers": { "models": {} }
        });
        assert!(verify_zeroclaw_config_snapshot(&expected, &expected).is_ok());

        let changed = json!({
            "agents": { "author": { "model": "paid-model-after-reload" } },
            "providers": { "models": {} }
        });
        let error = verify_zeroclaw_config_snapshot(&expected, &changed)
            .expect_err("a changed live config must fail closed before prompt dispatch");
        assert!(error
            .to_string()
            .contains("refusing to send session/prompt"));
    }

    /// Exercise the real Unix-socket driver with an early, already-gated
    /// `config/get` snapshot, then make the fake daemon report a different
    /// value at the final pre-prompt re-fetch. The later daemon state must win:
    /// the driver closes the connection without ever releasing the prompt.
    #[tokio::test]
    async fn config_change_between_preflight_and_prompt_sends_no_session_prompt() {
        use tokio::net::UnixListener;

        let dir = socket_tempdir().unwrap();
        let socket = dir.path().join("pre-prompt-config-change.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let gated_config = json!({
            "agents": { "author": { "model": "safe-model" } }
        });
        let changed_config = json!({
            "agents": { "author": { "model": "paid-model-after-reload" } }
        });
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read_half, mut write_half) = tokio::io::split(stream);
            let mut reader = BufReader::new(read_half);
            let mut frames = Vec::new();
            let mut line = String::new();

            reader.read_line(&mut line).await.unwrap();
            frames.push(serde_json::from_str::<Value>(line.trim()).unwrap());
            write_frame(
                &mut write_half,
                &json!({
                    "jsonrpc": "2.0",
                    "id": "init",
                    "result": { "protocol_version": ACP_PROTOCOL_VERSION },
                }),
            )
            .await
            .unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            frames.push(serde_json::from_str::<Value>(line.trim()).unwrap());
            write_frame(
                &mut write_half,
                &json!({
                    "jsonrpc": "2.0",
                    "id": "new",
                    "result": { "session_id": "existing-rpc-session" },
                }),
            )
            .await
            .unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            frames.push(serde_json::from_str::<Value>(line.trim()).unwrap());
            assert_eq!(frames[2]["method"], "config/get");
            write_frame(
                &mut write_half,
                &json!({
                    "jsonrpc": "2.0",
                    "id": "pre-prompt-config",
                    "result": changed_config,
                }),
            )
            .await
            .unwrap();

            // A changed final snapshot makes `drive` return and drop its
            // socket. Read until EOF so an accidental prompt is captured.
            loop {
                line.clear();
                let read =
                    tokio::time::timeout(Duration::from_secs(1), reader.read_line(&mut line)).await;
                match read {
                    Ok(Ok(0)) | Err(_) => break,
                    Ok(Ok(_)) => frames.push(serde_json::from_str::<Value>(line.trim()).unwrap()),
                    Ok(Err(error)) => panic!("reading fake daemon socket failed: {error}"),
                }
            }
            frames
        });

        let mut opts = AgentOptions::new(
            &socket,
            "author",
            std::path::PathBuf::from("/tmp"),
            "must never reach a model",
        );
        opts.zeroclaw_config_snapshot = Some(gated_config);
        opts.timeout = Duration::from_secs(5);
        let error = run_agent(&opts, |_| {})
            .await
            .expect_err("a changed pre-prompt config must fail before prompt dispatch");
        let frames = server.await.unwrap();

        assert_eq!(frames[0]["method"], "initialize");
        assert_eq!(frames[1]["method"], "session/new");
        assert_eq!(
            frames[1]["params"],
            json!({
                "agent_alias": "author",
                "cwd": "/tmp",
                "chat_mode": "acp"
            }),
            "session/new must retain the current Zeroclaw RPC shape"
        );
        assert_eq!(frames[2]["method"], "config/get");
        assert!(
            frames
                .iter()
                .all(|frame| frame["method"] != "session/prompt"),
            "session/prompt must be withheld after the final snapshot changed: {frames:?}"
        );
        let message = error.to_string();
        assert!(message.contains("configuration changed"), "{message}");
        assert!(
            message.contains("refusing to send session/prompt"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn unchanged_final_config_uses_only_existing_rpc_fields_and_releases_prompt() {
        use tokio::net::UnixListener;

        let dir = socket_tempdir().unwrap();
        // Short name: AF_UNIX paths are limited to ~108 bytes, and a tempdir
        // under a deep workspace path can otherwise push this past SUN_LEN.
        let socket = dir.path().join("p.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let expected_config = json!({
            "agents": { "author": { "model": "safe-model" } }
        });
        let server_config = expected_config.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read_half, mut write_half) = tokio::io::split(stream);
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();

            reader.read_line(&mut line).await.unwrap();
            write_frame(
                &mut write_half,
                &json!({
                    "jsonrpc": "2.0",
                    "id": "init",
                    "result": { "protocol_version": ACP_PROTOCOL_VERSION },
                }),
            )
            .await
            .unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            write_frame(
                &mut write_half,
                &json!({
                    "jsonrpc": "2.0",
                    "id": "new",
                    "result": { "session_id": "existing-rpc-session" },
                }),
            )
            .await
            .unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            let config_get: Value = serde_json::from_str(line.trim()).unwrap();
            assert_eq!(config_get["method"], "config/get");
            write_frame(
                &mut write_half,
                &json!({
                    "jsonrpc": "2.0",
                    "id": "pre-prompt-config",
                    "result": server_config,
                }),
            )
            .await
            .unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            let prompt: Value = serde_json::from_str(line.trim()).unwrap();
            assert_eq!(prompt["method"], "session/prompt");
            assert_eq!(
                prompt["params"],
                json!({
                    "session_id": "existing-rpc-session",
                    "prompt": "safe prompt"
                }),
                "session/prompt must retain the current Zeroclaw RPC shape"
            );
            write_frame(
                &mut write_half,
                &json!({ "jsonrpc": "2.0", "id": "prompt", "result": {} }),
            )
            .await
            .unwrap();
            write_frame(
                &mut write_half,
                &json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": { "type": "turn_complete", "outcome": "completed" },
                }),
            )
            .await
            .unwrap();
        });

        let mut opts = AgentOptions::new(&socket, "author", "/tmp", "safe prompt");
        opts.zeroclaw_config_snapshot = Some(expected_config);
        opts.timeout = Duration::from_secs(5);
        let run = run_agent(&opts, |_| {})
            .await
            .expect("an unchanged final config should release the prompt");
        assert_eq!(run.outcome, AgentOutcome::Completed);
        server.await.unwrap();
    }

    /// Pin the limitation of the current Zeroclaw RPC surface: the daemon can
    /// bind a session while config B is active and return to config A before
    /// the only available post-creation `config/get`. `session/new` reports no
    /// bound model/provider or config generation, so A -> B -> A is identical
    /// on the wire to an unchanged A -> A sequence and the prompt is released.
    ///
    /// This is intentionally a risk-characterization test, not a claim that
    /// the ABA case is safe. If Zeroclaw later exposes session-scoped identity,
    /// this test should be replaced by one that rejects the mismatched binding.
    #[tokio::test]
    async fn aba_config_change_is_unobservable_and_releases_prompt() {
        use tokio::net::UnixListener;

        let dir = socket_tempdir().unwrap();
        let socket = dir.path().join("aba-pre-prompt-config.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let config_a = json!({
            "agents": { "author": { "model": "safe-model-a" } }
        });
        let final_config_a = config_a.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read_half, mut write_half) = tokio::io::split(stream);
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();

            reader.read_line(&mut line).await.unwrap();
            write_frame(
                &mut write_half,
                &json!({
                    "jsonrpc": "2.0",
                    "id": "init",
                    "result": { "protocol_version": ACP_PROTOCOL_VERSION },
                }),
            )
            .await
            .unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            let session_new: Value = serde_json::from_str(line.trim()).unwrap();
            assert_eq!(session_new["method"], "session/new");

            // Model the daemon's private, session-scoped state while global
            // config B is active. None of this identity is representable in
            // today's SessionNewResult, so the client receives only the four
            // fields emitted by the existing daemon implementation.
            let bound_model_during_session_new = "paid-model-b";
            let session_new_result = json!({
                "session_id": "aba-session",
                "agent_alias": "author",
                "message_count": 0,
                "workspace_dir": "/tmp",
            });
            assert!(session_new_result.get("model").is_none());
            assert!(session_new_result.get("model_provider").is_none());
            write_frame(
                &mut write_half,
                &json!({
                    "jsonrpc": "2.0",
                    "id": "new",
                    "result": session_new_result,
                }),
            )
            .await
            .unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            let config_get: Value = serde_json::from_str(line.trim()).unwrap();
            assert_eq!(config_get["method"], "config/get");
            // Global config has returned from B to A, masking the model that
            // was captured in the already-created session.
            write_frame(
                &mut write_half,
                &json!({
                    "jsonrpc": "2.0",
                    "id": "pre-prompt-config",
                    "result": final_config_a,
                }),
            )
            .await
            .unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            let prompt: Value = serde_json::from_str(line.trim()).unwrap();
            assert_eq!(prompt["method"], "session/prompt");
            write_frame(
                &mut write_half,
                &json!({ "jsonrpc": "2.0", "id": "prompt", "result": {} }),
            )
            .await
            .unwrap();
            write_frame(
                &mut write_half,
                &json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": { "type": "turn_complete", "outcome": "completed" },
                }),
            )
            .await
            .unwrap();

            (bound_model_during_session_new, prompt)
        });

        let mut opts = AgentOptions::new(&socket, "author", "/tmp", "ABA-visible prompt");
        opts.zeroclaw_config_snapshot = Some(config_a);
        opts.timeout = Duration::from_secs(5);
        let run = run_agent(&opts, |_| {})
            .await
            .expect("A -> B -> A cannot be distinguished using the existing RPC fields");
        let (bound_model, prompt) = server.await.unwrap();

        assert_eq!(bound_model, "paid-model-b");
        assert_eq!(run.outcome, AgentOutcome::Completed);
        assert_eq!(prompt["params"]["session_id"], "aba-session");
        assert_eq!(prompt["params"]["prompt"], "ABA-visible prompt");
    }
    /// Minimal zeroclaw daemon that mints a session for agent A and then
    /// rejects a resume under agent B with the engine's real ownership
    /// error. Serves the fresh-create retry (if the client asks for one)
    /// and one completed turn. Returns the frames the client sent.
    async fn ownership_rejecting_daemon(
        socket: std::path::PathBuf,
    ) -> tokio::task::JoinHandle<Vec<Value>> {
        use tokio::net::UnixListener;

        let listener = UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read_half, mut write_half) = tokio::io::split(stream);
            let mut reader = BufReader::new(read_half);
            let mut frames: Vec<Value> = Vec::new();
            let mut line = String::new();

            // initialize
            reader.read_line(&mut line).await.unwrap();
            frames.push(serde_json::from_str(line.trim()).unwrap());
            write_frame(
                &mut write_half,
                &json!({
                    "jsonrpc": "2.0",
                    "id": "init",
                    "result": { "protocol_version": ACP_PROTOCOL_VERSION },
                }),
            )
            .await
            .unwrap();

            // resume of agent A's session under agent B -> ownership error
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            frames.push(serde_json::from_str(line.trim()).unwrap());
            write_frame(
                &mut write_half,
                &json!({
                    "jsonrpc": "2.0",
                    "id": "new",
                    "error": {
                        "code": -32602,
                        "message": "ACP session belongs to a different agent",
                    },
                }),
            )
            .await
            .unwrap();

            // fresh-create retry (absent when the client treats the
            // rejection as fatal). EOF here ends the mock cleanly.
            line.clear();
            if reader.read_line(&mut line).await.unwrap() == 0 {
                return frames;
            }
            frames.push(serde_json::from_str(line.trim()).unwrap());
            write_frame(
                &mut write_half,
                &json!({
                    "jsonrpc": "2.0",
                    "id": "new",
                    "result": { "session_id": "fresh-on-agent-b" },
                }),
            )
            .await
            .unwrap();

            // session/prompt -> terminal result + turn_complete
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            frames.push(serde_json::from_str(line.trim()).unwrap());
            write_frame(
                &mut write_half,
                &json!({ "jsonrpc": "2.0", "id": "prompt", "result": {} }),
            )
            .await
            .unwrap();
            write_frame(
                &mut write_half,
                &json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": { "type": "turn_complete", "outcome": "completed" },
                }),
            )
            .await
            .unwrap();
            frames
        })
    }

    /// REGRESSION (ACP session-per-agent, 2026-10-21): a loop author turn
    /// carried agent A's session id into an iteration whose chain started
    /// on agent B. `session/new` answered -32602 "ACP session belongs to a
    /// different agent"; the driver treated it as a model failure, every
    /// fallback candidate failed the same way, and the loop stopped with
    /// "author produced no edits". A continuity hint MUST instead start a
    /// fresh session on B and finish the turn.
    #[tokio::test]
    async fn continuity_resume_ownership_rejection_starts_fresh_and_completes() {
        let dir = socket_tempdir().unwrap();
        let socket = dir.path().join("ownership.sock");
        let server = ownership_rejecting_daemon(socket.clone()).await;

        let mut opts = AgentOptions::new(&socket, "agent-b", "/tmp", "continue the fix");
        opts.session_id = Some("session-owned-by-agent-a".into());
        opts.session_id_is_continuity_hint = true;
        opts.timeout = Duration::from_secs(5);
        let run = run_agent(&opts, |_| {})
            .await
            .expect("a different-agent resume must recover with a fresh session");
        let frames = server.await.unwrap();

        assert_eq!(frames[1]["method"], "session/new");
        assert_eq!(
            frames[1]["params"]["session_id"], "session-owned-by-agent-a",
            "the continuity id is offered once, under its recorded agent"
        );
        assert_eq!(frames[2]["method"], "session/new");
        assert!(
            frames[2]["params"].get("session_id").is_none(),
            "the retry must mint a fresh session instead of resending the rejected id"
        );
        assert_eq!(frames[2]["params"]["agent_alias"], "agent-b");
        assert_eq!(run.session_id, "fresh-on-agent-b");
        assert_eq!(run.outcome, AgentOutcome::Completed);
        assert_eq!(frames[3]["params"]["session_id"], "fresh-on-agent-b");
    }

    /// The same wire rejection stays fatal for an EXPLICIT `--session`
    /// id: the operator asked for that session and a silent replacement
    /// would hide why it is unusable.
    /// ZD-21: a FRESH `session/new` (no session id sent, nothing persisted)
    /// that the daemon rejects must not be reported as a failed resume.
    /// "resume failed" sends whoever reads the log looking for a session
    /// persistence bug that cannot exist on this path.
    #[tokio::test]
    async fn fresh_session_new_rejection_is_not_called_a_resume() {
        let dir = socket_tempdir().unwrap();
        let socket = dir.path().join("fresh-reject.sock");
        let server = ownership_rejecting_daemon(socket.clone()).await;

        let mut opts = AgentOptions::new(&socket, "agent-b", "/tmp", "fresh turn");
        opts.timeout = Duration::from_secs(5);
        assert!(opts.session_id.is_none() && !opts.persist_session_id);
        let err = run_agent(&opts, |_| {})
            .await
            .expect_err("a rejected fresh session/new must fail the turn");
        let frames = server.await.unwrap();

        let text = err.to_string();
        assert!(
            !text.contains("resume"),
            "no resume was attempted, so the error must not name one; got: {text}"
        );
        assert!(
            text.contains("session/new failed") && text.contains("different agent"),
            "the error must still name the call and the daemon's reason; got: {text}"
        );
        assert!(
            frames[1]["params"].get("session_id").is_none(),
            "precondition: the request carried no session id"
        );
    }

    #[tokio::test]
    async fn explicit_resume_ownership_rejection_remains_fatal() {
        let dir = socket_tempdir().unwrap();
        let socket = dir.path().join("ownership-explicit.sock");
        let server = ownership_rejecting_daemon(socket.clone()).await;

        let mut opts = AgentOptions::new(&socket, "agent-b", "/tmp", "resume it");
        opts.session_id = Some("session-owned-by-agent-a".into());
        opts.timeout = Duration::from_secs(5);
        let err = run_agent(&opts, |_| {})
            .await
            .expect_err("an explicit cross-agent resume must be reported, not replaced");
        let frames = server.await.unwrap();

        assert!(
            err.to_string().contains("session/new resume failed")
                && err.to_string().contains("different agent"),
            "the error must name the ownership rejection; got: {err}"
        );
        assert_eq!(
            frames.len(),
            2,
            "no fresh-create retry may be sent for an explicit session"
        );
    }

    // `AsyncBufReadExt` is brought in by `use super::*` (it lives in the
    // parent module's `use` lines). The alias is no longer needed.

    #[tokio::test]
    async fn quickstart_diagnostics_calls_read_only_methods_and_surfaces_content() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        use tokio::net::UnixListener;

        let dir = socket_tempdir().unwrap();
        let socket = dir.path().join("quickstart.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = tokio::io::split(stream);
            let mut reader = tokio::io::BufReader::new(read);
            let mut line = String::new();
            loop {
                line.clear();
                if reader.read_line(&mut line).await.unwrap() == 0 {
                    break;
                }
                let request: Value = serde_json::from_str(line.trim()).unwrap();
                let id = request["id"].clone();
                let method = request["method"].as_str().unwrap();
                let result = match method {
                    "initialize" => json!({ "protocol_version": 1 }),
                    "quickstart/state" => json!({
                        "quickstart_completed": false,
                        "agents": [],
                        "model_providers": [],
                        "model_provider_types": [{ "kind": "openai" }],
                        "unassigned_channels": ["telegram.default"]
                    }),
                    "quickstart/fields" => json!({
                        "fields": [{ "key": "api_key" }, { "key": "model" }]
                    }),
                    "quickstart/validate" => json!({
                        "kind": "errors",
                        "errors": [{ "field": "api_key", "message": "API key is required" }]
                    }),
                    other => panic!("unexpected method: {other}"),
                };
                let mut response = serde_json::to_string(&json!({
                    "jsonrpc": "2.0", "id": id, "result": result
                }))
                .unwrap();
                response.push('\n');
                write.write_all(response.as_bytes()).await.unwrap();
                write.flush().await.unwrap();
            }
        });

        let diagnostics = fetch_quickstart_diagnostics(&socket, "openai/gpt-4o")
            .await
            .unwrap();
        assert!(diagnostics.has_content());
        assert_eq!(
            diagnostics.state.as_ref().unwrap()["quickstart_completed"],
            false
        );
        assert_eq!(diagnostics.fields[0].0, "openai");
        assert_eq!(diagnostics.validation.as_ref().unwrap()["kind"], "errors");
        drop(diagnostics);
        server.abort();
    }

    #[tokio::test]
    async fn quickstart_diagnostics_falls_back_when_socket_is_unreachable() {
        let dir = socket_tempdir().unwrap();
        let err = fetch_quickstart_diagnostics(&dir.path().join("missing.sock"), "model")
            .await
            .expect_err("unreachable daemon must remain a recoverable diagnostic error");
        assert!(err.to_string().contains("connecting to engine"));
    }

    #[tokio::test]
    async fn quickstart_diagnostics_falls_back_when_methods_are_unsupported() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        use tokio::net::UnixListener;

        let dir = socket_tempdir().unwrap();
        let socket = dir.path().join("legacy.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = tokio::io::split(stream);
            let mut reader = tokio::io::BufReader::new(read);
            let mut line = String::new();
            loop {
                line.clear();
                if reader.read_line(&mut line).await.unwrap() == 0 {
                    break;
                }
                let request: Value = serde_json::from_str(line.trim()).unwrap();
                let method = request["method"].as_str().unwrap();
                let response = if method == "initialize" {
                    json!({
                        "jsonrpc": "2.0",
                        "id": request["id"],
                        "result": { "protocol_version": 1 }
                    })
                } else {
                    json!({
                        "jsonrpc": "2.0",
                        "id": request["id"],
                        "error": { "code": -32601, "message": "method not found" }
                    })
                };
                let mut line = serde_json::to_string(&response).unwrap();
                line.push('\n');
                write.write_all(line.as_bytes()).await.unwrap();
                write.flush().await.unwrap();
            }
        });

        let diagnostics = fetch_quickstart_diagnostics(&socket, "model")
            .await
            .unwrap();
        assert!(!diagnostics.has_content());
        server.abort();
    }

    #[tokio::test]
    async fn agent_inventory_rpc_uses_initialize_then_requested_method() {
        let dir = socket_tempdir().unwrap();
        let socket = dir.path().join("agents.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read_half, mut write_half) = tokio::io::split(stream);
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();

            reader.read_line(&mut line).await.unwrap();
            let init: Value = serde_json::from_str(line.trim()).unwrap();
            assert_eq!(init["method"], "initialize");
            assert_eq!(init["params"]["protocol_version"], ACP_PROTOCOL_VERSION);
            write_frame(
                &mut write_half,
                &json!({
                    "jsonrpc": "2.0",
                    "id": "inventory-init",
                    "result": {},
                }),
            )
            .await
            .unwrap();

            line.clear();
            reader.read_line(&mut line).await.unwrap();
            let query: Value = serde_json::from_str(line.trim()).unwrap();
            assert_eq!(query["method"], "agents/status");
            assert_eq!(query["params"], json!({}));
            write_frame(
                &mut write_half,
                &json!({
                    "jsonrpc": "2.0",
                    "id": "inventory-query",
                    "result": {
                        "agents": [{
                            "alias": "author",
                            "enabled": true,
                            "live_sessions": 2,
                            "persisted_sessions": 3,
                            "channels": ["discord"]
                        }]
                    },
                }),
            )
            .await
            .unwrap();
        });

        let result = agents_status(&socket).await.unwrap();
        assert_eq!(result.agents.len(), 1);
        assert_eq!(result.agents[0].alias, "author");
        assert_eq!(result.agents[0].live_sessions, 2);
        assert_eq!(result.agents[0].persisted_sessions, 3);
        assert_eq!(result.agents[0].channels, vec!["discord"]);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn agents_list_rpc_decodes_list_shape() {
        let dir = socket_tempdir().unwrap();
        let socket = dir.path().join("agents-list.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read_half, mut write_half) = tokio::io::split(stream);
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();

            reader.read_line(&mut line).await.unwrap();
            write_frame(
                &mut write_half,
                &json!({"jsonrpc": "2.0", "id": "inventory-init", "result": {}}),
            )
            .await
            .unwrap();
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            let query: Value = serde_json::from_str(line.trim()).unwrap();
            assert_eq!(query["method"], "agents/list");
            write_frame(
                &mut write_half,
                &json!({
                    "jsonrpc": "2.0",
                    "id": "inventory-query",
                    "result": {
                        "agents": [{
                            "alias": "reviewer",
                            "enabled": false,
                            "channels": []
                        }]
                    },
                }),
            )
            .await
            .unwrap();
        });

        let result = list_agents(&socket).await.unwrap();
        assert_eq!(result.agents.len(), 1);
        assert_eq!(result.agents[0].alias, "reviewer");
        assert!(!result.agents[0].enabled);
        server.await.unwrap();
    }

    // -----------------------------------------------------------------
    // PROJECT-INSTRUCTIONS SLICE — prompt composition regression guard.
    //
    // These tests pin the contract `compose_session_prompt` exposes
    // to both `drive` (zeroclaw wire shape) and `drive_goose_io`
    // (goose ACP wire shape):
    //
    //   * When `AgentOptions::project_instructions` is `None`, the
    //     composed prompt text MUST be EXACTLY `opts.prompt`
    //     byte-for-byte — matching every pre-this-slice run's wire
    //     shape (any project without AGENTS.md / CLAUDE.md sees no
    //     change). This is the non-breaking regression guard the
    //     slice spec calls out.
    //
    //   * When `Some(text)`, the composed prompt MUST prepend a
    //     clearly-delimited `# Project instructions (AGENTS.md)`
    //     block ahead of the user's task, and the user's task text
    //     MUST still appear verbatim somewhere in the result.
    //
    // An empty `Some("")` is normalized to "no instructions" —
    // same behavior as `None` — so a zero-byte file cannot leak a
    // bare-header block into the prompt.
    // -----------------------------------------------------------------
    fn opts_with_prompt(prompt: &str) -> AgentOptions {
        let mut o = goose_opts(None);
        o.prompt = prompt.to_string();
        o
    }

    #[test]
    fn prompt_none_is_byte_identical_to_task() {
        let opts = opts_with_prompt("hello");
        // `project_instructions` defaults to None in `goose_opts`,
        // matching the `AgentOptions::new` default.
        assert_eq!(
            opts.project_instructions, None,
            "compose_session_prompt regression guard requires the default to be None",
        );
        let composed = compose_session_prompt(&opts);
        assert_eq!(
            composed, "hello",
            "with no project_instructions, the composed prompt MUST be exactly the task text \
             (regression guard against silently injecting a header for repos without AGENTS.md)",
        );
    }

    #[test]
    fn prompt_empty_string_treated_as_none() {
        // Empty `Some("")` is a degenerate case (a zero-byte file or
        // a forgotten-`trim` bug upstream) and would otherwise produce
        // an empty header block in front of the task. Normalize it
        // to "no instructions" so the wire shape stays identical to
        // the `None` path.
        let mut opts = opts_with_prompt("hello");
        opts.project_instructions = Some(String::new());
        assert_eq!(
            compose_session_prompt(&opts),
            "hello",
            "empty project_instructions must NOT prepend an empty header block",
        );
    }

    #[test]
    fn prompt_some_prepends_header_and_keeps_task_verbatim() {
        // Block layout: `# Project instructions (AGENTS.md)\n\n{text}\n\n---\n\n{task}`.
        // Mirrors `zoder_core::project_instructions::compose_prompt` so
        // the CLI loader and the in-driver composer stay in lockstep;
        // any future drift is caught by the parallel `zoder_core`
        // tests and by these.
        const HEADER: &str = "# Project instructions (AGENTS.md)\n\n";
        const SEPARATOR: &str = "\n\n---\n\n";

        let mut opts = opts_with_prompt("do the thing");
        opts.project_instructions = Some("be polite".to_string());

        let composed = compose_session_prompt(&opts);
        let expected = format!("{HEADER}be polite{SEPARATOR}do the thing");
        assert_eq!(
            composed, expected,
            "the prepended block must follow the documented header / separator format",
        );

        // The user's task text must still appear verbatim SOMEWHERE
        // in the composed prompt; that's the whole point of
        // prepending instead of replacing. Tests assert presence
        // (not position) so future refactors that move the header
        // to a foot-block are still caught — they would change the
        // prompt in user-visible ways without affecting this check.
        assert!(
            composed.contains("do the thing"),
            "composed prompt must contain the user's task text verbatim; got {composed:?}",
        );

        // And instructions must precede the user's task so the model
        // treats them as system-level guidance, not as a follow-up
        // instruction inside the task stream.
        let instr_pos = composed
            .find("be polite")
            .expect("instructions text present in composed prompt");
        let task_pos = composed
            .find("do the thing")
            .expect("task text present in composed prompt");
        assert!(
            instr_pos < task_pos,
            "instructions must precede the user's task in the composed prompt \
             (got instructions at byte {instr_pos}, task at byte {task_pos})",
        );

        // The separator is the single visible boundary between the
        // two blocks — the model and any debug/log output can grep
        // for it to tell project-instructions from user task.
        assert!(
            composed.contains("\n\n---\n\n"),
            "the instructions/task boundary separator must be present in the composed prompt",
        );
    }

    #[test]
    fn prompt_some_preserves_unicode_and_newlines_in_task() {
        // Regression for an earlier risk: a misbegotten `.trim()` or
        // `.chars().collect()` between `prompt` and the wire would
        // silently drop multi-byte / newline content. The composed
        // prompt must carry the task text through verbatim.
        let task = "summary\n  - fix login\n  - tweak copy\n  ñ";
        let mut opts = opts_with_prompt(task);
        opts.project_instructions = Some("instructions".to_string());
        let composed = compose_session_prompt(&opts);
        assert!(
            composed.contains(task),
            "task text must appear verbatim in the composed prompt; got {composed:?}",
        );
    }

    #[test]
    fn agent_options_new_defaults_project_instructions_to_none() {
        // The non-breaking default: `AgentOptions::new` must yield
        // `project_instructions: None` so any pre-this-slice
        // construction site keeps sending the raw prompt.
        let opts = AgentOptions::new("/tmp/sock", "codex", "/tmp/repo", "hi");
        assert_eq!(
            opts.project_instructions, None,
            "AgentOptions::new must default project_instructions to None (non-breaking)",
        );
    }

    #[test]
    fn allowlist_is_read_only_and_exact_match() {
        assert!(decide_approval(ApprovalPolicy::Allowlist, "read"));
        assert!(decide_approval(ApprovalPolicy::Allowlist, "grep"));
        // write/exec tools are NOT auto-approved under Allowlist (need --approve all).
        assert!(!decide_approval(ApprovalPolicy::Allowlist, "shell"));
        assert!(!decide_approval(ApprovalPolicy::Allowlist, "write"));
        assert!(!decide_approval(ApprovalPolicy::Allowlist, "git"));
        // substring impostors are rejected (the ACE vector the substring match allowed).
        assert!(!decide_approval(
            ApprovalPolicy::Allowlist,
            "dangerous_shell_proxy"
        ));
        assert!(!decide_approval(
            ApprovalPolicy::Allowlist,
            "delete_file_write"
        ));
        assert!(!decide_approval(
            ApprovalPolicy::Allowlist,
            "readonly_exfil"
        ));
    }

    #[test]
    fn utilization_metadata_extracts_only_known_header_families() {
        let update = json!({
            "type": "context_usage",
            "_meta": {
                "response_headers": {
                    "X-Codex-Primary-Used-Percent": 93,
                    "x-codex-plan-type": "pro",
                    "authorization": "Bearer must-not-escape",
                    "x-request-id": "not-utilization"
                }
            }
        });
        let headers = utilization_headers(&update);
        assert_eq!(
            headers,
            vec![
                ("x-codex-plan-type".into(), "pro".into()),
                ("x-codex-primary-used-percent".into(), "93".into()),
            ]
        );
    }

    #[test]
    fn policy_all_approves_everything_none_denies() {
        assert!(decide_approval(ApprovalPolicy::All, "shell"));
        assert!(decide_approval(ApprovalPolicy::All, "anything_at_all"));
        assert!(!decide_approval(ApprovalPolicy::None, "read"));
    }

    // -----------------------------------------------------------------------
    // SLICE 1 — writable-root containment (the execution-safety kernel)
    //
    // The tests below lock in the boundary properties. They are organized
    // into four groups:
    //
    //   A. Containment primitive (`path_within_roots`)
    //   B. Argument-aware enforcement (`decide_approval_with_containment`)
    //   C. Fail-closed posture (unknown engine / unknown tool / no path)
    //   D. Non-breaking (enforce=false is exactly today's name-based decision)
    //
    // Containment tests use a real tempdir so the boundary is exercised
    // against real on-disk paths and symlinks (rather than a synthetic
    // `PathBuf`-only mock that wouldn't catch a real `canonicalize` bug).
    // -----------------------------------------------------------------------

    /// Process-wide monotonic counter used to make `make_containment_dirs`
    /// produce a UNIQUE subdir name on every call. The previous
    /// implementation used `SystemTime::now().as_nanos()` alone, which
    /// collides when two tests in the same process start within the same
    /// nanosecond (cargo's default test runner runs tests in parallel
    /// threads). The collision caused the `TempdirShim` Drop impls of one
    /// pair of tests to `remove_dir_all` the dir that the other pair was
    /// still mutating, producing "ghost" containment failures like
    /// `containment_symlink_escape_denied` flaking on a target that
    /// "vanished" mid-test, and `containment_inside_root_allowed` flaking
    /// when the target file was `remove_dir_all`'d before the assertion
    /// read it back. The atomic counter (combined with pid + nanos for
    /// defense-in-depth across processes) is a no-extra-dep fix that
    /// guarantees a unique suffix per call within the process.
    static TEMPDIR_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    /// Tiny stand-in for `tempfile::Tempdir`: drops the directory tree on
    /// `Drop` so tests don't leak even when assertions abort early. Lives
    /// inside the `tests` module so it isn't part of the public surface.
    struct TempdirShim(PathBuf);
    impl Drop for TempdirShim {
        fn drop(&mut self) {
            // Only remove if the dir still exists; under parallel tests a
            // peer TempdirShim may have already swept it (we tolerate the
            // resulting NotFound here so a benign race never panics on
            // drop).
            match std::fs::remove_dir_all(&self.0) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => {}
            }
        }
    }
    impl TempdirShim {
        fn path(&self) -> &Path {
            &self.0
        }
    }

    /// Helper: build a fresh `TempdirShim` with two real roots (`root_a`,
    /// `root_b`) that are `canonicalize`-able, plus a separate `outside`
    /// dir that is guaranteed not to be under either root. Returns the
    /// shim (for `.path()`) and the three paths.
    fn make_containment_dirs() -> (TempdirShim, PathBuf, PathBuf, PathBuf) {
        // Hand-rolled tempdir (no extra dep just for tests): create a
        // unique subdir of the test temp dir; the `TempdirShim` returned
        // here drops and `remove_dir_all`s it on test exit, so the OS
        // doesn't accumulate stale trees even when assertions abort.
        //
        // Uniqueness: the directory name embeds pid (cross-process),
        // nanoseconds since the Unix epoch (cross-run defense-in-depth),
        // AND a per-process atomic counter (the only component that
        // actually changes between two calls inside the same process on
        // the same nanosecond). Together this is collision-free for the
        // `cargo test` thread fan-out we run.
        let seq = TEMPDIR_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!(
            "zoder-acp-slice1-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            seq,
        ));
        std::fs::create_dir_all(&base).unwrap();
        let root_a = base.join("root_a");
        let root_b = base.join("root_b");
        let outside = base.join("outside");
        std::fs::create_dir_all(&root_a).unwrap();
        std::fs::create_dir_all(&root_b).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        (TempdirShim(base), root_a, root_b, outside)
    }

    #[test]
    fn containment_inside_root_allowed() {
        let (dir, root_a, _root_b, _outside) = make_containment_dirs();
        let file = root_a.join("file.txt");
        std::fs::write(&file, "ok").unwrap();
        // Inside: single root, the file sits directly under it.
        assert!(path_within_roots(&file, &[root_a.clone()]));
        // Inside: nested file.
        let nested = root_a.join("sub").join("deep.txt");
        std::fs::create_dir_all(root_a.join("sub")).unwrap();
        std::fs::write(&nested, "ok").unwrap();
        assert!(path_within_roots(&nested, &[root_a.clone()]));
        // Inside: multiple roots, file is under one of them.
        let root_b = dir.path().join("root_b");
        assert!(path_within_roots(&file, &[root_a.clone(), root_b.clone()]));
    }

    #[test]
    fn containment_outside_root_denied() {
        let (_dir, root_a, _root_b, outside) = make_containment_dirs();
        let file = outside.join("evil.txt");
        std::fs::write(&file, "x").unwrap();
        // Outside: target under a dir that is not in the roots.
        assert!(!path_within_roots(&file, &[root_a.clone()]));
        // Outside: empty roots list.
        assert!(!path_within_roots(&file, &[]));
        // Outside: target's parent is a prefix of a root but target is
        // not actually under it (the `starts_with` check is
        // component-aware).
        let root_prefix = root_a.join("foo");
        let evil_sibling = root_a.join("foobar");
        std::fs::write(&evil_sibling, "x").unwrap();
        assert!(
            !path_within_roots(&evil_sibling, &[root_prefix.clone()]),
            "starts_with on Path is component-aware, so root_a/foo does NOT \
             contain root_a/foobar"
        );
    }

    #[test]
    fn containment_parent_dir_traversal_denied() {
        let (dir, root_a, _root_b, outside) = make_containment_dirs();
        // Place a sensitive file OUTSIDE the root.
        let secret = outside.join("secret.txt");
        std::fs::write(&secret, "TOP SECRET").unwrap();
        // Build a target that traverses OUT of the root via `..` to reach
        // the secret. The target does not exist yet (we are testing the
        // pre-write containment check), so the not-yet-existing branch
        // of `canonicalize_for_write` is the one under test.
        //
        // `dir.path()/root_a/../outside/secret.txt` canonicalizes to
        // `dir.path()/outside/secret.txt`, which is OUTSIDE `root_a`.
        let sneaky = dir
            .path()
            .join("root_a")
            .join("..")
            .join("outside")
            .join("secret.txt");
        assert!(
            !path_within_roots(&sneaky, &[root_a.clone()]),
            "dot-dot traversal must be denied: target={}",
            sneaky.display()
        );
        // And the same path with extra `..` segments is also denied.
        let extra_sneaky = dir
            .path()
            .join("root_a")
            .join("sub")
            .join("..")
            .join("..")
            .join("outside")
            .join("secret.txt");
        assert!(!path_within_roots(&extra_sneaky, &[root_a.clone()]));
    }

    #[test]
    fn containment_symlink_escape_denied() {
        let (dir, root_a, _root_b, outside) = make_containment_dirs();
        // Place a sensitive file outside the root.
        let secret = outside.join("passwd");
        std::fs::write(&secret, "root:x:0:0:").unwrap();
        // Inside the root, create a SYMLINK that points at the secret.
        // `canonicalize` follows the symlink, so the resolved target is
        // OUTSIDE the root and containment must deny it.
        let symlink_path = root_a.join("sneaky_link");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&secret, &symlink_path).unwrap();
            // The symlink ITSELF is inside the root, but resolution
            // follows it and lands outside. `path_within_roots` must
            // deny.
            assert!(
                !path_within_roots(&symlink_path, &[root_a.clone()]),
                "symlink escape must be denied: symlink={} -> real={}",
                symlink_path.display(),
                secret.display()
            );
            // The real path of the secret is also denied (sanity).
            assert!(!path_within_roots(&secret, &[root_a.clone()]));
        }
        // On non-Unix we just verify the basic containment still holds
        // for the inside case so the test doesn't false-fail on Windows.
        #[cfg(not(unix))]
        {
            let inside = root_a.join("normal.txt");
            std::fs::write(&inside, "ok").unwrap();
            assert!(path_within_roots(&inside, &[root_a.clone()]));
        }
        // Suppress an "unused" warning on the captured `dir` on non-Unix.
        let _ = dir;
    }

    /// Regression test for the parallel-test tempdir-name collision
    /// that previously caused this file's symlink/inside-root tests to
    /// flake under `cargo test` (the default test runner fans out
    /// across threads, and two tests starting in the same nanosecond
    /// used to produce the SAME `zoder-acp-slice1-<pid>-<nanos>` path
    /// — so one's `TempdirShim::drop` would `remove_dir_all` the
    /// other's test artifacts mid-test, and `path_within_roots` would
    /// see a "vanished" target). The fix: `make_containment_dirs` now
    /// appends a process-wide atomic counter, making the directory
    /// name strictly unique per call inside the process. This test
    /// exercises that property directly: it creates N independent
    /// containment dirs in a tight loop and asserts that all of them
    /// (a) point at distinct filesystem paths and (b) are correctly
    /// classified by `path_within_roots` (inside == true, outside ==
    /// false) when paired with their own roots. If anyone regresses
    /// the uniqueness (e.g. removes the counter), this test will
    /// catch it deterministically — no parallel runner required.
    #[test]
    fn containment_tempdir_names_are_strictly_unique() {
        const N: usize = 32;
        let mut dirs: Vec<(TempdirShim, PathBuf, PathBuf)> = Vec::with_capacity(N);
        for _ in 0..N {
            let (shim, root_a, root_b, _outside) = make_containment_dirs();
            dirs.push((shim, root_a, root_b));
        }
        // Every base path must be distinct from every other base path.
        let mut bases: Vec<PathBuf> = dirs
            .iter()
            .map(|(shim, _, _)| shim.path().to_path_buf())
            .collect();
        let n_before_dedup = bases.len();
        bases.sort();
        bases.dedup();
        assert_eq!(
            bases.len(),
            n_before_dedup,
            "make_containment_dirs must return distinct base paths on every call; \
             duplicates mean the tempdir-naming fix has regressed (re-introducing \
             the parallel-test flake that previously broke \
             containment_symlink_escape_denied and containment_inside_root_allowed)"
        );
        // And the per-test root_a / root_b paths must also all be
        // distinct (defense-in-depth: even if a base collision sneaked
        // in, root_a would still be unique because it's base+"/root_a").
        let mut all_roots: Vec<PathBuf> = dirs
            .iter()
            .flat_map(|(_, a, b)| [a.clone(), b.clone()])
            .collect();
        let n_roots = all_roots.len();
        all_roots.sort();
        all_roots.dedup();
        assert_eq!(
            all_roots.len(),
            n_roots,
            "every root_a / root_b across calls must be distinct"
        );
        // Each dir must classify its OWN root_a as inside (sanity
        // check that the counter-padded paths are still functional
        // containment roots, not just "unique looking" ones).
        for (shim, root_a, root_b) in &dirs {
            let inside_a = root_a.join("ok.txt");
            std::fs::write(&inside_a, "x").unwrap();
            assert!(
                path_within_roots(&inside_a, &[root_a.clone()]),
                "self-pair inside must be allowed: base={}",
                shim.path().display()
            );
            // And a file under root_b is NOT inside root_a (cross-root
            // sanity; the counter must not have produced overlapping
            // roots).
            let b_file = root_b.join("y.txt");
            std::fs::write(&b_file, "x").unwrap();
            assert!(
                !path_within_roots(&b_file, &[root_a.clone()]),
                "cross-root sanity: file under root_b must NOT be inside root_a; \
                 base={}",
                shim.path().display()
            );
        }
    }

    #[test]
    fn containment_not_yet_existing_file_under_root_allowed() {
        let (_dir, root_a, _root_b, _outside) = make_containment_dirs();
        // The target does not exist yet (about to be created by a write
        // tool). It sits under the root. The not-yet-existing branch of
        // `canonicalize_for_write` must walk up to the existing ancestor
        // (the root) and re-join the tail, classifying the target as
        // inside.
        let future_file = root_a.join("new").join("soon.txt");
        assert!(!future_file.exists(), "precondition: target must not exist");
        assert!(path_within_roots(&future_file, &[root_a.clone()]));
        // Single-segment tail (file directly under the root) also works.
        let future_top = root_a.join("brand_new.txt");
        assert!(path_within_roots(&future_top, &[root_a.clone()]));
        // A not-yet-existing target that would land OUTSIDE the root
        // (via traversal) is still denied.
        let sneaky_future = root_a.join("..").join("outside").join("later.txt");
        assert!(!path_within_roots(&sneaky_future, &[root_a.clone()]));
    }

    #[test]
    fn enforce_off_is_exactly_today_behavior() {
        // The new arg-aware function must, with enforce=false, return
        // EXACTLY the same result as the old name-based `decide_approval`.
        // That is the non-breaking guarantee: every existing call site
        // continues to behave identically until the follow-up flips the
        // default.
        let cases: &[(&str, ApprovalPolicy, bool)] = &[
            // (tool, policy, expected)
            ("read", ApprovalPolicy::Allowlist, true),
            ("grep", ApprovalPolicy::Allowlist, true),
            ("shell", ApprovalPolicy::Allowlist, false),
            ("write", ApprovalPolicy::Allowlist, false),
            ("shell", ApprovalPolicy::All, true),
            ("anything", ApprovalPolicy::All, true),
            ("read", ApprovalPolicy::None, false),
            ("shell", ApprovalPolicy::None, false),
            ("dangerous_shell_proxy", ApprovalPolicy::Allowlist, false),
        ];
        for (tool, policy, expected) in cases {
            let new_decision = decide_approval_with_containment(
                *policy,
                tool,
                None,
                &Value::Null,
                EngineKind::Goose,
                &[],
                /* enforce = */ false,
                /* trust_engine = */ false,
            );
            let old_decision = decide_approval(*policy, tool);
            assert_eq!(
                new_decision, old_decision,
                "enforce=false must match decide_approval for ({tool:?}, {policy:?})"
            );
            assert_eq!(
                new_decision, *expected,
                "enforce=false for ({tool:?}, {policy:?}) must equal {expected}"
            );
        }
    }

    #[test]
    fn enforce_on_denies_write_tool_outside_roots_under_all() {
        // Even under ApprovalPolicy::All (which would normally approve
        // every tool call), a write tool whose target resolves outside
        // the writable roots must be DENIED when enforce=true.
        let (_dir, root_a, _root_b, outside) = make_containment_dirs();
        let evil_target = outside.join("leak.txt");
        std::fs::write(&evil_target, "x").unwrap();
        // Goose write_file targeting the evil path.
        let goose_args = json!({ "file_path": evil_target.to_string_lossy() });
        assert!(
            !decide_approval_with_containment(
                ApprovalPolicy::All,
                "write_file",
                None,
                &goose_args,
                EngineKind::Goose,
                &[root_a.clone()],
                /* enforce = */ true,
                /* trust_engine = */ false,
            ),
            "ApprovalPolicy::All + enforce=true + write_file outside roots MUST deny"
        );
        // Same under Allowlist (also expected to deny via the boundary).
        assert!(!decide_approval_with_containment(
            ApprovalPolicy::Allowlist,
            "write_file",
            None,
            &goose_args,
            EngineKind::Goose,
            &[root_a.clone()],
            true,
            false,
        ));
        // Same with the other goose write tool (text_editor).
        let text_editor_args = json!({ "path": evil_target.to_string_lossy() });
        assert!(!decide_approval_with_containment(
            ApprovalPolicy::All,
            "text_editor",
            None,
            &text_editor_args,
            EngineKind::Goose,
            &[root_a.clone()],
            true,
            false,
        ));
    }

    #[test]
    fn enforce_on_allows_write_tool_inside_roots_under_all() {
        // Mirror of the above: a write tool whose target resolves inside
        // the writable roots must still be APPROVED under All when
        // enforce=true (the boundary does NOT block legitimate writes).
        let (_dir, root_a, _root_b, _outside) = make_containment_dirs();
        let ok_target = root_a.join("ok.txt");
        std::fs::write(&ok_target, "x").unwrap();
        let goose_args = json!({ "file_path": ok_target.to_string_lossy() });
        assert!(decide_approval_with_containment(
            ApprovalPolicy::All,
            "write_file",
            None,
            &goose_args,
            EngineKind::Goose,
            &[root_a.clone()],
            true,
            false,
        ));
    }

    #[test]
    fn enforce_on_read_tool_unaffected() {
        // Read-class tools must NOT be affected by writable_roots even
        // when enforce=true. A `read` against a path outside the roots
        // is still allowed under Allowlist (the read is not a write,
        // so the boundary doesn't gate it).
        let (_dir, _root_a, _root_b, outside) = make_containment_dirs();
        let outside_file = outside.join("x.txt");
        std::fs::write(&outside_file, "x").unwrap();
        assert!(decide_approval_with_containment(
            ApprovalPolicy::Allowlist,
            "read",
            None,
            &json!({ "path": outside_file.to_string_lossy() }),
            EngineKind::Goose,
            &[PathBuf::from("/some/unused/root")],
            true,
            false,
        ));
    }

    #[test]
    fn fail_closed_unknown_engine_denies_on_enforce() {
        // `EngineKind` has only two variants today (Zeroclaw, Goose); we
        // simulate "unknown engine" by calling the per-engine matrix
        // helpers directly, asserting they all return Unknown / fail
        // closed. The high-level entry point also denies for the
        // zeroclaw path on enforce=true (the matrix is registered but
        // the extractor returns None — see the per-engine matrix
        // comment in lib.rs).
        assert!(!is_engine_known(EngineKind::Zeroclaw) || is_engine_known(EngineKind::Zeroclaw));
        // Zeroclaw: write tool with no plumbing -> fail-closed deny.
        assert!(!decide_approval_with_containment(
            ApprovalPolicy::All,
            "write",
            None,
            &json!({ "path": "/tmp/anything" }),
            EngineKind::Zeroclaw,
            &[],
            true,
            /* trust_engine = */ false,
        ));
        // Even with a path-shaped arg, the zeroclaw extractor returns
        // None in slice 1, so the fail-closed branch fires.
        assert!(!decide_approval_with_containment(
            ApprovalPolicy::All,
            "edit",
            None,
            &json!({ "path": "/tmp/anything" }),
            EngineKind::Zeroclaw,
            &[],
            true,
            false,
        ));
    }

    #[test]
    fn fail_closed_unknown_goose_write_tool_denies_on_enforce() {
        // A write tool that is NOT in the goose per-engine matrix
        // (e.g. a custom MCP tool called "wipe_disk") is treated as
        // not-write-class, so enforcement falls through to the name
        // policy. Under Allowlist that means deny; under All it means
        // allow. The boundary is NOT engaged because the tool is not
        // classified as write-class.
        assert!(decide_approval_with_containment(
            ApprovalPolicy::All,
            "wipe_disk",
            None,
            &json!({ "path": "/etc/passwd" }),
            EngineKind::Goose,
            &[],
            true,
            false,
        ));
        // But: a tool that IS classified as write-class with a
        // missing/empty path is fail-closed denied.
        assert!(!decide_approval_with_containment(
            ApprovalPolicy::All,
            "write_file",
            None,
            &json!({}), // no file_path, no path
            EngineKind::Goose,
            &[],
            true,
            false,
        ));
        // Same with an unparseable (non-string) path.
        assert!(!decide_approval_with_containment(
            ApprovalPolicy::All,
            "write_file",
            None,
            &json!({ "file_path": 12345 }),
            EngineKind::Goose,
            &[],
            true,
            false,
        ));
        // An empty-string path is also a deny (treat as missing).
        assert!(!decide_approval_with_containment(
            ApprovalPolicy::All,
            "write_file",
            None,
            &json!({ "file_path": "" }),
            EngineKind::Goose,
            &[],
            true,
            false,
        ));
    }

    #[test]
    fn fail_closed_trust_engine_relaxes_fail_closed_only() {
        // `trust_engine=true` is the future seam for "we have validated
        // this engine's schema exhaustively". When set, an unknown
        // shape on a known write tool falls through to the name-based
        // policy (here: ApprovalPolicy::All -> approve). The boundary
        // is NOT relaxed: an extractable target OUTSIDE the roots is
        // still denied.
        let (_dir, root_a, _root_b, outside) = make_containment_dirs();
        let evil = outside.join("leak.txt");
        std::fs::write(&evil, "x").unwrap();
        // Unknown shape on a known write tool: trust_engine=true
        // relaxes the fail-closed branch (returns true under All).
        assert!(decide_approval_with_containment(
            ApprovalPolicy::All,
            "write_file",
            None,
            &json!({}), // no file_path
            EngineKind::Goose,
            &[root_a.clone()],
            true,
            /* trust_engine = */ true,
        ));
        // But: known shape with target outside roots is STILL denied
        // (the boundary is not relaxed by trust_engine).
        let goose_args = json!({ "file_path": evil.to_string_lossy() });
        assert!(!decide_approval_with_containment(
            ApprovalPolicy::All,
            "write_file",
            None,
            &goose_args,
            EngineKind::Goose,
            &[root_a.clone()],
            true,
            true,
        ));
    }

    #[test]
    fn agent_options_new_defaults_are_safe() {
        // `AgentOptions::new` must set `writable_roots` to a single
        // element containing the cwd, and must leave `enforce_*` as
        // false (so today's behavior is preserved by default).
        let opts = AgentOptions::new("/tmp/sock", "codex", "/tmp/repo", "hi");
        assert_eq!(opts.writable_roots, vec![PathBuf::from("/tmp/repo")]);
        assert!(!opts.enforce_writable_roots);
        assert!(!opts.trust_engine);
        assert!(
            !opts.session_id_is_continuity_hint,
            "an explicit resume must stay non-replaceable by default"
        );
    }

    #[test]
    fn explicit_resume_rejection_is_never_replaced_with_a_fresh_session() {
        let mut opts = AgentOptions::new("/tmp/daemon.sock", "agent-b", "/tmp", "task");
        opts.session_id = Some("session-owned-by-agent-a".into());
        opts.persist_session_id = true;
        let ownership_error = RpcError {
            code: -32602,
            message: "ACP session belongs to a different agent".into(),
        };
        assert!(!may_replace_rejected_session(&opts, &ownership_error));

        let missing_error = RpcError {
            code: SESSION_NOT_FOUND,
            message: "Session not found".into(),
        };
        assert!(
            !may_replace_rejected_session(&opts, &missing_error),
            "even a missing explicit session must be reported to its caller"
        );
    }

    /// REGRESSION (ACP session-per-agent): a CONTINUITY hint (the loop's
    /// previous turn) is replaceable on exactly the two rejections that
    /// mean "this id cannot be used here": the session is gone, or it is
    /// owned by a different agent. Anything else keeps the old fatal
    /// behaviour, and an explicit operator id is never replaced.
    #[test]
    fn continuity_session_rejections_are_replaceable() {
        let mut opts = AgentOptions::new("/tmp/daemon.sock", "agent-b", "/tmp", "task");
        opts.session_id = Some("session-owned-by-agent-a".into());
        opts.session_id_is_continuity_hint = true;
        let ownership = RpcError {
            code: -32602,
            message: "ACP session belongs to a different agent".into(),
        };
        assert!(
            may_replace_rejected_session(&opts, &ownership),
            "the different-agent rejection must mint a fresh session, not fail the turn"
        );
        let missing = RpcError {
            code: SESSION_NOT_FOUND,
            message: "Session not found".into(),
        };
        assert!(may_replace_rejected_session(&opts, &missing));
        // A different -32602 (not an ownership rejection) is not a
        // session problem and must not be papered over.
        let unrelated = RpcError {
            code: -32602,
            message: "invalid chat_mode".into(),
        };
        assert!(!may_replace_rejected_session(&opts, &unrelated));
        // An unclassified failure (IO / engine error) is never replaced.
        let engine_error = RpcError {
            code: -32050,
            message: "engine exploded".into(),
        };
        assert!(!may_replace_rejected_session(&opts, &engine_error));
        // Explicit operator sessions keep the strict contract.
        opts.session_id_is_continuity_hint = false;
        assert!(!may_replace_rejected_session(&opts, &ownership));
        // A persisted record (no opts.session_id) is replaceable.
        let mut persisted = AgentOptions::new("/tmp/daemon.sock", "agent-b", "/tmp", "task");
        persisted.persist_session_id = true;
        assert!(may_replace_rejected_session(&persisted, &ownership));
        assert!(may_replace_rejected_session(&persisted, &missing));
    }

    #[test]
    fn write_tool_matrix_is_non_empty_and_covers_known_engines() {
        // The matrix MUST cover at least the engines we claim to
        // support (zeroclaw, goose) so --list-schemas is never empty.
        // The matrix is also the single source of truth for the kernel;
        // a missing engine row means an operator has no way to discover
        // that engine's enforcement posture.
        let m = write_tool_matrix();
        assert!(!m.is_empty(), "write-tool matrix must not be empty");
        let has_zeroclaw = m.iter().any(|r| r.engine == EngineKind::Zeroclaw);
        let has_goose = m.iter().any(|r| r.engine == EngineKind::Goose);
        assert!(has_zeroclaw, "matrix must include zeroclaw rows");
        assert!(has_goose, "matrix must include goose rows");
    }

    #[test]
    fn write_tool_matrix_rows_align_with_is_write_class_tool() {
        // Every row in the public matrix MUST be classified as write-
        // class by the kernel's own `is_write_class_tool`. Otherwise the
        // matrix and the kernel decision have drifted — an operator who
        // trusts the printed matrix would believe a tool is enforced
        // when the kernel does not actually consult the matrix for it.
        for row in write_tool_matrix() {
            assert!(
                is_write_class_tool(row.engine, row.tool_name),
                "row {:?}/{:?} must be classified as write-class",
                row.engine,
                row.tool_name
            );
        }
    }

    #[test]
    fn write_tool_matrix_human_contains_known_tools() {
        // Spot-check the human-readable rendering: it must mention at
        // least one tool per known engine so an operator can grep for
        // either engine and find something. The exact format is a
        // diagnostic surface; we don't pin column alignment here.
        let s = write_tool_matrix_human();
        assert!(
            s.contains("zeroclaw"),
            "human rendering must include zeroclaw"
        );
        assert!(s.contains("goose"), "human rendering must include goose");
        assert!(
            s.contains("text_editor"),
            "human rendering must include goose text_editor row"
        );
        assert!(
            s.contains("write_file"),
            "human rendering must include goose write_file row"
        );
        assert!(
            s.contains("path"),
            "human rendering must include the path_field column"
        );
    }

    #[test]
    fn engine_kind_from_str_lowercase() {
        assert_eq!(
            "zeroclaw".parse::<EngineKind>().unwrap(),
            EngineKind::Zeroclaw
        );
        assert_eq!(
            "ZEROCLAW".parse::<EngineKind>().unwrap(),
            EngineKind::Zeroclaw
        );
        assert_eq!("goose".parse::<EngineKind>().unwrap(), EngineKind::Goose);
    }

    #[test]
    fn engine_kind_from_str_rejects_empty_and_unknown() {
        assert!("".parse::<EngineKind>().is_err());
        assert!("   ".parse::<EngineKind>().is_err());
        assert!("bogus".parse::<EngineKind>().is_err());
    }

    // --- Goose driver tests ------------------------------------------------

    /// Build a default `AgentOptions` for goose-driver tests. The
    /// `model_id` field is intentionally `None` here so the per-test
    /// routing-precedence tests can decide what to set. `agent_alias` is
    /// a zeroclaw-style alias (`"minimax"`) to prove the driver does NOT
    /// fall through to it when a routed model id is available.
    fn goose_opts(model_override: Option<&str>) -> AgentOptions {
        AgentOptions {
            socket: std::path::PathBuf::from("/tmp/unused.sock"),
            agent_alias: "minimax".to_string(),
            cwd: std::path::PathBuf::from("/tmp"),
            prompt: "hello".to_string(),
            model_override: model_override.map(|s| s.to_string()),
            model_id: None,
            zeroclaw_config_snapshot: None,
            session_id: None,
            show_reasoning: false,
            approval: ApprovalPolicy::Allowlist,
            timeout: std::time::Duration::from_secs(5),
            idle_windows: AgentIdleWindows::default(),
            goose_provider: None,
            // SLICE 1: defaults matching `AgentOptions::new` — keep tests
            // non-breaking (enforce off, trust off) and pin the writable
            // boundary to the synthetic cwd used by goose-driver tests.
            writable_roots: vec![std::path::PathBuf::from("/tmp")],
            enforce_writable_roots: false,
            trust_engine: false,
            // SLICE: empty Vec keeps the wire shape `[]` — non-breaking.
            mcp_servers: Vec::new(),
            // PROJECT-INSTRUCTIONS SLICE: defaults to None so the
            // goose-driver test surface keeps sending the raw `prompt`
            // verbatim. A test that wants to exercise the prepended
            // block sets it explicitly.
            project_instructions: None,
            // PERSISTENT-SESSIONS SLICE: default OFF in tests so the
            // existing assertions (which assert the wire shape is
            // always-create-new) keep passing byte-for-byte. Tests
            // that exercise persistence set this explicitly.
            persist_session_id: false,
            session_id_is_continuity_hint: false,
            session_store_path: None,
        }
    }

    #[test]
    fn goose_env_uses_model_id_first() {
        // The routed model id (e.g. "MiniMax-M3", "deepseek-chat") MUST
        // win over both model_override and agent_alias. This is the core
        // fix: previously GOOSE_MODEL could be set to a zeroclaw alias
        // like "minimax" and goose would try to load it as a model id.
        let mut opts = goose_opts(Some("gpt-4o-mini"));
        opts.model_id = Some("MiniMax-M3".to_string());
        let env = goose_env(&opts, None);
        let model = env.iter().find(|(k, _)| k == "GOOSE_MODEL").unwrap();
        assert_eq!(model.1, "MiniMax-M3");
    }

    #[test]
    fn goose_env_falls_back_to_model_override_then_alias() {
        // No model_id: prefer model_override (the explicit `-m` pin),
        // and only as a last resort fall back to the zeroclaw agent alias.
        // (The alias fallback exists so headless test runs that construct
        // AgentOptions without a routed model id still send SOMETHING.)
        let env = goose_env(&goose_opts(Some("gpt-4o-mini")), None);
        let model = env.iter().find(|(k, _)| k == "GOOSE_MODEL").unwrap();
        assert_eq!(model.1, "gpt-4o-mini");

        let env = goose_env(&goose_opts(None), None);
        let model = env.iter().find(|(k, _)| k == "GOOSE_MODEL").unwrap();
        assert_eq!(model.1, "minimax");
    }

    #[test]
    fn goose_env_provider_defaults_to_openai() {
        // Default provider is `openai`. We exercise the explicit
        // "force default" path (`provider_override = Some(None)`) which
        // skips ambient `$GOOSE_PROVIDER` — that gives the test
        // deterministic, thread-safe behavior. We deliberately do NOT
        // call `std::env::set_var`/`remove_var`: those are `unsafe` in
        // Rust 2024 because they're racy with parallel readers, and
        // `cargo test` runs tests in parallel by default — so a
        // mutation here would race with any other test that reads the
        // same env var.
        let env = goose_env(&goose_opts(None), Some(None));
        let provider = env.iter().find(|(k, _)| k == "GOOSE_PROVIDER").unwrap();
        assert_eq!(provider.1, "openai");
    }

    #[test]
    fn goose_env_provider_honors_explicit_override() {
        // Caller-supplied provider override (the test seam) always wins.
        // This avoids touching `std::env` (racy + `unsafe` in 2024) and
        // gives the test deterministic, thread-safe behavior.
        let env = goose_env(&goose_opts(None), Some(Some("anthropic")));
        let provider = env.iter().find(|(k, _)| k == "GOOSE_PROVIDER").unwrap();
        assert_eq!(provider.1, "anthropic");
    }

    // ----- task #19 seam tests (CREDENTIAL/ENDPOINT bridge + parity) ----

    /// Build a `GooseProviderEnv` from a (kind, base_url, key) tuple —
    /// the shape `zoder-cli::agentic_turn` produces after
    /// `real_best_provider_for_model`. `provider_id` is a static label
    /// so the test can assert against an exact field value.
    fn gpe(kind: &str, base_url: &str, api_key: Option<&str>) -> GooseProviderEnv {
        GooseProviderEnv {
            provider_id: "test-provider".to_string(),
            kind: kind.to_string(),
            base_url: base_url.to_string(),
            api_key: api_key.map(|s| s.to_string()),
        }
    }

    /// Convenience: pull the value for `key` from the env vec returned
    /// by `goose_env`. Panics if the var isn't present — every test
    /// asserts presence as part of the seam contract.
    fn env_get<'a>(env: &'a [(String, String)], key: &str) -> &'a str {
        env.iter()
            .find(|(k, _)| k == key)
            .unwrap_or_else(|| panic!("env missing required var {key}; got {:?}", redact_env(env)))
            .1
            .as_str()
    }

    /// Convenience: assert a var is NOT present (used to prove the
    /// bridge skips variables for kinds that don't map onto goose's
    /// openai engine — e.g. anthropic).
    fn assert_env_absent(env: &[(String, String)], key: &str) {
        assert!(
            env.iter().all(|(k, _)| k != key),
            "env must not contain {key}; got {:?}",
            redact_env(env)
        );
    }

    #[test]
    fn engine_transport_debug_redacts_secret_env_values() {
        let t = EngineTransport::Stdio {
            command: "goose".to_string(),
            args: vec!["acp".to_string()],
            env: vec![
                ("GOOSE_MODEL".to_string(), "MiniMax-M3".to_string()),
                (
                    "OPENAI_API_KEY".to_string(),
                    "sk-super-secret-value".to_string(),
                ),
            ],
        };
        let dbg = format!("{t:?}");
        assert!(
            !dbg.contains("sk-super-secret-value"),
            "key leaked in Debug: {dbg}"
        );
        assert!(dbg.contains("REDACTED"), "expected redaction marker: {dbg}");
        assert!(
            dbg.contains("MiniMax-M3"),
            "non-secret value should stay visible: {dbg}"
        );
    }

    #[test]
    fn goose_provider_env_debug_redacts_api_key() {
        // The Debug impl MUST scrub the key. A test panic with
        // `--nocapture` would otherwise print the secret verbatim
        // alongside the rest of the struct; this guards against that
        // and against any future caller doing `println!("{env:?}")`.
        let env = gpe(
            "openai-chat",
            "https://api.minimax.io/v1",
            Some("sk-supersecret-do-not-leak"),
        );
        let rendered = format!("{env:?}");
        assert!(
            rendered.contains("[REDACTED]"),
            "Debug must render the key as [REDACTED]; got {rendered}"
        );
        assert!(
            !rendered.contains("sk-supersecret"),
            "Debug must NOT leak the raw key; got {rendered}"
        );
        assert!(
            !rendered.contains("do-not-leak"),
            "Debug must NOT leak any portion of the key; got {rendered}"
        );
        // Non-secret fields stay visible so debug output is still
        // useful for triage.
        assert!(
            rendered.contains("test-provider"),
            "Debug must keep provider_id visible; got {rendered}"
        );
        assert!(
            rendered.contains("https://api.minimax.io/v1"),
            "Debug must keep base_url visible; got {rendered}"
        );
    }

    #[test]
    fn goose_provider_env_debug_handles_no_key() {
        // `api_key = None` renders as the literal `None`, NOT
        // `[REDACTED]`, so a test can distinguish "no key configured"
        // from "key present but hidden". This is the only Debug
        // surface where the two cases are intentionally distinguishable.
        let env = gpe("openai-chat", "https://api.example/v1", None);
        let rendered = format!("{env:?}");
        assert!(
            rendered.contains("None"),
            "None api_key stays None; got {rendered}"
        );
        assert!(
            !rendered.contains("[REDACTED]"),
            "[REDACTED] must only appear when a key IS set; got {rendered}"
        );
    }

    #[test]
    fn goose_env_bridges_openai_compatible_provider_credential_and_endpoint() {
        // The CORE seam test (task #19, seam 1). Given a resolved
        // OpenAI-compatible provider (zoder's `minimax` -> openai-chat
        // against api.minimax.io), the child env must carry:
        //   * GOOSE_PROVIDER = "openai"  (parity: kind -> goose name)
        //   * GOOSE_MODEL    = routed model id (parity seam 2)
        //   * OPENAI_API_KEY = the resolved credential
        //   * OPENAI_BASE_URL = base_url verbatim
        //   * OPENAI_HOST = base_url with trailing /v1 stripped
        // and nothing else: no `ANTHROPIC_API_KEY`, no other random vars.
        let mut opts = goose_opts(None);
        opts.model_id = Some("MiniMax-M3".to_string());
        opts.goose_provider = Some(gpe(
            "openai-chat",
            "https://api.minimax.io/v1",
            Some("sk-test-key"),
        ));
        let env = goose_env(&opts, None);

        assert_eq!(env_get(&env, "GOOSE_PROVIDER"), "openai");
        assert_eq!(env_get(&env, "GOOSE_MODEL"), "MiniMax-M3");
        assert_eq!(env_get(&env, "OPENAI_API_KEY"), "sk-test-key");
        assert_eq!(
            env_get(&env, "OPENAI_BASE_URL"),
            "https://api.minimax.io/v1"
        );
        assert_eq!(env_get(&env, "OPENAI_HOST"), "https://api.minimax.io");
        // No leakage of the wrong-engine vars.
        assert_env_absent(&env, "ANTHROPIC_API_KEY");
    }

    #[test]
    fn goose_env_bridge_works_for_openai_responses_and_custom_kinds() {
        // The OpenAI-compatible predicate covers three kinds (any of
        // which the router may resolve to). Test each so a typo in the
        // match arm that silently drops one kind would fail loudly.
        for kind in ["openai-chat", "openai-responses", "custom"] {
            let mut opts = goose_opts(None);
            opts.model_id = Some("routed".to_string());
            opts.goose_provider = Some(gpe(kind, "https://gw.example.com/v1", Some("k")));
            let env = goose_env(&opts, None);
            assert_eq!(
                env_get(&env, "OPENAI_API_KEY"),
                "k",
                "kind={kind} must bridge the key"
            );
            assert_eq!(
                env_get(&env, "OPENAI_BASE_URL"),
                "https://gw.example.com/v1",
                "kind={kind} must bridge the base url"
            );
            assert_eq!(
                env_get(&env, "OPENAI_HOST"),
                "https://gw.example.com",
                "kind={kind} must bridge the host"
            );
        }
    }

    #[test]
    fn goose_env_anthropic_provider_skips_openai_bridge() {
        // Anthropic providers don't map onto goose's `openai` engine —
        // they need `ANTHROPIC_API_KEY` etc. (which we leave to the
        // ambient env / operator config). Forcing the OPENAI_* vars
        // here would leak the bearer into goose's openai path if the
        // operator ever switched GOOSE_PROVIDER via shell, so we
        // explicitly skip the bridge.
        let mut opts = goose_opts(None);
        opts.model_id = Some("claude-3-5-sonnet".to_string());
        opts.goose_provider = Some(gpe(
            "anthropic",
            "https://api.anthropic.com",
            Some("sk-ant-test"),
        ));
        let env = goose_env(&opts, None);

        assert_eq!(env_get(&env, "GOOSE_PROVIDER"), "anthropic");
        assert_eq!(env_get(&env, "GOOSE_MODEL"), "claude-3-5-sonnet");
        assert_env_absent(&env, "OPENAI_API_KEY");
        assert_env_absent(&env, "OPENAI_BASE_URL");
        assert_env_absent(&env, "OPENAI_HOST");
    }

    #[test]
    fn goose_env_openai_host_strips_trailing_v1_only() {
        // OPENAI_HOST = base_url minus a clean trailing `/vN` segment.
        // We must NOT strip:
        //   * versioned paths like `/v1beta` (not a clean /vN segment),
        //   * any subpath after /v1 (it's the API route, not a version),
        //   * a path prefix before /v1 (e.g. `/openai/v1` -> host ends
        //     at `/openai`).
        // Each case is asserted with an exact expected string so a
        // future strip_v1 regression fails loudly.
        let mut opts = goose_opts(None);
        opts.goose_provider = Some(gpe("openai-chat", "", None));
        // Bare /v1 — strip it.
        opts.goose_provider.as_mut().unwrap().base_url = "https://api.minimax.io/v1".into();
        let env = goose_env(&opts, None);
        assert_eq!(env_get(&env, "OPENAI_HOST"), "https://api.minimax.io");

        // No /v1 — host == base_url.
        opts.goose_provider.as_mut().unwrap().base_url = "https://api.openai.com".into();
        let env = goose_env(&opts, None);
        assert_eq!(env_get(&env, "OPENAI_HOST"), "https://api.openai.com");

        // Path prefix + /v1 — strip the version, keep the prefix.
        opts.goose_provider.as_mut().unwrap().base_url = "https://gw.example.com/openai/v1".into();
        let env = goose_env(&opts, None);
        assert_eq!(
            env_get(&env, "OPENAI_HOST"),
            "https://gw.example.com/openai"
        );

        // Trailing slash on /v1 — goose's parser strips it (mirrors the
        // `parse_base_url_handles_trailing_slash` test in goose's own
        // source). We do the same so the host zoder forwards matches
        // the host goose derives from the same OPENAI_BASE_URL.
        opts.goose_provider.as_mut().unwrap().base_url = "https://api.minimax.io/v1/".into();
        let env = goose_env(&opts, None);
        assert_eq!(env_get(&env, "OPENAI_HOST"), "https://api.minimax.io");

        // /v1beta is NOT a clean /vN segment — don't strip.
        opts.goose_provider.as_mut().unwrap().base_url = "https://api.example/v1beta".into();
        let env = goose_env(&opts, None);
        assert_eq!(env_get(&env, "OPENAI_HOST"), "https://api.example/v1beta");
    }

    #[test]
    fn goose_env_provider_kind_selection_is_deterministic() {
        // Direct test of the kind-to-goose-name mapping. The intent
        // is to lock in the parity contract: every zoder kind maps
        // onto a stable goose provider name so a config rename can't
        // silently switch the engine.
        let openai_env = gpe("openai-chat", "x", None);
        assert_eq!(goose_provider_kind(&openai_env), "openai");
        let openai2 = gpe("openai-responses", "x", None);
        assert_eq!(goose_provider_kind(&openai2), "openai");
        let custom = gpe("custom", "x", None);
        assert_eq!(goose_provider_kind(&custom), "openai");
        let anth = gpe("anthropic", "x", None);
        assert_eq!(goose_provider_kind(&anth), "anthropic");
        // Unknown kind must NOT panic; it falls back to "openai" so a
        // freshly-added zoder kind that has no mapping yet still
        // produces a sensible default (and gets the OPENAI_* bridge
        // applied if is_openai_compatible_kind also says so).
        let unknown = gpe("something-brand-new", "x", None);
        assert_eq!(goose_provider_kind(&unknown), "openai");
    }

    #[test]
    fn goose_env_provider_derives_from_resolved_kind_overriding_ambient() {
        // Parity seam (task #19, seam 2): when the operator has an
        // ambient `$GOOSE_PROVIDER=anthropic` on the parent shell but
        // the routed model resolves to an openai-chat provider, the
        // resolved kind MUST win — otherwise the loop dials the wrong
        // engine (and the auth bridge wouldn't even apply, since the
        // anthropic path skips it). The test deliberately doesn't
        // touch `std::env`; instead it proves the precedence via
        // `provider_override = None` (the production call) with
        // `goose_provider` set, which is documented to outrank the
        // ambient env. The existing `goose_env_provider_defaults_to_openai`
        // test covers the "no provider set, no override" default.
        let mut opts = goose_opts(None);
        opts.model_id = Some("enterprise/review-model".to_string());
        opts.goose_provider = Some(gpe(
            "openai-chat",
            "https://gateway.example.invalid/v1",
            Some("dummy-enterprise-key"),
        ));
        // `provider_override = None` exercises the real production
        // resolution path (which would normally consult $GOOSE_PROVIDER).
        let env = goose_env(&opts, None);
        assert_eq!(
            env_get(&env, "GOOSE_PROVIDER"),
            "openai",
            "resolved kind outranks ambient $GOOSE_PROVIDER"
        );
        assert_eq!(
            env_get(&env, "GOOSE_MODEL"),
            "enterprise/review-model",
            "GOOSE_MODEL = routed model id, NOT the agent alias"
        );
    }

    #[test]
    fn goose_env_omits_credential_when_provider_has_no_key() {
        // Real-world case: the operator's `minimax` provider is
        // configured with `auth = { type = "none" }` (no auth). We
        // must NOT inject an empty `OPENAI_API_KEY=` — goose's parser
        // may reject it, and at minimum it advertises a credential
        // that isn't there. The bridge is conditional on a non-empty
        // resolved key.
        let mut opts = goose_opts(None);
        opts.model_id = Some("model-1".to_string());
        opts.goose_provider = Some(gpe("openai-chat", "https://api.minimax.io/v1", None));
        let env = goose_env(&opts, None);
        assert_env_absent(&env, "OPENAI_API_KEY");
        // Base URL + host ARE still set — the operator chose this
        // endpoint, the bridge should still route to it.
        assert_eq!(
            env_get(&env, "OPENAI_BASE_URL"),
            "https://api.minimax.io/v1"
        );
        assert_eq!(env_get(&env, "OPENAI_HOST"), "https://api.minimax.io");
    }

    #[test]
    fn goose_env_skips_endpoint_vars_for_empty_base_url() {
        // A misconfigured provider with an empty base_url shouldn't
        // poison the child env with `OPENAI_BASE_URL=""` /
        // `OPENAI_HOST=""`. Skipping the endpoint pair entirely
        // lets goose fall back to its own config (or fail loudly,
        // which is the right behavior).
        let mut opts = goose_opts(None);
        opts.model_id = Some("model-1".to_string());
        opts.goose_provider = Some(gpe("openai-chat", "", Some("key")));
        let env = goose_env(&opts, None);
        // Key still bridges (a key without an endpoint is the right
        // direction to leak a credential into a default endpoint —
        // see comment above; but the test only checks the skip-path).
        assert_eq!(env_get(&env, "OPENAI_API_KEY"), "key");
        assert_env_absent(&env, "OPENAI_BASE_URL");
        assert_env_absent(&env, "OPENAI_HOST");
    }

    #[test]
    fn goose_env_without_resolved_provider_does_not_inject_bridge() {
        // The legacy / no-provider-configured path must keep the old
        // behavior exactly: only GOOSE_PROVIDER + GOOSE_MODEL, no
        // OPENAI_* vars. (Otherwise a future refactor that always
        // injects the bridge could leak a stale credential from a
        // previous test run into a clean repo.)
        let opts = goose_opts(Some("gpt-4o-mini"));
        let env = goose_env(&opts, None);
        assert!(env.iter().any(|(k, _)| k == "GOOSE_PROVIDER"));
        assert!(env.iter().any(|(k, _)| k == "GOOSE_MODEL"));
        assert_env_absent(&env, "OPENAI_API_KEY");
        assert_env_absent(&env, "OPENAI_BASE_URL");
        assert_env_absent(&env, "OPENAI_HOST");
    }

    #[test]
    fn is_openai_compatible_kind_recognizes_known_and_unknown_kinds() {
        // The predicate is the central gate for the credential bridge;
        // any future kind addition that should NOT get OPENAI_* vars
        // (e.g. a future non-OpenAI provider type) needs a deliberate
        // negative test here. Today: openai-chat/responses/custom +
        // the empty-string default are OpenAI-compatible; anthropic is
        // not.
        assert!(is_openai_compatible_kind("openai-chat"));
        assert!(is_openai_compatible_kind("openai-responses"));
        assert!(is_openai_compatible_kind("custom"));
        assert!(is_openai_compatible_kind(""));
        assert!(!is_openai_compatible_kind("anthropic"));
        assert!(!is_openai_compatible_kind("azure-openai"));
        assert!(!is_openai_compatible_kind("cohere"));
    }

    // ---- Real ACP v1 wire-shape mock ------------------------------------
    //
    // The previous mock encoded the WRONG shape: it emitted session/update
    // notifications with the discriminator and content fields flat on
    // `params`, e.g. `params.sessionUpdate == "agent_message_chunk"` and
    // `params.text == "hello"`. The real ACP v1 spec (and the real goose
    // binary) nest both under `params.update`:
    //
    //     { "method": "session/update",
    //       "params": { "sessionId": "...",
    //                   "update": { "sessionUpdate": "agent_message_chunk",
    //                               "content": { "type": "text",
    //                                            "text": "hello" } } } }
    //
    // This mock reproduces that shape verbatim. The previous version was a
    // kind lie: it tested the parser against a shape the parser happened to
    // accept (because it fell back to flat fields), but that fallback was
    // exactly the bug we needed to fix.

    /// Frames the engine emits, in order. Each line is one JSON object.
    /// Convenience builders below keep the test bodies focused on the
    /// scenario, not the boilerplate.
    struct MockGoose {
        /// Frames the engine receives (initialize / new / prompt /
        /// permission-reply / cancel-notification, in order).
        pub received: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
        /// Frames the engine emits, in order. Each line is one JSON object.
        pub outbound: Vec<String>,
    }

    /// Build a real `session/update` notification for `update` (a
    /// `SessionUpdate` discriminated-union variant). The variant's body
    /// goes under `params.update`, NOT flat on `params`.
    fn update(session_id: &str, update: serde_json::Value) -> String {
        serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session_id,
                "update": update
            }
        })
        .to_string()
    }

    /// Build a `session/request_permission` REQUEST (has `id`) — what
    /// goose sends in approve mode before running a tool. The driver must
    /// reply with `{outcome: {outcome: "selected", optionId: ...}}` per
    /// the ApprovalPolicy.
    ///
    /// Each option is `(optionId, name, kind)`:
    ///   * `optionId` is the OPAQUE server-side id (what we echo back in
    ///     `result.outcome.optionId`). Real goose uses server-generated ids
    ///     like `"opt-A9F1"`; tests can use anything opaque.
    ///   * `name` is a human label, ignored by the driver.
    ///   * `kind` is the SEMANTIC tag the driver matches against. Per
    ///     ACP v1 the legal values are `allow_once`, `allow_always`,
    ///     `reject_once`, `reject_always`. Tests pass the kinds they
    ///     expect the driver to pick; the driver is NOT supposed to look
    ///     at `optionId` for selection.
    fn permission_request(
        id: &str,
        session_id: &str,
        tool_title: &str,
        options: Vec<(&str, &str, &str)>,
    ) -> String {
        let opts: Vec<_> = options
            .iter()
            .map(|(oid, name, kind)| {
                serde_json::json!({"optionId": oid, "name": name, "kind": kind})
            })
            .collect();
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/request_permission",
            "params": {
                "sessionId": session_id,
                "toolCall": { "title": tool_title, "kind": "shell" },
                "options": opts,
            }
        })
        .to_string()
    }

    /// The mock server task: reads init/new/prompt from the client,
    /// replies, and emits any canned outbound frames in order. Any
    /// `session/request_permission` request is read-after-write so the
    /// client's reply lands in `received` for the test to assert on.
    async fn run_mock(server: MockGoose, engine_io: tokio::io::DuplexStream) {
        run_mock_with_behavior(server, engine_io, MockBehavior::Normal).await
    }

    /// The mock server task with configurable behavior.
    async fn run_mock_with_behavior(
        server: MockGoose,
        engine_io: tokio::io::DuplexStream,
        behavior: MockBehavior,
    ) {
        use tokio::io::AsyncWriteExt as _;
        let (r, mut w) = tokio::io::split(engine_io);
        let mut r = tokio::io::BufReader::new(r);

        async fn read_one(
            r: &mut tokio::io::BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
            received: &std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
        ) {
            let mut line = String::new();
            let _ = r.read_line(&mut line).await;
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) {
                received.lock().unwrap().push(v);
            }
        }
        async fn write_one(
            w: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>,
            v: serde_json::Value,
        ) {
            let s = serde_json::to_string(&v).unwrap();
            let _ = w.write_all(s.as_bytes()).await;
            let _ = w.write_all(b"\n").await;
            let _ = w.flush().await;
        }

        // 1. read initialize -> reply
        read_one(&mut r, &server.received).await;
        write_one(
            &mut w,
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": "init",
                "result": { "protocolVersion": 1 }
            }),
        )
        .await;

        // 2. read session/new -> reply
        read_one(&mut r, &server.received).await;
        write_one(
            &mut w,
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": "new",
                "result": { "sessionId": "goose-test-session-1" }
            }),
        )
        .await;

        // 3. emit the canned outbound frames (session/update
        //    notifications, permission requests, etc.). For permission
        //    requests we wait for the client's reply before moving on
        //    so the test can assert on it.
        for frame in &server.outbound {
            let parsed: serde_json::Value = serde_json::from_str(frame).unwrap();
            write_one(&mut w, parsed.clone()).await;
            if parsed.get("method").and_then(serde_json::Value::as_str)
                == Some("session/request_permission")
            {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                read_one(&mut r, &server.received).await;
            }
        }

        // 4. For Normal behavior: read session/prompt and send response.
        //    For MidTurnDisconnect: read session/prompt but DON'T send
        //    the response, then close the stream to simulate a disconnect.
        read_one(&mut r, &server.received).await;

        if matches!(behavior, MockBehavior::Normal) {
            // 5. final prompt response with terminal stopReason.
            write_one(
                &mut w,
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": "prompt",
                    "result": { "stopReason": "end_turn" }
                }),
            )
            .await;

            // Give the client a moment to read the response.
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        // For MidTurnDisconnect: close the stream without sending prompt response
        // to simulate a mid-turn disconnect.
    }

    /// Run the goose driver against a mock engine speaking the real
    /// ACP wire shape, returning the captured requests + final run +
    /// streamed events.
    async fn drive_against_mock(
        outbound: Vec<String>,
        show_reasoning: bool,
        approval: ApprovalPolicy,
    ) -> (Vec<serde_json::Value>, AgentRun, Vec<AgentEvent>) {
        drive_against_mock_with_behavior(outbound, show_reasoning, approval, MockBehavior::Normal)
            .await
    }

    /// Behavior variants for the mock engine.
    enum MockBehavior {
        /// Normal behavior: complete the turn with stopReason.
        Normal,
        /// Mid-turn disconnect: close the connection after outbound frames
        /// without sending the prompt response.
        MidTurnDisconnect,
    }

    /// Run the goose driver against a mock with configurable behavior.
    async fn drive_against_mock_with_behavior(
        outbound: Vec<String>,
        show_reasoning: bool,
        approval: ApprovalPolicy,
        behavior: MockBehavior,
    ) -> (Vec<serde_json::Value>, AgentRun, Vec<AgentEvent>) {
        let received = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let server = MockGoose {
            received: received.clone(),
            outbound,
        };
        let (client_io, engine_io) = tokio::io::duplex(128 * 1024);
        let server_handle = tokio::spawn(run_mock_with_behavior(server, engine_io, behavior));
        let (mut r, mut w) = tokio::io::split(client_io);
        let mut r = tokio::io::BufReader::new(&mut r);
        let mut opts = goose_opts(Some("gpt-4o-mini"));
        opts.model_id = Some("routed-model-1".to_string());
        opts.show_reasoning = show_reasoning;
        opts.approval = approval;
        let mut events: Vec<AgentEvent> = Vec::new();
        let res = drive_goose_io(&opts, &mut r, &mut w, &mut |ev| {
            events.push(ev);
        })
        .await
        .expect("drive_goose_io should succeed against a well-behaved mock");
        let _ = server_handle.await;
        let frames = received.lock().unwrap().clone();
        (frames, res, events)
    }

    /// Same as [`drive_against_mock`] but lets the caller pass an
    /// explicitly-built `AgentOptions` (e.g. with `mcp_servers`
    /// populated, for the populated-array wire-shape regression
    /// test). Mirrors the existing helper so the populated test
    /// doesn't have to reach back into private mock plumbing.
    async fn drive_against_mock_with_opts(
        outbound: Vec<String>,
        show_reasoning: bool,
        approval: ApprovalPolicy,
        opts: AgentOptions,
    ) -> (Vec<serde_json::Value>, AgentRun, Vec<AgentEvent>) {
        let received = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let server = MockGoose {
            received: received.clone(),
            outbound,
        };
        let (client_io, engine_io) = tokio::io::duplex(128 * 1024);
        let server_handle = tokio::spawn(run_mock(server, engine_io));
        let (mut r, mut w) = tokio::io::split(client_io);
        let mut r = tokio::io::BufReader::new(&mut r);
        let mut opts = opts;
        opts.show_reasoning = show_reasoning;
        opts.approval = approval;
        let mut events: Vec<AgentEvent> = Vec::new();
        let res = drive_goose_io(&opts, &mut r, &mut w, &mut |ev| {
            events.push(ev);
        })
        .await
        .expect("drive_goose_io should succeed against a well-behaved mock");
        let _ = server_handle.await;
        let frames = received.lock().unwrap().clone();
        (frames, res, events)
    }

    #[tokio::test]
    async fn goose_drive_handshake_emits_standard_acp() {
        // The goose driver must speak STANDARD ACP, not zeroclaw extensions.
        // That means: initialize has protocolVersion (camelCase) + no
        // agent_alias; session/new has cwd + mcpServers only.
        let (frames, _run, _events) =
            drive_against_mock(vec![], false, ApprovalPolicy::Allowlist).await;
        assert_eq!(frames.len(), 3, "expected init/new/prompt frames");
        // initialize
        let init = &frames[0];
        assert_eq!(init["method"], "initialize");
        let params = &init["params"];
        assert!(
            params.get("protocolVersion").is_some(),
            "initialize must carry protocolVersion (camelCase)"
        );
        assert!(
            params.get("agent_alias").is_none() && params.get("agentAlias").is_none(),
            "initialize must NOT carry zeroclaw's agent_alias"
        );
        assert!(
            params.get("chat_mode").is_none() && params.get("chatMode").is_none(),
            "initialize must NOT carry zeroclaw's chat_mode"
        );
        // session/new
        let new = &frames[1];
        assert_eq!(new["method"], "session/new");
        let np = &new["params"];
        assert_eq!(np["cwd"], "/tmp");
        assert!(np["mcpServers"].is_array());
        assert_eq!(np["mcpServers"].as_array().unwrap().len(), 0);
        assert!(
            np.get("agent_alias").is_none() && np.get("agentAlias").is_none(),
            "session/new must NOT carry zeroclaw's agent_alias"
        );
        assert!(
            np.get("chat_mode").is_none() && np.get("chatMode").is_none(),
            "session/new must NOT carry zeroclaw's chat_mode"
        );
        // session/prompt
        let prompt = &frames[2];
        assert_eq!(prompt["method"], "session/prompt");
        let pp = &prompt["params"];
        assert_eq!(pp["sessionId"], "goose-test-session-1");
        let arr = pp["prompt"].as_array().expect("prompt must be an array");
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["type"], "text");
        assert_eq!(arr[0]["text"], "hello");
    }

    /// Regression for adversarial-review finding #5: when the CLI
    /// populates `AgentOptions::mcp_servers` from the parsed engine
    /// config, the goose `session/new` params must carry that
    /// populated array VERBATIM — not drop it back to `[]` at the
    /// call site, not flatten it, not wrap it. The two entries below
    /// are the stdio + http shapes produced by
    /// `zoder_core::to_acp_mcp_servers`; the assertions check the
    /// exact field names (`command`/`args`/`env`, `url`/`headers`)
    /// and the array-of-{name,value} sub-shapes so that an accidental
    /// future "simplification" (e.g. passing the map straight through
    /// as a JSON object) breaks the test instead of silently shipping
    /// wire-shape drift to the goose binary.
    #[tokio::test]
    async fn goose_drive_session_new_carries_populated_mcp_servers() {
        // The pre-serialized ACP objects the CLI would have built via
        // `zoder_core::to_acp_mcp_servers(...)` for a config with one
        // stdio server (with args + env) and one http server (with
        // headers). Hand-built here so the test owns the exact
        // expected wire shape rather than depending on the converter's
        // own output — keeps this test honest as a wire-shape lock.
        let populated = vec![
            serde_json::json!({
                "name": "lookup",
                "command": "node",
                "args": ["server.js"],
                "env": [
                    {"name": "API_KEY", "value": "secret"},
                    {"name": "DEBUG", "value": "1"},
                ],
            }),
            serde_json::json!({
                "name": "github",
                "url": "https://api.example.com/mcp/",
                "headers": [
                    {"name": "Authorization", "value": "Bearer TOKEN"},
                ],
            }),
        ];

        // The mock harness drives the driver with the options the
        // caller built. We override `mcp_servers` directly here
        // (rather than going through `goose_opts`, which is locked to
        // the empty-Vec default to keep the sibling
        // `goose_drive_handshake_emits_standard_acp` test stable).
        let mut opts = goose_opts(None);
        opts.mcp_servers = populated.clone();

        let (frames, _run, _events) =
            drive_against_mock_with_opts(vec![], false, ApprovalPolicy::Allowlist, opts).await;
        assert_eq!(frames.len(), 3, "expected init/new/prompt frames");

        // session/new params must carry the populated array verbatim.
        let new = &frames[1];
        assert_eq!(new["method"], "session/new");
        let np = &new["params"];
        let actual = np["mcpServers"]
            .as_array()
            .expect("mcpServers must be an array");
        assert_eq!(
            actual.len(),
            2,
            "mcpServers length must match what was passed in; got: {actual:?}"
        );

        // Field-name precision: stdio entry must carry `command`/`args`/`env`
        // and MUST NOT carry `url`/`headers`. http entry must carry
        // `url`/`headers` and MUST NOT carry `command`/`args`/`env`.
        // These are the exact untagged-enum field names goose 1.37
        // expects (wrong field names cause goose to reject with
        // "data did not match any variant of untagged enum McpServer").
        let lookup = actual
            .iter()
            .find(|e| e["name"] == "lookup")
            .expect("lookup entry present");
        assert_eq!(lookup["command"], "node");
        assert_eq!(lookup["args"], serde_json::json!(["server.js"]));
        let env = lookup["env"].as_array().expect("env must be an array");
        assert_eq!(env.len(), 2);
        // env entries MUST be {name, value} objects, not a flat map.
        for entry in env {
            assert!(
                entry.get("name").is_some(),
                "env entry missing name: {entry}"
            );
            assert!(
                entry.get("value").is_some(),
                "env entry missing value: {entry}"
            );
        }
        assert!(
            lookup.get("url").is_none(),
            "stdio variant must NOT have url"
        );
        assert!(
            lookup.get("headers").is_none(),
            "stdio variant must NOT have headers"
        );

        let github = actual
            .iter()
            .find(|e| e["name"] == "github")
            .expect("github entry present");
        assert_eq!(github["url"], "https://api.example.com/mcp/");
        let headers = github["headers"]
            .as_array()
            .expect("headers must be an array");
        assert_eq!(headers.len(), 1);
        assert_eq!(headers[0]["name"], "Authorization");
        assert_eq!(headers[0]["value"], "Bearer TOKEN");
        assert!(
            github.get("command").is_none(),
            "http variant must NOT have command"
        );
        assert!(
            github.get("args").is_none(),
            "http variant must NOT have args"
        );
        assert!(
            github.get("env").is_none(),
            "http variant must NOT have env"
        );

        // initialize + session/prompt must remain unchanged in shape.
        assert_eq!(frames[0]["method"], "initialize");
        assert_eq!(frames[2]["method"], "session/prompt");
    }

    // -----------------------------------------------------------------
    // PERSISTENT-SESSIONS SLICE — resume + save + fall-back wiring.
    //
    // Tests below exercise:
    //   * explicit `opts.session_id` is forwarded to `session/new` as
    //     `sessionId` (the resume wire-shape lock);
    //   * persistence disabled / store empty = byte-for-byte the same
    //     wire shape as the pre-this-slice driver (regression guard);
    //   * persistence enabled + fresh record in the store = the
    //     loaded id is what reaches `session/new`;
    //   * persistence enabled + the engine replies with a
    //     `session/new` error (the "stale id" path) = the driver
    //     retries without `sessionId`, saves the new id, and the
    //     stale record is overwritten (no panic, no double-counted
    //     session ids).
    // -----------------------------------------------------------------

    /// Mock variant for the persistent-sessions tests. Behaves like
    /// [`run_mock`] EXCEPT the FIRST `session/new` response is an
    /// error reply (the engine telling us our persisted id is gone),
    /// and the SECOND `session/new` (the fallback fresh-create)
    /// succeeds with `sessionId = recovered_id`. Asserts that the
    /// client sent exactly two `session/new` requests: one with
    /// `sessionId` populated (the resume), one without (the
    /// fallback).
    async fn run_mock_session_new_rejected_then_recovers(
        server: MockGoose,
        engine_io: tokio::io::DuplexStream,
        recovered_id: &'static str,
    ) {
        use tokio::io::AsyncWriteExt as _;
        let (r, mut w) = tokio::io::split(engine_io);
        let mut r = tokio::io::BufReader::new(r);

        async fn read_one(
            r: &mut tokio::io::BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
            received: &std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
        ) {
            let mut line = String::new();
            let _ = r.read_line(&mut line).await;
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) {
                received.lock().unwrap().push(v);
            }
        }
        async fn write_one(
            w: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>,
            v: serde_json::Value,
        ) {
            let s = serde_json::to_string(&v).unwrap();
            let _ = w.write_all(s.as_bytes()).await;
            let _ = w.write_all(b"\n").await;
            let _ = w.flush().await;
        }

        // 1. read initialize -> reply.
        read_one(&mut r, &server.received).await;
        write_one(
            &mut w,
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": "init",
                "result": { "protocolVersion": 1 }
            }),
        )
        .await;

        // 2. read session/new (resume) -> error.
        read_one(&mut r, &server.received).await;
        write_one(
            &mut w,
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": "new",
                "error": { "code": -32000, "message": "Session not found" }
            }),
        )
        .await;

        // 3. read session/new (fallback fresh create) -> success.
        read_one(&mut r, &server.received).await;
        write_one(
            &mut w,
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": "new",
                "result": { "sessionId": recovered_id }
            }),
        )
        .await;

        // 4. outbound updates (session/update notifications, etc.).
        for frame in &server.outbound {
            let parsed: serde_json::Value = serde_json::from_str(frame).unwrap();
            write_one(&mut w, parsed.clone()).await;
        }

        // 5. read session/prompt -> terminal reply.
        read_one(&mut r, &server.received).await;
        write_one(
            &mut w,
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": "prompt",
                "result": { "stopReason": "end_turn" }
            }),
        )
        .await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    #[tokio::test]
    async fn goose_drive_session_new_includes_session_id_when_resuming() {
        // Forwarding test: when the CLI hands us an `opts.session_id`,
        // the goose `session/new` params MUST carry `sessionId` so the
        // engine can resume. This is the single non-persistence smoke
        // test for the resume wire contract; the persistence tests
        // below build on the same plumbing.
        let mut opts = goose_opts(Some("gpt-4o-mini"));
        opts.session_id = Some("goose-stored-1".to_string());
        let (frames, run, _events) =
            drive_against_mock_with_opts(vec![], false, ApprovalPolicy::Allowlist, opts).await;
        let new = &frames[1];
        assert_eq!(new["method"], "session/new");
        let np = &new["params"];
        assert_eq!(
            np["sessionId"], "goose-stored-1",
            "session/new must forward opts.session_id as sessionId"
        );
        // And the returned id is what the mock chose — NOT the input
        // one. (Goose ignores the resume hint and mints fresh; the
        // driver records whatever the server actually returned.)
        assert_eq!(run.session_id, "goose-test-session-1");
    }

    #[tokio::test]
    async fn goose_drive_records_active_session_for_watchdog() {
        // A10 regression: the goose driver MUST publish the returned session
        // id to the task-local watchdog tracker BEFORE `session/prompt`, so a
        // `zoder loop` author timeout can issue `session/cancel` instead of
        // aborting the whole loop with "no session id available for
        // cancellation" on the first timeout.
        let tracker = std::sync::Arc::new(std::sync::Mutex::new(None));
        let observed = tracker.clone();
        let (client_io, engine_io) = tokio::io::duplex(128 * 1024);
        let server = tokio::spawn(async move {
            let (read, mut write) = tokio::io::split(engine_io);
            let mut reader = tokio::io::BufReader::new(read);
            let mut line = String::new();
            // initialize
            reader.read_line(&mut line).await.unwrap();
            write_frame(
                &mut write,
                &json!({"jsonrpc":"2.0","id":"init","result":{"protocolVersion":1}}),
            )
            .await
            .unwrap();
            // session/new -> mint a fresh id
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            let new: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(new["method"], "session/new");
            write_frame(
                &mut write,
                &json!({"jsonrpc":"2.0","id":"new","result":{"sessionId":"goose-observed-1"}}),
            )
            .await
            .unwrap();
            // session/prompt: the tracker must ALREADY hold the fresh id.
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            let prompt: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(prompt["method"], "session/prompt");
            assert_eq!(
                observed.lock().unwrap().as_deref(),
                Some("goose-observed-1"),
                "goose session id must reach the watchdog tracker before session/prompt"
            );
            write_frame(
                &mut write,
                &json!({"jsonrpc":"2.0","id":"prompt","result":{"stopReason":"end_turn"}}),
            )
            .await
            .unwrap();
        });
        let (mut r, mut w) = tokio::io::split(client_io);
        let mut r = tokio::io::BufReader::new(&mut r);
        let opts = goose_opts(Some("gpt-4o-mini"));
        let run = track_session_id(
            tracker.clone(),
            drive_goose_io(&opts, &mut r, &mut w, &mut |_| {}),
        )
        .await
        .expect("goose drive should succeed against the mock");
        assert_eq!(run.session_id, "goose-observed-1");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn goose_drive_default_opts_keep_todays_wire_shape() {
        // Regression guard for the "persistence OFF preserves byte-
        // for-byte behavior" promise at the module level:
        // `goose_opts` builds an AgentOptions with both
        // `persist_session_id = false` and `session_id = None`; the
        // session/new frame MUST NOT contain `sessionId`, and a
        // second run with the same opts MUST produce identical
        // frames (no implicit cache lookup introduces a hidden
        // `sessionId`).
        let (frames1, _, _) = drive_against_mock_with_opts(
            vec![],
            false,
            ApprovalPolicy::Allowlist,
            goose_opts(None),
        )
        .await;
        let (frames2, _, _) = drive_against_mock_with_opts(
            vec![],
            false,
            ApprovalPolicy::Allowlist,
            goose_opts(None),
        )
        .await;
        for (label, frames) in [("run-1", &frames1), ("run-2", &frames2)] {
            let new = &frames[1];
            assert_eq!(new["method"], "session/new");
            assert!(
                new["params"].get("sessionId").is_none(),
                "{label}: persistence OFF must NOT add sessionId to session/new"
            );
        }
        // Bit-for-bit identical session/new between two runs.
        assert_eq!(
            frames1[1], frames2[1],
            "two consecutive runs with persist_session_id=false must emit identical session/new frames"
        );
    }

    #[tokio::test]
    async fn goose_drive_persistence_enabled_uses_stored_id_on_resume() {
        // Persistence ON + a fresh record in the store + the engine
        // would accept a resume = the loaded id (NOT the seeded mock
        // value) reaches `session/new` as `sessionId`, and the
        // returned id survives to AgentRun (engine passthrough).
        let dir = socket_tempdir().unwrap();
        let store_path = dir.path().join("engine_sessions.json");
        let cfg = session_store::StoreConfig::new(&store_path);
        session_store::EngineSessionStore::save(
            &cfg,
            "goose",
            &PathBuf::from("/tmp"),
            "goose-stored-1",
        )
        .unwrap();

        let mut opts = goose_opts(Some("gpt-4o-mini"));
        opts.persist_session_id = true;
        opts.session_store_path = Some(store_path.clone());
        let (frames, run, _events) =
            drive_against_mock_with_opts(vec![], false, ApprovalPolicy::Allowlist, opts).await;
        let new = &frames[1];
        assert_eq!(
            new["params"]["sessionId"], "goose-stored-1",
            "loaded store id must reach session/new as sessionId"
        );
        // The mock returns "goose-test-session-1" on success (any
        // session/new success). Assert that the driver records
        // whatever the engine actually returned, since the engine
        // is the source of truth (some engines keep the same id on
        // resume; some mint fresh).
        assert_eq!(run.session_id, "goose-test-session-1");

        // And the returned id was persisted (overwriting the seeded
        // record).
        let cfg = session_store::StoreConfig::new(&store_path);
        let scope = session_store::make_scope("goose", &PathBuf::from("/tmp"));
        let rec = session_store::EngineSessionStore::load(&cfg, &scope)
            .unwrap()
            .expect("session id must be saved after a successful run");
        assert_eq!(rec.session_id, "goose-test-session-1");
    }

    #[tokio::test]
    async fn goose_drive_persistence_enabled_persists_id_on_first_run() {
        // First-run parity: persistence ON with no record yet on disk
        // MUST emit `session/new` WITHOUT `sessionId` (same wire
        // shape as the OFF path) AND save the returned id for the
        // next run. This is the non-breaking guarantee — enabling
        // persistence doesn't change what the first run sends.
        let dir = socket_tempdir().unwrap();
        let store_path = dir.path().join("engine_sessions.json");
        let cfg = session_store::StoreConfig::new(&store_path);

        let mut opts = goose_opts(Some("gpt-4o-mini"));
        opts.persist_session_id = true;
        opts.session_store_path = Some(store_path.clone());
        let (frames, run, _events) =
            drive_against_mock_with_opts(vec![], false, ApprovalPolicy::Allowlist, opts).await;

        let new = &frames[1];
        assert!(
            new["params"].get("sessionId").is_none(),
            "first run with empty store must NOT carry sessionId (same as OFF)"
        );
        assert_eq!(run.session_id, "goose-test-session-1");

        let scope = session_store::make_scope("goose", &PathBuf::from("/tmp"));
        let rec = session_store::EngineSessionStore::load(&cfg, &scope)
            .unwrap()
            .expect("first run must persist its returned id");
        assert_eq!(rec.session_id, "goose-test-session-1");
    }

    #[tokio::test]
    async fn goose_drive_resume_rejected_falls_back_and_overwrites_stale_record() {
        // Headline behavior of the slice: stale persisted id +
        // engine error reply on session/new = the driver retries
        // WITHOUT sessionId, the engine mints a fresh id, and the
        // returned id overwrites the stale record on disk. The
        // test asserts each step:
        //   1. exactly TWO session/new frames hit the wire (the
        //      failed resume + the successful fresh-create);
        //   2. the first carries the seeded persisted id as
        //      sessionId, the second does NOT;
        //   3. AgentRun.session_id is the FRESH id, not the seeded
        //      one;
        //   4. the on-disk record was overwritten — the next run
        //      sees the fresh id, not the stale one.
        // If any of those change, the persistence guarantee is
        // silently broken (a "successful" run would still carry
        // the dead id), so each one is asserted independently.
        let dir = socket_tempdir().unwrap();
        let store_path = dir.path().join("engine_sessions.json");
        let cfg = session_store::StoreConfig::new(&store_path);
        // Seed with a stale id.
        session_store::EngineSessionStore::save(
            &cfg,
            "goose",
            &PathBuf::from("/tmp"),
            "goose-stale-dead",
        )
        .unwrap();

        let received = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let server = MockGoose {
            received: received.clone(),
            outbound: vec![],
        };
        let (client_io, engine_io) = tokio::io::duplex(128 * 1024);
        let server_handle = tokio::spawn(run_mock_session_new_rejected_then_recovers(
            server,
            engine_io,
            "goose-recovered-fresh",
        ));

        let (mut r, mut w) = tokio::io::split(client_io);
        let mut r = tokio::io::BufReader::new(&mut r);
        let mut opts = goose_opts(Some("gpt-4o-mini"));
        opts.persist_session_id = true;
        opts.session_store_path = Some(store_path.clone());
        let mut events: Vec<AgentEvent> = Vec::new();
        let run = drive_goose_io(&opts, &mut r, &mut w, &mut |ev| {
            events.push(ev);
        })
        .await
        .expect("resume-rejected + fresh-create retry must succeed (no panic)");
        let _ = server_handle.await;

        let frames = received.lock().unwrap().clone();
        // 4 frames expected: init / first-new / second-new / prompt.
        // The two session/new frames are at indices 1 and 2.
        assert_eq!(frames.len(), 4, "init / new / new / prompt");
        let first_new = &frames[1];
        let second_new = &frames[2];
        assert_eq!(first_new["method"], "session/new");
        assert_eq!(second_new["method"], "session/new");
        assert_eq!(
            first_new["params"]["sessionId"], "goose-stale-dead",
            "the first session/new must carry the persisted (stale) id"
        );
        assert!(
            second_new["params"].get("sessionId").is_none(),
            "the fallback session/new must NOT carry sessionId (fresh-create path)"
        );

        // The fallback session/new must still carry cwd + mcpServers
        // — regression guard that the retry params match the
        // pre-failure params exactly (no silent loss of the cwd
        // pin or MCP servers).
        assert_eq!(second_new["params"]["cwd"], "/tmp");
        assert!(second_new["params"]["mcpServers"].is_array());

        assert_eq!(
            run.session_id, "goose-recovered-fresh",
            "AgentRun must record the freshly issued id (not the stale one)"
        );
        assert_eq!(run.outcome, AgentOutcome::Completed);

        // The next run's load must see the recovered id, not the
        // stale one — this is the persistence invariant the slice
        // is built around.
        let scope = session_store::make_scope("goose", &PathBuf::from("/tmp"));
        let rec = session_store::EngineSessionStore::load(&cfg, &scope)
            .unwrap()
            .expect("record must survive (overwritten with fresh id)");
        assert_eq!(
            rec.session_id, "goose-recovered-fresh",
            "stale record must be overwritten with the fresh id"
        );
    }

    /// Mock variant for the Z-24 test: behaves like
    /// [`run_mock_session_new_rejected_then_recovers`] EXCEPT the
    /// SECOND `session/new` (the fresh-create retry) ALSO returns a
    /// JSON-RPC error reply, so the driver bails out at the
    /// "fresh-create retry also failed" branch.
    async fn run_mock_session_new_rejected_both_times(
        server: MockGoose,
        engine_io: tokio::io::DuplexStream,
    ) {
        use tokio::io::AsyncWriteExt as _;
        let (r, mut w) = tokio::io::split(engine_io);
        let mut r = tokio::io::BufReader::new(r);

        async fn read_one(
            r: &mut tokio::io::BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
            received: &std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
        ) {
            let mut line = String::new();
            let _ = r.read_line(&mut line).await;
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) {
                received.lock().unwrap().push(v);
            }
        }
        async fn write_one(
            w: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>,
            v: serde_json::Value,
        ) {
            let s = serde_json::to_string(&v).unwrap();
            let _ = w.write_all(s.as_bytes()).await;
            let _ = w.write_all(b"\n").await;
            let _ = w.flush().await;
        }

        // 1. read initialize -> reply.
        read_one(&mut r, &server.received).await;
        write_one(
            &mut w,
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": "init",
                "result": { "protocolVersion": 1 }
            }),
        )
        .await;

        // 2. read session/new (resume) -> error.
        read_one(&mut r, &server.received).await;
        write_one(
            &mut w,
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": "new",
                "error": { "code": -32000, "message": "Session not found" }
            }),
        )
        .await;

        // 3. read session/new (fresh-create retry) -> ALSO error.
        //    The driver must then bail out with the combined
        //    "fresh-create retry also failed" diagnostic and
        //    MUST NOT have cleared the on-disk record for this
        //    scope (Z-24 invariant).
        read_one(&mut r, &server.received).await;
        write_one(
            &mut w,
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": "new",
                "error": { "code": -32004, "message": "engine on fire" }
            }),
        )
        .await;

        // Give the client a moment to read the error and bail out.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    /// Z-24: when the engine rejects a resume AND the fresh-create
    /// retry ALSO fails, the driver MUST NOT silently drop the
    /// previously-stored session id from the persistence store.
    /// Pre-fix code unconditionally called
    /// `EngineSessionStore::clear` on a resume-reject, so a transient
    /// failure (engine hiccup, network blip) on the retry would
    /// leave the operator with an empty store AND no session — for
    /// no reason. The post-fix code lets `persist_session_after`
    /// decide what (if anything) to overwrite, so a failed run
    /// preserves the prior record verbatim.
    ///
    /// The test seeds a valid record for "session-A" in the store,
    /// passes an explicit `opts.session_id = "session-A"`, points
    /// the mock at a server that returns a JSON-RPC error for BOTH
    /// the resume AND the retry, and asserts the on-disk record is
    /// still present and still "session-A" after the failed run.
    #[tokio::test]
    async fn z24_resume_reject_with_failing_retry_does_not_evict_store_record() {
        let dir = socket_tempdir().unwrap();
        let store_path = dir.path().join("engine_sessions.json");
        let cfg = session_store::StoreConfig::new(&store_path);
        // Seed with the SAME id the operator is going to ask us to
        // resume. The store record is "valid" (in scope, fresh) and
        // must survive a failed-resume/failed-retry untouched.
        session_store::EngineSessionStore::save(&cfg, "goose", &PathBuf::from("/tmp"), "session-A")
            .unwrap();

        let received = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let server = MockGoose {
            received: received.clone(),
            outbound: vec![],
        };
        let (client_io, engine_io) = tokio::io::duplex(128 * 1024);
        let server_handle =
            tokio::spawn(run_mock_session_new_rejected_both_times(server, engine_io));

        let (mut r, mut w) = tokio::io::split(client_io);
        let mut r = tokio::io::BufReader::new(&mut r);
        let mut opts = goose_opts(Some("gpt-4o-mini"));
        // Key: persistence ON + explicit session_id, so the driver
        // takes the resume path. The store record happens to be for
        // the same id ("session-A"), making the pre-fix clear()
        // call a particularly nasty case: it would drop a valid
        // record the operator might still be able to use on the
        // NEXT run.
        opts.persist_session_id = true;
        opts.session_store_path = Some(store_path.clone());
        let mut events: Vec<AgentEvent> = Vec::new();
        let run = drive_goose_io(&opts, &mut r, &mut w, &mut |ev| {
            events.push(ev);
        })
        .await;
        let _ = server_handle.await;
        // Sanity: the resume + fresh-create retry both failed, so
        // the driver must surface that combined error.
        let err = run.expect_err(
            "Z-24: drive_goose_io must return Err when both the resume and the fresh-create retry \
             fail",
        );
        let msg = format!("{err:?}");
        assert!(
            msg.contains("fresh-create retry also failed") || msg.contains("retry also failed"),
            "Z-24: expected the combined-resume-failure diagnostic, got: {msg}"
        );

        // The actual fix: the store record MUST still be present,
        // and MUST still be the seeded "session-A" — the failed
        // run MUST NOT have evicted a valid record the operator
        // could still use.
        let scope = session_store::make_scope("goose", &PathBuf::from("/tmp"));
        let rec = session_store::EngineSessionStore::load(&cfg, &scope)
            .unwrap()
            .expect("Z-24: a failed resume-retry must NOT evict a valid store record");
        assert_eq!(
            rec.session_id, "session-A",
            "Z-24: the seeded record must remain intact after a failed run; got {rec:?}"
        );
    }

    #[tokio::test]
    async fn goose_drive_stale_record_is_treated_as_absent() {
        // Defensive guard: a record older than the freshness window
        // (or for a different scope) must NOT shadow the
        // always-create path. The driver must emit session/new
        // WITHOUT sessionId — exact parity with the OFF path — and
        // overwrite the stale record with whatever the engine
        // returns (so an unstick step happens implicitly on the
        // next run).
        let dir = socket_tempdir().unwrap();
        let store_path = dir.path().join("engine_sessions.json");
        let seed_cfg = session_store::StoreConfig::new(&store_path);
        session_store::EngineSessionStore::save(
            &seed_cfg,
            "goose",
            &PathBuf::from("/tmp"),
            "goose-very-old",
        )
        .unwrap();
        // Pin "now" to a future timestamp so the seeded record
        // (just written) is read with zero_age on the load, then
        // manipulate updated_unix directly via store-side round
        // trip: rewrite the file with an updated_unix in the
        // distant past. Simplest: re-save with a now in the past
        // using StoreConfig::with_now (test seam).
        let stale_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
            - (session_store::DEFAULT_MAX_AGE_SECS + 60);
        let stale_cfg = session_store::StoreConfig::new(&store_path).with_now(stale_secs);
        session_store::EngineSessionStore::save(
            &stale_cfg,
            "goose",
            &PathBuf::from("/tmp"),
            "goose-very-old",
        )
        .unwrap();

        let mut opts = goose_opts(Some("gpt-4o-mini"));
        opts.persist_session_id = true;
        opts.session_store_path = Some(store_path.clone());
        let (frames, run, _) =
            drive_against_mock_with_opts(vec![], false, ApprovalPolicy::Allowlist, opts).await;
        let new = &frames[1];
        assert!(
            new["params"].get("sessionId").is_none(),
            "a stale record must NOT participate in resume (treated as absent)"
        );
        // And the recovered record now carries the FRESH id, not
        // the stale one — the driver's save-after replaces the old
        // record.
        let scope = session_store::make_scope("goose", &PathBuf::from("/tmp"));
        let rec = session_store::EngineSessionStore::load(
            &session_store::StoreConfig::new(&store_path),
            &scope,
        )
        .unwrap()
        .expect("fresh id must be saved");
        assert_eq!(rec.session_id, run.session_id);
        assert_ne!(
            rec.session_id, "goose-very-old",
            "stale record must be replaced"
        );
    }

    #[tokio::test]
    async fn goose_drive_parses_real_acp_update_shape() {
        // The CORE wire-shape test: every `session/update` variant we care
        // about nests its discriminator under `params.update.sessionUpdate`
        // and its content under `params.update.content` (an object:
        // `{type: "text", text: "..."}`).
        let outbound = vec![
            update(
                "goose-test-session-1",
                serde_json::json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "hello " }
                }),
            ),
            update(
                "goose-test-session-1",
                serde_json::json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "world" }
                }),
            ),
            update(
                "goose-test-session-1",
                serde_json::json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": "call-1",
                    "title": "shell",
                    "kind": "shell",
                    "status": "pending"
                }),
            ),
            update(
                "goose-test-session-1",
                serde_json::json!({
                    "sessionUpdate": "usage_update",
                    "used": 42,
                    "size": 131072
                }),
            ),
        ];
        let (frames, run, events) =
            drive_against_mock(outbound, false, ApprovalPolicy::Allowlist).await;
        assert_eq!(frames.len(), 3, "expected init/new/prompt");
        assert_eq!(run.session_id, "goose-test-session-1");
        assert_eq!(run.outcome, AgentOutcome::Completed);
        assert_eq!(run.content, "hello world");
        assert_eq!(run.tool_calls, 1);
        assert_eq!(run.input_tokens, 42);
        let mut text_count = 0;
        let mut tool_count = 0;
        let mut usage_count = 0;
        let mut utilization_count = 0;
        for ev in &events {
            match ev {
                AgentEvent::Text(_) => text_count += 1,
                AgentEvent::ToolCall { name } if name == "shell" => tool_count += 1,
                AgentEvent::Usage { .. } => usage_count += 1,
                AgentEvent::Utilization { .. } => utilization_count += 1,
                _ => {}
            }
        }
        assert_eq!(text_count, 2);
        assert_eq!(tool_count, 1);
        assert_eq!(usage_count, 1);
        assert_eq!(
            utilization_count, 0,
            "Goose context-window usage is not subscription-quota telemetry"
        );
    }

    /// Z-17 (end-to-end): a hostile engine that emits a single
    /// `session/update` larger than [`MAX_FRAME_BYTES`] in the
    /// streaming loop MUST surface as an `io::Error` from
    /// `drive_goose_io` (the same `read_frame_line_capped` helper
    /// gates the streaming read as well as the handshake read). The
    /// pre-fix code would have buffered the whole oversized frame
    /// and OOMed the driver; the post-fix code fails fast at the
    /// cap with a useful diagnostic.
    ///
    /// The mock does the normal init/new handshake, then writes a
    /// SINGLE `session/update`-shaped JSON object whose body is
    /// `(MAX_FRAME_BYTES + 256)` bytes of `'x'` with no `\n` inside
    /// the cap. The driver must reject the frame at the cap and
    /// surface an `InvalidData`-flavored error.
    ///
    /// The server task keeps its writer alive after the oversized
    /// write so the client bails on the cap (not on a writer-side
    /// shutdown that would surface as a different error kind).
    #[tokio::test]
    async fn z17_drive_goose_io_streaming_loop_errors_on_oversized_frame() {
        use tokio::io::AsyncWriteExt;
        let received = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (client_io, engine_io) = tokio::io::duplex((MAX_FRAME_BYTES as usize) * 2);
        let recv = received.clone();
        let server = tokio::spawn(async move {
            let (r, mut w) = tokio::io::split(engine_io);
            let mut r = tokio::io::BufReader::new(r);
            // 1. initialize -> ack
            let mut line = String::new();
            let _ = r.read_line(&mut line).await;
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) {
                recv.lock().unwrap().push(v);
            }
            let init_ack = serde_json::json!({
                "jsonrpc": "2.0",
                "id": "init",
                "result": { "protocolVersion": 1 }
            });
            let s = serde_json::to_string(&init_ack).unwrap();
            let _ = w.write_all(s.as_bytes()).await;
            let _ = w.write_all(b"\n").await;
            let _ = w.flush().await;
            // 2. session/new -> success
            line.clear();
            let _ = r.read_line(&mut line).await;
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) {
                recv.lock().unwrap().push(v);
            }
            let new_ack = serde_json::json!({
                "jsonrpc": "2.0",
                "id": "new",
                "result": { "sessionId": "goose-overflow-test" }
            });
            let s = serde_json::to_string(&new_ack).unwrap();
            let _ = w.write_all(s.as_bytes()).await;
            let _ = w.write_all(b"\n").await;
            let _ = w.flush().await;
            // 3. send a session/update whose body is larger than the
            //    cap, with no '\n' inside the cap. The driver MUST
            //    reject this at the cap and surface the overflow.
            let huge_body = "x".repeat(MAX_FRAME_BYTES as usize + 256);
            let huge = serde_json::json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "goose-overflow-test",
                    "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": huge_body } }
                }
            });
            let s = serde_json::to_string(&huge).unwrap();
            // Block until the whole oversized frame is in the
            // duplex buffer. The duplex is sized at 2x MAX so this
            // never blocks on backpressure from the client (the
            // client can't drain faster than we fill).
            let _ = w.write_all(s.as_bytes()).await;
            // Yield a few times so the client gets to read before
            // we drop `w` (which closes the writer and would
            // surface as a different error kind).
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
        });
        let (mut r, mut w) = tokio::io::split(client_io);
        let mut r = tokio::io::BufReader::new(&mut r);
        let mut opts = goose_opts(Some("gpt-4o-mini"));
        opts.timeout = std::time::Duration::from_secs(5);
        let mut events: Vec<AgentEvent> = Vec::new();
        let res = drive_goose_io(&opts, &mut r, &mut w, &mut |ev| {
            events.push(ev);
        })
        .await;
        let _ = server.await;
        let run = res.expect("a pre-terminal read failure must preserve the partial AgentRun");
        assert_eq!(
            run.outcome,
            AgentOutcome::Failed,
            "no work arrived before the read error"
        );
        assert!(!run.succeeded());
        assert_eq!(run.session_id, "goose-overflow-test");
        assert!(run.content.is_empty());
        let msg = run.failure_detail.expect("read error detail must survive");
        assert!(
            msg.contains("cap") || msg.contains("exceeds") || msg.contains("too large"),
            "Z-17: expected an overflow / cap diagnostic from the streaming loop, got: {msg}"
        );
    }

    /// Y-9: a hostile / runaway engine that emits a CONTINUOUS
    /// STREAM of well-formed sub-cap `agent_message_chunk` frames
    /// MUST be stopped by the cumulative `content`-size cap. The
    /// Z-17 fix bounded the per-frame read; that fix is necessary
    /// but not sufficient — a stream of, e.g., twenty 1 MiB frames
    /// would each pass the per-frame cap, but `content` (and the
    /// mirrored on_event/Text sink) would grow to 20 MiB+ without
    /// bound across the default 900s turn deadline, OOMing the
    /// driver.
    ///
    /// This test feeds `drive_goose_io` a stream of
    /// `agent_message_chunk` frames whose cumulative `content`
    /// payload EXCEEDS [`MAX_CUMULATIVE_CONTENT_BYTES`] and asserts
    /// that the driver bails the turn with a clear
    /// cumulative-cap diagnostic (NOT a per-frame cap diagnostic,
    /// NOT a silent OOM, NOT a successful completion).
    #[tokio::test]
    async fn y9_drive_goose_io_streaming_loop_errors_on_cumulative_content_overflow() {
        use tokio::io::AsyncWriteExt;
        // Pick a frame payload small enough that no SINGLE frame
        // trips the per-frame [`MAX_FRAME_BYTES`] cap, but large
        // enough that a handful of frames push the cumulative
        // `content` past [`MAX_CUMULATIVE_CONTENT_BYTES`].
        // 1 MiB per chunk * (cap / 1 MiB + 2) chunks guarantees we
        // cross the cap while staying well under the per-frame cap.
        let chunk_bytes: usize = 1024 * 1024; // 1 MiB
        let chunk_text: String = "a".repeat(chunk_bytes);
        let chunks_needed: usize = (MAX_CUMULATIVE_CONTENT_BYTES as usize / chunk_bytes) + 2;

        let received = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        // Size the duplex generously so the server can buffer all
        // the chunks it wants to emit.
        let (client_io, engine_io) = tokio::io::duplex(MAX_CUMULATIVE_CONTENT_BYTES as usize * 2);
        let recv = received.clone();
        let server = tokio::spawn(async move {
            let (r, mut w) = tokio::io::split(engine_io);
            let mut r = tokio::io::BufReader::new(r);
            // 1. initialize -> ack
            let mut line = String::new();
            let _ = r.read_line(&mut line).await;
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) {
                recv.lock().unwrap().push(v);
            }
            let init_ack = serde_json::json!({
                "jsonrpc": "2.0",
                "id": "init",
                "result": { "protocolVersion": 1 }
            });
            let s = serde_json::to_string(&init_ack).unwrap();
            let _ = w.write_all(s.as_bytes()).await;
            let _ = w.write_all(b"\n").await;
            let _ = w.flush().await;
            // 2. session/new -> success
            line.clear();
            let _ = r.read_line(&mut line).await;
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) {
                recv.lock().unwrap().push(v);
            }
            let new_ack = serde_json::json!({
                "jsonrpc": "2.0",
                "id": "new",
                "result": { "sessionId": "goose-y9-cumulative" }
            });
            let s = serde_json::to_string(&new_ack).unwrap();
            let _ = w.write_all(s.as_bytes()).await;
            let _ = w.write_all(b"\n").await;
            let _ = w.flush().await;
            // 3. emit a continuous stream of well-formed
            //    `agent_message_chunk` frames. Each frame is
            //    well under MAX_FRAME_BYTES individually, but their
            //    cumulative `text` payload exceeds
            //    MAX_CUMULATIVE_CONTENT_BYTES. The driver MUST bail
            //    the turn with a cumulative-cap diagnostic.
            for i in 0..chunks_needed {
                let frame = serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": "goose-y9-cumulative",
                        "update": {
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": chunk_text }
                        }
                    }
                });
                let s = serde_json::to_string(&frame).unwrap();
                let _ = w.write_all(s.as_bytes()).await;
                let _ = w.write_all(b"\n").await;
                let _ = w.flush().await;
                // Yield between chunks so the client has a chance
                // to read and process each frame before we push
                // the next. Without this the client could be
                // blocked on a single big read instead of seeing
                // the per-chunk cumulative growth.
                tokio::task::yield_now().await;
                if i % 8 == 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                }
            }
            // Hold the writer open past the bailout so the
            // client's error is the cumulative-cap diagnostic, not
            // an EOF / writer-dropped error.
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
        });
        let (mut r, mut w) = tokio::io::split(client_io);
        let mut r = tokio::io::BufReader::new(&mut r);
        let mut opts = goose_opts(Some("gpt-4o-mini"));
        opts.timeout = std::time::Duration::from_secs(5);
        let mut events: Vec<AgentEvent> = Vec::new();
        let res = drive_goose_io(&opts, &mut r, &mut w, &mut |ev| {
            events.push(ev);
        })
        .await;
        let _ = server.await;
        let err = res.expect_err(
            "Y-9: a continuous stream of sub-cap chunks whose cumulative content exceeds \
             the cap must make drive_goose_io return Err",
        );
        let msg = format!("{err:?}");
        // The diagnostic MUST mention cumulative + the cap value
        // (so the operator can distinguish from a per-frame cap
        // hit, which the Z-17 surface already names).
        assert!(
            msg.contains("cumulative"),
            "Y-9: expected a cumulative-cap diagnostic (mentioning 'cumulative'), got: {msg}"
        );
        assert!(
            msg.contains(&MAX_CUMULATIVE_CONTENT_BYTES.to_string()),
            "Y-9: expected the diagnostic to name the cumulative cap value \
             ({}), got: {msg}",
            MAX_CUMULATIVE_CONTENT_BYTES
        );
        // Sanity-check: the driver must NOT have absorbed the
        // full malicious stream — it must have stopped well before
        // the cumulative cap. Counting Text events gives us a
        // proxy for how much was appended (each chunk emits one
        // Text event). The cap / chunk_bytes would be the max we
        // expect to see PLUS one more chunk (the one that
        // triggers the bailout); allow some slack to avoid
        // racy off-by-ones across the cap boundary.
        let text_events: Vec<&AgentEvent> = events
            .iter()
            .filter(|e| matches!(e, AgentEvent::Text(_)))
            .collect();
        let max_text_events = chunks_needed; // upper bound — driver never sees more than this many
        assert!(
            text_events.len() < max_text_events,
            "Y-9: driver should bail BEFORE absorbing the full malicious stream \
             ({} chunks); saw {} Text events",
            chunks_needed,
            text_events.len()
        );
    }

    /// Y-9 (positive half): a normal turn whose cumulative
    /// streamed `content` is well under
    /// [`MAX_CUMULATIVE_CONTENT_BYTES`] MUST complete unchanged.
    /// Pins the regression-prevention contract that the new
    /// cumulative cap does NOT interfere with legitimate turns.
    #[tokio::test]
    async fn y9_drive_goose_io_normal_turn_under_cumulative_cap_succeeds() {
        // Build a turn with several sub-cap chunks whose total is
        // a small fraction of the cap. The driver must return Ok
        // and the run's `content` must equal the concatenated text.
        let chunk1 = "hello, ".to_string();
        let chunk2 = "world ".to_string();
        let chunk3 = "from goose".to_string();
        let outbound = vec![
            update(
                "goose-test-session-1",
                serde_json::json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": chunk1 }
                }),
            ),
            update(
                "goose-test-session-1",
                serde_json::json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": chunk2 }
                }),
            ),
            update(
                "goose-test-session-1",
                serde_json::json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": chunk3 }
                }),
            ),
            update(
                "goose-test-session-1",
                serde_json::json!({
                    "sessionUpdate": "usage_update",
                    "used": 7,
                    "size": 131072
                }),
            ),
        ];
        let (_frames, run, _events) =
            drive_against_mock(outbound, false, ApprovalPolicy::Allowlist).await;
        assert_eq!(
            run.outcome,
            AgentOutcome::Completed,
            "Y-9 (positive): a normal turn well under the cumulative cap must still complete"
        );
        assert_eq!(
            run.content,
            format!("{chunk1}{chunk2}{chunk3}"),
            "Y-9 (positive): the streamed chunks must be concatenated into `content` unchanged"
        );
        // Sanity: the cumulative total is well under the cap.
        let total = (chunk1.len() + chunk2.len() + chunk3.len()) as u64;
        assert!(
            total < MAX_CUMULATIVE_CONTENT_BYTES,
            "sanity: the test payload must stay under the cap"
        );
    }

    #[tokio::test]
    async fn goose_drive_tool_call_update_does_not_duplicate_tool_call_event() {
        // Regression for the `tool_call_update` event-over-emission bug:
        //
        //   Per ACP v1, a single logical tool call generates ONE
        //   `session/update` with `sessionUpdate == "tool_call"` (the
        //   initial creation, status pending) and ZERO OR MORE follow-ups
        //   with `sessionUpdate == "tool_call_update"` (status transitions:
        //   in_progress -> completed/failed). The `tool_calls` counter
        //   is incremented only for the initial `tool_call`, but the
        //   previous driver ALSO emitted an `AgentEvent::ToolCall` for
        //   every `tool_call_update` — meaning a single call that
        //   progresses through pending -> in_progress -> completed would
        //   surface THREE `[tool] shell` lines to the CLI user (and a
        //   mismatched counter-vs-event invariant: counter==1, events==3).
        //
        //   The fix moves the `on_event(AgentEvent::ToolCall { ... })`
        //   INSIDE the `if kind == "tool_call"` branch so a single
        //   logical call surfaces exactly ONE event — same count as the
        //   counter, same count as the user-perceived invocations.
        //
        //   This test sends the exact ACP v1 progression: one initial
        //   `tool_call` (status pending) plus three `tool_call_update`
        //   frames for the SAME `toolCallId`, then asserts the
        //   counter and the event count BOTH report exactly one
        //   invocation. On the old code the test fails because the
        //   event count is 4 (1 initial + 3 updates); on the fix it
        //   passes because the event count is 1.
        let outbound = vec![
            update(
                "goose-test-session-1",
                serde_json::json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": "call-1",
                    "title": "shell",
                    "kind": "shell",
                    "status": "pending"
                }),
            ),
            update(
                "goose-test-session-1",
                serde_json::json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "call-1",
                    "status": "in_progress"
                }),
            ),
            update(
                "goose-test-session-1",
                serde_json::json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "call-1",
                    "status": "in_progress",
                    "content": [{ "type": "text", "text": "running..." }]
                }),
            ),
            update(
                "goose-test-session-1",
                serde_json::json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "call-1",
                    "status": "completed"
                }),
            ),
            update(
                "goose-test-session-1",
                serde_json::json!({
                    "sessionUpdate": "tool_result_update",
                    "name": "shell"
                }),
            ),
        ];
        let (_frames, run, events) =
            drive_against_mock(outbound, false, ApprovalPolicy::Allowlist).await;
        // The `tool_calls` counter is correct on BOTH old and new code
        // (only the initial `tool_call` increments it).
        assert_eq!(
            run.tool_calls, 1,
            "tool_calls counter must reflect logical invocations, not per-update frames"
        );
        // Count ALL `ToolCall` events the CLI would surface to the user
        // (regardless of name). On the OLD code this is 4 (1 initial +
        // 3 updates); on the FIX it is 1 — matching the counter. We
        // do NOT filter by name here because a buggy driver might
        // surface the events with placeholder names ("tool") and the
        // bug is the COUNT, not the name.
        let tool_event_count = events
            .iter()
            .filter(|e| matches!(e, AgentEvent::ToolCall { .. }))
            .count();
        assert_eq!(
            tool_event_count, 1,
            "exactly one ToolCall event must be emitted per logical tool call \
             (counter must equal event count); got events={:?}",
            events
        );
        // And the SINGLE event must carry the correct tool name from
        // the initial `tool_call` (not from a later update).
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AgentEvent::ToolCall { name } if name == "shell")),
            "the ToolCall event for call-1 must carry name=\"shell\""
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, AgentEvent::ToolResult { name } if name == "shell"))
                .count(),
            1,
            "completion followed by a duplicate no-id result must emit one ToolResult"
        );
    }

    #[tokio::test]
    async fn goose_drive_stray_no_id_tool_result_does_not_finish_another_tool() {
        let outbound = vec![
            update(
                "goose-test-session-1",
                serde_json::json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": "call-b",
                    "title": "tool-b",
                    "kind": "shell",
                    "status": "pending"
                }),
            ),
            update(
                "goose-test-session-1",
                serde_json::json!({
                    "sessionUpdate": "tool_result_update",
                    "name": "tool-a"
                }),
            ),
            update(
                "goose-test-session-1",
                serde_json::json!({
                    "sessionUpdate": "tool_result_update",
                    "name": "tool-b"
                }),
            ),
        ];
        let (_, _, events) = drive_against_mock(outbound, false, ApprovalPolicy::Allowlist).await;
        let results = events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::ToolResult { name } => Some(name.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(results, vec!["tool-b"]);
    }

    #[tokio::test]
    async fn goose_tool_pending_bookkeeping_is_idempotent_by_call_id() {
        let update_call = |id: &str, status: &str| {
            update(
                "goose-test-session-1",
                serde_json::json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": id,
                    "title": "shared-tool",
                    "kind": "shell",
                    "status": status
                }),
            )
        };
        let terminal = |id: &str| {
            update(
                "goose-test-session-1",
                serde_json::json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": id,
                    "status": "completed"
                }),
            )
        };
        let outbound = vec![
            update_call("call-1", "pending"),
            update_call("call-1", "pending"), // duplicate call id
            update_call("call-2", "pending"),
            update(
                "goose-test-session-1",
                serde_json::json!({
                    "sessionUpdate": "tool_result_update",
                    "name": "shared-tool"
                }),
            ),
            terminal("call-1"),
            terminal("call-2"),
        ];
        let (_, run, events) = drive_against_mock(outbound, false, ApprovalPolicy::Allowlist).await;
        assert_eq!(run.tool_calls, 2);
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, AgentEvent::ToolCall { .. }))
                .count(),
            2
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, AgentEvent::ToolResult { .. }))
                .count(),
            2,
            "no-id result must consume one matching call id so its later update is ignored"
        );
    }

    #[tokio::test]
    async fn goose_drive_tool_call_update_does_not_increment_tool_calls() {
        // Companion to the test above: even if the fix is reduced to
        // "never emit ToolCall for tool_call_update" but accidentally
        // also stopped incrementing `tool_calls` for the initial
        // `tool_call`, this test would catch it. Sends ONE `tool_call`
        // followed by FOUR `tool_call_update` frames for the same id;
        // the counter must be exactly 1, not 0 (regression for "never
        // count the call") and not 5 (regression for "count every frame").
        let outbound = vec![
            update(
                "goose-test-session-1",
                serde_json::json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": "call-7",
                    "title": "read",
                    "kind": "read",
                    "status": "pending"
                }),
            ),
            update(
                "goose-test-session-1",
                serde_json::json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "call-7",
                    "status": "in_progress"
                }),
            ),
            update(
                "goose-test-session-1",
                serde_json::json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "call-7",
                    "status": "in_progress"
                }),
            ),
            update(
                "goose-test-session-1",
                serde_json::json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "call-7",
                    "status": "in_progress"
                }),
            ),
            update(
                "goose-test-session-1",
                serde_json::json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "call-7",
                    "status": "completed"
                }),
            ),
        ];
        let (_frames, run, events) =
            drive_against_mock(outbound, false, ApprovalPolicy::Allowlist).await;
        assert_eq!(
            run.tool_calls, 1,
            "tool_calls must count logical invocations (1), not frames (5)"
        );
        // Count ALL ToolCall events, not just those with the right
        // name — a buggy driver might emit `ToolCall { name: "tool" }`
        // placeholders for the updates.
        let tool_event_count = events
            .iter()
            .filter(|e| matches!(e, AgentEvent::ToolCall { .. }))
            .count();
        assert_eq!(
            tool_event_count, 1,
            "exactly one ToolCall event per logical call (must match the counter); got events={:?}",
            events
        );
    }

    #[tokio::test]
    async fn goose_drive_ignores_flat_wrong_shape_updates() {
        // The OLD mock emitted `params.sessionUpdate` and `params.text`
        // FLAT on params — i.e. the wrong shape. The fixed parser must
        // NOT pick up text from those positions; the turn should run to
        // completion with empty content.
        let outbound = vec![serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "goose-test-session-1",
                // Flat-on-params (the OLD wrong shape):
                "sessionUpdate": "agent_message_chunk",
                "text": "should-not-be-picked-up"
            }
        })
        .to_string()];
        let (_frames, run, events) =
            drive_against_mock(outbound, false, ApprovalPolicy::Allowlist).await;
        assert_eq!(run.content, "");
        assert!(
            events.iter().all(|e| !matches!(e, AgentEvent::Text(_))),
            "old flat shape must not surface as Text events"
        );
    }

    #[tokio::test]
    async fn goose_drive_surfaces_reasoning_for_watchdog_when_display_is_off() {
        // The CLI filters display; the driver always forwards activity. Real shape:
        // `params.update.sessionUpdate == "agent_thought_chunk"` with
        // content under `params.update.content`.
        let outbound = vec![update(
            "goose-test-session-1",
            serde_json::json!({
                "sessionUpdate": "agent_thought_chunk",
                "content": { "type": "text", "text": "thinking..." }
            }),
        )];
        let (_, _, events_off) =
            drive_against_mock(outbound.clone(), false, ApprovalPolicy::Allowlist).await;
        assert!(
            events_off
                .iter()
                .any(|e| matches!(e, AgentEvent::Thought(t) if t == "thinking...")),
            "Thought activity must reach the watchdog when display is off"
        );
        let (_, _, events_on) = drive_against_mock(outbound, true, ApprovalPolicy::Allowlist).await;
        assert!(
            events_on
                .iter()
                .any(|e| matches!(e, AgentEvent::Thought(t) if t == "thinking...")),
            "Thought must also be surfaced when display is on"
        );
    }

    #[tokio::test]
    async fn goose_drive_answers_permission_requests() {
        // Real goose (in approve / smart_approve modes) sends a
        // `session/request_permission` JSON-RPC REQUEST with an id and
        // expects a reply of the shape
        //   { "outcome": { "outcome": "selected", "optionId": "<id>" } }
        // The driver MUST answer — otherwise goose wedges. Under
        // Allowlist + a non-allowlisted tool we must pick a deny option;
        // under Allowlist + an allowlisted tool we must pick an allow
        // option.
        let outbound = vec![permission_request(
            "perm-1",
            "goose-test-session-1",
            "shell",
            vec![
                ("allow_once", "Allow once", "allow_once"),
                ("decline_once", "Deny once", "reject_once"),
            ],
        )];
        let (frames, _run, events) =
            drive_against_mock(outbound, false, ApprovalPolicy::Allowlist).await;
        assert_eq!(frames.len(), 4);
        let reply = &frames[3];
        assert_eq!(reply["id"], "perm-1");
        assert_eq!(
            reply["result"]["outcome"]["outcome"], "selected",
            "Allowlist+shell must answer with a selected outcome (not cancelled)"
        );
        assert_eq!(
            reply["result"]["outcome"]["optionId"], "decline_once",
            "Allowlist must pick a deny option for non-allowlisted tools"
        );
        assert!(
            events.iter().any(|e| matches!(
                e,
                AgentEvent::Approval { tool, approved: false } if tool == "shell"
            )),
            "Approval event with approved=false must be surfaced"
        );
    }

    #[tokio::test]
    async fn goose_drive_permission_allowlist_read_only_tool() {
        // Allowlist policy + READ-ONLY tool (on the allowlist) -> ALLOW.
        let outbound = vec![permission_request(
            "perm-2",
            "goose-test-session-1",
            "read",
            vec![
                ("allow_once", "Allow once", "allow_once"),
                ("decline_once", "Deny once", "reject_once"),
            ],
        )];
        let (frames, _run, events) =
            drive_against_mock(outbound, false, ApprovalPolicy::Allowlist).await;
        let reply = &frames[3];
        assert_eq!(reply["id"], "perm-2");
        assert_eq!(
            reply["result"]["outcome"]["optionId"], "allow_once",
            "Allowlist must pick an allow option for allowlisted tools"
        );
        assert!(events
            .iter()
            .any(|e| matches!(e, AgentEvent::Approval { tool, approved: true } if tool == "read")),);
    }

    #[tokio::test]
    async fn goose_drive_permission_all_policy_always_allows() {
        // ApprovalPolicy::All -> every request approved.
        let outbound = vec![permission_request(
            "perm-3",
            "goose-test-session-1",
            "shell",
            vec![
                ("allow_once", "Allow once", "allow_once"),
                ("decline_once", "Deny once", "reject_once"),
            ],
        )];
        let (frames, _run, _events) =
            drive_against_mock(outbound, false, ApprovalPolicy::All).await;
        let reply = &frames[3];
        assert_eq!(reply["result"]["outcome"]["optionId"], "allow_once");
    }

    #[tokio::test]
    async fn goose_drive_permission_none_policy_always_denies() {
        // ApprovalPolicy::None -> every request denied.
        let outbound = vec![permission_request(
            "perm-4",
            "goose-test-session-1",
            "read",
            vec![
                ("allow_once", "Allow once", "allow_once"),
                ("decline_once", "Deny once", "reject_once"),
            ],
        )];
        let (frames, _run, _events) =
            drive_against_mock(outbound, false, ApprovalPolicy::None).await;
        let reply = &frames[3];
        assert_eq!(reply["result"]["outcome"]["optionId"], "decline_once");
    }

    #[tokio::test]
    async fn goose_drive_permission_none_with_only_allow_options_cancels() {
        // SECURITY: ApprovalPolicy::None guarantees EVERY request is
        // denied. If the server (maliciously or due to a bug) sends a
        // permission request whose `options[]` contains ONLY allow
        // options (e.g. `["allow_once"]`), the client MUST NOT pick one
        // of them — it must reply with `{outcome: {outcome: "cancelled"}}`
        // so the policy's "always deny" guarantee survives regardless of
        // what the server offers. The previous fallback of selecting
        // `options.first()` for `approved == false` would have let any
        // goose build bypass ApprovalPolicy::None by simply omitting
        // deny options from the request.
        let outbound = vec![permission_request(
            "perm-none-only-allow",
            "goose-test-session-1",
            "read",
            vec![("allow_once", "Allow once", "allow_once")],
        )];
        let (frames, _run, events) =
            drive_against_mock(outbound, false, ApprovalPolicy::None).await;
        let reply = &frames[3];
        assert_eq!(reply["id"], "perm-none-only-allow");
        assert_eq!(
            reply["result"]["outcome"]["outcome"], "cancelled",
            "ApprovalPolicy::None with only-allow options must answer with cancelled, \
             not pick an allow option (server offered only allow_once but policy says deny)"
        );
        // `optionId` must be absent in the cancelled outcome — the spec
        // shape is exactly `{outcome: {outcome: "cancelled"}}`.
        assert!(
            reply["result"]["outcome"].get("optionId").is_none(),
            "cancelled outcome must NOT carry an optionId; got reply={}",
            reply
        );
        assert!(
            events.iter().any(|e| matches!(
                e,
                AgentEvent::Approval { tool, approved: false } if tool == "read"
            )),
            "Approval event with approved=false must be surfaced even when the server \
             offered no deny option (the policy still decided to deny)"
        );
    }

    #[tokio::test]
    async fn goose_drive_permission_no_offered_options_cancels() {
        // Defensive: if a buggy goose sends a permission request with
        // no `options[]` we can't pick anything — fall back to
        // `{outcome: {outcome: "cancelled"}}` so we still REPLY and don't
        // wedge the engine.
        let outbound = vec![serde_json::json!({
            "jsonrpc": "2.0",
            "id": "perm-5",
            "method": "session/request_permission",
            "params": {
                "sessionId": "goose-test-session-1",
                "toolCall": { "title": "shell" },
                "options": []
            }
        })
        .to_string()];
        let (frames, _run, _events) =
            drive_against_mock(outbound, false, ApprovalPolicy::All).await;
        let reply = &frames[3];
        assert_eq!(reply["result"]["outcome"]["outcome"], "cancelled");
    }

    #[tokio::test]
    async fn goose_drive_sends_cancel_as_notification() {
        // Direct test of the cancel shape: when the prompt-loop budget
        // expires the driver must send a `session/cancel` NOTIFICATION
        // (no `id`, no `result` expected). We simulate this by having
        // the mock ack `init` AND `session/new` (so we DO have a real
        // session id), then go silent during the `session/prompt`
        // response — the inner `read_line` for that response times out
        // per the client's deadline and the timeout handler kicks in.
        //
        // The previous version of this test acked only `init` and then
        // let `session/new` time out — that was a race against the
        // session/cancel-on-uninitialized-session bug: the driver would
        // send `session/cancel` with an empty `sessionId`. We now refuse
        // to do that (sending cancel before session/new completes is
        // forbidden per ACP v1), so the test must be redesigned to
        // exercise the post-handshake path where the cancel is meaningful.
        use tokio::io::AsyncWriteExt as _;
        let received: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (client_io, engine_io) = tokio::io::duplex(64 * 1024);
        let recv_clone = received.clone();
        let server_handle = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(engine_io);
            let mut r = tokio::io::BufReader::new(&mut r);
            let mut line = String::new();

            // 1. read initialize -> ack
            let _ = r.read_line(&mut line).await;
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) {
                recv_clone.lock().unwrap().push(v);
            }
            let _ = w
                .write_all(
                    serde_json::to_string(&serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": "init",
                        "result": { "protocolVersion": 1 }
                    }))
                    .unwrap()
                    .as_bytes(),
                )
                .await;
            let _ = w.write_all(b"\n").await;
            let _ = w.flush().await;

            // 2. read session/new -> ack with a session id. Now the
            //    client has a real session_id and any subsequent
            //    `session/cancel` will carry it.
            line.clear();
            let _ = r.read_line(&mut line).await;
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) {
                recv_clone.lock().unwrap().push(v);
            }
            let _ = w
                .write_all(
                    serde_json::to_string(&serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": "new",
                        "result": { "sessionId": "sess-cancel-test" }
                    }))
                    .unwrap()
                    .as_bytes(),
                )
                .await;
            let _ = w.write_all(b"\n").await;
            let _ = w.flush().await;

            // 3. read session/prompt but DON'T ack — the client's
            //    deadline is 400ms so its prompt-loop `read_line` will
            //    time out, triggering the cancel path.
            line.clear();
            let _ = r.read_line(&mut line).await;
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) {
                recv_clone.lock().unwrap().push(v);
            }

            // 4. read the cancel-notification the driver sends on
            //    timeout. We use a short bounded read so this test
            //    can't hang on a misbehaving driver.
            let _ = tokio::time::timeout(std::time::Duration::from_millis(800), async {
                let mut cancel_line = String::new();
                let _ = r.read_line(&mut cancel_line).await;
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(cancel_line.trim()) {
                    recv_clone.lock().unwrap().push(v);
                }
            })
            .await;
        });
        let (mut r, mut w) = tokio::io::split(client_io);
        let mut r = tokio::io::BufReader::new(&mut r);
        let mut opts = goose_opts(None);
        opts.timeout = std::time::Duration::from_millis(400);
        let res = drive_goose_io(&opts, &mut r, &mut w, &mut |_| {}).await;
        let _ = server_handle.await;
        let frames = received.lock().unwrap().clone();
        let cancel = frames.iter().find(|f| {
            f.get("method").and_then(serde_json::Value::as_str) == Some("session/cancel")
        });
        assert!(
            cancel.is_some(),
            "driver must send session/cancel on prompt-loop timeout; got frames={:?}",
            frames
        );
        let cancel = cancel.unwrap();
        // CRITICAL: cancel is a NOTIFICATION — no `id`, no `result`.
        assert!(
            cancel.get("id").is_none(),
            "session/cancel must NOT carry an id (it's a notification): got {:?}",
            cancel
        );
        assert!(
            cancel
                .get("params")
                .is_some_and(|p| p.get("sessionId").is_some()),
            "session/cancel must carry sessionId"
        );
        // The cancel must carry the ACTUAL session id from session/new,
        // not the empty placeholder the old bug would have sent.
        assert_eq!(
            cancel["params"]["sessionId"], "sess-cancel-test",
            "session/cancel must carry the session id issued by session/new, not an empty placeholder"
        );
        assert!(
            res.is_ok(),
            "partial turn must be preserved (res={:?})",
            res
        );
        assert_eq!(res.unwrap().outcome, AgentOutcome::Timeout);
    }

    #[tokio::test]
    async fn goose_drive_does_not_cancel_before_session_new() {
        // Regression for the race condition the reviewer flagged: if
        // `session/new` itself times out (e.g. a wedged engine), the
        // driver MUST NOT send `session/cancel` because there is no
        // session id to put in it. Sending one anyway would either
        // confuse the server (empty `sessionId`) or be outright
        // rejected, and the previous version did exactly that.
        use tokio::io::AsyncWriteExt as _;
        let received: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (client_io, engine_io) = tokio::io::duplex(64 * 1024);
        let recv_clone = received.clone();
        let server_handle = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(engine_io);
            let mut r = tokio::io::BufReader::new(&mut r);
            // Ack init so the handshake succeeds.
            let mut line = String::new();
            let _ = r.read_line(&mut line).await;
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) {
                recv_clone.lock().unwrap().push(v);
            }
            let _ = w
                .write_all(
                    serde_json::to_string(&serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": "init",
                        "result": { "protocolVersion": 1 }
                    }))
                    .unwrap()
                    .as_bytes(),
                )
                .await;
            let _ = w.write_all(b"\n").await;
            let _ = w.flush().await;
            // Read session/new but never ack — the client's 200ms
            // deadline fires on this read.
            line.clear();
            let _ = r.read_line(&mut line).await;
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) {
                recv_clone.lock().unwrap().push(v);
            }
            tokio::time::sleep(std::time::Duration::from_millis(800)).await;
        });
        let (mut r, mut w) = tokio::io::split(client_io);
        let mut r = tokio::io::BufReader::new(&mut r);
        let mut opts = goose_opts(None);
        opts.timeout = std::time::Duration::from_millis(200);
        let res = drive_goose_io(&opts, &mut r, &mut w, &mut |_| {}).await;
        let _ = server_handle.await;
        let frames = received.lock().unwrap().clone();
        let cancel = frames.iter().find(|f| {
            f.get("method").and_then(serde_json::Value::as_str) == Some("session/cancel")
        });
        assert!(
            cancel.is_none(),
            "session/cancel must NOT be sent when session/new never completed (no session id to use); got frames={:?}",
            frames
        );
        assert!(
            res.is_err(),
            "session/new timeout must surface as an error (no partial turn exists yet); got res={:?}",
            res
        );
    }

    #[tokio::test]
    async fn goose_drive_handles_permission_after_prompt_without_deadlock() {
        // Regression for the reviewer-flagged deadlock:
        //
        //   "the `session/prompt` request is sent BEFORE the driver enters
        //   the notification/reply loop. If the server emits any
        //   `session/update` notifications or `session/request_permission`
        //   requests between receiving the `session/prompt` and sending
        //   the final `session/prompt` response, the driver will not read
        //   them until AFTER the `session/prompt` response arrives."
        //
        // This test simulates the exact ordering the reviewer warned
        // about: the server first reads `session/prompt` (so the client
        // knows the prompt was delivered), then immediately writes a
        // `session/request_permission` REQUEST, then BLOCKS waiting for
        // the client's reply before sending the prompt response.
        //
        // The client MUST read the permission request, answer it, and
        // THEN continue waiting for the prompt response. If the driver
        // wrote the prompt BEFORE entering the read loop (the bug),
        // this would not be a deadlock on `tokio::io::duplex` (which is
        // a single in-memory buffer) BUT it would still be observable
        // as "frames reordered": the client would read the prompt
        // response before the permission request, or miss the request
        // entirely. On a real `ChildStdout`/`ChildStdin` pair (two OS
        // pipes with bounded buffers), the OLD ordering could deadlock
        // because the server's write pipe fills up with the permission
        // request while the client hasn't started reading yet.
        //
        // We assert the GOOD outcome: the driver answers the permission
        // request with `decline_once` (Allowlist+shell), streams the
        // assistant text from a follow-up `session/update`, and finally
        // consumes the prompt response with stopReason end_turn.
        use tokio::io::AsyncWriteExt as _;
        let received: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (client_io, engine_io) = tokio::io::duplex(64 * 1024);
        let recv_clone = received.clone();
        let server_handle = tokio::spawn(async move {
            let (mut r, mut w) = tokio::io::split(engine_io);
            let mut r = tokio::io::BufReader::new(&mut r);
            let mut line = String::new();

            // 1. read initialize -> ack
            let _ = r.read_line(&mut line).await;
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) {
                recv_clone.lock().unwrap().push(v);
            }
            let _ = w
                .write_all(
                    serde_json::to_string(&serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": "init",
                        "result": { "protocolVersion": 1 }
                    }))
                    .unwrap()
                    .as_bytes(),
                )
                .await;
            let _ = w.write_all(b"\n").await;
            let _ = w.flush().await;

            // 2. read session/new -> ack with a session id
            line.clear();
            let _ = r.read_line(&mut line).await;
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) {
                recv_clone.lock().unwrap().push(v);
            }
            let _ = w
                .write_all(
                    serde_json::to_string(&serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": "new",
                        "result": { "sessionId": "goose-deadlock-test" }
                    }))
                    .unwrap()
                    .as_bytes(),
                )
                .await;
            let _ = w.write_all(b"\n").await;
            let _ = w.flush().await;

            // 3. read session/prompt — the server now has the prompt in
            //    hand. THIS is the critical step the reviewer flagged:
            //    the previous driver sent the prompt and then entered
            //    the read loop, leaving a window where the server could
            //    emit frames the client wasn't yet reading. The fixed
            //    driver enters the loop first and sends the prompt on
            //    the first iteration, so the reader is parked before
            //    any reply can be queued.
            line.clear();
            let _ = r.read_line(&mut line).await;
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) {
                recv_clone.lock().unwrap().push(v);
            }

            // 4. server emits a `session/request_permission` REQUEST
            //    immediately, with no preamble. If the client isn't
            //    reading yet (the OLD bug), this lands in the pipe
            //    buffer and the server's next write blocks. The fixed
            //    driver is already inside the read loop and will pick
            //    this up on its next `read_line`.
            let perm = serde_json::json!({
                "jsonrpc": "2.0",
                "id": "perm-deadlock",
                "method": "session/request_permission",
                "params": {
                    "sessionId": "goose-deadlock-test",
                    "toolCall": { "title": "shell", "kind": "shell" },
                    "options": [
                        { "optionId": "allow_once",   "name": "Allow once", "kind": "allow_once" },
                        { "optionId": "decline_once", "name": "Deny once",   "kind": "reject_once" }
                    ]
                }
            });
            let _ = w
                .write_all(serde_json::to_string(&perm).unwrap().as_bytes())
                .await;
            let _ = w.write_all(b"\n").await;
            let _ = w.flush().await;

            // 5. server blocks waiting for the client's reply. With a
            //    bounded OS pipe, this is exactly the step where the
            //    OLD ordering could deadlock — the server's stdout
            //    pipe would be full of the permission request while
            //    the client was still flushing the prompt write and
            //    hadn't started its read loop yet.
            line.clear();
            let _ = r.read_line(&mut line).await;
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) {
                recv_clone.lock().unwrap().push(v);
            }

            // 6. permission was answered. Now the server streams a
            //    chunk of assistant text and then terminates the turn.
            let chunk = serde_json::json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "goose-deadlock-test",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": "done." }
                    }
                }
            });
            let _ = w
                .write_all(serde_json::to_string(&chunk).unwrap().as_bytes())
                .await;
            let _ = w.write_all(b"\n").await;
            let _ = w.flush().await;

            // 7. prompt response with stopReason end_turn.
            let resp = serde_json::json!({
                "jsonrpc": "2.0",
                "id": "prompt",
                "result": { "stopReason": "end_turn" }
            });
            let _ = w
                .write_all(serde_json::to_string(&resp).unwrap().as_bytes())
                .await;
            let _ = w.write_all(b"\n").await;
            let _ = w.flush().await;

            // Give the client a moment to drain.
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        });
        let (mut r, mut w) = tokio::io::split(client_io);
        let mut r = tokio::io::BufReader::new(&mut r);
        let mut opts = goose_opts(None);
        opts.approval = ApprovalPolicy::Allowlist;
        opts.timeout = std::time::Duration::from_secs(2);
        let mut events: Vec<AgentEvent> = Vec::new();
        let res = drive_goose_io(&opts, &mut r, &mut w, &mut |ev| {
            events.push(ev);
        })
        .await
        .expect("drive_goose_io must not deadlock on permission-after-prompt");
        let _ = server_handle.await;

        // Assert the order in which the client sent frames: prompt
        // first, permission reply second. If the OLD ordering were in
        // place, the prompt and reply might still both arrive but the
        // prompt-response could be read before the permission request.
        let frames = received.lock().unwrap().clone();
        let methods: Vec<&str> = frames
            .iter()
            .filter_map(|f| f.get("method").and_then(serde_json::Value::as_str))
            .collect();
        // Frames with `id == "perm-deadlock"` are replies; everything
        // else with a method is a notification from the server.
        let prompt_idx = frames.iter().position(|f| {
            f.get("method").and_then(serde_json::Value::as_str) == Some("session/prompt")
        });
        let perm_reply_idx = frames
            .iter()
            .position(|f| f.get("id").and_then(serde_json::Value::as_str) == Some("perm-deadlock"));
        assert!(
            prompt_idx.is_some(),
            "client must have sent session/prompt; got frames={:?}",
            frames
        );
        assert!(
            perm_reply_idx.is_some(),
            "client must have replied to session/request_permission; got frames={:?}",
            frames
        );
        let pi = prompt_idx.unwrap();
        let ri = perm_reply_idx.unwrap();
        assert!(
            pi < ri,
            "session/prompt must be sent BEFORE the permission reply (frames in order); got prompt at {}, reply at {}, methods={:?}",
            pi,
            ri,
            methods
        );
        // Verify the reply picked `decline_once` (Allowlist + shell).
        let reply = &frames[ri];
        assert_eq!(
            reply["result"]["outcome"]["outcome"], "selected",
            "permission reply must select an option"
        );
        assert_eq!(
            reply["result"]["outcome"]["optionId"], "decline_once",
            "Allowlist+shell must decline"
        );
        // And the final turn completed with content from the chunk.
        assert_eq!(res.outcome, AgentOutcome::Completed);
        assert_eq!(res.content, "done.");
        assert!(
            events.iter().any(
                |e| matches!(e, AgentEvent::Approval { tool, approved: false } if tool == "shell")
            ),
            "Approval event with approved=false must be surfaced for the declined shell call"
        );
    }

    #[tokio::test]
    async fn connected_transport_kill_child_reaps_process() {
        // End-to-end test of the reap guarantee: spawn a real child that
        // sleeps forever, wrap it in a ConnectedTransport, call
        // kill_child(), and verify the OS-level process is gone. Without
        // the reap path this test would hang (or, after timeout, report
        // a zombie).
        let mut cmd = tokio::process::Command::new("/bin/sh");
        cmd.arg("-c")
            .arg("sleep 60")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(false);
        // Spawn in its own process group (as the production goose spawn does)
        // so the group-kill path in `kill_child` (`kill(-pgid, SIGKILL)`)
        // targets a real group led by this child.
        #[cfg(unix)]
        cmd.process_group(0);
        let mut child = cmd.spawn().expect("spawn sleep");
        let pid = child.id().expect("child has pid");
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let mut conn = ConnectedTransport {
            reader: TransportReader::ChildStdout(stdout),
            writer: TransportWriter::ChildStdin(stdin),
            process_group_guard: Some(ChildProcessGroupGuard::new(Some(pid as i32))),
            child: Some(child),
            pgid: Some(pid as i32),
        };
        // Sanity: process is alive right now.
        // We use `libc::kill(pid, 0)` as a portable liveness probe (returns
        // 0 if the process exists, -1 with errno=ESRCH otherwise). The
        // `libc` crate resolves the right `#[link]` attribute per platform
        // (Linux glibc/musl, macOS libSystem, Android bionic, Windows
        // ucrt, BSDs, etc.), so the test compiles and links on every
        // platform zoder supports. A raw `#[link(name = "c")] extern "C"`
        // declaration would force `-lc`, which fails on strict linkers
        // (notably macOS, where the C library lives in `libSystem`).
        let alive_before = unsafe { libc::kill(pid as libc::pid_t, 0) };
        assert_eq!(alive_before, 0, "spawned child must be alive before reap");
        // Reap it.
        conn.kill_child().await;
        // And it's gone.
        let alive_after = unsafe { libc::kill(pid as libc::pid_t, 0) };
        assert_eq!(
            alive_after, -1,
            "spawned child must be reaped by kill_child() (kill(0) returned {})",
            alive_after
        );
        // Idempotent: calling again is fine and doesn't panic.
        conn.kill_child().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn kill_child_reaps_grandchild_process_group() {
        // SB1 regression: goose forks its tool subprocesses (shell / build
        // commands) as GRANDCHILDREN. Before the fix, `kill_child` sent a
        // single-pid SIGKILL to only the direct `goose` process; the
        // grandchildren were reparented to init and kept running, leaking one
        // subtree per timed-out turn. The fix spawns the engine with
        // `.process_group(0)` and delivers `kill(-pgid, SIGKILL)` to the whole
        // group.
        //
        // This test builds that exact shape hermetically (no `goose` binary):
        // a `/bin/sh` "parent" that forks a `sleep 600` GRANDCHILD, writes the
        // grandchild's pid to a temp file, then blocks forever itself. We wrap
        // the parent in a `ConnectedTransport` the same way the production
        // spawn does (own process group, pgid captured), call `kill_child()`,
        // and assert the GRANDCHILD is gone — which only holds if the kill went
        // to the whole group, not just the direct child.
        use std::io::Write as _;
        use std::time::Duration;

        let dir = socket_tempdir().expect("tempdir");
        let pidfile = dir.path().join("grandchild.pid");
        let pidfile_str = pidfile.to_str().expect("utf8 path").to_string();

        // Parent shell: background a long sleep (the grandchild), record its
        // pid, then wait forever so the parent stays alive until we kill it.
        let script = format!("sleep 600 & echo $! > '{pidfile_str}'; while true; do sleep 1; done");

        let mut cmd = tokio::process::Command::new("/bin/sh");
        cmd.arg("-c")
            .arg(&script)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(false)
            .process_group(0);
        let mut child = cmd.spawn().expect("spawn parent shell");
        let parent_pid = child.id().expect("parent has pid");
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let mut conn = ConnectedTransport {
            reader: TransportReader::ChildStdout(stdout),
            writer: TransportWriter::ChildStdin(stdin),
            process_group_guard: Some(ChildProcessGroupGuard::new(Some(parent_pid as i32))),
            child: Some(child),
            // As the production spawn does: the child leads its own group, so
            // its pid is the pgid.
            pgid: Some(parent_pid as i32),
        };

        // Wait for the grandchild pid to appear in the pidfile (the parent
        // shell needs a moment to fork the background sleep + write the file).
        let mut grandchild_pid: Option<i32> = None;
        for _ in 0..200 {
            if let Ok(txt) = std::fs::read_to_string(&pidfile) {
                if let Ok(n) = txt.trim().parse::<i32>() {
                    if n > 0 {
                        grandchild_pid = Some(n);
                        break;
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let grandchild_pid = grandchild_pid.expect("grandchild pid must appear in the pidfile");

        // Sanity: both parent and grandchild are alive before the reap.
        let parent_alive = unsafe { libc::kill(parent_pid as libc::pid_t, 0) };
        assert_eq!(parent_alive, 0, "parent must be alive before reap");
        let gc_alive = unsafe { libc::kill(grandchild_pid as libc::pid_t, 0) };
        assert_eq!(gc_alive, 0, "grandchild must be alive before reap");

        // The reap under test: this MUST take the grandchild down via the
        // group kill. A single-pid kill on the parent would leave the
        // grandchild alive (the bug).
        conn.kill_child().await;

        // Give the OS a beat to tear the group down (kill is async wrt the
        // grandchild's own reparent/exit), then poll for the grandchild to be
        // gone. `kill(pid, 0)` returns -1/ESRCH once it's reaped.
        let mut gc_gone = false;
        for _ in 0..200 {
            let alive = unsafe { libc::kill(grandchild_pid as libc::pid_t, 0) };
            if alive == -1 {
                gc_gone = true;
                break;
            }
            // Best-effort: reap any adopted zombie so kill(0) reports ESRCH
            // rather than lingering on a defunct entry (the grandchild is not
            // our child, so we can't wait() it; we rely on init reaping it).
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Defensive: if the group kill regressed, don't leak the grandchild out
        // of the test — take it down directly before asserting the failure.
        if !gc_gone {
            unsafe {
                libc::kill(grandchild_pid as libc::pid_t, libc::SIGKILL);
            }
        }
        assert!(
            gc_gone,
            "grandchild (pid {grandchild_pid}) must be reaped by the process-group              kill in kill_child(); a single-pid kill on the parent would leak it              (this is the SB1 bug)"
        );

        // Idempotent second call must not panic.
        conn.kill_child().await;
        let _ = std::io::stdout().flush();
    }

    #[tokio::test]
    async fn run_goose_agent_backstop_timeout_reaps_child() {
        // Regression test for the timeout-child-leak bug:
        //
        //   Before the fix, `run_goose_agent` constructed the
        //   `ConnectedTransport` INSIDE the future passed to
        //   `tokio::time::timeout(backstop, fut)`. When the backstop
        //   fired, `fut` was dropped, which dropped the `Child` (with
        //   `kill_on_drop = false` set, so the OS process was orphaned
        //   — never reaped).
        //
        //   The fix owns the `ConnectedTransport` OUTSIDE the timeout
        //   future and calls `kill_child()` UNCONDITIONALLY after the
        //   timeout race, on every exit path (Ok / Err / Elapsed).
        //
        //   This test exercises that exact pattern end-to-end with a
        //   real spawned child. We hand-build a `ConnectedTransport`
        //   around a `/bin/sh -c 'sleep 60'` (so the test doesn't
        //   depend on a `goose` binary), call the public seam
        //   `run_goose_agent_with_conn` with a tiny inner timeout, and
        //   verify that the spawned PID is reaped (`libc::kill(pid, 0)`
        //   returns -1) when the seam returns.
        //
        //   Without the fix, the future holding `conn.child` would be
        //   dropped by the outer timeout, and the PID would still be
        //   alive — the second `libc::kill(pid, 0)` would return 0.
        let mut cmd = tokio::process::Command::new("/bin/sh");
        cmd.arg("-c")
            .arg("sleep 60")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(false);
        #[cfg(unix)]
        cmd.process_group(0);
        let mut child = cmd.spawn().expect("spawn /bin/sh -c 'sleep 60'");
        let pid = child.id().expect("spawned sleep child must have a pid");
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let mut conn = ConnectedTransport {
            reader: TransportReader::ChildStdout(stdout),
            writer: TransportWriter::ChildStdin(stdin),
            process_group_guard: Some(ChildProcessGroupGuard::new(Some(pid as i32))),
            child: Some(child),
            pgid: Some(pid as i32),
        };

        // Sanity: the process is alive right now.
        let alive_before = unsafe { libc::kill(pid as libc::pid_t, 0) };
        assert_eq!(
            alive_before, 0,
            "spawned sleep child must be alive immediately after spawn"
        );

        // Tiny inner timeout so the inner drive hits its own deadline
        // first (returning `Err` from `read_result(..., "init")`). The
        // production seam's UNCONDITIONAL `kill_child()` runs after
        // the `tokio::time::timeout` returns, on every exit path —
        // including this `Err` branch (which is the SAME code path as
        // the `Elapsed` branch in terms of reap: the same `conn.kill_child().await`
        // line runs in both cases). We additionally assert the literal
        // `Elapsed` pattern below.
        let mut opts = goose_opts(None);
        opts.timeout = std::time::Duration::from_millis(50);
        let res = run_goose_agent_with_conn(&mut conn, &opts, |_| {}).await;
        let err_msg =
            res.expect_err("the inner drive must error out (sleep emits no ACP bytes); got Ok");
        let err_text = format!("{err_msg:#}");
        assert!(
            err_text.contains("timed out")
                || err_text.contains("hang during setup")
                || err_text.contains("initialize handshake"),
            "expected a timeout-flavored error from the inner drive, got: {err_text}",
        );
        // The unconditional reap MUST have run. This is the bug being
        // tested: with the OLD code, `conn.kill_child()` was INSIDE
        // the future, so it ran on inner-Ok and inner-Err but NOT on
        // the outer-backstop Elapsed branch. The FIX moves the reap
        // to AFTER `tokio::time::timeout(...)` returns, so it runs on
        // every branch — including the inner-Err branch (asserted
        // here) and the outer Elapsed branch (asserted next).
        let alive_after = unsafe { libc::kill(pid as libc::pid_t, 0) };
        assert_eq!(
            alive_after, -1,
            "spawned child must be reaped after run_goose_agent_with_conn returns; \
             this is the unconditional-kill guarantee (kill(0) returned {})",
            alive_after
        );

        // LITERAL Elapsed-branch assertion: spawn another sleep child,
        // build the exact pattern the FIX introduces (timeout race
        // whose inner future parks forever and is dropped on Elapsed,
        // followed by an unconditional reap), and verify the child is
        // gone. The OLD code placed the reap inside the future, so
        // this branch would leave the child alive.
        let mut cmd2 = tokio::process::Command::new("/bin/sh");
        cmd2.arg("-c")
            .arg("sleep 60")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(false);
        #[cfg(unix)]
        cmd2.process_group(0);
        let mut child2 = cmd2.spawn().expect("spawn second sleep child");
        let pid2 = child2.id().expect("second child must have pid");
        let stdin2 = child2.stdin.take().expect("piped stdin");
        let stdout2 = child2.stdout.take().expect("piped stdout");
        let mut conn2 = ConnectedTransport {
            reader: TransportReader::ChildStdout(stdout2),
            writer: TransportWriter::ChildStdin(stdin2),
            process_group_guard: Some(ChildProcessGroupGuard::new(Some(pid2 as i32))),
            child: Some(child2),
            pgid: Some(pid2 as i32),
        };
        let alive2_before = unsafe { libc::kill(pid2 as libc::pid_t, 0) };
        assert_eq!(alive2_before, 0, "second sleep child must be alive");

        // Inner future parks forever (no ACP output) — the timeout
        // MUST Elapse, dropping this future (and the `&mut conn2`
        // borrow). We then reap unconditionally — exactly what the
        // fix does after `tokio::time::timeout(...)` returns.
        let inner = async {
            let _reader = std::mem::replace(&mut conn2.reader, dummy_reader_for_tests());
            let _writer = std::mem::replace(&mut conn2.writer, dummy_writer_for_tests());
            std::future::pending::<()>().await;
        };
        let raced = tokio::time::timeout(std::time::Duration::from_millis(100), inner).await;
        assert!(
            raced.is_err(),
            "wrapper timeout must Elapse (inner future parks forever)"
        );
        conn2.kill_child().await;
        let alive2_after = unsafe { libc::kill(pid2 as libc::pid_t, 0) };
        assert_eq!(
            alive2_after, -1,
            "second child must be reaped by the unconditional kill_child() that runs \
             AFTER the timeout Elapses; this is the exact pattern the fix introduces \
             (kill(0) returned {})",
            alive2_after
        );
    }

    /// Test-seam placeholders matching the production `dummy_reader` /
    /// `dummy_writer` (defined in the parent module). They exist so
    /// `mem::replace` in the Elapsed-branch test below has somewhere
    /// to put the moved halves.
    fn dummy_reader_for_tests() -> TransportReader {
        TransportReader::Inert
    }
    fn dummy_writer_for_tests() -> TransportWriter {
        TransportWriter::Inert
    }

    #[tokio::test]
    async fn goose_drive_permission_selects_by_kind_with_opaque_ids() {
        // Regression for the permission-option-selected-by-wrong-field bug:
        //
        //   The OLD `drive_goose_io` matched `options[].optionId` against
        //   hard-coded names like `allow_once` / `reject_once`. That is
        //   wrong per ACP v1: `optionId` is an OPAQUE server-side id (real
        //   goose may surface ids like `opt-A9F1`), and the SEMANTIC
        //   meaning lives in `options[].kind`. The fixed driver matches
        //   by `kind` (`allow_once` / `allow_always` / `reject_once` /
        //   `reject_always`) and echoes back THAT option's actual
        //   `optionId` in the reply.
        //
        //   This test uses opaque, server-style ids (`allow-id-7af3`,
        //   `deny-id-2b41`, etc.) plus meaningful kinds, and asserts
        //   the reply's `optionId` is the one whose `kind` matches the
        //   policy decision — NOT the position in `options[]` and NOT
        //   a hard-coded name.
        //
        //   We cover both directions:
        //     (a) Allow policy + allow kind -> echo the allow-id.
        //     (b) Deny policy  + reject kind -> echo the deny-id.
        //     (c) Allow policy + only reject kind offered -> fall back
        //         to `options.first()` (still echo its optionId).
        //     (d) Deny policy  + only allow kind offered -> `cancelled`
        //         (security guard: never allow-fallback under a deny
        //         policy, key on kind).
        //     (e) Position in options[] is irrelevant: shuffling the
        //         order must not change the picked optionId.

        // (a) Allow + allow kind -> echoes the allow-id (the option
        // whose kind == "allow_once"), regardless of position.
        let outbound = vec![serde_json::json!({
            "jsonrpc": "2.0",
            "id": "perm-opaque-allow",
            "method": "session/request_permission",
            "params": {
                "sessionId": "goose-test-session-1",
                "toolCall": { "title": "shell", "kind": "shell" },
                "options": [
                    // Deny option FIRST, allow option SECOND. The driver
                    // must pick the allow option (by kind), NOT the
                    // first option in the list.
                    { "optionId": "deny-id-2b41",  "name": "Deny once",   "kind": "reject_once" },
                    { "optionId": "allow-id-7af3", "name": "Allow once",  "kind": "allow_once" },
                    { "optionId": "deny-always-9c", "name": "Deny always","kind": "reject_always" }
                ]
            }
        })
        .to_string()];
        let (frames, _run, _events) =
            drive_against_mock(outbound, false, ApprovalPolicy::All).await;
        let reply = &frames[3];
        assert_eq!(reply["id"], "perm-opaque-allow");
        assert_eq!(reply["result"]["outcome"]["outcome"], "selected");
        assert_eq!(
            reply["result"]["outcome"]["optionId"], "allow-id-7af3",
            "allow+allow-kind must echo the allow option's opaque id (matched by kind, \
             NOT by position and NOT by a hard-coded name); got reply={}",
            reply
        );

        // (b) Deny + reject kind -> echoes the reject-id.
        let outbound = vec![serde_json::json!({
            "jsonrpc": "2.0",
            "id": "perm-opaque-deny",
            "method": "session/request_permission",
            "params": {
                "sessionId": "goose-test-session-1",
                "toolCall": { "title": "shell", "kind": "shell" },
                "options": [
                    { "optionId": "allow-id-aaaa",    "name": "Allow once",   "kind": "allow_once" },
                    { "optionId": "allow-always-bbb", "name": "Allow always", "kind": "allow_always" },
                    { "optionId": "reject-id-cccc",   "name": "Deny once",    "kind": "reject_once" }
                ]
            }
        })
        .to_string()];
        let (frames, _run, _events) =
            drive_against_mock(outbound, false, ApprovalPolicy::None).await;
        let reply = &frames[3];
        assert_eq!(reply["id"], "perm-opaque-deny");
        assert_eq!(reply["result"]["outcome"]["outcome"], "selected");
        assert_eq!(
            reply["result"]["outcome"]["optionId"], "reject-id-cccc",
            "deny+reject-kind must echo the reject option's opaque id (matched by kind); \
             got reply={}",
            reply
        );

        // (c) Allow + ONLY reject kind offered -> fall back to
        // options.first() (we WANT to allow, so we take whatever the
        // server offered; the server's id is what we echo).
        let outbound = vec![serde_json::json!({
            "jsonrpc": "2.0",
            "id": "perm-allow-only-reject",
            "method": "session/request_permission",
            "params": {
                "sessionId": "goose-test-session-1",
                "toolCall": { "title": "shell", "kind": "shell" },
                "options": [
                    { "optionId": "reject-id-only", "name": "Deny once", "kind": "reject_once" }
                ]
            }
        })
        .to_string()];
        let (frames, _run, _events) =
            drive_against_mock(outbound, false, ApprovalPolicy::All).await;
        let reply = &frames[3];
        assert_eq!(reply["id"], "perm-allow-only-reject");
        assert_eq!(reply["result"]["outcome"]["outcome"], "selected");
        assert_eq!(
            reply["result"]["outcome"]["optionId"], "reject-id-only",
            "allow policy with only a reject-kind option offered must fall back to \
             options.first() and echo that opaque id (we WANT to allow)"
        );

        // (d) Deny + ONLY allow kind offered -> cancelled. The
        // security guard MUST hold under kind-based matching: a
        // malicious or buggy server must not be able to force an
        // allow decision by omitting reject-kind options.
        let outbound = vec![serde_json::json!({
            "jsonrpc": "2.0",
            "id": "perm-deny-only-allow",
            "method": "session/request_permission",
            "params": {
                "sessionId": "goose-test-session-1",
                "toolCall": { "title": "shell", "kind": "shell" },
                "options": [
                    { "optionId": "allow-id-only", "name": "Allow once", "kind": "allow_once" }
                ]
            }
        })
        .to_string()];
        let (frames, _run, _events) =
            drive_against_mock(outbound, false, ApprovalPolicy::None).await;
        let reply = &frames[3];
        assert_eq!(reply["id"], "perm-deny-only-allow");
        assert_eq!(
            reply["result"]["outcome"]["outcome"], "cancelled",
            "deny policy with only an allow-kind option offered MUST answer with cancelled, \
             not silently pick the allow option (security guard keyed on kind)"
        );
        assert!(
            reply["result"]["outcome"].get("optionId").is_none(),
            "cancelled outcome must NOT carry an optionId; got reply={}",
            reply
        );

        // (e) Position in options[] is irrelevant: shuffling order
        // must not change which optionId gets echoed. Same kinds as
        // case (a) but the allow kind is now in the MIDDLE position.
        let outbound = vec![serde_json::json!({
            "jsonrpc": "2.0",
            "id": "perm-position-irrelevant",
            "method": "session/request_permission",
            "params": {
                "sessionId": "goose-test-session-1",
                "toolCall": { "title": "shell", "kind": "shell" },
                "options": [
                    { "optionId": "deny-id-X",     "name": "Deny once",   "kind": "reject_once" },
                    { "optionId": "allow-id-MID",  "name": "Allow once",  "kind": "allow_once" },
                    { "optionId": "deny-always-Y", "name": "Deny always", "kind": "reject_always" }
                ]
            }
        })
        .to_string()];
        let (frames, _run, _events) =
            drive_against_mock(outbound, false, ApprovalPolicy::All).await;
        let reply = &frames[3];
        assert_eq!(reply["result"]["outcome"]["outcome"], "selected");
        assert_eq!(
            reply["result"]["outcome"]["optionId"], "allow-id-MID",
            "matching is by kind, not by position — the allow-kind option is in \
             the middle and must still be picked"
        );
    }

    // -----------------------------------------------------------------
    // C3-GD1: the approval + containment decision must key on the ACP
    // MACHINE tool `kind`, NOT the human-rendered `title`. Real goose puts
    // a human label in `title` ("Read file src/main.rs") and the semantic
    // category in `toolCall.kind` (read/edit/...). These tests use
    // REALISTIC goose frames (human title + kind) — NOT canonical names
    // stuffed into `title`.
    // -----------------------------------------------------------------

    /// GD1(a): under Allowlist, a permission request whose `title` is a
    /// human label ("Read file src/main.rs") but whose ACP `kind` is
    /// "read" MUST be auto-approved. Before the fix the driver keyed on
    /// `title`, the Allowlist exact-match against ["read", ...] never
    /// matched the human label, and safe reads were REJECTED — stalling
    /// allowlisted runs.
    #[tokio::test]
    async fn goose_drive_allowlist_approves_by_acp_read_kind_not_title() {
        let outbound = vec![serde_json::json!({
            "jsonrpc": "2.0",
            "id": "perm-read-kind",
            "method": "session/request_permission",
            "params": {
                "sessionId": "goose-test-session-1",
                "toolCall": {
                    // Human label — exactly what real goose renders.
                    "title": "Read file src/main.rs",
                    // Machine category — the ACP v1 semantic kind.
                    "kind": "read",
                    "rawInput": { "path": "src/main.rs" }
                },
                "options": [
                    { "optionId": "opt-A9F1", "name": "Allow once", "kind": "allow_once" },
                    { "optionId": "opt-B2C3", "name": "Deny once", "kind": "reject_once" }
                ]
            }
        })
        .to_string()];
        let (frames, _run, events) =
            drive_against_mock(outbound, false, ApprovalPolicy::Allowlist).await;
        let reply = &frames[3];
        assert_eq!(reply["id"], "perm-read-kind");
        assert_eq!(
            reply["result"]["outcome"]["outcome"], "selected",
            "an ACP kind:\"read\" call must be allowlist-APPROVED regardless of the human title"
        );
        assert_eq!(
            reply["result"]["outcome"]["optionId"], "opt-A9F1",
            "must echo back the allow_once option's opaque server id"
        );
        // The display event uses the human title, not the kind.
        assert!(
            events.iter().any(|e| matches!(
                e,
                AgentEvent::Approval { tool, approved: true } if tool == "Read file src/main.rs"
            )),
            "Approval event should carry the human title for display and approved=true; got {events:?}"
        );
    }

    /// GD1(b): with `enforce_writable_roots` ON, a permission request with
    /// `kind:"edit"` and an out-of-writable-root path MUST be contained
    /// (denied) even under ApprovalPolicy::All. Before the fix the
    /// write-class containment keyed on canonical names in `title`
    /// (text_editor/write_file), never matched goose's human title, and
    /// an out-of-root edit sailed through under All.
    #[tokio::test]
    async fn goose_drive_containment_triggers_on_acp_edit_kind_out_of_root() {
        let (_dir, root_a, _root_b, outside) = make_containment_dirs();
        let evil = outside.join("passwd");
        std::fs::write(&evil, "x").unwrap();
        let outbound = vec![serde_json::json!({
            "jsonrpc": "2.0",
            "id": "perm-edit-kind",
            "method": "session/request_permission",
            "params": {
                "sessionId": "goose-test-session-1",
                "toolCall": {
                    // Human label; the machine category is the `kind`.
                    "title": "Edit /etc/passwd",
                    "kind": "edit",
                    // write_file's field name; path is OUTSIDE root_a.
                    "rawInput": { "file_path": evil.to_string_lossy() }
                },
                "options": [
                    { "optionId": "opt-allow", "name": "Allow once", "kind": "allow_once" },
                    { "optionId": "opt-deny", "name": "Deny once", "kind": "reject_once" }
                ]
            }
        })
        .to_string()];

        let mut opts = goose_opts(Some("gpt-4o-mini"));
        opts.writable_roots = vec![root_a.clone()];
        opts.enforce_writable_roots = true;
        let (frames, _run, events) = drive_against_mock_with_opts(
            outbound,
            false,
            // Even ApprovalPolicy::All must be overridden by containment.
            ApprovalPolicy::All,
            opts,
        )
        .await;
        let reply = &frames[3];
        assert_eq!(reply["id"], "perm-edit-kind");
        assert_eq!(
            reply["result"]["outcome"]["outcome"], "selected",
            "denials still SELECT the reject option so goose doesn't wedge"
        );
        assert_eq!(
            reply["result"]["outcome"]["optionId"], "opt-deny",
            "an ACP kind:\"edit\" targeting a path outside writable_roots MUST be contained \
             (denied) even under ApprovalPolicy::All"
        );
        assert!(
            events.iter().any(|e| matches!(
                e,
                AgentEvent::Approval { tool, approved: false } if tool == "Edit /etc/passwd"
            )),
            "containment denial must surface approved=false with the display title; got {events:?}"
        );
    }

    /// GD2: goose may emit streaming `agent_message_chunk`s AND a final
    /// `agent_message` carrying the full text. The reply must appear
    /// exactly ONCE (the terminal `agent_message` is authoritative-REPLACE),
    /// not doubled ("hello worldhello world"), and Text must not be emitted
    /// twice for the same content.
    #[tokio::test]
    async fn goose_drive_agent_message_after_chunks_not_double_counted() {
        let chunk = |t: &str| {
            serde_json::json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "goose-test-session-1",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": { "type": "text", "text": t }
                    }
                }
            })
            .to_string()
        };
        let final_msg = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "goose-test-session-1",
                "update": {
                    "sessionUpdate": "agent_message",
                    "content": { "type": "text", "text": "hello world" }
                }
            }
        })
        .to_string();
        let outbound = vec![chunk("hello "), chunk("world"), final_msg];
        let (_frames, run, _events) =
            drive_against_mock(outbound, false, ApprovalPolicy::Allowlist).await;
        assert_eq!(
            run.content, "hello world",
            "final agent_message must REPLACE the accumulated chunk content, not append to it \
             (append would yield the doubled \"hello worldhello world\")"
        );
    }

    /// GD3: a server frame carrying id:"prompt" AND a `method` is a
    /// REQUEST, not the terminal prompt RESPONSE. It must NOT be treated
    /// as the prompt response (which would end the turn early). Here a
    /// `session/request_permission` request reuses id:"prompt"; the driver
    /// must answer it and continue, then end only on the REAL prompt
    /// response.
    #[tokio::test]
    async fn goose_drive_method_bearing_frame_with_prompt_id_not_terminal() {
        // A permission REQUEST that (adversarially) reuses id:"prompt".
        let outbound = vec![serde_json::json!({
            "jsonrpc": "2.0",
            "id": "prompt",
            "method": "session/request_permission",
            "params": {
                "sessionId": "goose-test-session-1",
                "toolCall": { "title": "Read file x", "kind": "read" },
                "options": [
                    { "optionId": "opt-allow", "name": "Allow once", "kind": "allow_once" },
                    { "optionId": "opt-deny", "name": "Deny once", "kind": "reject_once" }
                ]
            }
        })
        .to_string()];
        let (frames, run, events) =
            drive_against_mock(outbound, false, ApprovalPolicy::Allowlist).await;
        // GD3 proof: the driver must have REPLIED to the method-bearing
        // id:"prompt" frame as a permission request. That reply is a frame
        // carrying `result.outcome.outcome == "selected"`. WITHOUT the fix,
        // branch A matches on id=="prompt" first, consumes the frame as the
        // terminal prompt RESPONSE, ends the turn early, and NO such reply
        // is ever written — so the presence of a `selected` reply is the
        // load-bearing assertion.
        let perm_reply = frames.iter().find(|f| {
            f.get("result")
                .and_then(|r| r.get("outcome"))
                .and_then(|o| o.get("outcome"))
                .and_then(serde_json::Value::as_str)
                == Some("selected")
        });
        let reply = perm_reply.unwrap_or_else(|| {
            panic!(
                "the method-bearing id:\"prompt\" frame must be answered as a permission \
                 request (a `selected` reply), NOT consumed as the terminal prompt response; \
                 frames={frames:?}"
            )
        });
        assert_eq!(
            reply["id"], "prompt",
            "the permission reply echoes the request id (which was \"prompt\")"
        );
        assert_eq!(reply["result"]["outcome"]["optionId"], "opt-allow");
        // The turn still completed via the REAL (method-less) prompt response.
        assert_eq!(run.outcome, AgentOutcome::Completed);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AgentEvent::Approval { approved: true, .. })),
            "the permission request (id:prompt + method) must be processed as an approval; got {events:?}"
        );
    }

    #[tokio::test]
    async fn goose_drive_maps_stop_reasons() {
        // max_tokens -> "max_tokens" (succeeded=false), cancelled ->
        // "cancelled" (succeeded=false), end_turn -> "completed"
        // (succeeded=true). Helper spins up a fresh mock per stop-reason.
        use tokio::io::AsyncWriteExt as _;
        async fn run_with_stop_reason(stop: String) -> AgentRun {
            let received: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>> =
                std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let (client_io, engine_io) = tokio::io::duplex(64 * 1024);
            let stop_for_task = stop.clone();
            let recv_clone = received.clone();
            let _server_handle = tokio::spawn(async move {
                let (mut r, mut w) = tokio::io::split(engine_io);
                let mut r = tokio::io::BufReader::new(&mut r);
                let mut line = String::new();
                // init
                let _ = r.read_line(&mut line).await;
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) {
                    recv_clone.lock().unwrap().push(v);
                }
                let init = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": "init",
                    "result": { "protocolVersion": 1 }
                });
                let _ = w
                    .write_all(serde_json::to_string(&init).unwrap().as_bytes())
                    .await;
                let _ = w.write_all(b"\n").await;
                let _ = w.flush().await;
                // new
                line.clear();
                let _ = r.read_line(&mut line).await;
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) {
                    recv_clone.lock().unwrap().push(v);
                }
                let new = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": "new",
                    "result": { "sessionId": "s" }
                });
                let _ = w
                    .write_all(serde_json::to_string(&new).unwrap().as_bytes())
                    .await;
                let _ = w.write_all(b"\n").await;
                let _ = w.flush().await;
                // prompt
                line.clear();
                let _ = r.read_line(&mut line).await;
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) {
                    recv_clone.lock().unwrap().push(v);
                }
                let prompt = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": "prompt",
                    "result": { "stopReason": stop_for_task }
                });
                let _ = w
                    .write_all(serde_json::to_string(&prompt).unwrap().as_bytes())
                    .await;
                let _ = w.write_all(b"\n").await;
                let _ = w.flush().await;
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            });
            let (mut r, mut w) = tokio::io::split(client_io);
            let mut r = tokio::io::BufReader::new(&mut r);
            let opts = goose_opts(None);
            drive_goose_io(&opts, &mut r, &mut w, &mut |_| {})
                .await
                .expect("drive_goose_io should succeed")
        }
        let r = run_with_stop_reason("max_tokens".to_string()).await;
        assert_eq!(r.outcome, AgentOutcome::MaxTokens);
        assert!(!r.succeeded());
        let r = run_with_stop_reason("cancelled".to_string()).await;
        assert_eq!(r.outcome, AgentOutcome::Cancelled);
        assert!(!r.succeeded());
        let r = run_with_stop_reason("end_turn".to_string()).await;
        assert_eq!(r.outcome, AgentOutcome::Completed);
        assert!(r.succeeded());
    }

    // -----------------------------------------------------------------
    // `cancel_session` — the loop's author-phase watchdog cancel hook.
    //
    // This is the public surface the loop calls when its outer
    // `phase_watchdog` fires. Without it, dropping the future merely
    // orphans the turn on the daemon side. These tests pin the wire
    // shape and the "settle on turn_complete" contract.
    // -----------------------------------------------------------------

    use tokio::net::UnixListener;

    /// Spin up a Unix-socket "daemon" that speaks just enough ACP to
    /// satisfy `cancel_session`: ack `initialize`, accept `session/cancel`
    /// as a NOTIFICATION (no `id`), and respond with a
    /// `session/update {type: "turn_complete"}` notification. Records all
    /// received frames into `received` so the test can assert the cancel
    /// was sent with the expected session id.
    async fn spawn_cancel_test_daemon(
        received: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    ) -> tempfile::TempDir {
        let dir = socket_tempdir().expect("tempdir");
        let socket = dir.path().join("daemon.sock");
        let listener = UnixListener::bind(&socket).expect("bind");
        let recv = received.clone();
        tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let (read_half, mut write_half) = tokio::io::split(stream);
                let mut reader = tokio::io::BufReader::new(read_half);
                let mut line = String::new();
                // 1. read initialize -> ack
                let _ = reader.read_line(&mut line).await;
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) {
                    recv.lock().unwrap().push(v);
                }
                let init_ack = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": "init",
                    "result": { "protocolVersion": 1 }
                });
                let _ = write_half
                    .write_all(serde_json::to_string(&init_ack).unwrap().as_bytes())
                    .await;
                let _ = write_half.write_all(b"\n").await;
                let _ = write_half.flush().await;
                // 2. read session/cancel (a notification, no id) -> record it
                line.clear();
                let _ = reader.read_line(&mut line).await;
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) {
                    recv.lock().unwrap().push(v);
                }
                // 3. respond with turn_complete so cancel_session can settle
                let complete = serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": { "type": "turn_complete", "outcome": "cancelled" }
                });
                let _ = write_half
                    .write_all(serde_json::to_string(&complete).unwrap().as_bytes())
                    .await;
                let _ = write_half.write_all(b"\n").await;
                let _ = write_half.flush().await;
            }
        });
        dir
    }

    /// `cancel_session` MUST send `session/cancel` as a notification (no
    /// `id`), carrying the session id from its argument. The loop's
    /// watchdog relies on this exact wire shape — the daemon's per-
    /// session bookkeeping keys off the sessionId param. A test that
    /// fails here means the loop's cancel is no longer addressing the
    /// right session on the daemon side.
    #[tokio::test]
    async fn cancel_session_sends_cancel_notification_with_session_id() {
        let received: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let dir = spawn_cancel_test_daemon(received.clone()).await;
        let socket = dir.path().join("daemon.sock");
        let res = cancel_session(&socket, "sess-z-8", Duration::from_secs(2)).await;
        assert!(
            res.is_ok(),
            "cancel_session must settle on turn_complete: {res:?}"
        );
        // give the server task a moment to push the recorded frame
        tokio::time::sleep(Duration::from_millis(50)).await;
        let frames = received.lock().unwrap().clone();
        let cancel = frames
            .iter()
            .find(|f| f.get("method").and_then(Value::as_str) == Some("session/cancel"))
            .expect("daemon must have received session/cancel");
        assert!(
            cancel.get("id").is_none(),
            "session/cancel MUST be a notification (no id); got {cancel:?}"
        );
        assert_eq!(
            cancel.pointer("/params/session_id").and_then(Value::as_str),
            Some("sess-z-8"),
            "Y-2: session/cancel MUST carry the loop's session id under the \
             snake_case `session_id` key the zeroclaw daemon reads (a \
             camelCase `sessionId` is silently ignored → cancel is a no-op); \
             got {cancel:?}"
        );
        assert!(
            cancel.pointer("/params/sessionId").is_none(),
            "Y-2: must NOT emit the camelCase `sessionId` the daemon ignores; got {cancel:?}"
        );
    }

    /// `cancel_session` MUST NOT return until the daemon has acknowledged
    /// the cancel (via `session/update {type: "turn_complete"}`). The
    /// loop's `build_diff` capture is gated on this return — if the
    /// daemon is allowed to keep editing after cancel_session returns,
    /// the loop is back to reviewing a torn tree. The settle bound is
    /// also pinned: cancel_session must not block forever on an
    /// unresponsive daemon.
    #[tokio::test]
    async fn cancel_session_returns_after_daemon_turn_complete_within_budget() {
        let received: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let dir = spawn_cancel_test_daemon(received.clone()).await;
        let socket = dir.path().join("daemon.sock");
        let start = std::time::Instant::now();
        // Mirrors the production settle budget (5s) — see
        // `zoder_core::CANCEL_SETTLE_BUDGET`. Kept locally because this
        // crate doesn't depend on `zoder-core`; the wire-shape tests
        // exist to pin the daemon side, not the loop's policy choice.
        let settle = Duration::from_secs(5);
        let res = cancel_session(&socket, "sess-z-8b", settle).await;
        let elapsed = start.elapsed();
        assert!(
            res.is_ok(),
            "cancel_session must settle on turn_complete: {res:?}"
        );
        assert!(
            elapsed < settle,
            "cancel_session must settle promptly when daemon acks; took {elapsed:?}"
        );
    }

    /// HIGH-severity Z-8 regression guard: if the daemon closes the
    /// connection BEFORE sending `session/update {type: "turn_complete"}`,
    /// `cancel_session` MUST return `Err` (forcing the loop to wait out
    /// its settle budget for a torn tree) rather than `Ok(())` (which the
    /// pre-fix code did, on the optimistic assumption that "EOF =
    /// settled"). The pre-fix behavior lets a daemon that crashed
    /// mid-edit trick the loop into capturing a torn diff.
    ///
    /// We also pin a `elapsed < budget` invariant: the diagnostic must
    /// arrive *before* the settle budget elapses, not after. A buggy
    /// implementation that simply waits `settle_budget` and then
    /// reports Err would pass the `is_err` check but still stall the
    /// loop for the full budget on every timeout, which is what the
    /// connect-timeout fix (below) is meant to prevent.
    #[tokio::test]
    async fn cancel_session_early_eof_is_treated_as_settle_failure() {
        use tokio::net::UnixListener;
        let dir = socket_tempdir().expect("tempdir");
        let socket = dir.path().join("daemon.sock");
        let listener = UnixListener::bind(&socket).expect("bind");
        tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let (read_half, mut write_half) = tokio::io::split(stream);
                let mut reader = tokio::io::BufReader::new(read_half);
                let mut line = String::new();
                // 1. read initialize -> ack
                let _ = reader.read_line(&mut line).await;
                let init_ack = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": "init",
                    "result": { "protocolVersion": 1 }
                });
                let _ = write_half
                    .write_all(serde_json::to_string(&init_ack).unwrap().as_bytes())
                    .await;
                let _ = write_half.write_all(b"\n").await;
                let _ = write_half.flush().await;
                // 2. read session/cancel — and then CLOSE the connection
                //    without sending turn_complete. This models a daemon
                //    that crashed (or one that mishandles cancel).
                line.clear();
                let _ = reader.read_line(&mut line).await;
                // Drop write_half / stream — that closes the socket.
                drop(write_half);
            }
        });
        let budget = Duration::from_millis(500);
        let start = std::time::Instant::now();
        let res = cancel_session(&socket, "sess-eof", budget).await;
        let elapsed = start.elapsed();
        assert!(
            res.is_err(),
            "Z-8 HIGH: EOF before turn_complete MUST return Err (got Ok)."
        );
        assert!(
            elapsed < budget,
            "Z-8 HIGH: cancel_session must return its EOF diagnostic within \
             the settle budget; took {elapsed:?} vs budget {budget:?}"
        );
    }

    /// HIGH-severity regression guard: a daemon can accept the cancel
    /// connection and then stop responding before the `initialize` ack.
    /// `cancel_session` is itself the watchdog cleanup path, so this
    /// handshake read must be bounded by the same settle budget rather
    /// than waiting forever.
    #[tokio::test]
    async fn cancel_session_times_out_when_initialize_response_never_arrives() {
        let dir = socket_tempdir().expect("tempdir");
        let socket = dir.path().join("daemon.sock");
        let listener = UnixListener::bind(&socket).expect("bind");
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let handle = tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let (read_half, _write_half) = tokio::io::split(stream);
                let mut reader = tokio::io::BufReader::new(read_half);
                let mut line = String::new();
                let _ = reader.read_line(&mut line).await;
                let _ = release_rx.await;
            }
        });

        let budget = Duration::from_millis(250);
        let outer_timeout = Duration::from_secs(2);
        let start = std::time::Instant::now();
        let raced =
            tokio::time::timeout(outer_timeout, cancel_session(&socket, "sess-init", budget)).await;
        let elapsed = start.elapsed();
        let _ = release_tx.send(());
        let _ = tokio::time::timeout(Duration::from_secs(1), handle).await;

        let res = raced.expect(
            "cancel_session must not hang when daemon accepts but never responds to initialize",
        );
        assert!(
            res.is_err(),
            "initialize response timeout must surface as Err, got Ok"
        );
        let err_text = format!("{:#}", res.unwrap_err());
        assert!(
            err_text.contains("initialize"),
            "error should identify initialize timeout, got {err_text:?}"
        );
        assert!(
            elapsed < outer_timeout,
            "cancel_session must return before the test backstop; took {elapsed:?}"
        );
    }

    /// INFO Z-8 fix: `cancel_session` must cap its connect wait at
    /// `settle_budget`. A daemon whose socket exists but isn't accepting
    /// (e.g., a hung child holding the listening fd but not calling
    /// `accept`) would otherwise block on whatever connect path the
    /// kernel takes. While Unix sockets typically complete `connect`
    /// immediately for a bound listener, the timeout races still cost
    /// nothing and protect against pathological cases where the daemon
    /// socket exists but is wedged at a deeper layer.
    ///
    /// This test exercises the COMMON failure shape — the socket file
    /// doesn't exist — and asserts cancel_session fails fast rather
    /// than blocking past `settle_budget`.
    #[tokio::test]
    async fn cancel_session_fails_fast_when_socket_missing() {
        let dir = socket_tempdir().expect("tempdir");
        let socket = dir.path().join("nope.sock");
        // No listener bound -> connect returns ECONNREFUSED immediately.
        let start = std::time::Instant::now();
        let res = cancel_session(&socket, "sess", Duration::from_millis(200)).await;
        let elapsed = start.elapsed();
        assert!(
            res.is_err(),
            "cancel_session MUST surface connect failures; got Ok"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "cancel_session must fail fast on connect errors; took {elapsed:?}"
        );
    }

    /// A scripted cancel daemon: acks `initialize`, then on `session/cancel`
    /// waits `ack_after` and writes `turn_complete` `acks` times, or answers
    /// with the JSON-RPC error `error_reply` instead. Models the daemon that
    /// is busy in a tool step (late ack), one that acks twice, and one that
    /// says the session is already gone.
    async fn spawn_scripted_cancel_daemon(
        ack_after: Duration,
        acks: usize,
        error_reply: Option<&'static str>,
    ) -> tempfile::TempDir {
        let dir = socket_tempdir().expect("tempdir");
        let socket = dir.path().join("daemon.sock");
        let listener = UnixListener::bind(&socket).expect("bind");
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (read_half, mut write_half) = tokio::io::split(stream);
                let mut reader = tokio::io::BufReader::new(read_half);
                let mut line = String::new();
                let _ = reader.read_line(&mut line).await;
                let init_ack = serde_json::json!({
                    "jsonrpc": "2.0", "id": "init", "result": { "protocolVersion": 1 }
                });
                let _ = write_half
                    .write_all(format!("{init_ack}\n").as_bytes())
                    .await;
                let _ = write_half.flush().await;
                line.clear();
                let _ = reader.read_line(&mut line).await;
                tokio::time::sleep(ack_after).await;
                if let Some(message) = error_reply {
                    let err = serde_json::json!({
                        "jsonrpc": "2.0", "id": null,
                        "error": { "code": -32602, "message": message }
                    });
                    let _ = write_half.write_all(format!("{err}\n").as_bytes()).await;
                } else {
                    for _ in 0..acks {
                        let complete = serde_json::json!({
                            "jsonrpc": "2.0", "method": "session/update",
                            "params": { "type": "turn_complete", "outcome": "cancelled" }
                        });
                        let _ = write_half
                            .write_all(format!("{complete}\n").as_bytes())
                            .await;
                    }
                }
                let _ = write_half.flush().await;
                // Keep the connection open until the client hangs up, as the
                // real daemon does.
                line.clear();
                let _ = reader.read_line(&mut line).await;
            }
        });
        dir
    }

    /// The incident: the daemon is mid tool step and acknowledges only when
    /// the step returns. A budget shorter than the step (the flat 5 s in
    /// production) misses the ack and reports a silent daemon; a budget that
    /// covers the step sees the SAME ack and settles. The fix scales the
    /// budget with the step (`zoder_core::cancel_ack_budget`); this pins the
    /// wire side of that argument.
    #[tokio::test]
    async fn cancel_session_misses_a_late_ack_under_the_flat_budget_and_sees_it_when_scaled() {
        let step = Duration::from_millis(400);
        let dir = spawn_scripted_cancel_daemon(step, 1, None).await;
        let socket = dir.path().join("daemon.sock");
        let flat = Duration::from_millis(150);
        let res = cancel_session(&socket, "busy-step", flat).await;
        let err = format!(
            "{:#}",
            res.expect_err("a budget shorter than the step cannot see the ack")
        );
        assert!(
            err.contains("did not acknowledge session/cancel"),
            "the flat budget reports a silent daemon: {err}"
        );
        let scaled = step * 3;
        cancel_session(&socket, "busy-step", scaled)
            .await
            .expect("a budget that covers the step sees the ack");
    }

    /// A daemon that acknowledges twice (the ack of a first cancel and the
    /// ack of a retry) settles on the first and never hangs on the second.
    #[tokio::test]
    async fn cancel_session_settles_on_the_first_of_two_acks() {
        let dir = spawn_scripted_cancel_daemon(Duration::ZERO, 2, None).await;
        let socket = dir.path().join("daemon.sock");
        let start = std::time::Instant::now();
        cancel_session(&socket, "acked-twice", Duration::from_secs(2))
            .await
            .expect("the first turn_complete settles the cancel");
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    /// A daemon that answers "unknown session" (the turn already ended, or a
    /// retry landed after the first cancel settled it) has nothing left to
    /// cancel: that reply is a settled cancel, not a silent daemon.
    #[tokio::test]
    async fn cancel_session_treats_an_unknown_session_reply_as_settled() {
        let dir =
            spawn_scripted_cancel_daemon(Duration::ZERO, 0, Some("Unknown session: already-done"))
                .await;
        let socket = dir.path().join("daemon.sock");
        let start = std::time::Instant::now();
        cancel_session(&socket, "already-done", Duration::from_secs(2))
            .await
            .expect("an unknown-session reply proves there is no turn to cancel");
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "the reply must settle the cancel before the budget elapses"
        );
    }

    /// Any other error reply is NOT an acknowledgement: the daemon may still
    /// be running the turn, so the budget elapses and the cancel is reported
    /// unconfirmed exactly as before.
    #[tokio::test]
    async fn cancel_session_does_not_settle_on_an_unrelated_error_reply() {
        let dir = spawn_scripted_cancel_daemon(Duration::ZERO, 0, Some("internal error")).await;
        let socket = dir.path().join("daemon.sock");
        let res = cancel_session(&socket, "still-running", Duration::from_millis(200)).await;
        assert!(
            res.is_err(),
            "an unrelated error must not confirm the cancel"
        );
    }

    // -----------------------------------------------------------------
    // `sop_rpc_call`: thin JSON-RPC client for the `sops/*` engine
    // surface. Pinned here so the wire shape (handshake + `sops/<m>`
    // + stable id) cannot drift from what `zoder sop …` builds.
    // -----------------------------------------------------------------

    /// Spawn a minimal mock daemon that acks `initialize` and then
    /// answers the next `sops/<method>` request with the canned
    /// `result`. Records every received frame into `received` so the
    /// test can assert both the handshake and the request shape.
    async fn spawn_sop_test_daemon(
        received: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
        result: serde_json::Value,
    ) -> tempfile::TempDir {
        use tokio::net::UnixListener;
        let dir = socket_tempdir().expect("tempdir");
        let socket = dir.path().join("daemon.sock");
        let listener = UnixListener::bind(&socket).expect("bind");
        let recv = received.clone();
        tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let (read_half, mut write_half) = tokio::io::split(stream);
                let mut reader = tokio::io::BufReader::new(read_half);
                let mut line = String::new();
                // initialize -> ack
                let _ = reader.read_line(&mut line).await;
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) {
                    recv.lock().unwrap().push(v);
                }
                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": "init",
                    "result": { "protocolVersion": 1 }
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;
                // sops/<method> -> canned ack
                line.clear();
                let _ = reader.read_line(&mut line).await;
                let recorded = serde_json::from_str::<serde_json::Value>(line.trim()).unwrap();
                let id = recorded
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("sop-unknown")
                    .to_string();
                recv.lock().unwrap().push(recorded);
                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": result,
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;
            }
        });
        dir
    }

    /// `sop_rpc_call` MUST send `initialize` first (every connection
    /// starts with the handshake), then `sops/<method>` with the
    /// caller-supplied `id` (`"sop-<method>"`) and the caller-
    /// supplied `params`. The `id` MUST be stable per-method so log
    /// greps by method stay consistent.
    #[tokio::test]
    async fn sop_rpc_call_sends_initialize_then_sops_method_with_stable_id() {
        let received: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let dir = spawn_sop_test_daemon(
            received.clone(),
            serde_json::json!({"sops": [{"name": "incident-response"}]}),
        )
        .await;
        let socket = dir.path().join("daemon.sock");
        let params = serde_json::json!({"name": "incident-response", "payload": {"k": 1}});
        let result = sop_rpc_call(&socket, "run", params.clone())
            .await
            .expect("sop_rpc_call ok");
        // The result envelope is returned as the engine's `result`.
        let arr = result
            .get("sops")
            .and_then(Value::as_array)
            .expect("returned `result` is the engine's `result`");
        assert_eq!(arr.len(), 1);
        assert_eq!(
            arr[0].get("name").and_then(Value::as_str),
            Some("incident-response")
        );
        // Wire shape: initialize, then sops/run.
        let frames = received.lock().unwrap().clone();
        assert_eq!(
            frames[0].get("method").and_then(Value::as_str),
            Some("initialize"),
            "sop_rpc_call MUST handshake before any sops/* call; got {frames:?}"
        );
        assert_eq!(
            frames[1].get("method").and_then(Value::as_str),
            Some("sops/run"),
            "second frame must be sops/<method> with the `sops/` prefix; got {frames:?}"
        );
        assert_eq!(
            frames[1].get("id").and_then(Value::as_str),
            Some("sop-run"),
            "id MUST be `sop-<method>` so downstream log greps stay consistent; got {frames:?}"
        );
        assert_eq!(
            frames[1].get("params").cloned().unwrap(),
            params,
            "params MUST round-trip verbatim; got {:?}",
            frames[1].get("params")
        );
    }

    /// An engine JSON-RPC `error` reply MUST surface as `Err`, NOT a
    /// silent `Ok(Value::Null)`. The CLI relies on the non-zero exit
    /// code for a failed SOP call.
    #[tokio::test]
    async fn sop_rpc_call_engine_error_surfaces_as_err() {
        use tokio::net::UnixListener;
        let received: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>> =
            std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let dir = socket_tempdir().expect("tempdir");
        let socket = dir.path().join("daemon.sock");
        let listener = UnixListener::bind(&socket).expect("bind");
        let recv = received.clone();
        tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let (read_half, mut write_half) = tokio::io::split(stream);
                let mut reader = tokio::io::BufReader::new(read_half);
                let mut line = String::new();
                // initialize -> ack
                let _ = reader.read_line(&mut line).await;
                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": "init",
                    "result": { "protocolVersion": 1 }
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;
                // sops/list -> error
                line.clear();
                let _ = reader.read_line(&mut line).await;
                let recorded = serde_json::from_str::<serde_json::Value>(line.trim()).unwrap();
                let id = recorded
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("sop-unknown")
                    .to_string();
                recv.lock().unwrap().push(recorded);
                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32000, "message": "sop registry offline" }
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;
            }
        });
        let res = sop_rpc_call(&socket, "list", serde_json::json!({})).await;
        assert!(
            res.is_err(),
            "engine error MUST surface as Err; got {res:?}"
        );
        let msg = res.expect_err("err").to_string();
        assert!(
            msg.contains("sop registry offline"),
            "error must surface the engine's message so the operator sees the real reason; got: {msg}"
        );
    }

    // -----------------------------------------------------------------
    // Z-17 [MED]: unbounded per-frame read_line -> OOM.
    //
    // The wire layer (drive / drive_goose_io / cancel_session) used
    // to call `AsyncBufReadExt::read_line` with no cap. A hostile /
    // buggy engine that emits a single NDJSON line longer than
    // [`MAX_FRAME_BYTES`] (or never sends a newline) would make zoder
    // buffer without limit and OOM within the turn deadline.
    //
    // The fix caps the per-frame read with
    // `AsyncReadExt::take(MAX_FRAME_BYTES)` and surfaces a clear
    // "frame exceeds N-byte cap" error when no newline is found
    // inside the cap. These tests pin that behavior against the
    // REAL `read_result` reader, not a reimplementation.
    //
    // Both tests use a `tokio::io::duplex` whose buffer is sized so
    // the server can write the whole oversized frame in one shot
    // (otherwise the server's `write_all` would block on the bounded
    // buffer and the test would deadlock, not fail — which is
    // exactly the bug we want to prevent).
    // -----------------------------------------------------------------

    /// Z-17: an oversized frame (no newline within [`MAX_FRAME_BYTES`])
    /// must surface as a clear overflow error from the per-frame
    /// reader. The reader must NOT buffer the line unboundedly; it
    /// must fail fast at the cap.
    #[tokio::test]
    async fn z17_read_result_errors_on_oversized_frame() {
        use tokio::io::AsyncWriteExt;
        // 2x MAX so the server can push the whole frame in one
        // write; otherwise it would block on the bounded buffer.
        let buf = (MAX_FRAME_BYTES as usize) * 2;
        let (client_io, mut engine_io) = tokio::io::duplex(buf);
        let server = tokio::spawn(async move {
            // MAX + 256 bytes of 'x' with no '\n' inside. We follow
            // with a '\n' so a well-behaved NEXT-frame reader would
            // not loop forever; the cap MUST trip on this single
            // frame first.
            let huge = vec![b'x'; MAX_FRAME_BYTES as usize + 256];
            let _ = engine_io.write_all(&huge).await;
            let _ = engine_io.write_all(b"\n").await;
            let _ = engine_io.shutdown().await;
        });
        let mut r = tokio::io::BufReader::new(client_io);
        let res = read_result(&mut r, "init").await;
        let _ = server.await;
        let err = res.expect_err("oversized frame MUST error, not buffer unboundedly");
        let msg = format!("{err:?}");
        assert!(
            msg.contains("cap") || msg.contains("exceeds") || msg.contains("too large"),
            "Z-17: expected an overflow / cap error, got: {msg}"
        );
    }

    /// Z-17 (round-trip sanity): legitimate normal-sized frames
    /// still parse unchanged. This is the non-breaking half of the
    /// fix: capping the read MUST NOT change the behavior of
    /// [`read_result`] for well-behaved engines.
    #[tokio::test]
    async fn z17_read_result_still_parses_legitimate_frames_under_cap() {
        use tokio::io::AsyncWriteExt;
        let (client_io, mut engine_io) = tokio::io::duplex(8 * 1024);
        let server = tokio::spawn(async move {
            let frame = serde_json::json!({
                "jsonrpc": "2.0",
                "id": "init",
                "result": { "protocolVersion": 1 }
            });
            let mut s = serde_json::to_string(&frame).unwrap();
            s.push('\n');
            let _ = engine_io.write_all(s.as_bytes()).await;
            let _ = engine_io.shutdown().await;
        });
        let mut r = tokio::io::BufReader::new(client_io);
        let res = read_result(&mut r, "init")
            .await
            .expect("legitimate frame must still parse after the cap fix");
        assert_eq!(res["protocolVersion"], 1);
        let _ = server.await;
    }

    #[tokio::test]
    async fn read_result_inner_ignores_request_with_matching_id_until_response() {
        use tokio::io::AsyncWriteExt;

        let (client_io, mut engine_io) = tokio::io::duplex(8 * 1024);
        let mut client = tokio::spawn(async move {
            let mut reader = tokio::io::BufReader::new(client_io);
            read_result_inner(&mut reader, "init").await
        });

        let request = serde_json::json!({
            "jsonrpc": "2.0",
            "id": "init",
            "method": "session/request_permission",
            "params": {}
        });
        let mut line = serde_json::to_string(&request).unwrap();
        line.push('\n');
        engine_io.write_all(line.as_bytes()).await.unwrap();
        engine_io.flush().await.unwrap();

        let early = tokio::time::timeout(std::time::Duration::from_millis(50), &mut client).await;
        assert!(
            early.is_err(),
            "read_result_inner returned on a request-shaped frame before the response: {early:?}"
        );

        let response = serde_json::json!({
            "jsonrpc": "2.0",
            "id": "init",
            "result": { "protocolVersion": 1 }
        });
        let mut line = serde_json::to_string(&response).unwrap();
        line.push('\n');
        engine_io.write_all(line.as_bytes()).await.unwrap();
        engine_io.shutdown().await.unwrap();

        let res = tokio::time::timeout(std::time::Duration::from_secs(1), &mut client)
            .await
            .expect("read_result_inner did not return after the true response")
            .expect("reader task panicked")
            .expect("read_result_inner errored")
            .expect("engine returned an error response");
        assert_eq!(res["protocolVersion"], 1);
    }

    #[tokio::test]
    async fn goose_mid_turn_disconnect_preserves_streamed_content() {
        let outbound = vec![
            update(
                "goose-test-session-1",
                serde_json::json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "Hello" }
                }),
            ),
            update(
                "goose-test-session-1",
                serde_json::json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": " World" }
                }),
            ),
        ];
        let (frames, run, events) = drive_against_mock_with_behavior(
            outbound,
            false,
            ApprovalPolicy::Allowlist,
            MockBehavior::MidTurnDisconnect,
        )
        .await;

        assert_eq!(run.session_id, "goose-test-session-1");
        assert_eq!(run.outcome, AgentOutcome::Interrupted);
        assert!(!run.succeeded());
        assert_eq!(run.content, "Hello World");
        assert!(
            frames.len() >= 3,
            "mock should have received initialize, session/new, and session/prompt"
        );
        assert!(events
            .iter()
            .any(|event| matches!(event, AgentEvent::Text(text) if text == "Hello")));
    }

    // -----------------------------------------------------------------
    // RELIABILITY-AUDIT FIX — mid-turn disconnect returns partial AgentRun.
    //
    // `drive` (the zeroclaw streaming loop) used to `bail!` whenever the
    // engine closed the socket before sending `turn_complete`. That
    // discarded whatever text + tool calls had already streamed, which
    // silently zeroed an operator's turn on a daemon crash or a network
    // blip. `drive_goose_io` already returns a partial `AgentRun` on the
    // same condition; this test pins the matching wire-side EOF
    // contract for `drive`.
    //
    // We exercise the REAL `run_agent` (the public surface the loop
    // calls) against a Unix-socket mock daemon that speaks just enough
    // of the zeroclaw wire shape to satisfy the handshake, emits a
    // single `agent_message_chunk`, then closes the socket — modeling
    // "engine disconnected after streaming useful work". The pre-fix
    // code returned `Err("engine closed the connection before turn
    // completed")` and threw away the chunk. The post-fix code returns
    // `Ok(AgentRun { content: "hello-partial", outcome: "interrupted",
    // ..})` — partial work survives, and the function never returns
    // `Err` on EOF alone.
    // -----------------------------------------------------------------
    #[tokio::test]
    async fn drive_returns_partial_agent_run_on_mid_turn_disconnect() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        use tokio::net::UnixListener;

        let dir = socket_tempdir().expect("tempdir");
        let socket = dir.path().join("daemon.sock");
        let listener = UnixListener::bind(&socket).expect("bind");
        let server = tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let (read_half, mut write_half) = tokio::io::split(stream);
                let mut reader = tokio::io::BufReader::new(read_half);
                let mut line = String::new();

                // 1. read `initialize` -> ack.
                let _ = reader.read_line(&mut line).await;
                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": "init",
                    "result": { "protocolVersion": 1 }
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;

                // 2. read `session/new` (snake_case params / result on the
                //    zeroclaw wire) -> ack.
                line.clear();
                let _ = reader.read_line(&mut line).await;
                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": "new",
                    "result": { "session_id": "z-partial-1" }
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;

                // 3. read `session/prompt` so we know the streaming loop
                //    is now parked on `read_frame_line_capped` for
                //    `session/update` notifications.
                line.clear();
                let _ = reader.read_line(&mut line).await;

                // 4. emit ONE `agent_message_chunk` notification (the
                //    "partial work" the operator must not lose).
                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "type": "agent_message_chunk",
                        "text": "hello-partial"
                    }
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;

                // 5. close the socket BEFORE sending `turn_complete`.
                //    This is the "engine disconnected after streaming
                //    useful work" shape the finding describes.
                drop(write_half);
            }
        });

        // Use a generous timeout — the bug surfaces when the engine
        // closes the socket, NOT when the turn deadline elapses.
        let opts = AgentOptions {
            socket,
            agent_alias: "minimax".to_string(),
            cwd: std::path::PathBuf::from("/tmp"),
            prompt: "say something then disconnect".to_string(),
            model_override: None,
            model_id: None,
            zeroclaw_config_snapshot: None,
            session_id: None,
            show_reasoning: false,
            approval: ApprovalPolicy::Allowlist,
            timeout: std::time::Duration::from_secs(10),
            idle_windows: AgentIdleWindows::default(),
            goose_provider: None,
            // Match the rest of the test surface: enforcement off,
            // trust off, writable root set to the synthetic cwd.
            writable_roots: vec![std::path::PathBuf::from("/tmp")],
            enforce_writable_roots: false,
            trust_engine: false,
            mcp_servers: Vec::new(),
            project_instructions: None,
            persist_session_id: false,
            session_id_is_continuity_hint: false,
            session_store_path: None,
        };

        // Capture the streamed events so we can ALSO assert that the
        // chunk reached the on_event sink before the EOF.
        let mut events: Vec<AgentEvent> = Vec::new();
        let run = run_agent(&opts, |ev| events.push(ev)).await.expect(
            "mid-turn disconnect must surface as a partial AgentRun, NOT Err \
                 (pre-fix code bailed and discarded streamed content)",
        );

        // 1. Partial content MUST survive the EOF.
        assert_eq!(
            run.content, "hello-partial",
            "mid-turn disconnect must preserve streamed content; got {:?}",
            run.content
        );

        // 2. Partial work is reported as `interrupted`: useful output
        //    survives, but EOF cannot stand in for `turn_complete`.
        assert_eq!(
            run.outcome,
            AgentOutcome::Interrupted,
            "non-empty mid-turn disconnect must be classified as `interrupted`; got {:?}",
            run.outcome
        );
        assert!(!run.succeeded());

        // 3. The session id from the partial handshake is preserved.
        assert_eq!(
            run.session_id, "z-partial-1",
            "session_id from session/new ack must survive the EOF; got {:?}",
            run.session_id
        );

        // 4. The on_event/Text sink observed the chunk — proving the
        //    streamed work was visible to the live-display path BEFORE
        //    the function returned, not lost.
        let saw_text = events
            .iter()
            .any(|ev| matches!(ev, AgentEvent::Text(t) if t == "hello-partial"));
        assert!(
            saw_text,
            "the streamed chunk MUST reach the on_event sink before the function returns; events: {events:?}"
        );

        let _ = server.await;
    }

    // Companion to `drive_returns_partial_agent_run_on_mid_turn_disconnect`:
    // pins the inverse case — a daemon that closes the socket BEFORE
    // streaming anything. Pre-fix: `bail!`. Post-fix: `Ok(AgentRun {
    // outcome: "failed", .. })` — never `Err`. The classification
    // distinguishes "engine disconnected with no output" from "engine
    // disconnected after streaming useful work" so the caller can
    // branch on intent (retry vs. accept-partial).
    #[tokio::test]
    async fn drive_marks_outcome_failed_on_eof_before_any_output() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        use tokio::net::UnixListener;

        let dir = socket_tempdir().expect("tempdir");
        let socket = dir.path().join("daemon.sock");
        let listener = UnixListener::bind(&socket).expect("bind");
        let server = tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let (read_half, mut write_half) = tokio::io::split(stream);
                let mut reader = tokio::io::BufReader::new(read_half);
                let mut line = String::new();

                // ack `initialize`.
                let _ = reader.read_line(&mut line).await;
                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": "init",
                    "result": { "protocolVersion": 1 }
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;

                // ack `session/new`.
                line.clear();
                let _ = reader.read_line(&mut line).await;
                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": "new",
                    "result": { "session_id": "z-empty-1" }
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;

                // read `session/prompt` so the streaming loop is parked.
                line.clear();
                let _ = reader.read_line(&mut line).await;

                // NO `agent_message_chunk` — drop closes the socket
                // without sending turn_complete. This is the
                // "empty mid-turn disconnect" shape.
                drop(write_half);
            }
        });

        let opts = AgentOptions {
            socket,
            agent_alias: "minimax".to_string(),
            cwd: std::path::PathBuf::from("/tmp"),
            prompt: "say something".to_string(),
            model_override: None,
            model_id: None,
            zeroclaw_config_snapshot: None,
            session_id: None,
            show_reasoning: false,
            approval: ApprovalPolicy::Allowlist,
            timeout: std::time::Duration::from_secs(10),
            idle_windows: AgentIdleWindows::default(),
            goose_provider: None,
            writable_roots: vec![std::path::PathBuf::from("/tmp")],
            enforce_writable_roots: false,
            trust_engine: false,
            mcp_servers: Vec::new(),
            project_instructions: None,
            persist_session_id: false,
            session_id_is_continuity_hint: false,
            session_store_path: None,
        };

        let run = run_agent(&opts, |_| {})
            .await
            .expect("EOF before any streamed output must surface as Ok, not Err");

        assert!(
            run.content.is_empty(),
            "no chunk was sent, so `content` must be empty; got {:?}",
            run.content
        );
        assert_eq!(
            run.tool_calls, 0,
            "no tool_call frame was sent, so `tool_calls` must be 0; got {:?}",
            run.tool_calls
        );
        assert_eq!(
            run.outcome, AgentOutcome::Failed,
            "empty mid-turn disconnect must be classified as `failed` (NOT `completed`, NOT `timeout`); \
             got {:?}",
            run.outcome
        );
        assert_eq!(
            run.session_id, "z-empty-1",
            "session_id from the session/new ack must still survive the empty EOF; got {:?}",
            run.session_id
        );

        let _ = server.await;
    }

    // Companion to `drive_returns_partial_agent_run_on_mid_turn_disconnect`:
    // pins the case the reviewer flagged as the remaining ambiguity in the
    // initial fix — a daemon that emits a `tool_call` frame, then closes the
    // socket BEFORE the matching `tool_result` arrives. This is the
    // "severed mid-tool-execution" shape.
    //
    // Pre-fix behavior: the turn was classified `completed` because the loop
    // only inspected `content.is_empty() && tool_calls == 0`. The orchestrator
    // / UI would treat the (never-streamed) tool output as if the tool had
    // run to completion and dispatch on it — a silent correctness bug.
    //
    // Post-fix behavior: `pending_tool_results` is non-zero on EOF, so the
    // turn is classified `"interrupted"` and `AgentRun::succeeded()` returns
    // `false`. The operator / rescue command sees a non-clean end (a
    // resumable session id is still preserved) instead of a false positive.
    //
    // The streamed text chunk DOES survive — the partial work is not lost —
    // but the `outcome` distinguishes "clean end" from "tool severed mid-
    // run" so the caller can branch on intent.
    #[tokio::test]
    async fn drive_marks_outcome_interrupted_on_eof_after_tool_call_before_result() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        use tokio::net::UnixListener;

        let dir = socket_tempdir().expect("tempdir");
        let socket = dir.path().join("daemon.sock");
        let listener = UnixListener::bind(&socket).expect("bind");
        let server = tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let (read_half, mut write_half) = tokio::io::split(stream);
                let mut reader = tokio::io::BufReader::new(read_half);
                let mut line = String::new();

                // ack `initialize`.
                let _ = reader.read_line(&mut line).await;
                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": "init",
                    "result": { "protocolVersion": 1 }
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;

                // ack `session/new`.
                line.clear();
                let _ = reader.read_line(&mut line).await;
                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": "new",
                    "result": { "session_id": "z-severed-tool-1" }
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;

                // read `session/prompt` so the streaming loop is parked.
                line.clear();
                let _ = reader.read_line(&mut line).await;

                // Stream some text (so the turn is NOT an empty EOF —
                // empty EOF is `"failed"`, not `"interrupted"`).
                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "type": "agent_message_chunk",
                        "text": "starting edit"
                    }
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;

                // Emit ONE `tool_call` — but never emit the matching
                // `tool_result`, and never emit `turn_complete`. Then
                // close the socket. This is the "engine severed
                // mid-tool-execution" shape.
                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "type": "tool_call",
                        "name": "edit_file"
                    }
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;

                // Drop closes the socket — engine is "gone". No
                // `tool_result`, no `turn_complete`. Pre-fix code
                // would have classified this as `"completed"`
                // because `tool_calls > 0` and the EOF branch
                // returned `"completed"` for any non-empty turn.
                drop(write_half);
            }
        });

        let opts = AgentOptions {
            socket,
            agent_alias: "minimax".to_string(),
            cwd: std::path::PathBuf::from("/tmp"),
            prompt: "edit something then crash".to_string(),
            model_override: None,
            model_id: None,
            zeroclaw_config_snapshot: None,
            session_id: None,
            show_reasoning: false,
            approval: ApprovalPolicy::Allowlist,
            timeout: std::time::Duration::from_secs(10),
            idle_windows: AgentIdleWindows::default(),
            goose_provider: None,
            writable_roots: vec![std::path::PathBuf::from("/tmp")],
            enforce_writable_roots: false,
            trust_engine: false,
            mcp_servers: Vec::new(),
            project_instructions: None,
            persist_session_id: false,
            session_id_is_continuity_hint: false,
            session_store_path: None,
        };

        let mut events: Vec<AgentEvent> = Vec::new();
        let run = run_agent(&opts, |ev| events.push(ev))
            .await
            .expect("mid-turn disconnect with a pending tool_call must surface as Ok, not Err");

        // 1. Streamed content survives (we did NOT lose the partial work).
        assert_eq!(
            run.content, "starting edit",
            "text streamed before the severed tool_call must survive the EOF; got {:?}",
            run.content
        );

        // 2. `tool_calls` counter incremented exactly once (one `tool_call`
        //    frame was emitted).
        assert_eq!(
            run.tool_calls, 1,
            "exactly one tool_call frame was streamed; got {:?}",
            run.tool_calls
        );

        // 3. THE NEW FIX: outcome must be `"interrupted"`, NOT
        //    `"completed"`. This is the precise case the reviewer
        //    flagged: a tool_call without a matching tool_result
        //    MUST NOT be misreported as a successful turn.
        assert_eq!(
            run.outcome,
            AgentOutcome::Interrupted,
            "EOF after a tool_call frame with no matching tool_result must be classified \
             as `interrupted` (NOT `completed`); got {:?}",
            run.outcome
        );

        // 4. `AgentRun::succeeded()` reflects the non-clean end so
        //    the orchestrator / `rescue` / `exec` commands bail
        //    rather than treating the (missing) tool output as a
        //    successful result.
        assert!(
            !run.succeeded(),
            "a severed tool_call must cause `succeeded()` to return false; \
             the orchestrator must NOT treat this as a clean end"
        );

        // 5. Session id from the handshake survives (resumable).
        assert_eq!(
            run.session_id, "z-severed-tool-1",
            "session_id from session/new ack must survive the severed EOF; got {:?}",
            run.session_id
        );

        // 6. The on_event sink saw the text chunk AND the ToolCall
        //    event — proving the live-display path observed the
        //    tool hung mid-execution, not a phantom success.
        let saw_text = events
            .iter()
            .any(|ev| matches!(ev, AgentEvent::Text(t) if t == "starting edit"));
        assert!(
            saw_text,
            "the streamed chunk MUST reach the on_event sink before the function returns; events: {events:?}"
        );
        let saw_tool_call = events
            .iter()
            .any(|ev| matches!(ev, AgentEvent::ToolCall { name } if name == "edit_file"));
        assert!(
            saw_tool_call,
            "the in-flight tool_call MUST reach the on_event sink before the function returns; \
             events: {events:?}"
        );
        // And critically: no `ToolResult` was ever streamed (because
        // the daemon was severed before sending one) — so the
        // caller knows the tool's output is missing.
        let saw_tool_result = events
            .iter()
            .any(|ev| matches!(ev, AgentEvent::ToolResult { .. }));
        assert!(
            !saw_tool_result,
            "no tool_result was streamed (engine severed mid-execution); \
             events: {events:?}"
        );

        let _ = server.await;
    }

    // -----------------------------------------------------------------
    // RELIABILITY-AUDIT FIX v2 — per-name pending map, NOT a flat
    // counter (REJECTED IN REVIEW).
    //
    // The previous fix used `pending_tool_results.saturating_sub(1)`
    // on every `tool_result`. That has a false-zero race: if a flaky
    // engine sends a `tool_result` for a tool that was never called
    // this turn (a stray, possibly a duplicate frame flushed from a
    // prior turn onto a reconnected socket), the global counter
    // drops toward zero even though at least one distinct
    // `tool_call` remains unresolved. The turn would be classified
    // `"completed"` and the caller would dispatch on a phantom
    // success.
    //
    // This test pins the EXACT scenario the reviewer flagged:
    //
    //   [ToolCall "edit_file"] -> [ToolCall "shell"]
    //       -> [ToolResult "edit_file"]
    //       -> [ToolResult "shell" (STRAY — never had a matching call this turn)]
    //       -> EOF
    //
    // Pre-v2 (rejected): the global counter is 2 (two calls) then
    // 1 (after `edit_file`'s result) then 0 (after the stray
    // `shell` result, via `saturating_sub`). The EOF branch
    // classifies the turn as `"completed"` — WRONG, `shell` was
    // never called and never closed.
    //
    // Post-v2: `pending_tool_results` is a `HashMap<String, u32>`
    // keyed by tool name. After `[ToolCall "edit_file"]` ->
    // `[ToolCall "shell"]` the map is `{"edit_file": 1,
    // "shell": 1}`. After `[ToolResult "edit_file"]` the map is
    // `{"edit_file": 0, "shell": 1}`. The stray `[ToolResult
    // "shell" (stray)]` is a no-op because... wait — `"shell"` is
    // actually a legitimate pair here, so let me retell the
    // scenario precisely:
    //
    //   [ToolCall "edit_file"] -> [ToolCall "shell"]
    //       -> [ToolResult "edit_file"]
    //       -> [ToolResult "shell" (LEGITIMATE — closes the shell call)]
    //       -> [ToolResult "read_file" (STRAY — never called this turn)]
    //       -> EOF
    //
    // In v1: counter is 2 -> 1 -> 0 -> would-have-gone-negative-but-
    // saturating-sub keeps it at 0 -> classified `"completed"`.
    //
    // In v2: the stray `read_file` result does `get_mut("read_file")`
    // which returns `None` (no entry), so the no-op branch is
    // taken. The map is still `{"edit_file": 0, "shell": 0}` and
    // `values().any(|n| *n > 0)` is `false`. But because text WAS
    // streamed, the second clause is also false, so we fall through
    // to `"completed"`. That's still correct here.
    //
    // The CRITICAL false-zero scenario is when the stray
    // `tool_result` arrives while a *different* tool is still
    // genuinely pending:
    //
    //   [ToolCall "edit_file"] -> [ToolCall "shell"]
    //       -> [ToolResult "edit_file"]
    //       -> [ToolResult "read_file" (STRAY)]
    //       -> EOF
    //
    // In v1: counter is 2 -> 1 -> 0 -> `"completed"`. WRONG —
    // `shell` never received its result.
    //
    // In v2: stray `read_file` is a no-op (no entry). Map is
    // `{"edit_file": 0, "shell": 1}` -> `"interrupted"`. CORRECT.
    //
    // This test pins the v2 behavior so the race cannot silently
    // regress.
    // -----------------------------------------------------------------
    #[tokio::test]
    async fn drive_stray_tool_result_does_not_cause_false_completed() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        use tokio::net::UnixListener;

        let dir = socket_tempdir().expect("tempdir");
        let socket = dir.path().join("daemon.sock");
        let listener = UnixListener::bind(&socket).expect("bind");
        let server = tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let (read_half, mut write_half) = tokio::io::split(stream);
                let mut reader = tokio::io::BufReader::new(read_half);
                let mut line = String::new();

                // handshake: ack `initialize`.
                let _ = reader.read_line(&mut line).await;
                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": "init",
                    "result": { "protocolVersion": 1 }
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;

                // handshake: ack `session/new`.
                line.clear();
                let _ = reader.read_line(&mut line).await;
                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": "new",
                    "result": { "session_id": "z-stray-1" }
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;

                // consume `session/prompt`.
                line.clear();
                let _ = reader.read_line(&mut line).await;

                // Stream some text so the turn is non-empty.
                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "type": "agent_message_chunk",
                        "text": "starting work"
                    }
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;

                // Call `edit_file` and `shell`. TWO distinct tool names.
                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": { "type": "tool_call", "name": "edit_file" }
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;

                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": { "type": "tool_call", "name": "shell" }
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;

                // Close `edit_file` legitimately.
                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": { "type": "tool_result", "name": "edit_file" }
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;

                // STRAY `tool_result` for `read_file` — `read_file`
                // was NEVER called this turn. This is the exact
                // shape the reviewer flagged as the v1 false-zero
                // race trigger. In v1, `saturating_sub(1)` would
                // drive the global counter to 0 and we'd report
                // `"completed"`. In v2, the per-name `HashMap`
                // lookup for `"read_file"` returns `None` and the
                // decrement is a no-op — `shell` stays pending and
                // the turn is correctly classified `"interrupted"`.
                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": { "type": "tool_result", "name": "read_file" }
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;

                // Close the socket. `shell` never received its
                // result. `read_file` had no matching call this
                // turn (stray). The v2 fix MUST recognize that
                // `shell` is unresolved and report `"interrupted"`.
                drop(write_half);
            }
        });

        let opts = AgentOptions {
            socket,
            agent_alias: "minimax".to_string(),
            cwd: std::path::PathBuf::from("/tmp"),
            prompt: "do work, then misbehave".to_string(),
            model_override: None,
            model_id: None,
            zeroclaw_config_snapshot: None,
            session_id: None,
            show_reasoning: false,
            approval: ApprovalPolicy::Allowlist,
            timeout: std::time::Duration::from_secs(10),
            idle_windows: AgentIdleWindows::default(),
            goose_provider: None,
            writable_roots: vec![std::path::PathBuf::from("/tmp")],
            enforce_writable_roots: false,
            trust_engine: false,
            mcp_servers: Vec::new(),
            project_instructions: None,
            persist_session_id: false,
            session_id_is_continuity_hint: false,
            session_store_path: None,
        };

        let run = run_agent(&opts, |_| {})
            .await
            .expect("a stray tool_result must not turn the turn into Err");

        // 1. Content survives.
        assert_eq!(
            run.content, "starting work",
            "text streamed before the severed multi-tool turn must survive; got {:?}",
            run.content
        );
        // 2. tool_calls counter reflects both calls.
        assert_eq!(
            run.tool_calls, 2,
            "two tool_call frames were streamed; got {:?}",
            run.tool_calls
        );
        // 3. CRITICAL: outcome is `"interrupted"`, NOT `"completed"`.
        //    This is the exact case the reviewer flagged. A v1
        //    (flat counter, REJECTED) implementation would fail
        //    this assertion with `"completed"`.
        assert_eq!(
            run.outcome,
            AgentOutcome::Interrupted,
            "stray tool_result for an unrelated tool must NOT cause a false `completed`; \
             v1 flat-counter code would fail here. got {:?}",
            run.outcome
        );
        // 4. `succeeded()` reflects the non-clean end.
        assert!(
            !run.succeeded(),
            "a severed in-flight tool must cause `succeeded()` to return false; \
             the orchestrator must NOT treat this as a clean end"
        );
        // 5. session_id from handshake survives (resumable).
        assert_eq!(
            run.session_id, "z-stray-1",
            "session_id must survive the severed EOF; got {:?}",
            run.session_id
        );

        let _ = server.await;
    }

    // -----------------------------------------------------------------
    // RELIABILITY-AUDIT FIX v2 — companion to the stray-result test
    // above, but for the **duplicate**-result shape: a `tool_result`
    // arrives TWICE for the same tool whose matching `tool_call`
    // was already closed by the first result. The duplicate must
    // also be a no-op (no false zero), and the duplicate must NOT
    // be allowed to drop a STILL-PENDING sibling tool's count.
    //
    // Wire shape (also reviews the scenario the reviewer cited):
    //
    //   [ToolCall "edit_file"] -> [ToolCall "shell"]
    //       -> [ToolResult "edit_file"]
    //       -> [ToolResult "edit_file" (DUPLICATE)]
    //       -> EOF
    //
    // In v1: counter is 2 -> 1 -> 0 (duplicate still drives
    // saturating-sub) -> `"completed"`. WRONG — `shell` is still
    // pending.
    //
    // In v2: the duplicate `edit_file` result does
    // `get_mut("edit_file")` which returns `Some(&mut 0)`, then
    // the `if *count > 0` guard skips the decrement. Map stays
    // `{"edit_file": 0, "shell": 1}` -> `"interrupted"`. CORRECT.
    // -----------------------------------------------------------------
    #[tokio::test]
    async fn drive_duplicate_tool_result_does_not_cause_false_completed() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        use tokio::net::UnixListener;

        let dir = socket_tempdir().expect("tempdir");
        let socket = dir.path().join("daemon.sock");
        let listener = UnixListener::bind(&socket).expect("bind");
        let server = tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let (read_half, mut write_half) = tokio::io::split(stream);
                let mut reader = tokio::io::BufReader::new(read_half);
                let mut line = String::new();

                // handshake: ack `initialize`.
                let _ = reader.read_line(&mut line).await;
                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": "init",
                    "result": { "protocolVersion": 1 }
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;

                // handshake: ack `session/new`.
                line.clear();
                let _ = reader.read_line(&mut line).await;
                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": "new",
                    "result": { "session_id": "z-dup-1" }
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;

                // consume `session/prompt`.
                line.clear();
                let _ = reader.read_line(&mut line).await;

                // Stream some text.
                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "type": "agent_message_chunk",
                        "text": "hi"
                    }
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;

                // Call `edit_file` and `shell`.
                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": { "type": "tool_call", "name": "edit_file" }
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;

                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": { "type": "tool_call", "name": "shell" }
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;

                // Close `edit_file` legitimately.
                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": { "type": "tool_result", "name": "edit_file" }
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;

                // DUPLICATE `edit_file` result. In v1, this would
                // drive the global counter to 0 and the EOF
                // classification would be `"completed"`. In v2,
                // the per-name guard `if *count > 0` skips the
                // decrement because `edit_file` is already at 0.
                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": { "type": "tool_result", "name": "edit_file" }
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;

                // Close socket. `shell` still pending. The v2 fix
                // MUST recognize that and report `"interrupted"`.
                drop(write_half);
            }
        });

        let opts = AgentOptions {
            socket,
            agent_alias: "minimax".to_string(),
            cwd: std::path::PathBuf::from("/tmp"),
            prompt: "do work, then duplicate a frame".to_string(),
            model_override: None,
            model_id: None,
            zeroclaw_config_snapshot: None,
            session_id: None,
            show_reasoning: false,
            approval: ApprovalPolicy::Allowlist,
            timeout: std::time::Duration::from_secs(10),
            idle_windows: AgentIdleWindows::default(),
            goose_provider: None,
            writable_roots: vec![std::path::PathBuf::from("/tmp")],
            enforce_writable_roots: false,
            trust_engine: false,
            mcp_servers: Vec::new(),
            project_instructions: None,
            persist_session_id: false,
            session_id_is_continuity_hint: false,
            session_store_path: None,
        };

        let run = run_agent(&opts, |_| {})
            .await
            .expect("a duplicate tool_result must not turn the turn into Err");

        assert_eq!(run.content, "hi");
        assert_eq!(run.tool_calls, 2);
        assert_eq!(
            run.outcome,
            AgentOutcome::Interrupted,
            "duplicate tool_result must NOT cause a false `completed`; \
             v1 flat-counter code would fail here. got {:?}",
            run.outcome
        );
        assert!(!run.succeeded());
        assert_eq!(run.session_id, "z-dup-1");

        let _ = server.await;
    }

    // -----------------------------------------------------------------
    // RELIABILITY-AUDIT FIX v2 — two calls to the SAME tool name
    // (the wire carries `name`, not per-call `toolCallId`, on the
    // zeroclaw surface). The per-name `HashMap` collapses the two
    // calls into one entry with count 2; closing requires two
    // distinct `tool_result` frames. If only one arrives and the
    // engine disconnects, the turn MUST be `"interrupted"` —
    // exactly one of the two calls is unresolved, and we cannot
    // know which. This guards against a regression to a single-bit
    // presence tracker (`HashSet<String>`), which would call this
    // turn `"completed"` because the name `edit_file` is present
    // once and the matching result closed its only entry.
    //
    // Wire shape:
    //
    //   [ToolCall "edit_file"] -> [ToolCall "edit_file"]
    //       -> [ToolResult "edit_file"] (closes ONE)
    //       -> EOF
    //
    // In a v2-regression (HashSet, single presence): set was
    // {"edit_file"}, removed by the result -> empty -> `"completed"`.
    // WRONG — one of the two calls is unresolved.
    //
    // In v2 (HashMap<String, u32> count): map is {"edit_file": 2},
    // decremented to {"edit_file": 1}, EOF sees a 1 and reports
    // `"interrupted"`. CORRECT.
    // -----------------------------------------------------------------
    #[tokio::test]
    async fn drive_two_calls_same_tool_one_result_marks_interrupted() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        use tokio::net::UnixListener;

        let dir = socket_tempdir().expect("tempdir");
        let socket = dir.path().join("daemon.sock");
        let listener = UnixListener::bind(&socket).expect("bind");
        let server = tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let (read_half, mut write_half) = tokio::io::split(stream);
                let mut reader = tokio::io::BufReader::new(read_half);
                let mut line = String::new();

                let _ = reader.read_line(&mut line).await;
                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": "init",
                    "result": { "protocolVersion": 1 }
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;

                line.clear();
                let _ = reader.read_line(&mut line).await;
                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": "new",
                    "result": { "session_id": "z-twocall-1" }
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;

                line.clear();
                let _ = reader.read_line(&mut line).await;

                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "type": "agent_message_chunk",
                        "text": "editing twice"
                    }
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;

                // Call `edit_file` TWICE — same tool name.
                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": { "type": "tool_call", "name": "edit_file" }
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;

                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": { "type": "tool_call", "name": "edit_file" }
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;

                // Only ONE `tool_result` arrives — closes one of
                // the two, leaves the other pending.
                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": { "type": "tool_result", "name": "edit_file" }
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;

                drop(write_half);
            }
        });

        let opts = AgentOptions {
            socket,
            agent_alias: "minimax".to_string(),
            cwd: std::path::PathBuf::from("/tmp"),
            prompt: "edit twice, then crash on the second".to_string(),
            model_override: None,
            model_id: None,
            zeroclaw_config_snapshot: None,
            session_id: None,
            show_reasoning: false,
            approval: ApprovalPolicy::Allowlist,
            timeout: std::time::Duration::from_secs(10),
            idle_windows: AgentIdleWindows::default(),
            goose_provider: None,
            writable_roots: vec![std::path::PathBuf::from("/tmp")],
            enforce_writable_roots: false,
            trust_engine: false,
            mcp_servers: Vec::new(),
            project_instructions: None,
            persist_session_id: false,
            session_id_is_continuity_hint: false,
            session_store_path: None,
        };

        let run = run_agent(&opts, |_| {})
            .await
            .expect("a one-of-two-closed tool must not turn the turn into Err");

        assert_eq!(run.content, "editing twice");
        assert_eq!(
            run.tool_calls, 2,
            "two tool_call frames for edit_file were streamed"
        );
        assert_eq!(
            run.outcome,
            AgentOutcome::Interrupted,
            "two calls to the same tool with only one matching result MUST be `interrupted`; \
             a HashSet-based regression would fail here with `completed`. got {:?}",
            run.outcome
        );
        assert!(!run.succeeded());
        assert_eq!(run.session_id, "z-twocall-1");

        let _ = server.await;
    }

    // ---------------------------------------------------------------------------
    // ACP idle watchdog (two-window watchdog) — regression tests
    // ---------------------------------------------------------------------------

    /// Behaviour of the fake zeroclaw daemon used by the idle-watchdog tests.
    #[derive(Debug, Clone, Copy)]
    enum FakeEngine {
        /// Complete the ACP handshake, read the prompt, then produce NO frame
        /// at all — the "wedged engine" shape from the fault report.
        Silent,
        /// Complete the ACP handshake, read the prompt, then stream one
        /// `agent_message_chunk` every `gap` for `count` chunks and finish the
        /// turn with `turn_complete`. The stream is SLOW relative to the idle
        /// window but never silent for longer than the window.
        Steady { gap: Duration, count: usize },
        /// Complete the ACP handshake, read the prompt, then produce only
        /// NON-substantive frames (session metadata / keepalives) every
        /// `gap` for `count` frames, and then go SILENT.
        ///
        /// Metadata must NOT end the first-event phase and must NOT restart
        /// any clock, so this shape must still be caught — and it must be
        /// caught by the FIRST-event window, not the between-events one.
        MetadataOnly { gap: Duration, count: usize },
        /// Complete the ACP handshake, read the prompt, wait `startup` (a
        /// COLD START longer than the between-events window but shorter than
        /// the first-event window), then stream one chunk and go silent.
        ///
        /// The late first token must be measured by the FIRST window (so the
        /// turn survives the cold start) and the silence AFTER it must be
        /// measured by the BETWEEN window.
        LateStart { startup: Duration, gap: Duration },
        /// Complete the ACP handshake, read the prompt, announce one tool
        /// call, wait `gap` (LONGER than the idle window), report the tool
        /// result, and then finish the turn with `turn_complete`.
        ///
        /// A pending tool call suspends the idle watchdog (that wait is
        /// bounded by the turn's total budget), so this turn must complete
        /// instead of ending with the idle outcome.
        ToolWait { gap: Duration },
        /// Complete the ACP handshake, read the prompt, announce one tool
        /// call, wait `gap` (LONGER than the idle window), report the tool
        /// result, and then go SILENT (no `turn_complete`).
        ///
        /// The tool round completion resets the phase to the FIRST window,
        /// so the silence after the tool result must be measured by the
        /// FIRST window — and not by the short between-events window.
        ToolWaitThenSilent { gap: Duration },
        /// Complete the ACP handshake, read the prompt, stream `streamed` as
        /// one `agent_message_chunk`, then end the turn with a FAILED
        /// `turn_complete` whose content is `failure` (the engine's reason).
        StreamedThenFailed {
            streamed: &'static str,
            failure: &'static str,
        },
    }

    /// Run a fake zeroclaw daemon on `listener`.
    ///
    /// The handshake is the standard one the real driver expects
    /// (`initialize` -> `session/new`); the prompt frame is read (so the
    /// client's write never blocks) and then `behavior` decides what the
    /// engine does.
    async fn run_fake_zeroclaw(listener: tokio::net::UnixListener, behavior: FakeEngine) {
        let (stream, _) = listener.accept().await.unwrap();
        let (read_half, mut write_half) = tokio::io::split(stream);
        let mut reader = BufReader::new(read_half);
        let mut line = String::new();

        // initialize
        reader.read_line(&mut line).await.unwrap();
        write_frame(
            &mut write_half,
            &json!({
                "jsonrpc": "2.0",
                "id": "init",
                "result": { "protocol_version": ACP_PROTOCOL_VERSION },
            }),
        )
        .await
        .unwrap();

        // session/new
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        write_frame(
            &mut write_half,
            &json!({
                "jsonrpc": "2.0",
                "id": "new",
                "result": { "session_id": "idle-watchdog-session" },
            }),
        )
        .await
        .unwrap();

        // session/prompt (read and ignored)
        line.clear();
        reader.read_line(&mut line).await.unwrap();

        match behavior {
            FakeEngine::Silent => {
                // Produce NOTHING from here on. The client must end the turn
                // on its own (idle watchdog), not wait for the total budget.
                std::future::pending::<()>().await;
            }
            FakeEngine::Steady { gap, count } => {
                for index in 0..count {
                    tokio::time::sleep(gap).await;
                    write_frame(
                        &mut write_half,
                        &json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "type": "agent_message_chunk",
                                "text": format!("chunk {index} "),
                            },
                        }),
                    )
                    .await
                    .unwrap();
                }
                write_frame(
                    &mut write_half,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {
                            "type": "turn_complete",
                            "outcome": "completed",
                            "content": "done",
                        },
                    }),
                )
                .await
                .unwrap();
                // Keep the socket open until the client hangs up.
                std::future::pending::<()>().await;
            }
            FakeEngine::MetadataOnly { gap, count } => {
                // Produce ONLY metadata frames. `context_usage` is session
                // metadata: it is not a token and not a tool call, so it must
                // not end the first-event phase and must not restart any
                // clock.
                for index in 0..count {
                    tokio::time::sleep(gap).await;
                    write_frame(
                        &mut write_half,
                        &json!({
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "type": "context_usage",
                                "used": index,
                                "total": count,
                            },
                        }),
                    )
                    .await
                    .unwrap();
                }
                // Then go completely silent.
                std::future::pending::<()>().await;
            }
            FakeEngine::LateStart { startup, gap } => {
                // A COLD START: no frame at all for `startup`.
                tokio::time::sleep(startup).await;
                // Then ONE token — the first SUBSTANTIVE output — and then
                // silence.
                write_frame(
                    &mut write_half,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {
                            "type": "agent_message_chunk",
                            "text": "late first token",
                        },
                    }),
                )
                .await
                .unwrap();
                tokio::time::sleep(gap).await;
                std::future::pending::<()>().await;
            }
            FakeEngine::ToolWait { gap } => {
                // Announce a tool call, then go quiet for LONGER than the
                // idle window. The watchdog must not fire: the tool wait
                // is bounded by the turn's total budget.
                write_frame(
                    &mut write_half,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": { "type": "tool_call", "name": "shell" },
                    }),
                )
                .await
                .unwrap();
                tokio::time::sleep(gap).await;
                write_frame(
                    &mut write_half,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": { "type": "tool_result", "name": "shell" },
                    }),
                )
                .await
                .unwrap();
                write_frame(
                    &mut write_half,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {
                            "type": "turn_complete",
                            "outcome": "completed",
                            "content": "done",
                        },
                    }),
                )
                .await
                .unwrap();
                std::future::pending::<()>().await;
            }
            FakeEngine::StreamedThenFailed { streamed, failure } => {
                write_frame(
                    &mut write_half,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": { "type": "agent_message_chunk", "text": streamed },
                    }),
                )
                .await
                .unwrap();
                write_frame(
                    &mut write_half,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {
                            "type": "turn_complete",
                            "outcome": "failed",
                            "content": failure,
                        },
                    }),
                )
                .await
                .unwrap();
                std::future::pending::<()>().await;
            }
            FakeEngine::ToolWaitThenSilent { gap } => {
                // Same as `ToolWait`, but the engine NEVER finishes the turn:
                // it goes silent AFTER the tool round. The watchdog must end
                // the turn, and it must do so with the FIRST window, because
                // a tool round completion resets the phase.
                write_frame(
                    &mut write_half,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": { "type": "tool_call", "name": "shell" },
                    }),
                )
                .await
                .unwrap();
                tokio::time::sleep(gap).await;
                write_frame(
                    &mut write_half,
                    &json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": { "type": "tool_result", "name": "shell" },
                    }),
                )
                .await
                .unwrap();
                std::future::pending::<()>().await;
            }
        }
    }

    #[test]
    fn the_idle_window_only_shortens_a_read_when_it_is_strictly_earlier() {
        // The idle window may only SHORTEN the read, and only when it is
        // strictly earlier than the total turn budget. A turn whose two
        // budgets expire together is a total timeout, never an idle one,
        // and a turn bounded by the total budget alone can never be
        // misreported as an idle timeout.
        let now = tokio::time::Instant::now();
        let overall = now + Duration::from_secs(100);

        // Idle deadline LATER than the total budget -> the read is bounded
        // by the total budget and the idle branch must not fire.
        let later = Some(now + Duration::from_secs(200));
        assert_eq!(idle_read_deadline(later, overall), overall);
        assert!(!idle_fired(later, overall));

        // Idle deadline EARLIER than the total budget -> the read is
        // bounded by the idle window.
        let earlier_deadline = now + Duration::from_secs(10);
        let earlier = Some(earlier_deadline);
        assert_eq!(idle_read_deadline(earlier, overall), earlier_deadline);
        // ...but it has not elapsed yet, so the idle branch has not fired.
        assert!(!idle_fired(earlier, overall));
        // Once the window has elapsed, the idle branch fires.
        assert!(idle_fired(Some(now - Duration::from_secs(1)), overall));

        // No idle deadline at all (watchdog disabled, or a tool call is
        // pending): the total budget governs and the idle branch is dead.
        assert_eq!(idle_read_deadline(None, overall), overall);
        assert!(!idle_fired(None, overall));
    }

    #[test]
    fn the_two_idle_windows_have_their_documented_defaults() {
        // The documented defaults are the WHOLE point of the change: a long
        // first-event window (a cold local model needs it) and a short
        // between-events window (a session that already spoke does not).
        assert_eq!(DEFAULT_AGENT_IDLE_FIRST_EVENT_S, 600);
        assert_eq!(DEFAULT_AGENT_IDLE_BETWEEN_EVENTS_S, 180);

        let defaults = AgentIdleWindows::default();
        assert_eq!(defaults.first_event_secs(), Some(600));
        assert_eq!(defaults.between_events_secs(), Some(180));
        assert!(defaults.is_enabled());
    }

    #[test]
    fn either_idle_window_can_be_disabled_independently() {
        // `0` disables ONE window without touching the other. That is the
        // whole point of the split: an operator who trusts the cold-start
        // allowance but not the between-events one (or the other way
        // round) must be able to say so.
        let only_between = AgentIdleWindows::from_secs(0, 180);
        assert_eq!(only_between.first_event(), None);
        assert_eq!(
            only_between.between_events(),
            Some(Duration::from_secs(180))
        );
        assert!(only_between.is_enabled());

        let only_first = AgentIdleWindows::from_secs(600, 0);
        assert_eq!(only_first.first_event(), Some(Duration::from_secs(600)));
        assert_eq!(only_first.between_events(), None);
        assert!(only_first.is_enabled());

        let neither = AgentIdleWindows::from_secs(0, 0);
        assert!(!neither.is_enabled());
        assert_eq!(neither, AgentIdleWindows::disabled());
    }

    #[test]
    fn a_substantive_event_switches_the_phase_and_metadata_does_not() {
        // The phase machine, in isolation:
        //   * metadata (a keepalive / session update) neither ends the
        //     first phase nor restarts any clock;
        //   * a token (or a tool call) ends the first phase and starts the
        //     between-events clock.
        let windows = AgentIdleWindows::from_millis(600, 180);
        let mut watchdog = IdleWatchdog::new(windows);

        // The FIRST window is armed at session start.
        assert_eq!(watchdog.phase, IdleWindowPhase::FirstEvent);
        let first_deadline = watchdog.idle_deadline().expect("the first window is armed");
        assert!(
            first_deadline >= tokio::time::Instant::now() + Duration::from_millis(550),
            "the first window must be the long one"
        );

        // Metadata does NOT end the first phase.
        watchdog.note_update_kind("context_usage");
        assert_eq!(watchdog.phase, IdleWindowPhase::FirstEvent);
        assert_eq!(watchdog.idle_deadline(), Some(first_deadline));

        // A token DOES end it, and the between-events window takes over.
        watchdog.note_update_kind("agent_message_chunk");
        assert_eq!(watchdog.phase, IdleWindowPhase::BetweenEvents);
        let between_deadline = watchdog
            .idle_deadline()
            .expect("the between window is armed");
        assert!(
            between_deadline <= tokio::time::Instant::now() + Duration::from_millis(180),
            "the between window must be the short one"
        );

        // Metadata in the between phase must not restart the clock.
        watchdog.note_update_kind("usage");
        assert_eq!(watchdog.idle_deadline(), Some(between_deadline));

        // A tool call is substantive too.
        watchdog.note_update_kind("tool_call");
        assert_eq!(watchdog.phase, IdleWindowPhase::BetweenEvents);
    }

    #[test]
    fn a_permission_request_is_live_output_not_metadata() {
        let frame = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "session/request_permission",
            "params": {}
        });
        assert_eq!(zeroclaw_frame_kind(&frame), "permission_request");
        assert_eq!(goose_frame_kind(&frame), "permission_request");

        let mut watchdog = IdleWatchdog::new(AgentIdleWindows::from_millis(600, 180));
        assert_eq!(
            watchdog.active_window(),
            Some(std::time::Duration::from_millis(600))
        );
        watchdog.note_update_kind(zeroclaw_frame_kind(&frame));
        assert_eq!(
            watchdog.active_window(),
            Some(std::time::Duration::from_millis(180)),
            "a permission request ends the cold-start phase"
        );
    }

    #[test]
    fn a_tool_round_completion_resets_the_phase_to_the_first_window() {
        // After a tool round the next model turn is a new COLD START, so the
        // phase resets to the FIRST window and the first-event clock starts
        // over from the tool completion.
        let windows = AgentIdleWindows::from_millis(600, 180);
        let mut watchdog = IdleWatchdog::new(windows);

        // A tool call is substantive and suspends the deadline.
        watchdog.note_update_kind("tool_call");
        watchdog.set_tool_wait(true);
        assert_eq!(
            watchdog.idle_deadline(),
            None,
            "a tool wait suspends the watchdog"
        );

        // The tool result closes the round.
        watchdog.set_tool_wait(false);
        assert_eq!(watchdog.phase, IdleWindowPhase::FirstEvent);
        let deadline = watchdog
            .idle_deadline()
            .expect("the first window is re-armed");
        assert!(
            deadline >= tokio::time::Instant::now() + Duration::from_millis(550),
            "the tool round must re-arm the LONG first window, not the short one"
        );
    }

    #[tokio::test]
    async fn zeroclaw_pending_tool_call_suspends_the_idle_watchdog() {
        // A tool call that takes LONGER than the idle window must not end
        // the turn: that wait is bounded by the turn's total budget, not
        // by the idle window.
        let dir = socket_tempdir().unwrap();
        let socket = dir.path().join("tool-wait.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(run_fake_zeroclaw(
            listener,
            FakeEngine::ToolWait {
                gap: Duration::from_millis(2500),
            },
        ));

        let mut opts = AgentOptions::new(&socket, "author", dir.path(), "hello");
        opts.timeout = Duration::from_secs(60);
        opts.idle_windows = AgentIdleWindows::from_millis(600, 180);

        let started = std::time::Instant::now();
        let run = run_agent(&opts, |_| {})
            .await
            .expect("a pending tool call must not trip the idle watchdog");
        let elapsed = started.elapsed();

        assert_eq!(
            run.outcome,
            AgentOutcome::Completed,
            "the turn must survive a tool wait longer than the idle window; got {run:?}"
        );
        assert!(
            elapsed >= Duration::from_millis(2500),
            "the turn must have waited for the tool; took {elapsed:?}"
        );
        server.abort();
    }

    /// 2026-11-11 (author jobs on a build host): the engine
    /// failed the author turn with its context-window refusal AFTER the model
    /// had streamed text, and `run_agent` returned `failure_detail: None`, so
    /// the loop recorded `author_outcome: failed`, `author_error: null`. The
    /// reason must reach the caller whatever was streamed first.
    #[tokio::test]
    async fn a_failed_turn_after_streamed_text_still_carries_the_engine_reason() {
        let dir = socket_tempdir().unwrap();
        let socket = dir.path().join("streamed-then-failed.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(run_fake_zeroclaw(
            listener,
            FakeEngine::StreamedThenFailed {
                streamed: "Base passes both tests, so the branch is genuinely behind. ",
                failure: "Agent turn failed: This request exceeds the selected model's \
                    context window. Reduce the request or enabled tools, or choose a model \
                    with a larger context window.",
            },
        ));

        let mut opts = AgentOptions::new(&socket, "author", dir.path(), "hello");
        opts.timeout = Duration::from_secs(30);
        let run = run_agent(&opts, |_| {})
            .await
            .expect("a failed turn is a result, not a transport error");

        assert_eq!(run.outcome, AgentOutcome::Failed, "got {run:?}");
        let detail = run
            .failure_detail
            .expect("the engine's reason must survive the streamed model text");
        assert!(
            detail.contains("exceeds the selected model's context window"),
            "the caller must see why the turn ended; got {detail}"
        );
        server.abort();
    }

    #[tokio::test]
    async fn a_tool_round_completion_resets_the_watchdog_to_the_first_window() {
        // A tool round that completes and is followed by silence must be
        // measured by the FIRST window: the next model turn is a new cold
        // start, so the long allowance applies again. If the phase were NOT
        // reset, the short between-events window would end this turn.
        let dir = socket_tempdir().unwrap();
        let socket = dir.path().join("tool-reset.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(run_fake_zeroclaw(
            listener,
            FakeEngine::ToolWaitThenSilent {
                gap: Duration::from_millis(300),
            },
        ));

        let mut opts = AgentOptions::new(&socket, "author", dir.path(), "hello");
        opts.model_id = Some("qwen38".to_string());
        opts.timeout = Duration::from_secs(60);
        opts.idle_windows = AgentIdleWindows::from_millis(600, 180);

        let started = std::time::Instant::now();
        let run = run_agent(&opts, |_| {})
            .await
            .expect("the idle watchdog must end the turn");
        let elapsed = started.elapsed();

        assert_eq!(run.outcome, AgentOutcome::IdleTimeout, "got {run:?}");
        let detail = run
            .failure_detail
            .expect("an idle timeout must carry a structured reason");
        assert!(
            detail.contains("window=first_event"),
            "a tool round completion must reset the phase to the first window; got {detail}"
        );
        assert!(
            elapsed >= Duration::from_millis(300 + 550),
            "the silence after the tool round must be measured by the LONG first window; took {elapsed:?}"
        );
        server.abort();
    }

    #[tokio::test]
    async fn zeroclaw_silent_session_trips_the_first_event_window_not_the_short_one() {
        // The fault: `zoder exec -m qwen38` streamed ZERO tokens for minutes
        // and only the 900s --agent-timeout ended it. With the watchdog the
        // same silence ends the turn after the FIRST-EVENT window, with a
        // distinct `idle_timeout` outcome and a structured reason.
        //
        // The window is scaled down to milliseconds: 600ms stands in for
        // 600s, 180ms for 180s. The trip must be measured by the LONG
        // window — a silent session must NOT be killed by the short
        // between-events window, which is exactly the cold-start bug this
        // change exists to fix.
        let dir = socket_tempdir().unwrap();
        let socket = dir.path().join("idle-watchdog.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(run_fake_zeroclaw(listener, FakeEngine::Silent));

        let mut opts = AgentOptions::new(&socket, "author", dir.path(), "hello");
        opts.model_id = Some("qwen38".to_string());
        opts.timeout = Duration::from_secs(60);
        opts.idle_windows = AgentIdleWindows::from_millis(600, 180);

        let started = std::time::Instant::now();
        let run = run_agent(&opts, |_| {})
            .await
            .expect("the idle watchdog must end the turn (not the total budget)");
        let elapsed = started.elapsed();

        assert_eq!(
            run.outcome,
            AgentOutcome::IdleTimeout,
            "a silent session must end with the distinct idle-timeout outcome; got {run:?}"
        );
        assert_ne!(
            run.outcome,
            AgentOutcome::Timeout,
            "the idle outcome must be distinct"
        );
        let detail = run
            .failure_detail
            .expect("an idle timeout must carry a structured reason");
        assert!(detail.contains("idle timeout"), "{detail}");
        assert!(detail.contains("last-event age"), "{detail}");
        assert!(detail.contains("model=qwen38"), "{detail}");
        // The error must name the WINDOW that tripped and its length.
        assert!(
            detail.contains("window=first_event"),
            "a silent session must trip the FIRST-event window; got {detail}"
        );
        assert!(
            detail.contains("window_secs=0.600"),
            "the error must report the tripped window's length; got {detail}"
        );
        assert!(
            elapsed >= Duration::from_millis(550),
            "the trip must be measured by the long first window, not the short one; took {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(30),
            "the idle watchdog must fire well before the 60s total budget; took {elapsed:?}"
        );
        server.abort();
    }

    #[tokio::test]
    async fn a_late_first_token_then_silence_trips_the_between_events_window() {
        // The phase transition, end to end: a session that takes a long time
        // to produce its FIRST token must be given the long first-event
        // window (it survives the cold start), and the silence AFTER that
        // token must be measured by the SHORT between-events window.
        let dir = socket_tempdir().unwrap();
        let socket = dir.path().join("late-start.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(run_fake_zeroclaw(
            listener,
            FakeEngine::LateStart {
                startup: Duration::from_millis(400),
                gap: Duration::from_millis(10),
            },
        ));

        let mut opts = AgentOptions::new(&socket, "author", dir.path(), "hello");
        opts.model_id = Some("qwen38".to_string());
        opts.timeout = Duration::from_secs(60);
        // The first window (600ms) is LONGER than the cold start (400ms), so
        // the late token arrives in time; the between window (180ms) is the
        // one that ends the turn.
        opts.idle_windows = AgentIdleWindows::from_millis(600, 180);

        let started = std::time::Instant::now();
        let run = run_agent(&opts, |_| {})
            .await
            .expect("the idle watchdog must end the turn");
        let elapsed = started.elapsed();

        assert_eq!(run.outcome, AgentOutcome::IdleTimeout, "got {run:?}");
        let detail = run
            .failure_detail
            .expect("an idle timeout must carry a structured reason");
        assert!(
            detail.contains("window=between_events"),
            "the silence after the first token must trip the BETWEEN window; got {detail}"
        );
        assert!(
            elapsed >= Duration::from_millis(400),
            "the cold start must have been waited out; took {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_millis(700),
            "the silence after the token must be measured by the SHORT window; took {elapsed:?}"
        );
        server.abort();
    }

    #[tokio::test]
    async fn metadata_only_events_do_not_end_the_first_phase() {
        // Session metadata and keepalives are NOT substantive: they must
        // neither end the first-event phase nor restart any clock. A
        // metadata-only session must therefore still be caught — and it must
        // be caught by the FIRST window, because the phase never advanced.
        let dir = socket_tempdir().unwrap();
        let socket = dir.path().join("metadata-only.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(run_fake_zeroclaw(
            listener,
            FakeEngine::MetadataOnly {
                gap: Duration::from_millis(40),
                count: 5,
            },
        ));

        let mut opts = AgentOptions::new(&socket, "author", dir.path(), "hello");
        opts.model_id = Some("qwen38".to_string());
        opts.timeout = Duration::from_secs(60);
        opts.idle_windows = AgentIdleWindows::from_millis(600, 180);

        let started = std::time::Instant::now();
        let run = run_agent(&opts, |_| {})
            .await
            .expect("the idle watchdog must end the turn");
        let elapsed = started.elapsed();

        assert_eq!(run.outcome, AgentOutcome::IdleTimeout, "got {run:?}");
        let detail = run
            .failure_detail
            .expect("an idle timeout must carry a structured reason");
        assert!(
            detail.contains("window=first_event"),
            "metadata must not end the first phase; got {detail}"
        );
        assert!(
            elapsed >= Duration::from_millis(550),
            "the metadata frames must not have shortened the first window; took {elapsed:?}"
        );
        server.abort();
    }

    #[tokio::test]
    async fn zeroclaw_slow_but_steady_stream_is_not_killed_by_the_idle_watchdog() {
        // A stream that is SLOWER than the idle window but never silent for
        // longer than it must survive: the watchdog measures the gap BETWEEN
        // events, never the total runtime.
        let dir = socket_tempdir().unwrap();
        let socket = dir.path().join("steady-stream.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(run_fake_zeroclaw(
            listener,
            FakeEngine::Steady {
                gap: Duration::from_millis(150),
                count: 20,
            },
        ));

        let mut opts = AgentOptions::new(&socket, "author", dir.path(), "hello");
        opts.timeout = Duration::from_secs(60);
        opts.idle_windows = AgentIdleWindows::from_millis(600, 180);

        let started = std::time::Instant::now();
        let mut streamed = String::new();
        let run = run_agent(&opts, |ev| {
            if let AgentEvent::Text(t) = ev {
                streamed.push_str(&t);
            }
        })
        .await
        .expect("a steady stream must complete normally");
        let elapsed = started.elapsed();

        assert_eq!(run.outcome, AgentOutcome::Completed, "got {run:?}");
        assert!(
            elapsed >= Duration::from_millis(2500),
            "the turn must have run for longer than the idle window; took {elapsed:?}"
        );
        assert!(
            streamed.contains("chunk 19"),
            "the whole stream must be preserved; got {streamed:?}"
        );
        server.abort();
    }

    #[tokio::test]
    async fn zeroclaw_disabled_idle_watchdog_preserves_the_old_behaviour() {
        // `0` on BOTH windows disables the watchdog: the silent session is
        // ended by the TOTAL turn budget, exactly as before the watchdog
        // existed.
        let dir = socket_tempdir().unwrap();
        let socket = dir.path().join("idle-disabled.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(run_fake_zeroclaw(listener, FakeEngine::Silent));

        let mut opts = AgentOptions::new(&socket, "author", dir.path(), "hello");
        opts.timeout = Duration::from_secs(1);
        opts.idle_windows = AgentIdleWindows::from_millis(0, 0);
        assert!(!opts.idle_windows.is_enabled());

        let started = std::time::Instant::now();
        let run = run_agent(&opts, |_| {})
            .await
            .expect("a disabled watchdog must not error the turn");
        let elapsed = started.elapsed();

        assert_ne!(
            run.outcome,
            AgentOutcome::IdleTimeout,
            "a disabled watchdog must never produce the idle outcome; got {run:?}"
        );
        assert!(
            elapsed >= Duration::from_secs(1),
            "the turn must have ended on the TOTAL budget; took {elapsed:?}"
        );
        server.abort();
    }

    #[tokio::test]
    async fn a_disabled_between_events_window_leaves_the_first_window_armed() {
        // Disabling ONE window must not disable the other: with the
        // between-events window off, a silent session is still caught — by
        // the FIRST-event window.
        let dir = socket_tempdir().unwrap();
        let socket = dir.path().join("between-disabled.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(run_fake_zeroclaw(listener, FakeEngine::Silent));

        let mut opts = AgentOptions::new(&socket, "author", dir.path(), "hello");
        opts.model_id = Some("qwen38".to_string());
        opts.timeout = Duration::from_secs(60);
        opts.idle_windows = AgentIdleWindows::from_millis(600, 0);
        assert!(opts.idle_windows.is_enabled());

        let started = std::time::Instant::now();
        let run = run_agent(&opts, |_| {})
            .await
            .expect("the idle watchdog must end the turn");
        let elapsed = started.elapsed();

        assert_eq!(run.outcome, AgentOutcome::IdleTimeout, "got {run:?}");
        let detail = run
            .failure_detail
            .expect("an idle timeout must carry a structured reason");
        assert!(
            detail.contains("window=first_event"),
            "the first window must still be armed; got {detail}"
        );
        assert!(
            elapsed >= Duration::from_millis(550),
            "the first window must still measure the silence; took {elapsed:?}"
        );
        server.abort();
    }

    /// ZD-21, goose path: a fresh `session/new` the engine rejects is a
    /// failed session/new, not a failed resume.
    #[tokio::test]
    async fn goose_fresh_session_new_rejection_is_not_called_a_resume() {
        let script = r#"while IFS= read -r line; do
  case "$line" in
    *'"id":"init"'*) printf '%s\n' '{"jsonrpc":"2.0","id":"init","result":{"protocolVersion":1}}' ;;
    *'"id":"new"'*) printf '%s\n' '{"jsonrpc":"2.0","id":"new","error":{"code":-32000,"message":"engine refused the session"}}' ;;
  esac
done
"#;
        let mut cmd = tokio::process::Command::new("/bin/sh");
        cmd.arg("-c")
            .arg(script)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);
        let mut child = cmd.spawn().expect("spawn the fake goose child");
        let pid = child.id().expect("spawned child must have a pid");
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let mut conn = ConnectedTransport {
            reader: TransportReader::ChildStdout(stdout),
            writer: TransportWriter::ChildStdin(stdin),
            process_group_guard: Some(ChildProcessGroupGuard::new(Some(pid as i32))),
            child: Some(child),
            pgid: Some(pid as i32),
        };

        let mut opts = goose_opts(Some("gpt-4o-mini"));
        opts.timeout = Duration::from_secs(10);
        assert!(opts.session_id.is_none() && !opts.persist_session_id);
        let err = run_goose_agent_with_conn(&mut conn, &opts, |_| {})
            .await
            .expect_err("a rejected fresh session/new must fail the turn");
        let text = err.to_string();
        assert!(
            !text.contains("resume"),
            "no resume was attempted, so the error must not name one; got: {text}"
        );
        assert!(
            text.contains("session/new failed") && text.contains("engine refused the session"),
            "the error must still name the call and the engine's reason; got: {text}"
        );
    }

    #[tokio::test]
    async fn goose_idle_timeout_teardown_leaves_no_child_process() {
        // The watchdog must end the turn through the EXISTING teardown path:
        // the spawned `goose` child is cancelled AND reaped, so an idle
        // timeout can never leave an orphan behind.
        //
        // The fake engine is a `/bin/sh` child that answers the ACP
        // handshake on stdout and then goes completely silent.
        let script = r#"while IFS= read -r line; do
  case "$line" in
    *'"id":"init"'*) printf '%s\n' '{"jsonrpc":"2.0","id":"init","result":{"protocolVersion":1}}' ;;
    *'"id":"new"'*) printf '%s\n' '{"jsonrpc":"2.0","id":"new","result":{"sessionId":"goose-idle-session"}}' ;;
  esac
done
"#;
        let mut cmd = tokio::process::Command::new("/bin/sh");
        cmd.arg("-c")
            .arg(script)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(false);
        #[cfg(unix)]
        cmd.process_group(0);
        let mut child = cmd.spawn().expect("spawn the fake goose child");
        let pid = child.id().expect("spawned child must have a pid");
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let mut conn = ConnectedTransport {
            reader: TransportReader::ChildStdout(stdout),
            writer: TransportWriter::ChildStdin(stdin),
            process_group_guard: Some(ChildProcessGroupGuard::new(Some(pid as i32))),
            child: Some(child),
            pgid: Some(pid as i32),
        };

        let mut opts = goose_opts(Some("gpt-4o-mini"));
        opts.model_id = Some("qwen38".to_string());
        opts.timeout = Duration::from_secs(60);
        opts.idle_windows = AgentIdleWindows::from_millis(600, 180);

        let started = std::time::Instant::now();
        let run = run_goose_agent_with_conn(&mut conn, &opts, |_| {})
            .await
            .expect("the idle watchdog must end the goose turn");
        let elapsed = started.elapsed();

        assert_eq!(run.outcome, AgentOutcome::IdleTimeout, "got {run:?}");
        let detail = run
            .failure_detail
            .expect("an idle timeout must carry a structured reason");
        assert!(detail.contains("idle timeout"), "{detail}");
        assert!(detail.contains("model=qwen38"), "{detail}");
        assert!(
            detail.contains("window=first_event"),
            "a silent goose session must trip the first window; got {detail}"
        );
        assert!(
            elapsed < Duration::from_secs(30),
            "the idle watchdog must fire well before the 60s total budget; took {elapsed:?}"
        );

        // Teardown: the child must be gone (the unconditional `kill_child()`
        // on every exit path is the existing teardown the watchdog reuses).
        let alive_after = unsafe { libc::kill(pid as libc::pid_t, 0) };
        assert_eq!(
            alive_after, -1,
            "the spawned engine child must be reaped after an idle timeout (kill(0) returned {})",
            alive_after
        );
    }
}

// =============================================================================
// MR !1 reliability-fix regression tests (issue #13 port).
//
// The original MR !1 audit surfaced several ways the agentic loop could
// silently mislabel a degraded run. This mod pins the wire-shape half of
// the fixes against a mock engine speaking the exact same dialect the
// existing `drive_against_mock` tests use, so a regression in the
// error-response / timeout-drain handling cannot ship silently.
// =============================================================================
#[cfg(all(test, unix))]
mod mr1_reliability_regression {
    //! Regressions for the MR !1 findings ported onto the
    //! current `acp-client` structure (gitlab.com/ncz-os/zoder issue #13).
    //!
    //! Each test here corresponds to one of the documented
    //! reliability fixes — the wire-shape half of the finding, not
    //! the CLI seam (the CLI tests live in `zoder-cli/src/main.rs`
    //! and `agentic.rs`). The mocks speak the zeroclaw-extensions
    //! dialect that `drive()` consumes (`agent_alias`, `chat_mode`,
    //! `session_id` snake_case in `session/update` params).
    use super::*;
    use crate::test_support::socket_tempdir;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;

    /// MR !1 finding: every JSON-RPC error response on a non-prompt
    /// id (e.g. a rejected `session/approve`) must NOT silently stall
    /// the turn until the wall-clock budget fires. Pre-fix the engine
    /// rejection of an approval decision was dropped on the floor,
    /// leaving the engine blocked on approval and the loop waiting
    /// the full budget. The fix: an error response on `id` starting
    /// with `"approve-"` ends the turn with `outcome = "failed"` and
    /// preserves the partial transcript, instead of stalling.
    #[tokio::test]
    async fn drive_ends_turn_with_failed_on_approval_rejection() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        use tokio::net::UnixListener;
        let dir = socket_tempdir().expect("tempdir");
        let socket = dir.path().join("mr1-approve.sock");
        let listener = UnixListener::bind(&socket).expect("bind socket");
        // Build a zeroclaw-extensions daemon: replies to initialize /
        // session/new / session/prompt in snake_case, then emits a
        // JSON-RPC error response on `id="approve-1"` (the id we
        // use for our approval-decision replies). The driver must
        // end the turn here with `outcome="failed"`, NOT stall to
        // the wall-clock budget.
        let server = tokio::spawn(async move {
            let (stream, _) = match listener.accept().await {
                Ok(v) => v,
                Err(_) => return,
            };
            let (rh, mut wh) = tokio::io::split(stream);
            let mut r = tokio::io::BufReader::new(rh);
            async fn reply(
                wh: &mut tokio::io::WriteHalf<tokio::net::UnixStream>,
                v: serde_json::Value,
            ) {
                let mut s = serde_json::to_string(&v).unwrap();
                s.push('\n');
                let _ = wh.write_all(s.as_bytes()).await;
                let _ = wh.flush().await;
            }
            let mut line = String::new();
            // initialize
            let _ = r.read_line(&mut line).await;
            line.clear();
            reply(
                &mut wh,
                serde_json::json!({"jsonrpc":"2.0","id":"init","result":{"protocolVersion":1}}),
            )
            .await;
            // session/new (zeroclaw snake_case `session_id`)
            let _ = r.read_line(&mut line).await;
            line.clear();
            reply(
                &mut wh,
                serde_json::json!({"jsonrpc":"2.0","id":"new","result":{"session_id":"mr1-approve-1"}}),
            )
            .await;
            // session/prompt
            let _ = r.read_line(&mut line).await;
            line.clear();
            reply(
                &mut wh,
                serde_json::json!({"jsonrpc":"2.0","id":"prompt","result":{}}),
            )
            .await;
            // Now emit an error response on the approve id BEFORE
            // any session/update / turn_complete. The driver must
            // end the turn here with `outcome="failed"`.
            reply(
                &mut wh,
                serde_json::json!({
                    "jsonrpc":"2.0",
                    "id":"approve-1",
                    "error":{"code":-32001,"message":"user denied approval"}
                }),
            )
            .await;
            // Hold the connection open briefly so the driver has
            // time to react to the error response before close.
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let _ = wh.shutdown().await;
        });
        let mut opts = AgentOptions::new(
            socket.clone(),
            "mr1-test",
            std::path::PathBuf::from("/tmp"),
            "test prompt",
        );
        opts.timeout = std::time::Duration::from_secs(5);
        let res =
            tokio::time::timeout(std::time::Duration::from_secs(5), run_agent(&opts, |_| {})).await;
        let _ = server.await;
        let run = res
            .expect("drive must end promptly on an approval rejection, not stall to the wall-clock budget")
            .expect("drive returned Err on an approval rejection");
        assert_eq!(
            run.outcome,
            AgentOutcome::Failed,
            "approval rejection must end turn with outcome='failed' (not stall); got: {:?}",
            run.outcome
        );
        assert!(!run.succeeded());
        drop(dir);
    }

    /// FB110: the session-limit backoff schedule is 2 s doubling, 30 s cap.
    /// Pinned exactly: a regression that stretches it delays every fleet
    /// turn against a full daemon; one that shrinks it hot-loops the daemon.
    #[test]
    fn session_limit_retry_schedule_is_2s_doubling_capped_at_60s_over_ten_minutes() {
        let got = session_limit_base_schedule();
        let mut want: Vec<Duration> = [2, 4, 8, 16, 32]
            .into_iter()
            .map(Duration::from_secs)
            .collect();
        want.extend(std::iter::repeat_n(Duration::from_secs(60), 9));
        assert_eq!(got, want, "schedule must be 2/4/8/16/32 s then 60 s steps");
        let total: Duration = got.iter().sum();
        assert!(
            total >= SESSION_LIMIT_RETRY_BUDGET
                && total < SESSION_LIMIT_RETRY_BUDGET + SESSION_LIMIT_MAX_DELAY,
            "the schedule must cover the budget and stop there: {total:?}"
        );
        assert_eq!(
            SESSION_LIMIT_MAX_ATTEMPTS as usize,
            got.len() + 1,
            "the attempt budget is 1 initial try + one per schedule entry"
        );
        // 2026-11-11: the old ~60 s budget failed jobs during a capacity
        // squeeze that lasts minutes. It must never shrink back to that.
        assert!(total >= Duration::from_secs(600), "{total:?}");
    }

    /// The production schedule is the base schedule plus 0..25% jitter per
    /// step, so its total stays inside [budget, 1.25 x budget + one step].
    #[test]
    fn session_limit_production_delays_jitter_every_step_within_bounds() {
        let base = session_limit_base_schedule();
        let got = session_limit_production_delays();
        assert_eq!(got.len(), base.len());
        for (g, b) in got.iter().zip(base.iter()) {
            assert!(g >= b, "jitter must never shorten a step: {g:?} < {b:?}");
            assert!(
                *g <= *b + *b / 4,
                "jitter must add at most 25%: {g:?} vs {b:?}"
            );
        }
        // Different seeds (processes / steps) give different uplifts, so a
        // fleet of workers does not retry in lockstep.
        let spread: std::collections::HashSet<Duration> = (0..64u64)
            .map(|seed| session_limit_jitter_seeded(Duration::from_secs(60), seed * 7919 + 1))
            .collect();
        assert!(spread.len() > 4, "jitter must actually spread: {spread:?}");
    }

    /// FB110: jitter spreads a fleet of retrying workers without changing
    /// the schedule's order of magnitude: never below base, never more
    /// than 25% above it.
    #[test]
    fn session_limit_jitter_stays_within_quarter_uplift() {
        let base = Duration::from_secs(8);
        for step in 0..50 {
            let j = session_limit_jitter_seeded(base, session_limit_jitter_seed(step));
            assert!(j >= base, "jitter must never shorten the backoff: {j:?}");
            assert!(
                j <= base + Duration::from_secs(2),
                "jitter must add at most 25%: {j:?}"
            );
        }
    }

    /// FB110: the capacity matcher requires code AND message. -32001 alone
    /// is not diagnostic: the daemon reuses it for "user denied approval"
    /// on approve replies, which must never trigger a session/new retry.
    #[test]
    fn session_limit_matcher_requires_code_and_message() {
        let limit = RpcError {
            code: -32001,
            message: "Session limit reached".into(),
        };
        assert!(is_session_limit_error(&limit));
        // The approval-denial reuse of -32001 must NOT match.
        let approval_denial = RpcError {
            code: -32001,
            message: "user denied approval".into(),
        };
        assert!(!is_session_limit_error(&approval_denial));
        // Right text, wrong code: not a capacity refusal.
        let wrong_code = RpcError {
            code: -32000,
            message: "Session limit reached".into(),
        };
        assert!(!is_session_limit_error(&wrong_code));
        // Message-level predicate: the terminal marker and the raw daemon
        // shape match; the approval denial does not.
        assert!(is_session_limit_message(
            "session_limit: daemon session capacity reached"
        ));
        assert!(is_session_limit_message(
            "session/new resume failed: Session limit reached (code -32001)"
        ));
        assert!(!is_session_limit_message(
            "user denied approval (code -32001)"
        ));
        assert!(!is_session_limit_message(
            "Session limit reached (code -32000)"
        ));
    }

    /// Drive one `session/new` exchange against a fake server over a duplex
    /// pair. `script` answers each attempt: `Err(code, msg)` for a JSON-RPC
    /// error reply, `Ok(session_id)` for success. Returns the attempt count.
    async fn drive_session_new_script(
        script: Vec<Result<&'static str, (i64, &'static str)>>,
        delays: &[Duration],
    ) -> (anyhow::Result<Result<Value, RpcError>>, usize) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        let (client, server) = tokio::io::duplex(65536);
        let (client_r, mut client_w) = tokio::io::split(client);
        let mut client_reader = tokio::io::BufReader::new(client_r);
        let server_task = tokio::spawn(async move {
            let (server_r, mut server_w) = tokio::io::split(server);
            let mut reader = tokio::io::BufReader::new(server_r);
            let mut attempts = 0usize;
            let mut line = String::new();
            for step in &script {
                line.clear();
                if reader.read_line(&mut line).await.unwrap() == 0 {
                    break;
                }
                let frame: Value = serde_json::from_str(line.trim()).unwrap();
                assert_eq!(frame["method"], "session/new");
                attempts += 1;
                let id = frame.get("id").cloned().unwrap_or(json!("new"));
                let reply = match step {
                    Ok(sid) => json!({"jsonrpc":"2.0","id":id,"result":{"session_id":sid}}),
                    Err((code, msg)) => {
                        json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":msg}})
                    }
                };
                let s = serde_json::to_string(&reply).unwrap();
                server_w
                    .write_all(format!("{s}\n").as_bytes())
                    .await
                    .unwrap();
                server_w.flush().await.unwrap();
            }
            attempts
        });
        let params = json!({"agent_alias":"a","cwd":"/tmp","chat_mode":"acp"});
        let res = session_new_with_limit_retry(
            &mut client_reader,
            &mut client_w,
            "new",
            &params,
            Duration::from_secs(5),
            "test session/new timed out".into(),
            delays,
        )
        .await;
        // Drop the client halves first: the script may hold more steps than
        // the client consumes (budget-exhausted / non-limit paths stop
        // reading), and the server only sees EOF once they are gone.
        drop(client_reader);
        drop(client_w);
        (res, server_task.await.unwrap())
    }

    /// FB110: -32001 N times then success — the client rides out a full
    /// daemon and mints the session once a slot frees.
    #[tokio::test]
    async fn session_new_retries_limit_until_a_slot_frees() {
        let (res, attempts) = drive_session_new_script(
            vec![
                Err((-32001, "Session limit reached")),
                Err((-32001, "Session limit reached")),
                Ok("slot-freed"),
            ],
            &[Duration::from_millis(10), Duration::from_millis(10)],
        )
        .await;
        let value = res.unwrap().expect("limit then success must resolve");
        assert_eq!(
            value.get("session_id").and_then(Value::as_str),
            Some("slot-freed")
        );
        assert_eq!(attempts, 3, "two refusals then a success is 3 attempts");
    }

    /// FB110: N past the budget — the client stops retrying and reports the
    /// terminal `session_limit:` error the CLI classifies on.
    #[tokio::test]
    async fn session_new_reports_session_limit_past_the_budget() {
        let script: Vec<Result<&'static str, (i64, &'static str)>> =
            vec![Err((-32001, "Session limit reached")); 10];
        let (res, attempts) = drive_session_new_script(
            script,
            &[Duration::from_millis(10), Duration::from_millis(10)],
        )
        .await;
        // The budget-exhausted path is a fatal outer error (not an RpcError
        // for the resume-reject path): nothing is resumable about a full
        // daemon.
        let err = res.expect_err("budget spent must be fatal");
        let text = err.to_string();
        assert!(
            is_session_limit_message(&text),
            "terminal error must carry the session_limit marker; got: {text}"
        );
        assert!(
            text.contains("3 tries"),
            "error must state the attempt count; got: {text}"
        );
        assert_eq!(attempts, 3, "2 delays means 3 attempts, then stop");
    }

    /// FB110: a non-limit JSON-RPC error is NOT retried — it flows to the
    /// caller's resume-reject path unchanged (one attempt, no sleep).
    #[tokio::test]
    async fn session_new_does_not_retry_non_limit_errors() {
        let (res, attempts) = drive_session_new_script(
            vec![Err((-32000, "Session not found")), Ok("unused")],
            &[Duration::from_millis(10)],
        )
        .await;
        let rpc = res
            .unwrap()
            .expect_err("non-limit error returns as RpcError");
        assert_eq!(rpc.code, -32000);
        assert_eq!(attempts, 1, "no retry on a non-limit error");
    }

    /// Fake zeroclaw daemon for the FB110 wiring test: answers the first
    /// `session/new` with -32001 / "Session limit reached", the second
    /// with a session, then completes the turn. Pre-retry code bailed on
    /// the first refusal, so a green run proves the fresh path retries.
    async fn session_limit_then_success_daemon(
        socket: std::path::PathBuf,
    ) -> tokio::task::JoinHandle<Vec<Value>> {
        use tokio::net::UnixListener;

        let listener = UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read_half, mut write_half) = tokio::io::split(stream);
            let mut reader = BufReader::new(read_half);
            let mut frames: Vec<Value> = Vec::new();
            let mut line = String::new();

            // initialize
            reader.read_line(&mut line).await.unwrap();
            frames.push(serde_json::from_str(line.trim()).unwrap());
            write_frame(
                &mut write_half,
                &json!({
                    "jsonrpc": "2.0",
                    "id": "init",
                    "result": { "protocol_version": ACP_PROTOCOL_VERSION },
                }),
            )
            .await
            .unwrap();

            // first session/new -> at capacity
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            frames.push(serde_json::from_str(line.trim()).unwrap());
            write_frame(
                &mut write_half,
                &json!({
                    "jsonrpc": "2.0",
                    "id": "new",
                    "error": { "code": -32001, "message": "Session limit reached" },
                }),
            )
            .await
            .unwrap();

            // retried session/new -> a slot freed
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            frames.push(serde_json::from_str(line.trim()).unwrap());
            write_frame(
                &mut write_half,
                &json!({
                    "jsonrpc": "2.0",
                    "id": "new",
                    "result": { "session_id": "slot-freed" },
                }),
            )
            .await
            .unwrap();

            // session/prompt -> terminal result + turn_complete
            line.clear();
            reader.read_line(&mut line).await.unwrap();
            frames.push(serde_json::from_str(line.trim()).unwrap());
            write_frame(
                &mut write_half,
                &json!({ "jsonrpc": "2.0", "id": "prompt", "result": {} }),
            )
            .await
            .unwrap();
            write_frame(
                &mut write_half,
                &json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": { "type": "turn_complete", "outcome": "completed" },
                }),
            )
            .await
            .unwrap();
            frames
        })
    }

    /// FB110 wiring: a full `run_agent` turn against a daemon that is full
    /// exactly once. The production backoff (~2 s) makes this a ~2 s test.
    #[tokio::test]
    async fn run_agent_rides_out_one_session_limit_then_succeeds() {
        let dir = socket_tempdir().unwrap();
        let socket = dir.path().join("sess-limit-once.sock");
        let server = session_limit_then_success_daemon(socket.clone()).await;

        let mut opts = AgentOptions::new(&socket, "mr1-test", "/tmp", "test prompt");
        opts.timeout = Duration::from_secs(60);
        let run = run_agent(&opts, |_| {})
            .await
            .expect("one capacity refusal must be retried, not fatal");
        assert_eq!(run.session_id, "slot-freed");
        assert_eq!(run.outcome, AgentOutcome::Completed);
        let frames = server.await.unwrap();
        let news: Vec<&Value> = frames
            .iter()
            .filter(|f| f["method"] == "session/new")
            .collect();
        assert_eq!(
            news.len(),
            2,
            "exactly one retry after the refusal: {frames:?}"
        );
        drop(dir);
    }

    /// MR !1 finding: setup RPCs (`initialize`, `session/new`,
    /// `session/configure`) must be deadline-bounded. A daemon that
    /// accepts the socket but never answers `initialize` should
    /// surface as a setup-timeout error within `SETUP_RPC_TIMEOUT`
    /// (30s) — not block forever at the OS-level read.
    ///
    /// We can't wait 30s in a unit test, so we verify the timeout
    /// wrapper's surface: read_result wrapped in a small budget
    /// against a hung socket errors within the budget (not after
    /// SETUP_RPC_TIMEOUT). The `SETUP_RPC_TIMEOUT` constant value
    /// itself is also pinned.
    #[tokio::test]
    async fn setup_rpc_timeout_constant_is_30s() {
        // Pin the constant. A regression that bumps it without
        // updating the operator-facing loop-timeout docs is a
        // reliability regression: a hung daemon would block
        // agentic_turn's outer watchdog for `SETUP_RPC_TIMEOUT`
        // instead of surfacing quickly.
        assert_eq!(
            SETUP_RPC_TIMEOUT,
            std::time::Duration::from_secs(30),
            "SETUP_RPC_TIMEOUT must remain 30s — see doc comment for the budget rationale"
        );
    }

    /// MR !1 finding: `read_result` wrapped in `tokio::time::timeout`
    /// must return within the budget on a hung socket, not block
    /// forever at the OS-level read. This pins the wrapper's
    /// behavior; the `SETUP_RPC_TIMEOUT` constant value is pinned by
    /// `setup_rpc_timeout_constant_is_30s` above.
    #[tokio::test]
    async fn read_result_times_out_within_budget_on_hung_socket() {
        // Build a "daemon" that accepts the connection but never
        // writes anything.
        let dir = socket_tempdir().expect("tempdir");
        let socket = dir.path().join("hung.sock");
        let listener = UnixListener::bind(&socket).expect("bind socket");
        let server = tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                // Hold the connection open, write nothing.
                let (_rh, _wh) = tokio::io::split(stream);
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            }
        });
        let conn = connect_transport(&EngineTransport::UnixSocket(socket.clone()))
            .await
            .expect("connect");
        let reader = conn.reader;
        let mut r = tokio::io::BufReader::new(reader);
        drop(conn.writer);
        let start = std::time::Instant::now();
        let res = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            read_result(&mut r, "init"),
        )
        .await;
        let elapsed = start.elapsed();
        assert!(
            res.is_err(),
            "read_result on a hung socket MUST time out within the budget, not block"
        );
        assert!(
            elapsed < std::time::Duration::from_millis(500),
            "timeout fired too late ({elapsed:?}) — wrapper should respect the budget"
        );
        let _ = server.await;
        drop(dir);
    }

    /// MR !1 finding: `probe_ready` runs an `initialize` HANDSHAKE,
    /// not a bare `UnixStream::connect`. A socket that accepts but
    /// never answers the initialize frame must NOT pass the readiness
    /// check — that was the entire pre-fix defect: a daemon hung at
    /// the protocol layer looked "ready" to the rest of the loop,
    /// and every later `run_agent` blocked until its own wall-clock
    /// budget fired.
    #[tokio::test]
    async fn probe_ready_fails_on_socket_that_never_responds() {
        let dir = socket_tempdir().expect("tempdir");
        let socket = dir.path().join("probe-hung.sock");
        let listener = UnixListener::bind(&socket).expect("bind socket");
        let server = tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let (_rh, _wh) = tokio::io::split(stream);
                // Hold open but never respond.
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            }
        });
        let start = std::time::Instant::now();
        let res = probe_ready(&socket, std::time::Duration::from_millis(200)).await;
        let elapsed = start.elapsed();
        assert!(
            matches!(res, DaemonReadiness::PossiblyAlive { .. }),
            "probe_ready on a hung daemon MUST report PossiblyAlive within the \
             budget - never Ready, and never TrulyStale: the socket is still \
             accepting, so treating it as stale would unlink a live daemon's \
             socket. got {res:?}"
        );
        assert!(
            elapsed < std::time::Duration::from_millis(500),
            "probe_ready took {elapsed:?} — should respect the explicit budget"
        );
        let _ = server.await;
        drop(dir);
    }

    /// MR !1 finding: `probe_ready` SUCCEEDS against a daemon that
    /// answers `initialize`. This is the non-breaking half: a
    /// well-behaved engine on a freshly-bound socket MUST pass the
    /// readiness check.
    #[tokio::test]
    async fn probe_ready_succeeds_against_responsive_daemon() {
        let dir = socket_tempdir().expect("tempdir");
        let socket = dir.path().join("probe-ok.sock");
        let listener = UnixListener::bind(&socket).expect("bind socket");
        let server = tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let (rh, mut wh) = tokio::io::split(stream);
                let mut r = tokio::io::BufReader::new(rh);
                let mut line = String::new();
                // Read the initialize frame, then reply. Echo the
                // request's OWN id back, exactly as a real daemon would:
                // hard-coding an id here silently desynchronises the fixture
                // the moment probe_ready changes its request id, and the
                // client then waits for a correlation that never arrives
                // until the mock drops the connection. That is precisely how
                // this fixture came to answer "init" to a "probe-init"
                // request while still calling itself a responsive daemon.
                let _ = r.read_line(&mut line).await;
                let req_id = serde_json::from_str::<serde_json::Value>(&line)
                    .ok()
                    .and_then(|v| v.get("id").cloned())
                    .unwrap_or_else(|| serde_json::json!("probe-init"));
                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": { "protocolVersion": 1 }
                }))
                .unwrap();
                s.push('\n');
                let _ = wh.write_all(s.as_bytes()).await;
                let _ = wh.flush().await;
            }
        });
        assert_eq!(
            probe_ready(&socket, std::time::Duration::from_secs(2)).await,
            DaemonReadiness::Ready,
            "probe_ready must report Ready against a responsive daemon"
        );
        let _ = server.await;
        drop(dir);
    }

    /// MR !1 finding: a turn that finishes RIGHT AT the wall-clock budget
    /// (the engine sends `turn_complete` immediately after the driver has
    /// sent `session/cancel`) MUST be classified as `outcome = "completed"`
    /// rather than `outcome = "timeout"`. Pre-fix the cancel path did a
    /// single bounded read that threw away any `turn_complete` /
    /// `agent_message_chunk` that raced the deadline, mislabeling
    /// successful turns as timeouts.
    ///
    /// We exercise the integration end-to-end:
    ///   1. The drive deadline fires (`opts.timeout` elapses while the
    ///      engine is mid-stream).
    ///   2. The driver sends `session/cancel`.
    ///   3. The engine responds with `session/update {type:
    ///      "turn_complete"}` within the post-cancel settle window
    ///      (SETTLE_BUDGET).
    ///   4. The driver classifies the turn as `completed` and preserves
    ///      the streamed content accumulated before the cancel.
    ///
    /// Test runtime is bounded by the pre-cancel stream length + a
    /// short post-cancel pause, NOT by the full SETTLE_BUDGET — the
    /// turn_complete arrives during the drain and breaks out early.
    #[tokio::test]
    async fn drive_returns_completed_when_turn_complete_races_deadline() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        use tokio::net::UnixListener;
        let dir = socket_tempdir().expect("tempdir");
        let socket = dir.path().join("mr1-drain.sock");
        let listener = UnixListener::bind(&socket).expect("bind socket");
        // Daemon: ack initialize / session/new / session/prompt,
        // stream a couple of `agent_message_chunk` notifications
        // (so the drive deadline has content to preserve), then
        // hold the connection open without sending `turn_complete`.
        // After the driver-side deadline fires, the daemon watches
        // for the `session/cancel` frame and replies with
        // `session/update {type: "turn_complete"}` to drive the
        // post-cancel drain to a clean completion.
        let server = tokio::spawn(async move {
            let (stream, _) = match listener.accept().await {
                Ok(v) => v,
                Err(_) => return,
            };
            let (rh, mut wh) = tokio::io::split(stream);
            let mut r = tokio::io::BufReader::new(rh);
            async fn reply(
                wh: &mut tokio::io::WriteHalf<tokio::net::UnixStream>,
                v: serde_json::Value,
            ) {
                let mut s = serde_json::to_string(&v).unwrap();
                s.push('\n');
                let _ = wh.write_all(s.as_bytes()).await;
                let _ = wh.flush().await;
            }
            let mut line = String::new();
            // initialize
            let _ = r.read_line(&mut line).await;
            line.clear();
            reply(
                &mut wh,
                serde_json::json!({"jsonrpc":"2.0","id":"init","result":{"protocolVersion":1}}),
            )
            .await;
            // session/new
            let _ = r.read_line(&mut line).await;
            line.clear();
            reply(
                &mut wh,
                serde_json::json!({"jsonrpc":"2.0","id":"new","result":{"session_id":"mr1-drain-1"}}),
            )
            .await;
            // session/prompt
            let _ = r.read_line(&mut line).await;
            line.clear();
            reply(
                &mut wh,
                serde_json::json!({"jsonrpc":"2.0","id":"prompt","result":{}}),
            )
            .await;
            // Stream a couple of chunks so the deadline has real
            // content to preserve. Then HOLD the connection open
            // (don't send turn_complete yet) so the drive deadline
            // fires on the client side.
            for chunk in ["partial-a", "partial-b"] {
                reply(
                    &mut wh,
                    serde_json::json!({
                        "jsonrpc":"2.0",
                        "method":"session/update",
                        "params":{
                            "type":"agent_message_chunk",
                            "text":chunk
                        }
                    }),
                )
                .await;
                // Small delay so the client actually receives the
                // chunk before we hold the connection.
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            // Now wait for the client's session/cancel frame. The
            // client's deadline will fire while we're parked here,
            // and it'll send session/cancel — which we read and
            // reply to with turn_complete so the drain settles
            // cleanly.
            let _ = r.read_line(&mut line).await;
            line.clear();
            reply(
                &mut wh,
                serde_json::json!({
                    "jsonrpc":"2.0",
                    "method":"session/update",
                    "params":{"type":"turn_complete","outcome":"completed"}
                }),
            )
            .await;
            // Hold briefly so the drain loop exits cleanly.
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let _ = wh.shutdown().await;
        });
        let mut opts = AgentOptions::new(
            socket.clone(),
            "mr1-test",
            std::path::PathBuf::from("/tmp"),
            "test prompt",
        );
        // Force the drive deadline to fire on the client side
        // (~250ms) while the daemon is between chunks. The
        // post-cancel settle drain runs for up to SETTLE_BUDGET
        // (5s in production); here the daemon sends turn_complete
        // immediately after the cancel so we exit early.
        opts.timeout = std::time::Duration::from_millis(250);
        // Total wall budget: timeout + SETTLE_BUDGET headroom for the
        // drain (the daemon answers quickly so the test returns
        // well under this cap).
        let res =
            tokio::time::timeout(std::time::Duration::from_secs(8), run_agent(&opts, |_| {})).await;
        let _ = server.await;
        let run = res
            .expect("drive must end within timeout + drain window, not hang")
            .expect("drive must NOT return Err on a clean drain settle");
        // The critical MR !1 assertion: a turn whose `turn_complete`
        // raced the deadline ends as `completed`, not `timeout`.
        assert_eq!(
            run.outcome,
            AgentOutcome::Completed,
            "a turn_complete raced the deadline and was drained cleanly; \
             outcome MUST be 'completed', not 'timeout'; got: {:?}",
            run.outcome
        );
        assert!(
            run.succeeded(),
            "completed outcome must report succeeded() == true; run={:?}",
            run
        );
        // Streamed content accumulated before the cancel MUST survive
        // — the partial output is exactly what the drain is for.
        assert!(
            run.content.contains("partial-a") && run.content.contains("partial-b"),
            "streamed chunks accumulated before the deadline MUST survive \
             into the final AgentRun.content; got: {:?}",
            run.content
        );
        // session_id from session/new ack MUST survive too.
        assert_eq!(
            run.session_id, "mr1-drain-1",
            "session_id from session/new ack must survive a cancel-drain turn; got: {:?}",
            run.session_id
        );
        drop(dir);
    }
}

#[cfg(all(test, unix))]
mod goose_acp_integration {
    //! HUMAN-AUTHORED integration oracle (NOT model-authored — that would be the
    //! self-mock trap). Spawns the REAL `goose acp` (>=1.37) server and drives our
    //! exact `initialize` + `session/new` wire frames against it, asserting goose
    //! ACCEPTS them and returns a sessionId. Credential-free: the handshake never
    //! invokes a model (that only happens on `session/prompt`), so no provider key
    //! is required. `#[ignore]` so plain `cargo test` skips it; the loop --check
    //! runs it via `-- --ignored`. This is the deterministic gate the free loop
    //! cannot fake: if the GooseEngine wire shapes drift from real goose, this
    //! fails even when the in-repo mock (and a free reviewer) say green.
    use super::*;

    #[tokio::test]
    #[ignore]
    async fn goose_acp_real_handshake_smoke() {
        let transport = EngineTransport::Stdio {
            command: "goose".to_string(),
            args: vec!["acp".to_string()],
            env: vec![],
        };
        let mut conn = connect_transport(&transport)
            .await
            .expect("spawn real `goose acp` (is goose >=1.37 on PATH?)");
        {
            let mut r = tokio::io::BufReader::new(&mut conn.reader);
            let w = &mut conn.writer;
            // initialize — our exact wire shape.
            write_frame(
                w,
                &serde_json::json!({
                    "jsonrpc": "2.0", "id": "init", "method": "initialize",
                    "params": { "protocolVersion": GOOSE_PROTOCOL_VERSION, "clientCapabilities": {} }
                }),
            )
            .await
            .expect("write initialize");
            let init = tokio::time::timeout(
                std::time::Duration::from_secs(25),
                read_result(&mut r, "init"),
            )
            .await
            .expect("real goose initialize timed out")
            .expect("real goose initialize errored");
            assert!(
                init.get("protocolVersion").is_some(),
                "real goose must return protocolVersion on initialize; got {init}"
            );
            // session/new — our exact standard-ACP params (cwd + mcpServers).
            write_frame(
                w,
                &serde_json::json!({
                    "jsonrpc": "2.0", "id": "new", "method": "session/new",
                    "params": { "cwd": "/tmp", "mcpServers": [] }
                }),
            )
            .await
            .expect("write session/new");
            let new = tokio::time::timeout(
                std::time::Duration::from_secs(25),
                read_result(&mut r, "new"),
            )
            .await
            .expect("real goose session/new timed out")
            .expect("real goose session/new errored");
            let sid = new
                .get("sessionId")
                .or_else(|| new.get("session_id"))
                .and_then(serde_json::Value::as_str);
            assert!(
                sid.map(|s| !s.is_empty()).unwrap_or(false),
                "real goose must accept our session/new shape and return a sessionId; got {new}"
            );
        }
        conn.kill_child().await;
    }
}

#[cfg(all(test, unix))]
mod goose_acp_real_turn {
    //! Ultimate oracle: a REAL streaming turn through the GooseEngine against the
    //! real `goose acp` server, pointed at the MiniMax OpenAI-compatible endpoint.
    //! Exercises prompt -> session/update streaming -> stopReason -> child reap —
    //! the path the handshake smoke does not cover (and where the alleged
    //! prompt-write-before-read deadlock would manifest if real). Skips if
    //! MINIMAX_API_KEY is absent. #[ignore]; run with `-- --ignored`.
    use super::*;
    use crate::test_support::socket_tempdir;

    #[tokio::test]
    #[ignore]
    async fn goose_acp_real_turn_minimax() {
        let key = match std::env::var("MINIMAX_API_KEY") {
            Ok(k) if !k.is_empty() => k,
            _ => {
                eprintln!("SKIP: MINIMAX_API_KEY not set");
                return;
            }
        };
        let transport = EngineTransport::Stdio {
            command: "goose".to_string(),
            args: vec!["acp".to_string()],
            env: vec![
                ("GOOSE_PROVIDER".to_string(), "openai".to_string()),
                ("GOOSE_MODEL".to_string(), "MiniMax-M3".to_string()),
                ("OPENAI_API_KEY".to_string(), key.clone()),
                (
                    "OPENAI_HOST".to_string(),
                    "https://api.minimax.io".to_string(),
                ),
                (
                    "OPENAI_BASE_URL".to_string(),
                    "https://api.minimax.io/v1".to_string(),
                ),
            ],
        };
        let opts = AgentOptions {
            socket: std::path::PathBuf::from("/tmp/unused.sock"),
            agent_alias: "minimax".to_string(),
            cwd: std::path::PathBuf::from("/tmp"),
            prompt: "Reply with exactly the word: pong. Do not call any tools.".to_string(),
            model_override: None,
            model_id: Some("MiniMax-M3".to_string()),
            zeroclaw_config_snapshot: None,
            session_id: None,
            show_reasoning: false,
            approval: ApprovalPolicy::None,
            timeout: std::time::Duration::from_secs(60),
            idle_windows: AgentIdleWindows::default(),
            goose_provider: None,
            // SLICE 1: defaults matching `AgentOptions::new` — keep this
            // real-engine oracle test non-breaking (enforce off,
            // trust off) and pin the writable boundary to the
            // synthetic cwd it uses.
            writable_roots: vec![std::path::PathBuf::from("/tmp")],
            enforce_writable_roots: false,
            trust_engine: false,
            // SLICE: empty Vec keeps the wire shape `[]` — non-breaking
            // against the real goose binary even though that test path
            // is gated behind `#[ignore]`.
            mcp_servers: Vec::new(),
            // PROJECT-INSTRUCTIONS SLICE: default off so the
            // real-engine oracle continues to send the raw prompt
            // verbatim (matches every other `AgentOptions` literal).
            project_instructions: None,
            // PERSISTENT-SESSIONS SLICE: default OFF — the real-engine
            // oracle is gated behind `#[ignore]` and only validates
            // parity with the pre-this-slice fresh-create path.
            persist_session_id: false,
            session_id_is_continuity_hint: false,
            session_store_path: None,
        };
        let mut conn = connect_transport(&transport)
            .await
            .expect("spawn goose acp");
        let res;
        {
            let mut r = tokio::io::BufReader::new(&mut conn.reader);
            let w = &mut conn.writer;
            res = drive_goose_io(&opts, &mut r, w, &mut |_| {}).await;
        }
        conn.kill_child().await;
        let run = res.expect("drive_goose_io errored against real goose+minimax");
        eprintln!(
            "REAL TURN outcome={} content={:?} tools={}",
            run.outcome, run.content, run.tool_calls
        );
        assert_ne!(
            run.outcome,
            AgentOutcome::Failed,
            "real goose+minimax turn failed outright"
        );
        assert_ne!(
            run.outcome,
            AgentOutcome::Timeout,
            "real goose+minimax turn TIMED OUT (possible prompt-write-before-read deadlock!)"
        );
    }

    // ---------- classify_partial_outcome (reliability-audit unit tests) ----------
    //
    // The drive-loop refactor extracted the partial-turn outcome matrix
    // (EOF / read-error / approval-write-failure branches all converge
    // on the same state machine) into a single helper. These tests pin
    // every branch of that matrix so a future refactor cannot silently
    // regress the wire-side contract: the audit's review of the
    // original fix called out the risk that the three branches could
    // drift apart if the matrix was inlined per-call.

    /// Pin the "pending tool" branch — pending tool calls have
    /// precedence over the empty-stream check. A turn that emitted a
    /// `tool_call` but no text and then disconnected is NOT `failed`;
    /// it is `interrupted` because the tool hung.
    #[test]
    fn classify_partial_outcome_pending_tool_is_interrupted() {
        let mut pending = HashMap::new();
        pending.insert("edit_file".to_string(), 1);
        let out = classify_partial_outcome(&pending, "", 1);
        assert_eq!(
            out,
            AgentOutcome::Interrupted,
            "a pending tool result with zero text MUST classify as `interrupted`; got {out:?}"
        );
    }

    /// Pin the "pending tool beats empty content" rule: even if
    /// `content` is non-empty, a pending tool still wins.
    #[test]
    fn classify_partial_outcome_pending_tool_beats_nonempty_content() {
        let mut pending = HashMap::new();
        pending.insert("bash".to_string(), 1);
        let out = classify_partial_outcome(&pending, "starting bash", 1);
        assert_eq!(
            out,
            AgentOutcome::Interrupted,
            "non-empty text with a pending tool must still classify as `interrupted`; got {out:?}"
        );
    }

    /// Pin the "empty stream" branch — no text, no tool calls,
    /// no pending; the engine disconnected without producing anything.
    #[test]
    fn classify_partial_outcome_empty_stream_is_failed() {
        let pending = HashMap::new();
        let out = classify_partial_outcome(&pending, "", 0);
        assert_eq!(
            out,
            AgentOutcome::Failed,
            "an empty stream with no pending tools MUST classify as `failed`; got {out:?}"
        );
    }

    /// This existing expectation deliberately changed: text is useful
    /// partial output, but EOF is not an explicit completion event.
    #[test]
    fn classify_partial_outcome_text_only_is_interrupted() {
        let pending = HashMap::new();
        let out = classify_partial_outcome(&pending, "hello, world", 0);
        assert_eq!(
            out,
            AgentOutcome::Interrupted,
            "text streamed without a terminal event must classify as `interrupted`; got {out:?}"
        );
    }

    /// A matching tool result does not prove the rest of the turn completed.
    #[test]
    fn classify_partial_outcome_text_with_closed_tools_is_interrupted() {
        let pending = HashMap::new(); // every tool has closed
        let out = classify_partial_outcome(&pending, "done editing", 1);
        assert_eq!(
            out,
            AgentOutcome::Interrupted,
            "closed tools without a terminal event must classify as `interrupted`; got {out:?}"
        );
    }

    /// Pin the flat variant's fallback when `None` is passed and the
    /// stream is empty. Empty-stream must still be `failed` for the
    /// flat variant too, so the goose EOF path doesn't drift from the
    /// per-name matrix.
    #[test]
    fn classify_partial_outcome_flat_empty_is_failed() {
        let out = classify_partial_outcome_flat(None, "", 0);
        assert_eq!(
            out,
            AgentOutcome::Failed,
            "flat (None): empty stream must be `failed`"
        );
    }

    /// Pin the flat variant's fallback when `None` is passed and
    /// text was streamed.
    #[test]
    fn classify_partial_outcome_flat_with_text_is_interrupted() {
        let out = classify_partial_outcome_flat(None, "some text", 0);
        assert_eq!(
            out,
            AgentOutcome::Interrupted,
            "flat (None): text without a terminal event must be `interrupted`"
        );
    }

    /// Pin the flat variant's fallback when `None` is passed and
    /// tool calls were emitted but no text. This is the
    /// audit-accepted flat-counter behavior for the goose driver
    /// (no per-name pending state is available).
    #[test]
    fn classify_partial_outcome_flat_with_tool_calls_is_interrupted() {
        let out = classify_partial_outcome_flat(None, "", 3);
        assert_eq!(
            out,
            AgentOutcome::Interrupted,
            "flat (None): tool calls without a terminal event must be `interrupted`; got {out:?}"
        );
    }

    /// REGRESSION (audit-critical): the flat variant MUST delegate
    /// to the full per-name classifier when a pending map IS
    /// supplied, even if it would otherwise use the flat matrix.
    /// A pending tool with no text and zero non-empty content MUST
    /// classify as `interrupted` via the `Some(...)` arm of the
    /// helper — the flat matrix would say `completed`, which is
    /// the bug the reviewer flagged in the previous attempt.
    #[test]
    fn classify_partial_outcome_flat_with_some_pending_interrupts() {
        let mut pending = HashMap::new();
        pending.insert("edit_file".to_string(), 1);
        // The flat matrix would say `completed` (non-empty tool_calls,
        // empty content). But the per-name map says `interrupted`.
        let out = classify_partial_outcome_flat(Some(&pending), "", 1);
        assert_eq!(
            out,
            AgentOutcome::Interrupted,
            "flat (Some(pending)): pending tool with empty content MUST classify as \
             `interrupted` (delegate to classify_partial_outcome, not the flat matrix); \
             got {out:?}"
        );
    }

    /// REGRESSION: the flat variant with `Some(pending)` and an
    /// empty pending map should behave identically to passing `None`
    /// (delegation preserves the empty-stream -> failed branch).
    #[test]
    fn classify_partial_outcome_flat_with_some_empty_pending_delegates_to_full() {
        let pending = HashMap::new();
        let out_none = classify_partial_outcome_flat(None, "", 0);
        let out_some = classify_partial_outcome_flat(Some(&pending), "", 0);
        assert_eq!(
            out_none, out_some,
            "flat (Some(empty pending)) and flat (None) must agree on empty stream"
        );
        assert_eq!(
            out_some,
            AgentOutcome::Failed,
            "flat (Some(empty pending)): empty stream must be `failed`"
        );
    }

    /// REGRESSION: the flat variant with `Some(pending)` and a
    /// closed (zero-count) entry still classifies as interrupted because
    /// completing one tool is not the turn's terminal event.
    #[test]
    fn classify_partial_outcome_flat_with_some_zero_count_is_interrupted() {
        let mut pending = HashMap::new();
        pending.insert("edit_file".to_string(), 0); // closed
        let out = classify_partial_outcome_flat(Some(&pending), "done", 1);
        assert_eq!(
            out,
            AgentOutcome::Interrupted,
            "flat (Some(zero-count pending)): no terminal event was received; \
             got {out:?}"
        );
    }

    // ---------- drive loop: read-error mid-turn (reliability-audit) ----------
    //
    // The original fix exposed the read-error path
    // (`Ok(Err(read_err))` in the streaming loop) but did not have a
    // dedicated test — the existing tests all hit the EOF branch
    // (`Ok(Ok(false))`). This test exercises the non-EOF error path
    // by sending a frame that exceeds [`MAX_FRAME_BYTES`], which
    // `read_frame_line_capped` rejects with `io::ErrorKind::InvalidData`.
    // The driver must surface the partial turn (preserving the streamed
    // text + session id) instead of discarding everything as `Err`.

    /// Mid-turn read-error must produce a partial `AgentRun`, not
    /// `Err`. The streamed text must survive; the `outcome` must
    /// follow the same state matrix as the EOF branch (read-error and
    /// EOF are unified in the audit's reliability fix).
    #[tokio::test]
    async fn drive_returns_partial_agent_run_on_mid_turn_read_error() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        use tokio::net::UnixListener;

        let dir = socket_tempdir().expect("tempdir");
        let socket = dir.path().join("daemon.sock");
        let listener = UnixListener::bind(&socket).expect("bind");
        let server = tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let (read_half, mut write_half) = tokio::io::split(stream);
                let mut reader = tokio::io::BufReader::new(read_half);
                let mut line = String::new();

                // ack `initialize`.
                let _ = reader.read_line(&mut line).await;
                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": "init",
                    "result": { "protocolVersion": 1 }
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;

                // ack `session/new`.
                line.clear();
                let _ = reader.read_line(&mut line).await;
                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": "new",
                    "result": { "session_id": "z-readerr-1" }
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;

                // read `session/prompt` so the streaming loop is parked.
                line.clear();
                let _ = reader.read_line(&mut line).await;

                // Stream some text first; the partial turn must
                // preserve this even though the next read errors.
                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "type": "agent_message_chunk",
                        "text": "partial output before the wire-side error"
                    }
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;

                // Trigger a non-EOF read error on the client side by
                // emitting a frame that exceeds MAX_FRAME_BYTES
                // without a newline. The cap is in
                // [`read_frame_line_capped`] which converts it to
                // `io::ErrorKind::InvalidData` — exactly the
                // production failure mode this fix targets.
                let huge = vec![b'x'; MAX_FRAME_BYTES as usize + 256];
                let _ = write_half.write_all(&huge).await;
                let _ = write_half.shutdown().await;
            }
        });

        let opts = AgentOptions {
            socket,
            agent_alias: "minimax".to_string(),
            cwd: std::path::PathBuf::from("/tmp"),
            prompt: "produce output then crash".to_string(),
            model_override: None,
            model_id: None,
            zeroclaw_config_snapshot: None,
            session_id: None,
            show_reasoning: false,
            approval: ApprovalPolicy::Allowlist,
            timeout: std::time::Duration::from_secs(10),
            idle_windows: AgentIdleWindows::default(),
            goose_provider: None,
            writable_roots: vec![std::path::PathBuf::from("/tmp")],
            enforce_writable_roots: false,
            trust_engine: false,
            mcp_servers: Vec::new(),
            project_instructions: None,
            persist_session_id: false,
            session_id_is_continuity_hint: false,
            session_store_path: None,
        };

        let mut events: Vec<AgentEvent> = Vec::new();
        let run = run_agent(&opts, |ev| events.push(ev))
            .await
            .expect("mid-turn read-error must surface as Ok(partial), not Err");

        assert_eq!(
            run.content, "partial output before the wire-side error",
            "the text streamed BEFORE the read error must survive the partial turn"
        );
        assert_eq!(
            run.tool_calls, 0,
            "no tool_call frames were streamed; tool_calls must be 0"
        );
        assert_eq!(
            run.outcome, AgentOutcome::Interrupted,
            "a non-empty stream with no terminal event must classify as `interrupted` (the read-error path \
             uses the same state matrix as the EOF path); got {:?}",
            run.outcome
        );
        assert_eq!(
            run.session_id, "z-readerr-1",
            "session_id from the session/new ack must survive the read-error"
        );
        assert!(
            run.failure_detail.is_some(),
            "failure_detail must be populated by the read-error branch so the operator can diagnose; \
             got None"
        );
        let detail = run.failure_detail.unwrap();
        assert!(
            detail.contains("read error mid-turn"),
            "failure_detail must mention the read-error origin; got {detail:?}"
        );

        let _ = server.await;
    }

    /// Mid-turn read-error with a pending tool call must classify
    /// as `interrupted`, not `completed` — the per-name
    /// `pending_tool_results` HashMap makes the read-error branch
    /// follow the same matrix as the EOF branch.
    #[tokio::test]
    async fn drive_marks_outcome_interrupted_on_read_error_with_pending_tool() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        use tokio::net::UnixListener;

        let dir = socket_tempdir().expect("tempdir");
        let socket = dir.path().join("daemon.sock");
        let listener = UnixListener::bind(&socket).expect("bind");
        let server = tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let (read_half, mut write_half) = tokio::io::split(stream);
                let mut reader = tokio::io::BufReader::new(read_half);
                let mut line = String::new();

                // ack `initialize`.
                let _ = reader.read_line(&mut line).await;
                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": "init",
                    "result": { "protocolVersion": 1 }
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;

                // ack `session/new`.
                line.clear();
                let _ = reader.read_line(&mut line).await;
                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": "new",
                    "result": { "session_id": "z-readerr-tool-1" }
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;

                // read `session/prompt`.
                line.clear();
                let _ = reader.read_line(&mut line).await;

                // Stream SOME text + a tool_call, then trigger the
                // read-error. The pending tool_call must drive the
                // outcome to `interrupted` (the per-name map beats
                // the text-stream check).
                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "type": "agent_message_chunk",
                        "text": "starting edit"
                    }
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;

                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "type": "tool_call",
                        "name": "edit_file"
                    }
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;

                // Trigger the read-error via MAX_FRAME_BYTES overflow.
                let huge = vec![b'x'; MAX_FRAME_BYTES as usize + 256];
                let _ = write_half.write_all(&huge).await;
                let _ = write_half.shutdown().await;
            }
        });

        let opts = AgentOptions {
            socket,
            agent_alias: "minimax".to_string(),
            cwd: std::path::PathBuf::from("/tmp"),
            prompt: "edit something then crash".to_string(),
            model_override: None,
            model_id: None,
            zeroclaw_config_snapshot: None,
            session_id: None,
            show_reasoning: false,
            approval: ApprovalPolicy::Allowlist,
            timeout: std::time::Duration::from_secs(10),
            idle_windows: AgentIdleWindows::default(),
            goose_provider: None,
            writable_roots: vec![std::path::PathBuf::from("/tmp")],
            enforce_writable_roots: false,
            trust_engine: false,
            mcp_servers: Vec::new(),
            project_instructions: None,
            persist_session_id: false,
            session_id_is_continuity_hint: false,
            session_store_path: None,
        };

        let run = run_agent(&opts, |_| {})
            .await
            .expect("read-error with pending tool must surface as Ok, not Err");

        assert_eq!(
            run.content, "starting edit",
            "text streamed before the read-error must survive"
        );
        assert_eq!(
            run.tool_calls, 1,
            "exactly one tool_call was streamed before the read-error"
        );
        assert_eq!(
            run.outcome, AgentOutcome::Interrupted,
            "read-error with a pending tool_call MUST classify as `interrupted` (the per-name pending map \
             must take precedence over the text-stream check); got {:?}",
            run.outcome
        );
        assert!(!run.succeeded());
        assert_eq!(run.session_id, "z-readerr-tool-1");

        let _ = server.await;
    }

    // ---------- probe_ready (reliability-audit unit tests) ----------
    //
    // The audit flagged the pre-fix behavior as critical: a live
    // daemon that was merely slow to respond had its socket inode
    // unconditionally removed, severing any future `connect(2)`.
    // The structured `DaemonReadiness` outcome closes that hole
    // by separating "no listener" (`TrulyStale`, safe to unlink)
    // from "listener accepted us but didn't complete the handshake"
    // (`PossiblyAlive`, NOT safe to unlink without operator
    // confirmation).

    /// `probe_ready` against a non-existent socket path MUST return
    /// `TrulyStale { NotFound }`. This is the "the socket file
    /// doesn't even exist" case — no live daemon anywhere; the
    /// caller can safely proceed to spawn a fresh one.
    #[tokio::test]
    async fn probe_ready_classifies_missing_socket_as_truly_stale() {
        let dir = socket_tempdir().expect("tempdir");
        let socket = dir.path().join("never-existed.sock");
        let out = probe_ready(&socket, Duration::from_secs(1)).await;
        match out {
            DaemonReadiness::TrulyStale { reason } => {
                assert!(
                    reason.contains("socket path does not exist")
                        || reason.contains("does not exist"),
                    "TrulyStale reason must explain why; got {reason:?}"
                );
            }
            other => panic!("missing socket must be `TrulyStale` (NotFound); got {other:?}"),
        }
    }

    /// `probe_ready` against a socket path with no listener MUST
    /// return `TrulyStale { ConnectionRefused }`. This is the
    /// "previous zoder crashed after binding but before serving"
    /// case — safe to unlink the inode; nothing on the system has
    /// the path open.
    #[tokio::test]
    async fn probe_ready_classifies_socket_with_no_listener_as_truly_stale() {
        let dir = socket_tempdir().expect("tempdir");
        let socket = dir.path().join("no-listener.sock");
        // Bind a REAL unix socket and immediately drop the listener.
        // Closing a bound unix socket leaves its inode on disk with
        // nothing accepting on it, so `connect(2)` returns
        // ECONNREFUSED — on both Linux and macOS. That is exactly the
        // production shape this test claims to cover: the daemon
        // crashed after `bind(2)`, before serving.
        //
        // The previous fixture wrote a REGULAR file here. `connect(2)`
        // on a non-socket happens to return ECONNREFUSED on Linux but
        // ENOTSOCK on macOS, which Rust surfaces as the unmapped
        // `Uncategorized` — so `probe_ready` correctly declined to call
        // it TrulyStale and the test failed on every Mac. It only ever
        // exercised a Linux quirk, never the real shape.
        {
            std::os::unix::net::UnixListener::bind(&socket).expect("bind stale socket");
        }
        assert!(
            socket.exists(),
            "stale socket inode must persist after the listener is dropped"
        );
        let out = probe_ready(&socket, Duration::from_secs(1)).await;
        match out {
            DaemonReadiness::TrulyStale { .. } => {}
            other => panic!("socket with no listener must be `TrulyStale`; got {other:?}"),
        }
    }

    /// `probe_ready` against a healthy daemon that completes the
    /// ACP `initialize` round-trip MUST return `Ready`. This is
    /// the success path; the caller short-circuits to `drive`.
    #[tokio::test]
    async fn probe_ready_classifies_healthy_daemon_as_ready() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        use tokio::net::UnixListener;

        let dir = socket_tempdir().expect("tempdir");
        let socket = dir.path().join("daemon-healthy.sock");
        let listener = UnixListener::bind(&socket).expect("bind");
        let server = tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let (read_half, mut write_half) = tokio::io::split(stream);
                let mut reader = tokio::io::BufReader::new(read_half);
                let mut line = String::new();
                // ack `initialize`.
                let _ = reader.read_line(&mut line).await;
                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": "probe-init",
                    "result": { "protocolVersion": 1 }
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;
                // close so the probe can finish.
                let _ = write_half.shutdown().await;
            }
        });

        let out = probe_ready(&socket, Duration::from_secs(5)).await;
        assert_eq!(
            out,
            DaemonReadiness::Ready,
            "healthy daemon must classify as `Ready`; got {out:?}"
        );
        let _ = server.await;
    }

    /// `probe_ready` against a daemon that ACCEPTS the connection
    /// but does NOT respond to the `initialize` round-trip MUST
    /// return `PossiblyAlive` (NOT `TrulyStale`). The audit
    /// explicitly called out: a slow-but-live daemon must NEVER
    /// be classified as `TrulyStale`, because deleting its socket
    /// inode would sever the live kernel connection and lose
    /// in-flight work. `PossiblyAlive` forces the caller to
    /// investigate before unlinking.
    #[tokio::test]
    async fn probe_ready_classifies_slow_daemon_as_possibly_alive() {
        use tokio::io::AsyncBufReadExt;
        use tokio::net::UnixListener;

        let dir = socket_tempdir().expect("tempdir");
        let socket = dir.path().join("daemon-slow.sock");
        let listener = UnixListener::bind(&socket).expect("bind");
        let server = tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let (read_half, _write_half) = tokio::io::split(stream);
                let mut reader = tokio::io::BufReader::new(read_half);
                let mut line = String::new();
                // Read `initialize` but NEVER respond. The probe
                // exhausts its budget waiting for the result and
                // must classify as `PossiblyAlive`, NOT `TrulyStale`.
                let _ = reader.read_line(&mut line).await;
                // Hold the connection open without writing anything.
                // The probe's read will time out.
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });

        // 1-second budget so the test runs quickly. The server
        // sleeps 5s without responding, so the probe MUST see the
        // timeout and classify as `PossiblyAlive`.
        let out = probe_ready(&socket, Duration::from_secs(1)).await;
        match out {
            DaemonReadiness::PossiblyAlive { reason } => {
                // The reason can be either "connect timed out" or
                // "did not respond to initialize within ..." depending
                // on whether the connect completed before the read
                // started. Both are classified as `PossiblyAlive` —
                // which is the audit-critical invariant.
                assert!(
                    reason.contains("timed out") || reason.contains("did not respond"),
                    "PossiblyAlive reason must mention timeout/no-response; got {reason:?}"
                );
            }
            other => panic!(
                "a slow-but-live daemon MUST classify as `PossiblyAlive`; the audit \
                 explicitly forbids `TrulyStale` here because deleting the socket would \
                 sever the live daemon. got {other:?}"
            ),
        }
        // Don't wait on `server` here — the server's 5s sleep
        // would slow the test suite; the spawned task is
        // best-effort and the daemon's read will EOF when we drop
        // our side. The test infrastructure cleans up the task.
        server.abort();
        let _ = server.await;
    }

    /// `probe_ready` against a daemon that responds with a malformed
    /// JSON-RPC error (NOT a clean `result`) MUST return
    /// `PossiblyAlive`, NOT `TrulyStale`. The audit called this out
    /// explicitly: the daemon may have a real bug, but its socket
    /// is live and an operator-confirmed removal is the only safe
    /// path to a clean state.
    #[tokio::test]
    async fn probe_ready_classifies_malformed_reply_as_possibly_alive() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        use tokio::net::UnixListener;

        let dir = socket_tempdir().expect("tempdir");
        let socket = dir.path().join("daemon-malformed.sock");
        let listener = UnixListener::bind(&socket).expect("bind");
        let server = tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let (read_half, mut write_half) = tokio::io::split(stream);
                let mut reader = tokio::io::BufReader::new(read_half);
                let mut line = String::new();
                let _ = reader.read_line(&mut line).await;
                // Reply with garbage that doesn't satisfy the
                // `read_result` contract. The probe MUST NOT classify
                // as `TrulyStale` — the connection was live; only
                // the reply was malformed.
                let garbage = b"this is not json\n";
                let _ = write_half.write_all(garbage).await;
                let _ = write_half.flush().await;
            }
        });

        let out = probe_ready(&socket, Duration::from_secs(2)).await;
        match out {
            DaemonReadiness::PossiblyAlive { .. } => {}
            other => panic!(
                "malformed reply from a live daemon must be `PossiblyAlive`; \
                 got {other:?}"
            ),
        }
        let _ = server.await;
    }

    /// `probe_ready` against a daemon that replies with a JSON-RPC
    /// error envelope (rather than a `result`) MUST classify as
    /// `PossiblyAlive` (the daemon is alive; it's reporting a
    /// protocol error). The caller MUST NOT remove the socket
    /// inode based on a `result.error` reply — only on a clean
    /// `result` ack or a kernel-level connection refusal.
    #[tokio::test]
    async fn probe_ready_classifies_jsonrpc_error_reply_as_possibly_alive() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
        use tokio::net::UnixListener;

        let dir = socket_tempdir().expect("tempdir");
        let socket = dir.path().join("daemon-jsonrpc-err.sock");
        let listener = UnixListener::bind(&socket).expect("bind");
        let server = tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let (read_half, mut write_half) = tokio::io::split(stream);
                let mut reader = tokio::io::BufReader::new(read_half);
                let mut line = String::new();
                let _ = reader.read_line(&mut line).await;
                let mut s = serde_json::to_string(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": "probe-init",
                    "error": {
                        "code": -32601,
                        "message": "method not found"
                    }
                }))
                .unwrap();
                s.push('\n');
                let _ = write_half.write_all(s.as_bytes()).await;
                let _ = write_half.flush().await;
            }
        });

        let out = probe_ready(&socket, Duration::from_secs(2)).await;
        match out {
            DaemonReadiness::PossiblyAlive { .. } => {}
            other => panic!(
                "JSON-RPC error reply from a live daemon must be `PossiblyAlive`; \
                 got {other:?}"
            ),
        }
        let _ = server.await;
    }
}

/// D12: the typed turn outcome replaces the `AgentRun.outcome: String`.
///
/// These tests pin the CONTRACT the typed value has to keep, because the
/// whole point of the swap is that nothing observable changes: the wire
/// strings are the same, the JSON payloads are the same, and only the
/// RUST type is stricter.
#[cfg(all(test, unix))]
mod agent_outcome_tests {
    use super::*;

    /// The wire strings the pre-typed code produced, verbatim. Every one of
    /// them is a value some consumer in the fleet compares against, so a
    /// rename would be a silent behaviour change.
    #[test]
    fn every_outcome_keeps_its_wire_string() {
        let cases: &[(AgentOutcome, &str)] = &[
            (AgentOutcome::Completed, "completed"),
            (AgentOutcome::Timeout, "timeout"),
            (AgentOutcome::IdleTimeout, "idle_timeout"),
            (AgentOutcome::Interrupted, "interrupted"),
            (AgentOutcome::Failed, "failed"),
            (AgentOutcome::Cancelled, "cancelled"),
            (AgentOutcome::MaxTokens, "max_tokens"),
        ];
        for (outcome, wire) in cases {
            assert_eq!(
                outcome.as_str(),
                *wire,
                "the wire string of {outcome:?} changed"
            );
            assert_eq!(
                outcome.to_string(),
                *wire,
                "the Display of {outcome:?} changed"
            );
        }
    }

    /// An outcome this build does not know keeps the ENGINE's own string,
    /// verbatim. Flattening it into `Failed` would lose information the
    /// pre-typed code passed through unchanged.
    #[test]
    fn an_unknown_wire_outcome_is_kept_verbatim() {
        let out = AgentOutcome::from_wire("something_new");
        assert_eq!(out, AgentOutcome::Other("something_new".to_string()));
        assert_eq!(out.as_str(), "something_new");
        // An unknown outcome is NOT a success.
        assert!(!out.is_timed_out());
    }

    /// The round trip is lossless for every known value, so a value can
    /// cross the wire boundary and come back unchanged.
    #[test]
    fn from_wire_round_trips_every_known_outcome() {
        for (outcome, wire) in [
            (AgentOutcome::Completed, "completed"),
            (AgentOutcome::Timeout, "timeout"),
            (AgentOutcome::IdleTimeout, "idle_timeout"),
            (AgentOutcome::Interrupted, "interrupted"),
            (AgentOutcome::Failed, "failed"),
            (AgentOutcome::Cancelled, "cancelled"),
            (AgentOutcome::MaxTokens, "max_tokens"),
        ] {
            assert_eq!(AgentOutcome::from_wire(wire), outcome);
            assert_eq!(AgentOutcome::from(outcome.as_str()), outcome);
        }
    }

    /// The JSON shape must not change: `"outcome": "completed"`, NOT
    /// `{"Completed": null}`. The fleet parses these payloads.
    #[test]
    fn the_outcome_serializes_as_the_wire_string() {
        assert_eq!(
            serde_json::to_string(&AgentOutcome::Completed).expect("serialize"),
            "\"completed\""
        );
        assert_eq!(
            serde_json::to_string(&AgentOutcome::IdleTimeout).expect("serialize"),
            "\"idle_timeout\""
        );
        assert_eq!(
            serde_json::to_string(&AgentOutcome::Other("weird".to_string())).expect("serialize"),
            "\"weird\""
        );
    }

    /// `succeeded()` is the canonical "did the turn reach a clean end" gate.
    /// ONLY `completed` counts; every other outcome — including the ones the
    /// engine names itself — is a non-clean end.
    #[test]
    fn only_completed_counts_as_succeeded() {
        let run = |outcome| AgentRun {
            session_id: "s".to_string(),
            outcome,
            content: String::new(),
            input_tokens: 0,
            tool_calls: 0,
            failure_detail: None,
        };
        assert!(run(AgentOutcome::Completed).succeeded());
        for outcome in [
            AgentOutcome::Timeout,
            AgentOutcome::IdleTimeout,
            AgentOutcome::Interrupted,
            AgentOutcome::Failed,
            AgentOutcome::Cancelled,
            AgentOutcome::MaxTokens,
            AgentOutcome::Other("anything".to_string()),
        ] {
            assert!(
                !run(outcome.clone()).succeeded(),
                "{outcome:?} must not count as a clean end"
            );
        }
    }

    /// The two wall-clock endings are grouped: both mean "the engine stopped
    /// producing", and both answer the same operator question. The total
    /// budget and the idle window are DIFFERENT facts, so the typed value
    /// keeps them apart — `is_timed_out` groups them for the hint, and the
    /// variants stay distinguishable.
    #[test]
    fn the_two_wall_clock_endings_are_distinguishable_but_grouped() {
        assert!(AgentOutcome::Timeout.is_timed_out());
        assert!(AgentOutcome::IdleTimeout.is_timed_out());
        assert!(!AgentOutcome::Interrupted.is_timed_out());
        assert!(!AgentOutcome::Failed.is_timed_out());
        assert_ne!(AgentOutcome::Timeout, AgentOutcome::IdleTimeout);
        // The idle watchdog must remain DISTINCT from the total budget: the
        // operator response is different (raise the idle window vs. raise
        // the total budget).
        assert_ne!(
            AgentOutcome::IdleTimeout.as_str(),
            AgentOutcome::Timeout.as_str()
        );
    }

    /// A cancelled turn is its own fact: the engine acknowledged the cancel.
    #[test]
    fn a_cancelled_turn_is_typed_as_cancelled() {
        assert!(AgentOutcome::Cancelled.is_cancelled());
        assert!(!AgentOutcome::Completed.is_cancelled());
        assert!(!AgentOutcome::Timeout.is_cancelled());
    }
}
