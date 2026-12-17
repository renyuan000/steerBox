#![cfg(unix)]

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::{ErrorKind, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::Path,
    process::{Command, Output, Stdio},
    time::SystemTime,
};

const TOTALS: &str = "src/totals.rs";
const UNITS: &str = "src/units.rs";
const SUM: &str = "pub fn sum(values: &[i32]) -> i64 {\n    i64::from(values[0])\n}\n";
const SCALE: &str = "pub const SCALE: u32 = 10;\n";
const EXPECTED: &str = "i64::from(values[0])";
const REPLACEMENT: &str = "values.iter().copied().map(i64::from).sum()";
const SUMMARY: &str = "private-review-summary";

fn digest(text: &str) -> String {
    format!("sha256:{:x}", Sha256::digest(text.as_bytes()))
}

fn proposal(path: &str, expected: &str, replacement: &str) -> Value {
    json!({
        "decision": "complete_loop", "summary": SUMMARY,
        "action": {
            "schema_version": 1, "action_id": "fix", "tool_id": "propose_source_patch",
            "parameters": {"path": path, "expected": expected, "replacement": replacement},
            "path_scope": {"root": "/workspace", "allowed_paths": [path]},
            "verification": {"verifier_tool_id": "preview_source", "parameters": {"path": path}}
        }
    })
}

type Snapshot = BTreeMap<String, (Vec<u8>, u64, u32, SystemTime)>;

fn snapshot(root: &Path) -> Snapshot {
    assert_eq!(fs::read_dir(root).unwrap().count(), 1);
    let src = root.join("src");
    assert!(fs::symlink_metadata(&src).unwrap().is_dir());
    fs::read_dir(src)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let meta = fs::symlink_metadata(entry.path()).unwrap();
            assert!(meta.is_file());
            let name = entry.file_name().into_string().unwrap();
            let bytes = fs::read(entry.path()).unwrap();
            let state = (bytes, meta.ino(), meta.mode(), meta.modified().unwrap());
            (name, state)
        })
        .collect()
}

fn run(args: &[&str], input: &str) -> Output {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    fs::create_dir(root.join("src")).unwrap();
    for (path, text) in [(TOTALS, SUM), (UNITS, SCALE)] {
        let file = root.join(path);
        fs::write(&file, text).unwrap();
        fs::set_permissions(file, fs::Permissions::from_mode(0o600)).unwrap();
    }
    let before = snapshot(&root);
    let mut child = Command::new(env!("CARGO_BIN_EXE_steerbox"))
        .env_clear()
        .current_dir(&root)
        .args(["dev", "review-source-set"])
        .arg(&root)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let sent = child.stdin.take().unwrap().write_all(input.as_bytes());
    let output = child.wait_with_output().unwrap();
    if let Err(error) = sent {
        assert_eq!(error.kind(), ErrorKind::BrokenPipe);
        assert!(!output.status.success());
    }
    assert_eq!(snapshot(&root), before);
    let stderr = std::str::from_utf8(&output.stderr).unwrap();
    for private in [
        root.to_str().unwrap(),
        SUMMARY,
        "pub fn sum",
        "pub const SCALE",
        EXPECTED,
        REPLACEMENT,
    ] {
        assert!(!stderr.contains(private), "diagnostic disclosed input");
    }
    output
}

#[test]
fn review_source_set_returns_a_flat_proposal_for_either_selected_file() {
    let sum = digest(SUM);
    let scale = digest(SCALE);
    let args = ["--source", TOTALS, &sum, "--source", UNITS, &scale];
    for (path, source, candidate, expected, replacement, line) in [
        (
            TOTALS,
            SUM,
            "pub fn sum(values: &[i32]) -> i64 {\n    values.iter().copied().map(i64::from).sum()\n}\n",
            EXPECTED,
            REPLACEMENT,
            2,
        ),
        (UNITS, SCALE, "pub const SCALE: u32 = 12;\n", "10", "12", 1),
    ] {
        let input = proposal(path, expected, replacement).to_string();
        let output = run(&args, &input);
        assert!(output.status.success(), "{path}");
        assert!(output.stderr.is_empty(), "{path}");
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stdout).unwrap(),
            json!({
                "path": path, "status": "proposed", "written": false, "tests_run": false,
                "before_sha256": digest(source), "after_sha256": digest(candidate),
                "start_line": line, "patch": {"expected": expected, "replacement": replacement},
                "source_binding": "unbound_manual"
            })
        );
    }
}

fn assert_rejected(args: &[&str], input: &str, first_line: &str) {
    let output = run(args, input);
    assert_eq!(output.status.code(), Some(1), "{args:?}");
    assert!(output.stdout.is_empty(), "{args:?}");
    let help = Command::new(env!("CARGO_BIN_EXE_steerbox"))
        .env_clear()
        .output()
        .unwrap();
    let (_, usage) = std::str::from_utf8(&help.stderr)
        .unwrap()
        .split_once("\n\n")
        .unwrap();
    assert_eq!(
        std::str::from_utf8(&output.stderr).unwrap(),
        format!("{first_line}\n\n{usage}")
    );
}

#[test]
fn review_source_set_rejects_duplicate_paths_and_incomplete_arguments() {
    let sum = digest(SUM);
    let input = proposal(TOTALS, EXPECTED, REPLACEMENT).to_string();
    let cases: &[&[&str]] = &[
        &[],
        &["--source"],
        &["--source", TOTALS],
        &["--source", TOTALS, &sum, "--source"],
        &["--source", TOTALS, &sum, "--source", UNITS],
        &["--source", TOTALS, &sum, "--source", TOTALS, &sum],
        &["--source", TOTALS, &sum, "--extra"],
        &["--path", TOTALS, &sum],
    ];
    for args in cases {
        assert_rejected(
            args,
            &input,
            "steerbox: invalid review-source-set arguments",
        );
    }
}

#[test]
fn review_source_set_rejects_direct_writes() {
    let sum = digest(SUM);
    let scale = digest(SCALE);
    let mut input = proposal(TOTALS, EXPECTED, REPLACEMENT);
    input["action"]["tool_id"] = json!("edit_source");
    assert_rejected(
        &["--source", TOTALS, &sum, "--source", UNITS, &scale],
        &input.to_string(),
        "steerbox: invalid source patch input",
    );
}
