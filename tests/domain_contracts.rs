use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};
use steerbox::domain::{
    BoardColumn, BudgetKind, EventEnvelope, EventEnvelopeError, FailureCategory, GoalContract,
    GoalRevision, HumanSteeringMode, LessonCandidate, LoopBudget, LoopRun, LoopStep,
    LoopStepStatus, NoProgressTracker, PlanExecutionStage, PlanExecutionState, PlanRevision,
    RevisionError, RevisionStatus, RiskLevel, Task, TaskState, ToolCallRecord, ToolUseErrorEvent,
};
use steerbox::event_log::EventLog;
use steerbox::runtime_config::{ConfigError, RuntimeConfig};

fn test_data_dir(label: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock is after epoch")
        .as_nanos();
    PathBuf::from(format!("/temp/steerbox/test-{label}-{nonce}"))
}

#[test]
fn goal_scope_rejects_traversal_and_absolute_paths() {
    let goal = GoalContract::new("g", "p", "docs", vec!["docs".into()], vec![], vec![]);
    for path in [
        "../docs/a.md",
        "docs/../../a.md",
        "/docs/a.md",
        "docs\\a.md",
    ] {
        assert!(!goal.is_within_scope(path), "unsafe path allowed: {path}");
    }
    assert!(goal.is_within_scope("./docs/a.md"));
    assert!(!goal.is_within_scope("docs-other/a.md"));
}

#[test]
fn goal_root_scope_excludes_named_subtrees() {
    let goal = GoalContract::new(
        "g",
        "p",
        "docs",
        vec![".".into()],
        vec!["private".into()],
        vec![],
    );
    assert!(goal.is_within_scope("docs/a.md"));
    assert!(!goal.is_within_scope("private/a.md"));
    assert!(!goal.is_within_scope("../a.md"));
}

#[test]
fn event_envelope_serializes_contract_fields_without_secret_payloads() {
    let event = EventEnvelope::new(
        "goal",
        "event-1",
        "goal_created",
        "goal-1",
        "correlation-1",
        serde_json::json!({"objective": "add a test"}),
    )
    .expect("event payload is safe");

    assert_eq!(event.schema_version, 1);
    assert_eq!(event.aggregate_type, "goal");
    assert_eq!(event.sequence_no, None);
    assert_eq!(event.redaction_class, "summary");
    let encoded = serde_json::to_string(&event).expect("event serializes");
    assert!(encoded.contains("goal_created"));
    assert!(!encoded.contains("api_key"));
}

#[test]
fn event_envelope_rejects_sensitive_payload_fields() {
    let result = EventEnvelope::new(
        "task",
        "event-2",
        "tool_call_completed",
        "task-1",
        "correlation-1",
        serde_json::json!({"result": {"api_key": "fixture-only"}}),
    );

    assert!(matches!(
        result,
        Err(EventEnvelopeError::SensitivePayload { field }) if field == "api_key"
    ));
}

#[test]
fn event_envelope_rejects_common_credential_field_names_recursively() {
    for key in [
        "access_token",
        "client_secret",
        "session_token",
        "ssh_key",
        "private_key",
        "secret_key",
    ] {
        let payload = serde_json::json!({"nested": [{key: "fixture-only"}]});
        let result = EventEnvelope::new(
            "task",
            "event-sensitive-field",
            "tool_call_completed",
            "task-1",
            "correlation-1",
            payload,
        );

        assert!(
            matches!(result, Err(EventEnvelopeError::SensitivePayload { .. })),
            "sensitive field {key} must be rejected"
        );
    }
}

#[test]
fn goal_contract_requires_explicit_scope_and_verification() {
    let goal = GoalContract::new(
        "goal-1",
        "project-1",
        "Add a test",
        vec!["src".into()],
        vec!["secrets".into()],
        vec!["cargo test".into()],
    );

    assert_eq!(goal.schema_version, 1);
    assert_eq!(goal.risk_level, RiskLevel::Low);
    assert_eq!(
        goal.human_steering_mode,
        HumanSteeringMode::HumanSteerableLoop
    );
    assert!(goal.is_within_scope("src/lib.rs"));
    assert!(!goal.is_within_scope("secrets/prod.env"));
}

