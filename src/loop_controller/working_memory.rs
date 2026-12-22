use super::{LoopControllerError, LoopStatus, ReadOnlyLoopController};
use crate::audit_store::AuditParent;
use crate::domain::{EventEnvelope, LoopStepStatus};
use crate::recovery_inspector::sealed_events;
use crate::state_store::StateStore;

const WINDOW: usize = 32;

/// Source positions only. A completed step does not imply a verified result.
#[derive(Debug, PartialEq, Eq)]
pub struct WorkingStep {
    pub started_sequence: u64,
    pub completed_sequence: Option<u64>,
    pub failed_sequence: Option<u64>,
}

/// Ephemeral host view of this run, never a project memory candidate.
#[derive(Debug, PartialEq, Eq)]
pub struct WorkingMemory {
    steps: Vec<WorkingStep>,
    truncated: bool,
}

impl WorkingMemory {
    pub fn recent_steps(&self) -> &[WorkingStep] {
        &self.steps
    }

    pub fn truncated(&self) -> bool {
        self.truncated
    }
}

impl ReadOnlyLoopController {
    /// Host-only. Check pending steering before inspecting this controller's own log.
    pub fn working_memory(&mut self) -> Result<WorkingMemory, LoopControllerError> {
        self.prepare_action()?;
        self.project_working_memory()
            .ok_or(LoopControllerError::WorkingMemoryUnavailable)
    }

    fn project_working_memory(&self) -> Option<WorkingMemory> {
        let parent = AuditParent::open(self.event_log.path(), false).ok()??;
        let mut history = parent.open_read().ok()??;
        let mut events = sealed_events(&mut history)?;
        if !self
            .event_log
            .covers_acknowledged_history(events.last()?.sequence_no?)
        {
            return None;
        }
        let run = self.loop_run.loop_run_id.as_str();
        events.retain(|e| {
            matches!(
                e.event_type.as_str(),
                "loop_started"
                    | "loop_paused"
                    | "human_takeover_requested"
                    | "loop_resumed"
                    | "loop_completed"
                    | "loop_cancelled"
                    | "loop_failed"
                    | "step_started"
                    | "step_completed"
                    | "step_failed"
            ) && (e.loop_run_id.as_deref() == Some(run)
                || e.correlation_id == run
                || e.task_run_id.as_ref() == Some(&self.task_run.task_run_id)
                || (e.aggregate_type == "loop_run" && e.aggregate_id == run))
        });
        let mut open_steps = std::collections::HashMap::new();
        for event in &events {
            if !self.matches_working_scope(event) {
                return None;
            }
            if let Some(id) = event.step_id.as_deref() {
                let attempt = event.attempt_id.as_deref()?;
                if event.event_type == "step_started" {
                    open_steps.insert(id, attempt);
                } else if open_steps.remove(id) != Some(attempt) {
                    return None;
                }
            }
        }
        let state = StateStore::rebuild(&events).ok()?;
        if state.loop_run(run)?.status != LoopStatus::Running {
            return None;
        }

        // Select by start order, not step name, wall clock or completion order.
        let mut starts = events
            .iter()
            .rev()
            .filter(|e| e.event_type == "step_started");
        let mut steps = Vec::new();
        for start in starts.by_ref().take(WINDOW) {
            let step = state.step(run, start.step_id.as_deref()?)?;
            let last = step.last_sequence_no?;
            steps.push(WorkingStep {
                started_sequence: start.sequence_no?,
                completed_sequence: (step.status == LoopStepStatus::Completed).then_some(last),
                failed_sequence: (step.status == LoopStepStatus::Failed).then_some(last),
            });
        }
        steps.reverse();
        Some(WorkingMemory {
            steps,
            truncated: starts.next().is_some(),
        })
    }

    fn matches_working_scope(&self, event: &EventEnvelope) -> bool {
        let run = self.loop_run.loop_run_id.as_str();
        let task = &self.task_run;
        let Some(attempt) = event.attempt_id.as_deref().and_then(|id| task.attempt(id)) else {
            return false;
        };
        let identity = if event.event_type.starts_with("step_") {
            event.aggregate_type == "loop_step"
                && event.step_id.as_deref() == Some(event.aggregate_id.as_str())
        } else {
            event.aggregate_type == "loop_run"
                && event.aggregate_id == run
                && event.step_id.is_none()
        };
        identity
            && attempt.task_run_id == task.task_run_id
            && event.project_id.as_deref() == Some(self.goal.project_id.as_str())
            && event.goal_id.as_deref() == Some(self.goal.goal_id.as_str())
            && event.task_id.as_ref().is_none_or(|id| id == &task.task_id)
            && event.task_run_id.as_deref() == Some(task.task_run_id.as_str())
            && event.loop_run_id.as_deref() == Some(run)
            && event.correlation_id == run
            && event.producer == "steerbox-runtime"
    }
}
