# freebuff/FB252-20261105 — review and landing record (FB252 collector, 2026-11-23)

Branch: `freebuff/FB252-20261105`. Reviewed and landed head:
`8a36f1733a3c951bfb552dadde63135e48469df5` (see *Continuation* below for the
head this record is carried on). Target: `master`. Nothing was merged by this
pass: landing is the merge pass's job.

No `FREEBUFF-BATCH10-SUMMARY.md` exists in the repository or on any ref
(checked with `git ls-tree -r origin/master --name-only | grep -i batch`, and
the same over the branch), so the batch-entry text was taken from the branch's
own FB252 commit messages (`3e2108eb`, `7749c1e1`) and every claim below was
checked against the source and the tests, not against the prose.

## What the branch carries

Two files, one feature commit plus its test-compile fix:

| commit | what |
|---|---|
| `3e2108eb` | FB252: pin cost ledger integrity over a temp dir (the four tests) |
| `7749c1e1` | FB252: fix ledger integrity tests to compile and match fail-closed writer |

Net diff against `master` `215ef54b` (`git diff --stat origin/master HEAD`):

```
 crates/zoder-core/Cargo.toml      |   1 +
 crates/zoder-core/tests/ledger.rs | 124 ++++++++++++++++++++++++++++++++++++++
```

- `crates/zoder-core/Cargo.toml`: `serde_json.workspace = true` added under
  `[dev-dependencies]`. The integration target `tests/ledger.rs` is a separate
  crate root and serialises an `Entry` itself, so it cannot borrow the normal
  `[dependencies]` entry. Workspace resolution is unchanged (`serde_json = "1"`
  was already a dependency and a workspace dependency).
- `crates/zoder-core/tests/ledger.rs`: four tests appended, gated behind the
  crate's `integration-tests` feature like every other target in that
  directory. No source file, and no existing test, is touched.

## The claim, and how each test pins it

The strict side already fails closed on a malformed row
(`fold_ledger` → `cannot establish ledger integrity: ... malformed non-empty
row(s) at line(s) ...`, pinned in-crate by
`month_to_date_fails_closed_on_malformed_non_empty_row`,
`crates/zoder-core/src/ledger.rs:2790`). The branch pins the **lenient** side —
an interrupted append is skipped, never fatal, and concurrent writers cannot
produce one — through the public API only.

| test | claim | mechanism it exercises (source) |
|---|---|---|
| `truncated_final_line_is_ignored_not_fatal` | a true mid-line cut (partial JSON, **no** trailing newline) is skipped, not fatal | `read_entries` (`ledger.rs:2463`) calls `on_malformed` and continues; `LedgerLines::read_line` (`ledger.rs:2396`) returns the unterminated tail as a payload, so the parse fails and the row is skipped |
| `concurrent_writers_never_interleave_a_partial_line` | 8 threads × 25 records leave 200 whole, parseable lines | `record` (`ledger.rs:1440`) takes the exclusive sidecar lock (`lock_path`, `flock`) for the whole seek→`write_all`→`sync_data`; readers see only whole rows |
| `corrupt_line_is_reported_once_and_skipped` | one malformed row is reported exactly once, at 1-based line 2, and skipped | `entries_observed` → `read_entries` pushes `(line_no, raw)` once; `LedgerLines` numbers from `lines_before + 1` |
| `totals_equal_the_sum_of_intact_entries` | totals sum only intact rows (1.25 + 2.50 = 3.75) | `read_entries` returns parsed-and-valid rows only; `entry_numbers_valid` (`ledger.rs:223`) gates the corrupt row out |

Two setup details were verified against source rather than assumed:

1. `Ledger::record` **fails closed** when the file already holds a malformed
   row: it opens read/write and runs `fold_ledger` over the file before
   appending (`open_locked_rw` → `fold_ledger`, `ledger.rs:1844`/`668`), and
   `fold_ledger` bails on any malformed non-empty row. The two corruption
   tests therefore append their follow-up rows by writing the serialised line
   directly; using `record()` there would (correctly) error. The comments in
   the tests say exactly this.
2. The truncated-tail tests append the cut **after** the existing trailing
   newline, so the cut is a real unterminated third line, not a payload with a
   stripped newline — which would parse and count, making the assertion
   vacuous.

## Target merge

The branch was 152 commits behind `master`; merging `origin/master`
(`215ef54b`) produced **no conflicts** (`ort` strategy) and touched no file
this branch owns. `master` is now an ancestor of the branch head, and the
branch carries no changes outside the two files above.

## Structured review

One non-author review, recorded in full (findings and verbatim summary) in
*Appendix A*. Verdict: **APPROVE** — no blocker, no major finding. Every
finding was re-checked against `crates/zoder-core/src/ledger.rs` and the
tests:

