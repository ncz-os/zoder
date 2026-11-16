# freebuff/FB121-20261102 — review and landing record (FB121 collector, 2026-11-04)

Branch: `freebuff/FB121-20261102`. Tip reviewed here:
`75b956710c59fbfefac908f31eb59cc0180fe644` (merge of `origin/master`
`608332f4` into the branch, on top of the three FB121 commits `1f2cbca0`,
`e7e252ba`, `eda3b204`). Nothing was merged by this pass: landing is the
merge pass's job.

No `FREEBUFF-BATCH10-SUMMARY.md` exists in the repository or on any ref, so
the task text for the batch was taken from the branch's own `PLAN-FB121.md`
(task, per-item BEFORE/FIX/TESTS statements, and the landing notes) and each
claim was checked against the source, not the prose.

## Scope of this record on its continuation branch

This record was written against the reviewed tip `75b95671` above, which
carried the three FB121 source changes. It was re-applied by cherry-pick onto
the continuation head branch `freebuff/FB121-20261102-r2` (cut from master
`608332f4`), and that branch does **not** carry those three commits:
`eda3b204`, `e7e252ba` and `1f2cbca0` are all outside `master` and are not
part of `r2`. Consequently, on `r2`:

- `review_gate_parse` (`crates/zoder-cli/src/agentic.rs:3155`) still returns
  `ReviewOutput` and still fails an approve-shaped extraction closed into
  `request_changes` — the pre-F4r behaviour. `GatedReview` does not exist.
- `author_failed_with_empty_diff` does not exist; the `--check` gate still
  skips only on `author_session_limit` — the pre-F5.2 behaviour.
- `session_new_reject_message` does not exist; a fresh `session/new` failure
  still reports `session/new resume failed:` — the pre-F5.5 behaviour.

So the three sections below describe the reviewed branch, and they hold
**only** for a tree that contains its three commits. Where this record is
carried on a branch without them, the items are *unfixed on that tree*, not
verified on it. Every line citation in the table is likewise a citation into
`75b95671`, not into `r2` (on `r2`, `agentic.rs:10756` and
`acp-client/src/lib.rs:6024` are unrelated lines).

## What the branch changes

| Item | Files | Behaviour |
|---|---|---|
| F4r | `crates/zoder-cli/src/agentic.rs` | `review_gate_parse` returns `GatedReview::{Verdict, Unparseable}`. A strict whole-reply verdict or a *blocking* verdict object embedded in prose votes; an approve-shaped extraction and a verdict-less reply (prose-only or empty) become `Unparseable` and are pushed as a non-voting `ReviewerSlot::Failed`, so the panel reports an incomplete/unavailable review instead of `review_blocked`. |
| F5.2 | `crates/zoder-cli/src/agentic.rs` | `author_failed_with_empty_diff(err, empty) = err.is_some() && empty`, computed once (`agentic.rs:10756` and `:11118` on `75b95671`) and used by BOTH the `--check` gate (`:10759`) and the review gate (function at `:9709`). The session-limit arm keeps its own wording and stays first. The skip records the author error, so teardown attributes the real cause. |
| F5.5 | `crates/acp-client/src/lib.rs` | `session_new_reject_message(had_session_id, err)` (`:6024` on `75b95671`): a rejected *resume* keeps `session/new resume failed: {err}`, a *fresh* create says `session/new failed: {err}`. Both call sites pass `effective_session_id.is_some()` (`:3035`, `:4990`). |

## Branch state

On the reviewed tip, `git merge-base --is-ancestor origin/master HEAD` held:
the branch already carried master (`608332f4`) as an ancestor, so no rebase or
merge was needed and none was performed. The branch was three commits plus the
three FB121 source files over master; it touched no other path and introduced
no conflict marker.

On the continuation branch `r2`, master (`608332f4`) is likewise an ancestor;
`r2` adds this record only.

## Not superseded

The defects still reproduce on the reviewed tree; nothing on master already
fixes them:

- The loop path was already strict (`run_loop_review_once` maps any
  non-structured reply to `reviewer_unavailable`), so F4r is panel-only, as
  the plan states. Before F4r the panel counted the fail-closed
  `request_changes` as an `Ok` vote.
- Before F5.2 the `--check` gate skipped only on `author_session_limit`
  (on the reviewed tip: `agentic.rs:10620`, `:10759`); any other author
  failure with an empty diff still ran the check. On the review side the
  session-limit arm is still its own branch (`:11096`), just ahead of the new
  generalized arm.
- Before F5.5 both drivers bailed with `session/new resume failed: {err}` on
  a fresh `session/new`.

Because the three commits are absent from `r2`, all three items remain
unfixed on `r2`; nothing on `r2` makes this record's analysis stale, and
nothing in it should be read as "already fixed on `r2`".

