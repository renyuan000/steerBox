use std::collections::VecDeque;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use steerbox::audit_store::{CheckpointStore, SideEffectLedger, TraceStore};
use steerbox::domain::{
    AttemptStatus, BudgetKind, EventEnvelope, GoalContract, HumanSteeringMode, LoopBudget,
    LoopStatus, PlanExecutionStage, PlanRevision, TaskRunStatus,
};
use steerbox::event_log::EventLog;
use steerbox::loop_controller::{
    LoopControllerError, LoopStopCondition, ModelActionRuntime, ReadOnlyLoopController,
};
use steerbox::memory::{
    MemoryCandidate, MemoryCandidateState, MemoryConfidence, MemoryPromotionDecision,
    MemoryProvenance, MemoryQuery, MemoryScope,
};
use steerbox::memory_store::MemoryStore;
use steerbox::model_adapter::{
    LocalFixtureModelAdapter, ModelAdapter, ModelAdapterError, ModelDecision, ModelRequest,
    ModelResponse, ModelResponseWithAction,
};
use steerbox::model_contracts::{ActionPathScope, ModelActionEnvelope, VerificationContract};
use steerbox::policy_gate::{PolicyDecision, PolicyGate, PolicyRequest, PolicyResult};
use steerbox::stream_reporter::{ProgressEvent, ProgressSink, ProgressStatus, ProgressSubject};
use steerbox::tool_call_store::ToolCallRecordStore;
use steerbox::tool_executor::{ReadOnlyToolExecutor, ToolCallInput, WorkspaceToolExecutor};
use steerbox::tool_registry::{
    ToolRegistry, MEMORY_CANDIDATE_RETRIEVAL_TOOL, PROJECT_MEMORY_PROMOTION_TOOL,
};
use steerbox::user_command_inbox::{
    CommandDrainStopReason, CommandKind, CommandPollResult, CommandPoller, CommandRead,
    CommandStatus, NonBlockingCommandReader, UserCommand, UserCommandInbox, UserCommandInboxError,
};

fn test_data_dir() -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock is after epoch")
        .as_nanos();
    PathBuf::from(format!("/temp/steerbox/test-loop-{nonce}"))
}

fn runtime_memory_candidate(
    candidate_id: &str,
    project_id: &str,
    scope: MemoryScope,
    goal_id: Option<&str>,
    task_id: Option<&str>,
    lifecycle_state: MemoryCandidateState,
) -> MemoryCandidate {
    MemoryCandidate::new(
        candidate_id,
        scope,
        project_id,
        goal_id,
        task_id,
        format!("claim for {candidate_id} password=synthetic-memory-secret"),
        MemoryProvenance {
            producer: "loop-controller-test".into(),
            source_kind: "verification".into(),
        },
        vec![format!("event:{candidate_id}")],
        MemoryConfidence::Medium,
        lifecycle_state,
    )
    .expect("runtime memory candidate is valid")
}

struct RecordingSink(Arc<Mutex<Vec<ProgressEvent>>>);

impl ProgressSink for RecordingSink {
    fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
        self.0.lock().expect("recording sink lock").push(event);
        Ok(())
    }
}

struct FailInitialAndTerminalLoopProgressSink(Arc<Mutex<Vec<ProgressStatus>>>);

impl ProgressSink for FailInitialAndTerminalLoopProgressSink {
    fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
        if event.subject == ProgressSubject::Loop {
            self.0
                .lock()
                .expect("progress status lock")
                .push(event.status);
            match event.status {
                ProgressStatus::Started => {
                    return Err(std::io::Error::other("synthetic initial progress failure"));
                }
                ProgressStatus::Failed => {
                    return Err(std::io::Error::other("synthetic terminal progress failure"));
                }
                _ => {}
            }
        }
        Ok(())
    }
}

struct FailStepProgressSink(ProgressStatus);

impl ProgressSink for FailStepProgressSink {
    fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
        if event.subject == ProgressSubject::Step && event.status == self.0 {
            return Err(std::io::Error::other("synthetic step progress failure"));
        }
        Ok(())
    }
}

struct BlockObservationCompletionAudit(PathBuf);

impl ProgressSink for BlockObservationCompletionAudit {
    fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
        if event.subject == ProgressSubject::Step && event.status == ProgressStatus::Started {
            fs::rename(&self.0, self.0.with_extension("saved"))?;
            fs::create_dir(&self.0)?;
        }
        Ok(())
    }
}

struct ActionFixtureAdapter {
    action: ModelActionEnvelope,
}

struct RecordingObservationAdapter {
    observations: Arc<Mutex<Vec<String>>>,
}

impl ModelAdapter for RecordingObservationAdapter {
    fn complete(&self, request: ModelRequest) -> Result<ModelResponse, ModelAdapterError> {
        self.observations
            .lock()
            .expect("observation lock")
            .push(request.observation);
        Ok(ModelResponse {
            decision: ModelDecision::ContinueObservation,
            summary: "recorded tool result".into(),
        })
    }
}

impl ModelAdapter for ActionFixtureAdapter {
    fn complete(&self, _request: ModelRequest) -> Result<ModelResponse, ModelAdapterError> {
        Ok(ModelResponse {
            decision: ModelDecision::ContinueObservation,
            summary: "fixture action proposed".into(),
        })
    }

    fn complete_with_action(
        &self,
        _request: ModelRequest,
    ) -> Result<ModelResponseWithAction, ModelAdapterError> {
        Ok(ModelResponseWithAction {
            decision: ModelDecision::ContinueObservation,
            summary: "fixture action proposed".into(),
            action: Some(self.action.clone()),
        })
    }
}

#[test]
fn controller_reports_safe_lifecycle_metadata_without_payloads() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let mut controller = ReadOnlyLoopController::start_with_progress_sink(
        EventLog::open(directory.join("events.jsonl")).expect("event log opens"),
        GoalContract::new(
            "goal-progress",
            "project-progress",
            "inspect repository",
            vec![".".into()],
            Vec::new(),
            vec!["completed".into()],
        ),
        "loop-progress",
        "task-run-progress",
        LoopBudget::new(2, 0, 0, 1, 0, 1, 1, 1),
        RecordingSink(recorded.clone()),
    )
    .expect("loop starts with progress sink");

    controller
        .run_observation("step-progress", "secret observation must not stream")
        .expect("observation succeeds");
    controller.complete().expect("loop completes");

    let events = recorded.lock().expect("recorded events lock");
    assert_eq!(events[0].subject, ProgressSubject::Loop);
    assert_eq!(events[0].status, ProgressStatus::Started);
    assert!(events.iter().any(|event| {
        event.subject == ProgressSubject::Step && event.status == ProgressStatus::Started
    }));
    assert!(events.iter().any(|event| {
        event.subject == ProgressSubject::Step && event.status == ProgressStatus::Completed
    }));
    assert!(events.iter().any(|event| {
        event.subject == ProgressSubject::Loop && event.status == ProgressStatus::Completed
    }));
    assert!(events
        .iter()
        .all(|event| { event.summary.as_deref() != Some("secret observation must not stream") }));
}

#[test]
fn controller_exposes_explicit_plan_execution_stage_lifecycle() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    let event_path = directory.join("events.jsonl");
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(&event_path).expect("event log opens"),
        GoalContract::new(
            "goal-plan-stage",
            "project-plan-stage",
            "inspect repository",
            vec!["markdown_link_check".into()],
            Vec::new(),
            vec!["completed".into()],
        ),
        "loop-plan-stage",
        "task-run-plan-stage",
        LoopBudget::new(2, 1, 0, 1, 0, 1, 1, 1),
    )
    .expect("loop starts");
    let plan = PlanRevision::initial("plan-stage", "goal-plan-stage", 1);
    let mut non_initial = plan.clone();
    non_initial.revision = 2;
    non_initial.parent_revision = Some(1);
    assert!(controller.begin_plan_execution(non_initial).is_err());
    let mut wrong_goal_revision = plan.clone();
    wrong_goal_revision.goal_revision = 2;
    assert!(controller
        .begin_plan_execution(wrong_goal_revision)
        .is_err());
    assert!(controller
        .begin_plan_execution(PlanRevision::initial("other-plan", "other-goal", 1))
        .is_err());
    assert!(controller.plan_execution().is_none());

    assert!(controller
        .advance_plan_execution(PlanExecutionStage::Executing)
        .is_err());
    controller
        .begin_markdown_plan(plan, &directory, "README.md")
        .expect("plan execution starts");
    assert!(controller.complete().is_err());
    controller
        .advance_plan_execution(PlanExecutionStage::Executing)
        .expect("plan enters execution");
    assert!(controller.complete().is_err());
    controller
        .begin_markdown_verification("[self](README.md)")
        .expect("plan enters verification");
    assert!(controller.complete().is_err());
    assert!(matches!(
        controller.advance_plan_execution(PlanExecutionStage::Completed),
        Err(LoopControllerError::PlanVerificationRequired)
    ));
    fs::write(directory.join("README.md"), "[self](README.md)").unwrap();
    controller
        .verify_markdown_plan(&ToolRegistry::baseline().unwrap(), &PolicyGate::new())
        .expect("plan verifies");
    assert_eq!(controller.budget().tool_calls_used, 1);
    assert_eq!(
        controller.plan_execution().unwrap().stage,
        PlanExecutionStage::Completed
    );
    assert!(controller
        .advance_plan_execution(PlanExecutionStage::Failed)
        .is_err());

    let events = EventLog::open(event_path)
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    assert_eq!(
        events
            .iter()
            .map(|event| event.event_type.as_str())
            .collect::<Vec<_>>(),
        vec![
            "loop_started",
            "plan_execution_started",
            "plan_execution_stage_changed",
            "plan_execution_stage_changed",
            "policy_decision",
            "tool_call_requested",
            "tool_call_completed",
            "plan_execution_completed",
        ]
    );
    assert_eq!(
        events[7].payload["verification_sequence"],
        events[6].sequence_no.unwrap()
    );
    let audit_json = serde_json::to_string(&events).expect("events serialize");
    assert!(!audit_json.contains("objective"));
    assert!(controller
        .task_run()
        .attempts
        .last()
        .unwrap()
        .evidence_refs
        .iter()
        .any(|reference| reference.contains("plan_execution")));
    controller.complete().expect("verified plan can finish");
    assert_eq!(
        controller.task_run().attempts[0].verification_status,
        "passed"
    );
}

#[test]
fn controller_evaluates_and_deduplicates_stop_condition_audit() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    let event_path = directory.join("events.jsonl");
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(&event_path).expect("event log opens"),
        GoalContract::new(
            "goal-stop-condition",
            "project-stop-condition",
            "inspect repository",
            vec![".".into()],
            Vec::new(),
            vec!["completed".into()],
        ),
        "loop-stop-condition",
        "task-run-stop-condition",
        LoopBudget::new(2, 1, 1, 1, 0, 1, 1, 1),
    )
    .expect("loop starts");

    assert_eq!(controller.evaluate_stop_condition().unwrap(), None);
    controller
        .run_observation("step-stop-condition", "observed")
        .expect("observation completes");
    controller.complete().expect("loop completes");
    assert_eq!(
        controller.evaluate_stop_condition().unwrap(),
        Some(LoopStopCondition::Completed)
    );
    assert_eq!(
        controller.evaluate_stop_condition().unwrap(),
        Some(LoopStopCondition::Completed)
    );
    let events = EventLog::open(event_path)
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type == "loop_stop_condition")
            .count(),
        1
    );
}

#[test]
fn controller_reports_step_budget_stop_without_changing_loop_state() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    let event_path = directory.join("events.jsonl");
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(&event_path).expect("event log opens"),
        GoalContract::new(
            "goal-stop-budget",
            "project-stop-budget",
            "inspect repository",
            vec![".".into()],
            Vec::new(),
            vec!["completed".into()],
        ),
        "loop-stop-budget",
        "task-run-stop-budget",
        LoopBudget::new(0, 0, 0, 1, 0, 1, 1, 1),
    )
    .expect("loop starts");

    assert!(matches!(
        controller.run_observation("step-stop-budget", "not executed"),
        Err(LoopControllerError::BudgetExhausted(BudgetKind::Steps))
    ));
    assert_eq!(
        controller.evaluate_stop_condition().unwrap(),
        Some(LoopStopCondition::BudgetExhausted(BudgetKind::Steps))
    );
    assert_eq!(controller.status(), LoopStatus::Running);
    let events = EventLog::open(event_path)
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    let stop_event = events
        .iter()
        .find(|event| event.event_type == "loop_stop_condition")
        .expect("stop condition is audited");
    assert_eq!(stop_event.payload["condition"], "budget_exhausted");
    assert_eq!(stop_event.payload["budget_kind"], "Steps");
}

#[test]
fn initial_progress_failure_and_close_audit_failure() {
    struct BlockCloseAudit(PathBuf);

    impl ProgressSink for BlockCloseAudit {
        fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
            if event.subject == ProgressSubject::Loop && event.status == ProgressStatus::Started {
                fs::rename(&self.0, self.0.with_extension("saved"))?;
                fs::create_dir(&self.0)?;
                return Err(std::io::Error::other("private initial progress failure"));
            }
            Ok(())
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("private-events.jsonl");
    let error = ReadOnlyLoopController::start_with_progress_sink(
        EventLog::open(&path).unwrap(),
        GoalContract::new(
            "goal",
            "project",
            "inspect repository",
            vec![".".into()],
            Vec::new(),
            vec!["completed".into()],
        ),
        "loop",
        "task",
        LoopBudget::new(2, 0, 0, 1, 0, 1, 1, 1),
        BlockCloseAudit(path.clone()),
    )
    .expect_err("initial progress failure must prevent controller creation");

    let display = error.to_string();
    let LoopControllerError::InitialProgressAndCloseFailed {
        original_error,
        close_error,
    } = error
    else {
        panic!("expected both initial progress and close audit errors");
    };
    assert!(matches!(
        *original_error,
        LoopControllerError::ProgressReport(ref message) if message == "private initial progress failure"
    ));
    assert!(matches!(*close_error, LoopControllerError::EventLog(_)));
    assert!(!display.contains("private initial progress failure"));
    assert!(!display.contains("private-events.jsonl"));
    assert!(!display.contains(&close_error.to_string()));

    assert!(path.is_dir());
    let events = EventLog::open(path.with_extension("saved"))
        .unwrap()
        .read_all()
        .unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].event_type, "loop_started");
    assert_eq!(events[0].loop_run_id.as_deref(), Some("loop"));
}

#[test]
fn initial_progress_failure_closes_the_persisted_loop_lifecycle() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    let event_path = directory.join("events.jsonl");
    let reported_statuses = Arc::new(Mutex::new(Vec::new()));

    let result = ReadOnlyLoopController::start_with_progress_sink(
        EventLog::open(&event_path).expect("event log opens"),
        GoalContract::new(
            "goal-initial-progress-failure",
            "project-initial-progress-failure",
            "inspect repository",
            vec![".".into()],
            Vec::new(),
            vec!["completed".into()],
        ),
        "loop-initial-progress-failure",
        "task-run-initial-progress-failure",
        LoopBudget::new(2, 0, 0, 1, 0, 1, 1, 1),
        FailInitialAndTerminalLoopProgressSink(reported_statuses.clone()),
    );

    match result {
        Err(LoopControllerError::ProgressReport(message)) => {
            assert!(message.contains("synthetic initial progress failure"));
            assert!(!message.contains("synthetic terminal progress failure"));
        }
        Err(error) => panic!("initial callback error should be preserved, got {error}"),
        Ok(_) => panic!("initial callback failure should prevent controller creation"),
    }

    assert_eq!(
        *reported_statuses.lock().expect("progress status lock"),
        vec![ProgressStatus::Started, ProgressStatus::Failed]
    );
    let events = EventLog::open(event_path)
        .expect("event log reopens")
        .read_all()
        .expect("lifecycle events read");
    let started_position = events
        .iter()
        .position(|event| event.event_type == "loop_started")
        .expect("loop start is audited");
    let failed_position = events
        .iter()
        .position(|event| event.event_type == "loop_failed")
        .expect("failed loop closure is audited");
    assert!(started_position < failed_position);
    assert!(!events
        .iter()
        .any(|event| event.event_type == "loop_completed"));
    let audit_json = serde_json::to_string(&events).expect("events serialize");
    assert!(!audit_json.contains("synthetic initial progress failure"));
    assert!(!audit_json.contains("synthetic terminal progress failure"));
}

#[test]
fn observation_progress_failure_closes_run_without_rewriting_completed_step() {
    for failed_status in [ProgressStatus::Started, ProgressStatus::Completed] {
        let directory = tempfile::tempdir().expect("test directory creates");
        let event_path = directory.path().join("events.jsonl");
        let mut controller = ReadOnlyLoopController::start_with_progress_sink(
            EventLog::open(&event_path).expect("event log opens"),
            GoalContract::new(
                "goal-observation-failure",
                "project-observation-failure",
                "inspect repository",
                vec![".".into()],
                Vec::new(),
                vec!["completed".into()],
            ),
            "loop-observation-failure",
            "task-run-observation-failure",
            LoopBudget::new(2, 0, 0, 1, 0, 1, 1, 1),
            FailStepProgressSink(failed_status),
        )
        .expect("loop starts");

        assert!(matches!(
            controller.run_observation("step-observation-failure", "password=synthetic-secret"),
            Err(LoopControllerError::ProgressReport(message))
                if message.contains("synthetic step progress failure")
        ));
        assert_eq!(controller.status(), LoopStatus::Failed);
        assert_eq!(controller.task_run().status, TaskRunStatus::Failed);
        assert!(controller.task_run().finished_at.is_some());
        let attempt = controller
            .task_run()
            .attempts
            .last()
            .expect("attempt exists");
        assert_eq!(attempt.status, AttemptStatus::Failed);
        assert!(attempt.finished_at.is_some());
        assert_eq!(attempt.verification_status, "observation_step_failed");
        assert_eq!(controller.budget().steps_used, 1);
        assert!(matches!(
            controller.run_observation("late-step", "must not run"),
            Err(LoopControllerError::Terminal)
        ));
        assert!(matches!(
            controller.complete(),
            Err(LoopControllerError::Terminal)
        ));

        let events = EventLog::open(event_path)
            .expect("event log reopens")
            .read_all()
            .expect("events read");
        let step_terminal = if failed_status == ProgressStatus::Started {
            "step_failed"
        } else {
            "step_completed"
        };
        assert_eq!(
            events
                .iter()
                .map(|event| event.event_type.as_str())
                .collect::<Vec<_>>(),
            vec!["loop_started", "step_started", step_terminal, "loop_failed"]
        );
        let audit_json = serde_json::to_string(&events).expect("events serialize");
        assert!(!audit_json.contains("synthetic-secret"));
        assert!(!audit_json.contains("synthetic step progress failure"));
    }
}

#[test]
fn observation_audit_failure_seals_in_memory_run_even_if_failure_audit_is_unwritable() {
    for block_completion in [false, true] {
        let directory = tempfile::tempdir().expect("test directory creates");
        let event_path = directory.path().join("events.jsonl");
        let mut controller = ReadOnlyLoopController::start_with_progress_sink(
            EventLog::open(&event_path).expect("event log opens"),
            GoalContract::new(
                "goal-observation-audit-failure",
                "project-observation-audit-failure",
                "inspect repository",
                vec![".".into()],
                Vec::new(),
                vec!["completed".into()],
            ),
            "loop-observation-audit-failure",
            "task-run-observation-audit-failure",
            LoopBudget::new(2, 0, 0, 1, 0, 1, 1, 1),
            BlockObservationCompletionAudit(event_path.clone()),
        )
        .expect("loop starts");
        if !block_completion {
            fs::rename(&event_path, event_path.with_extension("saved")).expect("audit moves");
            fs::create_dir(&event_path).expect("audit path blocked");
        }

        assert!(matches!(
            controller.run_observation("step-observation-audit-failure", "not completed"),
            Err(LoopControllerError::EventLog(_))
        ));
        assert_eq!(controller.status(), LoopStatus::Failed);
        assert_eq!(controller.task_run().status, TaskRunStatus::Failed);
        assert_eq!(
            controller.task_run().attempts.last().unwrap().status,
            AttemptStatus::Failed
        );
        assert_eq!(controller.budget().steps_used, 1);

        // Restoring audit availability must not allow the same run to resume.
        fs::remove_dir(&event_path).expect("empty blocking directory removes");
        fs::rename(event_path.with_extension("saved"), &event_path).expect("audit restores");
        assert!(matches!(
            controller.run_observation("late-step", "must not run"),
            Err(LoopControllerError::Terminal)
        ));
        assert!(matches!(
            controller.complete(),
            Err(LoopControllerError::Terminal)
        ));
        let events = EventLog::open(event_path).unwrap().read_all().unwrap();
        assert_eq!(events.len(), if block_completion { 2 } else { 1 });
        assert!(!events
            .iter()
            .any(|event| event.event_type == "step_completed"));
    }
}

