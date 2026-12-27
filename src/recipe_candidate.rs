//! Explicit project-scoped projections of persisted failed-tool lessons.
//! These data objects carry no execution or promotion authority.

use crate::{
    audit_store::AuditParent, domain::EventEnvelope, domain::FailureCategory,
    loop_controller::tool_call_identity, recovery_inspector::sealed_events_allow_empty,
};
use serde::Serialize;
use std::{collections::HashMap, path::Path};
use thiserror::Error;

const MAX_ID_BYTES: usize = 128;

#[derive(Debug, Clone, Copy)]
pub struct RecipeCandidateScope<'a> {
    pub project_id: &'a str,
    pub goal_id: &'a str,
    pub task_id: &'a str,
    pub task_run_id: &'a str,
    pub loop_run_id: &'a str,
}

/// Rebuildable review metadata. No error body, tool arguments or recipe code.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RecipeCandidate {
    pub schema_version: u32,
    pub candidate_id: String,
    pub scope: &'static str,
    pub lifecycle_state: &'static str,
    pub confidence: &'static str,
    pub project_id: String,
    pub goal_id: String,
    pub task_id: String,
    pub task_run_id: String,
    pub loop_run_id: String,
    pub attempt_id: String,
    pub step_id: String,
    pub tool_id: String,
    pub tool_call_id: String,
    pub recipe_ref: String,
    pub lesson_candidate_id: String,
    pub failure_category: FailureCategory,
    pub source_event: RecipeEvidenceRef,
    pub request_event: RecipeEvidenceRef,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RecipeEvidenceRef {
    pub event_id: String,
    pub sequence_no: u64,
}

// Fixed diagnostics keep untrusted payloads and paths out of query errors.
#[derive(Debug, Clone, Copy, Error, PartialEq, Eq)]
pub enum RecipeCandidateError {
    #[error("invalid recipe candidate query")]
    InvalidQuery,
    #[error("complete sealed history unavailable or invalid")]
    HistoryUnavailable,
    #[error("source event not found")]
    SourceNotFound,
    #[error("legacy tool evidence has no task identity; candidate unavailable")]
    MissingTaskIdentity,
    #[error("tool evidence is outside the requested scope")]
    ScopeMismatch,
    #[error("invalid failed-tool evidence")]
    InvalidFailureEvidence,
    #[error("recipe reference missing from tool evidence")]
    MissingRecipeRef,
    #[error("matching tool request evidence unavailable or inconsistent")]
    InvalidRequestEvidence,
}

