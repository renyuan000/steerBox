use super::*;
use crate::domain::{AttemptStatus, EventEnvelope, TaskRunStatus};
use crate::http_transport::HttpAnthropicTransport;
use crate::loop_controller::source_patch::SourceFeedback;
use crate::loop_controller::{CompletionDisposition, ModelActionRuntime, ReadOnlyCompletion};
use crate::state_store::StateStore;
use crate::tool_call_store::ToolCallRecordStore;
use crate::user_command_inbox::UserCommandInbox;
use serde_json::json;
use std::path::{Component, Path, PathBuf};

/// Source-proposal/feedback calls can take longer than the 30s default.
const SOURCE_WORKFLOW_TIMEOUT_MS: u64 = 120_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceFeedbackTarget {
    pub root_task_run_id: String,
    pub proposal_attempt_id: String,
    pub proposal_loop_id: String,
    pub apply_attempt_id: String,
    pub feedback_attempt_id: String,
    pub feedback_loop_id: String,
    pub project_id: String,
    pub goal_id: String,
    pub task_id: String,
    pub workspace_ref: String,
    pub apply_verification_event_id: String,
    pub child_attempt_no: u32,
}

impl SourceFeedbackTarget {
    /// The feedback phase ends the root TaskRun without running a verifier in
    /// the feedback Attempt: the verified apply Attempt remains in cumulative
    /// evidence. The final TaskRun therefore records the feedback Attempt's
    /// `not_run` verification status, not a fabricated pass.
    pub fn completion_matches(&self, state: &StateStore) -> bool {
        let Some(task) = state.task_run(&self.root_task_run_id) else {
            return false;
        };
        let Some(attempt) = task.attempt(&self.feedback_attempt_id) else {
            return false;
        };
        task.status == TaskRunStatus::Succeeded
            && task.current_attempt_id.as_deref() == Some(self.feedback_attempt_id.as_str())
            && task.attempts.len() == usize::try_from(self.child_attempt_no).unwrap_or(0)
            && task.verification_status == "not_run"
            && attempt.status == AttemptStatus::Succeeded
            && attempt.verification_status == "not_run"
            && attempt
                .evidence_refs
                .iter()
                .any(|reference| reference == &self.apply_verification_event_id)
            && task
                .evidence_refs
                .iter()
                .any(|reference| reference == &self.apply_verification_event_id)
            && state
                .loop_run(&self.feedback_loop_id)
                .map(|loop_state| loop_state.status)
                == Some(LoopStatus::Completed)
    }

    /// Explicit feedback continuation mode leaves the root Running so a later
    /// proposal cycle can start Attempt N+1 under the same origin.
    pub fn continuation_matches(&self, state: &StateStore) -> bool {
        let Some(task) = state.task_run(&self.root_task_run_id) else {
            return false;
        };
        let Some(attempt) = task.attempt(&self.feedback_attempt_id) else {
            return false;
        };
        task.status == TaskRunStatus::Running
            && task.current_attempt_id.as_deref() == Some(self.feedback_attempt_id.as_str())
            && task.attempts.len() == usize::try_from(self.child_attempt_no).unwrap_or(0)
            && task.verification_status == "not_run"
            && attempt.status == AttemptStatus::Succeeded
            && attempt.verification_status == "not_run"
            && attempt
                .evidence_refs
                .iter()
                .any(|reference| reference == &self.apply_verification_event_id)
            && state
                .loop_run(&self.feedback_loop_id)
                .map(|loop_state| loop_state.status)
                == Some(LoopStatus::Completed)
    }
}

#[derive(Clone, PartialEq, Eq)]
struct FeedbackWorkspaceIdentity {
    canonical: PathBuf,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
}

impl FeedbackWorkspaceIdentity {
    fn root_hash(&self) -> Option<String> {
        #[cfg(unix)]
        {
            Some(crate::workspace_read::workspace_root_hash(
                &self.canonical,
                self.device,
                self.inode,
            ))
        }
        #[cfg(not(unix))]
        {
            let _ = self;
            None
        }
    }
}

