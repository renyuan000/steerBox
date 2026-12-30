use super::*;
use crate::domain::{AttemptStatus, EventEnvelope, RiskLevel, TaskRunStatus};
use crate::http_transport::HttpAnthropicTransport;
use crate::loop_controller::{
    CompletionDisposition, ModelActionRuntime, ReadOnlyCompletion, ResolvedModelLoopOutcome,
    StagedDecision,
};
use crate::model_contracts::ModelActionEnvelope;
use crate::recovery_input::proposal::ProposalDestination;
use crate::state_store::StateStore;
use crate::task_features::{BlastRadius, ProfessionalDomain, TaskFeatures};
use crate::tool_executor::source_patch;
use crate::user_command_inbox::UserCommandInbox;
use serde_json::{json, Value};
use std::cell::{Cell, OnceCell};
use std::collections::BTreeMap;
use std::path::{Component, Path};
use std::sync::Arc;

/// Source-proposal/feedback calls can take longer than the 30s default.
const SOURCE_WORKFLOW_TIMEOUT_MS: u64 = 120_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundedReadOnlyRunConfig {
    pub workspace: PathBuf,
    pub allowed_paths: Vec<String>,
    pub max_iterations: u32,
}

pub struct BoundedReadOnlyProviderRun {
    inner: ForegroundProviderRun,
    run: BoundedReadOnlyRunConfig,
    steps: Vec<String>,
    workspace_identity: WorkspaceIdentity,
    source_hashes: Option<Vec<String>>,
    proposal_versions: Option<BTreeMap<String, String>>,
    destination: Option<Arc<ProposalDestination>>,
    config: RuntimeConfig,
    task_handoff_cycles: u8,
    task_continuation: Option<SourceProposalContinuationTarget>,
}

#[derive(Clone, Copy)]
pub(super) enum Inspection<'a> {
    Markdown(&'a BoundedReadOnlyRunConfig),
    Source(&'a BoundedReadOnlyRunConfig, &'a [String]),
    Proposal(&'a BoundedReadOnlyRunConfig, &'a [String]),
}

impl Inspection<'_> {
    pub(super) fn context(self) -> Value {
        let (run, example) = match self {
            Self::Markdown(run) => (run, action_example(run)),
            Self::Source(run, hashes) | Self::Proposal(run, hashes) => {
                (run, source_example(run, hashes))
            }
        };
        let mut context = json!({
            "workspace":run.workspace,"allowed_paths":run.allowed_paths,"max_iterations":run.max_iterations,
            "action_example":example
        });
        if let Self::Source(_, hashes) | Self::Proposal(_, hashes) = self {
            context["source_files"] = json!(run
                .allowed_paths
                .iter()
                .zip(hashes)
                .map(|(path, digest)| json!({"path":path,"expected_sha256":digest}))
                .collect::<Vec<_>>());
        }
        if let Self::Proposal(_, _) = self {
            let path = &run.allowed_paths[0];
            context["proposal_example"] = json!({
                "decision":"complete_loop","summary":"Propose one replacement","action":{
                    "schema_version":1,"action_id":"proposal-1","tool_id":"propose_source_patch",
                    "parameters":{"path":path,"expected":"unique original fragment","replacement":"new fragment"},
                    "path_scope":{"root":"/workspace","allowed_paths":[path]},
                    "verification":{"verifier_tool_id":"preview_source","parameters":{"path":path}}
                }
            });
        }
        context
    }
}

#[derive(PartialEq, Eq)]
struct PrivateDecision(String);

impl std::fmt::Debug for PrivateDecision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[redacted source proposal]")
    }
}

/// This synchronous outcome does not imply a background worker or durable resume.
/// RequestHuman and ContinueObservationWithoutAction retain the controller's status.
#[derive(Debug, PartialEq, Eq)]
pub struct BoundedReadOnlyProviderRunOutcome {
    pub outcome: ResolvedModelLoopOutcome,
    pub loop_status: LoopStatus,
    budget: LoopBudget,
    reported_token_budget: Option<ReportedTokenBudget>,
    proposal: Option<PrivateDecision>,
}

impl BoundedReadOnlyProviderRunOutcome {
    /// Original decision for private review only. Contains source, never log it.
    pub fn source_proposal_decision(&self) -> Option<&str> {
        self.proposal.as_ref().map(|p| p.0.as_str())
    }

    /// Snapshot of this synchronous run's TaskRun budget, not resumable state.
    pub fn budget(&self) -> &LoopBudget {
        &self.budget
    }

    pub fn reported_token_budget(&self) -> Option<&ReportedTokenBudget> {
        self.reported_token_budget.as_ref()
    }
}

#[derive(Clone, PartialEq, Eq)]
struct WorkspaceIdentity {
    canonical: PathBuf,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
}

impl WorkspaceIdentity {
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

/// Validated existing root and next child Attempt for a source-proposal
/// continuation after a held tool-free feedback Attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceProposalContinuationTarget {
    pub root_task_run_id: String,
    pub parent_attempt_id: String,
    pub proposal_attempt_id: String,
    pub loop_run_id: String,
    pub child_attempt_no: u32,
    pub project_id: String,
    pub goal_id: String,
    pub task_id: String,
    pub workspace_ref: String,
    pub budget: LoopBudget,
}

