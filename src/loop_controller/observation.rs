use super::*;

impl ReadOnlyLoopController {
    /// A single local observation. Do not expose a partially instrumented
    /// controller to model, tool, or multi-attempt callers.
    pub fn run_recorded_observation(
        log: EventLog,
        goal: GoalContract,
        loop_id: String,
        run_id: String,
        step_id: String,
        observation: String,
        sink: impl ProgressSink + 'static,
    ) -> Result<(LoopStep, LoopRun, TaskRun), LoopControllerError> {
        if [&goal.project_id, &goal.goal_id, &loop_id, &run_id, &step_id]
            .iter()
            .any(|id| id.trim().is_empty())
            || loop_id == step_id
        {
            return Err(LoopControllerError::InvalidObservationIdentity);
        }
        let mut controller =
            Self::start_recorded_observation(log, goal, loop_id, run_id)?.begin_reporting(sink)?;
        let step = controller.run_observation(step_id, observation)?;
        let run = controller.complete()?;
        Ok((step, run, controller.task_run))
    }

    fn start_recorded_observation(
        mut log: EventLog,
        goal: GoalContract,
        loop_id: String,
        run_id: String,
    ) -> Result<Self, LoopControllerError> {
        let _writer = log.try_run_writer()?;
        if log.contains_run_identity(&loop_id, &run_id)? {
            return Err(LoopControllerError::RunIdentityConflict);
        }
        let budget = LoopBudget::new(1, 0, 0, 1, 0, 1, 1, 1);
        let mut task = TaskRun::new(&run_id, &run_id, budget)?;
        let initial = json!({"budget": task.budget});
        let attempt =
            task.start_attempt(format!("{loop_id}:attempt:1"), AttemptReason::Initial, None)?;
        let mut history = ObservationHistory::new(&mut log, &goal, &loop_id, &task);
        history.append("task_run_started", &task.started_at, initial)?;
        history.append(
            "attempt_started",
            &attempt.started_at,
            json!({"reason": attempt.reason}),
        )?;
        let mut controller = Self::start_with_task_run(log, goal, loop_id, task)?;
        controller.record_observation_lifecycle = true;
        Ok(controller)
    }

    pub(super) fn record_step_charge(&mut self) -> Result<(), LoopControllerError> {
        let task = &self.task_run;
        let timestamp = task
            .heartbeat_at
            .as_deref()
            .expect("just synchronized budget");
        ObservationHistory::new(
            &mut self.event_log,
            &self.goal,
            &self.loop_run.loop_run_id,
            task,
        )
        .append("task_run_step_consumed", timestamp, json!({}))
    }

    pub(super) fn record_observation_result(
        &mut self,
        failure_id: Option<String>,
    ) -> Result<(), LoopControllerError> {
        let task = &mut self.task_run;
        let attempt = task.attempts.last_mut().expect("single initial attempt");
        let kind = if let Some(id) = failure_id {
            attempt.evidence_refs = vec![id];
            "task_run_failed"
        } else {
            "task_run_succeeded"
        };
        task.verification_status
            .clone_from(&attempt.verification_status);
        task.artifact_refs.clone_from(&attempt.artifact_refs);
        task.evidence_refs.clone_from(&attempt.evidence_refs);
        let attempt = task.attempts.last().expect("single initial attempt");
        let mut history = ObservationHistory::new(
            &mut self.event_log,
            &self.goal,
            &self.loop_run.loop_run_id,
            task,
        );
        history.append(
            "attempt_finished",
            attempt.finished_at.as_deref().expect("finished attempt"),
            json!({
                "status": attempt.status,
                "verification_status": attempt.verification_status,
                "artifact_refs": attempt.artifact_refs,
                "evidence_refs": attempt.evidence_refs,
            }),
        )?;
        history.append(
            kind,
            task.finished_at.as_deref().expect("finished run"),
            json!({}),
        )
    }
}

struct ObservationHistory<'a> {
    log: &'a mut EventLog,
    goal: &'a GoalContract,
    loop_id: &'a str,
    task: &'a TaskRun,
}

impl<'a> ObservationHistory<'a> {
    fn new(
        log: &'a mut EventLog,
        goal: &'a GoalContract,
        loop_id: &'a str,
        task: &'a TaskRun,
    ) -> Self {
        Self {
            log,
            goal,
            loop_id,
            task,
        }
    }