fn reject_symlink_components(path: &Path) -> Result<(), ProviderRunError> {
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component.as_os_str());
        if let Ok(metadata) = fs::symlink_metadata(&current) {
            if metadata.file_type().is_symlink() {
                return Err(ProviderRunError::InvalidRequest);
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn feedback_workspace_identity(
    workspace: &Path,
) -> Result<FeedbackWorkspaceIdentity, ProviderRunError> {
    use std::os::unix::fs::MetadataExt;
    if workspace.to_str().is_none()
        || !workspace.is_absolute()
        || workspace.parent().is_none()
        || workspace
            .components()
            .any(|part| matches!(part, Component::ParentDir))
    {
        return Err(ProviderRunError::InvalidRequest);
    }
    reject_symlink_components(workspace)?;
    let metadata = fs::metadata(workspace).map_err(|_| ProviderRunError::InvalidRequest)?;
    if !metadata.is_dir() {
        return Err(ProviderRunError::InvalidRequest);
    }
    let canonical = fs::canonicalize(workspace).map_err(|_| ProviderRunError::InvalidRequest)?;
    Ok(FeedbackWorkspaceIdentity {
        canonical,
        device: metadata.dev(),
        inode: metadata.ino(),
    })
}

#[cfg(not(unix))]
fn feedback_workspace_identity(
    workspace: &Path,
) -> Result<FeedbackWorkspaceIdentity, ProviderRunError> {
    if !workspace.is_absolute()
        || workspace.parent().is_none()
        || workspace
            .components()
            .any(|part| matches!(part, Component::ParentDir))
    {
        return Err(ProviderRunError::InvalidRequest);
    }
    reject_symlink_components(workspace)?;
    let metadata = fs::metadata(workspace).map_err(|_| ProviderRunError::InvalidRequest)?;
    if !metadata.is_dir() {
        return Err(ProviderRunError::InvalidRequest);
    }
    let canonical = fs::canonicalize(workspace).map_err(|_| ProviderRunError::InvalidRequest)?;
    Ok(FeedbackWorkspaceIdentity { canonical })
}

pub struct SourceFeedbackRuntimePathCheck {
    workspace: FeedbackWorkspaceIdentity,
    events: PathBuf,
    model_calls: PathBuf,
    projection: Option<PathBuf>,
}

impl SourceFeedbackRuntimePathCheck {
    pub fn revalidate(&self) -> Result<(), ProviderRunError> {
        let current = feedback_workspace_identity(&self.workspace.canonical)?;
        if current != self.workspace {
            return Err(ProviderRunError::InvalidRequest);
        }
        for path in std::iter::once(&self.events)
            .chain(std::iter::once(&self.model_calls))
            .chain(self.projection.iter())
        {
            if path
                .components()
                .any(|part| matches!(part, Component::ParentDir))
                || reject_symlink_components(path).is_err()
            {
                return Err(ProviderRunError::InvalidRequest);
            }
            if let Ok(canonical) = fs::canonicalize(path) {
                if canonical.starts_with(&current.canonical) {
                    return Err(ProviderRunError::InvalidRequest);
                }
            }
        }
        Ok(())
    }
}

pub struct BoundedSourceFeedbackProviderRun {
    inner: ForegroundProviderRun,
    config: RuntimeConfig,
    target: SourceFeedbackTarget,
    feedback: SourceFeedback,
    workspace_identity: FeedbackWorkspaceIdentity,
    continue_task: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct BoundedSourceFeedbackProviderRunOutcome {
    pub outcome: crate::loop_controller::ResolvedModelLoopOutcome,
    pub loop_status: LoopStatus,
    budget: LoopBudget,
    reported_token_budget: Option<ReportedTokenBudget>,
    final_evidence_refs: Vec<String>,
}

impl BoundedSourceFeedbackProviderRunOutcome {
    pub fn budget(&self) -> &LoopBudget {
        &self.budget
    }

    pub fn reported_token_budget(&self) -> Option<&ReportedTokenBudget> {
        self.reported_token_budget.as_ref()
    }

    /// The final Attempt evidence must include the apply verification event,
    /// linking proposal, apply/verification and feedback under one root TaskRun.
    pub fn completion_matches(&self, feedback: &SourceFeedback) -> bool {
        self.outcome.decision == ModelDecision::CompleteLoop
            && self.loop_status == LoopStatus::Completed
            && self
                .final_evidence_refs
                .iter()
                .any(|reference| reference == &feedback.verification_event_id)
    }
}

fn task_origin<'a>(
    events: &'a [EventEnvelope],
    root_task_run_id: &str,
) -> Result<&'a EventEnvelope, ProviderRunError> {
    let mut origins = events.iter().filter(|event| {
        event.event_type == "task_run_started"
            && event.task_run_id.as_deref() == Some(root_task_run_id)
    });
    let origin = origins.next().ok_or(ProviderRunError::InvalidRequest)?;
    if origins.next().is_some() {
        return Err(ProviderRunError::InvalidRequest);
    }
    Ok(origin)
}

fn check_reported_token_budget(
    task: &crate::domain::TaskRun,
    config: &RuntimeConfig,
    call_id: &str,
) -> Result<(), ProviderRunError> {
    match (task.reported_token_budget(), config.reported_token_limit) {
        (None, None) => Ok(()),
        (Some(budget), Some(limit)) if budget.limit() == limit => budget
            .check_send(call_id)
            .map_err(|_| ProviderRunError::InvalidRequest),
        _ => Err(ProviderRunError::InvalidRequest),
    }
}

fn feedback_continuation_budget_matches(
    task: &crate::domain::TaskRun,
    target: &SourceFeedbackTarget,
) -> bool {
    if target.child_attempt_no != 3
        || task.attempts.len() != 2
        || task.budget.max_attempts != 6
        || task.budget.attempts_used != 2
    {
        return false;
    }
    let budget = &task.budget;
    let Some(attempts_after) = budget.attempts_used.checked_add(1) else {
        return false;
    };
    let Some(steps_after) = budget.steps_used.checked_add(1) else {
        return false;
    };
    let Some(model_after) = budget.model_calls_used.checked_add(1) else {
        return false;
    };
    if attempts_after > budget.max_attempts
        || steps_after > budget.max_steps
        || model_after > budget.max_model_calls
        || budget.tool_calls_used > budget.max_tool_calls
    {
        return false;
    }
    budget.max_attempts - attempts_after >= 3
        && budget.max_steps - steps_after >= budget.max_steps / 2
        && budget.max_model_calls - model_after >= budget.max_model_calls / 2
        && budget.max_tool_calls - budget.tool_calls_used >= budget.max_tool_calls / 2
}

fn validate_feedback_store_identity(
    config: &RuntimeConfig,
    feedback_loop_id: &str,
    model_call_id: &str,
) -> Result<(), ProviderRunError> {
    if ModelCallStore::open(config.model_calls_path())
        .map_err(|_| ProviderRunError::RunHistoryUnavailable)?
        .contains_run_identity(feedback_loop_id, model_call_id)
        .map_err(|_| ProviderRunError::RunHistoryUnavailable)?
    {
        return Err(ProviderRunError::DuplicateRunIdentity);
    }
    if ToolCallRecordStore::open(config.tool_calls_path())
        .map_err(|_| ProviderRunError::InvalidRequest)?
        .contains_run_or_call(feedback_loop_id, feedback_loop_id, None)
        .map_err(|_| ProviderRunError::InvalidRequest)?
        || crate::audit_store::CheckpointStore::open(config.checkpoints_path())
            .latest_for(feedback_loop_id, None)
            .map_err(|_| ProviderRunError::InvalidRequest)?
            .is_some()
        || crate::audit_store::SideEffectLedger::open(config.side_effects_path())
            .read_all()
            .map_err(|_| ProviderRunError::InvalidRequest)?
            .iter()
            .any(|record| record.loop_run_id == feedback_loop_id)
        || crate::audit_store::TraceStore::open(config.traces_path())
            .read_all()
            .map_err(|_| ProviderRunError::InvalidRequest)?
            .iter()
            .any(|record| record.loop_run_id.as_deref() == Some(feedback_loop_id))
    {
        return Err(ProviderRunError::InvalidRequest);
    }
    Ok(())
}

fn feedback_target_from_events(
    config: &RuntimeConfig,
    events: &[EventEnvelope],
    workspace: &Path,
    workspace_root: &str,
    root_task_run_id: &str,
    feedback: &SourceFeedback,
) -> Result<SourceFeedbackTarget, ProviderRunError> {
    if root_task_run_id.trim().is_empty()
        || feedback.task_run_id != root_task_run_id
        || feedback.schema != "steerbox-source-feedback:1"
        || feedback.status != "verified"
        || !feedback.bytes_verified
        || feedback.tests_run
    {
        return Err(ProviderRunError::InvalidRequest);
    }
    let state = StateStore::rebuild(events).map_err(|_| ProviderRunError::InvalidRequest)?;
    let task = state
        .task_run(root_task_run_id)
        .ok_or(ProviderRunError::InvalidRequest)?;
    if task.status != TaskRunStatus::Running
        || task.workspace_ref.as_deref() != Some(workspace_root)
        || task.attempts.len() < 2
        || task.attempts.len() % 3 != 2
        || task.current_attempt_id.as_deref() != Some(feedback.attempt_id.as_str())
    {
        return Err(ProviderRunError::InvalidRequest);
    }
    let proposal_attempt = task
        .attempts
        .get(task.attempts.len() - 2)
        .ok_or(ProviderRunError::InvalidRequest)?;
    let apply_attempt = task
        .attempts
        .last()
        .ok_or(ProviderRunError::InvalidRequest)?;
    if proposal_attempt.status != AttemptStatus::WaitingHuman
        || proposal_attempt.verification_status != "not_run"
        || apply_attempt.status != AttemptStatus::Succeeded
        || apply_attempt.verification_status != "passed"
        || apply_attempt.parent_attempt_id.as_deref() != Some(proposal_attempt.attempt_id.as_str())
        || apply_attempt.attempt_id != feedback.attempt_id
        || apply_attempt.attempt_id != format!("{root_task_run_id}:attempt:{}", task.attempts.len())
    {
        return Err(ProviderRunError::InvalidRequest);
    }
    let origin = task_origin(events, root_task_run_id)?;
    let project_id = origin
        .project_id
        .clone()
        .filter(|value| value == &config.project_ref)
        .ok_or(ProviderRunError::InvalidRequest)?;
    let goal_id = origin
        .goal_id
        .clone()
        .ok_or(ProviderRunError::InvalidRequest)?;
    let task_id = origin
        .task_id
        .clone()
        .ok_or(ProviderRunError::InvalidRequest)?;
    if origin.portfolio_id.is_some() || task.task_id != task_id {
        return Err(ProviderRunError::InvalidRequest);
    }
    if task.budget.attempts_used
        != u32::try_from(task.attempts.len()).map_err(|_| ProviderRunError::InvalidRequest)?
    {
        return Err(ProviderRunError::InvalidRequest);
    }
    validate_source_cycle_lineage(
        &state,
        events,
        root_task_run_id,
        &project_id,
        &goal_id,
        &task_id,
        workspace_root,
    )?;
    if !feedback.matches_history_in_workspace_for_task(
        events,
        &config.project_ref,
        workspace,
        &task_id,
    ) {
        return Err(ProviderRunError::InvalidRequest);
    }
    let expected_apply_loop = format!("{root_task_run_id}-source-apply-{}", task.attempts.len());
    if feedback.loop_run_id != expected_apply_loop {
        return Err(ProviderRunError::InvalidRequest);
    }
    let root_loops: Vec<_> = state
        .loops()
        .filter(|loop_state| loop_state.task_run_id == root_task_run_id)
        .collect();
    if root_loops.len() != task.attempts.len() {
        return Err(ProviderRunError::InvalidRequest);
    }
    for (index, attempt) in task.attempts.iter().enumerate() {
        let ordinal = index as u32 + 1;
        let mut matching = root_loops.iter().filter(|loop_state| {
            loop_state.start_attempt_id.as_deref() == Some(attempt.attempt_id.as_str())
        });
        let loop_state = matching.next().ok_or(ProviderRunError::InvalidRequest)?;
        if matching.next().is_some()
            || loop_state.status != LoopStatus::Completed
            || loop_state.task_run_id != root_task_run_id
            || loop_state.project_id.as_deref() != Some(project_id.as_str())
            || loop_state.goal_id != goal_id
            || loop_state.portfolio_id.is_some()
        {
            return Err(ProviderRunError::InvalidRequest);
        }
        if ordinal % 3 == 2
            && loop_state.loop_run_id != format!("{root_task_run_id}-source-apply-{ordinal}")
        {
            return Err(ProviderRunError::InvalidRequest);
        }
        if ordinal.is_multiple_of(3)
            && loop_state.loop_run_id != format!("{root_task_run_id}-source-feedback-{ordinal}")
        {
            return Err(ProviderRunError::InvalidRequest);
        }
    }
    let Some(apply_loop) = root_loops
        .iter()
        .find(|loop_state| loop_state.loop_run_id == feedback.loop_run_id)
        .copied()
    else {
        return Err(ProviderRunError::InvalidRequest);
    };
    let Some(proposal_loop) = root_loops
        .iter()
        .find(|loop_state| {
            loop_state.start_attempt_id.as_deref() == Some(proposal_attempt.attempt_id.as_str())
        })
        .copied()
    else {
        return Err(ProviderRunError::InvalidRequest);
    };
    let root_starts: Vec<_> = events
        .iter()
        .filter(|event| {
            event.event_type == "loop_started"
                && event.task_run_id.as_deref() == Some(root_task_run_id)
        })
        .collect();
    if root_starts.len() != root_loops.len()
        || !root_starts
            .iter()
            .any(|event| event.loop_run_id.as_deref() == Some(proposal_loop.loop_run_id.as_str()))
        || !root_starts
            .iter()
            .any(|event| event.loop_run_id.as_deref() == Some(apply_loop.loop_run_id.as_str()))
    {
        return Err(ProviderRunError::InvalidRequest);
    }
    let mut apply_starts = events.iter().filter(|event| {
        event.event_type == "loop_started"
            && event.loop_run_id.as_deref() == Some(apply_loop.loop_run_id.as_str())
    });
    let apply_start = apply_starts
        .next()
        .ok_or(ProviderRunError::InvalidRequest)?;
    if apply_starts.next().is_some() {
        return Err(ProviderRunError::InvalidRequest);
    }
    let claim = apply_start
        .payload
        .get("source_apply")
        .and_then(|value| value.as_object())
        .ok_or(ProviderRunError::InvalidRequest)?;
    let source = claim
        .get("proposal_source")
        .and_then(|value| value.as_object())
        .ok_or(ProviderRunError::InvalidRequest)?;
    if claim.get("schema").and_then(|value| value.as_str())
        != Some("source-feedback-v1:apply-start:1")
        || claim
            .get("root_task_run_id")
            .and_then(|value| value.as_str())
            != Some(root_task_run_id)
        || claim
            .get("parent_attempt_id")
            .and_then(|value| value.as_str())
            != Some(proposal_attempt.attempt_id.as_str())
        || claim
            .get("child_attempt_id")
            .and_then(|value| value.as_str())
            != Some(apply_attempt.attempt_id.as_str())
        || claim
            .get("apply_loop_run_id")
            .and_then(|value| value.as_str())
            != Some(apply_loop.loop_run_id.as_str())
        || source.get("project_id").and_then(|value| value.as_str()) != Some(project_id.as_str())
        || source.get("task_run_id").and_then(|value| value.as_str()) != Some(root_task_run_id)
        || source.get("attempt_id").and_then(|value| value.as_str())
            != Some(proposal_attempt.attempt_id.as_str())
        || source.get("loop_run_id").and_then(|value| value.as_str())
            != Some(proposal_loop.loop_run_id.as_str())
    {
        return Err(ProviderRunError::InvalidRequest);
    }
    if !apply_attempt
        .evidence_refs
        .contains(&feedback.verification_event_id)
    {
        return Err(ProviderRunError::InvalidRequest);
    }
    let child_attempt_no =
        u32::try_from(task.attempts.len() + 1).map_err(|_| ProviderRunError::InvalidRequest)?;
    let feedback_attempt_id = format!("{root_task_run_id}:attempt:{child_attempt_no}");
    let feedback_loop_id = format!("{root_task_run_id}-source-feedback-{child_attempt_no}");
    if task.budget.attempts_used >= task.budget.max_attempts
        || task.budget.steps_used >= task.budget.max_steps
        || task.budget.model_calls_used >= task.budget.max_model_calls
        || task.attempt(&feedback_attempt_id).is_some()
        || state.loop_run(&feedback_loop_id).is_some()
    {
        return Err(ProviderRunError::InvalidRequest);
    }
    let attempt_event_id =
        format!("{root_task_run_id}:source-feedback:{child_attempt_no}:attempt_started");
    let loop_event_id = format!("{feedback_loop_id}:started");
    if events.iter().any(|event| {
        event.event_id == attempt_event_id
            || event.event_id == loop_event_id
            || event.attempt_id.as_deref() == Some(feedback_attempt_id.as_str())
            || event.loop_run_id.as_deref() == Some(feedback_loop_id.as_str())
            || (event.aggregate_type == "loop_run" && event.aggregate_id == feedback_loop_id)
    }) {
        return Err(ProviderRunError::InvalidRequest);
    }
    let model_call_id = format!("call-{feedback_loop_id}-step-1");
    check_reported_token_budget(task, config, &model_call_id)?;
    Ok(SourceFeedbackTarget {
        root_task_run_id: root_task_run_id.to_owned(),
        proposal_attempt_id: proposal_attempt.attempt_id.clone(),
        proposal_loop_id: proposal_loop.loop_run_id.clone(),
        apply_attempt_id: apply_attempt.attempt_id.clone(),
        feedback_attempt_id,
        feedback_loop_id,
        project_id,
        goal_id,
        task_id,
        workspace_ref: workspace_root.to_owned(),
        apply_verification_event_id: feedback.verification_event_id.clone(),
        child_attempt_no,
    })
}

pub fn source_feedback_target(
    config: &RuntimeConfig,
    workspace: &Path,
    root_task_run_id: &str,
    feedback: &SourceFeedback,
) -> Result<SourceFeedbackTarget, ProviderRunError> {
    let identity = feedback_workspace_identity(workspace)?;
    let root_hash = identity
        .root_hash()
        .ok_or(ProviderRunError::InvalidRequest)?;
    let events = EventLog::read_existing(config.events_path())
        .map_err(|_| ProviderRunError::RunHistoryUnavailable)?;
    feedback_target_from_events(
        config,
        &events,
        &identity.canonical,
        &root_hash,
        root_task_run_id,
        feedback,
    )
}

impl ForegroundProviderRun {
    pub fn prepare_source_feedback(
        config: &RuntimeConfig,
        request: ProviderRunRequest,
        workspace: &Path,
        feedback: SourceFeedback,
    ) -> Result<BoundedSourceFeedbackProviderRun, ProviderRunError> {
        let identity = feedback_workspace_identity(workspace)?;
        let root_hash = identity
            .root_hash()
            .ok_or(ProviderRunError::InvalidRequest)?;
        let events = EventLog::read_existing(config.events_path())
            .map_err(|_| ProviderRunError::RunHistoryUnavailable)?;
        let target = feedback_target_from_events(
            config,
            &events,
            &identity.canonical,
            &root_hash,
            &request.task_run_id,
            &feedback,
        )?;
        if request.project_id != target.project_id
            || request.goal_id != target.goal_id
            || request.loop_run_id != target.feedback_loop_id
            || request.task_run_id != target.root_task_run_id
        {
            return Err(ProviderRunError::InvalidRequest);
        }
        let inner = Self::prepare_internal(config, request, None, None, None)?;
        Ok(BoundedSourceFeedbackProviderRun {
            inner,
            config: config.clone(),
            target,
            feedback,
            workspace_identity: identity,
            continue_task: false,
        })
    }
}

impl BoundedSourceFeedbackProviderRun {
    /// Finish feedback Attempt N as Succeeded/not_run while leaving the root
    /// TaskRun Running for an explicit next source-proposal cycle.
    pub fn with_continue_task(mut self) -> Result<Self, ProviderRunError> {
        let history = EventLog::read_existing(self.config.events_path())
            .map_err(|_| ProviderRunError::RunHistoryUnavailable)?;
        let state = StateStore::rebuild(&history).map_err(|_| ProviderRunError::InvalidRequest)?;
        let task = state
            .task_run(&self.target.root_task_run_id)
            .ok_or(ProviderRunError::InvalidRequest)?;
        if !feedback_continuation_budget_matches(task, &self.target) {
            return Err(ProviderRunError::InvalidRequest);
        }
        self.continue_task = true;
        Ok(self)
    }

    pub fn feedback_prompt_hash(&self) -> &str {
        &self.inner.prompt.metadata().rendered_messages_hash
    }

    pub fn workspace_ref(&self) -> Option<String> {
        self.workspace_identity.root_hash()
    }

    pub fn target(&self) -> &SourceFeedbackTarget {
        &self.target
    }

    pub fn validate_runtime_paths(
        &self,
        events: &Path,
        model_calls: &Path,
        projection: Option<&Path>,
    ) -> Result<SourceFeedbackRuntimePathCheck, ProviderRunError> {
        let check = SourceFeedbackRuntimePathCheck {
            workspace: self.workspace_identity.clone(),
            events: events.to_owned(),
            model_calls: model_calls.to_owned(),
            projection: projection.map(Path::to_owned),
        };
        check.revalidate()?;
        Ok(check)
    }

    pub fn run_with_transport<T: ProviderTransport, S: ProgressSink + 'static>(
        self,
        transport: T,
        events: EventLog,
        model_calls: ModelCallStore,
        sink: S,
    ) -> Result<BoundedSourceFeedbackProviderRunOutcome, ProviderRunError> {
        if !matches!(
            self.inner.profile.endpoint_protocol.as_str(),
            OPENAI_COMPATIBLE_CHAT_PROTOCOL | OPENAI_RESPONSES_PROTOCOL
        ) {
            return Err(ProviderRunError::UnsupportedProtocol);
        }
        self.preflight(&events, &model_calls)?;
        let adapter = self
            .inner
            .profile
            .build_openai_adapter(transport)?
            .with_timeout_ms(
                self.inner
                    .profile
                    .effective_timeout_ms(SOURCE_WORKFLOW_TIMEOUT_MS),
            );
        self.execute(adapter, events, model_calls, sink)
    }

    pub fn run_with_anthropic_transport<T: AnthropicTransport, S: ProgressSink + 'static>(
        self,
        transport: T,
        events: EventLog,
        model_calls: ModelCallStore,
        sink: S,
    ) -> Result<BoundedSourceFeedbackProviderRunOutcome, ProviderRunError> {
        if self.inner.profile.endpoint_protocol != ANTHROPIC_MESSAGES_PROTOCOL {
            return Err(ProviderRunError::UnsupportedProtocol);
        }
        self.preflight(&events, &model_calls)?;
        let adapter = AnthropicAdapter::new(
            self.inner.profile.provider.clone(),
            self.inner.profile.endpoint.clone(),
            transport,
            self.inner.profile.auth_ref.clone(),
        )
        .with_endpoint_mode(self.inner.profile.endpoint_mode)
        .with_model_id(&self.inner.request.model_id)
        .with_timeout_ms(
            self.inner
                .profile
                .effective_timeout_ms(SOURCE_WORKFLOW_TIMEOUT_MS),
        );
        self.execute(adapter, events, model_calls, sink)
    }

    pub fn run_with_resolver<R: CredentialResolver, S: ProgressSink + 'static>(
        self,
        resolver: R,
        events: EventLog,
        model_calls: ModelCallStore,
        sink: S,
    ) -> Result<BoundedSourceFeedbackProviderRunOutcome, ProviderRunError> {
        match self.inner.profile.endpoint_protocol.as_str() {
            OPENAI_COMPATIBLE_CHAT_PROTOCOL | OPENAI_RESPONSES_PROTOCOL => {
                let transport = HttpProviderTransport::new(resolver)
                    .map_err(|_| ProviderRunError::TransportBuild)?;
                self.run_with_transport(transport, events, model_calls, sink)
            }
            ANTHROPIC_MESSAGES_PROTOCOL => {
                let transport = HttpAnthropicTransport::new(resolver)
                    .map_err(|_| ProviderRunError::TransportBuild)?;
                self.run_with_anthropic_transport(transport, events, model_calls, sink)
            }
            _ => Err(ProviderRunError::UnsupportedProtocol),
        }
    }

    fn preflight(
        &self,
        events: &EventLog,
        model_calls: &ModelCallStore,
    ) -> Result<(), ProviderRunError> {
        let current = feedback_workspace_identity(&self.workspace_identity.canonical)?;
        if current != self.workspace_identity {
            return Err(ProviderRunError::InvalidRequest);
        }
        let root_hash = self
            .workspace_identity
            .root_hash()
            .ok_or(ProviderRunError::InvalidRequest)?;
        let history = events
            .read_all()
            .map_err(|_| ProviderRunError::RunHistoryUnavailable)?;
        let target = feedback_target_from_events(
            &self.config,
            &history,
            &self.workspace_identity.canonical,
            &root_hash,
            &self.target.root_task_run_id,
            &self.feedback,
        )?;
        if target != self.target {
            return Err(ProviderRunError::DuplicateRunIdentity);
        }
        if self.continue_task {
            let state =
                StateStore::rebuild(&history).map_err(|_| ProviderRunError::InvalidRequest)?;
            let task = state
                .task_run(&self.target.root_task_run_id)
                .ok_or(ProviderRunError::InvalidRequest)?;
            if !feedback_continuation_budget_matches(task, &self.target) {
                return Err(ProviderRunError::InvalidRequest);
            }
        }
        let _ = model_calls;
        check_repair_reservations(
            events.path(),
            &self.target.feedback_loop_id,
            &self.target.root_task_run_id,
        )
    }

    fn execute<A: ResolvedModelAdapter, S: ProgressSink + 'static>(
        self,
        adapter: A,
        events: EventLog,
        model_calls: ModelCallStore,
        sink: S,
    ) -> Result<BoundedSourceFeedbackProviderRunOutcome, ProviderRunError> {
        let events = lock_run(events)?;
        self.preflight(&events, &model_calls)?;
        let call_id = format!("call-{}-step-1", self.target.feedback_loop_id);
        validate_feedback_store_identity(&self.config, &self.target.feedback_loop_id, &call_id)?;
        let history = events
            .read_all()
            .map_err(|_| ProviderRunError::RunHistoryUnavailable)?;
        let state = StateStore::rebuild(&history).map_err(|_| ProviderRunError::InvalidRequest)?;
        let task = state
            .task_run(&self.target.root_task_run_id)
            .cloned()
            .ok_or(ProviderRunError::InvalidRequest)?;
        let mut cumulative = Vec::new();
        for attempt in &task.attempts {
            for reference in &attempt.evidence_refs {
                if !cumulative.contains(reference) {
                    cumulative.push(reference.clone());
                }
            }
        }
        if !cumulative.contains(&self.feedback.verification_event_id) {
            cumulative.push(self.feedback.verification_event_id.clone());
        }
        let tools = ToolCallRecordStore::open(tool_call_store_path(events.path()))?;
        let inbox = UserCommandInbox::open(events.path().with_file_name("commands.jsonl"));
        let request = &self.inner.request;
        let mut goal = GoalContract::new(
            &self.target.goal_id,
            &self.target.project_id,
            &request.objective,
            Vec::new(),
            vec![".steerbox".into()],
            vec!["model_complete_loop_no_action".into()],
        );
        goal.allowed_tools = Vec::new();
        goal.allowed_models = vec![request.model_id.clone()];
        let claim = json!({
            "schema":"source-feedback-v1:run:1",
            "root_task_run_id":self.target.root_task_run_id,
            "proposal_attempt_id":self.target.proposal_attempt_id,
            "apply_attempt_id":self.target.apply_attempt_id,
            "feedback_attempt_id":self.target.feedback_attempt_id,
            "feedback_loop_run_id":self.target.feedback_loop_id,
            "feedback":self.feedback,
            "prompt_hash":self.feedback_prompt_hash(),
            "workspace_ref":self.target.workspace_ref,
        });
        let controller = ReadOnlyLoopController::start_provider_feedback_observation(
            events,
            goal,
            self.target.feedback_loop_id.clone(),
            self.target.apply_attempt_id.clone(),
            task,
            &self.inner.prompt,
            cumulative,
            claim,
            sink,
        )?
        .with_model_call_store(model_calls)
        .with_command_inbox(inbox)
        .with_tool_call_store(tools);
        let mut controller = controller;
        let result =
            (|| -> Result<crate::loop_controller::ResolvedModelLoopOutcome, ProviderRunError> {
                let registry =
                    ToolRegistry::baseline().map_err(|_| ProviderRunError::InvalidRequest)?;
                let gate = PolicyGate::new();
                let executor = ReadOnlyToolExecutor;
                let workspace = self.workspace_identity.canonical.clone();
                let runtime = ModelActionRuntime::new(&registry, &gate, &executor, &workspace);
                let adapter = FeedbackOnlyAdapter { inner: adapter };
                let check = || {
                    let current = feedback_workspace_identity(&workspace)
                        .map_err(|_| ModelAdapterError::ProviderTextUnmappable)?;
                    if current != self.workspace_identity {
                        return Err(ModelAdapterError::ResolvedBindingMismatch {
                            field: "workspace_ref",
                        });
                    }
                    Ok(())
                };
                let outcome = controller.run_resolved_model_loop_with_completion_check(
                    &adapter,
                    ModelRequest {
                        model_id: request.model_id.clone(),
                        goal_id: request.goal_id.clone(),
                        loop_run_id: self.target.feedback_loop_id.clone(),
                        step_id: "step-1".into(),
                        objective: request.objective.clone(),
                        observation: request.observation.clone(),
                    },
                    &self.inner.prompt,
                    &self.inner.route,
                    &runtime,
                    1,
                    ReadOnlyCompletion {
                        stage: None,
                        check: Some(&check),
                        disposition: if self.continue_task {
                            CompletionDisposition::CompleteChildAttempt
                        } else {
                            CompletionDisposition::CompleteTask
                        },
                    },
                )?;
                if outcome.decision != ModelDecision::CompleteLoop
                    || outcome.stop_reason
                        != crate::loop_controller::ResolvedModelLoopStopReason::CompleteLoop
                    || controller.status() != LoopStatus::Completed
                {
                    return Err(ProviderRunError::IncompleteSourceFeedbackRun);
                }
                Ok(outcome)
            })();
        let outcome = ForegroundProviderRun::finish_recorded_run(&mut controller, result)?;
        let final_evidence_refs = controller
            .task_run()
            .current_attempt_id
            .as_deref()
            .and_then(|attempt_id| controller.task_run().attempt(attempt_id))
            .map(|attempt| attempt.evidence_refs.clone())
            .unwrap_or_default();
        let outcome = BoundedSourceFeedbackProviderRunOutcome {
            outcome,
            loop_status: controller.status(),
            budget: controller.task_run().budget.clone(),
            reported_token_budget: controller.task_run().reported_token_budget.clone(),
            final_evidence_refs,
        };
        if !outcome.completion_matches(&self.feedback) {
            return Err(ProviderRunError::IncompleteSourceFeedbackRun);
        }
        Ok(outcome)
    }
}

