#![cfg(unix)]

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{fs, process::Command};

#[test]
fn fresh_cli_compares_expected_content_without_mutating_sources() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("checkpoints.jsonl");
    let target = dir.path().join("README.md");
    let hash = |content: &str| {
        let mut digest = Sha256::new();
        digest.update(b"README.md\0");
        digest.update(content.as_bytes());
        format!("sha256:{:x}", digest.finalize())
    };
    let mut record = json!({
        "checkpoint_id": "step:checkpoint:before-write",
        "goal_id": "goal",
        "loop_run_id": "loop",
        "step_id": "step",
        "files": ["README.md"],
        "diff_boundary": format!("before={};after=pending", hash("# Original\n")),
        "recoverability": "local_workspace_restore_or_escalate",
        "side_effect_refs": ["step:side-effect"],
        "created_at": "2026-12-14T00:00:00Z",
        "expected_after_hash": hash("# Expected\n"),
    });
    let run = |relative: &str| {
        Command::new(env!("CARGO_BIN_EXE_steerbox"))
            .env_clear()
            .args(["recovery", "compare-markdown"])
            .arg(&log)
            .args(["loop", "step"])
            .arg(dir.path())
            .arg(relative)
            .output()
            .unwrap()
    };
    let check = |expected| {
        let output = run("README.md");
        assert!(output.status.success(), "{:?}", output.stderr);
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stdout).unwrap(),
            json!({"content_match": expected, "resume_authorized": false})
        );
    };

    let history = format!("{record}\n");
    fs::write(&log, &history).unwrap();
    for (contents, expected) in [
        ("# Original\n", "matches_before"),
        ("# Expected\n", "matches_expected_unverified"),
        ("# Conflict\n", "conflict"),
    ] {
        fs::write(&target, contents).unwrap();
        check(expected);
        assert_eq!(fs::read_to_string(&target).unwrap(), contents);
        assert_eq!(fs::read_to_string(&log).unwrap(), history);
    }
    assert!(!run("../README.md").status.success());
    assert!(!run("OTHER.md").status.success());
    fs::write(&log, format!("{history}{history}")).unwrap();
    assert!(!run("README.md").status.success());
    record
        .as_object_mut()
        .unwrap()
        .remove("expected_after_hash");
    fs::write(&log, format!("{record}\n")).unwrap();
    check("manual_intervention");
}
