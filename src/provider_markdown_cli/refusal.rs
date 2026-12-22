use super::{Arguments, LoopControllerError, ModelCallStore, RuntimeConfig, StateStore};
use steerbox::domain::{AttemptStatus, EventEnvelope, LoopStatus, TaskRunStatus};
use steerbox::model_adapter::{DecisionOutputRejection, ModelAdapterError};
use steerbox::policy_gate::PolicyDecision;

pub(super) fn compound_failure(
    mut error: &LoopControllerError,
) -> Option<(&'static str, &'static str)> {
    use LoopControllerError as Controller;
    let mut secondary = None;
    loop {
        match error {
            Controller::StopConditionAuditFailed { original_error, .. } => {
                secondary = Some("audit");
                error = original_error;
            }
            Controller::ObservationAndCloseFailed { original_error, .. } => {
                secondary = Some("close");
                error = original_error;
            }
            Controller::ModelCallAndProgressFailed { original_error, .. }
                if matches!(
                    original_error.as_ref(),
                    ModelAdapterError::DecisionOutputRejected {
                        reason: DecisionOutputRejection::ActionRejected,
                    }
                ) =>
            {
                return Some(("markdown_action_rejected", "progress"))
            }
            Controller::ModelAdapter(ModelAdapterError::DecisionOutputRejected {
                reason: DecisionOutputRejection::ActionRejected,
            })
            | Controller::MarkdownActionRejected { .. } => {
                return Some(("markdown_action_rejected", secondary?));
            }
            Controller::PolicyDenied { .. } => return Some(("policy_denied", secondary?)),
            _ => return None,
        }
    }
}

pub(super) struct Identity {
    project: String,
    goal: String,
    run: String,
    task: String,
    model: String,
    correction: Option<String>,
}

impl Identity {
    pub(super) fn new(args: &Arguments) -> Self {
        let request = &args.request;
        Self {
            project: request.project_id.clone(),
            goal: request.goal_id.clone(),
            run: request.loop_run_id.clone(),
            task: request.task_run_id.clone(),
            model: request.model_id.clone(),
            correction: args
                .draft_correction_model
                .clone()
                .or_else(|| args.draft_correction.then(|| request.model_id.clone())),
        }
    }