#[test]
fn goal_and_plan_revisions_are_serializable_and_validate_stably() {
    let goal_revision = GoalRevision::initial("project-1", "goal-1");
    assert_eq!(goal_revision.validate(), Ok(()));
    let encoded = serde_json::to_string(&goal_revision).expect("goal revision serializes");
    let decoded: GoalRevision = serde_json::from_str(&encoded).expect("goal revision decodes");
    assert_eq!(decoded, goal_revision);

    let mut unknown = serde_json::to_value(&goal_revision).expect("goal revision becomes JSON");
    unknown["unexpected"] = serde_json::json!(true);
    assert!(serde_json::from_value::<GoalRevision>(unknown).is_err());

    let mut invalid = goal_revision.clone();
    invalid.revision = 0;
    assert_eq!(
        invalid.validate(),
        Err(RevisionError::InvalidRevisionNumber)
    );

    let plan_revision = PlanRevision::initial("plan-1", "goal-1", goal_revision.revision);
    assert_eq!(plan_revision.validate(), Ok(()));
    let plan_encoded = serde_json::to_string(&plan_revision).expect("plan revision serializes");
    let plan_decoded: PlanRevision =
        serde_json::from_str(&plan_encoded).expect("plan revision decodes");
    assert_eq!(plan_decoded, plan_revision);
}

#[test]
fn superseding_revisions_invalidates_only_the_old_revision() {
    let mut old_goal = GoalRevision::initial("project-1", "goal-1");
    let new_goal = old_goal
        .supersede()
        .expect("active goal revision supersedes");
    assert_eq!(old_goal.status, RevisionStatus::Invalidated);
    assert_eq!(new_goal.status, RevisionStatus::Active);
    assert!(!old_goal.is_active());
    assert!(new_goal.is_active());

    let mut old_plan = PlanRevision::initial("plan-1", "goal-1", old_goal.revision);
    let new_plan = old_plan
        .supersede()
        .expect("active plan revision supersedes");
    assert_eq!(old_plan.status, RevisionStatus::Invalidated);
    assert_eq!(new_plan.status, RevisionStatus::Active);
    assert!(!old_plan.is_valid_for_goal_revision(new_goal.revision));
    assert!(new_plan.is_valid_for_goal_revision(old_goal.revision));

    assert_eq!(
        old_plan
            .supersede()
            .expect_err("invalidated plan cannot supersede"),
        RevisionError::AlreadyInvalidated
    );
}

#[test]
fn revision_links_and_plan_validity_fail_closed() {
    let mut invalid_goal = GoalRevision::initial("project-1", "goal-1");
    invalid_goal.parent_revision = Some(invalid_goal.revision);
    assert_eq!(
        invalid_goal.validate(),
        Err(RevisionError::ParentRevisionNotEarlier)
    );

    let invalid_plan = PlanRevision::initial("plan-1", "goal-1", 0);
    assert_eq!(
        invalid_plan.validate(),
        Err(RevisionError::InvalidGoalRevisionNumber)
    );

    let mut plan = PlanRevision::initial("plan-1", "goal-1", 2);
    assert!(!plan.is_valid_for_goal_revision(1));
    assert!(plan.is_valid_for_goal_revision(2));
    plan.invalidate().expect("active plan invalidates");
    assert!(!plan.is_valid_for_goal_revision(2));
}