fn source_proposal_continuation_target_from_events(
    config: &RuntimeConfig,
    workspace_ref: &str,
    request: &ProviderRunRequest,
    parent_attempt_id: &str,
    max_iterations: u32,
    events: &[EventEnvelope],
) -> Result<SourceProposalContinuationTarget, ProviderRunError> {
    if request.task_run_id.trim().is_empty()
        || request.loop_run_id.trim().is_empty()
        || parent_attempt_id.trim().is_empty()
        || parent_attempt_id.starts_with("--")
        || request.loop_run_id.starts_with("--")
        || !(1..=16).contains(&max_iterations)
    {
        return Err(ProviderRunError::InvalidRequest);
    }
    let state = StateStore::rebuild(events).map_err(|_| ProviderRunError::InvalidRequest)?;
    let task = state
        .task_run(&request.task_run_id)
        .ok_or(ProviderRunError::InvalidRequest)?;
    if task.status != TaskRunStatus::Running || task.workspace_ref.as_deref() != Some(workspace_ref)
    {
        return Err(ProviderRunError::InvalidRequest);
    }
    let mut origins = events.iter().filter(|event| {
        event.event_type == "task_run_started"
            && event.task_run_id.as_deref() == Some(request.task_run_id.as_str())
    });
    let origin = origins.next().ok_or(ProviderRunError::InvalidRequest)?;
    if origins.next().is_some()
        || origin.project_id.as_deref() != Some(config.project_ref.as_str())
        || request.project_id != config.project_ref
        || origin.goal_id.as_deref() != Some(request.goal_id.as_str())
        || origin.task_id.as_deref() != Some(task.task_id.as_str())
        || origin.task_run_id.as_deref() != Some(request.task_run_id.as_str())
        || origin.portfolio_id.is_some()
    {
        return Err(ProviderRunError::InvalidRequest);
    }
    validate_source_cycle_lineage(
        &state,
        events,
        &request.task_run_id,
        &config.project_ref,
        &request.goal_id,
        &task.task_id,
        workspace_ref,
    )?;
    if task.attempts.len() < 3
        || task.attempts.len() % 3 != 0
        || u32::try_from(task.attempts.len()).map_err(|_| ProviderRunError::InvalidRequest)? > 64
    {
        return Err(ProviderRunError::InvalidRequest);
    }
    let parent_no =
        u32::try_from(task.attempts.len()).map_err(|_| ProviderRunError::InvalidRequest)?;
    let parent = task
        .attempts
        .last()
        .ok_or(ProviderRunError::InvalidRequest)?;
    if task.current_attempt_id.as_deref() != Some(parent_attempt_id)
        || parent.attempt_id != parent_attempt_id
        || parent.attempt_id != format!("{}:attempt:{parent_no}", request.task_run_id)
        || parent.status != AttemptStatus::Succeeded
        || parent.verification_status != "not_run"
    {
        return Err(ProviderRunError::InvalidRequest);
    }
    for (index, attempt) in task.attempts.iter().enumerate() {
        let ordinal = index as u32 + 1;
        match ordinal % 3 {
            1 => {
                if attempt.status != AttemptStatus::WaitingHuman
                    || attempt.verification_status != "not_run"
                {
                    return Err(ProviderRunError::InvalidRequest);
                }
            }
            2 => {
                let proposal = task
                    .attempts
                    .get(
                        index
                            .checked_sub(1)
                            .ok_or(ProviderRunError::InvalidRequest)?,
                    )
                    .ok_or(ProviderRunError::InvalidRequest)?;
                if attempt.status != AttemptStatus::Succeeded
                    || attempt.verification_status != "passed"
                    || attempt.parent_attempt_id.as_deref() != Some(proposal.attempt_id.as_str())
                {
                    return Err(ProviderRunError::InvalidRequest);
                }
            }
            _ => {
                let apply = task
                    .attempts
                    .get(
                        index
                            .checked_sub(1)
                            .ok_or(ProviderRunError::InvalidRequest)?,
                    )
                    .ok_or(ProviderRunError::InvalidRequest)?;
                if attempt.status != AttemptStatus::Succeeded
                    || attempt.verification_status != "not_run"
                    || attempt.parent_attempt_id.as_deref() != Some(apply.attempt_id.as_str())
                {
                    return Err(ProviderRunError::InvalidRequest);
                }
            }
        }
    }
    let budget = task.budget.clone();
    if budget.attempts_used != parent_no
        || budget
            .attempts_used
            .checked_add(3)
            .is_none_or(|value| value > budget.max_attempts)
        || budget
            .steps_used
            .checked_add(max_iterations + 2)
            .is_none_or(|value| value > budget.max_steps)
        || budget
            .model_calls_used
            .checked_add(max_iterations + 1)
            .is_none_or(|value| value > budget.max_model_calls)
        || budget
            .tool_calls_used
            .checked_add(2 * max_iterations + 1)
            .is_none_or(|value| value > budget.max_tool_calls)
    {
        return Err(ProviderRunError::InvalidRequest);
    }
    let root_loops: Vec<_> = state
        .loops()
        .filter(|loop_state| loop_state.task_run_id == request.task_run_id)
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
            || loop_state.task_run_id != request.task_run_id
            || loop_state.project_id.as_deref() != Some(config.project_ref.as_str())
            || loop_state.goal_id != request.goal_id
            || loop_state.portfolio_id.is_some()
        {
            return Err(ProviderRunError::InvalidRequest);
        }
        if ordinal % 3 == 2
            && loop_state.loop_run_id != format!("{}-source-apply-{ordinal}", request.task_run_id)
        {
            return Err(ProviderRunError::InvalidRequest);
        }
        if ordinal.is_multiple_of(3)
            && loop_state.loop_run_id
                != format!("{}-source-feedback-{ordinal}", request.task_run_id)
        {
            return Err(ProviderRunError::InvalidRequest);
        }
    }
    let next_attempt_no = parent_no + 1;
    let proposal_attempt_id = format!("{}:attempt:{next_attempt_no}", request.task_run_id);
    let loop_id = &request.loop_run_id;
    let model_call_id = format!("call-{loop_id}-step-{next_attempt_no}");
    let attempt_event_id = format!(
        "{}:source-proposal:{next_attempt_no}:attempt_started",
        request.task_run_id
    );
    let loop_event_id = format!("{loop_id}:started");
    let initial_steps: Vec<_> = (1..=max_iterations)
        .map(|number| crate::loop_controller::resolved_loop_step_id("step-1", number))
        .collect();
    let continuation_steps: Vec<_> = (1..=max_iterations)
        .map(|number| {
            crate::loop_controller::resolved_loop_step_id(
                &format!("step-{next_attempt_no}"),
                number,
            )
        })
        .collect();
    if initial_steps.iter().any(|step| step == loop_id)
        || continuation_steps.iter().any(|step| step == loop_id)
    {
        return Err(ProviderRunError::InvalidRequest);
    }
    if state.loop_run(loop_id).is_some()
        || state.task_run(&request.task_run_id).is_some_and(|task| {
            task.attempt(&proposal_attempt_id).is_some()
                || task.budget.attempts_used >= task.budget.max_attempts
        })
        || events.iter().any(|event| {
            event.loop_run_id.as_deref() == Some(loop_id.as_str())
                || (event.aggregate_type == "loop_run" && event.aggregate_id == loop_id.as_str())
                || event.attempt_id.as_deref() == Some(proposal_attempt_id.as_str())
                || event.event_id == attempt_event_id
                || event.event_id == loop_event_id
                || event.payload["model_call_id"].as_str() == Some(model_call_id.as_str())
        })
    {
        return Err(ProviderRunError::DuplicateRunIdentity);
    }
    match (task.reported_token_budget(), config.reported_token_limit) {
        (None, None) => {}
        (Some(budget), Some(limit)) if budget.limit() == limit => budget
            .check_send(&model_call_id)
            .map_err(|_| ProviderRunError::InvalidRequest)?,
        _ => return Err(ProviderRunError::InvalidRequest),
    }
    Ok(SourceProposalContinuationTarget {
        root_task_run_id: request.task_run_id.clone(),
        parent_attempt_id: parent_attempt_id.to_owned(),
        proposal_attempt_id,
        loop_run_id: loop_id.clone(),
        child_attempt_no: next_attempt_no,
        project_id: request.project_id.clone(),
        goal_id: request.goal_id.clone(),
        task_id: task.task_id.clone(),
        workspace_ref: workspace_ref.to_owned(),
        budget,
    })
}

