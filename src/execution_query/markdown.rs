use crate::audit_store::{
    read_jsonl, CheckpointWithIntent, RecoveryCheckpoint, SideEffectAuditStatus, SideEffectLedger,
    SideEffectRecord, TraceStore,
};
use crate::domain::{
    AttemptReason, AttemptStatus, EventEnvelope, LoopStatus, PlanExecutionStage, TaskRun,
    TaskRunStatus, ToolCallRecord,
};
use crate::model_call_store::ModelCallStore;
use crate::model_contracts::{ModelCallFailureRecord, ModelCallRecord};
use crate::reported_token_budget::ReportedTokenBudget;
use crate::runtime_config::RuntimeConfig;
use crate::state_store::StateStore;
use crate::tool_registry::SideEffectClass;
use crate::workspace_edit::{check_markdown_link_targets, safe_relative_path};
use crate::workspace_read::{
    read_single_link_regular_bounded, workspace_content_hash, MAX_WORKSPACE_VERIFICATION_BYTES,
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::path::{Component, Path};
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MarkdownResultStatus {
    Success,
    Partial,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MarkdownVerificationStatus {
    Passed,
    Failed,
    Unconfirmed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MarkdownFeedbackStatus {
    Pending,
    Completed,
    Failed,
    Skipped,
    Unconfirmed,
}

/// Counts of audit rows, including started and terminal rows for each tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MarkdownEvidenceCounts {
    pub policy: usize,
    pub route: usize,
    pub tools: usize,
    pub trace: usize,
    pub checkpoint: usize,
    pub effects: usize,
}

/// Positions in the current append-only logs. Row numbers count nonblank
/// records from one before filtering. Presence does not certify success.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct MarkdownEvidenceRefs {
    pub event_sequences: Vec<u64>,
    pub model_rows: Vec<usize>,
    pub failure_rows: Vec<usize>,
    pub tool_rows: Vec<usize>,
    pub trace_rows: Vec<usize>,
    pub checkpoint_rows: Vec<usize>,
    pub side_effect_rows: Vec<usize>,
}

fn matching_rows<T>(records: &[T], matches: impl Fn(&T) -> bool) -> Vec<usize> {
    records
        .iter()
        .enumerate()
        .filter_map(|(i, row)| matches(row).then_some(i + 1))
        .collect()
}

/// Historical evidence positions only, not a fresh workspace verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MarkdownVerifiedArtifactRefs {
    pub verification_sequence: u64,
    pub outcome_sequence: u64,
    pub tool_started_row: usize,
    pub tool_completed_row: usize,
    pub artifact_checkpoint_row: usize,
}

