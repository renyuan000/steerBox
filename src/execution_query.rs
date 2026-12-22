use crate::domain::{EventEnvelope, LoopStatus};
use crate::event_log::{EventLog, EventLogError};
use crate::state_store::{StateStore, StateStoreError};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use thiserror::Error;

mod markdown;
pub use markdown::{
    diagnose_failed_markdown, provider_markdown_summary, verify_markdown_artifact,
    MarkdownArtifactReport, MarkdownArtifactStatus, MarkdownEvidenceCounts, MarkdownEvidenceRefs,
    MarkdownFailure, MarkdownFeedbackStatus, MarkdownResultStatus, MarkdownSummaryError,
    MarkdownVerificationStatus, MarkdownVerifiedArtifactRefs, ProviderMarkdownSummary,
};
pub(crate) use markdown::{repair_budget, repair_slot};

/// Placement of an event in the detached execution surface.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionEventSurface {
    Current,
    LogOnly,
}

/// Safe event metadata for history views. Payloads are intentionally omitted.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExecutionEventRecord {
    pub loop_run_id: String,
    pub event_id: String,
    pub sequence_no: Option<u64>,
    pub event_type: String,
    pub occurred_at: String,
    pub surface: ExecutionEventSurface,
    /// Only positive observations are recorded. Absence includes unknown models.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reported_model_differs: Option<bool>,
}

/// Detached identity and current state for one logical loop execution.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExecutionRecord {
    pub loop_run_id: String,
    pub project_id: Option<String>,
    pub goal_id: String,
    pub task_run_id: String,
    pub status: LoopStatus,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub manual_takeover: bool,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub event_count: usize,
    pub captured_through_sequence: Option<u64>,
}

/// One detached observation of an execution's current model-facing history surface.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExecutionSurfaceSnapshot {
    pub execution: ExecutionRecord,
    pub captured_through_seq: Option<u64>,
    pub events: Vec<ExecutionEventRecord>,
}

/// A bounded page over one detached execution snapshot.
/// `offset` and `limit` are snapshot-local positions, not a live cursor.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExecutionEventPage {
    pub loop_run_id: String,
    pub offset: usize,
    pub limit: usize,
    pub total: usize,
    pub has_more: bool,
    pub events: Vec<ExecutionEventRecord>,
}