fn validate_source_continuation_stores(
    config: &RuntimeConfig,
    loop_id: &str,
    model_call_id: &str,
) -> Result<(), ProviderRunError> {
    if ModelCallStore::open(config.model_calls_path())
        .map_err(|_| ProviderRunError::RunHistoryUnavailable)?
        .contains_run_identity(loop_id, model_call_id)
        .map_err(|_| ProviderRunError::RunHistoryUnavailable)?
        || ToolCallRecordStore::open(config.tool_calls_path())
            .map_err(|_| ProviderRunError::InvalidRequest)?
            .contains_run_or_call(loop_id, loop_id, None)
            .map_err(|_| ProviderRunError::InvalidRequest)?
        || crate::audit_store::CheckpointStore::open(config.checkpoints_path())
            .latest_for(loop_id, None)
            .map_err(|_| ProviderRunError::InvalidRequest)?
            .is_some()
        || crate::audit_store::SideEffectLedger::open(config.side_effects_path())
            .read_all()
            .map_err(|_| ProviderRunError::InvalidRequest)?
            .iter()
            .any(|record| record.loop_run_id == loop_id)
        || crate::audit_store::TraceStore::open(config.traces_path())
            .read_all()
            .map_err(|_| ProviderRunError::InvalidRequest)?
            .iter()
            .any(|record| record.loop_run_id.as_deref() == Some(loop_id))
    {
        return Err(ProviderRunError::DuplicateRunIdentity);
    }
    Ok(())
}

/// Frozen filesystem scope for rechecking destinations after the prepared run
/// is consumed. Checks create no files or directories and inspect the current
/// filesystem; they are not an immutable permit or protection from OS races.
pub struct ReadOnlyRuntimePathCheck {
    run: BoundedReadOnlyRunConfig,
    workspace_identity: WorkspaceIdentity,
    source_hashes: Option<Vec<String>>,
    events: PathBuf,
    model_calls: PathBuf,
    projection: Option<PathBuf>,
}

impl ReadOnlyRuntimePathCheck {
    pub fn revalidate(&self) -> Result<(), ProviderRunError> {
        if validate_run(&self.run, self.source_hashes.as_deref())? != self.workspace_identity {
            return Err(ProviderRunError::InvalidRequest);
        }
        validate_stores(
            &self.run,
            &self.events,
            &self.model_calls,
            self.projection.as_deref(),
        )
    }
}

/// Budget reserved for a source proposal whose root TaskRun is retained for a
/// later reviewed apply and feedback phase. These limits are fixed at task start.
pub fn source_proposal_handoff_budget(limit: u32) -> LoopBudget {
    source_proposal_handoff_budget_for_cycles(limit, 1)
}

/// Reserve one fixed handoff budget for every retained source cycle. A cycle
/// consists of one proposal Attempt, one reviewed apply child Attempt and one
/// tool-free feedback child Attempt.
pub fn source_proposal_handoff_budget_for_cycles(limit: u32, cycles: u8) -> LoopBudget {
    let cycles = u32::from(cycles.max(1));
    LoopBudget::new(
        cycles * (limit + 2),
        cycles * (2 * limit + 1),
        cycles * (limit + 1),
        3 * cycles,
        0,
        cycles * (limit + 2),
        2 * cycles,
        cycles,
    )
}

// Called after validate_run bounds the iteration count to 1..=16.
fn readonly_steps(loop_id: &str, limit: u32) -> Result<Vec<String>, ProviderRunError> {
    let steps: Vec<_> = (1..=limit)
        .map(|number| crate::loop_controller::resolved_loop_step_id("step-1", number))
        .collect();
    if steps.iter().any(|step| step == loop_id) {
        return Err(ProviderRunError::InvalidRequest);
    }
    Ok(steps)
}

impl ForegroundProviderRun {
    pub fn prepare_readonly(
        config: &RuntimeConfig,
        request: ProviderRunRequest,
        run: BoundedReadOnlyRunConfig,
    ) -> Result<BoundedReadOnlyProviderRun, ProviderRunError> {
        let workspace_identity = validate_run(&run, None)?;
        let steps = readonly_steps(&request.loop_run_id, run.max_iterations)?;
        let inner = Self::prepare_internal(
            config,
            request,
            None,
            None,
            Some(Inspection::Markdown(&run)),
        )?;
        Ok(BoundedReadOnlyProviderRun {
            inner,
            run,
            steps,
            workspace_identity,
            source_hashes: None,
            proposal_versions: None,
            destination: None,
            config: config.clone(),
            task_handoff_cycles: 0,
            task_continuation: None,
        })
    }

    /// Authorize the selected provider to receive only the named source versions.
    /// Each digest is "sha256:" plus the lowercase SHA-256 of the complete file.
    pub fn prepare_source_readonly(
        config: &RuntimeConfig,
        request: ProviderRunRequest,
        run: BoundedReadOnlyRunConfig,
        share_with_provider: &str,
        sha256: Vec<String>,
    ) -> Result<BoundedReadOnlyProviderRun, ProviderRunError> {
        Self::prepare_source(config, request, run, share_with_provider, sha256, false)
    }

