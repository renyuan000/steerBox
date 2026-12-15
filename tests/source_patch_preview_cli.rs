use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{ErrorKind, Write},
    path::Path,
    process::{Command, Output, Stdio},
};

const SOURCE: &str = include_str!("../docs/fixtures/empty-sum-v1/src/totals.rs");
const TARGET: &str = "src/totals.rs";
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

fn request() -> String {
    json!({"expected": EXPECTED, "replacement": REPLACEMENT}).to_string()
}

fn preview(path: &str, sha: &str, extra: &[&str], input: &str) -> Output {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join(TARGET), SOURCE).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_steerbox"))
        .env_clear()
        .current_dir(&root)
        .args(["dev", "preview-source"])
        .arg(&root)
        .args([path, sha])
        .args(extra)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Drain both output pipes while feeding requests larger than a pipe buffer.
    let mut stdin = child.stdin.take().unwrap();
    let (output, sent) = std::thread::scope(|scope| {
        let writer = scope.spawn(move || stdin.write_all(input.as_bytes()));
        (child.wait_with_output().unwrap(), writer.join().unwrap())
    });
    if let Err(error) = sent {
        assert_eq!(error.kind(), ErrorKind::BrokenPipe);
        assert!(!output.status.success());
    }

    assert_only_entry(&root, "src");
    assert_only_entry(&root.join("src"), "totals.rs");
    assert_eq!(fs::read(root.join(TARGET)).unwrap(), SOURCE.as_bytes());
    for stream in [&output.stdout, &output.stderr] {
        let text = String::from_utf8_lossy(stream);
        for private in [
            root.to_str().unwrap(),
            "totals.rs",
            "values[0]",
            "0_i64",
            "pub fn sum",
            "private-",
        ] {
            assert!(!text.contains(private), "preview leaked input: {text}");
        }
    }
    output
}

fn assert_only_entry(dir: &Path, name: &str) {
    let mut entries = fs::read_dir(dir).unwrap();
    let entry = entries.next().unwrap().unwrap();
    assert_eq!(entry.file_name(), name);
    assert!(!entry.file_type().unwrap().is_symlink());
    assert!(entries.next().is_none());
}

#[test]
fn preview_source_reports_empty_sum_candidate_without_writing_or_testing() {
    let before = digest(SOURCE);
    let output = preview(TARGET, &before, &[], &request());
    assert!(output.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        json!({
            "status": "preview",
            "before_sha256": before,
            "after_sha256": digest(CANDIDATE),
            "start_line": 2,
            "written": false,
            "tests_run": false,
        })
    );
}

fn assert_rejected(output: Output, first_line: &str) {
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert_eq!(
        std::str::from_utf8(&output.stderr).unwrap().lines().next(),
        Some(first_line)
    );
}

#[test]
fn preview_source_rejects_wrong_digest_path_alias_and_extra_argument() {
    let before = digest(SOURCE);
    let wrong = digest(CANDIDATE);
    let uppercase = format!("sha256:{:X}", Sha256::digest(SOURCE.as_bytes()));
    for (path, sha) in [
        (TARGET, &wrong),
        (TARGET, &uppercase),
        ("src/../src/totals.rs", &before),
    ] {
        assert_rejected(
            preview(path, sha, &[], &request()),
            "steerbox: source path or version unavailable",
        );
    }
    assert_rejected(
        preview(TARGET, &before, &["private-argument"], &request()),
        "steerbox: invalid preview-source arguments",
    );
}

#[test]
fn preview_source_rejects_spoofed_path_duplicate_fields_and_invalid_input() {
    let before = digest(SOURCE);
    let valid = request();
    let oversized = format!("{}{}", " ".repeat(64 * 1024 + 1 - valid.len()), valid);
    for input in [
        oversized.as_str(),
        r#"["values[0]","private-new"]"#,
        r#"{"expected":"values[0]","replacement":"values[0]"}"#,
        r#"{"expected":"values[0]","replacement":"private-new","path":"private-other.rs"}"#,
        r#"{"expected":"values[0]","expected":"values[0]","replacement":"private-new"}"#,
        r#"{"expected":"values[0]","replacement":"private-a","replacement":"private-b"}"#,
        r#"{"expected":"","replacement":"private-new"}"#,
        r#"{"expected":"values[0]"}"#,
        r#"{"expected":"values[0]","replacement":false}"#,
        r#"{"expected":"values[0]","replacement":"private-new"} {}"#,
        "private-invalid-json",
        "",
    ] {
        assert_rejected(
            preview(TARGET, &before, &[], input),
            "steerbox: invalid source patch input",
        );
    }
    let missing = r#"{"expected":"private-missing","replacement":"private-new"}"#;
    assert_rejected(
        preview(TARGET, &before, &[], missing),
        "steerbox: source patch must match exactly once",
    );
}