    fn append(
        &mut self,
        kind: &str,
        at: &str,
        payload: serde_json::Value,
    ) -> Result<(), LoopControllerError> {
        let id = self
            .log
            .controller_id(self.loop_id, &format!("{}:{kind}", self.loop_id))?;
        let mut event = EventEnvelope::new(
            "task_run",
            id,
            kind,
            &self.task.task_run_id,
            self.loop_id,
            payload,
        )?;
        event.project_id = Some(self.goal.project_id.clone());
        event.goal_id = Some(self.goal.goal_id.clone());
        event.loop_run_id = Some(self.loop_id.into());
        event.task_id = Some(self.task.task_id.clone());
        event.task_run_id = Some(self.task.task_run_id.clone());
        if kind != "task_run_started" {
            event.attempt_id = self.task.current_attempt_id.clone();
        }
        event.occurred_at = at.into();
        self.log.append(event)?;
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::recovery_input::{RecoveryInputPaths, RecoveryVerdict};
    use crate::state_store::StateStore;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    fn start(path: &Path) -> ReadOnlyLoopController {
        fs::set_permissions(path.parent().unwrap(), fs::Permissions::from_mode(0o700)).unwrap();
        ReadOnlyLoopController::start_recorded_observation(
            EventLog::open(path).unwrap(),
            GoalContract::new("goal", "project", "inspect", vec![], vec![], vec![]),
            "loop".into(),
            "task".into(),
        )
        .unwrap()
    }

    fn check_snapshot(controller: &mut ReadOnlyLoopController, path: &Path) {
        let events = EventLog::open(path).unwrap().read_all().unwrap();
        let projected = StateStore::rebuild(&events).unwrap();
        assert_eq!(projected.task_run("task"), Some(controller.task_run()));
        let paths = RecoveryInputPaths::events_only(path);
        let input = controller.capture_recovery_input(&paths).unwrap();
        let report = input.assess(&paths);
        assert_eq!(report.verdict, RecoveryVerdict::InputsMatchOnly);
        assert!(!report.resume_authorized);
    }

    #[test]
    fn observation_snapshot_matches_at_each_boundary_and_replays_interrupted_prefixes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.jsonl");
        let mut c = start(&path);
        check_snapshot(&mut c, &path);
        c.run_observation("step", "summary").unwrap();
        check_snapshot(&mut c, &path);
        c.complete().unwrap();
        check_snapshot(&mut c, &path);
        let events = EventLog::open(&path).unwrap().read_all().unwrap();
        assert_eq!(events.len(), 9);
        for (index, version) in [1, 2, 2, 3, 3, 3, 3, 4, 5].into_iter().enumerate() {
            let state = StateStore::rebuild(&events[..=index]).unwrap();
            let task = state.task_run("task").unwrap();
            assert_eq!(task.object_version, version);
            assert_eq!(task.budget.steps_used, u32::from(index >= 3));
            assert_eq!(task.budget.attempts_used, u32::from(index >= 1));
            assert_eq!(task.status == TaskRunStatus::Succeeded, index == 8);
        }
    }

    struct RejectStep(Option<PathBuf>);

    impl ProgressSink for RejectStep {
        fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
            if event.subject != ProgressSubject::Step {
                return Ok(());
            }
            if let Some(path) = &self.0 {
                fs::rename(path, path.with_extension("saved"))?;
                fs::create_dir(path)?;
            }
            Err(std::io::Error::other("private progress detail"))
        }
    }

    #[test]
    fn failed_observation_replays_actual_failure_reference_and_budget() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.jsonl");
        let mut c = start(&path).with_progress_sink(RejectStep(None));
        assert!(matches!(
            c.run_observation("step", "summary"),
            Err(LoopControllerError::ProgressReport(_))
        ));
        check_snapshot(&mut c, &path);
        assert_eq!(c.task_run().status, TaskRunStatus::Failed);
        assert_eq!(c.task_run().evidence_refs, ["loop:failed"]);
        assert_eq!(c.task_run().budget.steps_used, 1);
    }

    #[test]
    fn step_reporting_and_close_failure_keep_both_errors_without_inventing_a_terminal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.jsonl");
        let mut c = start(&path).with_progress_sink(RejectStep(Some(path.clone())));
        let error = c.run_observation("step", "summary").unwrap_err();
        assert!(!error.to_string().contains("private progress detail"));
        let LoopControllerError::ObservationAndCloseFailed {
            original_error,
            close_error,
        } = error
        else {
            panic!("expected both errors");
        };
        assert!(matches!(
            *original_error,
            LoopControllerError::ProgressReport(_)
        ));
        assert!(matches!(*close_error, LoopControllerError::EventLog(_)));
        assert_eq!(c.status(), LoopStatus::Failed);
        let events = EventLog::open(path.with_extension("saved"))
            .unwrap()
            .read_all()
            .unwrap();
        assert_eq!(events.last().unwrap().event_type, "step_started");
        let state = StateStore::rebuild(&events).unwrap();
        assert_eq!(
            state.task_run("task").unwrap().status,
            TaskRunStatus::Running
        );
    }
}
