use serde_json::{json, Value};
use steerbox::domain::{EventEnvelope, GoalContract, LoopBudget, PlanExecutionStage, PlanRevision};
use steerbox::event_log::EventLog;
use steerbox::loop_controller::ReadOnlyLoopController;
use steerbox::plan_revision_projection::{
    project_plan_revision, PlanRevisionProjectionError, PlanRevisionScope,
};

const PROJECT: &str = "project";
const GOAL: &str = "goal";
const LOOP: &str = "loop";
const TASK: &str = "task";

fn scope() -> PlanRevisionScope<'static> {
    PlanRevisionScope {
        project_id: PROJECT,
        goal_id: GOAL,
        loop_run_id: LOOP,
        task_run_id: TASK,
    }
}

fn event(sequence: u64, event_type: &str, payload: Value) -> EventEnvelope {
    event_for_loop(sequence, event_type, payload, LOOP)
}

fn event_for_loop(sequence: u64, event_type: &str, payload: Value, loop_id: &str) -> EventEnvelope {
    let mut event = EventEnvelope::new(
        "loop_run",
        &format!("{sequence}:{event_type}"),
        event_type,
        loop_id,
        loop_id,
        payload,
    )
    .expect("fixture event");
    event.schema_version = 1;
    event.sequence_no = Some(sequence);
    event.project_id = Some(PROJECT.into());
    event.goal_id = Some(GOAL.into());
    event.task_run_id = Some(TASK.into());
    event.attempt_id = Some("attempt".into());
    event.loop_run_id = Some(loop_id.into());
    event
}

fn start(sequence: u64) -> EventEnvelope {
    event(
        sequence,
        "plan_execution_started",
        json!({
            "plan_id":"plan",
            "plan_revision":1,
            "goal_revision":1,
            "stage":"planning",
        }),
    )
}

fn stage(sequence: u64, from: &str, to: &str, object_version: u64) -> EventEnvelope {
    event(
        sequence,
        "plan_execution_stage_changed",
        json!({
            "plan_id":"plan",
            "plan_revision":1,
            "goal_revision":1,
            "from_stage":from,
            "to_stage":to,
            "object_version":object_version,
        }),
    )
}

fn terminal(
    sequence: u64,
    failed: bool,
    from: &str,
    to: &str,
    object_version: u64,
    verification_sequence: Option<u64>,
) -> EventEnvelope {
    let mut payload = json!({
        "plan_id":"plan",
        "plan_revision":1,
        "goal_revision":1,
        "from_stage":from,
        "to_stage":to,
        "object_version":object_version,
    });
    if let Some(verification) = verification_sequence {
        payload["verification_sequence"] = json!(verification);
    }
    event(
        sequence,
        if failed {
            "plan_execution_failed"
        } else {
            "plan_execution_completed"
        },
        payload,
    )
}

#[test]
fn no_plan_events_is_not_started_and_projection_is_pure() {
    let mut loop_event = event(1, "loop_started", json!({"status":"running"}));
    loop_event.event_type = "loop_started".into();
    let events = vec![loop_event];
    let before = events.clone();
    assert_eq!(project_plan_revision(&events, &scope()).unwrap(), None);
    assert_eq!(events, before);
}

#[test]
fn complete_plan_lifecycle_projects_terminal_metadata() {
    let events = vec![
        start(2),
        stage(3, "planning", "executing", 2),
        stage(4, "executing", "verifying", 3),
        terminal(5, false, "verifying", "completed", 4, Some(4)),
    ];
    let projected = project_plan_revision(&events, &scope()).unwrap().unwrap();
    assert_eq!(projected.plan_id, "plan");
    assert_eq!(projected.plan_revision, 1);
    assert_eq!(projected.goal_revision, 1);
    assert_eq!(projected.stage, PlanExecutionStage::Completed);
    assert_eq!(projected.object_version, 4);
    let terminal = projected.terminal.unwrap();
    assert_eq!(terminal.event_sequence, 5);
    assert_eq!(terminal.verification_sequence, Some(4));
}

