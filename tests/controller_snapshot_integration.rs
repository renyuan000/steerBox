//! Controller opt-in snapshot integration. Restore is explicit; verification
//! failure is recorded as restore-required and never auto-restored.
use chrono::{Duration, Utc};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use steerbox::approval_contract::{
    ApprovalDecision, ApprovalRecord, ApprovalRequest, ApprovalScope, ApprovalStatus, ApprovalStore,
};
use steerbox::audit_store::{CheckpointStore, RecoveryAction, SideEffectLedger};
use steerbox::domain::{GoalContract, HumanSteeringMode, LoopBudget};
use steerbox::event_log::EventLog;
use steerbox::loop_controller::ReadOnlyLoopController;
use steerbox::model_contracts::{ActionPathScope, ModelActionEnvelope, VerificationContract};
use steerbox::policy_gate::PolicyGate;
use steerbox::recovery_input::{RecoveryInputPaths, RecoverySource, RecoveryVerdict};
use steerbox::stream_reporter::{ProgressEvent, ProgressSink, ProgressStatus, ProgressSubject};
use steerbox::tool_call_store::ToolCallRecordStore;
use steerbox::tool_executor::{ReadOnlyToolExecutor, WorkspaceToolExecutor};
use steerbox::tool_registry::ToolRegistry;
use steerbox::user_command_inbox::{CommandKind, UserCommand, UserCommandInbox};

fn sha256(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}

#[derive(Clone)]
struct RecordingSink(Arc<Mutex<Vec<ProgressEvent>>>);

impl ProgressSink for RecordingSink {
    fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
        self.0.lock().unwrap().push(event);
        Ok(())
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    workspace: PathBuf,
    snapshot_root: PathBuf,
    events: PathBuf,
    checkpoints: PathBuf,
    traces: PathBuf,
    side_effects: PathBuf,
    tool_calls: PathBuf,
    goal: GoalContract,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("README.md"), "before\n").unwrap();
        let snapshot_root = dir.path().join("snapshots");
        let mut goal = GoalContract::new(
            "goal-controller-snapshot",
            "project-controller-snapshot",
            "edit bounded markdown",
            vec![".".into()],
            Vec::new(),
            vec!["verified".into()],
        );
        goal.allowed_tools = vec![
            "edit_markdown".into(),
            "markdown_link_check".into(),
            "restore_workspace_snapshot".into(),
        ];
        goal.human_steering_mode = HumanSteeringMode::HumanInTheLoop;
        Self {
            events: workspace.join("events.jsonl"),
            checkpoints: workspace.join("checkpoints.jsonl"),
            traces: workspace.join("traces.jsonl"),
            side_effects: workspace.join("side-effects.jsonl"),
            tool_calls: workspace.join("tool-calls.jsonl"),
            _dir: dir,
            workspace,
            snapshot_root,
            goal,
        }
    }

    fn controller_with_snapshot_root(
        &self,
        snapshot_root: Option<&Path>,
    ) -> ReadOnlyLoopController {
        let controller = ReadOnlyLoopController::start(
            EventLog::open(&self.events).unwrap(),
            self.goal.clone(),
            "loop-controller-snapshot",
            "task-controller-snapshot",
            LoopBudget::new(10, 0, 0, 1, 0, 10, 1, 1),
        )
        .unwrap()
        .with_checkpoint_store(&self.checkpoints)
        .with_audit_stores(&self.traces, &self.side_effects)
        .with_tool_call_store(ToolCallRecordStore::open(&self.tool_calls).unwrap());
        match snapshot_root {
            Some(root) => controller.with_snapshot_store(root),
            None => controller,
        }
    }

    fn controller(&self) -> ReadOnlyLoopController {
        self.controller_with_snapshot_root(Some(&self.snapshot_root))
    }

    fn controller_without_snapshot(&self) -> ReadOnlyLoopController {
        self.controller_with_snapshot_root(None)
    }

    fn controller_with_snapshot_root_path(&self, root: &Path) -> ReadOnlyLoopController {
        ReadOnlyLoopController::start(
            EventLog::open(&self.events).unwrap(),
            self.goal.clone(),
            "loop-controller-snapshot",
            "task-controller-snapshot",
            LoopBudget::new(10, 0, 0, 1, 0, 10, 1, 1),
        )
        .unwrap()
        .with_checkpoint_store(&self.checkpoints)
        .with_audit_stores(&self.traces, &self.side_effects)
        .with_snapshot_store(root)
    }

    fn action(&self, replacement: &str) -> ModelActionEnvelope {
        ModelActionEnvelope {
            schema_version: 1,
            action_id: "controller-snapshot-edit".into(),
            tool_id: "edit_markdown".into(),
            parameters: serde_json::json!({
                "path": "README.md",
                "expected": "before\n",
                "replacement": replacement
            }),
            path_scope: ActionPathScope {
                root: self.workspace.display().to_string(),
                allowed_paths: vec!["README.md".into()],
            },
            verification: VerificationContract {
                verifier_tool_id: "markdown_link_check".into(),
                parameters: serde_json::json!({"path": "README.md"}),
            },
        }
    }

    fn run_edit(
        &self,
        controller: &mut ReadOnlyLoopController,
        action: &ModelActionEnvelope,
        step_id: &str,
    ) -> Result<
        steerbox::tool_executor::ToolCallOutput,
        steerbox::loop_controller::LoopControllerError,
    > {
        controller.execute_workspace_edit_action(
            &ToolRegistry::baseline().unwrap(),
            &PolicyGate::new(),
            &WorkspaceToolExecutor,
            &ReadOnlyToolExecutor,
            &self.workspace,
            action,
            step_id,
            true,
        )
    }

    fn with_restore_approval(
        &self,
        controller: ReadOnlyLoopController,
        request_id: &str,
        snapshot_id: &str,
        expected_after_hash: &str,
    ) -> ReadOnlyLoopController {
        let controller = controller
            .with_approval_store(ApprovalStore::open(self.workspace.join("approvals.jsonl")));
        let request = ApprovalRequest::at(
            request_id,
            self.goal.project_id.clone(),
            "loop-controller-snapshot",
            "task-controller-snapshot",
            "restore_workspace_snapshot",
            restore_capability(snapshot_id, "README.md", expected_after_hash),
            "metadata_only",
            "restore one controller-bound workspace snapshot",
            Utc::now(),
            Utc::now() + Duration::minutes(15),
        )
        .unwrap();
        controller
            .approval_store()
            .unwrap()
            .submit(request)
            .unwrap();
        controller
            .approval_store()
            .unwrap()
            .resolve(request_id, ApprovalDecision::Approve(ApprovalScope::Once))
            .unwrap();
        controller
    }

    fn restore_authorized(
        &self,
        controller: &mut ReadOnlyLoopController,
        request_id: &str,
        step_id: &str,
        snapshot_id: &str,
        expected_after_hash: &str,
    ) -> Result<steerbox::workspace_edit::EditResult, steerbox::loop_controller::LoopControllerError>
    {
        controller.restore_workspace_snapshot_with_authorization(
            &ToolRegistry::baseline().unwrap(),
            &PolicyGate::new(),
            steerbox::loop_controller::RestoreApprovalContext {
                approval_request_id: request_id.into(),
                project_id: self.goal.project_id.clone(),
                goal_id: self.goal.goal_id.clone(),
                task_run_id: "task-controller-snapshot".into(),
                loop_run_id: "loop-controller-snapshot".into(),
                step_id: step_id.into(),
                snapshot_id: snapshot_id.into(),
                expected_after_hash: expected_after_hash.into(),
            },
        )
    }

    fn snapshot_ids(&self) -> Vec<String> {
        let mut ids = fs::read_dir(&self.snapshot_root)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "json")
            })
            .map(|path| path.file_stem().unwrap().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        ids.sort();
        ids
    }

    fn events(&self) -> Vec<steerbox::domain::EventEnvelope> {
        EventLog::open(&self.events).unwrap().read_all().unwrap()
    }

    fn tool_calls(&self) -> Vec<steerbox::domain::ToolCallRecord> {
        ToolCallRecordStore::open(&self.tool_calls)
            .unwrap()
            .read_page(0, 10)
            .unwrap()
    }
}

fn restore_capability(snapshot_id: &str, relative_path: &str, expected_after_hash: &str) -> String {
    let material = [snapshot_id, relative_path, expected_after_hash].join("\u{1f}");
    format!(
        "workspace-snapshot-restore:{:x}",
        Sha256::digest(material.as_bytes())
    )
}

