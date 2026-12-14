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

    // A matching legacy checkpoint must not bypass the Markdown extension gate.
    record["files"] = json!(["README.txt"]);
    fs::write(&log, format!("{record}\n")).unwrap();
    fs::write(dir.path().join("README.txt"), "before").unwrap();
    assert!(!run("README.txt").status.success());
}

#[test]
fn compare_accepts_controller_checkpoint_for_long_markdown_extension() {
    use steerbox::domain::{GoalContract, LoopBudget};
    use steerbox::event_log::EventLog;
    use steerbox::loop_controller::ReadOnlyLoopController;
    use steerbox::model_contracts::{ActionPathScope, ModelActionEnvelope, VerificationContract};
    use steerbox::policy_gate::PolicyGate;
    use steerbox::tool_call_store::ToolCallRecordStore;
    use steerbox::tool_executor::{ReadOnlyToolExecutor, WorkspaceToolExecutor};
    use steerbox::tool_registry::ToolRegistry;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let relative = "README.markdown";
    let target = root.join(relative);
    let log = root.join("checkpoints.jsonl");
    fs::write(&target, "before").unwrap();
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(root.join("events.jsonl")).unwrap(),
        GoalContract::new(
            "goal",
            "project",
            "edit markdown",
            vec![relative.into()],
            Vec::new(),
            vec!["verified".into()],
        ),
        "loop",
        "task",
        LoopBudget::new(3, 0, 0, 1, 0, 4, 1, 1),
    )
    .unwrap()
    .with_tool_call_store(ToolCallRecordStore::open(root.join("tool-calls.jsonl")).unwrap())
    .with_checkpoint_store(&log)
    .with_audit_stores(root.join("traces.jsonl"), root.join("side-effects.jsonl"));
    let action = ModelActionEnvelope {
        schema_version: steerbox::model_contracts::MODEL_ACTION_SCHEMA_VERSION,
        action_id: "edit".into(),
        tool_id: "edit_markdown".into(),
        parameters: json!({"path": relative, "expected": "before", "replacement": "after"}),
        path_scope: ActionPathScope {
            root: root.display().to_string(),
            allowed_paths: vec![relative.into()],
        },
        verification: VerificationContract {
            verifier_tool_id: "markdown_link_check".into(),
            parameters: json!({"path": relative}),
        },
    };
    controller
        .execute_workspace_edit_action(
            &ToolRegistry::baseline().unwrap(),
            &PolicyGate::new(),
            &WorkspaceToolExecutor,
            &ReadOnlyToolExecutor,
            root,
            &action,
            "step",
            true,
        )
        .unwrap();
    assert_eq!(fs::read(&target).unwrap(), b"after");
    let history = fs::read(&log).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_steerbox"))
        .env_clear()
        .args(["recovery", "compare-markdown"])
        .arg(&log)
        .args(["loop", "step"])
        .arg(root)
        .arg(relative)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        json!({"content_match": "matches_expected_unverified", "resume_authorized": false})
    );
    assert_eq!(fs::read(&log).unwrap(), history);
    assert_eq!(fs::read(&target).unwrap(), b"after");
}