#[test]
fn plan_binding_rejects_a_different_goal_project_or_plan_at_the_same_revision() {
    use steerbox::domain::{PlanBindingError, PlanRevisionBinding};

    let goal = GoalContract::new("g", "p", "docs", vec!["docs".into()], vec![], vec![]);
    let revision = GoalRevision::initial("p", "g");
    let plan = PlanRevision::initial("plan", "g", revision.revision);
    let binding = PlanRevisionBinding::new(&goal, &revision, &plan).unwrap();

    let other_goal = GoalContract::new("other", "p", "docs", vec![], vec![], vec![]);
    let other_revision = GoalRevision::initial("p", "other");
    assert_eq!(
        PlanRevisionBinding::new(&other_goal, &other_revision, &plan),
        Err(PlanBindingError::GoalMismatch)
    );
    let mut other_project = goal.clone();
    other_project.project_id = "other-project".into();
    assert_eq!(
        binding.validate(
            &other_project,
            &GoalRevision::initial("other-project", "g"),
            &plan,
        ),
        Err(PlanBindingError::GoalMismatch)
    );
    assert_eq!(
        binding.validate(&goal, &revision, &PlanRevision::initial("other", "g", 1)),
        Err(PlanBindingError::PlanMismatch)
    );
}

#[test]
fn binding_checks_plan_version_and_preserves_stage_rules() {
    use steerbox::domain::{PlanBindingError, PlanExecutionError, PlanRevisionBinding};

    let goal = GoalContract::new("g", "p", "docs", vec!["docs".into()], vec![], vec![]);
    let revision = GoalRevision::initial("p", "g");
    let mut plan = PlanRevision::initial("plan", "g", revision.revision);
    let binding = PlanRevisionBinding::new(&goal, &revision, &plan).unwrap();
    let mut execution =
        PlanExecutionState::new_bound(plan.clone(), &binding, &goal, &revision).unwrap();
    let before = execution.clone();
    assert!(matches!(
        execution.advance_bound(PlanExecutionStage::Completed, &binding, &goal, &revision),
        Err(PlanBindingError::Execution(
            PlanExecutionError::InvalidTransition { .. }
        ))
    ));
    assert_eq!(execution, before);
    let next = plan.supersede().unwrap();
    assert_eq!(
        PlanExecutionState::new_bound(next, &binding, &goal, &revision),
        Err(PlanBindingError::PlanMismatch)
    );
    assert_eq!(
        binding.validate(&goal, &revision, &plan),
        Err(PlanBindingError::StaleGoal)
    );
}

#[test]
fn bound_execution_rejects_stale_goal_without_advancing_and_accepts_a_replacement() {
    use steerbox::domain::{PlanBindingError, PlanRevisionBinding};

    let mut goal = GoalContract::new("g", "p", "docs", vec!["docs".into()], vec![], vec![]);
    goal.allowed_tools = vec!["git_status".into()];
    let original_goal = goal.clone();
    let mut revision = GoalRevision::initial("p", "g");
    let plan = PlanRevision::initial("plan", "g", revision.revision);
    let binding = PlanRevisionBinding::new(&goal, &revision, &plan).unwrap();
    let mut execution =
        PlanExecutionState::new_bound(plan.clone(), &binding, &goal, &revision).unwrap();
    execution
        .advance_bound(PlanExecutionStage::Executing, &binding, &goal, &revision)
        .unwrap();
    let before = execution.clone();

    let mut updated_goal = goal.clone();
    updated_goal.object_version += 1;
    assert_eq!(
        binding.validate(&updated_goal, &revision, &plan),
        Err(PlanBindingError::StaleGoal)
    );
    let current = revision.supersede().unwrap();
    assert_eq!(
        binding.validate(&goal, &revision, &plan),
        Err(PlanBindingError::StaleGoal)
    );
    assert_eq!(
        execution.advance_bound(PlanExecutionStage::Verifying, &binding, &goal, &current),
        Err(PlanBindingError::StaleGoal)
    );
    assert_eq!(execution, before);
    assert_eq!(goal, original_goal);
    assert_eq!(
        PlanRevisionBinding::new(&goal, &current, &plan),
        Err(PlanBindingError::StaleGoal)
    );

    let mut replacement = execution.plan_revision.supersede().unwrap();
    assert!(!execution.plan_revision.is_active());
    replacement.goal_revision = current.revision;
    assert_eq!(
        binding.validate(&updated_goal, &current, &replacement),
        Err(PlanBindingError::StaleGoal)
    );
    let new_binding = PlanRevisionBinding::new(&updated_goal, &current, &replacement).unwrap();
    assert!(
        PlanExecutionState::new_bound(replacement, &new_binding, &updated_goal, &current).is_ok()
    );
}