#[test]
fn observation_does_not_contradict_completion_when_append_fails_after_write() {
    let directory = tempfile::tempdir().expect("test directory creates");
    let event_path = directory.path().join("events.jsonl");
    let mut seed = steerbox::domain::EventEnvelope::new(
        "test",
        "seed",
        "seed",
        "seed",
        "seed",
        serde_json::json!({}),
    )
    .unwrap();
    // The completion append writes MAX, then fails advancing its sequence.
    seed.sequence_no = Some(u64::MAX - 3);
    fs::write(
        &event_path,
        format!("{}\n", serde_json::to_string(&seed).unwrap()),
    )
    .unwrap();
    let log_reader = EventLog::open(&event_path).unwrap();
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(&event_path).unwrap(),
        GoalContract::new(
            "goal-uncertain-completion",
            "project-uncertain-completion",
            "inspect repository",
            vec![".".into()],
            Vec::new(),
            vec!["completed".into()],
        ),
        "loop-uncertain-completion",
        "task-run-uncertain-completion",
        LoopBudget::new(2, 0, 0, 1, 0, 1, 1, 1),
    )
    .unwrap();

    assert!(matches!(
        controller.run_observation("step-uncertain-completion", "observed"),
        Err(LoopControllerError::EventLog(_))
    ));
    assert_eq!(controller.status(), LoopStatus::Failed);
    // Read through the existing handle: reopening deliberately rejects overflow.
    let events = log_reader.read_all().unwrap();
    assert!(events
        .iter()
        .any(|event| event.event_type == "step_completed"));
    assert!(!events.iter().any(|event| event.event_type == "step_failed"));
}

#[test]
fn controller_retrieves_memory_candidates_only_when_explicitly_requested() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    let event_path = directory.join("events.jsonl");
    let memory_store = MemoryStore::open(directory.join("memory.jsonl"));
    for candidate in [
        runtime_memory_candidate(
            "project-visible",
            "project-memory-runtime",
            MemoryScope::Project,
            None,
            None,
            MemoryCandidateState::New,
        ),
        runtime_memory_candidate(
            "goal-visible",
            "project-memory-runtime",
            MemoryScope::Goal,
            Some("goal-memory-runtime"),
            None,
            MemoryCandidateState::New,
        ),
        runtime_memory_candidate(
            "task-visible",
            "project-memory-runtime",
            MemoryScope::Task,
            Some("goal-memory-runtime"),
            Some("task-run-memory-runtime"),
            MemoryCandidateState::New,
        ),
        runtime_memory_candidate(
            "rejected",
            "project-memory-runtime",
            MemoryScope::Goal,
            Some("goal-memory-runtime"),
            None,
            MemoryCandidateState::Rejected,
        ),
        runtime_memory_candidate(
            "foreign-project",
            "project-other",
            MemoryScope::Project,
            None,
            None,
            MemoryCandidateState::New,
        ),
    ] {
        memory_store
            .append(&candidate)
            .expect("memory candidate appends");
    }

    let mut goal = GoalContract::new(
        "goal-memory-runtime",
        "project-memory-runtime",
        "inspect repository",
        vec![".".into()],
        Vec::new(),
        vec!["completed".into()],
    );
    goal.allowed_tools = vec![MEMORY_CANDIDATE_RETRIEVAL_TOOL.into()];
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(&event_path).expect("event log opens"),
        goal,
        "loop-memory-runtime",
        "task-run-memory-runtime",
        LoopBudget::new(2, 0, 0, 1, 0, 1, 1, 1),
    )
    .expect("loop starts");
    let query = MemoryQuery::new(
        "project-memory-runtime",
        Some("goal-memory-runtime"),
        Some("task-run-memory-runtime"),
    )
    .expect("memory query is valid");

    let retrieved = controller
        .retrieve_memory_candidates(&memory_store, &query, "memory-read-1")
        .expect("memory retrieval succeeds");

    assert_eq!(
        retrieved
            .iter()
            .map(|candidate| candidate.candidate_id.as_str())
            .collect::<Vec<_>>(),
        vec!["goal-visible", "project-visible", "task-visible"]
    );
    assert_eq!(controller.status(), LoopStatus::Running);
    let events = EventLog::open(&event_path)
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    let policy = events
        .iter()
        .find(|event| event.event_type == "policy_decision")
        .expect("candidate retrieval policy is recorded");
    assert_eq!(policy.payload["decision"], "allow");
    assert_eq!(policy.payload["tool_id"], MEMORY_CANDIDATE_RETRIEVAL_TOOL);
    assert!(
        policy.sequence_no
            < events
                .iter()
                .find(|event| { event.event_type == "memory_retrieval_requested" })
                .unwrap()
                .sequence_no
    );
    let retrieval_events = events
        .iter()
        .filter(|event| event.event_type.starts_with("memory_retrieval_"))
        .collect::<Vec<_>>();
    assert_eq!(
        retrieval_events
            .iter()
            .map(|event| event.event_type.as_str())
            .collect::<Vec<_>>(),
        vec![
            "memory_retrieval_requested",
            "memory_retrieval_filtered",
            "memory_retrieval_used"
        ]
    );
    assert_eq!(
        retrieval_events[0].payload["project_id"],
        "project-memory-runtime"
    );
    assert_eq!(retrieval_events[1].payload["candidate_count"], 3);
    assert_eq!(
        retrieval_events[1].payload["candidate_ids"],
        serde_json::json!(["goal-visible", "project-visible", "task-visible"])
    );
    assert_eq!(
        retrieval_events[2].payload["usage"],
        "returned_metadata_only"
    );
    assert!(retrieval_events.iter().all(|event| {
        let payload = event.payload.to_string();
        !payload.contains("synthetic-memory-secret") && !payload.contains("event:")
    }));
}

#[test]
fn controller_records_memory_candidate_with_metadata_only_event_lineage() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    let event_path = directory.join("events.jsonl");
    let memory_store = MemoryStore::open(directory.join("memory.jsonl"));
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(&event_path).expect("event log opens"),
        GoalContract::new(
            "goal-memory-write",
            "project-memory-write",
            "record a candidate",
            vec![".".into()],
            Vec::new(),
            vec!["completed".into()],
        ),
        "loop-memory-write",
        "task-run-memory-write",
        LoopBudget::new(3, 0, 0, 1, 0, 1, 1, 1),
    )
    .expect("loop starts");
    controller
        .run_observation("source-step", "verified source observation")
        .expect("source event is recorded");
    let candidate = MemoryCandidate::new(
        "candidate-recorded",
        MemoryScope::Project,
        "project-memory-write",
        None,
        None,
        "candidate claim password=synthetic-memory-secret",
        MemoryProvenance {
            producer: "controller-test".into(),
            source_kind: "verification".into(),
        },
        vec!["source-step:completed".into()],
        MemoryConfidence::Medium,
        MemoryCandidateState::New,
    )
    .expect("candidate is valid");

    controller
        .record_memory_candidate(&memory_store, &candidate, "memory-write-1")
        .expect("candidate recording succeeds");

    let stored = memory_store.read_all().expect("memory store reads");
    assert_eq!(stored, vec![candidate.clone()]);
    let events = EventLog::open(&event_path)
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    let written = events
        .iter()
        .find(|event| event.event_type == "memory_candidate_written")
        .expect("candidate write event exists");
    assert_eq!(written.payload["candidate_id"], "candidate-recorded");
    assert_eq!(written.payload["source_event_count"], 1);
    assert_eq!(written.payload["scope"], "project");
    let payload = written.payload.to_string();
    assert!(!payload.contains("candidate claim"));
    assert!(!payload.contains("synthetic-memory-secret"));
    assert!(!payload.contains("verified source observation"));
}

#[test]
fn controller_rejects_memory_candidate_scope_before_write_or_event() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    let event_path = directory.join("events.jsonl");
    let memory_store = MemoryStore::open(directory.join("memory.jsonl"));
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(&event_path).expect("event log opens"),
        GoalContract::new(
            "goal-memory-scope-write",
            "project-memory-scope-write",
            "record a candidate",
            vec![".".into()],
            Vec::new(),
            vec!["completed".into()],
        ),
        "loop-memory-scope-write",
        "task-run-memory-scope-write",
        LoopBudget::new(2, 0, 0, 1, 0, 1, 1, 1),
    )
    .expect("loop starts");
    let candidate = runtime_memory_candidate(
        "foreign-candidate",
        "foreign-project",
        MemoryScope::Project,
        None,
        None,
        MemoryCandidateState::New,
    );

    assert!(matches!(
        controller.record_memory_candidate(&memory_store, &candidate, "memory-write-scope"),
        Err(LoopControllerError::MemoryCandidateScopeMismatch)
    ));
    assert!(memory_store
        .read_all()
        .expect("memory store reads")
        .is_empty());
    let events = EventLog::open(&event_path)
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    assert!(events
        .iter()
        .all(|event| !event.event_type.starts_with("memory_candidate_write_")));
}

#[test]
fn controller_records_duplicate_memory_candidate_failure_without_success_event() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    let event_path = directory.join("events.jsonl");
    let memory_store = MemoryStore::open(directory.join("memory.jsonl"));
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(&event_path).expect("event log opens"),
        GoalContract::new(
            "goal-memory-duplicate",
            "project-memory-duplicate",
            "record a candidate",
            vec![".".into()],
            Vec::new(),
            vec!["completed".into()],
        ),
        "loop-memory-duplicate",
        "task-run-memory-duplicate",
        LoopBudget::new(4, 0, 0, 1, 0, 1, 1, 1),
    )
    .expect("loop starts");
    controller
        .run_observation("source-step", "verified source observation")
        .expect("source event is recorded");
    let candidate = MemoryCandidate::new(
        "candidate-duplicate",
        MemoryScope::Project,
        "project-memory-duplicate",
        None,
        None,
        "candidate claim",
        MemoryProvenance {
            producer: "controller-test".into(),
            source_kind: "verification".into(),
        },
        vec!["source-step:completed".into()],
        MemoryConfidence::Medium,
        MemoryCandidateState::New,
    )
    .expect("candidate is valid");

    controller
        .record_memory_candidate(&memory_store, &candidate, "memory-write-first")
        .expect("first candidate recording succeeds");
    let error = controller
        .record_memory_candidate(&memory_store, &candidate, "memory-write-duplicate")
        .expect_err("duplicate candidate is rejected");
    assert!(matches!(error, LoopControllerError::MemoryStore(_)));

    let events = EventLog::open(&event_path)
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    assert!(events.iter().any(|event| {
        event.event_type == "memory_candidate_write_failed"
            && event.payload["failure_class"] == "duplicate_candidate"
    }));
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type == "memory_candidate_written")
            .count(),
        1
    );
}

#[test]
fn controller_records_promotion_decision_without_activating_candidate() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    let event_path = directory.join("events.jsonl");
    let memory_store = MemoryStore::open(directory.join("memory.jsonl"));
    let goal = GoalContract::new(
        "goal-memory-promotion",
        "project-memory-promotion",
        "record a promotion decision",
        vec![".".into()],
        Vec::new(),
        vec!["completed".into()],
    );
    let mut event_log = EventLog::open(&event_path).expect("event log opens");
    let record_policy = |event_log: &mut EventLog,
                         id: &str,
                         tool: &str,
                         project_id: &str,
                         goal_id: &str,
                         task_run_id: &str,
                         loop_run_id: &str,
                         decision: PolicyDecision| {
        let request = PolicyRequest {
            policy_event_id: id.into(),
            tool_id: tool.into(),
            project_id: project_id.into(),
            goal_id: goal_id.into(),
            task_run_id: task_run_id.into(),
            loop_run_id: loop_run_id.into(),
            step_id: "promotion-1".into(),
            correlation_id: "loop-memory-promotion".into(),
            human_steering_mode: HumanSteeringMode::HumanSteerableLoop,
        };
        let result = PolicyResult {
            decision,
            reason: "fixture policy".into(),
            tool_id: tool.into(),
            side_effect_class: None,
            risk_level: None,
        };
        PolicyGate::new()
            .record_decision(event_log, &request, &result)
            .unwrap();
    };
    record_policy(
        &mut event_log,
        "policy-decision-1",
        PROJECT_MEMORY_PROMOTION_TOOL,
        "project-memory-promotion",
        "goal-memory-promotion",
        "task-run-memory-promotion",
        "loop-memory-promotion",
        PolicyDecision::RequireHumanApproval,
    );
    record_policy(
        &mut event_log,
        "policy-decision-block",
        PROJECT_MEMORY_PROMOTION_TOOL,
        "project-memory-promotion",
        "goal-memory-promotion",
        "task-run-memory-promotion",
        "loop-memory-promotion",
        PolicyDecision::Block,
    );
    record_policy(
        &mut event_log,
        "policy-decision-warn",
        PROJECT_MEMORY_PROMOTION_TOOL,
        "project-memory-promotion",
        "goal-memory-promotion",
        "task-run-memory-promotion",
        "loop-memory-promotion",
        PolicyDecision::Warn,
    );
    record_policy(
        &mut event_log,
        "policy-decision-wrong-tool",
        "git_status",
        "project-memory-promotion",
        "goal-memory-promotion",
        "task-run-memory-promotion",
        "loop-memory-promotion",
        PolicyDecision::Allow,
    );
    record_policy(
        &mut event_log,
        "policy-decision-wrong-goal",
        PROJECT_MEMORY_PROMOTION_TOOL,
        "project-memory-promotion",
        "other-goal",
        "task-run-memory-promotion",
        "loop-memory-promotion",
        PolicyDecision::Allow,
    );
    record_policy(
        &mut event_log,
        "policy-decision-wrong-project",
        PROJECT_MEMORY_PROMOTION_TOOL,
        "other-project",
        "goal-memory-promotion",
        "task-run-memory-promotion",
        "loop-memory-promotion",
        PolicyDecision::Allow,
    );
    record_policy(
        &mut event_log,
        "policy-decision-wrong-task",
        PROJECT_MEMORY_PROMOTION_TOOL,
        "project-memory-promotion",
        "goal-memory-promotion",
        "other-task",
        "loop-memory-promotion",
        PolicyDecision::Allow,
    );
    record_policy(
        &mut event_log,
        "policy-decision-wrong-loop",
        PROJECT_MEMORY_PROMOTION_TOOL,
        "project-memory-promotion",
        "goal-memory-promotion",
        "task-run-memory-promotion",
        "other-loop",
        PolicyDecision::Allow,
    );
    record_policy(
        &mut event_log,
        "policy-decision-require-checkpoint",
        PROJECT_MEMORY_PROMOTION_TOOL,
        "project-memory-promotion",
        "goal-memory-promotion",
        "task-run-memory-promotion",
        "loop-memory-promotion",
        PolicyDecision::RequireCheckpoint,
    );
    record_policy(
        &mut event_log,
        "policy-decision-duplicate",
        PROJECT_MEMORY_PROMOTION_TOOL,
        "project-memory-promotion",
        "goal-memory-promotion",
        "task-run-memory-promotion",
        "loop-memory-promotion",
        PolicyDecision::Allow,
    );
    record_policy(
        &mut event_log,
        "policy-decision-duplicate",
        PROJECT_MEMORY_PROMOTION_TOOL,
        "project-memory-promotion",
        "goal-memory-promotion",
        "task-run-memory-promotion",
        "loop-memory-promotion",
        PolicyDecision::Allow,
    );
    let mut schema_event = EventEnvelope::new(
        "policy",
        "policy-decision-schema-v2",
        "policy_decision",
        PROJECT_MEMORY_PROMOTION_TOOL,
        "loop-memory-promotion",
        serde_json::json!({"decision":"allow","reason":"fixture policy","tool_id":PROJECT_MEMORY_PROMOTION_TOOL}),
    )
    .unwrap();
    schema_event.schema_version = 2;
    schema_event.project_id = Some("project-memory-promotion".into());
    schema_event.goal_id = Some("goal-memory-promotion".into());
    schema_event.task_run_id = Some("task-run-memory-promotion".into());
    schema_event.loop_run_id = Some("loop-memory-promotion".into());
    schema_event.step_id = Some("promotion-1".into());
    event_log.append(schema_event).unwrap();
    let mut bad_decision = EventEnvelope::new(
        "policy",
        "policy-decision-bad-decision",
        "policy_decision",
        PROJECT_MEMORY_PROMOTION_TOOL,
        "loop-memory-promotion",
        serde_json::json!({"decision":"bogus","reason":"fixture policy","tool_id":PROJECT_MEMORY_PROMOTION_TOOL}),
    )
    .unwrap();
    bad_decision.project_id = Some("project-memory-promotion".into());
    bad_decision.goal_id = Some("goal-memory-promotion".into());
    bad_decision.task_run_id = Some("task-run-memory-promotion".into());
    bad_decision.loop_run_id = Some("loop-memory-promotion".into());
    bad_decision.step_id = Some("promotion-1".into());
    event_log.append(bad_decision).unwrap();
    let mut missing_decision = EventEnvelope::new(
        "policy",
        "policy-decision-missing-decision",
        "policy_decision",
        PROJECT_MEMORY_PROMOTION_TOOL,
        "loop-memory-promotion",
        serde_json::json!({"reason":"fixture policy","tool_id":PROJECT_MEMORY_PROMOTION_TOOL}),
    )
    .unwrap();
    missing_decision.project_id = Some("project-memory-promotion".into());
    missing_decision.goal_id = Some("goal-memory-promotion".into());
    missing_decision.task_run_id = Some("task-run-memory-promotion".into());
    missing_decision.loop_run_id = Some("loop-memory-promotion".into());
    missing_decision.step_id = Some("promotion-1".into());
    event_log.append(missing_decision).unwrap();
    let mut controller = ReadOnlyLoopController::start(
        event_log,
        goal,
        "loop-memory-promotion",
        "task-run-memory-promotion",
        LoopBudget::new(3, 0, 0, 1, 0, 1, 1, 1),
    )
    .expect("loop starts");
    controller
        .run_observation("source-step", "verified source observation")
        .expect("source event is recorded");
    let candidate = MemoryCandidate::new(
        "candidate-promotion",
        MemoryScope::Project,
        "project-memory-promotion",
        None,
        None,
        "candidate claim password=synthetic-memory-secret",
        MemoryProvenance {
            producer: "controller-test".into(),
            source_kind: "verification".into(),
        },
        vec!["source-step:completed".into()],
        MemoryConfidence::High,
        MemoryCandidateState::New,
    )
    .expect("candidate is valid");
    controller
        .record_memory_candidate(&memory_store, &candidate, "memory-write-promotion")
        .expect("candidate recording succeeds");
    let before = memory_store.read_all().expect("memory store reads");

    controller
        .record_memory_promotion_decision(
            &candidate,
            "promotion-1",
            MemoryScope::Project,
            MemoryScope::Project,
            MemoryPromotionDecision::Accept,
            "validated password=synthetic-memory-secret",
            &["source-step:completed".into()],
            "policy-decision-1",
            Some("human-review-1"),
        )
        .expect("promotion decision audit succeeds");

    assert_eq!(
        memory_store.read_all().expect("memory store rereads"),
        before
    );
    controller
        .record_memory_promotion_decision(
            &candidate,
            "promotion-supersede",
            MemoryScope::Project,
            MemoryScope::Project,
            MemoryPromotionDecision::Supersede,
            "validated supersede",
            &["source-step:completed".into()],
            "policy-decision-1",
            Some("human-review-2"),
        )
        .expect("supersede decision audit succeeds");
    controller
        .record_memory_promotion_decision(
            &candidate,
            "promotion-reject",
            MemoryScope::Project,
            MemoryScope::Project,
            MemoryPromotionDecision::Reject,
            "rejected by block policy",
            &[],
            "policy-decision-block",
            None,
        )
        .expect("reject decision audit accepts a block policy");
    controller
        .record_memory_promotion_decision(
            &candidate,
            "promotion-defer",
            MemoryScope::Project,
            MemoryScope::Project,
            MemoryPromotionDecision::Defer,
            "deferred by warn policy",
            &[],
            "policy-decision-warn",
            None,
        )
        .expect("defer decision audit accepts a warn policy");
    let events = EventLog::open(&event_path)
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    let decision = events
        .iter()
        .find(|event| event.event_type == "memory_promotion_decision_recorded")
        .expect("promotion decision event exists");
    assert_eq!(decision.payload["decision"], "accept");
    assert_eq!(decision.payload["materialized"], false);
    assert_eq!(decision.payload["validation_ref_count"], 1);
    assert_eq!(decision.payload["policy_decision_ref"], "policy-decision-1");
    assert_eq!(decision.payload["from_scope"], "project");
    assert_eq!(decision.payload["to_scope"], "project");
    let payload = decision.payload.to_string();
    assert!(!payload.contains("synthetic-memory-secret"));
    assert!(!payload.contains("validated password"));

    let event_count_before_invalid = events.len();
    let loop_started_id = events
        .iter()
        .find(|event| event.event_type == "loop_started")
        .expect("loop started event")
        .event_id
        .clone();
    let before_invalid = memory_store.read_all().expect("memory store reads");
    let invalid_cases = [
        (
            "to_scope",
            MemoryScope::Goal,
            MemoryPromotionDecision::Accept,
            "policy-decision-1",
        ),
        (
            "to_scope",
            MemoryScope::Task,
            MemoryPromotionDecision::Accept,
            "policy-decision-1",
        ),
        (
            "policy_decision_ref",
            MemoryScope::Project,
            MemoryPromotionDecision::Accept,
            "missing-policy",
        ),
        (
            "policy_decision_ref",
            MemoryScope::Project,
            MemoryPromotionDecision::Accept,
            "policy-decision-block",
        ),
        (
            "policy_decision_ref",
            MemoryScope::Project,
            MemoryPromotionDecision::Accept,
            "policy-decision-warn",
        ),
        (
            "policy_decision_ref",
            MemoryScope::Project,
            MemoryPromotionDecision::Accept,
            "policy-decision-wrong-tool",
        ),
        (
            "policy_decision_ref",
            MemoryScope::Project,
            MemoryPromotionDecision::Accept,
            "policy-decision-wrong-goal",
        ),
        (
            "policy_decision_ref",
            MemoryScope::Project,
            MemoryPromotionDecision::Accept,
            "policy-decision-wrong-project",
        ),
        (
            "policy_decision_ref",
            MemoryScope::Project,
            MemoryPromotionDecision::Accept,
            "policy-decision-wrong-task",
        ),
        (
            "policy_decision_ref",
            MemoryScope::Project,
            MemoryPromotionDecision::Accept,
            "policy-decision-wrong-loop",
        ),
        (
            "policy_decision_ref",
            MemoryScope::Project,
            MemoryPromotionDecision::Accept,
            "policy-decision-require-checkpoint",
        ),
        (
            "policy_decision_ref",
            MemoryScope::Project,
            MemoryPromotionDecision::Accept,
            "policy-decision-duplicate",
        ),
        (
            "policy_decision_ref",
            MemoryScope::Project,
            MemoryPromotionDecision::Accept,
            "policy-decision-schema-v2",
        ),
        (
            "policy_decision_ref",
            MemoryScope::Project,
            MemoryPromotionDecision::Accept,
            "policy-decision-bad-decision",
        ),
        (
            "policy_decision_ref",
            MemoryScope::Project,
            MemoryPromotionDecision::Accept,
            "policy-decision-missing-decision",
        ),
        (
            "policy_decision_ref",
            MemoryScope::Project,
            MemoryPromotionDecision::Accept,
            loop_started_id.as_str(),
        ),
    ];
    for (index, (field, to_scope, decision, policy_ref)) in invalid_cases.into_iter().enumerate() {
        let error = controller
            .record_memory_promotion_decision(
                &candidate,
                format!("promotion-invalid-{index}"),
                MemoryScope::Project,
                to_scope,
                decision,
                "validated invalid promotion",
                &["source-step:completed".into()],
                policy_ref,
                Some("human-review-invalid"),
            )
            .expect_err("invalid promotion decision must be rejected");
        assert!(
            matches!(
                error,
                LoopControllerError::MemoryPromotionInvalid { field: ref actual, .. }
                    if actual == field
            ),
            "{index}: {error:?}"
        );
    }
    assert_eq!(
        memory_store.read_all().expect("memory store rereads"),
        before_invalid
    );
    let events = EventLog::open(&event_path)
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type == "memory_promotion_decision_recorded")
            .count(),
        4
    );
    assert_eq!(events.len(), event_count_before_invalid);
    assert!(!events.iter().any(|event| {
        matches!(
            event.event_type.as_str(),
            "memory_promotion_requested" | "memory_promoted"
        )
    }));
}