#[track_caller]
fn check_write_recovery(terminal_copies: usize, expected: RecoveryVerdict) {
    check_write_evidence(terminal_copies, |_| {}, expected);
}

#[track_caller]
fn check_write_evidence(
    terminal_copies: usize,
    edit: impl FnOnce(&Path),
    expected: RecoveryVerdict,
) {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();
    fs::set_permissions(&fixture.workspace, fs::Permissions::from_mode(0o700)).unwrap();
    let mut controller = fixture.controller();
    fixture
        .run_edit(&mut controller, &fixture.action("after\n"), "step-recovery")
        .expect("approved Markdown edit succeeds");
    assert_eq!(
        fs::read(fixture.workspace.join("README.md")).unwrap(),
        b"after\n"
    );

    let rows = SideEffectLedger::open(&fixture.side_effects)
        .read_all()
        .unwrap();
    let writes: Vec<_> = rows
        .iter()
        .filter(|r| r.tool_id == "edit_markdown")
        .collect();
    assert_eq!(writes.len(), 2);
    assert_eq!(writes[0].status, "started");
    assert_eq!(writes[1].status, "completed");
    assert_eq!(writes[0].side_effect_id, writes[1].side_effect_id);

    let mut effects = fixture.side_effects.clone();
    if terminal_copies != 1 {
        // Change only the write terminal, preserving the verifier's ledger entry.
        effects = fixture.workspace.join("recovery-effects.jsonl");
        let ledger = SideEffectLedger::open(&effects);
        for row in &rows {
            let copies = if row.tool_id == "edit_markdown" && row.status == "completed" {
                terminal_copies
            } else {
                1
            };
            for _ in 0..copies {
                ledger.append(row).unwrap();
            }
        }
    }
    for path in [
        &fixture.events,
        &effects,
        &fixture.checkpoints,
        &fixture.tool_calls,
    ] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }
    edit(&fixture.checkpoints);
    let paths = RecoveryInputPaths::events_only(&fixture.events)
        .with_source(RecoverySource::SideEffects, effects)
        .with_source(RecoverySource::Checkpoints, &fixture.checkpoints)
        .with_source(RecoverySource::ToolCalls, &fixture.tool_calls);
    let input = controller.capture_recovery_input(&paths).unwrap();
    let result = input.assess(&paths);
    assert!(!result.resume_authorized);
    assert!(!result.complete_recovery_coverage);
    assert_eq!(result.verdict, expected);
}

#[test]
fn markdown_write_recovery_completed_requires_reconciliation() {
    check_write_recovery(1, RecoveryVerdict::AuditReconciliationRequired);
}

#[test]
fn markdown_write_recovery_missing_terminal_is_pending() {
    check_write_recovery(0, RecoveryVerdict::PendingAudit);
}

#[test]
fn markdown_write_recovery_duplicate_terminal_is_inconsistent() {
    check_write_recovery(2, RecoveryVerdict::InconsistentState);
}

#[test]
fn uncertain_checkpoint_cannot_hide_conflicting_write_identity() {
    check_write_evidence(
        1,
        |path| {
            let mut rows: Vec<serde_json::Value> = fs::read_to_string(path)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(rows.len(), 2);
            rows[1]["recoverability"] =
                serde_json::json!("write_uncertain_local_workspace_escalate");
            rows[1]["checkpoint_id"] = serde_json::json!("other:checkpoint:write-failed");
            fs::write(path, format!("{}\n{}\n", rows[0], rows[1])).unwrap();
        },
        RecoveryVerdict::InconsistentState,
    );
}

#[test]
fn write_recovery_rejects_wrong_snapshot_or_intended_hash() {
    for snapshot in [true, false] {
        check_write_evidence(
            1,
            |path| {
                let mut rows: Vec<serde_json::Value> = fs::read_to_string(path)
                    .unwrap()
                    .lines()
                    .map(|line| serde_json::from_str(line).unwrap())
                    .collect();
                assert_eq!(rows.len(), 2);
                if snapshot {
                    for row in &mut rows {
                        row["side_effect_refs"][1] = serde_json::json!("snapshot:wrong");
                    }
                } else {
                    rows[0]["expected_after_hash"] =
                        serde_json::json!(format!("sha256:{}", "0".repeat(64)));
                }
                fs::write(path, format!("{}\n{}\n", rows[0], rows[1])).unwrap();
            },
            RecoveryVerdict::InconsistentState,
        );
    }
}

#[test]
fn opt_in_controller_edit_captures_snapshot_before_mutation_and_explicit_restore_works() {
    let fixture = Fixture::new();
    let progress = Arc::new(Mutex::new(Vec::new()));
    let mut controller = fixture
        .controller()
        .with_progress_sink(RecordingSink(progress.clone()));
    fixture
        .run_edit(
            &mut controller,
            &fixture.action("after\n"),
            "step-snapshot-success",
        )
        .expect("approved edit succeeds");
    assert_eq!(
        fs::read(fixture.workspace.join("README.md")).unwrap(),
        b"after\n"
    );
    let events = progress.lock().unwrap().clone();
    let workspace_events = events
        .iter()
        .filter(|event| {
            event.subject == ProgressSubject::Tool
                && event.subject_id == "step-snapshot-success:workspace_write"
        })
        .collect::<Vec<_>>();
    assert_eq!(workspace_events.len(), 2);
    assert_eq!(workspace_events[0].status, ProgressStatus::Started);
    assert_eq!(
        workspace_events[0].summary.as_deref(),
        Some("workspace mutation started")
    );
    assert_eq!(workspace_events[1].status, ProgressStatus::Completed);
    assert_eq!(
        workspace_events[1].summary.as_deref(),
        Some("workspace mutation completed")
    );
    assert_eq!(fixture.snapshot_ids().len(), 1);
    let tool_calls = fixture.tool_calls();
    assert_eq!(
        tool_calls
            .iter()
            .map(|record| record.status.as_str())
            .collect::<Vec<_>>(),
        ["started", "completed", "started", "completed"]
    );
    assert_eq!(tool_calls[0].tool_id, "edit_markdown");
    assert_eq!(tool_calls[2].tool_id, "markdown_link_check");
    assert_eq!(tool_calls[0].tool_call_id, tool_calls[1].tool_call_id);
    assert_eq!(tool_calls[2].tool_call_id, tool_calls[3].tool_call_id);
    assert_ne!(tool_calls[0].tool_call_id, tool_calls[2].tool_call_id);
    let events = fixture.events();
    let captured = events
        .iter()
        .find(|event| event.event_type == "workspace_snapshot_captured")
        .expect("controller records snapshot capture");
    assert_eq!(captured.payload["relative_path"], "README.md");
    assert_eq!(captured.payload["before_hash"], sha256(b"before\n"));
    let snapshot_id = captured.payload["snapshot_id"].as_str().unwrap();
    assert_eq!(snapshot_id, fixture.snapshot_ids()[0]);

    controller = fixture.with_restore_approval(
        controller,
        "restore-snapshot-success",
        snapshot_id,
        &sha256(b"after\n"),
    );
    fixture
        .restore_authorized(
            &mut controller,
            "restore-snapshot-success",
            "step-snapshot-success",
            snapshot_id,
            &sha256(b"after\n"),
        )
        .expect("authorized restore succeeds");
    let paths = RecoveryInputPaths::events_only(&fixture.events)
        .with_source(RecoverySource::SideEffects, &fixture.side_effects)
        .with_source(RecoverySource::Checkpoints, &fixture.checkpoints);
    let input = controller.capture_recovery_input(&paths).unwrap();
    let result = input.assess(&paths);
    assert_eq!(result.verdict, RecoveryVerdict::AuditReconciliationRequired);
    assert!(!result.resume_authorized);
    assert_eq!(
        fs::read(fixture.workspace.join("README.md")).unwrap(),
        b"before\n"
    );
}

#[test]
fn restored_workspace_cannot_claim_verification_of_the_replaced_edit() {
    let (_fixture, mut controller) = completed_restore_for_recovery();
    controller.complete().unwrap();
    assert_eq!(
        controller.task_run().attempts[0].verification_status,
        "not_run"
    );
}

