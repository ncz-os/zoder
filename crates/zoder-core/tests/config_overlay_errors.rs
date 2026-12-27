use std::fs;
use std::path::Path;
use zoder_core::config::{Config, PLACEHOLDER_PROVIDER_HOST};
use zoder_test_support::IsolatedHome;

fn write_config_json(home: &Path, body: &serde_json::Value) {
    fs::write(
        home.join("config.json"),
        serde_json::to_string(body).unwrap(),
    )
    .unwrap();
}

fn load_with_validation(
    modify: impl FnOnce(&mut serde_json::Value),
    files: &[(&str, &str)],
) -> anyhow::Result<Config> {
    let home = IsolatedHome::new();
    let zoder_home = home.zoder_home();
    let mut v = {
        let cfg = Config::default_provider(&zoder_home);
        serde_json::to_value(&cfg).unwrap()
    };
    modify(&mut v);
    write_config_json(&zoder_home, &v);
    for (name, body) in files {
        fs::write(zoder_home.join(name), body).unwrap();
    }
    let cfg = Config::load_unvalidated_from(&zoder_home)?;
    let errors = cfg.validate();
    if !errors.is_empty() {
        anyhow::bail!(errors.join("; "))
    }
    Ok(cfg)
}

#[test]
fn error_duplicate_provider_id_across_overlays() {
    let result = load_with_validation(
        |v| {
            v["providers"] = serde_json::json!([
                {
                    "id": "dup-id",
                    "kind": "openai-chat",
                    "base_url": "https://a.example.com/v1",
                    "auth": {"type": "none"}
                }
            ]);
        },
        &[(
            "config.aaa.toml",
            r#"
[[providers]]
id = "dup-id"
kind = "openai-chat"
base_url = "https://b.example.com/v1"
auth = { type = "none" }
"#,
        )],
    );

    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(err.contains("duplicate provider id \"dup-id\""));
    assert!(err.contains("contributed by base and aaa"));
}

#[test]
fn error_missing_default_provider_in_overlay() {
    let result = load_with_validation(
        |_v| {},
        &[(
            "config.aaa.toml",
            r#"
[profile]
default = true
default_provider = "non-existent"
"#,
        )],
    );

    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(err.contains("overlay aaa sets default_provider \"non-existent\""));
    assert!(err.contains("no provider with that id is contributed"));
}

#[test]
fn error_multiple_default_profiles() {
    let result = load_with_validation(
        |_v| {},
        &[
            ("config.aaa.toml", "[profile]\ndefault = true\n"),
            ("config.bbb.toml", "[profile]\ndefault = true\n"),
        ],
    );

    assert!(result.is_err());
    let err = result.unwrap_err().to_string();
    assert!(err.contains("2 vendor overlays set [profile].default = true"));
}

#[test]
fn test_placeholder_host_filtering_in_real_provider() -> anyhow::Result<()> {
    let home = IsolatedHome::new();
    let zoder_home = home.zoder_home();
    let cfg = Config::default_provider(&zoder_home);

    // The default provider has the placeholder host.
    // It should be filtered out by real_provider_for_model.
    assert!(cfg.real_provider_for_model("any-model").is_none());

    // Now add a real provider.
    let mut v = serde_json::to_value(&cfg).unwrap();
    v["providers"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({
            "id": "real-provider",
            "kind": "openai-chat",
            "base_url": "https://real.example.com/v1",
            "auth": {"type": "none"},
            "serves": ["real-model"]
        }));
    write_config_json(&zoder_home, &v);
    let cfg = Config::load_unvalidated_from(&zoder_home)?;
    let errors = cfg.validate();
    if !errors.is_empty() {
        anyhow::bail!(errors.join("; "))
    }
    let cfg = cfg;

    assert_eq!(
        cfg.real_provider_for_model("real-model").unwrap().id,
        "real-provider"
    );
    assert!(cfg.real_provider_for_model("other-model").is_none());
    Ok(())
}
