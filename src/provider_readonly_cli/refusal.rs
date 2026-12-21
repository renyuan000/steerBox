use super::{Error, EventLog, ModelCallStore, ProviderRunError, ProviderRunRequest, RuntimeConfig};
use std::fmt;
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
        let number = starts.count() + 1;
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
            || start.sequence_no? >= refusal.sequence_no?
            || start.local_event_id() != format!("{step}:model_started")
            || refusal.local_event_id() != format!("{step}:model_failed")
            || start.payload["model_id"] != self.model
            || refusal.payload["error"] != cause.to_string()
            || [start, refusal].iter().any(|e| {
                e.aggregate_type != "loop_run"
                    || e.aggregate_id != self.run
                    || e.correlation_id != self.run
                    || e.attempt_id.as_ref() != Some(&attempt)
                    || e.step_id.as_ref().is_some_and(|id| id != &step)
                    || e.payload.get("audit_failure").is_some()
                    || e.payload["model_call_id"] != call
                    || e.payload["route_decision_id"] != route
            })
        {
            return None;
        }

        // A start alone does not prove that a provider returned a response.
        let calls = ModelCallStore::open(config.model_calls_path()).ok()?;
        let failures = calls.read_failures().ok()?;
        let mut matching = failures
            .iter()
            .filter(|f| f.task_run_id == self.task || f.model_call_id == call);
        let record = matching.next()?;
        if matching.next().is_some()
            || record.model_call_id != call
            || record.task_id != self.task
            || record.task_run_id != self.task
            || record.model_id != self.model
            || record.route_decision_id != route
            || start.payload["resolved_prompt_pack_id"] != record.resolved_prompt_pack_id
            || record.failure_stage != "provider_response"
            || record.failure_class != "response_unmappable"
            || record.input_context_hash.is_none()
            || calls
                .read_all()
                .ok()?
                .iter()
                .any(|r| r.model_call_id == call)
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