fn completed_restore_for_recovery() -> (Fixture, ReadOnlyLoopController) {
    let fixture = Fixture::new();
    let mut controller = fixture.controller();
    let step = "step-restore-recovery";
    let request = "restore-recovery";
    fixture
        .run_edit(&mut controller, &fixture.action("after\n"), step)
        .unwrap();
    let snapshot = fixture.snapshot_ids().pop().unwrap();
    let hash = sha256(b"after\n");
    controller = fixture.with_restore_approval(controller, request, &snapshot, &hash);
    fixture
        .restore_authorized(&mut controller, request, step, &snapshot, &hash)
        .unwrap();
    assert_eq!(
        fs::read(fixture.workspace.join("README.md")).unwrap(),
        b"before\n"
    );

    let events = fixture.events();
    let requested = events
        .iter()
        .find(|e| e.event_type == "workspace_snapshot_restore_requested")
        .unwrap();
    assert_eq!(requested.payload["approval_request_id"], request);
    assert_eq!(requested.payload["snapshot_id"], snapshot);
    assert_eq!(requested.payload["expected_after_hash"], hash);
    let restored = events.last().unwrap();
    assert_eq!(restored.event_type, "workspace_snapshot_restored");
    assert_eq!(restored.payload["snapshot_id"], snapshot);
    let effects = SideEffectLedger::open(&fixture.side_effects)
        .read_all()
        .unwrap();
    let completed = effects.last().unwrap();
    assert_eq!(completed.side_effect_id, format!("{snapshot}:restore"));
    assert_eq!(completed.status, "completed");
    let consumed = controller
        .approval_store()
        .unwrap()
        .latest(request)
        .unwrap();
    assert_eq!(consumed.status, ApprovalStatus::Consumed);
    assert_eq!(consumed.scope, Some(ApprovalScope::Once));
    assert_eq!(
        consumed.request.capability,
        restore_capability(&snapshot, "README.md", &hash)
    );
    (fixture, controller)
}

fn restore_recovery_verdict(
    fixture: &Fixture,
    controller: &mut ReadOnlyLoopController,
    status: ApprovalStatus,
) -> RecoveryVerdict {
    let approvals = fixture.workspace.join("approvals.jsonl");
    // Even the conflicting histories must replay as legal approval transitions.
    let latest = ApprovalStore::open(&approvals).read_all().unwrap();
    assert_eq!(latest.len(), 1);
    assert_eq!(latest[0].status, status);
    let paths = RecoveryInputPaths::events_only(&fixture.events)
        .with_source(RecoverySource::SideEffects, &fixture.side_effects)
        .with_source(RecoverySource::Checkpoints, &fixture.checkpoints)
        .with_source(RecoverySource::Approvals, approvals);
    // Capture the modified journals, not a digest of their earlier contents.
    let input = controller.capture_recovery_input(&paths).unwrap();
    let result = input.assess(&paths);
    assert!(!result.resume_authorized);
    assert!(!result.complete_recovery_coverage);
    result.verdict
}

fn remove_last_journal_row(path: &Path) {
    let mut bytes = fs::read(path).unwrap();
    assert_eq!(bytes.pop(), Some(b'\n'));
    let end = bytes.iter().rposition(|&byte| byte == b'\n').unwrap();
    fs::write(path, &bytes[..=end]).unwrap();
}

#[test]
fn restore_recovery_matches_consumed_approval_to_events_and_effects() {
    let (fixture, mut controller) = completed_restore_for_recovery();
    assert_eq!(
        restore_recovery_verdict(&fixture, &mut controller, ApprovalStatus::Consumed),
        RecoveryVerdict::AuditReconciliationRequired
    );
}

#[test]
fn restore_recovery_rejects_consistently_substituted_capability() {
    let (fixture, mut controller) = completed_restore_for_recovery();
    let path = fixture.workspace.join("approvals.jsonl");
    let snapshot = fixture.snapshot_ids().pop().unwrap();
    let other = restore_capability(&snapshot, "OTHER.md", &sha256(b"after\n"));
    let mut bytes = Vec::new();
    for line in fs::read_to_string(&path).unwrap().lines() {
        let mut row: ApprovalRecord = serde_json::from_str(line).unwrap();
        assert_ne!(row.request.capability, other);
        row.request.capability.clone_from(&other);
        serde_json::to_writer(&mut bytes, &row).unwrap();
        bytes.push(b'\n');
    }
    fs::write(path, bytes).unwrap();
    assert_eq!(
        restore_recovery_verdict(&fixture, &mut controller, ApprovalStatus::Consumed),
        RecoveryVerdict::InconsistentState
    );
}

#[test]
fn restore_recovery_rejects_completed_restore_without_consumption() {
    let (fixture, mut controller) = completed_restore_for_recovery();
    remove_last_journal_row(&fixture.workspace.join("approvals.jsonl"));
    assert_eq!(
        restore_recovery_verdict(&fixture, &mut controller, ApprovalStatus::Approved),
        RecoveryVerdict::InconsistentState
    );
}

#[test]
fn restore_recovery_consumed_without_execution_outcome_is_pending() {
    let (fixture, mut controller) = completed_restore_for_recovery();
    // Keep the request, planned/started effects and consumption, but neither outcome.
    remove_last_journal_row(&fixture.events);
    remove_last_journal_row(&fixture.side_effects);
    assert_eq!(
        restore_recovery_verdict(&fixture, &mut controller, ApprovalStatus::Consumed),
        RecoveryVerdict::PendingAudit
    );
}

fn replace_restore_outcome(fixture: &Fixture, status: &str) {
    let mut events = fixture.events();
    let mut end = events.pop().unwrap();
    let request = events.last().unwrap();
    assert_eq!(request.event_type, "workspace_snapshot_restore_requested");
    let payload = &request.payload;
    let snapshot = payload["snapshot_id"].as_str().unwrap();
    let (suffix, kind, outcome) = match status {
        "blocked" => (
            "approval_not_consumed",
            "workspace_snapshot_restore_blocked",
            serde_json::json!({
                "snapshot_id": snapshot,
                "step_id": payload["step_id"],
                "approval_request_id": payload["approval_request_id"],
                "reason": "approval_not_consumed",
            }),
        ),
        "uncertain" => (
            "approval_consume_uncertain",
            "workspace_snapshot_restore_approval_consume_uncertain",
            serde_json::json!({
                "snapshot_id": snapshot,
                "step_id": payload["step_id"],
                "approval_request_id": payload["approval_request_id"],
                "reason": "approval_consume_uncertain",
            }),
        ),
        "failed" => (
            "restore_failed",
            "workspace_snapshot_restore_failed",
            serde_json::json!({
                "snapshot_id": snapshot,
                "step_id": payload["step_id"],
                "relative_path": payload["relative_path"],
                "error": "snapshot_restore_failed",
            }),
        ),
        _ => panic!("unexpected restore status: {status}"),
    };
    end.event_id = format!("{snapshot}:{suffix}");
    end.event_type = kind.into();
    end.payload = outcome;
    let ledger = SideEffectLedger::open(&fixture.side_effects);
    let mut effect = ledger.read_all().unwrap().pop().unwrap();
    effect.status = status.into();
    effect.summary = format!("workspace snapshot restore {status}");
    remove_last_journal_row(&fixture.side_effects);
    ledger.append(&effect).unwrap();
    remove_last_journal_row(&fixture.events);
    EventLog::open(&fixture.events)
        .unwrap()
        .append(end)
        .unwrap();
}

#[test]
fn restore_recovery_uncertain_consumption_with_only_approval_is_pending() {
    let (fixture, mut controller) = completed_restore_for_recovery();
    replace_restore_outcome(&fixture, "uncertain");
    remove_last_journal_row(&fixture.workspace.join("approvals.jsonl"));
    assert_eq!(
        restore_recovery_verdict(&fixture, &mut controller, ApprovalStatus::Approved),
        RecoveryVerdict::PendingAudit
    );
}

#[test]
fn restore_recovery_failed_execution_requires_consumption() {
    let (fixture, mut controller) = completed_restore_for_recovery();
    replace_restore_outcome(&fixture, "failed");
    assert_eq!(
        restore_recovery_verdict(&fixture, &mut controller, ApprovalStatus::Consumed),
        RecoveryVerdict::AuditReconciliationRequired
    );
    remove_last_journal_row(&fixture.workspace.join("approvals.jsonl"));
    assert_eq!(
        restore_recovery_verdict(&fixture, &mut controller, ApprovalStatus::Approved),
        RecoveryVerdict::InconsistentState
    );
}

#[test]
fn restore_recovery_failed_event_with_only_started_effect_is_pending() {
    let (fixture, mut controller) = completed_restore_for_recovery();
    replace_restore_outcome(&fixture, "failed");
    remove_last_journal_row(&fixture.side_effects);
    assert_eq!(
        restore_recovery_verdict(&fixture, &mut controller, ApprovalStatus::Consumed),
        RecoveryVerdict::PendingAudit
    );
}

