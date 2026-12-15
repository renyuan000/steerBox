#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use steerbox::domain::{GoalContract, LoopBudget, ToolCallRecord};
use steerbox::event_log::EventLog;
use steerbox::loop_controller::ReadOnlyLoopController;
use steerbox::policy_gate::PolicyGate;
use steerbox::recovery_input::{RecoveryInputPaths, RecoverySource, RecoveryVerdict};
use steerbox::tool_call_store::ToolCallRecordStore;
use steerbox::tool_executor::{ReadOnlyToolExecutor, ToolCallInput};
use steerbox::tool_registry::ToolRegistry;

#[track_caller]
fn check_calls(edit: impl FnOnce(&mut Vec<ToolCallRecord>), expected: RecoveryVerdict) {
    let root = tempfile::tempdir().unwrap();
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let events = root.path().join("events.jsonl");
    let calls = root.path().join("tool-calls.jsonl");
    let mut goal = GoalContract::new(
        "goal",
        "project",
        "inspect repository",
        vec![".".into()],
        vec![],
        vec!["git status".into()],
    );
    goal.allowed_tools = vec!["git_status".into()];
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(&events).unwrap(),
        goal,
        "loop",
        "task-run",
        LoopBudget::new(2, 2, 2, 2, 0, 2, 2, 2),
    )
    .unwrap()
    .with_tool_call_store(ToolCallRecordStore::open(&calls).unwrap());
    let registry = ToolRegistry::baseline().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    for _ in 0..2 {
        controller
            .execute_read_only_tool(
                &registry,
                &PolicyGate::new(),
                &ReadOnlyToolExecutor,
                workspace.path(),
                ToolCallInput {
                    tool_id: "git_status".into(),
                    arguments: serde_json::json!({}),
                },
                "same-step",
            )
            .expect("repeated read-only tool completes");
    }

    let mut rows = ToolCallRecordStore::open(&calls)
        .unwrap()
        .read_page(0, 10)
        .unwrap();
    assert_eq!(rows.len(), 4);
    for pair in rows.chunks_exact(2) {
        assert_eq!(pair[0].status, "started");
        assert_eq!(pair[1].status, "completed");
        assert_eq!(pair[0].tool_call_id, pair[1].tool_call_id);
    }
    assert_ne!(rows[0].tool_call_id, rows[2].tool_call_id);

    // Keep the controller's events intact and capture the edited ledger boundary.
    edit(&mut rows);
    let ledger = root.path().join("recovery-calls.jsonl");
    let store = ToolCallRecordStore::open(&ledger).unwrap();
    for row in &rows {
        store.append(row).unwrap();
    }
    let paths =
        RecoveryInputPaths::events_only(events).with_source(RecoverySource::ToolCalls, ledger);
    let input = controller.capture_recovery_input(&paths).unwrap();
    let assessment = input.assess(&paths);
    assert!(!assessment.resume_authorized);
    assert!(!assessment.complete_recovery_coverage);
    assert_eq!(assessment.verdict, expected);
}

#[test]
fn same_step_completed_twice_requires_reconciliation() {
    check_calls(|_| {}, RecoveryVerdict::AuditReconciliationRequired);
}

#[test]
fn missing_second_terminal_is_pending() {
    check_calls(|rows| rows.truncate(3), RecoveryVerdict::PendingAudit);
}

#[test]
fn missing_second_call_pair_is_pending() {
    check_calls(|rows| rows.truncate(2), RecoveryVerdict::PendingAudit);
}

#[test]
fn failed_terminal_against_completed_event_is_inconsistent() {
    check_calls(
        |rows| rows[3].status = "failed".into(),
        RecoveryVerdict::InconsistentState,
    );
}

#[test]
fn forged_call_id_on_both_rows_is_inconsistent() {
    check_calls(
        |rows| {
            let forged = "loop:tool:9999:same-step:git_status";
            rows[2].tool_call_id = forged.into();
            rows[3].tool_call_id = forged.into();
        },
        RecoveryVerdict::InconsistentState,
    );
}

#[test]
fn forged_effect_class_on_both_rows_conflicts_with_request() {
    check_calls(
        |rows| {
            rows[2].side_effect_class = "workspace_write".into();
            rows[3].side_effect_class = "workspace_write".into();
        },
        RecoveryVerdict::InconsistentState,
    );
}

#[test]
fn duplicate_terminal_is_inconsistent() {
    check_calls(
        |rows| rows.push(rows[3].clone()),
        RecoveryVerdict::InconsistentState,
    );
}

#[test]
fn duplicate_start_is_inconsistent() {
    check_calls(
        |rows| rows.insert(2, rows[2].clone()),
        RecoveryVerdict::InconsistentState,
    );
}

#[test]
fn terminal_before_start_is_inconsistent() {
    check_calls(|rows| rows.swap(2, 3), RecoveryVerdict::InconsistentState);
}

#[test]
fn conflicting_terminal_identity_is_inconsistent() {
    check_calls(
        |rows| rows[3].task_run_id = "other-task".into(),
        RecoveryVerdict::InconsistentState,
    );
}