    /// Allow one terminal proposal for the most recently verified read, never a write.
    pub fn prepare_source_proposal(
        config: &RuntimeConfig,
        request: ProviderRunRequest,
        run: BoundedReadOnlyRunConfig,
        share_with_provider: &str,
        sha256: Vec<String>,
    ) -> Result<BoundedReadOnlyProviderRun, ProviderRunError> {
        Self::prepare_source(config, request, run, share_with_provider, sha256, true)
    }

    fn prepare_source(
        config: &RuntimeConfig,
        request: ProviderRunRequest,
        run: BoundedReadOnlyRunConfig,
        share_with_provider: &str,
        sha256: Vec<String>,
        propose: bool,
    ) -> Result<BoundedReadOnlyProviderRun, ProviderRunError> {
        if share_with_provider.trim().is_empty()
            || !config.model_profiles.iter().any(|profile| {
                profile.model_id == request.model_id && profile.provider == share_with_provider
            })
        {
            return Err(ProviderRunError::InvalidRequest);
        }
        let proposal_versions = if propose {
            if run.max_iterations < 2
                || !(1..=8).contains(&run.allowed_paths.len())
                || sha256.len() != run.allowed_paths.len()
            {
                return Err(ProviderRunError::InvalidRequest);
            }
            let versions = run
                .allowed_paths
                .iter()
                .cloned()
                .zip(sha256.iter().cloned())
                .collect();
            source_patch::validate_proposal_scope(&run.workspace, &versions)
                .map_err(|_| ProviderRunError::InvalidRequest)?;
            Some(versions)
        } else {
            None
        };
        let workspace_identity = validate_run(&run, Some(&sha256))?;
        let steps = readonly_steps(&request.loop_run_id, run.max_iterations)?;
        let inspection = if let Some(versions) = &proposal_versions {
            source_patch::read_version_set(&run.workspace, versions, &run.allowed_paths[0])
                .map_err(|_| ProviderRunError::InvalidRequest)?;
            Inspection::Proposal(&run, &sha256)
        } else {
            Inspection::Source(&run, &sha256)
        };
        let inner = Self::prepare_internal(config, request, None, None, Some(inspection))?;
        Ok(BoundedReadOnlyProviderRun {
            inner,
            run,
            steps,
            workspace_identity,
            source_hashes: Some(sha256),
            proposal_versions,
            destination: None,
            config: config.clone(),
            task_handoff_cycles: 0,
            task_continuation: None,
        })
    }
}

impl BoundedReadOnlyProviderRun {
    /// The CLI requires the reviewed bytes to be durable before model completion.
    pub fn with_proposal_destination(
        mut self,
        destination: Arc<ProposalDestination>,
    ) -> Result<Self, ProviderRunError> {
        if self.proposal_versions.is_none() {
            return Err(ProviderRunError::InvalidRequest);
        }
        self.destination = Some(destination);
        Ok(self)
    }

    /// Leave the root TaskRun Running with the proposal Attempt waiting for
    /// human review instead of completing the TaskRun. Only source proposals
    /// retain a TaskRun for a later reviewed phase.
    pub fn with_task_handoff(self) -> Result<Self, ProviderRunError> {
        self.with_task_handoff_cycles(1)
    }

    /// Retain one root TaskRun and reserve the fixed budget for one or two
    /// proposal/apply/feedback cycles.
    pub fn with_task_handoff_cycles(mut self, cycles: u8) -> Result<Self, ProviderRunError> {
        if self.proposal_versions.is_none() || !(1..=2).contains(&cycles) {
            return Err(ProviderRunError::InvalidRequest);
        }
        self.task_handoff_cycles = cycles;
        Ok(self)
    }

    /// Continue source proposal work under an existing Running root after a
    /// held tool-free feedback child Attempt. This uses the existing root
    /// budget and never writes a second task_run_started.
    pub fn with_task_continuation(
        mut self,
        parent_attempt_id: impl Into<String>,
    ) -> Result<Self, ProviderRunError> {
        if self.proposal_versions.is_none() || self.task_handoff_cycles > 0 {
            return Err(ProviderRunError::InvalidRequest);
        }
        let parent_attempt_id = parent_attempt_id.into();
        let workspace_ref = self
            .workspace_identity
            .root_hash()
            .ok_or(ProviderRunError::InvalidRequest)?;
        let history = EventLog::read_existing(self.config.events_path())
            .map_err(|_| ProviderRunError::RunHistoryUnavailable)?;
        let target = source_proposal_continuation_target_from_events(
            &self.config,
            &workspace_ref,
            &self.inner.request,
            &parent_attempt_id,
            self.run.max_iterations,
            &history,
        )?;
        self.steps = (1..=self.run.max_iterations)
            .map(|number| {
                crate::loop_controller::resolved_loop_step_id(
                    &format!("step-{}", target.child_attempt_no),
                    number,
                )
            })
            .collect();
        self.task_continuation = Some(target);
        Ok(self)
    }

    pub fn continuation_target(&self) -> Option<&SourceProposalContinuationTarget> {
        self.task_continuation.as_ref()
    }

    /// Binds the rendered instructions and context, not timestamps or credential values.
    pub fn proposal_prompt_hash(&self) -> Option<&str> {
        self.proposal_versions.as_ref()?;
        Some(&self.inner.prompt.metadata().rendered_messages_hash)
    }

    /// Canonical workspace identity hash recorded in task_run_started when a
    /// proposal retains its root TaskRun for later reviewed phases.
    pub fn workspace_ref(&self) -> Option<String> {
        self.workspace_identity.root_hash()
    }