#[test]
fn goal_revision_replaces_plan_and_preserves_new_stage_chain() {
    let mut revision = event(
        4,
        "goal_revised_and_plan_replaced",
        json!({
            "goal_revision":2,
            "parent_goal_revision":1,
            "goal_object_version":2,
            "plan_id":"plan",
            "plan_revision":2,
            "parent_plan_revision":1,
            "object_version":3,
            "stage":"planning",
            "goal_revisions_used":1,
        }),
    );
    revision.attempt_id = Some("attempt".into());
    let mut executing = stage(5, "planning", "executing", 4);
    executing.payload["plan_revision"] = json!(2);
    executing.payload["goal_revision"] = json!(2);
    let mut verifying = stage(6, "executing", "verifying", 5);
    verifying.payload["plan_revision"] = json!(2);
    verifying.payload["goal_revision"] = json!(2);
    let mut completed = terminal(7, false, "verifying", "completed", 6, None);
    completed.payload["plan_revision"] = json!(2);
    completed.payload["goal_revision"] = json!(2);
    let events = vec![
        start(2),
        stage(3, "planning", "executing", 2),
        revision,
        executing,
        verifying,
        completed,
    ];
    let projected = project_plan_revision(&events, &scope()).unwrap().unwrap();
    assert_eq!(projected.plan_revision, 2);
    assert_eq!(projected.goal_revision, 2);
    assert_eq!(projected.object_version, 6);
    assert_eq!(projected.stage, PlanExecutionStage::Completed);
}

#[test]
fn terminal_events_require_explicit_transition_fields_and_legal_stage() {
    let minimal = event(
        3,
        "plan_execution_completed",
        json!({
            "plan_id":"plan",
            "plan_revision":1,
            "goal_revision":1,
            "to_stage":"completed",
            "verification_sequence":2,
        }),
    );
    let events = vec![start(2), minimal];
    assert_eq!(
        project_plan_revision(&events, &scope()).unwrap_err(),
        PlanRevisionProjectionError::InvalidPayload
    );

    let invalid = event(
        3,
        "plan_execution_completed",
        json!({
            "plan_id":"plan",
            "plan_revision":1,
            "goal_revision":1,
            "from_stage":"planning",
            "to_stage":"completed",
            "object_version":2,
        }),
    );
    let events = vec![start(2), invalid];
    assert_eq!(
        project_plan_revision(&events, &scope()).unwrap_err(),
        PlanRevisionProjectionError::InvalidTransition
    );
}

#[test]
fn malformed_plan_identity_and_sequence_are_rejected() {
    let mut non_initial = start(2);
    non_initial.payload["plan_revision"] = json!(2);
    assert_eq!(
        project_plan_revision(&[non_initial], &scope()).unwrap_err(),
        PlanRevisionProjectionError::RevisionMismatch
    );
    let mut non_initial_goal = start(2);
    non_initial_goal.payload["goal_revision"] = json!(2);
    assert_eq!(
        project_plan_revision(&[non_initial_goal], &scope()).unwrap_err(),
        PlanRevisionProjectionError::RevisionMismatch
    );

    let wrong_scope = {
        let mut event = start(2);
        event.project_id = Some("other-project".into());
        event
    };
    assert_eq!(
        project_plan_revision(&[wrong_scope], &scope()).unwrap_err(),
        PlanRevisionProjectionError::InvalidIdentity
    );

    let wrong_task = {
        let mut event = start(2);
        event.task_run_id = Some("other-task".into());
        event
    };
    assert_eq!(
        project_plan_revision(&[wrong_task], &scope()).unwrap_err(),
        PlanRevisionProjectionError::InvalidIdentity
    );

    let missing_attempt = {
        let mut event = start(2);
        event.attempt_id = None;
        event
    };
    assert_eq!(
        project_plan_revision(&[missing_attempt], &scope()).unwrap_err(),
        PlanRevisionProjectionError::InvalidIdentity
    );

    let out_of_order = {
        let mut event = stage(2, "planning", "executing", 2);
        event.sequence_no = Some(2);
        event
    };
    assert_eq!(
        project_plan_revision(&[start(2), out_of_order], &scope()).unwrap_err(),
        PlanRevisionProjectionError::SequenceOutOfOrder
    );

    let unsupported = {
        let mut event = start(2);
        event.schema_version = 2;
        event
    };
    assert_eq!(
        project_plan_revision(&[unsupported], &scope()).unwrap_err(),
        PlanRevisionProjectionError::UnsupportedSchema
    );
}

