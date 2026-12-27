use std::path::Path;
use steerbox::domain::{GoalContract, LoopBudget, LoopStatus, PlanExecutionStage, PlanRevision};
use steerbox::event_log::EventLog;
use steerbox::loop_controller::{LoopControllerError, ReadOnlyLoopController};
use steerbox::user_command_inbox::{CommandKind, UserCommand, UserCommandInbox};

const PROJECT: &str = "fixture-project";
const GOAL: &str = "fixture-goal";
const RUN: &str = "fixture-loop";
const OTHER: &str = "fixture-other";
const STEP: &str = "fixture-step";
const BODY: &str = "synthetic observation text";

fn start(path: &Path, run: &str) -> ReadOnlyLoopController {
    let goal = GoalContract::new(
        GOAL,
        PROJECT,
        "inspect repository",
        vec![".".into()],
        Vec::new(),
        vec!["manual_review".into()],
    );
    ReadOnlyLoopController::start(
        EventLog::open(path).unwrap(),
        goal,
        run,
        format!("task-{run}"),
        LoopBudget::new(40, 0, 0, 1, 0, 40, 40, 1),
    )
    .unwrap()
}

fn check_steps(controller: &mut ReadOnlyLoopController, path: &Path, run: &str, total: usize) {
    let events = EventLog::read_existing(path).unwrap();
    let sequences = |kind: &str| {
        events
            .iter()
            .filter(|e| e.loop_run_id.as_deref() == Some(run) && e.event_type == kind)
            .map(|e| e.sequence_no.unwrap())
            .collect::<Vec<_>>()
    };
    let starts = sequences("step_started");
    let ends = sequences("step_completed");
    assert_eq!((starts.len(), ends.len()), (total, total));
    for event in events.iter().filter(|e| e.event_type == "step_completed") {
        assert_eq!(event.payload["summary"], BODY);
    }
    let memory = controller.working_memory().unwrap();
    assert!(memory.plan().is_none());
    let steps = memory.recent_steps();
    assert_eq!(memory.truncated(), total > 32);
    assert_eq!(steps.len(), total.min(32));
    for (i, step) in steps.iter().enumerate() {
        let index = total - steps.len() + i;
        assert_eq!(step.started_sequence, starts[index]);
        assert_eq!(step.completed_sequence, Some(ends[index]));
        assert_eq!(step.failed_sequence, None);
    }
    let debug = format!("{memory:?} {steps:?}");
    for marker in [PROJECT, GOAL, RUN, OTHER, STEP, BODY] {
        assert!(!debug.contains(marker));
    }
}

fn rewrite_event_file(path: &Path, mutate: impl FnOnce(&mut Vec<serde_json::Value>)) {
    let data = std::fs::read_to_string(path).unwrap();
    let mut rows: Vec<serde_json::Value> = data
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    mutate(&mut rows);
    let mut bytes = Vec::new();
    for row in rows {
        serde_json::to_writer(&mut bytes, &row).unwrap();
        bytes.push(b'\n');
    }
    std::fs::write(path, bytes).unwrap();
}

#[test]
fn observations_expose_only_their_own_runs_sequences() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("events.jsonl");
    let mut first = start(&path, RUN);
    first.run_observation(STEP, BODY).unwrap();
    check_steps(&mut first, &path, RUN, 1);

    let mut second = start(&path, OTHER);
    check_steps(&mut second, &path, OTHER, 0);
    second.run_observation(STEP, BODY).unwrap();
    check_steps(&mut second, &path, OTHER, 1);
    check_steps(&mut first, &path, RUN, 1);
    second.complete().unwrap();
    assert!(second.working_memory().is_err());
}

#[test]
fn paused_loop_rejects_working_memory() {
    let dir = tempfile::tempdir().unwrap();
    let inbox = UserCommandInbox::open(dir.path().join("commands.jsonl"));
    let pause = UserCommand::new(
        "pause-1",
        "operator-1",
        PROJECT,
        GOAL,
        format!("task-{RUN}"),
        RUN,
        CommandKind::Pause,
        "corr-pause",
        serde_json::json!({"reason": "operator request"}),
    )
    .unwrap();
    inbox.submit(pause).unwrap();
    let mut controller = start(&dir.path().join("events.jsonl"), RUN).with_command_inbox(inbox);
    assert!(matches!(
        controller.run_observation(STEP, BODY),
        Err(LoopControllerError::Paused)
    ));
    assert_eq!(controller.status(), LoopStatus::Paused);
    assert!(controller.working_memory().is_err());
}