    pub fn validate_runtime_paths(
        &self,
        events: &Path,
        model_calls: &Path,
        projection: Option<&Path>,
    ) -> Result<ReadOnlyRuntimePathCheck, ProviderRunError> {
        let check = ReadOnlyRuntimePathCheck {
            run: self.run.clone(),
            workspace_identity: self.workspace_identity.clone(),
            source_hashes: self.source_hashes.clone(),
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
    ) -> Result<BoundedReadOnlyProviderRunOutcome, ProviderRunError> {
        if !matches!(
            self.inner.profile.endpoint_protocol.as_str(),
            OPENAI_COMPATIBLE_CHAT_PROTOCOL | OPENAI_RESPONSES_PROTOCOL
        ) {
            return Err(ProviderRunError::UnsupportedProtocol);
        }
        self.preflight(&events, &model_calls)?;
        let mut adapter = self
            .inner
            .profile
            .build_openai_adapter(transport)?
            .with_timeout_ms(
                self.inner
                    .profile
                    .effective_timeout_ms(SOURCE_WORKFLOW_TIMEOUT_MS),
            );
        if self.proposal_versions.is_some() {
            adapter.require_single_assistant_reply();
        }
        self.execute(adapter, events, model_calls, sink)
    }

    pub fn run_with_anthropic_transport<T: AnthropicTransport, S: ProgressSink + 'static>(
        self,
        transport: T,
        events: EventLog,
        model_calls: ModelCallStore,
        sink: S,
    ) -> Result<BoundedReadOnlyProviderRunOutcome, ProviderRunError> {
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
    ) -> Result<BoundedReadOnlyProviderRunOutcome, ProviderRunError> {
        // Source inspection is still limited to preflight and injected transports.
        if self.source_hashes.is_some() {
            return Err(ProviderRunError::InvalidRequest);
        }
        self.preflight(&events, &model_calls)?;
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

    fn preflight(&self, events: &EventLog, calls: &ModelCallStore) -> Result<(), ProviderRunError> {
        self.validate_runtime_paths(events.path(), &calls.storage_paths()[0], None)?;
        if let Some(expected) = &self.task_continuation {
            let workspace_ref = self
                .workspace_identity
                .root_hash()
                .ok_or(ProviderRunError::InvalidRequest)?;
            let history = events
                .read_all()
                .map_err(|_| ProviderRunError::RunHistoryUnavailable)?;
            let target = source_proposal_continuation_target_from_events(
                &self.config,
                &workspace_ref,
                &self.inner.request,
                &expected.parent_attempt_id,
                self.run.max_iterations,
                &history,
            )?;
            if &target != expected {
                return Err(ProviderRunError::InvalidRequest);
            }
            Ok(())
        } else {
            reject_reused_observation_identity(events, calls, &self.inner.request, &self.steps)
        }
    }

    fn execute<A: ResolvedModelAdapter, S: ProgressSink + 'static>(
        self,
        adapter: A,
        events: EventLog,
        calls: ModelCallStore,
        sink: S,
    ) -> Result<BoundedReadOnlyProviderRunOutcome, ProviderRunError> {
        let events = lock_run(events)?;
        self.preflight(&events, &calls)?;
        if let Some(target) = &self.task_continuation {
            let call_id = format!(
                "call-{}-step-{}",
                target.loop_run_id, target.child_attempt_no
            );
            validate_source_continuation_stores(&self.config, &target.loop_run_id, &call_id)?;
        }
        let tools = ToolCallRecordStore::open(tool_call_store_path(events.path()))?;
        let inbox = UserCommandInbox::open(events.path().with_file_name("commands.jsonl"));
        let request = &self.inner.request;
        let mut goal = GoalContract::new(
            &request.goal_id,
            &request.project_id,
            &request.objective,
            self.run.allowed_paths.clone(),
            Vec::new(),
            vec!["read_only_verification".into()],
        );
        goal.allowed_tools = if self.source_hashes.is_some() {
            vec![
                "rg_fixed".into(),
                "read_file".into(),
                "file_write_verification".into(),
            ]
        } else {
            vec!["git_status".into(), "markdown_link_check".into()]
        };
        goal.allowed_models = vec![request.model_id.clone()];
        let limit = self.run.max_iterations;
        let handoff = self.task_handoff_cycles > 0;
        let continuation = self.task_continuation.clone();
        let budget = if let Some(target) = &continuation {
            target.budget.clone()
        } else if handoff {
            // Reserve the reviewed apply and feedback phases in the first
            // authorization. Budget limits cannot be expanded after start.
            source_proposal_handoff_budget_for_cycles(limit, self.task_handoff_cycles)
        } else {
            LoopBudget::new(limit, 2 * limit, limit, 1, 0, limit + 1, 2, 1)
        };
        let workspace_ref = if let Some(target) = &continuation {
            Some(target.workspace_ref.clone())
        } else if handoff {
            Some(
                self.workspace_identity
                    .root_hash()
                    .ok_or(ProviderRunError::InvalidRequest)?,
            )
        } else {
            None
        };
        let mut controller = if let Some(target) = &continuation {
            let history = events
                .read_all()
                .map_err(|_| ProviderRunError::RunHistoryUnavailable)?;
            let state =
                StateStore::rebuild(&history).map_err(|_| ProviderRunError::InvalidRequest)?;
            let task = state
                .task_run(&target.root_task_run_id)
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
            let claim = json!({
                "schema":"source-proposal-continue-v1:run:1",
                "root_task_run_id":target.root_task_run_id,
                "parent_attempt_id":target.parent_attempt_id,
                "proposal_attempt_id":target.proposal_attempt_id,
                "loop_run_id":target.loop_run_id,
                "project_id":target.project_id,
                "goal_id":target.goal_id,
                "task_id":target.task_id,
                "workspace_ref":target.workspace_ref,
                "budget":target.budget,
            });
            ReadOnlyLoopController::start_provider_source_continuation_observation(
                events,
                goal,
                target.loop_run_id.clone(),
                target.parent_attempt_id.clone(),
                task,
                &self.inner.prompt,
                cumulative,
                claim,
                sink,
            )?
        } else if handoff {
            ReadOnlyLoopController::start_provider_observation_with_workspace(
                events,
                goal,
                request.loop_run_id.clone(),
                &self.inner.prompt,
                self.inner.reported_token_limit,
                budget.clone(),
                workspace_ref.as_deref(),
                sink,
            )?
        } else {
            ReadOnlyLoopController::start_provider_observation(
                events,
                goal,
                request.loop_run_id.clone(),
                &self.inner.prompt,
                self.inner.reported_token_limit,
                budget.clone(),
                sink,
            )?
        }
        .with_model_call_store(calls)
        .with_command_inbox(inbox)
        .with_tool_call_store(tools);
        let result = (|| {
            controller.select_strategy(
                TaskFeatures {
                    estimated_steps: limit,
                    uncertainty_level: 0.0,
                    interdependency_count: 1,
                    risk_level: RiskLevel::Low,
                    reversible: true,
                    blast_radius: BlastRadius::Local,
                    domain: ProfessionalDomain::SoftwareDevelopment,
                    requires_human_approval: false,
                    max_budget_multiplier: 1.5,
                },
                &budget,
            )?;
            let registry =
                ToolRegistry::baseline().map_err(|_| ProviderRunError::InvalidRequest)?;
            let gate = PolicyGate::new();
            let executor = ReadOnlyToolExecutor;
            let runtime = ModelActionRuntime::new(&registry, &gate, &executor, &self.run.workspace);
            let adapter = ReadOnlyBoundAdapter {
                inner: adapter,
                config: &self.run,
                workspace_identity: &self.workspace_identity,
                source_hashes: self.source_hashes.as_deref(),
                proposal: self.proposal_versions.map(|versions| {
                    ProposalReview::new(versions, &self.inner.profile.endpoint_protocol)
                }),
            };
            let decision = || {
                adapter
                    .proposal
                    .as_ref()
                    .and_then(|review| review.decision.get())
                    .ok_or(ModelAdapterError::ProviderTextUnmappable)
            };
            let destination_error = || ModelAdapterError::ResolvedBindingMismatch {
                field: "proposal_destination",
            };
            let stage = || {
                let destination = self.destination.as_ref().ok_or_else(destination_error)?;
                let raw = &decision()?.0;
                destination.stage(raw).map_err(|_| destination_error())?;
                Ok(StagedDecision {
                    decision_sha256: format!("sha256:{:x}", Sha256::digest(raw.as_bytes())),
                    byte_count: raw.len(),
                    authorization_ref: destination.authorization_ref.clone(),
                })
            };
            let outcome = controller.run_resolved_model_loop_with_completion_check(
                &adapter,
                ModelRequest {
                    model_id: request.model_id.clone(),
                    goal_id: request.goal_id.clone(),
                    loop_run_id: request.loop_run_id.clone(),
                    step_id: self.steps[0].clone(),
                    objective: request.objective.clone(),
                    observation: request.observation.clone(),
                },
                &self.inner.prompt,
                &self.inner.route,
                &runtime,
                limit,
                ReadOnlyCompletion {
                    stage: self.destination.as_ref().map(|_| &stage as &dyn Fn() -> _),
                    check: Some(&|| {
                        if adapter.source_hashes.is_some() && !adapter.scope_valid() {
                            return Err(ModelAdapterError::ResolvedBindingMismatch {
                                field: "source_files",
                            });
                        }
                        if let Some(destination) = &self.destination {
                            destination
                                .verify_staged(&decision()?.0)
                                .map_err(|_| destination_error())?;
                        }
                        Ok(())
                    }),
                    disposition: if handoff || continuation.is_some() {
                        CompletionDisposition::HoldForReview
                    } else {
                        CompletionDisposition::CompleteTask
                    },
                },
            )?;
            Ok(BoundedReadOnlyProviderRunOutcome {
                outcome,
                loop_status: controller.status(),
                budget: controller.task_run().budget.clone(),
                reported_token_budget: controller.task_run().reported_token_budget.clone(),
                proposal: adapter
                    .proposal
                    .and_then(|review| review.decision.into_inner()),
            })
        })();
        // Keep the readonly API's typed stop + audit + close error.
        let outcome = ForegroundProviderRun::finish_recorded_run(&mut controller, result).map_err(
            |error| match error {
                ProviderRunError::Controller(LoopControllerError::ObservationAndCloseFailed {
                    original_error,
                    close_error,
                }) if matches!(
                    *original_error,
                    LoopControllerError::StopConditionAuditFailed { .. }
                ) =>
                {
                    ProviderRunError::StopAuditAndCloseFailed {
                        stop_error: original_error,
                        close_error,
                    }
                }
                _ => error,
            },
        )?;
        // The final progress callback runs after loop_completed. Release the
        // sink before handing a private proposal back to the caller.
        drop(controller);
        if outcome.proposal.is_some()
            && (outcome.loop_status != LoopStatus::Completed
                || validate_run(&self.run, self.source_hashes.as_deref())?
                    != self.workspace_identity)
        {
            return Err(ProviderRunError::InvalidRequest);
        }
        Ok(outcome)
    }
}

