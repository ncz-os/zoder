//! Keep docs/CONFIG_REFERENCE.md aligned with the hook-only accessors in
//! config.rs.
//!
//! `ProfileDefaults` carries several unwired hooks (`terse_io`,
//! `fleet_pull_updates`, `cost_backstop_monthly_usd`,
//! `reviewer_pool_default`) that are intentionally not consulted by any
//! production path. The config reference lists them in a dedicated
//! "Unwired hooks" section, each entry naming the accessor function in
//! `crates/zoder-core/src/config.rs`. This test pins that agreement in both
//! directions: every hook-only accessor documented in config.rs appears in
//! the reference's unwired list, and every name listed there resolves to a
//! `pub fn` in config.rs.

use std::fs;

const DOC_PATH: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../docs/CONFIG_REFERENCE.md"
);
const CONFIG_RS_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../zoder-core/src/config.rs");
const HOOK_SECTION: &str = "## Unwired hooks";

fn collect_hook_only_fns(config_rs: &str) -> Vec<String> {
    let lines: Vec<&str> = config_rs.lines().collect();
    let mut names = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        if lines[i]
            .trim()
            .contains("Hook only: no production path consults this today.")
        {
            // Scan forward past doc-comment lines until the fn signature.
            let mut j = i + 1;
            while j < lines.len() && lines[j].trim_start().starts_with("///") {
                j += 1;
            }
            if j < lines.len() {
                if let Some(name) = lines[j].trim().strip_prefix("pub fn ") {
                    if let Some(name) = name.split('(').next() {
                        names.push(name.trim().to_string());
                    }
                }
            }
        }
        i += 1;
    }
    names
}

fn unwired_list_names(doc: &str) -> Vec<String> {
    let start = doc
        .lines()
        .position(|line| line.trim() == HOOK_SECTION)
        .expect("docs/CONFIG_REFERENCE.md must have an '## Unwired hooks' section");
    let mut names = Vec::new();
    for line in doc.lines().skip(start + 1) {
        if line.starts_with("## ") {
            break;
        }
        if let Some(rest) = line.strip_prefix("- `") {
            if let Some(name) = rest.split('`').next() {
                names.push(name.trim().to_string());
            }
        }
    }
    names
}

#[test]
fn every_hook_only_accessor_is_listed_in_the_reference() {
    let config_rs = fs::read_to_string(CONFIG_RS_PATH)
        .unwrap_or_else(|e| panic!("cannot read {CONFIG_RS_PATH}: {e}"));
    let doc =
        fs::read_to_string(DOC_PATH).unwrap_or_else(|e| panic!("cannot read {DOC_PATH}: {e}"));
    let listed = unwired_list_names(&doc);
    let mut missing = Vec::new();
    for name in collect_hook_only_fns(&config_rs) {
        if !listed.contains(&name) {
            missing.push(name);
        }
    }
    assert!(
        missing.is_empty(),
        "config.rs marks these accessors hook-only but docs/CONFIG_REFERENCE.md \
         '## Unwired hooks' does not list them: {missing:?}"
    );
}

#[test]
fn every_listed_unwired_hook_resolves_to_a_pub_fn_in_config_rs() {
    let config_rs = fs::read_to_string(CONFIG_RS_PATH)
        .unwrap_or_else(|e| panic!("cannot read {CONFIG_RS_PATH}: {e}"));
    let doc =
        fs::read_to_string(DOC_PATH).unwrap_or_else(|e| panic!("cannot read {DOC_PATH}: {e}"));
    let mut stale = Vec::new();
    for name in unwired_list_names(&doc) {
        if !config_rs.contains(&format!("pub fn {name}(")) {
            stale.push(name);
        }
    }
    assert!(
        stale.is_empty(),
        "docs/CONFIG_REFERENCE.md '## Unwired hooks' lists names with no \
         `pub fn` in crates/zoder-core/src/config.rs: {stale:?}"
    );
}

#[test]
fn fleet_pull_updates_is_listed_with_its_accessor() {
    let doc =
        fs::read_to_string(DOC_PATH).unwrap_or_else(|e| panic!("cannot read {DOC_PATH}: {e}"));
    let listed = unwired_list_names(&doc);
    assert!(
        listed.contains(&"fleet_pull_updates".to_string()),
        "docs/CONFIG_REFERENCE.md '## Unwired hooks' must list fleet_pull_updates: {listed:?}"
    );
    assert!(
        doc.contains("config.rs:ProfileDefaults::fleet_pull_updates"),
        "the fleet_pull_updates entry must point to config.rs:ProfileDefaults::fleet_pull_updates"
    );
}