#[test]
fn duplicate_loop_start_rejects_ambiguous_history() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("events.jsonl");
    let mut first = start(&path, RUN);
    first.run_observation(STEP, BODY).unwrap();
    let mut restarted = start(&path, RUN);
    let events = EventLog::read_existing(&path).unwrap();
    let starts = events.iter().filter(|e| e.event_type == "loop_started");
    assert_eq!(starts.count(), 2);
    assert!(restarted.working_memory().is_err());
}

#[test]
fn sealed_tail_loss_and_conflicting_step_scope_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("events.jsonl");
    let mut controller = start(&path, RUN);
    controller.run_observation(STEP, BODY).unwrap();
    let original = std::fs::read(&path).unwrap();
    let events = EventLog::read_existing(&path).unwrap();
    let last_line = original[..original.len() - 1]
        .iter()
        .rposition(|b| *b == b'\n')
        .unwrap()
        + 1;
    for length in [last_line, original.len() - 1] {
        std::fs::write(&path, &original[..length]).unwrap();
        assert!(matches!(
            controller.working_memory(),
            Err(LoopControllerError::WorkingMemoryUnavailable)
        ));
        assert_eq!(std::fs::read(&path).unwrap(), &original[..length]);
    }
    for field in [
        "project_id",
        "goal_id",
        "task_id",
        "task_run_id",
        "attempt_id",
        "loop_run_id",
        "both_run_fields",
        "correlation_id",
        "step_id",
        "aggregate_id",
        "producer",
    ] {
        let mut end = serde_json::to_value(events.last().unwrap()).unwrap();
        if field == "both_run_fields" {
            end["loop_run_id"] = "other".into();
            end["correlation_id"] = "other".into();
        } else {
            end[field] = "other".into();
        }
        let mut bytes = original[..last_line].to_vec();
        serde_json::to_writer(&mut bytes, &end).unwrap();
        bytes.push(b'\n');
        std::fs::write(&path, &bytes).unwrap();
        assert!(
            matches!(
                controller.working_memory(),
                Err(LoopControllerError::WorkingMemoryUnavailable)
            ),
            "{field}"
        );
    }
    std::fs::write(&path, &original).unwrap();
    check_steps(&mut controller, &path, RUN, 1);
}

#[test]
fn a_previous_attempt_cannot_finish_a_retry_step() {
    use steerbox::domain::{AttemptReason, AttemptStatus, TaskRun};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("events.jsonl");
    let goal = GoalContract::new(
        GOAL,
        PROJECT,
        "inspect",
        vec![".".into()],
        vec![],
        vec!["manual_review".into()],
    );
    let mut task = TaskRun::new("run", "task", LoopBudget::new(40, 0, 0, 2, 0, 40, 40, 1)).unwrap();
    task.start_attempt("first", AttemptReason::Initial, None)
        .unwrap();
    task.finish_attempt("first", AttemptStatus::Failed, "failed", vec![], vec![])
        .unwrap();
    task.start_attempt("second", AttemptReason::Retry, Some("first".into()))
        .unwrap();
    let mut controller = ReadOnlyLoopController::start_with_task_run(
        EventLog::open(&path).unwrap(),
        goal,
        RUN,
        task,
    )
    .unwrap();
    controller.run_observation(STEP, BODY).unwrap();
    check_steps(&mut controller, &path, RUN, 1);
    let mut events = EventLog::read_existing(&path).unwrap();
    events.last_mut().unwrap().attempt_id = Some("first".into());
    let mut bytes = Vec::new();
    for event in events {
        serde_json::to_writer(&mut bytes, &event).unwrap();
        bytes.push(b'\n');
    }
    std::fs::write(path, bytes).unwrap();
    assert!(matches!(
        controller.working_memory(),
        Err(LoopControllerError::WorkingMemoryUnavailable)
    ));
}

#[test]
fn only_the_latest_32_steps_survive_in_log_order() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("events.jsonl");
    let mut controller = start(&path, RUN);
    for i in 1..=33 {
        controller
            .run_observation(format!("{STEP}-{i}"), BODY)
            .unwrap();
        if i >= 32 {
            check_steps(&mut controller, &path, RUN, i);
        }
    }
}