#[test]
fn restore_recovery_uncertain_event_with_only_started_effect_is_pending() {
    let (fixture, mut controller) = completed_restore_for_recovery();
    replace_restore_outcome(&fixture, "uncertain");
    remove_last_journal_row(&fixture.workspace.join("approvals.jsonl"));
    remove_last_journal_row(&fixture.side_effects);
    assert_eq!(
        restore_recovery_verdict(&fixture, &mut controller, ApprovalStatus::Approved),
        RecoveryVerdict::PendingAudit
    );
}

#[test]
fn restore_recovery_rejects_blocked_restore_with_still_approved_grant() {
    let (fixture, mut controller) = completed_restore_for_recovery();
    replace_restore_outcome(&fixture, "blocked");
    remove_last_journal_row(&fixture.workspace.join("approvals.jsonl"));
    assert_eq!(
        restore_recovery_verdict(&fixture, &mut controller, ApprovalStatus::Approved),
        RecoveryVerdict::InconsistentState
    );
}

#[test]
fn restore_recovery_blocked_restore_with_consumed_grant_is_pending() {
    let (fixture, mut controller) = completed_restore_for_recovery();
    replace_restore_outcome(&fixture, "blocked");
    assert_eq!(
        restore_recovery_verdict(&fixture, &mut controller, ApprovalStatus::Consumed),
        RecoveryVerdict::PendingAudit
    );
}

#[test]
fn restore_recovery_rejects_uncertain_effect_after_completion() {
    let (fixture, mut controller) = completed_restore_for_recovery();
    let ledger = SideEffectLedger::open(&fixture.side_effects);
    let mut extra = ledger.read_all().unwrap().pop().unwrap();
    extra.status = "uncertain".into();
    extra.summary = "workspace snapshot restore uncertain".into();
    extra.created_at = Utc::now().to_rfc3339();
    ledger.append(&extra).unwrap();
    assert_eq!(
        restore_recovery_verdict(&fixture, &mut controller, ApprovalStatus::Consumed),
        RecoveryVerdict::InconsistentState
    );
}

#[test]
fn restore_recovery_rejects_approval_at_exact_expiry() {
    let (fixture, mut controller) = completed_restore_for_recovery();
    let path = fixture.workspace.join("approvals.jsonl");
    let mut bytes = Vec::new();
    for line in fs::read_to_string(&path).unwrap().lines() {
        let mut row: ApprovalRecord = serde_json::from_str(line).unwrap();
        // Consumption preserves the approval timestamp; change both snapshots together.
        if matches!(
            row.status,
            ApprovalStatus::Approved | ApprovalStatus::Consumed
        ) {
            assert!(row.resolved_at.unwrap() < row.request.expires_at);
            row.resolved_at = Some(row.request.expires_at);
        }
        serde_json::to_writer(&mut bytes, &row).unwrap();
        bytes.push(b'\n');
    }
    fs::write(path, bytes).unwrap();
    assert_eq!(
        restore_recovery_verdict(&fixture, &mut controller, ApprovalStatus::Consumed),
        RecoveryVerdict::InconsistentState
    );
}

#[test]
fn restore_recovery_legacy_sources_require_actual_matching_paths() {
    let (fixture, controller) = completed_restore_for_recovery();
    let inbox = fixture.workspace.join("commands.jsonl");
    fs::write(&inbox, []).unwrap();
    let mut controller = controller.with_command_inbox(UserCommandInbox::open(&inbox));
    let mut events = fixture.events();
    let mut end = events.pop().unwrap();
    let mut request = events.pop().unwrap();
    for event in [&mut request, &mut end] {
        assert_eq!(event.payload["relative_path"], "README.md");
        event
            .payload
            .as_object_mut()
            .unwrap()
            .remove("relative_path");
        remove_last_journal_row(&fixture.events);
    }
    let mut log = EventLog::open(&fixture.events).unwrap();
    log.append(request).unwrap();
    log.append(end).unwrap();
    let v1 = RecoveryInputPaths::events_only(&fixture.events);
    let v2 = v1.clone().with_source(RecoverySource::Commands, inbox);
    for paths in [v1, v2] {
        let input = controller.capture_recovery_input(&paths).unwrap();
        assert_eq!(
            input.assess(&paths).verdict,
            RecoveryVerdict::InconsistentState
        );
    }
}

#[test]
fn restore_recovery_completed_effect_without_event_still_requires_consumption() {
    let (fixture, mut controller) = completed_restore_for_recovery();
    remove_last_journal_row(&fixture.events);
    assert_eq!(
        restore_recovery_verdict(&fixture, &mut controller, ApprovalStatus::Consumed),
        RecoveryVerdict::PendingAudit
    );
    remove_last_journal_row(&fixture.workspace.join("approvals.jsonl"));
    assert_eq!(
        restore_recovery_verdict(&fixture, &mut controller, ApprovalStatus::Approved),
        RecoveryVerdict::InconsistentState
    );
}

#[test]
fn restore_recovery_rejects_reference_to_verifier_policy() {
    let (fixture, mut controller) = completed_restore_for_recovery();
    let mut events = fixture.events();
    let end = events.pop().unwrap();
    let mut request = events.pop().unwrap();
    assert_eq!(request.event_type, "workspace_snapshot_restore_requested");
    let verifier = events
        .iter()
        .find(|e| {
            e.event_type == "policy_decision" && e.payload["tool_id"] == "markdown_link_check"
        })
        .unwrap();
    assert_eq!(verifier.loop_run_id, request.loop_run_id);
    assert_ne!(request.payload["policy_event_id"], verifier.event_id);
    request.payload["policy_event_id"] = serde_json::json!(verifier.event_id);
    remove_last_journal_row(&fixture.events);
    remove_last_journal_row(&fixture.events);
    let mut log = EventLog::open(&fixture.events).unwrap();
    log.append(request).unwrap();
    log.append(end).unwrap();
    assert_eq!(
        restore_recovery_verdict(&fixture, &mut controller, ApprovalStatus::Consumed),
        RecoveryVerdict::InconsistentState
    );
}

#[test]
fn verification_failure_records_restore_required_without_automatic_restore() {
    let fixture = Fixture::new();
    let progress = Arc::new(Mutex::new(Vec::new()));
    let mut controller = fixture
        .controller()
        .with_progress_sink(RecordingSink(progress.clone()));
    let result = fixture.run_edit(
        &mut controller,
        &fixture.action("after\n[broken](missing.md)"),
        "step-snapshot-verify-failed",
    );
    assert!(result.is_err(), "semantic verification must fail");
    let paths = RecoveryInputPaths::events_only(&fixture.events)
        .with_source(RecoverySource::ToolCalls, &fixture.tool_calls);
    let input = controller.capture_recovery_input(&paths).unwrap();
    let assessment = input.assess(&paths);
    assert_eq!(
        assessment.verdict,
        RecoveryVerdict::AuditReconciliationRequired
    );
    assert!(!assessment.resume_authorized);
    let paths = paths
        .with_source(RecoverySource::SideEffects, &fixture.side_effects)
        .with_source(RecoverySource::Checkpoints, &fixture.checkpoints);
    let assessment = controller
        .capture_recovery_input(&paths)
        .unwrap()
        .assess(&paths);
    assert_eq!(assessment.verdict, RecoveryVerdict::PendingAudit);
    assert!(!assessment.resume_authorized);
    assert_eq!(
        fs::read(fixture.workspace.join("README.md")).unwrap(),
        b"after\n[broken](missing.md)"
    );
    assert_eq!(fixture.snapshot_ids().len(), 1);
    let recovery = CheckpointStore::open(&fixture.checkpoints)
        .latest_for_loop_step("loop-controller-snapshot", "step-snapshot-verify-failed")
        .unwrap()
        .expect("verification checkpoint exists");
    assert_eq!(recovery.action, RecoveryAction::RestoreRequired);
    let events = fixture.events();
    let snapshot_id = events
        .iter()
        .find(|event| event.event_type == "workspace_snapshot_captured")
        .and_then(|event| event.payload["snapshot_id"].as_str())
        .expect("snapshot capture event contains id")
        .to_owned();
    assert!(recovery
        .metadata
        .side_effect_refs
        .contains(&format!("snapshot:{snapshot_id}")));
    assert!(fixture
        .events()
        .iter()
        .all(|event| event.event_type != "workspace_snapshot_restored"));
    let events = fixture.events();
    let recovery_event = events
        .iter()
        .find(|event| event.event_type == "workspace_recovery_required")
        .expect("recovery required event exists");
    assert_eq!(
        recovery_event.payload["recovery_action"],
        "restore_required"
    );
    assert_eq!(recovery_event.payload["side_effect_status"], "uncertain");
    assert_eq!(recovery_event.payload["relative_path"], "README.md");
    assert_eq!(recovery_event.payload["snapshot_id"], snapshot_id);
    assert!(recovery_event.payload.get("before").is_none());
    assert!(recovery_event.payload.get("after").is_none());
    let progress_events = progress.lock().unwrap().clone();
    let workspace_events = progress_events
        .iter()
        .filter(|event| {
            event.subject == ProgressSubject::Tool
                && event.subject_id == "step-snapshot-verify-failed:workspace_write"
        })
        .collect::<Vec<_>>();
    assert_eq!(workspace_events.len(), 2);
    assert_eq!(workspace_events[0].status, ProgressStatus::Started);
    assert_eq!(workspace_events[1].status, ProgressStatus::Completed);
    let tool_calls = fixture.tool_calls();
    assert_eq!(
        tool_calls
            .iter()
            .map(|record| record.status.as_str())
            .collect::<Vec<_>>(),
        ["started", "completed", "started", "completed"]
    );
    assert_eq!(tool_calls[0].tool_id, "edit_markdown");
    assert_eq!(tool_calls[2].tool_id, "markdown_link_check");
    assert_eq!(tool_calls[0].tool_call_id, tool_calls[1].tool_call_id);
    assert_eq!(tool_calls[2].tool_call_id, tool_calls[3].tool_call_id);
    assert_ne!(tool_calls[0].tool_call_id, tool_calls[2].tool_call_id);
}