#[test]
fn controller_rejects_memory_query_outside_current_loop_scope_without_event() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    let event_path = directory.join("events.jsonl");
    let memory_store = MemoryStore::open(directory.join("memory.jsonl"));
    memory_store
        .append(&runtime_memory_candidate(
            "foreign-project",
            "project-other",
            MemoryScope::Project,
            None,
            None,
            MemoryCandidateState::New,
        ))
        .expect("foreign memory candidate appends");
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(&event_path).expect("event log opens"),
        GoalContract::new(
            "goal-memory-scope",
            "project-memory-scope",
            "inspect repository",
            vec![".".into()],
            Vec::new(),
            vec!["completed".into()],
        ),
        "loop-memory-scope",
        "task-run-memory-scope",
        LoopBudget::new(2, 0, 0, 1, 0, 1, 1, 1),
    )
    .expect("loop starts");
    let query = MemoryQuery::new("project-other", None, None).expect("memory query is valid");

    assert!(matches!(
        controller.retrieve_memory_candidates(&memory_store, &query, "memory-read-foreign"),
        Err(LoopControllerError::MemoryQueryScopeMismatch)
    ));
    for (goal, task, retrieval_id) in [
        (
            Some("other-goal"),
            Some("task-run-memory-scope"),
            "wrong-goal",
        ),
        (Some("goal-memory-scope"), Some("other-task"), "wrong-task"),
    ] {
        let query = MemoryQuery::new("project-memory-scope", goal, task).unwrap();
        assert!(matches!(
            controller.retrieve_memory_candidates(&memory_store, &query, retrieval_id),
            Err(LoopControllerError::MemoryQueryScopeMismatch)
        ));
    }
    let events = EventLog::open(&event_path)
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    assert!(!events
        .iter()
        .any(|event| event.event_type == "policy_decision"
            || event.event_type.starts_with("memory_retrieval_")));
}

#[test]
fn controller_fails_closed_when_memory_retrieval_audit_cannot_be_written() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    let event_path = directory.join("events.jsonl");
    let memory_store = MemoryStore::open(directory.join("memory.jsonl"));
    memory_store
        .append(&runtime_memory_candidate(
            "candidate-audit-failure",
            "project-memory-audit-failure",
            MemoryScope::Project,
            None,
            None,
            MemoryCandidateState::New,
        ))
        .expect("memory candidate appends");
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(&event_path).expect("event log opens"),
        GoalContract::new(
            "goal-memory-audit-failure",
            "project-memory-audit-failure",
            "inspect repository",
            vec![".".into()],
            Vec::new(),
            vec!["completed".into()],
        ),
        "loop-memory-audit-failure",
        "task-run-memory-audit-failure",
        LoopBudget::new(2, 0, 0, 1, 0, 1, 1, 1),
    )
    .expect("loop starts");
    fs::remove_file(&event_path).expect("event file removes");
    fs::create_dir(&event_path).expect("event path becomes directory");
    let query = MemoryQuery::new("project-memory-audit-failure", None, None)
        .expect("memory query is valid");

    assert!(matches!(
        controller.retrieve_memory_candidates(&memory_store, &query, "memory-read-failure"),
        Err(LoopControllerError::PolicyGate(_))
    ));
}

#[test]
fn candidate_retrieval_enforces_current_goal_tool_policy_before_store_access() {
    for (allow, forbid, permitted) in [
        (vec![], vec![], true),
        (vec![MEMORY_CANDIDATE_RETRIEVAL_TOOL], vec![], true),
        (vec!["git_status"], vec![], false),
        (vec!["retrieve_project_memory"], vec![], false),
        (
            vec![MEMORY_CANDIDATE_RETRIEVAL_TOOL],
            vec![MEMORY_CANDIDATE_RETRIEVAL_TOOL],
            false,
        ),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let events_path = directory.path().join("events.jsonl");
        let store_parent = directory.path().join("candidate-store");
        let store = MemoryStore::open(store_parent.join("candidates.jsonl"));
        let mut goal = GoalContract::new(
            "goal",
            "project",
            "review candidates",
            vec![],
            vec![],
            vec![],
        );
        goal.allowed_tools = allow.iter().map(|value| (*value).to_owned()).collect();
        goal.forbidden_tools = forbid.iter().map(|value| (*value).to_owned()).collect();
        let mut controller = ReadOnlyLoopController::start(
            EventLog::open(&events_path).unwrap(),
            goal,
            "loop",
            "task",
            LoopBudget::new(2, 0, 0, 1, 0, 1, 1, 1),
        )
        .unwrap();
        let query = MemoryQuery::new("project", Some("goal"), Some("task")).unwrap();
        let result = controller.retrieve_memory_candidates(&store, &query, "review-1");
        let events = EventLog::read_existing(&events_path).unwrap();
        let policy = events
            .iter()
            .find(|event| event.event_type == "policy_decision")
            .unwrap();
        assert_eq!(policy.payload["tool_id"], MEMORY_CANDIDATE_RETRIEVAL_TOOL);
        if permitted {
            assert!(result.unwrap().is_empty());
            assert_eq!(policy.payload["decision"], "allow");
            assert!(store_parent.join("candidates.jsonl.lock").exists());
            let types: Vec<_> = events
                .iter()
                .filter_map(|event| {
                    (event.event_type == "policy_decision"
                        || event.event_type.starts_with("memory_retrieval_"))
                    .then_some(event.event_type.as_str())
                })
                .collect();
            assert_eq!(
                types,
                [
                    "policy_decision",
                    "memory_retrieval_requested",
                    "memory_retrieval_filtered",
                    "memory_retrieval_used"
                ]
            );
        } else {
            let (reason, audit_seq) = match result {
                Err(LoopControllerError::PolicyDenied {
                    decision: PolicyDecision::Block,
                    reason,
                    audit_seq: Some(sequence),
                }) => (reason, sequence),
                other => panic!("expected audited policy block, got {other:?}"),
            };
            assert_eq!(policy.payload["decision"], "block");
            assert_eq!(policy.sequence_no, Some(audit_seq));
            assert_eq!(policy.payload["reason"], reason);
            assert!(!store_parent.exists());
            assert!(!events
                .iter()
                .any(|event| event.event_type.starts_with("memory_retrieval_")));
        }
    }
    assert!(ToolRegistry::baseline()
        .unwrap()
        .get(MEMORY_CANDIDATE_RETRIEVAL_TOOL)
        .is_none());
}

#[test]
fn candidate_retrieval_policy_audit_failure_does_not_open_store() {
    let directory = tempfile::tempdir().unwrap();
    let events_path = directory.path().join("events.jsonl");
    let store_parent = directory.path().join("candidate-store");
    let store = MemoryStore::open(store_parent.join("candidates.jsonl"));
    let goal = GoalContract::new("goal", "project", "review", vec![], vec![], vec![]);
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(&events_path).unwrap(),
        goal,
        "loop",
        "task",
        LoopBudget::new(2, 0, 0, 1, 0, 1, 1, 1),
    )
    .unwrap();
    let backup = directory.path().join("events-before.jsonl");
    fs::rename(&events_path, &backup).unwrap();
    fs::create_dir(&events_path).unwrap();
    let query = MemoryQuery::new("project", None, None).unwrap();
    assert!(matches!(
        controller.retrieve_memory_candidates(&store, &query, "review-1"),
        Err(LoopControllerError::PolicyGate(_))
    ));
    assert!(!store_parent.exists());
    let events = EventLog::read_existing(&backup).unwrap();
    assert!(!events
        .iter()
        .any(|event| event.event_type == "policy_decision"
            || event.event_type.starts_with("memory_retrieval_")));
}

#[test]
fn candidate_retrieval_later_audit_failure_keeps_only_confirmed_prefix() {
    for failed_stage in ["filtered", "used"] {
        let directory = tempfile::tempdir().unwrap();
        let events_path = directory.path().join("events.jsonl");
        let mut log = EventLog::open(&events_path).unwrap();
        for id in [
            format!("review-1:{failed_stage}"),
            format!("@loop:loop:review-1:{failed_stage}"),
        ] {
            let seed = steerbox::domain::EventEnvelope::new(
                "test",
                id,
                "synthetic_id_owner",
                "fixture",
                "fixture",
                serde_json::json!({}),
            )
            .unwrap();
            log.append(seed).unwrap();
        }
        let goal = GoalContract::new("goal", "project", "review", vec![], vec![], vec![]);
        let mut controller = ReadOnlyLoopController::start(
            log,
            goal,
            "loop",
            "task",
            LoopBudget::new(2, 0, 0, 1, 0, 1, 1, 1),
        )
        .unwrap();
        let store = MemoryStore::open(directory.path().join("memory.jsonl"));
        let query = MemoryQuery::new("project", None, None).unwrap();
        assert!(matches!(
            controller.retrieve_memory_candidates(&store, &query, "review-1"),
            Err(LoopControllerError::EventLog(_))
        ));
        let events = EventLog::read_existing(&events_path).unwrap();
        let relevant: Vec<_> = events
            .iter()
            .filter(|event| {
                event.event_type == "policy_decision"
                    || event.event_type.starts_with("memory_retrieval_")
            })
            .map(|event| event.event_type.as_str())
            .collect();
        let expected = if failed_stage == "filtered" {
            vec!["policy_decision", "memory_retrieval_requested"]
        } else {
            vec![
                "policy_decision",
                "memory_retrieval_requested",
                "memory_retrieval_filtered",
            ]
        };
        assert_eq!(relevant, expected);
    }
}

#[test]
fn controller_rejects_memory_retrieval_when_paused_or_terminal() {
    let paused_directory = test_data_dir();
    fs::create_dir_all(&paused_directory).expect("paused test directory creates");
    let paused_event_path = paused_directory.join("events.jsonl");
    let paused_memory_store = MemoryStore::open(paused_directory.join("memory.jsonl"));
    paused_memory_store
        .append(&runtime_memory_candidate(
            "paused-candidate",
            "project-memory-lifecycle",
            MemoryScope::Project,
            None,
            None,
            MemoryCandidateState::New,
        ))
        .expect("paused memory candidate appends");
    let paused_inbox = UserCommandInbox::open(paused_directory.join("commands.jsonl"));
    paused_inbox
        .submit(steering_command(
            "pause-memory-retrieval",
            "project-memory-lifecycle",
            "goal-memory-lifecycle",
            "task-run-memory-lifecycle",
            "loop-memory-lifecycle",
            CommandKind::Pause,
        ))
        .expect("pause command submits");
    let mut paused_controller = ReadOnlyLoopController::start(
        EventLog::open(&paused_event_path).expect("paused event log opens"),
        GoalContract::new(
            "goal-memory-lifecycle",
            "project-memory-lifecycle",
            "inspect repository",
            vec![".".into()],
            Vec::new(),
            vec!["completed".into()],
        ),
        "loop-memory-lifecycle",
        "task-run-memory-lifecycle",
        LoopBudget::new(2, 0, 0, 1, 0, 1, 1, 1),
    )
    .expect("paused loop starts")
    .with_command_inbox(paused_inbox);
    let lifecycle_query = MemoryQuery::new(
        "project-memory-lifecycle",
        Some("goal-memory-lifecycle"),
        Some("task-run-memory-lifecycle"),
    )
    .expect("lifecycle query is valid");
    assert!(matches!(
        paused_controller.retrieve_memory_candidates(
            &paused_memory_store,
            &lifecycle_query,
            "memory-read-paused"
        ),
        Err(LoopControllerError::Paused)
    ));
    assert_eq!(paused_controller.status(), LoopStatus::Paused);
    let paused_events = EventLog::open(paused_event_path)
        .expect("paused event log reopens")
        .read_all()
        .expect("paused events read");
    assert!(!paused_events
        .iter()
        .any(|event| event.event_type.starts_with("memory_retrieval_")));

    let terminal_directory = test_data_dir();
    fs::create_dir_all(&terminal_directory).expect("terminal test directory creates");
    let terminal_event_path = terminal_directory.join("events.jsonl");
    let terminal_memory_store = MemoryStore::open(terminal_directory.join("memory.jsonl"));
    terminal_memory_store
        .append(&runtime_memory_candidate(
            "terminal-candidate",
            "project-memory-lifecycle-terminal",
            MemoryScope::Project,
            None,
            None,
            MemoryCandidateState::New,
        ))
        .expect("terminal memory candidate appends");
    let mut terminal_controller = ReadOnlyLoopController::start(
        EventLog::open(&terminal_event_path).expect("terminal event log opens"),
        GoalContract::new(
            "goal-memory-lifecycle-terminal",
            "project-memory-lifecycle-terminal",
            "inspect repository",
            vec![".".into()],
            Vec::new(),
            vec!["completed".into()],
        ),
        "loop-memory-lifecycle-terminal",
        "task-run-memory-lifecycle-terminal",
        LoopBudget::new(2, 0, 0, 1, 0, 1, 1, 1),
    )
    .expect("terminal loop starts");
    terminal_controller.complete().expect("loop completes");
    let terminal_query = MemoryQuery::new("project-memory-lifecycle-terminal", None, None)
        .expect("terminal query is valid");
    assert!(matches!(
        terminal_controller.retrieve_memory_candidates(
            &terminal_memory_store,
            &terminal_query,
            "memory-read-terminal"
        ),
        Err(LoopControllerError::Terminal)
    ));
    let terminal_events = EventLog::open(terminal_event_path)
        .expect("terminal event log reopens")
        .read_all()
        .expect("terminal events read");
    assert!(!terminal_events
        .iter()
        .any(|event| event.event_type.starts_with("memory_retrieval_")));
}

#[test]
fn observation_event_redacts_sensitive_text_before_event_log_persistence() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    let event_path = directory.join("events.jsonl");
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(&event_path).expect("event log opens"),
        GoalContract::new(
            "goal-observation-redaction",
            "project-observation-redaction",
            "inspect repository",
            vec![".".into()],
            Vec::new(),
            vec!["completed".into()],
        ),
        "loop-observation-redaction",
        "task-run-observation-redaction",
        LoopBudget::new(2, 0, 0, 1, 0, 1, 1, 1),
    )
    .expect("loop starts");

    controller
        .run_observation(
            "step-observation-redaction",
            "password=synthetic-password at https://alice:synthetic-url-secret@example.test",
        )
        .expect("observation succeeds");

    let persisted = fs::read_to_string(event_path).expect("event log reads");
    assert!(!persisted.contains("synthetic-password"));
    assert!(!persisted.contains("synthetic-url-secret"));
    assert!(persisted.contains("[REDACTED:PASSWORD]"));
    assert!(persisted.contains("[REDACTED:URL_PASSWORD]"));
    let _ = fs::remove_dir_all(directory);
}

#[test]
fn controller_executes_model_action_through_policy_and_verification() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    let workspace = std::env::current_dir().expect("workspace exists");
    let root = workspace.display().to_string();
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(directory.join("events.jsonl")).expect("event log opens"),
        GoalContract::new(
            "goal-action",
            "project-action",
            "inspect repository",
            vec!["git_status".into(), "markdown_link_check".into()],
            Vec::new(),
            vec!["completed".into()],
        ),
        "loop-action",
        "task-run-action",
        LoopBudget::new(2, 0, 0, 1, 0, 4, 1, 1),
    )
    .expect("loop starts");

    let action = ModelActionEnvelope {
        schema_version: steerbox::model_contracts::MODEL_ACTION_SCHEMA_VERSION,
        action_id: "action-read-status".into(),
        tool_id: "git_status".into(),
        parameters: serde_json::json!({"scope": "workspace"}),
        path_scope: ActionPathScope {
            root,
            allowed_paths: vec!["README.md".into()],
        },
        verification: VerificationContract {
            verifier_tool_id: "markdown_link_check".into(),
            parameters: serde_json::json!({"path": "README.md"}),
        },
    };

    let execution = controller
        .execute_model_action(
            &ToolRegistry::baseline().expect("baseline tools register"),
            &PolicyGate::new(),
            &ReadOnlyToolExecutor,
            &workspace,
            &action,
            "step-action",
        )
        .expect("model action executes and verifies");
    assert_eq!(execution.action_id, "action-read-status");
    assert!(execution.action_output.result["executed"]
        .as_bool()
        .unwrap());
    assert!(execution.verification_output.result["executed"]
        .as_bool()
        .unwrap());

    let events = EventLog::open(directory.join("events.jsonl"))
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    assert!(events
        .iter()
        .any(|event| event.event_type == "model_action_started"));
    assert!(events
        .iter()
        .any(|event| event.event_type == "model_action_verified"));

    let mut invalid = action;
    invalid.verification.parameters = serde_json::json!({"invalid": "shape"});
    assert!(matches!(
        controller.execute_model_action(
            &ToolRegistry::baseline().unwrap(),
            &PolicyGate::new(),
            &ReadOnlyToolExecutor,
            &workspace,
            &invalid,
            "step-invalid",
        ),
        Err(LoopControllerError::ToolExecution(_))
    ));
    controller.complete().unwrap();
    assert_eq!(
        controller.task_run().attempts[0].verification_status,
        "not_run"
    );
}

