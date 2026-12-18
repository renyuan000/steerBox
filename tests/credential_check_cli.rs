use serde_json::json;
use std::{fs, io::ErrorKind, net::TcpListener, process::Command};

const MODEL: &str = "fixture/selected";
const REFERENCE: &str = "STEERBOX_SYNTHETIC_CHECK_SELECTED";
const VALUE: &str = "fixture-value-never-print";

fn check(model: &str, value: Option<&str>, expected: &str) {
    fs::create_dir_all("/temp/steerbox").unwrap();
    let directory = tempfile::Builder::new()
        .prefix("credential-check-")
        .tempdir_in("/temp/steerbox")
        .unwrap();
    let root = directory.path();
    let path = root.join("config.json");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let endpoint = format!("https://{}/v1", listener.local_addr().unwrap());
    let profile = |id: &str, name: &str| {
        json!({
            "model_id": id,
            "provider": "fixture",
            "endpoint": endpoint,
            "auth_ref": format!("env:{name}"),
            "capabilities": ["text"]
        })
    };
    let mut no_reference = profile("fixture/no-reference", "STEERBOX_UNUSED_REFERENCE");
    no_reference.as_object_mut().unwrap().remove("auth_ref");
    let config = json!({
        "schema_version": 1,
        "project_ref": root.file_name().unwrap().to_str().unwrap(),
        "data_root": root,
        "model_profiles": [
            profile("fixture/other", "STEERBOX_SYNTHETIC_CHECK_OTHER"),
            no_reference,
            profile(MODEL, REFERENCE)
        ]
    })
    .to_string();
    fs::write(&path, &config).unwrap();
    let modified =
        || [path.as_path(), root].map(|p| fs::symlink_metadata(p).unwrap().modified().unwrap());
    let before = modified();

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_steerbox"));
    cmd.env_clear()
        .current_dir(root)
        .args(["config", "check-credential"])
        .arg(&path)
        .arg(model);
    if let Some(value) = value {
        cmd.env(REFERENCE, value);
    }
    let output = cmd.output().unwrap();
    let explained = cmd.arg("--explain").output().unwrap();

    assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    assert_eq!(modified(), before);
    assert_eq!(fs::read_dir(root).unwrap().count(), 1);
    assert!(fs::symlink_metadata(&path).unwrap().is_file());
    assert_eq!(fs::read_to_string(&path).unwrap(), config);
    assert_eq!(
        output.status.code(),
        Some(if expected == "ready" { 0 } else { 1 })
    );
    assert!(output.stderr.is_empty(), "unexpected stderr for {expected}");
    let line = format!("{{\"credential\":\"{expected}\",\"network_used\":false}}\n");
    // Exact bytes exclude echoed references and values, even on error.
    assert!(
        output.stdout == line.as_bytes(),
        "unexpected JSON for {expected}"
    );
    assert_eq!(explained.status.code(), output.status.code());
    assert!(explained.stderr.is_empty());
    let explain_line = match expected {
        "missing" if model == "fixture/no-reference" => {
            b"{\"credential\":\"missing\",\"network_used\":false,\"reason\":\"reference_missing\"}\n".as_slice()
        }
        "missing" => {
            b"{\"credential\":\"missing\",\"network_used\":false,\"reason\":\"environment_missing\"}\n".as_slice()
        }
        _ => line.as_bytes(),
    };
    assert_eq!(explained.stdout, explain_line);
}

#[test]
fn selected_credential_is_ready_offline() {
    check(MODEL, Some(VALUE), "ready");
}

#[test]
fn unset_credential_is_missing() {
    check(MODEL, None, "missing");
}

#[test]
fn absent_reference_is_missing_without_resolving_an_environment_variable() {
    check("fixture/no-reference", Some(VALUE), "missing");
}

#[test]
fn blank_or_control_character_credential_is_rejected() {
    for value in ["", "   ", "fixture-value-never-print\nsuffix"] {
        check(MODEL, Some(value), "rejected");
    }
}

#[test]
fn unknown_model_is_unavailable_even_with_a_ready_credential() {
    check("fixture/unknown-private", Some(VALUE), "unavailable");
}

#[test]
fn explain_without_a_model_is_an_argument_error_not_a_credential_result() {
    let output = Command::new(env!("CARGO_BIN_EXE_steerbox"))
        .env_clear()
        .args([
            "config",
            "check-credential",
            "fixture-private.json",
            "--explain",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(output
        .stderr
        .starts_with(b"steerbox: invalid check-credential arguments\n"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("fixture-private"));
}

#[test]
fn invalid_config_is_unavailable_without_diagnostics() {
    fs::create_dir_all("/temp/steerbox").unwrap();
    let directory = tempfile::Builder::new()
        .prefix("credential-check-invalid-config-")
        .tempdir_in("/temp/steerbox")
        .unwrap();
    let path = directory.path().join("config.json");
    fs::write(&path, b"{").unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_steerbox"));
    command
        .env_clear()
        .current_dir(directory.path())
        .args(["config", "check-credential"])
        .arg(path)
        .arg(MODEL);
    let output = command.output().unwrap();
    let explained = command.arg("--explain").output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stderr.is_empty());
    assert_eq!(
        output.stdout,
        b"{\"credential\":\"unavailable\",\"network_used\":false}\n"
    );
    assert_eq!(explained.status.code(), Some(1));
    assert!(explained.stderr.is_empty());
    assert_eq!(
        explained.stdout,
        b"{\"credential\":\"unavailable\",\"network_used\":false}\n"
    );
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
}