#[test]
fn mutation_failure_reports_failed_without_leaking_error_details() {
    let fixture = Fixture::new();
    let progress = Arc::new(Mutex::new(Vec::new()));
    let mut controller = fixture
        .controller()
        .with_progress_sink(RecordingSink(progress.clone()));
    let mut action = fixture.action("after\n");
    action.parameters["expected"] = serde_json::json!("not the current content");

    let result = fixture.run_edit(&mut controller, &action, "step-snapshot-mutation-failed");
    assert!(
        result.is_err(),
        "stale expected content must reject mutation"
    );
    assert_eq!(
        fs::read(fixture.workspace.join("README.md")).unwrap(),
        b"before\n"
    );

    let workspace_events = progress
        .lock()
        .unwrap()
        .iter()
        .filter(|event| {
            event.subject == ProgressSubject::Tool
                && event.subject_id == "step-snapshot-mutation-failed:workspace_write"
        })
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(workspace_events.len(), 2);
    assert_eq!(workspace_events[0].status, ProgressStatus::Started);
    assert_eq!(workspace_events[1].status, ProgressStatus::Failed);
    assert_eq!(
        workspace_events[1].summary.as_deref(),
        Some("workspace mutation failed")
    );
    assert!(workspace_events
        .iter()
        .all(|event| event.summary.as_deref().is_none_or(|summary| {
            !summary.contains("README") && !summary.contains("not the current content")
        })));
    assert!(fixture
        .events()
        .iter()
        .any(|event| event.event_type == "model_action_failed"));
    let tool_calls = fixture.tool_calls();
    assert_eq!(
        tool_calls
            .iter()
            .map(|record| record.status.as_str())
            .collect::<Vec<_>>(),
        ["started", "failed"]
    );
    assert_eq!(tool_calls[0].tool_id, "edit_markdown");
    assert_eq!(tool_calls[0].tool_call_id, tool_calls[1].tool_call_id);
}

#[test]
fn explicit_restore_keeps_approval_and_expected_after_hash_boundaries() {
    let fixture = Fixture::new();
    let mut controller = fixture.controller();
    fixture
        .run_edit(
            &mut controller,
            &fixture.action("after\n"),
            "step-snapshot-boundary",
        )
        .unwrap();
    let snapshot_id = fixture.snapshot_ids().pop().unwrap();
    controller = fixture.with_restore_approval(
        controller,
        "restore-boundary",
        &snapshot_id,
        &sha256(b"after\n"),
    );
    assert!(controller
        .restore_workspace_snapshot_with_authorization(
            &ToolRegistry::baseline().unwrap(),
            &PolicyGate::new(),
            steerbox::loop_controller::RestoreApprovalContext {
                approval_request_id: "missing-restore-boundary".into(),
                project_id: fixture.goal.project_id.clone(),
                goal_id: fixture.goal.goal_id.clone(),
                task_run_id: "task-controller-snapshot".into(),
                loop_run_id: "loop-controller-snapshot".into(),
                step_id: "step-snapshot-boundary".into(),
                snapshot_id: snapshot_id.clone(),
                expected_after_hash: sha256(b"after\n"),
            },
        )
        .is_err());
    assert_eq!(
        fs::read(fixture.workspace.join("README.md")).unwrap(),
        b"after\n"
    );
    assert!(fixture
        .restore_authorized(
            &mut controller,
            "restore-boundary",
            "step-snapshot-boundary",
            &snapshot_id,
            &sha256(b"wrong-current-version"),
        )
        .is_err());
    assert_eq!(
        fs::read(fixture.workspace.join("README.md")).unwrap(),
        b"after\n"
    );
    fixture
        .restore_authorized(
            &mut controller,
            "restore-boundary",
            "step-snapshot-boundary",
            &snapshot_id,
            &sha256(b"after\n"),
        )
        .unwrap();
    assert_eq!(
        fs::read(fixture.workspace.join("README.md")).unwrap(),
        b"before\n"
    );
}

#[test]
fn invalid_expected_after_hash_is_rejected_before_restore_event() {
    let fixture = Fixture::new();
    let mut controller = fixture.controller();
    fixture
        .run_edit(
            &mut controller,
            &fixture.action("after\n"),
            "step-invalid-restore-hash",
        )
        .unwrap();
    let snapshot_id = fixture.snapshot_ids().pop().unwrap();
    controller = fixture.with_restore_approval(
        controller,
        "restore-invalid-hash",
        &snapshot_id,
        &sha256(b"after\n"),
    );
    let invalid_hashes = [
        "sha256:not-a-hash".to_owned(),
        format!("sha256:{}", "a".repeat(65)),
    ];

    for invalid_hash in invalid_hashes {
        let error = fixture
            .restore_authorized(
                &mut controller,
                "restore-invalid-hash",
                "step-invalid-restore-hash",
                &snapshot_id,
                &invalid_hash,
            )
            .unwrap_err()
            .to_string();
        assert!(error.contains("invalid expected current content hash"));
        assert!(!error.contains(&invalid_hash));
        assert!(!fixture
            .events()
            .iter()
            .any(|event| { event.event_type == "workspace_snapshot_restore_requested" }));
        let serialized = serde_json::to_string(&fixture.events()).unwrap();
        assert!(!serialized.contains(&invalid_hash));
    }
    assert_eq!(
        fs::read(fixture.workspace.join("README.md")).unwrap(),
        b"after\n"
    );
}

#[test]
fn snapshot_binding_is_not_registered_before_pre_mutation_audit_completes() {
    let fixture = Fixture::new();
    fs::create_dir(&fixture.checkpoints).unwrap();
    let mut controller = fixture.controller();
    let result = fixture.run_edit(
        &mut controller,
        &fixture.action("after\n"),
        "step-binding-audit-failure",
    );
    assert!(result.is_err());
    assert_eq!(fixture.snapshot_ids().len(), 1);
    assert_eq!(
        fs::read(fixture.workspace.join("README.md")).unwrap(),
        b"before\n"
    );
    let snapshot_id = fixture.snapshot_ids().pop().unwrap();
    let restore = controller.restore_workspace_snapshot_with_authorization(
        &ToolRegistry::baseline().unwrap(),
        &PolicyGate::new(),
        steerbox::loop_controller::RestoreApprovalContext {
            approval_request_id: "unbound-restore".into(),
            project_id: fixture.goal.project_id.clone(),
            goal_id: fixture.goal.goal_id.clone(),
            task_run_id: "task-controller-snapshot".into(),
            loop_run_id: "loop-controller-snapshot".into(),
            step_id: "step-binding-audit-failure".into(),
            snapshot_id,
            expected_after_hash: sha256(b"before\n"),
        },
    );
    assert!(restore
        .unwrap_err()
        .to_string()
        .contains("snapshot is not bound to this controller run"));
}