#[test]
fn plan_execution_advances_only_through_plan_execute_verify_and_terminal_states() {
    let plan = PlanRevision::initial("plan-stage-1", "goal-stage-1", 1);
    let mut execution = PlanExecutionState::new(plan).expect("execution starts in planning");
    assert_eq!(execution.stage, PlanExecutionStage::Planning);

    execution
        .advance(PlanExecutionStage::Executing)
        .expect("planning advances to execution");
    execution
        .advance(PlanExecutionStage::Verifying)
        .expect("execution advances to verification");
    execution
        .advance(PlanExecutionStage::Completed)
        .expect("verification completes plan");
    let completed = execution.clone();
    assert!(execution.is_terminal());
    assert!(execution.advance(PlanExecutionStage::Failed).is_err());
    assert_eq!(execution, completed);

    let mut failed = PlanExecutionState::new(PlanRevision::initial(
        "plan-stage-fail",
        "goal-stage-fail",
        1,
    ))
    .unwrap();
    failed
        .advance(PlanExecutionStage::Failed)
        .expect("an active plan can fail closed");
    let failed_state = failed.clone();
    assert!(failed.is_terminal());
    assert!(failed.advance(PlanExecutionStage::Executing).is_err());
    assert_eq!(failed, failed_state);
}

#[test]
fn plan_execution_rejects_invalid_or_stale_plan_revisions() {
    let mut invalid = PlanRevision::initial("plan-stage-invalid", "goal-stage-invalid", 1);
    invalid.invalidate().expect("plan invalidates");
    assert!(PlanExecutionState::new(invalid).is_err());

    let mut execution = PlanExecutionState::new(PlanRevision::initial(
        "plan-stage-serialization",
        "goal-stage-serialization",
        2,
    ))
    .unwrap();
    execution.advance(PlanExecutionStage::Executing).unwrap();
    let encoded = serde_json::to_string(&execution).expect("stage state serializes");
    let decoded: PlanExecutionState =
        serde_json::from_str(&encoded).expect("stage state deserializes");
    assert_eq!(decoded, execution);
    let mut unknown = serde_json::to_value(&execution).unwrap();
    unknown["unexpected"] = serde_json::json!(true);
    assert!(serde_json::from_value::<PlanExecutionState>(unknown).is_err());
}

#[test]
fn loop_run_and_step_have_terminal_state_rules() {
    let mut run = LoopRun::new("loop-1", "goal-1", "task-run-1");
    let mut step = LoopStep::new("step-1", "loop-1", 1, "observe");

    assert!(!run.is_terminal());
    assert!(!step.is_terminal());
    step.complete("observed");
    assert!(step.is_terminal());
    let completed_at = step.finished_at.clone();
    step.fail("late failure");
    assert_eq!(step.status, LoopStepStatus::Completed);
    assert_eq!(step.summary.as_deref(), Some("observed"));
    assert_eq!(step.finished_at, completed_at);
    run.complete();
    assert!(run.is_terminal());
}

#[test]
fn loop_step_failure_records_terminal_summary_and_is_idempotent() {
    let mut step = LoopStep::new("step-fail", "loop-fail", 1, "execute");

    step.fail("provider stream ended before completion");

    assert_eq!(step.status, LoopStepStatus::Failed);
    assert_eq!(
        step.summary.as_deref(),
        Some("provider stream ended before completion")
    );
    assert!(step.finished_at.is_some());
    assert!(step.is_terminal());

    let finished_at = step.finished_at.clone();
    step.complete("late completion");
    step.fail("duplicate failure");

    assert_eq!(step.status, LoopStepStatus::Failed);
    assert_eq!(
        step.summary.as_deref(),
        Some("provider stream ended before completion")
    );
    assert_eq!(step.finished_at, finished_at);
}

