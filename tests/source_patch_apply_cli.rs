#![cfg(unix)]

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    cell::Cell,
    collections::BTreeMap,
    fs,
    io::{ErrorKind, Write},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};
use steerbox::{
    approval_contract::{ApprovalScope, ApprovalStatus, ApprovalStore},
    audit_store::CheckpointStore,
    domain::{AttemptStatus, EventEnvelope, LoopStatus, TaskRunStatus},
    event_log::EventLog,
    loop_controller::source_patch::SourceFeedback,
    model_call_store::ModelCallStore,
    provider_adapter::{ProviderTransport, TransportError, TransportResponse},
    provider_runner::{
        BoundedReadOnlyProviderRun, BoundedReadOnlyProviderRunOutcome, BoundedReadOnlyRunConfig,
        BoundedSourceFeedbackProviderRun, ForegroundProviderRun, ProviderRunError,
        ProviderRunRequest,
    },
    recovery_input::proposal::{
        verify_completed_proposal, ProposalDestination, ProposalSourceSelector,
    },
    runtime_config::{RuntimeConfig, OPENAI_COMPATIBLE_CHAT_PROTOCOL, OPENAI_RESPONSES_PROTOCOL},
    state_store::StateStore,
    stream_reporter::StreamReporter,
    user_command_inbox::{CommandKind, CommandStatus, UserCommand, UserCommandInbox},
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

const CYCLE2_EXPECTED: &str = "let mut total = 0_i64;\n    for &value in values {";
const CYCLE2_REPLACEMENT: &str = "let mut total = i64::from(0);\n    for &value in values {";

fn cycle2_candidate() -> String {
    CANDIDATE.replacen(CYCLE2_EXPECTED, CYCLE2_REPLACEMENT, 1)
}

fn digest(text: &str) -> String {
    format!("sha256:{:x}", Sha256::digest(text.as_bytes()))
}

fn assert_no_body(bytes: &[u8]) {
    let text = String::from_utf8_lossy(bytes);
    // Check individual lines so JSON escaping of newlines cannot hide the patch.
    for fragment in EXPECTED.lines().chain(REPLACEMENT.lines()).chain([
        "pub fn sum",
        "total +=",
        "values[0]",
        "0_i64",
    ]) {
        assert!(!text.contains(fragment.trim()), "source text disclosed");
    }
}

fn snapshot(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut entries = BTreeMap::new();
    for entry in fs::read_dir(root).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            entries.extend(snapshot(&path));
            entries.insert(path, None);
        } else {
            assert!(kind.is_file());
            entries.insert(path.clone(), Some(fs::read(path).unwrap()));
        }
    }
    entries
}

fn seed_workspace(workspace: &Path) {
    fs::create_dir_all(workspace.join("src")).unwrap();
    let target = workspace.join(TARGET);
    fs::write(&target, SOURCE).unwrap();
    fs::set_permissions(target, fs::Permissions::from_mode(0o600)).unwrap();
}

struct Fixture {
    project: tempfile::TempDir,
    config: RuntimeConfig,
    workspace: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        fs::create_dir_all("/temp/steerbox").unwrap();
        let project = tempfile::Builder::new()
            .prefix("apply-source-")
            .tempdir_in("/temp/steerbox")
            .unwrap();
        let name = project.path().file_name().unwrap().to_str().unwrap();
        let config = RuntimeConfig::default_for_project(name).unwrap();
        assert_eq!(config.data_root, project.path());
        config.write_json(config.config_path()).unwrap();
        let workspace = tempfile::tempdir().unwrap();
        seed_workspace(workspace.path());
        Self {
            project,
            config,
            workspace,
        }
    }

    fn run(&self, before: &str, approval: &[&str]) -> Output {
        let output = self.run_in(self.workspace.path(), before, approval);
        for bytes in snapshot(self.project.path()).values().flatten() {
            assert_no_body(bytes);
        }
        output
    }

    fn run_in(&self, workspace: &Path, before: &str, approval: &[&str]) -> Output {
        self.run_with_setup(workspace, TARGET, before, approval, |_| {})
    }

    fn run_with_setup(
        &self,
        workspace: &Path,
        target: &str,
        before: &str,
        approval: &[&str],
        setup: impl FnOnce(u32),
    ) -> Output {
        let mut child = Command::new(env!("CARGO_BIN_EXE_steerbox"))
            .env_clear()
            .current_dir(self.project.path())
            .args(["dev", "apply-source"])
            .arg(self.config.config_path())
            .arg("sum-fix")
            .arg(workspace.canonicalize().unwrap())
            .args([target, before])
            .args(approval)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        setup(child.id());
        let request = json!({"expected": EXPECTED, "replacement": REPLACEMENT}).to_string();
        let sent = child.stdin.take().unwrap().write_all(request.as_bytes());
        let output = child.wait_with_output().unwrap();
        if let Err(error) = sent {
            assert_eq!(error.kind(), ErrorKind::BrokenPipe);
            assert!(!output.status.success());
        }
        assert_no_body(&output.stdout);
        assert_no_body(&output.stderr);
        output
    }

    fn apply(&self) -> Output {
        self.run(&digest(SOURCE), &["--approve-once", &digest(CANDIDATE)])
    }

    fn verify_source(&self, key: &str, workspace: &Path) -> Output {
        self.verify_with_sources(key, workspace, &[])
    }

    fn verify_with_sources(&self, key: &str, workspace: &Path, sources: &[(&str, &str)]) -> Output {
        self.readonly_publication("verify-source", key, workspace, sources)
    }

    fn readonly_publication(
        &self,
        subcommand: &str,
        key: &str,
        workspace: &Path,
        sources: &[(&str, &str)],
    ) -> Output {
        let project = snapshot(self.project.path());
        let files = snapshot(workspace);
        let mut command = Command::new(env!("CARGO_BIN_EXE_steerbox"));
        command
            .env_clear()
            .current_dir(self.project.path())
            .args(["dev", subcommand])
            .arg(self.config.config_path())
            .arg(key)
            .arg(workspace.canonicalize().unwrap());
        for &(path, contents) in sources {
            command.args(["--source", path]).arg(digest(contents));
        }
        let output = command.output().unwrap();
        assert_eq!(snapshot(self.project.path()), project);
        assert_eq!(snapshot(workspace), files);
        assert_no_body(&output.stdout);
        assert_no_body(&output.stderr);
        output
    }
}

fn assert_rejected(output: Output) {
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty());
    assert!(!output.stderr.is_empty());
}

#[test]
fn apply_source_writes_exact_candidate_and_records_metadata_only() {
    let fixture = Fixture::new();
    let mut expected = snapshot(fixture.workspace.path());
    expected.insert(
        fixture.workspace.path().join(TARGET),
        Some(CANDIDATE.as_bytes().to_vec()),
    );
    let output = fixture.apply();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(snapshot(fixture.workspace.path()), expected);
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["status"], "applied");
    assert_eq!(result["written"], true);
    assert_eq!(result["bytes_verified"], true);
    assert_eq!(result["tests_run"], false);
    assert_eq!(result["before_sha256"], digest(SOURCE));
    assert_eq!(result["after_sha256"], digest(CANDIDATE));
    assert_eq!(result["loop_run_id"], "loop-sum-fix");
    assert_eq!(result["task_run_id"], "task-sum-fix");
    assert_eq!(result["state_projection"], "updated");
    let approvals = ApprovalStore::inspect(fixture.config.approvals_path()).unwrap();
    assert_eq!(approvals.len(), 1);
    assert_eq!(approvals[0].scope, Some(ApprovalScope::Once));
    assert_eq!(approvals[0].status, ApprovalStatus::Consumed);
    assert_eq!(approvals[0].request.tool_id, "edit_source");

    let checkpoints = CheckpointStore::open(fixture.config.checkpoints_path())
        .read_all()
        .unwrap();
    assert_eq!(checkpoints.len(), 2);
    assert_ne!(checkpoints[0].checkpoint_id, checkpoints[1].checkpoint_id);
    for row in checkpoints {
        assert_eq!(row.loop_run_id, "loop-sum-fix");
        assert_eq!(row.files, [TARGET]);
    }
    let events = EventLog::open(fixture.config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    let sequence = |kind: &str| {
        events
            .iter()
            .position(|event| event.event_type == kind)
            .unwrap()
    };
    assert!(sequence("policy_decision") < sequence("source_patch_authorized"));
    assert!(sequence("source_patch_authorized") < sequence("file_change_recorded"));
    assert!(sequence("file_change_recorded") < sequence("source_bytes_verified"));
    assert!(sequence("source_bytes_verified") < sequence("loop_completed"));
    let verified = &events[sequence("source_bytes_verified")];
    assert_eq!(verified.payload["tests_run"], false);
    let verification = &verified.payload["verification_result"];
    assert_eq!(verification, &result["verification_result"]);
    assert_eq!(
        verification["verification_id"],
        "loop-sum-fix:step-1:source_bytes"
    );
    assert_eq!(verification["task_id"], "task-sum-fix");
    assert_eq!(verification["task_run_id"], "task-sum-fix");
    assert_eq!(
        verification["attempt_id"],
        verified.attempt_id.as_deref().unwrap()
    );
    assert_eq!(verification["check_type"], "source_bytes");
    assert_eq!(
        verification["command_or_evaluator_ref"],
        "source_readback_v1"
    );
    assert_eq!(verification["status"], "passed");
    assert_eq!(verification["artifact_refs"], json!([digest(CANDIDATE)]));
    let timestamp = |key: &str| {
        chrono::DateTime::parse_from_rfc3339(verification[key].as_str().unwrap()).unwrap()
    };
    assert!(timestamp("started_at") <= timestamp("finished_at"));
    for key in ["exit_code", "output_summary", "failure_category"] {
        assert!(verification.get(key).is_none(), "{key} must be omitted");
    }
    assert!(!events
        .iter()
        .any(|e| e.event_type == "model_action_verified"));
    assert!(events.iter().any(|event| {
        event.event_type == "policy_decision"
            && event.loop_run_id.as_deref() == Some("loop-sum-fix")
            && event.task_run_id.as_deref() == Some("task-sum-fix")
            && event.payload["side_effect_class"] == "workspace_write"
            && event.payload["decision"] == "require_human_approval"
    }));
    let feedback = SourceFeedback::from_result(&result).expect("apply receipt has feedback");
    assert!(feedback.matches_history(&events, &fixture.config.project_ref));
    assert!(!feedback.matches_history(&events, "other-project"));
}

#[test]
fn applied_source_receipt_survives_state_projection_failure_without_retrying_write() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.config.state_path()).unwrap();

    let first = fixture.apply();
    assert!(first.status.success(), "{first:?}");
    let receipt: Value = serde_json::from_slice(&first.stdout).unwrap();
    assert_eq!(receipt["status"], "applied");
    assert_eq!(receipt["written"], true);
    assert_eq!(receipt["bytes_verified"], true);
    assert_eq!(receipt["state_projection"], "failed_or_uncertain");
    assert_eq!(
        fs::read(fixture.workspace.path().join(TARGET)).unwrap(),
        CANDIDATE.as_bytes()
    );
    let approvals = ApprovalStore::inspect(fixture.config.approvals_path()).unwrap();
    assert_eq!(approvals.len(), 1);
    assert_eq!(approvals[0].status, ApprovalStatus::Consumed);

    let events = EventLog::open(fixture.config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    assert_eq!(events.last().unwrap().event_type, "loop_completed");
    let verified = events
        .iter()
        .find(|event| event.event_type == "source_bytes_verified")
        .unwrap();
    assert_eq!(receipt["verification_event_id"], verified.event_id.as_str());
    assert_eq!(
        receipt["verification_sequence"],
        verified.sequence_no.unwrap()
    );
    assert_eq!(
        StateStore::rebuild(&events)
            .unwrap()
            .loop_run("loop-sum-fix")
            .unwrap()
            .status,
        steerbox::domain::LoopStatus::Completed
    );

    let event_snapshot = fs::read(fixture.config.events_path()).unwrap();
    let second = fixture.apply();
    assert_rejected(second);
    assert_eq!(
        fs::read(fixture.workspace.path().join(TARGET)).unwrap(),
        CANDIDATE.as_bytes()
    );
    assert_eq!(
        fs::read(fixture.config.events_path()).unwrap(),
        event_snapshot
    );
    let approvals = ApprovalStore::inspect(fixture.config.approvals_path()).unwrap();
    assert_eq!(approvals.len(), 1);
    assert_eq!(approvals[0].status, ApprovalStatus::Consumed);
}

const SOURCE_REQUEST: &str = "loop-sum-fix:step-1:edit_source:approval";

fn prequeue_rejection(fixture: &Fixture) -> UserCommandInbox {
    let inbox = UserCommandInbox::open(fixture.config.commands_path());
    let command = UserCommand::new(
        "deny",
        "actor",
        &fixture.config.project_ref,
        "goal-sum-fix",
        "task-sum-fix",
        "loop-sum-fix",
        CommandKind::RejectAction,
        "deny",
        json!({"approval_request_id": SOURCE_REQUEST}),
    )
    .unwrap();
    assert_eq!(
        inbox.submit(command).unwrap().status,
        CommandStatus::Pending
    );
    inbox
}

#[test]
fn prequeued_rejection_does_not_defer_cancellation_or_create_an_approval() {
    let fixture = Fixture::new();
    let inbox = prequeue_rejection(&fixture);
    let mut cancel = inbox.latest("deny").unwrap().command;
    cancel.command_id = "cancel".into();
    cancel.command_kind = CommandKind::Cancel;
    cancel.payload = json!({});
    inbox.submit(cancel).unwrap();
    let before = snapshot(fixture.workspace.path());
    assert_eq!(fixture.apply().status.code(), Some(1));
    assert_eq!(
        inbox.latest("cancel").unwrap().status,
        CommandStatus::Applied
    );
    assert_eq!(snapshot(fixture.workspace.path()), before);
    assert!(ApprovalStore::inspect(fixture.config.approvals_path())
        .unwrap()
        .is_empty());
    let events = EventLog::read_existing(fixture.config.events_path()).unwrap();
    assert!(!events.iter().any(|e| e.event_type == "step_started"));
}

#[test]
fn prequeued_rejection_for_the_planned_source_action_prevents_publication() {
    let fixture = Fixture::new();
    let inbox = prequeue_rejection(&fixture);
    let original = snapshot(fixture.workspace.path());
    let output = fixture.apply();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert_eq!(snapshot(fixture.workspace.path()), original);
    assert_eq!(inbox.latest("deny").unwrap().status, CommandStatus::Applied);
    let approvals = ApprovalStore::inspect(fixture.config.approvals_path()).unwrap();
    assert_eq!(approvals.len(), 1);
    assert_eq!(approvals[0].request.request_id, SOURCE_REQUEST);
    assert_eq!(approvals[0].status, ApprovalStatus::Rejected);
    let events = EventLog::read_existing(fixture.config.events_path()).unwrap();
    let kinds: Vec<_> = events.iter().map(|e| e.event_type.as_str()).collect();
    assert_eq!(
        kinds,
        [
            "loop_started",
            "step_started",
            "policy_decision",
            "interrupt_requested",
            "action_rejected",
            "interrupt_applied",
            "user_command_applied",
            "step_failed",
            "loop_failed",
        ]
    );
    assert!(!fixture.config.checkpoints_path().exists());
}

#[test]
fn stopped_source_publication_reports_projection_failure_and_preserves_stop_reason() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.config.state_path()).unwrap();
    let inbox = UserCommandInbox::open(fixture.config.commands_path());
    let command = UserCommand::new(
        "stop",
        "actor",
        &fixture.config.project_ref,
        "goal-sum-fix",
        "task-sum-fix",
        "loop-sum-fix",
        CommandKind::Cancel,
        "stop",
        json!({}),
    )
    .unwrap();
    assert_eq!(
        inbox.submit(command).unwrap().status,
        CommandStatus::Pending
    );
    let original = fs::read(fixture.workspace.path().join(TARGET)).unwrap();

    let output = fixture.apply();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("source patch stopped:"), "{stderr}");
    assert!(stderr.contains("loop is already terminal"), "{stderr}");
    assert!(stderr.contains("state projection also failed"), "{stderr}");
    assert_eq!(
        fs::read(fixture.workspace.path().join(TARGET)).unwrap(),
        original
    );

    let events = EventLog::open(fixture.config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    assert!(events
        .iter()
        .any(|event| event.event_type == "loop_cancelled"));
    assert!(!events
        .iter()
        .any(|event| event.event_type == "loop_completed"));
    let approvals = ApprovalStore::inspect(fixture.config.approvals_path()).unwrap();
    assert!(approvals.is_empty());
}

mod empty_sum_preflight {
    use super::*;

    const LIB: &str = include_str!("../docs/fixtures/empty-sum-v1/src/lib.rs");
    const CHECKS: &str = include_str!("../docs/fixtures/empty-sum-v1/checks.rs");
    const BEFORE: &str = "sha256:b4e2df7be1472b3ae67c4c13c781df7d861cd77de9e363a22715222f84f40ed5";
    const FIXED: &str = "sha256:1c1e7306578c35e6517eb861f3478a13319b40368ab93e73f75dcc28731c8980";

    fn publish(target: &str) -> (Fixture, Value) {
        let fixture = Fixture::new();
        let root = fixture.workspace.path();
        fs::write(root.join("src/lib.rs"), LIB).unwrap();
        fs::write(root.join("checks.rs"), CHECKS).unwrap();
        let applied = if target == TARGET {
            fixture.apply()
        } else {
            // Keep the expected totals.rs bytes, but publish the repair to a different file.
            fs::write(root.join(TARGET), CANDIDATE).unwrap();
            fs::write(root.join(target), SOURCE).unwrap();
            fixture.run_with_setup(root, target, BEFORE, &["--approve-once", FIXED], |_| {})
        };
        assert!(applied.status.success(), "{applied:?}");
        let receipt: Value = serde_json::from_slice(&applied.stdout).unwrap();
        assert_eq!(receipt["before_sha256"], BEFORE);
        assert_eq!(receipt["after_sha256"], FIXED);
        assert_eq!(fs::read(root.join(TARGET)).unwrap(), CANDIDATE.as_bytes());
        (fixture, receipt)
    }

    fn preflight(fixture: &Fixture) -> Output {
        fixture.readonly_publication(
            "preflight-empty-sum",
            "sum-fix",
            fixture.workspace.path(),
            &[],
        )
    }

    fn assert_refused(fixture: &Fixture) {
        assert_preflight_refused(preflight(fixture));
    }

