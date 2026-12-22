use std::fs;
use steerbox::approval_contract::{ApprovalDecision, ApprovalScope, ApprovalStore};
use steerbox::domain::{GoalContract, HumanSteeringMode, LoopBudget, LoopStatus};
use steerbox::event_log::EventLog;
use steerbox::loop_controller::{LoopControllerError, ReadOnlyLoopController};
use steerbox::model_contracts::{ActionPathScope, ModelActionEnvelope, VerificationContract};
use steerbox::policy_gate::PolicyGate;
use steerbox::tool_executor::{ReadOnlyToolExecutor, WorkspaceToolExecutor};
use steerbox::tool_registry::ToolRegistry;

fn controller(root: &std::path::Path) -> ReadOnlyLoopController {
    controller_without_approvals(root)
        .with_approval_store(ApprovalStore::open(root.join("approvals.jsonl")))
}

fn controller_without_approvals(root: &std::path::Path) -> ReadOnlyLoopController {
    let mut goal = GoalContract::new(
        "goal",
        "project",
        "edit project",
        vec![".".into()],
        vec![],
        vec!["verified".into()],
    );
    goal.human_steering_mode = HumanSteeringMode::HumanInTheLoop;
    ReadOnlyLoopController::start(
        EventLog::open(root.join("events.jsonl")).unwrap(),
        goal,
        "loop",
        "task",
        LoopBudget::new(20, 0, 0, 1, 0, 20, 1, 1),
    )
    .unwrap()
    .with_checkpoint_store(root.join("checkpoints.jsonl"))
    .with_audit_stores(root.join("traces.jsonl"), root.join("side-effects.jsonl"))
}

fn action(root: &std::path::Path) -> ModelActionEnvelope {
    ModelActionEnvelope {
        schema_version: 1,
        action_id: "edit-1".into(),
        tool_id: "edit_markdown".into(),
        parameters: serde_json::json!({"path": "README.md", "expected": "before", "replacement": "after"}),
        path_scope: ActionPathScope {
            root: root.display().to_string(),
            allowed_paths: vec!["README.md".into()],
        },
        verification: VerificationContract {
            verifier_tool_id: "markdown_link_check".into(),
            parameters: serde_json::json!({"path":"README.md"}),
        },
    }
}

fn edit(
    controller: &mut ReadOnlyLoopController,
    root: &std::path::Path,
    action: &ModelActionEnvelope,
) -> Result<steerbox::tool_executor::ToolCallOutput, LoopControllerError> {
    controller.execute_workspace_edit_action(
        &ToolRegistry::baseline().unwrap(),
        &PolicyGate::new(),
        &WorkspaceToolExecutor,
        &ReadOnlyToolExecutor,
        root,
        action,
        "step-1",
        false,
    )
}

fn pending_id(
    result: Result<steerbox::tool_executor::ToolCallOutput, LoopControllerError>,
) -> String {
    match result {
        Err(LoopControllerError::ApprovalRequired { request_id }) => request_id,
        other => panic!("expected pending approval, got {other:?}"),
    }
}

#[test]
fn approval_retry_is_stable_and_does_not_repeat_pending_event() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("README.md"), "before").unwrap();
    let mut controller = controller(dir.path());
    let action = action(dir.path());
    let id = pending_id(edit(&mut controller, dir.path(), &action));
    assert_eq!(id, pending_id(edit(&mut controller, dir.path(), &action)));
    assert_eq!(
        fs::read_to_string(dir.path().join("README.md")).unwrap(),
        "before"
    );
    assert_eq!(controller.status(), LoopStatus::Running);
    let events = EventLog::open(dir.path().join("events.jsonl"))
        .unwrap()
        .read_all()
        .unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type == "human_intervention_required")
            .count(),
        1
    );
    let approvals = fs::read_to_string(dir.path().join("approvals.jsonl")).unwrap();
    assert!(!approvals.contains("replacement"));
    assert!(!approvals.contains("before"));
    assert!(!approvals.contains("after"));
}