fn check_read_only_verifier(verifier: &str, parameters: serde_json::Value, should_pass: bool) {
    let directory = tempfile::tempdir().unwrap();
    let workspace = directory.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    fs::write(workspace.join("README.md"), "verified content\n").unwrap();
    let event_path = directory.path().join("events.jsonl");
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(&event_path).unwrap(),
        GoalContract::new(
            "goal-action",
            "project-action",
            "verify a local file",
            vec!["read_file".into(), verifier.into()],
            Vec::new(),
            vec!["completed".into()],
        ),
        "loop-action",
        "task-run-action",
        LoopBudget::new(2, 0, 0, 1, 0, 2, 1, 1),
    )
    .unwrap();
    let action = ModelActionEnvelope {
        schema_version: steerbox::model_contracts::MODEL_ACTION_SCHEMA_VERSION,
        action_id: "action-read".into(),
        tool_id: "read_file".into(),
        parameters: serde_json::json!({"path": "README.md"}),
        path_scope: ActionPathScope {
            root: workspace.display().to_string(),
            allowed_paths: vec!["README.md".into()],
        },
        verification: VerificationContract {
            verifier_tool_id: verifier.into(),
            parameters,
        },
    };
    let result = controller.execute_model_action(
        &ToolRegistry::baseline().unwrap(),
        &PolicyGate::new(),
        &ReadOnlyToolExecutor,
        &workspace,
        &action,
        "step-action",
    );
    let events = EventLog::open(event_path).unwrap().read_all().unwrap();
    let check = events
        .iter()
        .find(|e| e.local_event_id() == "step-action:verification:tool_completed")
        .expect("the verifier ran to completion");
    assert_eq!(check.event_type, "tool_call_completed");
    assert_eq!(check.payload["tool_id"], verifier);
    match verifier {
        "git_diff" => assert_ne!(check.payload["exit_code"].as_i64().unwrap(), 0),
        "rg_fixed" => assert_eq!(check.payload["exit_code"], 1),
        _ => {}
    }
    let verified = events
        .iter()
        .filter(|e| e.event_type == "model_action_verified");
    assert_eq!(verified.count(), usize::from(should_pass), "{verifier}");
    if should_pass {
        assert_eq!(result.unwrap().verification_output.result["verified"], true);
    } else {
        assert!(matches!(
            result,
            Err(LoopControllerError::ReadOnlyVerificationFailed)
        ));
    }
    controller.complete().unwrap();
    assert_eq!(
        controller.task_run().attempts[0].verification_status,
        if should_pass { "passed" } else { "failed" }
    );
}

#[test]
fn read_only_action_requires_matching_file_sha256() {
    use sha2::{Digest, Sha256};

    for (content, matches) in [("verified content\n", true), ("different content\n", false)] {
        let expected = format!("sha256:{:x}", Sha256::digest(content.as_bytes()));
        check_read_only_verifier(
            "file_write_verification",
            serde_json::json!({"path": "README.md", "expected_sha256": expected}),
            matches,
        );
    }
}

#[test]
fn read_only_action_rejects_git_diff_outside_repository() {
    check_read_only_verifier("git_diff", serde_json::json!({"scope": "workspace"}), false);
}

#[test]
fn read_only_action_rejects_rg_fixed_without_matches() {
    check_read_only_verifier(
        "rg_fixed",
        serde_json::json!({"path": "README.md", "query": "absent marker"}),
        false,
    );
}

fn workspace_edit_action(workspace: &std::path::Path) -> ModelActionEnvelope {
    ModelActionEnvelope {
        schema_version: steerbox::model_contracts::MODEL_ACTION_SCHEMA_VERSION,
        action_id: "action-edit-markdown".into(),
        tool_id: "edit_markdown".into(),
        parameters: serde_json::json!({
            "path": "README.md",
            "expected": "before",
            "replacement": "after"
        }),
        path_scope: ActionPathScope {
            root: workspace.display().to_string(),
            allowed_paths: vec!["README.md".into()],
        },
        verification: VerificationContract {
            verifier_tool_id: "markdown_link_check".into(),
            parameters: serde_json::json!({"path": "README.md"}),
        },
    }
}

#[test]
fn workspace_alignment_blocks_scope_and_plan_drift_before_approval() {
    for (excluded, planned, other_root, reason) in [
        (true, "README.md", false, "outside_goal_scope"),
        (false, "other.md", false, "plan_target_mismatch"),
        (false, "README.md", true, "plan_target_mismatch"),
    ] {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        fs::write(root.join("README.md"), "before").unwrap();
        let mut goal = GoalContract::new(
            "goal",
            "project",
            "private objective",
            vec![".".into()],
            Vec::new(),
            vec!["completed".into()],
        );
        if excluded {
            goal.out_of_scope.push("README.md".into());
        }
        let log = root.join("events.jsonl");
        let mut controller = ReadOnlyLoopController::start(
            EventLog::open(&log).unwrap(),
            goal,
            "loop",
            "run",
            LoopBudget::new(3, 0, 0, 1, 0, 4, 1, 1),
        )
        .unwrap()
        .with_checkpoint_store(root.join("checkpoints.jsonl"))
        .with_audit_stores(root.join("trace.jsonl"), root.join("effects.jsonl"));
        let other = tempfile::tempdir().unwrap();
        let planned_root = if other_root { other.path() } else { root };
        controller
            .begin_markdown_plan(
                PlanRevision::initial("plan", "goal", 1),
                planned_root,
                planned,
            )
            .unwrap();
        controller
            .advance_plan_execution(PlanExecutionStage::Executing)
            .unwrap();
        let mut denied = Vec::new();
        for _ in 0..2 {
            let result = controller.execute_workspace_edit_action(
                &ToolRegistry::baseline().unwrap(),
                &PolicyGate::new(),
                &WorkspaceToolExecutor,
                &ReadOnlyToolExecutor,
                root,
                &workspace_edit_action(root),
                "edit",
                true,
            );
            let Err(LoopControllerError::PolicyDenied {
                decision: PolicyDecision::Block,
                audit_seq: Some(sequence),
                ..
            }) = result
            else {
                panic!("missing alignment denial")
            };
            denied.push(sequence);
        }
        assert_eq!(controller.budget().tool_calls_used, 0);
        assert_eq!(
            fs::read_to_string(root.join("README.md")).unwrap(),
            "before"
        );
        let events = EventLog::open(log).unwrap().read_all().unwrap();
        assert!(!events.iter().any(|e| matches!(
            e.event_type.as_str(),
            "policy_decision" | "model_action_started" | "tool_call_requested"
        )));
        let checks: Vec<_> = events
            .iter()
            .filter(|e| e.event_type == "goal_alignment_checked")
            .collect();
        assert_eq!(checks.len(), 2);
        assert_ne!(checks[0].event_id, checks[1].event_id);
        use steerbox::state_store::StateStore;
        assert_eq!(
            StateStore::rebuild(&events).unwrap(),
            StateStore::rebuild(&events[..events.len() - 2]).unwrap()
        );
        for (check, sequence) in checks.into_iter().zip(denied) {
            assert_eq!(check.sequence_no, Some(sequence));
            assert_eq!(check.step_id.as_deref(), Some("edit"));
            assert_eq!(check.task_run_id.as_deref(), Some("run"));
            assert_eq!(check.payload["decision"], "block");
            assert_eq!(check.payload["reason"], reason);
            assert_eq!(check.payload["human_intervention_required"], true);
            let payload = check.payload.to_string();
            for private in [
                "README.md",
                "other.md",
                "private objective",
                "before",
                "after",
            ] {
                assert!(!payload.contains(private));
            }
        }
    }
}

#[test]
fn workspace_alignment_rejects_redacted_identity_and_accepts_bound_target() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    fs::write(root.join("README.md"), "before").unwrap();
    let log = root.join("events.jsonl");
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(&log).unwrap(),
        GoalContract::new(
            "goal",
            "project",
            "edit",
            vec![".".into()],
            vec![],
            vec!["done".into()],
        ),
        "loop",
        "run",
        LoopBudget::new(3, 0, 0, 1, 0, 4, 1, 1),
    )
    .unwrap()
    .with_checkpoint_store(root.join("checkpoints.jsonl"))
    .with_audit_stores(root.join("trace.jsonl"), root.join("effects.jsonl"));
    controller
        .begin_markdown_plan(PlanRevision::initial("plan", "goal", 1), root, "README.md")
        .unwrap();
    controller
        .advance_plan_execution(PlanExecutionStage::Executing)
        .unwrap();
    let mut edit = |step: &str| {
        controller.execute_workspace_edit_action(
            &ToolRegistry::baseline().unwrap(),
            &PolicyGate::new(),
            &WorkspaceToolExecutor,
            &ReadOnlyToolExecutor,
            root,
            &workspace_edit_action(root),
            step,
            true,
        )
    };
    let before = fs::read(&log).unwrap();
    assert!(matches!(
        edit("token:fixture"),
        Err(LoopControllerError::ModelToolContextIdentifierInvalid { field: "step_id" })
    ));
    assert_eq!(fs::read(&log).unwrap(), before);
    assert_eq!(
        fs::read_to_string(root.join("README.md")).unwrap(),
        "before"
    );
    edit("step-1:loop:2").unwrap();
    let check = EventLog::open(log)
        .unwrap()
        .read_all()
        .unwrap()
        .into_iter()
        .find(|event| event.event_type == "goal_alignment_checked")
        .unwrap();
    assert_eq!(check.step_id.as_deref(), Some("step-1:loop:2"));
    assert_eq!(check.payload["decision"], "allow");
    assert_eq!(check.payload["human_intervention_required"], false);
    assert_eq!(fs::read_to_string(root.join("README.md")).unwrap(), "after");
}

#[test]
fn controller_executes_approved_workspace_edit_and_verifies_it() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    fs::write(directory.join("README.md"), "before").expect("markdown fixture writes");
    let registry = ToolRegistry::baseline().expect("baseline tools register");
    let gate = PolicyGate::new();
    let action = workspace_edit_action(&directory);
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(directory.join("events.jsonl")).expect("event log opens"),
        GoalContract::new(
            "goal-write",
            "project-write",
            "edit markdown",
            vec![".".into()],
            Vec::new(),
            vec!["completed".into()],
        ),
        "loop-write",
        "task-run-write",
        LoopBudget::new(3, 0, 0, 1, 0, 4, 1, 1),
    )
    .expect("loop starts")
    .with_tool_call_store(
        ToolCallRecordStore::open(directory.join("tool-calls.jsonl"))
            .expect("tool call store opens"),
    )
    .with_checkpoint_store(directory.join("checkpoints.jsonl"))
    .with_audit_stores(
        directory.join("traces.jsonl"),
        directory.join("side-effects.jsonl"),
    );

    controller
        .execute_workspace_edit_action(
            &registry,
            &gate,
            &WorkspaceToolExecutor,
            &ReadOnlyToolExecutor,
            &directory,
            &action,
            "step-write",
            true,
        )
        .expect("approved workspace edit succeeds");

    assert_eq!(
        fs::read_to_string(directory.join("README.md")).unwrap(),
        "after"
    );
    let events = EventLog::open(directory.join("events.jsonl"))
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    let check = events
        .iter()
        .find(|e| e.event_type == "goal_alignment_checked")
        .unwrap();
    assert_eq!(check.step_id.as_deref(), Some("step-write"));
    assert_eq!(check.payload["decision"], "warn");
    assert_eq!(check.payload["reason"], "missing_stage_goal");
    assert_eq!(check.payload["human_intervention_required"], false);
    let policy = events
        .iter()
        .find(|e| e.event_type == "policy_decision")
        .unwrap();
    assert!(check.sequence_no.unwrap() < policy.sequence_no.unwrap());
    assert!(events
        .iter()
        .any(|event| event.event_type == "model_action_started"));
    assert!(events
        .iter()
        .any(|event| event.event_type == "file_change_recorded"));
    assert!(events
        .iter()
        .any(|event| event.event_type == "model_action_verified"));
    assert!(events
        .iter()
        .filter(|event| {
            matches!(
                event.event_type.as_str(),
                "model_action_started" | "file_change_recorded" | "model_action_verified"
            )
        })
        .all(|event| {
            let payload = event.payload.to_string();
            !payload.contains("before") && !payload.contains("after")
        }));
    let checkpoints = CheckpointStore::open(directory.join("checkpoints.jsonl"))
        .read_all()
        .expect("checkpoints read");
    assert_eq!(checkpoints.len(), 2);
    assert_eq!(checkpoints[0].files, vec!["README.md"]);
    assert!(checkpoints[0].diff_boundary.starts_with("before=sha256:"));
    assert!(checkpoints[0].diff_boundary.ends_with(";after=pending"));
    assert!(checkpoints[1].diff_boundary.starts_with("before=sha256:"));
    assert!(checkpoints[1].diff_boundary.contains(";after=sha256:"));
    assert_eq!(
        checkpoints[1].recoverability,
        "verified_local_workspace_restore_or_escalate"
    );
    let side_effects = SideEffectLedger::open(directory.join("side-effects.jsonl"))
        .read_all()
        .expect("side effects read");
    assert!(side_effects.iter().any(|record| record.status == "started"));
    assert!(side_effects
        .iter()
        .any(|record| record.status == "completed"));
    let tool_calls = ToolCallRecordStore::open(directory.join("tool-calls.jsonl"))
        .expect("tool call store reopens")
        .read_page(0, 10)
        .expect("tool call records read");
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
    assert!(tool_calls[0].tool_call_id.starts_with("loop-write:tool:"));
    controller.complete().unwrap();
    assert_eq!(
        controller.task_run().attempts[0].verification_status,
        "passed"
    );
    let _ = fs::remove_dir_all(directory);
}

#[test]
fn controller_rejects_semantically_failed_markdown_verification() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    fs::write(directory.join("README.md"), "before").expect("markdown fixture writes");
    let registry = ToolRegistry::baseline().expect("baseline tools register");
    let gate = PolicyGate::new();
    let mut action = workspace_edit_action(&directory);
    action.parameters["replacement"] = serde_json::json!("after\n[broken](missing.md)");
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(directory.join("events.jsonl")).expect("event log opens"),
        GoalContract::new(
            "goal-write-verify-fail",
            "project-write-verify-fail",
            "edit markdown",
            vec![".".into()],
            Vec::new(),
            vec!["completed".into()],
        ),
        "loop-write-verify-fail",
        "task-run-write-verify-fail",
        LoopBudget::new(3, 0, 0, 1, 0, 4, 1, 1),
    )
    .expect("loop starts")
    .with_checkpoint_store(directory.join("checkpoints.jsonl"))
    .with_audit_stores(
        directory.join("traces.jsonl"),
        directory.join("side-effects.jsonl"),
    );

    assert!(matches!(
        controller.execute_workspace_edit_action(
            &registry,
            &gate,
            &WorkspaceToolExecutor,
            &ReadOnlyToolExecutor,
            &directory,
            &action,
            "step-write-verify-fail",
            true,
        ),
        Err(LoopControllerError::WorkspaceToolExecution(_))
    ));
    assert_eq!(
        fs::read_to_string(directory.join("README.md")).unwrap(),
        "after\n[broken](missing.md)"
    );
    let events = EventLog::open(directory.join("events.jsonl"))
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    assert!(events
        .iter()
        .any(|event| event.event_type == "model_action_failed"));
    assert!(!events
        .iter()
        .any(|event| event.event_type == "model_action_verified"));
    let checkpoints = CheckpointStore::open(directory.join("checkpoints.jsonl"))
        .read_all()
        .expect("checkpoints read");
    assert_eq!(checkpoints.len(), 2);
    assert!(checkpoints[1].diff_boundary.contains(";after=sha256:"));
    assert_eq!(
        checkpoints[1].recoverability,
        "verification_failed_local_workspace_restore_or_escalate"
    );
    let _ = fs::remove_dir_all(directory);
}

#[test]
fn controller_executes_bounded_workspace_edit_in_autonomous_mode_without_prompt() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    fs::write(directory.join("README.md"), "before").expect("markdown fixture writes");
    let registry = ToolRegistry::baseline().expect("baseline tools register");
    let gate = PolicyGate::new();
    let action = workspace_edit_action(&directory);
    let mut goal = GoalContract::new(
        "goal-auto-write",
        "project-auto-write",
        "edit bounded markdown automatically",
        vec![".".into()],
        Vec::new(),
        vec!["completed".into()],
    );
    goal.allowed_tools = vec!["edit_markdown".into(), "markdown_link_check".into()];
    goal.human_steering_mode = HumanSteeringMode::AutonomousLoop;
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(directory.join("events.jsonl")).expect("event log opens"),
        goal,
        "loop-auto-write",
        "task-run-auto-write",
        LoopBudget::new(3, 0, 0, 1, 0, 4, 1, 1),
    )
    .expect("loop starts")
    .with_checkpoint_store(directory.join("checkpoints.jsonl"))
    .with_audit_stores(
        directory.join("traces.jsonl"),
        directory.join("side-effects.jsonl"),
    );

    controller
        .execute_workspace_edit_action(
            &registry,
            &gate,
            &WorkspaceToolExecutor,
            &ReadOnlyToolExecutor,
            &directory,
            &action,
            "step-auto-write",
            false,
        )
        .expect("autonomous bounded workspace edit succeeds");

    assert_eq!(
        fs::read_to_string(directory.join("README.md")).unwrap(),
        "after"
    );
    let events = EventLog::open(directory.join("events.jsonl"))
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    assert!(events.iter().any(|event| {
        event.event_type == "policy_decision" && event.payload["decision"] == "allow"
    }));
    assert!(events
        .iter()
        .any(|event| event.event_type == "model_action_verified"));
    let _ = fs::remove_dir_all(directory);
}

#[test]
fn controller_rejects_unapproved_workspace_edit_without_writing_or_verifying() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    fs::write(directory.join("README.md"), "before").expect("markdown fixture writes");
    let registry = ToolRegistry::baseline().expect("baseline tools register");
    let gate = PolicyGate::new();
    let action = workspace_edit_action(&directory);
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(directory.join("events.jsonl")).expect("event log opens"),
        GoalContract::new(
            "goal-write-denied",
            "project-write-denied",
            "edit markdown",
            vec![".".into()],
            Vec::new(),
            vec!["completed".into()],
        ),
        "loop-write-denied",
        "task-run-write-denied",
        LoopBudget::new(2, 0, 0, 1, 0, 2, 1, 1),
    )
    .expect("loop starts");

    assert!(matches!(
        controller.execute_workspace_edit_action(
            &registry,
            &gate,
            &WorkspaceToolExecutor,
            &ReadOnlyToolExecutor,
            &directory,
            &action,
            "step-write-denied",
            false,
        ),
        Err(LoopControllerError::PolicyDenied { .. })
    ));
    assert_eq!(
        fs::read_to_string(directory.join("README.md")).unwrap(),
        "before"
    );
    let events = EventLog::open(directory.join("events.jsonl"))
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    assert!(events
        .iter()
        .any(|event| event.event_type == "model_action_failed"));
    assert!(!events
        .iter()
        .any(|event| event.event_type == "model_action_verified"));
    let _ = fs::remove_dir_all(directory);
}

