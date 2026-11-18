//! FB190: configuration precedence + documentation drift (zoder, base master).
//!
//! Tests only: no production code is touched. Every case drives the real
//! public API (`Config::load_unvalidated_from`, `EngineModelRegistry`,
//! `PromptConfig`, the env readers) or the real on-disk load path — never a
//! restatement of the rules.
//!
//! Precedence under test (highest first):
//! * `request_timeout_s` (u64): `--request-timeout` > zoder models entry >
//!   engine profile > global key > `ZODER_TIMEOUT_S` > 120. The CLI tier is
//!   composed in the binary-private `effective_request_timeout_s_for_model`
//!   and is already pinned by the in-repo unit tests in
//!   `zoder-cli/src/main.rs` (`cli_request_timeout_flag_wins_over_a_per_model_value`,
//!   `per_model_request_timeout_wins_over_global_config`,
//!   `absent_per_model_request_timeout_falls_back_to_global_then_env_then_default`,
//!   …); this file pins the public-API tiers (models entry, engine profile,
//!   env parse, built-in default) and the suite runs those unit tests too
//!   (see the FB190 summary entry). The tier-4 composition itself
//!   (global key > `ZODER_TIMEOUT_S` > 120) lives in the binary-private
//!   `effective_request_timeout_s_for_model` and is pinned there, not here.
//! * prompt `master` (bool): `ZODER_PROMPT_MASTER` > config key > false.
//! * `primary_model` (String): overlay default-claimer > overlay
//!   alphabetical-last > base file > absent (None).
//! * `[deployment].mode` (enum): file > standalone default.
//! * `[review]` caps (usize): `review.toml` > overlay `[review]` > base.
//!   (The CLI tier for caps rides the real binary in
//!   `zoder-cli/tests/config_precedence_20261105.rs`.)

use std::fs;
use std::path::{Path, PathBuf};
use zoder_core::config::DeploymentMode;
use zoder_core::{
    request_timeout_s_from_env, Config, EngineModelRegistry, PromptConfig,
    DEFAULT_REQUEST_TIMEOUT_S, MASTER_PROMPT_ENV,
};
use zoder_test_support::IsolatedHome;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
}

fn write_config_json(home: &Path, body: &serde_json::Value) {
    fs::write(
        home.join("config.json"),
        serde_json::to_string(body).unwrap(),
    )
    .unwrap();
}

fn base_json(home: &Path) -> serde_json::Value {
    let cfg = Config::default_provider(home);
    serde_json::to_value(&cfg).unwrap()
}

/// `config.json` = `default_provider` serialization with `mutate` applied,
/// loaded back through the real load path (overlays + review file included).
fn load_with(modify: impl FnOnce(&mut serde_json::Value), files: &[(&str, &str)]) -> Config {
    let home = IsolatedHome::new();
    let zoder_home = home.zoder_home();
    let mut v = base_json(&zoder_home);
    modify(&mut v);
    write_config_json(&zoder_home, &v);
    for (name, body) in files {
        fs::write(zoder_home.join(name), body).unwrap();
    }
    Config::load_unvalidated_from(&zoder_home).unwrap()
}

// ---------------------------------------------------------------------------
// request_timeout_s (u64): model entry > global > env > default
// ---------------------------------------------------------------------------

#[test]
fn timeout_model_entry_beats_global_config() {
    let cfg = load_with(
        |v| {
            v["request_timeout_s"] = serde_json::json!(120);
            v["models"] = serde_json::json!({
                "slow-alias": {"model": "slow-model", "request_timeout_s": 600},
                "plain-alias": {"model": "plain-model"},
            });
        },
        &[],
    );
    assert_eq!(cfg.request_timeout_s, Some(120));
    assert_eq!(cfg.model_request_timeout_s("slow-model"), Some(600));
    assert_eq!(cfg.model_request_timeout_s("plain-model"), None);
    assert_eq!(cfg.model_request_timeout_s("unknown-model"), None);
}

