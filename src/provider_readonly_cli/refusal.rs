use super::{Error, EventLog, ModelCallStore, ProviderRunError, ProviderRunRequest, RuntimeConfig};
use std::fmt;
use steerbox::adaptive_routing::ADAPTIVE_ROUTING_SCHEMA_VERSION;
use steerbox::loop_controller::LoopControllerError;
use steerbox::model_adapter::ModelAdapterError;

pub(super) struct Identity {
    project: String,
    goal: String,
    run: String,
    task: String,
    model: String,
    limit: u32,
}

impl Identity {
    pub(super) fn new(request: &ProviderRunRequest, limit: u32) -> Self {
        Self {
            project: request.project_id.clone(),
            goal: request.goal_id.clone(),
            run: request.loop_run_id.clone(),
            task: request.task_run_id.clone(),
            model: request.model_id.clone(),
            limit,
        }
    }

    pub(super) fn annotate(
        &self,
        error: Box<dyn Error>,
        config: &RuntimeConfig,
        prior: Option<usize>,
    ) -> Box<dyn Error> {
        // Never unwrap a composite audit, close, progress or projection failure.
        let Some(ProviderRunError::Controller(LoopControllerError::ModelAdapter(
            cause @ (ModelAdapterError::ProviderTextUnmappable
            | ModelAdapterError::DecisionOutputRejected { .. }),
        ))) = error.downcast_ref::<ProviderRunError>()
        else {
            return error;
        };
        match prior.and_then(|offset| self.sequence(config, offset, cause)) {
            Some(sequence) => Box::new(Refusal { sequence, error }),
            None => error,
        }
    }