#[test]
fn approved_edit_executes_but_changed_payload_does_not_reuse_approval() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("README.md"), "before").unwrap();
    let mut controller = controller(dir.path());
    let action = action(dir.path());
    let id = pending_id(edit(&mut controller, dir.path(), &action));
    controller
        .approval_store()
        .unwrap()
        .resolve(&id, ApprovalDecision::Approve(ApprovalScope::Once))
        .unwrap();
    let mut changed = action.clone();
    changed.parameters["replacement"] = serde_json::json!("different");
    assert!(edit(&mut controller, dir.path(), &changed).is_err());
    assert_eq!(
        fs::read_to_string(dir.path().join("README.md")).unwrap(),
        "before"
    );
    edit(&mut controller, dir.path(), &action).unwrap();
    assert_eq!(
        fs::read_to_string(dir.path().join("README.md")).unwrap(),
        "after"
    );
}

#[test]
fn rejected_request_stays_denied_and_independent_observation_can_continue() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("README.md"), "before").unwrap();
    let mut controller = controller(dir.path());
    let action = action(dir.path());
    let id = pending_id(edit(&mut controller, dir.path(), &action));
    controller
        .approval_store()
        .unwrap()
        .resolve(&id, ApprovalDecision::Reject)
        .unwrap();
    assert!(matches!(
        edit(&mut controller, dir.path(), &action),
        Err(LoopControllerError::PolicyDenied { .. })
    ));
    controller
        .run_observation("unrelated", "metadata observation")
        .unwrap();
    assert_eq!(controller.status(), LoopStatus::Running);
}

#[test]
fn approval_survives_reopen_but_cannot_override_hard_block() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("README.md"), "before").unwrap();
    let mut first = controller(dir.path());
    let action = action(dir.path());
    let id = pending_id(edit(&mut first, dir.path(), &action));
    drop(first);
    ApprovalStore::open(dir.path().join("approvals.jsonl"))
        .resolve(&id, ApprovalDecision::Approve(ApprovalScope::Once))
        .unwrap();
    let mut goal = GoalContract::new(
        "goal",
        "project",
        "edit project",
        vec![".".into()],
        vec![],
        vec!["verified".into()],
    );
    goal.human_steering_mode = HumanSteeringMode::HumanInTheLoop;
    goal.forbidden_tools.push("edit_markdown".into());
    let mut blocked = ReadOnlyLoopController::start(
        EventLog::open(dir.path().join("events.jsonl")).unwrap(),
        goal,
        "loop",
        "task",
        LoopBudget::new(20, 0, 0, 1, 0, 20, 1, 1),
    )
    .unwrap()
    .with_approval_store(ApprovalStore::open(dir.path().join("approvals.jsonl")));
    assert!(matches!(
        edit(&mut blocked, dir.path(), &action),
        Err(LoopControllerError::PolicyDenied {
            decision: steerbox::policy_gate::PolicyDecision::Block,
            ..
        })
    ));
    assert_eq!(
        blocked
            .approval_store()
            .unwrap()
            .latest(&id)
            .unwrap()
            .status,
        steerbox::approval_contract::ApprovalStatus::Approved
    );
    drop(blocked);
    let mut resumed = controller(dir.path());
    edit(&mut resumed, dir.path(), &action).unwrap();
    assert_eq!(
        fs::read_to_string(dir.path().join("README.md")).unwrap(),
        "after"
    );
}

#[test]
fn scoped_grant_does_not_leave_a_new_pending_request() {
    for scope in [ApprovalScope::Session, ApprovalScope::Task] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("README.md"), "before").unwrap();
        let mut first = controller(root);
        let edit_action = action(root);
        let id = pending_id(edit(&mut first, root, &edit_action));
        let mut grant = first.approval_store().unwrap().latest(&id).unwrap().request;
        grant.request_id = "prior-grant".into();
        let state = tempfile::tempdir().unwrap();
        let path = state.path().join("approvals.jsonl");
        let store = ApprovalStore::open(&path);
        store.submit(grant).unwrap();
        let approved = store
            .resolve("prior-grant", ApprovalDecision::Approve(scope))
            .unwrap();
        let mut next = controller(state.path());
        edit(&mut next, root, &edit_action).unwrap();
        assert_eq!(fs::read_to_string(root.join("README.md")).unwrap(), "after");
        assert_eq!(
            ApprovalStore::open(path).read_all().unwrap(),
            vec![approved]
        );
    }
}

