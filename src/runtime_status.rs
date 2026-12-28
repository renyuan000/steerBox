//! Offline, read-only unified status snapshot over existing stores.
//!
//! The snapshot never creates, repairs, locks-for-write, authorizes, or
//! consumes store records. Missing command/approval ledgers are empty sets.

use crate::approval_contract::{
    ApprovalError, ApprovalRecord, ApprovalScope, ApprovalStatus, ApprovalStore,
};
use crate::domain::{AttemptStatus, LoopStatus, PlanExecutionStage, TaskRunStatus};
use crate::event_log::{EventLog, EventLogError};
use crate::execution_query::ExecutionQuery;
use crate::plan_revision_projection::{
    project_plan_revision, PlanRevisionProjectionError, PlanRevisionScope,
};
use crate::runtime_config::RuntimeConfig;
use crate::state_store::{StateStore, StateStoreError};
use crate::user_command_inbox::{
    CommandKind, CommandStatus, UserCommandEntry, UserCommandInbox, UserCommandInboxError,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use thiserror::Error;

/// Version of the serialized status schema.
pub const RUNTIME_STATUS_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Error)]
pub enum RuntimeStatusError {
    #[error("unknown loop_run_id")]
    UnknownLoop(String),
    #[error("loop project identity is missing or mismatched")]
    ProjectMismatch,
    #[error("event log read failed")]
    EventLog(#[from] EventLogError),
    #[error("state projection failed")]
    State(#[from] StateStoreError),
    #[error("execution query failed")]
    Execution(#[from] crate::execution_query::ExecutionQueryError),
    #[error("plan projection failed")]
    Plan(#[from] PlanRevisionProjectionError),
    #[error("command inbox read failed")]
    Commands(#[from] UserCommandInboxError),
    #[error("approval ledger read failed")]
    Approvals(#[from] ApprovalError),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RuntimeStatus {
    pub schema_version: u32,
    pub project_id: String,
    pub captured_at: DateTime<Utc>,
    pub captured_through_sequence: Option<u64>,
    pub loops: Vec<RuntimeStatusLoop>,
    pub commands: Vec<RuntimeStatusCommand>,
    pub approvals: Vec<RuntimeStatusApproval>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RuntimeStatusLoop {
    pub loop_run_id: String,
    pub goal_id: String,
    pub task_run_id: String,
    pub status: LoopStatus,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub event_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task: Option<RuntimeStatusTask>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<RuntimeStatusPlan>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RuntimeStatusTask {
    pub task_run_id: String,
    pub task_id: String,
    pub status: TaskRunStatus,
    pub current_attempt_id: Option<String>,
    pub current_attempt_status: Option<AttemptStatus>,
    pub attempts_count: usize,
    pub goal_revisions_used: u32,
    pub object_version: u64,
    pub heartbeat_at: Option<String>,
    pub started_at: String,
    pub finished_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RuntimeStatusPlan {
    pub plan_id: String,
    pub plan_revision: u64,
    pub goal_revision: u64,
    pub stage: PlanExecutionStage,
    pub object_version: u64,
    pub terminal_sequence: Option<u64>,
    pub verification_sequence: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RuntimeStatusCommand {
    pub command_id: String,
    pub command_kind: CommandKind,
    pub status: CommandStatus,
    pub loop_run_id: String,
    pub task_run_id: String,
    pub requested_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RuntimeStatusApproval {
    pub request_id: String,
    pub task_run_id: String,
    pub tool_id: String,
    pub status: ApprovalStatus,
    pub scope: Option<ApprovalScope>,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
    pub resolved_at: Option<DateTime<Utc>>,
}

impl RuntimeStatus {
    /// Capture one detached read-only snapshot. The stores are only read; no
    /// missing ledger is created and no record is granted, consumed, or fixed.
    pub fn capture(
        config: &RuntimeConfig,
        loop_filter: Option<&str>,
    ) -> Result<Self, RuntimeStatusError> {
        let captured_at = Utc::now();
        // Sealed-history reads never create a parent directory, a missing log,
        // or a write lock. A missing or malformed history is an explicit error.
        let events = EventLog::read_existing(config.events_path())?;
        let captured_through_sequence = events.iter().filter_map(|event| event.sequence_no).max();
        let state = StateStore::rebuild(&events)?;
        let query = ExecutionQuery::from_events(&events)?;

        let mut loops = Vec::new();
        for record in query.list() {
            if record.project_id.as_deref() != Some(config.project_ref.as_str()) {
                return Err(RuntimeStatusError::ProjectMismatch);
            }
            let plan = project_plan_revision(
                &events,
                &PlanRevisionScope {
                    project_id: &config.project_ref,
                    goal_id: &record.goal_id,
                    loop_run_id: &record.loop_run_id,
                    task_run_id: &record.task_run_id,
                },
            )?
            .map(|plan| RuntimeStatusPlan {
                plan_id: plan.plan_id,
                plan_revision: plan.plan_revision,
                goal_revision: plan.goal_revision,
                stage: plan.stage,
                object_version: plan.object_version,
                terminal_sequence: plan
                    .terminal
                    .as_ref()
                    .map(|terminal| terminal.event_sequence),
                verification_sequence: plan
                    .terminal
                    .as_ref()
                    .and_then(|terminal| terminal.verification_sequence),
            });
            let task = state
                .task_run(&record.task_run_id)
                .map(|run| RuntimeStatusTask {
                    task_run_id: run.task_run_id.clone(),
                    task_id: run.task_id.clone(),
                    status: run.status,
                    current_attempt_id: run.current_attempt_id.clone(),
                    current_attempt_status: run
                        .current_attempt_id
                        .as_deref()
                        .and_then(|attempt_id| run.attempt(attempt_id))
                        .map(|attempt| attempt.status),
                    attempts_count: run.attempts.len(),
                    goal_revisions_used: run.budget.goal_revisions_used,
                    object_version: run.object_version,
                    heartbeat_at: run.heartbeat_at.clone(),
                    started_at: run.started_at.clone(),
                    finished_at: run.finished_at.clone(),
                });
            loops.push(RuntimeStatusLoop {
                loop_run_id: record.loop_run_id,
                goal_id: record.goal_id,
                task_run_id: record.task_run_id,
                status: record.status,
                started_at: record.started_at,
                finished_at: record.finished_at,
                event_count: record.event_count,
                task,
                plan,
            });
        }
        loops.sort_by(|left, right| left.loop_run_id.cmp(&right.loop_run_id));

        let selected_task_run_id = if let Some(loop_run_id) = loop_filter {
            let selected = loops
                .iter()
                .position(|loop_status| loop_status.loop_run_id == loop_run_id)
                .ok_or_else(|| RuntimeStatusError::UnknownLoop(loop_run_id.to_owned()))?;
            let task_run_id = loops[selected].task_run_id.clone();
            loops.retain(|loop_status| loop_status.loop_run_id == loop_run_id);
            Some(task_run_id)
        } else {
            None
        };

        let mut commands = active_commands(config, loop_filter)?;
        commands.sort_by(|left, right| {
            (left.requested_at.as_str(), left.command_id.as_str())
                .cmp(&(right.requested_at.as_str(), right.command_id.as_str()))
        });

        let mut approvals =
            effective_approvals(config, selected_task_run_id.as_deref(), captured_at)?;
        approvals.sort_by(|left, right| {
            (left.created_at, left.request_id.as_str())
                .cmp(&(right.created_at, right.request_id.as_str()))
        });

        Ok(Self {
            schema_version: RUNTIME_STATUS_SCHEMA_VERSION,
            project_id: config.project_ref.clone(),
            captured_at,
            captured_through_sequence,
            loops,
            commands,
            approvals,
        })
    }
}

fn active_commands(
    config: &RuntimeConfig,
    loop_filter: Option<&str>,
) -> Result<Vec<RuntimeStatusCommand>, RuntimeStatusError> {
    let inbox = UserCommandInbox::open(config.commands_path());
    let mut latest: BTreeMap<String, UserCommandEntry> = BTreeMap::new();
    for entry in inbox.read_all()? {
        latest.insert(entry.command.command_id.clone(), entry);
    }
    let mut commands = Vec::new();
    for entry in latest.into_values() {
        let command = &entry.command;
        if command.project_id != config.project_ref {
            continue;
        }
        if loop_filter.is_some_and(|loop_run_id| command.loop_run_id != loop_run_id) {
            continue;
        }
        if !matches!(
            entry.status,
            CommandStatus::Pending | CommandStatus::Classified | CommandStatus::WaitingHuman
        ) {
            continue;
        }
        commands.push(RuntimeStatusCommand {
            command_id: command.command_id.clone(),
            command_kind: command.command_kind,
            status: entry.status,
            loop_run_id: command.loop_run_id.clone(),
            task_run_id: command.task_run_id.clone(),
            requested_at: command.requested_at.clone(),
            updated_at: entry.updated_at.clone(),
        });
    }
    Ok(commands)
}

fn effective_approval_status(
    record: &ApprovalRecord,
    captured_at: DateTime<Utc>,
) -> Option<ApprovalStatus> {
    match (record.status, record.resolved_at) {
        (ApprovalStatus::Pending, None) => (record.request.created_at <= captured_at
            && captured_at < record.request.expires_at)
            .then_some(ApprovalStatus::Pending),
        (ApprovalStatus::Approved, Some(resolved_at)) => (record.request.created_at <= resolved_at
            && resolved_at <= captured_at
            && captured_at < record.request.expires_at)
            .then_some(ApprovalStatus::Approved),
        _ => None,
    }
}

fn effective_approvals(
    config: &RuntimeConfig,
    task_run_id: Option<&str>,
    captured_at: DateTime<Utc>,
) -> Result<Vec<RuntimeStatusApproval>, RuntimeStatusError> {
    let mut approvals = Vec::new();
    for record in ApprovalStore::inspect(config.approvals_path())? {
        if record.request.project_id != config.project_ref {
            continue;
        }
        if task_run_id.is_some_and(|task| record.request.task_run_id != task) {
            continue;
        }
        let Some(status) = effective_approval_status(&record, captured_at) else {
            continue;
        };
        approvals.push(RuntimeStatusApproval {
            request_id: record.request.request_id.clone(),
            task_run_id: record.request.task_run_id.clone(),
            tool_id: record.request.tool_id.clone(),
            status,
            scope: record.scope,
            created_at: record.request.created_at,
            expires_at: record.request.expires_at,
            resolved_at: record.resolved_at,
        });
    }
    Ok(approvals)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration, TimeZone};

    fn record(
        status: ApprovalStatus,
        created_at: DateTime<Utc>,
        resolved_at: Option<DateTime<Utc>>,
        expires_at: DateTime<Utc>,
    ) -> ApprovalRecord {
        ApprovalRecord {
            request: crate::approval_contract::ApprovalRequest {
                request_id: "request".into(),
                project_id: "project".into(),
                session_id: "session".into(),
                task_run_id: "task".into(),
                tool_id: "tool".into(),
                capability: "capability".into(),
                data_class: "metadata_only".into(),
                summary: "summary".into(),
                created_at,
                expires_at,
            },
            status,
            scope: (status == ApprovalStatus::Approved).then_some(ApprovalScope::Task),
            resolved_at,
        }
    }

    #[test]
    fn approval_effective_status_enforces_creation_resolution_and_expiry_bounds() {
        let now = Utc.with_ymd_and_hms(2026, 1, 1, 12, 0, 0).unwrap();
        let past = now - Duration::hours(1);
        let future = now + Duration::hours(1);

        let pending = record(ApprovalStatus::Pending, past, None, future);
        assert_eq!(
            effective_approval_status(&pending, now),
            Some(ApprovalStatus::Pending)
        );
        assert_eq!(
            effective_approval_status(&pending, future),
            None,
            "expiry is exclusive"
        );
        assert_eq!(
            effective_approval_status(&record(ApprovalStatus::Pending, now, None, future), now),
            Some(ApprovalStatus::Pending)
        );
        assert_eq!(
            effective_approval_status(&record(ApprovalStatus::Pending, future, None, future), now),
            None,
            "future creation is not visible"
        );
        assert_eq!(
            effective_approval_status(
                &record(ApprovalStatus::Pending, past, Some(past), future),
                now
            ),
            None,
            "pending must not carry a resolution"
        );

        let approved = record(ApprovalStatus::Approved, past, Some(now), future);
        assert_eq!(
            effective_approval_status(&approved, now),
            Some(ApprovalStatus::Approved)
        );
        assert_eq!(
            effective_approval_status(
                &record(ApprovalStatus::Approved, past, Some(past), future),
                now
            ),
            Some(ApprovalStatus::Approved)
        );
        assert_eq!(
            effective_approval_status(
                &record(ApprovalStatus::Approved, past, Some(future), future),
                now
            ),
            None,
            "future resolution is not visible"
        );
        assert_eq!(
            effective_approval_status(&record(ApprovalStatus::Approved, past, None, future), now),
            None,
            "approved requires a resolution timestamp"
        );
        assert_eq!(
            effective_approval_status(
                &record(ApprovalStatus::Approved, future, Some(now), future),
                now
            ),
            None,
            "creation must precede resolution"
        );
    }
}