struct FeedbackOnlyAdapter<A> {
    inner: A,
}

impl<A: ResolvedModelAdapter> ResolvedModelAdapter for FeedbackOnlyAdapter<A> {
    fn complete_resolved_with_action(
        &self,
        request: ModelRequest,
        pack: &ResolvedPromptPack,
    ) -> Result<ResolvedModelResponseWithAction, ResolvedCallFailure> {
        let response = self.inner.complete_resolved_with_action(request, pack)?;
        if response.response.action.is_some()
            || response.response.decision != ModelDecision::CompleteLoop
        {
            return Err(ResolvedCallFailure::after_response(
                ModelAdapterError::ProviderTextUnmappable,
                &response.input_context_hash,
                &response.provider_response,
                pack.model_name(),
            ));
        }
        Ok(response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{LoopBudget, TaskRun};
    use crate::reported_token_budget::ReportedTokenBudget;

    fn task_with_budget(limit: Option<u64>) -> TaskRun {
        let mut task = TaskRun::new(
            "task-feedback-test",
            "task-feedback-test",
            LoopBudget::new(1, 1, 1, 1, 0, 1, 1, 1),
        )
        .unwrap();
        task.reported_token_budget = limit.map(ReportedTokenBudget::new);
        task
    }

    fn config(limit: Option<u64>) -> RuntimeConfig {
        let mut config = RuntimeConfig::default_for_project("feedback-test").unwrap();
        config.reported_token_limit = limit;
        config
    }

    #[test]
    fn reported_token_budget_matches_task_configuration() {
        let call = "call-task-feedback-3-step-1";
        assert!(check_reported_token_budget(&task_with_budget(None), &config(None), call).is_ok());
        assert!(
            check_reported_token_budget(&task_with_budget(Some(10)), &config(Some(10)), call)
                .is_ok()
        );
        for (task_limit, config_limit) in [(None, Some(10)), (Some(10), None), (Some(10), Some(20))]
        {
            assert!(
                check_reported_token_budget(
                    &task_with_budget(task_limit),
                    &config(config_limit),
                    call,
                )
                .is_err(),
                "accepted mismatched reported token budget {task_limit:?}/{config_limit:?}"
            );
        }
    }

    #[test]
    fn reported_token_budget_rejects_exhausted_blocked_and_settled_sends() {
        let call = "call-task-feedback-3-step-1";
        let mut exhausted = task_with_budget(Some(5));
        exhausted
            .reported_token_budget
            .as_mut()
            .unwrap()
            .settle("call-old", Some(3), Some(2))
            .unwrap();
        assert!(check_reported_token_budget(&exhausted, &config(Some(5)), call).is_err());

        let mut blocked = task_with_budget(Some(10));
        let _ = blocked
            .reported_token_budget
            .as_mut()
            .unwrap()
            .settle("call-old", None, Some(1));
        assert!(check_reported_token_budget(&blocked, &config(Some(10)), call).is_err());

        let mut settled = task_with_budget(Some(10));
        settled
            .reported_token_budget
            .as_mut()
            .unwrap()
            .settle(call, Some(1), Some(1))
            .unwrap();
        assert!(check_reported_token_budget(&settled, &config(Some(10)), call).is_err());

        let mut allowed = task_with_budget(Some(10));
        allowed
            .reported_token_budget
            .as_mut()
            .unwrap()
            .settle("call-old", Some(2), Some(2))
            .unwrap();
        assert!(check_reported_token_budget(&allowed, &config(Some(10)), call).is_ok());
    }
}