    // The runner rejects reused identities under the writer lock. Never infer
    // a reference from the last failure: require the exact acknowledged append.
    pub(super) fn verify(
        &self,
        error: &LoopControllerError,
        config: &RuntimeConfig,
        events: &[EventEnvelope],
        state: &StateStore,
    ) -> Option<bool> {
        let seq = match error {
            LoopControllerError::MarkdownActionRejected { audit_seq, .. }
            | LoopControllerError::PolicyDenied {
                audit_seq: Some(audit_seq),
                ..
            } => *audit_seq,
            _ => return None,
        };
        let (event, after_failure) = events
            .get(usize::try_from(seq.checked_sub(1)?).ok()?..)?
            .split_first()?;
        let task = state.task_run(&self.task)?;
        let attempt = task.attempts.last()?;
        let scoped = |e: &EventEnvelope| {
            e.project_id.as_ref() == Some(&self.project)
                && e.goal_id.as_ref() == Some(&self.goal)
                && e.loop_run_id.as_ref() == Some(&self.run)
                && e.task_run_id.as_ref() == Some(&self.task)
                && e.correlation_id == self.run
                && e.payload.get("audit_failure").is_none()
        };
        if task.status != TaskRunStatus::Failed
            || attempt.status != AttemptStatus::Failed
            || state.loop_run(&self.run)?.status != LoopStatus::Failed
            || !scoped(event)
            || !events
                .iter()
                .zip(1u64..)
                .all(|(e, n)| e.sequence_no == Some(n))
        {
            return None;
        }
        let mut starts = events.iter().filter(|e| {
            e.event_type == "model_call_started" && e.loop_run_id.as_ref() == Some(&self.run)
        });
        let start = starts.next_back()?;
        let (step, model) = match starts.count() {
            0 => ("step-1", &self.model),
            1 => ("step-2", self.correction.as_ref()?),
            _ => return None,
        };
        let call = format!("call-{}-{step}", self.run);
        let route = format!("{}:route:{step}", self.run);
        let event_matches = |event_type: &str, event: &EventEnvelope| {
            event.event_type == event_type
                && scoped(event)
                && event.attempt_id.as_ref() == Some(&attempt.attempt_id)
        };
        let quality = after_failure.iter().position(|candidate| {
            event_matches("model_quality_assessed", candidate)
                && candidate.payload["route_decision_id"] == route
                && candidate.payload["measurements"]["model_call_id"] == call
                && candidate.local_event_id() == format!("{step}:quality_assessed")
        })?;
        let step_failure = after_failure.iter().position(|candidate| {
            event_matches("step_failed", candidate) && candidate.step_id.as_deref() == Some(step)
        })?;
        let loop_failure = after_failure.iter().position(|candidate| {
            candidate.event_type == "loop_failed"
                && scoped(candidate)
                && candidate.aggregate_type == "loop_run"
                && candidate.aggregate_id == self.run
        })?;
        if !(quality < step_failure && step_failure < loop_failure)
            || [start, &after_failure[quality], &after_failure[loop_failure]]
                .iter()
                .any(|e| !attempt.evidence_refs.contains(&e.event_id))
        {
            return None;
        }
        let model_event = |e: &EventEnvelope| {
            e.aggregate_type == "loop_run"
                && e.aggregate_id == self.run
                && e.attempt_id.as_ref() == Some(&attempt.attempt_id)
                && e.step_id.as_deref().is_none_or(|id| id == step)
                && e.payload["model_call_id"] == call
                && e.payload["route_decision_id"] == route
        };
        if !scoped(start)
            || !model_event(start)
            || start.sequence_no? >= seq
            || start.local_event_id() != format!("{step}:model_started")
            || start.payload["model_id"].as_str()? != model
        {
            return None;
        }
        match error {
            LoopControllerError::MarkdownActionRejected {
                cause:
                    cause @ ModelAdapterError::DecisionOutputRejected {
                        reason: DecisionOutputRejection::ActionRejected,
                    },
                ..
            } => {
                if event.event_type != "model_call_failed"
                    || !model_event(event)
                    || !attempt.evidence_refs.contains(&event.event_id)
                    || event.local_event_id() != format!("{step}:model_failed")
                    || event.payload["error"] != cause.to_string()
                {
                    return None;
                }
                let store = ModelCallStore::open(config.model_calls_path()).ok()?;
                let (successes, failures) = store.read_sealed_history().ok()?;
                let mut matching = failures
                    .iter()
                    .filter(|r| r.task_run_id == self.task || r.model_call_id == call);
                let row = matching.next()?;
                Some(
                    matching.next().is_none()
                        && row.task_id == self.task
                        && row.task_run_id == self.task
                        && row.model_call_id == call
                        && row.route_decision_id == route
                        && &row.model_id == model
                        && start.payload["resolved_prompt_pack_id"] == row.resolved_prompt_pack_id
                        && row.failure_stage == "provider_response"
                        && row.failure_class == "response_unmappable"
                        && row.input_context_hash.is_some()
                        && !successes.iter().any(|r| r.model_call_id == call),
                )
            }
            LoopControllerError::PolicyDenied {
                decision, reason, ..
            } if *decision != PolicyDecision::Allow => {
                let tool = event.payload["tool_id"].as_str();
                Some(match event.event_type.as_str() {
                    "goal_alignment_checked" => {
                        event.aggregate_type == "loop_run"
                            && event.aggregate_id == self.run
                            && event.step_id.as_deref() == Some(step)
                            && event.payload["step_id"] == step
                            && event.attempt_id == start.attempt_id
                            && *decision == PolicyDecision::Block
                            && event.payload["decision"] == "block"
                            && event.payload["reason"].as_str() == Some(reason)
                    }
                    "policy_decision" => {
                        event.aggregate_type == "policy"
                            && tool == Some(event.aggregate_id.as_str())
                            && event.attempt_id.is_none()
                            && event.payload["decision"] == serde_json::to_value(decision).ok()?
                            && ((tool == Some("edit_markdown")
                                && event.step_id.as_deref() == Some(step))
                                || (tool == Some("markdown_link_check")
                                    && event.step_id.as_ref()
                                        == Some(&format!("{step}:verification"))))
                    }
                    _ => false,
                })
            }
            _ => None,
        }
    }
}
