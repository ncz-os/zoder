# PLAN-FB178: zoder daemon socket lifetime and shared-state races (tests only)

## Files
- CREATE `crates/zoder-core/tests/socket_lifetime_20261104.rs` (9 tests)
- REGISTER it in `crates/zoder-core/Cargo.toml` with `required-features =
  ["integration-tests"]`, matching every sibling integration test file (which
  keeps it out of the default `cargo test` lint-gating run).
- CREATE `PLAN-FB178.md`
- No production code, no doc edits (`docs/CONCURRENCY.md` read only).

## What the code already does (read, not assumed)
- `daemon_socket::socket_identity` = (dev, ino) via `symlink_metadata`, so identity
  is about the directory entry `remove_file` unlinks, not a symlink target.
- `cleanup_stale_socket_if_dead` captures identity BEFORE `probe_ready`, then
  removes only through `remove_stale_socket`, which holds `DaemonLock::exclusive`
  across a re-check of that identity plus the unlink.
- `probe_ready` (acp-client) classifies connect errors: `NotFound` and
  `ConnectionRefused` are `TrulyStale`; everything else, including
  `PermissionDenied` and an over-long path (`InvalidInput`), is `PossiblyAlive`
  with the OS message in `reason`.
- `Ledger::{record, entries, entries_readonly}` on a JSONL file shared by
  processes; `entries()` is the tolerant read that skips unparsable lines.

## Tests
1. Dead entry (listener bound then dropped, file remains) → `Removed`, entry gone,
   and the path is rebindable — replaced, not merely deleted.
2. Bound-but-unresponsive listener → `PossiblyAlive{reason}` with a non-empty
   reason, identity unchanged, file intact. Silence must not mean stale.
3. Changed identity → `remove_stale_socket(path, Some(bogus))` returns false and
   the live entry survives; the same call with the true identity does remove a
   DEAD entry (bind then drop), so the guard is not vacuous without ever
   unlinking a live listener's name. The live half is test 9.
4. Missing entry → no panic, and never reported as `Removed` (nothing existed).
5. Four reader threads reading `entries_readonly` while one writer records 200
   rows: every read is a whole snapshot (the writer appends a full row in one
   `write_all` under the exclusive lock, so readers never observe a torn tail
   on this platform), at least one snapshot is taken (so the assertion cannot
   pass by not looking), no reader sees more rows than were written, and — with
   the writer joined — the final strict read is `Ok` with exactly 200 rows, so
   no write was lost. A regression that let a partial line reach the file would
   surface as an `Err` or an over-count.
6. `chmod 000` parent dir → `PossiblyAlive` from the probe and not-removed from
   the cleanup. Skips honestly when running as root, where mode 000 is inert.
7. Path of 200 chars → `PossiblyAlive` whose reason names the cause
   (`InvalidInput` from the over-long `sun_path`); cleanup passes that verdict
   through unchanged and never reports `Removed` or `NotRemoved` for an
   unusable path, since the probe decision short-circuits before removal.
8. Crash-mid-append partial trailing line → `entries()` still returns every
   complete row, while `entries_readonly()` fails closed (Err) on it — both
   halves of the reader contract are pinned.
9. A listener that accepts connections but never answers the handshake is
   never removed, even when the caller holds its exact identity: the probe,
   not the identity check, is what saves a live daemon.

## Risks / findings
- **Brief premise not implemented: "a daemon restart between two client calls is
  retried once and then reported."** There is no restart/reconnect retry anywhere
  in the socket path: `probe_ready` makes one connect attempt under a budget and
  reports the classification, and `cleanup_stale_socket_if_dead` makes one
  decision. The nearest thing is `session_new_with_limit_retry` in acp-client,
  which retries a session-capacity refusal, not a lost daemon. Writing a test for
  it would need a full ACP handshake responder, and the assertion would pin
  behaviour that does not exist, so it is recorded here as a gap rather than
  encoded as a passing test. The test that DOES exist is the safety half: after a
  restart the new daemon's socket carries a new inode, so the stale cleanup
  refuses to touch it (test 3).
- **Doc gap: the over-long path has no documented error.** `CONCURRENCY.md` does
  not mention a path-length limit at all, so "the documented error" is, in
  practice, the generic `PossiblyAlive` reason carrying the OS message. Recorded
  rather than fixed, because this task is tests only.
- Fixture trap: `CARGO_TARGET_TMPDIR` is already long enough that a descriptive
  socket name pushes past SUN_LEN (104 on macOS), so the scratch dir uses a
  two-component `t/<pid>-<seq>` path and only the over-long test builds a long
  name deliberately.
- Sockets live only under `target/tmp/t/...` inside the clone.
