#![cfg(unix)]

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{ErrorKind, Write},
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Output, Stdio},
};

const SOURCE: &str = include_str!("../docs/fixtures/empty-sum-v1/src/totals.rs");
const TARGET: &str = "src/totals.rs";
const OTHER: &str = "src/private-other.rs";
const EXPECTED: &str = "let mut total = i64::from(values[0]);\n    for &value in &values[1..] {";
const REPLACEMENT: &str = "let mut total = 0_i64;\n    for &value in values {";
const CANDIDATE: &str = "pub fn sum(values: &[i32]) -> i64 {
    let mut total = 0_i64;
    for &value in values {
        total += i64::from(value);
    }
    total
}
";

fn digest(text: &str) -> String {
    format!("sha256:{:x}", Sha256::digest(text.as_bytes()))
}

fn proposal() -> Value {
    json!({
        "decision": "complete_loop",
        "summary": "private-summary",
        "action": {
            "schema_version": 1,
            "action_id": "fix",
            "tool_id": "propose_source_patch",
            "parameters": {"path": TARGET, "expected": EXPECTED, "replacement": REPLACEMENT},
            "path_scope": {"root": "/workspace", "allowed_paths": [TARGET]},
            "verification": {"verifier_tool_id": "preview_source", "parameters": {"path": TARGET}}
        }
    })
}

fn workspace() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("src")).unwrap();
    // A redirected proposal must fail even if the other file has the same digest.
    for name in [TARGET, OTHER] {
        let path = dir.path().join(name);
        fs::write(&path, SOURCE).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    dir
}

fn run(root: &Path, command: &str, before: &str, input: &[u8]) -> Output {
    let root = root.canonicalize().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_steerbox"))
        .env_clear()
        .current_dir(&root)
        .args(["dev", command])
        .arg(&root)
        .args([TARGET, before])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let (output, sent) = std::thread::scope(|scope| {
        let writer = scope.spawn(move || stdin.write_all(input));
        (child.wait_with_output().unwrap(), writer.join().unwrap())
    });
    if let Err(error) = sent {
        assert_eq!(error.kind(), ErrorKind::BrokenPipe);
        assert!(!output.status.success());
    }
    assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
    assert_eq!(fs::read_dir(root.join("src")).unwrap().count(), 2);
    for name in [TARGET, OTHER] {
        let path = root.join(name);
        assert!(fs::symlink_metadata(&path).unwrap().is_file());
        assert_eq!(fs::read(path).unwrap(), SOURCE.as_bytes());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    for private in [
        root.to_str().unwrap(),
        "private-",
        "\u{1b}",
        "\u{202e}",
        "values[0]",
        "values[1..]",
        "0_i64",
        "for &value in values",
        "pub fn sum",
    ] {
        assert!(!stderr.contains(private), "diagnostic disclosed input");
    }
    output
}

#[test]
fn review_source_returns_only_the_reviewable_patch_and_matches_preview() {
    let dir = workspace();
    let before = digest(SOURCE);
    let after = digest(CANDIDATE);
    let input = proposal().to_string();
    let review = run(dir.path(), "review-source", &before, input.as_bytes());
    assert!(review.status.success());
    let result: Value = serde_json::from_slice(&review.stdout).unwrap();
    assert_eq!(
        result,
        json!({
            "status": "proposed", "written": false, "tests_run": false,
            "before_sha256": before, "after_sha256": after, "start_line": 2,
            "patch": {"expected": EXPECTED, "replacement": REPLACEMENT}
        })
    );

    let patch = result["patch"].to_string();
    let preview = run(dir.path(), "preview-source", &before, patch.as_bytes());
    assert!(preview.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&preview.stdout).unwrap(),
        json!({
            "status": "preview", "written": false, "tests_run": false,
            "before_sha256": before, "after_sha256": after, "start_line": 2
        })
    );
}

fn assert_rejected(output: Output, first_line: &str, case: &str) {
    assert_eq!(output.status.code(), Some(1), "{case}");
    assert!(output.stdout.is_empty(), "{case}");
    assert_eq!(
        std::str::from_utf8(&output.stderr).unwrap().lines().next(),
        Some(first_line),
        "{case}"
    );
}

fn reject(root: &Path, before: &str, input: &[u8], case: &str) {
    assert_rejected(
        run(root, "review-source", before, input),
        "steerbox: invalid source patch input",
        case,
    );
}