#[test]
fn expired_pending_retry_after_reopen_is_denied() {
    check_expired_retry(false);
}

mod reject_action {
    use super::*;
    use serde_json::json;
    use std::path::Path;
    use steerbox::approval_contract::ApprovalStatus;
    use steerbox::domain::EventEnvelope;
    use steerbox::user_command_inbox::{
        CommandKind, CommandPoller, CommandStatus, ReadCommandReader, UserCommand, UserCommandInbox,
    };

    fn command(id: &str, target: &str, version: u64) -> UserCommand {
        let mut command = UserCommand::new(
            id,
            "operator",
            "project",
            "goal",
            "task",
            "loop",
            CommandKind::RejectAction,
            id,
            json!({"approval_request_id": target}),
        )
        .unwrap();
        command.expected_object_version = Some(version);
        command
    }

    fn events(root: &Path) -> Vec<EventEnvelope> {
        EventLog::open(root.join("events.jsonl"))
            .unwrap()
            .read_all()
            .unwrap()
    }

    #[track_caller]
    fn apply(
        controller: &mut ReadOnlyLoopController,
        root: &Path,
        command: &UserCommand,
        expected: CommandStatus,
    ) {
        let before = events(root).len();
        let ledger = root.join("approvals.jsonl");
        let original = fs::read(&ledger).unwrap();
        let budget = controller.budget().clone();
        let status = controller.status();
        let line = format!("{}\n", serde_json::to_string(command).unwrap());
        let mut poller = CommandPoller::new(ReadCommandReader::new(line.as_bytes()));
        let result = controller.poll_and_apply_commands(&mut poller, 1).unwrap();
        let inbox = UserCommandInbox::open(root.join("commands.jsonl"));
        let id = command.command_id.as_str();
        assert_eq!(inbox.latest(id).unwrap().status, expected, "{id}");
        assert_eq!(controller.status(), status);
        assert_eq!(controller.budget(), &budget);
        let history = events(root);
        let chain = &history[before..];
        for event in chain {
            assert_eq!(event.payload["command_id"], id);
            assert_eq!(event.project_id.as_deref(), Some("project"));
            assert_eq!(event.loop_run_id.as_deref(), Some("loop"));
            assert_eq!(event.task_run_id.as_deref(), Some("task"));
        }
        let kinds: Vec<_> = chain.iter().map(|e| e.event_type.as_str()).collect();
        if expected != CommandStatus::Applied {
            assert_eq!((result.applied_count, result.rejected_count), (0, 1));
            assert_eq!(kinds, ["user_command_rejected"]);
            let reason = if expected == CommandStatus::Conflict {
                "version conflict"
            } else {
                "action rejection target unavailable"
            };
            assert_eq!(chain[0].payload["reason"], reason);
            assert_eq!(fs::read(ledger).unwrap(), original);
            return;
        }

        assert_eq!((result.applied_count, result.rejected_count), (1, 0));
        assert_eq!(
            kinds,
            [
                "interrupt_requested",
                "action_rejected",
                "interrupt_applied",
                "user_command_applied",
            ]
        );
        let target = command.payload["approval_request_id"].as_str().unwrap();
        let interrupt = chain[0].payload["interrupt_id"].as_str().unwrap();
        assert!(!interrupt.trim().is_empty());
        assert_eq!(chain[0].payload["kind"], "reject_action");
        assert_eq!(chain[0].payload["approval_request_id"], target);
        assert_eq!(chain[1].local_event_id(), format!("{id}:action_rejected"));
        assert_eq!(
            chain[1].payload,
            json!({"command_id": id, "interrupt_id": interrupt, "approval_request_id": target})
        );
        assert_eq!(chain[2].payload["interrupt_id"], interrupt);
        assert_eq!(chain[2].payload["kind"], "reject_action");
        assert_eq!(chain[3].payload["command_kind"], "reject_action");
        assert_eq!(
            ApprovalStore::open(ledger).latest(target).unwrap().status,
            ApprovalStatus::Rejected
        );
    }