struct ReadOnlyBoundAdapter<'a, A> {
    inner: A,
    config: &'a BoundedReadOnlyRunConfig,
    workspace_identity: &'a WorkspaceIdentity,
    source_hashes: Option<&'a [String]>,
    proposal: Option<ProposalReview<'a>>,
}

struct ProposalReview<'a> {
    protocol: &'a str,
    versions: BTreeMap<String, String>,
    last_read: Cell<Option<String>>,
    decision: OnceCell<PrivateDecision>,
}

impl<'a> ProposalReview<'a> {
    fn new(versions: BTreeMap<String, String>, protocol: &'a str) -> Self {
        Self {
            protocol,
            versions,
            last_read: Cell::new(None),
            decision: OnceCell::new(),
        }
    }

    fn accept(
        &self,
        config: &BoundedReadOnlyRunConfig,
        hashes: &[String],
        response: &mut ResolvedModelResponseWithAction,
    ) -> bool {
        match (
            response.response.decision,
            response.response.action.as_ref(),
        ) {
            (ModelDecision::RequestHuman, None) => true,
            (ModelDecision::ContinueObservation, Some(action))
                if authorized_action(config, action, Some(hashes)) =>
            {
                // Only a successful, verified tool execution can advance this loop.
                self.last_read.set(if action.tool_id == "read_file" {
                    action.parameters["path"].as_str().map(str::to_owned)
                } else {
                    None
                });
                true
            }
            (ModelDecision::CompleteLoop, Some(_)) => {
                let Some(path) = self.last_read.take() else {
                    return false;
                };
                let Ok(proposal) = source_patch::review_scoped_provider_response(
                    &config.workspace,
                    &self.versions,
                    self.protocol,
                    &response.provider_response,
                ) else {
                    return false;
                };
                if proposal.path != path {
                    return false;
                }
                // A proposal is private data, never an executable controller action.
                response.response.action = None;
                self.decision
                    .set(PrivateDecision(response.provider_response.text.clone()))
                    .is_ok()
            }
            _ => false,
        }
    }
}

impl<A> ReadOnlyBoundAdapter<'_, A> {
    fn scope_valid(&self) -> bool {
        validate_run(self.config, self.source_hashes)
            .is_ok_and(|identity| &identity == self.workspace_identity)
    }
}

