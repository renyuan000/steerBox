use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::audit_store::AuditParent;
use crate::domain::{EventEnvelope, FailureCategory};
use crate::recovery_inspector::sealed_events_allow_empty;
use crate::runtime_config::RuntimeConfig;

const MAX_RUN_ID_BYTES: usize = 128;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReflectionSummaryCode {
    UnknownFailure,
}

pub struct ReflectionScope<'a> {
    pub project_id: &'a str,
    pub goal_id: &'a str,
    pub loop_run_id: &'a str,
    pub task_run_id: &'a str,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FailureReflectionSummary {
    pub schema_version: u32,
    pub project_id: String,
    pub goal_id: String,
    pub loop_run_id: String,
    pub task_run_id: String,
    pub attempt_id: String,
    pub failure_category: FailureCategory,
    pub terminal_sequence: u64,
    pub failure_sequences: Vec<u64>,
    pub verification_sequences: Vec<u64>,
    pub summary_code: ReflectionSummaryCode,
    pub summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "status", content = "summary", rename_all = "snake_case")]
pub enum ReflectionQueryResult {
    Summary(Box<FailureReflectionSummary>),
    NoFailureSummary,
    ExecutionNotFound,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReflectionSummaryError {
    HistoryUnavailable,
    InvalidRequestedIdentity,
    InvalidEventIdentity,
    MissingStart,
    ConflictingStarts,
    UnknownAttempt,
    UnsupportedAttemptTransition,
    ConflictingTerminals,
    InvalidTerminalStatus,
    InvalidSequence,
    SequenceGap,
    DuplicateSequence,
    UnsupportedSchema,
    InvalidEventOrder,
    EvidenceAfterTerminal,
}

impl std::fmt::Display for ReflectionSummaryError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::HistoryUnavailable => "reflection history unavailable or incomplete",
            Self::InvalidRequestedIdentity => "requested scope has an invalid identity",
            Self::InvalidEventIdentity => "selected event has an invalid or foreign identity",
            Self::MissingStart => "selected loop has no matching start event",
            Self::ConflictingStarts => "selected loop has conflicting start events",
            Self::UnknownAttempt => "selected event refers to an unbound attempt",
            Self::UnsupportedAttemptTransition => {
                "selected loop contains an unsupported attempt transition"
            }
            Self::ConflictingTerminals => "selected loop has conflicting terminal events",
            Self::InvalidTerminalStatus => "terminal event has an invalid status",
            Self::InvalidSequence => "selected event has no positive sequence number",
            Self::SequenceGap => "event log sequence is incomplete",
            Self::DuplicateSequence => "selected sequence is ambiguous in the event log",
            Self::UnsupportedSchema => "selected event uses an unsupported schema version",
            Self::InvalidEventOrder => "selected events violate lifecycle sequence order",
            Self::EvidenceAfterTerminal => "selected evidence follows the loop terminal",
        };
        formatter.write_str(message)
    }
}

impl std::error::Error for ReflectionSummaryError {}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SelectedKind {
    Start,
    FailedTerminal,
    OtherTerminal,
    AttemptTransition,
    StepFailure,
    Failure,
    Verification,
}

/// Read a bounded snapshot without creating or repairing runtime files.
pub fn query_failure_reflection_summary(
    config_path: &std::path::Path,
    goal_id: &str,
    loop_run_id: &str,
    task_run_id: &str,
) -> Result<ReflectionQueryResult, ReflectionSummaryError> {
    use ReflectionSummaryError::HistoryUnavailable;
    if ![goal_id, loop_run_id, task_run_id]
        .into_iter()
        .all(valid_run_id)
    {
        return Err(ReflectionSummaryError::InvalidRequestedIdentity);
    }
    let config = RuntimeConfig::load_bounded(config_path).map_err(|_| HistoryUnavailable)?;
    let scope = ReflectionScope {
        project_id: &config.project_ref,
        goal_id,
        loop_run_id,
        task_run_id,
    };
    validate_scope(&scope)?;
    let parent = AuditParent::open(&config.events_path(), false)
        .map_err(|_| HistoryUnavailable)?
        .ok_or(HistoryUnavailable)?;
    let mut file = parent
        .open_read()
        .map_err(|_| HistoryUnavailable)?
        .ok_or(HistoryUnavailable)?;
    let events = sealed_events_allow_empty(&mut file).ok_or(HistoryUnavailable)?;
    let execution_found = events.iter().any(|event| {
        event.event_type == "loop_started"
            && event.project_id.as_deref() == Some(scope.project_id)
            && event.goal_id.as_deref() == Some(scope.goal_id)
            && event.loop_run_id.as_deref() == Some(scope.loop_run_id)
            && event.task_run_id.as_deref() == Some(scope.task_run_id)
            && event.correlation_id == scope.loop_run_id
    });
    Ok(match build_failure_reflection_summary(&events, scope)? {
        Some(summary) => ReflectionQueryResult::Summary(Box::new(summary)),
        None if execution_found => ReflectionQueryResult::NoFailureSummary,
        None => ReflectionQueryResult::ExecutionNotFound,
    })
}