    fn assert_preflight_refused(output: Output) {
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&output.stderr).lines().next(),
            Some("steerbox: fixed source verification preflight refused")
        );
    }

    fn expected_intent(fixture: &Fixture, receipt: &Value) -> Value {
        use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};

        let root = fixture.workspace.path().canonicalize().unwrap();
        let metadata = root.metadata().unwrap();
        let mut hash = Sha256::new();
        hash.update(b"steerbox:workspace:v1\0");
        hash.update(metadata.dev().to_be_bytes());
        hash.update(metadata.ino().to_be_bytes());
        hash.update(root.as_os_str().as_bytes());

        json!({
            "schema": "empty-sum-v1:build:2",
            "project_id": fixture.config.project_ref,
            "loop_run_id": receipt["loop_run_id"],
            "task_run_id": receipt["task_run_id"],
            "attempt_id": receipt["verification_result"]["attempt_id"],
            "verification_event_id": receipt["verification_event_id"],
            "verification_sequence": receipt["verification_sequence"],
            "workspace_root_hash": format!("sha256:{:x}", hash.finalize()),
            "path": TARGET,
            "before_sha256": BEFORE,
            "after_sha256": FIXED,
            "fixed_inputs": {
                "checks.rs": digest(CHECKS),
                "src/lib.rs": digest(LIB),
            },
            "recipe": {
                "calibration": digest(include_str!("../scripts/verify_empty_sum.sh")),
                "probe": digest(include_str!("../scripts/empty_sum_probe.rs")),
                "oracle": digest(include_str!("../scripts/check_empty_sum_oracle.sh")),
                "results": digest(include_str!("../scripts/check_empty_sum_results.sh")),
                "publication": digest(include_str!("../scripts/check_empty_sum_publication.sh")),
                "compiler": digest(include_str!("../src/loop_controller/empty_sum/compiler.rs")),
                "runner": digest(include_str!("../src/loop_controller/empty_sum/runner.rs")),
            },
        })
    }

    fn assert_ready(fixture: &Fixture, output: &Output, receipt: &Value) -> String {
        assert!(output.status.success(), "{output:?}");
        let result: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(result["status"], "ready_for_approval");
        assert_eq!(result["isolation"], "not_checked");
        for field in [
            "build_authorized",
            "tests_authorized",
            "build_run",
            "tests_run",
        ] {
            assert_eq!(result[field], false, "{field}");
        }
        assert!(receipt["verification_event_id"].is_string());
        assert!(receipt["verification_sequence"].is_u64());
        for field in ["verification_event_id", "verification_sequence"] {
            assert_eq!(result[field], receipt[field], "{field}");
        }
        let intent = expected_intent(fixture, receipt);
        assert_eq!(result["build_intent"], intent);
        let expected_digest = digest(&intent.to_string());
        assert_eq!(result["build_intent_sha256"], expected_digest);
        assert!(
            !result.to_string().contains("\"/"),
            "absolute path in receipt"
        );
        for root in [fixture.workspace.path(), fixture.project.path()] {
            let path = root.to_str().unwrap();
            assert!(!String::from_utf8_lossy(&output.stdout).contains(path));
            assert!(!String::from_utf8_lossy(&output.stderr).contains(path));
        }
        expected_digest
    }

    #[test]
    fn ready_for_approval_is_read_only_and_grants_no_execution() {
        let (fixture, receipt) = publish(TARGET);
        let first = preflight(&fixture);
        assert_ready(&fixture, &first, &receipt);
        let second = preflight(&fixture);
        assert!(second.status.success(), "{second:?}");
        assert_eq!(first.stdout, second.stdout);
        assert_eq!(first.stderr, second.stderr);
    }

    #[test]
    fn identical_repairs_in_different_workspaces_have_distinct_build_intents() {
        let (first, first_receipt) = publish(TARGET);
        let (second, second_receipt) = publish(TARGET);
        assert_ne!(first.workspace.path(), second.workspace.path());
        assert_ne!(
            assert_ready(&first, &preflight(&first), &first_receipt),
            assert_ready(&second, &preflight(&second), &second_receipt)
        );
    }

    #[test]
    fn refuses_extra_source_even_with_the_original_digest() {
        let (fixture, receipt) = publish(TARGET);
        assert_ready(&fixture, &preflight(&fixture), &receipt);
        assert_preflight_refused(fixture.readonly_publication(
            "preflight-empty-sum",
            "sum-fix",
            fixture.workspace.path(),
            &[(TARGET, SOURCE)],
        ));
    }

    #[test]
    fn apply_source_still_rejects_root_checks_rs() {
        let fixture = Fixture::new();
        let root = fixture.workspace.path();
        // Use matching patch bytes and approval so only the target path is out of scope.
        fs::write(root.join("checks.rs"), SOURCE).unwrap();
        let files = snapshot(root);
        let project = snapshot(fixture.project.path());
        let output = fixture.run_with_setup(
            root,
            "checks.rs",
            BEFORE,
            &["--approve-once", FIXED],
            |_| {},
        );
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&output.stderr).lines().next(),
            Some("steerbox: source patch or approved version does not match")
        );
        assert_eq!(snapshot(root), files);
        assert_eq!(snapshot(fixture.project.path()), project);
    }

    #[test]
    fn refuses_changed_interface_or_checks() {
        let (fixture, _) = publish(TARGET);
        for (relative, original) in [("src/lib.rs", LIB), ("checks.rs", CHECKS)] {
            let path = fixture.workspace.path().join(relative);
            fs::write(&path, format!("{original}// changed\n")).unwrap();
            assert_refused(&fixture);
            fs::write(path, original).unwrap();
        }
    }

    #[test]
    fn refuses_a_valid_publication_for_another_target() {
        let (fixture, _) = publish("src/other.rs");
        assert_refused(&fixture);
    }

    #[test]
    fn refuses_consumed_approval_for_a_different_intent() {
        let (fixture, _) = publish(TARGET);
        let path = fixture.config.approvals_path();
        let forged = format!("source-edit:{}", "0".repeat(64));
        let mut ledger = String::new();
        for line in fs::read_to_string(&path).unwrap().lines() {
            let mut row: Value = serde_json::from_str(line).unwrap();
            assert_ne!(row["request"]["capability"], forged);
            row["request"]["capability"] = json!(forged);
            ledger.push_str(&row.to_string());
            ledger.push('\n');
        }
        fs::write(&path, ledger).unwrap();
        let approvals = ApprovalStore::inspect(&path).unwrap();
        assert_eq!(approvals.len(), 1);
        assert_eq!(approvals[0].status, ApprovalStatus::Consumed);
        assert_refused(&fixture);
    }

    fn published_build() -> (Fixture, String) {
        let (fixture, receipt) = publish(TARGET);
        let intent = assert_ready(&fixture, &preflight(&fixture), &receipt);
        (fixture, intent)
    }

    fn build_approval(
        fixture: &Fixture,
        workspace: &Path,
        key: &str,
        intent: &str,
        decision: Option<&str>,
    ) -> Option<Value> {
        let mut project = snapshot(fixture.project.path());
        let files = snapshot(workspace);
        let command = if decision.is_some() {
            "decide-empty-sum-build"
        } else {
            "request-empty-sum-build"
        };
        let output = Command::new(env!("CARGO_BIN_EXE_steerbox"))
            .env_clear()
            .current_dir(fixture.project.path())
            .args(["dev", command])
            .arg(fixture.config.config_path())
            .arg("sum-fix")
            .arg(workspace.canonicalize().unwrap())
            .args([key, intent])
            .args(decision)
            .output()
            .unwrap();
        assert_eq!(snapshot(workspace), files);
        assert_no_body(&output.stdout);
        assert_no_body(&output.stderr);
        if !output.status.success() {
            assert_eq!(snapshot(fixture.project.path()), project);
            assert_eq!(output.status.code(), Some(1));
            assert!(output.stdout.is_empty());
            assert_eq!(
                String::from_utf8_lossy(&output.stderr).lines().next(),
                Some("steerbox: fixed build approval refused; check approval status")
            );
            return None;
        }

        let path = fixture.config.approvals_path();
        let ledger = fs::read(&path).unwrap();
        let previous = project.insert(path, Some(ledger.clone())).unwrap().unwrap();
        assert!(ledger.starts_with(&previous));
        assert_no_body(&ledger);
        assert_eq!(snapshot(fixture.project.path()), project);
        let result: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(result["build_run"], false);
        assert_eq!(result["tests_run"], false);
        Some(result)
    }

    const BUILD_KEY: &str = "verify-sum";

    fn request_build(fixture: &Fixture, intent: &str) -> Value {
        let result = build_approval(fixture, fixture.workspace.path(), BUILD_KEY, intent, None)
            .expect("register build approval");
        assert_eq!(result["status"], "pending");
        let id = result["approval_request_id"].as_str().unwrap();
        assert!(!id.trim().is_empty());
        let expires =
            chrono::DateTime::parse_from_rfc3339(result["expires_at"].as_str().unwrap()).unwrap();
        let records = ApprovalStore::inspect(fixture.config.approvals_path()).unwrap();
        assert_eq!(records.len(), 2);
        let pending = records.iter().find(|r| r.request.request_id == id).unwrap();
        assert_eq!(pending.status, ApprovalStatus::Pending);
        assert_eq!(pending.scope, None);
        assert_eq!(pending.request.expires_at, expires);
        assert!(records.iter().any(|r| r.status == ApprovalStatus::Consumed));
        result
    }

    #[test]
    fn build_requires_an_approved_request() {
        let (fixture, intent) = published_build();
        let refused = || assert_build_refused(&fixture, "sum-fix", BUILD_KEY, &intent);
        refused();
        request_build(&fixture, &intent);
        refused();
        let root = fixture.workspace.path();
        let rejected = build_approval(&fixture, root, BUILD_KEY, &intent, Some("reject")).unwrap();
        assert_eq!(rejected["status"], "rejected");
        refused();
    }

    #[test]
    fn build_rejects_mismatched_keys_intent_and_changed_inputs_without_consuming_approval() {
        let (fixture, intent) = published_build();
        let root = fixture.workspace.path();
        request_build(&fixture, &intent);
        let approved =
            build_approval(&fixture, root, BUILD_KEY, &intent, Some("approve-once")).unwrap();
        assert_eq!(approved["status"], "approved");
        assert_eq!(approved["scope"], "once");

        assert_build_refused(&fixture, "other-publication", BUILD_KEY, &intent);
        assert_build_refused(&fixture, "sum-fix", "other-verification", &intent);
        assert_ne!(intent, FIXED);
        assert_build_refused(&fixture, "sum-fix", BUILD_KEY, FIXED);

        for (relative, original) in [
            (TARGET, CANDIDATE),
            ("src/lib.rs", LIB),
            ("checks.rs", CHECKS),
        ] {
            let path = root.join(relative);
            fs::write(&path, format!("{original}// changed after approval\n")).unwrap();
            assert_build_refused(&fixture, "sum-fix", BUILD_KEY, &intent);
            fs::write(path, original).unwrap();
        }
    }

    fn assert_build_refused(fixture: &Fixture, publication: &str, key: &str, intent: &str) {
        let root = fixture.workspace.path();
        let project = snapshot(fixture.project.path());
        let files = snapshot(root);
        let output = Command::new(env!("CARGO_BIN_EXE_steerbox"))
            .env_clear()
            .current_dir(fixture.project.path())
            .args(["dev", "build-empty-sum"])
            .arg(fixture.config.config_path())
            .arg(publication)
            .arg(root.canonicalize().unwrap())
            .args([key, intent])
            .output()
            .unwrap();
        assert_eq!(snapshot(fixture.project.path()), project);
        assert_eq!(snapshot(root), files);
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&output.stderr).lines().next(),
            Some("steerbox: fixed build unavailable; inspect approval and build records before retry")
        );
        assert_no_body(&output.stderr);
    }

    const BUILD_KEYS: [&str; 2] = [BUILD_KEY, "verify-sum-second"];

    fn approved_build_keys(fixture: &Fixture, intent: &str) -> [String; 2] {
        let root = fixture.workspace.path();
        let ids = BUILD_KEYS.map(|key| {
            let pending = build_approval(fixture, root, key, intent, None).unwrap();
            assert_eq!(pending["status"], "pending");
            let approved =
                build_approval(fixture, root, key, intent, Some("approve-once")).unwrap();
            assert_eq!(approved["status"], "approved");
            assert_eq!(approved["scope"], "once");
            assert_eq!(
                approved["approval_request_id"],
                pending["approval_request_id"]
            );
            approved["approval_request_id"].as_str().unwrap().to_owned()
        });
        assert_ne!(ids[0], ids[1]);
        let store = ApprovalStore::open(fixture.config.approvals_path());
        for id in &ids {
            let record = store.latest(id).unwrap();
            assert_eq!(record.status, ApprovalStatus::Approved);
            assert_eq!(record.scope, Some(ApprovalScope::Once));
        }
        ids
    }

    fn build_directory(fixture: &Fixture, intent: &str) -> PathBuf {
        let hash = intent.strip_prefix("sha256:").unwrap();
        fixture
            .project
            .path()
            .join(format!(".steerbox/build-{hash}"))
    }

    #[test]
    fn interrupted_build_evidence_blocks_both_approved_keys() {
        use std::os::unix::fs::DirBuilderExt;

        let (fixture, receipt) = publish(TARGET);
        let intent = assert_ready(&fixture, &preflight(&fixture), &receipt);
        let ids = approved_build_keys(&fixture, &intent);
        let dir = build_directory(&fixture, &intent);
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let mut evidence = json!({
            "schema": "empty-sum-v1:build-run:1",
            "verification_key": BUILD_KEY,
            "approval_request_id": ids[0],
            "build_intent_sha256": intent,
            "build_intent": expected_intent(&fixture, &receipt),
            "tests_authorized": false,
            "tests_run": false,
            "planned_at": chrono::Utc::now(),
        });
        // Keep both grants live to isolate the directory from the consumption check.
        for status in ["planned", "started", "uncertain"] {
            if status == "started" {
                evidence["started_at"] = json!(chrono::Utc::now());
            }
            evidence["status"] = json!(status);
            let path = dir.join(format!("{status}.json"));
            fs::write(&path, evidence.to_string()).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
            for key in BUILD_KEYS {
                assert_build_refused(&fixture, "sum-fix", key, &intent);
            }
        }
    }

    #[test]
    fn consumed_build_without_directory_blocks_replay_even_with_another_grant() {
        let (fixture, intent) = published_build();
        let [first, second] = approved_build_keys(&fixture, &intent);
        let path = fixture.config.approvals_path();
        let mut consumed = ApprovalStore::open(&path).latest(&first).unwrap();
        consumed.status = ApprovalStatus::Consumed;
        let mut ledger = fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(ledger, "{}", serde_json::to_string(&consumed).unwrap()).unwrap();
        drop(ledger);

        let records = ApprovalStore::inspect(&path).unwrap();
        assert!(records.contains(&consumed));
        let other = records
            .iter()
            .find(|r| r.request.request_id == second)
            .unwrap();
        assert_eq!(other.status, ApprovalStatus::Approved);
        assert_eq!(other.request.capability, consumed.request.capability);
        assert!(!build_directory(&fixture, &intent).try_exists().unwrap());
        for key in BUILD_KEYS {
            assert_build_refused(&fixture, "sum-fix", key, &intent);
        }
    }

    fn assert_test_commands_refused(fixture: &Fixture, build_intent: &str, stage: &str) {
        let root = fixture.workspace.path().canonicalize().unwrap();
        let files = snapshot(&root);
        let project = snapshot(fixture.project.path());
        // No trusted test intent exists yet. Supply a well-formed, distinct digest.
        let test_intent = digest("synthetic empty-sum test intent");
        for (command, intent, decision) in [
            ("preflight-empty-sum-test", build_intent, None),
            ("request-empty-sum-test", test_intent.as_str(), None),
            (
                "decide-empty-sum-test",
                test_intent.as_str(),
                Some("approve-once"),
            ),
            (
                "decide-empty-sum-test",
                test_intent.as_str(),
                Some("reject"),
            ),
            ("test-empty-sum", test_intent.as_str(), None),
        ] {
            let output = Command::new(env!("CARGO_BIN_EXE_steerbox"))
                .env_clear()
                .current_dir(fixture.project.path())
                .args(["dev", command])
                .arg(fixture.config.config_path())
                .arg("sum-fix")
                .arg(&root)
                .args([BUILD_KEY, intent])
                .args(decision)
                .output()
                .unwrap();
            let case = format!("{stage}: {command} {decision:?}");
            assert_eq!(output.status.code(), Some(1), "{case}");
            assert!(output.stdout.is_empty(), "{case}");
            assert_eq!(snapshot(fixture.project.path()), project, "{case}");
            assert_eq!(snapshot(&root), files, "{case}");
        }
    }

    #[test]
    fn test_commands_require_a_verified_build_receipt() {
        use std::os::unix::fs::DirBuilderExt;

        let (fixture, receipt) = publish(TARGET);
        let intent = assert_ready(&fixture, &preflight(&fixture), &receipt);
        let refused = |stage| assert_test_commands_refused(&fixture, &intent, stage);
        refused("not built");

        let pending = request_build(&fixture, &intent);
        let root = fixture.workspace.path();
        let approved =
            build_approval(&fixture, root, BUILD_KEY, &intent, Some("approve-once")).unwrap();
        assert_eq!(approved["status"], "approved");
        assert_eq!(approved["scope"], "once");
        refused("build approval only");

        // Model a consumed build grant and an interrupted run without invoking the compiler.
        let id = pending["approval_request_id"].as_str().unwrap();
        let path = fixture.config.approvals_path();
        let mut consumed = ApprovalStore::open(&path).latest(id).unwrap();
        assert_eq!(consumed.status, ApprovalStatus::Approved);
        consumed.status = ApprovalStatus::Consumed;
        let mut ledger = fs::OpenOptions::new().append(true).open(&path).unwrap();
        writeln!(ledger, "{}", serde_json::to_string(&consumed).unwrap()).unwrap();
        drop(ledger);
        assert!(ApprovalStore::inspect(&path).unwrap().contains(&consumed));

        let dir = build_directory(&fixture, &intent);
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let save = |status: &str, evidence: &Value| {
            let path = dir.join(format!("{status}.json"));
            fs::write(&path, evidence.to_string()).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        };
        let mut evidence = json!({
            "schema": "empty-sum-v1:build-run:1",
            "verification_key": BUILD_KEY,
            "approval_request_id": id,
            "build_intent_sha256": intent,
            "build_intent": expected_intent(&fixture, &receipt),
            "tests_authorized": false,
            "tests_run": false,
            "planned_at": chrono::Utc::now(),
            "status": "planned",
        });
        save("planned", &evidence);
        evidence["started_at"] = json!(chrono::Utc::now());
        evidence["status"] = json!("started");
        save("started", &evidence);
        refused("missing built.json");

        // Claim success with plausible artifact metadata but no corresponding programs.
        evidence["status"] = json!("built");
        evidence["completed_at"] = json!(chrono::Utc::now());
        evidence["artifacts"] = json!({
            "checks": {"path": "checks/program", "sha256": digest("checks"), "bytes": 6},
            "probe": {"path": "probe/program", "sha256": digest("probe"), "bytes": 5},
        });
        save("built", &evidence);
        refused("forged built.json");
    }

    #[test]
    fn build_registration_and_once_decision_are_idempotent_without_execution() {
        let (fixture, intent) = published_build();
        let root = fixture.workspace.path();
        let path = fixture.config.approvals_path();
        let first = request_build(&fixture, &intent);
        let pending = fs::read(&path).unwrap();
        let retry = request_build(&fixture, &intent);
        for field in ["approval_request_id", "expires_at"] {
            assert_eq!(retry[field], first[field]);
        }
        assert_eq!(fs::read(&path).unwrap(), pending);

        let approve = || {
            let result = build_approval(&fixture, root, BUILD_KEY, &intent, Some("approve-once"))
                .expect("approve once");
            assert_eq!(result["status"], "approved");
            assert_eq!(result["scope"], "once");
        };
        approve();
        let approved = fs::read(&path).unwrap();
        approve();
        assert_eq!(fs::read(&path).unwrap(), approved);
        let records = ApprovalStore::inspect(&path).unwrap();
        assert_eq!(records.len(), 2);
        let id = first["approval_request_id"].as_str().unwrap();
        let build = records.iter().find(|r| r.request.request_id == id).unwrap();
        assert_eq!(build.status, ApprovalStatus::Approved);
        assert_eq!(build.scope, Some(ApprovalScope::Once));
        assert!(records.iter().any(|r| r.status == ApprovalStatus::Consumed));
    }

    #[test]
    fn build_decision_requires_registration_and_forbids_broad_grants() {
        let (fixture, intent) = published_build();
        let decide = |key, action| {
            build_approval(
                &fixture,
                fixture.workspace.path(),
                key,
                &intent,
                Some(action),
            )
        };
        for action in ["approve-once", "reject"] {
            assert!(decide(BUILD_KEY, action).is_none());
        }
        request_build(&fixture, &intent);
        assert!(decide("other-verification", "approve-once").is_none());
        for action in ["approve-task", "approve-session"] {
            assert!(decide(BUILD_KEY, action).is_none());
        }
    }

    #[test]
    fn build_registration_and_decision_recheck_the_publication_and_workspace() {
        let (fixture, intent) = published_build();
        let (other, other_intent) = published_build();
        assert_ne!(intent, other_intent);
        let root = fixture.workspace.path();
        request_build(&fixture, &intent);
        for action in [None, Some("approve-once"), Some("reject")] {
            assert!(build_approval(&fixture, root, BUILD_KEY, &other_intent, action).is_none());
            assert!(
                build_approval(&fixture, other.workspace.path(), BUILD_KEY, &intent, action)
                    .is_none()
            );
        }
        fs::write(root.join("checks.rs"), format!("{CHECKS}// changed\n")).unwrap();
        assert!(build_approval(&fixture, root, BUILD_KEY, &intent, Some("approve-once")).is_none());
    }

    #[test]
    fn rejected_build_cannot_be_reopened_or_approved() {
        let (fixture, intent) = published_build();
        let root = fixture.workspace.path();
        let pending = request_build(&fixture, &intent);
        let result = build_approval(&fixture, root, BUILD_KEY, &intent, Some("reject")).unwrap();
        assert_eq!(result["status"], "rejected");
        let path = fixture.config.approvals_path();
        let rejected = fs::read(&path).unwrap();
        let retry = build_approval(&fixture, root, BUILD_KEY, &intent, Some("reject")).unwrap();
        assert_eq!(retry["status"], "rejected");
        assert_eq!(fs::read(&path).unwrap(), rejected);
        if let Some(retry) = build_approval(&fixture, root, BUILD_KEY, &intent, None) {
            assert_eq!(retry["status"], "rejected");
        }
        assert!(build_approval(&fixture, root, BUILD_KEY, &intent, Some("approve-once")).is_none());
        assert_eq!(fs::read(&path).unwrap(), rejected);
        let records = ApprovalStore::inspect(&path).unwrap();
        assert_eq!(records.len(), 2);
        let id = pending["approval_request_id"].as_str().unwrap();
        let build = records.iter().find(|r| r.request.request_id == id).unwrap();
        assert_eq!(build.status, ApprovalStatus::Rejected);
        assert_eq!(build.scope, None);
    }

    #[test]
    fn same_publication_supports_independent_build_decisions() {
        let (fixture, intent) = published_build();
        let root = fixture.workspace.path();
        let path = fixture.config.approvals_path();
        let second_key = "verify-sum-second";
        let first = request_build(&fixture, &intent);
        let second = build_approval(&fixture, root, second_key, &intent, None).unwrap();
        assert_eq!(second["status"], "pending");
        let first_id = first["approval_request_id"].as_str().unwrap();
        let second_id = second["approval_request_id"].as_str().unwrap();
        assert_ne!(first_id, second_id);

        let approved =
            build_approval(&fixture, root, BUILD_KEY, &intent, Some("approve-once")).unwrap();
        assert_eq!(approved["status"], "approved");
        assert_eq!(approved["scope"], "once");
        let second_pending = ApprovalStore::open(&path).latest(second_id).unwrap();
        assert_eq!(second_pending.status, ApprovalStatus::Pending);
        assert_eq!(second_pending.scope, None);

        let rejected = build_approval(&fixture, root, second_key, &intent, Some("reject")).unwrap();
        assert_eq!(rejected["status"], "rejected");
        let records = ApprovalStore::inspect(&path).unwrap();
        assert_eq!(records.len(), 3);
        let first = records
            .iter()
            .find(|r| r.request.request_id == first_id)
            .unwrap();
        let second = records
            .iter()
            .find(|r| r.request.request_id == second_id)
            .unwrap();
        assert_eq!(first.status, ApprovalStatus::Approved);
        assert_eq!(first.scope, Some(ApprovalScope::Once));
        assert_eq!(second.status, ApprovalStatus::Rejected);
        assert_eq!(second.scope, None);
        assert!(records.iter().any(|r| r.status == ApprovalStatus::Consumed));
    }

    #[test]
    fn repeated_build_decision_rejects_invalid_resolved_at_without_appending() {
        use chrono::{Duration, Utc};
        use steerbox::approval_contract::ApprovalRecord;
        for (action, status) in [("approve-once", "approved"), ("reject", "rejected")] {
            let (fixture, intent) = published_build();
            let root = fixture.workspace.path();
            let path = fixture.config.approvals_path();
            let pending = request_build(&fixture, &intent);
            let prefix = fs::read_to_string(&path).unwrap();
            let decide = || build_approval(&fixture, root, BUILD_KEY, &intent, Some(action));
            assert_eq!(decide().unwrap()["status"], status);
            let ledger = fs::read_to_string(&path).unwrap();
            let mut record: ApprovalRecord =
                serde_json::from_str(ledger.strip_prefix(&prefix).unwrap()).unwrap();
            assert_eq!(pending["approval_request_id"], record.request.request_id);
            let created = record.request.created_at;
            let expires = record.request.expires_at;
            let resolved = record.resolved_at.unwrap();
            assert!(created <= resolved && resolved < expires);
            let future = expires - Duration::minutes(1);
            assert!(Utc::now() < future && future < expires);
            for invalid in [created - Duration::seconds(1), expires, future] {
                record.resolved_at = Some(invalid);
                let forged = format!("{prefix}{}\n", serde_json::to_string(&record).unwrap());
                fs::write(&path, &forged).unwrap();
                assert!(decide().is_none(), "{action}: resolved_at={invalid}");
                assert_eq!(fs::read(&path).unwrap(), forged.as_bytes());
            }
        }
    }

    #[test]
    fn build_request_never_pushes_readable_history_over_the_replay_limit() {
        let (fixture, intent) = published_build();
        let path = fixture.config.approvals_path();
        let original = fs::read_to_string(&path).unwrap();
        // Replay permits identical consecutive snapshots. Pad only with legal JSON whitespace.
        let last = original.lines().last().unwrap();
        let mut padded = original.clone();
        let limit = 4 * 1024 * 1024;
        for _ in 0..4 {
            padded.push_str(last);
            let remaining = limit - 1 - padded.len();
            let spaces = (1024 * 1024 - 1 - last.len()).min(remaining - 1);
            padded.extend(std::iter::repeat_n(' ', spaces));
            padded.push('\n');
        }
        assert_eq!(padded.len(), limit - 1);
        fs::write(&path, &padded).unwrap();
        assert!(preflight(&fixture).status.success());
        assert!(
            build_approval(&fixture, fixture.workspace.path(), BUILD_KEY, &intent, None).is_none()
        );
        assert_eq!(fs::read(&path).unwrap(), padded.as_bytes());
        assert!(preflight(&fixture).status.success());
    }

    #[test]
    fn build_approval_rejects_invalid_stored_times_without_appending() {
        use chrono::{Duration, Utc};

        let (fixture, intent) = published_build();
        let root = fixture.workspace.path();
        let pending = request_build(&fixture, &intent);
        let id = pending["approval_request_id"].as_str().unwrap();
        let path = fixture.config.approvals_path();
        let original = fs::read_to_string(&path).unwrap();
        let now = Utc::now();
        let cases = [
            (
                "future",
                now + Duration::hours(1),
                now + Duration::minutes(75),
            ),
            (
                "too long",
                now - Duration::minutes(1),
                now + Duration::hours(24),
            ),
            (
                "expired",
                now - Duration::minutes(30),
                now - Duration::minutes(15),
            ),
        ];
        for (case, created, expires) in cases {
            assert!(expires > created, "{case}");
            let mut forged = String::new();
            let mut matched = 0;
            for line in original.split_inclusive('\n') {
                let mut row: Value = serde_json::from_str(line).unwrap();
                if row["request"]["request_id"] == id {
                    assert_eq!(row["status"], "pending");
                    row["request"]["created_at"] = json!(created);
                    row["request"]["expires_at"] = json!(expires);
                    forged.push_str(&row.to_string());
                    forged.push('\n');
                    matched += 1;
                } else {
                    forged.push_str(line);
                }
            }
            assert_eq!(matched, 1);
            fs::write(&path, &forged).unwrap();
            for action in [None, Some("approve-once"), Some("reject")] {
                assert!(
                    build_approval(&fixture, root, BUILD_KEY, &intent, action).is_none(),
                    "{case}: {action:?}"
                );
                assert_eq!(fs::read(&path).unwrap(), forged.as_bytes(), "{case}");
            }
        }
    }
}

#[test]
fn verify_source_returns_the_original_verification_without_writing() {
    let fixture = Fixture::new();
    let applied = fixture.apply();
    assert!(applied.status.success(), "{applied:?}");
    let output = fixture.verify_source("sum-fix", fixture.workspace.path());
    assert_original_verification(&applied, output);
}

fn assert_original_verification(applied: &Output, output: Output) {
    assert!(output.status.success(), "{output:?}");
    let receipt: Value = serde_json::from_slice(&applied.stdout).unwrap();
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["status"], "verified");
    assert_eq!(result["bytes_verified"], true);
    assert_eq!(result["tests_run"], false);
    assert!(receipt["verification_event_id"].is_string());
    assert!(receipt["verification_sequence"].is_u64());
    for key in ["verification_event_id", "verification_sequence"] {
        assert_eq!(result[key], receipt[key], "{key}");
    }
    let receipt_feedback = &receipt["model_feedback"];
    let result_feedback = &result["model_feedback"];
    assert_eq!(receipt_feedback, result_feedback);
    assert_eq!(result_feedback["schema"], "steerbox-source-feedback:1");
    assert_eq!(result_feedback["status"], "verified");
    assert_eq!(result_feedback["bytes_verified"], true);
    assert_eq!(result_feedback["tests_run"], false);
    assert_eq!(result_feedback["after_sha256"], result["after_sha256"]);
    assert_eq!(result_feedback["path"], receipt_feedback["path"]);
    assert_eq!(
        result_feedback["verification_event_id"],
        result["verification_event_id"]
    );
    assert_eq!(
        result_feedback["verification_sequence"],
        result["verification_sequence"]
    );
}

fn published_source() -> Fixture {
    let fixture = Fixture::new();
    let applied = fixture.apply();
    assert!(applied.status.success(), "{applied:?}");
    fixture
}

fn assert_verify_rejected(output: Output) {
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&output.stderr).lines().next(),
        Some("steerbox: source publication could not be verified")
    );
}

#[test]
fn verify_source_rejects_changed_bytes_without_restoring_them() {
    let fixture = published_source();
    let root = fixture.workspace.path();
    fs::write(root.join(TARGET), SOURCE).unwrap();
    assert_verify_rejected(fixture.verify_source("sum-fix", root));
}

#[test]
fn verify_source_rejects_identical_bytes_in_another_workspace() {
    let fixture = published_source();
    let original = snapshot(fixture.workspace.path());
    let other = tempfile::tempdir().unwrap();
    seed_workspace(other.path());
    fs::write(other.path().join(TARGET), CANDIDATE).unwrap();
    assert_verify_rejected(fixture.verify_source("sum-fix", other.path()));
    assert_eq!(snapshot(fixture.workspace.path()), original);
}

#[test]
fn verify_source_rejects_another_run_key() {
    let fixture = published_source();
    assert_verify_rejected(fixture.verify_source("other-sum-fix", fixture.workspace.path()));
}

#[test]
fn verify_source_rejects_missing_approval_without_recreating_it() {
    let fixture = published_source();
    fs::remove_file(fixture.config.approvals_path()).unwrap();
    assert_verify_rejected(fixture.verify_source("sum-fix", fixture.workspace.path()));
}

#[test]
fn verify_source_rejects_missing_event_log_without_creating_it() {
    let fixture = published_source();
    fs::remove_file(fixture.config.events_path()).unwrap();
    assert_verify_rejected(fixture.verify_source("sum-fix", fixture.workspace.path()));
}

#[test]
fn verify_source_rejects_approved_but_unconsumed_request() {
    let fixture = published_source();
    let path = fixture.config.approvals_path();
    let log = fs::read_to_string(&path).unwrap();
    let (approved, _) = log.strip_suffix('\n').unwrap().rsplit_once('\n').unwrap();
    fs::write(&path, format!("{approved}\n")).unwrap();
    let approvals = ApprovalStore::inspect(&path).unwrap();
    assert_eq!(approvals.len(), 1);
    assert_eq!(approvals[0].status, ApprovalStatus::Approved);
    assert_eq!(approvals[0].scope, Some(ApprovalScope::Once));
    assert_verify_rejected(fixture.verify_source("sum-fix", fixture.workspace.path()));
}

#[test]
fn verify_source_rejects_unterminated_event_or_approval_without_repair() {
    let fixture = published_source();
    for path in [
        fixture.config.events_path(),
        fixture.config.approvals_path(),
    ] {
        let log = fs::read_to_string(&path).unwrap();
        fs::write(&path, log.strip_suffix('\n').unwrap()).unwrap();
        assert_verify_rejected(fixture.verify_source("sum-fix", fixture.workspace.path()));
        fs::write(&path, log).unwrap();
    }
}

#[test]
fn verify_source_rejects_held_approval_or_event_lock() {
    let fixture = Fixture::new();
    let applied = fixture.apply();
    assert!(applied.status.success(), "{applied:?}");
    let mut approval_lock = fixture.config.approvals_path().into_os_string();
    approval_lock.push(".lock");
    for path in [fixture.config.events_path(), PathBuf::from(approval_lock)] {
        let held = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        held.try_lock().unwrap();
        let output = fixture.verify_source("sum-fix", fixture.workspace.path());
        held.unlock().unwrap();
        assert_verify_rejected(output);
        assert_original_verification(
            &applied,
            fixture.verify_source("sum-fix", fixture.workspace.path()),
        );
    }
}

#[test]
fn verify_source_rejects_group_or_world_writable_audit_files() {
    let fixture = published_source();
    for path in [
        fixture.config.events_path(),
        fixture.config.approvals_path(),
    ] {
        let original = fs::metadata(&path).unwrap().permissions();
        for mode in [0o620, 0o602] {
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            assert_verify_rejected(fixture.verify_source("sum-fix", fixture.workspace.path()));
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                mode
            );
        }
        fs::set_permissions(&path, original).unwrap();
    }
}

#[test]
fn verify_source_rejects_mismatched_event_and_result_identities() {
    let fixture = published_source();
    let path = fixture.config.events_path();
    let log = fs::read_to_string(&path).unwrap();
    let mut rows: Vec<_> = log.lines().map(str::to_owned).collect();
    let (index, verified) = rows
        .iter()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .enumerate()
        .find(|(_, event)| event["event_type"] == "source_bytes_verified")
        .unwrap();
    let mut reject = |event: Value| {
        rows[index] = event.to_string();
        fs::write(&path, rows.join("\n") + "\n").unwrap();
        assert_verify_rejected(fixture.verify_source("sum-fix", fixture.workspace.path()));
    };
    for (field, other) in [
        ("project_id", "other-project"),
        ("task_run_id", "task-other"),
        ("attempt_id", "loop-sum-fix:attempt:2"),
    ] {
        let mut event = verified.clone();
        assert_ne!(event[field].as_str().unwrap(), other);
        event[field] = json!(other);
        reject(event);
    }
    for (field, other) in [
        ("loop_run_id", "loop-other"),
        ("task_run_id", "task-other"),
        ("attempt_id", "loop-sum-fix:attempt:2"),
    ] {
        let mut event = verified.clone();
        assert_ne!(event[field].as_str().unwrap(), other);
        event["payload"][field] = json!(other);
        reject(event);
    }
    let mut wrong_step = verified.clone();
    wrong_step["step_id"] = json!("step-2");
    reject(wrong_step);

    let mut event = verified;
    event["payload"]["verification_result"]["attempt_id"] = json!("loop-sum-fix:attempt:2");
    reject(event);
}