    fn sequence(
        &self,
        config: &RuntimeConfig,
        prior: usize,
        cause: &ModelAdapterError,
    ) -> Option<u64> {
        let history = EventLog::read_existing(config.events_path()).ok()?;
        // The writer spans both reads. A missing, duplicated or reordered
        // sequence cannot serve as an unambiguous event-list reference.
        if !history
            .iter()
            .zip(1u64..)
            .all(|(e, n)| e.sequence_no == Some(n))
        {
            return None;
        }
        let current = history.get(prior..)?;
        if current.first()?.event_type != "task_run_started"
            || current.last()?.event_type != "task_run_failed"
            || current.iter().any(|e| {
                e.project_id.as_ref() != Some(&self.project)
                    || e.goal_id.as_ref() != Some(&self.goal)
                    || e.loop_run_id.as_ref() != Some(&self.run)
                    || e.task_run_id.as_ref() != Some(&self.task)
                    || e.event_type == "task_run_audit_blocked"
            })
        {
            return None;
        }
        let mut failed = current
            .iter()
            .filter(|e| e.event_type == "model_call_failed");
        let refusal = failed.next()?;
        let mut starts = current
            .iter()
            .filter(|e| e.event_type == "model_call_started");
        let start = starts.next_back()?;
        let number = starts.clone().count() + 1;
        let step = if number == 1 {
            "step-1".to_owned()
        } else {
            format!("step-1:loop:{number}")
        };
        let call = format!("call-{}-{step}", self.run);
        let attempt = format!("{}:attempt:1", self.run);
        let route = format!("{}:route:step-1", self.run);
        if failed.next().is_some()
            || number > self.limit as usize
            || starts.any(|e| e.payload["model_call_id"] == call)
            || current.iter().any(|e| {
                e.event_type == "model_call_completed" && e.payload["model_call_id"] == call
            })
            || start.local_event_id() != format!("{step}:model_started")
            || refusal.local_event_id() != format!("{step}:model_failed")
            || start.payload["model_id"] != self.model
            || refusal.payload["error"] != cause.to_string()
            || [start, refusal].iter().any(|e| {
                e.payload["model_call_id"] != call || e.payload["route_decision_id"] != route
            })
        {
            return None;
        }

        // Only the step envelopes carry mandatory step IDs. Model events bind
        // the step through their local IDs and the attempt cites full IDs.
        let step_event = |kind: &str, suffix: &str| {
            current.iter().find(|e| {
                e.event_type == kind
                    && e.aggregate_type == "loop_step"
                    && e.aggregate_id == step
                    && e.step_id.as_ref() == Some(&step)
                    && e.local_event_id() == format!("{step}:{suffix}")
            })
        };
        let opened = step_event("step_started", "started")?;
        let closed = step_event("step_failed", "failed")?;
        let initial = current.get(1)?;
        let first_call = current
            .iter()
            .find(|e| e.event_type == "model_call_started")?;
        let mut assessments = current.iter().filter(|e| {
            e.event_type == "model_quality_assessed"
                && e.payload["measurements"]["model_call_id"] == call
        });
        let quality = assessments.next()?;
        let stopped = current.iter().find(|e| e.event_type == "loop_failed")?;
        let finished = current
            .iter()
            .find(|e| e.event_type == "attempt_finished")?;
        let evidence = finished.payload["evidence_refs"].as_array()?;
        let chain = [
            initial, opened, start, refusal, quality, closed, stopped, finished,
        ];
        if initial.event_type != "attempt_started"
            || initial.aggregate_type != "task_run"
            || initial.aggregate_id != self.task
            || initial.payload["route_decision_id"] != route
            || first_call.payload["route_decision_id"] != route
            || initial.payload["resolved_prompt_pack_id"].as_str()?
                != first_call.payload["resolved_prompt_pack_id"].as_str()?
            || assessments.next().is_some()
            || quality.local_event_id() != format!("{step}:quality_assessed")
            || quality.payload["route_decision_id"] != route
            || quality.payload["evidence_kind"] != "provider_failure"
            || quality.payload["schema_version"] != ADAPTIVE_ROUTING_SCHEMA_VERSION
            || quality.payload["status"] != "failed"
            || quality.payload["signal"] != "insufficient_evidence"
            || finished.aggregate_type != "task_run"
            || finished.aggregate_id != self.task
            || finished.payload["status"] != "failed"
            || !chain.is_sorted_by(|a, b| a.sequence_no < b.sequence_no)
            || chain.iter().any(|e| {
                e.correlation_id != self.run
                    || e.attempt_id.as_ref() != Some(&attempt)
                    || e.step_id.as_ref().is_some_and(|id| id != &step)
                    || e.payload.get("audit_failure").is_some()
            })
            || [start, refusal, quality, stopped].iter().any(|e| {
                e.aggregate_type != "loop_run"
                    || e.aggregate_id != self.run
                    || evidence
                        .iter()
                        .filter(|id| id.as_str() == Some(&e.event_id))
                        .count()
                        != 1
            })
        {
            return None;
        }

        // A start alone does not prove that a provider returned a response.
        let calls = ModelCallStore::open(config.model_calls_path()).ok()?;
        let (successes, failures) = calls.read_sealed_history().ok()?;
        let mut matching = failures
            .iter()
            .filter(|f| f.task_run_id == self.task || f.model_call_id == call);
        let record = matching.next()?;
        // The fixed foreground route uses the validated profile, not the wire model or URL.
        let profile = config
            .model_profiles
            .iter()
            .find(|p| p.model_id == self.model)?;
        if matching.next().is_some()
            || record.model_call_id != call
            || record.task_id != self.task
            || record.task_run_id != self.task
            || record.provider_id != profile.provider
            || record.endpoint_id != format!("foreground:{}", profile.model_id)
            || record.model_id != self.model
            || record.route_decision_id != route
            || start.payload["resolved_prompt_pack_id"] != record.resolved_prompt_pack_id
            || record.failure_stage != "provider_response"
            || record.failure_class != "response_unmappable"
            || record.input_context_hash.is_none()
            || successes.iter().any(|r| r.model_call_id == call)
        {
            return None;
        }
        refusal.sequence_no
    }
}

struct Refusal {
    sequence: u64,
    error: Box<dyn Error>,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "read-only response rejected; audit_seq={}",
            self.sequence
        )
    }
}

impl fmt::Debug for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl Error for Refusal {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(self.error.as_ref())
    }
}