#[test]
fn malformed_revision_stage_and_terminal_order_are_rejected() {
    let missing_start = stage(2, "planning", "executing", 2);
    assert_eq!(
        project_plan_revision(&[missing_start], &scope()).unwrap_err(),
        PlanRevisionProjectionError::MissingStart
    );
    assert_eq!(
        project_plan_revision(&[start(2), start(3)], &scope()).unwrap_err(),
        PlanRevisionProjectionError::StartAfterStart
    );
    assert_eq!(
        project_plan_revision(&[start(2), stage(3, "planning", "verifying", 2)], &scope())
            .unwrap_err(),
        PlanRevisionProjectionError::InvalidTransition
    );
    assert_eq!(
        project_plan_revision(
            &[start(2), terminal(3, true, "executing", "failed", 2, None)],
            &scope()
        )
        .unwrap_err(),
        PlanRevisionProjectionError::InvalidTransition
    );
    let reordered_sequence = {
        let mut event = stage(3, "planning", "executing", 2);
        event.sequence_no = Some(2);
        event
    };
    assert_eq!(
        project_plan_revision(&[start(2), reordered_sequence], &scope()).unwrap_err(),
        PlanRevisionProjectionError::SequenceOutOfOrder
    );
    assert_eq!(
        project_plan_revision(
            &[
                start(2),
                stage(3, "planning", "executing", 2),
                terminal(4, false, "executing", "completed", 3, None),
            ],
            &scope()
        )
        .unwrap_err(),
        PlanRevisionProjectionError::InvalidTransition
    );
    assert_eq!(
        project_plan_revision(
            &[
                start(2),
                stage(3, "planning", "executing", 2),
                stage(4, "executing", "verifying", 3),
                terminal(5, false, "verifying", "completed", 4, None),
                terminal(6, false, "verifying", "completed", 5, None),
            ],
            &scope()
        )
        .unwrap_err(),
        PlanRevisionProjectionError::EventAfterTerminal
    );

    let bad_revision = event(
        4,
        "goal_revised_and_plan_replaced",
        json!({
            "goal_revision":2,
            "parent_goal_revision":1,
            "plan_id":"plan",
            "plan_revision":3,
            "parent_plan_revision":1,
            "object_version":3,
            "stage":"planning",
        }),
    );
    assert_eq!(
        project_plan_revision(
            &[start(2), stage(3, "planning", "executing", 2), bad_revision],
            &scope()
        )
        .unwrap_err(),
        PlanRevisionProjectionError::RevisionMismatch
    );
}

#[test]
fn foreign_loop_plan_events_are_ignored() {
    let foreign = event_for_loop(
        2,
        "plan_execution_started",
        json!({
            "plan_id":"other-plan",
            "plan_revision":1,
            "goal_revision":1,
            "stage":"planning",
        }),
        "other-loop",
    );
    let events = vec![foreign, start(3)];
    let projected = project_plan_revision(&events, &scope()).unwrap().unwrap();
    assert_eq!(projected.plan_id, "plan");
    assert_eq!(projected.stage, PlanExecutionStage::Planning);
}

#[test]
fn real_controller_plan_and_goal_revision_events_project() {
    let directory = tempfile::tempdir().unwrap();
    let event_path = directory.path().join("events.jsonl");
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(&event_path).unwrap(),
        GoalContract::new(
            "goal",
            "project",
            "inspect docs",
            Vec::new(),
            Vec::new(),
            vec!["completed".into()],
        ),
        "loop",
        "task",
        LoopBudget::new(2, 0, 0, 1, 1, 2, 2, 1),
    )
    .unwrap();
    controller
        .begin_plan_execution(PlanRevision::initial("plan", "goal", 1))
        .unwrap();
    controller
        .advance_plan_execution(PlanExecutionStage::Executing)
        .unwrap();
    let events = EventLog::open(&event_path).unwrap().read_all().unwrap();
    let projected = project_plan_revision(&events, &scope()).unwrap().unwrap();
    assert_eq!(projected.plan_revision, 1);
    assert_eq!(projected.stage, PlanExecutionStage::Executing);
    assert_eq!(projected.object_version, 2);

    let revised = controller
        .revise_plan_objective(1, 2, "inspect revised docs")
        .unwrap();
    assert_eq!(revised.stage, PlanExecutionStage::Planning);
    let events = EventLog::open(&event_path).unwrap().read_all().unwrap();
    let projected = project_plan_revision(&events, &scope()).unwrap().unwrap();
    assert_eq!(projected.plan_revision, 2);
    assert_eq!(projected.goal_revision, 2);
    assert_eq!(projected.stage, PlanExecutionStage::Planning);
    assert_eq!(projected.object_version, 3);
}

#[test]
fn plan_events_may_span_attempts_after_fallback() {
    let mut fallback_stage = stage(3, "planning", "executing", 2);
    fallback_stage.attempt_id = Some("fallback-attempt".into());
    let mut fallback_verification = stage(4, "executing", "verifying", 3);
    fallback_verification.attempt_id = Some("second-fallback".into());
    let events = vec![
        start(2),
        fallback_stage,
        fallback_verification,
        terminal(5, false, "verifying", "completed", 4, None),
    ];
    let projected = project_plan_revision(&events, &scope()).unwrap().unwrap();
    assert_eq!(projected.stage, PlanExecutionStage::Completed);
}