#[test]
fn timeout_env_tier_parses_and_rejects_garbage() {
    let mut env = zoder_test_support::EnvGuard::new();
    env.set("ZODER_TIMEOUT_S", "55");
    assert_eq!(request_timeout_s_from_env(), Some(55));
    env.set("ZODER_TIMEOUT_S", "bogus");
    assert_eq!(request_timeout_s_from_env(), None);
    env.set("ZODER_TIMEOUT_S", "");
    assert_eq!(request_timeout_s_from_env(), None);
    env.unset("ZODER_TIMEOUT_S");
    assert_eq!(request_timeout_s_from_env(), None);
    assert_eq!(DEFAULT_REQUEST_TIMEOUT_S, 120);
}

#[test]
fn timeout_engine_profile_tier_prefers_the_selected_route() {
    let registry = EngineModelRegistry::from_toml(
        r#"
[providers.models.custom.other]
model = "model-a"
request_timeout_s = 900
[providers.models.custom.reviewer]
model = "model-a"
request_timeout_s = 600
[providers.models.custom.fast]
model = "model-b"
[agents.reviewer]
model_provider = "custom.reviewer"
"#,
    )
    .unwrap();
    assert_eq!(
        registry.request_timeout_s_for_model("model-a", None),
        Some(600)
    );
    assert_eq!(registry.request_timeout_s_for_model("model-b", None), None);
    assert_eq!(
        registry.request_timeout_s_for_model("no-such-model", None),
        None
    );
}

// ---------------------------------------------------------------------------
// prompt master (bool): env > file > default
// ---------------------------------------------------------------------------

#[test]
fn prompt_master_env_beats_file() {
    // NOTE: no IsolatedHome in this test — both it and EnvGuard hold the
    // process-wide env lock, which is not re-entrant. PromptConfig needs no
    // home directory.
    let mut env = zoder_test_support::EnvGuard::new();
    assert_eq!(MASTER_PROMPT_ENV, "ZODER_PROMPT_MASTER");
    for (file, var, want) in [
        (true, Some("1"), true),
        (false, Some("1"), true),
        (true, Some("0"), false),
        (false, Some("0"), false),
        (true, Some("bogus"), true),
        (false, Some("bogus"), false),
        (true, None, true),
        (false, None, false),
    ] {
        match var {
            Some(value) => env.set(MASTER_PROMPT_ENV, value),
            None => env.unset(MASTER_PROMPT_ENV),
        };
        let cfg = PromptConfig {
            master: file,
            master_version: None,
        };
        assert_eq!(cfg.master_enabled(), want, "file={file} env={var:?}");
    }
}

#[test]
fn prompt_master_defaults_off() {
    // No home directory is touched: the default is structural, not environmental.
    let cfg = Config::default_provider(Path::new("/tmp/fb190-prompt-default-probe"));
    assert!(!cfg.prompt.master);
}

// ---------------------------------------------------------------------------
// primary_model (String): overlay default-claimer > overlay last > file > none
// ---------------------------------------------------------------------------

#[test]
fn primary_model_default_claiming_overlay_wins() {
    let home = IsolatedHome::new();
    let zoder_home = home.zoder_home();
    // NOTE: a `[profile]`-only overlay without `default = true` and without
    // any of [[providers]]/[deployment]/[context]/[budget]/[review]/
    // [model_families] is rejected as contributing nothing, so the
    // non-default overlay carries a stub families entry (exactly the
    // documented "families-only overlay is meaningful" shape).
    fs::write(
        zoder_home.join("config.aaa.toml"),
        "[profile]\nprimary_model = \"m-alpha\"\n[model_families]\n\"zzz/*\" = \"zzz\"\n",
    )
    .unwrap();
    fs::write(
        zoder_home.join("config.bbb.toml"),
        "[profile]\ndefault = true\nprimary_model = \"m-default\"\n",
    )
    .unwrap();
    let cfg = Config::load_unvalidated_from(&zoder_home).unwrap();
    assert_eq!(cfg.primary_model.as_deref(), Some("m-default"));
}