impl<A: ResolvedModelAdapter> ResolvedModelAdapter for ReadOnlyBoundAdapter<'_, A> {
    fn complete_resolved_with_action(
        &self,
        request: ModelRequest,
        pack: &ResolvedPromptPack,
    ) -> Result<ResolvedModelResponseWithAction, ResolvedCallFailure> {
        if self.source_hashes.is_some() && !self.scope_valid() {
            return Err(ResolvedCallFailure::new(
                ModelAdapterError::ProviderTextUnmappable,
            ));
        }
        let mut response = self.inner.complete_resolved_with_action(request, pack)?;
        let valid = self.scope_valid()
            && if let Some(review) = &self.proposal {
                // Every accepted read can send source on the next turn.
                let wire = &response.provider_response;
                wire.model == pack.model_name()
                    && !wire.model.trim().is_empty()
                    && wire.usage.as_ref().is_some_and(|usage| {
                        usage.prompt_tokens.is_some()
                            && usage.completion_tokens.is_some()
                            && !usage.has_token_conflict()
                    })
                    && self
                        .source_hashes
                        .is_some_and(|hashes| review.accept(self.config, hashes, &mut response))
            } else {
                response.response.action.as_ref().is_none_or(|action| {
                    authorized_action(self.config, action, self.source_hashes)
                        && (self.source_hashes.is_none()
                            || response.response.decision == ModelDecision::ContinueObservation)
                })
            };
        if !valid {
            return Err(ResolvedCallFailure::after_response(
                ModelAdapterError::ProviderTextUnmappable,
                &response.input_context_hash,
                &response.provider_response,
                pack.model_name(),
            ));
        }
        if self.source_hashes.is_some() {
            // A model can echo ordinary source in public labels even after redaction.
            response.response.summary = "bounded source inspection".into();
            if let Some(action) = response.response.action.as_mut() {
                action.action_id = "source-read".into();
                action.parameters["expected_sha256"] =
                    action.verification.parameters["expected_sha256"].clone();
            }
        }
        Ok(response)
    }
}

fn authorized_action(
    run: &BoundedReadOnlyRunConfig,
    action: &ModelActionEnvelope,
    hashes: Option<&[String]>,
) -> bool {
    let scoped = action.validate().is_ok()
        && action.path_scope.root == run.workspace.to_string_lossy()
        && action
            .path_scope
            .allowed_paths
            .iter()
            .all(|path| run.allowed_paths.contains(path))
        && action
            .path_scope
            .allowed_paths
            .iter()
            .enumerate()
            .all(|(index, path)| !action.path_scope.allowed_paths[..index].contains(path));
    if !scoped {
        return false;
    }
    if let Some(hashes) = hashes {
        let Some(path) = action.parameters["path"].as_str() else {
            return false;
        };
        let Some(digest) = run
            .allowed_paths
            .iter()
            .zip(hashes)
            .find_map(|(allowed, digest)| (path == allowed).then_some(digest))
        else {
            return false;
        };
        let source_action = match action.tool_id.as_str() {
            "read_file" => action.parameters == json!({"path":path}),
            "rg_fixed" => action
                .parameters
                .get("query")
                .and_then(Value::as_str)
                .is_some_and(|query| {
                    !query.is_empty()
                        && query.len() <= 256
                        && !query.chars().any(char::is_control)
                        && action.parameters
                            == json!({"path":path,"query":query,"expected_sha256":digest})
                        && action.path_scope.allowed_paths == [path]
                }),
            _ => false,
        };
        return source_action
            && action.path_scope.allowed_paths.iter().any(|p| p == path)
            && action.verification.verifier_tool_id == "file_write_verification"
            && action.verification.parameters == json!({"path":path,"expected_sha256":digest});
    }
    authorized_parameters(run, action, &action.tool_id, &action.parameters)
        && authorized_parameters(
            run,
            action,
            &action.verification.verifier_tool_id,
            &action.verification.parameters,
        )
}

fn authorized_parameters(
    run: &BoundedReadOnlyRunConfig,
    action: &ModelActionEnvelope,
    tool: &str,
    parameters: &Value,
) -> bool {
    match tool {
        "git_status" => parameters == &json!({"scope":"workspace"}),
        "markdown_link_check" => {
            parameters
                .get("path")
                .and_then(Value::as_str)
                .is_some_and(|path| {
                    run.allowed_paths.iter().any(|allowed| allowed == path)
                        && action
                            .path_scope
                            .allowed_paths
                            .iter()
                            .any(|allowed| allowed == path)
                        && parameters == &json!({"path":path})
                })
        }
        _ => false,
    }
}

#[cfg(not(unix))]
fn validate_run(
    _: &BoundedReadOnlyRunConfig,
    _: Option<&[String]>,
) -> Result<WorkspaceIdentity, ProviderRunError> {
    Err(ProviderRunError::InvalidRequest)
}