#[test]
fn capture_failure_is_pre_mutation_and_does_not_start_tool_ledger() {
    let fixture = Fixture::new();
    let invalid_root = fixture.workspace.join("snapshots-inside-workspace");
    let mut controller = fixture.controller_with_snapshot_root_path(&invalid_root);
    let result = fixture.run_edit(
        &mut controller,
        &fixture.action("after\n"),
        "step-snapshot-capture-failed",
    );
    assert!(result.is_err());
    assert_eq!(
        fs::read(fixture.workspace.join("README.md")).unwrap(),
        b"before\n"
    );
    assert!(!fixture.events().iter().any(|event| {
        matches!(
            event.event_type.as_str(),
            "workspace_snapshot_captured" | "model_action_started"
        )
    }));
    assert!(!SideEffectLedger::open(&fixture.side_effects)
        .read_all()
        .unwrap()
        .iter()
        .any(|record| record.status == "started"));
}

#[cfg(unix)]
#[test]
fn public_snapshot_root_capture_failure_does_not_mutate_or_start_tool() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new();
    fs::create_dir(&fixture.snapshot_root).unwrap();
    fs::set_permissions(&fixture.snapshot_root, fs::Permissions::from_mode(0o755)).unwrap();
    let mut controller = fixture.controller();
    let result = fixture.run_edit(
        &mut controller,
        &fixture.action("after\n"),
        "step-snapshot-public-root",
    );
    assert!(result.is_err());
    assert_eq!(
        fs::read(fixture.workspace.join("README.md")).unwrap(),
        b"before\n"
    );
    assert!(!fixture
        .events()
        .iter()
        .any(|event| event.event_type == "model_action_started"));
    assert!(!SideEffectLedger::open(&fixture.side_effects)
        .read_all()
        .unwrap()
        .iter()
        .any(|record| record.status == "started"));
}

#[test]
fn controller_without_snapshot_store_keeps_existing_edit_behavior_without_snapshot_event() {
    let fixture = Fixture::new();
    let mut controller = fixture.controller_without_snapshot();
    fixture
        .run_edit(
            &mut controller,
            &fixture.action("after\n"),
            "step-no-snapshot",
        )
        .expect("existing edit path remains usable without opt-in snapshots");
    assert_eq!(
        fs::read(fixture.workspace.join("README.md")).unwrap(),
        b"after\n"
    );
    assert!(!fixture.snapshot_root.exists());
    assert!(fixture
        .events()
        .iter()
        .all(|event| event.event_type != "workspace_snapshot_captured"));
}

#[test]
fn restore_rejects_paused_and_terminal_controller_states() {
    let fixture = Fixture::new();
    let inbox = UserCommandInbox::open(fixture._dir.path().join("commands.jsonl"));
    let mut paused_controller = fixture.controller().with_command_inbox(inbox.clone());
    fixture
        .run_edit(
            &mut paused_controller,
            &fixture.action("after\n"),
            "step-restore-paused",
        )
        .unwrap();
    let snapshot_id = fixture.snapshot_ids().pop().unwrap();
    inbox
        .submit(
            UserCommand::new(
                "pause-before-restore",
                "operator",
                &fixture.goal.project_id,
                &fixture.goal.goal_id,
                "task-controller-snapshot",
                "loop-controller-snapshot",
                CommandKind::Pause,
                "restore-boundary",
                serde_json::json!({"reason":"pause before explicit restore"}),
            )
            .unwrap(),
        )
        .unwrap();
    assert!(matches!(
        fixture.restore_authorized(
            &mut paused_controller,
            "paused-restore",
            "step-restore-paused",
            &snapshot_id,
            &sha256(b"after\n"),
        ),
        Err(steerbox::loop_controller::LoopControllerError::Paused)
    ));
    assert_eq!(
        fs::read(fixture.workspace.join("README.md")).unwrap(),
        b"after\n"
    );

    let mut terminal_controller = fixture.controller_without_snapshot();
    terminal_controller.complete().unwrap();
    assert!(matches!(
        fixture.restore_authorized(
            &mut terminal_controller,
            "terminal-restore",
            "missing-step",
            "missing",
            &sha256(b"after\n"),
        ),
        Err(steerbox::loop_controller::LoopControllerError::Terminal)
    ));
}

#[test]
fn restore_preflight_failure_keeps_metadata_and_file_body_out_of_events() {
    let fixture = Fixture::new();
    let mut controller = fixture.controller();
    fixture
        .run_edit(
            &mut controller,
            &fixture.action("after\n"),
            "step-restore-failed",
        )
        .unwrap();
    let snapshot_id = fixture.snapshot_ids().pop().unwrap();
    controller = fixture.with_restore_approval(
        controller,
        "restore-preflight-failure",
        &snapshot_id,
        &sha256(b"after\n"),
    );
    fs::write(
        fixture.workspace.join("README.md"),
        "human changed the file\n",
    )
    .unwrap();
    assert!(fixture
        .restore_authorized(
            &mut controller,
            "restore-preflight-failure",
            "step-restore-failed",
            &snapshot_id,
            &sha256(b"after\n"),
        )
        .is_err());
    let events = fixture.events();
    let serialized = serde_json::to_string(&events).unwrap();
    assert!(!serialized.contains("human changed the file"));
    assert!(!serialized.contains("after\n"));
    assert_eq!(
        fs::read(fixture.workspace.join("README.md")).unwrap(),
        b"human changed the file\n"
    );
}

#[test]
fn refusal_audit_snapshot_restore_cannot_cite_an_allow_decision() {
    use steerbox::loop_controller::{LoopControllerError, RestoreApprovalContext};
    use steerbox::policy_gate::PolicyDecision;

    let fixture = Fixture::new();
    let mut controller = fixture.controller();
    fixture
        .run_edit(&mut controller, &fixture.action("after\n"), "edit")
        .unwrap();
    let snapshot_id = fixture.snapshot_ids().pop().unwrap();
    let expected_after_hash = sha256(b"after\n");
    let mut profile = ToolRegistry::baseline()
        .unwrap()
        .get("restore_workspace_snapshot")
        .unwrap()
        .clone();
    profile.side_effect_class = steerbox::tool_registry::SideEffectClass::None;
    profile.risk_level = steerbox::domain::RiskLevel::Low;
    let mut registry = ToolRegistry::new();
    registry.register(profile).unwrap();
    let error = controller
        .restore_workspace_snapshot_with_authorization(
            &registry,
            &PolicyGate::new(),
            RestoreApprovalContext {
                approval_request_id: "restore-approval".into(),
                project_id: fixture.goal.project_id.clone(),
                goal_id: fixture.goal.goal_id.clone(),
                task_run_id: "task-controller-snapshot".into(),
                loop_run_id: "loop-controller-snapshot".into(),
                step_id: "edit".into(),
                snapshot_id,
                expected_after_hash,
            },
        )
        .unwrap_err();
    let events = fixture.events();
    let policy = events.last().unwrap();
    assert_eq!(policy.event_type, "policy_decision");
    assert_eq!(policy.payload["tool_id"], "restore_workspace_snapshot");
    assert_eq!(policy.payload["decision"], "allow");
    assert_eq!(
        fs::read(fixture.workspace.join("README.md")).unwrap(),
        b"after\n"
    );
    assert!(!error.to_string().contains("audit_seq"), "{error}");
    assert!(matches!(
        error,
        LoopControllerError::PolicyDenied {
            decision: PolicyDecision::Allow,
            audit_seq: None,
            ..
        }
    ));
}

#[test]
fn authorized_snapshot_restore_uses_policy_approval_and_side_effect_ledger() {
    let fixture = Fixture::new();
    let mut controller = fixture.controller();
    fixture
        .run_edit(
            &mut controller,
            &fixture.action("after\n"),
            "step-authorized-restore",
        )
        .unwrap();
    controller = controller.with_approval_store(ApprovalStore::open(
        fixture.workspace.join("approvals.jsonl"),
    ));
    let snapshot_id = fixture.snapshot_ids().pop().unwrap();
    let expected_after_hash = sha256(b"after\n");
    let capability = restore_capability(&snapshot_id, "README.md", &expected_after_hash);
    let request = ApprovalRequest::at(
        "restore-approval",
        fixture.goal.project_id.clone(),
        "loop-controller-snapshot",
        "task-controller-snapshot",
        "restore_workspace_snapshot",
        capability,
        "metadata_only",
        "restore one controller-bound workspace snapshot",
        Utc::now(),
        Utc::now() + Duration::minutes(15),
    )
    .unwrap();
    controller
        .approval_store()
        .unwrap()
        .submit(request)
        .unwrap();
    controller
        .approval_store()
        .unwrap()
        .resolve(
            "restore-approval",
            ApprovalDecision::Approve(ApprovalScope::Once),
        )
        .unwrap();

    let edit = controller
        .restore_workspace_snapshot_with_authorization(
            &ToolRegistry::baseline().unwrap(),
            &PolicyGate::new(),
            steerbox::loop_controller::RestoreApprovalContext {
                approval_request_id: "restore-approval".into(),
                project_id: fixture.goal.project_id.clone(),
                goal_id: fixture.goal.goal_id.clone(),
                task_run_id: "task-controller-snapshot".into(),
                loop_run_id: "loop-controller-snapshot".into(),
                step_id: "step-authorized-restore".into(),
                snapshot_id: snapshot_id.clone(),
                expected_after_hash,
            },
        )
        .unwrap();
    assert!(edit.changed);
    assert_eq!(
        fs::read(fixture.workspace.join("README.md")).unwrap(),
        b"before\n"
    );
    let ledger = SideEffectLedger::open(&fixture.side_effects)
        .read_all()
        .unwrap()
        .into_iter()
        .filter(|record| record.side_effect_id == format!("{snapshot_id}:restore"))
        .collect::<Vec<_>>();
    assert_eq!(
        ledger
            .iter()
            .map(|record| record.status.as_str())
            .collect::<Vec<_>>(),
        vec!["planned", "started", "completed"]
    );
    let events = fixture.events();
    assert!(events
        .iter()
        .any(|event| event.event_type == "policy_decision"));
    assert!(events
        .iter()
        .any(|event| event.event_type == "workspace_snapshot_restore_requested"));
    assert!(events
        .iter()
        .any(|event| event.event_type == "workspace_snapshot_restored"));
}