#[test]
fn task_state_machine_accepts_contract_transitions_and_rejects_invalid_ones() {
    let mut task = Task::new("task-1", "project-1", "goal-1", "Implement fixture");

    task.transition_to(TaskState::Ready)
        .expect("backlog -> ready");
    task.transition_to(TaskState::Queued)
        .expect("ready -> queued");
    task.transition_to(TaskState::Running)
        .expect("queued -> running");
    task.transition_to(TaskState::Verifying)
        .expect("running -> verifying");
    assert!(task.transition_to(TaskState::Succeeded).is_err());
    task.record_verification_passed();
    task.add_evidence_ref("evidence-1");
    task.finish_attempt();
    task.transition_to(TaskState::Succeeded)
        .expect("verification and evidence allow success");
    assert_eq!(task.board_column(), BoardColumn::Done);
    assert!(task.transition_to(TaskState::Running).is_err());
}

#[test]
fn requeued_task_requires_fresh_success_evidence_and_keeps_policy_block() {
    use steerbox::domain::{SuccessRequirement::*, TaskTransitionError::SuccessPreconditionFailed};
    use TaskState::{Failed, Queued, Ready, Running, Succeeded, Verifying};

    let mut task = Task::new("task-retry", "project-1", "goal-1", "Retry fixture");
    for state in [Ready, Queued, Running, Verifying] {
        task.transition_to(state).unwrap();
    }
    task.record_verification_passed();
    task.add_evidence_ref("evidence-1");
    task.finish_attempt();
    task.set_policy_blocked(true);
    task.transition_to(Failed).unwrap();
    task.transition_to(Queued).unwrap();
    assert!(!task.verification_passed);
    assert!(!task.attempt_finished);
    assert!(task.policy_blocked);
    assert_eq!(task.evidence_refs, ["evidence-1"]);

    task.transition_to(Running).unwrap();
    task.transition_to(Verifying).unwrap();
    let assert_missing = |task: &mut Task, missing| {
        assert_eq!(
            task.transition_to(Succeeded),
            Err(SuccessPreconditionFailed { missing })
        );
        assert_eq!(task.domain_state, Verifying);
    };
    assert_missing(
        &mut task,
        vec![
            VerificationPassed,
            EvidencePresent,
            PolicyClear,
            AttemptFinished,
        ],
    );
    task.record_verification_passed();
    task.finish_attempt();
    assert_missing(&mut task, vec![EvidencePresent, PolicyClear]);
    for invalid in ["evidence-1", "", " \t "] {
        let mut retry = task.clone();
        retry.set_policy_blocked(false);
        retry.add_evidence_ref(invalid);
        assert_missing(&mut retry, vec![EvidencePresent]);
    }

    task.add_evidence_ref("evidence-2");
    assert_missing(&mut task, vec![PolicyClear]);
    task.set_policy_blocked(false);
    task.transition_to(Succeeded).unwrap();
    assert_eq!(task.domain_state, Succeeded);
    assert_eq!(task.evidence_refs, ["evidence-1", "evidence-2"]);
}