#[test]
fn primary_model_falls_back_to_alphabetical_last_without_a_default() {
    let home = IsolatedHome::new();
    let zoder_home = home.zoder_home();
    // Both overlays contribute (stub families entries) but neither claims
    // `default`, so the alphabetically-last one that sets the key wins.
    fs::write(
        zoder_home.join("config.aaa.toml"),
        "[profile]\nprimary_model = \"m-alpha\"\n[model_families]\n\"zzz/*\" = \"zzz\"\n",
    )
    .unwrap();
    fs::write(
        zoder_home.join("config.bbb.toml"),
        "[profile]\nprimary_model = \"m-beta\"\n[model_families]\n\"zzz/*\" = \"zzz\"\n",
    )
    .unwrap();
    let cfg = Config::load_unvalidated_from(&zoder_home).unwrap();
    assert_eq!(cfg.primary_model.as_deref(), Some("m-beta"));
}

#[test]
fn primary_model_absent_without_any_pin() {
    let cfg = load_with(|_| {}, &[]);
    assert_eq!(cfg.primary_model, None);
}

#[test]
fn primary_model_overlay_beats_base_file_value() {
    // Base config.json pins m-base; an overlay pins m-overlay: the overlay
    // wins (apply_overlays_filtered unconditionally overwrites primary_model).
    let cfg = load_with(
        |v| {
            v["primary_model"] = serde_json::json!("m-base");
        },
        &[(
            "config.oo.toml",
            "[profile]\nprimary_model = \"m-overlay\"\n[model_families]\n\"zzz/*\" = \"zzz\"\n",
        )],
    );
    assert_eq!(cfg.primary_model.as_deref(), Some("m-overlay"));
}

// ---------------------------------------------------------------------------
// deployment mode (enum): file > standalone default
// ---------------------------------------------------------------------------

#[test]
fn deployment_mode_file_beats_standalone_default() {
    let base = load_with(|_| {}, &[]);
    assert_eq!(base.deployment.mode, DeploymentMode::Standalone);
    let fleet = load_with(
        |v| {
            v["deployment"] = serde_json::json!({"mode": "fleet"});
        },
        &[],
    );
    assert!(fleet.deployment.mode.is_fleet());
}

// ---------------------------------------------------------------------------
// review caps (usize): review.toml > overlay [review] > base
// ---------------------------------------------------------------------------

#[test]
fn review_toml_wins_over_overlay_review() {
    let both = load_with(
        |_| {},
        &[
            ("config.rr.toml", "[review]\nmax_diff_bytes = 111\n"),
            ("review.toml", "[review]\nmax_diff_bytes = 222\n"),
        ],
    );
    assert_eq!(both.review.max_diff_bytes, Some(222));
    let overlay_only = load_with(
        |_| {},
        &[("config.rr.toml", "[review]\nmax_diff_bytes = 111\n")],
    );
    assert_eq!(overlay_only.review.max_diff_bytes, Some(111));
    // Overlay [review] beats a base config.json [review] value.
    let overlay_over_base = load_with(
        |v| {
            v["review"] = serde_json::json!({"max_diff_bytes": 333});
        },
        &[("config.rr.toml", "[review]\nmax_diff_bytes = 111\n")],
    );
    assert_eq!(overlay_over_base.review.max_diff_bytes, Some(111));
}

// ---------------------------------------------------------------------------
// unknown keys: base profile = hard error, overlay = ignored + recorded
// ---------------------------------------------------------------------------

#[test]
fn unknown_key_in_base_profile_is_a_hard_error_naming_the_field() {
    let home = IsolatedHome::new();
    let zoder_home = home.zoder_home();
    fs::write(zoder_home.join("config.json"), "{\"zzz_unknown_key\": 1}\n").unwrap();
    let err = Config::load_unvalidated_from(&zoder_home).unwrap_err();
    // The top-level context names the file; the serde cause names the field.
    let msg = format!("{err:?}");
    assert!(
        msg.contains("unknown field"),
        "error must say unknown field: {msg}"
    );
    assert!(
        msg.contains("zzz_unknown_key"),
        "error must name the key: {msg}"
    );
}