fn validate_scope(scope: &ReflectionScope<'_>) -> Result<(), ReflectionSummaryError> {
    if [
        scope.project_id,
        scope.goal_id,
        scope.loop_run_id,
        scope.task_run_id,
    ]
    .into_iter()
    .all(valid_run_id)
    {
        Ok(())
    } else {
        Err(ReflectionSummaryError::InvalidRequestedIdentity)
    }
}

/// Builds a summary from one complete EventLog snapshot. Sequence references
/// belong to that log. Only the initial attempt is supported until durable
/// fallback and recovery lifecycle events can be verified as a complete chain.
pub fn build_failure_reflection_summary(
    events: &[EventEnvelope],
    scope: ReflectionScope<'_>,
) -> Result<Option<FailureReflectionSummary>, ReflectionSummaryError> {
    use ReflectionSummaryError as Error;
    use SelectedKind as Kind;

    validate_scope(&scope)?;

    let mut sequence_numbers = BTreeSet::new();
    for event in events {
        let sequence = event
            .sequence_no
            .filter(|number| *number > 0)
            .ok_or(Error::InvalidSequence)?;
        if !sequence_numbers.insert(sequence) {
            return Err(Error::DuplicateSequence);
        }
    }
    if sequence_numbers
        .iter()
        .copied()
        .enumerate()
        .any(|(index, sequence)| sequence != index as u64 + 1)
    {
        return Err(Error::SequenceGap);
    }

    let mut selected = Vec::new();
    for event in events {
        let kind = match event.event_type.as_str() {
            "loop_started" => Kind::Start,
            "loop_failed" => Kind::FailedTerminal,
            "loop_completed" | "loop_cancelled" => Kind::OtherTerminal,
            "model_route_fallback"
            | "model_recovery_planned"
            | "model_effect_upgraded"
            | "markdown_draft_attempt_switched" => Kind::AttemptTransition,
            "step_failed" => Kind::StepFailure,
            "model_action_verified" | "model_call_verification_failed" => Kind::Verification,
            "model_action_failed"
                if event
                    .payload
                    .get("phase")
                    .is_some_and(|phase| phase == "verification") =>
            {
                Kind::Verification
            }
            "tool_call_failed" | "model_action_failed" | "model_call_failed" => Kind::Failure,
            _ => continue,
        };
        if !may_belong_to_scope(event, &scope) {
            continue;
        }
        if event.schema_version != 1 {
            return Err(Error::UnsupportedSchema);
        }
        let attempt = event
            .attempt_id
            .as_deref()
            .filter(|id| valid_attempt_id(id))
            .ok_or(Error::InvalidEventIdentity)?;
        if event.project_id.as_deref() != Some(scope.project_id)
            || event.goal_id.as_deref() != Some(scope.goal_id)
            || event.task_run_id.as_deref() != Some(scope.task_run_id)
            || event.loop_run_id.as_deref() != Some(scope.loop_run_id)
            || event.correlation_id != scope.loop_run_id
            || !has_controller_aggregate(event, &scope, kind)
        {
            return Err(Error::InvalidEventIdentity);
        }
        let sequence = event
            .sequence_no
            .filter(|n| *n != 0)
            .ok_or(Error::InvalidSequence)?;

        selected.push((sequence, attempt.to_owned(), kind, event));
    }

    if selected.is_empty() {
        return Ok(None);
    }
    selected.sort_unstable_by_key(|(sequence, _, _, _)| *sequence);

    let mut starts = selected
        .iter()
        .filter(|(_, _, kind, _)| *kind == Kind::Start);
    let Some((start_sequence, initial_attempt, _, start_event)) = starts.next() else {
        return Err(Error::MissingStart);
    };
    if starts.next().is_some() {
        return Err(Error::ConflictingStarts);
    }
    if !start_event
        .payload
        .get("status")
        .is_some_and(|status| status == "running")
    {
        return Err(Error::InvalidEventOrder);
    }

    let mut terminal: Option<(u64, &str, SelectedKind)> = None;
    let mut failure_sequences = Vec::new();
    let mut verification_sequences = Vec::new();
    for (sequence, attempt, kind, selected_event) in &selected {
        if *kind == Kind::Start {
            continue;
        }
        if *sequence <= *start_sequence {
            return Err(Error::InvalidEventOrder);
        }
        if *kind == Kind::AttemptTransition {
            return Err(Error::UnsupportedAttemptTransition);
        }
        if attempt != initial_attempt {
            return Err(Error::UnknownAttempt);
        }
        if matches!(kind, Kind::FailedTerminal | Kind::OtherTerminal) {
            if terminal
                .replace((*sequence, attempt.as_str(), *kind))
                .is_some()
            {
                return Err(Error::ConflictingTerminals);
            }
            if *kind == Kind::FailedTerminal
                && !selected_event
                    .payload
                    .get("status")
                    .is_some_and(|status| status == "failed")
            {
                return Err(Error::InvalidTerminalStatus);
            }
            let expected_status = match selected_event.event_type.as_str() {
                "loop_completed" => Some("completed"),
                "loop_cancelled" => Some("cancelled"),
                _ => None,
            };
            if expected_status.is_some_and(|expected| {
                selected_event
                    .payload
                    .get("status")
                    .is_some_and(|status| status.as_str() != Some(expected))
            }) {
                return Err(Error::InvalidTerminalStatus);
            }
        } else if *kind == Kind::Verification {
            verification_sequences.push(*sequence);
            if selected_event.event_type == "model_action_failed" {
                failure_sequences.push(*sequence);
            }
        } else {
            failure_sequences.push(*sequence);
        }
    }

    let Some((terminal_sequence, final_attempt, terminal_kind)) = terminal else {
        return Ok(None);
    };
    if selected
        .iter()
        .any(|(sequence, _, kind, _)| *sequence > terminal_sequence && *kind != Kind::Start)
    {
        return Err(Error::EvidenceAfterTerminal);
    }
    if terminal_kind != Kind::FailedTerminal {
        return Ok(None);
    }
    failure_sequences.sort_unstable();
    verification_sequences.sort_unstable();

    // The controller's terminal has no structured cause attribution. An
    // operation failure, even within the final attempt, is only evidence.
    Ok(Some(FailureReflectionSummary {
        schema_version: 1,
        project_id: scope.project_id.to_owned(),
        goal_id: scope.goal_id.to_owned(),
        loop_run_id: scope.loop_run_id.to_owned(),
        task_run_id: scope.task_run_id.to_owned(),
        attempt_id: final_attempt.to_owned(),
        failure_category: FailureCategory::Unknown,
        terminal_sequence,
        failure_sequences,
        verification_sequences,
        summary_code: ReflectionSummaryCode::UnknownFailure,
        summary: "The loop termination cause was not attributed.".to_owned(),
    }))
}