#[test]
fn task_snapshot_preserves_attempt_boundary_and_legacy_evidence_cannot_prove_success() {
    use steerbox::domain::{SuccessRequirement::EvidencePresent, TaskTransitionError};
    use TaskState::{Failed, Queued, Ready, Running, Succeeded, Verifying};

    let mut task = Task::new("task-snapshot", "project-1", "goal-1", "Retry fixture");
    for state in [Ready, Queued, Running] {
        task.transition_to(state).unwrap();
    }
    task.add_evidence_ref("previous");
    for state in [Failed, Queued, Running, Verifying] {
        task.transition_to(state).unwrap();
    }
    task.record_verification_passed();
    task.add_evidence_ref("current");
    task.finish_attempt();

    let mut snapshot = serde_json::to_value(&task).unwrap();
    assert_eq!(snapshot["attempt_evidence_start"], 1);
    let mut restored: Task = serde_json::from_value(snapshot.clone()).unwrap();
    assert_eq!(restored, task);
    restored.transition_to(Succeeded).unwrap();

    snapshot
        .as_object_mut()
        .unwrap()
        .remove("attempt_evidence_start");
    let mut legacy: Task = serde_json::from_value(snapshot).unwrap();
    assert_eq!(legacy.evidence_refs, ["previous", "current"]);
    let before = legacy.clone();
    assert_eq!(
        legacy.transition_to(Succeeded),
        Err(TaskTransitionError::SuccessPreconditionFailed {
            missing: vec![EvidencePresent],
        })
    );
    assert_eq!(legacy, before);
}

#[test]
fn task_type_round_trips_and_legacy_snapshots_receive_only_neutral_unspecified_value() {
    let mut task = Task::new("task-type", "project-1", "goal-1", "Typed task");
    assert_eq!(task.task_type, "unspecified");

    task.task_type = "vendor:custom-analysis".into();
    let encoded = serde_json::to_value(&task).unwrap();
    assert_eq!(encoded["task_type"], "vendor:custom-analysis");
    let restored: Task = serde_json::from_value(encoded).unwrap();
    assert_eq!(restored, task);

    let mut legacy = serde_json::to_value(Task::new(
        "task-legacy-type",
        "project-1",
        "goal-1",
        "Legacy task",
    ))
    .unwrap();
    legacy.as_object_mut().unwrap().remove("task_type");
    let restored: Task = serde_json::from_value(legacy).unwrap();
    assert_eq!(restored.task_type, "unspecified");
    assert_eq!(
        serde_json::to_value(restored).unwrap()["task_type"],
        "unspecified"
    );
}

#[test]
fn queued_task_signals_do_not_count_toward_the_running_attempt() {
    use steerbox::domain::{SuccessRequirement::*, TaskTransitionError};
    use TaskState::{Queued, Ready, Running, Succeeded, Verifying};

    let mut task = Task::new("task-queued", "project-1", "goal-1", "Queued fixture");
    task.transition_to(Ready).unwrap();
    task.transition_to(Queued).unwrap();
    task.record_verification_passed();
    task.add_evidence_ref("queued");
    task.finish_attempt();
    task.transition_to(Running).unwrap();
    assert!(!task.verification_passed);
    assert!(!task.attempt_finished);
    assert_eq!(task.evidence_refs, ["queued"]);

    let before = task.clone();
    assert_eq!(
        task.transition_to(Succeeded),
        Err(TaskTransitionError::Illegal {
            from: Running,
            to: Succeeded,
        })
    );
    assert_eq!(task, before);
    task.transition_to(Verifying).unwrap();
    let before = task.clone();
    assert_eq!(
        task.transition_to(Succeeded),
        Err(TaskTransitionError::SuccessPreconditionFailed {
            missing: vec![VerificationPassed, EvidencePresent, AttemptFinished],
        })
    );
    assert_eq!(task, before);
}

#[test]
fn board_column_maps_attention_states_separately_from_done() {
    let mut blocked = Task::new("task-2", "project-1", "goal-1", "Blocked fixture");
    blocked.transition_to(TaskState::Ready).unwrap();
    blocked.transition_to(TaskState::Blocked).unwrap();
    assert_eq!(blocked.board_column(), BoardColumn::Attention);

    let mut waiting = Task::new("task-3", "project-1", "goal-1", "Waiting fixture");
    waiting.transition_to(TaskState::Ready).unwrap();
    waiting.transition_to(TaskState::Queued).unwrap();
    waiting.transition_to(TaskState::Running).unwrap();
    waiting.transition_to(TaskState::WaitingHuman).unwrap();
    assert_eq!(waiting.board_column(), BoardColumn::Doing);
}