#[test]
fn unknown_key_in_overlay_is_ignored_but_recorded_for_validate() {
    let home = IsolatedHome::new();
    let zoder_home = home.zoder_home();
    fs::write(
        zoder_home.join("config.oo.toml"),
        "[not_a_real_table]\n\"provider-a/*\" = \"provider-a\"\n",
    )
    .unwrap();
    let cfg = Config::load_unvalidated_from(&zoder_home).unwrap();
    assert_eq!(cfg.ignored_config_files.len(), 1);
    let ignored = &cfg.ignored_config_files[0];
    assert_eq!(ignored.path.file_name().unwrap(), "config.oo.toml");
    assert!(
        ignored.error.contains("unknown field"),
        "must name the parse failure: {}",
        ignored.error
    );
    let problems = cfg.validate();
    assert!(
        problems.iter().any(|p| p.contains("config.oo.toml")),
        "validate() must surface the ignored overlay: {problems:?}"
    );
}

// ---------------------------------------------------------------------------
// doc <-> code drift, both directions
// ---------------------------------------------------------------------------

fn doc_key_table() -> Vec<String> {
    let text = fs::read_to_string(repo_root().join("docs").join("CONFIG_REFERENCE.md")).unwrap();
    let mut keys = Vec::new();
    let mut rows = text
        .lines()
        .skip_while(|l| !l.trim().starts_with("| key |"));
    rows.next(); // header
    rows.next(); // separator
    for line in rows {
        if !line.trim_start().starts_with('|') {
            break;
        }
        let cells: Vec<&str> = line.trim().trim_matches('|').split('|').collect();
        let key = cells[0].trim().trim_matches('`');
        if key != "---" && !key.is_empty() {
            keys.push(key.to_string());
        }
    }
    assert!(!keys.is_empty(), "key table must not be empty");
    keys
}

fn key_is_covered(key: &str, code: &str, template: &str) -> bool {
    if key.contains('*') {
        let fixed: Vec<&str> = key
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .filter(|s| !s.is_empty())
            .collect();
        return !fixed.is_empty() && fixed.iter().all(|seg| code.contains(seg));
    }
    if key.starts_with('[') && key.ends_with(']') && !key.contains("].") {
        let section = &key[1..key.len() - 1];
        return template.contains(&format!("[{section}]")) || code.contains(section);
    }
    if let Some((_, field)) = key.rsplit_once('.') {
        let field = field.trim_matches(|c| c == '[' || c == ']');
        let in_template = template
            .lines()
            .any(|l| l.trim_start().starts_with(&format!("{field} =")));
        let in_code =
            code.contains(&format!("pub {field}:")) || code.contains(&format!("pub {field} :"));
        return in_template || in_code;
    }
    template.contains(key) || code.contains(key)
}

#[test]
fn every_documented_key_exists_in_code_or_template() {
    let code = fs::read_to_string(repo_root().join("crates/zoder-core/src/config.rs")).unwrap()
        + &fs::read_to_string(repo_root().join("crates/zoder-core/src/budget.rs")).unwrap();
    let template = fs::read_to_string(repo_root().join("config.standalone.toml")).unwrap()
        + &fs::read_to_string(repo_root().join("config.fleet.toml")).unwrap();
    let keys = doc_key_table();
    assert!(
        keys.len() >= 30,
        "key table shrank unexpectedly: {}",
        keys.len()
    );
    let missing: Vec<&str> = keys
        .iter()
        .map(String::as_str)
        .filter(|k| !key_is_covered(k, &code, &template))
        .collect();
    assert!(
        missing.is_empty(),
        "documented keys missing from code/template: {missing:?}"
    );
}

