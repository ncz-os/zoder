//! FB190: configuration precedence at the CLI surface (zoder, base master).
//!
//! Tests only: drives the REAL `zoder` binary against isolated homes, so the
//! CLI > file > default tiers are exercised through the shipped code, not a
//! restatement of it. Companions the core-level table in
//! `zoder-core/tests/config_precedence_20261105.rs` (file/env/default tiers
//! through public API).
//!
//! * review caps (usize): `--max-diff-bytes/--max-hunk-bytes` >
//!   `[review.route_defaults.<model>]` > `[review]` (review.toml) > 120000/9000.
//!   Observed via `review --dry-run`, which prints `[zoder] caps:` plus a
//!   per-reviewer `(route default)` / `(general default)` marker.
//! * author model (String): `-m` > template `primary_model` > auto routing.
//!   Observed via `exec --dry-run` (`model=` line). The no-pin auto tier is
//!   covered by the in-repo `model_selection_tests` in `src/main.rs`.
//! * unknown key in `config.json`: `config --validate` fails loud naming the
//!   file and the field (mirrors the core-level parse test at the operator
//!   surface).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use zoder_test_support::IsolatedHome;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
}

fn zoder(home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_zoder"));
    cmd.env("ZODER_HOME", home)
        .env("ZEROCLAW_CONFIG_DIR", home)
        .env_remove("DEEPSEEK_API_KEY")
        .env_remove("MINIMAX_API_KEY")
        .env_remove("ZODER_API_KEY");
    cmd
}