#[test]
fn loop_budget_and_no_progress_tracker_stop_repetition() {
    let mut budget = LoopBudget::new(2, 1, 1, 1, 1, 2, 2, 1);
    budget.consume_step().unwrap();
    budget.consume_step().unwrap();
    assert_eq!(budget.consume_step().unwrap_err(), BudgetKind::Steps);
    budget.consume_goal_revision().unwrap();
    assert_eq!(
        budget.consume_goal_revision().unwrap_err(),
        BudgetKind::GoalRevisions
    );
    budget.consume_no_progress_step().unwrap();
    budget.consume_no_progress_step().unwrap();
    assert_eq!(
        budget.consume_no_progress_step().unwrap_err(),
        BudgetKind::NoProgressSteps
    );
    budget.consume_same_action_repetition().unwrap();
    budget.consume_same_action_repetition().unwrap();
    assert_eq!(
        budget.consume_same_action_repetition().unwrap_err(),
        BudgetKind::SameActionRepetitions
    );
    budget.consume_verification_failure().unwrap();
    assert_eq!(
        budget.consume_verification_failure().unwrap_err(),
        BudgetKind::VerificationFailures
    );

    let mut verification_budget = LoopBudget::new(1, 1, 1, 1, 1, 1, 1, 2);
    verification_budget.consume_verification_failure().unwrap();
    verification_budget.record_verification_passed();
    verification_budget.consume_verification_failure().unwrap();
    verification_budget.consume_verification_failure().unwrap();
    assert_eq!(
        verification_budget
            .consume_verification_failure()
            .unwrap_err(),
        BudgetKind::VerificationFailures
    );

    let mut tracker = NoProgressTracker::new(2, 3);
    assert!(!tracker.observe("same-action", false));
    assert!(tracker.observe("same-action", false));
    assert!(tracker.stop_requested());

    tracker.reset_after_progress();
    assert!(!tracker.stop_requested());
    assert!(!tracker.observe("new-action", true));
}

#[test]
fn runtime_config_requires_temp_root_and_auth_refs_only() {
    let config = RuntimeConfig::from_json_str(
        r#"{
          "schema_version": 1,
          "project_ref": "demo-project",
          "data_root": "/temp/steerbox/demo-project",
          "model_profiles": [{
            "model_id": "local-fixture",
            "provider": "fixture",
            "endpoint": "local://fixture",
            "auth_ref": "fixture-auth",
            "capabilities": ["text"]
          }]
        }"#,
    )
    .expect("valid runtime config");

    assert_eq!(config.project_ref, "demo-project");
    assert_eq!(config.model_profiles.len(), 1);
    assert!(RuntimeConfig::from_json_str(
        r#"{"schema_version":1,"project_ref":"demo","data_root":"/tmp/volatile"}"#
    )
    .is_err());
    assert!(RuntimeConfig::from_json_str(
        r#"{"schema_version":1,"project_ref":"demo","data_root":"/temp/steerbox/other"}"#
    )
    .is_err());
    assert!(matches!(
        RuntimeConfig::from_json_str(
            r#"{"schema_version":1,"project_ref":"demo","data_root":"/temp/steerbox/demo","api_key":"fixture-only"}"#
        ),
        Err(ConfigError::UnknownField { .. })
    ));
}