#[test]
fn verify_source_rejects_invalid_verification_history() {
    let fixture = published_source();
    let path = fixture.config.events_path();
    let log = fs::read_to_string(&path).unwrap();
    let original: Vec<String> = log.lines().map(str::to_owned).collect();
    let index = |kind: &str| {
        original
            .iter()
            .position(|line| serde_json::from_str::<Value>(line).unwrap()["event_type"] == kind)
            .unwrap()
    };
    let verified = index("source_bytes_verified");
    let completed = index("loop_completed");
    assert!(verified < completed);

    for fault in [
        "missing-result",
        "duplicate-key",
        "out-of-order",
        "wrong-aggregate",
    ] {
        let mut rows = original.clone();
        match fault {
            "missing-result" => {
                let mut event: Value = serde_json::from_str(&rows[verified]).unwrap();
                event["payload"]
                    .as_object_mut()
                    .unwrap()
                    .remove("verification_result")
                    .unwrap();
                rows[verified] = event.to_string();
            }
            "duplicate-key" => {
                // Leave the valid result last so a last-key-wins parser would accept it.
                let at = rows[verified].find(r#""verification_result""#).unwrap();
                rows[verified].insert_str(at, r#""verification_result":null,"#);
            }
            "out-of-order" => rows.swap(verified, completed),
            "wrong-aggregate" => {
                let mut event: Value = serde_json::from_str(&rows[completed]).unwrap();
                assert_eq!(event["aggregate_id"], "loop-sum-fix");
                event["aggregate_id"] = json!("loop-other");
                rows[completed] = event.to_string();
            }
            _ => unreachable!(),
        }
        fs::write(&path, rows.join("\n") + "\n").unwrap();
        assert_verify_rejected(fixture.verify_source("sum-fix", fixture.workspace.path()));
    }
}

#[test]
fn apply_source_rejects_missing_approval_and_wrong_digests_before_writing() {
    let before = digest(SOURCE);
    let after = digest(CANDIDATE);
    let wrong = digest("different version");
    for (version, approval) in [
        (before.as_str(), vec![]),
        (before.as_str(), vec![after.as_str()]),
        (wrong.as_str(), vec!["--approve-once", after.as_str()]),
        (before.as_str(), vec!["--approve-once", wrong.as_str()]),
    ] {
        let fixture = Fixture::new();
        let original = snapshot(fixture.workspace.path());
        assert_rejected(fixture.run(version, &approval));
        assert_eq!(snapshot(fixture.workspace.path()), original);
    }
}

#[test]
fn apply_source_honors_prequeued_cancel_and_pause_before_writing() {
    for (kind, transition) in [
        (CommandKind::Cancel, "loop_cancelled"),
        (CommandKind::Pause, "loop_paused"),
    ] {
        let fixture = Fixture::new();
        let original = snapshot(fixture.workspace.path());
        let inbox = UserCommandInbox::open(fixture.config.commands_path());
        let command = UserCommand::new(
            "stop",
            "actor",
            &fixture.config.project_ref,
            "goal-sum-fix",
            "task-sum-fix",
            "loop-sum-fix",
            kind,
            "stop",
            json!({}),
        )
        .unwrap();
        assert_eq!(
            inbox.submit(command).unwrap().status,
            CommandStatus::Pending
        );
        assert_rejected(fixture.apply());
        assert_eq!(snapshot(fixture.workspace.path()), original);
        assert_eq!(inbox.latest("stop").unwrap().status, CommandStatus::Applied);
        let events = EventLog::open(fixture.config.events_path())
            .unwrap()
            .read_all()
            .unwrap();
        assert!(events.iter().any(|event| {
            event.event_type == transition
                && event.loop_run_id.as_deref() == Some("loop-sum-fix")
                && event.task_run_id.as_deref() == Some("task-sum-fix")
                && event.payload["command_id"] == "stop"
        }));
        assert!(!events.iter().any(|event| matches!(
            event.event_type.as_str(),
            "file_change_recorded" | "loop_completed"
        )));
    }
}

#[test]
fn apply_source_rejects_runtime_and_workspace_nested_in_either_direction() {
    for workspace_inside_runtime in [false, true] {
        let fixture = Fixture::new();
        let runtime = fixture.config.events_path().parent().unwrap().to_owned();
        fs::create_dir_all(&runtime).unwrap();
        let workspace = if workspace_inside_runtime {
            runtime.join("workspace")
        } else {
            fixture.project.path().to_owned()
        };
        seed_workspace(&workspace);
        // The project now includes the source itself, so compare the entire tree.
        let original = snapshot(fixture.project.path());
        assert_rejected(fixture.run_in(
            &workspace,
            &digest(SOURCE),
            &["--approve-once", &digest(CANDIDATE)],
        ));
        assert_eq!(snapshot(fixture.project.path()), original);
    }
}

#[test]
fn publication_failure_closes_the_step_and_preserves_existing_temporary() {
    let fixture = Fixture::new();
    let root = fixture.workspace.path();
    let target = root.join(TARGET);
    let mut collision = PathBuf::new();
    let result = fixture.run_with_setup(
        root,
        TARGET,
        &digest(SOURCE),
        &["--approve-once", &digest(CANDIDATE)],
        |pid| {
            collision = target.with_extension(format!("rs.steerbox-tmp-{pid}"));
            fs::write(&collision, "untouched").unwrap();
        },
    );
    assert_rejected(result);
    assert_eq!(fs::read_to_string(collision).unwrap(), "untouched");
    assert_eq!(fs::read_to_string(target).unwrap(), SOURCE);
    let events = EventLog::open(fixture.config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    let kinds: Vec<_> = events.iter().map(|e| e.event_type.as_str()).collect();
    assert!(kinds.ends_with(&["workspace_recovery_required", "step_failed", "loop_failed"]));
    assert!(!kinds.contains(&"file_change_recorded"));
    assert_eq!(
        ApprovalStore::inspect(fixture.config.approvals_path()).unwrap()[0].status,
        ApprovalStatus::Consumed
    );
}

#[test]
fn publication_capacity_refuses_insufficient_event_records_before_approval() {
    for records in [9_991, 9_992] {
        let fixture = Fixture::new();
        seed_capacity_events(&fixture, records, 0);
        assert_capacity_refusal(&fixture);
    }
}

#[test]
fn publication_capacity_allows_exact_event_record_reserve() {
    let fixture = Fixture::new();
    seed_capacity_events(&fixture, 9_990, 0);
    let output = fixture.apply();
    assert!(output.status.success(), "{output:?}");
    let history = fs::read_to_string(fixture.config.events_path()).unwrap();
    // Successful publication uses nine records. The tenth is reserved for a
    // complete verification append whose sync fails before failure cleanup.
    assert_eq!(history.lines().count(), 9_999);
    assert_eq!(
        fs::read_to_string(fixture.workspace.path().join(TARGET)).unwrap(),
        CANDIDATE
    );
}

#[test]
fn publication_capacity_refuses_insufficient_event_bytes_before_approval() {
    let fixture = Fixture::new();
    seed_capacity_events(&fixture, 32, 16 * 1024 * 1024 - 4096);
    assert_capacity_refusal(&fixture);
}

#[test]
fn publication_capacity_includes_pending_inbox_events() {
    let fixture = Fixture::new();
    seed_capacity_events(&fixture, 9_990, 0);
    let inbox = UserCommandInbox::open(fixture.config.commands_path());
    inbox
        .submit(
            UserCommand::new(
                "capacity-command",
                "operator",
                &fixture.config.project_ref,
                "goal-sum-fix",
                "task-sum-fix",
                "loop-sum-fix",
                CommandKind::Pause,
                "capacity-command",
                json!({}),
            )
            .unwrap(),
        )
        .unwrap();
    assert_capacity_refusal(&fixture);
    assert_eq!(
        inbox.latest("capacity-command").unwrap().status,
        CommandStatus::Pending
    );
}

#[test]
fn publication_capacity_refuses_insufficient_audit_records_before_approval() {
    let fixture = Fixture::new();
    seed_capacity_events(&fixture, 0, 0);
    seed_capacity_traces(&fixture, 9_999, 0);
    let before = fs::read(fixture.config.traces_path()).unwrap();
    assert_capacity_refusal(&fixture);
    assert_eq!(fs::read(fixture.config.traces_path()).unwrap(), before);
}

#[test]
fn publication_capacity_refuses_insufficient_audit_bytes_before_approval() {
    let fixture = Fixture::new();
    seed_capacity_events(&fixture, 0, 0);
    seed_capacity_traces(&fixture, 8, 4 * 1024 * 1024 - 1024);
    let before = fs::read(fixture.config.traces_path()).unwrap();
    assert_capacity_refusal(&fixture);
    assert_eq!(fs::read(fixture.config.traces_path()).unwrap(), before);
}

fn seed_capacity_traces(fixture: &Fixture, records: usize, total_bytes: usize) {
    let mut bytes = Vec::new();
    for offset in 0..records {
        let mut row = json!({
            "trace_id": format!("capacity-trace-{offset}"),
            "goal_id": "goal-other", "loop_run_id": "loop-other",
            "step_id": "step-other", "kind": "tool_completed", "summary": "",
            "occurred_at": "2026-12-17T00:00:00Z",
        });
        let base = serde_json::to_vec(&row).unwrap().len() + 1;
        if total_bytes > 0 {
            let target = (total_bytes - bytes.len()) / (records - offset);
            assert!(target >= base && target < 1024 * 1024);
            row["summary"] = json!("x".repeat(target - base));
        }
        serde_json::to_writer(&mut bytes, &row).unwrap();
        bytes.push(b'\n');
    }
    if total_bytes > 0 {
        assert_eq!(bytes.len(), total_bytes);
    }
    fs::write(fixture.config.traces_path(), bytes).unwrap();
}

fn seed_capacity_events(fixture: &Fixture, records: usize, total_bytes: usize) {
    EventLog::open(fixture.config.events_path()).unwrap();
    let mut bytes = Vec::new();
    for offset in 0..records {
        let mut event = EventEnvelope::new(
            "loop_run",
            format!("capacity-{offset}"),
            "loop_started",
            "other",
            "other",
            json!({}),
        )
        .unwrap();
        event.sequence_no = Some(offset as u64 + 1);
        let base = serde_json::to_vec(&event).unwrap().len() + 1;
        if total_bytes > 0 {
            let target = (total_bytes - bytes.len()) / (records - offset);
            assert!(target > base + 14 && target < 1024 * 1024);
            event.payload = json!({"padding": "x".repeat(target - base - 12)});
        }
        serde_json::to_writer(&mut bytes, &event).unwrap();
        bytes.push(b'\n');
    }
    if total_bytes > 0 {
        assert_eq!(bytes.len(), total_bytes);
    }
    fs::write(fixture.config.events_path(), bytes).unwrap();
}

fn assert_capacity_refusal(fixture: &Fixture) {
    let workspace = snapshot(fixture.workspace.path());
    let history = fs::read(fixture.config.events_path()).unwrap();
    let output = fixture.apply();
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("capacity"),
        "{output:?}"
    );
    assert_rejected(output);
    assert_eq!(snapshot(fixture.workspace.path()), workspace);
    assert_eq!(fs::read(fixture.config.events_path()).unwrap(), history);
    assert!(ApprovalStore::inspect(fixture.config.approvals_path())
        .unwrap()
        .is_empty());
}

#[test]
fn event_sequence_exhaustion_is_rejected_before_publication_or_approval() {
    let control = Fixture::new();
    assert!(control.apply().status.success());
    let events = EventLog::open(control.config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    for kind in [
        "file_change_recorded",
        "source_bytes_verified",
        "step_completed",
        "loop_completed",
    ] {
        let fixture = Fixture::new();
        let path = fixture.config.events_path();
        EventLog::open(&path).unwrap();
        let index = events
            .iter()
            .position(|event| event.event_type == kind)
            .unwrap();
        let mut prior = EventEnvelope::new(
            "loop_run",
            "other",
            "loop_started",
            "other",
            "other",
            json!({}),
        )
        .unwrap();
        prior.sequence_no = Some(u64::MAX - index as u64 - 1);
        fs::write(
            &path,
            format!("{prior}\n", prior = serde_json::to_string(&prior).unwrap()),
        )
        .unwrap();
        let output = fixture.apply();
        let diagnostic = String::from_utf8_lossy(&output.stderr);
        assert!(diagnostic.contains("capacity"), "{kind}: {diagnostic}");
        assert_rejected(output);
        assert_eq!(
            fs::read_to_string(fixture.workspace.path().join(TARGET)).unwrap(),
            SOURCE
        );
        let history = fs::read_to_string(path).unwrap();
        let last: EventEnvelope = serde_json::from_str(history.lines().last().unwrap()).unwrap();
        assert_eq!(last.event_type, "loop_started");
        assert_eq!(last.sequence_no, prior.sequence_no);
        assert_eq!(history.lines().count(), 1);
        assert!(!history.contains("source_patch_started"));
        assert!(ApprovalStore::inspect(fixture.config.approvals_path())
            .unwrap()
            .is_empty());
    }
}

#[test]
fn refuses_unterminated_history_from_another_run_before_approval() {
    let prior = Fixture::new();
    assert!(prior.apply().status.success());
    for path in [
        prior.config.tool_calls_path(),
        prior.config.traces_path(),
        prior.config.checkpoints_path(),
        prior.config.side_effects_path(),
        prior.config.approvals_path(),
    ] {
        let fixture = Fixture::new();
        let directory = fixture.config.events_path().parent().unwrap().to_owned();
        fs::create_dir_all(&directory).unwrap();
        let destination = directory.join(path.file_name().unwrap());
        let mut records = fs::read_to_string(path).unwrap();
        assert_eq!(records.pop(), Some('\n'));
        let mut rows: Vec<Value> = records
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        for record in &mut rows {
            if let Some(request) = record.get_mut("request") {
                request["session_id"] = json!("loop-other");
                request["task_run_id"] = json!("task-other");
                request["request_id"] = json!("other-approval");
            } else {
                record["loop_run_id"] = json!("loop-other");
                if let Some(task) = record.get_mut("task_run_id") {
                    *task = json!("task-other");
                }
            }
        }
        let text = rows
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&destination, &text).unwrap();
        fs::set_permissions(&destination, fs::Permissions::from_mode(0o600)).unwrap();
        let original = snapshot(fixture.workspace.path());
        let output = fixture.apply();
        assert!(String::from_utf8_lossy(&output.stderr)
            .starts_with("steerbox: source patch history unavailable"));
        assert_rejected(output);
        assert_eq!(fs::read_to_string(destination).unwrap(), text);
        assert_eq!(snapshot(fixture.workspace.path()), original);
        assert!(ApprovalStore::inspect(fixture.config.approvals_path())
            .unwrap()
            .iter()
            .all(|r| r.request.session_id != "loop-sum-fix"));
    }
}

#[test]
fn apply_source_rejects_orphan_tool_records_and_broken_history() {
    let first = Fixture::new();
    assert!(first.apply().status.success());
    for corrupt in [true, false] {
        let fixture = Fixture::new();
        let tools = fixture.config.tool_calls_path();
        fs::create_dir_all(tools.parent().unwrap()).unwrap();
        if corrupt {
            fs::write(&tools, b"broken record\n").unwrap();
        } else {
            fs::copy(first.config.tool_calls_path(), &tools).unwrap();
        }
        fs::set_permissions(&tools, fs::Permissions::from_mode(0o600)).unwrap();
        let original = snapshot(fixture.workspace.path());
        assert_rejected(fixture.apply());
        assert_eq!(snapshot(fixture.workspace.path()), original);
        assert!(!fixture.config.approvals_path().exists());
    }
}

#[test]
fn apply_source_cannot_reuse_run_key_even_after_restoring_source() {
    let fixture = Fixture::new();
    let target = fixture.workspace.path().join(TARGET);
    assert!(fixture.apply().status.success());
    assert_eq!(fs::read(&target).unwrap(), CANDIDATE.as_bytes());
    let history = snapshot(fixture.project.path());
    assert_rejected(fixture.apply());
    assert_eq!(fs::read(&target).unwrap(), CANDIDATE.as_bytes());
    assert_eq!(snapshot(fixture.project.path()), history);

    // Remove stale content as a possible explanation for rejecting this replay.
    fs::write(&target, SOURCE).unwrap();
    assert_rejected(fixture.apply());
    assert_eq!(fs::read(&target).unwrap(), SOURCE.as_bytes());
    assert_eq!(snapshot(fixture.project.path()), history);
}

const UNITS: &str = "src/units.rs";
const SCALE: &str = "pub const SCALE: u32 = 10;\n";
const UPDATED_SCALE: &str = "pub const SCALE: u32 = 12;\n";
const SOURCES: &[(&str, &str)] = &[(TARGET, SOURCE), (UNITS, SCALE)];
const SET_RUN_KEY: &str = "sum-fix";

fn source_decision_with(expected: &str, replacement: &str) -> String {
    json!({
        "decision": "complete_loop", "summary": "fix empty sum",
        "action": {
            "schema_version": 1, "action_id": "fix", "tool_id": "propose_source_patch",
            "parameters": {"path": TARGET, "expected": expected, "replacement": replacement},
            "path_scope": {"root": "/workspace", "allowed_paths": [TARGET]},
            "verification": {"verifier_tool_id": "preview_source", "parameters": {"path": TARGET}}
        }
    })
    .to_string()
}

fn source_decision(replacement: &str) -> String {
    source_decision_with(EXPECTED, replacement)
}

fn proposal_source_id(events: &[EventEnvelope]) -> String {
    events
        .iter()
        .find(|event| {
            event.event_type == "model_call_completed"
                && event.loop_run_id.as_deref() == Some("loop-propose")
                && event.payload.get("staged_proposal").is_some()
        })
        .unwrap()
        .payload["model_call_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn proposal_selector_for_loop(
    events: &[EventEnvelope],
    loop_id: &str,
    directory: &Path,
    authorization: &str,
) -> ProposalSourceSelector {
    let started = events
        .iter()
        .find(|event| {
            event.event_type == "loop_started" && event.loop_run_id.as_deref() == Some(loop_id)
        })
        .unwrap();
    ProposalSourceSelector {
        loop_run_id: started.loop_run_id.clone().unwrap(),
        task_run_id: started.task_run_id.clone().unwrap(),
        attempt_id: started.attempt_id.clone().unwrap(),
        directory: directory.to_owned(),
        authorization: authorization.to_owned(),
    }
}

fn proposal_selector(
    events: &[EventEnvelope],
    directory: &Path,
    authorization: &str,
) -> ProposalSourceSelector {
    proposal_selector_for_loop(events, "loop-propose", directory, authorization)
}

fn private_proposal_directory(fixture: &Fixture) -> (tempfile::TempDir, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let canonical_root = root.path().canonicalize().unwrap();
    let directory = canonical_root.join("out");
    fs::create_dir(&directory).unwrap();
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(!directory.starts_with(fixture.workspace.path()));
    assert!(!fixture.workspace.path().starts_with(&directory));
    assert!(!directory.starts_with(&fixture.config.data_root));
    assert!(!fixture.config.data_root.starts_with(&directory));
    (root, directory)
}

fn completed_chat_proposal(
    fixture: &Fixture,
    raw: &str,
) -> (tempfile::TempDir, PathBuf, ProposalSourceSelector) {
    let (_private_root, private) = private_proposal_directory(fixture);
    let authorization = "synthetic-source-proposal-authorization";
    let outcome = run_source_proposal(
        fixture,
        OPENAI_COMPATIBLE_CHAT_PROTOCOL,
        raw,
        Some((&private, authorization)),
        false,
    )
    .unwrap();
    assert_eq!(outcome.source_proposal_decision(), Some(raw));
    let events = EventLog::open(fixture.config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    let selector = proposal_selector(&events, &private, authorization);
    (_private_root, private, selector)
}

fn tamper_feedback_allowlist(
    mutated: &mut Vec<EventEnvelope>,
    feedback_loop: &str,
    feedback_attempt: &str,
    mutation: usize,
) {
    let push =
        |mutated: &mut Vec<EventEnvelope>, event_type: &str, event_id: &str, payload: Value| {
            let mut extra = mutated
                .iter()
                .find(|event| {
                    event.loop_run_id.as_deref() == Some(feedback_loop)
                        && event.attempt_id.as_deref() == Some(feedback_attempt)
                        && event.event_type == "step_started"
                })
                .unwrap()
                .clone();
            let next = mutated
                .iter()
                .filter_map(|event| event.sequence_no)
                .max()
                .unwrap()
                + 1;
            extra.event_type = event_type.into();
            extra.event_id = event_id.into();
            extra.sequence_no = Some(next);
            extra.payload = payload;
            mutated.push(extra);
        };
    match mutation {
        0 => push(
            mutated,
            "task_run_heartbeat",
            "feedback-extra-heartbeat",
            json!({}),
        ),
        1 => push(
            mutated,
            "model_quality_assessed",
            "feedback-extra-quality",
            json!({}),
        ),
        2 => push(
            mutated,
            "task_run_evidence",
            "feedback-extra-evidence",
            json!({}),
        ),
        3 => push(
            mutated,
            "loop_completed",
            "feedback-extra-loop-completed",
            json!({"status":"completed"}),
        ),
        4 => push(
            mutated,
            "resolved_loop_stopped",
            "feedback-extra-resolved-stop",
            json!({}),
        ),
        5 => push(
            mutated,
            "unknown_feedback_event",
            "feedback-extra-unknown",
            json!({}),
        ),
        6 => {
            let mut extra = mutated
                .iter()
                .find(|event| {
                    event.loop_run_id.as_deref() == Some(feedback_loop)
                        && event.attempt_id.as_deref() == Some(feedback_attempt)
                        && event.event_type == "step_started"
                })
                .unwrap()
                .clone();
            let next = mutated
                .iter()
                .filter_map(|event| event.sequence_no)
                .max()
                .unwrap()
                + 1;
            extra.event_type = "task_run_model_settled".into();
            extra.event_id = "feedback-unknown-loop-settled".into();
            extra.sequence_no = Some(next);
            extra.loop_run_id = Some("unknown-loop".into());
            extra.aggregate_type = "loop_run".into();
            extra.aggregate_id = "unknown-loop".into();
            extra.payload = json!({});
            mutated.push(extra);
        }
        _ => push(
            mutated,
            "task_run_model_settled",
            "feedback-extra-settled",
            json!({}),
        ),
    }
}

fn tamper_cycle_phase_events(mutated: &mut Vec<EventEnvelope>, mutation: usize) {
    let next_sequence = |mutated: &Vec<EventEnvelope>| {
        mutated
            .iter()
            .filter_map(|event| event.sequence_no)
            .max()
            .unwrap()
            + 1
    };
    let push_for = |mutated: &mut Vec<EventEnvelope>,
                    loop_id: &str,
                    attempt_id: &str,
                    event_type: &str,
                    event_id: &str,
                    payload: Value| {
        let mut extra = mutated
            .iter()
            .find(|event| {
                event.loop_run_id.as_deref() == Some(loop_id)
                    && event.attempt_id.as_deref() == Some(attempt_id)
                    && event.event_type == "step_started"
            })
            .unwrap()
            .clone();
        extra.event_type = event_type.into();
        extra.event_id = event_id.into();
        extra.sequence_no = Some(next_sequence(mutated));
        extra.payload = payload;
        mutated.push(extra);
    };
    let push_root = |mutated: &mut Vec<EventEnvelope>, event_type: &str, event_id: &str| {
        let mut extra = mutated
            .iter()
            .find(|event| event.event_type == "task_run_started")
            .unwrap()
            .clone();
        extra.event_type = event_type.into();
        extra.event_id = event_id.into();
        extra.sequence_no = Some(next_sequence(mutated));
        extra.loop_run_id = None;
        extra.attempt_id = None;
        extra.aggregate_type = "task_run".into();
        extra.aggregate_id = "task-propose".into();
        extra.payload = json!({});
        mutated.push(extra);
    };
    let push_unknown = |mutated: &mut Vec<EventEnvelope>,
                        event_type: &str,
                        event_id: &str,
                        aggregate_type: &str| {
        let mut extra = mutated
            .iter()
            .find(|event| event.event_type == "task_run_started")
            .unwrap()
            .clone();
        extra.event_type = event_type.into();
        extra.event_id = event_id.into();
        extra.sequence_no = Some(next_sequence(mutated));
        extra.loop_run_id = Some("unknown-loop".into());
        extra.attempt_id = None;
        extra.aggregate_type = aggregate_type.into();
        extra.aggregate_id = "unknown-loop".into();
        extra.payload = json!({});
        mutated.push(extra);
    };
    let proposal_loop = if mutation < 6 {
        "loop-propose"
    } else {
        "loop-propose-2"
    };
    let proposal_attempt = if mutation < 6 {
        "loop-propose:attempt:1"
    } else {
        "task-propose:attempt:4"
    };
    let apply_loop = if (6..10).contains(&mutation) {
        "task-propose-source-apply-2"
    } else {
        "task-propose-source-apply-5"
    };
    let apply_attempt = if (6..10).contains(&mutation) {
        "task-propose:attempt:2"
    } else {
        "task-propose:attempt:5"
    };
    match mutation {
        0 | 3 => push_for(
            mutated,
            proposal_loop,
            proposal_attempt,
            "file_change_recorded",
            "phase-extra-proposal-file-change",
            json!({}),
        ),
        1 | 4 => push_for(
            mutated,
            proposal_loop,
            proposal_attempt,
            "source_patch_authorized",
            "phase-extra-proposal-authorized",
            json!({}),
        ),
        2 | 5 => push_for(
            mutated,
            proposal_loop,
            proposal_attempt,
            "source_bytes_verified",
            "phase-extra-proposal-verified",
            json!({}),
        ),
        6 | 10 => push_for(
            mutated,
            apply_loop,
            apply_attempt,
            "model_action_started",
            "phase-extra-apply-action",
            json!({}),
        ),
        7 | 11 => push_for(
            mutated,
            apply_loop,
            apply_attempt,
            "goal_alignment_checked",
            "phase-extra-apply-alignment",
            json!({}),
        ),
        8 | 12 => push_for(
            mutated,
            apply_loop,
            apply_attempt,
            "model_call_started",
            "phase-extra-apply-model",
            json!({}),
        ),
        9 | 13 => push_for(
            mutated,
            apply_loop,
            apply_attempt,
            "verification_started",
            "phase-extra-apply-verification",
            json!({}),
        ),
        14 => push_root(
            mutated,
            "file_change_recorded",
            "phase-extra-root-file-change",
        ),
        15 => push_unknown(
            mutated,
            "file_change_recorded",
            "phase-extra-unknown-loop-write",
            "loop_run",
        ),
        16 => push_unknown(
            mutated,
            "goal_alignment_checked",
            "phase-extra-unknown-loop-alignment",
            "task_run",
        ),
        17 => push_for(
            mutated,
            proposal_loop,
            proposal_attempt,
            "tool_call_requested",
            "phase-extra-proposal-write-tool",
            json!({"tool_id":"edit_source"}),
        ),
        18 => {
            mutated
                .iter_mut()
                .find(|event| {
                    event.loop_run_id.as_deref() == Some("loop-propose")
                        && event.attempt_id.as_deref() == Some("loop-propose:attempt:1")
                        && event.event_type == "step_started"
                })
                .unwrap()
                .project_id = Some("other-project".into());
        }
        19 => {
            mutated
                .iter_mut()
                .find(|event| {
                    event.loop_run_id.as_deref() == Some("loop-propose-2")
                        && event.attempt_id.as_deref() == Some("task-propose:attempt:4")
                        && event.event_type == "step_started"
                })
                .unwrap()
                .goal_id = Some("other-goal".into());
        }
        20 => {
            mutated
                .iter_mut()
                .find(|event| {
                    event.loop_run_id.as_deref() == Some("loop-propose")
                        && event.attempt_id.as_deref() == Some("loop-propose:attempt:1")
                        && event.event_type == "step_started"
                })
                .unwrap()
                .task_id = Some("other-task".into());
        }
        21 => {
            mutated
                .iter_mut()
                .find(|event| {
                    event.loop_run_id.as_deref() == Some("loop-propose-2")
                        && event.attempt_id.as_deref() == Some("task-propose:attempt:4")
                        && event.event_type == "step_started"
                })
                .unwrap()
                .task_run_id = Some("other-task".into());
        }
        22 => {
            mutated
                .iter_mut()
                .find(|event| {
                    event.loop_run_id.as_deref() == Some("loop-propose")
                        && event.attempt_id.as_deref() == Some("loop-propose:attempt:1")
                        && event.event_type == "step_started"
                })
                .unwrap()
                .aggregate_id = "other-step".into();
        }
        23 => {
            mutated
                .iter_mut()
                .find(|event| {
                    event.loop_run_id.as_deref() == Some("loop-propose-2")
                        && event.attempt_id.as_deref() == Some("task-propose:attempt:4")
                        && event.event_type == "loop_started"
                })
                .unwrap()
                .aggregate_id = "other-loop".into();
        }
        24 => {
            mutated
                .iter_mut()
                .find(|event| {
                    event.loop_run_id.as_deref() == Some("task-propose-source-apply-2")
                        && event.attempt_id.as_deref() == Some("task-propose:attempt:2")
                        && event.event_type == "step_started"
                })
                .unwrap()
                .project_id = Some("other-project".into());
        }
        25 => {
            mutated
                .iter_mut()
                .find(|event| {
                    event.loop_run_id.as_deref() == Some("task-propose-source-apply-5")
                        && event.attempt_id.as_deref() == Some("task-propose:attempt:5")
                        && event.event_type == "step_started"
                })
                .unwrap()
                .goal_id = Some("other-goal".into());
        }
        26 => {
            mutated
                .iter_mut()
                .find(|event| {
                    event.loop_run_id.as_deref() == Some("task-propose-source-apply-2")
                        && event.attempt_id.as_deref() == Some("task-propose:attempt:2")
                        && event.event_type == "step_started"
                })
                .unwrap()
                .task_id = Some("other-task".into());
        }
        27 => {
            mutated
                .iter_mut()
                .find(|event| {
                    event.loop_run_id.as_deref() == Some("task-propose-source-apply-5")
                        && event.attempt_id.as_deref() == Some("task-propose:attempt:5")
                        && event.event_type == "step_started"
                })
                .unwrap()
                .task_run_id = Some("other-task".into());
        }
        28 => {
            mutated
                .iter_mut()
                .find(|event| {
                    event.loop_run_id.as_deref() == Some("task-propose-source-apply-2")
                        && event.event_type == "policy_decision"
                })
                .unwrap()
                .aggregate_id = "read_file".into();
        }
        _ => {
            mutated
                .iter_mut()
                .find(|event| {
                    event.loop_run_id.as_deref() == Some("task-propose-source-apply-5")
                        && event.attempt_id.as_deref() == Some("task-propose:attempt:5")
                        && event.event_type == "step_started"
                })
                .unwrap()
                .aggregate_id = "other-step".into();
        }
    }
}

fn tamper_cycle2_feedback_events(mutated: &mut Vec<EventEnvelope>, mutation: usize) {
    let feedback_loop = "task-propose-source-feedback-6";
    let apply_verification_id = mutated
        .iter()
        .find(|event| {
            event.event_type == "source_bytes_verified"
                && event.loop_run_id.as_deref() == Some("task-propose-source-apply-5")
        })
        .unwrap()
        .event_id
        .clone();
    let push = |mutated: &mut Vec<EventEnvelope>, event_type: &str, event_id: &str| {
        let mut extra = mutated
            .iter()
            .find(|event| {
                event.loop_run_id.as_deref() == Some(feedback_loop)
                    && event.event_type == "step_started"
            })
            .unwrap()
            .clone();
        let next = mutated
            .iter()
            .filter_map(|event| event.sequence_no)
            .max()
            .unwrap()
            + 1;
        extra.event_type = event_type.into();
        extra.event_id = event_id.into();
        extra.sequence_no = Some(next);
        extra.payload = json!({});
        mutated.push(extra);
    };
    match mutation {
        0 => {
            mutated
                .iter_mut()
                .find(|event| {
                    event.event_type == "loop_started"
                        && event.loop_run_id.as_deref() == Some(feedback_loop)
                })
                .unwrap()
                .payload
                .as_object_mut()
                .unwrap()
                .remove("source_feedback");
        }
        1 => {
            let finished = mutated
                .iter_mut()
                .find(|event| {
                    event.event_type == "attempt_finished"
                        && event.attempt_id.as_deref() == Some("task-propose:attempt:6")
                })
                .unwrap();
            finished.payload["evidence_refs"]
                .as_array_mut()
                .unwrap()
                .retain(|reference| reference.as_str() != Some(apply_verification_id.as_str()));
        }
        2 => {
            mutated.retain(|event| {
                !(event.event_type == "model_call_completed"
                    && event.loop_run_id.as_deref() == Some(feedback_loop))
            });
        }
        3 => push(
            mutated,
            "model_action_started",
            "cycle2-model-action-started",
        ),
        4 => push(
            mutated,
            "model_action_verified",
            "cycle2-model-action-verified",
        ),
        5 => push(
            mutated,
            "file_change_recorded",
            "cycle2-file-change-recorded",
        ),
        6 => {
            mutated
                .iter_mut()
                .find(|event| {
                    event.event_type == "loop_started"
                        && event.loop_run_id.as_deref() == Some(feedback_loop)
                })
                .unwrap()
                .payload["source_feedback"]["feedback"]["before_sha256"] = json!(digest(SCALE));
        }
        7 => {
            let finished = mutated
                .iter_mut()
                .find(|event| {
                    event.event_type == "attempt_finished"
                        && event.attempt_id.as_deref() == Some("task-propose:attempt:5")
                })
                .unwrap();
            finished.payload["evidence_refs"]
                .as_array_mut()
                .unwrap()
                .retain(|reference| reference.as_str() != Some(apply_verification_id.as_str()));
        }
        8 => {
            mutated
                .iter_mut()
                .find(|event| {
                    event.event_type == "attempt_started"
                        && event.attempt_id.as_deref() == Some("task-propose:attempt:5")
                })
                .unwrap()
                .payload["parent_attempt_id"] = json!("task-propose:attempt:2");
        }
        9 => {
            mutated
                .iter_mut()
                .find(|event| {
                    event.event_type == "attempt_started"
                        && event.attempt_id.as_deref() == Some("task-propose:attempt:6")
                })
                .unwrap()
                .payload["parent_attempt_id"] = json!("task-propose:attempt:4");
        }
        10 => {
            mutated
                .iter_mut()
                .find(|event| {
                    event.event_type == "loop_started"
                        && event.loop_run_id.as_deref() == Some("loop-propose-2")
                })
                .unwrap()
                .payload
                .as_object_mut()
                .unwrap()
                .remove("source_proposal");
        }
        11 => {
            let mut extra = mutated
                .iter()
                .find(|event| event.event_type == "task_run_succeeded")
                .unwrap()
                .clone();
            let next = mutated
                .iter()
                .filter_map(|event| event.sequence_no)
                .max()
                .unwrap()
                + 1;
            extra.event_id = "extra-task-run-succeeded".into();
            extra.sequence_no = Some(next);
            mutated.push(extra);
        }
        12 => {
            let mut extra = mutated
                .iter()
                .find(|event| {
                    event.event_type == "loop_started"
                        && event.loop_run_id.as_deref() == Some(feedback_loop)
                })
                .unwrap()
                .clone();
            let next = mutated
                .iter()
                .filter_map(|event| event.sequence_no)
                .max()
                .unwrap()
                + 1;
            extra.event_id = "extra-loop:started".into();
            extra.loop_run_id = Some("extra-loop".into());
            extra.aggregate_id = "extra-loop".into();
            extra.sequence_no = Some(next);
            mutated.push(extra);
        }
        _ => {
            mutated
                .iter_mut()
                .find(|event| {
                    event.event_type == "model_call_started"
                        && event.loop_run_id.as_deref() == Some(feedback_loop)
                })
                .unwrap()
                .aggregate_type = "task_run".into();
        }
    }
}

fn tamper_feedback_events(mutated: &mut Vec<EventEnvelope>, mutation: usize) {
    let feedback_loop = "task-propose-source-feedback-3";
    let push = |mutated: &mut Vec<EventEnvelope>, event_type: &str, event_id: &str| {
        let mut extra = mutated
            .iter()
            .find(|event| {
                event.loop_run_id.as_deref() == Some(feedback_loop)
                    && event.event_type == "step_started"
            })
            .unwrap()
            .clone();
        let next = mutated
            .iter()
            .filter_map(|event| event.sequence_no)
            .max()
            .unwrap()
            + 1;
        extra.event_type = event_type.into();
        extra.event_id = event_id.into();
        extra.sequence_no = Some(next);
        extra.payload = json!({});
        mutated.push(extra);
    };
    match mutation {
        0 => {
            mutated
                .iter_mut()
                .find(|event| {
                    event.event_type == "loop_started"
                        && event.loop_run_id.as_deref() == Some(feedback_loop)
                })
                .unwrap()
                .payload
                .as_object_mut()
                .unwrap()
                .remove("source_feedback");
        }
        1 => {
            let finished = mutated
                .iter_mut()
                .find(|event| {
                    event.event_type == "attempt_finished"
                        && event.attempt_id.as_deref() == Some("task-propose:attempt:3")
                })
                .unwrap();
            finished.payload["evidence_refs"]
                .as_array_mut()
                .unwrap()
                .retain(|reference| reference.as_str() != Some("step-1:bytes_verified"));
        }
        2 => {
            mutated.retain(|event| {
                !(event.event_type == "model_call_completed"
                    && event.loop_run_id.as_deref() == Some(feedback_loop))
            });
        }
        3 => {
            mutated
                .iter_mut()
                .find(|event| {
                    event.event_type == "attempt_started"
                        && event.attempt_id.as_deref() == Some("task-propose:attempt:2")
                })
                .unwrap()
                .attempt_id = Some("task-propose:attempt:9".into());
        }
        4 => push(
            mutated,
            "model_action_started",
            "feedback-model-action-started",
        ),
        5 => push(
            mutated,
            "model_action_verified",
            "feedback-model-action-verified",
        ),
        6 => push(
            mutated,
            "file_change_recorded",
            "feedback-file-change-recorded",
        ),
        7 => {
            let mut extra = mutated
                .iter()
                .find(|event| {
                    event.event_type == "model_call_started"
                        && event.loop_run_id.as_deref() == Some(feedback_loop)
                })
                .unwrap()
                .clone();
            let next = mutated
                .iter()
                .filter_map(|event| event.sequence_no)
                .max()
                .unwrap()
                + 1;
            extra.event_id = "feedback-other-loop-model-started".into();
            extra.loop_run_id = Some("other-loop".into());
            extra.aggregate_id = "other-loop".into();
            extra.sequence_no = Some(next);
            mutated.push(extra);
        }
        8 => {
            mutated
                .iter_mut()
                .find(|event| {
                    event.event_type == "model_call_started"
                        && event.loop_run_id.as_deref() == Some(feedback_loop)
                })
                .unwrap()
                .loop_run_id = None;
        }
        9 => {
            mutated
                .iter_mut()
                .find(|event| {
                    event.event_type == "model_call_started"
                        && event.loop_run_id.as_deref() == Some(feedback_loop)
                })
                .unwrap()
                .aggregate_type = "task_run".into();
        }
        10 => {
            mutated
                .iter_mut()
                .find(|event| {
                    event.event_type == "loop_started"
                        && event.loop_run_id.as_deref() == Some(feedback_loop)
                })
                .unwrap()
                .payload["source_feedback"]["feedback"]["before_sha256"] = json!(digest(SCALE));
        }
        _ => {
            let finished = mutated
                .iter_mut()
                .find(|event| {
                    event.event_type == "attempt_finished"
                        && event.attempt_id.as_deref() == Some("task-propose:attempt:2")
                })
                .unwrap();
            finished.payload["evidence_refs"]
                .as_array_mut()
                .unwrap()
                .retain(|reference| reference.as_str() != Some("step-1:bytes_verified"));
        }
    }
}

fn run_feedback_cycle_with_continue(
    fixture: &Fixture,
    receipt: &Value,
    continue_task: bool,
) -> steerbox::provider_runner::SourceFeedbackTarget {
    let feedback = SourceFeedback::from_result(receipt).unwrap();
    let feedback_config = RuntimeConfig::from_json_str(
        &json!({
            "schema_version":1, "project_ref":fixture.config.project_ref,
            "data_root":fixture.config.data_root,
            "reported_token_limit":100,
            "model_profiles":[{
                "model_id":"fixture-model", "provider":"openai-compatible",
                "endpoint_protocol":OPENAI_COMPATIBLE_CHAT_PROTOCOL,
                "endpoint":"https://fixture.example.test/v1",
                "auth_ref":"secret-ref:synthetic-feedback",
                "capabilities":["text"]
            }]
        })
        .to_string(),
    )
    .unwrap();
    let target = steerbox::provider_runner::source_feedback_target(
        &feedback_config,
        fixture.workspace.path(),
        "task-propose",
        &feedback,
    )
    .unwrap();
    let observation = feedback
        .task_feedback_observation("Caller observation: metadata only")
        .unwrap();
    let prepared = ForegroundProviderRun::prepare_source_feedback(
        &feedback_config,
        ProviderRunRequest {
            project_id: target.project_id.clone(),
            goal_id: target.goal_id.clone(),
            loop_run_id: target.feedback_loop_id.clone(),
            task_run_id: target.root_task_run_id.clone(),
            model_id: "fixture-model".into(),
            objective: "Assess the verified source change and complete feedback.".into(),
            observation,
        },
        fixture.workspace.path(),
        feedback,
    )
    .unwrap();
    let prepared = if continue_task {
        prepared.with_continue_task().unwrap()
    } else {
        prepared
    };
    struct CompleteScript;
    impl ProviderTransport for CompleteScript {
        fn send(
            &self,
            _: &str,
            _: Option<&str>,
            _: &str,
            _: Duration,
            streaming: bool,
        ) -> Result<TransportResponse, TransportError> {
            assert!(!streaming);
            let content = json!({
                "decision":"complete_loop",
                "summary":"Verified source change; no further action."
            })
            .to_string();
            let response = json!({
                "id":"response-feedback", "model":"fixture-model",
                "choices":[{"message":{"role":"assistant","content":content},
                    "finish_reason":"stop"}],
                "usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}
            });
            Ok(TransportResponse::body(200, response.to_string()))
        }
    }
    prepared
        .run_with_transport(
            CompleteScript,
            EventLog::open(fixture.config.events_path()).unwrap(),
            ModelCallStore::open(fixture.config.model_calls_path()).unwrap(),
            StreamReporter::new(Vec::new()),
        )
        .unwrap();
    target
}

#[allow(clippy::type_complexity)]
fn completed_two_cycle_fixture() -> (
    Fixture,
    Value,
    ProposalSourceSelector,
    tempfile::TempDir,
    Value,
    ProposalSourceSelector,
    tempfile::TempDir,
    BTreeMap<String, String>,
) {
    completed_two_cycle_fixture_with_target(false)
}

fn completed_two_cycle_fixture_with_target(
    different_target: bool,
) -> (
    Fixture,
    Value,
    ProposalSourceSelector,
    tempfile::TempDir,
    Value,
    ProposalSourceSelector,
    tempfile::TempDir,
    BTreeMap<String, String>,
) {
    let fixture = Fixture::new();
    seed_units(fixture.workspace.path());
    let root = fixture.workspace.path();
    let raw1 = source_decision(REPLACEMENT);
    let (private_root1, private1) = private_proposal_directory(&fixture);
    let auth1 = "synthetic-source-proposal-authorization";
    let outcome1 = run_source_proposal_cycle(
        &fixture,
        OPENAI_COMPATIBLE_CHAT_PROTOCOL,
        &raw1,
        SOURCE,
        "values[0]",
        "values[0]",
        Some((&private1, auth1)),
        "loop-propose",
        2,
        None,
    )
    .unwrap();
    assert_eq!(outcome1.source_proposal_decision(), Some(raw1.as_str()));
    let events = EventLog::open(fixture.config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    let selector1 = proposal_selector_for_loop(&events, "loop-propose", &private1, auth1);
    let versions_before1 = SOURCES
        .iter()
        .map(|&(path, contents)| (path.to_owned(), digest(contents)))
        .collect::<BTreeMap<_, _>>();
    let review1 = steerbox::loop_controller::source_patch::review_scoped_in_task(
        fixture.config.config_path().as_path(),
        "task-propose",
        &selector1.attempt_id,
        root,
        &versions_before1,
        selector1.clone(),
        raw1.as_bytes(),
    )
    .unwrap();
    let approval1 = review1["approval_sha256"].as_str().unwrap();
    let receipt1 = steerbox::loop_controller::source_patch::apply_scoped_in_task(
        fixture.config.config_path().as_path(),
        "task-propose",
        &selector1.attempt_id,
        root,
        &versions_before1,
        selector1.clone(),
        approval1,
        raw1.as_bytes(),
    )
    .unwrap();
    run_feedback_cycle_with_continue(&fixture, &receipt1, true);

    let raw2 = if different_target {
        let mut decision: Value =
            serde_json::from_str(&source_decision_with(SCALE, UPDATED_SCALE)).unwrap();
        decision["action"]["parameters"]["path"] = json!(UNITS);
        decision["action"]["path_scope"]["allowed_paths"] = json!([UNITS]);
        decision["action"]["verification"]["parameters"]["path"] = json!(UNITS);
        decision.to_string()
    } else {
        source_decision_with(CYCLE2_EXPECTED, CYCLE2_REPLACEMENT)
    };
    let (private_root2, private2) = private_proposal_directory(&fixture);
    let auth2 = "synthetic-source-proposal-authorization-2";
    let outcome2 = run_source_proposal_cycle(
        &fixture,
        OPENAI_COMPATIBLE_CHAT_PROTOCOL,
        &raw2,
        if different_target { SCALE } else { CANDIDATE },
        if different_target { "SCALE" } else { "0_i64" },
        if different_target {
            "SCALE"
        } else {
            "i64::from(0)"
        },
        Some((&private2, auth2)),
        "loop-propose-2",
        0,
        Some("task-propose:attempt:3"),
    )
    .unwrap();
    assert_eq!(outcome2.source_proposal_decision(), Some(raw2.as_str()));
    let events = EventLog::open(fixture.config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    let selector2 = proposal_selector_for_loop(&events, "loop-propose-2", &private2, auth2);
    let versions_before2 = SOURCES
        .iter()
        .map(|&(path, contents)| {
            let current = if path == TARGET { CANDIDATE } else { contents };
            (path.to_owned(), digest(current))
        })
        .collect::<BTreeMap<_, _>>();
    let review2 = steerbox::loop_controller::source_patch::review_scoped_in_task(
        fixture.config.config_path().as_path(),
        "task-propose",
        &selector2.attempt_id,
        root,
        &versions_before2,
        selector2.clone(),
        raw2.as_bytes(),
    )
    .unwrap();
    let approval2 = review2["approval_sha256"].as_str().unwrap();
    let receipt2 = steerbox::loop_controller::source_patch::apply_scoped_in_task(
        fixture.config.config_path().as_path(),
        "task-propose",
        &selector2.attempt_id,
        root,
        &versions_before2,
        selector2.clone(),
        approval2,
        raw2.as_bytes(),
    )
    .unwrap();
    run_feedback_cycle_with_continue(&fixture, &receipt2, false);
    let cycle2 = cycle2_candidate();
    let versions = SOURCES
        .iter()
        .map(|&(path, contents)| {
            let current = if path == UNITS && different_target {
                UPDATED_SCALE
            } else if path == TARGET && different_target {
                CANDIDATE
            } else if path == TARGET {
                cycle2.as_str()
            } else {
                contents
            };
            (path.to_owned(), digest(current))
        })
        .collect::<BTreeMap<_, _>>();
    (
        fixture,
        receipt1,
        selector1,
        private_root1,
        receipt2,
        selector2,
        private_root2,
        versions,
    )
}

fn applied_cycle_fixture(cycles: u8) -> (Fixture, Value) {
    let fixture = Fixture::new();
    seed_units(fixture.workspace.path());
    let root = fixture.workspace.path();
    let raw = source_decision(REPLACEMENT);
    let (private_root, private_dir) = private_proposal_directory(&fixture);
    let authorization = "synthetic-source-proposal-authorization";
    let outcome = run_source_proposal_cycle(
        &fixture,
        OPENAI_COMPATIBLE_CHAT_PROTOCOL,
        &raw,
        SOURCE,
        "values[0]",
        "values[0]",
        Some((&private_dir, authorization)),
        "loop-propose",
        cycles,
        None,
    )
    .unwrap();
    assert_eq!(outcome.source_proposal_decision(), Some(raw.as_str()));
    let events = EventLog::open(fixture.config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    let selector = proposal_selector_for_loop(&events, "loop-propose", &private_dir, authorization);
    let versions = SOURCES
        .iter()
        .map(|&(path, contents)| (path.to_owned(), digest(contents)))
        .collect::<BTreeMap<_, _>>();
    let review = steerbox::loop_controller::source_patch::review_scoped_in_task(
        fixture.config.config_path().as_path(),
        "task-propose",
        &selector.attempt_id,
        root,
        &versions,
        selector.clone(),
        raw.as_bytes(),
    )
    .unwrap();
    let approval = review["approval_sha256"].as_str().unwrap();
    let receipt = steerbox::loop_controller::source_patch::apply_scoped_in_task(
        fixture.config.config_path().as_path(),
        "task-propose",
        &selector.attempt_id,
        root,
        &versions,
        selector.clone(),
        approval,
        raw.as_bytes(),
    )
    .unwrap();
    drop(private_root);
    (fixture, receipt)
}

fn held_feedback_fixture(cycles: u8, continue_task: bool) -> (Fixture, Value) {
    let (fixture, receipt) = applied_cycle_fixture(cycles);
    run_feedback_cycle_with_continue(&fixture, &receipt, continue_task);
    (fixture, receipt)
}

fn feedback_continuation_prepare(
    fixture: &Fixture,
    receipt: &Value,
) -> Result<BoundedSourceFeedbackProviderRun, ProviderRunError> {
    let feedback = SourceFeedback::from_result(receipt).unwrap();
    let feedback_config = RuntimeConfig::from_json_str(
        &json!({
            "schema_version":1, "project_ref":fixture.config.project_ref,
            "data_root":fixture.config.data_root,
            "reported_token_limit":100,
            "model_profiles":[{
                "model_id":"fixture-model", "provider":"openai-compatible",
                "endpoint_protocol":OPENAI_COMPATIBLE_CHAT_PROTOCOL,
                "endpoint":"https://fixture.example.test/v1",
                "auth_ref":"secret-ref:synthetic-feedback",
                "capabilities":["text"]
            }]
        })
        .to_string(),
    )
    .unwrap();
    let target = steerbox::provider_runner::source_feedback_target(
        &feedback_config,
        fixture.workspace.path(),
        "task-propose",
        &feedback,
    )?;
    let observation = feedback
        .task_feedback_observation("Caller observation: metadata only")
        .ok_or(ProviderRunError::InvalidRequest)?;
    ForegroundProviderRun::prepare_source_feedback(
        &feedback_config,
        ProviderRunRequest {
            project_id: target.project_id.clone(),
            goal_id: target.goal_id.clone(),
            loop_run_id: target.feedback_loop_id.clone(),
            task_run_id: target.root_task_run_id.clone(),
            model_id: "fixture-model".into(),
            objective: "Assess the verified source change and complete feedback.".into(),
            observation,
        },
        fixture.workspace.path(),
        feedback,
    )?
    .with_continue_task()
}

fn continuation_prepare(
    fixture: &Fixture,
    loop_id: &str,
    task_id: &str,
    parent_attempt: &str,
) -> Result<BoundedReadOnlyProviderRun, ProviderRunError> {
    let config = RuntimeConfig::from_json_str(
        &json!({
            "schema_version":1, "project_ref":fixture.config.project_ref,
            "data_root":fixture.config.data_root,
            "reported_token_limit":100,
            "model_profiles":[{"model_id":"fixture-model","provider":"openai-compatible",
                "endpoint_protocol":OPENAI_COMPATIBLE_CHAT_PROTOCOL,
                "endpoint":"https://fixture.example.test/v1",
                "auth_ref":"secret-ref:synthetic-readonly","capabilities":["text"]}]
        })
        .to_string(),
    )
    .unwrap();
    let hashes = SOURCES
        .iter()
        .map(|&(path, contents)| {
            let current = if path == TARGET { CANDIDATE } else { contents };
            digest(current)
        })
        .collect();
    ForegroundProviderRun::prepare_source_proposal(
        &config,
        ProviderRunRequest {
            project_id: config.project_ref.clone(),
            goal_id: "goal-propose".into(),
            loop_run_id: loop_id.into(),
            task_run_id: task_id.into(),
            model_id: "fixture-model".into(),
            objective: "Propose a fix for empty input".into(),
            observation: "Inspect the sum function".into(),
        },
        BoundedReadOnlyRunConfig {
            workspace: fixture.workspace.path().to_owned(),
            allowed_paths: SOURCES.iter().map(|&(path, _)| path.to_owned()).collect(),
            max_iterations: 2,
        },
        "openai-compatible",
        hashes,
    )?
    .with_task_continuation(parent_attempt)
}

#[allow(clippy::too_many_arguments)]
fn run_source_proposal_cycle(
    fixture: &Fixture,
    protocol: &str,
    proposal: &str,
    current_target: &str,
    expected_body: &str,
    hidden_body: &str,
    private_destination: Option<(&Path, &str)>,
    loop_id: &str,
    handoff_cycles: u8,
    continue_parent: Option<&str>,
) -> Result<BoundedReadOnlyProviderRunOutcome, ProviderRunError> {
    struct Script<'a> {
        root: &'a Path,
        protocol: &'a str,
        proposal: &'a str,
        current_hash: String,
        expected_body: &'a str,
        hidden_body: &'a str,
        read_path: &'a str,
        turn: Cell<u8>,
    }

    impl ProviderTransport for Script<'_> {
        fn send(
            &self,
            _: &str,
            _: Option<&str>,
            body: &str,
            _: Duration,
            streaming: bool,
        ) -> Result<TransportResponse, TransportError> {
            assert!(!streaming);
            if self.read_path == TARGET {
                assert!(!body.contains("pub const SCALE"));
            }
            let turn = self.turn.get();
            self.turn.set(turn + 1);
            let content = match turn {
                0 => {
                    assert!(!body.contains(self.hidden_body));
                    json!({
                        "decision":"continue_observation", "summary":"Inspect sum",
                        "action":{
                            "schema_version":1, "action_id":"inspect-sum", "tool_id":"read_file",
                            "parameters":{"path":self.read_path},
                            "path_scope":{"root":self.root, "allowed_paths":[self.read_path]},
                            "verification":{"verifier_tool_id":"file_write_verification",
                                "parameters":{"path":self.read_path, "expected_sha256":self.current_hash}}
                        }
                    })
                    .to_string()
                }
                1 => {
                    assert!(body.contains(self.expected_body));
                    self.proposal.to_owned()
                }
                _ => panic!("unexpected extra provider request"),
            };
            let response = match self.protocol {
                OPENAI_COMPATIBLE_CHAT_PROTOCOL => json!({
                    "id":format!("response-{turn}"), "model":"fixture-model",
                    "choices":[{"message":{"role":"assistant","content":content},"finish_reason":"stop"}],
                    "usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}
                }),
                OPENAI_RESPONSES_PROTOCOL => {
                    let request: Value = serde_json::from_str(body).unwrap();
                    assert!(request.get("input").is_some());
                    assert!(request.get("messages").is_none());
                    json!({
                        "object":"response", "id":format!("response-{turn}"),
                        "model":"fixture-model", "status":"completed",
                        "output":[{"type":"message","role":"assistant","status":"completed",
                            "content":[{"type":"output_text","text":content}]}],
                        "usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5}
                    })
                }
                _ => panic!("unexpected protocol"),
            };
            Ok(TransportResponse::body(200, response.to_string()))
        }
    }

    let root = fixture.workspace.path();
    let original = snapshot(root);
    let config = RuntimeConfig::from_json_str(
        &json!({
            "schema_version":1, "project_ref":fixture.config.project_ref,
            "data_root":fixture.config.data_root,
            "reported_token_limit":100,
            "model_profiles":[{"model_id":"fixture-model","provider":"openai-compatible",
                "endpoint_protocol":protocol,
                "endpoint":"https://fixture.example.test/v1",
                "auth_ref":"secret-ref:synthetic-readonly","capabilities":["text"]}]
        })
        .to_string(),
    )
    .unwrap();
    let hashes = SOURCES
        .iter()
        .map(|&(path, text)| {
            let current = if path == TARGET && current_target == SCALE {
                CANDIDATE
            } else if path == TARGET {
                current_target
            } else {
                text
            };
            digest(current)
        })
        .collect();
    let prepared = ForegroundProviderRun::prepare_source_proposal(
        &config,
        ProviderRunRequest {
            project_id: config.project_ref.clone(),
            goal_id: "goal-propose".into(),
            loop_run_id: loop_id.into(),
            task_run_id: "task-propose".into(),
            model_id: "fixture-model".into(),
            objective: "Propose a fix for empty input".into(),
            observation: "Inspect the sum function".into(),
        },
        BoundedReadOnlyRunConfig {
            workspace: root.to_owned(),
            allowed_paths: SOURCES.iter().map(|&(path, _)| path.to_owned()).collect(),
            max_iterations: 2,
        },
        "openai-compatible",
        hashes,
    )
    .unwrap();
    let destination = private_destination.map(|(directory, authorization)| {
        Arc::new(
            ProposalDestination::prepare(directory, root, &config.data_root)
                .unwrap()
                .with_authorization_reference(authorization),
        )
    });
    let prepared = if let Some(destination) = &destination {
        prepared
            .with_proposal_destination(Arc::clone(destination))
            .unwrap()
    } else {
        prepared
    };
    let prepared = if handoff_cycles > 0 {
        prepared.with_task_handoff_cycles(handoff_cycles).unwrap()
    } else if let Some(parent) = continue_parent {
        prepared.with_task_continuation(parent).unwrap()
    } else {
        prepared
    };
    let result = prepared.run_with_transport(
        Script {
            root,
            protocol,
            proposal,
            current_hash: digest(current_target),
            expected_body,
            hidden_body,
            read_path: if current_target == SCALE {
                UNITS
            } else {
                TARGET
            },
            turn: Cell::new(0),
        },
        EventLog::open(config.events_path()).unwrap(),
        ModelCallStore::open(config.model_calls_path()).unwrap(),
        StreamReporter::new(Vec::new()),
    );
    assert_eq!(snapshot(root), original);
    let events = EventLog::open(config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    let tools: Vec<_> = events
        .iter()
        .filter(|event| {
            event.event_type == "tool_call_requested"
                && event.loop_run_id.as_deref() == Some(loop_id)
        })
        .map(|event| event.payload["tool_id"].as_str().unwrap())
        .collect();
    assert_eq!(tools, ["read_file", "file_write_verification"]);
    if let (Some(destination), Ok(outcome)) = (&destination, &result) {
        destination
            .publish(outcome.source_proposal_decision().unwrap())
            .unwrap();
    }
    result
}

fn retained_chat_proposal(
    fixture: &Fixture,
    raw: &str,
) -> (tempfile::TempDir, PathBuf, ProposalSourceSelector) {
    let (_private_root, private) = private_proposal_directory(fixture);
    let authorization = "synthetic-source-proposal-authorization";
    let outcome = run_source_proposal(
        fixture,
        OPENAI_COMPATIBLE_CHAT_PROTOCOL,
        raw,
        Some((&private, authorization)),
        true,
    )
    .unwrap();
    assert_eq!(outcome.source_proposal_decision(), Some(raw));
    let events = EventLog::open(fixture.config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    let state = StateStore::rebuild(&events).unwrap();
    let root = state.task_run("task-propose").unwrap();
    assert_eq!(root.status, TaskRunStatus::Running);
    assert_eq!(root.attempts[0].status, AttemptStatus::WaitingHuman);
    assert!(!events
        .iter()
        .any(|event| event.event_type == "task_run_succeeded"));
    let selector = proposal_selector(&events, &private, authorization);
    (_private_root, private, selector)
}

fn applied_retained_fixture() -> (
    Fixture,
    Value,
    ProposalSourceSelector,
    tempfile::TempDir,
    BTreeMap<String, String>,
) {
    let fixture = Fixture::new();
    seed_units(fixture.workspace.path());
    let raw = source_decision(REPLACEMENT);
    let (private_root, private_dir, selector) = retained_chat_proposal(&fixture, &raw);
    let versions_before = SOURCES
        .iter()
        .map(|&(path, contents)| (path.to_owned(), digest(contents)))
        .collect::<BTreeMap<_, _>>();
    let review = steerbox::loop_controller::source_patch::review_scoped_in_task(
        fixture.config.config_path().as_path(),
        "task-propose",
        &selector.attempt_id,
        fixture.workspace.path(),
        &versions_before,
        selector.clone(),
        raw.as_bytes(),
    )
    .unwrap();
    let approval = review["approval_sha256"].as_str().unwrap().to_owned();
    let receipt = steerbox::loop_controller::source_patch::apply_scoped_in_task(
        fixture.config.config_path().as_path(),
        "task-propose",
        &selector.attempt_id,
        fixture.workspace.path(),
        &versions_before,
        selector.clone(),
        &approval,
        raw.as_bytes(),
    )
    .unwrap();
    let versions_current = SOURCES
        .iter()
        .map(|&(path, contents)| {
            let current = if path == TARGET { CANDIDATE } else { contents };
            (path.to_owned(), digest(current))
        })
        .collect::<BTreeMap<_, _>>();
    let _ = private_dir;
    (fixture, receipt, selector, private_root, versions_current)
}

fn feedback_completed_fixture() -> (
    Fixture,
    Value,
    ProposalSourceSelector,
    tempfile::TempDir,
    BTreeMap<String, String>,
) {
    let (fixture, receipt, selector, private_root, versions_current) = applied_retained_fixture();
    let feedback = SourceFeedback::from_result(&receipt).unwrap();
    let feedback_config = RuntimeConfig::from_json_str(
        &json!({
            "schema_version":1, "project_ref":fixture.config.project_ref,
            "data_root":fixture.config.data_root,
            "reported_token_limit":100,
            "model_profiles":[{
                "model_id":"fixture-model", "provider":"openai-compatible",
                "endpoint_protocol":OPENAI_COMPATIBLE_CHAT_PROTOCOL,
                "endpoint":"https://fixture.example.test/v1",
                "auth_ref":"secret-ref:synthetic-feedback",
                "capabilities":["text"]
            }]
        })
        .to_string(),
    )
    .unwrap();
    let target = steerbox::provider_runner::source_feedback_target(
        &feedback_config,
        fixture.workspace.path(),
        "task-propose",
        &feedback,
    )
    .unwrap();
    let observation = feedback
        .task_feedback_observation("Caller observation: metadata only")
        .unwrap();
    let prepared = ForegroundProviderRun::prepare_source_feedback(
        &feedback_config,
        ProviderRunRequest {
            project_id: target.project_id,
            goal_id: target.goal_id,
            loop_run_id: target.feedback_loop_id,
            task_run_id: target.root_task_run_id,
            model_id: "fixture-model".into(),
            objective: "Assess the verified source change and complete feedback.".into(),
            observation,
        },
        fixture.workspace.path(),
        feedback,
    )
    .unwrap();
    struct CompleteScript;
    impl ProviderTransport for CompleteScript {
        fn send(
            &self,
            _: &str,
            _: Option<&str>,
            _: &str,
            _: Duration,
            streaming: bool,
        ) -> Result<TransportResponse, TransportError> {
            assert!(!streaming);
            let content = json!({
                "decision":"complete_loop",
                "summary":"Verified source change; no further action."
            })
            .to_string();
            let response = json!({
                "id":"response-feedback", "model":"fixture-model",
                "choices":[{"message":{"role":"assistant","content":content},
                    "finish_reason":"stop"}],
                "usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}
            });
            Ok(TransportResponse::body(200, response.to_string()))
        }
    }
    prepared
        .run_with_transport(
            CompleteScript,
            EventLog::open(fixture.config.events_path()).unwrap(),
            ModelCallStore::open(fixture.config.model_calls_path()).unwrap(),
            StreamReporter::new(Vec::new()),
        )
        .unwrap();
    (fixture, receipt, selector, private_root, versions_current)
}

fn write_events(fixture: &Fixture, events: &[EventEnvelope]) {
    let mut bytes = Vec::new();
    for event in events {
        serde_json::to_writer(&mut bytes, event).unwrap();
        bytes.push(b'\n');
    }
    fs::write(fixture.config.events_path(), bytes).unwrap();
}

fn seed_units(root: &Path) {
    let path = root.join(UNITS);
    fs::write(&path, SCALE).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

impl Fixture {
    fn run_set(
        &self,
        workspace: &Path,
        key: &str,
        approval: Option<&str>,
        sources: &[(&str, &str)],
        decision: &str,
    ) -> Output {
        self.run_set_with_proposal_source(workspace, key, approval, sources, None, decision)
    }

    fn run_set_with_proposal_source(
        &self,
        workspace: &Path,
        key: &str,
        approval: Option<&str>,
        sources: &[(&str, &str)],
        proposal_source: Option<&ProposalSourceSelector>,
        decision: &str,
    ) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_steerbox"));
        command
            .env_clear()
            .current_dir(self.project.path())
            .arg("dev");
        let root = workspace.canonicalize().unwrap();
        let config = self.config.config_path();
        if let Some(approval) = approval {
            command
                .arg("apply-source-set")
                .arg(&config)
                .arg(key)
                .arg(root)
                .args(["--approve-once", approval]);
        } else {
            command
                .arg("review-source-set")
                .arg(root)
                .arg("--bind-approval")
                .arg(&config)
                .arg(key);
        }
        if let Some(source) = proposal_source {
            command
                .arg("--proposal-source")
                .arg(&source.loop_run_id)
                .arg(&source.task_run_id)
                .arg(&source.attempt_id)
                .arg(&source.directory)
                .arg(&source.authorization);
        } else {
            command.arg("--unbound-manual");
        }
        for &(path, contents) in sources {
            command.args(["--source", path]).arg(digest(contents));
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let sent = child.stdin.take().unwrap().write_all(decision.as_bytes());
        let output = child.wait_with_output().unwrap();
        if let Err(error) = sent {
            assert_eq!(error.kind(), ErrorKind::BrokenPipe);
            assert!(!output.status.success());
        }
        assert_no_body(&output.stderr);
        if approval.is_some() {
            assert_no_body(&output.stdout);
            for bytes in snapshot(self.project.path()).values().flatten() {
                assert_no_body(bytes);
            }
        }
        output
    }

    fn reviewed_set() -> (Self, String, String) {
        let fixture = Self::new();
        seed_units(fixture.workspace.path());
        let decision = source_decision(REPLACEMENT);
        let approval = fixture.bind_set_approval(&decision);
        (fixture, decision, approval)
    }

    fn bind_set_approval(&self, decision: &str) -> String {
        self.bind_set_approval_with_proposal_source(decision, None)
    }

    fn bind_set_approval_with_proposal_source(
        &self,
        decision: &str,
        proposal_source: Option<&ProposalSourceSelector>,
    ) -> String {
        let root = self.workspace.path();
        let original = snapshot(root);
        let history = snapshot(self.project.path());
        let output = self.run_set_with_proposal_source(
            root,
            SET_RUN_KEY,
            None,
            SOURCES,
            proposal_source,
            decision,
        );
        assert!(output.status.success(), "{output:?}");
        assert_eq!(snapshot(root), original);
        assert_eq!(snapshot(self.project.path()), history);
        let review: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(review["status"], "proposed");
        assert_eq!(review["written"], false);
        assert_eq!(review["tests_run"], false);
        assert_eq!(review["path"], TARGET);
        assert_eq!(review["start_line"], 2);
        assert_eq!(review["before_sha256"], digest(SOURCE));
        assert_eq!(review["after_sha256"], digest(CANDIDATE));
        assert_eq!(review["patch"]["expected"], EXPECTED);
        assert_eq!(review["patch"]["replacement"], REPLACEMENT);
        let approval = review["approval_sha256"].as_str().unwrap();
        let hex = approval.strip_prefix("sha256:").unwrap();
        assert_eq!(hex.len(), 64);
        assert!(hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        assert_ne!(approval, digest(CANDIDATE));
        assert_eq!(
            review["source_binding"],
            if proposal_source.is_some() {
                "verified_model_proposal"
            } else {
                "unbound_manual"
            }
        );
        approval.to_owned()
    }

    #[allow(clippy::too_many_arguments)]
    fn run_set_in_task(
        &self,
        workspace: &Path,
        root_task_run_id: &str,
        parent_attempt_id: &str,
        approval: Option<&str>,
        proposal_source: &ProposalSourceSelector,
        sources: &[(&str, &str)],
        decision: &str,
    ) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_steerbox"));
        command
            .env_clear()
            .current_dir(self.project.path())
            .arg("dev");
        let root = workspace.canonicalize().unwrap();
        let config = self.config.config_path();
        if let Some(approval) = approval {
            command
                .arg("apply-source-set-in-task")
                .arg(&config)
                .arg(root_task_run_id)
                .arg(parent_attempt_id)
                .arg(root)
                .args(["--approve-once", approval]);
        } else {
            command
                .arg("review-source-set-in-task")
                .arg(&config)
                .arg(root_task_run_id)
                .arg(parent_attempt_id)
                .arg(root);
        }
        command
            .arg("--proposal-source")
            .arg(&proposal_source.loop_run_id)
            .arg(&proposal_source.task_run_id)
            .arg(&proposal_source.attempt_id)
            .arg(&proposal_source.directory)
            .arg(&proposal_source.authorization);
        for &(path, contents) in sources {
            command.args(["--source", path]).arg(digest(contents));
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let sent = child.stdin.take().unwrap().write_all(decision.as_bytes());
        let output = child.wait_with_output().unwrap();
        if let Err(error) = sent {
            assert_eq!(error.kind(), ErrorKind::BrokenPipe);
            assert!(!output.status.success());
        }
        assert_no_body(&output.stderr);
        if approval.is_some() {
            assert_no_body(&output.stdout);
            for bytes in snapshot(self.project.path()).values().flatten() {
                assert_no_body(bytes);
            }
        }
        output
    }

    fn assert_set_rejected(
        &self,
        workspace: &Path,
        key: &str,
        approval: &str,
        sources: &[(&str, &str)],
        decision: &str,
    ) {
        let original = snapshot(workspace);
        let history = snapshot(self.project.path());
        assert_rejected(self.run_set(workspace, key, Some(approval), sources, decision));
        assert_eq!(snapshot(workspace), original);
        assert_eq!(snapshot(self.project.path()), history);
    }
}

fn run_source_proposal(
    fixture: &Fixture,
    protocol: &str,
    proposal: &str,
    private_destination: Option<(&Path, &str)>,
    handoff: bool,
) -> Result<BoundedReadOnlyProviderRunOutcome, ProviderRunError> {
    run_source_proposal_with_limit(
        fixture,
        protocol,
        proposal,
        private_destination,
        handoff,
        100,
    )
}

fn run_source_proposal_with_limit(
    fixture: &Fixture,
    protocol: &str,
    proposal: &str,
    private_destination: Option<(&Path, &str)>,
    handoff: bool,
    reported_token_limit: u64,
) -> Result<BoundedReadOnlyProviderRunOutcome, ProviderRunError> {
    struct Script<'a> {
        root: &'a Path,
        protocol: &'a str,
        proposal: &'a str,
        turn: Cell<u8>,
    }

    impl ProviderTransport for Script<'_> {
        fn send(
            &self,
            _: &str,
            _: Option<&str>,
            body: &str,
            _: Duration,
            streaming: bool,
        ) -> Result<TransportResponse, TransportError> {
            assert!(!streaming);
            assert!(!body.contains("pub const SCALE"));
            let turn = self.turn.get();
            self.turn.set(turn + 1);
            let content = match turn {
                0 => {
                    assert!(!body.contains("values[0]"));
                    json!({
                        "decision":"continue_observation", "summary":"Inspect sum",
                        "action":{
                            "schema_version":1, "action_id":"inspect-sum", "tool_id":"read_file",
                            "parameters":{"path":TARGET},
                            "path_scope":{"root":self.root, "allowed_paths":[TARGET]},
                            "verification":{"verifier_tool_id":"file_write_verification",
                                "parameters":{"path":TARGET, "expected_sha256":digest(SOURCE)}}
                        }
                    })
                    .to_string()
                }
                1 => {
                    assert!(body.contains("values[0]"));
                    self.proposal.to_owned()
                }
                _ => panic!("unexpected extra provider request"),
            };
            let response = match self.protocol {
                OPENAI_COMPATIBLE_CHAT_PROTOCOL => json!({
                    "id":format!("response-{turn}"), "model":"fixture-model",
                    "choices":[{"message":{"role":"assistant","content":content},"finish_reason":"stop"}],
                    "usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}
                }),
                OPENAI_RESPONSES_PROTOCOL => {
                    let request: Value = serde_json::from_str(body).unwrap();
                    assert!(request.get("input").is_some());
                    assert!(request.get("messages").is_none());
                    json!({
                        "object":"response", "id":format!("response-{turn}"),
                        "model":"fixture-model", "status":"completed",
                        "output":[{"type":"message","role":"assistant","status":"completed",
                            "content":[{"type":"output_text","text":content}]}],
                        "usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5}
                    })
                }
                _ => panic!("unexpected protocol"),
            };
            Ok(TransportResponse::body(200, response.to_string()))
        }
    }

    let root = fixture.workspace.path();
    let original = snapshot(root);
    let config = RuntimeConfig::from_json_str(
        &json!({
            "schema_version":1, "project_ref":fixture.config.project_ref,
            "data_root":fixture.config.data_root,
            "reported_token_limit":reported_token_limit,
            "model_profiles":[{"model_id":"fixture-model","provider":"openai-compatible",
                "endpoint_protocol":protocol,
                "endpoint":"https://fixture.example.test/v1",
                "auth_ref":"secret-ref:synthetic-readonly","capabilities":["text"]}]
        })
        .to_string(),
    )
    .unwrap();
    let prepared = ForegroundProviderRun::prepare_source_proposal(
        &config,
        ProviderRunRequest {
            project_id: config.project_ref.clone(),
            goal_id: "goal-propose".into(),
            loop_run_id: "loop-propose".into(),
            task_run_id: "task-propose".into(),
            model_id: "fixture-model".into(),
            objective: "Propose a fix for empty input".into(),
            observation: "Inspect the sum function".into(),
        },
        BoundedReadOnlyRunConfig {
            workspace: root.to_owned(),
            allowed_paths: SOURCES.iter().map(|&(path, _)| path.to_owned()).collect(),
            max_iterations: 2,
        },
        "openai-compatible",
        SOURCES.iter().map(|&(_, text)| digest(text)).collect(),
    )
    .unwrap();
    let destination = private_destination.map(|(directory, authorization)| {
        Arc::new(
            ProposalDestination::prepare(directory, root, &config.data_root)
                .unwrap()
                .with_authorization_reference(authorization),
        )
    });
    let prepared = if let Some(destination) = &destination {
        prepared
            .with_proposal_destination(Arc::clone(destination))
            .unwrap()
    } else {
        prepared
    };
    let prepared = if handoff {
        prepared.with_task_handoff().unwrap()
    } else {
        prepared
    };
    let result = prepared.run_with_transport(
        Script {
            root,
            protocol,
            proposal,
            turn: Cell::new(0),
        },
        EventLog::open(config.events_path()).unwrap(),
        ModelCallStore::open(config.model_calls_path()).unwrap(),
        StreamReporter::new(Vec::new()),
    );
    assert_eq!(snapshot(root), original);
    assert!(ApprovalStore::inspect(config.approvals_path())
        .unwrap()
        .is_empty());
    let events = EventLog::open(config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    let tools: Vec<_> = events
        .iter()
        .filter(|event| event.event_type == "tool_call_requested")
        .map(|event| event.payload["tool_id"].as_str().unwrap())
        .collect();
    assert_eq!(tools, ["read_file", "file_write_verification"]);
    for bytes in snapshot(fixture.project.path()).values().flatten() {
        assert_no_body(bytes);
    }
    if let (Some(destination), Ok(outcome)) = (&destination, &result) {
        destination
            .publish(outcome.source_proposal_decision().unwrap())
            .unwrap();
    }
    result
}

#[test]
fn retained_task_proposal_still_verifies_its_source_binding() {
    let fixture = Fixture::new();
    seed_units(fixture.workspace.path());
    let raw = source_decision(REPLACEMENT);
    let (_private_root, private) = private_proposal_directory(&fixture);
    let authorization = "synthetic-source-proposal-authorization";
    let outcome = run_source_proposal(
        &fixture,
        OPENAI_COMPATIBLE_CHAT_PROTOCOL,
        &raw,
        Some((&private, authorization)),
        true,
    )
    .unwrap();
    assert_eq!(outcome.source_proposal_decision(), Some(raw.as_str()));
    let events = EventLog::open(fixture.config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    let selector = proposal_selector(&events, &private, authorization);
    let verified = verify_completed_proposal(
        &fixture.config.events_path(),
        &fixture.config.project_ref,
        &selector,
    )
    .unwrap();
    assert_eq!(
        verified.task_run_id, selector.task_run_id,
        "proposal source remains bound to its completed loop"
    );
    assert_eq!(verified.attempt_id, selector.attempt_id);
    assert_eq!(
        verified.decision_sha256,
        format!("sha256:{:x}", Sha256::digest(raw.as_bytes()))
    );
    assert!(!events
        .iter()
        .any(|event| event.event_type == "task_run_succeeded"));
    let state = StateStore::rebuild(&events).unwrap();
    let run = state.task_run("task-propose").unwrap();
    assert_eq!(run.status, TaskRunStatus::Running);
    assert_eq!(run.attempts.len(), 1);
    assert_eq!(run.attempts[0].status, AttemptStatus::WaitingHuman);
    assert_eq!(run.attempts[0].verification_status, "not_run");
    assert_eq!(
        state.loop_run("loop-propose").unwrap().status,
        steerbox::domain::LoopStatus::Completed
    );
}

#[test]
fn retained_proposal_applies_in_task_then_feedback_completes_root() {
    let fixture = Fixture::new();
    seed_units(fixture.workspace.path());
    let raw = source_decision(REPLACEMENT);
    let (_private_root, _private, selector) = retained_chat_proposal(&fixture, &raw);
    let root = fixture.workspace.path();
    let before_workspace = snapshot(root);
    let before_history = snapshot(fixture.project.path());

    let review_output = fixture.run_set_in_task(
        root,
        "task-propose",
        &selector.attempt_id,
        None,
        &selector,
        SOURCES,
        &raw,
    );
    assert!(review_output.status.success(), "{review_output:?}");
    let review: Value = serde_json::from_slice(&review_output.stdout).unwrap();
    assert_eq!(review["status"], "proposed");
    assert_eq!(review["source_binding"], "verified_model_proposal");
    assert_eq!(review["task_run_id"], "task-propose");
    assert_eq!(review["parent_attempt_id"], selector.attempt_id);
    assert_eq!(review["attempt_id"], "task-propose:attempt:2");
    assert_eq!(review["loop_run_id"], "task-propose-source-apply-2");
    assert_eq!(
        review["approval_request_id"],
        "task-propose-source-apply-2:step-1:edit_source:approval"
    );
    assert_eq!(snapshot(root), before_workspace);
    assert_eq!(snapshot(fixture.project.path()), before_history);
    assert!(ApprovalStore::inspect(fixture.config.approvals_path())
        .unwrap()
        .is_empty());
    let approval = review["approval_sha256"].as_str().unwrap().to_owned();
    assert_ne!(approval, digest(CANDIDATE));

    let apply_output = fixture.run_set_in_task(
        root,
        "task-propose",
        &selector.attempt_id,
        Some(&approval),
        &selector,
        SOURCES,
        &raw,
    );
    assert!(apply_output.status.success(), "{apply_output:?}");
    let receipt: Value = serde_json::from_slice(&apply_output.stdout).unwrap();
    assert_eq!(receipt["status"], "applied");
    assert_eq!(receipt["written"], true);
    assert_eq!(receipt["bytes_verified"], true);
    assert_eq!(receipt["tests_run"], false);
    assert_eq!(receipt["approval_sha256"], approval);
    assert_eq!(receipt["task_run_id"], "task-propose");
    assert_eq!(receipt["parent_attempt_id"], selector.attempt_id);
    assert_eq!(receipt["attempt_id"], "task-propose:attempt:2");
    assert_eq!(receipt["loop_run_id"], "task-propose-source-apply-2");
    assert_eq!(receipt["source_binding"], "verified_model_proposal");
    assert_eq!(receipt["before_sha256"], digest(SOURCE));
    assert_eq!(receipt["after_sha256"], digest(CANDIDATE));
    assert_eq!(receipt["model_feedback"]["task_run_id"], "task-propose");
    assert_eq!(
        receipt["model_feedback"]["attempt_id"],
        "task-propose:attempt:2"
    );
    assert_eq!(
        receipt["model_feedback"]["loop_run_id"],
        "task-propose-source-apply-2"
    );
    assert_eq!(fs::read(root.join(TARGET)).unwrap(), CANDIDATE.as_bytes());
    let approvals = ApprovalStore::inspect(fixture.config.approvals_path()).unwrap();
    assert_eq!(approvals.len(), 1);
    assert_eq!(approvals[0].scope, Some(ApprovalScope::Once));
    assert_eq!(approvals[0].status, ApprovalStatus::Consumed);
    assert_eq!(
        approvals[0].request.session_id,
        "task-propose-source-apply-2"
    );
    assert_eq!(approvals[0].request.task_run_id, "task-propose");

    let events = EventLog::open(fixture.config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| {
                event.event_type == "task_run_started"
                    && event.task_run_id.as_deref() == Some("task-propose")
            })
            .count(),
        1
    );
    assert!(!events
        .iter()
        .any(|event| event.event_type == "task_run_succeeded"));
    let verification = events
        .iter()
        .find(|event| event.event_type == "source_bytes_verified")
        .unwrap();
    assert_eq!(
        verification.loop_run_id.as_deref(),
        Some("task-propose-source-apply-2")
    );
    assert_eq!(
        verification.attempt_id.as_deref(),
        Some("task-propose:attempt:2")
    );
    assert_eq!(verification.payload["tests_run"], false);
    let finished = events
        .iter()
        .find(|event| {
            event.event_type == "attempt_finished"
                && event.attempt_id.as_deref() == Some("task-propose:attempt:2")
        })
        .unwrap();
    assert_eq!(finished.payload["status"], "succeeded");
    assert_eq!(finished.payload["verification_status"], "passed");
    assert!(finished.payload["evidence_refs"]
        .as_array()
        .unwrap()
        .iter()
        .any(|value| value.as_str() == Some(verification.event_id.as_str())));
    let state = StateStore::rebuild(&events).unwrap();
    let task = state.task_run("task-propose").unwrap();
    assert_eq!(task.status, TaskRunStatus::Running);
    assert_eq!(task.attempts.len(), 2);
    assert_eq!(task.attempts[0].status, AttemptStatus::WaitingHuman);
    assert_eq!(task.attempts[1].status, AttemptStatus::Succeeded);
    assert_eq!(
        task.attempts[1].parent_attempt_id.as_deref(),
        Some(selector.attempt_id.as_str())
    );
    assert_eq!(task.attempts[1].verification_status, "passed");
    assert_eq!(
        state.loop_run("loop-propose").unwrap().status,
        LoopStatus::Completed
    );
    assert_eq!(
        state
            .loop_run("task-propose-source-apply-2")
            .unwrap()
            .status,
        LoopStatus::Completed
    );
    let versions_current = SOURCES
        .iter()
        .map(|&(path, contents)| {
            let current = if path == TARGET { CANDIDATE } else { contents };
            (path.to_owned(), digest(current))
        })
        .collect::<BTreeMap<_, _>>();
    let before_verify = snapshot(fixture.project.path());
    let before_verify_workspace = snapshot(root);
    let running_verification = steerbox::loop_controller::source_patch::verify_source_in_task(
        fixture.config.config_path().as_path(),
        "task-propose",
        root,
        &versions_current,
        &receipt,
        selector.clone(),
    )
    .unwrap();
    assert_eq!(running_verification["status"], "verified");
    assert_eq!(running_verification["bytes_verified"], true);
    assert_eq!(running_verification["tests_run"], false);
    assert_eq!(running_verification["root_task_status"], "running");
    assert_eq!(running_verification["task_run_id"], "task-propose");
    assert_eq!(running_verification["task_id"], "task-propose");
    assert_eq!(
        running_verification["loop_run_id"],
        "task-propose-source-apply-2"
    );
    assert_eq!(running_verification["attempt_id"], "task-propose:attempt:2");
    assert!(running_verification.get("feedback_loop_run_id").is_none());
    assert_eq!(
        running_verification["source_binding"],
        "verified_model_proposal"
    );
    assert_eq!(running_verification["after_sha256"], digest(CANDIDATE));
    assert_eq!(
        running_verification["source_set_sha256"]
            .as_str()
            .unwrap()
            .len(),
        71
    );
    assert_eq!(snapshot(fixture.project.path()), before_verify);
    assert_eq!(snapshot(root), before_verify_workspace);

    let feedback_config = RuntimeConfig::from_json_str(
        &json!({
            "schema_version":1, "project_ref":fixture.config.project_ref,
            "data_root":fixture.config.data_root,
            "reported_token_limit":100,
            "model_profiles":[{
                "model_id":"fixture-model", "provider":"openai-compatible",
                "endpoint_protocol":OPENAI_COMPATIBLE_CHAT_PROTOCOL,
                "endpoint":"https://fixture.example.test/v1",
                "auth_ref":"secret-ref:synthetic-feedback",
                "capabilities":["text"]
            }]
        })
        .to_string(),
    )
    .unwrap();
    let feedback = SourceFeedback::from_result(&receipt).unwrap();
    let target = steerbox::provider_runner::source_feedback_target(
        &feedback_config,
        root,
        "task-propose",
        &feedback,
    )
    .unwrap();
    assert_eq!(target.apply_attempt_id, "task-propose:attempt:2");
    assert_eq!(target.proposal_attempt_id, selector.attempt_id);
    assert_eq!(target.feedback_attempt_id, "task-propose:attempt:3");
    assert_eq!(target.feedback_loop_id, "task-propose-source-feedback-3");

    // Exercise the public preflight CLI using only the closed apply receipt.
    let apply_result_path = fixture.project.path().join("feedback-apply-result.json");
    fs::write(&apply_result_path, serde_json::to_vec(&receipt).unwrap()).unwrap();
    let preflight_config_path = fixture.project.path().join("feedback-config.json");
    fs::write(
        &preflight_config_path,
        json!({
            "schema_version":1, "project_ref":fixture.config.project_ref,
            "data_root":fixture.config.data_root,
            "reported_token_limit":100,
            "model_profiles":[{
                "model_id":"fixture-model", "provider":"openai-compatible",
                "endpoint_protocol":OPENAI_COMPATIBLE_CHAT_PROTOCOL,
                "endpoint":"https://fixture.example.test/v1",
                "auth_ref":"env:SYNTHETIC_FEEDBACK_TOKEN",
                "capabilities":["text"]
            }]
        })
        .to_string(),
    )
    .unwrap();
    let preflight_output = Command::new(env!("CARGO_BIN_EXE_steerbox"))
        .env_clear()
        .current_dir(fixture.project.path())
        .args(["loop", "preflight-source-feedback"])
        .arg(&preflight_config_path)
        .arg("task-propose")
        .arg(&apply_result_path)
        .args([
            "fixture-model",
            "Assess the verified source change and complete feedback.",
            "Caller observation: metadata only",
        ])
        .arg("--workspace")
        .arg(root)
        .args([
            "--share-source-with",
            "openai-compatible",
            "--credential-source",
            "env",
        ])
        .output()
        .unwrap();
    assert!(preflight_output.status.success(), "{preflight_output:?}");
    assert_no_body(&preflight_output.stdout);
    let preflight: Value = serde_json::from_slice(&preflight_output.stdout).unwrap();
    assert_eq!(preflight["status"], "ready");
    assert_eq!(preflight["task_run_id"], "task-propose");
    assert_eq!(preflight["apply_attempt_id"], "task-propose:attempt:2");
    assert_eq!(preflight["feedback_attempt_id"], "task-propose:attempt:3");
    assert_eq!(
        preflight["feedback_loop_run_id"],
        "task-propose-source-feedback-3"
    );
    assert_eq!(preflight["source_binding"], "metadata_only");
    assert_eq!(preflight["source_files"], 0);
    assert_eq!(preflight["max_calls"], 1);
    assert_eq!(preflight["workspace_write_authorized"], false);
    assert_eq!(preflight["network_used"], false);
    assert!(preflight["authorization_sha256"]
        .as_str()
        .unwrap()
        .starts_with("sha256:"));

    let observation = feedback
        .task_feedback_observation("Caller observation: metadata only")
        .unwrap();
    let prepared = ForegroundProviderRun::prepare_source_feedback(
        &feedback_config,
        ProviderRunRequest {
            project_id: target.project_id.clone(),
            goal_id: target.goal_id.clone(),
            loop_run_id: target.feedback_loop_id.clone(),
            task_run_id: target.root_task_run_id.clone(),
            model_id: "fixture-model".into(),
            objective: "Assess the verified source change and complete feedback.".into(),
            observation,
        },
        root,
        feedback.clone(),
    )
    .unwrap();
    let bodies = Arc::new(Mutex::new(Vec::new()));
    struct FeedbackScript {
        bodies: Arc<Mutex<Vec<String>>>,
    }
    impl ProviderTransport for FeedbackScript {
        fn send(
            &self,
            _: &str,
            _: Option<&str>,
            body: &str,
            _: Duration,
            streaming: bool,
        ) -> Result<TransportResponse, TransportError> {
            assert!(!streaming);
            self.bodies.lock().unwrap().push(body.to_owned());
            let content = json!({
                "decision":"complete_loop",
                "summary":"Verified source change; no further action."
            })
            .to_string();
            let response = json!({
                "id":"response-feedback", "model":"fixture-model",
                "choices":[{"message":{"role":"assistant","content":content},
                    "finish_reason":"stop"}],
                "usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}
            });
            Ok(TransportResponse::body(200, response.to_string()))
        }
    }
    let tool_events_before = events
        .iter()
        .filter(|event| event.event_type == "tool_call_requested")
        .count();
    let outcome = prepared
        .run_with_transport(
            FeedbackScript {
                bodies: Arc::clone(&bodies),
            },
            EventLog::open(feedback_config.events_path()).unwrap(),
            ModelCallStore::open(feedback_config.model_calls_path()).unwrap(),
            StreamReporter::new(Vec::new()),
        )
        .unwrap();
    assert_eq!(
        outcome.outcome.decision,
        steerbox::model_adapter::ModelDecision::CompleteLoop
    );
    assert_eq!(outcome.loop_status, LoopStatus::Completed);
    let bodies = bodies.lock().unwrap();
    assert_eq!(bodies.len(), 1);
    let body = &bodies[0];
    assert_no_body(body.as_bytes());
    assert!(body.contains("steerbox-source-feedback-task-observation:1"));
    assert!(body.contains("task-propose-source-apply-2"));
    assert!(body.contains(&feedback.verification_event_id));
    drop(bodies);

    let events = EventLog::open(feedback_config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| {
                event.event_type == "task_run_started"
                    && event.task_run_id.as_deref() == Some("task-propose")
            })
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| {
                event.loop_run_id.as_deref() == Some("task-propose-source-feedback-3")
                    && event.event_type == "model_call_started"
            })
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type == "tool_call_requested")
            .count(),
        tool_events_before
    );
    let state = StateStore::rebuild(&events).unwrap();
    assert!(target.completion_matches(&state));
    let task = state.task_run("task-propose").unwrap();
    assert_eq!(task.status, TaskRunStatus::Succeeded);
    assert_eq!(task.verification_status, "not_run");
    assert_eq!(
        task.current_attempt_id.as_deref(),
        Some("task-propose:attempt:3")
    );
    assert_eq!(task.attempts.len(), 3);
    assert_eq!(task.attempts[0].status, AttemptStatus::WaitingHuman);
    assert_eq!(task.attempts[1].status, AttemptStatus::Succeeded);
    assert_eq!(task.attempts[1].verification_status, "passed");
    assert_eq!(task.attempts[2].status, AttemptStatus::Succeeded);
    assert_eq!(task.attempts[2].verification_status, "not_run");
    assert_eq!(
        task.attempts[2].parent_attempt_id.as_deref(),
        Some("task-propose:attempt:2")
    );
    assert_eq!(
        state
            .loop_run("task-propose-source-feedback-3")
            .unwrap()
            .status,
        LoopStatus::Completed
    );
    assert_eq!(task.budget.attempts_used, 3);
    assert_eq!(task.budget.max_attempts, 3);
    assert_eq!(task.budget.max_steps, 4);
    assert_eq!(task.budget.max_model_calls, 3);
    assert_eq!(task.budget.max_tool_calls, 5);
    assert_eq!(task.budget.steps_used, 3);
    assert_eq!(task.budget.model_calls_used, 3);
    let feedback_call = events
        .iter()
        .find(|event| {
            event.loop_run_id.as_deref() == Some("task-propose-source-feedback-3")
                && event.event_type == "model_call_completed"
        })
        .unwrap();
    let feedback_finished = events
        .iter()
        .find(|event| {
            event.event_type == "attempt_finished"
                && event.attempt_id.as_deref() == Some("task-propose:attempt:3")
        })
        .unwrap();
    let evidence = feedback_finished.payload["evidence_refs"]
        .as_array()
        .unwrap();
    for reference in task.attempts[0]
        .evidence_refs
        .iter()
        .chain(task.attempts[1].evidence_refs.iter())
        .chain(task.attempts[2].evidence_refs.iter())
    {
        assert!(evidence
            .iter()
            .any(|value| value.as_str() == Some(reference.as_str())));
        assert!(task.evidence_refs.contains(reference));
    }
    assert!(evidence
        .iter()
        .any(|value| value.as_str() == Some(feedback.verification_event_id.as_str())));
    assert!(evidence
        .iter()
        .any(|value| value.as_str() == Some(feedback_call.event_id.as_str())));
    assert!(task.attempts[2]
        .evidence_refs
        .contains(&feedback_call.event_id));
    assert!(!events
        .iter()
        .any(|event| event.event_type == "task_run_failed"));

    let before_success_verify = snapshot(fixture.project.path());
    let before_success_workspace = snapshot(root);
    let succeeded_verification = steerbox::loop_controller::source_patch::verify_source_in_task(
        fixture.config.config_path().as_path(),
        "task-propose",
        root,
        &versions_current,
        &receipt,
        selector.clone(),
    )
    .unwrap();
    assert_eq!(succeeded_verification["status"], "verified");
    assert_eq!(succeeded_verification["root_task_status"], "succeeded");
    assert_eq!(
        succeeded_verification["feedback_attempt_id"],
        "task-propose:attempt:3"
    );
    assert_eq!(
        succeeded_verification["feedback_loop_run_id"],
        "task-propose-source-feedback-3"
    );
    assert_eq!(
        succeeded_verification["source_binding"],
        "verified_model_proposal"
    );
    assert_eq!(
        succeeded_verification["verification_event_id"],
        feedback.verification_event_id
    );
    assert_eq!(snapshot(fixture.project.path()), before_success_verify);
    assert_eq!(snapshot(root), before_success_workspace);

    let cli_before = snapshot(fixture.project.path());
    let cli_workspace_before = snapshot(root);
    let cli = Command::new(env!("CARGO_BIN_EXE_steerbox"))
        .env_clear()
        .current_dir(fixture.project.path())
        .args(["dev", "verify-source-in-task"])
        .arg(fixture.config.config_path())
        .arg("task-propose")
        .arg(root.canonicalize().unwrap())
        .arg("--apply-result")
        .arg(&apply_result_path)
        .args(["--proposal-source", "loop-propose", "task-propose"])
        .arg(&selector.attempt_id)
        .arg(&selector.directory)
        .arg(&selector.authorization)
        .arg("--source")
        .arg(TARGET)
        .arg(digest(CANDIDATE))
        .arg("--source")
        .arg(UNITS)
        .arg(digest(SCALE))
        .output()
        .unwrap();
    assert!(cli.status.success(), "{cli:?}");
    assert_no_body(&cli.stdout);
    let cli_result: Value = serde_json::from_slice(&cli.stdout).unwrap();
    assert_eq!(cli_result["status"], "verified");
    assert_eq!(cli_result["bytes_verified"], true);
    assert_eq!(cli_result["tests_run"], false);
    assert_eq!(cli_result["root_task_status"], "succeeded");
    assert_eq!(cli_result["approval_sha256"], receipt["approval_sha256"]);
    assert_eq!(
        cli_result["approval_request_id"],
        receipt["approval_request_id"]
    );
    assert_eq!(
        cli_result["verification_event_id"],
        feedback.verification_event_id
    );
    assert_eq!(
        cli_result["verification_sequence"],
        feedback.verification_sequence
    );
    assert_eq!(cli_result["proposal_source"], receipt["proposal_source"]);
    assert_eq!(cli_result["source_binding"], "verified_model_proposal");
    assert_eq!(snapshot(fixture.project.path()), cli_before);
    assert_eq!(snapshot(root), cli_workspace_before);
}

#[test]
fn in_task_verifier_rejects_tampering_without_writing() {
    for case in 0..23 {
        let (fixture, mut receipt, mut selector, _private_root, mut versions) =
            applied_retained_fixture();
        let mut root = "task-propose".to_owned();
        match case {
            0 => root = "other-task".into(),
            1 => selector.authorization = "wrong-authorization".into(),
            2 => selector.loop_run_id = "other-loop".into(),
            3 => selector.attempt_id = "other-attempt".into(),
            4 => {
                receipt["approval_sha256"] =
                    json!("sha256:0000000000000000000000000000000000000000000000000000000000000000")
            }
            5 => receipt["approval_request_id"] = json!("other-request"),
            6 => receipt["status"] = json!("proposed"),
            7 => receipt["verification_result"]["verification_id"] = json!("other-verification"),
            8 => {
                versions.insert(TARGET.to_owned(), digest(SOURCE));
            }
            9 => {
                fs::write(fixture.workspace.path().join(TARGET), SOURCE).unwrap();
            }
            10 => {
                let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
                let origin = events
                    .iter_mut()
                    .find(|event| {
                        event.event_type == "task_run_started"
                            && event.task_run_id.as_deref() == Some("task-propose")
                    })
                    .unwrap();
                origin.goal_id = Some("other-goal".into());
                write_events(&fixture, &events);
            }
            11 => {
                let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
                let started = events
                    .iter_mut()
                    .find(|event| {
                        event.event_type == "loop_started"
                            && event.loop_run_id.as_deref() == Some("task-propose-source-apply-2")
                    })
                    .unwrap();
                started.payload["source_apply"]["child_attempt_id"] = json!("other-attempt");
                write_events(&fixture, &events);
            }
            12 => {
                let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
                let verified = events
                    .iter_mut()
                    .find(|event| {
                        event.event_type == "source_bytes_verified"
                            && event.loop_run_id.as_deref() == Some("task-propose-source-apply-2")
                    })
                    .unwrap();
                verified.payload["verification_result"]["task_id"] = json!("other-task");
                write_events(&fixture, &events);
            }
            13 => {
                let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
                let policy = events
                    .iter_mut()
                    .find(|event| {
                        event.event_type == "policy_decision"
                            && event.loop_run_id.as_deref() == Some("task-propose-source-apply-2")
                    })
                    .unwrap();
                policy.payload["decision"] = json!("allow");
                write_events(&fixture, &events);
            }
            14 => {
                let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
                let completed = events
                    .iter_mut()
                    .find(|event| {
                        event.event_type == "step_completed"
                            && event.loop_run_id.as_deref() == Some("task-propose-source-apply-2")
                    })
                    .unwrap();
                completed.payload["summary"] = json!("");
                write_events(&fixture, &events);
            }
            15 => {
                let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
                let next = events
                    .iter()
                    .filter_map(|event| event.sequence_no)
                    .max()
                    .unwrap()
                    + 1;
                let started = events
                    .iter()
                    .find(|event| {
                        event.event_type == "loop_started"
                            && event.loop_run_id.as_deref() == Some("task-propose-source-apply-2")
                    })
                    .unwrap()
                    .clone();
                let completed = events
                    .iter()
                    .find(|event| {
                        event.event_type == "loop_completed"
                            && event.loop_run_id.as_deref() == Some("task-propose-source-apply-2")
                    })
                    .unwrap()
                    .clone();
                let mut extra_start = started;
                extra_start.event_id = "extra-loop:started".into();
                extra_start.aggregate_id = "extra-loop".into();
                extra_start.correlation_id = "extra-loop".into();
                extra_start.loop_run_id = Some("extra-loop".into());
                extra_start.sequence_no = Some(next);
                extra_start.payload = json!({"status":"running"});
                let mut extra_completed = completed;
                extra_completed.event_id = "extra-loop:completed".into();
                extra_completed.aggregate_id = "extra-loop".into();
                extra_completed.correlation_id = "extra-loop".into();
                extra_completed.loop_run_id = Some("extra-loop".into());
                extra_completed.sequence_no = Some(next + 1);
                extra_completed.payload = json!({"status":"completed"});
                events.push(extra_start);
                events.push(extra_completed);
                write_events(&fixture, &events);
            }
            16 => {
                fs::remove_file(fixture.config.approvals_path()).unwrap();
            }
            17 => {
                let path = fixture.config.approvals_path();
                let text = fs::read_to_string(&path).unwrap();
                let mut rewritten = String::new();
                for line in text.lines().filter(|line| !line.trim().is_empty()) {
                    let mut record: Value = serde_json::from_str(line).unwrap();
                    record["request"]["capability"] = json!("source-edit:other");
                    rewritten.push_str(&serde_json::to_string(&record).unwrap());
                    rewritten.push('\n');
                }
                fs::write(&path, rewritten).unwrap();
            }
            19 => receipt["parent_attempt_id"] = json!("other-parent"),
            20 => {
                receipt["source_set_sha256"] =
                    json!("sha256:0000000000000000000000000000000000000000000000000000000000000000")
            }
            21 => receipt["source_set_sha256"] = json!(null),
            22 => {
                let events = EventLog::read_existing(fixture.config.events_path()).unwrap();
                let authorized = events
                    .iter()
                    .find(|event| {
                        event.event_type == "source_patch_authorized"
                            && event.loop_run_id.as_deref() == Some("task-propose-source-apply-2")
                    })
                    .unwrap();
                let authorized_at = chrono::DateTime::parse_from_rfc3339(&authorized.occurred_at)
                    .unwrap()
                    .with_timezone(&chrono::Utc);
                let path = fixture.config.approvals_path();
                let text = fs::read_to_string(&path).unwrap();
                let mut lines: Vec<Value> = text
                    .lines()
                    .filter(|line| !line.trim().is_empty())
                    .map(|line| serde_json::from_str(line).unwrap())
                    .collect();
                let last = lines.last_mut().unwrap();
                last["resolved_at"] =
                    json!((authorized_at + chrono::Duration::seconds(1)).to_rfc3339());
                let mut rewritten = String::new();
                for record in lines {
                    rewritten.push_str(&serde_json::to_string(&record).unwrap());
                    rewritten.push('\n');
                }
                fs::write(&path, rewritten).unwrap();
            }
            _ => {
                let path = fixture.config.approvals_path();
                let text = fs::read_to_string(&path).unwrap();
                let mut lines: Vec<Value> = text
                    .lines()
                    .filter(|line| !line.trim().is_empty())
                    .map(|line| serde_json::from_str(line).unwrap())
                    .collect();
                let last = lines.last_mut().unwrap();
                last["status"] = json!("approved");
                let mut rewritten = String::new();
                for record in lines {
                    rewritten.push_str(&serde_json::to_string(&record).unwrap());
                    rewritten.push('\n');
                }
                fs::write(&path, rewritten).unwrap();
            }
        }
        let before_project = snapshot(fixture.project.path());
        let before_workspace = snapshot(fixture.workspace.path());
        let verified = steerbox::loop_controller::source_patch::verify_source_in_task(
            fixture.config.config_path().as_path(),
            &root,
            fixture.workspace.path(),
            &versions,
            &receipt,
            selector.clone(),
        );
        assert!(verified.is_none(), "accepted tampering case {case}");
        assert_eq!(
            snapshot(fixture.project.path()),
            before_project,
            "verifier wrote project state for case {case}"
        );
        assert_eq!(
            snapshot(fixture.workspace.path()),
            before_workspace,
            "verifier wrote workspace for case {case}"
        );
    }
}

#[test]
fn in_task_verifier_rejects_feedback_tampering_without_writing() {
    for case in 0..25 {
        let (fixture, receipt, selector, _private_root, versions) = feedback_completed_fixture();
        match case {
            0 => {
                let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
                let started = events
                    .iter_mut()
                    .find(|event| {
                        event.event_type == "loop_started"
                            && event.loop_run_id.as_deref()
                                == Some("task-propose-source-feedback-3")
                    })
                    .unwrap();
                started
                    .payload
                    .as_object_mut()
                    .unwrap()
                    .remove("source_feedback");
                write_events(&fixture, &events);
            }
            1 => {
                let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
                let started = events
                    .iter_mut()
                    .find(|event| {
                        event.event_type == "loop_started"
                            && event.loop_run_id.as_deref()
                                == Some("task-propose-source-feedback-3")
                    })
                    .unwrap();
                started.payload["source_feedback"]["feedback_loop_run_id"] =
                    json!("other-feedback-loop");
                write_events(&fixture, &events);
            }
            2 => {
                let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
                let started = events
                    .iter_mut()
                    .find(|event| {
                        event.event_type == "loop_started"
                            && event.loop_run_id.as_deref()
                                == Some("task-propose-source-feedback-3")
                    })
                    .unwrap();
                started.payload["source_feedback"]["workspace_ref"] = json!(
                    "sha256:0000000000000000000000000000000000000000000000000000000000000000"
                );
                write_events(&fixture, &events);
            }
            3 => {
                let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
                let completed = events
                    .iter_mut()
                    .find(|event| {
                        event.event_type == "model_call_completed"
                            && event.loop_run_id.as_deref()
                                == Some("task-propose-source-feedback-3")
                    })
                    .unwrap();
                completed.payload["decision"] = json!("request_human");
                write_events(&fixture, &events);
            }
            4 => {
                let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
                let completed = events
                    .iter_mut()
                    .find(|event| {
                        event.event_type == "model_call_completed"
                            && event.loop_run_id.as_deref()
                                == Some("task-propose-source-feedback-3")
                    })
                    .unwrap();
                completed.payload["summary"] = json!(" ");
                write_events(&fixture, &events);
            }
            5 => {
                let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
                let completed = events
                    .iter_mut()
                    .find(|event| {
                        event.event_type == "model_call_completed"
                            && event.loop_run_id.as_deref()
                                == Some("task-propose-source-feedback-3")
                    })
                    .unwrap();
                completed.payload["action"] = json!({"tool_id":"read_file"});
                write_events(&fixture, &events);
            }
            6 => {
                let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
                let next = events
                    .iter()
                    .filter_map(|event| event.sequence_no)
                    .max()
                    .unwrap()
                    + 1;
                let mut extra = events
                    .iter()
                    .find(|event| {
                        event.event_type == "model_call_started"
                            && event.loop_run_id.as_deref()
                                == Some("task-propose-source-feedback-3")
                    })
                    .unwrap()
                    .clone();
                extra.event_id = "feedback-extra-model-started".into();
                extra.sequence_no = Some(next);
                events.push(extra);
                write_events(&fixture, &events);
            }
            7 => {
                let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
                events.retain(|event| {
                    !(event.event_type == "model_call_completed"
                        && event.loop_run_id.as_deref() == Some("task-propose-source-feedback-3"))
                });
                write_events(&fixture, &events);
            }
            8 => {
                let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
                let next = events
                    .iter()
                    .filter_map(|event| event.sequence_no)
                    .max()
                    .unwrap()
                    + 1;
                let mut tool = events
                    .iter()
                    .find(|event| {
                        event.event_type == "step_completed"
                            && event.loop_run_id.as_deref()
                                == Some("task-propose-source-feedback-3")
                    })
                    .unwrap()
                    .clone();
                tool.event_id = "feedback-tool-requested".into();
                tool.event_type = "tool_call_requested".into();
                tool.sequence_no = Some(next);
                tool.payload = json!({});
                events.push(tool);
                write_events(&fixture, &events);
            }
            9 => {
                let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
                let started = events
                    .iter_mut()
                    .find(|event| {
                        event.event_type == "attempt_started"
                            && event.attempt_id.as_deref() == Some("task-propose:attempt:3")
                    })
                    .unwrap();
                started.payload["parent_attempt_id"] = json!("task-propose:attempt:1");
                write_events(&fixture, &events);
            }
            10 => {
                let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
                let started = events
                    .iter_mut()
                    .find(|event| {
                        event.event_type == "attempt_started"
                            && event.attempt_id.as_deref() == Some("task-propose:attempt:3")
                    })
                    .unwrap();
                started.payload["route_decision_id"] = json!("");
                write_events(&fixture, &events);
            }
            11 => {
                let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
                let finished = events
                    .iter_mut()
                    .find(|event| {
                        event.event_type == "attempt_finished"
                            && event.attempt_id.as_deref() == Some("task-propose:attempt:3")
                    })
                    .unwrap();
                let refs = finished.payload["evidence_refs"].as_array_mut().unwrap();
                refs.retain(|value| value.as_str() != Some("step-1:bytes_verified"));
                write_events(&fixture, &events);
            }
            12 => {
                let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
                let finished = events
                    .iter_mut()
                    .find(|event| {
                        event.event_type == "attempt_finished"
                            && event.attempt_id.as_deref() == Some("task-propose:attempt:3")
                    })
                    .unwrap();
                let refs = finished.payload["evidence_refs"].as_array_mut().unwrap();
                refs.retain(|value| {
                    value.as_str()
                        != Some("@loop:task-propose-source-feedback-3:step-1:model_completed")
                });
                write_events(&fixture, &events);
            }
            13 => {
                let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
                let terminal = events
                    .iter_mut()
                    .find(|event| event.event_type == "task_run_succeeded")
                    .unwrap();
                terminal.attempt_id = Some("task-propose:attempt:2".into());
                write_events(&fixture, &events);
            }
            14 => {
                let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
                let finished = events
                    .iter_mut()
                    .find(|event| {
                        event.event_type == "attempt_finished"
                            && event.attempt_id.as_deref() == Some("task-propose:attempt:3")
                    })
                    .unwrap();
                finished.payload["verification_status"] = json!("passed");
                write_events(&fixture, &events);
            }
            15 => {
                let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
                let completed = events
                    .iter_mut()
                    .find(|event| {
                        event.event_type == "loop_completed"
                            && event.loop_run_id.as_deref()
                                == Some("task-propose-source-feedback-3")
                    })
                    .unwrap();
                completed.payload["status"] = json!("running");
                write_events(&fixture, &events);
            }
            16 => {
                let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
                events.retain(|event| {
                    !(event.event_type == "task_run_succeeded"
                        && event.task_run_id.as_deref() == Some("task-propose"))
                });
                write_events(&fixture, &events);
            }
            17 => {
                let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
                let started = events
                    .iter_mut()
                    .find(|event| {
                        event.event_type == "loop_started"
                            && event.loop_run_id.as_deref()
                                == Some("task-propose-source-feedback-3")
                    })
                    .unwrap();
                started.payload["source_feedback"]["prompt_hash"] = json!("");
                write_events(&fixture, &events);
            }
            18 => {
                let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
                let next = events
                    .iter()
                    .filter_map(|event| event.sequence_no)
                    .max()
                    .unwrap()
                    + 1;
                let mut duplicate = events
                    .iter()
                    .find(|event| {
                        event.event_type == "loop_started"
                            && event.loop_run_id.as_deref()
                                == Some("task-propose-source-feedback-3")
                    })
                    .unwrap()
                    .clone();
                duplicate.event_id = "feedback-duplicate-loop-started".into();
                duplicate.sequence_no = Some(next);
                events.push(duplicate);
                write_events(&fixture, &events);
            }
            19 => {
                let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
                let next = events
                    .iter()
                    .filter_map(|event| event.sequence_no)
                    .max()
                    .unwrap()
                    + 1;
                let mut action = events
                    .iter()
                    .find(|event| {
                        event.event_type == "step_completed"
                            && event.loop_run_id.as_deref()
                                == Some("task-propose-source-feedback-3")
                    })
                    .unwrap()
                    .clone();
                action.event_id = "feedback-model-action-started".into();
                action.event_type = "model_action_started".into();
                action.sequence_no = Some(next);
                action.payload = json!({});
                events.push(action);
                write_events(&fixture, &events);
            }
            20 => {
                let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
                let next = events
                    .iter()
                    .filter_map(|event| event.sequence_no)
                    .max()
                    .unwrap()
                    + 1;
                let mut action = events
                    .iter()
                    .find(|event| {
                        event.event_type == "step_completed"
                            && event.loop_run_id.as_deref()
                                == Some("task-propose-source-feedback-3")
                    })
                    .unwrap()
                    .clone();
                action.event_id = "feedback-model-action-verified".into();
                action.event_type = "model_action_verified".into();
                action.sequence_no = Some(next);
                action.payload = json!({});
                events.push(action);
                write_events(&fixture, &events);
            }
            21 => {
                let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
                let next = events
                    .iter()
                    .filter_map(|event| event.sequence_no)
                    .max()
                    .unwrap()
                    + 1;
                let mut change = events
                    .iter()
                    .find(|event| {
                        event.event_type == "step_completed"
                            && event.loop_run_id.as_deref()
                                == Some("task-propose-source-feedback-3")
                    })
                    .unwrap()
                    .clone();
                change.event_id = "feedback-file-change".into();
                change.event_type = "file_change_recorded".into();
                change.sequence_no = Some(next);
                change.payload = json!({});
                events.push(change);
                write_events(&fixture, &events);
            }
            22 => {
                let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
                let next = events
                    .iter()
                    .filter_map(|event| event.sequence_no)
                    .max()
                    .unwrap()
                    + 1;
                let mut extra = events
                    .iter()
                    .find(|event| {
                        event.event_type == "model_call_started"
                            && event.loop_run_id.as_deref()
                                == Some("task-propose-source-feedback-3")
                    })
                    .unwrap()
                    .clone();
                extra.event_id = "feedback-other-loop-model-started".into();
                extra.sequence_no = Some(next);
                extra.loop_run_id = None;
                extra.aggregate_id = "other-loop".into();
                events.push(extra);
                write_events(&fixture, &events);
            }
            23 => {
                let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
                let started = events
                    .iter_mut()
                    .find(|event| {
                        event.event_type == "model_call_started"
                            && event.loop_run_id.as_deref()
                                == Some("task-propose-source-feedback-3")
                    })
                    .unwrap();
                started.aggregate_id = "other-loop".into();
                write_events(&fixture, &events);
            }
            _ => {
                let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
                events.retain(|event| {
                    !(event.event_type == "loop_started"
                        && event.loop_run_id.as_deref() == Some("task-propose-source-feedback-3"))
                });
                write_events(&fixture, &events);
            }
        }
        let before_project = snapshot(fixture.project.path());
        let before_workspace = snapshot(fixture.workspace.path());
        let verified = steerbox::loop_controller::source_patch::verify_source_in_task(
            fixture.config.config_path().as_path(),
            "task-propose",
            fixture.workspace.path(),
            &versions,
            &receipt,
            selector.clone(),
        );
        assert!(
            verified.is_none(),
            "accepted feedback tampering case {case}"
        );
        assert_eq!(
            snapshot(fixture.project.path()),
            before_project,
            "verifier wrote project state for feedback case {case}"
        );
        assert_eq!(
            snapshot(fixture.workspace.path()),
            before_workspace,
            "verifier wrote workspace for feedback case {case}"
        );
    }
}

#[test]
fn in_task_review_rejects_wrong_identity_selector_and_stale_bytes_without_writes() {
    let fixture = Fixture::new();
    seed_units(fixture.workspace.path());
    let raw = source_decision(REPLACEMENT);
    let (_private_root, _private, selector) = retained_chat_proposal(&fixture, &raw);
    let root = fixture.workspace.path();
    let versions = SOURCES
        .iter()
        .map(|&(path, contents)| (path.to_owned(), digest(contents)))
        .collect::<BTreeMap<_, _>>();
    let call = |root_task: &str,
                parent: &str,
                selector: &ProposalSourceSelector,
                versions: &BTreeMap<String, String>,
                workspace: &Path| {
        steerbox::loop_controller::source_patch::review_scoped_in_task(
            fixture.config.config_path().as_path(),
            root_task,
            parent,
            workspace,
            versions,
            selector.clone(),
            raw.as_bytes(),
        )
    };
    let before_history = snapshot(fixture.project.path());
    let before_workspace = snapshot(root);
    assert!(call(
        "other-task",
        &selector.attempt_id,
        &selector,
        &versions,
        root
    )
    .is_err());
    assert!(call(
        "task-propose",
        "task-propose:attempt:9",
        &selector,
        &versions,
        root
    )
    .is_err());
    let mut wrong_task = selector.clone();
    wrong_task.task_run_id = "other-task".into();
    assert!(call(
        "task-propose",
        &selector.attempt_id,
        &wrong_task,
        &versions,
        root
    )
    .is_err());
    let mut wrong_attempt = selector.clone();
    wrong_attempt.attempt_id = "task-propose:attempt:9".into();
    assert!(call(
        "task-propose",
        &selector.attempt_id,
        &wrong_attempt,
        &versions,
        root
    )
    .is_err());
    let other = tempfile::tempdir().unwrap();
    seed_workspace(other.path());
    seed_units(other.path());
    let before_other = snapshot(other.path());
    assert!(call(
        "task-propose",
        &selector.attempt_id,
        &selector,
        &versions,
        other.path()
    )
    .is_err());
    assert_eq!(snapshot(other.path()), before_other);

    fs::write(root.join(TARGET), CANDIDATE).unwrap();
    let before_stale = snapshot(root);
    assert!(call(
        "task-propose",
        &selector.attempt_id,
        &selector,
        &versions,
        root
    )
    .is_err());
    assert_eq!(snapshot(root), before_stale);
    assert_eq!(snapshot(fixture.project.path()), before_history);
    assert!(ApprovalStore::inspect(fixture.config.approvals_path())
        .unwrap()
        .is_empty());
    assert_ne!(snapshot(root), before_workspace);
}

#[test]
fn in_task_apply_rejects_wrong_approval_and_duplicate_without_reusing_grant() {
    let fixture = Fixture::new();
    seed_units(fixture.workspace.path());
    let raw = source_decision(REPLACEMENT);
    let (_private_root, _private, selector) = retained_chat_proposal(&fixture, &raw);
    let root = fixture.workspace.path();
    let versions = SOURCES
        .iter()
        .map(|&(path, contents)| (path.to_owned(), digest(contents)))
        .collect::<BTreeMap<_, _>>();
    let review = steerbox::loop_controller::source_patch::review_scoped_in_task(
        fixture.config.config_path().as_path(),
        "task-propose",
        &selector.attempt_id,
        root,
        &versions,
        selector.clone(),
        raw.as_bytes(),
    )
    .unwrap();
    let approval = review["approval_sha256"].as_str().unwrap().to_owned();
    let wrong = format!("sha256:{}", "0".repeat(64));
    let before_history = snapshot(fixture.project.path());
    let before_workspace = snapshot(root);
    assert!(
        steerbox::loop_controller::source_patch::apply_scoped_in_task(
            fixture.config.config_path().as_path(),
            "task-propose",
            &selector.attempt_id,
            root,
            &versions,
            selector.clone(),
            &wrong,
            raw.as_bytes(),
        )
        .is_err()
    );
    assert_eq!(snapshot(fixture.project.path()), before_history);
    assert_eq!(snapshot(root), before_workspace);
    assert!(ApprovalStore::inspect(fixture.config.approvals_path())
        .unwrap()
        .is_empty());

    let output = fixture.run_set_in_task(
        root,
        "task-propose",
        &selector.attempt_id,
        Some(&approval),
        &selector,
        SOURCES,
        &raw,
    );
    assert!(output.status.success(), "{output:?}");
    let events_after_apply = EventLog::read_existing(fixture.config.events_path())
        .unwrap()
        .len();
    let after_history = snapshot(fixture.project.path());
    let after_workspace = snapshot(root);
    let duplicate = fixture.run_set_in_task(
        root,
        "task-propose",
        &selector.attempt_id,
        Some(&approval),
        &selector,
        SOURCES,
        &raw,
    );
    assert!(!duplicate.status.success());
    assert_eq!(snapshot(fixture.project.path()), after_history);
    assert_eq!(snapshot(root), after_workspace);
    assert_eq!(
        EventLog::read_existing(fixture.config.events_path())
            .unwrap()
            .len(),
        events_after_apply
    );
    let approvals = ApprovalStore::inspect(fixture.config.approvals_path()).unwrap();
    assert_eq!(approvals.len(), 1);
    assert_eq!(approvals[0].status, ApprovalStatus::Consumed);
    assert_eq!(
        approvals[0].request.session_id,
        "task-propose-source-apply-2"
    );
}

#[test]
fn in_task_apply_rejects_existing_child_attempt_prefix_without_writes() {
    let fixture = Fixture::new();
    seed_units(fixture.workspace.path());
    let raw = source_decision(REPLACEMENT);
    let (_private_root, _private, selector) = retained_chat_proposal(&fixture, &raw);
    let root = fixture.workspace.path();
    let versions = SOURCES
        .iter()
        .map(|&(path, contents)| (path.to_owned(), digest(contents)))
        .collect::<BTreeMap<_, _>>();
    let review = steerbox::loop_controller::source_patch::review_scoped_in_task(
        fixture.config.config_path().as_path(),
        "task-propose",
        &selector.attempt_id,
        root,
        &versions,
        selector.clone(),
        raw.as_bytes(),
    )
    .unwrap();
    let approval = review["approval_sha256"].as_str().unwrap().to_owned();
    let events = EventLog::read_existing(fixture.config.events_path()).unwrap();
    let origin = events
        .iter()
        .find(|event| {
            event.event_type == "task_run_started"
                && event.task_run_id.as_deref() == Some("task-propose")
        })
        .unwrap();
    let mut prefix = EventEnvelope::new(
        "task_run",
        "task-propose:attempt:2:manual-prefix",
        "attempt_started",
        "task-propose",
        "manual-prefix",
        json!({"reason":"resume","parent_attempt_id":selector.attempt_id}),
    )
    .unwrap();
    prefix.project_id = origin.project_id.clone();
    prefix.goal_id = origin.goal_id.clone();
    prefix.task_id = origin.task_id.clone();
    prefix.task_run_id = Some("task-propose".into());
    prefix.attempt_id = Some("task-propose:attempt:2".into());
    EventLog::open_for_append(fixture.config.events_path())
        .unwrap()
        .append(prefix)
        .unwrap();
    let state =
        StateStore::rebuild(&EventLog::read_existing(fixture.config.events_path()).unwrap())
            .unwrap();
    let task = state.task_run("task-propose").unwrap();
    assert_eq!(task.status, TaskRunStatus::Running);
    assert_eq!(task.attempts.len(), 2);
    assert_eq!(task.attempts[1].status, AttemptStatus::Running);

    let before_history = snapshot(fixture.project.path());
    let before_workspace = snapshot(root);
    assert!(
        steerbox::loop_controller::source_patch::review_scoped_in_task(
            fixture.config.config_path().as_path(),
            "task-propose",
            &selector.attempt_id,
            root,
            &versions,
            selector.clone(),
            raw.as_bytes(),
        )
        .is_err()
    );
    assert!(
        steerbox::loop_controller::source_patch::apply_scoped_in_task(
            fixture.config.config_path().as_path(),
            "task-propose",
            &selector.attempt_id,
            root,
            &versions,
            selector.clone(),
            &approval,
            raw.as_bytes(),
        )
        .is_err()
    );
    assert_eq!(snapshot(fixture.project.path()), before_history);
    assert_eq!(snapshot(root), before_workspace);
    assert!(ApprovalStore::inspect(fixture.config.approvals_path())
        .unwrap()
        .is_empty());
}

#[test]
fn responses_proposal_returns_raw_decision_after_verified_read() {
    let fixture = Fixture::new();
    seed_units(fixture.workspace.path());
    let raw = source_decision(REPLACEMENT);
    let outcome =
        run_source_proposal(&fixture, OPENAI_RESPONSES_PROTOCOL, &raw, None, false).unwrap();
    assert_eq!(outcome.source_proposal_decision(), Some(raw.as_str()));
    assert_eq!(outcome.budget().model_calls_used, 2);
    assert_eq!(outcome.budget().tool_calls_used, 2);
    let budget = outcome.reported_token_budget().unwrap();
    assert_eq!(budget.known_total_tokens(), 10);
    let store = ModelCallStore::open(fixture.config.model_calls_path()).unwrap();
    let calls = store.read_all().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].verification_status, "passed");
    assert_eq!((calls[0].tool_call_count, calls[1].tool_call_count), (2, 0));
    for call in calls {
        assert_eq!((call.input_tokens, call.output_tokens), (Some(3), Some(2)));
    }
    assert!(store.read_failures().unwrap().is_empty());
}

#[test]
fn responses_proposal_rejects_raw_duplicate_key_and_preserves_usage() {
    let fixture = Fixture::new();
    seed_units(fixture.workspace.path());
    let valid = source_decision(REPLACEMENT);
    let mut raw = valid.clone();
    // Keep both spellings on the wire: parsing into Value would hide the duplicate.
    let path = raw.find(r#""path":"#).unwrap();
    raw.insert_str(path, r#""\u0070ath":"src/totals.rs","#);
    assert_eq!(
        serde_json::from_str::<Value>(&raw).unwrap(),
        serde_json::from_str::<Value>(&valid).unwrap()
    );
    let result = run_source_proposal(&fixture, OPENAI_RESPONSES_PROTOCOL, &raw, None, false);
    assert!(result.is_err());
    let store = ModelCallStore::open(fixture.config.model_calls_path()).unwrap();
    let calls = store.read_all().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].verification_status, "passed");
    assert_eq!(calls[0].input_tokens, Some(3));
    assert_eq!(calls[0].output_tokens, Some(2));
    let failures = store.read_failures().unwrap();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].input_tokens, Some(3));
    assert_eq!(failures[0].output_tokens, Some(2));
}

#[test]
fn verified_chat_proposal_requires_separate_approval_to_publish() {
    let fixture = Fixture::new();
    let root = fixture.workspace.path();
    seed_units(root);
    let mut expected = snapshot(root);
    let config = &fixture.config;
    let raw = source_decision(REPLACEMENT);
    let (_private_root, private) = private_proposal_directory(&fixture);
    let authorization = "synthetic-source-proposal-authorization";
    let outcome = run_source_proposal(
        &fixture,
        OPENAI_COMPATIBLE_CHAT_PROTOCOL,
        &raw,
        Some((&private, authorization)),
        false,
    )
    .unwrap();
    assert_eq!(outcome.budget().model_calls_used, 2);
    assert_eq!(outcome.budget().tool_calls_used, 2);
    let decision = outcome.source_proposal_decision().unwrap();
    assert!(decision == raw);
    let source_events = EventLog::open(config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    let proposal_source = proposal_selector(&source_events, &private, authorization);
    let approval = fixture.bind_set_approval_with_proposal_source(decision, Some(&proposal_source));
    let review_output = fixture.run_set_with_proposal_source(
        root,
        SET_RUN_KEY,
        None,
        SOURCES,
        Some(&proposal_source),
        decision,
    );
    assert!(review_output.status.success(), "{review_output:?}");
    let review: Value = serde_json::from_slice(&review_output.stdout).unwrap();
    assert_eq!(review["source_binding"], "verified_model_proposal");
    assert_eq!(review["proposal_source"]["loop_run_id"], "loop-propose");
    assert_eq!(
        review["proposal_source"]["model_call_id"],
        proposal_source_id(&source_events)
    );
    assert_eq!(
        review["proposal_source"]["decision_sha256"],
        digest(decision)
    );
    assert!(ApprovalStore::inspect(config.approvals_path())
        .unwrap()
        .is_empty());

    let output = fixture.run_set_with_proposal_source(
        root,
        SET_RUN_KEY,
        Some(&approval),
        SOURCES,
        Some(&proposal_source),
        decision,
    );
    assert!(output.status.success(), "{output:?}");
    expected.insert(root.join(TARGET), Some(CANDIDATE.as_bytes().to_vec()));
    assert_eq!(snapshot(root), expected);
    let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(receipt["status"], "applied");
    assert_eq!(receipt["written"], true);
    assert_eq!(receipt["bytes_verified"], true);
    assert_eq!(receipt["tests_run"], false);
    assert_eq!(receipt["approval_sha256"], approval);
    assert_eq!(receipt["source_binding"], "verified_model_proposal");
    assert!(receipt["proposal_source"]["proposal_event_id"].is_string());
    assert_eq!(receipt["proposal_source"], review["proposal_source"]);
    assert_eq!(receipt["after_sha256"], digest(CANDIDATE));
    assert_eq!(receipt["loop_run_id"], "loop-sum-fix");
    let approvals = ApprovalStore::inspect(config.approvals_path()).unwrap();
    assert_eq!(approvals.len(), 1);
    assert_eq!(approvals[0].scope, Some(ApprovalScope::Once));
    assert_eq!(approvals[0].status, ApprovalStatus::Consumed);
    assert_eq!(approvals[0].request.session_id, "loop-sum-fix");

    let events = EventLog::open(config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    let mut verified = events
        .iter()
        .filter(|event| event.event_type == "source_bytes_verified");
    let event = verified.next().unwrap();
    assert!(verified.next().is_none());
    assert_eq!(event.loop_run_id.as_deref(), Some("loop-sum-fix"));
    assert_eq!(receipt["verification_event_id"], event.event_id);
    assert_eq!(receipt["verification_sequence"], event.sequence_no.unwrap());
    assert_eq!(event.payload["tests_run"], false);
    assert_eq!(event.payload["source_binding"], "verified_model_proposal");
    assert_eq!(event.payload["proposal_source"], receipt["proposal_source"]);
    let authorized = events
        .iter()
        .find(|event| {
            event.event_type == "source_patch_authorized"
                && event.loop_run_id.as_deref() == Some("loop-sum-fix")
        })
        .unwrap();
    assert_eq!(
        authorized.payload["source_binding"],
        "verified_model_proposal"
    );
    assert_eq!(
        authorized.payload["proposal_source"],
        receipt["proposal_source"]
    );
    assert_eq!(
        event.payload["verification_result"],
        receipt["verification_result"]
    );
    assert_eq!(receipt["verification_result"]["status"], "passed");
    let verification = fixture.verify_with_sources(SET_RUN_KEY, root, SOURCES);
    assert!(verification.status.success(), "{verification:?}");
    let result: Value = serde_json::from_slice(&verification.stdout).unwrap();
    assert_original_verification(&output, verification);
    for field in ["source_binding", "proposal_source"] {
        assert_eq!(result[field], receipt[field], "{field}");
    }
    let workspace_after_apply = snapshot(root);
    let history_after_apply = snapshot(fixture.project.path());
    assert_rejected(fixture.run_set_with_proposal_source(
        root,
        SET_RUN_KEY,
        Some(&approval),
        SOURCES,
        Some(&proposal_source),
        decision,
    ));
    assert_eq!(snapshot(root), workspace_after_apply);
    assert_eq!(snapshot(fixture.project.path()), history_after_apply);
}

fn published_model_proposal() -> (Fixture, tempfile::TempDir, PathBuf, Output) {
    let fixture = Fixture::new();
    let root = fixture.workspace.path();
    seed_units(root);
    let decision = source_decision(REPLACEMENT);
    let (private_root, private, source) = completed_chat_proposal(&fixture, &decision);
    let approval = fixture.bind_set_approval_with_proposal_source(&decision, Some(&source));
    let applied = fixture.run_set_with_proposal_source(
        root,
        SET_RUN_KEY,
        Some(&approval),
        SOURCES,
        Some(&source),
        &decision,
    );
    assert!(applied.status.success(), "{applied:?}");
    (fixture, private_root, private, applied)
}

#[test]
fn verified_model_proposal_verify_survives_private_proposal_removal() {
    let (fixture, private_root, private, applied) = published_model_proposal();
    let receipt: Value = serde_json::from_slice(&applied.stdout).unwrap();
    assert_eq!(receipt["source_binding"], "verified_model_proposal");
    assert!(receipt["proposal_source"]["proposal_event_id"].is_string());
    fs::remove_file(private.join("proposal.json")).unwrap();
    let remaining = snapshot(private_root.path());
    let output = fixture.verify_with_sources(SET_RUN_KEY, fixture.workspace.path(), SOURCES);
    assert!(output.status.success(), "{output:?}");
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_original_verification(&applied, output);
    assert_eq!(result["source_binding"], receipt["source_binding"]);
    assert_eq!(result["proposal_source"], receipt["proposal_source"]);
    assert_eq!(snapshot(private_root.path()), remaining);
}

#[test]
fn verified_model_proposal_verify_rejects_changed_original_receipt_metadata() {
    let (fixture, private_root, _, applied) = published_model_proposal();
    let verify = || fixture.verify_with_sources(SET_RUN_KEY, fixture.workspace.path(), SOURCES);
    assert_original_verification(&applied, verify());
    let receipt: Value = serde_json::from_slice(&applied.stdout).unwrap();
    let source = &receipt["proposal_source"];
    let id = source["proposal_event_id"].as_str().unwrap();
    let path = fixture.config.events_path();
    let log = fs::read_to_string(&path).unwrap();
    let mut rows: Vec<_> = log.lines().map(str::to_owned).collect();
    let mut changed = 0;
    for row in &mut rows {
        let mut event: Value = serde_json::from_str(row).unwrap();
        if event["event_id"] == id {
            assert_eq!(event["event_type"], "model_call_completed");
            assert_eq!(event["loop_run_id"], source["loop_run_id"]);
            let staged = &mut event["payload"]["staged_proposal"];
            assert_eq!(staged["decision_sha256"], source["decision_sha256"]);
            assert_eq!(staged["byte_count"], source["byte_count"]);
            staged["byte_count"] = json!(source["byte_count"].as_u64().unwrap() + 1);
            *row = event.to_string();
            changed += 1;
        }
    }
    assert_eq!(changed, 1);
    fs::write(path, rows.join("\n") + "\n").unwrap();
    let private_before = snapshot(private_root.path());
    assert_verify_rejected(verify());
    assert_eq!(snapshot(private_root.path()), private_before);
}

#[test]
fn verified_model_proposal_verify_rejects_one_changed_publication_identity() {
    let (fixture, _private_root, _, applied) = published_model_proposal();
    let root = fixture.workspace.path();
    let decision = source_decision(REPLACEMENT);
    let verify = || fixture.verify_with_sources(SET_RUN_KEY, root, SOURCES);
    assert_original_verification(&applied, verify());

    let path = fixture.config.events_path();
    let log = fs::read_to_string(&path).unwrap();
    let mut rows: Vec<_> = log.lines().map(str::to_owned).collect();
    let mut changed = 0;
    for row in &mut rows {
        let mut event: Value = serde_json::from_str(row).unwrap();
        if event["event_type"] == "source_bytes_verified" && event["loop_run_id"] == "loop-sum-fix"
        {
            let source = &mut event["payload"]["proposal_source"];
            assert_eq!(source["decision_sha256"], digest(&decision));
            source["decision_sha256"] = json!(digest("changed"));
            *row = event.to_string();
            changed += 1;
        }
    }
    assert_eq!(changed, 1);
    fs::write(path, rows.join("\n") + "\n").unwrap();
    assert_verify_rejected(verify());
}

#[test]
fn verified_model_proposal_approval_is_not_interchangeable_or_reusable() {
    let fixture = Fixture::new();
    let root = fixture.workspace.path();
    seed_units(root);
    let decision = source_decision(REPLACEMENT);
    let (_private_root, _, source) = completed_chat_proposal(&fixture, &decision);
    let manual = fixture.bind_set_approval(&decision);
    let bound = fixture.bind_set_approval_with_proposal_source(&decision, Some(&source));
    assert_ne!(manual, bound);
    let apply = |approval: &str, selector: Option<&ProposalSourceSelector>| {
        fixture.run_set_with_proposal_source(
            root,
            SET_RUN_KEY,
            Some(approval),
            SOURCES,
            selector,
            &decision,
        )
    };
    let original = snapshot(root);
    let history = snapshot(fixture.project.path());
    for (approval, selector) in [(&manual, Some(&source)), (&bound, None)] {
        assert_rejected(apply(approval, selector));
        assert_eq!(snapshot(root), original);
        assert_eq!(snapshot(fixture.project.path()), history);
    }

    let applied = apply(&bound, Some(&source));
    assert!(applied.status.success(), "{applied:?}");
    assert_eq!(fs::read(root.join(TARGET)).unwrap(), CANDIDATE.as_bytes());
    let consumed = snapshot(fixture.project.path());
    fs::write(root.join(TARGET), SOURCE).unwrap();
    assert_eq!(snapshot(root), original);
    assert_rejected(apply(&bound, Some(&source)));
    assert_eq!(snapshot(root), original);
    assert_eq!(snapshot(fixture.project.path()), consumed);
}

#[test]
fn verified_model_proposal_rejects_forged_parent_and_candidate() {
    let fixture = Fixture::new();
    seed_units(fixture.workspace.path());
    let decision = source_decision(REPLACEMENT);
    let (_private_root, _private_directory, source) = completed_chat_proposal(&fixture, &decision);
    let mut selectors = Vec::new();
    let mut wrong = source.clone();
    wrong.loop_run_id = "loop-forged".into();
    selectors.push(wrong);
    let mut wrong = source.clone();
    wrong.task_run_id = "task-forged".into();
    selectors.push(wrong);
    let mut wrong = source.clone();
    wrong.attempt_id = "attempt-forged".into();
    selectors.push(wrong);
    let mut wrong = source.clone();
    wrong.authorization.push_str("-forged");
    selectors.push(wrong);

    let root = fixture.workspace.path();
    let original = snapshot(root);
    let history = snapshot(fixture.project.path());
    for selector in selectors {
        assert_rejected(fixture.run_set_with_proposal_source(
            root,
            SET_RUN_KEY,
            None,
            SOURCES,
            Some(&selector),
            &decision,
        ));
        assert_eq!(snapshot(root), original);
        assert_eq!(snapshot(fixture.project.path()), history);
    }
    assert_rejected(fixture.run_set_with_proposal_source(
        root,
        SET_RUN_KEY,
        None,
        SOURCES,
        Some(&source),
        &source_decision("let mut total = 1_i64;\n    for &value in values {"),
    ));
    assert!(ApprovalStore::inspect(fixture.config.approvals_path())
        .unwrap()
        .is_empty());
    assert_eq!(snapshot(root), original);
    assert_eq!(snapshot(fixture.project.path()), history);
}

#[test]
fn verified_model_proposal_drift_after_review_blocks_publication() {
    for drift_events in [false, true] {
        let fixture = Fixture::new();
        seed_units(fixture.workspace.path());
        let decision = source_decision(REPLACEMENT);
        let (_private_root, private_directory, source) =
            completed_chat_proposal(&fixture, &decision);
        let approval = fixture.bind_set_approval_with_proposal_source(&decision, Some(&source));
        if drift_events {
            let mut events = EventLog::open(fixture.config.events_path())
                .unwrap()
                .read_all()
                .unwrap();
            let event = events
                .iter_mut()
                .find(|event| {
                    event.event_type == "model_call_completed"
                        && event.loop_run_id.as_deref() == Some("loop-propose")
                        && event.payload.get("staged_proposal").is_some()
                })
                .unwrap();
            event.payload["staged_proposal"]["decision_sha256"] = json!(digest("changed"));
            let mut bytes = Vec::new();
            for event in events {
                serde_json::to_writer(&mut bytes, &event).unwrap();
                bytes.push(b'\n');
            }
            fs::write(fixture.config.events_path(), bytes).unwrap();
        } else {
            fs::write(
                private_directory.join("proposal.json"),
                source_decision("let mut total = 1_i64;\n    for &value in values {"),
            )
            .unwrap();
        }

        let root = fixture.workspace.path();
        let original = snapshot(root);
        let history = snapshot(fixture.project.path());
        assert_rejected(fixture.run_set_with_proposal_source(
            root,
            SET_RUN_KEY,
            Some(&approval),
            SOURCES,
            Some(&source),
            &decision,
        ));
        assert_eq!(snapshot(root), original);
        assert_eq!(snapshot(fixture.project.path()), history);
    }
}

#[test]
fn verified_model_proposal_rejects_authorization_change_after_review() {
    let fixture = Fixture::new();
    seed_units(fixture.workspace.path());
    let decision = source_decision(REPLACEMENT);
    let (_private_root, _private_directory, source) = completed_chat_proposal(&fixture, &decision);
    let approval = fixture.bind_set_approval_with_proposal_source(&decision, Some(&source));

    let mut changed_source = source.clone();
    changed_source.authorization.push_str("-changed");
    let root = fixture.workspace.path();
    let original = snapshot(root);
    let history = snapshot(fixture.project.path());
    assert_rejected(fixture.run_set_with_proposal_source(
        root,
        SET_RUN_KEY,
        Some(&approval),
        SOURCES,
        Some(&changed_source),
        &decision,
    ));
    assert_eq!(snapshot(root), original);
    assert_eq!(snapshot(fixture.project.path()), history);
}

#[test]
fn source_publication_receipts_match_persisted_verification_events_across_runs() {
    let fixture = Fixture::new();
    let first = fixture.apply();
    assert!(first.status.success(), "{first:?}");

    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path();
    seed_workspace(root);
    seed_units(root);
    let decision = source_decision(REPLACEMENT);
    let review = fixture.run_set(root, "second", None, SOURCES, &decision);
    assert!(review.status.success(), "{review:?}");
    let proposal: Value = serde_json::from_slice(&review.stdout).unwrap();
    let approval = proposal["approval_sha256"].as_str().unwrap();
    let second = fixture.run_set(root, "second", Some(approval), SOURCES, &decision);
    assert!(second.status.success(), "{second:?}");

    let events = EventLog::open(fixture.config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    for (output, run, stored_id) in [
        (first, "loop-sum-fix", "step-1:bytes_verified"),
        (
            second,
            "loop-second",
            "@loop:loop-second:step-1:bytes_verified",
        ),
    ] {
        let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(receipt["loop_run_id"], run);
        let mut matches = events.iter().filter(|event| {
            event.loop_run_id.as_deref() == Some(run) && event.event_type == "source_bytes_verified"
        });
        let verified = matches.next().expect("missing source verification event");
        assert!(matches.next().is_none(), "duplicate verification for {run}");
        assert_eq!(verified.event_id, stored_id);
        assert_eq!(receipt["verification_event_id"], verified.event_id);
        assert_eq!(
            receipt["verification_sequence"],
            verified.sequence_no.unwrap()
        );
    }
}

#[test]
fn verify_source_set_requires_the_original_manifest_and_unchanged_non_target() {
    let (fixture, decision, approval) = Fixture::reviewed_set();
    let root = fixture.workspace.path();
    let applied = fixture.run_set(root, SET_RUN_KEY, Some(&approval), SOURCES, &decision);
    assert!(applied.status.success(), "{applied:?}");
    let verify = |sources: &[(&str, &str)]| fixture.verify_with_sources(SET_RUN_KEY, root, sources);

    assert_original_verification(&applied, verify(SOURCES));
    assert_verify_rejected(verify(&[]));
    assert_verify_rejected(verify(&SOURCES[..1]));
    assert_verify_rejected(verify(&[(TARGET, CANDIDATE), (UNITS, SCALE)]));
    assert_verify_rejected(verify(&[(TARGET, SOURCE), (UNITS, UPDATED_SCALE)]));

    fs::write(root.join(UNITS), UPDATED_SCALE).unwrap();
    assert_verify_rejected(verify(SOURCES));
}

#[test]
fn verify_source_rejects_a_manifest_for_a_single_file_publication() {
    let fixture = Fixture::new();
    let root = fixture.workspace.path();
    seed_units(root);
    let applied = fixture.apply();
    assert!(applied.status.success(), "{applied:?}");
    assert_verify_rejected(fixture.verify_with_sources("sum-fix", root, SOURCES));
}

#[test]
fn apply_source_set_writes_only_the_reviewed_candidate_once() {
    let (fixture, decision, approval) = Fixture::reviewed_set();
    let root = fixture.workspace.path();
    let mut expected = snapshot(root);
    expected.insert(root.join(TARGET), Some(CANDIDATE.as_bytes().to_vec()));
    let output = fixture.run_set(root, SET_RUN_KEY, Some(&approval), SOURCES, &decision);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(snapshot(root), expected);
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["approval_sha256"], approval);
    assert_eq!(result["status"], "applied");
    assert_eq!(result["written"], true);
    assert_eq!(result["bytes_verified"], true);
    assert_eq!(result["tests_run"], false);
    assert_eq!(result["before_sha256"], digest(SOURCE));
    assert_eq!(result["after_sha256"], digest(CANDIDATE));
    assert_eq!(result["loop_run_id"], "loop-sum-fix");
    assert_eq!(result["task_run_id"], "task-sum-fix");
    let verification = &result["verification_result"];
    assert_eq!(verification["check_type"], "source_bytes");
    assert_eq!(verification["status"], "passed");
    assert_eq!(verification["artifact_refs"], json!([digest(CANDIDATE)]));

    fixture.assert_set_rejected(root, SET_RUN_KEY, &approval, SOURCES, &decision);
    // Restore the reviewed bytes so a stale target cannot mask a replay.
    fs::write(root.join(TARGET), SOURCE).unwrap();
    fixture.assert_set_rejected(root, SET_RUN_KEY, &approval, SOURCES, &decision);
}

#[test]
fn apply_source_set_rejects_stale_omitted_or_updated_non_target() {
    let (fixture, decision, approval) = Fixture::reviewed_set();
    let root = fixture.workspace.path();
    fs::write(root.join(UNITS), UPDATED_SCALE).unwrap();
    fixture.assert_set_rejected(root, SET_RUN_KEY, &approval, SOURCES, &decision);

    let (fixture, decision, approval) = Fixture::reviewed_set();
    let root = fixture.workspace.path();
    fixture.assert_set_rejected(root, SET_RUN_KEY, &approval, &SOURCES[..1], &decision);

    let (fixture, decision, approval) = Fixture::reviewed_set();
    let root = fixture.workspace.path();
    fs::write(root.join(UNITS), UPDATED_SCALE).unwrap();
    let updated = [(TARGET, SOURCE), (UNITS, UPDATED_SCALE)];
    fixture.assert_set_rejected(root, SET_RUN_KEY, &approval, &updated, &decision);
}

#[test]
fn apply_source_set_rejects_changed_candidate_or_single_file_approval() {
    let (fixture, _, approval) = Fixture::reviewed_set();
    let root = fixture.workspace.path();
    let changed = source_decision("let mut total = 1_i64;\n    for &value in values {");
    fixture.assert_set_rejected(root, SET_RUN_KEY, &approval, SOURCES, &changed);

    let (fixture, decision, _) = Fixture::reviewed_set();
    let root = fixture.workspace.path();
    fixture.assert_set_rejected(root, SET_RUN_KEY, &digest(CANDIDATE), SOURCES, &decision);
}

#[test]
fn apply_source_set_rejects_identical_sources_in_another_workspace() {
    let (fixture, decision, approval) = Fixture::reviewed_set();
    let other = tempfile::tempdir().unwrap();
    seed_workspace(other.path());
    seed_units(other.path());
    let original = snapshot(fixture.workspace.path());
    fixture.assert_set_rejected(other.path(), SET_RUN_KEY, &approval, SOURCES, &decision);
    assert_eq!(snapshot(fixture.workspace.path()), original);
}

#[test]
fn apply_source_set_rejects_approval_from_another_project() {
    let (fixture, decision, approval) = Fixture::reviewed_set();
    let root = fixture.workspace.path();
    let history = snapshot(fixture.project.path());
    let other = Fixture::new();
    other.assert_set_rejected(root, SET_RUN_KEY, &approval, SOURCES, &decision);
    assert_eq!(snapshot(fixture.project.path()), history);
}

#[test]
fn apply_source_set_rejects_approval_for_another_run_key() {
    let (fixture, decision, approval) = Fixture::reviewed_set();
    let root = fixture.workspace.path();
    fixture.assert_set_rejected(root, "other-sum-fix", &approval, SOURCES, &decision);
}

mod source_wiki_candidate {
    use super::*;
    use steerbox::wiki::{record_source_wiki_candidate, WikiError};

    fn record(fixture: &Fixture) -> Result<Value, WikiError> {
        let candidate = record_source_wiki_candidate(
            &fixture.config.config_path(),
            "sum-fix",
            fixture.workspace.path(),
            None,
        )?;
        let value = serde_json::to_value(candidate).unwrap();
        assert_no_body(&serde_json::to_vec(&value).unwrap());
        Ok(value)
    }

    #[test]
    fn records_project_evidence_once_without_claiming_tests_ran() {
        let fixture = published_source();
        let path = fixture.config.events_path();
        let workspace = snapshot(fixture.workspace.path());
        let candidate = record(&fixture).unwrap();
        assert_eq!(candidate["candidate_state"], "new");
        assert_eq!(candidate["proposed_scope"], "project");
        assert_eq!(candidate["project_id"], fixture.config.project_ref);
        let claim = &candidate["proposed_claims"][0];
        let summary = claim["summary"].as_str().unwrap();
        assert!(summary.is_ascii() && summary.contains("not tested"));

        let pack = &candidate["evidence_pack"];
        assert!(pack.is_object());
        assert_eq!(pack["project_id"], candidate["project_id"]);
        let pack_id = pack["evidence_pack_id"].as_str().unwrap();
        assert!(!pack_id.is_empty());
        assert_eq!(candidate["evidence_pack_ids"], json!([pack_id]));
        let refs = candidate["source_refs"].as_array().unwrap();
        let citations = claim["source_refs"].as_array().unwrap();
        assert!(!citations.is_empty());
        assert!(citations.iter().all(|citation| refs.contains(citation)));
        let sources = pack["sources"].as_array().unwrap();
        for reference in refs {
            assert!(!reference.as_str().unwrap().is_empty());
            assert!(sources.iter().any(|s| &s["source_ref"] == reference));
        }

        let events = EventLog::read_existing(&path).unwrap();
        let created = events.last().unwrap();
        assert_eq!(created.event_type, "wiki_page_candidate_created");
        assert_eq!(
            created.project_id.as_ref(),
            Some(&fixture.config.project_ref)
        );
        let history = fs::read(&path).unwrap();
        assert_no_body(&history);
        assert_eq!(record(&fixture).unwrap(), candidate);
        assert_eq!(fs::read(&path).unwrap(), history);
        assert_eq!(snapshot(fixture.workspace.path()), workspace);
    }

    fn assert_refused(fixture: &Fixture) {
        let project = snapshot(fixture.project.path());
        let workspace = snapshot(fixture.workspace.path());
        let error = record(fixture).unwrap_err();
        assert_eq!(error, WikiError::Invalid);
        assert_no_body(format!("{error:?} {error}").as_bytes());
        assert_eq!(snapshot(fixture.project.path()), project);
        assert_eq!(snapshot(fixture.workspace.path()), workspace);
    }

    #[test]
    fn changed_source_bytes_block_creation_and_replay() {
        for replay in [false, true] {
            let fixture = published_source();
            if replay {
                record(&fixture).unwrap();
            }
            let path = fixture.workspace.path().join(TARGET);
            let mut bytes = fs::read(&path).unwrap();
            bytes[0] ^= 1;
            fs::write(path, bytes).unwrap();
            assert_refused(&fixture);
        }
    }

    #[test]
    fn revoked_verification_blocks_creation_and_replay() {
        for replay in [false, true] {
            let fixture = published_source();
            if replay {
                record(&fixture).unwrap();
            }
            let mut log = EventLog::open(fixture.config.events_path()).unwrap();
            let verified = log
                .read_all()
                .unwrap()
                .into_iter()
                .find(|event| event.event_type == "source_bytes_verified")
                .unwrap();
            let mut revoked = EventEnvelope::new(
                "verification",
                "revoke-source-verification",
                "verification_revoked",
                "source",
                "revoke",
                json!({"source_event_id": verified.event_id}),
            )
            .unwrap();
            revoked.project_id = Some(fixture.config.project_ref.clone());
            log.append(revoked).unwrap();
            assert_refused(&fixture);

            // The first run cannot acquire a scoped alias after revocation.
            let path = fixture.config.events_path();
            let mut rows = EventLog::read_existing(&path).unwrap();
            let source = rows
                .iter_mut()
                .find(|e| e.event_type == "source_bytes_verified")
                .unwrap();
            assert_eq!(source.event_id, "step-1:bytes_verified");
            source.event_id = "@loop:loop-sum-fix:step-1:bytes_verified".into();
            write_history(&path, &rows);
            assert_refused(&fixture);
        }
    }

    fn write_history(path: &Path, rows: &[EventEnvelope]) {
        let mut bytes = Vec::new();
        for row in rows {
            serde_json::to_writer(&mut bytes, row).unwrap();
            bytes.push(b'\n');
        }
        fs::write(path, bytes).unwrap();
    }

    #[test]
    fn candidate_timestamp_must_not_precede_completion() {
        let fixture = published_source();
        record(&fixture).unwrap();
        let path = fixture.config.events_path();
        let mut rows = EventLog::read_existing(&path).unwrap();
        let end = rows
            .iter_mut()
            .find(|e| e.event_type == "loop_completed")
            .unwrap();
        end.occurred_at = "2099-01-01T00:00:00Z".into();
        end.recorded_at = end.occurred_at.clone();
        write_history(&path, &rows);
        assert_refused(&fixture);
    }

    #[test]
    fn candidate_cannot_precede_completion_even_with_interleaved_events() {
        let fixture = published_source();
        record(&fixture).unwrap();
        let path = fixture.config.events_path();
        let mut rows = EventLog::read_existing(&path).unwrap();
        let candidate = rows.pop().unwrap();
        let completed = rows.pop().unwrap();
        assert_eq!(completed.event_type, "loop_completed");
        rows.push(
            EventEnvelope::new("other", "interleaved", "note", "other", "other", json!({}))
                .unwrap(),
        );
        rows.push(candidate);
        rows.push(completed);
        for (index, row) in rows.iter_mut().enumerate() {
            row.sequence_no = Some(index as u64 + 1);
        }
        write_history(&path, &rows);
        assert!(fixture
            .verify_source("sum-fix", fixture.workspace.path())
            .status
            .success());
        assert_refused(&fixture);
    }

    #[test]
    fn unavailable_writer_or_unsealed_log_never_appends_a_candidate() {
        let fixture = published_source();
        let path = fixture.config.events_path();
        let mut lock = fixture.config.approvals_path().into_os_string();
        lock.push(".lock");
        for entry in [path.clone(), PathBuf::from(lock)] {
            let held = fs::File::open(entry).unwrap();
            held.try_lock().unwrap();
            assert_refused(&fixture);
        }
        let history = fs::read_to_string(&path).unwrap();
        fs::write(&path, history.strip_suffix('\n').unwrap()).unwrap();
        assert_refused(&fixture);
    }

    #[test]
    fn rewritten_candidate_payload_blocks_replay_without_repair() {
        let fixture = published_source();
        let candidate = record(&fixture).unwrap();
        let path = fixture.config.events_path();
        let history = fs::read_to_string(&path).unwrap();
        let (prefix, last) = history
            .strip_suffix('\n')
            .unwrap()
            .rsplit_once('\n')
            .unwrap();
        let mut event: Value = serde_json::from_str(last).unwrap();
        assert_eq!(event["event_type"], "wiki_page_candidate_created");
        let payload = event["payload"].as_object_mut().unwrap();
        assert!(payload.insert("unexpected".into(), json!(true)).is_none());
        fs::write(&path, format!("{prefix}\n{event}\n")).unwrap();
        assert_refused(&fixture);

        // Removing the extra field alone must restore the original replay.
        fs::write(&path, &history).unwrap();
        assert_eq!(record(&fixture).unwrap(), candidate);
        assert_eq!(fs::read_to_string(&path).unwrap(), history);
    }

    #[test]
    fn independent_runs_replay_distinct_candidates_with_scoped_verification_ids() {
        let fixture = published_source();
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path();
        seed_workspace(root);
        seed_units(root);
        let decision = source_decision(REPLACEMENT);
        let review = fixture.run_set(root, "second", None, SOURCES, &decision);
        assert!(review.status.success(), "{review:?}");
        let proposal: Value = serde_json::from_slice(&review.stdout).unwrap();
        let approval = proposal["approval_sha256"].as_str().unwrap();
        let applied = fixture.run_set(root, "second", Some(approval), SOURCES, &decision);
        assert!(applied.status.success(), "{applied:?}");
        let receipt: Value = serde_json::from_slice(&applied.stdout).unwrap();
        assert_eq!(
            receipt["verification_event_id"],
            "@loop:loop-second:step-1:bytes_verified"
        );

        let versions = SOURCES
            .iter()
            .map(|&(path, contents)| (path.to_owned(), digest(contents)))
            .collect::<BTreeMap<_, _>>();
        let record_second = || {
            let candidate = record_source_wiki_candidate(
                &fixture.config.config_path(),
                "second",
                root,
                Some(&versions),
            )
            .unwrap();
            let value = serde_json::to_value(candidate).unwrap();
            assert_no_body(&serde_json::to_vec(&value).unwrap());
            value
        };
        let first = record(&fixture).unwrap();
        let second = record_second();
        assert_ne!(first["candidate_id"], second["candidate_id"]);
        let path = fixture.config.events_path();
        let events = EventLog::read_existing(&path).unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|event| event.event_type == "wiki_page_candidate_created")
                .count(),
            2
        );
        let history = fs::read(&path).unwrap();
        assert_no_body(&history);
        assert_eq!(record(&fixture).unwrap(), first);
        assert_eq!(record_second(), second);
        assert_eq!(fs::read(&path).unwrap(), history);
    }
}

#[test]
fn retained_two_cycle_source_chain_continues_after_held_feedback() {
    let fixture = Fixture::new();
    seed_units(fixture.workspace.path());
    let root = fixture.workspace.path();
    let raw1 = source_decision(REPLACEMENT);
    let (_private_root1, private1) = private_proposal_directory(&fixture);
    let auth1 = "synthetic-source-proposal-authorization";
    let outcome1 = run_source_proposal_cycle(
        &fixture,
        OPENAI_COMPATIBLE_CHAT_PROTOCOL,
        &raw1,
        SOURCE,
        "values[0]",
        "values[0]",
        Some((&private1, auth1)),
        "loop-propose",
        2,
        None,
    )
    .unwrap();
    assert_eq!(outcome1.source_proposal_decision(), Some(raw1.as_str()));
    let events = EventLog::open(fixture.config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    let selector1 = proposal_selector_for_loop(&events, "loop-propose", &private1, auth1);
    let state = StateStore::rebuild(&events).unwrap();
    let task = state.task_run("task-propose").unwrap();
    assert_eq!(task.status, TaskRunStatus::Running);
    assert_eq!(task.attempts.len(), 1);
    assert_eq!(task.attempts[0].status, AttemptStatus::WaitingHuman);
    assert_eq!(task.budget.max_attempts, 6);
    assert_eq!(task.budget.max_steps, 8);
    assert_eq!(task.budget.max_model_calls, 6);
    assert_eq!(task.budget.max_tool_calls, 10);
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type == "task_run_started")
            .count(),
        1
    );

    let versions_before1 = SOURCES
        .iter()
        .map(|&(path, contents)| (path.to_owned(), digest(contents)))
        .collect::<BTreeMap<_, _>>();
    let review1 = steerbox::loop_controller::source_patch::review_scoped_in_task(
        fixture.config.config_path().as_path(),
        "task-propose",
        &selector1.attempt_id,
        root,
        &versions_before1,
        selector1.clone(),
        raw1.as_bytes(),
    )
    .unwrap();
    assert_eq!(review1["attempt_id"], "task-propose:attempt:2");
    assert_eq!(review1["loop_run_id"], "task-propose-source-apply-2");
    let approval1 = review1["approval_sha256"].as_str().unwrap().to_owned();
    let receipt1 = steerbox::loop_controller::source_patch::apply_scoped_in_task(
        fixture.config.config_path().as_path(),
        "task-propose",
        &selector1.attempt_id,
        root,
        &versions_before1,
        selector1.clone(),
        &approval1,
        raw1.as_bytes(),
    )
    .unwrap();
    assert_eq!(receipt1["attempt_id"], "task-propose:attempt:2");
    assert_eq!(receipt1["loop_run_id"], "task-propose-source-apply-2");
    assert_eq!(receipt1["approval_sha256"], approval1);
    assert_eq!(fs::read(root.join(TARGET)).unwrap(), CANDIDATE.as_bytes());

    // Preflight exposes the explicit feedback continuation mode and binds it
    // into a distinct authorization digest.
    let apply_result_path = fixture.project.path().join("cycle1-apply.json");
    fs::write(&apply_result_path, serde_json::to_vec(&receipt1).unwrap()).unwrap();
    let feedback_preflight_config = fixture.project.path().join("cycle-feedback-config.json");
    fs::write(
        &feedback_preflight_config,
        json!({
            "schema_version":1, "project_ref":fixture.config.project_ref,
            "data_root":fixture.config.data_root,
            "reported_token_limit":100,
            "model_profiles":[{
                "model_id":"fixture-model", "provider":"openai-compatible",
                "endpoint_protocol":OPENAI_COMPATIBLE_CHAT_PROTOCOL,
                "endpoint":"https://fixture.example.test/v1",
                "auth_ref":"env:SYNTHETIC_FEEDBACK_TOKEN",
                "capabilities":["text"]
            }]
        })
        .to_string(),
    )
    .unwrap();
    let preflight = |extra: &[&str]| -> Value {
        let output = Command::new(env!("CARGO_BIN_EXE_steerbox"))
            .env_clear()
            .current_dir(fixture.project.path())
            .args(["loop", "preflight-source-feedback"])
            .arg(&feedback_preflight_config)
            .arg("task-propose")
            .arg(&apply_result_path)
            .args([
                "fixture-model",
                "Assess the verified source change and complete feedback.",
                "Caller observation: metadata only",
            ])
            .arg("--workspace")
            .arg(root)
            .args([
                "--share-source-with",
                "openai-compatible",
                "--credential-source",
                "env",
            ])
            .args(extra)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_no_body(&output.stdout);
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let preflight_project_before = snapshot(fixture.project.path());
    let preflight_workspace_before = snapshot(root);
    let default_preflight = preflight(&[]);
    assert_eq!(default_preflight["continue_task"], false);
    let continued_preflight = preflight(&["--continue-task", "once"]);
    assert_eq!(continued_preflight["continue_task"], true);
    assert_ne!(
        default_preflight["authorization_sha256"],
        continued_preflight["authorization_sha256"]
    );
    assert_eq!(snapshot(fixture.project.path()), preflight_project_before);
    assert_eq!(snapshot(root), preflight_workspace_before);

    let target1 = run_feedback_cycle_with_continue(&fixture, &receipt1, true);
    assert_eq!(target1.apply_attempt_id, "task-propose:attempt:2");
    assert_eq!(target1.feedback_attempt_id, "task-propose:attempt:3");
    assert_eq!(target1.feedback_loop_id, "task-propose-source-feedback-3");
    let events = EventLog::open(fixture.config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    let state = StateStore::rebuild(&events).unwrap();
    let task = state.task_run("task-propose").unwrap();
    assert_eq!(task.status, TaskRunStatus::Running);
    assert_eq!(
        task.current_attempt_id.as_deref(),
        Some("task-propose:attempt:3")
    );
    assert_eq!(task.attempts.len(), 3);
    assert_eq!(task.attempts[2].status, AttemptStatus::Succeeded);
    assert_eq!(task.attempts[2].verification_status, "not_run");
    assert_eq!(
        task.attempts[2].parent_attempt_id.as_deref(),
        Some("task-propose:attempt:2")
    );
    assert_eq!(
        state
            .loop_run("task-propose-source-feedback-3")
            .unwrap()
            .status,
        LoopStatus::Completed
    );
    assert!(!events
        .iter()
        .any(|event| event.event_type == "task_run_succeeded"));
    assert!(target1.continuation_matches(&state));
    assert!(!target1.completion_matches(&state));
    let versions_after_cycle1 = SOURCES
        .iter()
        .map(|&(path, contents)| {
            let current = if path == TARGET { CANDIDATE } else { contents };
            (path.to_owned(), digest(current))
        })
        .collect::<BTreeMap<_, _>>();
    assert!(
        steerbox::loop_controller::source_patch::verify_source_in_task(
            fixture.config.config_path().as_path(),
            "task-propose",
            root,
            &versions_after_cycle1,
            &receipt1,
            selector1.clone(),
        )
        .is_none()
    );

    let original_feedback_events = fs::read(fixture.config.events_path()).unwrap();
    for mutation in 0..12 {
        let mut mutated = EventLog::open(fixture.config.events_path())
            .unwrap()
            .read_all()
            .unwrap();
        tamper_feedback_events(&mut mutated, mutation);
        write_events(&fixture, &mutated);
        let before_project = snapshot(fixture.project.path());
        let before_workspace = snapshot(root);
        assert!(
            continuation_prepare(
                &fixture,
                "loop-propose-2",
                "task-propose",
                "task-propose:attempt:3"
            )
            .is_err(),
            "continuation accepted feedback mutation {mutation}"
        );
        assert_eq!(snapshot(fixture.project.path()), before_project);
        assert_eq!(snapshot(root), before_workspace);
        fs::write(fixture.config.events_path(), &original_feedback_events).unwrap();
    }

    let raw2 = source_decision_with(CYCLE2_EXPECTED, CYCLE2_REPLACEMENT);
    let (_private_root2, private2) = private_proposal_directory(&fixture);
    let auth2 = "synthetic-source-proposal-authorization-2";
    let proposal_preflight_config = tempfile::tempdir().unwrap();
    let proposal_preflight_config_path = proposal_preflight_config.path().join("config.json");
    fs::write(
        &proposal_preflight_config_path,
        json!({
            "schema_version":1, "project_ref":fixture.config.project_ref,
            "data_root":fixture.config.data_root,
            "reported_token_limit":100,
            "model_profiles":[{
                "model_id":"fixture-model", "provider":"openai-compatible",
                "endpoint_protocol":OPENAI_COMPATIBLE_CHAT_PROTOCOL,
                "endpoint":"https://fixture.example.test/v1",
                "auth_ref":"env:SYNTHETIC_PROPOSAL_TOKEN",
                "capabilities":["text"]
            }]
        })
        .to_string(),
    )
    .unwrap();
    let proposal_preflight = |parent: &str| {
        Command::new(env!("CARGO_BIN_EXE_steerbox"))
            .env_clear()
            .current_dir(fixture.project.path())
            .args(["loop", "preflight-source-proposal"])
            .arg(&proposal_preflight_config_path)
            .arg(&fixture.config.project_ref)
            .args([
                "goal-propose",
                "loop-propose-2",
                "task-propose",
                "fixture-model",
                "Propose a fix for empty input.",
                "Inspect the sum function.",
            ])
            .arg("--workspace")
            .arg(root)
            .args([
                "--max-iterations",
                "2",
                "--share-source-with",
                "openai-compatible",
                "--source",
                TARGET,
            ])
            .arg(digest(CANDIDATE))
            .args(["--source", UNITS])
            .arg(digest(SCALE))
            .arg("--proposal-dir")
            .arg(&private2)
            .args(["--credential-source", "env", "--continue-task", parent])
            .output()
            .unwrap()
    };
    let proposal_preflight_project_before = snapshot(fixture.project.path());
    let proposal_preflight_workspace_before = snapshot(root);
    let continuation_preflight = proposal_preflight("task-propose:attempt:3");
    assert!(
        continuation_preflight.status.success(),
        "{continuation_preflight:?}"
    );
    assert_no_body(&continuation_preflight.stdout);
    let continuation_summary: Value =
        serde_json::from_slice(&continuation_preflight.stdout).unwrap();
    assert_eq!(continuation_summary["status"], "ready");
    assert_eq!(continuation_summary["history_checked"], false);
    assert_eq!(continuation_summary["continuation_history_checked"], true);
    assert_eq!(
        continuation_summary["task_continuation"]["root_task_run_id"],
        "task-propose"
    );
    assert_eq!(
        continuation_summary["task_continuation"]["parent_attempt_id"],
        "task-propose:attempt:3"
    );
    assert_eq!(
        continuation_summary["task_continuation"]["proposal_attempt_id"],
        "task-propose:attempt:4"
    );
    assert_eq!(
        continuation_summary["task_continuation"]["loop_run_id"],
        "loop-propose-2"
    );
    assert_eq!(
        continuation_summary["task_continuation"]["budget"]["max_attempts"],
        6
    );
    assert_eq!(
        continuation_summary["workspace_ref"],
        continuation_summary["task_continuation"]["workspace_ref"]
    );
    assert_eq!(
        snapshot(fixture.project.path()),
        proposal_preflight_project_before
    );
    assert_eq!(snapshot(root), proposal_preflight_workspace_before);
    let wrong_parent_preflight = proposal_preflight("task-propose:attempt:2");
    assert_eq!(wrong_parent_preflight.status.code(), Some(1));
    assert!(wrong_parent_preflight.stdout.is_empty());
    assert_eq!(
        snapshot(fixture.project.path()),
        proposal_preflight_project_before
    );
    assert_eq!(snapshot(root), proposal_preflight_workspace_before);
    let outcome2 = run_source_proposal_cycle(
        &fixture,
        OPENAI_COMPATIBLE_CHAT_PROTOCOL,
        &raw2,
        CANDIDATE,
        "0_i64",
        "i64::from(0)",
        Some((&private2, auth2)),
        "loop-propose-2",
        0,
        Some("task-propose:attempt:3"),
    )
    .unwrap();
    assert_eq!(outcome2.source_proposal_decision(), Some(raw2.as_str()));
    let events = EventLog::open(fixture.config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    let selector2 = proposal_selector_for_loop(&events, "loop-propose-2", &private2, auth2);
    let state = StateStore::rebuild(&events).unwrap();
    let task = state.task_run("task-propose").unwrap();
    assert_eq!(task.status, TaskRunStatus::Running);
    assert_eq!(
        task.current_attempt_id.as_deref(),
        Some("task-propose:attempt:4")
    );
    assert_eq!(task.attempts.len(), 4);
    assert_eq!(task.attempts[3].status, AttemptStatus::WaitingHuman);
    assert_eq!(task.attempts[3].verification_status, "not_run");
    assert_eq!(
        task.attempts[3].parent_attempt_id.as_deref(),
        Some("task-propose:attempt:3")
    );
    assert_eq!(
        state
            .loop_run("task-propose-source-feedback-3")
            .unwrap()
            .status,
        LoopStatus::Completed
    );
    assert_eq!(
        state.loop_run("loop-propose-2").unwrap().status,
        LoopStatus::Completed
    );
    assert_eq!(
        state
            .loops()
            .filter(|loop_state| loop_state.task_run_id == "task-propose")
            .count(),
        4
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type == "task_run_started")
            .count(),
        1
    );
    assert!(!events
        .iter()
        .any(|event| event.event_type == "task_run_succeeded"));

    let cycle2 = cycle2_candidate();
    let versions_before2 = SOURCES
        .iter()
        .map(|&(path, contents)| {
            let current = if path == TARGET { CANDIDATE } else { contents };
            (path.to_owned(), digest(current))
        })
        .collect::<BTreeMap<_, _>>();
    let review2 = steerbox::loop_controller::source_patch::review_scoped_in_task(
        fixture.config.config_path().as_path(),
        "task-propose",
        &selector2.attempt_id,
        root,
        &versions_before2,
        selector2.clone(),
        raw2.as_bytes(),
    )
    .unwrap();
    assert_eq!(review2["attempt_id"], "task-propose:attempt:5");
    assert_eq!(review2["loop_run_id"], "task-propose-source-apply-5");
    assert_eq!(
        review2["approval_request_id"],
        "task-propose-source-apply-5:step-1:edit_source:approval"
    );
    let approval2 = review2["approval_sha256"].as_str().unwrap().to_owned();
    let before_reuse_workspace = snapshot(root);
    let before_reuse_events = snapshot(fixture.project.path());
    assert!(
        steerbox::loop_controller::source_patch::apply_scoped_in_task(
            fixture.config.config_path().as_path(),
            "task-propose",
            &selector2.attempt_id,
            root,
            &versions_before2,
            selector2.clone(),
            &approval1,
            raw2.as_bytes(),
        )
        .is_err()
    );
    assert_eq!(snapshot(root), before_reuse_workspace);
    assert_eq!(snapshot(fixture.project.path()), before_reuse_events);
    assert_eq!(
        ApprovalStore::inspect(fixture.config.approvals_path())
            .unwrap()
            .len(),
        1
    );
    let receipt2 = steerbox::loop_controller::source_patch::apply_scoped_in_task(
        fixture.config.config_path().as_path(),
        "task-propose",
        &selector2.attempt_id,
        root,
        &versions_before2,
        selector2.clone(),
        &approval2,
        raw2.as_bytes(),
    )
    .unwrap();
    assert_eq!(receipt2["attempt_id"], "task-propose:attempt:5");
    assert_eq!(receipt2["loop_run_id"], "task-propose-source-apply-5");
    assert_eq!(receipt2["approval_sha256"], approval2);
    assert_eq!(fs::read(root.join(TARGET)).unwrap(), cycle2.as_bytes());
    let approvals = ApprovalStore::inspect(fixture.config.approvals_path()).unwrap();
    assert_eq!(approvals.len(), 2);
    assert!(approvals
        .iter()
        .all(|record| record.status == ApprovalStatus::Consumed));
    assert_ne!(
        approvals[0].request.session_id,
        approvals[1].request.session_id
    );
    assert_eq!(
        approvals[0].request.session_id,
        "task-propose-source-apply-2"
    );
    assert_eq!(
        approvals[1].request.session_id,
        "task-propose-source-apply-5"
    );

    assert!(feedback_continuation_prepare(&fixture, &receipt2).is_err());
    let feedback2_config = RuntimeConfig::from_json_str(
        &json!({
            "schema_version":1, "project_ref":fixture.config.project_ref,
            "data_root":fixture.config.data_root,
            "reported_token_limit":100,
            "model_profiles":[{
                "model_id":"fixture-model", "provider":"openai-compatible",
                "endpoint_protocol":OPENAI_COMPATIBLE_CHAT_PROTOCOL,
                "endpoint":"https://fixture.example.test/v1",
                "auth_ref":"secret-ref:synthetic-feedback",
                "capabilities":["text"]
            }]
        })
        .to_string(),
    )
    .unwrap();
    let feedback2 = SourceFeedback::from_result(&receipt2).unwrap();
    let original_cycle2_events = fs::read(fixture.config.events_path()).unwrap();
    for mutation in 0..12 {
        let mut mutated = EventLog::open(fixture.config.events_path())
            .unwrap()
            .read_all()
            .unwrap();
        match mutation {
            0 => {
                mutated
                    .iter_mut()
                    .find(|event| {
                        event.event_type == "attempt_started"
                            && event.attempt_id.as_deref() == Some("task-propose:attempt:4")
                    })
                    .unwrap()
                    .payload["parent_attempt_id"] = json!("task-propose:attempt:2");
            }
            1 => {
                for event in &mut mutated {
                    if event.attempt_id.as_deref() == Some("task-propose:attempt:4") {
                        event.attempt_id = Some("task-propose:attempt:9".into());
                    }
                }
            }
            2 => {
                mutated
                    .iter_mut()
                    .find(|event| {
                        event.event_type == "attempt_started"
                            && event.attempt_id.as_deref() == Some("task-propose:attempt:2")
                    })
                    .unwrap()
                    .payload["parent_attempt_id"] = json!("loop-propose:attempt:9");
            }
            3 => tamper_feedback_events(&mut mutated, 0),
            _ => tamper_feedback_events(&mut mutated, mutation),
        }
        write_events(&fixture, &mutated);
        let before_project = snapshot(fixture.project.path());
        let before_workspace = snapshot(root);
        assert!(
            steerbox::provider_runner::source_feedback_target(
                &feedback2_config,
                root,
                "task-propose",
                &feedback2,
            )
            .is_err(),
            "feedback target accepted lineage mutation {mutation}"
        );
        assert_eq!(snapshot(fixture.project.path()), before_project);
        assert_eq!(snapshot(root), before_workspace);
        fs::write(fixture.config.events_path(), &original_cycle2_events).unwrap();
    }
    let target2 = run_feedback_cycle_with_continue(&fixture, &receipt2, false);
    assert_eq!(target2.apply_attempt_id, "task-propose:attempt:5");
    assert_eq!(target2.feedback_attempt_id, "task-propose:attempt:6");
    assert_eq!(target2.feedback_loop_id, "task-propose-source-feedback-6");
    let events = EventLog::open(fixture.config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    let state = StateStore::rebuild(&events).unwrap();
    let task = state.task_run("task-propose").unwrap();
    assert_eq!(task.status, TaskRunStatus::Succeeded);
    assert_eq!(
        task.current_attempt_id.as_deref(),
        Some("task-propose:attempt:6")
    );
    assert_eq!(task.attempts.len(), 6);
    assert_eq!(task.attempts[5].status, AttemptStatus::Succeeded);
    assert_eq!(task.attempts[5].verification_status, "not_run");
    assert_eq!(
        task.attempts[5].parent_attempt_id.as_deref(),
        Some("task-propose:attempt:5")
    );
    assert_eq!(
        state
            .loop_run("task-propose-source-feedback-6")
            .unwrap()
            .status,
        LoopStatus::Completed
    );
    assert_eq!(
        state
            .loops()
            .filter(|loop_state| loop_state.task_run_id == "task-propose")
            .count(),
        6
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type == "task_run_started")
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type == "task_run_succeeded")
            .count(),
        1
    );
    let terminal = events
        .iter()
        .find(|event| event.event_type == "task_run_succeeded")
        .unwrap();
    assert_eq!(
        terminal.attempt_id.as_deref(),
        Some("task-propose:attempt:6")
    );
    assert_eq!(task.budget.attempts_used, 6);
    assert!(task.budget.steps_used <= task.budget.max_steps);
    assert!(task.budget.model_calls_used <= task.budget.max_model_calls);
    assert!(task.budget.tool_calls_used <= task.budget.max_tool_calls);
    let verification2 = events
        .iter()
        .find(|event| {
            event.event_type == "source_bytes_verified"
                && event.loop_run_id.as_deref() == Some("task-propose-source-apply-5")
        })
        .unwrap();
    assert!(task
        .evidence_refs
        .iter()
        .any(|reference| reference == &verification2.event_id));
    assert!(target2.completion_matches(&state));
    assert!(!target2.continuation_matches(&state));
    let current_versions2 = SOURCES
        .iter()
        .map(|&(path, contents)| {
            let current = if path == TARGET {
                cycle2.as_str()
            } else {
                contents
            };
            (path.to_owned(), digest(current))
        })
        .collect::<BTreeMap<_, _>>();
    assert!(
        steerbox::loop_controller::source_patch::verify_source_in_task(
            fixture.config.config_path().as_path(),
            "task-propose",
            root,
            &current_versions2,
            &receipt2,
            selector2.clone(),
        )
        .is_none()
    );
}

#[test]
fn source_continuation_rejects_wrong_parent_root_loop_and_budget() {
    let (fixture, _) = held_feedback_fixture(2, true);
    let events = EventLog::open(fixture.config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    let state = StateStore::rebuild(&events).unwrap();
    let task = state.task_run("task-propose").unwrap();
    assert_eq!(task.status, TaskRunStatus::Running);
    assert_eq!(task.attempts.len(), 3);
    assert_eq!(task.budget.max_attempts, 6);
    assert!(continuation_prepare(
        &fixture,
        "loop-propose-2",
        "task-propose",
        "task-propose:attempt:2"
    )
    .is_err());
    assert!(continuation_prepare(
        &fixture,
        "loop-propose-2",
        "other-task",
        "task-propose:attempt:3"
    )
    .is_err());
    assert!(continuation_prepare(
        &fixture,
        "loop-propose",
        "task-propose",
        "task-propose:attempt:3"
    )
    .is_err());
    assert!(continuation_prepare(
        &fixture,
        "loop-propose-2",
        "task-propose",
        "task-propose:attempt:3"
    )
    .is_ok());
    assert!(
        continuation_prepare(&fixture, "step-1", "task-propose", "task-propose:attempt:3").is_err()
    );
    assert!(
        continuation_prepare(&fixture, "step-4", "task-propose", "task-propose:attempt:3").is_err()
    );

    let (fixture_no_continue, _) = held_feedback_fixture(2, false);
    let events = EventLog::open(fixture_no_continue.config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    let state = StateStore::rebuild(&events).unwrap();
    assert_eq!(
        state.task_run("task-propose").unwrap().status,
        TaskRunStatus::Succeeded
    );
    assert!(continuation_prepare(
        &fixture_no_continue,
        "loop-propose-2",
        "task-propose",
        "task-propose:attempt:3"
    )
    .is_err());
}

#[test]
fn feedback_continue_requires_two_cycle_root_and_reserved_remaining_budget() {
    let (fixture, receipt) = applied_cycle_fixture(1);
    let events = EventLog::open(fixture.config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    let state = StateStore::rebuild(&events).unwrap();
    let task = state.task_run("task-propose").unwrap();
    assert_eq!(task.status, TaskRunStatus::Running);
    assert_eq!(task.attempts.len(), 2);
    assert_eq!(task.budget.max_attempts, 3);
    let before_project = snapshot(fixture.project.path());
    let before_workspace = snapshot(fixture.workspace.path());
    assert!(feedback_continuation_prepare(&fixture, &receipt).is_err());
    assert_eq!(snapshot(fixture.project.path()), before_project);
    assert_eq!(snapshot(fixture.workspace.path()), before_workspace);

    let (valid_fixture, valid_receipt) = applied_cycle_fixture(2);
    assert!(feedback_continuation_prepare(&valid_fixture, &valid_receipt).is_ok());

    for (field, value) in [
        ("max_steps", json!(4)),
        ("max_model_calls", json!(4)),
        ("max_tool_calls", json!(2)),
    ] {
        let (fixture, receipt) = applied_cycle_fixture(2);
        let mut events = EventLog::open(fixture.config.events_path())
            .unwrap()
            .read_all()
            .unwrap();
        let started = events
            .iter_mut()
            .find(|event| event.event_type == "task_run_started")
            .unwrap();
        started.payload["budget"][field] = value;
        write_events(&fixture, &events);
        let before_project = snapshot(fixture.project.path());
        let before_workspace = snapshot(fixture.workspace.path());
        assert!(
            feedback_continuation_prepare(&fixture, &receipt).is_err(),
            "accepted insufficient {field}"
        );
        assert_eq!(snapshot(fixture.project.path()), before_project);
        assert_eq!(snapshot(fixture.workspace.path()), before_workspace);
    }

    let (fixture, receipt) = applied_cycle_fixture(2);
    let prepared = feedback_continuation_prepare(&fixture, &receipt).unwrap();
    let mut events = EventLog::open(fixture.config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    events
        .iter_mut()
        .find(|event| event.event_type == "task_run_started")
        .unwrap()
        .payload["budget"]["max_steps"] = json!(4);
    write_events(&fixture, &events);
    struct MustNotRun;
    impl ProviderTransport for MustNotRun {
        fn send(
            &self,
            _: &str,
            _: Option<&str>,
            _: &str,
            _: Duration,
            _: bool,
        ) -> Result<TransportResponse, TransportError> {
            panic!("insufficient continuation budget reached provider");
        }
    }
    let before_project = snapshot(fixture.project.path());
    let before_workspace = snapshot(fixture.workspace.path());
    assert!(prepared
        .run_with_transport(
            MustNotRun,
            EventLog::open(fixture.config.events_path()).unwrap(),
            ModelCallStore::open(fixture.config.model_calls_path()).unwrap(),
            StreamReporter::new(Vec::new()),
        )
        .is_err());
    assert_eq!(snapshot(fixture.project.path()), before_project);
    assert_eq!(snapshot(fixture.workspace.path()), before_workspace);
}

#[test]
fn two_cycle_verifier_verifies_complete_chain_and_cli() {
    let (
        fixture,
        receipt1,
        selector1,
        _private_root1,
        receipt2,
        selector2,
        _private_root2,
        versions,
    ) = completed_two_cycle_fixture();
    let root = fixture.workspace.path();
    let before_project = snapshot(fixture.project.path());
    let before_workspace = snapshot(root);
    let result = steerbox::loop_controller::source_patch::verify_source_in_task_cycles(
        fixture.config.config_path().as_path(),
        "task-propose",
        root,
        &versions,
        &[receipt1.clone(), receipt2.clone()],
        &[selector1.clone(), selector2.clone()],
    )
    .unwrap();
    assert_eq!(result["status"], "verified");
    assert_eq!(result["bytes_verified"], true);
    assert_eq!(result["tests_run"], false);
    assert_eq!(result["root_task_status"], "succeeded");
    assert_eq!(result["cycles_verified"], 2);
    assert_eq!(result["cycles"].as_array().unwrap().len(), 2);
    assert_eq!(result["cycle1"]["proposal_loop_run_id"], "loop-propose");
    assert_eq!(
        result["cycle1"]["proposal_attempt_id"],
        "loop-propose:attempt:1"
    );
    assert_eq!(
        result["cycle1"]["apply_loop_run_id"],
        "task-propose-source-apply-2"
    );
    assert_eq!(
        result["cycle1"]["apply_attempt_id"],
        "task-propose:attempt:2"
    );
    assert_eq!(
        result["cycle1"]["feedback_attempt_id"],
        "task-propose:attempt:3"
    );
    assert_eq!(
        result["cycle1"]["feedback_loop_run_id"],
        "task-propose-source-feedback-3"
    );
    assert_eq!(result["cycle2"]["proposal_loop_run_id"], "loop-propose-2");
    assert_eq!(
        result["cycle2"]["proposal_attempt_id"],
        "task-propose:attempt:4"
    );
    assert_eq!(
        result["cycle2"]["apply_loop_run_id"],
        "task-propose-source-apply-5"
    );
    assert_eq!(
        result["cycle2"]["apply_attempt_id"],
        "task-propose:attempt:5"
    );
    assert_eq!(
        result["cycle2"]["feedback_attempt_id"],
        "task-propose:attempt:6"
    );
    assert_eq!(
        result["cycle2"]["feedback_loop_run_id"],
        "task-propose-source-feedback-6"
    );
    assert_eq!(
        result["final_feedback_attempt_id"],
        "task-propose:attempt:6"
    );
    assert_eq!(
        result["final_feedback_loop_run_id"],
        "task-propose-source-feedback-6"
    );
    assert_eq!(
        result["cycle1"]["approval_sha256"],
        receipt1["approval_sha256"]
    );
    assert_eq!(
        result["cycle2"]["approval_sha256"],
        receipt2["approval_sha256"]
    );
    assert_eq!(
        result["cycle1"]["verification_event_id"],
        receipt1["verification_event_id"]
    );
    assert_eq!(
        result["cycle2"]["verification_event_id"],
        receipt2["verification_event_id"]
    );
    assert_eq!(snapshot(fixture.project.path()), before_project);
    assert_eq!(snapshot(root), before_workspace);

    let evidence = tempfile::tempdir().unwrap();
    let cycle1_path = evidence.path().join("cycle1.json");
    let cycle2_path = evidence.path().join("cycle2.json");
    fs::write(&cycle1_path, serde_json::to_vec(&receipt1).unwrap()).unwrap();
    fs::write(&cycle2_path, serde_json::to_vec(&receipt2).unwrap()).unwrap();
    let before_cli_project = snapshot(fixture.project.path());
    let before_cli_workspace = snapshot(root);
    let output = Command::new(env!("CARGO_BIN_EXE_steerbox"))
        .env_clear()
        .current_dir(fixture.project.path())
        .args(["dev", "verify-source-in-task-cycles"])
        .arg(fixture.config.config_path())
        .arg("task-propose")
        .arg(root.canonicalize().unwrap())
        .arg("--source")
        .arg(TARGET)
        .arg(digest(&cycle2_candidate()))
        .arg("--source")
        .arg(UNITS)
        .arg(digest(SCALE))
        .arg("--apply-result")
        .arg(&cycle1_path)
        .args(["--proposal-source", "loop-propose", "task-propose"])
        .arg(&selector1.attempt_id)
        .arg(&selector1.directory)
        .arg(&selector1.authorization)
        .arg("--apply-result")
        .arg(&cycle2_path)
        .args(["--proposal-source", "loop-propose-2", "task-propose"])
        .arg(&selector2.attempt_id)
        .arg(&selector2.directory)
        .arg(&selector2.authorization)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_no_body(&output.stdout);
    let cli_result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(cli_result["status"], "verified");
    assert_eq!(cli_result["cycles_verified"], 2);
    assert_eq!(
        cli_result["cycle1"]["approval_sha256"],
        receipt1["approval_sha256"]
    );
    assert_eq!(
        cli_result["cycle2"]["approval_sha256"],
        receipt2["approval_sha256"]
    );
    assert_eq!(
        cli_result["cycle2"]["verification_event_id"],
        receipt2["verification_event_id"]
    );
    assert_eq!(snapshot(fixture.project.path()), before_cli_project);
    assert_eq!(snapshot(root), before_cli_workspace);
}

#[test]
fn two_cycle_verifier_handles_different_target_paths() {
    let (fixture, receipt1, selector1, _private1, receipt2, selector2, _private2, versions) =
        completed_two_cycle_fixture_with_target(true);
    let verify = |receipts: &[Value], selectors: &[ProposalSourceSelector]| {
        steerbox::loop_controller::source_patch::verify_source_in_task_cycles(
            fixture.config.config_path().as_path(),
            "task-propose",
            fixture.workspace.path(),
            &versions,
            receipts,
            selectors,
        )
    };
    let receipts = [receipt1, receipt2];
    let selectors = [selector1, selector2];
    assert!(verify(&receipts, &selectors).is_some());
    for index in 0..2 {
        let mut bad = receipts.clone();
        bad[index]["after_sha256"] = json!(digest("forged"));
        assert!(verify(&bad, &selectors).is_none());
        let mut bad_selectors = selectors.clone();
        bad_selectors[index].authorization = "forged".into();
        assert!(verify(&receipts, &bad_selectors).is_none());
    }
    for path in [TARGET, UNITS] {
        let file = fixture.workspace.path().join(path);
        let original = fs::read(&file).unwrap();
        fs::write(&file, b"changed").unwrap();
        assert!(verify(&receipts, &selectors).is_none());
        fs::write(&file, original).unwrap();
    }
}

#[test]
fn two_cycle_verifier_rejects_tampering_without_writing() {
    let (
        fixture,
        receipt1,
        selector1,
        _private_root1,
        receipt2,
        selector2,
        _private_root2,
        versions,
    ) = completed_two_cycle_fixture();
    let root = fixture.workspace.path();
    let baseline_project = snapshot(fixture.project.path());
    let baseline_workspace = snapshot(root);
    let verify = |receipts: &[Value],
                  selectors: &[ProposalSourceSelector],
                  versions: &BTreeMap<String, String>| {
        let before_project = snapshot(fixture.project.path());
        let before_workspace = snapshot(root);
        let result = steerbox::loop_controller::source_patch::verify_source_in_task_cycles(
            fixture.config.config_path().as_path(),
            "task-propose",
            root,
            versions,
            receipts,
            selectors,
        );
        assert!(result.is_none());
        assert_eq!(snapshot(fixture.project.path()), before_project);
        assert_eq!(snapshot(root), before_workspace);
    };

    verify(
        &[receipt2.clone(), receipt1.clone()],
        &[selector1.clone(), selector2.clone()],
        &versions,
    );
    verify(
        &[receipt1.clone(), receipt2.clone()],
        &[selector2.clone(), selector1.clone()],
        &versions,
    );
    verify(
        std::slice::from_ref(&receipt1),
        std::slice::from_ref(&selector1),
        &versions,
    );
    verify(
        &[receipt1.clone(), receipt2.clone(), receipt2.clone()],
        &[selector1.clone(), selector2.clone()],
        &versions,
    );
    let mut bad = receipt1.clone();
    bad["status"] = json!("proposed");
    verify(
        &[bad, receipt2.clone()],
        &[selector1.clone(), selector2.clone()],
        &versions,
    );
    let mut bad = receipt1.clone();
    bad["approval_sha256"] =
        json!("sha256:0000000000000000000000000000000000000000000000000000000000000000");
    verify(
        &[bad, receipt2.clone()],
        &[selector1.clone(), selector2.clone()],
        &versions,
    );
    let mut bad = receipt2.clone();
    bad["after_sha256"] =
        json!("sha256:0000000000000000000000000000000000000000000000000000000000000000");
    verify(
        &[receipt1.clone(), bad],
        &[selector1.clone(), selector2.clone()],
        &versions,
    );
    let mut bad = receipt2.clone();
    bad["verification_event_id"] = json!("other-verification");
    verify(
        &[receipt1.clone(), bad],
        &[selector1.clone(), selector2.clone()],
        &versions,
    );
    let mut bad_selector = selector1.clone();
    bad_selector.authorization = "wrong-authorization".into();
    verify(
        &[receipt1.clone(), receipt2.clone()],
        &[bad_selector, selector2.clone()],
        &versions,
    );
    let mut bad_selector = selector2.clone();
    bad_selector.loop_run_id = "loop-propose".into();
    verify(
        &[receipt1.clone(), receipt2.clone()],
        &[selector1.clone(), bad_selector],
        &versions,
    );
    let mut bad_versions = versions.clone();
    bad_versions.insert(TARGET.into(), digest(SOURCE));
    verify(
        &[receipt1.clone(), receipt2.clone()],
        &[selector1.clone(), selector2.clone()],
        &bad_versions,
    );
    let mut bad_versions = versions.clone();
    bad_versions.remove(UNITS);
    verify(
        &[receipt1.clone(), receipt2.clone()],
        &[selector1.clone(), selector2.clone()],
        &bad_versions,
    );

    let original_target = fs::read(root.join(TARGET)).unwrap();
    fs::write(root.join(TARGET), SOURCE).unwrap();
    verify(
        &[receipt1.clone(), receipt2.clone()],
        &[selector1.clone(), selector2.clone()],
        &versions,
    );
    fs::write(root.join(TARGET), original_target).unwrap();

    let original_events = fs::read(fixture.config.events_path()).unwrap();
    for loop_id in ["loop-propose", "loop-propose-2"] {
        let mut mutated = EventLog::open(fixture.config.events_path())
            .unwrap()
            .read_all()
            .unwrap();
        let index = mutated
            .iter()
            .position(|event| {
                event.loop_run_id.as_deref() == Some(loop_id)
                    && event.event_type == "strategy_selected"
            })
            .unwrap();
        let mut duplicate = mutated[index].clone();
        duplicate.event_id.push_str("-duplicate");
        mutated.insert(index + 1, duplicate);
        for (index, event) in mutated.iter_mut().enumerate() {
            event.sequence_no = Some((index + 1) as u64);
        }
        write_events(&fixture, &mutated);
        verify(
            &[receipt1.clone(), receipt2.clone()],
            &[selector1.clone(), selector2.clone()],
            &versions,
        );
        fs::write(fixture.config.events_path(), &original_events).unwrap();
    }
    for mutation in 0..3 {
        let mut mutated = EventLog::open(fixture.config.events_path())
            .unwrap()
            .read_all()
            .unwrap();
        let start = mutated
            .iter_mut()
            .find(|event| {
                event.loop_run_id.as_deref() == Some("loop-propose-2")
                    && event.event_type == "loop_started"
            })
            .unwrap();
        match mutation {
            0 => {
                start.payload["source_proposal"]
                    .as_object_mut()
                    .unwrap()
                    .remove("budget");
            }
            1 => start.payload["source_proposal"]["budget"]["max_attempts"] = json!(999),
            _ => start.payload["source_proposal"]["budget"]["attempts_used"] = json!(0),
        }
        write_events(&fixture, &mutated);
        verify(
            &[receipt1.clone(), receipt2.clone()],
            &[selector1.clone(), selector2.clone()],
            &versions,
        );
        fs::write(fixture.config.events_path(), &original_events).unwrap();
    }
    for mutation in 0..12 {
        let mut mutated = EventLog::open(fixture.config.events_path())
            .unwrap()
            .read_all()
            .unwrap();
        tamper_feedback_events(&mut mutated, mutation);
        write_events(&fixture, &mutated);
        let before_project = snapshot(fixture.project.path());
        let before_workspace = snapshot(root);
        assert!(
            steerbox::loop_controller::source_patch::verify_source_in_task_cycles(
                fixture.config.config_path().as_path(),
                "task-propose",
                root,
                &versions,
                &[receipt1.clone(), receipt2.clone()],
                &[selector1.clone(), selector2.clone()],
            )
            .is_none(),
            "accepted cycle1 event mutation {mutation}"
        );
        assert_eq!(snapshot(fixture.project.path()), before_project);
        assert_eq!(snapshot(root), before_workspace);
        fs::write(fixture.config.events_path(), &original_events).unwrap();
    }
    for mutation in 0..14 {
        let mut mutated = EventLog::open(fixture.config.events_path())
            .unwrap()
            .read_all()
            .unwrap();
        tamper_cycle2_feedback_events(&mut mutated, mutation);
        write_events(&fixture, &mutated);
        let before_project = snapshot(fixture.project.path());
        let before_workspace = snapshot(root);
        assert!(
            steerbox::loop_controller::source_patch::verify_source_in_task_cycles(
                fixture.config.config_path().as_path(),
                "task-propose",
                root,
                &versions,
                &[receipt1.clone(), receipt2.clone()],
                &[selector1.clone(), selector2.clone()],
            )
            .is_none(),
            "accepted cycle2 event mutation {mutation}"
        );
        assert_eq!(snapshot(fixture.project.path()), before_project);
        assert_eq!(snapshot(root), before_workspace);
        fs::write(fixture.config.events_path(), &original_events).unwrap();
    }

    for mutation in 0..30 {
        let mut mutated = EventLog::open(fixture.config.events_path())
            .unwrap()
            .read_all()
            .unwrap();
        tamper_cycle_phase_events(&mut mutated, mutation);
        write_events(&fixture, &mutated);
        let before_project = snapshot(fixture.project.path());
        let before_workspace = snapshot(root);
        assert!(
            steerbox::loop_controller::source_patch::verify_source_in_task_cycles(
                fixture.config.config_path().as_path(),
                "task-propose",
                root,
                &versions,
                &[receipt1.clone(), receipt2.clone()],
                &[selector1.clone(), selector2.clone()],
            )
            .is_none(),
            "accepted phase event mutation {mutation}"
        );
        assert_eq!(snapshot(fixture.project.path()), before_project);
        assert_eq!(snapshot(root), before_workspace);
        fs::write(fixture.config.events_path(), &original_events).unwrap();
    }

    for (feedback_loop, feedback_attempt) in [
        ("task-propose-source-feedback-3", "task-propose:attempt:3"),
        ("task-propose-source-feedback-6", "task-propose:attempt:6"),
    ] {
        for mutation in 0..8 {
            let mut mutated = EventLog::open(fixture.config.events_path())
                .unwrap()
                .read_all()
                .unwrap();
            tamper_feedback_allowlist(&mut mutated, feedback_loop, feedback_attempt, mutation);
            write_events(&fixture, &mutated);
            let before_project = snapshot(fixture.project.path());
            let before_workspace = snapshot(root);
            assert!(
                steerbox::loop_controller::source_patch::verify_source_in_task_cycles(
                    fixture.config.config_path().as_path(),
                    "task-propose",
                    root,
                    &versions,
                    &[receipt1.clone(), receipt2.clone()],
                    &[selector1.clone(), selector2.clone()],
                )
                .is_none(),
                "accepted feedback allowlist mutation {feedback_loop} {mutation}"
            );
            assert_eq!(snapshot(fixture.project.path()), before_project);
            assert_eq!(snapshot(root), before_workspace);
            fs::write(fixture.config.events_path(), &original_events).unwrap();
        }
    }

    let original_approvals = fs::read(fixture.config.approvals_path()).unwrap();
    let approval_lines: Vec<Value> = original_approvals
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_slice(line).unwrap())
        .collect();
    let mut request_ids = Vec::new();
    for line in &approval_lines {
        let id = line["request"]["request_id"].as_str().unwrap().to_owned();
        if !request_ids.contains(&id) {
            request_ids.push(id);
        }
    }
    assert_eq!(request_ids.len(), 2);
    let second_request_id = request_ids[1].clone();
    for mutation in 0..4 {
        let mut lines = approval_lines.clone();
        match mutation {
            0 => {
                for line in &mut lines {
                    if line["request"]["request_id"].as_str() == Some(second_request_id.as_str()) {
                        line["request"]["capability"] = json!("source-edit:wrong");
                    }
                }
            }
            1 => {
                for line in &mut lines {
                    if line["request"]["request_id"].as_str() == Some(second_request_id.as_str()) {
                        line["status"] = json!("approved");
                    }
                }
            }
            2 => {
                for line in &mut lines {
                    if line["request"]["request_id"].as_str() == Some(second_request_id.as_str()) {
                        line["request"]["request_id"] = json!("other-request");
                    }
                }
            }
            _ => lines.retain(|line| {
                line["request"]["request_id"].as_str() != Some(second_request_id.as_str())
            }),
        }
        let mut bytes = Vec::new();
        for line in &lines {
            bytes.extend(serde_json::to_vec(line).unwrap());
            bytes.push(b'\n');
        }
        fs::write(fixture.config.approvals_path(), bytes).unwrap();
        let before_project = snapshot(fixture.project.path());
        let before_workspace = snapshot(root);
        assert!(
            steerbox::loop_controller::source_patch::verify_source_in_task_cycles(
                fixture.config.config_path().as_path(),
                "task-propose",
                root,
                &versions,
                &[receipt1.clone(), receipt2.clone()],
                &[selector1.clone(), selector2.clone()],
            )
            .is_none(),
            "accepted approval mutation {mutation}"
        );
        assert_eq!(snapshot(fixture.project.path()), before_project);
        assert_eq!(snapshot(root), before_workspace);
        fs::write(fixture.config.approvals_path(), &original_approvals).unwrap();
    }
    assert_eq!(snapshot(fixture.project.path()), baseline_project);
    assert_eq!(snapshot(root), baseline_workspace);
}