#[test]
fn working_memory_includes_validated_plan_metadata_without_identifiers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("events.jsonl");
    let goal = GoalContract::new(
        GOAL,
        PROJECT,
        "inspect repository",
        vec![".".into()],
        Vec::new(),
        vec!["manual_review".into()],
    );
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(&path).unwrap(),
        goal,
        RUN,
        format!("task-{RUN}"),
        LoopBudget::new(40, 0, 0, 1, 1, 40, 40, 1),
    )
    .unwrap();
    controller
        .begin_plan_execution(PlanRevision::initial("private-plan", GOAL, 1))
        .unwrap();
    controller
        .advance_plan_execution(PlanExecutionStage::Executing)
        .unwrap();
    let memory = controller.working_memory().unwrap();
    let plan = memory.plan().unwrap();
    assert_eq!(plan.plan_revision, 1);
    assert_eq!(plan.goal_revision, 1);
    assert_eq!(plan.stage, PlanExecutionStage::Executing);
    assert_eq!(plan.object_version, 2);
    assert_eq!(plan.terminal_sequence, None);
    assert_eq!(plan.verification_sequence, None);
    assert!(memory.recent_steps().is_empty());
    let debug = format!("{memory:?}");
    for marker in [PROJECT, GOAL, RUN, OTHER, STEP, BODY, "private-plan"] {
        assert!(!debug.contains(marker));
    }

    let revised = controller
        .revise_plan_objective(1, 2, "private revised objective")
        .unwrap();
    assert_eq!(revised.stage, PlanExecutionStage::Planning);
    let memory = controller.working_memory().unwrap();
    let plan = memory.plan().unwrap();
    assert_eq!(plan.plan_revision, 2);
    assert_eq!(plan.goal_revision, 2);
    assert_eq!(plan.stage, PlanExecutionStage::Planning);
    assert_eq!(plan.object_version, 3);
    let debug = format!("{memory:?}");
    assert!(!debug.contains("private revised objective"));
    assert!(!debug.contains("private-plan"));
}

#[test]
fn working_memory_plan_projection_fails_closed_and_allows_attempt_changes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("events.jsonl");
    let goal = GoalContract::new(
        GOAL,
        PROJECT,
        "inspect repository",
        vec![".".into()],
        Vec::new(),
        vec!["manual_review".into()],
    );
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(&path).unwrap(),
        goal,
        RUN,
        format!("task-{RUN}"),
        LoopBudget::new(40, 0, 0, 1, 1, 40, 40, 1),
    )
    .unwrap();
    controller
        .begin_plan_execution(PlanRevision::initial("plan", GOAL, 1))
        .unwrap();
    controller
        .advance_plan_execution(PlanExecutionStage::Executing)
        .unwrap();
    let original = std::fs::read(&path).unwrap();

    rewrite_event_file(&path, |rows| {
        rows.iter_mut()
            .find(|row| row["event_type"] == "plan_execution_started")
            .unwrap()["payload"]["plan_revision"] = 9.into();
    });
    assert!(matches!(
        controller.working_memory(),
        Err(LoopControllerError::WorkingMemoryUnavailable)
    ));
    std::fs::write(&path, &original).unwrap();
    assert_eq!(
        controller.working_memory().unwrap().plan().unwrap().stage,
        PlanExecutionStage::Executing
    );

    rewrite_event_file(&path, |rows| {
        rows.iter_mut()
            .find(|row| row["event_type"] == "plan_execution_stage_changed")
            .unwrap()["attempt_id"] = "fallback-attempt".into();
    });
    assert_eq!(
        controller.working_memory().unwrap().plan().unwrap().stage,
        PlanExecutionStage::Executing
    );
    std::fs::write(&path, &original).unwrap();

    let last_line = original[..original.len() - 1]
        .iter()
        .rposition(|byte| *byte == b'\n')
        .unwrap()
        + 1;
    std::fs::write(&path, &original[..last_line]).unwrap();
    assert!(matches!(
        controller.working_memory(),
        Err(LoopControllerError::WorkingMemoryUnavailable)
    ));
    std::fs::write(&path, &original).unwrap();

    controller
        .advance_plan_execution(PlanExecutionStage::Verifying)
        .unwrap();
    controller
        .advance_plan_execution(PlanExecutionStage::Completed)
        .unwrap();
    let memory = controller.working_memory().unwrap();
    let plan = memory.plan().unwrap();
    assert_eq!(plan.stage, PlanExecutionStage::Completed);
    assert!(plan.terminal_sequence.is_some());
    assert_eq!(plan.verification_sequence, None);

    rewrite_event_file(&path, |rows| {
        let end = rows
            .iter_mut()
            .find(|row| row["event_type"] == "plan_execution_completed")
            .unwrap();
        end["payload"]["verification_sequence"] = 2.into();
    });
    let memory = controller.working_memory().unwrap();
    assert_eq!(memory.plan().unwrap().verification_sequence, Some(2));
}