#[test]
fn every_key_this_task_pins_is_documented() {
    let doc = fs::read_to_string(repo_root().join("docs").join("CONFIG_REFERENCE.md")).unwrap();
    for needle in [
        "request_timeout_s",
        "ZODER_TIMEOUT_S",
        "--request-timeout",
        "primary_model",
        "reviewer_model",
        "max_diff_bytes",
        "max_hunk_bytes",
        "route_defaults",
        "monthly_cap_usd",
        "[deployment].mode",
        "model_families",
        "exclude",
    ] {
        assert!(
            doc.contains(needle),
            "CONFIG_REFERENCE.md must document {needle}"
        );
    }
    // LISTED, NOT DELETED (doc gaps, not code defects): the prompt-master
    // surface (`[prompt].master`, `ZODER_PROMPT_MASTER`) and the dedicated
    // `review.toml` sizing file are real, tested config surfaces that
    // CONFIG_REFERENCE.md never names (the former appears only in
    // docs/PROMPT_EVAL.md usage; the latter only in config.rs rustdoc).
}

// ---------------------------------------------------------------------------
// shipped profiles: parse + identity
// ---------------------------------------------------------------------------

#[test]
fn standalone_and_fleet_profiles_parse_and_keep_their_identity() {
    for (vendor, fleet) in [("standalone", false), ("fleet", true)] {
        let home = IsolatedHome::new();
        let zoder_home = home.zoder_home();
        let body = fs::read_to_string(repo_root().join(format!("config.{vendor}.toml"))).unwrap();
        fs::write(zoder_home.join(format!("config.{vendor}.toml")), &body).unwrap();
        let cfg = Config::load_unvalidated_from(&zoder_home).unwrap();
        assert!(
            cfg.ignored_config_files.is_empty(),
            "{vendor}: a shipped profile must never be an ignored file: {:?}",
            cfg.ignored_config_files
        );
        assert_eq!(cfg.deployment.mode.is_fleet(), fleet);
        assert!(
            body.contains(if fleet {
                "mode = \"fleet\""
            } else {
                "mode = \"standalone\""
            }),
            "{vendor} template must declare its mode"
        );
    }
}

#[test]
fn verbatim_vendor_templates_fail_loud_instead_of_silently_idling() {
    // enterprise/ibm/microsoft/oracle are commented-out starters: the only
    // live TOML is `[profile] name = "<vendor>"`. The contribution gate
    // rejects a verbatim drop-in. Pinned contract: loud (file named), never
    // silently active — and it must NOT be an "unknown field" parse failure,
    // which would mean the template no longer matches the overlay schema.
    for vendor in ["enterprise", "ibm", "microsoft", "oracle"] {
        let home = IsolatedHome::new();
        let zoder_home = home.zoder_home();
        let body = fs::read_to_string(repo_root().join(format!("config.{vendor}.toml"))).unwrap();
        let want = format!("name = \"{vendor}\"");
        assert!(
            body.contains(&want),
            "{vendor} template must carry its profile name"
        );
        fs::write(zoder_home.join(format!("config.{vendor}.toml")), &body).unwrap();
        let err = Config::load_unvalidated_from(&zoder_home).unwrap_err();
        let msg = format!("{err:?}");
        assert!(
            msg.contains("contributes no"),
            "must be the contribution gate: {msg}"
        );
        assert!(
            msg.contains(&format!("config.{vendor}.toml")),
            "must name the file: {msg}"
        );
        assert!(
            !msg.contains("unknown field"),
            "template still matches the schema: {msg}"
        );
    }
}

#[test]
fn standalone_template_pins_deepseek_as_the_default_provider() {
    // CONFIG_REFERENCE documents `[profile] default_provider` as the routable
    // default; the standalone template sets it, and the loader must honor it.
    let body = fs::read_to_string(repo_root().join("config.standalone.toml")).unwrap();
    assert!(
        body.contains("default_provider = \"deepseek\""),
        "template drift?"
    );
    let home = IsolatedHome::new();
    let zoder_home = home.zoder_home();
    fs::write(zoder_home.join("config.standalone.toml"), &body).unwrap();
    let cfg = Config::load_unvalidated_from(&zoder_home).unwrap();
    assert_eq!(cfg.default_provider, "deepseek");
}