/// Read a complete bounded snapshot without creating, repairing or appending files.
/// The caller supplies its expected scope and an exact persisted failure event ID.
/// Only the log supplies candidate facts. Legacy missing identity is never inferred.
pub fn project_recipe_candidate(
    events_path: &Path,
    scope: RecipeCandidateScope<'_>,
    source_event_id: &str,
) -> Result<RecipeCandidate, RecipeCandidateError> {
    use RecipeCandidateError::*;
    if [
        scope.project_id,
        scope.goal_id,
        scope.task_id,
        scope.task_run_id,
        scope.loop_run_id,
    ]
    .iter()
    .any(|value| !valid_identifier(value, MAX_ID_BYTES))
        || source_event_id.is_empty()
        || source_event_id.len() > 512
    {
        return Err(InvalidQuery);
    }
    let parent = AuditParent::open(events_path, false)
        .map_err(|_| HistoryUnavailable)?
        .ok_or(HistoryUnavailable)?;
    let mut file = parent
        .open_read()
        .map_err(|_| HistoryUnavailable)?
        .ok_or(HistoryUnavailable)?;
    let events = sealed_events_allow_empty(&mut file).ok_or(HistoryUnavailable)?;
    let mut ids = HashMap::new();
    if events.iter().any(|event| {
        event.event_id.trim().is_empty() || ids.insert(event.event_id.as_str(), event).is_some()
    }) {
        return Err(HistoryUnavailable);
    }
    let failure = ids.get(source_event_id).copied().ok_or(SourceNotFound)?;
    if failure.event_type != "tool_call_failed" {
        return Err(InvalidFailureEvidence);
    }
    validate_scope(failure, scope)?;
    let tool_id = text(&failure.payload, "tool_id").ok_or(InvalidFailureEvidence)?;
    let tool_call_id = text(&failure.payload, "tool_call_id").ok_or(InvalidFailureEvidence)?;
    let step_id = text(&failure.payload, "step_id").ok_or(InvalidFailureEvidence)?;
    let attempt_id = failure
        .attempt_id
        .as_deref()
        .ok_or(InvalidFailureEvidence)?;
    if !valid_identifier(step_id, MAX_ID_BYTES)
        || !valid_identifier(tool_id, MAX_ID_BYTES)
        || !valid_identifier(attempt_id, MAX_ID_BYTES + 64)
        || !has_tool_event_id(&ids, failure, scope.loop_run_id, step_id, "tool_failed")
    {
        return Err(InvalidFailureEvidence);
    }
    let recipe_ref = text(&failure.payload, "recipe_ref").ok_or(MissingRecipeRef)?;
    if !valid_identifier(recipe_ref, MAX_ID_BYTES) {
        return Err(InvalidFailureEvidence);
    }
    let failure_category = match text(&failure.payload, "failure_category") {
        Some("permission") => FailureCategory::Permission,
        Some("tool") => FailureCategory::Tool,
        Some("timeout") => FailureCategory::Timeout,
        _ => return Err(InvalidFailureEvidence),
    };
    let lesson = &failure.payload["lesson_candidate"];
    let lesson_id = text(lesson, "candidate_id").ok_or(InvalidFailureEvidence)?;
    let sources = lesson["source_event_ids"]
        .as_array()
        .ok_or(InvalidFailureEvidence)?;
    if lesson_id != format!("{tool_call_id}:lesson")
        || text(lesson, "lifecycle_state") != Some("candidate")
        || text(lesson, "confidence") != Some("low")
        || sources.len() != 1
        || sources[0].as_str() != Some(failure.event_id.as_str())
    {
        return Err(InvalidFailureEvidence);
    }
    // Reuse the producer's identity function. IDs remain opaque to callers.
    let mut requests = events.iter().filter(|event| {
        event.event_type == "tool_call_requested"
            && tool_call_identity(
                event.loop_run_id.as_deref().unwrap_or_default(),
                event.sequence_no.unwrap_or_default(),
                text(&event.payload, "step_id").unwrap_or_default(),
                text(&event.payload, "tool_id").unwrap_or_default(),
            )
            .is_ok_and(|id| id == tool_call_id)
    });
    let request = requests.next().ok_or(InvalidRequestEvidence)?;
    if requests.next().is_some() {
        return Err(InvalidRequestEvidence);
    }
    validate_scope(request, scope)?;
    if request.sequence_no >= failure.sequence_no
        || request.attempt_id != failure.attempt_id
        || !has_tool_event_id(&ids, request, scope.loop_run_id, step_id, "tool_requested")
        || text(&request.payload, "step_id") != Some(step_id)
        || text(&request.payload, "tool_id") != Some(tool_id)
        || text(&request.payload, "recipe_ref") != Some(recipe_ref)
        || request
            .payload
            .get("tool_call_id")
            .is_some_and(|id| id.as_str() != Some(tool_call_id))
        || events.iter().any(|event| {
            matches!(
                event.event_type.as_str(),
                "tool_call_failed" | "tool_call_completed"
            ) && event.event_id != failure.event_id
                && text(&event.payload, "tool_call_id") == Some(tool_call_id)
        })
    {
        return Err(InvalidRequestEvidence);
    }
    // The controller may start with an existing attempt, or switch attempts.
    // Bind to the recorded attempt instead of guessing an ID from the run.
    let attempt_event = events
        .iter()
        .rev()
        .find(|event| {
            event.sequence_no < failure.sequence_no
                && event.loop_run_id.as_deref() == Some(scope.loop_run_id)
                && matches!(
                    event.event_type.as_str(),
                    "loop_started"
                        | "model_route_fallback"
                        | "model_recovery_planned"
                        | "model_effect_upgraded"
                        | "markdown_draft_attempt_switched"
                )
        })
        .ok_or(InvalidRequestEvidence)?;
    if attempt_event.sequence_no >= request.sequence_no
        || attempt_event.attempt_id != request.attempt_id
        || !matches_run(attempt_event, scope)
    {
        return Err(InvalidRequestEvidence);
    }
    // Current outcomes carry explicit step and tool-call identity. Historical
    // outcomes without those fields keep the event-ID/next-request delimiter.
    for event in events.iter().filter(|event| {
        event.sequence_no > request.sequence_no
            && (event.loop_run_id.as_deref() == Some(scope.loop_run_id)
                || event.aggregate_id == scope.loop_run_id
                || event.correlation_id == scope.loop_run_id)
            && text(&event.payload, "tool_id").is_none_or(|id| id == tool_id)
    }) {
        if event.event_type == "tool_call_requested"
            && (text(&event.payload, "step_id") == Some(step_id)
                || has_tool_event_id(&ids, event, scope.loop_run_id, step_id, "tool_requested"))
        {
            if event.sequence_no <= failure.sequence_no
                || validate_scope(event, scope).is_err()
                || text(&event.payload, "tool_id") != Some(tool_id)
                || text(&event.payload, "step_id") != Some(step_id)
                || !has_tool_event_id(&ids, event, scope.loop_run_id, step_id, "tool_requested")
            {
                return Err(InvalidRequestEvidence);
            }
            break;
        }
        let outcome = match event.event_type.as_str() {
            "tool_call_completed" => "tool_completed",
            "tool_call_failed" => "tool_failed",
            _ => continue,
        };
        let explicit = event.payload.get("tool_call_id");
        if explicit.is_some() {
            match explicit.and_then(|value| value.as_str()) {
                Some(id) if id == tool_call_id => {
                    if event.event_id != failure.event_id {
                        return Err(InvalidRequestEvidence);
                    }
                }
                Some(_) => continue,
                None => return Err(InvalidRequestEvidence),
            }
            continue;
        }
        let local = event.local_event_id();
        let expected = format!("{step_id}:{outcome}");
        if event.event_id != failure.event_id
            && (text(&event.payload, "step_id") == Some(step_id)
                || local == expected
                || local
                    .strip_prefix("invocation:")
                    .and_then(|rest| rest.split_once(':'))
                    .is_some_and(|(_, id)| id == expected))
        {
            return Err(InvalidRequestEvidence);
        }
    }
    Ok(RecipeCandidate {
        schema_version: 1,
        candidate_id: format!("{lesson_id}:recipe"),
        scope: "project",
        lifecycle_state: "pending_review",
        confidence: "low",
        project_id: scope.project_id.to_owned(),
        goal_id: scope.goal_id.to_owned(),
        task_id: scope.task_id.to_owned(),
        task_run_id: scope.task_run_id.to_owned(),
        loop_run_id: scope.loop_run_id.to_owned(),
        attempt_id: attempt_id.to_owned(),
        step_id: step_id.to_owned(),
        tool_id: tool_id.to_owned(),
        tool_call_id: tool_call_id.to_owned(),
        recipe_ref: recipe_ref.to_owned(),
        lesson_candidate_id: lesson_id.to_owned(),
        failure_category,
        source_event: evidence_ref(failure),
        request_event: evidence_ref(request),
    })
}