#[test]
fn model_step_routes_provider_action_through_policy_and_verification() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    let workspace = std::env::current_dir().expect("workspace exists");
    let action = ModelActionEnvelope {
        schema_version: steerbox::model_contracts::MODEL_ACTION_SCHEMA_VERSION,
        action_id: "action-model-step".into(),
        tool_id: "git_status".into(),
        parameters: serde_json::json!({"scope": "workspace"}),
        path_scope: ActionPathScope {
            root: workspace.display().to_string(),
            allowed_paths: vec!["README.md".into()],
        },
        verification: VerificationContract {
            verifier_tool_id: "markdown_link_check".into(),
            parameters: serde_json::json!({"path": "README.md"}),
        },
    };
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(directory.join("events.jsonl")).expect("event log opens"),
        GoalContract::new(
            "goal-model-action",
            "project-model-action",
            "inspect repository",
            vec!["git_status".into(), "markdown_link_check".into()],
            Vec::new(),
            vec!["completed".into()],
        ),
        "loop-model-action",
        "task-run-model-action",
        LoopBudget::new(2, 0, 1, 1, 0, 4, 1, 1),
    )
    .expect("loop starts");
    let adapter = ActionFixtureAdapter { action };
    let registry = ToolRegistry::baseline().expect("baseline tools register");
    let gate = PolicyGate::new();
    let executor = ReadOnlyToolExecutor;
    let action_runtime = ModelActionRuntime::new(&registry, &gate, &executor, &workspace);

    let decision = controller
        .run_model_step_with_action(
            &adapter,
            &action_runtime,
            "fixture-action-model",
            "step-model-action",
            "repository observed",
        )
        .expect("model action step executes");
    assert_eq!(decision, ModelDecision::ContinueObservation);

    let events = EventLog::open(directory.join("events.jsonl"))
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    assert!(events
        .iter()
        .any(|event| event.event_type == "model_action_started"));
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type == "tool_call_completed")
            .count(),
        2
    );
    assert!(events
        .iter()
        .any(|event| event.event_type == "model_action_verified"));
    let quality = events
        .iter()
        .find(|event| event.event_type == "model_quality_assessed")
        .unwrap();
    assert_eq!(quality.payload["status"], "verified");
    assert_eq!(quality.payload["signal"], "verification_passed");
    assert_eq!(
        quality.payload["evidence_kind"],
        "tool_or_verification_result"
    );
    assert!(events
        .iter()
        .any(|event| event.event_type == "step_completed"));
}

#[test]
fn model_step_distinguishes_failed_verification_from_tool_failure() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = directory.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    fs::write(workspace.join("README.md"), "[missing](absent.md)").unwrap();
    let event_path = directory.path().join("events.jsonl");
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(&event_path).unwrap(),
        GoalContract::new(
            "goal-model-action",
            "project-model-action",
            "check links",
            vec!["read_file".into(), "markdown_link_check".into()],
            Vec::new(),
            vec!["completed".into()],
        ),
        "loop-model-action",
        "task-run-model-action",
        LoopBudget::new(2, 0, 1, 1, 0, 4, 1, 1),
    )
    .unwrap();
    let adapter = ActionFixtureAdapter {
        action: ModelActionEnvelope {
            schema_version: steerbox::model_contracts::MODEL_ACTION_SCHEMA_VERSION,
            action_id: "check-links".into(),
            tool_id: "read_file".into(),
            parameters: serde_json::json!({"path": "README.md"}),
            path_scope: ActionPathScope {
                root: workspace.display().to_string(),
                allowed_paths: vec!["README.md".into()],
            },
            verification: VerificationContract {
                verifier_tool_id: "markdown_link_check".into(),
                parameters: serde_json::json!({"path": "README.md"}),
            },
        },
    };
    let registry = ToolRegistry::baseline().unwrap();
    let gate = PolicyGate::new();
    let runtime = ModelActionRuntime::new(&registry, &gate, &ReadOnlyToolExecutor, &workspace);
    let result = controller.run_model_step_with_action(
        &adapter,
        &runtime,
        "fixture-action-model",
        "step-model-action",
        "inspect README",
    );
    assert!(matches!(
        result,
        Err(LoopControllerError::ReadOnlyVerificationFailed)
    ));
    let events = EventLog::open(event_path).unwrap().read_all().unwrap();
    let quality = events
        .iter()
        .find(|event| event.event_type == "model_quality_assessed")
        .unwrap();
    assert_eq!(quality.payload["status"], "needs_upgrade");
    assert_eq!(quality.payload["signal"], "verification_failed");
    assert!(!events.iter().any(|event| matches!(
        event.event_type.as_str(),
        "model_action_verified" | "step_completed"
    )));
}

#[test]
fn next_model_step_receives_only_redacted_tool_output() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("event directory creates");
    let workspace = tempfile::tempdir().expect("workspace creates");
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(directory.join("events.jsonl")).expect("event log opens"),
        GoalContract::new(
            "goal-tool-context",
            "project-tool-context",
            "inspect repository",
            vec![".".into()],
            Vec::new(),
            vec!["completed".into()],
        ),
        "loop-tool-context",
        "task-run-tool-context",
        LoopBudget::new(2, 0, 1, 1, 0, 2, 1, 1),
    )
    .expect("loop starts");
    let registry = ToolRegistry::baseline().expect("baseline tools register");
    let gate = PolicyGate::new();
    let executor = ReadOnlyToolExecutor;
    let runtime = ModelActionRuntime::new(&registry, &gate, &executor, workspace.path());
    let observations = Arc::new(Mutex::new(Vec::new()));
    let adapter = RecordingObservationAdapter {
        observations: observations.clone(),
    };
    let output = steerbox::tool_executor::ToolCallOutput {
        summary: "diff contains password=synthetic-tool-password".into(),
        result: serde_json::json!({
            "stdout": "Authorization: Bearer synthetic-tool-token",
            "safe": "tracked change"
        }),
    };

    controller
        .run_model_step_with_tool_output(
            &adapter,
            &runtime,
            "fixture-context-model",
            "step-tool-context",
            &output,
        )
        .expect("model step accepts redacted tool output");

    let observation = observations
        .lock()
        .expect("observation lock")
        .first()
        .cloned()
        .expect("one model observation");
    assert!(!observation.contains("synthetic-tool-password"));
    assert!(!observation.contains("synthetic-tool-token"));
    assert!(observation.contains("tracked change"));
}

#[test]
fn oversized_tool_output_stops_before_model_adapter_call() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("event directory creates");
    let workspace = tempfile::tempdir().expect("workspace creates");
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(directory.join("events.jsonl")).expect("event log opens"),
        GoalContract::new(
            "goal-tool-context-limit",
            "project-tool-context-limit",
            "inspect repository",
            vec![".".into()],
            Vec::new(),
            vec!["completed".into()],
        ),
        "loop-tool-context-limit",
        "task-run-tool-context-limit",
        LoopBudget::new(2, 0, 1, 1, 0, 2, 1, 1),
    )
    .expect("loop starts");
    let registry = ToolRegistry::baseline().expect("baseline tools register");
    let gate = PolicyGate::new();
    let executor = ReadOnlyToolExecutor;
    let runtime = ModelActionRuntime::new(&registry, &gate, &executor, workspace.path());
    let observations = Arc::new(Mutex::new(Vec::new()));
    let adapter = RecordingObservationAdapter {
        observations: observations.clone(),
    };
    let output = steerbox::tool_executor::ToolCallOutput {
        summary: "x".repeat(steerbox::redaction::DEFAULT_MAX_INPUT_BYTES + 1),
        result: serde_json::json!({"safe": "metadata"}),
    };

    assert!(matches!(
        controller.run_model_step_with_tool_output(
            &adapter,
            &runtime,
            "fixture-context-model",
            "step-tool-context-limit",
            &output,
        ),
        Err(LoopControllerError::ModelToolContextRedaction(_))
    ));
    assert!(observations.lock().expect("observation lock").is_empty());
}

#[test]
fn next_model_step_redacts_action_and_verification_outputs() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("event directory creates");
    let workspace = tempfile::tempdir().expect("workspace creates");
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(directory.join("events.jsonl")).expect("event log opens"),
        GoalContract::new(
            "goal-tool-results",
            "project-tool-results",
            "inspect repository",
            vec![".".into()],
            Vec::new(),
            vec!["completed".into()],
        ),
        "loop-tool-results",
        "task-run-tool-results",
        LoopBudget::new(2, 0, 1, 1, 0, 2, 1, 1),
    )
    .expect("loop starts");
    let registry = ToolRegistry::baseline().expect("baseline tools register");
    let gate = PolicyGate::new();
    let executor = ReadOnlyToolExecutor;
    let runtime = ModelActionRuntime::new(&registry, &gate, &executor, workspace.path());
    let observations = Arc::new(Mutex::new(Vec::new()));
    let adapter = RecordingObservationAdapter {
        observations: observations.clone(),
    };
    let action_output = steerbox::tool_executor::ToolCallOutput {
        summary: "action changed tracked file; password=synthetic-action-password".into(),
        result: serde_json::json!({
            "stdout": "Authorization: Bearer synthetic-action-token",
            "safe_action": "file updated"
        }),
    };
    let verification_output = steerbox::tool_executor::ToolCallOutput {
        summary: "verification passed; token=synthetic-verification-token".into(),
        result: serde_json::json!({
            "stdout": "password=synthetic-verification-password",
            "safe_verification": "hash matches"
        }),
    };

    controller
        .run_model_step_with_tool_results(
            &adapter,
            &runtime,
            "fixture-context-model",
            "step-tool-results",
            "action-1",
            "file_write",
            &action_output,
            &verification_output,
        )
        .expect("model step accepts redacted action and verification outputs");

    let observation = observations
        .lock()
        .expect("observation lock")
        .first()
        .cloned()
        .expect("one model observation");
    assert!(observation.contains("action-1"));
    assert!(observation.contains("file_write"));
    assert!(observation.contains("file updated"));
    assert!(observation.contains("hash matches"));
    for secret in [
        "synthetic-action-password",
        "synthetic-action-token",
        "synthetic-verification-token",
        "synthetic-verification-password",
    ] {
        assert!(!observation.contains(secret), "secret leaked: {secret}");
    }
    assert!(action_output.summary.contains("synthetic-action-password"));
    assert!(verification_output
        .summary
        .contains("synthetic-verification-token"));
}

#[test]
fn combined_tool_outputs_stop_before_model_adapter_call() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("event directory creates");
    let workspace = tempfile::tempdir().expect("workspace creates");
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(directory.join("events.jsonl")).expect("event log opens"),
        GoalContract::new(
            "goal-tool-results-limit",
            "project-tool-results-limit",
            "inspect repository",
            vec![".".into()],
            Vec::new(),
            vec!["completed".into()],
        ),
        "loop-tool-results-limit",
        "task-run-tool-results-limit",
        LoopBudget::new(2, 0, 1, 1, 0, 2, 1, 1),
    )
    .expect("loop starts");
    let registry = ToolRegistry::baseline().expect("baseline tools register");
    let gate = PolicyGate::new();
    let executor = ReadOnlyToolExecutor;
    let runtime = ModelActionRuntime::new(&registry, &gate, &executor, workspace.path());
    let observations = Arc::new(Mutex::new(Vec::new()));
    let adapter = RecordingObservationAdapter {
        observations: observations.clone(),
    };
    let action_output = steerbox::tool_executor::ToolCallOutput {
        summary: "a".repeat(40 * 1024),
        result: serde_json::json!({"safe": "action"}),
    };
    let verification_output = steerbox::tool_executor::ToolCallOutput {
        summary: "v".repeat(40 * 1024),
        result: serde_json::json!({"safe": "verification"}),
    };

    assert!(matches!(
        controller.run_model_step_with_tool_results(
            &adapter,
            &runtime,
            "fixture-context-model",
            "step-tool-results-limit",
            "action-1",
            "file_write",
            &action_output,
            &verification_output,
        ),
        Err(LoopControllerError::ModelToolContextTooLarge { .. })
    ));
    assert!(observations.lock().expect("observation lock").is_empty());
}

#[test]
fn controller_rejects_free_shell_model_action_before_policy_or_execution() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    let workspace = std::env::current_dir().expect("workspace exists");
    let action = ModelActionEnvelope {
        schema_version: steerbox::model_contracts::MODEL_ACTION_SCHEMA_VERSION,
        action_id: "action-shell".into(),
        tool_id: "rg_fixed".into(),
        parameters: serde_json::json!({"command": "git status", "path": "README.md"}),
        path_scope: ActionPathScope {
            root: workspace.display().to_string(),
            allowed_paths: vec!["README.md".into()],
        },
        verification: VerificationContract {
            verifier_tool_id: "markdown_link_check".into(),
            parameters: serde_json::json!({"path": "README.md"}),
        },
    };
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(directory.join("events.jsonl")).expect("event log opens"),
        GoalContract::new(
            "goal-shell",
            "project-shell",
            "inspect repository",
            vec!["rg_fixed".into()],
            Vec::new(),
            vec!["completed".into()],
        ),
        "loop-shell",
        "task-run-shell",
        LoopBudget::new(2, 0, 0, 1, 0, 2, 1, 1),
    )
    .expect("loop starts");

    assert!(matches!(
        controller.execute_model_action(
            &ToolRegistry::baseline().expect("baseline tools register"),
            &PolicyGate::new(),
            &ReadOnlyToolExecutor,
            &workspace,
            &action,
            "step-shell",
        ),
        Err(LoopControllerError::ModelContract(_))
    ));
}

#[test]
fn controller_binds_initial_attempt_and_finishes_task_run_without_resetting_budget() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(directory.join("events.jsonl")).expect("event log opens"),
        GoalContract::new(
            "goal-attempt",
            "project-attempt",
            "inspect repository",
            vec![".".into()],
            Vec::new(),
            vec!["completed".into()],
        ),
        "loop-attempt",
        "task-run-attempt",
        LoopBudget::new(2, 0, 1, 1, 0, 1, 1, 1),
    )
    .expect("loop starts");

    let attempt_id = controller
        .current_attempt_id()
        .expect("initial attempt is bound")
        .to_owned();
    controller
        .run_observation("step-attempt", "observed")
        .expect("observation succeeds");
    let steps_used = controller.budget().steps_used;
    controller.complete().expect("loop completes");

    assert_eq!(controller.task_run().status, TaskRunStatus::Succeeded);
    assert_eq!(
        controller.task_run().current_attempt_id.as_deref(),
        Some(attempt_id.as_str())
    );
    assert_eq!(controller.task_run().attempts.len(), 1);
    assert_eq!(
        controller.task_run().attempts[0].status,
        AttemptStatus::Succeeded
    );
    assert_eq!(
        controller.task_run().attempts[0].verification_status,
        "not_run"
    );
    assert_eq!(controller.budget().steps_used, steps_used);
}

fn steering_command(
    command_id: &str,
    project_id: &str,
    goal_id: &str,
    task_run_id: &str,
    loop_run_id: &str,
    kind: CommandKind,
) -> UserCommand {
    UserCommand::new(
        command_id,
        "operator-1",
        project_id,
        goal_id,
        task_run_id,
        loop_run_id,
        kind,
        format!("corr-{command_id}"),
        serde_json::json!({"reason": "operator request"}),
    )
    .expect("steering command is valid")
}

struct ScriptedReader {
    events: VecDeque<Result<CommandRead, UserCommandInboxError>>,
}

impl ScriptedReader {
    fn new(events: impl IntoIterator<Item = Result<CommandRead, UserCommandInboxError>>) -> Self {
        Self {
            events: events.into_iter().collect(),
        }
    }
}

impl NonBlockingCommandReader for ScriptedReader {
    fn read_available(&mut self) -> Result<CommandRead, UserCommandInboxError> {
        self.events.pop_front().unwrap_or_else(|| {
            Err(UserCommandInboxError::Io {
                message: "scripted reader exhausted".into(),
            })
        })
    }
}

fn command_poller(command: &UserCommand) -> CommandPoller<ScriptedReader> {
    let mut input = serde_json::to_vec(command).expect("command serializes");
    input.push(b'\n');
    CommandPoller::new(ScriptedReader::new([Ok(CommandRead::Data(input))]))
}

#[track_caller]
fn assert_boundary_interrupt<'a>(
    events: &'a [steerbox::domain::EventEnvelope],
    command: &UserCommand,
) -> &'a str {
    let (kind, transition) = match command.command_kind {
        CommandKind::Pause => ("pause", "loop_paused"),
        CommandKind::Cancel => ("cancel", "loop_cancelled"),
        CommandKind::Takeover => ("takeover", "human_takeover_requested"),
        _ => panic!("expected an interrupt command"),
    };
    let chain = events
        .iter()
        .filter(|event| event.payload["command_id"] == command.command_id)
        .collect::<Vec<_>>();
    assert_eq!(
        chain
            .iter()
            .map(|e| e.event_type.as_str())
            .collect::<Vec<_>>(),
        [
            "interrupt_requested",
            transition,
            "interrupt_applied",
            "user_command_applied"
        ]
    );
    let interrupt_id = chain[0].payload["interrupt_id"].as_str().unwrap();
    assert!(!interrupt_id.trim().is_empty());
    if command.command_kind == CommandKind::Takeover {
        assert_eq!(
            chain[1].local_event_id(),
            format!("{}:takeover", command.command_id)
        );
        assert_eq!(chain[1].payload["interrupt_id"], interrupt_id);
    }
    for (event, status) in [(chain[0], "requested"), (chain[2], "applied")] {
        assert_eq!(
            event.payload,
            serde_json::json!({
                "interrupt_id": interrupt_id,
                "command_id": command.command_id,
                "target_type": "loop_run",
                "target_id": command.loop_run_id,
                "kind": kind,
                "requested_at": command.requested_at,
                "safe_boundary": "next_boundary",
                "status": status,
                "side_effect_state": "none",
            })
        );
    }
    interrupt_id
}

#[test]
fn controller_polls_and_submits_before_next_safe_boundary_applies_pause_and_resume() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    let inbox = UserCommandInbox::open(directory.join("commands.jsonl"));
    let goal = GoalContract::new(
        "goal-polled-steering",
        "project-polled-steering",
        "inspect repository",
        vec![".".into()],
        Vec::new(),
        vec!["manual_review".into()],
    );
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(directory.join("events.jsonl")).expect("event log opens"),
        goal,
        "loop-polled-steering",
        "task-run-polled-steering",
        LoopBudget::new(2, 0, 0, 1, 0, 1, 1, 1),
    )
    .expect("loop starts")
    .with_command_inbox(inbox.clone());

    let pause = steering_command(
        "pause-polled",
        "project-polled-steering",
        "goal-polled-steering",
        "task-run-polled-steering",
        "loop-polled-steering",
        CommandKind::Pause,
    );
    let mut pause_poller = command_poller(&pause);
    assert_eq!(
        controller
            .poll_and_submit_command(&mut pause_poller)
            .expect("pause poll submits"),
        CommandPollResult::Command(pause)
    );
    assert_eq!(
        inbox
            .latest("pause-polled")
            .expect("pause is persisted")
            .status,
        CommandStatus::Pending
    );
    assert_eq!(controller.status(), LoopStatus::Running);

    let budget_before_pause = controller.budget().clone();
    assert!(matches!(
        controller.run_observation("step-after-pause", "not executed"),
        Err(LoopControllerError::Paused)
    ));
    assert_eq!(controller.budget(), &budget_before_pause);
    assert_eq!(
        inbox
            .latest("pause-polled")
            .expect("pause status exists")
            .status,
        CommandStatus::Applied
    );

    let resume = steering_command(
        "resume-polled",
        "project-polled-steering",
        "goal-polled-steering",
        "task-run-polled-steering",
        "loop-polled-steering",
        CommandKind::Resume,
    );
    let mut resume_poller = command_poller(&resume);
    assert_eq!(
        controller
            .poll_and_submit_command(&mut resume_poller)
            .expect("resume poll submits"),
        CommandPollResult::Command(resume)
    );
    controller
        .run_observation("step-after-resume", "resumed safely")
        .expect("resume applies before the next step");
    assert_eq!(controller.status(), LoopStatus::Running);
    assert_eq!(controller.budget().steps_used, 1);
    assert_eq!(
        inbox
            .latest("resume-polled")
            .expect("resume status exists")
            .status,
        CommandStatus::Applied
    );
}