#[test]
fn snapshot_restore_without_matching_approval_does_not_modify_workspace() {
    let fixture = Fixture::new();
    let mut controller = fixture.controller();
    fixture
        .run_edit(
            &mut controller,
            &fixture.action("after\n"),
            "step-restore-needs-approval",
        )
        .unwrap();
    let snapshot_id = fixture.snapshot_ids().pop().unwrap();
    let result = controller.restore_workspace_snapshot_with_authorization(
        &ToolRegistry::baseline().unwrap(),
        &PolicyGate::new(),
        steerbox::loop_controller::RestoreApprovalContext {
            approval_request_id: "missing-approval".into(),
            project_id: fixture.goal.project_id.clone(),
            goal_id: fixture.goal.goal_id.clone(),
            task_run_id: "task-controller-snapshot".into(),
            loop_run_id: "loop-controller-snapshot".into(),
            step_id: "step-restore-needs-approval".into(),
            snapshot_id,
            expected_after_hash: sha256(b"after\n"),
        },
    );
    assert!(matches!(
        result,
        Err(steerbox::loop_controller::LoopControllerError::ApprovalRequired { .. })
    ));
    assert_eq!(
        fs::read(fixture.workspace.join("README.md")).unwrap(),
        b"after\n"
    );
    assert!(!SideEffectLedger::open(&fixture.side_effects)
        .read_all()
        .unwrap()
        .iter()
        .any(|record| record.tool_id == "restore_workspace_snapshot"));
}

#[test]
fn restore_ledger_preflight_failure_does_not_consume_approval_or_modify_workspace() {
    let fixture = Fixture::new();
    let mut controller = fixture.controller();
    fixture
        .run_edit(
            &mut controller,
            &fixture.action("after\n"),
            "step-restore-ledger-failure",
        )
        .unwrap();
    let snapshot_id = fixture.snapshot_ids().pop().unwrap();
    let expected_after_hash = sha256(b"after\n");
    let approval_store = ApprovalStore::open(fixture.workspace.join("approvals.jsonl"));
    controller = controller.with_approval_store(approval_store);
    let request = ApprovalRequest::at(
        "restore-ledger-failure",
        fixture.goal.project_id.clone(),
        "loop-controller-snapshot",
        "task-controller-snapshot",
        "restore_workspace_snapshot",
        restore_capability(&snapshot_id, "README.md", &expected_after_hash),
        "metadata_only",
        "restore one controller-bound workspace snapshot",
        Utc::now(),
        Utc::now() + Duration::minutes(15),
    )
    .unwrap();
    controller
        .approval_store()
        .unwrap()
        .submit(request)
        .unwrap();
    controller
        .approval_store()
        .unwrap()
        .resolve(
            "restore-ledger-failure",
            ApprovalDecision::Approve(ApprovalScope::Once),
        )
        .unwrap();

    fs::remove_file(&fixture.side_effects).unwrap();
    fs::create_dir(&fixture.side_effects).unwrap();
    let result = controller.restore_workspace_snapshot_with_authorization(
        &ToolRegistry::baseline().unwrap(),
        &PolicyGate::new(),
        steerbox::loop_controller::RestoreApprovalContext {
            approval_request_id: "restore-ledger-failure".into(),
            project_id: fixture.goal.project_id.clone(),
            goal_id: fixture.goal.goal_id.clone(),
            task_run_id: "task-controller-snapshot".into(),
            loop_run_id: "loop-controller-snapshot".into(),
            step_id: "step-restore-ledger-failure".into(),
            snapshot_id,
            expected_after_hash,
        },
    );
    assert!(matches!(
        result,
        Err(steerbox::loop_controller::LoopControllerError::AuditStore(
            _
        )) | Err(steerbox::loop_controller::LoopControllerError::WorkspaceToolExecution(_))
    ));
    assert_eq!(
        fs::read(fixture.workspace.join("README.md")).unwrap(),
        b"after\n"
    );
    assert_eq!(
        controller
            .approval_store()
            .unwrap()
            .latest("restore-ledger-failure")
            .unwrap()
            .status,
        steerbox::approval_contract::ApprovalStatus::Approved
    );
}

#[test]
fn restore_expired_approval_records_blocked_without_modifying_workspace() {
    let fixture = Fixture::new();
    let mut controller = fixture.controller();
    fixture
        .run_edit(
            &mut controller,
            &fixture.action("after\n"),
            "step-restore-expired-approval",
        )
        .unwrap();
    let snapshot_id = fixture.snapshot_ids().pop().unwrap();
    let expected_after_hash = sha256(b"after\n");
    let seed = ApprovalStore::open(fixture.workspace.join("seed-approvals.jsonl"));
    let now = Utc::now();
    let request = ApprovalRequest::at(
        "restore-expired-approval",
        fixture.goal.project_id.clone(),
        "loop-controller-snapshot",
        "task-controller-snapshot",
        "restore_workspace_snapshot",
        restore_capability(&snapshot_id, "README.md", &expected_after_hash),
        "metadata_only",
        "restore one controller-bound workspace snapshot",
        now,
        now + Duration::hours(1),
    )
    .unwrap();
    let mut pending = seed.submit(request).unwrap();
    let mut grant = seed
        .resolve(
            "restore-expired-approval",
            ApprovalDecision::Approve(ApprovalScope::Once),
        )
        .unwrap();
    // Replay a real grant after its deadline without racing the approval write.
    pending.request.created_at -= Duration::days(1);
    pending.request.expires_at -= Duration::days(1);
    grant.request = pending.request.clone();
    let approved_at = grant.resolved_at.unwrap() - Duration::days(1);
    grant.resolved_at = Some(approved_at);
    assert!(grant.request.created_at <= approved_at && approved_at < grant.request.expires_at);
    assert!(grant.request.expires_at < now);
    assert_eq!(grant.status, ApprovalStatus::Approved);
    assert_eq!(grant.scope, Some(ApprovalScope::Once));
    let ledger = fixture.workspace.join("approvals.jsonl");
    fs::write(
        &ledger,
        format!(
            "{}\n{}\n",
            serde_json::to_string(&pending).unwrap(),
            serde_json::to_string(&grant).unwrap()
        ),
    )
    .unwrap();
    let reopened = ApprovalStore::open(&ledger);
    assert_eq!(
        reopened.latest("restore-expired-approval"),
        Some(grant.clone())
    );
    controller = controller.with_approval_store(reopened);

    let result = controller.restore_workspace_snapshot_with_authorization(
        &ToolRegistry::baseline().unwrap(),
        &PolicyGate::new(),
        steerbox::loop_controller::RestoreApprovalContext {
            approval_request_id: "restore-expired-approval".into(),
            project_id: fixture.goal.project_id.clone(),
            goal_id: fixture.goal.goal_id.clone(),
            task_run_id: "task-controller-snapshot".into(),
            loop_run_id: "loop-controller-snapshot".into(),
            step_id: "step-restore-expired-approval".into(),
            snapshot_id: snapshot_id.clone(),
            expected_after_hash,
        },
    );
    grant.status = ApprovalStatus::Expired;
    assert_eq!(
        ApprovalStore::open(&ledger).read_all().unwrap(),
        vec![grant]
    );
    assert!(matches!(
        result,
        Err(steerbox::loop_controller::LoopControllerError::ApprovalRequired { .. })
    ));
    assert_eq!(
        fs::read(fixture.workspace.join("README.md")).unwrap(),
        b"after\n"
    );
    let events = fixture.events();
    let blocked = events
        .iter()
        .find(|event| event.event_type == "workspace_snapshot_restore_blocked")
        .expect("blocked restore event is recorded");
    assert_eq!(blocked.payload["reason"], "approval_not_consumed");
    assert_eq!(blocked.payload["snapshot_id"], snapshot_id);
    assert!(!serde_json::to_string(&blocked.payload)
        .unwrap()
        .contains("restore one controller-bound workspace snapshot"));
    assert!(SideEffectLedger::open(&fixture.side_effects)
        .read_all()
        .unwrap()
        .iter()
        .any(|record| {
            record.tool_id == "restore_workspace_snapshot" && record.status == "blocked"
        }));
    assert_eq!(
        restore_recovery_verdict(&fixture, &mut controller, ApprovalStatus::Expired),
        RecoveryVerdict::AuditReconciliationRequired
    );
}

