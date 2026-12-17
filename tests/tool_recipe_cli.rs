use serde_json::Value;
use std::fs;
use std::process::{Command, Output};

fn query(directory: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_steerbox"))
        .env_clear()
        .current_dir(directory)
        .args(["tool", "recipe"])
        .args(args)
        .output()
        .expect("recipe command starts")
}

#[test]
fn shell_recipe_cli_returns_readable_versioned_guidance_without_config() {
    let directory = tempfile::tempdir().unwrap();
    let output = query(directory.path(), &["shell-safe-quoting"]);
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let recipe: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(recipe["recipe_id"], "shell-safe-quoting");
    assert_eq!(recipe["version"], 1);
    assert_eq!(recipe["scope"], "posix-shell-word");
    assert!(recipe["tool_id"].is_null());
    assert_eq!(recipe["execution_authorized"], false);
    assert!(recipe["safe_usage"].as_str().unwrap().contains("argv"));
    for field in [
        "examples",
        "known_pitfalls",
        "preflight_checks",
        "postflight_checks",
    ] {
        assert!(!recipe[field].as_array().unwrap().is_empty());
    }
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
}

#[test]
fn recipe_query_does_not_read_paths_or_echo_unknown_identifiers() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("private-input");
    fs::write(&path, "synthetic-private-content").unwrap();
    for id in [
        path.to_str().unwrap(),
        "unknown-identifier",
        "$(touch injected)",
    ] {
        let output = query(directory.path(), &[id]);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(error.contains("unknown tool recipe"));
        assert!(!error.contains(id));
        assert!(!error.contains("synthetic-private-content"));
    }
    assert_eq!(fs::read(&path).unwrap(), b"synthetic-private-content");
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
}

#[test]
fn recipe_query_rejects_missing_and_extra_arguments() {
    let directory = tempfile::tempdir().unwrap();
    for (args, error) in [
        (Vec::<&str>::new(), "missing recipe id"),
        (
            vec!["shell-safe-quoting", "extra"],
            "unexpected tool recipe argument",
        ),
    ] {
        let output = query(directory.path(), &args);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8(output.stderr).unwrap().contains(error));
    }
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
}

#[test]
fn reading_recipe_does_not_register_a_shell_capability() {
    let directory = tempfile::tempdir().unwrap();
    assert!(query(directory.path(), &["shell-safe-quoting"])
        .status
        .success());
    let output = Command::new(env!("CARGO_BIN_EXE_steerbox"))
        .env_clear()
        .current_dir(directory.path())
        .args(["tool", "search", "shell"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8(output.stdout)
        .unwrap()
        .contains("no matching tools"));
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
}
