#![cfg(unix)]

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{fs, path::Path, process::Command};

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

const RELATIVE: &str = "README.markdown";
const BEFORE: &str = "private-original-body";
const AFTER: &str = "private-edited-body";

fn controller_edit(root: &Path, snapshot_root: Option<&Path>, relative: &str) {
    use steerbox::domain::{GoalContract, LoopBudget};
    use steerbox::event_log::EventLog;
    use steerbox::loop_controller::ReadOnlyLoopController;
    use steerbox::model_contracts::{ActionPathScope, ModelActionEnvelope, VerificationContract};
    use steerbox::policy_gate::PolicyGate;
    use steerbox::tool_call_store::ToolCallRecordStore;
    use steerbox::tool_executor::{ReadOnlyToolExecutor, WorkspaceToolExecutor};
    use steerbox::tool_registry::ToolRegistry;

    let target = root.join(relative);
    let log = root.join("checkpoints.jsonl");
    fs::write(&target, BEFORE).unwrap();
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
    if let Some(snapshots) = snapshot_root {
        controller = controller.with_snapshot_store(snapshots);
    }
    let action = ModelActionEnvelope {
        schema_version: steerbox::model_contracts::MODEL_ACTION_SCHEMA_VERSION,
        action_id: "edit".into(),
        tool_id: "edit_markdown".into(),
        parameters: json!({"path": relative, "expected": BEFORE, "replacement": AFTER}),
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
    assert_eq!(fs::read(&target).unwrap(), AFTER.as_bytes());
}

fn compare_command(root: &Path, relative: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_steerbox"));
    command
        .env_clear()
        .args(["recovery", "compare-markdown"])
        .arg(root.join("checkpoints.jsonl"))
        .args(["loop", "step"])
        .arg(root)
        .arg(relative);
    command
}

#[test]
fn compare_accepts_controller_checkpoint_for_long_markdown_extension() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    controller_edit(root, None, RELATIVE);
    let log = root.join("checkpoints.jsonl");
    let history = fs::read(&log).unwrap();
    let output = compare_command(root, RELATIVE).output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        json!({"content_match": "matches_expected_unverified", "resume_authorized": false})
    );
    assert_eq!(fs::read(&log).unwrap(), history);
    assert_eq!(fs::read(root.join(RELATIVE)).unwrap(), AFTER.as_bytes());
}

#[test]
fn compare_verifies_only_explicit_checkpoint_snapshot_without_mutation_or_disclosure() {
    const FORGED: &str = "private-tampered-body";
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("workspace");
    let snapshots = dir.path().join("snapshots");
    fs::create_dir(&root).unwrap();
    controller_edit(&root, Some(&snapshots), RELATIVE);
    let log = root.join("checkpoints.jsonl");
    let history = fs::read(&log).unwrap();
    let checkpoint = steerbox::audit_store::CheckpointStore::open(&log)
        .read_all()
        .unwrap()
        .into_iter()
        .find(|cp| cp.loop_run_id == "loop" && cp.checkpoint_id == "step:checkpoint:before-write")
        .unwrap();
    let id = checkpoint
        .side_effect_refs
        .iter()
        .find_map(|r| r.strip_prefix("snapshot:"))
        .unwrap();
    let snapshot = snapshots.join(format!("{id}.json"));
    let original = fs::read(&snapshot).unwrap();
    let run = |options: &[&str]| {
        let prior = fs::read(&snapshot).ok();
        let output = compare_command(&root, RELATIVE)
            .args(options)
            .output()
            .unwrap();
        assert_eq!(fs::read(&log).unwrap(), history);
        assert_eq!(fs::read(root.join(RELATIVE)).unwrap(), AFTER.as_bytes());
        assert_eq!(fs::read(&snapshot).ok(), prior);
        for stream in [&output.stdout, &output.stderr] {
            let text = String::from_utf8_lossy(stream);
            for body in [BEFORE, AFTER, FORGED] {
                assert!(!text.contains(body), "CLI disclosed Markdown content");
            }
        }
        output
    };
    let reject = |options: &[&str]| {
        let output = run(options);
        assert!(
            output.status.code().is_some_and(|code| code != 0),
            "{options:?}"
        );
        assert!(output.stdout.is_empty(), "{options:?}");
    };
    let path = snapshots.to_str().unwrap();
    let options = ["--snapshot-root", path, "--project-id", "project"];
    let mut expected = json!({
        "content_match": "matches_expected_unverified",
        "resume_authorized": false
    });
    for args in [&[][..], &options[..]] {
        if !args.is_empty() {
            expected["snapshot_verified"] = true.into();
        }
        let output = run(args);
        assert!(output.status.success(), "{:?}", output.stderr);
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stdout).unwrap(),
            expected
        );
    }

    reject(&["--snapshot-root", path, "--project-id", "other"]);
    reject(&["--snapshot-root", path]);
    reject(&["--project-id", "project"]);
    reject(&["--snapshot-root", "relative", "--project-id", "project"]);
    reject(&["--snapshot-root", path, "--project-id", ""]);
    reject(&["--snapshot-root", path, "--project-id", "--unknown"]);
    reject(&["--snapshot-root", path, "--project-id", "project", "extra"]);

    let detached = dir.path().join("detached.json");
    fs::rename(&snapshot, &detached).unwrap();
    reject(&options);
    assert!(!snapshot.try_exists().unwrap());
    fs::rename(&detached, &snapshot).unwrap();

    let mut record: Value = serde_json::from_slice(&original).unwrap();
    assert_eq!(record["contents"], BEFORE);
    for (field, wrong) in [("goal_id", "another-goal"), ("relative_path", "another.md")] {
        let mut mismatched = record.clone();
        mismatched["metadata"][field] = wrong.into();
        fs::write(&snapshot, serde_json::to_vec(&mismatched).unwrap()).unwrap();
        reject(&options);
    }
    let mut moved = record.clone();
    moved["workspace_binding"] = json!(dir.path());
    fs::write(&snapshot, serde_json::to_vec(&moved).unwrap()).unwrap();
    reject(&options);
    let mut duplicate = String::from_utf8(original.clone()).unwrap();
    duplicate.insert_str(1, r#""contents":"private-original-body","#);
    fs::write(&snapshot, duplicate).unwrap();
    reject(&options);

    assert_eq!(FORGED.len(), BEFORE.len());
    record["contents"] = FORGED.into();
    fs::write(&snapshot, serde_json::to_vec(&record).unwrap()).unwrap();
    reject(&options);

    // The internal digest now agrees, but the checkpoint still binds the original bytes.
    record["metadata"]["before_hash"] =
        format!("sha256:{:x}", Sha256::digest(FORGED.as_bytes())).into();
    fs::write(&snapshot, serde_json::to_vec(&record).unwrap()).unwrap();
    reject(&options);
}

fn compare_snapshot_path(relative: &str) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("workspace");
    let snapshots = dir.path().join("snapshots");
    fs::create_dir_all(root.join("docs")).unwrap();
    controller_edit(&root, Some(&snapshots), relative);
    let output = compare_command(&root, relative)
        .arg("--snapshot-root")
        .arg(&snapshots)
        .args(["--project-id", "project"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        json!({"content_match": "matches_expected_unverified", "snapshot_verified": true, "resume_authorized": false})
    );
}

#[test]
fn snapshot_hash_preserves_the_checkpoint_path_spelling() {
    compare_snapshot_path("docs/./README.md");
}

#[test]
fn snapshot_accepts_controller_markdown_dotfile() {
    compare_snapshot_path(".md");
}
