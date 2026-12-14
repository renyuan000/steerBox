#[path = "../src/profile_cli.rs"]
mod profile_cli;

use serde_json::{json, Value};
use std::fs;

fn inspect(profiles: Vec<Value>) -> (Result<(), Box<dyn std::error::Error>>, Vec<u8>) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("profiles.json");
    fs::write(
        &path,
        json!({
            "schema_version": 1,
            "project_ref": "profile-fixture",
            "data_root": "/temp/steerbox/profile-fixture",
            "model_profiles": profiles,
        })
        .to_string(),
    )
    .unwrap();
    let mut output = Vec::new();
    let result = profile_cli::write_profiles([path.display().to_string()].into_iter(), &mut output);
    (result, output)
}

fn relay() -> Value {
    json!({
        "model_id": "relay-a/sonnet",
        "wire_model": "vendor/sonnet:stable",
        "provider": "relay-a",
        "endpoint_protocol": "anthropic-messages",
        "endpoint": "https://relay.invalid/private-route",
        "auth_ref": "env:SYNTHETIC_PROFILE_REFERENCE",
        "capabilities": ["text", "tool_calling"],
    })
}

#[test]
fn invalid_token_limit_is_rejected_before_loading_configuration() {
    let args = [
        "missing-config",
        "--expect",
        "unset",
        "--set",
        "private-invalid-value",
    ];
    let error = profile_cli::token_limit(args.into_iter().map(str::to_owned)).unwrap_err();
    assert_eq!(
        error.to_string(),
        "expected config token-limit <config.json> [--expect <unset|N> --set <N>]"
    );
}

#[test]
fn shared_safe_id_only_allows_namespaces_for_models() {
    use profile_cli::safe_id;
    assert!(safe_id("relay-a/vendor/model.v2:stable", true));
    assert!(!safe_id("relay-a/vendor/model.v2:stable", false));
    assert!(safe_id(&"a".repeat(128), false));
    for value in [
        "relay/Env:PRIVATE",
        "relay/model:keychain:PRIVATE",
        "relay/secret-ref:PRIVATE",
        "relay/https://example.invalid",
        "relay//model",
        "../model",
        "relay/model?key=PRIVATE",
    ] {
        assert!(!safe_id(value, true));
    }
}

#[test]
fn lists_only_requested_metadata_with_runtime_defaults() {
    let legacy = json!({
        "model_id": "relay-b/sonnet",
        "provider": "relay-b",
        "endpoint": "https://second.invalid/other-route",
    });
    let (result, output) = inspect(vec![relay(), legacy]);
    result.unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&output).unwrap(),
        json!([
            {
                "model_id": "relay-a/sonnet",
                "wire_model": "vendor/sonnet:stable",
                "protocol": "anthropic-messages",
                "provider": "relay-a",
                "credential_ref_configured": true,
                "capabilities": ["text", "tool_calling"],
            },
            {
                "model_id": "relay-b/sonnet",
                "wire_model": "relay-b/sonnet",
                "protocol": "openai-compatible-chat",
                "provider": "relay-b",
                "credential_ref_configured": false,
                "capabilities": [],
            },
        ])
    );
}

#[test]
fn rejects_unsafe_labels_before_printing_any_profile() {
    for (field, value) in [
        ("model_id", json!("relay-b/../sonnet")),
        ("wire_model", json!("/absolute/model")),
        ("wire_model", json!("https://relay.invalid/model")),
        ("provider", json!("bad\nprovider")),
        ("provider", json!("x".repeat(129))),
        ("capabilities", json!(["text", "env:PRIVATE_LABEL"])),
        ("capabilities", json!(["sk-synthetic-secret"])),
    ] {
        let mut invalid = relay();
        invalid["model_id"] = json!("relay-b/sonnet");
        invalid[field] = value;
        let (result, output) = inspect(vec![relay(), invalid]);
        assert_eq!(result.unwrap_err().to_string(), "unsafe profile metadata");
        assert!(output.is_empty());
    }
}

#[test]
fn echoed_reference_and_config_errors_have_static_diagnostics() {
    let mut duplicate_reference = relay();
    duplicate_reference["auth_ref"] = json!("synthetic_label");
    duplicate_reference["capabilities"] = json!(["synthetic_label"]);
    let (result, output) = inspect(vec![duplicate_reference]);
    assert_eq!(result.unwrap_err().to_string(), "unsafe profile metadata");
    assert!(output.is_empty());

    let mut invalid = relay();
    invalid["endpoint_protocol"] = json!("synthetic-private-protocol");
    let (result, output) = inspect(vec![invalid]);
    assert_eq!(
        result.unwrap_err().to_string(),
        "cannot load or validate configuration"
    );
    assert!(output.is_empty());
}

#[test]
fn rejects_missing_and_extra_arguments() {
    for args in [vec![], vec!["ignored".into(), "extra".into()]] {
        assert_eq!(
            profile_cli::profiles(args.into_iter())
                .unwrap_err()
                .to_string(),
            "expected exactly one config path"
        );
    }
}

#[test]
fn cli_lists_without_credentials_and_rejects_bad_config_without_echo() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("private-filename.json");
    let run = || {
        std::process::Command::new(env!("CARGO_BIN_EXE_steerbox"))
            .env_clear()
            .args(["config", "profiles"])
            .arg(&path)
            .output()
            .unwrap()
    };
    let mut config = json!({
        "schema_version": 1,
        "project_ref": "profile-fixture",
        "data_root": "/temp/steerbox/profile-fixture",
        "model_profiles": [relay()],
    });
    fs::write(&path, config.to_string()).unwrap();
    let output = run();
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    assert_eq!(output.stdout, inspect(vec![relay()]).1);

    config["model_profiles"][0]["endpoint_protocol"] = json!("private-protocol");
    fs::write(&path, config.to_string()).unwrap();
    let output = run();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("cannot load or validate configuration"));
    for marker in ["private-", "relay.invalid", "SYNTHETIC_PROFILE_REFERENCE"] {
        assert!(!error.contains(marker));
    }
}
