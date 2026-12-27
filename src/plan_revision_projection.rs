//! Strict, read-only projection of goal/plan revision metadata from a full
//! event history. It never authorizes recovery, writes state, or appends events.

use crate::domain::{EventEnvelope, PlanExecutionStage};
use serde_json::Value;
use thiserror::Error;

const PLAN_EVENT_TYPES: [&str; 5] = [
    "plan_execution_started",
    "plan_execution_stage_changed",
    "plan_execution_completed",
    "plan_execution_failed",
    "goal_revised_and_plan_replaced",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlanRevisionScope<'a> {
    pub project_id: &'a str,
    pub goal_id: &'a str,
    pub loop_run_id: &'a str,
    pub task_run_id: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanTerminalView {
    pub event_sequence: u64,
    pub verification_sequence: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanRevisionView {
    pub plan_id: String,
    pub plan_revision: u64,
    pub goal_revision: u64,
    pub stage: PlanExecutionStage,
    pub object_version: u64,
    pub terminal: Option<PlanTerminalView>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum PlanRevisionProjectionError {
    #[error("plan event has invalid identity")]
    InvalidIdentity,
    #[error("plan event has an invalid or unsupported payload")]
    InvalidPayload,
    #[error("plan event uses an unsupported schema version")]
    UnsupportedSchema,
    #[error("plan event has no positive sequence number")]
    InvalidSequence,
    #[error("plan events are not in strictly increasing sequence order")]
    SequenceOutOfOrder,
    #[error("plan transition appears before plan start")]
    MissingStart,
    #[error("plan start appears after a plan already started")]
    StartAfterStart,
    #[error("plan event is not a legal stage transition")]
    InvalidTransition,
    #[error("plan event appears after a terminal plan event")]
    EventAfterTerminal,
    #[error("plan or goal revision chain does not match the previous revision")]
    RevisionMismatch,
}

fn is_plan_event(event_type: &str) -> bool {
    PLAN_EVENT_TYPES.contains(&event_type)
}

fn required_string(payload: &Value, field: &str) -> Result<String, PlanRevisionProjectionError> {
    payload
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
        .ok_or(PlanRevisionProjectionError::InvalidPayload)
}

fn required_u64(payload: &Value, field: &str) -> Result<u64, PlanRevisionProjectionError> {
    payload
        .get(field)
        .and_then(Value::as_u64)
        .filter(|value| *value > 0)
        .ok_or(PlanRevisionProjectionError::InvalidPayload)
}

fn stage_field(
    payload: &Value,
    field: &str,
) -> Result<PlanExecutionStage, PlanRevisionProjectionError> {
    payload
        .get(field)
        .cloned()
        .ok_or(PlanRevisionProjectionError::InvalidPayload)
        .and_then(|value| {
            serde_json::from_value(value).map_err(|_| PlanRevisionProjectionError::InvalidPayload)
        })
}

fn legal_transition(from: PlanExecutionStage, to: PlanExecutionStage) -> bool {
    use PlanExecutionStage::{Completed, Executing, Failed, Planning, Verifying};
    matches!(
        (from, to),
        (Planning, Executing)
            | (Executing, Verifying)
            | (Verifying, Completed)
            | (Planning, Failed)
            | (Executing, Failed)
            | (Verifying, Failed)
    )
}

fn terminal_stage(event_type: &str) -> Option<PlanExecutionStage> {
    match event_type {
        "plan_execution_completed" => Some(PlanExecutionStage::Completed),
        "plan_execution_failed" => Some(PlanExecutionStage::Failed),
        _ => None,
    }
}

/// Project the current plan revision from one complete event history.
///
/// Plan events for other loops are ignored. A plan event targeting this loop
/// must carry matching project/goal/task/loop identities, a loop_run
/// aggregate, a non-empty attempt identity, and a positive strictly increasing
/// sequence. Plans belong to the TaskRun, so attempt changes (for example after
/// a fallback) are allowed and are not used as authorization or ownership.
/// `Ok(None)` means no plan events were recorded for this scope.
///
/// Terminal events must carry `from_stage` and `object_version` and are checked
/// as exact transitions. Malformed or contradictory plan history is an explicit
/// error.
pub fn project_plan_revision(
    events: &[EventEnvelope],
    scope: &PlanRevisionScope<'_>,
) -> Result<Option<PlanRevisionView>, PlanRevisionProjectionError> {
    let mut current: Option<PlanRevisionView> = None;
    let mut previous_sequence: Option<u64> = None;

    for event in events {
        if !is_plan_event(&event.event_type) {
            continue;
        }
        let loop_matches = event.loop_run_id.as_deref() == Some(scope.loop_run_id);
        let task_matches = event.task_run_id.as_deref() == Some(scope.task_run_id);
        if !loop_matches && (event.loop_run_id.is_some() || !task_matches) {
            continue;
        }
        if event.project_id.as_deref() != Some(scope.project_id)
            || event.goal_id.as_deref() != Some(scope.goal_id)
            || event.task_run_id.as_deref() != Some(scope.task_run_id)
            || event.loop_run_id.as_deref() != Some(scope.loop_run_id)
            || event.aggregate_type != "loop_run"
            || event.aggregate_id != scope.loop_run_id
        {
            return Err(PlanRevisionProjectionError::InvalidIdentity);
        }
        if event.schema_version != 1 {
            return Err(PlanRevisionProjectionError::UnsupportedSchema);
        }
        if !event
            .attempt_id
            .as_deref()
            .is_some_and(|value| !value.trim().is_empty())
        {
            return Err(PlanRevisionProjectionError::InvalidIdentity);
        }
        let sequence = event
            .sequence_no
            .filter(|value| *value > 0)
            .ok_or(PlanRevisionProjectionError::InvalidSequence)?;
        if previous_sequence.is_some_and(|previous| sequence <= previous) {
            return Err(PlanRevisionProjectionError::SequenceOutOfOrder);
        }
        previous_sequence = Some(sequence);

        let payload = &event.payload;
        match event.event_type.as_str() {
            "plan_execution_started" => {
                if current.is_some() {
                    return Err(PlanRevisionProjectionError::StartAfterStart);
                }
                let plan_id = required_string(payload, "plan_id")?;
                let plan_revision = required_u64(payload, "plan_revision")?;
                let goal_revision = required_u64(payload, "goal_revision")?;
                let stage = stage_field(payload, "stage")?;
                if plan_revision != 1 || goal_revision != 1 || stage != PlanExecutionStage::Planning
                {
                    return Err(PlanRevisionProjectionError::RevisionMismatch);
                }
                current = Some(PlanRevisionView {
                    plan_id,
                    plan_revision,
                    goal_revision,
                    stage,
                    object_version: 1,
                    terminal: None,
                });
            }
            "goal_revised_and_plan_replaced" => {
                let Some(previous) = current.as_mut() else {
                    return Err(PlanRevisionProjectionError::MissingStart);
                };
                if previous.terminal.is_some() {
                    return Err(PlanRevisionProjectionError::EventAfterTerminal);
                }
                let plan_id = required_string(payload, "plan_id")?;
                let plan_revision = required_u64(payload, "plan_revision")?;
                let parent_plan_revision = required_u64(payload, "parent_plan_revision")?;
                let goal_revision = required_u64(payload, "goal_revision")?;
                let parent_goal_revision = required_u64(payload, "parent_goal_revision")?;
                let object_version = required_u64(payload, "object_version")?;
                let stage = stage_field(payload, "stage")?;
                if plan_id != previous.plan_id
                    || plan_revision != previous.plan_revision + 1
                    || parent_plan_revision != previous.plan_revision
                    || goal_revision != previous.goal_revision + 1
                    || parent_goal_revision != previous.goal_revision
                    || object_version != previous.object_version + 1
                    || stage != PlanExecutionStage::Planning
                {
                    return Err(PlanRevisionProjectionError::RevisionMismatch);
                }
                *previous = PlanRevisionView {
                    plan_id,
                    plan_revision,
                    goal_revision,
                    stage,
                    object_version,
                    terminal: None,
                };
            }
            "plan_execution_stage_changed" => {
                let Some(previous) = current.as_mut() else {
                    return Err(PlanRevisionProjectionError::MissingStart);
                };
                if previous.terminal.is_some() {
                    return Err(PlanRevisionProjectionError::EventAfterTerminal);
                }
                let from_stage = stage_field(payload, "from_stage")?;
                let to_stage = stage_field(payload, "to_stage")?;
                let object_version = required_u64(payload, "object_version")?;
                if required_string(payload, "plan_id")? != previous.plan_id
                    || required_u64(payload, "plan_revision")? != previous.plan_revision
                    || required_u64(payload, "goal_revision")? != previous.goal_revision
                {
                    return Err(PlanRevisionProjectionError::RevisionMismatch);
                }
                if from_stage != previous.stage
                    || object_version != previous.object_version + 1
                    || !legal_transition(from_stage, to_stage)
                    || matches!(
                        to_stage,
                        PlanExecutionStage::Completed | PlanExecutionStage::Failed
                    )
                {
                    return Err(PlanRevisionProjectionError::InvalidTransition);
                }
                previous.stage = to_stage;
                previous.object_version = object_version;
            }
            "plan_execution_completed" | "plan_execution_failed" => {
                let Some(previous) = current.as_mut() else {
                    return Err(PlanRevisionProjectionError::MissingStart);
                };
                if previous.terminal.is_some() {
                    return Err(PlanRevisionProjectionError::EventAfterTerminal);
                }
                let expected_terminal = terminal_stage(&event.event_type)
                    .ok_or(PlanRevisionProjectionError::InvalidPayload)?;
                if required_string(payload, "plan_id")? != previous.plan_id
                    || required_u64(payload, "plan_revision")? != previous.plan_revision
                    || required_u64(payload, "goal_revision")? != previous.goal_revision
                {
                    return Err(PlanRevisionProjectionError::RevisionMismatch);
                }
                let to_stage = stage_field(payload, "to_stage")?;
                if to_stage != expected_terminal {
                    return Err(PlanRevisionProjectionError::InvalidPayload);
                }
                let from_stage = stage_field(payload, "from_stage")?;
                let object_version = required_u64(payload, "object_version")?;
                if from_stage != previous.stage
                    || object_version != previous.object_version + 1
                    || !legal_transition(from_stage, to_stage)
                {
                    return Err(PlanRevisionProjectionError::InvalidTransition);
                }
                previous.stage = to_stage;
                previous.object_version = object_version;
                previous.terminal = Some(PlanTerminalView {
                    event_sequence: sequence,
                    verification_sequence: payload
                        .get("verification_sequence")
                        .and_then(Value::as_u64),
                });
            }
            _ => {}
        }
    }

    Ok(current)
}