#[test]
fn controller_batch_poll_submits_at_most_limit_in_order() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    let inbox = UserCommandInbox::open(directory.join("commands.jsonl"));
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(directory.join("events.jsonl")).expect("event log opens"),
        GoalContract::new(
            "goal-batch-poll",
            "project-batch-poll",
            "inspect repository",
            vec![".".into()],
            Vec::new(),
            vec!["manual_review".into()],
        ),
        "loop-batch-poll",
        "task-run-batch-poll",
        LoopBudget::new(2, 0, 0, 1, 0, 1, 1, 1),
    )
    .expect("loop starts")
    .with_command_inbox(inbox.clone());

    let commands = [
        steering_command(
            "batch-1",
            "project-batch-poll",
            "goal-batch-poll",
            "task-run-batch-poll",
            "loop-batch-poll",
            CommandKind::Pause,
        ),
        steering_command(
            "batch-2",
            "project-batch-poll",
            "goal-batch-poll",
            "task-run-batch-poll",
            "loop-batch-poll",
            CommandKind::Resume,
        ),
        steering_command(
            "batch-3",
            "project-batch-poll",
            "goal-batch-poll",
            "task-run-batch-poll",
            "loop-batch-poll",
            CommandKind::Cancel,
        ),
    ];
    let mut input = Vec::new();
    for command in &commands {
        input.extend(serde_json::to_vec(command).expect("command serializes"));
        input.push(b'\n');
    }
    let mut poller = CommandPoller::new(ScriptedReader::new([
        Ok(CommandRead::Data(input)),
        Ok(CommandRead::NoInput),
    ]));

    let first = controller
        .poll_and_submit_commands(&mut poller, 2)
        .expect("first batch submits");
    assert_eq!(
        first
            .commands
            .iter()
            .map(|command| command.command_id.as_str())
            .collect::<Vec<_>>(),
        vec!["batch-1", "batch-2"]
    );
    assert_eq!(first.stop_reason, CommandDrainStopReason::LimitReached);
    assert_eq!(
        inbox
            .latest("batch-1")
            .expect("first command exists")
            .status,
        CommandStatus::Pending
    );
    assert_eq!(
        inbox
            .latest("batch-2")
            .expect("second command exists")
            .status,
        CommandStatus::Pending
    );
    assert!(inbox.latest("batch-3").is_err());

    let second = controller
        .poll_and_submit_commands(&mut poller, 2)
        .expect("second batch submits");
    assert_eq!(
        second
            .commands
            .iter()
            .map(|command| command.command_id.as_str())
            .collect::<Vec<_>>(),
        vec!["batch-3"]
    );
    assert_eq!(second.stop_reason, CommandDrainStopReason::NoInput);
    assert_eq!(
        inbox
            .latest("batch-3")
            .expect("third command exists")
            .status,
        CommandStatus::Pending
    );
}

#[test]
fn controller_poll_and_apply_commands_limits_and_applies_in_order() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    let events_path = directory.join("events.jsonl");
    let inbox = UserCommandInbox::open(directory.join("commands.jsonl"));
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(&events_path).expect("event log opens"),
        GoalContract::new(
            "goal-tick-apply",
            "project-tick-apply",
            "inspect repository",
            vec![".".into()],
            Vec::new(),
            vec!["manual_review".into()],
        ),
        "loop-tick-apply",
        "task-run-tick-apply",
        LoopBudget::new(2, 0, 0, 1, 0, 1, 1, 1),
    )
    .expect("loop starts")
    .with_command_inbox(inbox.clone());

    let commands = [
        steering_command(
            "tick-apply-1",
            "project-tick-apply",
            "goal-tick-apply",
            "task-run-tick-apply",
            "loop-tick-apply",
            CommandKind::Pause,
        ),
        steering_command(
            "tick-apply-2",
            "project-tick-apply",
            "goal-tick-apply",
            "task-run-tick-apply",
            "loop-tick-apply",
            CommandKind::Resume,
        ),
        steering_command(
            "tick-apply-3",
            "project-tick-apply",
            "goal-tick-apply",
            "task-run-tick-apply",
            "loop-tick-apply",
            CommandKind::Cancel,
        ),
    ];
    let mut input = Vec::new();
    for command in &commands {
        input.extend(serde_json::to_vec(command).expect("command serializes"));
        input.push(b'\n');
    }
    let mut poller = CommandPoller::new(ScriptedReader::new([
        Ok(CommandRead::Data(input)),
        Ok(CommandRead::NoInput),
    ]));

    let first = controller
        .poll_and_apply_commands(&mut poller, 2)
        .expect("first tick applies");
    assert_eq!(first.submitted_count, 2);
    assert_eq!(first.applied_count, 2);
    assert_eq!(first.rejected_count, 0);
    assert_eq!(first.stop_reason, CommandDrainStopReason::LimitReached);
    assert_eq!(
        inbox
            .latest("tick-apply-1")
            .expect("first command exists")
            .status,
        CommandStatus::Applied
    );
    assert_eq!(
        inbox
            .latest("tick-apply-2")
            .expect("second command exists")
            .status,
        CommandStatus::Applied
    );
    assert!(inbox.latest("tick-apply-3").is_err());
    assert_eq!(controller.status(), LoopStatus::Running);

    let second = controller
        .poll_and_apply_commands(&mut poller, 2)
        .expect("second tick applies");
    assert_eq!(second.submitted_count, 1);
    assert_eq!(second.applied_count, 1);
    assert_eq!(second.rejected_count, 0);
    assert_eq!(second.stop_reason, CommandDrainStopReason::NoInput);
    assert_eq!(
        inbox
            .latest("tick-apply-3")
            .expect("third command exists")
            .status,
        CommandStatus::Applied
    );
    assert_eq!(controller.status(), LoopStatus::Cancelled);

    let events = EventLog::open(events_path)
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    let applied_ids = events
        .iter()
        .filter(|event| event.event_type == "user_command_applied")
        .filter_map(|event| event.payload["command_id"].as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        applied_ids,
        vec!["tick-apply-1", "tick-apply-2", "tick-apply-3"]
    );
}

#[test]
fn controller_does_not_submit_eof_partial_or_invalid_poll_results() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    let inbox_path = directory.join("commands.jsonl");
    let inbox = UserCommandInbox::open(&inbox_path);
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(directory.join("events.jsonl")).expect("event log opens"),
        GoalContract::new(
            "goal-poll-errors",
            "project-poll-errors",
            "inspect repository",
            vec![".".into()],
            Vec::new(),
            vec!["manual_review".into()],
        ),
        "loop-poll-errors",
        "task-run-poll-errors",
        LoopBudget::new(1, 0, 0, 1, 0, 1, 1, 1),
    )
    .expect("loop starts")
    .with_command_inbox(inbox);

    let mut eof = CommandPoller::new(ScriptedReader::new([Ok(CommandRead::Eof)]));
    assert_eq!(
        controller
            .poll_and_submit_command(&mut eof)
            .expect("eof is a non-command result"),
        CommandPollResult::Eof
    );

    let mut partial = CommandPoller::new(ScriptedReader::new([
        Ok(CommandRead::Data(b"{\"command_id\":".to_vec())),
        Ok(CommandRead::Eof),
    ]));
    assert!(matches!(
        controller.poll_and_submit_command(&mut partial),
        Err(LoopControllerError::UserCommandInbox(
            UserCommandInboxError::PartialLineAtEof
        ))
    ));

    let mut invalid = CommandPoller::new(ScriptedReader::new([Ok(CommandRead::Data(
        b"not-json\n".to_vec(),
    ))]));
    assert!(matches!(
        controller.poll_and_submit_command(&mut invalid),
        Err(LoopControllerError::UserCommandInbox(
            UserCommandInboxError::InvalidJson { line: 1, .. }
        ))
    ));
    assert!(!inbox_path.exists());
}

#[test]
fn polling_without_an_inbox_fails_closed_without_persisting_a_command() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    let command_path = directory.join("commands.jsonl");
    let command = steering_command(
        "no-inbox",
        "project-no-inbox",
        "goal-no-inbox",
        "task-run-no-inbox",
        "loop-no-inbox",
        CommandKind::Pause,
    );
    let mut poller = command_poller(&command);
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(directory.join("events.jsonl")).expect("event log opens"),
        GoalContract::new(
            "goal-no-inbox",
            "project-no-inbox",
            "inspect repository",
            vec![".".into()],
            Vec::new(),
            vec!["manual_review".into()],
        ),
        "loop-no-inbox",
        "task-run-no-inbox",
        LoopBudget::new(1, 0, 0, 1, 0, 1, 1, 1),
    )
    .expect("loop starts");

    assert!(matches!(
        controller.poll_and_submit_command(&mut poller),
        Err(LoopControllerError::CommandInboxRequired)
    ));
    assert!(!command_path.exists());
}

fn takeover_controller(directory: &std::path::Path) -> (ReadOnlyLoopController, UserCommandInbox) {
    let inbox = UserCommandInbox::open(directory.join("commands.jsonl"));
    let controller = ReadOnlyLoopController::start(
        EventLog::open(directory.join("events.jsonl")).expect("event log opens"),
        GoalContract::new(
            "goal-takeover",
            "project-takeover",
            "inspect repository",
            vec![".".into()],
            Vec::new(),
            vec!["manual_review".into()],
        ),
        "loop-takeover",
        "task-run-takeover",
        LoopBudget::new(1, 0, 0, 1, 0, 1, 1, 1),
    )
    .expect("loop starts")
    .with_command_inbox(inbox.clone());
    (controller, inbox)
}

fn takeover_loop_command(id: &str, kind: CommandKind) -> UserCommand {
    steering_command(
        id,
        "project-takeover",
        "goal-takeover",
        "task-run-takeover",
        "loop-takeover",
        kind,
    )
}

#[test]
fn polled_takeover_when_paused_rejects_resume_and_repeat_but_allows_cancel() {
    let directory = tempfile::tempdir().unwrap();
    let (mut controller, inbox) = takeover_controller(directory.path());
    inbox
        .submit(takeover_loop_command("pause-first", CommandKind::Pause))
        .unwrap();
    assert!(matches!(
        controller.run_observation("step-paused", "must not execute"),
        Err(LoopControllerError::Paused)
    ));
    assert_eq!(controller.status(), LoopStatus::Paused);
    assert_eq!(
        controller.evaluate_stop_condition().unwrap(),
        Some(LoopStopCondition::Paused)
    );

    let budget_before = controller.budget().clone();
    let takeover = takeover_loop_command("takeover-polled", CommandKind::Takeover);
    let mut poller = command_poller(&takeover);
    assert!(matches!(
        controller.poll_and_submit_command(&mut poller),
        Ok(CommandPollResult::Command(_))
    ));

    for (resume, repeat, step) in [
        ("resume-same", "repeat-same", "step-same"),
        ("resume-later", "repeat-later", "step-later"),
    ] {
        // Stop-condition evaluation records evidence on the attempt after each boundary.
        let task_before = controller.task_run().clone();
        inbox
            .submit(takeover_loop_command(resume, CommandKind::Resume))
            .unwrap();
        inbox
            .submit(takeover_loop_command(repeat, CommandKind::Takeover))
            .unwrap();
        assert!(matches!(
            controller.run_observation(step, "must not execute"),
            Err(LoopControllerError::Paused)
        ));
        assert_eq!(
            inbox.latest(&takeover.command_id).unwrap().status,
            CommandStatus::Applied
        );
        for id in [resume, repeat] {
            assert_eq!(inbox.latest(id).unwrap().status, CommandStatus::Rejected);
        }
        assert_eq!(controller.status(), LoopStatus::Paused);
        assert_eq!(controller.task_run().attempts, task_before.attempts);
        assert_eq!(
            controller.task_run().current_attempt_id,
            task_before.current_attempt_id
        );
        assert_eq!(controller.task_run().budget, task_before.budget);
        assert_eq!(controller.budget(), &budget_before);
        assert_eq!(
            controller.evaluate_stop_condition().unwrap(),
            Some(LoopStopCondition::HumanRequired)
        );
    }

    let cancel = takeover_loop_command("cancel-after-takeover", CommandKind::Cancel);
    inbox.submit(cancel.clone()).unwrap();
    assert!(matches!(
        controller.run_observation("step-cancelled", "must not execute"),
        Err(LoopControllerError::Terminal)
    ));
    assert_eq!(
        inbox.latest(&cancel.command_id).unwrap().status,
        CommandStatus::Applied
    );
    assert_eq!(controller.status(), LoopStatus::Cancelled);
    assert_eq!(controller.budget(), &budget_before);
    assert_eq!(
        controller.evaluate_stop_condition().unwrap(),
        Some(LoopStopCondition::Cancelled)
    );
    let events = EventLog::open(directory.path().join("events.jsonl"))
        .unwrap()
        .read_all()
        .unwrap();
    assert_boundary_interrupt(&events, &takeover);
    assert_boundary_interrupt(&events, &cancel);
    for id in ["resume-same", "repeat-same", "resume-later", "repeat-later"] {
        let recorded = events
            .iter()
            .filter(|event| event.payload["command_id"] == id)
            .map(|event| event.event_type.as_str())
            .collect::<Vec<_>>();
        assert_eq!(recorded, ["user_command_rejected"]);
    }
}

#[test]
fn takeover_requires_matching_runtime_identity_and_version() {
    let directory = tempfile::tempdir().unwrap();
    let (mut controller, inbox) = takeover_controller(directory.path());
    let task_before = controller.task_run().clone();
    let budget_before = controller.budget().clone();
    let request = |id| takeover_loop_command(id, CommandKind::Takeover);
    let mut project = request("wrong-project");
    project.project_id = "another-project".into();
    let mut other_loop = request("wrong-loop");
    other_loop.loop_run_id = "another-loop".into();
    let mut goal = request("wrong-goal");
    goal.goal_id = "another-goal".into();
    let mut task = request("wrong-task");
    task.task_run_id = "another-task".into();
    for command in [project, other_loop, goal, task] {
        inbox.submit(command).unwrap();
    }
    let mut conflict = request("wrong-version");
    conflict.expected_object_version = Some(u64::MAX);
    let result = controller
        .poll_and_apply_commands(&mut command_poller(&conflict), 1)
        .unwrap();
    assert_eq!(result.applied_count, 0);
    assert_eq!(result.rejected_count, 3);
    for id in ["wrong-project", "wrong-loop"] {
        assert_eq!(inbox.latest(id).unwrap().status, CommandStatus::Pending);
    }
    for id in ["wrong-goal", "wrong-task"] {
        assert_eq!(inbox.latest(id).unwrap().status, CommandStatus::Rejected);
    }
    assert_eq!(
        inbox.latest("wrong-version").unwrap().status,
        CommandStatus::Conflict
    );
    assert_eq!(controller.status(), LoopStatus::Running);
    assert_eq!(controller.task_run(), &task_before);
    assert_eq!(controller.budget(), &budget_before);
    let events = EventLog::open(directory.path().join("events.jsonl"))
        .unwrap()
        .read_all()
        .unwrap();
    assert!(!events.iter().any(|event| matches!(
        event.event_type.as_str(),
        "interrupt_requested"
            | "human_takeover_requested"
            | "interrupt_applied"
            | "user_command_applied"
    )));
}

#[test]
fn polled_cancel_is_applied_at_the_next_boundary_without_consuming_budget() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    let inbox = UserCommandInbox::open(directory.join("commands.jsonl"));
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(directory.join("events.jsonl")).expect("event log opens"),
        GoalContract::new(
            "goal-cancel-polled",
            "project-cancel-polled",
            "inspect repository",
            vec![".".into()],
            Vec::new(),
            vec!["manual_review".into()],
        ),
        "loop-cancel-polled",
        "task-run-cancel-polled",
        LoopBudget::new(1, 0, 0, 1, 0, 1, 1, 1),
    )
    .expect("loop starts")
    .with_command_inbox(inbox.clone());
    let budget_before = controller.budget().clone();
    let cancel = steering_command(
        "cancel-polled",
        "project-cancel-polled",
        "goal-cancel-polled",
        "task-run-cancel-polled",
        "loop-cancel-polled",
        CommandKind::Cancel,
    );
    let mut poller = command_poller(&cancel);
    assert!(matches!(
        controller.poll_and_submit_command(&mut poller),
        Ok(CommandPollResult::Command(_))
    ));

    assert!(matches!(
        controller.run_observation("step-after-cancel", "not executed"),
        Err(LoopControllerError::Terminal)
    ));
    assert_eq!(controller.status(), LoopStatus::Cancelled);
    assert_eq!(controller.budget(), &budget_before);
    assert_eq!(
        inbox
            .latest("cancel-polled")
            .expect("cancel status exists")
            .status,
        CommandStatus::Applied
    );
}

#[test]
fn pause_command_is_applied_at_next_safe_boundary_and_resume_reopens_loop() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    let events_path = directory.join("events.jsonl");
    let inbox_path = directory.join("commands.jsonl");
    let inbox = UserCommandInbox::open(&inbox_path);
    inbox
        .submit(steering_command(
            "pause-1",
            "project-steering",
            "goal-steering",
            "task-run-steering",
            "loop-steering",
            CommandKind::Pause,
        ))
        .expect("pause command submits");
    let goal = GoalContract::new(
        "goal-steering",
        "project-steering",
        "inspect repository",
        vec![".".into()],
        Vec::new(),
        vec!["manual_review".into()],
    );
    let budget = LoopBudget::new(2, 1, 1, 1, 0, 1, 1, 1);
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(&events_path).expect("event log opens"),
        goal,
        "loop-steering",
        "task-run-steering",
        budget,
    )
    .expect("loop starts")
    .with_command_inbox(inbox.clone());

    assert!(matches!(
        controller.run_observation("step-paused", "not executed"),
        Err(LoopControllerError::Paused)
    ));
    assert_eq!(controller.status(), LoopStatus::Paused);
    assert_eq!(
        controller.evaluate_stop_condition().unwrap(),
        Some(LoopStopCondition::Paused)
    );
    assert_eq!(
        inbox.latest("pause-1").expect("pause status exists").status,
        CommandStatus::Applied
    );

    inbox
        .submit(steering_command(
            "resume-1",
            "project-steering",
            "goal-steering",
            "task-run-steering",
            "loop-steering",
            CommandKind::Resume,
        ))
        .expect("resume command submits");
    controller
        .run_observation("step-resumed", "resumed safely")
        .expect("resume command applies before step");
    assert_eq!(controller.status(), LoopStatus::Running);

    inbox
        .submit(steering_command(
            "pause-2",
            "project-steering",
            "goal-steering",
            "task-run-steering",
            "loop-steering",
            CommandKind::Pause,
        ))
        .expect("second pause command submits");
    assert!(matches!(
        controller.run_observation("step-paused-again", "not executed"),
        Err(LoopControllerError::Paused)
    ));
    assert_eq!(controller.status(), LoopStatus::Paused);
    assert_eq!(
        controller.evaluate_stop_condition().unwrap(),
        Some(LoopStopCondition::Paused)
    );

    let events = EventLog::open(events_path)
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    let first = assert_boundary_interrupt(&events, &inbox.latest("pause-1").unwrap().command);
    let second = assert_boundary_interrupt(&events, &inbox.latest("pause-2").unwrap().command);
    assert_ne!(first, second);
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type.starts_with("interrupt_"))
            .map(|event| event.payload["command_id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["pause-1", "pause-1", "pause-2", "pause-2"]
    );
    assert!(!serde_json::to_string(&events)
        .unwrap()
        .contains("operator request"));
    assert!(events.iter().any(|event| event.event_type == "loop_paused"));
    let stop_condition_events = events
        .iter()
        .filter(|event| event.event_type == "loop_stop_condition")
        .collect::<Vec<_>>();
    assert_eq!(stop_condition_events.len(), 2);
    assert_ne!(
        stop_condition_events[0].event_id,
        stop_condition_events[1].event_id
    );
    assert!(events
        .iter()
        .any(|event| event.event_type == "loop_resumed"));
    assert!(events
        .iter()
        .any(|event| event.event_type == "user_command_applied"));
}

#[test]
fn command_transition_requires_a_durable_event_before_changing_state() {
    let dir = tempfile::tempdir().unwrap();
    let events = dir.path().join("events.jsonl");
    let saved = dir.path().join("saved.jsonl");
    let inbox = UserCommandInbox::open(dir.path().join("commands.jsonl"));
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(&events).unwrap(),
        GoalContract::new("goal", "project", "inspect", vec![], vec![], vec![]),
        "loop",
        "task",
        LoopBudget::new(2, 0, 0, 1, 0, 1, 1, 1),
    )
    .unwrap()
    .with_command_inbox(inbox.clone());
    for (id, kind, expected) in [
        ("pause", CommandKind::Pause, LoopStatus::Paused),
        ("resume", CommandKind::Resume, LoopStatus::Running),
        ("cancel", CommandKind::Cancel, LoopStatus::Cancelled),
    ] {
        let command = steering_command(id, "project", "goal", "task", "loop", kind);
        let before = controller.status();
        let task = controller.task_run().clone();
        fs::rename(&events, &saved).unwrap();
        fs::create_dir(&events).unwrap();
        assert!(matches!(
            controller.poll_and_apply_commands(&mut command_poller(&command), 1),
            Err(LoopControllerError::EventLog(_))
        ));
        assert_eq!(controller.status(), before);
        assert_eq!(controller.task_run(), &task);
        assert_eq!(inbox.latest(id).unwrap().status, CommandStatus::Pending);
        fs::remove_dir(&events).unwrap();
        fs::rename(&saved, &events).unwrap();
        let tick = controller
            .poll_and_apply_commands(&mut command_poller(&command), 1)
            .unwrap();
        assert_eq!(tick.applied_count, 1);
        assert_eq!(controller.status(), expected);
        assert_eq!(inbox.latest(id).unwrap().status, CommandStatus::Applied);
    }
}