#[test]
fn event_log_appends_sequences_and_recovers_after_reopen() {
    let directory = test_data_dir("event-log");
    fs::create_dir_all(&directory).expect("test data directory creates");
    let path = directory.join("events.jsonl");
    let first = EventEnvelope::new(
        "goal",
        "event-1",
        "goal_created",
        "goal-1",
        "correlation-1",
        serde_json::json!({"objective": "fixture"}),
    )
    .expect("event payload is safe");
    let second = EventEnvelope::new(
        "task",
        "event-2",
        "task_created",
        "task-1",
        "correlation-1",
        serde_json::json!({"title": "fixture"}),
    )
    .expect("event payload is safe");

    let mut log = EventLog::open(&path).expect("event log opens");
    assert!(path.exists());
    assert_eq!(log.append(first).expect("first event appends"), 1);
    assert_eq!(log.append(second).expect("second event appends"), 2);
    drop(log);

    let mut reopened = EventLog::open(&path).expect("event log reopens");
    let third = EventEnvelope::new(
        "task",
        "event-3",
        "task_state_changed",
        "task-1",
        "correlation-1",
        serde_json::json!({"state": "running"}),
    )
    .expect("event payload is safe");
    assert_eq!(reopened.append(third).expect("third event appends"), 3);
    let events = reopened.read_all().expect("events read");
    assert_eq!(events.len(), 3);
    assert_eq!(events[0].sequence_no, Some(1));
    assert_eq!(events[2].sequence_no, Some(3));
    assert_eq!(
        fs::read_to_string(path)
            .expect("event log reads")
            .lines()
            .count(),
        3
    );
}

#[test]
fn event_log_reads_events_in_bounded_pages() {
    let directory = test_data_dir("event-pages");
    fs::create_dir_all(&directory).expect("test directory creates");
    let path = directory.join("events.jsonl");
    let mut log = EventLog::open(&path).expect("event log opens");

    for index in 1..=5 {
        let event = EventEnvelope::new(
            "task",
            format!("event-{index}"),
            "task_state_changed",
            "task-1",
            "correlation-1",
            serde_json::json!({"index": index}),
        )
        .expect("event payload is safe");
        log.append(event).expect("event appends");
    }

    let first_page = log.read_page(0, 2).expect("first page reads");
    let second_page = log.read_page(2, 2).expect("second page reads");
    let final_page = log.read_page(4, 2).expect("final page reads");

    assert_eq!(
        first_page
            .iter()
            .map(|event| event.sequence_no)
            .collect::<Vec<_>>(),
        vec![Some(1), Some(2)]
    );
    assert_eq!(
        second_page
            .iter()
            .map(|event| event.sequence_no)
            .collect::<Vec<_>>(),
        vec![Some(3), Some(4)]
    );
    assert_eq!(
        final_page
            .iter()
            .map(|event| event.sequence_no)
            .collect::<Vec<_>>(),
        vec![Some(5)]
    );
    assert!(log
        .read_page(0, 0)
        .expect("zero-sized page reads")
        .is_empty());
}

#[test]
fn failure_and_tool_audit_contracts_round_trip_without_secret_fields() {
    let tool_call = ToolCallRecord {
        tool_call_id: "tool-call-1".into(),
        tool_id: "git_status".into(),
        project_id: "project-1".into(),
        goal_id: "goal-1".into(),
        task_run_id: "task-run-1".into(),
        loop_run_id: "loop-1".into(),
        step_id: "step-1".into(),
        side_effect_class: "none".into(),
        status: "failed".into(),
        summary: "command failed with exit status 1".into(),
        created_at: "2026-10-10T00:00:00Z".into(),
    };
    let lesson = LessonCandidate {
        candidate_id: "lesson-1".into(),
        project_id: "project-1".into(),
        source_event_ids: vec!["tool-error-1".into()],
        title: "Inspect command failure before retry".into(),
        summary: "Classify the failure and preserve the original evidence.".into(),
        confidence: "low".into(),
        lifecycle_state: "candidate".into(),
    };
    let error = ToolUseErrorEvent {
        error_event_id: "tool-error-1".into(),
        tool_call_id: tool_call.tool_call_id.clone(),
        failure_category: FailureCategory::Tool,
        summary: "read-only tool failed".into(),
        lesson_candidate: Some(lesson),
        redaction_class: "summary".into(),
        occurred_at: "2026-10-10T00:00:00Z".into(),
    };

    let encoded = serde_json::to_string(&(tool_call, error)).expect("audit contracts serialize");
    assert!(encoded.contains("tool-error-1"));
    assert!(encoded.contains("tool"));
    assert!(!encoded.contains("api_key"));
}