#[test]
fn review_source_rejects_wrong_decision_scope_and_execution_requests() {
    let dir = workspace();
    let before = digest(SOURCE);
    for case in [
        "decision",
        "extra-field",
        "write",
        "action-path",
        "extra-parameter",
        "root",
        "directory",
        "extra-path",
        "redirect",
        "verifier",
        "verifier-path",
        "verifier-extra",
    ] {
        let mut request = proposal();
        let action = &mut request["action"];
        match case {
            "decision" => request["decision"] = json!("continue_loop"),
            "extra-field" => request["approve_once"] = json!(true),
            "write" => action["tool_id"] = json!("edit_source"),
            "action-path" => action["parameters"]["path"] = json!(OTHER),
            "extra-parameter" => action["parameters"]["approved"] = json!(true),
            "root" => action["path_scope"]["root"] = json!("/private-root"),
            "directory" => action["path_scope"]["allowed_paths"] = json!(["src"]),
            "extra-path" => action["path_scope"]["allowed_paths"] = json!([TARGET, OTHER]),
            "redirect" => {
                action["parameters"]["path"] = json!(OTHER);
                action["path_scope"]["allowed_paths"] = json!([OTHER]);
                action["verification"]["parameters"]["path"] = json!(OTHER);
            }
            "verifier" => action["verification"]["verifier_tool_id"] = json!("edit_source"),
            "verifier-path" => action["verification"]["parameters"]["path"] = json!(OTHER),
            "verifier-extra" => action["verification"]["parameters"]["run"] = json!(true),
            _ => unreachable!(),
        }
        reject(dir.path(), &before, request.to_string().as_bytes(), case);
    }
    let input = proposal().to_string();
    assert_rejected(
        run(
            dir.path(),
            "review-source",
            &digest(CANDIDATE),
            input.as_bytes(),
        ),
        "steerbox: source path or version unavailable",
        "stale digest",
    );
}

#[test]
fn review_source_rejects_duplicate_nested_keys_before_normalization() {
    let dir = workspace();
    let before = digest(SOURCE);
    let valid = proposal().to_string();
    // Both copies are valid: first-wins and last-wins parsers would both accept.
    for (key, value) in [
        ("tool_id", json!("propose_source_patch")),
        ("expected", json!(EXPECTED)),
        ("replacement", json!(REPLACEMENT)),
        ("allowed_paths", json!([TARGET])),
        ("verifier_tool_id", json!("preview_source")),
        ("path", json!(TARGET)),
    ] {
        let field = format!(r#""{key}":{value}"#);
        let positions: Vec<_> = valid.match_indices(&field).collect();
        assert_eq!(positions.len(), if key == "path" { 2 } else { 1 });
        for (index, _) in positions {
            let mut duplicate = valid.clone();
            duplicate.insert_str(index, &format!("{field},"));
            reject(dir.path(), &before, duplicate.as_bytes(), key);
        }
    }

    let mut escaped = valid;
    let index = escaped.find(r#""expected":"#).unwrap();
    escaped.insert_str(index, &format!(r#""\u0065xpected":{},"#, json!(EXPECTED)));
    assert_eq!(serde_json::from_str::<Value>(&escaped).unwrap(), proposal());
    reject(dir.path(), &before, escaped.as_bytes(), "escaped duplicate");
}

#[test]
fn review_source_rejects_empty_summary_and_unsafe_text() {
    let dir = workspace();
    let before = digest(SOURCE);
    let mut empty = proposal();
    empty["summary"] = json!("");
    reject(
        dir.path(),
        &before,
        empty.to_string().as_bytes(),
        "empty summary",
    );

    for (case, text) in [
        ("synthetic password", "password=private-fake"),
        ("escape", "private-\u{1b}[31m"),
        ("bidi override", "private-\u{202e}abc"),
    ] {
        let mut summary = proposal();
        summary["summary"] = json!(text);
        reject(
            dir.path(),
            &before,
            summary.to_string().as_bytes(),
            &format!("{case} in summary"),
        );
        let mut patch = proposal();
        patch["action"]["parameters"]["replacement"] = json!(text);
        reject(
            dir.path(),
            &before,
            patch.to_string().as_bytes(),
            &format!("{case} in replacement"),
        );
    }
}

#[test]
fn review_source_rejects_oversized_input_and_invalid_utf8() {
    let dir = workspace();
    let before = digest(SOURCE);
    // Truncating at 64 KiB would still leave a valid proposal.
    let mut oversized = proposal().to_string().into_bytes();
    oversized.resize(64 * 1024 + 1, b' ');
    reject(dir.path(), &before, &oversized, "over 64 KiB");

    let valid = proposal().to_string();
    let index = valid.find("private-summary").unwrap();
    let mut invalid = valid.into_bytes();
    invalid.insert(index, 0xff);
    reject(dir.path(), &before, &invalid, "invalid UTF-8 in summary");
}