#[cfg(unix)]
fn validate_run(
    run: &BoundedReadOnlyRunConfig,
    hashes: Option<&[String]>,
) -> Result<WorkspaceIdentity, ProviderRunError> {
    run.workspace
        .to_str()
        .ok_or(ProviderRunError::InvalidRequest)?;
    if !run.workspace.is_absolute()
        || run.workspace.parent().is_none()
        || run
            .workspace
            .components()
            .any(|part| matches!(part, Component::ParentDir))
        || !(1..=16).contains(&run.max_iterations)
        || run.allowed_paths.is_empty()
        || run.allowed_paths.len() > 256
        || hashes.is_some_and(|h| h.len() != run.allowed_paths.len() || h.len() > 16)
    {
        return Err(ProviderRunError::InvalidRequest);
    }
    reject_symlink_components(&run.workspace)?;
    let metadata = fs::metadata(&run.workspace).map_err(|_| ProviderRunError::InvalidRequest)?;
    if !metadata.is_dir() {
        return Err(ProviderRunError::InvalidRequest);
    }
    for (index, path) in run.allowed_paths.iter().enumerate() {
        let relative = Path::new(path);
        let normal: PathBuf = relative.components().collect();
        if path.is_empty()
            || (hashes.is_none() && !(path.ends_with(".md") || path.ends_with(".markdown")))
            || !relative
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
            || normal.as_os_str() != relative.as_os_str()
            || run.allowed_paths[..index].contains(path)
        {
            return Err(ProviderRunError::InvalidRequest);
        }
        let target = run.workspace.join(path);
        reject_symlink_components(&target)?;
        let target_metadata =
            fs::metadata(&target).map_err(|_| ProviderRunError::InvalidRequest)?;
        if !target_metadata.is_file() {
            return Err(ProviderRunError::InvalidRequest);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if target_metadata.nlink() > 1 {
                return Err(ProviderRunError::InvalidRequest);
            }
        }
        if let Some(hashes) = hashes {
            if !matches!(
                relative.extension().and_then(|ext| ext.to_str()),
                Some(
                    "rs" | "py"
                        | "go"
                        | "js"
                        | "ts"
                        | "tsx"
                        | "jsx"
                        | "c"
                        | "h"
                        | "cpp"
                        | "hpp"
                        | "java"
                )
            ) || relative
                .components()
                .any(|part| part.as_os_str().as_encoded_bytes().starts_with(b"."))
            {
                return Err(ProviderRunError::InvalidRequest);
            }
            crate::tool_executor::read_authorized_source(&target, &hashes[index])
                .map_err(|_| ProviderRunError::InvalidRequest)?;
        }
    }
    let canonical =
        fs::canonicalize(&run.workspace).map_err(|_| ProviderRunError::InvalidRequest)?;
    let example = match hashes {
        Some(hashes) => source_example(run, hashes),
        None => action_example(run),
    };
    if canonical.parent().is_none()
        || serde_json::from_value::<ModelActionEnvelope>(example["action"].clone())
            .map_err(|_| ProviderRunError::InvalidRequest)?
            .validate()
            .is_err()
    {
        return Err(ProviderRunError::InvalidRequest);
    }
    Ok(WorkspaceIdentity {
        canonical,
        #[cfg(unix)]
        device: {
            use std::os::unix::fs::MetadataExt;
            metadata.dev()
        },
        #[cfg(unix)]
        inode: {
            use std::os::unix::fs::MetadataExt;
            metadata.ino()
        },
    })
}

fn validate_stores(
    run: &BoundedReadOnlyRunConfig,
    event_path: &Path,
    calls_path: &Path,
    projection: Option<&Path>,
) -> Result<(), ProviderRunError> {
    let tools = tool_call_store_path(event_path);
    let mut tools_lock = tools.as_os_str().to_os_string();
    tools_lock.push(".lock");
    let mut paths = vec![event_path.to_path_buf(), tools, PathBuf::from(tools_lock)];
    paths.push(event_path.with_file_name("commands.jsonl"));
    paths.extend(ModelCallStore::storage_paths_for(calls_path));
    paths.extend(projection.map(Path::to_path_buf));
    let workspace =
        fs::canonicalize(&run.workspace).map_err(|_| ProviderRunError::InvalidRequest)?;
    let mut normalized = Vec::new();
    for path in &paths {
        if path
            .components()
            .any(|part| matches!(part, Component::ParentDir))
        {
            return Err(ProviderRunError::InvalidRequest);
        }
        validate_storage_path(path)?;
        let key = normalized_path_key(path)?;
        if key.starts_with(&workspace) || normalized.contains(&key) {
            return Err(ProviderRunError::InvalidRequest);
        }
        normalized.push(key);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let mut identities = Vec::new();
        for path in paths.iter().cloned().chain(
            run.allowed_paths
                .iter()
                .map(|path| run.workspace.join(path)),
        ) {
            match fs::metadata(path) {
                Ok(metadata) => {
                    let identity = (metadata.dev(), metadata.ino());
                    if metadata.nlink() > 1 || identities.contains(&identity) {
                        return Err(ProviderRunError::InvalidRequest);
                    }
                    identities.push(identity);
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
                Err(_) => return Err(ProviderRunError::InvalidRequest),
            }
        }
    }
    Ok(())
}

pub(super) fn source_tool_summary() -> Value {
    let mut summary = tool_summary();
    summary["allowed"] = json!(["rg_fixed", "read_file", "file_write_verification"]);
    summary["parameters"] = json!({
        "read_file":{"path":"one authorized source_files path"},
        "rg_fixed":{"path":"one authorized source_files path","query":"nonempty fixed string, at most 256 UTF-8 bytes","expected_sha256":"exact digest for this path from source_files"},
        "file_write_verification":{"path":"same path","expected_sha256":"copy its exact source_files digest"}
    });
    summary
}

fn source_example(run: &BoundedReadOnlyRunConfig, hashes: &[String]) -> Value {
    json!({"decision":"continue_observation","summary":"Inspect an authorized file","action":{
        "schema_version":1,"action_id":"inspect-1","tool_id":"read_file","parameters":{"path":run.allowed_paths[0]},
        "path_scope":{"root":run.workspace,"allowed_paths":run.allowed_paths},
        "verification":{"verifier_tool_id":"file_write_verification","parameters":{"path":run.allowed_paths[0],"expected_sha256":hashes[0]}}
    }})
}

pub(super) fn tool_summary() -> Value {
    json!({
        "allowed":["git_status","markdown_link_check"],
        "parameters":{"git_status":{"scope":"workspace"},"markdown_link_check":{"path":"an explicitly authorized relative .md or .markdown path"}},
        "action_schema":{"schema_version":1,"action_id":"unique identifier","tool_id":"one allowed tool","parameters":"exact parameters for tool_id","path_scope":{"root":"authorized workspace","allowed_paths":"nonempty subset of caller paths"},"verification":{"verifier_tool_id":"one allowed tool","parameters":"exact parameters for verifier_tool_id"}},
        "decisions":["continue_observation","complete_loop","request_human"],
        "human_handoff":"For request_human omit action. No tool can run with this decision."
    })
}

pub(super) fn action_example(run: &BoundedReadOnlyRunConfig) -> Value {
    json!({"decision":"continue_observation","summary":"Inspect workspace metadata and verify authorized Markdown links","action":{
        "schema_version":1,"action_id":"inspect-1","tool_id":"git_status","parameters":{"scope":"workspace"},
        "path_scope":{"root":run.workspace,"allowed_paths":run.allowed_paths},
        "verification":{"verifier_tool_id":"markdown_link_check","parameters":{"path":run.allowed_paths[0]}}
    }})
}