fn may_belong_to_scope(event: &EventEnvelope, scope: &ReflectionScope<'_>) -> bool {
    event.loop_run_id.as_deref() == Some(scope.loop_run_id)
        || (event.aggregate_type == "loop_run" && event.aggregate_id == scope.loop_run_id)
        || event.correlation_id == scope.loop_run_id
        || (event.loop_run_id.is_none() && event.task_run_id.as_deref() == Some(scope.task_run_id))
}

fn has_controller_aggregate(
    event: &EventEnvelope,
    scope: &ReflectionScope<'_>,
    kind: SelectedKind,
) -> bool {
    if kind == SelectedKind::StepFailure {
        event.aggregate_type == "loop_step"
            && !event.aggregate_id.is_empty()
            && event.step_id.as_deref() == Some(event.aggregate_id.as_str())
    } else {
        event.aggregate_type == "loop_run"
            && event.aggregate_id == scope.loop_run_id
            && event.step_id.is_none()
    }
}

fn valid_run_id(value: &str) -> bool {
    valid_identifier(value, MAX_RUN_ID_BYTES)
}

fn valid_attempt_id(value: &str) -> bool {
    // Controller-generated fallback/recovery attempts append a suffix to the
    // loop ID, so valid attempt IDs can exceed the requested scope ID limit.
    valid_identifier(value, MAX_RUN_ID_BYTES + 64)
}

fn valid_identifier(value: &str, max_bytes: usize) -> bool {
    (1..=max_bytes).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'))
}