## Findings disposition (each checked against source and tests)

Each row below was adjudicated against the reviewed tip `75b95671`. The tests
named in the Evidence column exist on that tip and **not** on `r2`; on `r2`
they name no test at all, so the row's evidence does not transfer.

| Finding | Verdict | Evidence |
|---|---|---|
| F4r is a fail-open: a panel of one `approve` plus one prose-only reply now exits 0 (`comment`, `complete=false`) where it used to block | **Not a defect** — intended, still fail-closed | The change removes a *synthetic* block for a review that never happened; it never converts a real block. `aggregate_review_verdicts` (`agentic.rs:7171`) keeps `worst_rank >= 2 -> request_changes`, so a blocking verdict object embedded in prose still blocks (`review_gate_keeps_a_prose_embedded_block_voting`), and an all-prose panel yields `ok_models == 0` -> `request_changes` + `reviewers_unavailable` (`cmd_review`'s `ok_models == 0` bail). An incomplete panel is reported `complete=false`, never `complete=true` with `approve`. Pinned by `prose_only_panel_is_unavailable_not_a_block`. |
| F4r leaks into the loop path | **Not a defect** | `review_gate_parse` has one non-test caller, `agentic.rs:6475` (the `zoder review` panel). The loop uses `strict_review` at `agentic.rs:1352` and errors when it is not a structured review. |
| F4r drops the reviewer's raw reply from the audit trail | **Fixed in the landing pass before this review** | The `Unparseable` arm now takes the trail from the turn's own `c.content`, not from the fail-closed `ReviewOutput` the gate synthesized, and wraps over-long replies in the 2000-char cap. |
| F5.2 skip could resolve the loop as success | **Not a defect** | `decide_loop_resolution` (`agentic.rs:9339`) needs `check_satisfied`, which for a configured check is `check_passed == Some(true)`; the skip leaves `None`. An empty diff is also not `substance_accept_eligible` (`:4577`), which the anti-gaming guard rejects. `resolved` is the only gate for committing (`:11460`, `:11770`, `:11888`). |
| F5.2 leaves `--check` un-run silently | **Not a defect** | Same honest record as the session-limit arm: `check_passed: None` with the configured command still recorded, and the skip is printed and written to `review_error`. |
| F5.2 skip still blames the reviewer at teardown | **Not a defect** | `loop_failure` prefers the author error (author-priority); pinned by `loop_failure_names_non_limit_author_cause_after_skipped_review`. |
| F5.5 message change breaks the session-limit classification (so retry/fallback would change) | **Not a defect** | `is_session_limit_message` (`acp-client/src/lib.rs:5845`) matches the daemon's verbatim message — `"session limit"` with `-32001` — which both wordings carry unchanged. Pinned by `mr1_reliability_regression`'s fresh-wording assertion (`:14346`). |
| F5.5 maps a rejected resume to the fresh wording (or the reverse) | **Not a defect** | Both call sites pass the bool captured from `effective_session_id` *before* the attempt: `:2964-2969` then `:3035`, and `:4885-4890` then `:4990`. `effective_session_id` is `opts.session_id` or the persisted record's id, exactly what `session/new` sent. Pinned by `session_new_reject_message_names_the_attempt` (`:14359`) and by the two drivers' fresh-reject tests. |
| F4r double-counts cost or drops a receipt | **Not a defect** | `total_cost += c.cost_usd` / `receipts.extend(c.receipts)` run once, before the gate match (`agentic.rs:6469-6473`). |
| `parse_review` became dead code (clippy `dead_code`) | **Not a defect** | It has many unit-test callers and is annotated `#[cfg_attr(not(test), allow(dead_code))]` with a doc pointer at the gate (`agentic.rs:3108`). |
| `PLAN-FB121.md` is developer scratch | **Not a defect** | The plan is this family's standard deliverable and is present for the other landing passes (`PLAN-FB108/110/111/130/133.md`); it records the BEFORE/FIX/TESTS evidence per item. It is not on `r2`. |

## Checks run on this host

- Reviewed tree (branch tip `75b95671`): **2557 passed / 0 failed / 2
  ignored** across 30 suites, as recorded by this pass when it wrote the
  record. The `PLAN-FB121.md` landing notes record 2489 / 1
  (`reaper::tests::a_teardown_with_a_leftover_still_reaps_it_and_converges_in_one_round`,
  an environmental reaper-round/process-table dependency) on the pre-rebase
  tree and 2555 / 0 on the rebased one; neither reproduces here.
- Continuation branch `r2` (this record's landing), `cargo test --workspace
  --no-fail-fast`, toolchain 1.96.1: before (master `608332f4`)
  **2547 passed / 0 failed / 0 ignored** in 30 suites, exit 0; after (r2 with
  this record) **2547 passed / 0 failed / 0 ignored** in 30 suites, exit 0.
  Failures did not grow (both zero). `r2` changes no Rust code, so the two
  runs exercise the same code — the identical counts are the expected
  result, not a coincidence, and they differ from the `75b95671` numbers
  above because that tip contains the three FB121 commits and `r2` does not.
- `rustfmt --check` with the pinned toolchain (1.96.1, rustfmt 1.9.0): clean
  on the two Rust files the reviewed branch touched. `cargo fmt --all` was
  deliberately not run. On `r2`, which touches only this Markdown file,
  `rustfmt` has nothing to check.
- `cargo clippy -D warnings` is not clean on this host for reasons outside
  the branch (recorded in the plan: agent-descriptor corpus, reaper doc
  comment, mnemos `await_holding_lock`, several agentic `needless_borrow`).
  No new clippy finding lands inside the branch's hunks.

## Review

Two non-author models reviewed the change on `75b95671`; neither is the
author family and neither served it a summary in place of code.

1. **`cerberus-reviewer`** (CERBERUS llama-server, `gpt-oss-20b`) —
   **APPROVE**, zero findings, in two runs: a source-excerpt adjudication of
   the five fail-closed invariants, and `zoder review --base origin/master`
   over the branch (one chunk, complete, 0 findings). The same model's
   prose scorecard in the plain-text run was discarded as boilerplate; it
   carries no evidence.
2. **`tydeus-reviewer`** (TYDEUS llama-server) — **APPROVE**, five findings
   all dispositioned *disproved* above. Its one objection (a prose-only slot
   not blocking) is the intended contract change tracked in the findings
   table, where the surviving blockers — embedded blocking verdicts,
   all-fail panels, and the loop path — are pinned by tests. Its
   "excerpts insufficient" hits were re-asked with the exact excerpts.
3. `zoder review --base origin/master --model tydeus-reviewer --json`
   (in-tree review of the branch): `approve`, `complete: true`, 0 findings.

Verdict: **APPROVE** for the reviewed tip `75b95671` — no real defect found;
no correct code was changed to satisfy a disproved claim. That verdict does
not certify `r2`: `r2` does not contain the reviewed code.

## Unverified

- No live-daemon end-to-end run of the panel or the loop: both need a
  running engine session and a review provider, and the branch's own tests
  drive them through mocks. The panel and loop conclusions above rest on the
  unit/aggregate tests and on source reading.
- `cargo clippy -D warnings` cannot be shown clean on this host for reasons
  outside the branch (see above).
- The pinned 1.96.1 toolchain was used for `rustfmt --check` only on the
  reviewed tip; the build and test run there used the host's `cargo` 1.97.1,
  which satisfies the pin's components but is a newer compiler than the
  pinned one. The `r2` runs above did use the pinned 1.96.1.
- The three FB121 source items (F4r, F5.2, F5.5) are **not landed** on `r2`.
  Re-applying them is out of scope for a record-only continuation; they must
  be brought over by cherry-picking `eda3b204`, `e7e252ba` and `1f2cbca0`
  onto a branch that should carry them.

## Landing re-verification (2026-11-15, head 0f66ddb9)

Collector re-verified this branch against current `origin/master`
`9a03e8ca` (merge-base `608332f4`, 153 commits behind). `git cherry
origin/master HEAD` shows all four r2 commits with `+` (none in master,
none superseded/duplicated); the three FB121 source commits
(`eda3b204`, `e7e252ba`, `1f2cbca0`) remain outside both master and r2,
as this record states. Merged `origin/master` into the branch
(`0f66ddb9`, clean, no conflicts) to bring it current; the
`origin/master...HEAD` delta is unchanged (2 files, docs/json only).

Full workspace suite after the merge (toolchain 1.96.1, run in chunks
to fit host limits): 2656 passed / 0 failed (1407 non-zoder-cli suites
+ 1249 zoder-cli suites, including `failure_contract_golden` 11/11 on
re-run; one transient `provider_timeout_zero_of_n_is_stable` failure
under parallel load passed in isolation and in the dedicated zoder-cli
run). Before the merge the same suite on the pre-merge tree showed
1051 passed / 0 failed in the partial run that completed before the
host tool timeout; no new failures were introduced by this branch
(it touches no Rust code). `cargo fmt --check` reports one pre-existing
diff in `crates/zoder-mcp-server/src/lib.rs:129` from master, untouched
by this branch; no Rust file is touched here so fmt/clippy have no new
findings to check.

Structured non-author review of the merged head:
`zoder review --base origin/master --model tydeus-reviewer --json` —
reviewers[].model `tydeus-reviewer`, verdict **approve**, 0 findings,
complete. (The default cerberus-reviewer panel timed out twice on this
host and is recorded as unverified, not as a verdict.)
