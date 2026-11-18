# PLAN-FB190 — zoder configuration precedence + documentation drift

Base: master 7316ee71. Branch: freebuff/FB190-20261105. Scope: core config
precedence (public API), CLI-tier via the real binary, doc↔code drift both
directions, shipped profiles, unknown-key reporting. Tests only; docs edits
only where provably wrong, in their own commit.

## Precedence chains (verified in source, not assumed)

1. `request_timeout_s` (u64): CLI `--request-timeout` > zoder models entry >
   engine profile `[providers.models.*]` > global `request_timeout_s` >
   `ZODER_TIMEOUT_S` > `DEFAULT_REQUEST_TIMEOUT_S`=120
   (`main.rs:effective_request_timeout_s_for_model`). The CLI composition is
   private to the binary; tiers 1 is already pinned by in-repo unit tests in
   main.rs (`cli_request_timeout_flag_wins_over_a_per_model_value`, etc.).
   My core test pins tiers 2–6 through public fns
   (`model_request_timeout_s`, `EngineModelRegistry::request_timeout_s_for_model`,
   `request_timeout_s_from_env`, const) and cites the CLI tests, which I run green.
2. `primary_model` (String): `-m` > agent pin > `primary_model` > auto
   (`resolve_effective_primary`, already unit-tested in main.rs
   `model_selection_tests`). File-vs-file: default-claiming overlay wins,
   else alphabetical-last (config.rs overlay merge). Core test pins the
   overlay half + file-vs-default via `load_unvalidated_from`; binary
   `exec --dry-run` pins `-m` > file > auto.
3. Prompt `master` (bool): `ZODER_PROMPT_MASTER` env > config key > default
   false (`PromptConfig::master_enabled`, fully public). Core test pins all 3.
4. `deployment.mode` (enum): file > default standalone. Core test.
5. Review caps (usize): CLI flag > `[review.route_defaults.<model>]` >
   `[review]` (review.toml wins over overlay [review], `merge_review_config`)
   > built-ins (`DEFAULT_MAX_HUNK_BYTES`, `DEFAULT_MAX_DIFF_BYTES`).
   `resolve_review_caps` is binary-private, so this row goes through the real
   binary: `review --dry-run` prints `[zoder] caps:` + per-reviewer
   `(route default)`/`(general default)` markers. Needs temp git repo + diff.

## New files (no production edits)

- `crates/zoder-core/tests/config_precedence_20261105.rs`: timeout tiers 2–6,
  prompt master env>file>default, primary_model overlay pinning + file/default,
  mode file/default, config.json unknown key = hard Err naming the field,
  overlay unknown key = ignored+recorded (naming file + "unknown field") and
  surfaced by `validate()`, doc→code table (mirror of
  scripts/test_config_reference.py), code→doc table (every key pinned by this
  task appears in the doc table), standalone + fleet profiles parse with
  identity assertions; enterprise/ibm/microsoft/oracle verbatim drop-ins
  fail loud via the contribution gate (never silently active).
- `crates/zoder-cli/tests/config_precedence_20261105.rs`: real binary,
  isolated ZODER_HOME: review --dry-run caps CLI>file>default;
  route_defaults via `-m` marker; exec --dry-run `-m`>primary_model>auto;
  config.json unknown key reporting via `config --validate`. No new deps.
- Env-mutating core tests share one static Mutex with restore
  guards (edition-2024 `set_var` is unsafe; same pattern as FB180).

## Risks / fallbacks

- Binary tests need the `zoder` binary build (slow first build) + `git` for
  the review fixture (local repo config set in-test). If `review --dry-run`
  needs more than a diff (providers/keys), seed like standalone_profile.rs
  does (corpus+pricing+keys) — same helper shape.
- If a "documented" deviation turns out undocumented, assert the parsing half
  and LIST the gap instead of inventing a doc claim. Doc fixes only for
  provably-wrong statements, own commit.
- `cargo test` (not cargo publish/install): the brief's own workflow is Rust
  tests; the "no cargo" hard rule is read as FB172 did (no publish, no
  installs, no manifest changes).
