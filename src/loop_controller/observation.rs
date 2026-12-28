use super::*;

pub(super) enum ChildRun {
    Recovery,
    Fallback,
    DraftCorrection,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Recording {
    Active,
    RetryCheckpoint,
    StepCheckpoint { evidence_count: usize },
    // An append may have reached disk even when it returned an error.
    Interrupted,
}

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
        Self::start_observation(log, goal, loop_id, run_id, None, budget, None, None)
    }

    /// Provider runner has already locked and checked both history stores.
    pub(crate) fn start_provider_observation(
        log: EventLog,
        goal: GoalContract,
        loop_id: String,
        pack: &ResolvedPromptPack,
        limit: Option<u64>,
        budget: LoopBudget,
        sink: impl ProgressSink + 'static,
    ) -> Result<Self, LoopControllerError> {
        let task = pack.metadata().task_id.clone();
        Self::start_observation(
            log,
            goal,
            loop_id,
            task,
            Some((pack, limit)),
            budget,
            None,
            None,
        )?
        .begin_reporting(sink)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start_provider_observation_with_workspace(
        log: EventLog,
        goal: GoalContract,
        loop_id: String,
        pack: &ResolvedPromptPack,
        limit: Option<u64>,
        budget: LoopBudget,
        workspace_ref: Option<&str>,
        sink: impl ProgressSink + 'static,
    ) -> Result<Self, LoopControllerError> {
        let task = pack.metadata().task_id.clone();
        Self::start_observation(
            log,
            goal,
            loop_id,
            task,
            Some((pack, limit)),
            budget,
            None,
            workspace_ref,
        )?
        .begin_reporting(sink)
    }

    /// Start a tool-free feedback loop as the next child Attempt under an
    /// existing Running root TaskRun. The caller has validated the apply phase;
    /// this appends no task_run_started and no new TaskRun identity.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start_provider_feedback_observation(
        mut log: EventLog,
        goal: GoalContract,
        loop_id: String,
        apply_attempt_id: String,
        mut task: TaskRun,
        pack: &ResolvedPromptPack,
        cumulative_evidence: Vec<String>,
        claim: serde_json::Value,
        sink: impl ProgressSink + 'static,
    ) -> Result<Self, LoopControllerError> {
        if [&goal.project_id, &goal.goal_id, &loop_id, &apply_attempt_id]
            .iter()
            .any(|id| id.trim().is_empty())
            || task.status != TaskRunStatus::Running
            || task.current_attempt_id.as_deref() != Some(apply_attempt_id.as_str())
        {
            return Err(LoopControllerError::InvalidObservationIdentity);
        }
        let history = log.read_all()?;
        let child_no = u32::try_from(
            task.attempts
                .len()
                .checked_add(1)
                .ok_or(LoopControllerError::InvalidObservationIdentity)?,
        )
        .map_err(|_| LoopControllerError::InvalidObservationIdentity)?;
        let attempt_id = format!("{}:attempt:{child_no}", task.task_run_id);
        let attempt_started_id = format!(
            "{}:source-feedback:{child_no}:attempt_started",
            task.task_run_id
        );
        let loop_started_id = format!("{loop_id}:started");
        if history.iter().any(|event| {
            event.event_id == attempt_started_id
                || event.event_id == loop_started_id
                || event.attempt_id.as_deref() == Some(attempt_id.as_str())
                || event.loop_run_id.as_deref() == Some(loop_id.as_str())
        }) {
            return Err(LoopControllerError::RunIdentityConflict);
        }
        task.start_attempt(
            attempt_id.clone(),
            AttemptReason::Resume,
            Some(apply_attempt_id),
        )?;
        let attempt = task.attempts.last_mut().expect("current attempt");
        attempt.route_decision_id = Some(pack.metadata().route_decision_id.clone());
        attempt.resolved_prompt_pack_id = Some(pack.metadata().prompt_pack_id.clone());
        attempt.evidence_refs = cumulative_evidence;
        let mut attempt_event = EventEnvelope::new(
            "task_run",
            attempt_started_id,
            "attempt_started",
            &task.task_run_id,
            &loop_id,
            json!({
                "reason":"resume",
                "parent_attempt_id":attempt.parent_attempt_id,
                "route_decision_id":attempt.route_decision_id,
                "resolved_prompt_pack_id":attempt.resolved_prompt_pack_id,
            }),
        )?;
        attempt_event.project_id = Some(goal.project_id.clone());
        attempt_event.goal_id = Some(goal.goal_id.clone());
        attempt_event.task_id = Some(task.task_id.clone());
        attempt_event.task_run_id = Some(task.task_run_id.clone());
        attempt_event.attempt_id = Some(attempt_id.clone());
        attempt_event.loop_run_id = Some(loop_id.clone());
        let mut loop_event = EventEnvelope::new(
            "loop_run",
            loop_started_id,
            "loop_started",
            &loop_id,
            &loop_id,
            json!({"status":"running","source_feedback":claim}),
        )?;
        loop_event.project_id = Some(goal.project_id.clone());
        loop_event.goal_id = Some(goal.goal_id.clone());
        loop_event.task_run_id = Some(task.task_run_id.clone());
        loop_event.attempt_id = Some(attempt_id);
        loop_event.loop_run_id = Some(loop_id.clone());
        let next = history.len() as u64 + 1;
        attempt_event.sequence_no = Some(next);
        loop_event.sequence_no = Some(next + 1);
        crate::state_store::StateStore::replay(history.iter().chain([&attempt_event, &loop_event]))
            .map_err(|_| LoopControllerError::RunIdentityConflict)?;
        log.append(attempt_event)?;
        log.append(loop_event)?;
        let active = LoopRun::new(loop_id, goal.goal_id.clone(), task.task_run_id.clone());
        let mut controller = Self::from_started_loop(log, goal, active, task);
        controller.observation = Some(Recording::Active);
        controller.repair_observation = false;
        controller.begin_reporting(sink)
    }

    /// Start a continued source-proposal loop as the next child Attempt under
    /// an existing Running root. The caller has validated the held feedback
    /// phase; this appends no task_run_started and no second TaskRun.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start_provider_source_continuation_observation(
        mut log: EventLog,
        goal: GoalContract,
        loop_id: String,
        parent_attempt_id: String,
        mut task: TaskRun,
        pack: &ResolvedPromptPack,
        cumulative_evidence: Vec<String>,
        claim: serde_json::Value,
        sink: impl ProgressSink + 'static,
    ) -> Result<Self, LoopControllerError> {
        if [
            &goal.project_id,
            &goal.goal_id,
            &loop_id,
            &parent_attempt_id,
        ]
        .iter()
        .any(|id| id.trim().is_empty())
            || task.status != TaskRunStatus::Running
            || task.current_attempt_id.as_deref() != Some(parent_attempt_id.as_str())
        {
            return Err(LoopControllerError::InvalidObservationIdentity);
        }
        let history = log.read_all()?;
        let child_no = u32::try_from(
            task.attempts
                .len()
                .checked_add(1)
                .ok_or(LoopControllerError::InvalidObservationIdentity)?,
        )
        .map_err(|_| LoopControllerError::InvalidObservationIdentity)?;
        let attempt_id = format!("{}:attempt:{child_no}", task.task_run_id);
        let attempt_started_id = format!(
            "{}:source-proposal:{child_no}:attempt_started",
            task.task_run_id
        );
        let loop_started_id = format!("{loop_id}:started");
        if history.iter().any(|event| {
            event.event_id == attempt_started_id
                || event.event_id == loop_started_id
                || event.attempt_id.as_deref() == Some(attempt_id.as_str())
                || event.loop_run_id.as_deref() == Some(loop_id.as_str())
        }) {
            return Err(LoopControllerError::RunIdentityConflict);
        }
        task.start_attempt(
            attempt_id.clone(),
            AttemptReason::Resume,
            Some(parent_attempt_id),
        )?;
        let attempt = task.attempts.last_mut().expect("current attempt");
        attempt.route_decision_id = Some(pack.metadata().route_decision_id.clone());
        attempt.resolved_prompt_pack_id = Some(pack.metadata().prompt_pack_id.clone());
        attempt.evidence_refs = cumulative_evidence;
        let mut attempt_event = EventEnvelope::new(
            "task_run",
            attempt_started_id,
            "attempt_started",
            &task.task_run_id,
            &loop_id,
            json!({
                "reason":"resume",
                "parent_attempt_id":attempt.parent_attempt_id,
                "route_decision_id":attempt.route_decision_id,
                "resolved_prompt_pack_id":attempt.resolved_prompt_pack_id,
            }),
        )?;
        attempt_event.project_id = Some(goal.project_id.clone());
        attempt_event.goal_id = Some(goal.goal_id.clone());
        attempt_event.task_id = Some(task.task_id.clone());
        attempt_event.task_run_id = Some(task.task_run_id.clone());
        attempt_event.attempt_id = Some(attempt_id.clone());
        attempt_event.loop_run_id = Some(loop_id.clone());
        let mut loop_event = EventEnvelope::new(
            "loop_run",
            loop_started_id,
            "loop_started",
            &loop_id,
            &loop_id,
            json!({"status":"running","source_proposal":claim}),
        )?;
        loop_event.project_id = Some(goal.project_id.clone());
        loop_event.goal_id = Some(goal.goal_id.clone());
        loop_event.task_run_id = Some(task.task_run_id.clone());
        loop_event.attempt_id = Some(attempt_id);
        loop_event.loop_run_id = Some(loop_id.clone());
        let next = history.len() as u64 + 1;
        attempt_event.sequence_no = Some(next);
        loop_event.sequence_no = Some(next + 1);
        crate::state_store::StateStore::replay(history.iter().chain([&attempt_event, &loop_event]))
            .map_err(|_| LoopControllerError::RunIdentityConflict)?;
        log.append(attempt_event)?;
        log.append(loop_event)?;
        let active = LoopRun::new(loop_id, goal.goal_id.clone(), task.task_run_id.clone());
        let mut controller = Self::from_started_loop(log, goal, active, task);
        controller.observation = Some(Recording::Active);
        controller.repair_observation = false;
        controller.begin_reporting(sink)
    }

    pub(crate) fn start_repair_observation(
        log: EventLog,
        goal: GoalContract,
        loop_id: String,
        pack: &ResolvedPromptPack,
        repair: &RepairBudget,
        budget: LoopBudget,
        sink: impl ProgressSink + 'static,
    ) -> Result<Self, LoopControllerError> {
        Self::start_observation(
            log,
            goal,
            loop_id,
            pack.metadata().task_id.clone(),
            Some((pack, None)),
            budget,
            Some(repair),
            None,
        )?
        .begin_reporting(sink)
    }

    #[allow(clippy::too_many_arguments)]
    fn start_observation(
        mut log: EventLog,
        goal: GoalContract,
        loop_id: String,
        run_id: String,
        provider: Option<(&ResolvedPromptPack, Option<u64>)>,
        budget: LoopBudget,
        repair: Option<&RepairBudget>,
        workspace_ref: Option<&str>,
    ) -> Result<Self, LoopControllerError> {
        let mut task = TaskRun::new(&run_id, &run_id, budget)?;
        let mut initial = json!({"budget": task.budget});
        if let Some(workspace_ref) = workspace_ref {
            task.workspace_ref = Some(workspace_ref.to_owned());
            initial["workspace_ref"] = json!(workspace_ref);
        }
        task.start_attempt(format!("{loop_id}:attempt:1"), AttemptReason::Initial, None)?;
        let attempt = &mut task.attempts[0];
        let mut started = json!({"reason": attempt.reason});
        if let Some((pack, limit)) = provider {
            if let Some(repair) = repair {
                let [usage] = repair.tokens.records() else {
                    return Err(ReportedTokenBudgetError::InvalidState.into());
                };
                if usage.model_call_id() != format!("call-{}-step-1", repair.parent_loop) {
                    return Err(ReportedTokenBudgetError::InvalidState.into());
                }
                repair
                    .tokens
                    .check_send(&format!("call-{loop_id}-step-1"))?;
                initial["reported_token_limit"] = json!(repair.tokens.limit());
                initial["repair"] = json!({
                    "parent_loop_run_id": repair.parent_loop,
                    "parent_task_run_id": repair.parent_task,
                    "usage": usage,
                });
                task.reported_token_budget = Some(repair.tokens.clone());
            } else if let Some(limit) = limit {
                initial["reported_token_limit"] = json!(limit);
                task.reported_token_budget = Some(ReportedTokenBudget::new(limit));
            }
            attempt.route_decision_id = Some(pack.metadata().route_decision_id.clone());
            attempt.resolved_prompt_pack_id = Some(pack.metadata().prompt_pack_id.clone());
            started["route_decision_id"] = json!(attempt.route_decision_id);
            started["resolved_prompt_pack_id"] = json!(attempt.resolved_prompt_pack_id);
        }
        let mut history = ObservationHistory::new(&mut log, &goal, &loop_id, &task);
        history.append("task_run_started", &task.started_at, initial)?;
        history.append("attempt_started", &task.attempts[0].started_at, started)?;
        let mut controller = Self::start_with_task_run(log, goal, loop_id, task)?;
        controller.observation = Some(Recording::Active);
        controller.repair_observation = repair.is_some();
        Ok(controller)
    }

    pub(super) fn record_step_charge(
        &mut self,
        call: Option<&str>,
    ) -> Result<(), LoopControllerError> {
        let task = &self.task_run;
        let timestamp = task
            .heartbeat_at
            .as_deref()
            .expect("just synchronized budget");
        let mut history = ObservationHistory::new(
            &mut self.event_log,
            &self.goal,
            &self.loop_run.loop_run_id,
            task,
        );
        let charge = match call {
            Some(id) => history.append(
                "task_run_model_step_consumed",
                timestamp,
                json!({"model_call_id": id}),
            ),
            None => history.append("task_run_step_consumed", timestamp, json!({})),
        };
        if let Some(id) = call {
            self.observation = Some(if charge.is_ok() {
                // A repair ledger already contains its parent's usage before this call.
                self.pending_usage = task
                    .reported_token_budget()
                    .map(|tokens| (tokens.records().len(), id.to_owned()));
                Recording::Active
            } else {
                Recording::Interrupted
            });
        }
        charge
    }

    pub(super) fn record_tool_charge(
        &mut self,
        step_id: &str,
        tool_id: &str,
    ) -> Result<(), LoopControllerError> {
        self.record_budget_charge(
            "task_run_tool_call_consumed",
            json!({"step_id": step_id, "tool_id": tool_id}),
        )
    }

    pub(super) fn record_budget_charge(
        &mut self,
        kind: &str,
        payload: serde_json::Value,
    ) -> Result<(), LoopControllerError> {
        self.observation = Some(Recording::Interrupted);
        let task = &self.task_run;
        ObservationHistory::new(
            &mut self.event_log,
            &self.goal,
            &self.loop_run.loop_run_id,
            task,
        )
        .append(
            kind,
            task.heartbeat_at
                .as_deref()
                .expect("just synchronized budget"),
            payload,
        )?;
        self.observation = Some(Recording::Active);
        Ok(())
    }

    // Each charge has at most one usage record. An interrupted send may have
    // none; never substitute the previous call's usage for it.
    fn record_observation_accounting(&mut self) -> Result<(), LoopControllerError> {
        let Some(budget) = self.task_run.reported_token_budget() else {
            return Ok(());
        };
        let audit_failed = budget.blocked() == Some(ReportedTokenBudgetError::AuditFailure);
        let now = chrono::Utc::now().to_rfc3339();
        if let Some((index, call)) = self.pending_usage.take() {
            if let Some(usage) = budget.records().get(index) {
                if usage.model_call_id() != call {
                    return Err(ReportedTokenBudgetError::InvalidState.into());
                }
                self.append_accounting("task_run_model_settled", &now, json!(usage))?;
            }
        }
        if audit_failed {
            self.append_accounting("task_run_audit_blocked", &now, json!({}))?;
        }
        Ok(())
    }

    fn append_accounting(
        &mut self,
        kind: &str,
        at: &str,
        payload: serde_json::Value,
    ) -> Result<(), LoopControllerError> {
        ObservationHistory::new(
            &mut self.event_log,
            &self.goal,
            &self.loop_run.loop_run_id,
            &self.task_run,
        )
        .append(kind, at, payload)?;
        self.task_run.object_version += 1;
        Ok(())
    }

    pub(crate) fn record_open_observation(&mut self) -> Result<(), LoopControllerError> {
        if self.task_run.status == TaskRunStatus::Cancelled {
            return self.record_observation_result(None);
        }
        self.record_observation_accounting()?;
        let refs = &self
            .task_run
            .attempts
            .last()
            .expect("active attempt")
            .evidence_refs;
        // A pause between calls may add stop evidence without a new charge.
        let changed = match self.observation {
            Some(Recording::StepCheckpoint { evidence_count }) => refs.len() > evidence_count,
            Some(Recording::RetryCheckpoint) => false,
            _ => !refs.is_empty(),
        };
        if changed {
            ObservationHistory::new(
                &mut self.event_log,
                &self.goal,
                &self.loop_run.loop_run_id,
                &self.task_run,
            )
            .append(
                "task_run_evidence",
                &chrono::Utc::now().to_rfc3339(),
                json!({"evidence_refs": refs}),
            )?;
            self.task_run.object_version += 1;
        }
        Ok(())
    }

    /// Commit the attempt evidence boundary immediately after a formal goal
    /// revision fact. The caller has already appended the internal and formal
    /// events; this method only advances the existing observation boundary.
    pub(super) fn record_revision_evidence(&mut self) -> Result<(), LoopControllerError> {
        let refs = self
            .task_run
            .attempts
            .last()
            .expect("active attempt")
            .evidence_refs
            .clone();
        let count = refs.len();
        if !refs.is_empty() {
            // This is the existing refs-count task_run_evidence identity form;
            // using it here avoids consuming the generic boundary ID before a
            // later observation step with tool or model usage.
            let local = format!(
                "{}:refs:{count}:task_run_evidence",
                self.loop_run.loop_run_id
            );
            ObservationHistory::new(
                &mut self.event_log,
                &self.goal,
                &self.loop_run.loop_run_id,
                &self.task_run,
            )
            .append_local(
                &local,
                "task_run_evidence",
                &chrono::Utc::now().to_rfc3339(),
                json!({"evidence_refs": refs}),
            )?;
            self.task_run.object_version += 1;
        }
        self.observation = Some(Recording::StepCheckpoint {
            evidence_count: count,
        });
        Ok(())
    }

    pub(crate) fn observation_interrupted(&self) -> bool {
        self.observation == Some(Recording::Interrupted)
    }

    pub(super) fn checkpoint_observation_step(&mut self) -> Result<(), LoopControllerError> {
        self.observation = Some(Recording::Interrupted);
        self.record_open_observation()?;
        let attempt = self.task_run.attempts.last().expect("active attempt");
        self.observation = Some(Recording::StepCheckpoint {
            evidence_count: attempt.evidence_refs.len(),
        });
        Ok(())
    }

    pub(crate) fn checkpoint_observation_retry(&mut self) -> Result<(), LoopControllerError> {
        self.observation = Some(Recording::Interrupted);
        self.record_open_observation()?;
        self.observation = Some(Recording::RetryCheckpoint);
        self.prepare_action()
    }

    pub(super) fn start_observation_child(
        &mut self,
        parent: &str,
        kind: ChildRun,
        pack: &ResolvedPromptPack,
        route: &RouteDecision,
    ) -> Result<crate::domain::Attempt, LoopControllerError> {
        if self.observation != Some(Recording::RetryCheckpoint) {
            return Err(LoopControllerError::InvalidObservationIdentity);
        }
        let (reason, suffix, verification) = match kind {
            ChildRun::Recovery => (
                AttemptReason::Retry,
                "recovery:1".to_owned(),
                "provider_recovery",
            ),
            ChildRun::Fallback => (
                AttemptReason::Fallback,
                format!("fallback:{}", self.task_run.attempts.len()),
                "model_retryable_failure",
            ),
            ChildRun::DraftCorrection => (
                AttemptReason::Retry,
                format!("retry:{}", self.task_run.attempts.len()),
                "markdown_draft_rejected",
            ),
        };
        self.observation = Some(Recording::Interrupted);
        let task = &mut self.task_run;
        let loop_id = &self.loop_run.loop_run_id;
        let evidence = task
            .attempt(parent)
            .ok_or_else(|| AttemptLineageError::AttemptNotFound(parent.into()))?
            .evidence_refs
            .clone();
        task.finish_attempt(
            parent,
            AttemptStatus::Failed,
            verification,
            Vec::new(),
            evidence,
        )?;
        ObservationHistory::new(&mut self.event_log, &self.goal, loop_id, task).finish_attempt()?;

        task.start_attempt(
            format!("{loop_id}:attempt:{suffix}"),
            reason,
            Some(parent.into()),
        )?;
        let child = task.attempts.last_mut().expect("new attempt");
        child.route_decision_id = Some(route.route_decision_id.clone());
        child.resolved_prompt_pack_id = Some(pack.metadata().prompt_pack_id.clone());
        let child = child.clone();
        ObservationHistory::new(&mut self.event_log, &self.goal, loop_id, task).append(
            "attempt_started",
            &child.started_at,
            json!({
                "reason": child.reason, "parent_attempt_id": parent,
                "route_decision_id": child.route_decision_id,
                "resolved_prompt_pack_id": child.resolved_prompt_pack_id,
            }),
        )?;
        self.budget = task.budget.clone();
        // Until the child is charged, the last usage belongs to the parent.
        self.observation = Some(Recording::StepCheckpoint { evidence_count: 0 });
        Ok(child)
    }

    pub(super) fn record_observation_hold(&mut self) -> Result<(), LoopControllerError> {
        self.record_observation_accounting()?;
        let task = &mut self.task_run;
        let mut history = ObservationHistory::new(
            &mut self.event_log,
            &self.goal,
            &self.loop_run.loop_run_id,
            task,
        );
        // The attempt is already terminal; no TaskRun terminal event is written.
        history.finish_attempt()
    }

    pub(super) fn record_observation_result(
        &mut self,
        failure_id: Option<String>,
    ) -> Result<(), LoopControllerError> {
        self.record_observation_accounting()?;
        let task = &mut self.task_run;
        let attempt = task.attempts.last_mut().expect("current attempt");
        let kind = if let Some(id) = failure_id {
            // The explicit fail() path may have staged the local failure ID.
            if attempt.evidence_refs.last()
                == Some(&format!("{}:failed", self.loop_run.loop_run_id))
            {
                attempt.evidence_refs.pop();
            }
            attempt.evidence_refs.push(id);
            "task_run_failed"
        } else if task.status == TaskRunStatus::Cancelled {
            "task_run_cancelled"
        } else {
            "task_run_succeeded"
        };
        task.verification_status
            .clone_from(&attempt.verification_status);
        task.artifact_refs.clone_from(&attempt.artifact_refs);
        task.evidence_refs.clone_from(&attempt.evidence_refs);
        let mut history = ObservationHistory::new(
            &mut self.event_log,
            &self.goal,
            &self.loop_run.loop_run_id,
            task,
        );
        history.finish_attempt()?;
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

    fn finish_attempt(&mut self) -> Result<(), LoopControllerError> {
        let attempt = self.task.attempts.last().expect("current attempt");
        self.append(
            "attempt_finished",
            attempt.finished_at.as_deref().expect("finished attempt"),
            json!({
                "status": attempt.status,
                "verification_status": attempt.verification_status,
                "artifact_refs": attempt.artifact_refs,
                "evidence_refs": attempt.evidence_refs,
            }),
        )
    }

    fn append(
        &mut self,
        kind: &str,
        at: &str,
        payload: serde_json::Value,
    ) -> Result<(), LoopControllerError> {
        let local = match self.task.attempts.len() {
            1 if kind == "task_run_evidence"
                && (self.task.budget.tool_calls_used > 0
                    || self.task.budget.model_calls_used > 1) =>
            {
                let count = self.task.attempts[0].evidence_refs.len();
                format!("{}:refs:{count}:{kind}", self.loop_id)
            }
            _ if kind == "task_run_tool_call_consumed" => {
                format!(
                    "{}:tool:{}:{kind}",
                    self.loop_id, self.task.budget.tool_calls_used
                )
            }
            1 if self.task.budget.model_calls_used > 1
                && matches!(
                    kind,
                    "task_run_model_step_consumed"
                        | "task_run_model_settled"
                        | "task_run_verification_failure_consumed"
                ) =>
            {
                format!(
                    "{}:call:{}:{kind}",
                    self.loop_id, self.task.budget.model_calls_used
                )
            }
            1 => format!("{}:{kind}", self.loop_id),
            n if self.task.budget.model_calls_used > 1
                && matches!(
                    kind,
                    "task_run_model_step_consumed"
                        | "task_run_model_settled"
                        | "task_run_verification_failure_consumed"
                ) =>
            {
                let base = format!("{}:attempt:{n}:{kind}", self.loop_id);
                if self.log.controller_id(self.loop_id, &base).is_err() {
                    format!(
                        "{}:attempt:{n}:call:{}:{kind}",
                        self.loop_id, self.task.budget.model_calls_used
                    )
                } else {
                    base
                }
            }
            n => format!("{}:attempt:{n}:{kind}", self.loop_id),
        };
        self.append_local(&local, kind, at, payload)
    }

    fn append_local(
        &mut self,
        local: &str,
        kind: &str,
        at: &str,
        payload: serde_json::Value,
    ) -> Result<(), LoopControllerError> {
        let id = self.log.controller_id(self.loop_id, local)?;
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

    fn start_with_goal_revisions(path: &Path, max_goal_revisions: u32) -> ReadOnlyLoopController {
        fs::set_permissions(path.parent().unwrap(), fs::Permissions::from_mode(0o700)).unwrap();
        ReadOnlyLoopController::start_observation(
            EventLog::open(path).unwrap(),
            GoalContract::new("goal", "project", "inspect", vec![], vec![], vec![]),
            "loop".into(),
            "task".into(),
            None,
            LoopBudget::new(1, 0, 0, 1, max_goal_revisions, 1, 1, 1),
            None,
            None,
        )
        .unwrap()
    }

    #[test]
    fn observation_revision_emits_formal_goal_revision_created_event_and_replays() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.jsonl");
        let mut c = start_with_goal_revisions(&path, 1);
        c.begin_plan_execution(PlanRevision::initial("plan", "goal", 1))
            .unwrap();
        c.advance_plan_execution(PlanExecutionStage::Executing)
            .unwrap();
        let before = c.task_run().clone();
        let revised = c.revise_plan_objective(1, 2, "inspect revised").unwrap();
        assert_eq!(revised.plan_revision.revision, 2);
        assert_eq!(revised.plan_revision.parent_revision, Some(1));
        assert_eq!(revised.plan_revision.goal_revision, 2);
        assert_eq!(revised.object_version, 3);
        let events = EventLog::open(&path).unwrap().read_all().unwrap();
        let formal = events
            .iter()
            .filter(|event| event.event_type == "goal_revision_created")
            .collect::<Vec<_>>();
        assert_eq!(formal.len(), 1);
        let created = formal[0];
        let internal = events
            .iter()
            .find(|event| event.event_type == "goal_revised_and_plan_replaced")
            .unwrap();
        let invalidated = events
            .iter()
            .filter(|event| event.event_type == "plan_invalidated")
            .collect::<Vec<_>>();
        assert_eq!(invalidated.len(), 1);
        let invalidated = invalidated[0];
        assert_eq!(created.aggregate_type, "task_run");
        assert_eq!(created.aggregate_id, "task");
        assert_eq!(created.project_id.as_deref(), Some("project"));
        assert_eq!(created.goal_id.as_deref(), Some("goal"));
        assert_eq!(created.task_id.as_deref(), Some("task"));
        assert_eq!(created.task_run_id.as_deref(), Some("task"));
        assert_eq!(created.attempt_id.as_deref(), Some("loop:attempt:1"));
        assert_eq!(created.loop_run_id.as_deref(), Some("loop"));
        assert_eq!(created.correlation_id, "loop");
        assert_eq!(created.event_id, "loop:goal_revision_created:2");
        assert_ne!(created.event_id, internal.event_id);
        assert_eq!(
            created.causation_id.as_deref(),
            Some(internal.event_id.as_str())
        );
        assert_eq!(created.redaction_class, "metadata_only");
        assert_eq!(
            created.payload,
            json!({
                "schema_version": 1,
                "goal_revision": 2,
                "parent_goal_revision": 1,
                "goal_object_version": 2,
                "plan_id": "plan",
                "plan_revision": 2,
                "parent_plan_revision": 1,
                "plan_object_version": 3,
            })
        );
        assert_eq!(invalidated.aggregate_type, "task_run");
        assert_eq!(invalidated.aggregate_id, "task");
        assert_eq!(invalidated.project_id.as_deref(), Some("project"));
        assert_eq!(invalidated.goal_id.as_deref(), Some("goal"));
        assert_eq!(invalidated.task_id.as_deref(), Some("task"));
        assert_eq!(invalidated.task_run_id.as_deref(), Some("task"));
        assert_eq!(invalidated.attempt_id.as_deref(), Some("loop:attempt:1"));
        assert_eq!(invalidated.loop_run_id.as_deref(), Some("loop"));
        assert_eq!(invalidated.correlation_id, "loop");
        assert_eq!(invalidated.event_id, "loop:plan_invalidated:2");
        assert_eq!(
            invalidated.causation_id.as_deref(),
            Some(internal.event_id.as_str())
        );
        assert_eq!(invalidated.occurred_at, created.occurred_at);
        assert_eq!(invalidated.redaction_class, "metadata_only");
        assert_eq!(
            invalidated.payload,
            json!({
                "schema_version": 1,
                "invalidated_goal_revision": 1,
                "plan_id": "plan",
                "invalidated_plan_revision": 1,
                "replacement_goal_revision": 2,
                "replacement_plan_revision": 2,
            })
        );
        let run = c.task_run();
        assert_eq!(run.budget.goal_revisions_used, 1);
        assert_eq!(
            run.heartbeat_at.as_deref(),
            Some(created.occurred_at.as_str())
        );
        assert_eq!(run.object_version, before.object_version + 3);
        let evidence = events
            .iter()
            .filter(|event| event.event_type == "task_run_evidence")
            .collect::<Vec<_>>();
        assert_eq!(evidence.len(), 1);
        assert!(internal.sequence_no < created.sequence_no);
        assert!(created.sequence_no < invalidated.sequence_no);
        assert!(invalidated.sequence_no < evidence[0].sequence_no);
        assert_eq!(evidence[0].event_id, "loop:refs:3:task_run_evidence");
        assert_eq!(
            evidence[0].payload["evidence_refs"],
            json!(run.attempts[0].evidence_refs)
        );
        assert!(run.attempts[0]
            .evidence_refs
            .iter()
            .any(|reference| reference == &internal.event_id));
        let state = StateStore::rebuild(&events).unwrap();
        let replayed = state.task_run("task").unwrap();
        assert_eq!(replayed.budget.goal_revisions_used, 1);
        assert_eq!(
            replayed.heartbeat_at.as_deref(),
            Some(created.occurred_at.as_str())
        );
        assert_eq!(replayed.object_version, run.object_version);
        assert_eq!(
            replayed.attempts[0].evidence_refs,
            run.attempts[0].evidence_refs
        );
        // The revision commit now includes the task_run_evidence boundary;
        // a further observation boundary must not duplicate it.
        let event_count = events.len();
        check_snapshot(&mut c, &path);
        c.record_open_observation().unwrap();
        let after = EventLog::open(&path).unwrap().read_all().unwrap();
        assert_eq!(after.len(), event_count);
        check_snapshot(&mut c, &path);
    }

    #[test]
    fn observation_revision_formal_append_failure_keeps_state_and_blocks_budget() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.jsonl");
        let mut c = start_with_goal_revisions(&path, 1);
        c.task_run.reported_token_budget =
            Some(crate::reported_token_budget::ReportedTokenBudget::new(1000));
        c.begin_plan_execution(PlanRevision::initial("plan", "goal", 1))
            .unwrap();
        c.advance_plan_execution(PlanExecutionStage::Executing)
            .unwrap();
        let mut log = EventLog::open(&path).unwrap();
        let mut placeholder = EventEnvelope::new(
            "loop_run",
            "loop:goal_revision_created:2",
            "placeholder",
            "loop",
            "loop",
            json!({}),
        )
        .unwrap();
        placeholder.loop_run_id = Some("loop".into());
        log.append(placeholder).unwrap();
        drop(log);
        let goal = c.goal.clone();
        let goal_revision = c.goal_revision.clone();
        let plan = c.plan_execution.clone();
        let controller_budget = c.budget.clone();
        let task_budget = c.task_run.budget.clone();
        let heartbeat = c.task_run.heartbeat_at.clone();
        let object_version = c.task_run.object_version;
        assert!(matches!(
            c.revise_plan_objective(1, 2, "inspect revised"),
            Err(LoopControllerError::EventLog(_))
        ));
        assert_eq!(c.goal, goal);
        assert_eq!(c.goal_revision, goal_revision);
        assert_eq!(c.plan_execution, plan);
        assert_eq!(c.budget, controller_budget);
        assert_eq!(c.task_run.budget, task_budget);
        assert_eq!(c.task_run.heartbeat_at, heartbeat);
        assert_eq!(c.task_run.object_version, object_version);
        assert!(c
            .task_run
            .reported_token_budget()
            .unwrap()
            .blocked()
            .is_some());
        let events = EventLog::open(&path).unwrap().read_all().unwrap();
        let internal = events
            .iter()
            .filter(|event| event.event_type == "goal_revised_and_plan_replaced")
            .collect::<Vec<_>>();
        assert_eq!(internal.len(), 1);
        assert!(c
            .task_run()
            .attempts
            .first()
            .unwrap()
            .evidence_refs
            .contains(&internal[0].event_id));
        assert_eq!(
            events
                .iter()
                .filter(|event| event.event_type == "goal_revision_created")
                .count(),
            0
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| event.event_type == "plan_invalidated")
                .count(),
            0
        );
        let paths = RecoveryInputPaths::events_only(&path);
        let input = c.capture_recovery_input(&paths).unwrap();
        let report = input.assess(&paths);
        assert_eq!(report.verdict, RecoveryVerdict::InconsistentState);
        assert!(!report.resume_authorized);
    }

    #[test]
    fn observation_revision_plan_invalidated_append_failure_keeps_state_and_blocks_budget() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.jsonl");
        let mut c = start_with_goal_revisions(&path, 1);
        c.task_run.reported_token_budget =
            Some(crate::reported_token_budget::ReportedTokenBudget::new(1000));
        c.begin_plan_execution(PlanRevision::initial("plan", "goal", 1))
            .unwrap();
        c.advance_plan_execution(PlanExecutionStage::Executing)
            .unwrap();
        let mut log = EventLog::open(&path).unwrap();
        let mut placeholder = EventEnvelope::new(
            "loop_run",
            "loop:plan_invalidated:2",
            "placeholder",
            "loop",
            "loop",
            json!({}),
        )
        .unwrap();
        placeholder.loop_run_id = Some("loop".into());
        log.append(placeholder).unwrap();
        drop(log);
        let goal = c.goal.clone();
        let goal_revision = c.goal_revision.clone();
        let plan = c.plan_execution.clone();
        let controller_budget = c.budget.clone();
        let task_budget = c.task_run.budget.clone();
        let heartbeat = c.task_run.heartbeat_at.clone();
        let object_version = c.task_run.object_version;
        assert!(matches!(
            c.revise_plan_objective(1, 2, "inspect revised"),
            Err(LoopControllerError::EventLog(_))
        ));
        assert_eq!(c.goal, goal);
        assert_eq!(c.goal_revision, goal_revision);
        assert_eq!(c.plan_execution, plan);
        assert_eq!(c.budget, controller_budget);
        assert_eq!(c.task_run.budget, task_budget);
        assert_eq!(c.task_run.heartbeat_at, heartbeat);
        assert_eq!(c.task_run.object_version, object_version);
        assert!(c
            .task_run
            .reported_token_budget()
            .unwrap()
            .blocked()
            .is_some());
        let events = EventLog::open(&path).unwrap().read_all().unwrap();
        let internal = events
            .iter()
            .filter(|event| event.event_type == "goal_revised_and_plan_replaced")
            .collect::<Vec<_>>();
        assert_eq!(internal.len(), 1);
        assert!(c
            .task_run()
            .attempts
            .first()
            .unwrap()
            .evidence_refs
            .contains(&internal[0].event_id));
        assert_eq!(
            events
                .iter()
                .filter(|event| event.event_type == "goal_revision_created")
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| event.event_type == "plan_invalidated")
                .count(),
            0
        );
        let paths = RecoveryInputPaths::events_only(&path);
        let input = c.capture_recovery_input(&paths).unwrap();
        let report = input.assess(&paths);
        assert_eq!(report.verdict, RecoveryVerdict::InconsistentState);
        assert!(!report.resume_authorized);
    }

    #[test]
    fn observation_revision_evidence_append_failure_keeps_state_and_blocks_budget() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.jsonl");
        let mut c = start_with_goal_revisions(&path, 1);
        c.task_run.reported_token_budget =
            Some(crate::reported_token_budget::ReportedTokenBudget::new(1000));
        c.begin_plan_execution(PlanRevision::initial("plan", "goal", 1))
            .unwrap();
        c.advance_plan_execution(PlanExecutionStage::Executing)
            .unwrap();
        let goal = c.goal.clone();
        let goal_revision = c.goal_revision.clone();
        let plan = c.plan_execution.clone();
        let controller_budget = c.budget.clone();
        let task_budget = c.task_run.budget.clone();
        let heartbeat = c.task_run.heartbeat_at.clone();
        let object_version = c.task_run.object_version;
        let next_evidence_count = c.task_run().attempts[0].evidence_refs.len() + 1;
        let mut log = EventLog::open(&path).unwrap();
        let mut placeholder = EventEnvelope::new(
            "loop_run",
            format!("loop:refs:{next_evidence_count}:task_run_evidence"),
            "placeholder",
            "loop",
            "loop",
            json!({}),
        )
        .unwrap();
        placeholder.loop_run_id = Some("loop".into());
        log.append(placeholder).unwrap();
        drop(log);
        assert!(matches!(
            c.revise_plan_objective(1, 2, "inspect revised"),
            Err(LoopControllerError::EventLog(_))
        ));
        assert_eq!(c.goal, goal);
        assert_eq!(c.goal_revision, goal_revision);
        assert_eq!(c.plan_execution, plan);
        assert_eq!(c.budget, controller_budget);
        assert_eq!(c.task_run.budget, task_budget);
        assert_eq!(c.task_run.heartbeat_at, heartbeat);
        assert_eq!(c.task_run.object_version, object_version);
        assert!(c
            .task_run
            .reported_token_budget()
            .unwrap()
            .blocked()
            .is_some());
        let events = EventLog::open(&path).unwrap().read_all().unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|event| event.event_type == "goal_revised_and_plan_replaced")
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| event.event_type == "goal_revision_created")
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| event.event_type == "plan_invalidated")
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| event.event_type == "task_run_evidence")
                .count(),
            0
        );
        let paths = RecoveryInputPaths::events_only(&path);
        let input = c.capture_recovery_input(&paths).unwrap();
        let report = input.assess(&paths);
        assert_eq!(report.verdict, RecoveryVerdict::InconsistentState);
        assert!(!report.resume_authorized);
    }

    #[test]
    fn repair_observation_revision_does_not_emit_goal_revision_created() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.jsonl");
        let mut c = start_with_goal_revisions(&path, 1);
        c.repair_observation = true;
        c.begin_plan_execution(PlanRevision::initial("plan", "goal", 1))
            .unwrap();
        c.advance_plan_execution(PlanExecutionStage::Executing)
            .unwrap();
        c.revise_plan_objective(1, 2, "inspect revised").unwrap();
        let events = EventLog::open(&path).unwrap().read_all().unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|event| event.event_type == "goal_revised_and_plan_replaced")
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| event.event_type == "goal_revision_created")
                .count(),
            0
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| event.event_type == "plan_invalidated")
                .count(),
            0
        );
    }
}