/// Historical evidence only. The current workspace may already have changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MarkdownFailure {
    pub stage: &'static str,
    pub reason: &'static str,
    pub missing_local_links: u64,
    pub write_recorded: bool,
    pub next_step: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProviderMarkdownSummary {
    pub status: MarkdownResultStatus,
    pub loop_status: LoopStatus,
    /// Cancellation warning only. Absence does not authorize replay or prove rollback.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub side_effect_state: Option<&'static str>,
    pub plan_stage: Option<PlanExecutionStage>,
    pub verification_status: MarkdownVerificationStatus,
    pub verification_sequence: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verified_artifact: Option<MarkdownVerifiedArtifactRefs>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure: Option<MarkdownFailure>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub feedback_status: Option<MarkdownFeedbackStatus>,
    pub evidence: MarkdownEvidenceCounts,
    pub refs: MarkdownEvidenceRefs,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum MarkdownSummaryError {
    #[error("explicit loop and task run identities are required")]
    InvalidIdentity,
    #[error("inconsistent execution history")]
    InconsistentHistory,
    #[error("execution evidence could not be read")]
    UnreadableEvidence,
}

const EDIT: &str = "edit_markdown";
const VERIFY: &str = "markdown_link_check";

// The non-writing call precedes the edit for correction, but follows it for feedback.
enum WriteSequence<'a> {
    Single,
    Repair,
    Feedback(&'a ModelCallRecord),
    Corrected(&'a ModelCallRecord),
}

// A replayable budget can start with nonzero counters. Check the actual
// charges against the independent call journal, not just the final totals.
fn recorded_write_matches(
    task: &TaskRun,
    events: &[EventEnvelope],
    edit: &ModelCallRecord,
    sequence: WriteSequence<'_>,
) -> bool {
    let inherited = usize::from(matches!(sequence, WriteSequence::Repair));
    let (first, second, step, verification) = match sequence {
        WriteSequence::Single | WriteSequence::Repair => {
            (edit, None, "step-1", "step-1:verification")
        }
        WriteSequence::Feedback(observer) => {
            (edit, Some(observer), "step-1", "step-1:verification")
        }
        WriteSequence::Corrected(proposal) => {
            (proposal, Some(edit), "step-2", "step-2:verification")
        }
    };
    let switched = first.model_id != edit.model_id;
    let (initial, writer) = match task.attempts.as_slice() {
        [only] if !switched => (only, only),
        [parent, child]
            if switched
                && parent.status == AttemptStatus::Failed
                && parent.verification_status == "markdown_draft_rejected"
                && child.reason == AttemptReason::Retry
                && child.parent_attempt_id.as_ref() == Some(&parent.attempt_id) =>
        {
            (parent, child)
        }
        _ => return false,
    };
    let count = 1 + u32::from(second.is_some());
    let tools = events
        .iter()
        .filter(|e| e.event_type == "task_run_tool_call_consumed")
        .map(|e| {
            (
                e.attempt_id.as_ref(),
                e.payload["step_id"].as_str(),
                e.payload["tool_id"].as_str(),
            )
        });
    let mut charges = events
        .iter()
        .filter(|e| e.event_type == "task_run_model_step_consumed");
    let mut starts = events
        .iter()
        .filter(|e| e.event_type == "model_call_started");
    let tokens = task.reported_token_budget();
    if tokens.is_some_and(|b| b.records().len() != inherited + count as usize) {
        return false;
    }
    for (i, call) in std::iter::once(first).chain(second).enumerate() {
        let attempt = if i == 0 { initial } else { writer };
        let (Some(charge), Some(start)) = (charges.next(), starts.next()) else {
            return false;
        };
        // A continuing attempt keeps the route and pack of its first call.
        if (i == 0 || switched)
            && (attempt.route_decision_id.as_ref() != Some(&call.route_decision_id)
                || attempt.resolved_prompt_pack_id.as_ref() != Some(&call.resolved_prompt_pack_id))
        {
            return false;
        }
        if charge.attempt_id.as_ref() != Some(&attempt.attempt_id)
            || start.attempt_id.as_ref() != Some(&attempt.attempt_id)
            || charge.sequence_no >= start.sequence_no
            || charge.payload["model_call_id"] != call.model_call_id
            || start.payload["model_call_id"] != call.model_call_id
            || start.payload["reported_token_limit"].as_u64()
                != tokens.map(ReportedTokenBudget::limit)
            || tokens.is_some_and(|b| {
                b.records().get(inherited + i).is_none_or(|usage| {
                    usage.model_call_id() != call.model_call_id
                        || usage.input_tokens() != call.input_tokens
                        || usage.output_tokens() != call.output_tokens
                })
            })
        {
            return false;
        }
    }
    starts.next().is_none()
        && charges.next().is_none()
        && task.task_id == edit.task_id
        && task.verification_status == edit.verification_status
        && initial.reason == AttemptReason::Initial
        && task.budget.steps_used == count
        && task.budget.model_calls_used == count
        && task.budget.tool_calls_used == edit.tool_call_count
        && tools.eq([
            (Some(&writer.attempt_id), Some(step), Some(EDIT)),
            (Some(&writer.attempt_id), Some(verification), Some(VERIFY)),
        ])
}

fn cancellation_effect_uncertain(events: &[EventEnvelope], effects: &[SideEffectRecord]) -> bool {
    use SideEffectAuditStatus::{Planned, Started, Uncertain, Unknown};

    if events.iter().any(|e| {
        matches!(
            e.event_type.as_str(),
            "workspace_recovery_required" | "side_effect_uncertain"
        )
    }) {
        return true;
    }
    // The caller already scoped rows to one loop and goal. Match the raw write
    // chains in recovery_input/effects.rs: audit_status folds verification_failed into failed.
    let mut chains = std::collections::HashMap::new();
    for row in effects {
        let tool = row.tool_id.as_str();
        if !matches!(tool, EDIT | "edit_source" | "restore_workspace_snapshot") {
            // Read-only tools can reuse a step and record only terminal rows.
            if matches!(row.audit_status(), Planned | Started | Uncertain | Unknown) {
                return true;
            }
            continue;
        }
        if SideEffectClass::from_audit_label(&row.class) != SideEffectClass::WorkspaceWrite {
            return true;
        }
        let (owner, states) = chains
            .entry(row.side_effect_id.as_str())
            .or_insert_with(|| (tool, Vec::new()));
        if *owner != tool || states.len() == 3 {
            return true;
        }
        states.push(row.status.as_str());
    }
    let mut edits = std::collections::HashSet::new();
    for (id, (tool, states)) in chains {
        match (tool, states.as_slice()) {
            (
                EDIT,
                ["started", "completed" | "failed"]
                | ["started", "completed", "verification_failed"],
            ) => {
                edits.insert(id);
            }
            ("edit_source", ["started", "completed" | "failed"])
            | (
                "restore_workspace_snapshot",
                ["planned", "started", "completed" | "failed" | "blocked"],
            ) => {}
            // Legacy terminal-only rows never satisfy an edit start.
            (EDIT | "restore_workspace_snapshot", ["completed" | "failed" | "blocked"]) => {}
            _ => return true,
        }
    }
    events.iter().any(|e| {
        e.event_type == "model_action_started"
            && e.payload["tool_id"] == EDIT
            && e.local_event_id()
                .strip_suffix(":action_started")
                .is_none_or(|step| !edits.remove(format!("{step}:side-effect").as_str()))
    }) || !edits.is_empty()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MarkdownArtifactStatus {
    InsufficientEvidence,
    PathMismatch,
    Unavailable,
    ContentChanged,
    LinksFailed,
    MatchesCheckpoint,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MarkdownArtifactReport {
    pub verified: bool,
    pub history_status: MarkdownResultStatus,
    pub verification_sequence: Option<u64>,
    pub artifact_status: MarkdownArtifactStatus,
    pub content_hash_matches: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_root_matches: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remaining_reported_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repair_slot_occupied: Option<bool>,
    pub missing_local_links: Option<usize>,
}

// Keep the target private and tied to the same history read as the summary.
struct MarkdownHistory {
    summary: ProviderMarkdownSummary,
    target: Option<(String, String)>,
    failed_target: Option<(String, String)>,
    failed_root_hash: Option<String>,
    failed_budget: Option<ReportedTokenBudget>,
    owner: (String, String),
}

pub(crate) fn repair_slot(events: &Path, parent: &str) -> std::path::PathBuf {
    let key = Sha256::digest(parent.as_bytes());
    events.with_file_name(format!("markdown-repair-parent-{key:x}.claim"))
}

fn slot_occupied(config: &RuntimeConfig, parent: &str) -> Result<bool, MarkdownSummaryError> {
    // Even an incomplete file or dangling link blocks exclusive creation.
    match repair_slot(&config.events_path(), parent).symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(MarkdownSummaryError::UnreadableEvidence),
    }
}

pub(crate) fn repair_budget(
    config: &RuntimeConfig,
    parent: (&str, &str),
    owner: (&str, &str),
    workspace: &Path,
    relative: &str,
    source: &str,
) -> Option<ReportedTokenBudget> {
    let history = markdown_history(config, parent.0, parent.1).ok()??;
    let (_, expected) = history.failed_target.as_ref()?;
    if history.owner.0 != owner.0
        || history.owner.1 != owner.1
        || workspace_content_hash(relative, source.as_bytes()) != *expected
        || slot_occupied(config, parent.0).ok()?
    {
        return None;
    }
    let report = history.inspect(workspace, relative, true);
    if report.artifact_status != MarkdownArtifactStatus::LinksFailed
        || report.workspace_root_matches != Some(true)
        || report.remaining_reported_tokens? == 0
    {
        return None;
    }
    history.failed_budget
}

/// Check the caller-selected workspace, not the identity of the original root.
/// The sequence refers to the historical verification; no new event is emitted.
pub fn verify_markdown_artifact(
    config: &RuntimeConfig,
    loop_run_id: &str,
    task_run_id: &str,
    workspace: &Path,
    relative: &str,
) -> Result<MarkdownArtifactReport, MarkdownSummaryError> {
    let history = markdown_history(config, loop_run_id, task_run_id)?
        .ok_or(MarkdownSummaryError::InvalidIdentity)?;
    Ok(history.inspect(workspace, relative, false))
}

/// Inspect the current bytes and links of an audited failed write.
pub fn diagnose_failed_markdown(
    config: &RuntimeConfig,
    loop_run_id: &str,
    task_run_id: &str,
    workspace: &Path,
    relative: &str,
) -> Result<MarkdownArtifactReport, MarkdownSummaryError> {
    let history = markdown_history(config, loop_run_id, task_run_id)?
        .ok_or(MarkdownSummaryError::InvalidIdentity)?;
    let mut report = history.inspect(workspace, relative, true);
    if history.failed_target.is_some() {
        let occupied = slot_occupied(config, loop_run_id)?;
        report.repair_slot_occupied = Some(occupied);
        if occupied {
            report.remaining_reported_tokens = None;
        }
    }
    Ok(report)
}

impl MarkdownHistory {
    fn inspect(&self, workspace: &Path, relative: &str, failed: bool) -> MarkdownArtifactReport {
        use MarkdownArtifactStatus as Status;
        let mut report = MarkdownArtifactReport {
            verified: false,
            history_status: self.summary.status,
            verification_sequence: self.summary.verification_sequence,
            artifact_status: Status::InsufficientEvidence,
            content_hash_matches: None,
            workspace_root_matches: None,
            remaining_reported_tokens: None,
            repair_slot_occupied: None,
            missing_local_links: None,
        };
        let target = match (failed, self.summary.status) {
            (true, MarkdownResultStatus::Failed) => &self.failed_target,
            (false, MarkdownResultStatus::Success) => &self.target,
            _ => return report,
        };
        let Some((recorded, expected)) = target else {
            return report;
        };
        if recorded != relative
            || !workspace.is_absolute()
            || workspace.parent().is_none()
            || workspace.components().any(|c| c == Component::ParentDir)
            || safe_relative_path(relative).as_deref() != Some(relative)
            || relative.chars().any(char::is_control)
            || !(relative.ends_with(".md") || relative.ends_with(".markdown"))
        {
            report.artifact_status = Status::PathMismatch;
            return report;
        }
        let path = workspace.join(relative);
        report.artifact_status = Status::Unavailable;
        let Ok(bytes) = read_single_link_regular_bounded(&path, MAX_WORKSPACE_VERIFICATION_BYTES)
        else {
            return report;
        };
        let matches = workspace_content_hash(relative, &bytes) == *expected;
        #[cfg(unix)]
        if failed {
            use std::os::unix::fs::MetadataExt;
            report.workspace_root_matches = self.failed_root_hash.as_ref().and_then(|recorded| {
                let metadata = workspace.metadata().ok()?;
                let canonical = workspace.canonicalize().ok()?;
                let actual = crate::workspace_read::workspace_root_hash(
                    &canonical,
                    metadata.dev(),
                    metadata.ino(),
                );
                Some(&actual == recorded)
            });
        }
        report.content_hash_matches = Some(matches);
        if !matches {
            report.artifact_status = Status::ContentChanged;
            return report;
        }
        let Ok(content) = std::str::from_utf8(&bytes) else {
            return report;
        };
        let links = check_markdown_link_targets(workspace, &path, content);
        report.missing_local_links = Some(links.missing_links.len());
        if failed && report.workspace_root_matches == Some(true) {
            report.remaining_reported_tokens = self
                .failed_budget
                .as_ref()
                .map(|budget| budget.limit().saturating_sub(budget.known_total_tokens()));
        }
        report.verified = links.passed && !failed;
        report.artifact_status = if links.passed {
            Status::MatchesCheckpoint
        } else {
            Status::LinksFailed
        };
        report
    }
}

/// Read a detached observation without opening writers or creating lock files.
/// A loop ID must identify a unique start before linking task-less audit rows.
pub fn provider_markdown_summary(
    config: &RuntimeConfig,
    loop_run_id: &str,
    task_run_id: &str,
) -> Result<Option<ProviderMarkdownSummary>, MarkdownSummaryError> {
    Ok(markdown_history(config, loop_run_id, task_run_id)?.map(|history| history.summary))
}

fn markdown_history(
    config: &RuntimeConfig,
    loop_run_id: &str,
    task_run_id: &str,
) -> Result<Option<MarkdownHistory>, MarkdownSummaryError> {
    use MarkdownSummaryError::UnreadableEvidence;
    if loop_run_id.trim().is_empty() || task_run_id.trim().is_empty() {
        return Err(MarkdownSummaryError::InvalidIdentity);
    }
    let history: Vec<EventEnvelope> =
        read_jsonl(config.events_path()).map_err(|_| UnreadableEvidence)?;
    // Only the requested run can resolve a parent. Never follow a second link,
    // inspect live files, or grant a new repair when checking an existing claim.
    let parent_ids = history.iter().find_map(|e| {
        if e.event_type != "markdown_repair_claimed"
            || e.loop_run_id.as_deref() != Some(loop_run_id)
            || e.task_run_id.as_deref() != Some(task_run_id)
        {
            return None;
        }
        let run = e.payload["parent_loop_run_id"].as_str()?;
        let task = e.payload["parent_task_run_id"].as_str()?;
        (run != loop_run_id && task != task_run_id).then_some((run, task))
    });
    let parent = if let Some((run, task)) = parent_ids {
        match history_for_run(config, &history, run, task, HistoryScope::ClaimedParent) {
            Ok(parent) => parent,
            Err(UnreadableEvidence) => return Err(UnreadableEvidence),
            Err(_) => None,
        }
    } else {
        None
    };
    history_for_run(
        config,
        &history,
        loop_run_id,
        task_run_id,
        HistoryScope::Query(parent.as_ref()),
    )
}

enum HistoryScope<'a> {
    Query(Option<&'a MarkdownHistory>),
    ClaimedParent,
}

fn claims_parent(e: &EventEnvelope, run: &str, task: &str) -> bool {
    let parent = match e.event_type.as_str() {
        "markdown_repair_claimed" => &e.payload,
        "task_run_started" => &e.payload["repair"],
        _ => return false,
    };
    parent["parent_loop_run_id"] == run || parent["parent_task_run_id"] == task
}

fn history_for_run(
    config: &RuntimeConfig,
    history: &[EventEnvelope],
    loop_run_id: &str,
    task_run_id: &str,
    scope: HistoryScope<'_>,
) -> Result<Option<MarkdownHistory>, MarkdownSummaryError> {
    use MarkdownSummaryError::{InconsistentHistory, UnreadableEvidence};
    let mut starts = history.iter().filter(|e| {
        e.event_type == "loop_started" && e.loop_run_id.as_deref() == Some(loop_run_id)
    });
    let Some(start) = starts.next() else {
        return Ok(None);
    };
    if starts.next().is_some() {
        return Err(InconsistentHistory);
    }
    if start.task_run_id.as_deref() != Some(task_run_id) {
        return Ok(None);
    }
    let project = start
        .project_id
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .ok_or(InconsistentHistory)?;
    let goal = start
        .goal_id
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .ok_or(InconsistentHistory)?;
    let in_scope = |e: &EventEnvelope| {
        e.loop_run_id.as_deref() == Some(loop_run_id)
            && e.task_run_id.as_deref() == Some(task_run_id)
            && e.project_id.as_deref() == Some(project)
            && e.goal_id.as_deref() == Some(goal)
    };
    let events: Vec<_> = history.iter().filter(|e| in_scope(e)).cloned().collect();
    // Do not mistake lifecycle records dropped by the scope filter for a legacy run.
    let lifecycle_mismatch = history.iter().any(|e| {
        crate::state_store::is_lifecycle_event(e)
            && (e.loop_run_id.as_deref() == Some(loop_run_id)
                || e.task_run_id.as_deref() == Some(task_run_id)
                || e.aggregate_id == task_run_id
                || e.correlation_id == loop_run_id)
            && !in_scope(e)
    });
    let has = |kind: &str| events.iter().any(|e| e.event_type == kind);
    let feedback_route = format!("{loop_run_id}:route:step-2");
    let feedback_call_id = format!("call-{loop_run_id}-step-2");
    let explicit_routes = events
        .iter()
        .filter(|e| {
            e.event_type == "model_route_decided"
                && e.payload["task_type"] == "bounded_markdown_edit"
        })
        .count();
    let calls: Vec<ModelCallRecord> =
        read_jsonl(config.model_calls_path()).map_err(|_| UnreadableEvidence)?;
    let feedback_calls: Vec<_> = calls
        .iter()
        .filter(|c| c.model_call_id == feedback_call_id || c.route_decision_id == feedback_route)
        .collect();
    // Orphaned feedback evidence must never fall back to single-call success.
    let feedback_event = |e: &EventEnvelope| {
        matches!(
            e.event_type.as_str(),
            "markdown_feedback_authorized" | "markdown_feedback_ready"
        ) || matches!(
            e.local_event_id(),
            "step-1:feedback_authorized"
                | "step-1:feedback_ready"
                | "step-2:model_started"
                | "step-2:model_completed"
        )
    };
    // Count collisions across the entire log, but index only this run's
    // sequences. Each evidence lookup can then reuse the same uniqueness check.
    let mut sequence_counts: std::collections::HashMap<_, usize> = events
        .iter()
        .filter_map(|e| e.sequence_no.map(|seq| (seq, 0)))
        .collect();
    let mut feedback_events = 0;
    for e in history {
        if let Some(count) = e.sequence_no.and_then(|seq| sequence_counts.get_mut(&seq)) {
            *count += 1;
        }
        if e.loop_run_id.as_deref() == Some(loop_run_id) && feedback_event(e) {
            feedback_events += 1;
        }
    }
    let [_, failure_path, _, _] = ModelCallStore::storage_paths_for(config.model_calls_path());
    let failures: Vec<ModelCallFailureRecord> =
        read_jsonl(failure_path).map_err(|_| UnreadableEvidence)?;
    let feedback_failure = failures
        .iter()
        .any(|f| f.model_call_id == feedback_call_id || f.route_decision_id == feedback_route);
    let correction_events = history
        .iter()
        .filter(|e| {
            e.loop_run_id.as_deref() == Some(loop_run_id)
                && matches!(
                    e.event_type.as_str(),
                    "markdown_draft_correction_authorized" | "markdown_draft_rejected"
                )
        })
        .count();
    let correction = correction_events != 0;
    // Call journals have no loop column. Only exclude another loop's rows
    // when its start binds both IDs. Keep ambiguous task rows fail-closed.
    let other_calls: std::collections::BTreeSet<_> = history
        .iter()
        .filter(|e| {
            correction
                && e.event_type == "model_call_started"
                && e.task_run_id.as_deref() == Some(task_run_id)
        })
        .filter_map(|e| {
            let run = e.loop_run_id.as_deref()?;
            let step = e.local_event_id().strip_suffix(":model_started")?;
            let id = e.payload["model_call_id"].as_str()?;
            let route = e.payload["route_decision_id"].as_str()?;
            (run != loop_run_id
                && !run.trim().is_empty()
                && id == format!("call-{run}-{step}")
                && route == format!("{run}:route:{step}"))
            .then_some((id, route))
        })
        .collect();
    let task_row = |task: &str, id: &str, route: &str| {
        task == task_run_id && !other_calls.contains(&(id, route))
    };
    let feedback =
        !correction && (!feedback_calls.is_empty() || feedback_events != 0 || feedback_failure);
    // The bounded provider runner persists route lineage in the call record
    // and the model-start event, even when cancelled after receiving a reply.
    let bound_calls: Vec<_> = calls
        .iter()
        .filter_map(|call| {
            if call.task_run_id != task_run_id
                || call.task_id != task_run_id
                || call.agent_role != "software_developer"
            {
                return None;
            }
            let mut starts = events.iter().filter(|event| {
                event.event_type == "model_call_started"
                    && event.payload["route_decision_id"] == call.route_decision_id
                    && event.payload["resolved_prompt_pack_id"] == call.resolved_prompt_pack_id
                    && event.payload["model_id"] == call.model_id
            });
            let start = starts.next()?;
            let step = start.local_event_id().strip_suffix(":model_started")?;
            let call_id = format!("call-{loop_run_id}-{step}");
            (starts.next().is_none()
                && call.model_call_id == call_id
                && start
                    .payload
                    .get("model_call_id")
                    .is_none_or(|id| id == &call_id))
            .then_some((step, start, call))
        })
        .collect();
    let mut edit_calls = bound_calls
        .iter()
        .copied()
        .filter(|(_, _, call)| !correction || call.verification_status == "passed");
    let bound_call = edit_calls.next().filter(|_| edit_calls.next().is_none());
    let routes = if explicit_routes == 0 {
        usize::from(bound_call.is_some())
    } else {
        explicit_routes
    };
    if routes == 0
        && !correction
        && !events.iter().any(|e| {
            matches!(
                e.event_type.as_str(),
                "policy_decision" | "model_action_started" | "model_action_verified"
            ) && e.payload["tool_id"] == EDIT
        })
    {
        return Ok(None);
    }
    let state = StateStore::rebuild(&events).map_err(|_| InconsistentHistory)?;
    let execution = state.loop_run(loop_run_id).ok_or(InconsistentHistory)?;
    if execution.task_run_id != task_run_id || execution.goal_id != goal {
        return Err(InconsistentHistory);
    }

    let mut tools: Vec<ToolCallRecord> =
        read_jsonl(config.tool_calls_path()).map_err(|_| UnreadableEvidence)?;
    let matching_tool = |t: &ToolCallRecord| {
        t.loop_run_id == loop_run_id
            && t.task_run_id == task_run_id
            && t.goal_id == goal
            && t.project_id == project
    };
    let tool_rows = matching_rows(&tools, matching_tool);
    tools.retain(matching_tool);
    let mut traces = TraceStore::open(config.traces_path())
        .read_all()
        .map_err(|_| UnreadableEvidence)?;
    let matching_trace = |t: &crate::audit_store::TraceRecord| {
        t.loop_run_id.as_deref() == Some(loop_run_id) && t.goal_id.as_deref() == Some(goal)
    };
    let trace_rows = matching_rows(&traces, matching_trace);
    traces.retain(matching_trace);
    let mut checkpoints: Vec<CheckpointWithIntent> =
        read_jsonl(config.checkpoints_path()).map_err(|_| UnreadableEvidence)?;
    let matching_checkpoint = |c: &CheckpointWithIntent| {
        c.checkpoint.loop_run_id == loop_run_id && c.checkpoint.goal_id == goal
    };
    let checkpoint_rows = matching_rows(&checkpoints, matching_checkpoint);
    checkpoints.retain(matching_checkpoint);
    let mut effects = SideEffectLedger::open(config.side_effects_path())
        .read_all()
        .map_err(|_| UnreadableEvidence)?;
    let matching_effect = |e: &crate::audit_store::SideEffectRecord| {
        e.loop_run_id == loop_run_id && e.goal_id == goal
    };
    let side_effect_rows = matching_rows(&effects, matching_effect);
    effects.retain(matching_effect);
    let refs = MarkdownEvidenceRefs {
        event_sequences: events.iter().filter_map(|e| e.sequence_no).collect(),
        model_rows: matching_rows(&calls, |c| {
            task_row(&c.task_run_id, &c.model_call_id, &c.route_decision_id)
        }),
        failure_rows: matching_rows(&failures, |f| {
            task_row(&f.task_run_id, &f.model_call_id, &f.route_decision_id)
        }),
        tool_rows,
        trace_rows,
        checkpoint_rows,
        side_effect_rows,
    };
    let policies: Vec<_> = events
        .iter()
        .filter(|e| e.event_type == "policy_decision")
        .collect();
    let evidence = MarkdownEvidenceCounts {
        policy: policies.len(),
        route: if correction && explicit_routes == 0 {
            bound_calls.len()
        } else {
            routes + usize::from(feedback && feedback_calls.len() == 1)
        },
        tools: tools.len(),
        trace: traces.len(),
        checkpoint: checkpoints.len(),
        effects: effects.len(),
    };

    let plan = events.iter().rev().find(|e| {
        matches!(
            e.event_type.as_str(),
            "plan_execution_started"
                | "plan_execution_stage_changed"
                | "plan_execution_completed"
                | "plan_execution_failed"
                | "goal_revised_and_plan_replaced"
        )
    });
    let plan_stage = plan.and_then(|e| match e.event_type.as_str() {
        "plan_execution_started" | "goal_revised_and_plan_replaced" => {
            Some(PlanExecutionStage::Planning)
        }
        "plan_execution_completed" => Some(PlanExecutionStage::Completed),
        "plan_execution_failed" => Some(PlanExecutionStage::Failed),
        _ => serde_json::from_value(e.payload["to_stage"].clone()).ok(),
    });
    let terminal = plan.filter(|e| {
        matches!(
            e.event_type.as_str(),
            "plan_execution_completed" | "plan_execution_failed"
        )
    });
    let explicit_verification = terminal.and_then(|end| {
        let seq = end.payload["verification_sequence"].as_u64()?;
        if seq == 0 || seq >= end.sequence_no? {
            return None;
        }
        let mut matching = history.iter().filter(|e| e.sequence_no == Some(seq));
        let check = matching.next()?;
        (matching.next().is_none()
            && check.event_type == "tool_call_completed"
            && check.payload["tool_id"] == VERIFY
            && events.iter().any(|e| e.sequence_no == Some(seq)))
        .then_some(seq)
    });
    let verified = events.iter().any(|e| {
        e.event_type == "model_action_verified"
            && e.payload["tool_id"] == EDIT
            && e.payload["verifier_tool_id"] == VERIFY
    });
    let verification_failed = events
        .iter()
        .any(|e| e.event_type == "model_action_failed" && e.payload["phase"] == "verification")
        || (plan_stage == Some(PlanExecutionStage::Failed) && explicit_verification.is_some());
    let tool_evidence = |tool: &str, identity: Option<(&str, &str)>| {
        let mut calls = tools.iter().filter(|t| t.tool_id == tool);
        let Some(first) = calls.next() else {
            return false;
        };
        first.status == "started"
            && identity.is_none_or(|(step, call_id)| {
                first.step_id == step && first.tool_call_id == call_id
            })
            && calls.next().is_some_and(|t| {
                t.tool_call_id == first.tool_call_id
                    && t.step_id == first.step_id
                    && t.status == "completed"
            })
            && calls.next().is_none()
            && policies.iter().any(|e| {
                e.payload["tool_id"] == tool
                    && e.step_id.as_deref() == Some(first.step_id.as_str())
                    && matches!(
                        e.payload["decision"].as_str(),
                        Some("allow" | "warn" | "require_checkpoint" | "require_human_approval")
                    )
            })
            && traces.iter().any(|t| {
                t.kind == "tool_completed" && t.step_id.as_deref() == Some(first.step_id.as_str())
            })
            && effects.iter().any(|e| {
                e.tool_id == tool
                    && e.status == "completed"
                    && e.side_effect_id == format!("{}:side-effect", first.step_id)
            })
    };
    let write_evidence = |step: Option<&str>| {
        let [intent, observed] = checkpoints.as_slice() else {
            return false;
        };
        let Some(expected) = intent.expected_after_hash.as_deref() else {
            return false;
        };
        let before = &intent.checkpoint;
        let after = &observed.checkpoint;
        before.checkpoint_id.ends_with(":checkpoint:before-write")
            && before.diff_boundary.ends_with(";after=pending")
            && step.is_none_or(|step| {
                before.step_id.as_deref() == Some(step)
                    && before.checkpoint_id == format!("{step}:checkpoint:before-write")
                    && before
                        .side_effect_refs
                        .iter()
                        .any(|id| id == &format!("{step}:side-effect"))
            })
            && after.step_id == before.step_id
            && after.files == before.files
            && after.files.len() == 1
            && after.side_effect_refs == before.side_effect_refs
            && after.recoverability == "verified_local_workspace_restore_or_escalate"
            && after.checkpoint_id.ends_with(":checkpoint:after-write")
            && step
                .is_none_or(|step| after.checkpoint_id == format!("{step}:checkpoint:after-write"))
            && after
                .diff_boundary
                .split_once(";after=")
                .map(|(hash, _)| hash)
                == before.diff_boundary.strip_suffix(";after=pending")
            && RecoveryCheckpoint::from_metadata(after.clone())
                .after_hash
                .as_deref()
                == Some(expected)
    };
    let event = |kind: &str, id: &str| {
        let mut matches = events
            .iter()
            .filter(|e| e.event_type == kind && e.local_event_id() == id);
        let row = matches.next()?;
        let sequence = row.sequence_no?;
        (matches.next().is_none() && sequence > 0 && sequence_counts.get(&sequence) == Some(&1))
            .then_some((row, sequence))
    };
    let native_verification = bound_call.and_then(|(step, model_start, call)| {
        let verification_step = format!("{step}:verification");
        let (write, write_seq) = event("model_action_started", &format!("{step}:action_started"))?;
        let (change, change_seq) = event(
            "file_change_recorded",
            &format!("{step}:file_change_recorded"),
        )?;
        let (request, request_seq) = event(
            "tool_call_requested",
            &format!("{verification_step}:tool_requested"),
        )?;
        let (check, check_seq) = event(
            "tool_call_completed",
            &format!("{verification_step}:tool_completed"),
        )?;
        let (verified, verified_seq) =
            event("model_action_verified", &format!("{step}:action_verified"))?;
        if let Some(path) = change.payload.get("path") {
            let [_, observed] = checkpoints.as_slice() else {
                return None;
            };
            if path.as_str()? != observed.checkpoint.files.first()? {
                return None;
            }
        }
        let same_attempt = [write, change, request, check, verified]
            .iter()
            .all(|row| row.attempt_id == model_start.attempt_id);
        if correction && !same_attempt {
            return None;
        }
        // Legacy histories may still pass without explicit artifact bindings.
        let bound_artifact = same_attempt
            && model_start.payload["model_call_id"] == call.model_call_id
            && model_start
                .attempt_id
                .as_deref()
                .is_some_and(|id| !id.trim().is_empty())
            && change.payload.get("path").is_some()
            && verified.payload["verification_sequence"].as_u64() == Some(check_seq);
        let action = write.payload["action_id"]
            .as_str()
            .filter(|id| !id.trim().is_empty())?;
        (model_start.sequence_no? < write_seq
            && write_seq < change_seq
            && change_seq < request_seq
            && request_seq < check_seq
            && check_seq < verified_seq
            && write.payload["tool_id"] == EDIT
            && change.payload["tool_id"] == EDIT
            && change.payload["action_id"] == action
            && verified.payload["action_id"] == action
            && verified.payload["tool_id"] == EDIT
            && verified.payload["verifier_tool_id"] == VERIFY
            && match verified.payload.get("verification_sequence") {
                Some(sequence) => sequence.as_u64() == Some(check_seq),
                None => !feedback,
            }
            && request.payload["tool_id"] == VERIFY
            && check.payload["tool_id"] == VERIFY
            && call.verification_status == "passed"
            && call.tool_call_count == 2
            && call.error_class.is_none()
            && write_evidence(Some(step))
            && tool_evidence(
                EDIT,
                Some((
                    step,
                    &format!("{loop_run_id}:tool:{write_seq}:{step}:{EDIT}"),
                )),
            )
            && tool_evidence(
                VERIFY,
                Some((
                    &verification_step,
                    &format!("{loop_run_id}:tool:{request_seq}:{verification_step}:{VERIFY}"),
                )),
            ))
        .then_some((check_seq, verified_seq, bound_artifact))
    });
    let edit_complete = || {
        let (step, _, call) = bound_call?;
        let (_, verified_seq, _) = native_verification?;
        event("model_call_completed", &format!("{step}:model_completed")).filter(
            |(model_end, seq)| {
                *seq > verified_seq
                    && model_end.payload["model_call_id"] == call.model_call_id
                    && model_end.payload["route_decision_id"] == call.route_decision_id
                    && model_end.payload["resolved_prompt_pack_id"] == call.resolved_prompt_pack_id
                    && model_end.payload["decision"] == "complete_loop"
                    && (feedback
                        || event("loop_completed", &format!("{loop_run_id}:completed"))
                            .is_some_and(|(_, end)| end > *seq))
            },
        )
    };
    let artifact_sequences =
        native_verification.and_then(|(check, outcome, bound)| bound.then_some((check, outcome)));
    let native_verification = native_verification.map(|(seq, _, _)| seq);
    let feedback_complete = || {
        let ("step-1", _, edit) = bound_call? else {
            return None;
        };
        let [observer] = feedback_calls.as_slice() else {
            return None;
        };
        let check_seq = native_verification?;
        let (authorization, authorized) =
            event("markdown_feedback_authorized", "step-1:feedback_authorized")?;
        let (edit_start, first) = event("model_call_started", "step-1:model_started")?;
        let (edited, edit_end) = edit_complete()?;
        let (ready, ready_seq) = event("markdown_feedback_ready", "step-1:feedback_ready")?;
        let (started, second) = event("model_call_started", "step-2:model_started")?;
        let (completed, second_end) = event("model_call_completed", "step-2:model_completed")?;
        let (_, end) = event("loop_completed", &format!("{loop_run_id}:completed"))?;
        let count = |kind: &str| events.iter().filter(|e| e.event_type == kind).count();
        (start.sequence_no? < authorized
            && authorized < first
            && edit_start
                .step_id
                .as_deref()
                .is_none_or(|id| id == "step-1")
            && started.step_id.as_deref().is_none_or(|id| id == "step-2")
            && edit_end < ready_seq
            && ready_seq < second
            && second < second_end
            && second_end < end
            && feedback_events == 4
            && events
                .windows(2)
                .all(|rows| rows[0].sequence_no < rows[1].sequence_no)
            && count("loop_completed") == 1
            && count("markdown_feedback_authorized") == 1
            && count("markdown_feedback_ready") == 1
            && count("model_call_started") == 2
            && count("model_call_completed") == 2
            && count("model_action_started") == 1
            && count("file_change_recorded") == 1
            && count("tool_call_requested") == 1
            && count("tool_call_completed") == 1
            && count("tool_call_failed") == 0
            && count("model_action_verified") == 1
            && tools.len() == 4
            && authorization.payload["feedback_step"] == "step-2"
            && ready.payload["verification_sequence"].as_u64() == Some(check_seq)
            && edit.route_decision_id == format!("{loop_run_id}:route:step-1")
            && observer.task_run_id == task_run_id
            && observer.task_id == task_run_id
            && observer.agent_role == "observer"
            && observer.model_call_id == feedback_call_id
            && observer.route_decision_id == feedback_route
            && observer.provider_id == edit.provider_id
            && observer.endpoint_id == edit.endpoint_id
            && observer.model_id == edit.model_id
            && observer.resolved_prompt_pack_id != edit.resolved_prompt_pack_id
            && observer.tool_call_count == 0
            && observer.verification_status == "not_run"
            && observer.error_class.is_none()
            && started.payload["route_decision_id"] == feedback_route
            && started.payload["model_id"] == observer.model_id
            && started.payload["resolved_prompt_pack_id"] == observer.resolved_prompt_pack_id
            && completed.payload["model_call_id"] == feedback_call_id
            && completed.payload["route_decision_id"] == feedback_route
            && completed.payload["resolved_prompt_pack_id"] == observer.resolved_prompt_pack_id
            && completed.payload["decision"] == "complete_loop"
            && [(edited, edit, "step-1"), (completed, *observer, "step-2")]
                .iter()
                .all(|(e, call, step)| {
                    e.payload["provider_id"] == edit.provider_id
                        && e.payload["endpoint_id"] == edit.endpoint_id
                        && e.payload["model_id"] == edit.model_id
                        && e.step_id.as_deref().is_none_or(|id| id == *step)
                        && e.payload
                            .get("input_context_hash")
                            .is_none_or(|hash| hash == &call.input_context_hash)
                        && e.payload
                            .get("output_artifact_ref")
                            .is_none_or(|artifact| artifact == &call.output_artifact_ref)
                }))
        .then_some(WriteSequence::Feedback(observer))
    };
    let verification_status = if verification_failed {
        MarkdownVerificationStatus::Failed
    } else if verified && (!(feedback || correction) || native_verification.is_some()) {
        MarkdownVerificationStatus::Passed
    } else {
        MarkdownVerificationStatus::Unconfirmed
    };
    // A failed link check still has a completed verifier event. Its sequence
    // is diagnostic only and must never establish an artifact target.
    let failed_verification = || {
        let mut failures = events.iter().filter(|e| {
            e.event_type == "model_action_failed" && e.payload["phase"] == "verification"
        });
        let failure = failures.next()?;
        let step = failure
            .local_event_id()
            .strip_suffix(":verification_failed")?;
        let (_, failed) = event("model_action_failed", failure.local_event_id())?;
        let (write, started) = event("model_action_started", &format!("{step}:action_started"))?;
        let (check, checked) = event(
            "tool_call_completed",
            &format!("{step}:verification:tool_completed"),
        )?;
        (failures.next().is_none()
            && !verified
            && started < checked
            && checked < failed
            && write.payload["tool_id"] == EDIT
            && write.payload["action_id"]
                .as_str()
                .is_some_and(|id| !id.is_empty())
            && failure.payload["action_id"] == write.payload["action_id"]
            && failure.payload["tool_id"] == EDIT
            && failure.payload["verification_sequence"].as_u64() == Some(checked)
            && check.payload["tool_id"] == VERIFY)
            .then_some(checked)
    };
    let verification_sequence = if plan.is_some() && !feedback {
        explicit_verification
    } else if verification_failed {
        failed_verification()
    } else {
        native_verification
    };
    // A bounded run has no retries. A conflicting failure invalidates overall
    // success without erasing independently recorded local verification.
    let consistent_calls = || {
        let edit_id = format!("call-{loop_run_id}-step-1");
        let edit_route = format!("{loop_run_id}:route:step-1");
        !feedback_failure
            && !failures.iter().any(|f| {
                task_row(&f.task_run_id, &f.model_call_id, &f.route_decision_id)
                    || f.model_call_id == edit_id
                    || f.route_decision_id == edit_route
            })
            && calls
                .iter()
                .filter(|c| {
                    task_row(&c.task_run_id, &c.model_call_id, &c.route_decision_id)
                        || c.model_call_id == edit_id
                        || c.route_decision_id == edit_route
                })
                .count()
                == 1 + usize::from(feedback || correction && !feedback_calls.is_empty())
    };
    // Search before filtering by run identity so a mismatched terminal cannot
    // silently turn a new recording into a legacy one.
    let draft_terminal = "model_call_draft_rejected";
    let draft_terminal_id = "step-1:model_draft_rejected";
    let proposal_id = format!("call-{loop_run_id}-step-1");
    let proposal_route = format!("{loop_run_id}:route:step-1");
    let verification_terminal_kind = "model_call_verification_failed";
    let mut verification_terminals = 0;
    let mut draft_terminals = 0;
    for e in history {
        let draft = e.event_type == draft_terminal || e.local_event_id() == draft_terminal_id;
        let verification = e.event_type == verification_terminal_kind
            || e.local_event_id().ends_with(":model_verification_failed");
        if !draft && !verification {
            continue;
        }
        let related = e.loop_run_id.as_deref() == Some(loop_run_id)
            || e.aggregate_id == loop_run_id
            || e.correlation_id == loop_run_id
            || e.payload["model_call_id"] == proposal_id
            || e.payload["route_decision_id"] == proposal_route
            || e.payload["model_call_id"] == feedback_call_id
            || e.payload["route_decision_id"] == feedback_route;
        draft_terminals += usize::from(draft && related);
        let same_task = || {
            task_row(
                e.task_run_id.as_deref().unwrap_or_default(),
                e.payload["model_call_id"].as_str().unwrap_or_default(),
                e.payload["route_decision_id"].as_str().unwrap_or_default(),
            )
        };
        verification_terminals += usize::from(verification && (related || same_task()));
    }
    let correction_complete = || {
        let (step, edited_start, edited) = bound_call?;
        let (completed, edit_end) = edit_complete()?;
        let (authorization, authorized) = event(
            "markdown_draft_correction_authorized",
            "step-1:draft_correction_authorized",
        )?;
        let count = |kind: &str| events.iter().filter(|e| e.event_type == kind).count();
        // Older runs named the permission "switched_model" before a switch took place.
        let alternate_authorized = match (
            authorization.payload.get("alternate_authorized"),
            authorization.payload.get("switched_model"),
        ) {
            (None, None) => false,
            (Some(flag), None) | (None, Some(flag)) => flag.as_bool()?,
            (Some(_), Some(_)) => return None,
        };
        let used_alternate = alternate_authorized && step == "step-2";
        let recorded = state.task_run(task_run_id);
        let debit = "task_run_verification_failure_consumed";
        let reset = "task_run_verification_failures_reset";
        if recorded.is_some() {
            let (run, _) = event(
                "task_run_started",
                &format!("{loop_run_id}:task_run_started"),
            )?;
            let rejections = usize::from(step == "step-2");
            if run.payload["budget"]["consecutive_verification_failures"] != 0
                || count(debit) != rejections
                || count(reset) != rejections
            {
                return None;
            }
        }
        // Legacy histories can omit step boundaries. Bind any that exist to
        // the original attempt or, after a switch, the editing attempt.
        let initial = start.attempt_id.as_deref();
        if initial.is_some_and(|id| id.trim().is_empty())
            || authorization.attempt_id != start.attempt_id
            || (!used_alternate && edited_start.attempt_id != start.attempt_id)
            || completed.attempt_id != edited_start.attempt_id
            || events.iter().any(|e| match e.event_type.as_str() {
                "loop_completed" | "step_completed" => e.attempt_id != edited_start.attempt_id,
                "step_started" => match e.step_id.as_deref() {
                    Some("step-1") => e.attempt_id != start.attempt_id,
                    Some("step-2") if step == "step-2" => e.attempt_id != edited_start.attempt_id,
                    _ => true,
                },
                _ => false,
            })
        {
            return None;
        }
        if count("markdown_draft_attempt_switched") != usize::from(used_alternate)
            || (alternate_authorized && authorization.payload.get("correction_route").is_none())
        {
            return None;
        }
        if let Some(route) = authorization.payload.get("correction_route") {
            if route["route_decision_id"] != feedback_route
                || ["provider_id", "endpoint_id", "model_id"]
                    .iter()
                    .any(|key| route[*key].as_str().is_none_or(|v| v.trim().is_empty()))
                || (alternate_authorized && !used_alternate && route["model_id"] == edited.model_id)
                || ((!alternate_authorized || used_alternate)
                    && (route["provider_id"] != edited.provider_id
                        || route["endpoint_id"] != edited.endpoint_id
                        || route["model_id"] != edited.model_id))
            {
                return None;
            }
        }
        if plan.is_some()
            || !consistent_calls()
            || completed.payload["provider_id"] != edited.provider_id
            || completed.payload["endpoint_id"] != edited.endpoint_id
            || completed.payload["model_id"] != edited.model_id
            || completed.payload["input_context_hash"] != edited.input_context_hash
            || completed.payload["output_artifact_ref"] != edited.output_artifact_ref
            || [completed, edited_start]
                .iter()
                .any(|e| e.step_id.as_deref().is_some_and(|id| id != step))
            || count("loop_completed") != 1
            || events
                .windows(2)
                .any(|pair| pair[0].sequence_no >= pair[1].sequence_no)
            || authorization.payload["correction_step"] != "step-2"
            || start.sequence_no? >= authorized
            || count("model_action_started") != 1
            || count("model_action_verified") != 1
            || count("file_change_recorded") != 1
            || count("model_call_completed") != 1
            || count("tool_call_requested") != 1
            || count("tool_call_completed") != 1
            || count("tool_call_failed") != 0
            || tools.len() != 4
            || events.iter().any(|e| {
                matches!(
                    e.event_type.as_str(),
                    "markdown_feedback_authorized" | "markdown_feedback_ready"
                )
            })
        {
            return None;
        }
        match step {
            "step-1" => (draft_terminals == 0
                && correction_events == 1
                && feedback_events == 0
                && count("model_call_started") == 1
                && authorized < edited_start.sequence_no?
                && feedback_calls.is_empty()
                && count("step_failed") == 0)
                .then_some(WriteSequence::Single),
            "step-2" => {
                let (draft, rejected) = event("markdown_draft_rejected", "step-1:draft_rejected")?;
                let (failed, failed_seq) = event("step_failed", "step-1:action_failed")?;
                let (_, first, proposal) =
                    bound_calls.iter().find(|(step, _, _)| *step == "step-1")?;
                // Older histories only linked step_failed to the rejected draft.
                if [*first, draft, failed]
                    .iter()
                    .any(|e| e.attempt_id != start.attempt_id)
                {
                    return None;
                }
                let (checkpoint, second_boundary) = if let Some(task) = recorded {
                    // A zero final counter alone cannot distinguish a genuine reset
                    // from a history missing both the rejection debit and its reset.
                    let (charged, charge_seq) = event(debit, &format!("{loop_run_id}:{debit}"))?;
                    let (terminal, terminal_seq) = event(draft_terminal, draft_terminal_id)?;
                    let (_, verified_seq) =
                        event("model_action_verified", "step-2:action_verified")?;
                    let writer = if used_alternate { ":attempt:2" } else { "" };
                    let (cleared, clear_seq) =
                        event(reset, &format!("{loop_run_id}{writer}:{reset}"))?;
                    if charged.attempt_id != first.attempt_id
                        || cleared.attempt_id != edited_start.attempt_id
                        || !(rejected < charge_seq && charge_seq < terminal_seq)
                        || !(verified_seq < clear_seq && clear_seq < edit_end)
                    {
                        return None;
                    }
                    let second_charge = events
                        .iter()
                        .filter(|e| e.event_type == "task_run_model_step_consumed")
                        .nth(1)?
                        .sequence_no?;
                    let (evidence, checkpoint) = event(
                        "task_run_evidence",
                        &format!("{loop_run_id}:task_run_evidence"),
                    )?;
                    if evidence.attempt_id != first.attempt_id
                        || !(failed_seq < checkpoint && checkpoint < second_charge)
                        || !evidence.payload["evidence_refs"]
                            .as_array()?
                            .iter()
                            .any(|id| id == &terminal.event_id)
                    {
                        return None;
                    }
                    if task.reported_token_budget().is_some() {
                        let kind = "task_run_model_settled";
                        let call = if used_alternate { writer } else { ":call:2" };
                        let (first_usage, settled) = event(kind, &format!("{loop_run_id}:{kind}"))?;
                        let (last_usage, paid) =
                            event(kind, &format!("{loop_run_id}{call}:{kind}"))?;
                        let (_, finished) = event(
                            "attempt_finished",
                            &format!("{loop_run_id}{writer}:attempt_finished"),
                        )?;
                        if first_usage.payload["model_call_id"] != proposal.model_call_id
                            || last_usage.payload["model_call_id"] != edited.model_call_id
                            || !(failed_seq < settled && settled < checkpoint)
                            || !(edit_end < paid && paid < finished)
                        {
                            return None;
                        }
                    }
                    (checkpoint, second_charge)
                } else {
                    (failed_seq, edited_start.sequence_no?)
                };
                if draft_terminals != 0 {
                    let (terminal, seq) = event(draft_terminal, draft_terminal_id)?;
                    let (_, started) = event("model_call_started", "step-1:model_started")?;
                    let payload = &terminal.payload;
                    let model_events = [authorization, first, draft, terminal];
                    if draft_terminals != 1
                        || terminal.attempt_id.as_deref() != Some(initial?)
                        || !(started < rejected && rejected < seq && seq < failed_seq)
                        || model_events.iter().any(|e| {
                            e.aggregate_type != "loop_run" || e.aggregate_id != loop_run_id
                        })
                        || failed.aggregate_type != "loop_step"
                        || failed.aggregate_id != "step-1"
                        || model_events.into_iter().chain([failed]).any(|e| {
                            e.correlation_id != loop_run_id
                                || e.step_id.as_deref().is_some_and(|id| id != "step-1")
                        })
                        || first.payload["model_call_id"] != proposal.model_call_id
                        || payload["draft_rejection_sequence"].as_u64() != Some(rejected)
                        || payload["model_call_id"] != proposal.model_call_id
                        || payload["route_decision_id"] != proposal.route_decision_id
                        || payload["resolved_prompt_pack_id"] != proposal.resolved_prompt_pack_id
                        || payload["provider_id"] != proposal.provider_id
                        || payload["endpoint_id"] != proposal.endpoint_id
                        || payload["model_id"] != proposal.model_id
                        || payload.get("audit_failure").is_some()
                    {
                        return None;
                    }
                }
                // Both routes spend the same TaskRun budget. Null or omitted
                // limits are valid only for an unbudgeted same-model retry.
                let limit = &first.payload["reported_token_limit"];
                if limit != &edited_start.payload["reported_token_limit"]
                    || ((!limit.is_null() || used_alternate)
                        && proposal
                            .input_tokens?
                            .checked_add(proposal.output_tokens?)?
                            >= limit.as_u64()?)
                {
                    return None;
                }
                if used_alternate {
                    let (switch, seq) = event(
                        "markdown_draft_attempt_switched",
                        "step-2:draft_attempt_switched",
                    )?;
                    let parent = initial?;
                    let child = edited_start.attempt_id.as_deref()?;
                    if recorded.is_some() {
                        let (_, closed) = event(
                            "attempt_finished",
                            &format!("{loop_run_id}:attempt_finished"),
                        )?;
                        let (_, opened) = event(
                            "attempt_started",
                            &format!("{loop_run_id}:attempt:2:attempt_started"),
                        )?;
                        if child != format!("{loop_run_id}:attempt:retry:1")
                            || !(checkpoint < closed && closed < opened && opened < seq)
                        {
                            return None;
                        }
                    }
                    if child.trim().is_empty()
                        || parent == child
                        || proposal.model_id == edited.model_id
                        || !(failed_seq < seq && seq < second_boundary)
                        || switch.payload["parent_attempt_id"] != parent
                        || switch.payload["route_decision_id"] != feedback_route
                        || switch.attempt_id.as_deref() != Some(child)
                    {
                        return None;
                    }
                }
                (correction_events == 2
                    && feedback_events == 2
                    && count("step_failed") == 1
                    && [*first, draft, failed]
                        .iter()
                        .all(|e| e.step_id.as_deref().is_none_or(|id| id == "step-1"))
                    && bound_calls.len() == 2
                    && feedback_calls.len() == 1
                    && count("model_call_started") == 2
                    && authorized < first.sequence_no?
                    && first.sequence_no? < rejected
                    && rejected < failed_seq
                    && failed_seq < edited_start.sequence_no?
                    && edited_start.sequence_no? < edit_end
                    && draft.payload["missing_local_links"].as_u64()? > 0
                    && failed.payload["draft_rejection_sequence"].as_u64() == Some(rejected)
                    && failed.payload["model_call_id"] == proposal.model_call_id
                    && proposal.route_decision_id == proposal_route
                    && edited.route_decision_id == feedback_route
                    && proposal.tool_call_count == 0
                    && proposal.verification_status == "not_run"
                    && proposal.error_class.as_deref() == Some("markdown_draft_rejected")
                    && (used_alternate
                        || (proposal.provider_id == edited.provider_id
                            && proposal.endpoint_id == edited.endpoint_id
                            && proposal.model_id == edited.model_id))
                    && proposal.resolved_prompt_pack_id != edited.resolved_prompt_pack_id)
                    .then_some(WriteSequence::Corrected(proposal))
            }
            _ => None,
        }
    };
    let repair = events
        .iter()
        .find(|e| e.event_type == "task_run_started")
        .and_then(|e| e.payload.get("repair"));
    let local_claim = |e: &EventEnvelope| {
        e.event_type == "markdown_repair_claimed"
            && (e.loop_run_id.as_deref() == Some(loop_run_id)
                || e.task_run_id.as_deref() == Some(task_run_id)
                || e.aggregate_id == loop_run_id
                || e.correlation_id == loop_run_id)
    };
    let repair_step_complete = |charged: u64| {
        let ("step-1", model, call) = bound_call? else {
            return None;
        };
        let (started, began) = event("step_started", "step-1:started")?;
        let (_, sent) = event("model_call_started", "step-1:model_started")?;
        let (_, returned) = edit_complete()?;
        let (completed, finished) = event("step_completed", "step-1:completed")?;
        let (_, closed) = event("loop_completed", &format!("{loop_run_id}:completed"))?;
        let steps = history.iter().filter(|e| {
            matches!(
                e.event_type.as_str(),
                "step_started" | "step_completed" | "step_failed"
            ) && (e.loop_run_id.as_deref() == Some(loop_run_id)
                || e.task_run_id.as_deref() == Some(task_run_id)
                || e.correlation_id == loop_run_id)
        });
        (steps
            .map(|e| e.event_type.as_str())
            .eq(["step_started", "step_completed"])
            && [started, completed].iter().all(|e| {
                e.aggregate_type == "loop_step"
                    && e.aggregate_id == "step-1"
                    && e.step_id.as_deref() == Some("step-1")
                    && e.correlation_id == loop_run_id
                    && e.attempt_id == model.attempt_id
            })
            && started.payload == serde_json::json!({"phase": "model_decision", "step_no": 1})
            && completed.payload
                == serde_json::json!({"decision": "complete_loop", "model_call_id": call.model_call_id})
            && charged < began
            && began < sent
            && sent < returned
            && returned < finished
            && finished < closed)
            .then_some(())
    };
    let repair_complete = || {
        let HistoryScope::Query(Some(parent)) = scope else {
            return None;
        };
        let (claim, claimed) = event("markdown_repair_claimed", "step-1:repair_claimed")?;
        let parent_loop = claim.payload["parent_loop_run_id"].as_str()?;
        let parent_task = claim.payload["parent_task_run_id"].as_str()?;
        let budget = parent.failed_budget.as_ref()?;
        let [usage] = budget.records() else {
            return None;
        };
        let (path, hash) = parent.failed_target.as_ref()?;
        let [intent, _] = checkpoints.as_slice() else {
            return None;
        };
        let ("step-1", model, edit) = bound_call? else {
            return None;
        };
        edit.validate().ok()?;
        let (write, _) = event("model_action_started", "step-1:action_started")?;
        let (completed, _) = edit_complete()?;
        let (closed, ended) = event("loop_completed", &format!("{loop_run_id}:completed"))?;
        let spent = budget.known_total_tokens();
        let limit = model.payload["reported_token_limit"].as_u64()?;
        // Legacy repairs lack a TaskRun, but their claim still binds the failed parent.
        let began = if let Some(task) = state.task_run(task_run_id) {
            let ledger = task.reported_token_budget()?;
            let lifecycle = |kind: &str| event(kind, &format!("{loop_run_id}:{kind}"));
            let (run, began) = lifecycle("task_run_started")?;
            let (_, opened) = lifecycle("attempt_started")?;
            let (_, charged) = lifecycle("task_run_model_step_consumed")?;
            let (settlement, settled) = lifecycle("task_run_model_settled")?;
            let (_, finished) = lifecycle("attempt_finished")?;
            let (_, succeeded) = lifecycle("task_run_succeeded")?;
            repair_step_complete(charged)?;
            if ledger.records().first()? != usage
                || run.payload["repair"]
                    != serde_json::json!({
                        "parent_loop_run_id": parent_loop, "parent_task_run_id": parent_task,
                        "usage": usage,
                    })
                || !(began < opened
                    && opened < start.sequence_no?
                    && claimed < charged
                    && ended < settled
                    && settled < finished
                    && finished < succeeded)
                || !task.evidence_refs.contains(&claim.event_id)
                || !task.evidence_refs.contains(&completed.event_id)
                || settlement.payload["model_call_id"] != edit.model_call_id
            {
                return None;
            }
            began
        } else {
            repair_step_complete(claimed)?;
            start.sequence_no?
        };
        if correction
            || feedback
            || draft_terminals != 0
            || plan.is_some()
            || !consistent_calls()
            || artifact_sequences.is_none()
            || has("task_run_audit_blocked")
            || has("task_run_verification_failure_consumed")
            || parent.owner.0 != project
            || parent.owner.1 != goal
            || parent.summary.refs.event_sequences.last()? >= &began
            || write.payload["workspace_root_hash"] != *parent.failed_root_hash.as_ref()?
            || intent.checkpoint.files.first()? != path
            || intent.checkpoint.diff_boundary != format!("before={hash};after=pending")
            || spent >= limit
            || limit > budget.limit()
            || start.sequence_no? >= claimed
            || claim.payload
                != serde_json::json!({
                    "parent_loop_run_id": parent_loop, "parent_task_run_id": parent_task,
                    "inherited_tokens": spent, "limit": limit,
                })
            || history.iter().any(|e| {
                (local_claim(e) || claims_parent(e, parent_loop, parent_task))
                    && e.sequence_no != Some(began)
                    && e.sequence_no != Some(claimed)
            })
            || !events
                .windows(2)
                .all(|w| w[0].sequence_no < w[1].sequence_no)
            || [start, claim, model, completed, closed].iter().any(|e| {
                e.attempt_id != model.attempt_id
                    || e.aggregate_type != "loop_run"
                    || e.aggregate_id != loop_run_id
                    || e.correlation_id != loop_run_id
            })
            || closed.payload["status"] != "completed"
            || completed.payload.get("audit_failure").is_some()
            || history.iter().any(|e| {
                e.event_type == "model_call_completed"
                    && (e.loop_run_id.as_deref() == Some(loop_run_id)
                        || e.payload["model_call_id"] == edit.model_call_id)
                    && e.sequence_no != completed.sequence_no
            })
            || completed.payload["provider_id"] != edit.provider_id
            || completed.payload["endpoint_id"] != edit.endpoint_id
            || completed.payload["model_id"] != edit.model_id
            || edit.route_decision_id != proposal_route
        {
            return None;
        }
        Some(WriteSequence::Repair)
    };
    let completed_sequence = if repair.is_some() || history.iter().any(local_claim) {
        repair_complete()
    } else if correction {
        correction_complete()
    } else if draft_terminals != 0 {
        None
    } else if feedback {
        feedback_complete().filter(|_| plan.is_none() && consistent_calls())
    } else if plan.is_some() {
        (plan_stage == Some(PlanExecutionStage::Completed)
            && explicit_verification.is_some()
            && write_evidence(None)
            && tool_evidence(EDIT, None)
            && tool_evidence(VERIFY, None))
        .then_some(WriteSequence::Single)
    } else {
        (edit_complete().is_some() && consistent_calls()).then_some(WriteSequence::Single)
    };
    let uncertain_cancel = execution.status == LoopStatus::Cancelled
        && cancellation_effect_uncertain(&events, &effects);
    let status = if uncertain_cancel {
        MarkdownResultStatus::Partial
    } else if execution.status == LoopStatus::Cancelled {
        MarkdownResultStatus::Cancelled
    } else if execution.status == LoopStatus::Failed
        || plan_stage == Some(PlanExecutionStage::Failed)
        || has("model_action_failed")
        || verification_failed
    {
        MarkdownResultStatus::Failed
    } else if execution.status == LoopStatus::Completed
        && !lifecycle_mismatch
        && verification_terminals == 0
        && completed_sequence.is_some_and(|sequence| {
            state.task_run(task_run_id).is_none_or(|task| {
                task.status == TaskRunStatus::Succeeded
                    && task.verification_status == "passed"
                    && task.budget.consecutive_verification_failures == 0
                    && bound_call.is_some_and(|(_, _, edit)| {
                        recorded_write_matches(task, &events, edit, sequence)
                    })
            })
        })
        && verified
        && routes == 1
        && !has("workspace_recovery_required")
        && !has("model_call_failed")
        && effects
            .iter()
            .all(|e| matches!(e.status.as_str(), "started" | "completed"))
    {
        MarkdownResultStatus::Success
    } else {
        MarkdownResultStatus::Partial
    };
    let feedback_status = feedback.then(|| {
        use MarkdownFeedbackStatus as Feedback;
        if status == MarkdownResultStatus::Success {
            Feedback::Completed
        } else if event("markdown_feedback_authorized", "step-1:feedback_authorized").is_none() {
            Feedback::Unconfirmed
        } else {
            match execution.status {
                LoopStatus::Paused | LoopStatus::Running => Feedback::Pending,
                LoopStatus::Completed => Feedback::Unconfirmed,
                LoopStatus::Failed | LoopStatus::Cancelled => {
                    if events
                        .iter()
                        .any(|e| e.local_event_id() == "step-2:model_started")
                    {
                        Feedback::Failed
                    } else if feedback_calls.is_empty() {
                        Feedback::Skipped
                    } else {
                        Feedback::Unconfirmed
                    }
                }
            }
        }
    });
    let verified_artifact = artifact_sequences.and_then(|(check, outcome)| {
        let (_, model_start, _) = bound_call?;
        if status != MarkdownResultStatus::Success
            || plan.is_some()
            || verification_sequence != Some(check)
            || edit_complete()?.0.attempt_id != model_start.attempt_id
        {
            return None;
        }
        // tool_evidence matched exactly one ordered verifier pair before projection.
        let mut rows = tools
            .iter()
            .zip(&refs.tool_rows)
            .filter_map(|(tool, &row)| (tool.tool_id == VERIFY).then_some(row));
        Some(MarkdownVerifiedArtifactRefs {
            verification_sequence: check,
            outcome_sequence: outcome,
            tool_started_row: rows.next()?,
            tool_completed_row: rows.next()?,
            artifact_checkpoint_row: *refs.checkpoint_rows.last()?,
        })
    });
    let mut summary = ProviderMarkdownSummary {
        verified_artifact,
        failure: None,
        refs,
        status,
        feedback_status,
        loop_status: execution.status,
        side_effect_state: uncertain_cancel.then_some("side_effect_uncertain"),
        plan_stage,
        verification_status,
        verification_sequence,
        evidence,
    };
    let target = native_verification.and_then(|sequence| {
        let [intent, observed] = checkpoints.as_slice() else {
            return None;
        };
        let [path] = observed.checkpoint.files.as_slice() else {
            return None;
        };
        if verification_sequence != Some(sequence) {
            return None;
        }
        Some((path.clone(), intent.expected_after_hash.clone()?))
    });
    let mut failed_root_hash = None;
    let failed_target = (summary.status == MarkdownResultStatus::Failed
        && plan.is_none()
        && verification_sequence.is_some())
    .then(|| {
        let [intent, observed] = checkpoints.as_slice() else {
            return None;
        };
        let step = intent.checkpoint.step_id.as_deref()?;
        let [path] = intent.checkpoint.files.as_slice() else {
            return None;
        };
        let expected = intent.expected_after_hash.as_ref()?;
        let before = intent
            .checkpoint
            .diff_boundary
            .strip_suffix(";after=pending")?;
        let (observed_before, observed_after) =
            observed.checkpoint.diff_boundary.split_once(";after=")?;
        let (change, changed) = event(
            "file_change_recorded",
            &format!("{step}:file_change_recorded"),
        )?;
        let (failure, failed) = event(
            "model_action_failed",
            &format!("{step}:verification_failed"),
        )?;
        let (recovery, required) = event(
            "workspace_recovery_required",
            &format!("{step}:workspace_recovery_required"),
        )?;
        let (write, started) = event("model_action_started", &format!("{step}:action_started"))?;
        if let Some(value) = write.payload.get("workspace_root_hash") {
            let hash = value.as_str()?;
            crate::workspace_snapshot::validate_content_hash(hash).ok()?;
            failed_root_hash = Some(hash.to_owned());
        }
        let mut captures = events
            .iter()
            .filter(|e| e.event_type == "workspace_snapshot_captured");
        let mut snapshots = intent
            .checkpoint
            .side_effect_refs
            .iter()
            .filter_map(|reference| reference.strip_prefix("snapshot:"));
        match snapshots.next() {
            Some(id) => {
                let (capture, captured) = event(
                    "workspace_snapshot_captured",
                    &format!("{step}:snapshot_captured"),
                )?;
                if id.is_empty()
                    || snapshots.next().is_some()
                    || captures.count() != 1
                    || captured >= started
                    || recovery.payload["snapshot_id"] != id
                    || capture.payload["snapshot_id"] != id
                    || capture.payload["relative_path"] != *path
                    // Snapshot hashes cover bytes only; checkpoint hashes include the path.
                    || crate::workspace_snapshot::validate_content_hash(
                        capture.payload["before_hash"].as_str()?,
                    ).is_err()
                {
                    return None;
                }
            }
            None if captures.next().is_some() || !recovery.payload["snapshot_id"].is_null() => {
                return None;
            }
            None => {}
        }
        let sequence = verification_sequence?;
        let side_effect = format!("{step}:side-effect");
        (intent.checkpoint.checkpoint_id == format!("{step}:checkpoint:before-write")
            && observed.checkpoint.checkpoint_id
                == format!("{step}:checkpoint:verification-failed")
            && observed.checkpoint.step_id == intent.checkpoint.step_id
            && observed.checkpoint.files == intent.checkpoint.files
            && observed.checkpoint.side_effect_refs == intent.checkpoint.side_effect_refs
            && intent.checkpoint.side_effect_refs.contains(&side_effect)
            && observed.checkpoint.recoverability
                == "verification_failed_local_workspace_restore_or_escalate"
            && observed_before == before
            && observed_after == expected
            && started < changed
            && changed < sequence
            && sequence < failed
            && failed < required
            && failure.payload["verification_sequence"].as_u64() == Some(sequence)
            && change.payload["action_id"] == write.payload["action_id"]
            && change.payload["tool_id"] == EDIT
            && change.payload["path"] == *path
            && recovery.payload["relative_path"] == *path
            && recovery.payload["recovery_action"] == "restore_required"
            && recovery.payload["side_effect_status"] == "uncertain"
            && recovery.payload["side_effect_refs"]
                == serde_json::json!(intent.checkpoint.side_effect_refs)
            && tool_evidence(
                EDIT,
                Some((step, &format!("{loop_run_id}:tool:{started}:{step}:{EDIT}"))),
            ))
        .then(|| (path.clone(), expected.clone()))
    })
    .flatten();
    // Reconcile the failed call independently of today's limit and any later repair.
    let failed_call = failed_target.as_ref().and_then(|_| {
        let (step, started, call) = bound_call?;
        let (_, sequence) = event("model_call_started", "step-1:model_started")?;
        let (action, write) = event("model_action_started", "step-1:action_started")?;
        call.validate().ok()?;
        let attempt = started
            .attempt_id
            .as_deref()
            .filter(|id| !id.trim().is_empty())?;
        if step != "step-1"
            || events.iter().any(|e| {
                matches!(
                    e.event_type.as_str(),
                    "model_action_failed" | "workspace_recovery_required" | "file_change_recorded"
                ) && e.attempt_id.as_deref() != Some(attempt)
            })
            || correction
            || feedback
            || !consistent_calls()
            || action.attempt_id.as_deref() != Some(attempt)
            || call.error_class.as_deref() != Some("verification_failed")
            || call.verification_status != "failed"
            || call.route_decision_id != format!("{loop_run_id}:route:step-1")
            || started.payload["model_call_id"] != call.model_call_id
            || started.sequence_no != Some(sequence)
            || sequence >= write
            || history.iter().any(|e| {
                let related = e.loop_run_id.as_deref() == Some(loop_run_id)
                    || e.task_run_id.as_deref() == Some(task_run_id)
                    || e.payload["model_call_id"] == call.model_call_id
                    || e.payload["route_decision_id"] == call.route_decision_id;
                related
                    && (e.payload["audit_failure"] == true
                        || matches!(
                            e.event_type.as_str(),
                            "model_call_completed"
                                | "model_call_failed"
                                | "model_call_draft_rejected"
                        )
                        || (e.event_type == "model_call_started"
                            && e.sequence_no != Some(sequence)))
            })
        {
            return None;
        }
        if verification_terminals != 0 {
            let (failure, failed) = event("model_action_failed", "step-1:verification_failed")?;
            let (recovery, required) = event(
                "workspace_recovery_required",
                "step-1:workspace_recovery_required",
            )?;
            let (generic, rejected) = event("model_action_failed", "step-1:action_failed")?;
            let (terminal, recorded) = event(
                verification_terminal_kind,
                &format!("{step}:model_verification_failed"),
            )?;
            let (end, ended) = event("step_failed", "step-1:step_action_failed")?;
            let model_events = [start, started, action, failure, recovery, generic, terminal];
            if verification_terminals != 1
                || call.tool_call_count != 2
                || !events
                    .windows(2)
                    .all(|w| w[0].sequence_no < w[1].sequence_no)
                || !(start.sequence_no? < sequence
                    && failed < required
                    && required < rejected
                    && rejected < recorded
                    && recorded < ended)
                || model_events
                    .iter()
                    .any(|e| e.aggregate_type != "loop_run" || e.aggregate_id != loop_run_id)
                || end.aggregate_type != "loop_step"
                || end.aggregate_id != step
                || end.step_id.as_deref() != Some(step)
                || events.iter().any(|e| {
                    e.event_type == "step_started"
                        && (e.attempt_id != started.attempt_id || e.sequence_no >= Some(sequence))
                })
                || model_events.into_iter().chain([end]).any(|e| {
                    e.correlation_id != loop_run_id
                        || e.attempt_id.as_deref() != Some(attempt)
                        || e.step_id.as_deref().is_some_and(|id| id != step)
                })
                || events
                    .iter()
                    .filter(|e| e.event_type == "model_action_failed")
                    .count()
                    != 2
                || events
                    .iter()
                    .filter(|e| e.event_type == "step_failed")
                    .count()
                    != 1
                || failure.payload["phase"] != "verification"
                || failure.payload["verification_failure"] != "missing_local_links"
                || failure.payload["missing_local_links"].as_u64()? == 0
                || generic.payload["action_id"] != action.payload["action_id"]
                || generic.payload["verification_status"] != "failed"
                || terminal.payload
                    != serde_json::json!({
                        "model_call_id": call.model_call_id,
                        "provider_id": call.provider_id,
                        "endpoint_id": call.endpoint_id,
                        "model_id": call.model_id,
                        "route_decision_id": call.route_decision_id,
                        "resolved_prompt_pack_id": call.resolved_prompt_pack_id,
                        "verification_failure_sequence": failed,
                    })
            {
                return None;
            }
        }
        Some((started, call))
    });
    summary.failure = failed_call.and_then(|(started, _)| {
        if verification_terminals != 1
            || draft_terminals != 0
            || execution.status != LoopStatus::Failed
        {
            return None;
        }
        let [intent, _] = checkpoints.as_slice() else {
            return None;
        };
        let before = intent
            .checkpoint
            .diff_boundary
            .strip_prefix("before=")?
            .strip_suffix(";after=pending")?;
        let after = intent.expected_after_hash.as_deref()?;
        crate::workspace_snapshot::validate_content_hash(before).ok()?;
        crate::workspace_snapshot::validate_content_hash(after).ok()?;
        let (edit_policy, edit_allowed) = event("policy_decision", "step-1:policy")?;
        let (_, write) = event("model_action_started", "step-1:action_started")?;
        let (change, changed) = event("file_change_recorded", "step-1:file_change_recorded")?;
        let (check_policy, check_allowed) = event("policy_decision", "step-1:verification:policy")?;
        let (request, requested) =
            event("tool_call_requested", "step-1:verification:tool_requested")?;
        let (check, checked) = event("tool_call_completed", "step-1:verification:tool_completed")?;
        let (failure, _) = event("model_action_failed", "step-1:verification_failed")?;
        let (_, ended) = event("step_failed", "step-1:step_action_failed")?;
        let (closed, finished) = event("loop_failed", &format!("{loop_run_id}:failed"))?;
        // Policy decisions are scoped to the tool and step, without a model attempt.
        let count = |kind: &str| events.iter().filter(|e| e.event_type == kind).count();
        let audit = [
            ("step-1", EDIT, "started"),
            ("step-1", EDIT, "completed"),
            ("step-1:verification", VERIFY, "completed"),
            ("step-1", EDIT, "verification_failed"),
        ];
        if before.eq_ignore_ascii_case(after)
            || !(started.sequence_no? < edit_allowed
                && edit_allowed < write
                && changed < check_allowed
                && check_allowed < requested
                && requested < checked
                && ended < finished)
            || closed.payload["status"] != "failed"
            || request.payload["tool_id"] != VERIFY
            || count("file_change_recorded") != 1
            || count("tool_call_requested") != 1
            || count("tool_call_completed") != 1
            || count("tool_call_failed") != 0
            || count("loop_failed") != 1
            || [change, request, check, closed].iter().any(|e| {
                e.aggregate_type != "loop_run"
                    || e.aggregate_id != loop_run_id
                    || e.correlation_id != loop_run_id
                    || e.attempt_id != started.attempt_id
            })
            || policies.len() != 2
            || edit_policy.aggregate_id != EDIT
            || check_policy.aggregate_id != VERIFY
            || policies.iter().any(|e| {
                e.aggregate_type != "policy"
                    || e.payload["tool_id"] != e.aggregate_id
                    || !matches!(
                        e.payload["decision"].as_str(),
                        Some("allow" | "require_human_approval")
                    )
                    || e.correlation_id != loop_run_id
                    || (e.attempt_id.is_some() && e.attempt_id != started.attempt_id)
            })
            || !tools
                .iter()
                .map(|t| t.tool_id.as_str())
                .eq([EDIT, EDIT, VERIFY, VERIFY])
            || !tool_evidence(
                VERIFY,
                Some((
                    "step-1:verification",
                    &format!("{loop_run_id}:tool:{requested}:step-1:verification:{VERIFY}"),
                )),
            )
            || effects.len() != audit.len()
            || traces.len() != audit.len()
            || audit.iter().zip(&effects).zip(&traces).any(
                |((&(step, tool, status), effect), trace)| {
                    effect.side_effect_id != format!("{step}:side-effect")
                        || effect.tool_id != tool
                        || effect.status != status
                        || trace.step_id.as_deref() != Some(step)
                        || trace.occurred_at != effect.created_at
                        || trace.trace_id != format!("{step}:tool:{status}")
                        || trace.kind != format!("tool_{status}")
                },
            )
        {
            return None;
        }
        Some(MarkdownFailure {
            stage: "post_write_verification",
            reason: "missing_local_links",
            missing_local_links: failure.payload["missing_local_links"].as_u64()?,
            write_recorded: true,
            next_step: "diagnose_markdown",
        })
    });
    let failed_budget = failed_call.and_then(|(started, call)| {
        if lifecycle_mismatch || repair.is_some() || history.iter().any(local_claim) {
            return None;
        }
        let original_limit = started.payload["reported_token_limit"].as_u64()?;
        let limit = match scope {
            HistoryScope::ClaimedParent => {
                // Pre-TaskRun parents may predate the verification terminal.
                // Keep the original failed-call gate and require a closed loop.
                if state.task_run(task_run_id).is_some() || verification_terminals != 0 {
                    summary.failure.as_ref()?;
                } else {
                    let (_, recovery) = event(
                        "workspace_recovery_required",
                        "step-1:workspace_recovery_required",
                    )?;
                    let (closed, failed) = event("loop_failed", &format!("{loop_run_id}:failed"))?;
                    if execution.status != LoopStatus::Failed
                        || closed.attempt_id != started.attempt_id
                        || closed.payload["status"] != "failed"
                        || recovery >= failed
                    {
                        return None;
                    }
                }
                original_limit
            }
            HistoryScope::Query(_) => {
                if history
                    .iter()
                    .any(|e| claims_parent(e, loop_run_id, task_run_id))
                {
                    return None;
                }
                original_limit.min(config.reported_token_limit?)
            }
        };
        let mut budget = ReportedTokenBudget::new(limit);
        budget
            .settle(&call.model_call_id, call.input_tokens, call.output_tokens)
            .ok()?;
        if let Some(task) = state.task_run(task_run_id) {
            // A failed attempt can replay with unsettled usage. Only a closed,
            // reconciled single write may pass its remaining budget to a repair.
            let (_, recovery) = event(
                "workspace_recovery_required",
                "step-1:workspace_recovery_required",
            )?;
            let (_, charged) = event(
                "task_run_verification_failure_consumed",
                &format!("{loop_run_id}:task_run_verification_failure_consumed"),
            )?;
            let (_, rejected) = event("model_action_failed", "step-1:action_failed")?;
            let (_, ended) = event("step_failed", "step-1:step_action_failed")?;
            let (closed, failed) = event("loop_failed", &format!("{loop_run_id}:failed"))?;
            let (_, finished) = event(
                "attempt_finished",
                &format!("{loop_run_id}:attempt_finished"),
            )?;
            let ledger = task.reported_token_budget()?;
            summary.failure.as_ref()?;
            let (_, settled) = event(
                "task_run_model_settled",
                &format!("{loop_run_id}:task_run_model_settled"),
            )?;
            let (_, sealed) = event("task_run_failed", &format!("{loop_run_id}:task_run_failed"))?;
            if verification_terminals != 1
                || execution.status != LoopStatus::Failed
                || !(recovery < charged && charged < rejected)
                || !(ended < failed && failed < settled && settled < finished && finished < sealed)
                || closed.attempt_id != started.attempt_id
                || closed.payload["status"] != "failed"
                || task.status != TaskRunStatus::Failed
                || task.evidence_refs.last() != Some(&closed.event_id)
                || !recorded_write_matches(task, &events, call, WriteSequence::Single)
                || task.budget.consecutive_verification_failures != 1
                || ledger.blocked().is_some()
            {
                return None;
            }
        }
        Some(budget)
    });
    Ok(Some(MarkdownHistory {
        summary,
        target,
        failed_target,
        failed_root_hash,
        failed_budget,
        owner: (project.to_owned(), goal.to_owned()),
    }))
}

#[cfg(all(test, unix))]
mod artifact_tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    const FILE: &str = "private-note.md";
    const BODY: &str = "[private-label](private-target.md)\r\n";

    fn history() -> MarkdownHistory {
        MarkdownHistory {
            summary: ProviderMarkdownSummary {
                refs: MarkdownEvidenceRefs::default(),
                status: MarkdownResultStatus::Success,
                loop_status: LoopStatus::Completed,
                side_effect_state: None,
                plan_stage: None,
                verification_status: MarkdownVerificationStatus::Passed,
                verification_sequence: Some(19),
                verified_artifact: None,
                failure: None,
                feedback_status: None,
                evidence: MarkdownEvidenceCounts {
                    policy: 2,
                    route: 1,
                    tools: 4,
                    trace: 2,
                    checkpoint: 2,
                    effects: 2,
                },
            },
            target: Some((FILE.into(), workspace_content_hash(FILE, BODY.as_bytes()))),
            failed_target: None,
            failed_root_hash: None,
            failed_budget: None,
            owner: Default::default(),
        }
    }

    #[test]
    fn current_links_and_exact_bytes_are_independent_checks() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join(FILE);
        fs::write(&file, BODY).unwrap();
        let history = history();
        let verify = || history.inspect(root.path(), FILE, false);
        let missing = verify();
        assert!(!missing.verified);
        assert_eq!(missing.artifact_status, MarkdownArtifactStatus::LinksFailed);
        assert_eq!(missing.content_hash_matches, Some(true));
        assert_eq!(missing.missing_local_links, Some(1));
        assert!(!serde_json::to_string(&missing)
            .unwrap()
            .contains("private-"));

        fs::write(root.path().join("private-target.md"), "ok").unwrap();
        let intact = verify();
        assert!(intact.verified);
        assert_eq!(intact.verification_sequence, Some(19));
        assert_eq!(intact.missing_local_links, Some(0));
        fs::write(&file, BODY.trim_end()).unwrap();
        let changed = verify();
        assert!(!changed.verified);
        assert_eq!(changed.content_hash_matches, Some(false));
        assert_eq!(changed.missing_local_links, None);
    }

    #[test]
    fn artifact_requires_success_and_bound_target() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join(FILE), BODY).unwrap();
        fs::write(root.path().join("private-target.md"), "ok").unwrap();
        let mut history = history();
        for status in [
            MarkdownResultStatus::Partial,
            MarkdownResultStatus::Failed,
            MarkdownResultStatus::Cancelled,
        ] {
            history.summary.status = status;
            let report = history.inspect(root.path(), FILE, false);
            assert!(!report.verified);
            assert_eq!(report.content_hash_matches, None);
        }
        history.summary.status = MarkdownResultStatus::Success;
        assert!(!history.inspect(root.path(), "other.md", false).verified);
        history.target = None;
        assert!(!history.inspect(root.path(), FILE, false).verified);
    }

    #[test]
    fn artifact_refuses_linked_source_even_with_matching_bytes() {
        let root = tempfile::tempdir().unwrap();
        let alias = root.path().join("private-target.md");
        fs::write(&alias, BODY).unwrap();
        symlink(alias, root.path().join(FILE)).unwrap();
        let report = history().inspect(root.path(), FILE, false);
        assert!(!report.verified);
        assert_eq!(report.artifact_status, MarkdownArtifactStatus::Unavailable);
        assert_eq!(report.content_hash_matches, None);
    }
}