    #[test]
    fn pending_edit_is_rejected_once_without_writing_or_charging_and_observation_continues() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("README.md"), "before").unwrap();
        let inbox = UserCommandInbox::open(root.join("commands.jsonl"));
        let mut controller = controller(root).with_command_inbox(inbox.clone());
        let edit_action = action(root);
        let id = pending_id(edit(&mut controller, root, &edit_action));
        let budget = controller.budget().clone();
        let reject = command("reject", &id, 1);
        apply(&mut controller, root, &reject, CommandStatus::Applied);
        assert_eq!(inbox.submit(reject).unwrap().status, CommandStatus::Applied);
        // A fresh command at the same version must reach the now-terminal approval.
        let repeat = command("repeat", &id, 1);
        apply(&mut controller, root, &repeat, CommandStatus::Rejected);
        assert!(matches!(
            edit(&mut controller, root, &edit_action),
            Err(LoopControllerError::PolicyDenied { .. })
        ));
        assert_eq!(controller.budget(), &budget);
        assert_eq!(
            fs::read_to_string(root.join("README.md")).unwrap(),
            "before"
        );
        assert!(!events(root)
            .iter()
            .any(|e| e.event_type == "file_change_recorded"));
        controller
            .run_observation("unrelated", "metadata observation")
            .unwrap();
        assert_eq!(controller.status(), LoopStatus::Running);
        assert_eq!(controller.budget().steps_used, budget.steps_used + 1);
    }

    #[test]
    fn paused_rejection_checks_version_and_does_not_resume() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("README.md"), "before").unwrap();
        let inbox = UserCommandInbox::open(root.join("commands.jsonl"));
        let mut controller = controller(root).with_command_inbox(inbox.clone());
        let id = pending_id(edit(&mut controller, root, &action(root)));
        let mut pause = command("pause", &id, 1);
        pause.command_kind = CommandKind::Pause;
        pause.payload = json!({});
        inbox.submit(pause).unwrap();
        assert!(matches!(
            controller.run_observation("hold", "hold"),
            Err(LoopControllerError::Paused)
        ));
        assert_eq!(controller.status(), LoopStatus::Paused);
        for (name, version, expected) in [
            ("stale", 1, CommandStatus::Conflict),
            ("reject", 2, CommandStatus::Applied),
            ("repeat", 2, CommandStatus::Rejected),
        ] {
            let reject = command(name, &id, version);
            apply(&mut controller, root, &reject, expected);
        }
        assert!(matches!(
            controller.run_observation("still-held", "hold"),
            Err(LoopControllerError::Paused)
        ));
        assert_eq!(
            fs::read_to_string(root.join("README.md")).unwrap(),
            "before"
        );
    }

    #[test]
    fn malformed_payloads_and_unknown_targets_leave_the_edit_pending() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("README.md"), "before").unwrap();
        let inbox = UserCommandInbox::open(root.join("commands.jsonl"));
        let mut controller = controller(root).with_command_inbox(inbox);
        let id = pending_id(edit(&mut controller, root, &action(root)));
        for (name, payload) in [
            ("missing", json!({})),
            ("scalar", json!(id)),
            ("number", json!({"approval_request_id": 1})),
            ("blank", json!({"approval_request_id": " "})),
            ("unknown", json!({"approval_request_id": "unknown"})),
            ("extra", json!({"approval_request_id": id, "extra": true})),
        ] {
            let mut invalid = command(name, &id, 1);
            invalid.payload = payload;
            apply(&mut controller, root, &invalid, CommandStatus::Rejected);
        }
        let valid = command("valid", &id, 1);
        apply(&mut controller, root, &valid, CommandStatus::Applied);
    }

    #[test]
    fn foreign_and_approved_requests_cannot_be_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("README.md"), "before").unwrap();
        let inbox = UserCommandInbox::open(root.join("commands.jsonl"));
        let mut controller = controller(root).with_command_inbox(inbox);
        let id = pending_id(edit(&mut controller, root, &action(root)));
        let store = ApprovalStore::open(root.join("approvals.jsonl"));
        let request = store.latest(&id).unwrap().request;
        for (name, project, session, task) in [
            ("wrong-project", "other", "loop", "task"),
            ("wrong-session", "project", "other", "task"),
            ("wrong-task", "project", "loop", "other"),
        ] {
            let mut foreign = request.clone();
            foreign.request_id = format!("{id}:{name}");
            foreign.project_id = project.into();
            foreign.session_id = session.into();
            foreign.task_run_id = task.into();
            let reject = command(name, &foreign.request_id, 1);
            store.submit(foreign).unwrap();
            apply(&mut controller, root, &reject, CommandStatus::Rejected);
        }
        let approved = store
            .resolve(&id, ApprovalDecision::Approve(ApprovalScope::Once))
            .unwrap();
        let reject = command("approved", &id, 1);
        apply(&mut controller, root, &reject, CommandStatus::Rejected);
        assert_eq!(store.latest(&id), Some(approved));
    }

    #[test]
    fn missing_store_does_not_fall_back_to_an_adjacent_approval_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("README.md"), "before").unwrap();
        let mut first = controller(root);
        let id = pending_id(edit(&mut first, root, &action(root)));
        drop(first);
        let inbox = UserCommandInbox::open(root.join("commands.jsonl"));
        let mut next = controller_without_approvals(root).with_command_inbox(inbox);
        let reject = command("no-store", &id, 1);
        apply(&mut next, root, &reject, CommandStatus::Rejected);
    }
}