| finding | verified? | disposition |
|---|---|---|
| `cut` is deliberately unparseable JSON with no newline; count 2 is right | yes — `read_entries` skips it | no change needed (nit) |
| `truncated_final_line_is_ignored_not_fatal` does not assert *reporting*, only skipping | yes — it uses `entries()` (`entries_observed(\|_,_\| {})`); reporting is pinned by `corrupt_line_is_reported_once_and_skipped` | no change: the test name claims exactly "ignored / not fatal". Reporting is pinned by the other test |
| the concurrency test's non-interleaving comes from the exclusive lock, not from the single-buffer `write_all`; the test would also pass if the write were split | yes — `record` holds the lock across seek+write | **fixed**: the trailing comment now says the lock is what serialises writers. This is a comment correction only; the assertion and behaviour are unchanged, and the `record` source comment (which speaks about `O_APPEND`) is not this branch's to rewrite |
| `corrupt_line` line number 2 and count 2 correct | yes — `LedgerLines` numbers from 1; `lines_before + 1` for the first line | no change (nit) |
| `totals` 3.75 correct | yes — corrupt row and torn tail are both excluded | no change (nit) |
| `serde_json` in `[dev-dependencies]` is correct and minimal | yes — see above | no change (nit) |
| read-to-string/append-by-hand is duplicated and could be a helper | yes, but single-threaded with no lock held, so not a race | no change: it is the clearest way to place a malformed row between valid ones, and the tests are deliberately public-API-only |

No correct code was changed to satisfy a finding; the only edit is the
comment the source disproves.

## Test counts

`cargo test --workspace --features zoder-core/integration-tests` on this host
(24-core, rustc 1.96.1, `CARGO_TARGET_DIR` on local disk, never tmpfs):

| tree | suites | passed | failed | ignored |
|---|---|---|---|---|
| before (branch tip `8a36f173`, pre-merge) | 42 | 2842 | 0 | 7 |
| after (merged + comment fix, this head) | 42 | 2842 | 0 | 7 |

Failures did not grow (zero both sides). The focused target,
`cargo test -p zoder-core --features integration-tests --test ledger`, passes
7/7 on ten consecutive runs. `cargo fmt --check -p zoder-core` is clean.

## Unverified / out of scope

- `FREEBUFF-BATCH10-SUMMARY.md` does not exist on any ref, so the batch
  entry's wording could not be compared verbatim; the intent was taken from
  the branch's commit messages.
- The concurrency test's *durability* is not asserted (it does not kill a
  process mid-write); it pins whole-row visibility under concurrent in-process
  writers, which is the claim the branch makes.
- No CI runner was exercised; counts are from this build host only.

## Continuation

This record is committed on the same branch
(`freebuff/FB252-20261105`) on top of the reviewed tree, together with the
one-comment fix, and pushed to `origin` so the head branch carries both. The
merge into `master` is the merge pass's job.

---

## Appendix A — structured review (non-author model)

Reviewer model: `deepseek-flash` (independent instance, no authorship of the
reviewed commits; prompted with the tests verbatim and the relevant `ledger.rs`
contracts, instructed to refute). Verdict: `APPROVE`.

Findings, as returned:

1. **nit** `truncated_final_line_is_ignored_not_fatal` — "the cut payload is
   deliberately non-parseable … the assertion does pin the claim. Not a
   defect." No change required.
2. **nit** same test — "does not assert that the malformed line was
   *reported* … matches the test's name … reporting is separately pinned by
   `corrupt_line_is_reported_once_and_skipped`." No change required.
3. **nit** `concurrent_writers_never_interleave_a_partial_line` — "Since
   record takes an flock sidecar, interleaving cannot occur in-process; the
   test would also pass even if line writes were split, because the lock still
   serializes. So it doesn't strongly pin atomicity of the append itself, only
   that the lock serializes writers. That is still the intended claim …
   Optional: note in the comment that the exclusive lock is what guarantees
   non-interleaving."
4. **nit** `corrupt_line_is_reported_once_and_skipped` — "line number
   assertion reports[0].0 == 2 is correct (1-based over whole file: line 1
   valid, line 2 malformed). Counts 2 intact entries (line 1 and line 3). All
   consistent." No change required.
5. **nit** `totals_equal_the_sum_of_intact_entries` — "1.25 + 2.50 = 3.75 …
   Fine." No change required.
6. **nit** `Cargo.toml` — "Adding serde_json to dev-dependencies is correct
   and minimal … Only needed because the integration test target is a separate
   crate root and cannot see normal deps." No change required.
7. **minor** `corrupt_line…` / `totals…` — "read the file to string, append,
   then write back via two separate read/write calls … Not a correctness
   defect … No flakiness. Optional: use OpenOptions::append(true) for clarity,
   or a small helper. Not required."

Summary, verbatim: "The four tests are correct and each asserts what its
name/comment claims. Line numbers (1-based) and expected counts are right:
truncated final line -> 2 entries; 8x25 concurrent -> 200 whole entries;
corrupt line reported once at line 2, 2 intact entries; totals 3.75 over
intact entries. No vacuous assertions, no wrong counts, no real races (record
holds an exclusive flock; the direct-append setup is single-threaded with no
lock needed), and no misuse of the API. … Adding serde_json to
dev-dependencies is correct and minimal. … Verdict: APPROVE."

Finding 3 is the only one the source and tests confirm as worth acting on, and
it was addressed as a comment correction (see the table above).