#[test]
fn incomplete_pause_audit_preserves_first_error_and_blocks_replay_at_next_boundary() {
    use steerbox::event_log::EventLogError;

    for (reserved, expected) in [
        ("pause:paused", LoopStatus::Running),
        ("pause:interrupt_applied", LoopStatus::Paused),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let events = dir.path().join("events.jsonl");
        let commands = dir.path().join("commands.jsonl");
        let inbox = UserCommandInbox::open(&commands);
        let mut log = EventLog::open(&events).unwrap();
        // Reserve the local ID without simulating a successful transition.
        let mut seed = steerbox::domain::EventEnvelope::new(
            "test",
            reserved,
            "test_id_reserved",
            "seed",
            "seed",
            serde_json::json!({}),
        )
        .unwrap();
        seed.loop_run_id = Some("loop".into());
        log.append(seed).unwrap();
        let mut controller = ReadOnlyLoopController::start(
            log,
            GoalContract::new("goal", "project", "inspect", vec![], vec![], vec![]),
            "loop",
            "task",
            LoopBudget::new(2, 0, 0, 1, 0, 1, 1, 1),
        )
        .unwrap()
        .with_command_inbox(inbox.clone());
        let task = controller.task_run().clone();
        let budget = controller.budget().clone();
        let pause = steering_command(
            "pause",
            "project",
            "goal",
            "task",
            "loop",
            CommandKind::Pause,
        );
        inbox.submit(pause).unwrap();
        let pending = fs::read(&commands).unwrap();

        assert!(matches!(
            controller.run_observation("step-1", "not executed"),
            Err(LoopControllerError::EventLog(EventLogError::DuplicateId))
        ));
        assert_eq!(controller.status(), expected);
        assert_eq!(controller.task_run(), &task);
        assert_eq!(controller.budget(), &budget);
        assert_eq!(
            inbox.latest("pause").unwrap().status,
            CommandStatus::Pending
        );
        let prefix = EventLog::open(&events).unwrap().read_all().unwrap();
        let mut kinds = vec!["test_id_reserved", "loop_started", "interrupt_requested"];
        if expected == LoopStatus::Paused {
            kinds.push("loop_paused");
        }
        assert_eq!(
            prefix
                .iter()
                .map(|e| e.event_type.as_str())
                .collect::<Vec<_>>(),
            kinds
        );
        assert_eq!(prefix[2].payload["command_id"], "pause");
        assert_eq!(prefix[2].payload["status"], "requested");
        let history = fs::read(&events).unwrap();

        assert!(matches!(
            controller.run_observation("step-2", "must not execute"),
            Err(LoopControllerError::InterruptAuditIncomplete)
        ));
        assert_eq!(controller.status(), expected);
        assert_eq!(controller.task_run(), &task);
        assert_eq!(controller.budget(), &budget);
        assert_eq!(
            inbox.latest("pause").unwrap().status,
            CommandStatus::Pending
        );
        assert_eq!(fs::read(&commands).unwrap(), pending);
        assert_eq!(fs::read(&events).unwrap(), history);
    }
}

#[test]
fn applied_commands_survive_loop_progress_failure_without_replay() {
    use CommandKind::{Cancel, Pause, Resume};
    use ProgressStatus::{Cancelled, Paused, Resumed};

    struct FailLoopProgress(ProgressStatus);
    impl ProgressSink for FailLoopProgress {
        fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
            if event.subject == ProgressSubject::Loop && event.status == self.0 {
                return Err(std::io::Error::other("synthetic loop progress failure"));
            }
            Ok(())
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let events = dir.path().join("events.jsonl");
    let inbox = UserCommandInbox::open(dir.path().join("commands.jsonl"));
    let budget = LoopBudget::new(2, 0, 0, 1, 0, 1, 1, 1);
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(&events).unwrap(),
        GoalContract::new("goal", "project", "inspect", vec![], vec![], vec![]),
        "loop",
        "task",
        budget,
    )
    .unwrap()
    .with_command_inbox(inbox.clone());
    let budget = controller.budget().clone();
    assert_eq!(budget.attempts_used, 1);

    for (id, kind, progress, expected, transition) in [
        ("pause", Pause, Paused, LoopStatus::Paused, "loop_paused"),
        (
            "resume",
            Resume,
            Resumed,
            LoopStatus::Running,
            "loop_resumed",
        ),
        (
            "cancel",
            Cancel,
            Cancelled,
            LoopStatus::Cancelled,
            "loop_cancelled",
        ),
    ] {
        controller = controller.with_progress_sink(FailLoopProgress(progress));
        let command = steering_command(id, "project", "goal", "task", "loop", kind);
        assert!(matches!(
            controller.poll_and_apply_commands(&mut command_poller(&command), 1),
            Err(LoopControllerError::ProgressReport(message))
                if message == "synthetic loop progress failure"
        ));
        assert_eq!(inbox.latest(id).unwrap().status, CommandStatus::Applied);
        assert_eq!(controller.status(), expected);
        assert_eq!(controller.budget(), &budget);
        let task = controller.task_run().clone();
        if expected == LoopStatus::Cancelled {
            assert_eq!(task.status, TaskRunStatus::Cancelled);
            assert_eq!(task.attempts[0].status, AttemptStatus::Cancelled);
        }

        let tick = controller
            .poll_and_apply_commands(&mut command_poller(&command), 1)
            .unwrap();
        assert_eq!((tick.applied_count, tick.rejected_count), (0, 0));
        assert_eq!(inbox.latest(id).unwrap().status, CommandStatus::Applied);
        assert_eq!(controller.status(), expected);
        assert_eq!(controller.task_run(), &task);
        assert_eq!(controller.budget(), &budget);
        let log = EventLog::open(&events).unwrap().read_all().unwrap();
        if kind == Resume {
            let recorded = log
                .iter()
                .filter(|event| event.payload["command_id"] == id)
                .map(|event| event.event_type.as_str())
                .collect::<Vec<_>>();
            assert_eq!(recorded, [transition, "user_command_applied"]);
        } else {
            assert_boundary_interrupt(&log, &command);
        }
    }
}

#[test]
fn cancel_command_stops_loop_at_safe_boundary_without_logging_payload() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    let events_path = directory.join("events.jsonl");
    let inbox = UserCommandInbox::open(directory.join("commands.jsonl"));
    let mut command = steering_command(
        "cancel-1",
        "project-cancel",
        "goal-cancel",
        "task-run-cancel",
        "loop-cancel",
        CommandKind::Cancel,
    );
    command.payload = serde_json::json!({"reason": "stop", "note": "safe-private-cancel-note"});
    let mut conflict = command.clone();
    conflict.command_id = "cancel-conflict".into();
    conflict.expected_object_version = Some(u64::MAX);
    inbox.submit(conflict).unwrap();
    let mut duplicate = command.clone();
    duplicate.command_id = "cancel-2".into();
    inbox
        .submit(command.clone())
        .expect("cancel command submits");
    inbox.submit(duplicate).unwrap();
    let goal = GoalContract::new(
        "goal-cancel",
        "project-cancel",
        "inspect repository",
        vec![".".into()],
        Vec::new(),
        vec!["manual_review".into()],
    );
    let budget = LoopBudget::new(1, 0, 0, 1, 0, 1, 1, 1);
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(&events_path).expect("event log opens"),
        goal,
        "loop-cancel",
        "task-run-cancel",
        budget,
    )
    .expect("loop starts")
    .with_command_inbox(inbox.clone());

    assert!(matches!(
        controller.run_observation("step-cancelled", "not executed"),
        Err(LoopControllerError::Terminal)
    ));
    assert_eq!(controller.status(), LoopStatus::Cancelled);
    assert_eq!(
        inbox
            .latest("cancel-1")
            .expect("cancel status exists")
            .status,
        CommandStatus::Applied
    );
    assert_eq!(controller.task_run().status, TaskRunStatus::Cancelled);
    assert!(controller.task_run().finished_at.is_some());
    let attempt = controller.task_run().attempts.last().unwrap();
    assert_eq!(attempt.status, AttemptStatus::Cancelled);
    assert!(attempt.finished_at.is_some());
    assert_eq!(
        inbox.latest("cancel-2").unwrap().status,
        CommandStatus::Rejected
    );
    assert_eq!(
        inbox.latest("cancel-conflict").unwrap().status,
        CommandStatus::Conflict
    );
    let events = EventLog::open(&events_path).unwrap().read_all().unwrap();
    assert_boundary_interrupt(&events, &command);
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type.starts_with("interrupt_"))
            .count(),
        2
    );
    for id in ["cancel-conflict", "cancel-2"] {
        let recorded = events
            .iter()
            .filter(|event| event.payload["command_id"] == id)
            .map(|event| event.event_type.as_str())
            .collect::<Vec<_>>();
        assert_eq!(recorded, ["user_command_rejected"]);
    }
    assert_eq!(
        events
            .iter()
            .filter(|e| e.event_type == "loop_cancelled")
            .count(),
        1
    );
    let state = steerbox::state_store::StateStore::rebuild(&events).unwrap();
    assert_eq!(
        state.loop_run("loop-cancel").unwrap().status,
        LoopStatus::Cancelled
    );
    let encoded = fs::read_to_string(events_path).expect("events readable");
    assert!(!encoded.contains("safe-private-cancel-note"));
    assert!(!encoded.contains(r#""stop""#));
}

#[test]
fn readonly_loop_records_start_step_and_completion_events() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    let log = EventLog::open(directory.join("events.jsonl")).expect("event log opens");
    let goal = GoalContract::new(
        "goal-1",
        "project-1",
        "inspect repository",
        vec![".".into()],
        Vec::new(),
        vec!["manual_review".into()],
    );
    let budget = LoopBudget::new(1, 0, 0, 1, 0, 1, 1, 1);
    let mut controller = ReadOnlyLoopController::start(log, goal, "loop-1", "task-run-1", budget)
        .expect("loop starts");
    let step = controller
        .run_observation("step-1", "repository inspected")
        .expect("observation completes");
    let run = controller.complete().expect("loop completes");
    assert_eq!(step.step_no, 1);
    assert!(step.is_terminal());
    assert_eq!(run.status, LoopStatus::Completed);
    let events = EventLog::open(directory.join("events.jsonl"))
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    assert_eq!(events.len(), 4);
    assert_eq!(events[0].event_type, "loop_started");
    assert_eq!(events[1].event_type, "step_started");
    assert_eq!(events[2].event_type, "step_completed");
    assert_eq!(events[3].event_type, "loop_completed");
    assert_eq!(events[1].loop_run_id.as_deref(), Some("loop-1"));
    assert_eq!(events[1].step_id.as_deref(), Some("step-1"));
    assert_eq!(events[2].sequence_no, Some(3));
}

#[test]
fn readonly_loop_stops_when_step_budget_is_exhausted() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    let log = EventLog::open(directory.join("events.jsonl")).expect("event log opens");
    let goal = GoalContract::new(
        "goal-2",
        "project-2",
        "inspect repository",
        vec![".".into()],
        Vec::new(),
        vec!["manual_review".into()],
    );
    let budget = LoopBudget::new(0, 0, 0, 1, 0, 1, 1, 1);
    let mut controller = ReadOnlyLoopController::start(log, goal, "loop-2", "task-run-2", budget)
        .expect("loop starts");
    assert!(matches!(
        controller.run_observation("step-1", "not run"),
        Err(LoopControllerError::BudgetExhausted(_))
    ));
    let events = EventLog::open(directory.join("events.jsonl"))
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    assert_eq!(events.len(), 2);
    assert_eq!(events[1].event_type, "loop_budget_exhausted");

    assert!(matches!(
        controller.run_observation("step-2", "still not run"),
        Err(LoopControllerError::BudgetExhausted(BudgetKind::Steps))
    ));
    let repeated = EventLog::open(directory.join("events.jsonl"))
        .unwrap()
        .read_all()
        .unwrap();
    assert_eq!(repeated.len(), 3);
    assert_eq!(repeated[2].event_type, "loop_budget_exhausted");
    assert_ne!(repeated[1].event_id, repeated[2].event_id);
}

#[test]
fn fixture_model_complete_decision_records_model_events_and_completes_loop() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    let log = EventLog::open(directory.join("events.jsonl")).expect("event log opens");
    let goal = GoalContract::new(
        "goal-model",
        "project-model",
        "inspect repository",
        vec![".".into()],
        Vec::new(),
        vec!["manual_review".into()],
    );
    let budget = LoopBudget::new(1, 0, 1, 1, 0, 1, 1, 1);
    let mut controller =
        ReadOnlyLoopController::start(log, goal, "loop-model", "task-run-model", budget)
            .expect("loop starts");
    let adapter = LocalFixtureModelAdapter::new(ModelDecision::CompleteLoop, "fixture complete");
    let decision = controller
        .run_model_step(
            &adapter,
            "local-fixture",
            "step-model",
            "repository inspected",
        )
        .expect("model step completes");
    assert_eq!(decision, ModelDecision::CompleteLoop);
    let events = EventLog::open(directory.join("events.jsonl"))
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    assert_eq!(events[1].event_type, "step_started");
    assert_eq!(events[2].event_type, "model_call_started");
    assert_eq!(events[3].event_type, "model_call_completed");
    assert_eq!(events[4].event_type, "step_completed");
    assert_eq!(events[5].event_type, "loop_completed");
}

#[test]
fn fixture_model_human_decision_records_intervention_event_without_side_effects() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    let log = EventLog::open(directory.join("events.jsonl")).expect("event log opens");
    let goal = GoalContract::new(
        "goal-human",
        "project-human",
        "inspect repository",
        vec![".".into()],
        Vec::new(),
        vec!["manual_review".into()],
    );
    let budget = LoopBudget::new(1, 0, 1, 1, 0, 1, 1, 1);
    let mut controller =
        ReadOnlyLoopController::start(log, goal, "loop-human", "task-run-human", budget)
            .expect("loop starts");
    let adapter = LocalFixtureModelAdapter::new(ModelDecision::RequestHuman, "approval required");
    let decision = controller
        .run_model_step(
            &adapter,
            "local-fixture",
            "step-human",
            "reviewed high-risk request",
        )
        .expect("model step completes");
    assert_eq!(decision, ModelDecision::RequestHuman);
    let events = EventLog::open(directory.join("events.jsonl"))
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    assert_eq!(events[1].event_type, "step_started");
    assert_eq!(events[3].event_type, "model_call_completed");
    assert_eq!(events[4].event_type, "human_intervention_required");
    assert_eq!(events[5].event_type, "step_completed");
}

#[test]
fn fixture_model_rejects_empty_model_id_and_records_failure_event() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    let log = EventLog::open(directory.join("events.jsonl")).expect("event log opens");
    let goal = GoalContract::new(
        "goal-error",
        "project-error",
        "inspect repository",
        vec![".".into()],
        Vec::new(),
        vec!["manual_review".into()],
    );
    let budget = LoopBudget::new(1, 0, 1, 1, 0, 1, 1, 1);
    let mut controller =
        ReadOnlyLoopController::start(log, goal, "loop-error", "task-run-error", budget)
            .expect("loop starts");
    let adapter = LocalFixtureModelAdapter::new(ModelDecision::ContinueObservation, "not returned");
    assert!(matches!(
        controller.run_model_step(&adapter, "", "step-error", "observation"),
        Err(LoopControllerError::ModelAdapter(_))
    ));
    let events = EventLog::open(directory.join("events.jsonl"))
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    assert_eq!(events[3].event_type, "model_call_failed");
}

#[test]
fn fixture_model_continue_decision_leaves_loop_running_and_records_step_events() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    let log = EventLog::open(directory.join("events.jsonl")).expect("event log opens");
    let goal = GoalContract::new(
        "goal-continue",
        "project-continue",
        "inspect repository",
        vec![".".into()],
        Vec::new(),
        vec!["manual_review".into()],
    );
    let budget = LoopBudget::new(1, 0, 1, 1, 0, 1, 1, 1);
    let mut controller =
        ReadOnlyLoopController::start(log, goal, "loop-continue", "task-run-continue", budget)
            .expect("loop starts");
    let adapter = LocalFixtureModelAdapter::new(
        ModelDecision::ContinueObservation,
        "more observation needed",
    );
    let decision = controller
        .run_model_step(
            &adapter,
            "local-fixture",
            "step-continue",
            "initial observation",
        )
        .expect("model step completes");
    assert_eq!(decision, ModelDecision::ContinueObservation);
    assert_eq!(controller.status(), LoopStatus::Running);
    let events = EventLog::open(directory.join("events.jsonl"))
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    assert_eq!(events[1].event_type, "step_started");
    assert_eq!(events[2].event_type, "model_call_started");
    assert_eq!(events[3].event_type, "model_call_completed");
    assert_eq!(events[4].event_type, "step_completed");
}

#[test]
fn fixture_model_respects_model_call_budget_across_steps() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    let log = EventLog::open(directory.join("events.jsonl")).expect("event log opens");
    let goal = GoalContract::new(
        "goal-model-budget",
        "project-model-budget",
        "inspect repository",
        vec![".".into()],
        Vec::new(),
        vec!["manual_review".into()],
    );
    let budget = LoopBudget::new(2, 0, 1, 1, 0, 1, 1, 1);
    let mut controller = ReadOnlyLoopController::start(
        log,
        goal,
        "loop-model-budget",
        "task-run-model-budget",
        budget,
    )
    .expect("loop starts");
    let adapter =
        LocalFixtureModelAdapter::new(ModelDecision::ContinueObservation, "one model call allowed");
    controller
        .run_model_step(&adapter, "local-fixture", "step-1", "first observation")
        .expect("first model step completes");
    assert!(matches!(
        controller.run_model_step(&adapter, "local-fixture", "step-2", "second observation"),
        Err(LoopControllerError::BudgetExhausted(BudgetKind::ModelCalls))
    ));
    let events = EventLog::open(directory.join("events.jsonl"))
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    assert_eq!(
        events.last().expect("budget event exists").event_type,
        "loop_budget_exhausted"
    );
    assert_eq!(
        events.last().expect("budget event exists").payload["budget_kind"],
        "ModelCalls"
    );
}

#[test]
fn fixture_model_stops_repeated_no_progress_actions() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    let log = EventLog::open(directory.join("events.jsonl")).expect("event log opens");
    let goal = GoalContract::new(
        "goal-no-progress",
        "project-no-progress",
        "inspect repository",
        vec![".".into()],
        Vec::new(),
        vec!["manual_review".into()],
    );
    let budget = LoopBudget::new(3, 1, 3, 1, 0, 3, 2, 1);
    let mut controller = ReadOnlyLoopController::start(
        log,
        goal,
        "loop-no-progress",
        "task-run-no-progress",
        budget,
    )
    .expect("loop starts");
    let adapter = LocalFixtureModelAdapter::new(
        ModelDecision::ContinueObservation,
        "same action with no new evidence",
    );
    controller
        .run_model_step(&adapter, "local-fixture", "step-1", "same observation")
        .expect("first step completes");
    assert!(matches!(
        controller.run_model_step(&adapter, "local-fixture", "step-2", "same observation"),
        Err(LoopControllerError::BudgetExhausted(
            BudgetKind::SameActionRepetitions
        ))
    ));
    let events = EventLog::open(directory.join("events.jsonl"))
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    assert_eq!(
        events.last().expect("no-progress event exists").event_type,
        "no_progress_detected"
    );
    assert_eq!(
        controller.evaluate_stop_condition().unwrap(),
        Some(LoopStopCondition::NoProgress)
    );
}

#[test]
fn controller_records_policy_and_tool_request_for_allowed_read_only_tool() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    let log = EventLog::open(directory.join("events.jsonl")).expect("event log opens");
    let mut goal = GoalContract::new(
        "goal-tool-request",
        "project-tool-request",
        "inspect repository",
        vec![".".into()],
        Vec::new(),
        vec!["git status".into()],
    );
    goal.allowed_tools = vec!["git_status".into()];
    let budget = LoopBudget::new(1, 1, 1, 1, 0, 1, 1, 1);
    let mut controller = ReadOnlyLoopController::start(
        log,
        goal,
        "loop-tool-request",
        "task-run-tool-request",
        budget,
    )
    .expect("loop starts");
    controller
        .request_tool_call(
            &ToolRegistry::baseline().expect("baseline tools register"),
            &PolicyGate::new(),
            "git_status",
            "step-tool-request",
        )
        .expect("read-only tool request is allowed");
    let events = EventLog::open(directory.join("events.jsonl"))
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    assert_eq!(events[1].event_type, "policy_decision");
    assert_eq!(events[1].payload["decision"], "allow");
    assert_eq!(events[2].event_type, "tool_call_requested");
    assert_eq!(events[2].payload["tool_id"], "git_status");
}