mod pending_notice {
    use super::*;
    use steerbox::domain::EventEnvelope;

    struct Fixture {
        workspace: tempfile::TempDir,
        state: tempfile::TempDir,
        notice: EventEnvelope,
        id: String,
    }

    impl Fixture {
        fn new() -> Self {
            let workspace = tempfile::tempdir().unwrap();
            let seed = tempfile::tempdir().unwrap();
            let state = tempfile::tempdir().unwrap();
            let root = workspace.path();
            fs::write(root.join("README.md"), "before").unwrap();
            let mut first = controller(seed.path());
            let id = pending_id(edit(&mut first, root, &action(root)));
            drop(first);

            // Model a restart with the original approval but no notification.
            fs::copy(
                seed.path().join("approvals.jsonl"),
                state.path().join("approvals.jsonl"),
            )
            .unwrap();
            let notice = EventLog::open(seed.path().join("events.jsonl"))
                .unwrap()
                .read_all()
                .unwrap()
                .into_iter()
                .find(|event| event.event_type == "human_intervention_required")
                .unwrap();
            assert_eq!(notice.event_id, format!("{id}:pending"));
            Self {
                workspace,
                state,
                notice,
                id,
            }
        }

        fn ledger(&self) -> Vec<u8> {
            fs::read(self.state.path().join("approvals.jsonl")).unwrap()
        }

        fn retry(&self) -> Result<steerbox::tool_executor::ToolCallOutput, LoopControllerError> {
            let root = self.workspace.path();
            let mut reopened = controller(self.state.path());
            let result = edit(&mut reopened, root, &action(root));
            assert_eq!(
                fs::read_to_string(root.join("README.md")).unwrap(),
                "before"
            );
            assert_eq!(fs::read_dir(root).unwrap().count(), 1);
            result
        }

        fn notices(&self) -> Vec<EventEnvelope> {
            let events = EventLog::open(self.state.path().join("events.jsonl"))
                .unwrap()
                .read_all()
                .unwrap();
            assert!(!events
                .iter()
                .any(|e| e.event_type == "file_change_recorded"));
            events
                .into_iter()
                .filter(|e| {
                    e.event_type == "human_intervention_required"
                        || e.event_id == self.notice.event_id
                })
                .collect()
        }
    }

    #[test]
    fn missing_notice_is_reissued_once_across_restarts_without_extending_deadline() {
        let fixture = Fixture::new();
        let original = fixture.ledger();
        for _ in 0..2 {
            assert_eq!(pending_id(fixture.retry()), fixture.id);
            assert_eq!(fixture.ledger(), original);
            let notices = fixture.notices();
            assert_eq!(notices.len(), 1);
            let notice = &notices[0];
            assert_eq!(notice.event_id, fixture.notice.event_id);
            assert_eq!(notice.event_type, fixture.notice.event_type);
            assert_eq!(notice.project_id, fixture.notice.project_id);
            assert_eq!(notice.goal_id, fixture.notice.goal_id);
            assert_eq!(notice.loop_run_id, fixture.notice.loop_run_id);
            assert_eq!(notice.task_run_id, fixture.notice.task_run_id);
            assert_eq!(notice.payload["approval_request_id"], fixture.id);
            assert_eq!(notice.payload["tool_id"], "edit_markdown");
            assert_eq!(notice.payload["status"], "pending_human");
        }
    }