fn run(cmd: &mut Command) -> Output {
    cmd.output().expect("spawn zoder")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn assert_ok(output: &Output, what: &str) {
    assert!(
        output.status.success(),
        "{what} failed\nstdout:\n{}\nstderr:\n{}",
        stdout(output),
        stderr(output)
    );
}

fn seed_corpus(home: &Path) {
    fs::copy(
        repo_root().join("corpus/model_corpus.json"),
        home.join("model_corpus.json"),
    )
    .expect("copy corpus");
    fs::copy(
        repo_root().join("pricing/catalog.json"),
        home.join("pricing.json"),
    )
    .expect("copy pricing");
}

fn git(cmd_dir: &Path, args: &[&str]) {
    let out = zoder_test_support::git::isolate(
        Command::new("git")
            .current_dir(cmd_dir)
            .args(args)
            .env("GIT_CONFIG_COUNT", "0"),
    )
    .output()
    .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Temp git repo with one committed file and one dirty (uncommitted) change,
/// so `review` (default auto scope) sees a working-tree diff. Repo-local
/// identity + no-sign config so host gitconfig cannot break the fixture.
fn dirty_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    let repo = dir.path();
    git(repo, &["init"]);
    zoder_test_support::git::harden_fixture_repo(repo);
    git(repo, &["config", "user.email", "fb190@example.invalid"]);
    git(repo, &["config", "user.name", "fb190"]);
    fs::write(repo.join("notes.txt"), "line one\nline two\n").expect("write file");
    git(repo, &["add", "notes.txt"]);
    git(repo, &["commit", "-m", "base"]);
    fs::write(repo.join("notes.txt"), "line one\nline two\nline three\n").expect("dirty file");
    dir
}

fn caps_line(out: &str) -> String {
    out.lines()
        .find(|l| l.contains("[zoder] caps:"))
        .unwrap_or_else(|| panic!("no [zoder] caps: line in dry-run output:\n{out}"))
        .to_string()
}

// ---------------------------------------------------------------------------
// review caps: CLI > file > default
// ---------------------------------------------------------------------------

#[test]
fn review_caps_default_without_any_config() {
    let home = IsolatedHome::new();
    let repo = dirty_repo();
    // No corpus seeded: Engine::load fails and the review degrades to the
    // built-in defaults rather than blocking — the documented bottom tier.
    let output = run(zoder(&home.zoder_home())
        .arg("--cd")
        .arg(repo.path())
        .args(["review", "--dry-run"]));
    assert_ok(&output, "review --dry-run with no config");
    let caps = caps_line(&stdout(&output));
    assert!(
        caps.contains("max-diff-bytes=120000"),
        "built-in default must apply: {caps}"
    );
    assert!(
        caps.contains("max-hunk-bytes=9000"),
        "built-in default must apply: {caps}"
    );
}

#[test]
fn review_caps_file_beats_default_and_cli_beats_file() {
    let home = IsolatedHome::new();
    seed_corpus(&home.zoder_home());
    fs::write(
        home.zoder_home().join("review.toml"),
        "[review]\nmax_diff_bytes = 7000\nmax_hunk_bytes = 1234\n",
    )
    .expect("write review.toml");
    let repo = dirty_repo();

    let output = run(zoder(&home.zoder_home())
        .arg("--cd")
        .arg(repo.path())
        .args(["review", "--dry-run"]));
    assert_ok(&output, "review --dry-run with review.toml");
    let caps = caps_line(&stdout(&output));
    assert!(
        caps.contains("max-diff-bytes=7000"),
        "file tier must beat default: {caps}"
    );
    assert!(
        caps.contains("max-hunk-bytes=1234"),
        "file tier must beat default: {caps}"
    );

    let output = run(zoder(&home.zoder_home())
        .arg("--cd")
        .arg(repo.path())
        .args([
            "review",
            "--dry-run",
            "--max-diff-bytes",
            "4242",
            "--max-hunk-bytes",
            "4321",
        ]));
    assert_ok(&output, "review --dry-run with CLI flags");
    let caps = caps_line(&stdout(&output));
    assert!(
        caps.contains("max-diff-bytes=4242"),
        "CLI tier must beat file: {caps}"
    );
    assert!(
        caps.contains("max-hunk-bytes=4321"),
        "CLI tier must beat file: {caps}"
    );
}

#[test]
fn review_caps_route_default_beats_general_config() {
    let home = IsolatedHome::new();
    seed_corpus(&home.zoder_home());
    fs::write(
        home.zoder_home().join("review.toml"),
        "[review]\nmax_diff_bytes = 7000\nmax_hunk_bytes = 1234\n\
         [review.route_defaults.qwen38]\nmax_diff_bytes = 31337\n",
    )
    .expect("write review.toml");
    let repo = dirty_repo();

    // Without -m the general config applies and the slot is not a route default.
    let output = run(zoder(&home.zoder_home())
        .arg("--cd")
        .arg(repo.path())
        .args(["review", "--dry-run"]));
    assert_ok(&output, "review --dry-run without -m");
    let out = stdout(&output);
    assert!(
        caps_line(&out).contains("max-diff-bytes=7000"),
        "general config: {out}"
    );

    // With -m naming the routed model, the route entry wins and says so.
    let output = run(zoder(&home.zoder_home())
        .arg("--cd")
        .arg(repo.path())
        .args(["review", "--dry-run", "-m", "qwen38"]));
    assert_ok(&output, "review --dry-run with -m qwen38");
    let out = stdout(&output);
    assert!(
        caps_line(&out).contains("max-diff-bytes=31337"),
        "route entry must win: {out}"
    );
    assert!(
        out.contains("route default"),
        "slot must be marked as a route default: {out}"
    );
}

// ---------------------------------------------------------------------------
// author model: -m > profile primary_model
// ---------------------------------------------------------------------------

#[test]
fn exec_model_cli_beats_profile_primary() {
    let home = IsolatedHome::new();
    seed_corpus(&home.zoder_home());
    let output = run(zoder(&home.zoder_home())
        .env("DEEPSEEK_API_KEY", "smoke-key")
        .env("MINIMAX_API_KEY", "smoke-key")
        .args(["init", "--profile", "standalone"]));
    assert_ok(&output, "init");

    // The engine side: one agent serving MiniMax-M3, so `-m MiniMax-M3` names
    // a configured route (otherwise the chain refuses the unknown model
    // before precedence is even consulted). Same shape as the scratch homes
    // in shared_daemon_lifecycle.rs.
    fs::write(
        home.zoder_home().join("config.toml"),
        "[acp]\ndefault_agent = \"default\"\n\n\
         [agents.default]\nmodel = \"MiniMax-M3\"\nmodel_provider = \"fake.minimax\"\n\n\
         [providers.models.\"fake.minimax\"]\nmodel = \"MiniMax-M3\"\n\
         kind = \"openai\"\nuri = \"https://gateway.example.invalid/v1\"\n",
    )
    .expect("write engine config.toml");

    // File tier: the standalone template pins deepseek-chat.
    let output = run(zoder(&home.zoder_home())
        .env("DEEPSEEK_API_KEY", "smoke-key")
        .env("MINIMAX_API_KEY", "smoke-key")
        .args(["exec", "--dry-run", "smoke"]));
    assert_ok(&output, "exec --dry-run without -m");
    let out = stdout(&output);
    assert!(
        out.contains("model=deepseek-chat"),
        "profile primary must resolve: {out}"
    );

    // CLI tier: -m wins over the profile pin.
    let output = run(zoder(&home.zoder_home())
        .env("DEEPSEEK_API_KEY", "smoke-key")
        .env("MINIMAX_API_KEY", "smoke-key")
        .args(["exec", "--dry-run", "-m", "MiniMax-M3", "smoke"]));
    assert_ok(&output, "exec --dry-run with -m");
    let out = stdout(&output);
    assert!(
        out.contains("model=MiniMax-M3"),
        "CLI -m must beat the profile pin: {out}"
    );
}

// ---------------------------------------------------------------------------
// unknown key in config.json at the operator surface
// ---------------------------------------------------------------------------

#[test]
fn config_validate_names_unknown_key_in_base_profile() {
    let home = IsolatedHome::new();
    fs::write(
        home.zoder_home().join("config.json"),
        "{\"zzz_unknown_key\": 1}\n",
    )
    .expect("write config.json");
    let output = run(zoder(&home.zoder_home()).args(["config", "--validate"]));
    assert!(
        !output.status.success(),
        "config --validate must fail on an unknown base key\nstdout:\n{}\nstderr:\n{}",
        stdout(&output),
        stderr(&output)
    );
    let combined = stdout(&output) + &stderr(&output);
    assert!(
        combined.contains("zzz_unknown_key"),
        "must name the key: {combined}"
    );
    assert!(
        combined.contains("unknown field"),
        "must say unknown field: {combined}"
    );
}