#[derive(Debug, Error)]
pub enum ExecutionQueryError {
    #[error("execution state projection failed: {0}")]
    State(#[from] StateStoreError),
    #[error("execution event log read failed: {0}")]
    EventLog(#[from] EventLogError),
}

/// Read-only, detached query boundary over an immutable event observation.
/// It never returns event payloads and does not subscribe to future writes.
#[derive(Debug, Clone)]
pub struct ExecutionQuery {
    snapshots: BTreeMap<String, ExecutionSurfaceSnapshot>,
}

impl ExecutionQuery {
    pub fn from_events(events: &[EventEnvelope]) -> Result<Self, ExecutionQueryError> {
        let state = StateStore::rebuild(events)?;
        let mut snapshots = BTreeMap::new();
        for run in state.loops() {
            let execution = ExecutionRecord {
                loop_run_id: run.loop_run_id.clone(),
                project_id: None,
                goal_id: run.goal_id.clone(),
                task_run_id: run.task_run_id.clone(),
                status: run.status,
                manual_takeover: run.manual_takeover,
                started_at: run.started_at.clone(),
                finished_at: run.finished_at.clone(),
                event_count: 0,
                captured_through_sequence: None,
            };
            snapshots.insert(
                run.loop_run_id.clone(),
                ExecutionSurfaceSnapshot {
                    execution,
                    captured_through_seq: None,
                    events: Vec::new(),
                },
            );
        }
        // Resolve bindings after rebuild so earlier metadata for a later start
        // remains visible. Retain only the fields exposed by history queries.
        for event in events {
            let Some(snapshot) = event_loop_run_id(event).and_then(|id| snapshots.get_mut(id))
            else {
                continue;
            };
            let record = &mut snapshot.execution;
            if record.project_id.is_none() {
                record.project_id.clone_from(&event.project_id);
            }
            record.captured_through_sequence =
                record.captured_through_sequence.max(event.sequence_no);
            snapshot.captured_through_seq = record.captured_through_sequence;
            snapshot
                .events
                .push(ExecutionEventRecord::project(&record.loop_run_id, event));
            record.event_count = snapshot.events.len();
        }
        Ok(Self { snapshots })
    }

    pub fn from_event_log(log: &EventLog) -> Result<Self, ExecutionQueryError> {
        Self::from_events(&log.read_all()?)
    }

    pub fn list(&self) -> Vec<ExecutionRecord> {
        self.snapshots
            .values()
            .map(|snapshot| snapshot.execution.clone())
            .collect()
    }

    pub fn record(&self, loop_run_id: &str) -> Option<ExecutionRecord> {
        Some(self.snapshots.get(loop_run_id)?.execution.clone())
    }

    pub fn surface_snapshot(&self, loop_run_id: &str) -> Option<ExecutionSurfaceSnapshot> {
        self.snapshots.get(loop_run_id).cloned()
    }

    pub fn events_page(
        &self,
        loop_run_id: &str,
        offset: usize,
        limit: usize,
    ) -> Option<ExecutionEventPage> {
        let all_events = &self.snapshots.get(loop_run_id)?.events;
        let total = all_events.len();
        let start = offset.min(total);
        let end = start.saturating_add(limit).min(total);
        let events = all_events[start..end].to_vec();
        let has_more = limit != 0 && end < total;

        Some(ExecutionEventPage {
            loop_run_id: loop_run_id.to_owned(),
            offset,
            limit,
            total,
            has_more,
            events,
        })
    }
}

impl ExecutionEventRecord {
    fn project(loop_run_id: &str, event: &EventEnvelope) -> Self {
        Self {
            loop_run_id: loop_run_id.to_owned(),
            event_id: event.event_id.clone(),
            sequence_no: event.sequence_no,
            event_type: event.event_type.clone(),
            occurred_at: event.occurred_at.clone(),
            reported_model_differs: (event.event_type == "model_quality_assessed"
                && event
                    .payload
                    .get("reported_model_differs")
                    .and_then(|v| v.as_bool())
                    == Some(true))
            .then_some(true),
            surface: if is_current_surface_event(&event.event_type) {
                ExecutionEventSurface::Current
            } else {
                ExecutionEventSurface::LogOnly
            },
        }
    }
}

fn event_loop_run_id(event: &EventEnvelope) -> Option<&str> {
    event
        .loop_run_id
        .as_deref()
        .or_else(|| {
            event
                .payload
                .get("loop_run_id")
                .and_then(serde_json::Value::as_str)
        })
        .or_else(|| (event.aggregate_type == "loop_run").then_some(event.aggregate_id.as_str()))
}

fn is_current_surface_event(event_type: &str) -> bool {
    matches!(
        event_type,
        "loop_started"
            | "loop_completed"
            | "loop_failed"
            | "loop_paused"
            | "human_takeover_requested"
            | "loop_resumed"
            | "loop_cancelled"
            | "step_started"
            | "step_completed"
            | "step_failed"
            | "model_call_started"
            | "model_call_completed"
            | "model_call_draft_rejected"
            | "model_call_verification_failed"
            | "model_call_failed"
            | "model_quality_assessed"
            | "model_effect_upgraded"
            | "model_adaptation_stopped"
            | "tool_call_requested"
            | "tool_call_completed"
            | "tool_call_failed"
            | "policy_decision"
            | "human_intervention_required"
            | "user_command_received"
            | "user_command_applied"
            | "checkpoint_created"
            | "verification_completed"
    )
}