    #[test]
    fn conflicting_task_for_same_notice_id_fails_closed_after_restart() {
        let fixture = Fixture::new();
        let original = fixture.ledger();
        let mut conflict = fixture.notice.clone();
        conflict.task_run_id = Some("other-task".into());
        EventLog::open(fixture.state.path().join("events.jsonl"))
            .unwrap()
            .append(conflict)
            .unwrap();
        assert!(matches!(
            fixture.retry(),
            Err(LoopControllerError::EventLog(_))
        ));
        assert_eq!(fixture.ledger(), original);
        let notices = fixture.notices();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].event_id, fixture.notice.event_id);
        assert_eq!(notices[0].task_run_id.as_deref(), Some("other-task"));
    }

    #[test]
    fn rejected_request_does_not_reissue_missing_notice_after_restart() {
        let fixture = Fixture::new();
        ApprovalStore::open(fixture.state.path().join("approvals.jsonl"))
            .resolve(&fixture.id, ApprovalDecision::Reject)
            .unwrap();
        let rejected = fixture.ledger();
        assert!(matches!(
            fixture.retry(),
            Err(LoopControllerError::PolicyDenied { .. })
        ));
        assert_eq!(fixture.ledger(), rejected);
        assert!(fixture.notices().is_empty());
    }
}

#[test]
fn expired_approved_retry_after_reopen_is_denied() {
    check_expired_retry(true);
}

fn check_expired_retry(approved: bool) {
    use chrono::{Duration, Utc};
    use steerbox::approval_contract::ApprovalStatus;

    let seed = tempfile::tempdir().unwrap();
    fs::write(seed.path().join("README.md"), "before").unwrap();
    let mut first = controller(seed.path());
    // The approval fingerprint includes the action's absolute workspace path.
    let edit_action = action(seed.path());
    let id = pending_id(edit(&mut first, seed.path(), &edit_action));
    let store = first.approval_store().unwrap();
    let mut pending = store.latest(&id).unwrap();
    let now = Utc::now();
    pending.request.created_at = now - Duration::minutes(20);
    pending.request.expires_at = now - Duration::minutes(5);
    let mut history = format!("{}\n", serde_json::to_string(&pending).unwrap());
    let mut expected = if approved {
        let mut grant = store
            .resolve(&id, ApprovalDecision::Approve(ApprovalScope::Once))
            .unwrap();
        grant.request = pending.request.clone();
        grant.resolved_at = Some(now - Duration::minutes(15));
        history.push_str(&format!("{}\n", serde_json::to_string(&grant).unwrap()));
        grant
    } else {
        pending
    };
    drop(first);

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let ledger = root.join("approvals.jsonl");
    fs::write(&ledger, history).unwrap();
    let mut reopened = controller(root);
    assert_eq!(
        reopened.approval_store().unwrap().latest(&id).as_ref(),
        Some(&expected)
    );
    let result = edit(&mut reopened, seed.path(), &edit_action);
    assert!(
        matches!(result, Err(LoopControllerError::PolicyDenied { .. })),
        "expected PolicyDenied for {:?}, got {result:?}",
        expected.status
    );
    expected.status = ApprovalStatus::Expired;
    assert_eq!(
        ApprovalStore::open(&ledger).read_all().unwrap(),
        vec![expected]
    );
    assert_eq!(
        fs::read_to_string(seed.path().join("README.md")).unwrap(),
        "before"
    );
    let events = EventLog::open(root.join("events.jsonl"))
        .unwrap()
        .read_all()
        .unwrap();
    assert!(!events.iter().any(|event| matches!(
        event.event_type.as_str(),
        "human_intervention_required" | "file_change_recorded"
    )));
    reopened
        .run_observation("unrelated", "metadata observation")
        .unwrap();
    assert_eq!(reopened.status(), LoopStatus::Running);
}