#[test]
fn restore_snapshot_preflight_failure_does_not_consume_approval_or_start_ledger() {
    let fixture = Fixture::new();
    let mut controller = fixture.controller();
    fixture
        .run_edit(
            &mut controller,
            &fixture.action("after\n"),
            "step-restore-snapshot-failure",
        )
        .unwrap();
    let snapshot_id = fixture.snapshot_ids().pop().unwrap();
    let expected_after_hash = sha256(b"after\n");
    let approval_store = ApprovalStore::open(fixture.workspace.join("approvals.jsonl"));
    controller = controller.with_approval_store(approval_store);
    let request = ApprovalRequest::at(
        "restore-snapshot-failure",
        fixture.goal.project_id.clone(),
        "loop-controller-snapshot",
        "task-controller-snapshot",
        "restore_workspace_snapshot",
        restore_capability(&snapshot_id, "README.md", &expected_after_hash),
        "metadata_only",
        "restore one controller-bound workspace snapshot",
        Utc::now(),
        Utc::now() + Duration::minutes(15),
    )
    .unwrap();
    controller
        .approval_store()
        .unwrap()
        .submit(request)
        .unwrap();
    controller
        .approval_store()
        .unwrap()
        .resolve(
            "restore-snapshot-failure",
            ApprovalDecision::Approve(ApprovalScope::Once),
        )
        .unwrap();
    fs::write(
        fixture.snapshot_root.join(format!("{snapshot_id}.json")),
        b"not-json",
    )
    .unwrap();

    let result = controller.restore_workspace_snapshot_with_authorization(
        &ToolRegistry::baseline().unwrap(),
        &PolicyGate::new(),
        steerbox::loop_controller::RestoreApprovalContext {
            approval_request_id: "restore-snapshot-failure".into(),
            project_id: fixture.goal.project_id.clone(),
            goal_id: fixture.goal.goal_id.clone(),
            task_run_id: "task-controller-snapshot".into(),
            loop_run_id: "loop-controller-snapshot".into(),
            step_id: "step-restore-snapshot-failure".into(),
            snapshot_id,
            expected_after_hash,
        },
    );
    assert!(matches!(
        result,
        Err(steerbox::loop_controller::LoopControllerError::WorkspaceSnapshot(_))
    ));
    assert_eq!(
        controller
            .approval_store()
            .unwrap()
            .latest("restore-snapshot-failure")
            .unwrap()
            .status,
        steerbox::approval_contract::ApprovalStatus::Approved
    );
    assert_eq!(
        fs::read(fixture.workspace.join("README.md")).unwrap(),
        b"after\n"
    );
    assert!(!SideEffectLedger::open(&fixture.side_effects)
        .read_all()
        .unwrap()
        .iter()
        .any(|record| record.tool_id == "restore_workspace_snapshot"));
}

fn physical_restore_with_failed_audit() -> (Fixture, ReadOnlyLoopController) {
    use std::thread;
    use std::time::{Duration, Instant};

    let fixture = Fixture::new();
    let mut controller = fixture.controller();
    fixture
        .run_edit(
            &mut controller,
            &fixture.action("after\n"),
            "step-restore-audit-uncertain",
        )
        .unwrap();
    let snapshot_id = fixture.snapshot_ids().pop().unwrap();
    controller = fixture.with_restore_approval(
        controller,
        "restore-audit-uncertain",
        &snapshot_id,
        &sha256(b"after\n"),
    );
    let event_path = fixture.events.clone();
    let backup_path = fixture.events.with_extension("jsonl.before-uncertain");
    let watcher_backup_path = backup_path.clone();
    let watcher = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(contents) = fs::read(&event_path) {
                if contents
                    .windows(b"workspace_snapshot_restore_requested".len())
                    .any(|window| window == b"workspace_snapshot_restore_requested")
                {
                    fs::rename(&event_path, &watcher_backup_path).unwrap();
                    fs::create_dir(&event_path).unwrap();
                    return true;
                }
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::yield_now();
        }
    });

    let result = fixture.restore_authorized(
        &mut controller,
        "restore-audit-uncertain",
        "step-restore-audit-uncertain",
        &snapshot_id,
        &sha256(b"after\n"),
    );
    assert!(
        watcher.join().unwrap(),
        "restore request event was not observed"
    );
    assert!(matches!(
        result,
        Err(
            steerbox::loop_controller::LoopControllerError::WorkspaceSnapshotAuditUncertain {
                status: steerbox::audit_store::SideEffectAuditStatus::Uncertain
            }
        )
    ));
    assert_eq!(
        fs::read(fixture.workspace.join("README.md")).unwrap(),
        b"before\n"
    );
    let request_log = fs::read_to_string(&backup_path).unwrap();
    assert!(request_log.contains("workspace_snapshot_restore_requested"));
    // Remove only the injected obstruction and put the original journal back.
    fs::remove_dir(&fixture.events).unwrap();
    fs::rename(backup_path, &fixture.events).unwrap();
    (fixture, controller)
}

#[test]
fn physical_restore_with_restored_event_failure_returns_side_effect_uncertain() {
    let (fixture, _) = physical_restore_with_failed_audit();
    assert!(!fixture
        .events()
        .iter()
        .any(|event| event.event_type == "workspace_snapshot_restored"));
}

#[test]
fn pause_or_cancel_after_restore_audit_failure_waits_for_human() {
    use steerbox::loop_controller::LoopControllerError;
    use steerbox::user_command_inbox::CommandStatus;

    for kind in [CommandKind::Pause, CommandKind::Cancel] {
        let (fixture, controller) = physical_restore_with_failed_audit();
        let prefix = fs::read(&fixture.events).unwrap();
        let inbox = UserCommandInbox::open(fixture._dir.path().join("commands.jsonl"));
        let mut controller = controller.with_command_inbox(inbox.clone());
        let id = "interrupt-after-restore";
        inbox
            .submit(
                UserCommand::new(
                    id,
                    "operator",
                    &fixture.goal.project_id,
                    &fixture.goal.goal_id,
                    "task-controller-snapshot",
                    "loop-controller-snapshot",
                    kind,
                    "restore-boundary",
                    serde_json::json!({}),
                )
                .unwrap(),
            )
            .unwrap();

        assert!(matches!(
            controller.complete(),
            Err(LoopControllerError::InterruptWaitingHuman)
        ));
        assert_eq!(
            inbox.latest(id).unwrap().status,
            CommandStatus::WaitingHuman
        );
        assert!(fs::read(&fixture.events).unwrap().starts_with(&prefix));
        let events = fixture.events();
        let mut interrupts = events.iter().filter(|e| e.payload["command_id"] == id);
        let request = interrupts.next().unwrap();
        let waiting = interrupts.next().unwrap();
        assert_eq!(request.event_type, "interrupt_requested");
        assert_eq!(request.payload["kind"], serde_json::json!(kind));
        assert_eq!(waiting.event_type, "side_effect_uncertain");
        assert_eq!(waiting.payload["status"], "waiting_human");
        assert_eq!(waiting.payload["safe_boundary"], "human_required");
        assert_eq!(
            waiting.payload["side_effect_state"],
            "side_effect_uncertain"
        );
        assert!(!events.iter().any(|e| matches!(
            e.event_type.as_str(),
            "interrupt_applied" | "user_command_applied" | "loop_paused" | "loop_cancelled"
        )));
        assert_eq!(
            fs::read(fixture.workspace.join("README.md")).unwrap(),
            b"before\n"
        );
    }
}