fn text<'a>(payload: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    payload[key]
        .as_str()
        .filter(|value| !value.trim().is_empty())
}

fn valid_identifier(value: &str, max_bytes: usize) -> bool {
    (1..=max_bytes).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'))
}

fn has_tool_event_id(
    ids: &HashMap<&str, &EventEnvelope>,
    event: &EventEnvelope,
    run: &str,
    step: &str,
    suffix: &str,
) -> bool {
    let Some(sequence) = event.sequence_no else {
        return false;
    };
    // Replay EventLog::invocation_id using only owners present before this record.
    let prior = |id: &str| ids.get(id).filter(|e| e.sequence_no < event.sequence_no);
    let controller_id = |local: String| match prior(&local) {
        None => Some(local),
        Some(owner) if owner.loop_run_id.as_deref() == Some(run) => None,
        Some(_) => {
            let scoped = format!("@loop:{run}:{local}");
            prior(&scoped).is_none().then_some(scoped)
        }
    };
    controller_id(format!("{step}:{suffix}"))
        .or_else(|| controller_id(format!("invocation:{sequence}:{step}:{suffix}")))
        .as_deref()
        == Some(event.event_id.as_str())
}

fn validate_scope(
    event: &EventEnvelope,
    scope: RecipeCandidateScope<'_>,
) -> Result<(), RecipeCandidateError> {
    use RecipeCandidateError::*;
    if event
        .task_id
        .as_deref()
        .is_none_or(|id| id.trim().is_empty())
    {
        return Err(MissingTaskIdentity);
    }
    if event.task_id.as_deref() != Some(scope.task_id) || !matches_run(event, scope) {
        return Err(ScopeMismatch);
    }
    Ok(())
}

fn matches_run(event: &EventEnvelope, scope: RecipeCandidateScope<'_>) -> bool {
    event.project_id.as_deref() == Some(scope.project_id)
        && event.goal_id.as_deref() == Some(scope.goal_id)
        && event.task_run_id.as_deref() == Some(scope.task_run_id)
        && event.loop_run_id.as_deref() == Some(scope.loop_run_id)
        && event.aggregate_type == "loop_run"
        && event.aggregate_id == scope.loop_run_id
        && event.correlation_id == scope.loop_run_id
        && event.producer == "steerbox-runtime"
        && event.step_id.is_none()
}

fn evidence_ref(event: &EventEnvelope) -> RecipeEvidenceRef {
    RecipeEvidenceRef {
        event_id: event.event_id.clone(),
        // The sealed reader validates a sequence starting at 1 for every record.
        sequence_no: event.sequence_no.expect("sealed event sequence"),
    }
}