#[test]
fn controller_records_policy_and_denies_forbidden_tool_request() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    let log = EventLog::open(directory.join("events.jsonl")).expect("event log opens");
    let mut goal = GoalContract::new(
        "goal-tool-denied",
        "project-tool-denied",
        "inspect repository",
        vec![".".into()],
        Vec::new(),
        vec!["manual_review".into()],
    );
    goal.allowed_tools = vec!["git_status".into()];
    goal.forbidden_tools = vec!["git_status".into()];
    let budget = LoopBudget::new(1, 1, 1, 1, 0, 1, 1, 1);
    let mut controller = ReadOnlyLoopController::start(
        log,
        goal,
        "loop-tool-denied",
        "task-run-tool-denied",
        budget,
    )
    .expect("loop starts");
    assert!(matches!(
        controller.request_tool_call(
            &ToolRegistry::baseline().expect("baseline tools register"),
            &PolicyGate::new(),
            "git_status",
            "step-tool-denied",
        ),
        Err(LoopControllerError::PolicyDenied {
            decision: PolicyDecision::Block,
            ..
        })
    ));
    let events = EventLog::open(directory.join("events.jsonl"))
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    assert_eq!(events.len(), 2);
    assert_eq!(events[1].event_type, "policy_decision");
    assert_eq!(events[1].payload["decision"], "block");
}

#[test]
fn invalid_tool_call_identity_fails_before_policy_or_request_event() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(directory.join("events.jsonl")).expect("event log opens"),
        GoalContract::new(
            "goal-tool-identity",
            "project-tool-identity",
            "inspect repository",
            vec![".".into()],
            Vec::new(),
            vec!["git status".into()],
        ),
        "loop-tool-identity",
        "task-run-tool-identity",
        LoopBudget::new(1, 1, 1, 1, 0, 1, 1, 1),
    )
    .expect("loop starts");
    let error = controller
        .request_tool_call(
            &ToolRegistry::baseline().expect("baseline tools register"),
            &PolicyGate::new(),
            "git_status",
            "step/with/path",
        )
        .expect_err("unsafe step identity is rejected");
    assert!(matches!(
        error,
        LoopControllerError::ModelToolContextIdentifierInvalid { field: "step_id" }
    ));
    let events = EventLog::open(directory.join("events.jsonl"))
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    assert!(!events.iter().any(|event| matches!(
        event.event_type.as_str(),
        "policy_decision" | "tool_call_requested"
    )));
}

#[test]
fn controller_executes_allowed_git_status_and_records_completion() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    let log = EventLog::open(directory.join("events.jsonl")).expect("event log opens");
    let mut goal = GoalContract::new(
        "goal-tool-execution",
        "project-tool-execution",
        "inspect repository",
        vec![".".into()],
        Vec::new(),
        vec!["git status".into()],
    );
    goal.allowed_tools = vec!["git_status".into()];
    let budget = LoopBudget::new(1, 1, 1, 1, 0, 1, 1, 1);
    let mut controller = ReadOnlyLoopController::start(
        log,
        goal,
        "loop-tool-execution",
        "task-run-tool-execution",
        budget,
    )
    .expect("loop starts");
    let workspace = std::env::current_dir().expect("current directory exists");
    let output = controller
        .execute_read_only_tool(
            &ToolRegistry::baseline().expect("baseline tools register"),
            &PolicyGate::new(),
            &ReadOnlyToolExecutor,
            &workspace,
            ToolCallInput {
                tool_id: "git_status".into(),
                arguments: serde_json::json!({}),
            },
            "step-tool-execution",
        )
        .expect("allowed read-only tool executes");
    assert!(output.result["executed"].as_bool().unwrap());
    let events = EventLog::open(directory.join("events.jsonl"))
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    assert_eq!(events[1].event_type, "policy_decision");
    assert_eq!(events[2].event_type, "tool_call_requested");
    assert_eq!(events[3].event_type, "tool_call_completed");
    assert_eq!(events[3].payload["tool_id"], "git_status");
}

#[test]
fn controller_persists_tool_trace_and_explicit_no_side_effect_record() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    let log = EventLog::open(directory.join("events.jsonl")).expect("event log opens");
    let mut goal = GoalContract::new(
        "goal-tool-audit",
        "project-tool-audit",
        "inspect repository",
        vec![".".into()],
        Vec::new(),
        vec!["git status".into()],
    );
    goal.allowed_tools = vec!["git_status".into()];
    let mut controller = ReadOnlyLoopController::start(
        log,
        goal,
        "loop-tool-audit",
        "task-run-tool-audit",
        LoopBudget::new(1, 1, 1, 1, 0, 1, 1, 1),
    )
    .expect("loop starts")
    .with_audit_stores(
        directory.join("traces.jsonl"),
        directory.join("side-effects.jsonl"),
    );
    let workspace = std::env::current_dir().expect("current directory exists");
    controller
        .execute_read_only_tool(
            &ToolRegistry::baseline().expect("baseline tools register"),
            &PolicyGate::new(),
            &ReadOnlyToolExecutor,
            &workspace,
            ToolCallInput {
                tool_id: "git_status".into(),
                arguments: serde_json::json!({}),
            },
            "step-tool-audit",
        )
        .expect("read-only tool executes");
    let traces = TraceStore::open(directory.join("traces.jsonl"))
        .read_all()
        .expect("trace reads");
    let side_effects = SideEffectLedger::open(directory.join("side-effects.jsonl"))
        .read_all()
        .expect("side effect ledger reads");
    assert_eq!(traces.len(), 1);
    assert_eq!(traces[0].step_id.as_deref(), Some("step-tool-audit"));
    assert_eq!(side_effects.len(), 1);
    assert_eq!(side_effects[0].class, "none");
    assert_eq!(side_effects[0].status, "completed");
}

#[test]
fn controller_redacts_raw_search_output_from_persisted_audit_records() {
    let directory = test_data_dir();
    let workspace = directory.join("workspace");
    fs::create_dir_all(&workspace).expect("workspace creates");
    let marker = "FAKE_SECRET_MARKER_FOR_AUDIT_TEST";
    fs::write(workspace.join("evidence.txt"), format!("{marker}\n"))
        .expect("fixture evidence writes");

    let mut goal = GoalContract::new(
        "goal-redaction",
        "project-redaction",
        "inspect repository",
        vec![".".into()],
        Vec::new(),
        vec!["search completed".into()],
    );
    goal.allowed_tools = vec!["rg_fixed".into()];
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(directory.join("events.jsonl")).expect("event log opens"),
        goal,
        "loop-redaction",
        "task-run-redaction",
        LoopBudget::new(1, 1, 1, 1, 0, 1, 1, 1),
    )
    .expect("loop starts")
    .with_audit_stores(
        directory.join("traces.jsonl"),
        directory.join("side-effects.jsonl"),
    );

    controller
        .execute_read_only_tool(
            &ToolRegistry::baseline().expect("baseline tools register"),
            &PolicyGate::new(),
            &ReadOnlyToolExecutor,
            &workspace,
            ToolCallInput {
                tool_id: "rg_fixed".into(),
                arguments: serde_json::json!({
                    "path": "evidence.txt",
                    "query": marker,
                }),
            },
            "step-redaction",
        )
        .expect("search tool executes");

    let events = EventLog::open(directory.join("events.jsonl"))
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    let traces = TraceStore::open(directory.join("traces.jsonl"))
        .read_all()
        .expect("traces read");
    let side_effects = SideEffectLedger::open(directory.join("side-effects.jsonl"))
        .read_all()
        .expect("side effects read");
    let persisted = format!("{events:?}{traces:?}{side_effects:?}");
    assert!(!persisted.contains(marker));
    let requested = events
        .iter()
        .find(|event| event.event_type == "tool_call_requested")
        .expect("requested event exists");
    let expected_call_id = format!(
        "loop-redaction:tool:{}:step-redaction:rg_fixed",
        requested.sequence_no.unwrap()
    );
    let completed = events
        .iter()
        .find(|event| event.event_type == "tool_call_completed")
        .expect("completed event exists");
    assert_eq!(completed.payload["tool_id"], "rg_fixed");
    assert_eq!(completed.payload["step_id"], "step-redaction");
    assert_eq!(completed.payload["tool_call_id"], expected_call_id);
    assert_eq!(completed.payload["recipe_ref"], "rg-fixed-search");
    assert_eq!(completed.payload["output_redacted"], true);
    assert!(completed.payload.get("stdout").is_none());
    assert!(completed.payload.get("query").is_none());
    assert_eq!(traces[0].summary, "tool call completed; output redacted");
    assert_eq!(
        side_effects[0].summary,
        "tool call completed; output redacted"
    );
}

#[test]
fn controller_records_tool_failure_after_policy_allows_request() {
    let directory = test_data_dir();
    fs::create_dir_all(&directory).expect("test directory creates");
    let log = EventLog::open(directory.join("events.jsonl")).expect("event log opens");
    let mut goal = GoalContract::new(
        "goal-tool-failure",
        "project-tool-failure",
        "inspect repository",
        vec![".".into()],
        Vec::new(),
        vec!["git status".into()],
    );
    goal.allowed_tools = vec!["git_status".into()];
    let budget = LoopBudget::new(1, 1, 1, 1, 0, 1, 1, 1);
    let mut controller = ReadOnlyLoopController::start(
        log,
        goal,
        "loop-tool-failure",
        "task-run-tool-failure",
        budget,
    )
    .expect("loop starts");
    assert!(controller
        .execute_read_only_tool(
            &ToolRegistry::baseline().expect("baseline tools register"),
            &PolicyGate::new(),
            &ReadOnlyToolExecutor,
            std::path::Path::new("/tmp/steerbox-no-such-workspace"),
            ToolCallInput {
                tool_id: "git_status".into(),
                arguments: serde_json::json!({}),
            },
            "step-tool-failure",
        )
        .is_err());
    let events = EventLog::open(directory.join("events.jsonl"))
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    assert_eq!(events[1].event_type, "policy_decision");
    assert_eq!(events[2].event_type, "tool_call_requested");
    assert_eq!(events[3].event_type, "tool_call_failed");
    assert_eq!(events[3].payload["failure_category"], "permission");
    assert_eq!(events[3].payload["recipe_ref"], "git-status-readonly");
    for event in [&events[2], &events[3]] {
        assert_eq!(event.task_id.as_deref(), Some("task-run-tool-failure"));
        assert!(event.step_id.is_none());
        assert_eq!(event.payload["step_id"], "step-tool-failure");
        assert_eq!(event.payload["recipe_ref"], "git-status-readonly");
    }
    let projected = controller
        .recipe_candidate_for_failure(&events[3].event_id)
        .expect("persisted lesson projects to pending review");
    assert_eq!(projected.lifecycle_state, "pending_review");
    assert_eq!(projected.source_event.event_id, events[3].event_id);
    let tool_call_id = events[3].payload["tool_call_id"]
        .as_str()
        .expect("tool call identity is a string");
    assert!(tool_call_id.starts_with("loop-tool-failure:tool:"));
    assert_eq!(
        events[3].payload["lesson_candidate"]["lifecycle_state"],
        "candidate"
    );
    let failure = &events[3];
    let source_event_ids = failure.payload["lesson_candidate"]["source_event_ids"]
        .as_array()
        .expect("lesson source event references exist");
    assert_eq!(source_event_ids.len(), 1);
    for reference in source_event_ids {
        let source_event_id = reference.as_str().expect("source event id is a string");
        assert!(
            events.iter().any(|event| event.event_id == source_event_id),
            "lesson references an event that was never persisted: {source_event_id}"
        );
        assert_eq!(source_event_id, failure.event_id);
    }
    assert!(!events[3].payload.to_string().contains("api_key"));
}

#[test]
fn markdown_plan_rejects_another_valid_version_at_the_same_path() {
    let directory = tempfile::tempdir().unwrap();
    let events = directory.path().join("events.jsonl");
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(&events).unwrap(),
        GoalContract::new(
            "goal",
            "project",
            "verify links",
            vec!["markdown_link_check".into()],
            vec![],
            vec!["links resolve".into()],
        ),
        "loop",
        "task",
        LoopBudget::new(2, 1, 0, 1, 0, 1, 1, 1),
    )
    .unwrap();
    controller
        .begin_markdown_plan(
            PlanRevision::initial("plan", "goal", 1),
            directory.path(),
            "README.md",
        )
        .unwrap();
    controller
        .advance_plan_execution(PlanExecutionStage::Executing)
        .unwrap();
    assert!(matches!(
        controller.advance_plan_execution(PlanExecutionStage::Verifying),
        Err(LoopControllerError::PlanVerificationRequired)
    ));
    controller
        .begin_markdown_verification("original content")
        .unwrap();
    fs::write(directory.path().join("README.md"), "modified content").unwrap();
    assert!(matches!(
        controller.verify_markdown_plan(&ToolRegistry::baseline().unwrap(), &PolicyGate::new()),
        Err(LoopControllerError::ToolExecution(
            steerbox::tool_executor::ToolExecutionError::VerificationContentMismatch
        ))
    ));
    assert_eq!(controller.budget().tool_calls_used, 1);
    assert!(controller.complete().is_err());
    let history = EventLog::open(&events).unwrap().read_all().unwrap();
    assert!(!history
        .iter()
        .any(|e| e.event_type == "plan_execution_completed"));
    let serialized = serde_json::to_string(&history).unwrap();
    assert!(!serialized.contains("original content"));
    assert!(!serialized.contains("modified content"));
}

#[test]
fn markdown_plan_cannot_succeed_on_missing_links_or_exhausted_budget() {
    for limit in [0, 1] {
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("README.md"), "[missing](absent.md)").unwrap();
        let mut controller = ReadOnlyLoopController::start(
            EventLog::open(directory.path().join("events.jsonl")).unwrap(),
            GoalContract::new(
                "goal",
                "project",
                "verify links",
                vec!["markdown_link_check".into()],
                Vec::new(),
                vec!["links resolve".into()],
            ),
            "loop",
            "task-run",
            LoopBudget::new(2, limit, 0, 1, 0, 1, 1, 1),
        )
        .unwrap();
        controller
            .begin_markdown_plan(
                PlanRevision::initial("links", "goal", 1),
                directory.path(),
                "README.md",
            )
            .unwrap();
        controller
            .advance_plan_execution(PlanExecutionStage::Executing)
            .unwrap();
        controller
            .begin_markdown_verification("[missing](absent.md)")
            .unwrap();
        let result =
            controller.verify_markdown_plan(&ToolRegistry::baseline().unwrap(), &PolicyGate::new());
        if limit == 0 {
            assert!(matches!(
                result,
                Err(LoopControllerError::BudgetExhausted(BudgetKind::ToolCalls))
            ));
            assert_eq!(
                controller.plan_execution().unwrap().stage,
                PlanExecutionStage::Verifying
            );
        } else {
            assert_eq!(result.unwrap().stage, PlanExecutionStage::Failed);
        }
        assert!(controller.complete().is_err());
        assert_eq!(controller.budget().tool_calls_used, limit);
    }
}

#[test]
fn host_goal_revision_replaces_plan_without_resetting_budget() {
    let directory = tempfile::tempdir().unwrap();
    let events = directory.path().join("events.jsonl");
    let saved = directory.path().join("saved.jsonl");
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(&events).unwrap(),
        GoalContract::new("goal", "project", "inspect docs", vec![], vec![], vec![]),
        "loop",
        "task",
        LoopBudget::new(2, 0, 0, 1, 1, 2, 2, 1),
    )
    .unwrap();
    assert!(controller
        .begin_plan_execution(PlanRevision::initial("plan", "goal", 2))
        .is_err());
    controller
        .begin_plan_execution(PlanRevision::initial("plan", "goal", 1))
        .unwrap();
    controller
        .advance_plan_execution(PlanExecutionStage::Executing)
        .unwrap();
    controller
        .run_observation("old-step", "prior work")
        .unwrap();
    let plan = controller.plan_execution().unwrap().clone();
    let budget = controller.budget().clone();
    assert!(controller
        .revise_plan_objective(1, 1, "inspect new heading")
        .is_err());

    fs::rename(&events, &saved).unwrap();
    fs::create_dir(&events).unwrap();
    assert!(matches!(
        controller.revise_plan_objective(1, plan.object_version, "inspect new heading"),
        Err(LoopControllerError::EventLog(_))
    ));
    assert_eq!(controller.plan_execution(), Some(&plan));
    assert_eq!(controller.budget(), &budget);
    fs::remove_dir(&events).unwrap();
    fs::rename(&saved, &events).unwrap();

    let revised = controller
        .revise_plan_objective(1, plan.object_version, "inspect new heading")
        .unwrap()
        .clone();
    assert_eq!(revised.stage, PlanExecutionStage::Planning);
    assert_eq!(revised.plan_revision.goal_revision, 2);
    assert_eq!(revised.plan_revision.parent_revision, Some(1));
    assert_eq!(controller.budget().steps_used, budget.steps_used);
    assert_eq!(controller.task_run().budget.goal_revisions_used, 1);
    assert!(matches!(
        controller.revise_plan_objective(2, revised.object_version, "inspect other heading"),
        Err(LoopControllerError::BudgetExhausted(
            BudgetKind::GoalRevisions
        ))
    ));
    assert!(controller.complete().is_err());
    for stage in [
        PlanExecutionStage::Executing,
        PlanExecutionStage::Verifying,
        PlanExecutionStage::Completed,
    ] {
        controller.advance_plan_execution(stage).unwrap();
    }
    let history = EventLog::open(&events).unwrap().read_all().unwrap();
    let replan: Vec<_> = history
        .iter()
        .filter(|e| e.event_type == "goal_revised_and_plan_replaced")
        .collect();
    assert_eq!(replan.len(), 1);
    assert_eq!(replan[0].payload["goal_revision"], 2);
    assert!(!replan[0]
        .payload
        .to_string()
        .contains("inspect new heading"));
    assert_eq!(
        history
            .iter()
            .filter(|e| e.event_type == "goal_revision_created")
            .count(),
        0
    );
    assert_eq!(
        history
            .iter()
            .filter(|e| e.event_type == "plan_invalidated")
            .count(),
        0
    );
}

#[test]
fn generic_plan_retains_host_managed_completion() {
    let directory = tempfile::tempdir().unwrap();
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(directory.path().join("events.jsonl")).unwrap(),
        GoalContract::new(
            "goal",
            "project",
            "inspect repository",
            Vec::new(),
            Vec::new(),
            vec!["completed".into()],
        ),
        "loop",
        "task-run",
        LoopBudget::new(2, 0, 0, 1, 0, 1, 1, 1),
    )
    .unwrap();
    controller
        .begin_plan_execution(PlanRevision::initial("generic", "goal", 1))
        .unwrap();
    for stage in [
        PlanExecutionStage::Executing,
        PlanExecutionStage::Verifying,
        PlanExecutionStage::Completed,
    ] {
        controller.advance_plan_execution(stage).unwrap();
    }
    assert_eq!(controller.complete().unwrap().status, LoopStatus::Completed);
    assert_eq!(controller.budget().tool_calls_used, 0);
}

#[test]
fn failed_plan_cannot_complete_or_be_replaced() {
    let directory = tempfile::tempdir().expect("test directory creates");
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(directory.path().join("events.jsonl")).expect("event log opens"),
        GoalContract::new(
            "goal",
            "project",
            "inspect repository",
            vec![".".into()],
            Vec::new(),
            vec!["completed".into()],
        ),
        "loop",
        "task-run",
        LoopBudget::new(2, 0, 0, 1, 0, 1, 1, 1),
    )
    .expect("loop starts");
    controller
        .begin_plan_execution(PlanRevision::initial("original", "goal", 1))
        .expect("plan starts");
    controller
        .advance_plan_execution(PlanExecutionStage::Executing)
        .expect("plan enters execution");
    let failed = controller
        .advance_plan_execution(PlanExecutionStage::Failed)
        .expect("plan enters failed stage")
        .clone();

    assert!(matches!(
        controller.complete(),
        Err(LoopControllerError::PlanNotCompleted(
            PlanExecutionStage::Failed
        ))
    ));
    assert_eq!(controller.plan_execution(), Some(&failed));
    assert!(matches!(
        controller.begin_plan_execution(PlanRevision::initial("replacement", "goal", 1)),
        Err(LoopControllerError::PlanExecutionAlreadyStarted)
    ));
    assert_eq!(controller.plan_execution(), Some(&failed));
}
