use crate::adaptive_routing::{
    AdaptationAction, AdaptationContext, EffectLevel, QualityAssessment, QualityObservation,
    QualitySignal, QualityStatus,
};
use crate::approval_contract::{ApprovalError, ApprovalRequest, ApprovalStatus, ApprovalStore};
use crate::audit_store::{
    AuditStoreError, CheckpointMetadata, CheckpointStore, SideEffectAuditStatus, SideEffectLedger,
    SideEffectRecord, TraceRecord, TraceStore, WORKSPACE_WRITE_UNCERTAIN,
};
use crate::budget_calculator::BudgetCalculator;
use crate::domain::{
    AttemptLineageError, AttemptReason, AttemptStatus, BudgetKind, EventEnvelope,
    EventEnvelopeError, FailureCategory, GoalContract, GoalRevision, LoopBudget, LoopRun,
    LoopStatus, LoopStep, NoProgressTracker, PlanExecutionError, PlanExecutionStage,
    PlanExecutionState, PlanRevision, PlanRevisionBinding, RiskLevel, TaskRun, TaskRunStatus,
};
use crate::event_log::{EventLog, EventLogError};
use crate::memory::{
    MemoryCandidate, MemoryError, MemoryPromotionDecision, MemoryQuery, MemoryScope,
};
use crate::memory_store::{MemoryStore, MemoryStoreError};
use crate::model_adapter::{
    DecisionOutputRejection, ModelAdapter, ModelAdapterError, ModelAdapterRegistry, ModelDecision,
    ModelRequest, ModelResponseWithAction,
};
use crate::model_call_store::{ModelCallStore, ModelCallStoreError};
use crate::model_contracts::{
    ModelActionEnvelope, ModelCallFailureRecord, ModelCallRecord, ModelContractError,
    RouteDecision, VerificationContract,
};
use crate::model_router::{
    next_fallback_model, plan_adaptation, ModelRouter, ModelRouterError,
    RiskLevel as RouteRiskLevel, RouteRequest,
};
use crate::policy_gate::{PolicyDecision, PolicyGate, PolicyGateError, PolicyRequest};
use crate::provider_adapter::ProviderErrorClass;
use crate::provider_model_adapter::{ResolvedCallFailure, ResolvedModelAdapter};
use crate::redaction::{RedactionError, Redactor, FAIL_CLOSED_MARKER};
use crate::reported_token_budget::{ReportedTokenBudget, ReportedTokenBudgetError};
use crate::resolved_prompt::{PromptResolutionError, ResolvedPromptPack};
use crate::strategy_selector::{StrategyDecision, StrategySelectionError, StrategySelector};
use crate::stream_reporter::{
    ProgressDetails, ProgressEvent, ProgressSink, ProgressStatus, ProgressSubject,
};
use crate::task_features::TaskFeatures;
use crate::tool_call_store::{ToolCallRecordStore, ToolCallStoreError};
use crate::tool_executor::{
    ReadOnlyToolExecutor, StructuredToolAction, ToolCallInput, ToolCallOutput, ToolExecutionError,
    VerificationBinding, WorkspaceToolExecutor,
};
use crate::tool_registry::{
    ToolRegistry, PROJECT_MEMORY_PROMOTION_TOOL, PROJECT_WIKI_RETRIEVAL_TOOL,
};
use crate::user_command_inbox::{
    CommandDrainResult, CommandDrainStopReason, CommandKind, CommandPollResult, CommandPoller,
    CommandStatus, NonBlockingCommandReader, RuntimeTick, RuntimeTickError, UserCommand,
    UserCommandInbox, UserCommandInboxError,
};
use crate::wiki::{
    query_project_wiki_with_scope, WikiError, WikiHit, WikiReadHost, WikiRetrievalBinding,
};
use crate::workspace_read::{
    read_regular_bounded, workspace_content_hash, MAX_WORKSPACE_VERIFICATION_BYTES,
};
use crate::workspace_snapshot::{validate_content_hash, WorkspaceSnapshotStore};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use thiserror::Error;

pub mod empty_sum;
mod interrupt;
mod memory_effect;
mod observation;
mod project_memory;
pub mod source_patch;
mod working_memory;
pub use memory_effect::{
    MemoryEffectAttributionScope, MemoryEffectClassification, MemoryMetricDirection,
    MemoryMetricUnit, MemoryMetricWindow, ProjectMemoryEffectEvaluation, ProjectMemoryMetricSpec,
};
pub use project_memory::{MemoryConsumerKind, ProjectMemoryAdoption, ProjectMemoryHit};
pub use working_memory::{WorkingMemory, WorkingPlan, WorkingStep};

/// A fallback indication grants no permission to read memory.
pub enum WikiFirstResult<'a> {
    Wiki(WikiHit<'a>),
    MemoryFallbackNeeded,
}

const MAX_MODEL_TOOL_CONTEXT_BYTES: usize = 64 * 1024;

// Only resolved calls have a matching call ledger row. Host evaluations must
// not repeat usage or expose provider response text.
#[derive(serde::Serialize)]
struct CallMeasurements<'a> {
    model_call_id: &'a str,
    latency_ms: Option<u64>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    reported_total_tokens: Option<u64>,
    reasoning_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
    cache_write_tokens: Option<u64>,
    output_truncated: Option<bool>,
    no_progress_steps: Option<u32>,
    same_action_repetitions: Option<u32>,
}

#[derive(Clone, Copy, serde::Serialize)]
struct OrdinaryMeasurements {
    latency_ms: Option<u64>,
    output_truncated: Option<bool>,
    no_progress_steps: Option<u32>,
    same_action_repetitions: Option<u32>,
}

#[derive(Debug, Error)]
pub enum LoopControllerError {
    #[error("interrupt waiting for human review: side_effect_uncertain")]
    InterruptWaitingHuman,
    #[error("interrupt audit incomplete; human review required")]
    InterruptAuditIncomplete,
    #[error("reported token budget rejected: {0}")]
    ReportedTokenBudget(#[from] ReportedTokenBudgetError),
    #[error("loop event log failed: {0}")]
    EventLog(#[from] EventLogError),
    #[error("loop event rejected: {0}")]
    EventEnvelope(#[from] EventEnvelopeError),
    #[error("memory store failed: {0}")]
    MemoryStore(#[from] MemoryStoreError),
    #[error("memory query scope does not match current loop")]
    MemoryQueryScopeMismatch,
    #[error("current working memory history is unavailable or inconsistent")]
    WorkingMemoryUnavailable,
    #[error("project memory evidence is unavailable or inconsistent")]
    ProjectMemoryUnavailable,
    #[error("project memory consumer kind is not supported")]
    ProjectMemoryConsumerUnsupported,
    #[error("project memory effect evidence is unavailable or inconsistent")]
    ProjectMemoryEffectUnavailable,
    #[error("project memory effect metric spec is unsupported or conflicts with a frozen version")]
    ProjectMemoryEffectSpecUnsupported,
    #[error("project memory paired effect comparison is not supported")]
    ProjectMemoryEffectComparisonUnsupported,
    #[error("project wiki query scope does not match current loop")]
    ProjectWikiScopeMismatch,
    #[error("project wiki query is invalid or unavailable")]
    ProjectWikiInvalid,
    #[error("project wiki audit write uncertain")]
    ProjectWikiAuditUncertain,
    #[error("memory candidate scope does not match current loop")]
    MemoryCandidateScopeMismatch,
    #[error("memory candidate is invalid: {field}: {reason}")]
    MemoryCandidateInvalid { field: String, reason: String },
    #[error("memory promotion decision is invalid: {field}: {reason}")]
    MemoryPromotionInvalid { field: String, reason: String },
    #[error("loop budget exhausted: {0:?}")]
    BudgetExhausted(BudgetKind),
    #[error(
        "loop stop audit failed: stop={}; audit={}",
        .original_error.stop_audit_summary(),
        .audit_error.stop_audit_summary()
    )]
    StopConditionAuditFailed {
        original_error: Box<LoopControllerError>,
        #[source]
        audit_error: Box<LoopControllerError>,
    },
    #[error("model quality audit failed: original={}; audit={}", .original_error.stop_audit_summary(), .audit_error.stop_audit_summary())]
    QualityAuditFailed {
        original_error: Box<LoopControllerError>,
        #[source]
        audit_error: Box<LoopControllerError>,
    },
    #[error("task run lineage failed: {0}")]
    TaskRun(#[from] AttemptLineageError),
    #[error("readonly run requires nonempty identities and distinct loop and step IDs")]
    InvalidObservationIdentity,
    #[error("loop or task run identity already exists")]
    RunIdentityConflict,
    #[error("observation failed: {}; close={}", .original_error.stop_audit_summary(), .close_error.stop_audit_summary())]
    ObservationAndCloseFailed {
        original_error: Box<LoopControllerError>,
        #[source]
        close_error: Box<LoopControllerError>,
    },
    #[error("loop is already terminal")]
    Terminal,
    #[error("loop is paused")]
    Paused,
    #[error("plan execution has not been started")]
    PlanExecutionNotStarted,
    #[error("plan execution has already been started")]
    PlanExecutionAlreadyStarted,
    #[error("cannot complete loop while plan is {0:?}")]
    PlanNotCompleted(PlanExecutionStage),
    #[error("plan completion requires successful verification")]
    PlanVerificationRequired,
    #[error("plan execution failed: {0}")]
    PlanExecution(#[from] PlanExecutionError),
    #[error("model adapter failed: {0}")]
    ModelAdapter(#[from] ModelAdapterError),
    #[error("Markdown action rejected; audit_seq={audit_seq}")]
    MarkdownActionRejected {
        audit_seq: u64,
        #[source]
        cause: ModelAdapterError,
    },
    #[error("model upgrade blocked by security boundary; audit_seq={audit_seq}")]
    UpgradeSecurityBlocked {
        audit_seq: u64,
        #[source]
        cause: ModelAdapterError,
    },
    #[error("model routing failed: {0}")]
    ModelRouter(#[from] ModelRouterError),
    #[error("no adapter registered for routed model: {0}")]
    ModelAdapterNotFound(String),
    #[error("routed observation deadline exhausted before candidate dispatch")]
    RouteDeadlineExceeded,
    #[error("model route requires human approval{}", audit_suffix(*.audit_seq))]
    ModelApprovalRequired {
        route_decision_id: String,
        audit_seq: Option<u64>,
    },
    #[error("route decision serialization failed: {0}")]
    RouteDecisionSerialization(String),
    #[error("model audit contract rejected: {0}")]
    ModelContract(#[from] ModelContractError),
    #[error("model call store failed: {0}")]
    ModelCallStore(#[from] ModelCallStoreError),
    #[error("tool call store failed: {0}")]
    ToolCallStore(#[from] ToolCallStoreError),
    #[error("resolved model call requires a model call store")]
    ModelCallStoreRequired,
    #[error("strategy selection failed: {0}")]
    StrategySelection(#[from] StrategySelectionError),
    #[error("execution strategy requires human approval: {strategy_event_id}")]
    StrategyApprovalRequired { strategy_event_id: String },
    #[error("strategy revision number overflow")]
    StrategyRevisionOverflow,
    #[error("tool call denied by policy: {decision:?}{}", audit_suffix(*.audit_seq))]
    PolicyDenied {
        decision: PolicyDecision,
        reason: String,
        audit_seq: Option<u64>,
    },
    #[error("policy gate failed: {0}")]
    PolicyGate(#[from] PolicyGateError),
    #[error("approval required: {request_id}")]
    ApprovalRequired { request_id: String },
    #[error("approval contract failed: {0}")]
    ApprovalContract(#[from] ApprovalError),
    #[error("tool execution failed: {0}")]
    ToolExecution(#[from] ToolExecutionError),
    #[error("read-only action verification did not pass")]
    ReadOnlyVerificationFailed,
    #[error("workspace tool execution failed: {0}")]
    WorkspaceToolExecution(String),
    #[error("Markdown draft rejected: {missing} missing local links (event {sequence})")]
    MarkdownDraftRejected { missing: usize, sequence: u64 },
    #[error("workspace snapshot failed: {0}")]
    WorkspaceSnapshot(String),
    #[error("workspace snapshot audit is uncertain: {status}")]
    WorkspaceSnapshotAuditUncertain { status: SideEffectAuditStatus },
    #[error("audit store failed: {0}")]
    AuditStore(#[from] AuditStoreError),
    #[error("user command inbox failed: {0}")]
    UserCommandInbox(#[from] UserCommandInboxError),
    #[error("user command inbox is not configured")]
    CommandInboxRequired,
    #[error("progress reporting failed: {0}")]
    ProgressReport(String),
    #[error(
        "initial progress reporting failed; close={}",
        .close_error.stop_audit_summary()
    )]
    InitialProgressAndCloseFailed {
        original_error: Box<LoopControllerError>,
        #[source]
        close_error: Box<LoopControllerError>,
    },
    #[error("model call failed and failure progress reporting failed")]
    ModelCallAndProgressFailed {
        original_error: Box<ModelAdapterError>,
        progress_error: Box<LoopControllerError>,
    },
    #[error("model tool context redaction failed: {0}")]
    ModelToolContextRedaction(#[from] RedactionError),
    #[error("model tool context exceeds configured limit of {limit} bytes")]
    ModelToolContextTooLarge { limit: usize },
    #[error("model tool context identifier is invalid: {field}")]
    ModelToolContextIdentifierInvalid { field: &'static str },
    #[error("resolved prompt derivation failed: {0}")]
    PromptResolution(#[from] PromptResolutionError),
}

fn audit_suffix(sequence: Option<u64>) -> String {
    sequence.map_or_else(String::new, |seq| format!("; audit_seq={seq}"))
}

impl LoopControllerError {
    fn stop_audit_summary(&self) -> &'static str {
        match self {
            Self::Paused => "loop is paused",
            Self::Terminal => "loop is already terminal",
            Self::StrategyApprovalRequired { .. } => "execution strategy requires human approval",
            Self::BudgetExhausted(kind) => match kind {
                BudgetKind::Steps => "loop budget exhausted: Steps",
                BudgetKind::ToolCalls => "loop budget exhausted: ToolCalls",
                BudgetKind::ModelCalls => "loop budget exhausted: ModelCalls",
                BudgetKind::Attempts => "loop budget exhausted: Attempts",
                BudgetKind::GoalRevisions => "loop budget exhausted: GoalRevisions",
                BudgetKind::NoProgressSteps => "loop budget exhausted: NoProgressSteps",
                BudgetKind::SameActionRepetitions => "loop budget exhausted: SameActionRepetitions",
                BudgetKind::VerificationFailures => "loop budget exhausted: VerificationFailures",
            },
            Self::ModelAdapter(ModelAdapterError::Provider { .. }) => "model provider failed",
            Self::ModelAdapter(ModelAdapterError::DecisionOutputRejected { .. }) => {
                "model decision rejected"
            }
            Self::ModelCallStore(_) => "model call store failed",
            Self::PolicyDenied { .. } => "policy denied",
            Self::UpgradeSecurityBlocked { .. } => "upgrade security blocked",
            Self::TaskRun(AttemptLineageError::AttemptBudgetExhausted) => {
                "attempt budget exhausted"
            }
            Self::EventLog(_) => "loop event log failed",
            Self::ProgressReport(_) => "progress reporting failed",
            Self::EventEnvelope(_) => "loop event rejected",
            Self::StopConditionAuditFailed { .. } => "loop stop audit failed",
            Self::QualityAuditFailed { .. } => "model quality audit failed",
            _ => "loop controller error",
        }
    }
}

struct ProgressSinkHolder {
    sink: Box<dyn ProgressSink>,
    started: std::time::Instant,
    action_started: bool,
}

#[derive(Debug, Clone)]
struct SnapshotBinding {
    workspace: std::path::PathBuf,
    step_id: String,
    relative_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreApprovalContext {
    pub approval_request_id: String,
    pub project_id: String,
    pub goal_id: String,
    pub task_run_id: String,
    pub loop_run_id: String,
    pub step_id: String,
    pub snapshot_id: String,
    pub expected_after_hash: String,
}

impl std::fmt::Debug for ProgressSinkHolder {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ProgressSinkHolder(..)")
    }
}

pub(crate) struct RepairBudget {
    pub parent_loop: String,
    pub parent_task: String,
    pub tokens: ReportedTokenBudget,
}

/// Minimal sequential loop that records observations only.
#[derive(Debug)]
pub struct ReadOnlyLoopController {
    goal: GoalContract,
    loop_run: LoopRun,
    task_run: TaskRun,
    observation: Option<observation::Recording>,
    repair_observation: bool,
    pending_usage: Option<(usize, String)>,
    budget: LoopBudget,
    event_log: EventLog,
    next_step_no: u32,
    no_progress: NoProgressTracker,
    trace_store: Option<TraceStore>,
    checkpoint_store: Option<CheckpointStore>,
    side_effect_ledger: Option<SideEffectLedger>,
    tool_call_store: Option<ToolCallRecordStore>,
    snapshot_store: Option<WorkspaceSnapshotStore>,
    snapshot_requires_expected: bool,
    workspace_root_hash: Option<String>,
    draft_switch: Option<(RouteDecision, bool)>,
    snapshot_bindings: HashMap<String, SnapshotBinding>,
    model_call_store: Option<ModelCallStore>,
    approval_store: Option<std::sync::Arc<ApprovalStore>>,
    progress_sink: Option<ProgressSinkHolder>,
    command_inbox: Option<UserCommandInbox>,
    interrupt_effect: interrupt::Effect,
    interrupt_audit_open: bool,
    manual_takeover: bool,
    goal_revision: GoalRevision,
    plan_binding: Option<PlanRevisionBinding>,
    plan_execution: Option<PlanExecutionState>,
    // A summary may follow a check. Child attempts cannot inherit its verdict.
    last_verification: Option<(String, &'static str)>,
    markdown_plan_target: Option<(std::path::PathBuf, String)>,
    markdown_plan_hash: Option<String>,
    last_recorded_stop_condition: Option<String>,
    strategy: Option<StrategyDecision>,
    strategy_revision: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelActionExecution {
    pub action_id: String,
    pub tool_id: String,
    pub action_output: ToolCallOutput,
    pub verification_output: ToolCallOutput,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedModelLoopOutcome {
    pub decision: ModelDecision,
    pub iterations: u32,
    pub last_step_id: String,
    pub last_prompt_pack_id: String,
    pub stop_reason: ResolvedModelLoopStopReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedModelLoopStopReason {
    CompleteLoop,
    RequestHuman,
    ContinueObservationWithoutAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopStopCondition {
    Completed,
    Paused,
    Cancelled,
    Failed,
    HumanRequired,
    BudgetExhausted(BudgetKind),
    NoProgress,
}

impl LoopStopCondition {
    fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Paused => "paused",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
            Self::HumanRequired => "human_required",
            Self::BudgetExhausted(_) => "budget_exhausted",
            Self::NoProgress => "no_progress",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedStepOutcome {
    decision: ModelDecision,
    action_execution: Option<ModelActionExecution>,
    verified_edit: Option<(u64, bool)>,
    response: crate::model_adapter::ModelResponse,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandApplyResult {
    pub commands: Vec<UserCommand>,
    pub stop_reason: CommandDrainStopReason,
    pub submitted_count: usize,
    pub applied_count: usize,
    pub rejected_count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct CommandApplyCounts {
    applied_count: usize,
    rejected_count: usize,
}

struct ModelActionFailure {
    error: LoopControllerError,
    attempted_tool_calls: u32,
    verification_started: bool,
}

#[derive(Default)]
struct WorkspaceActionProgress {
    verification_sequence: Option<u64>,
    missing_links_failure_sequence: Option<u64>,
    changed: bool,
    tool_calls: u32,
    verification_started: bool,
    verification_passed: bool,
}

pub struct ModelActionRuntime<'a> {
    pub registry: &'a ToolRegistry,
    pub gate: &'a PolicyGate,
    pub executor: &'a ReadOnlyToolExecutor,
    pub workspace: &'a std::path::Path,
}

/// Resolved provider actions may use either the observation-only executor or
/// the explicitly bounded Markdown workspace-edit path. The latter is kept
/// separate so a provider runner cannot accidentally gain arbitrary write
/// access by reusing the read-only runtime.
pub struct WorkspaceEditActionRuntime<'a> {
    pub registry: &'a ToolRegistry,
    pub gate: &'a PolicyGate,
    pub workspace_executor: &'a WorkspaceToolExecutor,
    pub read_only_executor: &'a ReadOnlyToolExecutor,
    pub workspace: &'a std::path::Path,
    pub approved: bool,
}

/// A provider-specific resolved candidate used by the bounded fallback path.
/// The adapter, request, prompt pack, and route are resolved together so a
/// fallback cannot silently reuse the primary provider's wire binding.
pub struct ResolvedProviderCandidate {
    pub adapter: Box<dyn ResolvedModelAdapter>,
    pub request: ModelRequest,
    pub pack: ResolvedPromptPack,
    pub route: RouteDecision,
}

/// One resolved step binding when the caller supplies a single adapter that
/// dispatches by request model. This lets an action-capable fallback reuse one
/// guarded adapter without moving provider-specific boxes into each candidate.
pub struct ResolvedProviderStep {
    pub request: ModelRequest,
    pub pack: ResolvedPromptPack,
    pub route: RouteDecision,
}

trait ResolvedStepTarget {
    fn target(&self) -> (&ModelRequest, &ResolvedPromptPack, &RouteDecision);
}

impl ResolvedStepTarget for ResolvedProviderCandidate {
    fn target(&self) -> (&ModelRequest, &ResolvedPromptPack, &RouteDecision) {
        (&self.request, &self.pack, &self.route)
    }
}

impl ResolvedStepTarget for ResolvedProviderStep {
    fn target(&self) -> (&ModelRequest, &ResolvedPromptPack, &RouteDecision) {
        (&self.request, &self.pack, &self.route)
    }
}

impl<'a> WorkspaceEditActionRuntime<'a> {
    pub fn new(
        registry: &'a ToolRegistry,
        gate: &'a PolicyGate,
        workspace_executor: &'a WorkspaceToolExecutor,
        read_only_executor: &'a ReadOnlyToolExecutor,
        workspace: &'a std::path::Path,
        approved: bool,
    ) -> Self {
        Self {
            registry,
            gate,
            workspace_executor,
            read_only_executor,
            workspace,
            approved,
        }
    }
}

type CompletionCheck<'a> = dyn Fn() -> Result<(), ModelAdapterError> + 'a;

#[derive(Clone, Copy, Default)]
pub(crate) enum CompletionDisposition {
    #[default]
    CompleteTask,
    HoldForReview,
    CompleteChildAttempt,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct ReadOnlyCompletion<'a> {
    pub stage: Option<&'a dyn Fn() -> Result<StagedDecision, ModelAdapterError>>,
    pub check: Option<&'a CompletionCheck<'a>>,
    pub disposition: CompletionDisposition,
}

#[derive(serde::Serialize)]
pub(crate) struct StagedDecision {
    pub decision_sha256: String,
    pub byte_count: usize,
    pub authorization_ref: Option<String>,
}

enum ResolvedModelActionRuntime<'a> {
    ReadOnly(&'a ModelActionRuntime<'a>, ReadOnlyCompletion<'a>),
    WorkspaceEdit(
        &'a WorkspaceEditActionRuntime<'a>,
        Option<&'a dyn Fn() -> Result<(), LoopControllerError>>,
    ),
    MarkdownDraft(
        &'a WorkspaceEditActionRuntime<'a>,
        Option<&'a dyn Fn() -> Result<(), LoopControllerError>>,
    ),
}

impl<'a> ModelActionRuntime<'a> {
    pub fn new(
        registry: &'a ToolRegistry,
        gate: &'a PolicyGate,
        executor: &'a ReadOnlyToolExecutor,
        workspace: &'a std::path::Path,
    ) -> Self {
        Self {
            registry,
            gate,
            executor,
            workspace,
        }
    }
}

impl ReadOnlyLoopController {
    pub fn start(
        event_log: EventLog,
        goal: GoalContract,
        loop_run_id: impl Into<String>,
        task_run_id: impl Into<String>,
        budget: LoopBudget,
    ) -> Result<Self, LoopControllerError> {
        let loop_run_id = loop_run_id.into();
        let task_run_id = task_run_id.into();
        // Preserve the legacy constructor while making the task identity
        // explicit in the new TaskRun model. Callers that have a real task
        // identity should use start_with_task_run.
        let task_run = TaskRun::new(task_run_id.clone(), task_run_id.clone(), budget)?;
        Self::start_with_task_run(event_log, goal, loop_run_id, task_run)
    }

    pub fn start_with_task_run(
        mut event_log: EventLog,
        goal: GoalContract,
        loop_run_id: impl Into<String>,
        mut task_run: TaskRun,
    ) -> Result<Self, LoopControllerError> {
        if task_run.repair_claim().is_some() || task_run.repair_dispatch().is_some() {
            return Err(LoopControllerError::RunIdentityConflict);
        }
        let loop_run_id = loop_run_id.into();
        let loop_run = LoopRun::new(
            loop_run_id.clone(),
            goal.goal_id.clone(),
            task_run.task_run_id.clone(),
        );
        if task_run.attempts.is_empty() {
            task_run.start_attempt(
                format!("{loop_run_id}:attempt:1"),
                AttemptReason::Initial,
                None,
            )?;
        } else if task_run.current_attempt_id.is_none()
            || task_run
                .current_attempt_id
                .as_deref()
                .and_then(|attempt_id| task_run.attempt(attempt_id))
                .is_none()
        {
            return Err(AttemptLineageError::AttemptNotFound("current_attempt_id".into()).into());
        }
        if event_log.guard_repair_identity(
            &task_run.task_run_id,
            task_run.current_attempt_id.as_deref(),
            &format!("call-{loop_run_id}-step-1"),
        )? {
            return Err(LoopControllerError::RunIdentityConflict);
        }
        append_loop_event(
            &mut event_log,
            &goal,
            &loop_run,
            "loop_started",
            &format!("{}:started", loop_run.loop_run_id),
            json!({"status": "running"}),
            task_run.current_attempt_id.clone(),
        )?;
        Ok(Self::from_started_loop(event_log, goal, loop_run, task_run))
    }

    // Only after the entry point has durably fenced its exact loop identity.
    fn from_started_loop(
        event_log: EventLog,
        goal: GoalContract,
        loop_run: LoopRun,
        task_run: TaskRun,
    ) -> Self {
        let budget = task_run.budget.clone();
        let max_no_progress_steps = budget.max_no_progress_steps;
        let max_same_action_repetitions = budget.max_same_action_repetitions;
        Self {
            goal_revision: GoalRevision::initial(&goal.project_id, &goal.goal_id),
            plan_binding: None,
            goal,
            loop_run,
            task_run,
            observation: None,
            repair_observation: false,
            pending_usage: None,
            budget,
            event_log,
            next_step_no: 1,
            no_progress: NoProgressTracker::new(max_no_progress_steps, max_same_action_repetitions),
            trace_store: None,
            checkpoint_store: None,
            side_effect_ledger: None,
            tool_call_store: None,
            snapshot_store: None,
            snapshot_requires_expected: false,
            workspace_root_hash: None,
            draft_switch: None,
            snapshot_bindings: HashMap::new(),
            model_call_store: None,
            approval_store: None,
            progress_sink: None,
            command_inbox: None,
            interrupt_effect: interrupt::Effect::None,
            interrupt_audit_open: false,
            manual_takeover: false,
            plan_execution: None,
            last_verification: None,
            markdown_plan_target: None,
            markdown_plan_hash: None,
            last_recorded_stop_condition: None,
            strategy: None,
            strategy_revision: 0,
        }
    }

    pub fn start_with_progress_sink<S: ProgressSink + 'static>(
        event_log: EventLog,
        goal: GoalContract,
        loop_run_id: impl Into<String>,
        task_run_id: impl Into<String>,
        budget: LoopBudget,
        sink: S,
    ) -> Result<Self, LoopControllerError> {
        Self::start(event_log, goal, loop_run_id, task_run_id, budget)?.begin_reporting(sink)
    }

    fn begin_reporting(
        self,
        sink: impl ProgressSink + 'static,
    ) -> Result<Self, LoopControllerError> {
        let mut controller = self.with_progress_sink(sink);
        if let Err(progress_error) = controller.report_progress(
            ProgressSubject::Loop,
            controller.loop_run.loop_run_id.clone(),
            ProgressStatus::Started,
            Some("loop started"),
            None,
        ) {
            match controller.fail("initial progress reporting failed") {
                Ok(_) | Err(LoopControllerError::ProgressReport(_)) => {}
                Err(close_error) => {
                    return Err(LoopControllerError::InitialProgressAndCloseFailed {
                        original_error: Box::new(progress_error),
                        close_error: Box::new(close_error),
                    });
                }
            }
            return Err(progress_error);
        }
        Ok(controller)
    }

    /// Select an execution policy from explicit features before starting a loop.
    /// The authorized budget is a hard ceiling, not a strategy-generated grant.
    pub fn start_with_strategy(
        event_log: EventLog,
        goal: GoalContract,
        loop_run_id: impl Into<String>,
        task_run_id: impl Into<String>,
        base_budget: LoopBudget,
        authorized_budget: LoopBudget,
        features: TaskFeatures,
    ) -> Result<Self, LoopControllerError> {
        let features = with_goal_risk_floor(features, goal.risk_level);
        let decision = StrategySelector::new().select(&features)?;
        decision.validate(&features)?;
        let budget =
            BudgetCalculator::calculate(&base_budget, &authorized_budget, decision.strategy);
        let mut controller =
            Self::start(event_log, goal, loop_run_id, task_run_id, authorized_budget)?;
        controller.record_strategy(
            features,
            decision,
            &base_budget,
            budget,
            "strategy_selected",
        )?;
        Ok(controller)
    }

    /// Changes policy only at a safe boundary. Limits can tighten but never expand,
    /// and neither consumed budget nor repeat-detection history is reset.
    pub fn select_strategy(
        &mut self,
        features: TaskFeatures,
        base_budget: &LoopBudget,
    ) -> Result<StrategyDecision, LoopControllerError> {
        self.prepare_action()?;
        let features = with_goal_risk_floor(features, self.goal.risk_level);
        let decision = StrategySelector::new().select(&features)?;
        decision.validate(&features)?;
        let budget = BudgetCalculator::calculate(base_budget, &self.budget, decision.strategy);
        let event_type = if self.strategy.is_some() {
            "strategy_adjusted"
        } else {
            "strategy_selected"
        };
        self.record_strategy(features, decision.clone(), base_budget, budget, event_type)?;
        Ok(decision)
    }

    fn record_strategy(
        &mut self,
        features: TaskFeatures,
        decision: StrategyDecision,
        base_budget: &LoopBudget,
        budget: LoopBudget,
        event_type: &str,
    ) -> Result<(), LoopControllerError> {
        let revision = self
            .strategy_revision
            .checked_add(1)
            .ok_or(LoopControllerError::StrategyRevisionOverflow)?;
        let event_id = format!("{}:strategy:{revision}", self.loop_run.loop_run_id);
        self.append_model_event(
            event_type,
            &event_id,
            json!({
                "schema_version": 1,
                "strategy_revision": revision,
                "previous_strategy": self.strategy.as_ref().map(|value| value.strategy),
                "decision": decision,
                "features": features,
                "base_budget": base_budget,
                "previous_budget": self.budget,
                "effective_budget": budget,
                "goal_verification_required": !self.goal.verification_plan.is_empty(),
                "verification_requirement_only": true,
                "execution_mode": "sequential_only",
                "no_progress_steps": self.no_progress.no_progress_steps,
                "same_action_repetitions": self.no_progress.same_action_repetitions,
            }),
        )?;
        // Commit the fail-closed state before the supplementary approval event.
        // An I/O error in that event must not leave the old permissive policy live.
        self.strategy_revision = revision;
        self.no_progress.max_no_progress_steps = budget.max_no_progress_steps;
        self.no_progress.max_same_action_repetitions = budget.max_same_action_repetitions;
        self.no_progress.no_progress_steps = self
            .no_progress
            .no_progress_steps
            .max(budget.no_progress_steps_used);
        self.no_progress.same_action_repetitions = self
            .no_progress
            .same_action_repetitions
            .max(budget.same_action_repetitions_used);
        // Recorded readonly runs select a strategy within the exact startup
        // allocation. Selection alone is neither a charge nor a heartbeat.
        if self.observation.is_none() || self.budget != budget {
            self.budget = budget;
            self.sync_task_run_budget();
        }
        self.strategy = Some(decision.clone());
        if decision.approval_required {
            self.append_model_event(
                "human_intervention_required",
                &format!("{event_id}:approval_required"),
                json!({
                    "strategy_event_id": event_id,
                    "reason": "execution strategy requires human approval",
                }),
            )?;
        }
        Ok(())
    }

    pub fn strategy(&self) -> Option<&StrategyDecision> {
        self.strategy.as_ref()
    }

    pub fn budget(&self) -> &LoopBudget {
        &self.budget
    }

    pub fn task_run(&self) -> &TaskRun {
        &self.task_run
    }

    /// Explicit, read-only projection. Does not generate or activate a recipe.
    pub fn recipe_candidate_for_failure(
        &self,
        source_event_id: &str,
    ) -> Result<
        crate::recipe_candidate::RecipeCandidate,
        crate::recipe_candidate::RecipeCandidateError,
    > {
        crate::recipe_candidate::project_recipe_candidate(
            self.event_log.path(),
            crate::recipe_candidate::RecipeCandidateScope {
                project_id: &self.goal.project_id,
                goal_id: &self.goal.goal_id,
                task_id: &self.task_run.task_id,
                task_run_id: &self.task_run.task_run_id,
                loop_run_id: &self.loop_run.loop_run_id,
            },
            source_event_id,
        )
    }

    pub(crate) fn record_repair_claim(
        &mut self,
        parent_loop: &str,
        parent_task: &str,
    ) -> Result<(), LoopControllerError> {
        let budget = self
            .task_run
            .reported_token_budget()
            .ok_or(ReportedTokenBudgetError::InvalidState)?;
        let inherited_tokens = budget.known_total_tokens();
        let limit = budget.limit();
        self.append_model_event(
            "markdown_repair_claimed",
            "step-1:repair_claimed",
            json!({"parent_loop_run_id": parent_loop, "parent_task_run_id": parent_task,
                "inherited_tokens": inherited_tokens, "limit": limit}),
        )?;
        Ok(())
    }

    pub fn enable_reported_token_budget(&mut self, limit: u64) -> Result<(), LoopControllerError> {
        if self.budget.model_calls_used != 0 || self.task_run.reported_token_budget.is_some() {
            return Err(ReportedTokenBudgetError::EnableRejected.into());
        }
        self.task_run.reported_token_budget = Some(ReportedTokenBudget::new(limit));
        Ok(())
    }

    pub fn current_attempt_id(&self) -> Option<&str> {
        self.task_run.current_attempt_id.as_deref()
    }

    /// Explicitly retrieves scoped memory candidate metadata for the current loop.
    ///
    /// This does not inject candidates into prompts or runtime context, validate source
    /// events, promote candidates, or authorize later use. The current goal's
    /// policy and audit must allow retrieval before the candidate store is read.
    pub fn retrieve_memory_candidates(
        &mut self,
        store: &MemoryStore,
        query: &MemoryQuery,
        retrieval_id: impl Into<String>,
    ) -> Result<Vec<MemoryCandidate>, LoopControllerError> {
        self.prepare_action()?;
        if query.project_id != self.goal.project_id
            || query
                .goal_id
                .as_deref()
                .is_some_and(|goal_id| goal_id != self.goal.goal_id)
            || query
                .task_id
                .as_deref()
                .is_some_and(|task_id| task_id != self.task_run.task_id)
        {
            return Err(LoopControllerError::MemoryQueryScopeMismatch);
        }

        let retrieval_id = retrieval_id.into();
        let run = &self.loop_run.loop_run_id;
        let request = PolicyRequest {
            policy_event_id: self
                .event_log
                .controller_id(run, &format!("{retrieval_id}:policy"))?,
            tool_id: crate::tool_registry::MEMORY_CANDIDATE_RETRIEVAL_TOOL.into(),
            project_id: self.goal.project_id.clone(),
            goal_id: self.goal.goal_id.clone(),
            task_run_id: self.task_run.task_run_id.clone(),
            loop_run_id: run.clone(),
            step_id: retrieval_id.clone(),
            correlation_id: run.clone(),
            human_steering_mode: self.goal.human_steering_mode,
        };
        let registry = ToolRegistry::memory_candidate_retrieval()
            .map_err(|_| LoopControllerError::ProjectMemoryUnavailable)?;
        let gate = PolicyGate::new();
        let policy = gate.evaluate(&registry, &self.goal, &request);
        let policy_seq = gate.record_decision(&mut self.event_log, &request, &policy)?;
        if policy.decision != PolicyDecision::Allow {
            return Err(LoopControllerError::PolicyDenied {
                decision: policy.decision,
                reason: policy.reason,
                audit_seq: Some(policy_seq),
            });
        }
        let attempt_id = self.task_run.current_attempt_id.clone();
        append_loop_event(
            &mut self.event_log,
            &self.goal,
            &self.loop_run,
            "memory_retrieval_requested",
            &format!("{retrieval_id}:requested"),
            json!({
                "retrieval_id": retrieval_id,
                "project_id": query.project_id,
                "goal_id": query.goal_id,
                "task_id": query.task_id,
            }),
            attempt_id.clone(),
        )?;

        let candidates = store.read_catalog()?.retrieve(query);
        let candidate_ids = candidates
            .iter()
            .map(|candidate| candidate.candidate_id.clone())
            .collect::<Vec<_>>();
        append_loop_event(
            &mut self.event_log,
            &self.goal,
            &self.loop_run,
            "memory_retrieval_filtered",
            &format!("{retrieval_id}:filtered"),
            json!({
                "retrieval_id": retrieval_id,
                "project_id": query.project_id,
                "goal_id": query.goal_id,
                "task_id": query.task_id,
                "candidate_ids": candidate_ids,
                "candidate_count": candidates.len(),
            }),
            attempt_id.clone(),
        )?;
        append_loop_event(
            &mut self.event_log,
            &self.goal,
            &self.loop_run,
            "memory_retrieval_used",
            &format!("{retrieval_id}:used"),
            json!({
                "retrieval_id": retrieval_id,
                "candidate_ids": candidate_ids,
                "candidate_count": candidates.len(),
                "usage": "returned_metadata_only",
            }),
            attempt_id,
        )?;
        Ok(candidates)
    }

    /// Read-only wiki-first decision. Memory fallback requires a separate
    /// authorized retrieval; errors never become fallback indications.
    pub fn retrieve_wiki_first<'a, H: WikiReadHost>(
        &mut self,
        host: &'a H,
        topic_key: &str,
        retrieval_id: impl Into<String>,
    ) -> Result<WikiFirstResult<'a>, LoopControllerError> {
        match self.retrieve_project_wiki(host, topic_key, retrieval_id)? {
            Some(hit) if hit.claims.is_some() => Ok(WikiFirstResult::Wiki(hit)),
            _ => Ok(WikiFirstResult::MemoryFallbackNeeded),
        }
    }

    /// Explicit trusted-host retrieval of one published project wiki topic.
    ///
    /// The host supplies an authorized scope, published pages and current source
    /// state; this controller checks the scope against the current run, requires
    /// an allowing PolicyGate decision for the host-only retrieval tool, and then
    /// delegates to the existing wiki query audit. It does not publish pages,
    /// promote candidates, inject prompts or authorize model use. The wiki
    /// revalidation/stale event carries this run/attempt binding and the
    /// retrieval/policy references; the policy decision is tied to this run too.
    pub fn retrieve_project_wiki<'a, H: WikiReadHost>(
        &mut self,
        host: &'a H,
        topic_key: &str,
        retrieval_id: impl Into<String>,
    ) -> Result<Option<WikiHit<'a>>, LoopControllerError> {
        self.prepare_action()?;
        if !crate::wiki::valid_wiki_id(topic_key)
            || !crate::wiki::valid_wiki_id(&self.goal.project_id)
            || !crate::wiki::valid_wiki_id(&self.goal.goal_id)
            || !crate::wiki::valid_wiki_id(&self.task_run.task_id)
        {
            return Err(LoopControllerError::ProjectWikiInvalid);
        }
        let retrieval_id = retrieval_id.into();
        if !crate::memory_store::valid_memory_id(&retrieval_id) {
            return Err(LoopControllerError::ProjectWikiInvalid);
        }
        let scope = host
            .authorized_scope(topic_key)
            .ok_or(LoopControllerError::ProjectWikiScopeMismatch)?
            .clone();
        if (scope.task_id.is_some() && scope.goal_id.is_none())
            || scope.project_id != self.goal.project_id
            || scope
                .goal_id
                .as_deref()
                .is_some_and(|goal_id| goal_id != self.goal.goal_id)
            || scope
                .task_id
                .as_deref()
                .is_some_and(|task_id| task_id != self.task_run.task_id)
        {
            return Err(LoopControllerError::ProjectWikiScopeMismatch);
        }
        self.event_log
            .ensure_memory_capacity(3)
            .map_err(|_| LoopControllerError::ProjectWikiInvalid)?;
        let run = self.loop_run.loop_run_id.clone();
        let task_run_id = self.task_run.task_run_id.clone();
        let goal_id = self.goal.goal_id.clone();
        let task_id = self.task_run.task_id.clone();
        let attempt_id = self.task_run.current_attempt_id.clone();
        let request = PolicyRequest {
            policy_event_id: self
                .event_log
                .controller_id(&run, &format!("{retrieval_id}:policy"))?,
            tool_id: PROJECT_WIKI_RETRIEVAL_TOOL.into(),
            project_id: self.goal.project_id.clone(),
            goal_id: self.goal.goal_id.clone(),
            task_run_id: task_run_id.clone(),
            loop_run_id: run.clone(),
            step_id: retrieval_id.clone(),
            correlation_id: run.clone(),
            human_steering_mode: self.goal.human_steering_mode,
        };
        let registry = ToolRegistry::project_wiki_retrieval()
            .map_err(|_| LoopControllerError::ProjectWikiInvalid)?;
        let gate = PolicyGate::new();
        let policy = gate.evaluate(&registry, &self.goal, &request);
        let policy_seq = gate.record_decision(&mut self.event_log, &request, &policy)?;
        if policy.decision != PolicyDecision::Allow {
            return Err(LoopControllerError::PolicyDenied {
                decision: policy.decision,
                reason: policy.reason,
                audit_seq: Some(policy_seq),
            });
        }
        append_loop_event(
            &mut self.event_log,
            &self.goal,
            &self.loop_run,
            "wiki_retrieval_requested",
            &format!("{retrieval_id}:requested"),
            json!({
                "retrieval_id": retrieval_id,
                "policy_event_id": request.policy_event_id,
                "project_id": &scope.project_id,
                "goal_id": &scope.goal_id,
                "task_id": &scope.task_id,
            }),
            attempt_id.clone(),
        )?;

        let binding = WikiRetrievalBinding {
            loop_run_id: &run,
            task_run_id: &task_run_id,
            goal_id: &goal_id,
            task_id: &task_id,
            attempt_id: attempt_id.as_deref(),
            retrieval_id: &retrieval_id,
            policy_event_id: &request.policy_event_id,
        };
        match query_project_wiki_with_scope(
            host,
            &mut self.event_log,
            topic_key,
            &scope,
            Some(&binding),
        ) {
            Ok(hit) => Ok(hit),
            Err(WikiError::Invalid) => Err(LoopControllerError::ProjectWikiInvalid),
            Err(WikiError::AuditWriteUncertain) => {
                Err(LoopControllerError::ProjectWikiAuditUncertain)
            }
        }
    }

    /// Records a validated candidate in the caller-owned memory store and appends
    /// metadata-only lineage to this loop's EventLog. This does not promote the
    /// candidate, create active memory, inject prompts, or grant authorization.
    pub fn record_memory_candidate(
        &mut self,
        store: &MemoryStore,
        candidate: &MemoryCandidate,
        write_id: impl Into<String>,
    ) -> Result<(), LoopControllerError> {
        self.prepare_action()?;
        if candidate.project_id != self.goal.project_id
            || candidate
                .goal_id
                .as_deref()
                .is_some_and(|goal_id| goal_id != self.goal.goal_id)
            || candidate
                .task_id
                .as_deref()
                .is_some_and(|task_id| task_id != self.task_run.task_id)
        {
            return Err(LoopControllerError::MemoryCandidateScopeMismatch);
        }
        candidate
            .validate_source_events(&self.event_log.read_all()?)
            .map_err(memory_candidate_error)?;

        let write_id = write_id.into();
        let attempt_id = self.task_run.current_attempt_id.clone();
        append_loop_event(
            &mut self.event_log,
            &self.goal,
            &self.loop_run,
            "memory_candidate_write_requested",
            &format!("{write_id}:requested"),
            memory_candidate_event_payload(candidate, &write_id),
            attempt_id.clone(),
        )?;

        if let Err(error) = store.append(candidate) {
            let _ = append_loop_event(
                &mut self.event_log,
                &self.goal,
                &self.loop_run,
                "memory_candidate_write_failed",
                &format!("{write_id}:failed"),
                json!({
                    "write_id": write_id,
                    "candidate_id": candidate.candidate_id,
                    "failure_class": memory_store_failure_class(&error),
                }),
                attempt_id,
            );
            return Err(error.into());
        }

        append_loop_event(
            &mut self.event_log,
            &self.goal,
            &self.loop_run,
            "memory_candidate_written",
            &format!("{write_id}:written"),
            memory_candidate_event_payload(candidate, &write_id),
            attempt_id,
        )?;
        Ok(())
    }

    /// Records promotion decision evidence without changing candidate state or
    /// creating active memory. The referenced policy decision must be a real
    /// same-loop decision for the promotion tool; approval consumption and
    /// materialization remain separate.
    #[allow(clippy::too_many_arguments)]
    pub fn record_memory_promotion_decision(
        &mut self,
        candidate: &MemoryCandidate,
        promotion_id: impl Into<String>,
        from_scope: MemoryScope,
        to_scope: MemoryScope,
        decision: MemoryPromotionDecision,
        decision_basis: &str,
        validation_refs: &[String],
        policy_decision_ref: &str,
        approver_ref: Option<&str>,
    ) -> Result<(), LoopControllerError> {
        self.prepare_action()?;
        if to_scope != MemoryScope::Project {
            return Err(LoopControllerError::MemoryPromotionInvalid {
                field: "to_scope".into(),
                reason: "only project promotion decisions are supported".into(),
            });
        }
        let history = self.event_log.read_all()?;
        if candidate.project_id != self.goal.project_id
            || candidate
                .goal_id
                .as_deref()
                .is_some_and(|goal_id| goal_id != self.goal.goal_id)
            || candidate
                .task_id
                .as_deref()
                .is_some_and(|task_id| task_id != self.task_run.task_id)
        {
            return Err(LoopControllerError::MemoryCandidateScopeMismatch);
        }
        candidate
            .validate_source_events(&history)
            .map_err(memory_candidate_error)?;
        if from_scope != candidate.scope {
            return Err(LoopControllerError::MemoryPromotionInvalid {
                field: "from_scope".into(),
                reason: "must match candidate scope".into(),
            });
        }
        if policy_decision_ref.trim().is_empty() {
            return Err(LoopControllerError::MemoryPromotionInvalid {
                field: "policy_decision_ref".into(),
                reason: "must not be blank".into(),
            });
        }
        let mut policy_events = history
            .iter()
            .filter(|event| event.event_id == policy_decision_ref);
        let policy_event =
            policy_events
                .next()
                .ok_or_else(|| LoopControllerError::MemoryPromotionInvalid {
                    field: "policy_decision_ref".into(),
                    reason: "must reference an existing policy decision event".into(),
                })?;
        if policy_events.next().is_some()
            || policy_event.event_type != "policy_decision"
            || policy_event.aggregate_type != "policy"
            || policy_event.aggregate_id != PROJECT_MEMORY_PROMOTION_TOOL
            || policy_event.schema_version != 1
            || policy_event.project_id.as_deref() != Some(self.goal.project_id.as_str())
            || policy_event.goal_id.as_deref() != Some(self.goal.goal_id.as_str())
            || policy_event.task_run_id.as_deref() != Some(self.task_run.task_run_id.as_str())
            || policy_event.loop_run_id.as_deref() != Some(self.loop_run.loop_run_id.as_str())
            || policy_event.payload["tool_id"].as_str() != Some(PROJECT_MEMORY_PROMOTION_TOOL)
        {
            return Err(LoopControllerError::MemoryPromotionInvalid {
                field: "policy_decision_ref".into(),
                reason: "must identify one same-loop promotion policy decision".into(),
            });
        }
        let policy_decision =
            serde_json::from_value::<PolicyDecision>(policy_event.payload["decision"].clone())
                .map_err(|_| LoopControllerError::MemoryPromotionInvalid {
                    field: "policy_decision_ref".into(),
                    reason: "policy decision is not recognized".into(),
                })?;
        if matches!(
            decision,
            MemoryPromotionDecision::Accept | MemoryPromotionDecision::Supersede
        ) && !matches!(
            policy_decision,
            PolicyDecision::Allow | PolicyDecision::RequireHumanApproval
        ) {
            return Err(LoopControllerError::MemoryPromotionInvalid {
                field: "policy_decision_ref".into(),
                reason: "accept or supersede requires allow or human-approval policy".into(),
            });
        }
        if matches!(
            decision,
            MemoryPromotionDecision::Accept | MemoryPromotionDecision::Supersede
        ) && validation_refs.is_empty()
        {
            return Err(LoopControllerError::MemoryPromotionInvalid {
                field: "validation_refs".into(),
                reason: "required for accept or supersede".into(),
            });
        }
        if validation_refs
            .iter()
            .any(|reference| reference.trim().is_empty())
        {
            return Err(LoopControllerError::MemoryPromotionInvalid {
                field: "validation_refs".into(),
                reason: "must not contain blank references".into(),
            });
        }
        if approver_ref.is_some_and(|reference| reference.trim().is_empty()) {
            return Err(LoopControllerError::MemoryPromotionInvalid {
                field: "approver_ref".into(),
                reason: "must not be blank".into(),
            });
        }
        let redacted_basis = Redactor::default()
            .redact_text(decision_basis)
            .map_err(|_| LoopControllerError::MemoryPromotionInvalid {
                field: "decision_basis".into(),
                reason: "exceeds local redaction limit".into(),
            })?;
        if redacted_basis.trim().is_empty() {
            return Err(LoopControllerError::MemoryPromotionInvalid {
                field: "decision_basis".into(),
                reason: "must not be blank".into(),
            });
        }
        let promotion_id = promotion_id.into();
        if promotion_id.trim().is_empty() {
            return Err(LoopControllerError::MemoryPromotionInvalid {
                field: "promotion_id".into(),
                reason: "must not be blank".into(),
            });
        }
        append_loop_event(
            &mut self.event_log,
            &self.goal,
            &self.loop_run,
            "memory_promotion_decision_recorded",
            &format!("{promotion_id}:recorded"),
            json!({
                "promotion_id": promotion_id,
                "candidate_id": candidate.candidate_id,
                "project_id": candidate.project_id,
                "from_scope": serde_json::to_value(from_scope).unwrap_or_else(|_| json!("unknown")),
                "to_scope": serde_json::to_value(to_scope).unwrap_or_else(|_| json!("unknown")),
                "decision": serde_json::to_value(decision).unwrap_or_else(|_| json!("unknown")),
                "validation_ref_count": validation_refs.len(),
                "policy_decision_ref": policy_decision_ref,
                "approver_ref": approver_ref,
                "decision_basis_hash": format!("sha256:{:x}", Sha256::digest(redacted_basis.as_bytes())),
                "materialized": false,
            }),
            self.task_run.current_attempt_id.clone(),
        )?;
        Ok(())
    }

    pub fn with_audit_stores(
        mut self,
        trace_path: impl Into<std::path::PathBuf>,
        side_effect_path: impl Into<std::path::PathBuf>,
    ) -> Self {
        self.trace_store = Some(TraceStore::open(trace_path));
        self.side_effect_ledger = Some(SideEffectLedger::open(side_effect_path));
        self
    }

    /// Opt into metadata-only ToolCallRecord persistence. Raw output,
    /// arguments, and original error bodies are never written by this path.
    pub fn with_tool_call_store(mut self, store: ToolCallRecordStore) -> Self {
        self.tool_call_store = Some(store);
        self
    }

    pub fn with_checkpoint_store(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        self.checkpoint_store = Some(CheckpointStore::open(path));
        self
    }

    /// Opt into private single-file snapshots for workspace edits. This does
    /// not enable automatic rollback; restore remains an explicit trusted-call
    /// operation through `restore_workspace_snapshot_with_authorization`.
    pub fn with_snapshot_store(mut self, root: impl Into<std::path::PathBuf>) -> Self {
        self.snapshot_store = Some(WorkspaceSnapshotStore::open(root));
        self
    }

    #[cfg(unix)]
    pub(crate) fn bind_workspace_root(&mut self, hash: String) {
        self.workspace_root_hash = Some(hash);
    }

    pub(crate) fn with_expected_snapshot_store(self, root: impl Into<std::path::PathBuf>) -> Self {
        let mut controller = self.with_snapshot_store(root);
        controller.snapshot_requires_expected = true;
        controller
    }

    /// Restore a controller-bound snapshot through the same policy, approval,
    /// approval, and side-effect audit boundaries used by other workspace
    /// mutations. Model actions cannot invoke it, and no automatic rollback or
    /// replay is attempted.
    pub fn restore_workspace_snapshot_with_authorization(
        &mut self,
        registry: &ToolRegistry,
        gate: &PolicyGate,
        approval: RestoreApprovalContext,
    ) -> Result<crate::workspace_edit::EditResult, LoopControllerError> {
        self.prepare_action()?;
        let binding = self
            .snapshot_bindings
            .get(&approval.snapshot_id)
            .cloned()
            .ok_or_else(|| {
                LoopControllerError::WorkspaceSnapshot(
                    "snapshot is not bound to this controller run".into(),
                )
            })?;
        validate_content_hash(&approval.expected_after_hash).map_err(|_| {
            LoopControllerError::WorkspaceSnapshot("invalid expected current content hash".into())
        })?;
        if approval.project_id != self.goal.project_id
            || approval.goal_id != self.goal.goal_id
            || approval.task_run_id != self.loop_run.task_run_id
            || approval.loop_run_id != self.loop_run.loop_run_id
            || approval.step_id != binding.step_id
        {
            return Err(LoopControllerError::PolicyDenied {
                decision: PolicyDecision::Block,
                reason: "restore authorization scope does not match controller state".into(),
                audit_seq: None,
            });
        }
        let request = PolicyRequest {
            policy_event_id: self.event_log.invocation_id(
                &self.loop_run.loop_run_id,
                &format!("{}:restore:policy", approval.step_id),
            )?,
            tool_id: "restore_workspace_snapshot".into(),
            project_id: approval.project_id.clone(),
            goal_id: approval.goal_id.clone(),
            task_run_id: approval.task_run_id.clone(),
            loop_run_id: approval.loop_run_id.clone(),
            step_id: approval.step_id.clone(),
            correlation_id: approval.loop_run_id.clone(),
            human_steering_mode: self.goal.human_steering_mode,
        };
        let policy = gate.evaluate(registry, &self.goal, &request);
        let policy_seq = gate.record_decision(&mut self.event_log, &request, &policy)?;
        if policy.decision != PolicyDecision::RequireHumanApproval {
            return Err(LoopControllerError::PolicyDenied {
                decision: policy.decision,
                reason: "snapshot restore requires its dedicated approval policy".into(),
                audit_seq: (policy.decision != PolicyDecision::Allow).then_some(policy_seq),
            });
        }
        let ledger = self.side_effect_ledger.clone().ok_or_else(|| {
            LoopControllerError::WorkspaceToolExecution(
                "snapshot restore requires a side-effect ledger".into(),
            )
        })?;
        let snapshot_store = self.snapshot_store.clone().ok_or_else(|| {
            LoopControllerError::WorkspaceSnapshot("snapshot store is not configured".into())
        })?;
        let record = {
            let store = self.approval_store.as_ref().ok_or_else(|| {
                LoopControllerError::ApprovalRequired {
                    request_id: approval.approval_request_id.clone(),
                }
            })?;
            store.latest(&approval.approval_request_id).ok_or_else(|| {
                LoopControllerError::ApprovalRequired {
                    request_id: approval.approval_request_id.clone(),
                }
            })?
        };
        let capability = snapshot_restore_capability(
            &approval.snapshot_id,
            &binding.relative_path,
            &approval.expected_after_hash,
        );
        let request_matches = record.request.project_id == approval.project_id
            && record.request.session_id == approval.loop_run_id
            && record.request.task_run_id == approval.task_run_id
            && record.request.tool_id == "restore_workspace_snapshot"
            && record.request.capability == capability
            && record.request.data_class == "metadata_only";
        if record.status != ApprovalStatus::Approved
            || record.scope != Some(crate::approval_contract::ApprovalScope::Once)
            || !request_matches
        {
            return Err(LoopControllerError::ApprovalRequired {
                request_id: approval.approval_request_id,
            });
        }
        // Complete all read-only snapshot validation before any audit write or
        // approval consumption. This keeps a malformed or stale snapshot from
        // consuming a Once approval when no workspace mutation can occur.
        let prepared = snapshot_store
            .prepare_restore(
                &binding.workspace,
                &self.goal,
                &approval.snapshot_id,
                &approval.expected_after_hash,
            )
            .map_err(|error| LoopControllerError::WorkspaceSnapshot(error.to_string()))?;
        append_restore_ledger(
            &ledger,
            &approval.snapshot_id,
            &self.goal,
            &self.loop_run,
            "planned",
        )?;
        self.append_model_event(
            "workspace_snapshot_restore_requested",
            &format!("{}:restore_requested", approval.snapshot_id),
            json!({
                "snapshot_id": approval.snapshot_id,
                "step_id": binding.step_id,
                "relative_path": binding.relative_path,
                "expected_after_hash": approval.expected_after_hash,
                "approval_request_id": record.request.request_id,
                "policy_event_id": request.policy_event_id,
            }),
        )?;
        append_restore_ledger(
            &ledger,
            &approval.snapshot_id,
            &self.goal,
            &self.loop_run,
            "started",
        )?;
        // Consume the approval only after every pre-mutation audit write has
        // succeeded. A failed ledger/event preflight must leave a Once grant
        // reusable because no workspace mutation has happened.
        let store =
            self.approval_store
                .as_ref()
                .ok_or_else(|| LoopControllerError::ApprovalRequired {
                    request_id: approval.approval_request_id.clone(),
                })?;
        let previous_effect = self.interrupt_effect;
        let result = match store.consume(&record.request) {
            Ok(true) => {
                self.last_verification = None;
                self.interrupt_effect = interrupt::Effect::Uncertain;
                snapshot_store.restore_prepared(&self.goal, prepared)
            }
            Ok(false) => {
                append_restore_ledger(
                    &ledger,
                    &approval.snapshot_id,
                    &self.goal,
                    &self.loop_run,
                    "blocked",
                )?;
                self.append_model_event(
                    "workspace_snapshot_restore_blocked",
                    &format!("{}:approval_not_consumed", approval.snapshot_id),
                    json!({
                        "snapshot_id": approval.snapshot_id,
                        "step_id": binding.step_id,
                        "approval_request_id": record.request.request_id,
                        "reason": "approval_not_consumed",
                    }),
                )?;
                return Err(LoopControllerError::ApprovalRequired {
                    request_id: record.request.request_id,
                });
            }
            Err(_error) => {
                self.interrupt_effect = interrupt::Effect::Uncertain;
                let ledger_result = append_restore_ledger(
                    &ledger,
                    &approval.snapshot_id,
                    &self.goal,
                    &self.loop_run,
                    "uncertain",
                );
                let event_result = self.append_model_event(
                    "workspace_snapshot_restore_approval_consume_uncertain",
                    &format!("{}:approval_consume_uncertain", approval.snapshot_id),
                    json!({
                        "snapshot_id": approval.snapshot_id,
                        "step_id": binding.step_id,
                        "approval_request_id": record.request.request_id,
                        "reason": "approval_consume_uncertain",
                    }),
                );
                if ledger_result.is_err() || event_result.is_err() {
                    return Err(LoopControllerError::WorkspaceSnapshotAuditUncertain {
                        status: SideEffectAuditStatus::Uncertain,
                    });
                }
                return Err(LoopControllerError::WorkspaceSnapshotAuditUncertain {
                    status: SideEffectAuditStatus::Uncertain,
                });
            }
        };
        let edit = match result {
            Ok(edit) => edit,
            Err(error) => {
                let ledger_result = append_restore_ledger(
                    &ledger,
                    &approval.snapshot_id,
                    &self.goal,
                    &self.loop_run,
                    "failed",
                );
                let event_result = self.append_model_event(
                    "workspace_snapshot_restore_failed",
                    &format!("{}:restore_failed", approval.snapshot_id),
                    json!({
                        "snapshot_id": approval.snapshot_id,
                        "step_id": binding.step_id,
                        "relative_path": binding.relative_path,
                        "error": "snapshot_restore_failed",
                    }),
                );
                if ledger_result.is_err() || event_result.is_err() {
                    return Err(LoopControllerError::WorkspaceSnapshotAuditUncertain {
                        status: SideEffectAuditStatus::Uncertain,
                    });
                }
                return Err(LoopControllerError::WorkspaceSnapshot(error.to_string()));
            }
        };
        if append_restore_ledger(
            &ledger,
            &approval.snapshot_id,
            &self.goal,
            &self.loop_run,
            "completed",
        )
        .is_err()
            || self
                .append_model_event(
                    "workspace_snapshot_restored",
                    &format!("{}:restored", approval.snapshot_id),
                    json!({
                        "snapshot_id": approval.snapshot_id,
                        "step_id": binding.step_id,
                        "relative_path": edit.relative_path,
                        "bytes_before": edit.bytes_before,
                        "bytes_after": edit.bytes_after,
                        "changed": edit.changed,
                    }),
                )
                .is_err()
        {
            return Err(LoopControllerError::WorkspaceSnapshotAuditUncertain {
                status: SideEffectAuditStatus::Uncertain,
            });
        }
        if previous_effect != interrupt::Effect::Uncertain {
            self.interrupt_effect = interrupt::Effect::Known;
        }
        Ok(edit)
    }

    pub fn with_model_call_store(mut self, store: ModelCallStore) -> Self {
        self.model_call_store = Some(store);
        self
    }

    pub fn with_approval_store(mut self, store: ApprovalStore) -> Self {
        self.approval_store = Some(std::sync::Arc::new(store));
        self
    }

    pub fn approval_store(&self) -> Option<&ApprovalStore> {
        self.approval_store.as_deref()
    }

    pub fn with_progress_sink<S: ProgressSink + 'static>(mut self, sink: S) -> Self {
        self.progress_sink = Some(ProgressSinkHolder {
            sink: Box::new(sink),
            started: std::time::Instant::now(),
            action_started: false,
        });
        self
    }

    pub fn with_command_inbox(mut self, inbox: UserCommandInbox) -> Self {
        self.command_inbox = Some(inbox);
        self
    }

    /// Polls one injected non-blocking command source and persists only a
    /// complete, validated command. Loop state changes remain deferred to the
    /// next action's existing safe-boundary processing.
    pub fn poll_and_submit_command<R>(
        &mut self,
        poller: &mut CommandPoller<R>,
    ) -> Result<CommandPollResult, LoopControllerError>
    where
        R: NonBlockingCommandReader,
    {
        let inbox = self
            .command_inbox
            .clone()
            .ok_or(LoopControllerError::CommandInboxRequired)?;
        let result = poller.poll()?;
        if let CommandPollResult::Command(command) = &result {
            inbox.submit(command.clone())?;
        }
        Ok(result)
    }

    /// Polls and persists at most `max_commands` complete commands for one
    /// runtime tick. Applying their effects remains deferred to the next
    /// action's existing safe boundary.
    pub fn poll_and_submit_commands<R>(
        &mut self,
        poller: &mut CommandPoller<R>,
        max_commands: usize,
    ) -> Result<CommandDrainResult, LoopControllerError>
    where
        R: NonBlockingCommandReader,
    {
        let inbox = self
            .command_inbox
            .clone()
            .ok_or(LoopControllerError::CommandInboxRequired)?;
        let result = poller.poll_many(max_commands)?;
        for command in &result.commands {
            inbox.submit(command.clone())?;
        }
        Ok(result)
    }

    /// Drains at most `max_commands`, stages those commands in the inbox, then
    /// applies all pending commands at the controller's existing safe boundary.
    pub fn poll_and_apply_commands<R>(
        &mut self,
        poller: &mut CommandPoller<R>,
        max_commands: usize,
    ) -> Result<CommandApplyResult, LoopControllerError>
    where
        R: NonBlockingCommandReader,
    {
        let inbox = self
            .command_inbox
            .clone()
            .ok_or(LoopControllerError::CommandInboxRequired)?;
        let tick = RuntimeTick::run(poller, max_commands, |command| {
            inbox.submit(command.clone()).map(|_| ())
        })
        .map_err(|error| match error {
            RuntimeTickError::Poll(error) => LoopControllerError::UserCommandInbox(error),
            RuntimeTickError::SafeBoundary { source, .. } => {
                LoopControllerError::UserCommandInbox(source)
            }
        })?;
        let counts = self.apply_pending_commands()?;
        Ok(CommandApplyResult {
            commands: tick.commands,
            stop_reason: tick.stop_reason,
            submitted_count: tick.applied_count,
            applied_count: counts.applied_count,
            rejected_count: counts.rejected_count,
        })
    }

    /// Capture private state at a quiescent host boundary, without resume authority.
    pub fn capture_recovery_input(
        &mut self,
        paths: &crate::recovery_input::RecoveryInputPaths,
    ) -> Result<crate::recovery_input::RecoveryInput, crate::recovery_input::RecoveryInputError>
    {
        use crate::recovery_input::{
            RecoveryInput, RecoveryInputError, RecoveryPlanState, RecoveryState,
        };
        if !paths.matches_events(self.event_log.path())
            || paths.commands().is_some_and(|path| {
                self.command_inbox
                    .as_ref()
                    .is_none_or(|inbox| inbox.path() != path)
            })
            || paths.approvals().is_some_and(|path| {
                self.approval_store
                    .as_ref()
                    .is_none_or(|store| store.path() != path)
            })
        {
            return Err(RecoveryInputError::InvalidRecord);
        }
        let mut task_run = self.task_run.clone();
        task_run.budget = self.budget.clone();
        let plan = self.plan_execution.as_ref().map(|plan| RecoveryPlanState {
            schema_version: 1,
            plan_id: plan.plan_revision.plan_id.clone(),
            plan_revision: plan.plan_revision.revision,
            goal_revision: plan.plan_revision.goal_revision,
            stage: plan.stage,
            object_version: plan.object_version,
        });
        RecoveryInput::capture(
            RecoveryState {
                goal: self.goal.clone(),
                loop_run: self.loop_run.clone(),
                task_run,
                next_step_no: self.next_step_no,
                no_progress: self.no_progress.clone(),
                strategy: self.strategy.clone(),
                strategy_revision: self.strategy_revision,
                plan,
            },
            paths,
        )
    }

    pub fn run_observation(
        &mut self,
        step_id: impl Into<String>,
        observation: impl Into<String>,
    ) -> Result<LoopStep, LoopControllerError> {
        self.prepare_step_action()?;
        if let Err(kind) = self.budget.consume_step() {
            append_loop_event(
                &mut self.event_log,
                &self.goal,
                &self.loop_run,
                "loop_budget_exhausted",
                &format!("{}:budget:step", self.loop_run.loop_run_id),
                json!({"budget_kind": format!("{kind:?}")}),
                self.task_run.current_attempt_id.clone(),
            )?;
            return Err(LoopControllerError::BudgetExhausted(kind));
        }
        self.sync_task_run_budget();
        if self.observation.is_some() {
            self.record_step_charge(None)?;
        }
        let mut step = LoopStep::new(
            step_id,
            self.loop_run.loop_run_id.clone(),
            self.next_step_no,
            "observe",
        );
        self.next_step_no += 1;
        let mut start_audited = false;
        let result = (|| {
            append_step_event(
                &mut self.event_log,
                &self.goal,
                &self.loop_run,
                &step,
                "step_started",
                &format!("{}:started", step.step_id),
                json!({"phase": step.phase, "step_no": step.step_no}),
                self.task_run.current_attempt_id.clone(),
            )?;
            start_audited = true;
            self.report_progress(
                ProgressSubject::Step,
                step.step_id.clone(),
                ProgressStatus::Started,
                Some("step started"),
                None,
            )?;
            let observation = redact_audit_text(&observation.into());
            // An append error can follow a completed write. Mark completion
            // before appending so failure cleanup never contradicts its bytes.
            step.complete(observation.clone());
            append_step_event(
                &mut self.event_log,
                &self.goal,
                &self.loop_run,
                &step,
                "step_completed",
                &format!("{}:completed", step.step_id),
                json!({"summary": observation}),
                self.task_run.current_attempt_id.clone(),
            )?;
            self.report_progress(
                ProgressSubject::Step,
                step.step_id.clone(),
                ProgressStatus::Completed,
                Some("step completed"),
                None,
            )
        })();
        if let Err(error) = result {
            if let Err(close_error) = self.close_failed_observation(&mut step, start_audited) {
                if self.observation.is_some() {
                    return Err(LoopControllerError::ObservationAndCloseFailed {
                        original_error: Box::new(error),
                        close_error: Box::new(close_error),
                    });
                }
                return Err(close_error);
            }
            return Err(error);
        }
        Ok(step)
    }

    fn close_failed_observation(
        &mut self,
        step: &mut LoopStep,
        start_audited: bool,
    ) -> Result<(), LoopControllerError> {
        // Seal state before further I/O so an unwritable audit cannot leave
        // this run executable. Completed steps keep their audited outcome.
        self.close_failed_state("observation_step_failed")?;
        if !step.is_terminal() {
            step.fail("observation step failed");
            if start_audited {
                append_step_event(
                    &mut self.event_log,
                    &self.goal,
                    &self.loop_run,
                    step,
                    "step_failed",
                    &format!("{}:failed", step.step_id),
                    json!({"summary": step.summary}),
                    self.task_run.current_attempt_id.clone(),
                )?;
            }
        }
        self.append_failed_run("observation step failed")
    }

    fn record_attempt_verification(&mut self, status: &'static str) {
        self.last_verification = self
            .task_run
            .current_attempt_id
            .clone()
            .map(|id| (id, status));
    }

    pub fn complete(&mut self) -> Result<LoopRun, LoopControllerError> {
        self.complete_with_check(&|| Ok(()))
    }

    fn complete_with_check(
        &mut self,
        check: &CompletionCheck<'_>,
    ) -> Result<LoopRun, LoopControllerError> {
        self.complete_with_command_check(check, |_, _| Ok(()))
    }

    fn complete_with_check_disposition(
        &mut self,
        check: &CompletionCheck<'_>,
        disposition: CompletionDisposition,
    ) -> Result<LoopRun, LoopControllerError> {
        match disposition {
            CompletionDisposition::CompleteTask => self.complete_with_check(check),
            CompletionDisposition::HoldForReview => self.complete_holding_task_with_check(check),
            CompletionDisposition::CompleteChildAttempt => {
                self.complete_child_attempt_with_check(check)
            }
        }
    }

    fn complete_holding_task_with_check(
        &mut self,
        check: &CompletionCheck<'_>,
    ) -> Result<LoopRun, LoopControllerError> {
        self.prepare_action_with_command_check(None, |_, _| Ok(()))?;
        if let Some(plan) = &self.plan_execution {
            if plan.stage != PlanExecutionStage::Completed {
                return Err(LoopControllerError::PlanNotCompleted(plan.stage));
            }
        }
        // Pending commands and their progress callbacks must precede the final check.
        check()?;
        let attempt_id = self
            .current_attempt_id()
            .ok_or_else(|| AttemptLineageError::AttemptNotFound("current_attempt_id".into()))?
            .to_owned();
        let evidence_refs = self
            .task_run
            .attempt(&attempt_id)
            .map(|attempt| attempt.evidence_refs.clone())
            .unwrap_or_default();
        // The attempt ends for human review, but the root TaskRun remains running
        // so a later explicitly authorized phase can start a child Attempt.
        self.task_run.finish_attempt(
            &attempt_id,
            AttemptStatus::WaitingHuman,
            "not_run",
            Vec::new(),
            evidence_refs,
        )?;
        self.loop_run.complete();
        append_loop_event(
            &mut self.event_log,
            &self.goal,
            &self.loop_run,
            "loop_completed",
            &format!("{}:completed", self.loop_run.loop_run_id),
            json!({"status": "completed"}),
            self.task_run.current_attempt_id.clone(),
        )?;
        self.report_held_terminal(ProgressStatus::Completed, "loop completed")?;
        Ok(self.loop_run.clone())
    }

    fn complete_child_attempt_with_check(
        &mut self,
        check: &CompletionCheck<'_>,
    ) -> Result<LoopRun, LoopControllerError> {
        self.prepare_action_with_command_check(None, |_, _| Ok(()))?;
        if let Some(plan) = &self.plan_execution {
            if plan.stage != PlanExecutionStage::Completed {
                return Err(LoopControllerError::PlanNotCompleted(plan.stage));
            }
        }
        // Pending commands and their progress callbacks must precede the final check.
        check()?;
        let attempt_id = self
            .current_attempt_id()
            .ok_or_else(|| AttemptLineageError::AttemptNotFound("current_attempt_id".into()))?
            .to_owned();
        let evidence_refs = self
            .task_run
            .attempt(&attempt_id)
            .map(|attempt| attempt.evidence_refs.clone())
            .unwrap_or_default();
        // A held child Attempt can succeed without a root terminal event; the
        // root stays Running so an explicit continuation can start Attempt N+1.
        self.task_run.finish_attempt(
            &attempt_id,
            AttemptStatus::Succeeded,
            "not_run",
            Vec::new(),
            evidence_refs,
        )?;
        self.loop_run.complete();
        append_loop_event(
            &mut self.event_log,
            &self.goal,
            &self.loop_run,
            "loop_completed",
            &format!("{}:completed", self.loop_run.loop_run_id),
            json!({"status": "completed"}),
            self.task_run.current_attempt_id.clone(),
        )?;
        self.report_held_terminal(ProgressStatus::Completed, "loop completed")?;
        Ok(self.loop_run.clone())
    }

    fn complete_with_command_check(
        &mut self,
        check: &CompletionCheck<'_>,
        command_check: impl FnOnce(
            &Self,
            &[crate::user_command_inbox::UserCommandEntry],
        ) -> Result<(), LoopControllerError>,
    ) -> Result<LoopRun, LoopControllerError> {
        self.prepare_action_with_command_check(None, command_check)?;
        if let Some(plan) = &self.plan_execution {
            if plan.stage != PlanExecutionStage::Completed {
                return Err(LoopControllerError::PlanNotCompleted(plan.stage));
            }
        }
        // Pending commands and their progress callbacks must precede the final check.
        check()?;
        let attempt_id = self
            .current_attempt_id()
            .ok_or_else(|| AttemptLineageError::AttemptNotFound("current_attempt_id".into()))?
            .to_owned();
        let evidence_refs = self
            .task_run
            .attempt(&attempt_id)
            .map(|attempt| attempt.evidence_refs.clone())
            .unwrap_or_default();
        let verification_status = self
            .last_verification
            .as_ref()
            .filter(|(id, _)| id == &attempt_id)
            .map_or("not_run", |(_, status)| *status);
        self.finish_task_run(
            &attempt_id,
            AttemptStatus::Succeeded,
            TaskRunStatus::Succeeded,
            verification_status,
            Vec::new(),
            evidence_refs,
        )?;
        self.loop_run.complete();
        append_loop_event(
            &mut self.event_log,
            &self.goal,
            &self.loop_run,
            "loop_completed",
            &format!("{}:completed", self.loop_run.loop_run_id),
            json!({"status": "completed"}),
            self.task_run.current_attempt_id.clone(),
        )?;
        self.report_terminal(ProgressStatus::Completed, "loop completed", None)?;
        Ok(self.loop_run.clone())
    }

    // The loop event is durable first. With token accounting enabled the
    // terminal report can still block the budget before the attempt closes.
    fn report_terminal(
        &mut self,
        status: ProgressStatus,
        summary: &str,
        failure_id: Option<String>,
    ) -> Result<(), LoopControllerError> {
        let settle_after_report =
            self.observation.is_some() && self.task_run.reported_token_budget.is_some();
        if self.observation.is_some() && !settle_after_report {
            self.record_observation_result(failure_id.clone())?;
        }
        let report = self.report_progress(
            ProgressSubject::Loop,
            self.loop_run.loop_run_id.clone(),
            status,
            Some(summary),
            None,
        );
        if settle_after_report {
            if let Err(close_error) = self.record_observation_result(failure_id) {
                return Err(match report {
                    Ok(()) => close_error,
                    Err(original_error) => LoopControllerError::ObservationAndCloseFailed {
                        original_error: Box::new(original_error),
                        close_error: Box::new(close_error),
                    },
                });
            }
        }
        report
    }

    // Hold completion records the attempt terminal state but never a TaskRun
    // terminal event. Token settlement ordering matches report_terminal.
    fn report_held_terminal(
        &mut self,
        status: ProgressStatus,
        summary: &str,
    ) -> Result<(), LoopControllerError> {
        let settle_after_report =
            self.observation.is_some() && self.task_run.reported_token_budget.is_some();
        if self.observation.is_some() && !settle_after_report {
            self.record_observation_hold()?;
        }
        let report = self.report_progress(
            ProgressSubject::Loop,
            self.loop_run.loop_run_id.clone(),
            status,
            Some(summary),
            None,
        );
        if settle_after_report {
            if let Err(close_error) = self.record_observation_hold() {
                return Err(match report {
                    Ok(()) => close_error,
                    Err(original_error) => LoopControllerError::ObservationAndCloseFailed {
                        original_error: Box::new(original_error),
                        close_error: Box::new(close_error),
                    },
                });
            }
        }
        report
    }

    pub fn fail(&mut self, summary: impl Into<String>) -> Result<LoopRun, LoopControllerError> {
        self.prepare_action()?;
        let summary = summary.into();
        let attempt_id = self
            .current_attempt_id()
            .ok_or_else(|| AttemptLineageError::AttemptNotFound("current_attempt_id".into()))?
            .to_owned();
        let event_id = format!("{}:failed", self.loop_run.loop_run_id);
        let mut evidence = if self.observation.is_some() {
            self.task_run
                .attempt(&attempt_id)
                .ok_or_else(|| AttemptLineageError::AttemptNotFound(attempt_id.clone()))?
                .evidence_refs
                .clone()
        } else {
            Vec::new()
        };
        evidence.push(event_id.clone());
        let verification = if self.observation.is_some() {
            self.last_verification
                .as_ref()
                .filter(|(id, _)| id == &attempt_id)
                .map_or("not_run", |(_, status)| *status)
        } else {
            "failed"
        };
        self.finish_task_run(
            &attempt_id,
            AttemptStatus::Failed,
            TaskRunStatus::Failed,
            verification,
            Vec::new(),
            evidence,
        )?;
        self.loop_run.status = LoopStatus::Failed;
        self.loop_run.object_version += 1;
        self.loop_run.finished_at = Some(chrono::Utc::now().to_rfc3339());
        let (stored_id, _) = self.append_model_event_with_id(
            "loop_failed",
            &event_id,
            json!({"status": "failed", "summary": summary}),
        )?;
        self.report_terminal(ProgressStatus::Failed, "loop failed", Some(stored_id))?;
        Ok(self.loop_run.clone())
    }

    pub fn run_model_step<A: ModelAdapter + ?Sized>(
        &mut self,
        adapter: &A,
        model_id: impl Into<String>,
        step_id: impl Into<String>,
        observation: impl Into<String>,
    ) -> Result<ModelDecision, LoopControllerError> {
        self.run_model_step_with_route(adapter, model_id, step_id, observation, None)
    }

    pub fn run_model_step_with_action<A: ModelAdapter + ?Sized>(
        &mut self,
        adapter: &A,
        runtime: &ModelActionRuntime<'_>,
        model_id: impl Into<String>,
        step_id: impl Into<String>,
        observation: impl Into<String>,
    ) -> Result<ModelDecision, LoopControllerError> {
        self.run_model_step_with_route_and_action(
            model_id,
            step_id,
            observation,
            None,
            Some(runtime),
            true,
            |request| adapter.complete_with_action(request),
        )
    }

    /// Continue a model step from a local tool result.
    ///
    /// The raw `ToolCallOutput` remains available to the trusted local caller,
    /// but only its redacted copy is serialized into the next model
    /// observation. Redaction failures stop before any adapter call.
    pub fn run_model_step_with_tool_output<A: ModelAdapter + ?Sized>(
        &mut self,
        adapter: &A,
        runtime: &ModelActionRuntime<'_>,
        model_id: impl Into<String>,
        step_id: impl Into<String>,
        output: &ToolCallOutput,
    ) -> Result<ModelDecision, LoopControllerError> {
        let observation = build_model_tool_observation(None, None, output, None)?;
        self.run_model_step_with_action(adapter, runtime, model_id, step_id, observation)
    }

    /// Continue a model step with both an action result and its verification
    /// result. Both outputs are independently redacted and the combined JSON
    /// context is bounded before any adapter call.
    #[allow(clippy::too_many_arguments)]
    pub fn run_model_step_with_tool_results<A: ModelAdapter + ?Sized>(
        &mut self,
        adapter: &A,
        runtime: &ModelActionRuntime<'_>,
        model_id: impl Into<String>,
        step_id: impl Into<String>,
        action_id: &str,
        tool_id: &str,
        action_output: &ToolCallOutput,
        verification_output: &ToolCallOutput,
    ) -> Result<ModelDecision, LoopControllerError> {
        let observation = build_model_tool_observation(
            Some(action_id),
            Some(tool_id),
            action_output,
            Some(verification_output),
        )?;
        self.run_model_step_with_action(adapter, runtime, model_id, step_id, observation)
    }

    /// Execute a resolved provider call and persist its audit record before
    /// publishing completion events. This path is intentionally separate from
    /// the legacy fixture adapter path, which has no resolved prompt or wire hash.
    pub fn run_resolved_model_step<A: ResolvedModelAdapter + ?Sized>(
        &mut self,
        adapter: &A,
        request: ModelRequest,
        pack: &ResolvedPromptPack,
        route: &RouteDecision,
        step_id: impl Into<String>,
    ) -> Result<ModelDecision, LoopControllerError> {
        self.run_resolved_model_step_internal(adapter, request, pack, route, step_id, None, true)
            .map(|outcome| outcome.decision)
    }

    /// Only the bounded observation runner may create one retry. No action runtime
    /// is supplied, so a returned tool proposal cannot be executed or replayed.
    pub(crate) fn run_resolved_observation_retry<A: ResolvedModelAdapter + ?Sized>(
        &mut self,
        adapter: &A,
        request: ModelRequest,
        pack: &ResolvedPromptPack,
        route: &RouteDecision,
        step_id: String,
        gap: crate::provider_recovery::RecoveryGap,
    ) -> Result<ModelDecision, LoopControllerError> {
        self.prepare_step_action()?;
        if self.task_run.budget.model_calls_used != 1
            || self.task_run.budget.tool_calls_used != 0
            || self.task_run.attempts.len() != 1
        {
            return Err(ModelAdapterError::ResolvedBindingMismatch {
                field: "observation_recovery_boundary",
            }
            .into());
        }
        let parent = self
            .task_run
            .current_attempt_id
            .clone()
            .ok_or_else(|| AttemptLineageError::AttemptNotFound("current_attempt_id".into()))?;
        let attempt_no = self
            .start_observation_child(&parent, observation::ChildRun::Recovery, pack, route)?
            .attempt_no;
        self.append_model_event(
            "model_recovery_planned",
            &format!("{step_id}:recovery"),
            json!({"gap":gap.code(),"parent_attempt_id":parent,"attempt_no":attempt_no,
                "route_decision_id":route.route_decision_id}),
        )?;
        self.run_resolved_model_step_internal(adapter, request, pack, route, step_id, None, false)
            .map(|outcome| outcome.decision)
    }

    /// Opt-in, pure-model effect upgrade; the existing fallback path is unchanged.
    pub fn run_resolved_upgrade_model_step<E, F>(
        &mut self,
        candidate: crate::runtime_config::EffectBoundResolvedCandidate,
        step_id: impl Into<String>,
        evaluate: E,
        resolve_upgrade: F,
    ) -> Result<ModelDecision, LoopControllerError>
    where
        E: FnMut(&crate::model_adapter::ModelResponse) -> QualityObservation,
        F: FnOnce(
            &RouteDecision,
            EffectLevel,
        ) -> Result<
            crate::runtime_config::EffectBoundResolvedCandidate,
            LoopControllerError,
        >,
    {
        // Approval, pause and terminal rejections precede the fail-closed
        // invocation boundary; they must not turn a waiting run into failure.
        self.prepare_action()?;
        let result = self.run_resolved_upgrade_model_step_inner(
            candidate,
            step_id.into(),
            evaluate,
            resolve_upgrade,
        );
        if let Err(error) = result {
            // State closure precedes the loop_failed append, so an audit or
            // progress failure cannot leave another invocation able to send.
            let close = self.close_failed_routed_run();
            if matches!(
                error,
                LoopControllerError::StopConditionAuditFailed { .. }
                    | LoopControllerError::UpgradeSecurityBlocked { .. }
            ) {
                return Err(Self::with_stop_audit_error(error, close));
            }
            close?;
            return Err(error);
        }
        result
    }

    fn run_resolved_upgrade_model_step_inner<E, F>(
        &mut self,
        candidate: crate::runtime_config::EffectBoundResolvedCandidate,
        step_id: String,
        mut evaluate: E,
        resolve_upgrade: F,
    ) -> Result<ModelDecision, LoopControllerError>
    where
        E: FnMut(&crate::model_adapter::ModelResponse) -> QualityObservation,
        F: FnOnce(
            &RouteDecision,
            EffectLevel,
        ) -> Result<
            crate::runtime_config::EffectBoundResolvedCandidate,
            LoopControllerError,
        >,
    {
        if candidate.route.task_id != self.task_run.task_id
            || candidate.pack.metadata().task_id != self.task_run.task_id
            || candidate.request.goal_id != self.goal.goal_id
            || candidate.request.loop_run_id != self.loop_run.loop_run_id
            || candidate.request.objective != self.goal.objective
            || candidate.pack.objective() != self.goal.objective
        {
            return Err(LoopControllerError::ModelAdapter(
                ModelAdapterError::ResolvedBindingMismatch {
                    field: "upgrade_controller_identity",
                },
            ));
        }
        if !self.goal.allowed_models.is_empty()
            && !self
                .goal
                .allowed_models
                .contains(&candidate.request.model_id)
        {
            return Err(LoopControllerError::ModelAdapter(
                ModelAdapterError::ResolvedBindingMismatch {
                    field: "upgrade_model_not_allowed",
                },
            ));
        }
        if self
            .task_run
            .attempts
            .iter()
            .any(|attempt| attempt.reason == AttemptReason::Upgrade)
        {
            return Err(LoopControllerError::ModelAdapter(
                ModelAdapterError::ResolvedBindingMismatch {
                    field: "upgrade_already_used",
                },
            ));
        }
        if candidate.level != candidate.binding.selected_level {
            return Err(LoopControllerError::ModelAdapter(
                ModelAdapterError::ResolvedBindingMismatch {
                    field: "initial_effect_level",
                },
            ));
        }
        self.record_effect_route(&candidate.route, &candidate.pack)?;
        let first = self.run_resolved_model_step_controlled(
            candidate.adapter.as_ref(),
            candidate.request.clone(),
            &candidate.pack,
            &candidate.route,
            step_id.clone(),
            None,
            true,
            false,
        )?;
        if !candidate.automatic_upgrade || first.decision == ModelDecision::RequestHuman {
            if first.decision == ModelDecision::CompleteLoop {
                self.complete()?;
            }
            return Ok(first.decision);
        }
        let observation = evaluate(&first.response);
        let assessment = self.assess_upgrade_host_quality(
            &step_id,
            &candidate.route.route_decision_id,
            observation,
        )?;
        if matches!(
            assessment.status,
            QualityStatus::Verified | QualityStatus::Acceptable
        ) {
            if first.decision == ModelDecision::CompleteLoop {
                self.complete()?;
            }
            return Ok(first.decision);
        }
        if assessment.status != QualityStatus::NeedsUpgrade
            || !matches!(
                assessment.signal,
                QualitySignal::LowQuality | QualitySignal::NoProgress
            )
        {
            self.append_model_event(
                "model_adaptation_stopped",
                &format!("{step_id}:upgrade_quality_stopped"),
                json!({
                    "route_decision_id": candidate.route.route_decision_id,
                    "step_id": step_id,
                    "action": "stop",
                    "reason": "quality_status_not_upgradeable",
                    "status": assessment.status,
                    "signal": assessment.signal,
                }),
            )?;
            return Err(LoopControllerError::ModelAdapter(
                ModelAdapterError::ResolvedBindingMismatch {
                    field: "upgrade_quality_not_accepted",
                },
            ));
        }
        for (used, maximum, kind) in [
            (
                self.budget.steps_used,
                self.budget.max_steps,
                BudgetKind::Steps,
            ),
            (
                self.budget.model_calls_used,
                self.budget.max_model_calls,
                BudgetKind::ModelCalls,
            ),
            (
                self.budget.attempts_used,
                self.budget.max_attempts,
                BudgetKind::Attempts,
            ),
        ] {
            if used >= maximum {
                self.append_model_event(
                    "model_adaptation_stopped",
                    &format!("{step_id}:upgrade_budget_exhausted"),
                    json!({
                        "route_decision_id": candidate.route.route_decision_id,
                        "step_id": step_id,
                        "action": "stop",
                        "reason": "budget_exhausted",
                        "budget_kind": format!("{kind:?}"),
                        "signal": assessment.signal,
                    }),
                )?;
                return Err(LoopControllerError::BudgetExhausted(kind));
            }
        }
        let target = candidate
            .level
            .next()
            .filter(|target| *target <= candidate.binding.maximum_level)
            .ok_or(LoopControllerError::ModelAdapter(
                ModelAdapterError::ResolvedBindingMismatch {
                    field: "upgrade_effect_limit",
                },
            ))?;
        let mut child_route = candidate.route.clone();
        child_route.route_decision_id = format!("{}:upgrade:1", candidate.route.route_decision_id);
        let child = resolve_upgrade(&child_route, target).and_then(|child| {
            validate_effect_upgrade_candidate(&candidate, &child, &child_route, target)?;
            Ok(child)
        });
        let mut child = child?;
        let parent_id = self
            .task_run
            .current_attempt_id
            .clone()
            .ok_or_else(|| AttemptLineageError::AttemptNotFound("current_attempt_id".into()))?;
        let parent = self
            .task_run
            .attempt(&parent_id)
            .ok_or_else(|| AttemptLineageError::AttemptNotFound(parent_id.clone()))?;
        let parent_refs = parent.evidence_refs.clone();
        let parent_artifacts = parent.artifact_refs.clone();
        self.task_run.finish_attempt(
            &parent_id,
            AttemptStatus::Failed,
            "host_quality_needs_upgrade",
            parent_artifacts,
            parent_refs.clone(),
        )?;
        let attempt = self.task_run.start_attempt(
            format!("{}:attempt:upgrade:1", self.loop_run.loop_run_id),
            AttemptReason::Upgrade,
            Some(parent_id),
        )?;
        if let Some(child_attempt) = self
            .task_run
            .attempts
            .iter_mut()
            .find(|item| item.attempt_id == attempt.attempt_id)
        {
            child_attempt.evidence_refs = parent_refs;
        }
        self.budget = self.task_run.budget.clone();
        self.record_effect_route(&child.route, &child.pack)?;
        self.append_model_event(
            "model_effect_upgraded",
            &format!("{step_id}:upgrade:1"),
            json!({"from_effect_level": candidate.level, "to_effect_level": target,
                "from_route_decision_id": candidate.route.route_decision_id,
                "to_route_decision_id": child.route.route_decision_id,
                "attempt_no": attempt.attempt_no, "signal": assessment.signal}),
        )?;
        let child_step = format!("{step_id}:upgrade:1");
        child.request.step_id = child_step.clone();
        let outcome = self.run_resolved_model_step_controlled(
            child.adapter.as_ref(),
            child.request,
            &child.pack,
            &child.route,
            child_step.clone(),
            None,
            false,
            false,
        )?;
        if outcome.decision == ModelDecision::RequestHuman {
            return Ok(outcome.decision);
        }
        let assessment = self.assess_upgrade_host_quality(
            &child_step,
            &child.route.route_decision_id,
            evaluate(&outcome.response),
        )?;
        if !matches!(
            assessment.status,
            QualityStatus::Verified | QualityStatus::Acceptable
        ) {
            self.append_model_event(
                "model_adaptation_stopped",
                &format!("{child_step}:upgrade_exhausted"),
                json!({"route_decision_id": child.route.route_decision_id,
                    "step_id": child_step,
                    "action": "stop", "reason": "upgrade_exhausted",
                    "status": assessment.status, "signal": assessment.signal}),
            )?;
            return Err(LoopControllerError::ModelAdapter(
                ModelAdapterError::ResolvedBindingMismatch {
                    field: "upgrade_exhausted",
                },
            ));
        }
        if outcome.decision == ModelDecision::CompleteLoop {
            self.complete()?;
        }
        Ok(outcome.decision)
    }

    /// Run a resolved route with a bounded, sequential provider fallback.
    /// Each candidate is resolved independently, and fallback is entered only
    /// for retryable provider-invocation failures before any model action.
    pub fn run_resolved_routed_model_step<F>(
        &mut self,
        route: &RouteDecision,
        step_id: impl Into<String>,
        resolve_candidate: F,
    ) -> Result<ModelDecision, LoopControllerError>
    where
        F: FnMut(&RouteDecision, &str) -> Result<ResolvedProviderCandidate, LoopControllerError>,
    {
        let step_id = step_id.into();
        let mut run_step = |controller: &mut ReadOnlyLoopController,
                            candidate: ResolvedProviderCandidate,
                            step_id: &str,
                            check_no_progress: bool| {
            controller.run_resolved_model_step_internal(
                candidate.adapter.as_ref(),
                candidate.request,
                &candidate.pack,
                &candidate.route,
                step_id,
                None,
                check_no_progress,
            )
        };
        run_resolved_routed_model_step_with(self, route, &step_id, resolve_candidate, &mut run_step)
            .map(|outcome| outcome.decision)
    }

    /// Like `run_resolved_routed_model_step`, but every candidate uses the same
    /// guarded adapter and the fallback step may perform one bounded Markdown
    /// workspace edit. The resolver still supplies a distinct request, prompt
    /// pack and route for each model.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn run_resolved_routed_model_step_with_checked_workspace_edit<
        A: ResolvedModelAdapter + ?Sized,
        F,
    >(
        &mut self,
        adapter: &A,
        route: &RouteDecision,
        step_id: impl Into<String>,
        runtime: &WorkspaceEditActionRuntime<'_>,
        write_check: Option<&dyn Fn() -> Result<(), LoopControllerError>>,
        resolve_candidate: F,
    ) -> Result<ModelDecision, LoopControllerError>
    where
        F: FnMut(&RouteDecision, &str) -> Result<ResolvedProviderStep, LoopControllerError>,
    {
        let step_id = step_id.into();
        let mut run_step = |controller: &mut ReadOnlyLoopController,
                            target: ResolvedProviderStep,
                            step_id: &str,
                            check_no_progress: bool| {
            controller.run_resolved_model_step_internal(
                adapter,
                target.request,
                &target.pack,
                &target.route,
                step_id,
                Some(ResolvedModelActionRuntime::WorkspaceEdit(
                    runtime,
                    write_check,
                )),
                check_no_progress,
            )
        };
        run_resolved_routed_model_step_with(self, route, &step_id, resolve_candidate, &mut run_step)
            .map(|outcome| outcome.decision)
    }

    pub fn run_resolved_model_step_with_action<A: ResolvedModelAdapter + ?Sized>(
        &mut self,
        adapter: &A,
        request: ModelRequest,
        pack: &ResolvedPromptPack,
        route: &RouteDecision,
        runtime: &ModelActionRuntime<'_>,
        step_id: impl Into<String>,
    ) -> Result<ModelDecision, LoopControllerError> {
        self.run_resolved_model_step_internal(
            adapter,
            request,
            pack,
            route,
            step_id,
            Some(ResolvedModelActionRuntime::ReadOnly(
                runtime,
                ReadOnlyCompletion::default(),
            )),
            true,
        )
        .map(|outcome| outcome.decision)
    }

    /// Continue a resolved-provider run from already verified local tool
    /// results. The next prompt pack is derived immutably, after both outputs
    /// are redacted and bounded; the previous pack is never reused with a new
    /// observation.
    #[allow(clippy::too_many_arguments)]
    pub fn run_resolved_model_step_with_tool_results<A: ResolvedModelAdapter + ?Sized>(
        &mut self,
        adapter: &A,
        prior_request: ModelRequest,
        prior_pack: &ResolvedPromptPack,
        route: &RouteDecision,
        runtime: &ModelActionRuntime<'_>,
        action_id: &str,
        tool_id: &str,
        action_output: &ToolCallOutput,
        verification_output: &ToolCallOutput,
        step_id: impl Into<String>,
    ) -> Result<ModelDecision, LoopControllerError> {
        validate_resolved_request_binding(&prior_request, prior_pack, &self.goal, &self.loop_run)?;
        let action_id = validate_model_context_identifier(action_id, "action_id")?;
        let tool_id = validate_model_context_identifier(tool_id, "tool_id")?;
        let observation = build_model_tool_observation(
            Some(&action_id),
            Some(&tool_id),
            action_output,
            Some(verification_output),
        )?;
        let next_pack = prior_pack.next_step(observation)?;
        let step_id = step_id.into();
        let next_request = ModelRequest {
            model_id: next_pack.model_id().into(),
            goal_id: prior_request.goal_id,
            loop_run_id: prior_request.loop_run_id,
            step_id: step_id.clone(),
            objective: next_pack.objective().into(),
            observation: next_pack.observation().into(),
        };
        self.run_resolved_model_step_with_action(
            adapter,
            next_request,
            &next_pack,
            route,
            runtime,
            step_id,
        )
    }

    /// Run a bounded read-only resolved-provider loop. A subsequent provider
    /// call is made only when the previous model call returned a validated
    /// action that completed with verification output. Continue-without-action
    /// returns to the caller instead of spinning without new evidence.
    pub fn run_resolved_model_loop<A: ResolvedModelAdapter + ?Sized>(
        &mut self,
        adapter: &A,
        request: ModelRequest,
        pack: &ResolvedPromptPack,
        route: &RouteDecision,
        runtime: &ModelActionRuntime<'_>,
        max_iterations: u32,
    ) -> Result<ResolvedModelLoopOutcome, LoopControllerError> {
        self.run_resolved_model_loop_with_completion_check(
            adapter,
            request,
            pack,
            route,
            runtime,
            max_iterations,
            ReadOnlyCompletion::default(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn run_resolved_model_loop_with_completion_check<
        A: ResolvedModelAdapter + ?Sized,
    >(
        &mut self,
        adapter: &A,
        request: ModelRequest,
        pack: &ResolvedPromptPack,
        route: &RouteDecision,
        runtime: &ModelActionRuntime<'_>,
        max_iterations: u32,
        completion: ReadOnlyCompletion<'_>,
    ) -> Result<ResolvedModelLoopOutcome, LoopControllerError> {
        validate_resolved_request_binding(&request, pack, &self.goal, &self.loop_run)?;
        if max_iterations == 0 {
            return Err(self.finish_resolved_iteration_limit(
                0,
                &request.step_id,
                &pack.metadata().prompt_pack_id,
            ));
        }
        let base_step_id = request.step_id.clone();
        let mut current_request = request;
        let mut current_pack = pack.clone();
        let mut last_step_id = base_step_id.clone();
        let mut last_prompt_pack_id = current_pack.metadata().prompt_pack_id.clone();

        for iteration in 0..max_iterations {
            let step_id = current_request.step_id.clone();
            last_step_id = step_id.clone();
            last_prompt_pack_id = current_pack.metadata().prompt_pack_id.clone();
            let outcome = match self.run_resolved_model_step_internal(
                adapter,
                current_request.clone(),
                &current_pack,
                route,
                step_id.clone(),
                Some(ResolvedModelActionRuntime::ReadOnly(runtime, completion)),
                true,
            ) {
                Ok(outcome) => outcome,
                Err(error) => {
                    if matches!(
                        &error,
                        LoopControllerError::BudgetExhausted(_)
                            | LoopControllerError::Paused
                            | LoopControllerError::Terminal
                            | LoopControllerError::StrategyApprovalRequired { .. }
                    ) {
                        let audit = self.evaluate_stop_condition().map(|_| ());
                        return Err(Self::with_stop_audit_error(error, audit));
                    }
                    return Err(error);
                }
            };
            match (outcome.decision, outcome.action_execution) {
                (decision @ ModelDecision::CompleteLoop, _)
                | (decision @ ModelDecision::RequestHuman, _) => {
                    let stop_reason = if decision == ModelDecision::CompleteLoop {
                        let _ = self.evaluate_stop_condition()?;
                        ResolvedModelLoopStopReason::CompleteLoop
                    } else {
                        self.record_stop_condition(LoopStopCondition::HumanRequired)?;
                        ResolvedModelLoopStopReason::RequestHuman
                    };
                    self.append_resolved_loop_stopped(
                        &step_id,
                        &current_pack,
                        iteration + 1,
                        stop_reason,
                    )?;
                    if stop_reason == ResolvedModelLoopStopReason::RequestHuman {
                        self.report_progress(
                            ProgressSubject::Loop,
                            self.loop_run.loop_run_id.clone(),
                            ProgressStatus::Progress,
                            Some("bounded resolved loop stopped: request human"),
                            None,
                        )?;
                    }
                    return Ok(ResolvedModelLoopOutcome {
                        decision,
                        iterations: iteration + 1,
                        last_step_id: step_id,
                        last_prompt_pack_id: current_pack.metadata().prompt_pack_id.clone(),
                        stop_reason,
                    });
                }
                (ModelDecision::ContinueObservation, None) => {
                    let stop_reason = ResolvedModelLoopStopReason::ContinueObservationWithoutAction;
                    self.append_resolved_loop_stopped(
                        &step_id,
                        &current_pack,
                        iteration + 1,
                        stop_reason,
                    )?;
                    self.report_progress(
                        ProgressSubject::Loop,
                        self.loop_run.loop_run_id.clone(),
                        ProgressStatus::Progress,
                        Some("bounded resolved loop stopped: no verified action"),
                        None,
                    )?;
                    return Ok(ResolvedModelLoopOutcome {
                        decision: ModelDecision::ContinueObservation,
                        iterations: iteration + 1,
                        last_step_id: step_id,
                        last_prompt_pack_id: current_pack.metadata().prompt_pack_id.clone(),
                        stop_reason,
                    });
                }
                (ModelDecision::ContinueObservation, Some(execution)) => {
                    if self.observation.is_some() && iteration + 1 < max_iterations {
                        self.checkpoint_observation_step()?;
                    }
                    let action_id =
                        validate_model_context_identifier(&execution.action_id, "action_id")?;
                    let tool_id = validate_model_context_identifier(&execution.tool_id, "tool_id")?;
                    let observation = build_model_tool_observation(
                        Some(&action_id),
                        Some(&tool_id),
                        &execution.action_output,
                        Some(&execution.verification_output),
                    )?;
                    let next_pack = current_pack.next_step(observation.clone())?;
                    current_request = ModelRequest {
                        model_id: next_pack.model_id().into(),
                        goal_id: self.goal.goal_id.clone(),
                        loop_run_id: self.loop_run.loop_run_id.clone(),
                        step_id: resolved_loop_step_id(&base_step_id, iteration + 2),
                        objective: next_pack.objective().into(),
                        observation: next_pack.observation().into(),
                    };
                    current_pack = next_pack;
                }
            }
        }

        Err(self.finish_resolved_iteration_limit(
            max_iterations,
            &last_step_id,
            &last_prompt_pack_id,
        ))
    }

    fn finish_resolved_iteration_limit(
        &mut self,
        max_iterations: u32,
        last_step_id: &str,
        last_prompt_pack_id: &str,
    ) -> LoopControllerError {
        let audit =
            self.audit_resolved_iteration_limit(max_iterations, last_step_id, last_prompt_pack_id);
        Self::with_stop_audit_error(
            LoopControllerError::BudgetExhausted(BudgetKind::Steps),
            audit,
        )
    }

    fn audit_resolved_iteration_limit(
        &mut self,
        max_iterations: u32,
        last_step_id: &str,
        last_prompt_pack_id: &str,
    ) -> Result<(), LoopControllerError> {
        if max_iterations == 0 || self.evaluate_stop_condition()?.is_none() {
            // The caller's iteration limit can be lower than the shared step budget.
            self.record_stop_condition(LoopStopCondition::BudgetExhausted(BudgetKind::Steps))?;
        }
        self.append_model_event(
            "resolved_loop_budget_exhausted",
            &format!("{}:resolved_loop_budget", self.loop_run.loop_run_id),
            json!({"max_iterations": max_iterations}),
        )?;
        self.append_model_event(
            "resolved_loop_stopped",
            &format!("{}:resolved_loop_stopped", self.loop_run.loop_run_id),
            json!({
                "reason": "budget_exhausted",
                "iterations": max_iterations,
                "last_step_id": last_step_id,
                "last_prompt_pack_id": last_prompt_pack_id,
            }),
        )?;
        Ok(())
    }

    fn with_stop_audit_error(
        original_error: LoopControllerError,
        audit: Result<(), LoopControllerError>,
    ) -> LoopControllerError {
        match audit {
            Ok(()) => original_error,
            Err(audit_error) => LoopControllerError::StopConditionAuditFailed {
                original_error: Box::new(original_error),
                audit_error: Box::new(audit_error),
            },
        }
    }

    fn append_resolved_loop_stopped(
        &mut self,
        step_id: &str,
        pack: &ResolvedPromptPack,
        iterations: u32,
        reason: ResolvedModelLoopStopReason,
    ) -> Result<(), LoopControllerError> {
        self.append_model_event(
            "resolved_loop_stopped",
            &format!("{step_id}:resolved_loop_stopped"),
            json!({
                "reason": reason.as_str(),
                "iterations": iterations,
                "last_step_id": step_id,
                "last_prompt_pack_id": pack.metadata().prompt_pack_id,
            }),
        )
        .map(|_| ())
    }

    fn append_workspace_recovery_required(
        &mut self,
        step_id: &str,
        relative_path: &str,
        side_effect_refs: &[String],
        recovery_action: crate::audit_store::RecoveryAction,
    ) -> Result<(), LoopControllerError> {
        let snapshot_id = side_effect_refs
            .iter()
            .find_map(|value| value.strip_prefix("snapshot:"));
        self.append_model_event(
            "workspace_recovery_required",
            &format!("{step_id}:workspace_recovery_required"),
            json!({
                "recovery_action": recovery_action.to_string(),
                "side_effect_status": SideEffectAuditStatus::Uncertain.to_string(),
                "relative_path": relative_path,
                "snapshot_id": snapshot_id,
                "side_effect_refs": side_effect_refs,
            }),
        )
        .map(|_| ())
    }

    pub fn run_resolved_model_step_with_workspace_edit<A: ResolvedModelAdapter + ?Sized>(
        &mut self,
        adapter: &A,
        request: ModelRequest,
        pack: &ResolvedPromptPack,
        route: &RouteDecision,
        runtime: &WorkspaceEditActionRuntime<'_>,
        step_id: impl Into<String>,
    ) -> Result<ModelDecision, LoopControllerError> {
        self.run_resolved_model_step_with_checked_workspace_edit(
            adapter, request, pack, route, runtime, step_id, None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn run_resolved_model_step_with_checked_workspace_edit<
        A: ResolvedModelAdapter + ?Sized,
    >(
        &mut self,
        adapter: &A,
        request: ModelRequest,
        pack: &ResolvedPromptPack,
        route: &RouteDecision,
        runtime: &WorkspaceEditActionRuntime<'_>,
        step_id: impl Into<String>,
        write_check: Option<&dyn Fn() -> Result<(), LoopControllerError>>,
    ) -> Result<ModelDecision, LoopControllerError> {
        self.run_resolved_model_step_internal(
            adapter,
            request,
            pack,
            route,
            step_id,
            Some(ResolvedModelActionRuntime::WorkspaceEdit(
                runtime,
                write_check,
            )),
            true,
        )
        .map(|outcome| outcome.decision)
    }

    pub(crate) fn authorize_markdown_draft_correction(
        &mut self,
        route: &RouteDecision,
        switched: bool,
    ) -> Result<(), LoopControllerError> {
        let mut payload = json!({
            "correction_step": "step-2",
            "correction_route": {
                "route_decision_id": route.route_decision_id,
                "provider_id": route.selected_provider,
                "endpoint_id": route.selected_endpoint,
                "model_id": route.selected_model,
            },
        });
        if switched {
            payload["alternate_authorized"] = json!(true);
        }
        self.append_model_event(
            "markdown_draft_correction_authorized",
            "step-1:draft_correction_authorized",
            payload,
        )?;
        self.draft_switch = switched.then(|| (route.clone(), false));
        Ok(())
    }

    pub(crate) fn switch_markdown_draft_attempt(
        &mut self,
        route: &RouteDecision,
        pack: &ResolvedPromptPack,
    ) -> Result<(), LoopControllerError> {
        self.prepare_step_action()?;
        if !matches!(&self.draft_switch, Some((authorized, true)) if authorized == route)
            || route.task_id != self.loop_run.task_run_id
            || route.route_decision_id != pack.metadata().route_decision_id
            || route.task_id != pack.metadata().task_id
            || route.selected_model != pack.model_id()
            || route.selected_endpoint != pack.endpoint_id()
            || route.selected_provider != pack.provider_id()
            || (!self.goal.allowed_models.is_empty()
                && !self.goal.allowed_models.contains(&route.selected_model))
        {
            return Err(ModelAdapterError::ResolvedBindingMismatch {
                field: "draft_correction_route",
            }
            .into());
        }
        if route.approval_required {
            return Err(LoopControllerError::ModelApprovalRequired {
                route_decision_id: route.route_decision_id.clone(),
                audit_seq: None,
            });
        }
        // Only the actual second step charges step and model-call usage.
        let mut remaining = self.budget.clone();
        remaining
            .consume_step()
            .and_then(|_| remaining.consume_model_call())
            .map_err(LoopControllerError::BudgetExhausted)?;
        if remaining.consecutive_verification_failures
            >= remaining.max_consecutive_verification_failures
        {
            return Err(LoopControllerError::BudgetExhausted(
                BudgetKind::VerificationFailures,
            ));
        }
        if let Some(tokens) = &self.task_run.reported_token_budget {
            tokens.check_send(&format!("call-{}-step-2", self.loop_run.loop_run_id))?;
        }

        let parent = self
            .current_attempt_id()
            .ok_or_else(|| AttemptLineageError::AttemptNotFound("current_attempt_id".into()))?
            .to_owned();
        self.start_observation_child(&parent, observation::ChildRun::DraftCorrection, pack, route)?;
        self.append_model_event(
            "markdown_draft_attempt_switched",
            "step-2:draft_attempt_switched",
            json!({
                "parent_attempt_id": parent,
                "route_decision_id": route.route_decision_id,
            }),
        )?;
        self.draft_switch = None;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn run_markdown_draft<A: ResolvedModelAdapter + ?Sized>(
        &mut self,
        adapter: &A,
        request: ModelRequest,
        pack: &ResolvedPromptPack,
        route: &RouteDecision,
        runtime: &WorkspaceEditActionRuntime<'_>,
        step_id: &str,
        write_check: Option<&dyn Fn() -> Result<(), LoopControllerError>>,
    ) -> Result<ModelDecision, LoopControllerError> {
        if step_id == "step-2" && self.draft_switch.is_some() {
            return Err(ModelAdapterError::ResolvedBindingMismatch {
                field: "draft_attempt",
            }
            .into());
        }
        let result = self.run_resolved_model_step_internal(
            adapter,
            request,
            pack,
            route,
            step_id,
            Some(ResolvedModelActionRuntime::MarkdownDraft(
                runtime,
                write_check,
            )),
            // Draft correction is bounded by the shared step, model and verification budgets.
            false,
        );
        if step_id == "step-1"
            && matches!(
                result,
                Err(LoopControllerError::MarkdownDraftRejected { .. })
            )
        {
            // Only a fully recorded rejection can authorize the next proposal.
            if let Some((_, rejected)) = &mut self.draft_switch {
                *rejected = true;
                self.checkpoint_observation_retry()?;
            } else {
                self.checkpoint_observation_step()?;
            }
        }
        result.map(|outcome| outcome.decision)
    }

    /// Verify the edit and leave loop completion to the tool-free feedback step.
    pub(crate) fn run_markdown_for_feedback<A: ResolvedModelAdapter + ?Sized>(
        &mut self,
        adapter: &A,
        request: ModelRequest,
        pack: &ResolvedPromptPack,
        route: &RouteDecision,
        runtime: &WorkspaceEditActionRuntime<'_>,
        write_check: Option<&dyn Fn() -> Result<(), LoopControllerError>>,
    ) -> Result<bool, LoopControllerError> {
        self.append_model_event(
            "markdown_feedback_authorized",
            "step-1:feedback_authorized",
            json!({"feedback_step": "step-2"}),
        )?;
        let outcome = self.run_resolved_model_step_controlled(
            adapter,
            request,
            pack,
            route,
            "step-1",
            Some(ResolvedModelActionRuntime::WorkspaceEdit(
                runtime,
                write_check,
            )),
            true,
            false,
        )?;
        let (sequence, changed) = outcome.verified_edit.ok_or_else(|| {
            LoopControllerError::WorkspaceToolExecution(
                "missing passed Markdown verification sequence".into(),
            )
        })?;
        self.append_model_event(
            "markdown_feedback_ready",
            "step-1:feedback_ready",
            json!({"verification_sequence": sequence, "changed": changed}),
        )?;
        if self.observation.is_some() {
            self.checkpoint_observation_step()?;
        }
        self.no_progress.reset_after_progress();
        Ok(changed)
    }

    #[allow(clippy::too_many_arguments)]
    fn run_resolved_model_step_internal<A: ResolvedModelAdapter + ?Sized>(
        &mut self,
        adapter: &A,
        request: ModelRequest,
        pack: &ResolvedPromptPack,
        route: &RouteDecision,
        step_id: impl Into<String>,
        action_runtime: Option<ResolvedModelActionRuntime<'_>>,
        check_no_progress: bool,
    ) -> Result<ResolvedStepOutcome, LoopControllerError> {
        self.run_resolved_model_step_controlled(
            adapter,
            request,
            pack,
            route,
            step_id,
            action_runtime,
            check_no_progress,
            true,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn run_resolved_model_step_controlled<A: ResolvedModelAdapter + ?Sized>(
        &mut self,
        adapter: &A,
        request: ModelRequest,
        pack: &ResolvedPromptPack,
        route: &RouteDecision,
        step_id: impl Into<String>,
        action_runtime: Option<ResolvedModelActionRuntime<'_>>,
        check_no_progress: bool,
        complete_loop: bool,
    ) -> Result<ResolvedStepOutcome, LoopControllerError> {
        let result = self.run_resolved_model_step_controlled_inner(
            adapter,
            request,
            pack,
            route,
            step_id,
            action_runtime,
            check_no_progress,
            complete_loop,
        );
        if matches!(
            result,
            Err(LoopControllerError::EventLog(_)
                | LoopControllerError::EventEnvelope(_)
                | LoopControllerError::ModelCallStore(_)
                | LoopControllerError::StopConditionAuditFailed { .. }
                | LoopControllerError::ModelContract(_)
                | LoopControllerError::ToolCallStore(_)
                | LoopControllerError::AuditStore(_)
                | LoopControllerError::PolicyGate(_)
                | LoopControllerError::WorkspaceSnapshot(_)
                | LoopControllerError::WorkspaceSnapshotAuditUncertain { .. }
                | LoopControllerError::ModelCallAndProgressFailed { .. }
                | LoopControllerError::ProgressReport(_))
        ) {
            self.block_reported_token_budget_for_audit();
        }
        // Early audit failures and interrupted receipts bypass normal step reporting.
        self.finish_action_progress(result)
    }

    #[allow(clippy::too_many_arguments)]
    fn run_resolved_model_step_controlled_inner<A: ResolvedModelAdapter + ?Sized>(
        &mut self,
        adapter: &A,
        request: ModelRequest,
        pack: &ResolvedPromptPack,
        route: &RouteDecision,
        step_id: impl Into<String>,
        action_runtime: Option<ResolvedModelActionRuntime<'_>>,
        check_no_progress: bool,
        complete_loop: bool,
    ) -> Result<ResolvedStepOutcome, LoopControllerError> {
        let store = self
            .model_call_store
            .clone()
            .ok_or(LoopControllerError::ModelCallStoreRequired)?;
        route.validate()?;
        if !self.goal.allowed_models.is_empty()
            && [&request.model_id, &route.selected_model]
                .iter()
                .any(|model_id| !self.goal.allowed_models.contains(model_id))
        {
            return Err(ModelRouterError::NoCompatibleModels {
                task_id: route.task_id.clone(),
                reasons: "selected model is outside goal allowed_models".into(),
            }
            .into());
        }
        for (actual, expected, field) in [
            (
                route.route_decision_id.as_str(),
                pack.metadata().route_decision_id.as_str(),
                "route_decision_id",
            ),
            (
                route.task_id.as_str(),
                pack.metadata().task_id.as_str(),
                "task_id",
            ),
            (
                route.selected_provider.as_str(),
                pack.provider_id(),
                "provider_id",
            ),
            (
                route.selected_endpoint.as_str(),
                pack.endpoint_id(),
                "endpoint_id",
            ),
            (route.selected_model.as_str(), pack.model_id(), "model_id"),
        ] {
            if actual != expected {
                return Err(LoopControllerError::ModelAdapter(
                    ModelAdapterError::ResolvedBindingMismatch { field },
                ));
            }
        }
        if route.approval_required {
            return Err(LoopControllerError::ModelApprovalRequired {
                route_decision_id: route.route_decision_id.clone(),
                audit_seq: None,
            });
        }
        self.prepare_step_action()?;
        if self.plan_execution.is_some()
            && (request.objective != self.goal.objective
                || pack.objective() != self.goal.objective
                || request.goal_id != self.goal.goal_id
                || request.loop_run_id != self.loop_run.loop_run_id)
        {
            return Err(ModelAdapterError::ResolvedBindingMismatch { field: "plan_goal" }.into());
        }
        let step_id = step_id.into();
        let model_call_id = format!("call-{}-{step_id}", self.loop_run.loop_run_id);
        if self
            .event_log
            .guard_repair_identity(&self.task_run.task_run_id, None, &model_call_id)?
        {
            return Err(LoopControllerError::RunIdentityConflict);
        }
        let failures = self.budget.consecutive_verification_failures;
        let draft = matches!(
            action_runtime,
            Some(ResolvedModelActionRuntime::MarkdownDraft(_, _))
        );
        let can_edit = draft
            || matches!(
                action_runtime,
                Some(ResolvedModelActionRuntime::WorkspaceEdit(_, _))
            );
        if can_edit {
            validate_workspace_step_id(&step_id)?;
        }
        if (failures > 0 || can_edit)
            && failures >= self.budget.max_consecutive_verification_failures
        {
            self.append_model_event(
                "loop_budget_exhausted",
                &format!("{step_id}:budget:verification"),
                json!({"budget_kind": "VerificationFailures"}),
            )?;
            return Err(LoopControllerError::BudgetExhausted(
                BudgetKind::VerificationFailures,
            ));
        }
        if let Some(budget) = self.task_run.reported_token_budget.as_ref() {
            budget.check_send(&model_call_id)?;
        }
        let mut next_progress = self.no_progress.clone();
        if check_no_progress
            && observe_model_action(
                &mut next_progress,
                &request.model_id,
                &self.goal.goal_id,
                &request.observation,
            )
            && self.next_step_no > 1
        {
            self.no_progress = next_progress;
            self.append_model_event(
                "no_progress_detected",
                &format!("{step_id}:no_progress"),
                json!({
                    "no_progress_steps": self.no_progress.no_progress_steps,
                    "same_action_repetitions": self.no_progress.same_action_repetitions,
                }),
            )?;
            return Err(LoopControllerError::BudgetExhausted(
                if self.no_progress.same_action_repetitions
                    >= self.no_progress.max_same_action_repetitions
                {
                    BudgetKind::SameActionRepetitions
                } else {
                    BudgetKind::NoProgressSteps
                },
            ));
        }
        let mut next_budget = self.budget.clone();
        if let Err(kind) = next_budget.consume_step() {
            self.append_model_event(
                "loop_budget_exhausted",
                &format!("{}:budget:step", self.loop_run.loop_run_id),
                json!({"budget_kind": format!("{kind:?}")}),
            )?;
            return Err(LoopControllerError::BudgetExhausted(kind));
        }
        if let Err(kind) = next_budget.consume_model_call() {
            self.append_model_event(
                "loop_budget_exhausted",
                &format!("{}:budget:model_call", self.loop_run.loop_run_id),
                json!({"budget_kind": format!("{kind:?}")}),
            )?;
            return Err(LoopControllerError::BudgetExhausted(kind));
        }
        // Start callbacks can enqueue commands. Commit the step and call only
        // after both callbacks have cleared the command boundary.
        self.report_progress(
            ProgressSubject::Step,
            step_id.clone(),
            ProgressStatus::Started,
            Some("step started"),
            None,
        )?;
        self.prepare_action()?;
        let model_progress_id = request.model_id.clone();
        self.report_progress(
            ProgressSubject::Model,
            model_progress_id.clone(),
            ProgressStatus::Started,
            Some("model call started"),
            None,
        )?;
        self.prepare_action()?;
        self.no_progress = next_progress;
        self.budget = next_budget;
        self.sync_task_run_budget();
        if self.observation.is_some() {
            self.record_step_charge(Some(&model_call_id))?;
        }
        let mut step = LoopStep::new(
            step_id.clone(),
            self.loop_run.loop_run_id.clone(),
            self.next_step_no,
            "model_decision",
        );
        self.next_step_no += 1;
        append_step_event(
            &mut self.event_log,
            &self.goal,
            &self.loop_run,
            &step,
            "step_started",
            &format!("{step_id}:started"),
            json!({"phase": step.phase, "step_no": step.step_no}),
            self.task_run.current_attempt_id.clone(),
        )?;
        self.append_model_event(
            "model_call_started",
            &format!("{step_id}:model_started"),
            json!({
                "model_call_id": model_call_id,
                "model_id": request.model_id,
                "route_decision_id": route.route_decision_id,
                "resolved_prompt_pack_id": pack.metadata().prompt_pack_id,
                "reported_token_limit": self.task_run.reported_token_budget.as_ref().map(ReportedTokenBudget::limit),
            }),
        )?;
        let started_at = chrono::Utc::now().to_rfc3339();
        // A request for human input must not also dispatch a tool. Keep the
        // response evidence so a rejected action still consumes its usage.
        let tool_run = action_runtime.is_some();
        let call = || {
            let adapter_started = std::time::Instant::now();
            let result = adapter.complete_resolved_with_action(request, pack);
            (
                result,
                u64::try_from(adapter_started.elapsed().as_millis()).ok(),
            )
        };
        let (proposal, latency_ms) = match &self.command_inbox {
            Some(inbox) => inbox.observe_during_call(
                &self.goal.project_id,
                &self.goal.goal_id,
                &self.loop_run.task_run_id,
                &self.loop_run.loop_run_id,
                call,
            ),
            None => call(),
        };
        // Sample the dispatch counters before any action resets the tracker.
        let no_progress_steps = check_no_progress.then_some(self.no_progress.no_progress_steps);
        let same_action_repetitions =
            check_no_progress.then_some(self.no_progress.same_action_repetitions);
        let proposal = proposal.and_then(|reply| {
            if tool_run
                && reply.response.decision == ModelDecision::RequestHuman
                && reply.response.action.is_some()
            {
                return Err(ResolvedCallFailure::after_response(
                    ModelAdapterError::ProviderTextUnmappable,
                    &reply.input_context_hash,
                    &reply.provider_response,
                    pack.model_name(),
                ));
            }
            Ok(reply)
        });
        // Private staging is local I/O, not provider latency. No successful call
        // record or progress callback may precede it. Preserve usage on failure.
        let mut staged = None;
        let proposal = proposal.and_then(|reply| {
            if complete_loop && reply.response.decision == ModelDecision::CompleteLoop {
                if let Some(ResolvedModelActionRuntime::ReadOnly(_, hooks)) = &action_runtime {
                    if let Some(stage) = hooks.stage {
                        staged = Some(stage().map_err(|error| {
                            ResolvedCallFailure::after_response(
                                error,
                                &reply.input_context_hash,
                                &reply.provider_response,
                                pack.model_name(),
                            )
                        })?);
                    }
                }
            }
            Ok(reply)
        });
        let reported_model_differs = match &proposal {
            Ok(response) => {
                let reported = &response.provider_response.model;
                !reported.trim().is_empty() && reported != pack.model_name()
            }
            Err(failure) => failure
                .evidence()
                .is_some_and(|e| e.reported_model_differs()),
        };
        let resolved = match proposal {
            Ok(response) => {
                if let Some(budget) = self.task_run.reported_token_budget.as_mut() {
                    let usage = response.provider_response.usage.as_ref();
                    let _ = budget.settle(
                        &model_call_id,
                        usage.and_then(|usage| usage.prompt_tokens),
                        usage.and_then(|usage| usage.completion_tokens),
                    );
                }
                if reported_model_differs {
                    if let Some(holder) = &mut self.progress_sink {
                        holder.sink.reported_model_differs();
                    }
                }
                response
            }
            Err(failure) => {
                let (error, evidence) = failure.into_parts();
                if reported_model_differs {
                    if let Some(holder) = &mut self.progress_sink {
                        holder.sink.reported_model_differs();
                    }
                }
                if let Some(budget) = self.task_run.reported_token_budget.as_mut() {
                    let _ = budget.settle(
                        &model_call_id,
                        evidence
                            .as_ref()
                            .and_then(|evidence| evidence.input_tokens()),
                        evidence
                            .as_ref()
                            .and_then(|evidence| evidence.output_tokens()),
                    );
                }
                let (failure_stage, failure_class) = model_call_failure_metadata(&error);
                let failure_record = ModelCallFailureRecord {
                    schema_version: crate::model_contracts::MODEL_CALL_FAILURE_SCHEMA_VERSION,
                    model_call_id: model_call_id.clone(),
                    task_id: route.task_id.clone(),
                    task_run_id: self.loop_run.task_run_id.clone(),
                    agent_role: route.agent_role.clone(),
                    provider_id: pack.provider_id().into(),
                    endpoint_id: pack.endpoint_id().into(),
                    model_id: pack.model_id().into(),
                    route_decision_id: route.route_decision_id.clone(),
                    resolved_prompt_pack_id: pack.metadata().prompt_pack_id.clone(),
                    started_at: started_at.clone(),
                    ended_at: chrono::Utc::now().to_rfc3339(),
                    failure_stage: failure_stage.into(),
                    failure_class: failure_class.into(),
                    input_context_hash: evidence
                        .as_ref()
                        .map(|evidence| evidence.input_context_hash().to_owned()),
                    output_artifact_ref: None,
                    finish_reason: evidence
                        .as_ref()
                        .and_then(|evidence| evidence.finish_reason().map(str::to_owned)),
                    input_tokens: evidence
                        .as_ref()
                        .and_then(|evidence| evidence.input_tokens()),
                    output_tokens: evidence
                        .as_ref()
                        .and_then(|evidence| evidence.output_tokens()),
                    reported_total_tokens: evidence
                        .as_ref()
                        .and_then(|evidence| evidence.reported_total_tokens()),
                    reasoning_tokens: evidence
                        .as_ref()
                        .and_then(|evidence| evidence.reasoning_tokens()),
                    cache_read_tokens: evidence
                        .as_ref()
                        .and_then(|evidence| evidence.cache_read_tokens()),
                    cache_write_tokens: evidence
                        .as_ref()
                        .and_then(|evidence| evidence.cache_write_tokens()),
                    estimated_cost: None,
                };
                if let Err(store_error) = store.append_failure(&failure_record) {
                    // A second audit failure must not erase either original cause.
                    let report = (|| {
                        self.append_model_event(
                            "model_call_failed",
                            &format!("{step_id}:audit_failed"),
                            json!({
                                "error": redact_audit_text(&store_error.to_string()),
                                "route_decision_id": route.route_decision_id,
                                "model_call_id": model_call_id,
                                "audit_failure": true,
                            }),
                        )?;
                        append_step_event(
                            &mut self.event_log,
                            &self.goal,
                            &self.loop_run,
                            &step,
                            "step_failed",
                            &format!("{step_id}:step_audit_failed"),
                            json!({
                                "summary": redact_audit_text(&store_error.to_string()),
                                "audit_failure": true,
                            }),
                            self.task_run.current_attempt_id.clone(),
                        )?;
                        self.report_progress(
                            ProgressSubject::Model,
                            model_progress_id.clone(),
                            ProgressStatus::Failed,
                            Some("model audit failed"),
                            None,
                        )?;
                        self.report_progress(
                            ProgressSubject::Step,
                            step.step_id.clone(),
                            ProgressStatus::Failed,
                            Some("step failed"),
                            None,
                        )
                    })();
                    let failed = Self::with_stop_audit_error(error.into(), Err(store_error.into()));
                    return Err(Self::with_stop_audit_error(failed, report));
                }
                let markdown_rejected = can_edit
                    && evidence.is_some()
                    && matches!(
                        error,
                        ModelAdapterError::DecisionOutputRejected {
                            reason: DecisionOutputRejection::ActionRejected
                        }
                    );
                // An incomplete audit cannot supply a rejection reference, even after model_call_failed.
                let audit_failure = |cause: ModelAdapterError, audit| {
                    if markdown_rejected {
                        Self::with_stop_audit_error(cause.into(), Err(audit))
                    } else {
                        audit
                    }
                };
                let audit_seq = match self.append_model_event(
                    "model_call_failed",
                    &format!("{step_id}:model_failed"),
                    json!({
                        "error": redact_audit_text(&error.to_string()),
                        "route_decision_id": route.route_decision_id,
                        "model_call_id": model_call_id,
                    }),
                ) {
                    Ok(seq) => seq,
                    Err(audit) => return Err(audit_failure(error, audit)),
                };
                if let Err(audit) = self.append_provider_quality_assessment(
                    &step_id,
                    Some(&route.route_decision_id),
                    QualityAssessment::from_observation(QualityObservation {
                        provider_timeout: matches!(
                            error,
                            ModelAdapterError::Provider {
                                class: ProviderErrorClass::Timeout
                            }
                        ),
                        provider_unavailable: matches!(
                            error,
                            ModelAdapterError::Provider {
                                class: ProviderErrorClass::RateLimit
                                    | ProviderErrorClass::Transport
                                    | ProviderErrorClass::Upstream
                            }
                        ),
                        ..QualityObservation::default()
                    }),
                    "provider_failure",
                    reported_model_differs,
                    Some(CallMeasurements {
                        model_call_id: &failure_record.model_call_id,
                        latency_ms,
                        input_tokens: failure_record.input_tokens,
                        output_tokens: failure_record.output_tokens,
                        reported_total_tokens: failure_record.reported_total_tokens,
                        reasoning_tokens: failure_record.reasoning_tokens,
                        cache_read_tokens: failure_record.cache_read_tokens,
                        cache_write_tokens: failure_record.cache_write_tokens,
                        output_truncated: matches!(
                            error,
                            ModelAdapterError::DecisionOutputRejected {
                                reason: DecisionOutputRejection::OutputTruncated
                            }
                        )
                        .then_some(true),
                        no_progress_steps,
                        same_action_repetitions,
                    }),
                ) {
                    return Err(audit_failure(error, audit));
                }
                if let Err(audit) = append_step_event(
                    &mut self.event_log,
                    &self.goal,
                    &self.loop_run,
                    &step,
                    "step_failed",
                    &format!("{step_id}:failed"),
                    json!({"summary": redact_audit_text(&error.to_string())}),
                    self.task_run.current_attempt_id.clone(),
                ) {
                    return Err(audit_failure(error, audit));
                }
                for (subject, id, summary) in [
                    (
                        ProgressSubject::Model,
                        model_progress_id,
                        "model call failed",
                    ),
                    (ProgressSubject::Step, step.step_id.clone(), "step failed"),
                ] {
                    if let Err(progress_error) = self.report_progress(
                        subject,
                        id,
                        ProgressStatus::Failed,
                        Some(summary),
                        None,
                    ) {
                        return Err(LoopControllerError::ModelCallAndProgressFailed {
                            original_error: Box::new(error),
                            progress_error: Box::new(progress_error),
                        });
                    }
                }
                if markdown_rejected {
                    return Err(LoopControllerError::MarkdownActionRejected {
                        audit_seq,
                        cause: error,
                    });
                }
                return Err(LoopControllerError::ModelAdapter(error));
            }
        };
        let mut action_failure = None;
        let mut action_execution = None;
        let mut verified_edit = None;
        let mut missing_links_failure_sequence = None;
        let mut tool_call_count = 0;
        let mut verification_status = "not_run".to_owned();
        let mut error_class = None;
        if let Some(action) = resolved.response.action.as_ref() {
            let mut workspace_verification_passed = false;
            // A queued command can stop either tool before its budget charge.
            let recorded_start = self
                .observation
                .as_ref()
                .map(|_| self.budget.tool_calls_used);
            let failure = match action_runtime {
                Some(ResolvedModelActionRuntime::ReadOnly(runtime, _)) => match self
                    .execute_model_action_with_audit(
                        runtime.registry,
                        runtime.gate,
                        runtime.executor,
                        runtime.workspace,
                        action,
                        step_id.clone(),
                    ) {
                    Ok(execution) => {
                        action_execution = Some(execution);
                        None
                    }
                    Err(failure) => Some(failure),
                },
                Some(ResolvedModelActionRuntime::WorkspaceEdit(runtime, write_check))
                | Some(ResolvedModelActionRuntime::MarkdownDraft(runtime, write_check)) => {
                    let mut progress = WorkspaceActionProgress::default();
                    let result = self.execute_workspace_edit_action_recorded(
                        runtime.registry,
                        runtime.gate,
                        runtime.workspace_executor,
                        runtime.read_only_executor,
                        runtime.workspace,
                        action,
                        step_id.clone(),
                        runtime.approved,
                        true,
                        draft,
                        write_check,
                        &mut progress,
                    );
                    workspace_verification_passed = progress.verification_passed;
                    missing_links_failure_sequence = progress.missing_links_failure_sequence;
                    if progress.verification_passed {
                        verified_edit = progress
                            .verification_sequence
                            .map(|seq| (seq, progress.changed));
                    }
                    result.err().map(|error| ModelActionFailure {
                        error,
                        attempted_tool_calls: progress.tool_calls,
                        verification_started: progress.verification_started,
                    })
                }
                None => Some(ModelActionFailure {
                    error: LoopControllerError::ModelAdapter(
                        ModelAdapterError::ProviderTextUnmappable,
                    ),
                    attempted_tool_calls: 0,
                    verification_started: false,
                }),
            };
            if let Some(failure) = failure {
                tool_call_count = recorded_start.map_or(failure.attempted_tool_calls, |before| {
                    self.budget.tool_calls_used - before
                });
                verification_status = if workspace_verification_passed {
                    "passed".into()
                } else if failure.verification_started {
                    "failed".into()
                } else {
                    "not_run".into()
                };
                error_class = Some(
                    if failure.verification_started && !workspace_verification_passed {
                        "verification_failed".into()
                    } else {
                        model_action_error_class(&failure.error)
                    },
                );
                action_failure = Some(failure.error);
            } else {
                tool_call_count = 2;
                verification_status = "passed".into();
            }
        }
        let completed_at = chrono::Utc::now().to_rfc3339();
        let output_artifact_ref = format!("trace://{model_call_id}/output");
        let record = ModelCallRecord {
            model_call_id: model_call_id.clone(),
            task_id: route.task_id.clone(),
            task_run_id: self.loop_run.task_run_id.clone(),
            agent_role: route.agent_role.clone(),
            provider_id: pack.provider_id().into(),
            endpoint_id: pack.endpoint_id().into(),
            model_id: pack.model_id().into(),
            route_decision_id: route.route_decision_id.clone(),
            resolved_prompt_pack_id: pack.metadata().prompt_pack_id.clone(),
            input_context_hash: resolved.input_context_hash.clone(),
            output_artifact_ref: output_artifact_ref.clone(),
            latency_ms,
            input_tokens: resolved
                .provider_response
                .usage
                .as_ref()
                .and_then(|usage| usage.prompt_tokens),
            output_tokens: resolved
                .provider_response
                .usage
                .as_ref()
                .and_then(|usage| usage.completion_tokens),
            reported_total_tokens: resolved
                .provider_response
                .usage
                .as_ref()
                .and_then(|usage| usage.total_tokens),
            reasoning_tokens: resolved
                .provider_response
                .usage
                .as_ref()
                .and_then(|usage| usage.reasoning_tokens),
            cache_read_tokens: resolved
                .provider_response
                .usage
                .as_ref()
                .and_then(|usage| usage.cache_read_tokens),
            cache_write_tokens: resolved
                .provider_response
                .usage
                .as_ref()
                .and_then(|usage| usage.cache_write_tokens),
            estimated_cost: None,
            streaming: false,
            finish_reason: resolved
                .provider_response
                .finish_reason
                .clone()
                .unwrap_or_else(|| "unknown".into()),
            tool_call_count,
            verification_status,
            error_class,
            started_at,
            completed_at: Some(completed_at),
            created_at: chrono::Utc::now().to_rfc3339(),
        };
        // Keep the independent provider receipt, but never append another
        // event after an uncertain tool charge, even if the receipt fails.
        let receipt = store.append(&record);
        if self.observation_interrupted() {
            if let Some(original_error) = action_failure {
                return Err(match receipt {
                    Ok(_) => original_error,
                    Err(error) => LoopControllerError::ObservationAndCloseFailed {
                        original_error: Box::new(original_error),
                        close_error: Box::new(LoopControllerError::ModelCallStore(error)),
                    },
                });
            }
        }
        let audit_failure = |cause, audit| match cause {
            Some(denial @ LoopControllerError::PolicyDenied { .. }) => {
                Self::with_stop_audit_error(denial, Err(audit))
            }
            _ => audit,
        };
        if let Err(error) = receipt {
            let report = (|| {
                self.append_model_event(
                    "model_call_failed",
                    &format!("{step_id}:audit_failed"),
                    json!({
                        "error": redact_audit_text(&error.to_string()),
                        "route_decision_id": route.route_decision_id,
                        "model_call_id": model_call_id,
                        "audit_failure": true,
                    }),
                )?;
                append_step_event(
                    &mut self.event_log,
                    &self.goal,
                    &self.loop_run,
                    &step,
                    "step_failed",
                    &format!("{step_id}:step_audit_failed"),
                    json!({"summary": redact_audit_text(&error.to_string()), "audit_failure": true}),
                    self.task_run.current_attempt_id.clone(),
                )?;
                self.report_progress(
                    ProgressSubject::Model,
                    model_progress_id.clone(),
                    ProgressStatus::Failed,
                    Some("model audit failed"),
                    None,
                )?;
                self.report_progress(
                    ProgressSubject::Step,
                    step.step_id.clone(),
                    ProgressStatus::Failed,
                    Some("step failed"),
                    None,
                )
            })();
            let store_error = LoopControllerError::ModelCallStore(error);
            if matches!(
                action_failure,
                Some(LoopControllerError::PolicyDenied { .. })
            ) {
                let denied = audit_failure(action_failure, store_error);
                return Err(Self::with_stop_audit_error(denied, report));
            }
            report?;
            return Err(store_error);
        }
        let draft_rejected = matches!(
            action_failure,
            Some(LoopControllerError::MarkdownDraftRejected { .. })
        );
        let quality_result = self.append_provider_quality_assessment(
            &step_id,
            Some(&route.route_decision_id),
            QualityAssessment::from_observation(QualityObservation {
                accepted: action_failure.is_none(),
                verification_passed: record.verification_status == "passed",
                verification_failed: record.verification_status == "failed",
                structured_output_valid: Some(true),
                tool_result_failed: action_failure.is_some() && !draft_rejected,
                ..QualityObservation::default()
            }),
            if draft_rejected {
                "markdown_draft_rejected"
            } else if action_failure.is_some() || record.verification_status == "passed" {
                "tool_or_verification_result"
            } else {
                "structured_provider_response"
            },
            reported_model_differs,
            Some(CallMeasurements {
                model_call_id: &record.model_call_id,
                latency_ms: record.latency_ms,
                input_tokens: record.input_tokens,
                output_tokens: record.output_tokens,
                reported_total_tokens: record.reported_total_tokens,
                reasoning_tokens: record.reasoning_tokens,
                cache_read_tokens: record.cache_read_tokens,
                cache_write_tokens: record.cache_write_tokens,
                output_truncated: None,
                no_progress_steps,
                same_action_repetitions,
            }),
        );
        if let Err(audit_error) = quality_result {
            return Err(audit_failure(action_failure, audit_error));
        }
        if let Some(error) = action_failure {
            let failure_payload = if let LoopControllerError::MarkdownDraftRejected {
                sequence,
                ..
            } = &error
            {
                self.append_model_event(
                    "model_call_draft_rejected",
                    &format!("{step_id}:model_draft_rejected"),
                    json!({
                        "model_call_id": model_call_id,
                        "provider_id": record.provider_id,
                        "endpoint_id": record.endpoint_id,
                        "model_id": record.model_id,
                        "route_decision_id": record.route_decision_id,
                        "resolved_prompt_pack_id": record.resolved_prompt_pack_id,
                        "draft_rejection_sequence": sequence,
                    }),
                )?;
                json!({
                    "summary": "Markdown draft rejected",
                    "draft_rejection_sequence": sequence,
                    "model_call_id": model_call_id,
                })
            } else {
                let event_result = self.append_model_event(
                    "model_action_failed",
                    &format!("{step_id}:action_failed"),
                    json!({
                        "action_id": resolved.response.action.as_ref().map(|action| &action.action_id),
                        "error": action_audit_summary(&error),
                        "verification_status": record.verification_status,
                    }),
                );
                if let Err(audit_error) = event_result {
                    return Err(audit_failure(Some(error), audit_error));
                }
                if let Some(sequence) = missing_links_failure_sequence {
                    self.append_model_event(
                        "model_call_verification_failed",
                        &format!("{step_id}:model_verification_failed"),
                        json!({
                            "model_call_id": model_call_id,
                            "provider_id": record.provider_id,
                            "endpoint_id": record.endpoint_id,
                            "model_id": record.model_id,
                            "route_decision_id": record.route_decision_id,
                            "resolved_prompt_pack_id": record.resolved_prompt_pack_id,
                            "verification_failure_sequence": sequence,
                        }),
                    )?;
                }
                json!({"summary": action_audit_summary(&error)})
            };
            let step_failure_id = if draft_rejected {
                format!("{step_id}:action_failed")
            } else {
                format!("{step_id}:step_action_failed")
            };
            if let Err(audit_error) = append_step_event(
                &mut self.event_log,
                &self.goal,
                &self.loop_run,
                &step,
                "step_failed",
                &step_failure_id,
                failure_payload,
                self.task_run.current_attempt_id.clone(),
            ) {
                return Err(audit_failure(Some(error), audit_error));
            }
            let error = self.finish_failed_action(error);
            for (subject, id, summary) in [
                (
                    ProgressSubject::Model,
                    model_progress_id,
                    "model action failed",
                ),
                (
                    ProgressSubject::Step,
                    step.step_id.clone(),
                    "action execution failed",
                ),
            ] {
                if let Err(close_error) =
                    self.report_progress(subject, id, ProgressStatus::Failed, Some(summary), None)
                {
                    return Err(LoopControllerError::ObservationAndCloseFailed {
                        original_error: Box::new(error),
                        close_error: Box::new(close_error),
                    });
                }
            }
            return Err(error);
        }
        let decision = resolved.response.decision;
        let mut completed = json!({
            "model_call_id": model_call_id,
            "provider_id": record.provider_id,
            "endpoint_id": record.endpoint_id,
            "model_id": record.model_id,
            "route_decision_id": record.route_decision_id,
            "resolved_prompt_pack_id": record.resolved_prompt_pack_id,
            "input_context_hash": record.input_context_hash,
            "output_artifact_ref": output_artifact_ref,
            "decision": decision,
            "summary": resolved.response.summary,
        });
        if let Some(receipt) = staged {
            completed["staged_proposal"] = json!(receipt);
        }
        self.append_model_event(
            "model_call_completed",
            &format!("{step_id}:model_completed"),
            completed,
        )?;
        if let Err(error) = self.finish_action_progress(Ok(())) {
            return Err(self.close_failed_action_report(&step, error));
        }
        // Pure observation also carries advisory review responses; those have
        // their own handoff policy and must not generate a second notification.
        if tool_run && decision == ModelDecision::RequestHuman {
            self.append_model_event(
                "human_intervention_required",
                &format!("{step_id}:human_required"),
                json!({"reason":"model_requested_human", "model_call_id":model_call_id}),
            )?;
        }
        self.report_progress(
            ProgressSubject::Model,
            model_progress_id,
            ProgressStatus::Completed,
            Some(model_decision_progress_summary(decision)),
            None,
        )?;
        let response = crate::model_adapter::ModelResponse {
            decision,
            summary: resolved.response.summary.clone(),
        };
        step.complete(resolved.response.summary);
        append_step_event(
            &mut self.event_log,
            &self.goal,
            &self.loop_run,
            &step,
            "step_completed",
            &format!("{step_id}:completed"),
            json!({"decision": decision, "model_call_id": record.model_call_id}),
            self.task_run.current_attempt_id.clone(),
        )?;
        self.report_progress(
            ProgressSubject::Step,
            step.step_id.clone(),
            ProgressStatus::Completed,
            Some("step completed"),
            None,
        )?;
        if complete_loop && decision == ModelDecision::CompleteLoop {
            if let Some(ResolvedModelActionRuntime::ReadOnly(_, hooks)) = action_runtime {
                self.complete_with_check_disposition(
                    hooks.check.unwrap_or(&|| Ok(())),
                    hooks.disposition,
                )?;
            } else {
                self.complete()?;
            }
        } else if self.observation.is_some() {
            // A stop or a no-action response may not have a next iteration.
            self.prepare_action()?;
        }
        Ok(ResolvedStepOutcome {
            decision,
            action_execution,
            verified_edit,
            response,
        })
    }

    fn run_model_step_with_route<A: ModelAdapter + ?Sized>(
        &mut self,
        adapter: &A,
        model_id: impl Into<String>,
        step_id: impl Into<String>,
        observation: impl Into<String>,
        route_decision_id: Option<&str>,
    ) -> Result<ModelDecision, LoopControllerError> {
        self.run_model_step_with_route_and_action(
            model_id,
            step_id,
            observation,
            route_decision_id,
            None,
            true,
            |request| {
                adapter
                    .complete(request)
                    .map(|response| ModelResponseWithAction {
                        decision: response.decision,
                        summary: response.summary,
                        action: None,
                    })
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    #[allow(clippy::too_many_arguments)]
    fn run_model_step_with_route_and_action<F>(
        &mut self,
        model_id: impl Into<String>,
        step_id: impl Into<String>,
        observation: impl Into<String>,
        route_decision_id: Option<&str>,
        action_context: Option<&ModelActionRuntime<'_>>,
        check_no_progress: bool,
        complete: F,
    ) -> Result<ModelDecision, LoopControllerError>
    where
        F: FnOnce(ModelRequest) -> Result<ModelResponseWithAction, ModelAdapterError>,
    {
        self.prepare_step_action()?;
        if self.task_run.reported_token_budget.is_some() {
            return Err(ReportedTokenBudgetError::ResolvedCallRequired.into());
        }
        let step_id = step_id.into();
        let model_call_id = format!("call-{}-{step_id}", self.loop_run.loop_run_id);
        if self
            .event_log
            .guard_repair_identity(&self.task_run.task_run_id, None, &model_call_id)?
        {
            return Err(LoopControllerError::RunIdentityConflict);
        }
        if let Err(kind) = self.budget.consume_step() {
            self.append_model_event(
                "loop_budget_exhausted",
                &format!("{}:budget:step", self.loop_run.loop_run_id),
                json!({"budget_kind": format!("{kind:?}")}),
            )?;
            return Err(LoopControllerError::BudgetExhausted(kind));
        }
        self.sync_task_run_budget();
        if let Err(kind) = self.budget.consume_model_call() {
            self.append_model_event(
                "loop_budget_exhausted",
                &format!("{}:budget:model_call", self.loop_run.loop_run_id),
                json!({"budget_kind": format!("{kind:?}")}),
            )?;
            return Err(LoopControllerError::BudgetExhausted(kind));
        }
        self.sync_task_run_budget();
        let observation = observation.into();
        let model_id = model_id.into();
        if check_no_progress
            && observe_model_action(
                &mut self.no_progress,
                &model_id,
                &self.goal.goal_id,
                &observation,
            )
            && self.next_step_no > 1
        {
            self.append_model_event(
                "no_progress_detected",
                &format!("{step_id}:no_progress"),
                json!({
                    "no_progress_steps": self.no_progress.no_progress_steps,
                    "same_action_repetitions": self.no_progress.same_action_repetitions,
                }),
            )?;
            return Err(LoopControllerError::BudgetExhausted(
                if self.no_progress.same_action_repetitions
                    >= self.no_progress.max_same_action_repetitions
                {
                    BudgetKind::SameActionRepetitions
                } else {
                    BudgetKind::NoProgressSteps
                },
            ));
        }
        let mut step = LoopStep::new(
            step_id.clone(),
            self.loop_run.loop_run_id.clone(),
            self.next_step_no,
            "model_decision",
        );
        self.next_step_no += 1;
        append_step_event(
            &mut self.event_log,
            &self.goal,
            &self.loop_run,
            &step,
            "step_started",
            &format!("{step_id}:started"),
            json!({"phase": step.phase, "step_no": step.step_no}),
            self.task_run.current_attempt_id.clone(),
        )?;
        self.report_progress(
            ProgressSubject::Step,
            step.step_id.clone(),
            ProgressStatus::Started,
            Some("step started"),
            None,
        )?;
        let request = ModelRequest {
            model_id,
            goal_id: self.goal.goal_id.clone(),
            loop_run_id: self.loop_run.loop_run_id.clone(),
            step_id: step_id.clone(),
            objective: self.goal.objective.clone(),
            observation,
        };
        let model_progress_id = request.model_id.clone();
        self.append_model_event(
            "model_call_started",
            &format!("{step_id}:model_started"),
            json!({
                "model_id": request.model_id,
                "step_id": step_id,
                "route_decision_id": route_decision_id,
            }),
        )?;
        self.report_progress(
            ProgressSubject::Model,
            model_progress_id.clone(),
            ProgressStatus::Started,
            Some("model call started"),
            None,
        )?;
        let adapter_started = std::time::Instant::now();
        let result = complete(request);
        let mut adapter_measurements = OrdinaryMeasurements {
            latency_ms: u64::try_from(adapter_started.elapsed().as_millis()).ok(),
            output_truncated: None,
            no_progress_steps: check_no_progress.then_some(self.no_progress.no_progress_steps),
            same_action_repetitions: check_no_progress
                .then_some(self.no_progress.same_action_repetitions),
        };
        let response = match result {
            Ok(response) => response,
            Err(error) => {
                adapter_measurements.output_truncated = matches!(
                    error,
                    ModelAdapterError::DecisionOutputRejected {
                        reason: DecisionOutputRejection::OutputTruncated
                    }
                )
                .then_some(true);
                self.append_model_event(
                    "model_call_failed",
                    &format!("{step_id}:model_failed"),
                    json!({"error": redact_audit_text(&error.to_string()), "route_decision_id": route_decision_id}),
                )?;
                if let Err(audit_error) = self.append_ordinary_quality_assessment(
                    &step_id,
                    route_decision_id,
                    quality_assessment_for_adapter_error(&error),
                    "model_adapter_failure",
                    adapter_measurements,
                ) {
                    return Err(self.close_quality_audit_failure(error.into(), audit_error));
                }
                append_step_event(
                    &mut self.event_log,
                    &self.goal,
                    &self.loop_run,
                    &step,
                    "step_failed",
                    &format!("{step_id}:failed"),
                    json!({"summary": redact_audit_text(&error.to_string())}),
                    self.task_run.current_attempt_id.clone(),
                )?;
                self.report_progress(
                    ProgressSubject::Model,
                    model_progress_id.clone(),
                    ProgressStatus::Failed,
                    Some("model call failed"),
                    None,
                )?;
                self.report_progress(
                    ProgressSubject::Step,
                    step.step_id.clone(),
                    ProgressStatus::Failed,
                    Some("step failed"),
                    None,
                )?;
                return Err(LoopControllerError::ModelAdapter(error));
            }
        };
        let decision = response.decision;
        let summary = response.summary.clone();
        self.append_model_event(
            "model_call_completed",
            &format!("{step_id}:model_completed"),
            json!({
                "decision": decision,
                "summary": summary,
                "route_decision_id": route_decision_id,
            }),
        )?;
        self.report_progress(
            ProgressSubject::Model,
            model_progress_id,
            ProgressStatus::Completed,
            Some(model_decision_progress_summary(decision)),
            None,
        )?;
        let mut verification_passed = false;
        if let (Some(context), Some(action)) = (action_context, response.action.as_ref()) {
            let execution = self.execute_model_action_with_audit(
                context.registry,
                context.gate,
                context.executor,
                context.workspace,
                action,
                step_id.clone(),
            );
            if let Err(ModelActionFailure { error, .. }) = execution {
                let verification_failed =
                    matches!(error, LoopControllerError::ReadOnlyVerificationFailed);
                let error = self.finish_failed_action(error);
                if let Err(audit_error) = self.append_ordinary_quality_assessment(
                    &step_id,
                    route_decision_id,
                    QualityAssessment::from_observation(QualityObservation {
                        structured_output_valid: Some(true),
                        verification_failed,
                        tool_result_failed: true,
                        ..QualityObservation::default()
                    }),
                    "model_action_failure",
                    adapter_measurements,
                ) {
                    return Err(self.close_quality_audit_failure(error, audit_error));
                }
                self.append_model_event(
                    "model_action_failed",
                    &format!("{step_id}:action_failed"),
                    json!({
                        "action_id": action.action_id,
                        "tool_id": action.tool_id,
                        "error": action_audit_summary(&error),
                    }),
                )?;
                append_step_event(
                    &mut self.event_log,
                    &self.goal,
                    &self.loop_run,
                    &step,
                    "step_failed",
                    &format!("{step_id}:step_action_failed"),
                    json!({"summary": action_audit_summary(&error)}),
                    self.task_run.current_attempt_id.clone(),
                )?;
                if let Err(close_error) = self.report_progress(
                    ProgressSubject::Step,
                    step.step_id.clone(),
                    ProgressStatus::Failed,
                    Some("action execution failed"),
                    None,
                ) {
                    return Err(LoopControllerError::ObservationAndCloseFailed {
                        original_error: Box::new(error),
                        close_error: Box::new(close_error),
                    });
                }
                return Err(error);
            }
            // A display failure after verification must not invent an action failure.
            if let Err(error) = self.finish_action_progress(Ok(())) {
                if let Err(audit_error) = self.append_ordinary_quality_assessment(
                    &step_id,
                    route_decision_id,
                    QualityAssessment::from_observation(QualityObservation {
                        accepted: true,
                        verification_passed: true,
                        structured_output_valid: Some(true),
                        ..QualityObservation::default()
                    }),
                    "tool_or_verification_result",
                    adapter_measurements,
                ) {
                    return Err(self.close_quality_audit_failure(error, audit_error));
                }
                return Err(self.close_failed_action_report(&step, error));
            }
            verification_passed = true;
        }
        if decision == ModelDecision::RequestHuman {
            self.append_model_event(
                "human_intervention_required",
                &format!("{step_id}:human_required"),
                json!({"reason": response.summary}),
            )?;
        }
        step.complete(response.summary);
        append_step_event(
            &mut self.event_log,
            &self.goal,
            &self.loop_run,
            &step,
            "step_completed",
            &format!("{step_id}:completed"),
            json!({"decision": decision}),
            self.task_run.current_attempt_id.clone(),
        )?;
        self.report_progress(
            ProgressSubject::Step,
            step.step_id.clone(),
            ProgressStatus::Completed,
            Some("step completed"),
            None,
        )?;
        if decision == ModelDecision::CompleteLoop {
            self.complete()?;
        }
        if let Err(audit_error) = self.append_ordinary_quality_assessment(
            &step_id,
            route_decision_id,
            QualityAssessment::from_observation(QualityObservation {
                accepted: true,
                verification_passed,
                structured_output_valid: Some(true),
                ..QualityObservation::default()
            }),
            if verification_passed {
                "tool_or_verification_result"
            } else {
                "structured_model_response"
            },
            adapter_measurements,
        ) {
            return Err(match self.close_failed_routed_state() {
                Ok(()) => audit_error,
                Err(close_error) => LoopControllerError::ObservationAndCloseFailed {
                    original_error: Box::new(audit_error),
                    close_error: Box::new(close_error),
                },
            });
        }
        Ok(decision)
    }

    pub fn run_routed_model_step(
        &mut self,
        router: &ModelRouter<'_>,
        adapters: &ModelAdapterRegistry,
        route_request: RouteRequest,
        step_id: impl Into<String>,
        observation: impl Into<String>,
    ) -> Result<ModelDecision, LoopControllerError> {
        let result = self.run_routed_model_step_inner(
            router,
            adapters,
            route_request,
            step_id.into(),
            observation.into(),
        );
        if matches!(
            &result,
            Err(LoopControllerError::EventLog(_) | LoopControllerError::ProgressReport(_))
        ) && self.loop_run.status == LoopStatus::Running
        {
            self.close_failed_routed_state()?;
        }
        result
    }

    fn run_routed_model_step_inner(
        &mut self,
        router: &ModelRouter<'_>,
        adapters: &ModelAdapterRegistry,
        mut route_request: RouteRequest,
        step_id: String,
        observation: String,
    ) -> Result<ModelDecision, LoopControllerError> {
        self.prepare_step_action()?;
        route_request.risk_level = max_route_risk(route_request.risk_level, self.goal.risk_level);
        let route_decision = router.route(&route_request)?;
        route_decision.validate()?;
        if !self.goal.allowed_models.is_empty()
            && !self
                .goal
                .allowed_models
                .iter()
                .any(|model_id| model_id == &route_decision.selected_model)
        {
            return Err(ModelRouterError::NoCompatibleModels {
                task_id: route_request.task_id,
                reasons: "selected model is outside goal allowed_models".into(),
            }
            .into());
        }
        let route_payload = serde_json::to_value(&route_decision)
            .map_err(|error| LoopControllerError::RouteDecisionSerialization(error.to_string()))?;
        self.append_model_event(
            "model_route_decided",
            &route_decision.route_decision_id,
            route_payload,
        )?;
        // No approval resolver is wired yet. Record the request and fail closed
        // before allocating a step, consuming call budget, or invoking an adapter.
        if route_decision.approval_required {
            let audit_seq = self.append_model_event(
                "human_intervention_required",
                &format!("{}:approval_required", route_decision.route_decision_id),
                json!({
                    "route_decision_id": route_decision.route_decision_id,
                    "reason": "model route requires human approval",
                }),
            )?;
            return Err(LoopControllerError::ModelApprovalRequired {
                route_decision_id: route_decision.route_decision_id,
                audit_seq: Some(audit_seq),
            });
        }
        let adapter = adapters
            .get(&route_decision.selected_model)
            .ok_or_else(|| {
                LoopControllerError::ModelAdapterNotFound(route_decision.selected_model.clone())
            })?;
        let primary_model = route_decision.selected_model.clone();
        let primary_result = self.run_model_step_with_route(
            adapter,
            primary_model.clone(),
            step_id.clone(),
            observation.clone(),
            Some(&route_decision.route_decision_id),
        );
        let mut attempted_models = vec![primary_model];
        let mut result = primary_result;
        let mut fallback_ids = None;
        loop {
            let Err(error) = result else {
                return result;
            };
            if !is_retryable_model_error(&error) {
                let mut payload = match &error {
                    LoopControllerError::ModelAdapter(_) => json!({
                        "reason": "non_retryable_model_error",
                        "category": "model_adapter",
                        "attempted_models": attempted_models,
                    }),
                    LoopControllerError::BudgetExhausted(kind) => json!({
                        "reason": "budget_exhausted",
                        "category": "budget",
                        "budget_kind": format!("{kind:?}"),
                    }),
                    _ => return Err(error),
                };
                let (route_id, failed_step) =
                    fallback_ids.unwrap_or((route_decision.route_decision_id, step_id));
                payload["route_decision_id"] = json!(route_id);
                payload["step_id"] = json!(failed_step);
                payload["action"] = json!("stop");
                let audit = self.append_model_event(
                    "model_adaptation_stopped",
                    &format!("{route_id}:adaptation_stopped"),
                    payload,
                );
                return Err(self.stop_routed_after_audit(error, audit));
            }
            let Some(next_candidate) =
                next_fallback_model(&route_decision, &attempted_models).map(str::to_owned)
            else {
                self.close_failed_routed_run()?;
                return Err(error);
            };
            if !self.goal.allowed_models.is_empty()
                && !self
                    .goal
                    .allowed_models
                    .iter()
                    .any(|allowed| allowed == &next_candidate)
            {
                self.close_failed_routed_run()?;
                return Err(error);
            }
            let adaptation = plan_adaptation(
                &route_decision,
                &attempted_models,
                retryable_adaptation_context(
                    &self.task_run.budget,
                    &route_decision,
                    &attempted_models,
                    &error,
                ),
            )?;
            if adaptation.decision.action != AdaptationAction::Fallback {
                self.append_model_event(
                    "model_adaptation_stopped",
                    &format!("{}:adaptation_stopped", route_decision.route_decision_id),
                    serde_json::json!({
                        "route_decision_id": route_decision.route_decision_id,
                        "attempted_models": attempted_models,
                        "action": adaptation.decision.action,
                        "reason": adaptation.decision.reason_code,
                    }),
                )?;
                let stop_error =
                    if self.task_run.budget.attempts_used >= self.task_run.budget.max_attempts {
                        LoopControllerError::TaskRun(AttemptLineageError::AttemptBudgetExhausted)
                    } else {
                        error
                    };
                self.close_failed_routed_run()?;
                return Err(stop_error);
            }
            let fallback_model = adaptation
                .next_model
                .expect("fallback adaptation must select a route candidate");
            if !self.goal.allowed_models.is_empty()
                && !self
                    .goal
                    .allowed_models
                    .iter()
                    .any(|allowed| allowed == &fallback_model)
            {
                self.close_failed_routed_run()?;
                return Err(error);
            }
            let fallback_model = fallback_model.to_owned();
            let Some(fallback_adapter) = adapters.get(&fallback_model) else {
                self.close_failed_routed_run()?;
                return Err(LoopControllerError::ModelAdapterNotFound(fallback_model));
            };
            let fallback_index = attempted_models.len();
            let fallback_route_id = format!(
                "{}:fallback:{}",
                route_decision.route_decision_id, fallback_index
            );
            let fallback_step_id = format!("{step_id}:fallback:{fallback_index}");
            let parent_attempt_id =
                self.task_run.current_attempt_id.clone().ok_or_else(|| {
                    AttemptLineageError::AttemptNotFound("current_attempt_id".into())
                })?;
            let parent_evidence_refs = self
                .task_run
                .attempt(&parent_attempt_id)
                .map(|attempt| attempt.evidence_refs.clone())
                .unwrap_or_default();
            self.task_run.finish_attempt(
                &parent_attempt_id,
                AttemptStatus::Failed,
                "model_retryable_failure",
                Vec::new(),
                parent_evidence_refs,
            )?;
            let child_attempt_id = format!(
                "{}:attempt:fallback:{}",
                self.loop_run.loop_run_id,
                self.task_run.attempts.len()
            );
            let child_attempt = match self.task_run.start_attempt(
                child_attempt_id,
                AttemptReason::Fallback,
                Some(parent_attempt_id),
            ) {
                Ok(attempt) => attempt,
                Err(error) => {
                    self.close_failed_routed_run()?;
                    return Err(error.into());
                }
            };
            self.budget = self.task_run.budget.clone();
            if let Some(attempt) = self
                .task_run
                .attempts
                .iter_mut()
                .find(|attempt| attempt.attempt_id == child_attempt.attempt_id)
            {
                attempt.route_decision_id = Some(fallback_route_id.clone());
                self.task_run.object_version += 1;
            }
            self.append_model_event(
                "model_route_fallback",
                &format!("{fallback_route_id}:selected"),
                json!({
                    "route_decision_id": route_decision.route_decision_id,
                    "fallback_route_decision_id": fallback_route_id,
                    "from_model": attempted_models.last(),
                    "to_model": fallback_model,
                    "attempted_models": attempted_models,
                    "reason": "retryable_model_failure",
                    "error": redact_audit_text(&error.to_string()),
                }),
            )?;
            attempted_models.push(fallback_model.clone());
            result = self.run_model_step_with_route_and_action(
                fallback_model,
                fallback_step_id.as_str(),
                observation.clone(),
                Some(&fallback_route_id),
                None,
                false,
                |request| {
                    fallback_adapter
                        .complete(request)
                        .map(|response| ModelResponseWithAction {
                            decision: response.decision,
                            summary: response.summary,
                            action: None,
                        })
                },
            );
            fallback_ids = Some((fallback_route_id, fallback_step_id));
        }
    }

    fn stop_routed_after_audit(
        &mut self,
        cause: LoopControllerError,
        audit: Result<u64, LoopControllerError>,
    ) -> LoopControllerError {
        // After a failed append, close in memory without writing to the same log again.
        let close = if audit.is_err() {
            self.close_failed_routed_state()
        } else {
            self.close_failed_routed_run()
        };
        Self::with_stop_audit_error(Self::with_stop_audit_error(cause, audit.map(|_| ())), close)
    }

    fn close_quality_audit_failure(
        &mut self,
        original_error: LoopControllerError,
        audit_error: LoopControllerError,
    ) -> LoopControllerError {
        let error = LoopControllerError::QualityAuditFailed {
            original_error: Box::new(original_error),
            audit_error: Box::new(audit_error),
        };
        match self.close_failed_routed_state() {
            Ok(()) => error,
            Err(close_error) => LoopControllerError::ObservationAndCloseFailed {
                original_error: Box::new(error),
                close_error: Box::new(close_error),
            },
        }
    }

    fn close_failed_routed_run(&mut self) -> Result<(), LoopControllerError> {
        self.close_failed_run("routed model step failed")
    }

    pub(crate) fn close_failed_foreground_run(&mut self) -> Result<(), LoopControllerError> {
        self.close_failed_run("foreground model step failed")
    }

    fn close_failed_run(&mut self, summary: &'static str) -> Result<(), LoopControllerError> {
        if self.loop_run.status != LoopStatus::Running {
            return Ok(());
        }
        self.close_failed_routed_state()?;
        self.append_failed_run(summary)
    }

    fn append_failed_run(&mut self, summary: &str) -> Result<(), LoopControllerError> {
        let (stored_id, _) = self.append_model_event_with_id(
            "loop_failed",
            &format!("{}:failed", self.loop_run.loop_run_id),
            json!({"status": "failed", "summary": summary}),
        )?;
        if self.observation.is_some() {
            self.record_observation_result(Some(stored_id))?;
        }
        Ok(())
    }

    fn close_failed_routed_state(&mut self) -> Result<(), LoopControllerError> {
        self.close_failed_state("model_step_failed")
    }

    fn close_failed_state(
        &mut self,
        verification_status: &'static str,
    ) -> Result<(), LoopControllerError> {
        if self.loop_run.status != LoopStatus::Running {
            return Ok(());
        }
        let attempt_id = self
            .task_run
            .current_attempt_id
            .clone()
            .ok_or_else(|| AttemptLineageError::AttemptNotFound("current_attempt_id".into()))?;
        let attempt = self
            .task_run
            .attempt(&attempt_id)
            .ok_or_else(|| AttemptLineageError::AttemptNotFound(attempt_id.clone()))?;
        if !attempt.status.is_terminal() {
            self.task_run.finish_attempt(
                &attempt_id,
                AttemptStatus::Failed,
                verification_status,
                attempt.artifact_refs.clone(),
                attempt.evidence_refs.clone(),
            )?;
        }
        let finished_at = chrono::Utc::now().to_rfc3339();
        self.task_run.status = TaskRunStatus::Failed;
        self.task_run.finished_at = Some(finished_at.clone());
        if self.observation.is_some() {
            self.task_run.object_version += 1;
        } else {
            self.sync_task_run_budget();
        }
        self.loop_run.status = LoopStatus::Failed;
        self.loop_run.finished_at = Some(finished_at);
        self.loop_run.object_version += 1;
        Ok(())
    }

    pub fn request_tool_call(
        &mut self,
        registry: &ToolRegistry,
        gate: &PolicyGate,
        tool_id: impl Into<String>,
        step_id: impl Into<String>,
    ) -> Result<(), LoopControllerError> {
        self.request_tool_call_with_identity(registry, gate, tool_id, step_id)
            .map(|_| ())
    }

    fn request_tool_call_with_identity(
        &mut self,
        registry: &ToolRegistry,
        gate: &PolicyGate,
        tool_id: impl Into<String>,
        step_id: impl Into<String>,
    ) -> Result<String, LoopControllerError> {
        self.prepare_step_action()?;
        let tool_id = tool_id.into();
        let step_id = step_id.into();
        validate_tool_call_identity_inputs(&self.loop_run.loop_run_id, &step_id, &tool_id)?;
        let request = PolicyRequest {
            policy_event_id: self
                .event_log
                .invocation_id(&self.loop_run.loop_run_id, &format!("{step_id}:policy"))?,
            tool_id: tool_id.clone(),
            project_id: self.goal.project_id.clone(),
            goal_id: self.goal.goal_id.clone(),
            task_run_id: self.loop_run.task_run_id.clone(),
            loop_run_id: self.loop_run.loop_run_id.clone(),
            step_id: step_id.clone(),
            correlation_id: self.loop_run.loop_run_id.clone(),
            human_steering_mode: self.goal.human_steering_mode,
        };
        let result = gate.evaluate(registry, &self.goal, &request);
        let policy_seq = gate.record_decision(&mut self.event_log, &request, &result)?;
        if result.decision != PolicyDecision::Allow {
            if self.policy_approval_allows(
                &request,
                &result,
                policy_seq,
                false,
                "tool-call-registration",
            )? {
                // A previously approved scoped request authorized this call.
            } else {
                self.report_progress(
                    ProgressSubject::Tool,
                    format!("{step_id}:{tool_id}"),
                    ProgressStatus::Failed,
                    Some("tool call denied by policy"),
                    None,
                )?;
                return Err(LoopControllerError::PolicyDenied {
                    decision: result.decision,
                    reason: result.reason,
                    audit_seq: Some(policy_seq),
                });
            }
        }
        if self.strategy.is_some() || self.observation.is_some() {
            if let Err(kind) = self.budget.consume_tool_call() {
                self.append_model_event(
                    "loop_budget_exhausted",
                    &format!("{step_id}:budget:tool_call"),
                    json!({"budget_kind": format!("{kind:?}")}),
                )?;
                return Err(LoopControllerError::BudgetExhausted(kind));
            }
            self.sync_task_run_budget();
            if self.observation.is_some() {
                self.record_tool_charge(&step_id, &tool_id)?;
            }
        }
        let request_sequence = self.append_model_event(
            "tool_call_requested",
            &format!("{step_id}:tool_requested"),
            json!({
                "tool_id": tool_id,
                "step_id": step_id,
                "recipe_ref": tool_recipe_ref(registry, &tool_id),
                "side_effect_class": result.side_effect_class,
                "risk_level": result.risk_level,
            }),
        )?;
        let tool_call_id = tool_call_identity(
            &self.loop_run.loop_run_id,
            request_sequence,
            &step_id,
            &tool_id,
        )?;
        self.record_tool_call_record(
            registry,
            &tool_id,
            &step_id,
            &tool_call_id,
            "started",
            "tool call started; output withheld",
        )?;
        self.report_progress(
            ProgressSubject::Tool,
            format!("{step_id}:{tool_id}"),
            ProgressStatus::Started,
            Some("tool call started"),
            None,
        )?;
        Ok(tool_call_id)
    }

    pub fn execute_read_only_tool(
        &mut self,
        registry: &ToolRegistry,
        gate: &PolicyGate,
        executor: &ReadOnlyToolExecutor,
        workspace: &std::path::Path,
        input: ToolCallInput,
        step_id: impl Into<String>,
    ) -> Result<ToolCallOutput, LoopControllerError> {
        self.execute_read_only_tool_recorded(
            registry, gate, executor, workspace, input, step_id, None, None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_read_only_tool_recorded(
        &mut self,
        registry: &ToolRegistry,
        gate: &PolicyGate,
        executor: &ReadOnlyToolExecutor,
        workspace: &std::path::Path,
        input: ToolCallInput,
        step_id: impl Into<String>,
        progress: Option<(&mut WorkspaceActionProgress, bool)>,
        binding: Option<VerificationBinding<'_>>,
    ) -> Result<ToolCallOutput, LoopControllerError> {
        let step_id = step_id.into();
        let recipe_ref = tool_recipe_ref(registry, &input.tool_id);
        let tool_call_id = self.request_tool_call_with_identity(
            registry,
            gate,
            input.tool_id.clone(),
            step_id.clone(),
        )?;
        let progress = if let Some((progress, enforce_budget)) = progress {
            // Recorded and strategy-aware calls are charged before tool_call_requested.
            if enforce_budget && self.strategy.is_none() && self.observation.is_none() {
                self.budget
                    .consume_tool_call()
                    .map_err(LoopControllerError::BudgetExhausted)?;
                self.sync_task_run_budget();
            }
            progress.tool_calls += 1;
            progress.verification_started = true;
            Some(progress)
        } else {
            None
        };
        let execution = executor.execute_with_binding(registry, workspace, input.clone(), binding);
        let output = match execution {
            Ok(output) => output,
            Err(error) => {
                if progress.is_some() {
                    self.record_attempt_verification("failed");
                }
                let failure_event_id = format!("{step_id}:tool_failed");
                let evidence_id = self
                    .event_log
                    .invocation_id(&self.loop_run.loop_run_id, &failure_event_id)?;
                self.record_tool_call_record(
                    registry,
                    &input.tool_id,
                    &step_id,
                    &tool_call_id,
                    "failed",
                    "tool call failed; error redacted",
                )?;
                self.append_model_event(
                    "tool_call_failed",
                    &failure_event_id,
                    tool_failure_payload(
                        &evidence_id,
                        &tool_call_id,
                        &input.tool_id,
                        &step_id,
                        recipe_ref.as_deref(),
                        &error,
                    ),
                )?;
                self.record_tool_audit(
                    registry,
                    &input.tool_id,
                    &step_id,
                    "failed",
                    &error.to_string(),
                )?;
                self.report_progress(
                    ProgressSubject::Tool,
                    format!("{step_id}:{}", input.tool_id),
                    ProgressStatus::Failed,
                    Some("tool call failed"),
                    None,
                )?;
                return Err(error.into());
            }
        };
        self.record_tool_call_record(
            registry,
            &input.tool_id,
            &step_id,
            &tool_call_id,
            "completed",
            "tool call completed; output redacted",
        )?;
        let sequence = self.append_model_event(
            "tool_call_completed",
            &format!("{step_id}:tool_completed"),
            redacted_tool_success_payload(
                &input.tool_id,
                &step_id,
                &tool_call_id,
                recipe_ref.as_deref(),
                &output,
            ),
        )?;
        if let Some(progress) = progress {
            progress.verification_sequence = Some(sequence);
        }
        self.record_tool_audit(
            registry,
            &input.tool_id,
            &step_id,
            "completed",
            "tool call completed; output redacted",
        )?;
        self.report_progress(
            ProgressSubject::Tool,
            format!("{step_id}:{}", input.tool_id),
            ProgressStatus::Completed,
            Some("tool call completed"),
            None,
        )?;
        Ok(output)
    }

    /// Execute one validated model action through policy, a fixed read-only
    /// executor, and its declared verification tool. No free-form shell input
    /// is accepted by this path.
    pub fn execute_model_action(
        &mut self,
        registry: &ToolRegistry,
        gate: &PolicyGate,
        executor: &ReadOnlyToolExecutor,
        workspace: &std::path::Path,
        action: &ModelActionEnvelope,
        step_id: impl Into<String>,
    ) -> Result<ModelActionExecution, LoopControllerError> {
        let result = self
            .execute_model_action_with_audit(registry, gate, executor, workspace, action, step_id)
            .map_err(|failure| failure.error);
        self.finish_action_progress(result)
    }

    /// Execute the registered Markdown workspace-edit recipe after policy allows
    /// it. Autonomous bounded edits may proceed without a human marker; higher
    /// risk edits still require explicit approval. Verification remains read-only
    /// and all persisted payloads are metadata-only. Checkpoint and side-effect
    /// stores must be configured; pre-mutation audit errors prevent the edit.
    #[allow(clippy::too_many_arguments)]
    pub fn execute_workspace_edit_action(
        &mut self,
        registry: &ToolRegistry,
        gate: &PolicyGate,
        workspace_executor: &WorkspaceToolExecutor,
        read_only_executor: &ReadOnlyToolExecutor,
        workspace: &std::path::Path,
        action: &ModelActionEnvelope,
        step_id: impl Into<String>,
        approved: bool,
    ) -> Result<ToolCallOutput, LoopControllerError> {
        // Preserve the legacy explicit-action API's budgeting contract. The
        // resolved provider entry point enforces its shared tool-call budget.
        let result = self.execute_workspace_edit_action_recorded(
            registry,
            gate,
            workspace_executor,
            read_only_executor,
            workspace,
            action,
            step_id,
            approved,
            false,
            false,
            None,
            &mut WorkspaceActionProgress::default(),
        );
        self.finish_action_progress(result)
    }

    fn check_workspace_alignment(
        &mut self,
        workspace: &std::path::Path,
        relative_path: &str,
        step_id: &str,
    ) -> Result<(), LoopControllerError> {
        // Only the host-bound plan target is stage evidence, never the model summary.
        validate_workspace_step_id(step_id)?;
        let target = self.markdown_plan_target.as_ref();
        let report = crate::drift_guard::check_goal_alignment(
            &self.goal,
            target.map(|(_, path)| path.as_str()),
            &[relative_path.to_owned()],
        );
        let mismatch = target.is_some_and(|(root, path)| {
            root != workspace || std::path::Path::new(path) != std::path::Path::new(relative_path)
        });
        let (decision, reason) = if !report.out_of_scope_files.is_empty() {
            ("block", "outside_goal_scope")
        } else if mismatch {
            ("block", "plan_target_mismatch")
        } else if report.missing_stage_goal {
            ("warn", "missing_stage_goal")
        } else {
            ("allow", "within_goal_and_plan")
        };
        let blocked = decision == "block";
        let audit_seq = self.append_model_event(
            "goal_alignment_checked",
            &format!("{step_id}:goal_alignment"),
            json!({
                "step_id": step_id,
                "decision": decision,
                "reason": reason,
                "human_intervention_required": blocked,
                "missing_stage_goal": report.missing_stage_goal,
                "outside_scope_count": report.out_of_scope_files.len(),
                "plan_target_mismatch": mismatch,
            }),
        )?;
        if blocked {
            return Err(LoopControllerError::PolicyDenied {
                decision: PolicyDecision::Block,
                reason: reason.into(),
                audit_seq: Some(audit_seq),
            });
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_workspace_edit_action_recorded(
        &mut self,
        registry: &ToolRegistry,
        gate: &PolicyGate,
        workspace_executor: &WorkspaceToolExecutor,
        read_only_executor: &ReadOnlyToolExecutor,
        workspace: &std::path::Path,
        action: &ModelActionEnvelope,
        step_id: impl Into<String>,
        approved: bool,
        enforce_budget: bool,
        draft: bool,
        write_check: Option<&dyn Fn() -> Result<(), LoopControllerError>>,
        progress: &mut WorkspaceActionProgress,
    ) -> Result<ToolCallOutput, LoopControllerError> {
        self.prepare_action()?;
        self.last_verification = None;
        action.validate()?;
        let recipe_ref = tool_recipe_ref(registry, &action.tool_id);
        workspace_executor
            .map_action(registry, workspace, action)
            .map_err(|error| LoopControllerError::WorkspaceToolExecution(error.to_string()))?;
        if tool_recipe_ref(registry, &action.verification.verifier_tool_id).as_deref()
            != Some("markdown-link-check")
            || action.verification.parameters != json!({"path": action.parameters["path"]})
        {
            return Err(LoopControllerError::WorkspaceToolExecution(
                "Markdown verification must target the edited file".into(),
            ));
        }
        let step_id = step_id.into();
        validate_tool_call_identity_inputs(&self.loop_run.loop_run_id, &step_id, &action.tool_id)?;
        let relative_path = action.parameters["path"].as_str().ok_or_else(|| {
            LoopControllerError::WorkspaceToolExecution("missing edit path".into())
        })?;
        self.check_workspace_alignment(workspace, relative_path, &step_id)?;
        let request = PolicyRequest {
            policy_event_id: self
                .event_log
                .invocation_id(&self.loop_run.loop_run_id, &format!("{step_id}:policy"))?,
            tool_id: action.tool_id.clone(),
            project_id: self.goal.project_id.clone(),
            goal_id: self.goal.goal_id.clone(),
            task_run_id: self.loop_run.task_run_id.clone(),
            loop_run_id: self.loop_run.loop_run_id.clone(),
            step_id: step_id.clone(),
            correlation_id: self.loop_run.loop_run_id.clone(),
            human_steering_mode: self.goal.human_steering_mode,
        };
        let decision = gate.evaluate(registry, &self.goal, &request);
        let policy_seq = gate.record_decision(&mut self.event_log, &request, &decision)?;
        // Bind authority to the complete validated action, not model summary text.
        // Only the digest is persisted; the parameters never enter the approval log.
        let action_bytes = serde_json::to_vec(action).map_err(|_| {
            LoopControllerError::WorkspaceToolExecution("action binding failed".into())
        })?;
        let capability = format!("workspace-edit:{:x}", Sha256::digest(action_bytes));
        let permitted = match decision.decision {
            PolicyDecision::Allow => true,
            PolicyDecision::RequireHumanApproval => {
                self.policy_approval_allows(&request, &decision, policy_seq, approved, &capability)?
            }
            PolicyDecision::RequireCheckpoint | PolicyDecision::Warn | PolicyDecision::Block => {
                false
            }
        };
        if !permitted {
            self.append_model_event(
                "model_action_failed",
                &format!("{step_id}:action_failed"),
                json!({"action_id": action.action_id, "tool_id": action.tool_id, "phase": "approval"}),
            )?;
            return Err(LoopControllerError::PolicyDenied {
                decision: decision.decision,
                audit_seq: Some(policy_seq),
                reason: if decision.decision == PolicyDecision::RequireHumanApproval {
                    "workspace edit approval was not provided".into()
                } else {
                    "workspace edit was denied by policy".into()
                },
            });
        }
        // Authorization alone cannot make an unaudited mutation safe. Keep
        // these requirements local to workspace edits, not read-only tools.
        if self.checkpoint_store.is_none() {
            return Err(LoopControllerError::WorkspaceToolExecution(
                "workspace edit requires a checkpoint store".into(),
            ));
        }
        if self.side_effect_ledger.is_none() {
            return Err(LoopControllerError::WorkspaceToolExecution(
                "workspace edit requires a side-effect ledger".into(),
            ));
        }
        if enforce_budget
            && self
                .budget
                .max_tool_calls
                .saturating_sub(self.budget.tool_calls_used)
                < 2
        {
            self.append_model_event(
                "loop_budget_exhausted",
                &format!("{step_id}:budget:workspace_edit"),
                json!({"budget_kind": "ToolCalls", "required_calls": 2}),
            )?;
            return Err(LoopControllerError::BudgetExhausted(BudgetKind::ToolCalls));
        }
        if let Some(check) = write_check {
            check()?;
        }
        let execution_approved = permitted;
        let replacement = action.parameters["replacement"].as_str().ok_or_else(|| {
            LoopControllerError::WorkspaceToolExecution("missing edit replacement".into())
        })?;
        // Reject oversized input before capture, audit checkpoints or mutation:
        // a replacement must fit the same complete post-edit verification budget.
        if ["expected", "replacement"].iter().any(|key| {
            action
                .parameters
                .get(key)
                .and_then(|value| value.as_str())
                .is_some_and(|value| value.len() > MAX_WORKSPACE_VERIFICATION_BYTES)
        }) {
            return Err(LoopControllerError::WorkspaceToolExecution(
                "workspace edit input exceeds verification limit".into(),
            ));
        }
        if draft {
            let invalid = || {
                LoopControllerError::WorkspaceToolExecution(
                    "invalid Markdown draft target or expected content".into(),
                )
            };
            let relative = crate::workspace_edit::safe_relative_path(relative_path)
                .filter(|path| self.goal.is_within_scope(path))
                .filter(|path| path.ends_with(".md") || path.ends_with(".markdown"))
                .ok_or_else(invalid)?;
            let source = crate::workspace_edit::checked_existing_file(workspace, &relative)
                .map_err(|_| invalid())?;
            let current = crate::workspace_read::read_single_link_regular_bounded(
                &source,
                MAX_WORKSPACE_VERIFICATION_BYTES,
            )
            .map_err(|_| invalid())?;
            let expected = action.parameters["expected"].as_str().ok_or_else(invalid)?;
            if current != expected.as_bytes() {
                return Err(invalid());
            }
            let missing =
                crate::workspace_edit::check_markdown_link_targets(workspace, &source, replacement)
                    .missing_links
                    .len();
            if missing != 0 {
                let mut budget = self.budget.clone();
                budget
                    .consume_verification_failure()
                    .map_err(LoopControllerError::BudgetExhausted)?;
                let sequence = self.append_model_event(
                    "markdown_draft_rejected",
                    &format!("{step_id}:draft_rejected"),
                    json!({"missing_local_links": missing}),
                )?;
                self.budget = budget;
                self.sync_task_run_budget();
                let rejection = LoopControllerError::MarkdownDraftRejected { missing, sequence };
                if let Err(close_error) =
                    self.record_budget_charge("task_run_verification_failure_consumed", json!({}))
                {
                    return Err(LoopControllerError::ObservationAndCloseFailed {
                        original_error: Box::new(rejection),
                        close_error: Box::new(close_error),
                    });
                }
                return Err(rejection);
            }
        }
        let snapshot = if let Some(snapshot_store) = self.snapshot_store.clone() {
            let snapshot_id =
                controller_snapshot_id(&self.loop_run.loop_run_id, &step_id, &action.action_id);
            let expected = action.parameters["expected"].as_str().ok_or_else(|| {
                LoopControllerError::WorkspaceToolExecution("missing expected content".into())
            })?;
            let metadata = if self.snapshot_requires_expected {
                if replacement.len() > crate::workspace_snapshot::MAX_SNAPSHOT_BYTES {
                    return Err(LoopControllerError::WorkspaceSnapshot(
                        "replacement exceeds snapshot restore limit".into(),
                    ));
                }
                snapshot_store.capture_matching(
                    workspace,
                    &self.goal,
                    relative_path,
                    &snapshot_id,
                    expected,
                )
            } else {
                snapshot_store.capture(workspace, &self.goal, relative_path, &snapshot_id)
            }
            .map_err(|error| LoopControllerError::WorkspaceSnapshot(error.to_string()))?;
            self.append_model_event(
                "workspace_snapshot_captured",
                &format!("{step_id}:snapshot_captured"),
                json!({
                    "snapshot_id": metadata.snapshot_id,
                    "relative_path": metadata.relative_path,
                    "before_hash": metadata.before_hash,
                    "bytes_before": metadata.bytes_before,
                }),
            )?;
            Some((metadata.snapshot_id, metadata.before_hash))
        } else {
            None
        };
        let snapshot_id = snapshot
            .as_ref()
            .map(|(snapshot_id, _)| snapshot_id.clone());
        let before_hash = workspace_file_hash(workspace, relative_path)?;
        if self.snapshot_requires_expected
            && snapshot.is_some()
            && action.parameters["expected"]
                .as_str()
                .is_some_and(|expected| {
                    workspace_content_hash(relative_path, expected.as_bytes()) != before_hash
                })
        {
            return Err(LoopControllerError::WorkspaceSnapshot(
                "workspace changed after snapshot capture".into(),
            ));
        }
        let mut checkpoint_side_effect_refs = vec![format!("{step_id}:side-effect")];
        if let Some(snapshot_id) = &snapshot_id {
            checkpoint_side_effect_refs.push(format!("snapshot:{snapshot_id}"));
        }
        let checkpoint_store = self.checkpoint_store.as_ref().ok_or_else(|| {
            LoopControllerError::WorkspaceToolExecution(
                "workspace edit requires a checkpoint store".into(),
            )
        })?;
        let expected_hash = workspace_content_hash(relative_path, replacement.as_bytes());
        checkpoint_store.append_write_intent(
            CheckpointMetadata {
                checkpoint_id: format!("{step_id}:checkpoint:before-write"),
                goal_id: self.goal.goal_id.clone(),
                loop_run_id: self.loop_run.loop_run_id.clone(),
                step_id: Some(step_id.clone()),
                files: vec![relative_path.to_owned()],
                diff_boundary: format!("before={before_hash};after=pending"),
                recoverability: "local_workspace_restore_or_escalate".into(),
                side_effect_refs: checkpoint_side_effect_refs.clone(),
                created_at: chrono::Utc::now().to_rfc3339(),
            },
            expected_hash.clone(),
        )?;
        let mut start_payload = json!({"action_id": action.action_id, "tool_id": action.tool_id});
        if let Some(hash) = &self.workspace_root_hash {
            start_payload["workspace_root_hash"] = json!(hash);
        }
        let mutation_started_sequence = self.append_model_event(
            "model_action_started",
            &format!("{step_id}:action_started"),
            start_payload,
        )?;
        self.start_action_progress()?;
        self.prepare_action()?;
        let tool_call_id = tool_call_identity(
            &self.loop_run.loop_run_id,
            mutation_started_sequence,
            &step_id,
            &action.tool_id,
        )?;
        self.record_tool_call_record(
            registry,
            &action.tool_id,
            &step_id,
            &tool_call_id,
            "started",
            "workspace edit started; output withheld",
        )?;
        self.record_tool_audit(
            registry,
            &action.tool_id,
            &step_id,
            "started",
            "workspace edit approved; mutation started",
        )?;
        self.report_progress(
            ProgressSubject::Tool,
            format!("{step_id}:workspace_write"),
            ProgressStatus::Started,
            Some("workspace mutation started"),
            None,
        )?;
        if let Some((snapshot_id, _snapshot_before_hash)) = &snapshot {
            self.snapshot_bindings.insert(
                snapshot_id.clone(),
                SnapshotBinding {
                    workspace: workspace.to_path_buf(),
                    step_id: step_id.clone(),
                    relative_path: relative_path.to_owned(),
                },
            );
        }
        if enforce_budget {
            self.budget
                .consume_tool_call()
                .map_err(LoopControllerError::BudgetExhausted)?;
            self.sync_task_run_budget();
            if self.observation.is_some() {
                self.record_tool_charge(&step_id, &action.tool_id)?;
            }
        }
        progress.tool_calls += 1;
        let previous_effect = self.interrupt_effect;
        self.interrupt_effect = interrupt::Effect::Uncertain;
        let action_output = match write_check
            .map_or(Ok(()), |check| check())
            .map_err(|error| (error.to_string(), false))
            .and_then(|()| {
                workspace_executor
                    .execute(
                        registry,
                        workspace,
                        &self.goal,
                        ToolCallInput {
                            tool_id: action.tool_id.clone(),
                            arguments: action.parameters.clone(),
                        },
                        execution_approved,
                    )
                    .map_err(|error| {
                        let io_failure = matches!(
                            error,
                            crate::tool_executor::WorkspaceToolExecutionError::Edit(
                                crate::workspace_edit::WorkspaceEditError::Io { .. }
                            )
                        );
                        (error.to_string(), io_failure)
                    })
            }) {
            Ok(output) => output,
            Err((error, io_failure)) => {
                let _ = self.report_progress(
                    ProgressSubject::Tool,
                    format!("{step_id}:workspace_write"),
                    ProgressStatus::Failed,
                    Some("workspace mutation failed"),
                    None,
                );
                // Directory sync can fail after publication. A concurrent edit can
                // also change the target between the checkpoint and execution.
                let after_boundary = workspace_file_hash(workspace, relative_path)
                    .unwrap_or_else(|_| "unavailable".into());
                let uncertain = after_boundary != before_hash || io_failure;
                if uncertain {
                    self.append_workspace_recovery_required(
                        &step_id,
                        relative_path,
                        &checkpoint_side_effect_refs,
                        crate::audit_store::RecoveryAction::ManualIntervention,
                    )?;
                } else {
                    self.interrupt_effect = previous_effect;
                }
                self.record_tool_audit(
                    registry,
                    &action.tool_id,
                    &step_id,
                    if uncertain { "uncertain" } else { "failed" },
                    "workspace edit failed before verification",
                )?;
                self.record_tool_call_record(
                    registry,
                    &action.tool_id,
                    &step_id,
                    &tool_call_id,
                    "failed",
                    "workspace edit failed; error redacted",
                )?;
                self.append_model_event(
                    "model_action_failed",
                    &format!("{step_id}:action_failed"),
                    json!({"action_id": action.action_id, "tool_id": action.tool_id, "recipe_ref": recipe_ref, "phase": "execute"}),
                )?;
                if let Some(store) = &self.checkpoint_store {
                    store.append(&CheckpointMetadata {
                        checkpoint_id: format!("{step_id}:checkpoint:write-failed"),
                        goal_id: self.goal.goal_id.clone(),
                        loop_run_id: self.loop_run.loop_run_id.clone(),
                        step_id: Some(step_id.clone()),
                        files: vec![relative_path.to_owned()],
                        diff_boundary: format!("before={before_hash};after={after_boundary}"),
                        recoverability: if uncertain {
                            WORKSPACE_WRITE_UNCERTAIN
                        } else {
                            "write_failed_local_workspace_restore_or_escalate"
                        }
                        .into(),
                        side_effect_refs: checkpoint_side_effect_refs.clone(),
                        created_at: chrono::Utc::now().to_rfc3339(),
                    })?;
                }
                return Err(LoopControllerError::WorkspaceToolExecution(error));
            }
        };
        progress.changed = action_output.changed;
        let after_hash = workspace_file_hash(workspace, relative_path)?;
        self.append_model_event(
            "file_change_recorded",
            &format!("{step_id}:file_change_recorded"),
            json!({"action_id": action.action_id, "tool_id": action.tool_id, "recipe_ref": recipe_ref, "path": action.parameters.get("path").and_then(|value| value.as_str())}),
        )?;
        self.record_tool_audit(
            registry,
            &action.tool_id,
            &step_id,
            "completed",
            "workspace edit completed; output redacted",
        )?;
        self.record_tool_call_record(
            registry,
            &action.tool_id,
            &step_id,
            &tool_call_id,
            "completed",
            "workspace edit completed; output redacted",
        )?;
        if previous_effect != interrupt::Effect::Uncertain {
            self.interrupt_effect = interrupt::Effect::Known;
        }
        self.report_progress(
            ProgressSubject::Tool,
            format!("{step_id}:workspace_write"),
            ProgressStatus::Completed,
            Some("workspace mutation completed"),
            None,
        )?;
        let verification_action = ModelActionEnvelope {
            schema_version: action.schema_version,
            action_id: action.action_id.clone(),
            tool_id: action.verification.verifier_tool_id.clone(),
            parameters: action.verification.parameters.clone(),
            path_scope: action.path_scope.clone(),
            verification: VerificationContract {
                verifier_tool_id: action.verification.verifier_tool_id.clone(),
                parameters: action.verification.parameters.clone(),
            },
        };
        let verification_output = match self.execute_read_only_tool_recorded(
            registry,
            gate,
            read_only_executor,
            workspace,
            ToolCallInput {
                tool_id: verification_action.tool_id,
                arguments: verification_action.parameters,
            },
            format!("{step_id}:verification"),
            Some((progress, enforce_budget)),
            Some(VerificationBinding::Markdown(&expected_hash)),
        ) {
            Ok(output) => output,
            Err(error) if self.observation_interrupted() => return Err(error),
            Err(error) => {
                self.record_tool_audit(
                    registry,
                    &action.tool_id,
                    &step_id,
                    "verification_failed",
                    "workspace edit verification failed",
                )?;
                self.append_model_event(
                    "model_action_failed",
                    &format!("{step_id}:verification_failed"),
                    json!({"action_id": action.action_id, "tool_id": action.tool_id, "recipe_ref": recipe_ref, "phase": "verification"}),
                )?;
                if let Some(store) = &self.checkpoint_store {
                    store.append(&CheckpointMetadata {
                        checkpoint_id: format!("{step_id}:checkpoint:verification-failed"),
                        goal_id: self.goal.goal_id.clone(),
                        loop_run_id: self.loop_run.loop_run_id.clone(),
                        step_id: Some(step_id.clone()),
                        files: vec![relative_path.to_owned()],
                        diff_boundary: format!("before={before_hash};after={after_hash}"),
                        recoverability: "verification_failed_local_workspace_restore_or_escalate"
                            .into(),
                        side_effect_refs: checkpoint_side_effect_refs.clone(),
                        created_at: chrono::Utc::now().to_rfc3339(),
                    })?;
                }
                self.append_workspace_recovery_required(
                    &step_id,
                    relative_path,
                    &checkpoint_side_effect_refs,
                    crate::audit_store::RecoveryAction::RestoreRequired,
                )?;
                return Err(error);
            }
        };
        if let Err(failure) = check_markdown_links(&verification_output.result) {
            self.record_attempt_verification("failed");
            // Keep the original verification error and recovery evidence even
            // when the failure allowance is exhausted.
            let mut next_budget = self.budget.clone();
            let charged = enforce_budget && next_budget.consume_verification_failure().is_ok();
            if charged && self.observation.is_none() {
                self.budget = next_budget.clone();
                self.sync_task_run_budget();
            }
            let (class, count, reason) = match failure {
                MarkdownLinkFailure::Missing(count) => (
                    "missing_local_links",
                    Some(count),
                    "workspace edit verification reported missing local links",
                ),
                MarkdownLinkFailure::InvalidEvidence => (
                    "invalid_link_evidence",
                    None,
                    "workspace edit verification returned invalid link evidence",
                ),
            };
            self.record_tool_audit(
                registry,
                &action.tool_id,
                &step_id,
                "verification_failed",
                reason,
            )?;
            let failure_sequence = self.append_model_event(
                "model_action_failed",
                &format!("{step_id}:verification_failed"),
                json!({
                    "action_id": action.action_id,
                    "tool_id": action.tool_id,
                    "recipe_ref": recipe_ref,
                    "phase": "verification",
                    "verification_failure": class,
                    "consecutive_verification_failures": next_budget.consecutive_verification_failures,
                    "missing_local_links": count,
                    "verification_sequence": progress.verification_sequence,
                }),
            )?;
            if let Some(store) = &self.checkpoint_store {
                store.append(&CheckpointMetadata {
                    checkpoint_id: format!("{step_id}:checkpoint:verification-failed"),
                    goal_id: self.goal.goal_id.clone(),
                    loop_run_id: self.loop_run.loop_run_id.clone(),
                    step_id: Some(step_id.clone()),
                    files: vec![relative_path.to_owned()],
                    diff_boundary: format!("before={before_hash};after={after_hash}"),
                    recoverability: "verification_failed_local_workspace_restore_or_escalate"
                        .into(),
                    side_effect_refs: checkpoint_side_effect_refs.clone(),
                    created_at: chrono::Utc::now().to_rfc3339(),
                })?;
            }
            self.append_workspace_recovery_required(
                &step_id,
                relative_path,
                &checkpoint_side_effect_refs,
                crate::audit_store::RecoveryAction::RestoreRequired,
            )?;
            // Do not let an uncertain budget append suppress the recovery instruction.
            let error = LoopControllerError::WorkspaceToolExecution(reason.into());
            if charged && self.observation.is_some() {
                self.budget = next_budget;
                self.sync_task_run_budget();
                if let Err(close_error) =
                    self.record_budget_charge("task_run_verification_failure_consumed", json!({}))
                {
                    return Err(LoopControllerError::ObservationAndCloseFailed {
                        original_error: Box::new(error),
                        close_error: Box::new(close_error),
                    });
                }
            }
            // Only a conclusive link failure with recorded recovery evidence
            // can close this call. Invalid verifier output stays unresolved.
            if count.is_some() {
                progress.missing_links_failure_sequence = Some(failure_sequence);
            }
            return Err(error);
        }
        progress.verification_passed = true;
        if enforce_budget
            && self.observation.is_none()
            && self.budget.consecutive_verification_failures != 0
        {
            self.budget.record_verification_passed();
            self.sync_task_run_budget();
        }
        if let Some(store) = &self.checkpoint_store {
            store.append(&CheckpointMetadata {
                checkpoint_id: format!("{step_id}:checkpoint:after-write"),
                goal_id: self.goal.goal_id.clone(),
                loop_run_id: self.loop_run.loop_run_id.clone(),
                step_id: Some(step_id.clone()),
                files: vec![relative_path.to_owned()],
                diff_boundary: format!("before={before_hash};after={after_hash}"),
                recoverability: "verified_local_workspace_restore_or_escalate".into(),
                side_effect_refs: checkpoint_side_effect_refs.clone(),
                created_at: chrono::Utc::now().to_rfc3339(),
            })?;
        }
        self.append_model_event(
            "model_action_verified",
            &format!("{step_id}:action_verified"),
            json!({
                "action_id": action.action_id,
                "tool_id": action.tool_id,
                "recipe_ref": recipe_ref,
                "verifier_tool_id": action.verification.verifier_tool_id,
                "verification_sequence": progress.verification_sequence,
            }),
        )?;
        self.record_attempt_verification("passed");
        if enforce_budget
            && self.observation.is_some()
            && self.budget.consecutive_verification_failures != 0
        {
            self.budget.record_verification_passed();
            self.sync_task_run_budget();
            self.record_budget_charge("task_run_verification_failures_reset", json!({}))?;
        }
        Ok(ToolCallOutput {
            summary: format!(
                "workspace edit completed; verification: {}",
                verification_output.summary
            ),
            result: serde_json::json!({"action_id": action.action_id, "verified": true}),
        })
    }

    fn execute_model_action_with_audit(
        &mut self,
        registry: &ToolRegistry,
        gate: &PolicyGate,
        executor: &ReadOnlyToolExecutor,
        workspace: &std::path::Path,
        action: &ModelActionEnvelope,
        step_id: impl Into<String>,
    ) -> Result<ModelActionExecution, ModelActionFailure> {
        self.last_verification = None;
        if let Err(error) = action.validate() {
            return Err(ModelActionFailure {
                error: error.into(),
                attempted_tool_calls: 0,
                verification_started: false,
            });
        }
        let mapped = executor
            .map_action(registry, workspace, action)
            .map_err(|error| ModelActionFailure {
                error: error.into(),
                attempted_tool_calls: 0,
                verification_started: false,
            })?;
        let binding = match &mapped {
            StructuredToolAction::ReadFileVersion {
                path,
                expected_sha256,
            }
            | StructuredToolAction::RgFixedVersion {
                path,
                expected_sha256,
                ..
            } => Some(VerificationBinding::Source {
                path,
                digest: expected_sha256,
            }),
            _ => None,
        };
        let step_id = step_id.into();
        if let Err(error) = self.append_model_event(
            "model_action_started",
            &format!("{step_id}:action_started"),
            json!({"action_id": action.action_id, "tool_id": action.tool_id}),
        ) {
            return Err(ModelActionFailure {
                error,
                attempted_tool_calls: 0,
                verification_started: false,
            });
        }
        self.start_action_progress()
            .map_err(|error| ModelActionFailure {
                error,
                attempted_tool_calls: 0,
                verification_started: false,
            })?;
        let action_output = match self.execute_read_only_tool(
            registry,
            gate,
            executor,
            workspace,
            ToolCallInput {
                tool_id: action.tool_id.clone(),
                arguments: action.parameters.clone(),
            },
            step_id.clone(),
        ) {
            Ok(output) => output,
            Err(error) => {
                // A pause or cancellation precedes registration even if its report fails.
                let interrupted =
                    matches!(self.status(), LoopStatus::Paused | LoopStatus::Cancelled);
                return Err(ModelActionFailure {
                    error,
                    attempted_tool_calls: u32::from(!interrupted),
                    verification_started: false,
                });
            }
        };

        let verification_action = ModelActionEnvelope {
            schema_version: action.schema_version,
            action_id: action.action_id.clone(),
            tool_id: action.verification.verifier_tool_id.clone(),
            parameters: action.verification.parameters.clone(),
            path_scope: action.path_scope.clone(),
            verification: VerificationContract {
                verifier_tool_id: action.verification.verifier_tool_id.clone(),
                parameters: action.verification.parameters.clone(),
            },
        };
        if let Err(error) = executor.map_action(registry, workspace, &verification_action) {
            return Err(ModelActionFailure {
                error: error.into(),
                attempted_tool_calls: 1,
                verification_started: false,
            });
        }
        let mut progress = WorkspaceActionProgress::default();
        let verification_output = match self.execute_read_only_tool_recorded(
            registry,
            gate,
            executor,
            workspace,
            ToolCallInput {
                tool_id: verification_action.tool_id.clone(),
                arguments: verification_action.parameters.clone(),
            },
            format!("{step_id}:verification"),
            Some((&mut progress, false)),
            binding,
        ) {
            Ok(output) => output,
            Err(error) => {
                let interrupted =
                    matches!(self.status(), LoopStatus::Paused | LoopStatus::Cancelled);
                return Err(ModelActionFailure {
                    error,
                    attempted_tool_calls: 1 + u32::from(!interrupted),
                    verification_started: progress.verification_started,
                });
            }
        };
        let verifier_recipe = registry
            .get(&verification_action.tool_id)
            .and_then(|profile| profile.recipe_ref.as_deref());
        if !read_only_verification_passed(verifier_recipe, &verification_output.result) {
            self.record_attempt_verification("failed");
            return Err(ModelActionFailure {
                error: LoopControllerError::ReadOnlyVerificationFailed,
                attempted_tool_calls: 2,
                verification_started: true,
            });
        }
        if let Err(error) = self.append_model_event(
            "model_action_verified",
            &format!("{step_id}:action_verified"),
            json!({
                "action_id": action.action_id,
                "tool_id": action.tool_id,
                "verifier_tool_id": action.verification.verifier_tool_id,
            }),
        ) {
            return Err(ModelActionFailure {
                error,
                attempted_tool_calls: 2,
                verification_started: true,
            });
        }
        self.record_attempt_verification("passed");
        Ok(ModelActionExecution {
            action_id: action.action_id.clone(),
            tool_id: action.tool_id.clone(),
            action_output,
            verification_output,
        })
    }

    fn record_tool_audit(
        &self,
        registry: &ToolRegistry,
        tool_id: &str,
        step_id: &str,
        status: &str,
        summary: &str,
    ) -> Result<(), LoopControllerError> {
        let occurred_at = chrono::Utc::now().to_rfc3339();
        if let Some(store) = &self.trace_store {
            store.append(&TraceRecord {
                trace_id: format!("{step_id}:tool:{status}"),
                goal_id: Some(self.goal.goal_id.clone()),
                loop_run_id: Some(self.loop_run.loop_run_id.clone()),
                step_id: Some(step_id.to_owned()),
                kind: format!("tool_{status}"),
                summary: summary.to_owned(),
                occurred_at: occurred_at.clone(),
            })?;
        }
        if let Some(ledger) = &self.side_effect_ledger {
            let class = registry
                .get(tool_id)
                .map(|profile| format!("{:?}", profile.side_effect_class).to_ascii_lowercase())
                .unwrap_or_else(|| "unknown".into());
            ledger.append(&SideEffectRecord {
                side_effect_id: format!("{step_id}:side-effect"),
                goal_id: self.goal.goal_id.clone(),
                loop_run_id: self.loop_run.loop_run_id.clone(),
                tool_id: tool_id.to_owned(),
                class,
                status: status.to_owned(),
                summary: summary.to_owned(),
                created_at: occurred_at.clone(),
            })?;
        }
        Ok(())
    }

    fn record_tool_call_record(
        &self,
        registry: &ToolRegistry,
        tool_id: &str,
        step_id: &str,
        tool_call_id: &str,
        status: &str,
        summary: &str,
    ) -> Result<(), LoopControllerError> {
        let Some(store) = &self.tool_call_store else {
            return Ok(());
        };
        let class = registry
            .get(tool_id)
            .map(|profile| format!("{:?}", profile.side_effect_class).to_ascii_lowercase())
            .unwrap_or_else(|| "unknown".into());
        store.append(&crate::domain::ToolCallRecord {
            tool_call_id: tool_call_id.to_owned(),
            tool_id: tool_id.to_owned(),
            project_id: self.goal.project_id.clone(),
            goal_id: self.goal.goal_id.clone(),
            task_run_id: self.loop_run.task_run_id.clone(),
            loop_run_id: self.loop_run.loop_run_id.clone(),
            step_id: step_id.to_owned(),
            side_effect_class: class,
            status: status.to_owned(),
            summary: summary.to_owned(),
            created_at: chrono::Utc::now().to_rfc3339(),
        })?;
        Ok(())
    }

    fn assess_upgrade_host_quality(
        &mut self,
        step_id: &str,
        route_decision_id: &str,
        observation: QualityObservation,
    ) -> Result<QualityAssessment, LoopControllerError> {
        let mut assessment = QualityAssessment::from_observation(observation);
        // This pure-model callback has no verifier. Never log its claim as proof.
        if assessment.status == QualityStatus::Verified {
            assessment =
                QualityAssessment::new(QualityStatus::Failed, QualitySignal::InsufficientEvidence);
        }
        self.append_quality_assessment(
            &format!("{step_id}:host"),
            Some(route_decision_id),
            assessment.clone(),
            "host_quality",
        )?;
        // Pure-model quality cannot grant tool, verification, provider or
        // security failures authority to upgrade or accept a response.
        if observation.security_boundary
            || observation.provider_timeout
            || observation.provider_unavailable
            || observation.usage_budget_exceeded
            || observation.structured_output_valid == Some(false)
            || observation.verification_failed
            || observation.verification_passed
            || observation.tool_result_failed
            || observation.output_truncated
            || observation.latency_budget_exceeded
        {
            let audit_seq = self.append_model_event(
                "model_adaptation_stopped",
                &format!("{step_id}:upgrade_observation_not_authorized"),
                json!({
                    "route_decision_id": route_decision_id,
                    "step_id": step_id,
                    "action": "stop",
                    "reason": "upgrade_observation_not_authorized",
                    "status": assessment.status,
                    "signal": assessment.signal,
                }),
            )?;
            let cause = ModelAdapterError::ResolvedBindingMismatch {
                field: "upgrade_observation",
            };
            if observation.security_boundary {
                return Err(LoopControllerError::UpgradeSecurityBlocked { audit_seq, cause });
            }
            return Err(LoopControllerError::ModelAdapter(cause));
        }
        Ok(assessment)
    }

    fn append_quality_assessment(
        &mut self,
        step_id: &str,
        route_decision_id: Option<&str>,
        assessment: QualityAssessment,
        evidence_kind: &str,
    ) -> Result<u64, LoopControllerError> {
        self.append_provider_quality_assessment(
            step_id,
            route_decision_id,
            assessment,
            evidence_kind,
            false,
            None,
        )
    }

    // Ordinary adapters have no call ledger or provider usage contract.
    fn append_ordinary_quality_assessment(
        &mut self,
        step_id: &str,
        route_decision_id: Option<&str>,
        assessment: QualityAssessment,
        evidence_kind: &str,
        measurements: OrdinaryMeasurements,
    ) -> Result<u64, LoopControllerError> {
        self.append_model_event(
            "model_quality_assessed",
            &format!("{step_id}:quality_assessed"),
            json!({
                "route_decision_id": route_decision_id,
                "schema_version": assessment.schema_version,
                "status": assessment.status,
                "signal": assessment.signal,
                "evidence_kind": evidence_kind,
                "adapter_measurements": measurements,
            }),
        )
    }

    fn append_provider_quality_assessment(
        &mut self,
        step_id: &str,
        route_decision_id: Option<&str>,
        assessment: QualityAssessment,
        evidence_kind: &str,
        reported_model_differs: bool,
        measurements: Option<CallMeasurements<'_>>,
    ) -> Result<u64, LoopControllerError> {
        let mut payload = json!({
            "route_decision_id": route_decision_id,
            "schema_version": assessment.schema_version,
            "status": assessment.status,
            "signal": assessment.signal,
            "evidence_kind": evidence_kind,
        });
        if reported_model_differs {
            payload["reported_model_differs"] = json!(true);
        }
        if let Some(measurements) = measurements {
            payload["measurements"] = json!(measurements);
        }
        self.append_model_event(
            "model_quality_assessed",
            &format!("{step_id}:quality_assessed"),
            payload,
        )
    }

    fn append_model_event(
        &mut self,
        event_type: &str,
        event_id: &str,
        payload: serde_json::Value,
    ) -> Result<u64, LoopControllerError> {
        self.append_model_event_with_id(event_type, event_id, payload)
            .map(|(_, sequence)| sequence)
    }

    fn append_model_event_with_id(
        &mut self,
        event_type: &str,
        event_id: &str,
        payload: serde_json::Value,
    ) -> Result<(String, u64), LoopControllerError> {
        let result = self.append_model_event_inner(event_type, event_id, payload);
        if result.is_err() {
            self.block_reported_token_budget_for_audit();
        }
        result
    }

    fn block_reported_token_budget_for_audit(&mut self) {
        if let Some(budget) = self.task_run.reported_token_budget.as_mut() {
            budget.block_audit_failure();
        }
    }

    fn append_model_event_inner(
        &mut self,
        event_type: &str,
        event_id: &str,
        payload: serde_json::Value,
    ) -> Result<(String, u64), LoopControllerError> {
        let stored_id = match event_type {
            "goal_alignment_checked"
            | "tool_call_requested"
            | "tool_call_completed"
            | "tool_call_failed"
            | "model_action_failed" => self
                .event_log
                .invocation_id(&self.loop_run.loop_run_id, event_id)?,
            _ => self
                .event_log
                .controller_id(&self.loop_run.loop_run_id, event_id)?,
        };
        let event_id = stored_id.as_str();
        let event = self.model_event(event_type, event_id, payload)?;
        let route_decision_id = (event_type == "model_route_decided")
            .then(|| {
                event.payload["route_decision_id"]
                    .as_str()
                    .map(str::to_owned)
            })
            .flatten();
        let markdown_verified =
            event_type == "model_action_verified" && event.payload["tool_id"] == "edit_markdown";
        let sequence = self.event_log.append(event)?;
        // Stop diagnostics may follow loop completion. They cannot extend an
        // already finalized attempt's evidence after its durable receipt.
        if self.observation.is_some() && self.task_run.status != TaskRunStatus::Running {
            return Ok((stored_id, sequence));
        }
        let workspace_evidence = self.observation.is_some()
            && (matches!(
                event_type,
                "file_change_recorded"
                    | "workspace_recovery_required"
                    | "markdown_feedback_ready"
                    | "markdown_draft_rejected"
                    | "markdown_draft_attempt_switched"
                    | "markdown_draft_correction_authorized"
                    | "markdown_repair_claimed"
            ) || markdown_verified);
        if workspace_evidence
            || matches!(
                event_type,
                "model_route_decided"
                    | "model_route_fallback"
                    | "model_call_started"
                    | "model_call_failed"
                    | "model_call_completed"
                    | "model_call_draft_rejected"
                    | "model_call_verification_failed"
                    | "model_quality_assessed"
                    | "model_effect_upgraded"
                    | "model_adaptation_stopped"
                    | "loop_budget_exhausted"
                    | "no_progress_detected"
                    | "plan_execution_started"
                    | "goal_revised_and_plan_replaced"
                    | "plan_execution_stage_changed"
                    | "plan_execution_completed"
                    | "plan_execution_failed"
                    | "loop_stop_condition"
                    | "loop_failed"
            )
        {
            if let Some(attempt) = self.task_run.attempts.iter_mut().find(|attempt| {
                Some(attempt.attempt_id.as_str()) == self.task_run.current_attempt_id.as_deref()
            }) {
                if let Some(route_decision_id) = route_decision_id {
                    attempt.route_decision_id = Some(route_decision_id);
                }
                if !attempt
                    .evidence_refs
                    .iter()
                    .any(|reference| reference == event_id)
                {
                    attempt.evidence_refs.push(event_id.to_owned());
                }
                // Observation evidence is committed together at the
                // attempt boundary, not once per intermediate loop event.
                if self.observation.is_none() {
                    self.task_run.object_version += 1;
                }
            }
        }
        Ok((stored_id, sequence))
    }

    pub fn status(&self) -> LoopStatus {
        self.loop_run.status
    }

    pub fn evaluate_stop_condition(
        &mut self,
    ) -> Result<Option<LoopStopCondition>, LoopControllerError> {
        let condition = match self.loop_run.status {
            _ if self.interrupt_needs_review() => Some(LoopStopCondition::HumanRequired),
            LoopStatus::Completed => Some(LoopStopCondition::Completed),
            LoopStatus::Cancelled => Some(LoopStopCondition::Cancelled),
            LoopStatus::Failed => Some(LoopStopCondition::Failed),
            LoopStatus::Paused => Some(LoopStopCondition::Paused),
            LoopStatus::Running => {
                if self
                    .strategy
                    .as_ref()
                    .is_some_and(|decision| decision.approval_required)
                {
                    Some(LoopStopCondition::HumanRequired)
                } else if self.budget.steps_used >= self.budget.max_steps {
                    Some(LoopStopCondition::BudgetExhausted(BudgetKind::Steps))
                } else if self.budget.tool_calls_used >= self.budget.max_tool_calls {
                    Some(LoopStopCondition::BudgetExhausted(BudgetKind::ToolCalls))
                } else if self.budget.model_calls_used >= self.budget.max_model_calls {
                    Some(LoopStopCondition::BudgetExhausted(BudgetKind::ModelCalls))
                } else if self.no_progress.no_progress_steps
                    >= self.no_progress.max_no_progress_steps
                    || self.no_progress.same_action_repetitions
                        >= self.no_progress.max_same_action_repetitions
                {
                    Some(LoopStopCondition::NoProgress)
                } else {
                    None
                }
            }
        };
        let Some(condition) = condition else {
            self.last_recorded_stop_condition = None;
            return Ok(None);
        };
        self.record_stop_condition(condition)?;
        Ok(Some(condition))
    }

    fn record_stop_condition(
        &mut self,
        condition: LoopStopCondition,
    ) -> Result<(), LoopControllerError> {
        let key = match condition {
            LoopStopCondition::BudgetExhausted(kind) => {
                format!("{}:{kind:?}", condition.as_str())
            }
            _ => condition.as_str().to_owned(),
        };
        if self.last_recorded_stop_condition.as_deref() != Some(key.as_str()) {
            self.append_model_event(
                "loop_stop_condition",
                &format!(
                    "{}:stop:{key}:loop-v{}:strategy-v{}",
                    self.loop_run.loop_run_id, self.loop_run.object_version, self.strategy_revision
                ),
                json!({
                    "condition": condition.as_str(),
                    "budget_kind": match condition {
                        LoopStopCondition::BudgetExhausted(kind) => Some(format!("{kind:?}")),
                        _ => None,
                    },
                    "status": self.loop_run.status,
                }),
            )?;
            self.last_recorded_stop_condition = Some(key);
        }
        Ok(())
    }

    pub fn plan_execution(&self) -> Option<&PlanExecutionState> {
        self.plan_execution.as_ref()
    }

    pub fn begin_markdown_plan(
        &mut self,
        plan_revision: PlanRevision,
        workspace: &std::path::Path,
        relative_path: &str,
    ) -> Result<(), LoopControllerError> {
        if !workspace.is_absolute()
            || !(relative_path.ends_with(".md") || relative_path.ends_with(".markdown"))
            || std::path::Path::new(relative_path)
                .components()
                .any(|part| !matches!(part, std::path::Component::Normal(_)))
        {
            return Err(PlanExecutionError::InvalidPlanRevision.into());
        }
        self.begin_plan_execution(plan_revision)?;
        self.markdown_plan_target = Some((workspace.to_owned(), relative_path.to_owned()));
        Ok(())
    }

    pub fn begin_plan_execution(
        &mut self,
        plan_revision: PlanRevision,
    ) -> Result<&PlanExecutionState, LoopControllerError> {
        self.prepare_action()?;
        if self.plan_execution.is_some() {
            return Err(LoopControllerError::PlanExecutionAlreadyStarted);
        }
        // A fresh loop plan starts at the initial goal/plan revision. Later
        // revisions are produced only by revise_plan_objective.
        if plan_revision.revision != 1
            || plan_revision.parent_revision.is_some()
            || plan_revision.goal_revision != 1
        {
            return Err(PlanExecutionError::InvalidPlanRevision.into());
        }
        let binding = PlanRevisionBinding::new(&self.goal, &self.goal_revision, &plan_revision)
            .map_err(|_| PlanExecutionError::InvalidPlanRevision)?;
        let execution = PlanExecutionState::new(plan_revision)?;
        self.append_model_event(
            "plan_execution_started",
            &format!("{}:plan_execution_started", self.loop_run.loop_run_id),
            json!({
                "plan_id": execution.plan_revision.plan_id,
                "plan_revision": execution.plan_revision.revision,
                "goal_revision": execution.plan_revision.goal_revision,
                "stage": execution.stage,
            }),
        )?;
        self.plan_binding = Some(binding);
        self.last_verification = None;
        self.plan_execution = Some(execution);
        self.plan_execution
            .as_ref()
            .ok_or(LoopControllerError::PlanExecutionNotStarted)
    }

    /// A host-confirmed change to the same task. Keep the existing workspace,
    /// permissions and cumulative budget, and start a fresh planning stage.
    pub fn revise_plan_objective(
        &mut self,
        expected_goal_revision: u64,
        expected_plan_version: u64,
        objective: &str,
    ) -> Result<&PlanExecutionState, LoopControllerError> {
        self.prepare_action()?;
        let current = self
            .plan_execution
            .as_ref()
            .ok_or(LoopControllerError::PlanExecutionNotStarted)?;
        if current.is_terminal()
            || self.goal_revision.revision != expected_goal_revision
            || current.object_version != expected_plan_version
            || objective.trim().is_empty()
            || objective == self.goal.objective
        {
            return Err(PlanExecutionError::InvalidPlanRevision.into());
        }
        let mut budget = self.budget.clone();
        budget
            .consume_goal_revision()
            .map_err(LoopControllerError::BudgetExhausted)?;
        let mut goal = self.goal.clone();
        goal.objective = objective.into();
        goal.object_version = goal
            .object_version
            .checked_add(1)
            .ok_or(PlanExecutionError::InvalidPlanRevision)?;
        goal.updated_at = chrono::Utc::now().to_rfc3339();
        let revision = self
            .goal_revision
            .clone()
            .supersede()
            .map_err(|_| PlanExecutionError::InvalidPlanRevision)?;
        let mut plan = current
            .plan_revision
            .clone()
            .supersede()
            .map_err(|_| PlanExecutionError::InvalidPlanRevision)?;
        plan.goal_revision = revision.revision;
        let binding = PlanRevisionBinding::new(&goal, &revision, &plan)
            .map_err(|_| PlanExecutionError::InvalidPlanRevision)?;
        let mut replacement = PlanExecutionState::new(plan)?;
        replacement.object_version = current
            .object_version
            .checked_add(1)
            .ok_or(PlanExecutionError::InvalidPlanRevision)?;
        let parent_goal_revision = revision
            .parent_revision
            .ok_or(PlanExecutionError::InvalidPlanRevision)?;
        let parent_plan_revision = replacement
            .plan_revision
            .parent_revision
            .ok_or(PlanExecutionError::InvalidPlanRevision)?;
        let internal_event_id = format!(
            "{}:goal_revision:{}",
            self.loop_run.loop_run_id, revision.revision
        );
        let internal_payload = json!({
            "goal_revision": revision.revision,
            "parent_goal_revision": parent_goal_revision,
            "goal_object_version": goal.object_version,
            "plan_id": replacement.plan_revision.plan_id,
            "plan_revision": replacement.plan_revision.revision,
            "parent_plan_revision": parent_plan_revision,
            "object_version": replacement.object_version,
            "stage": replacement.stage,
            "goal_revisions_used": budget.goal_revisions_used,
        });
        if self.observation.is_some() && !self.repair_observation {
            // Internal plan event, formal goal/plan revision facts, and the
            // committed observation evidence boundary are four separate appends.
            if let Err(error) = self.event_log.ensure_memory_capacity(4) {
                self.block_reported_token_budget_for_audit();
                return Err(error.into());
            }
            let (internal_stored_id, _) = self.append_model_event_with_id(
                "goal_revised_and_plan_replaced",
                &internal_event_id,
                internal_payload,
            )?;
            let occurred_at = chrono::Utc::now().to_rfc3339();
            let payload = json!({
                "schema_version": 1,
                "goal_revision": revision.revision,
                "parent_goal_revision": parent_goal_revision,
                "goal_object_version": goal.object_version,
                "plan_id": replacement.plan_revision.plan_id,
                "plan_revision": replacement.plan_revision.revision,
                "parent_plan_revision": parent_plan_revision,
                "plan_object_version": replacement.object_version,
            });
            if let Err(error) = self.append_goal_revision_created(
                revision.revision,
                &internal_stored_id,
                &occurred_at,
                payload,
            ) {
                self.block_reported_token_budget_for_audit();
                return Err(error);
            }
            let invalidation = json!({
                "schema_version": 1,
                "invalidated_goal_revision": parent_goal_revision,
                "plan_id": replacement.plan_revision.plan_id,
                "invalidated_plan_revision": parent_plan_revision,
                "replacement_goal_revision": revision.revision,
                "replacement_plan_revision": replacement.plan_revision.revision,
            });
            if let Err(error) = self.append_plan_invalidated(
                replacement.plan_revision.revision,
                &internal_stored_id,
                &occurred_at,
                invalidation,
            ) {
                self.block_reported_token_budget_for_audit();
                return Err(error);
            }
            if let Err(error) = self.record_revision_evidence() {
                self.block_reported_token_budget_for_audit();
                return Err(error);
            }
            self.goal = goal;
            self.goal_revision = revision;
            self.last_verification = None;
            self.plan_binding = Some(binding);
            self.markdown_plan_hash = None;
            self.budget = budget;
            self.task_run.budget = self.budget.clone();
            self.task_run.heartbeat_at = Some(occurred_at);
            // goal_revision_created and plan_invalidated are two lifecycle facts;
            // the evidence boundary advanced object_version separately above.
            self.task_run.object_version += 2;
            return Ok(self.plan_execution.insert(replacement));
        }
        self.append_model_event(
            "goal_revised_and_plan_replaced",
            &internal_event_id,
            internal_payload,
        )?;
        self.goal = goal;
        self.goal_revision = revision;
        self.last_verification = None;
        self.plan_binding = Some(binding);
        self.markdown_plan_hash = None;
        self.budget = budget;
        self.sync_task_run_budget();
        Ok(self.plan_execution.insert(replacement))
    }

    fn append_goal_revision_created(
        &mut self,
        revision: u64,
        causation_id: &str,
        occurred_at: &str,
        payload: serde_json::Value,
    ) -> Result<(), LoopControllerError> {
        let local = format!(
            "{}:goal_revision_created:{}",
            self.loop_run.loop_run_id, revision
        );
        let event_id = self
            .event_log
            .controller_id(&self.loop_run.loop_run_id, &local)?;
        let mut event = EventEnvelope::new(
            "task_run",
            event_id,
            "goal_revision_created",
            &self.task_run.task_run_id,
            &self.loop_run.loop_run_id,
            payload,
        )?;
        event.project_id = Some(self.goal.project_id.clone());
        event.goal_id = Some(self.goal.goal_id.clone());
        event.task_id = Some(self.task_run.task_id.clone());
        event.task_run_id = Some(self.task_run.task_run_id.clone());
        event.attempt_id = self.task_run.current_attempt_id.clone();
        event.loop_run_id = Some(self.loop_run.loop_run_id.clone());
        event.causation_id = Some(causation_id.to_owned());
        event.occurred_at = occurred_at.to_owned();
        event.redaction_class = "metadata_only".into();
        self.event_log.append(event)?;
        Ok(())
    }

    fn append_plan_invalidated(
        &mut self,
        replacement_plan_revision: u64,
        causation_id: &str,
        occurred_at: &str,
        payload: serde_json::Value,
    ) -> Result<(), LoopControllerError> {
        let local = format!(
            "{}:plan_invalidated:{}",
            self.loop_run.loop_run_id, replacement_plan_revision
        );
        let event_id = self
            .event_log
            .controller_id(&self.loop_run.loop_run_id, &local)?;
        let mut event = EventEnvelope::new(
            "task_run",
            event_id,
            "plan_invalidated",
            &self.task_run.task_run_id,
            &self.loop_run.loop_run_id,
            payload,
        )?;
        event.project_id = Some(self.goal.project_id.clone());
        event.goal_id = Some(self.goal.goal_id.clone());
        event.task_id = Some(self.task_run.task_id.clone());
        event.task_run_id = Some(self.task_run.task_run_id.clone());
        event.attempt_id = self.task_run.current_attempt_id.clone();
        event.loop_run_id = Some(self.loop_run.loop_run_id.clone());
        event.causation_id = Some(causation_id.to_owned());
        event.occurred_at = occurred_at.to_owned();
        event.redaction_class = "metadata_only".into();
        self.event_log.append(event)?;
        Ok(())
    }

    pub fn advance_plan_execution(
        &mut self,
        next_stage: PlanExecutionStage,
    ) -> Result<&PlanExecutionState, LoopControllerError> {
        self.prepare_action()?;
        self.transition_plan(next_stage, None, None)
    }

    /// Bind host-supplied output without opening the file before tool authorization.
    pub fn begin_markdown_verification(
        &mut self,
        expected_content: &str,
    ) -> Result<&PlanExecutionState, LoopControllerError> {
        self.prepare_action()?;
        let (_, path) = self
            .markdown_plan_target
            .as_ref()
            .ok_or(LoopControllerError::PlanVerificationRequired)?;
        if expected_content.len() > MAX_WORKSPACE_VERIFICATION_BYTES {
            return Err(LoopControllerError::PlanVerificationRequired);
        }
        let hash = workspace_content_hash(path, expected_content.as_bytes());
        self.transition_plan(PlanExecutionStage::Verifying, None, Some(hash))
    }

    /// Finish a single Markdown plan using the policy-gated local link check.
    pub fn verify_markdown_plan(
        &mut self,
        registry: &ToolRegistry,
        gate: &PolicyGate,
    ) -> Result<&PlanExecutionState, LoopControllerError> {
        self.prepare_action()?;
        let plan = self
            .plan_execution
            .as_ref()
            .ok_or(LoopControllerError::PlanExecutionNotStarted)?;
        if plan.stage != PlanExecutionStage::Verifying {
            return Err(LoopControllerError::PlanNotCompleted(plan.stage));
        }
        let (workspace, relative_path) = self
            .markdown_plan_target
            .clone()
            .ok_or(LoopControllerError::PlanVerificationRequired)?;
        let hash = self
            .markdown_plan_hash
            .clone()
            .ok_or(LoopControllerError::PlanVerificationRequired)?;
        if tool_recipe_ref(registry, "markdown_link_check").as_deref()
            != Some("markdown-link-check")
        {
            return Err(LoopControllerError::PlanVerificationRequired);
        }
        let mut progress = WorkspaceActionProgress::default();
        let output = self.execute_read_only_tool_recorded(
            registry,
            gate,
            &ReadOnlyToolExecutor,
            &workspace,
            ToolCallInput {
                tool_id: "markdown_link_check".into(),
                arguments: json!({"path": relative_path}),
            },
            format!(
                "{}:plan-verify:{}",
                self.loop_run.loop_run_id, self.goal_revision.revision
            ),
            Some((&mut progress, true)),
            Some(VerificationBinding::Markdown(&hash)),
        )?;
        let stage = match check_markdown_links(&output.result) {
            Ok(()) => PlanExecutionStage::Completed,
            Err(_) => PlanExecutionStage::Failed,
        };
        self.transition_plan(stage, progress.verification_sequence, None)
    }

    fn transition_plan(
        &mut self,
        next_stage: PlanExecutionStage,
        verification_sequence: Option<u64>,
        expected_hash: Option<String>,
    ) -> Result<&PlanExecutionState, LoopControllerError> {
        let current = self
            .plan_execution
            .as_ref()
            .ok_or(LoopControllerError::PlanExecutionNotStarted)?;
        let from_stage = current.stage;
        self.plan_binding
            .as_ref()
            .ok_or(PlanExecutionError::InvalidPlanRevision)?
            .validate(&self.goal, &self.goal_revision, &current.plan_revision)
            .map_err(|_| PlanExecutionError::InvalidPlanRevision)?;
        let mut execution_snapshot = current.clone();
        execution_snapshot.advance(next_stage)?;
        if self.markdown_plan_target.is_some()
            && ((next_stage == PlanExecutionStage::Completed && verification_sequence.is_none())
                || (next_stage == PlanExecutionStage::Verifying && expected_hash.is_none()))
        {
            return Err(LoopControllerError::PlanVerificationRequired);
        }
        let event_type = match execution_snapshot.stage {
            PlanExecutionStage::Completed => "plan_execution_completed",
            PlanExecutionStage::Failed => "plan_execution_failed",
            _ => "plan_execution_stage_changed",
        };
        self.append_model_event(
            event_type,
            &format!(
                "{}:plan_execution:{}",
                self.loop_run.loop_run_id, execution_snapshot.object_version
            ),
            json!({
                "plan_id": execution_snapshot.plan_revision.plan_id,
                "plan_revision": execution_snapshot.plan_revision.revision,
                "goal_revision": execution_snapshot.plan_revision.goal_revision,
                "verification_sequence": verification_sequence,
                "expected_file_hash": expected_hash.as_ref().or(self.markdown_plan_hash.as_ref()),
                "from_stage": from_stage,
                "to_stage": execution_snapshot.stage,
                "object_version": execution_snapshot.object_version,
            }),
        )?;
        if expected_hash.is_some() {
            self.markdown_plan_hash = expected_hash;
        }
        if next_stage == PlanExecutionStage::Completed && verification_sequence.is_some() {
            self.record_attempt_verification("passed");
        }
        self.plan_execution = Some(execution_snapshot);
        self.plan_execution
            .as_ref()
            .ok_or(LoopControllerError::PlanExecutionNotStarted)
    }

    fn start_action_progress(&mut self) -> Result<(), LoopControllerError> {
        if self.progress_sink.is_none() {
            return Ok(());
        }
        self.report_progress(
            ProgressSubject::Action,
            "action-1".into(),
            ProgressStatus::Started,
            None,
            None,
        )?;
        if let Some(holder) = &mut self.progress_sink {
            holder.action_started = true;
        }
        Ok(())
    }

    fn close_failed_action_report(
        &mut self,
        step: &LoopStep,
        original_error: LoopControllerError,
    ) -> LoopControllerError {
        match append_step_event(
            &mut self.event_log,
            &self.goal,
            &self.loop_run,
            step,
            "step_failed",
            &format!("{}:step_progress_failed", step.step_id),
            json!({"summary": "action completion progress failed"}),
            self.task_run.current_attempt_id.clone(),
        ) {
            Ok(_) => original_error,
            Err(close_error) => LoopControllerError::ObservationAndCloseFailed {
                original_error: Box::new(original_error),
                close_error: Box::new(close_error),
            },
        }
    }

    fn finish_failed_action(&mut self, original_error: LoopControllerError) -> LoopControllerError {
        let status = match self.status() {
            LoopStatus::Cancelled => ProgressStatus::Cancelled,
            LoopStatus::Paused => ProgressStatus::Paused,
            _ => ProgressStatus::Failed,
        };
        match self.close_action_progress(status) {
            Ok(()) => original_error,
            Err(close_error) => LoopControllerError::ObservationAndCloseFailed {
                original_error: Box::new(original_error),
                close_error: Box::new(close_error),
            },
        }
    }

    fn finish_action_progress<T>(
        &mut self,
        result: Result<T, LoopControllerError>,
    ) -> Result<T, LoopControllerError> {
        let value = result.map_err(|error| self.finish_failed_action(error))?;
        self.close_action_progress(ProgressStatus::Completed)?;
        Ok(value)
    }

    fn close_action_progress(&mut self, status: ProgressStatus) -> Result<(), LoopControllerError> {
        // The controller executes one action at a time. Clear before reporting so
        // even a failed flush cannot cause the outer error path to emit it twice.
        if !self
            .progress_sink
            .as_mut()
            .is_some_and(|holder| std::mem::take(&mut holder.action_started))
        {
            return Ok(());
        }
        self.report_progress(
            ProgressSubject::Action,
            "action-1".into(),
            status,
            None,
            None,
        )
    }

    fn report_progress(
        &mut self,
        subject: ProgressSubject,
        subject_id: String,
        status: ProgressStatus,
        summary: Option<&str>,
        progress: Option<(u32, u32)>,
    ) -> Result<(), LoopControllerError> {
        let summary = summary.map(str::to_owned);
        if let Some(holder) = &mut self.progress_sink {
            let details = ProgressDetails {
                elapsed_ms: holder.started.elapsed().as_millis().try_into().ok(),
                steps: Some((self.budget.steps_used, self.budget.max_steps)),
                ..Default::default()
            };
            let result = holder
                .sink
                .report_with_details(
                    ProgressEvent {
                        subject,
                        subject_id,
                        status,
                        summary,
                        progress,
                    },
                    details,
                )
                .map_err(|error| LoopControllerError::ProgressReport(error.to_string()));
            if result.is_err() {
                self.block_reported_token_budget_for_audit();
            }
            result?;
        }
        Ok(())
    }

    fn sync_task_run_budget(&mut self) {
        self.task_run.budget = self.budget.clone();
        self.task_run.heartbeat_at = Some(chrono::Utc::now().to_rfc3339());
        self.task_run.object_version += 1;
    }

    fn record_effect_route(
        &mut self,
        route: &RouteDecision,
        pack: &ResolvedPromptPack,
    ) -> Result<(), LoopControllerError> {
        let payload = serde_json::to_value(route)
            .map_err(|error| LoopControllerError::RouteDecisionSerialization(error.to_string()))?;
        self.bind_current_attempt_route(route)?;
        let attempt_id = self
            .task_run
            .current_attempt_id
            .as_deref()
            .ok_or_else(|| AttemptLineageError::AttemptNotFound("current_attempt_id".into()))?;
        let attempt = self
            .task_run
            .attempts
            .iter_mut()
            .find(|attempt| attempt.attempt_id == attempt_id)
            .ok_or_else(|| AttemptLineageError::AttemptNotFound(attempt_id.into()))?;
        attempt.resolved_prompt_pack_id = Some(pack.metadata().prompt_pack_id.clone());
        self.append_model_event("model_route_decided", &route.route_decision_id, payload)?;
        Ok(())
    }

    fn bind_current_attempt_route(
        &mut self,
        route: &RouteDecision,
    ) -> Result<(), LoopControllerError> {
        let attempt_id = self
            .task_run
            .current_attempt_id
            .clone()
            .ok_or_else(|| AttemptLineageError::AttemptNotFound("current_attempt_id".into()))?;
        self.bind_attempt_route(&attempt_id, route)
    }

    fn bind_attempt_route(
        &mut self,
        attempt_id: &str,
        route: &RouteDecision,
    ) -> Result<(), LoopControllerError> {
        let attempt = self
            .task_run
            .attempts
            .iter_mut()
            .find(|attempt| attempt.attempt_id == attempt_id)
            .ok_or_else(|| AttemptLineageError::AttemptNotFound(attempt_id.into()))?;
        attempt.route_decision_id = Some(route.route_decision_id.clone());
        self.task_run.object_version += 1;
        Ok(())
    }

    fn finish_task_run(
        &mut self,
        attempt_id: &str,
        attempt_status: AttemptStatus,
        task_status: TaskRunStatus,
        verification_status: &str,
        artifact_refs: Vec<String>,
        evidence_refs: Vec<String>,
    ) -> Result<(), LoopControllerError> {
        self.task_run.finish_attempt(
            attempt_id,
            attempt_status,
            verification_status,
            artifact_refs,
            evidence_refs,
        )?;
        self.task_run.status = task_status;
        self.task_run.finished_at = Some(chrono::Utc::now().to_rfc3339());
        self.task_run.object_version += 1;
        // Only a recorded charge advances the observation heartbeat and budget.
        if self.observation.is_none() {
            self.sync_task_run_budget();
        }
        Ok(())
    }

    fn prepare_action(&mut self) -> Result<(), LoopControllerError> {
        self.prepare_action_with_command_check(None, |_, _| Ok(()))
    }

    fn prepare_action_with_command_check(
        &mut self,
        upcoming_approval: Option<&str>,
        check: impl FnOnce(
            &Self,
            &[crate::user_command_inbox::UserCommandEntry],
        ) -> Result<(), LoopControllerError>,
    ) -> Result<(), LoopControllerError> {
        self.apply_pending_commands_with_check(upcoming_approval, check)?;
        match self.loop_run.status {
            LoopStatus::Running => {
                if self
                    .strategy
                    .as_ref()
                    .is_some_and(|decision| decision.approval_required)
                {
                    return Err(LoopControllerError::StrategyApprovalRequired {
                        strategy_event_id: format!(
                            "{}:strategy:{}",
                            self.loop_run.loop_run_id, self.strategy_revision
                        ),
                    });
                }
                Ok(())
            }
            LoopStatus::Paused => Err(LoopControllerError::Paused),
            LoopStatus::Completed | LoopStatus::Cancelled | LoopStatus::Failed => {
                Err(LoopControllerError::Terminal)
            }
        }
    }

    fn model_event(
        &self,
        event_type: &str,
        event_id: &str,
        payload: serde_json::Value,
    ) -> Result<EventEnvelope, LoopControllerError> {
        let mut event = EventEnvelope::new(
            "loop_run",
            event_id,
            event_type,
            &self.loop_run.loop_run_id,
            &self.loop_run.loop_run_id,
            redact_audit_payload(payload),
        )?;
        event.project_id = Some(self.goal.project_id.clone());
        event.goal_id = Some(self.goal.goal_id.clone());
        event.task_run_id = Some(self.loop_run.task_run_id.clone());
        event.attempt_id = self.task_run.current_attempt_id.clone();
        event.loop_run_id = Some(self.loop_run.loop_run_id.clone());
        if event_type == "goal_alignment_checked" {
            event.step_id = event.payload["step_id"].as_str().map(str::to_owned);
        }
        if matches!(
            event_type,
            "tool_call_requested"
                | "tool_call_failed"
                | "goal_alignment_checked"
                | "source_bytes_verified"
        ) {
            event.task_id = Some(self.task_run.task_id.clone());
        }
        Ok(event)
    }

    fn policy_approval_allows(
        &mut self,
        request: &PolicyRequest,
        result: &crate::policy_gate::PolicyResult,
        policy_seq: u64,
        explicitly_approved: bool,
        capability: &str,
    ) -> Result<bool, LoopControllerError> {
        if result.decision != PolicyDecision::RequireHumanApproval {
            return Ok(false);
        }
        let Some(store) = &self.approval_store else {
            return Ok(explicitly_approved);
        };
        let request_id = format!(
            "{}:{}:{}:approval",
            self.loop_run.loop_run_id, request.step_id, request.tool_id
        );
        let now = chrono::Utc::now();
        let approval = ApprovalRequest::at(
            request_id.clone(),
            request.project_id.clone(),
            self.loop_run.loop_run_id.clone(),
            request.task_run_id.clone(),
            request.tool_id.clone(),
            capability,
            "metadata_only",
            "policy requires approval for a registered operation",
            now,
            now + chrono::Duration::minutes(15),
        )?;
        use crate::approval_contract::PolicyApproval;
        let notification = self.model_event(
            "human_intervention_required",
            &format!("{request_id}:pending"),
            json!({
                "approval_request_id": request_id,
                "status": "pending_human",
                "tool_id": request.tool_id,
                "reason": "policy requires approval",
            }),
        )?;
        let result = store.check_policy(approval, || {
            self.event_log
                .ensure_notification(notification)
                .map_err(LoopControllerError::from)
        });
        if matches!(result, Err(LoopControllerError::EventLog(_))) {
            self.block_reported_token_budget_for_audit();
        }
        match result? {
            PolicyApproval::Granted => Ok(true),
            PolicyApproval::Denied => Err(LoopControllerError::PolicyDenied {
                decision: PolicyDecision::RequireHumanApproval,
                reason: "approval is rejected, expired, or already consumed".into(),
                audit_seq: Some(policy_seq),
            }),
            PolicyApproval::Pending => Err(LoopControllerError::ApprovalRequired { request_id }),
        }
    }

    fn prepare_step_action(&mut self) -> Result<(), LoopControllerError> {
        self.prepare_action()?;
        if self.strategy.is_some() {
            let exhausted =
                if self.no_progress.no_progress_steps >= self.no_progress.max_no_progress_steps {
                    Some(BudgetKind::NoProgressSteps)
                } else if self.no_progress.same_action_repetitions
                    >= self.no_progress.max_same_action_repetitions
                {
                    Some(BudgetKind::SameActionRepetitions)
                } else if self.budget.consecutive_verification_failures
                    >= self.budget.max_consecutive_verification_failures
                {
                    Some(BudgetKind::VerificationFailures)
                } else {
                    None
                };
            if let Some(kind) = exhausted {
                self.append_model_event(
                    "loop_budget_exhausted",
                    &format!("{}:strategy:guard", self.loop_run.loop_run_id),
                    json!({
                        "budget_kind": format!("{kind:?}"),
                        "strategy_revision": self.strategy_revision,
                    }),
                )?;
                return Err(LoopControllerError::BudgetExhausted(kind));
            }
        }
        Ok(())
    }

    fn apply_pending_commands(&mut self) -> Result<CommandApplyCounts, LoopControllerError> {
        self.apply_pending_commands_with_check(None, |_, _| Ok(()))
    }

    fn apply_pending_commands_with_check(
        &mut self,
        upcoming_approval: Option<&str>,
        check: impl FnOnce(
            &Self,
            &[crate::user_command_inbox::UserCommandEntry],
        ) -> Result<(), LoopControllerError>,
    ) -> Result<CommandApplyCounts, LoopControllerError> {
        if self.interrupt_effect == interrupt::Effect::WaitingHuman {
            return Err(LoopControllerError::InterruptWaitingHuman);
        }
        if self.interrupt_audit_open {
            return Err(LoopControllerError::InterruptAuditIncomplete);
        }
        let inbox = self.command_inbox.clone();
        let commands = match &inbox {
            Some(inbox) => {
                inbox.pending_for_loop(&self.goal.project_id, &self.loop_run.loop_run_id)?
            }
            None => Vec::new(),
        };
        // Check the exact snapshot consumed below. Later arrivals stay pending.
        check(self, &commands)?;
        let Some(inbox) = inbox else {
            return Ok(CommandApplyCounts::default());
        };
        let mut counts = CommandApplyCounts::default();
        for entry in commands {
            let command = entry.command;
            if command.goal_id != self.goal.goal_id
                || command.task_run_id != self.loop_run.task_run_id
            {
                inbox.update_status(&command.command_id, CommandStatus::Rejected)?;
                self.append_model_event(
                    "user_command_rejected",
                    &format!("{}:rejected", command.command_id),
                    json!({
                        "command_id": command.command_id,
                        "reason": "runtime target mismatch",
                    }),
                )?;
                counts.rejected_count += 1;
                continue;
            }

            if command
                .expected_object_version
                .is_some_and(|expected| expected != self.loop_run.object_version)
            {
                inbox.update_status(&command.command_id, CommandStatus::Conflict)?;
                self.append_model_event(
                    "user_command_rejected",
                    &format!("{}:conflict", command.command_id),
                    json!({
                        "command_id": command.command_id,
                        "reason": "version conflict",
                        "expected_object_version": command.expected_object_version,
                        "object_version": self.loop_run.object_version,
                    }),
                )?;
                counts.rejected_count += 1;
                continue;
            }
            let held = self.manual_takeover
                && matches!(
                    command.command_kind,
                    CommandKind::Resume | CommandKind::Takeover
                );
            if held
                || !command
                    .command_kind
                    .transition_allowed(self.loop_run.status)
            {
                let reason = if held {
                    "manual takeover active"
                } else {
                    "invalid loop transition"
                };
                inbox.update_status(&command.command_id, CommandStatus::Rejected)?;
                self.append_model_event(
                    "user_command_rejected",
                    &format!("{}:rejected", command.command_id),
                    json!({"command_id": command.command_id, "reason": reason}),
                )?;
                counts.rejected_count += 1;
                continue;
            }

            // Only this request is not yet registered. Keep the command pending
            // until the policy decision, without delaying pause or cancellation.
            if upcoming_approval.is_some_and(|id| command.rejection_target() == Some(id)) {
                continue;
            }
            let interrupt = self.request_interrupt(&command, &inbox)?;
            let progress = match command.command_kind {
                CommandKind::RejectAction if interrupt.is_some() => {
                    Some((ProgressStatus::Progress, "pending action rejected"))
                }
                CommandKind::Takeover => {
                    self.append_model_event(
                        "human_takeover_requested",
                        &format!("{}:takeover", command.command_id),
                        json!({
                            "command_id": command.command_id,
                            "interrupt_id": interrupt.as_ref().map(interrupt::InterruptRequest::id),
                        }),
                    )?;
                    // Taking over an already paused loop also invalidates old commands.
                    self.loop_run.status = LoopStatus::Paused;
                    self.loop_run.object_version += 1;
                    self.manual_takeover = true;
                    Some((
                        ProgressStatus::Paused,
                        "automation paused for human takeover",
                    ))
                }
                CommandKind::Pause => {
                    self.append_model_event(
                        "loop_paused",
                        &format!("{}:paused", command.command_id),
                        json!({"command_id": command.command_id, "interrupt_id": interrupt.as_ref().map(interrupt::InterruptRequest::id)}),
                    )?;
                    self.loop_run.pause();
                    Some((ProgressStatus::Paused, "loop paused"))
                }
                CommandKind::Resume => {
                    self.append_model_event(
                        "loop_resumed",
                        &format!("{}:resumed", command.command_id),
                        json!({"command_id": command.command_id}),
                    )?;
                    self.loop_run.resume();
                    self.last_recorded_stop_condition = None;
                    Some((ProgressStatus::Resumed, "loop resumed"))
                }
                CommandKind::Cancel => {
                    // Stage the fallible attempt transition until the loop event is durable.
                    let mut cancelled = self.task_run.clone();
                    let attempt = self
                        .current_attempt_id()
                        .and_then(|id| self.task_run.attempt(id))
                        .ok_or_else(|| {
                            AttemptLineageError::AttemptNotFound("current_attempt_id".into())
                        })?;
                    if !attempt.status.is_terminal() {
                        let verification = self
                            .last_verification
                            .as_ref()
                            .filter(|(id, _)| {
                                self.observation.is_some() && id == &attempt.attempt_id
                            })
                            .map_or(attempt.verification_status.as_str(), |(_, status)| *status);
                        cancelled.finish_attempt(
                            &attempt.attempt_id.clone(),
                            AttemptStatus::Cancelled,
                            verification,
                            attempt.artifact_refs.clone(),
                            attempt.evidence_refs.clone(),
                        )?;
                    }
                    self.append_model_event(
                        "loop_cancelled",
                        &format!("{}:cancelled", command.command_id),
                        json!({"command_id": command.command_id, "interrupt_id": interrupt.as_ref().map(interrupt::InterruptRequest::id)}),
                    )?;
                    self.loop_run.cancel();
                    self.manual_takeover = false;
                    cancelled.status = TaskRunStatus::Cancelled;
                    cancelled.finished_at = self.loop_run.finished_at.clone();
                    self.task_run = cancelled;
                    if self.observation.is_some() {
                        self.task_run.object_version += 1;
                    } else {
                        self.sync_task_run_budget();
                    }
                    Some((ProgressStatus::Cancelled, "loop cancelled"))
                }
                _ => None,
            };

            if let Some((status, summary)) = progress {
                if let Some(request) = interrupt {
                    self.record_applied_interrupt(request)?;
                }
                // A failing progress sink must not leave an applied command pending.
                inbox.update_status(&command.command_id, CommandStatus::Applied)?;
                self.append_model_event(
                    "user_command_applied",
                    &format!("{}:applied", command.command_id),
                    json!({
                        "command_id": command.command_id,
                        "command_kind": command.command_kind,
                        "actor_ref": command.actor_ref,
                    }),
                )?;
                self.interrupt_audit_open = false;
                counts.applied_count += 1;
                self.report_progress(
                    ProgressSubject::Loop,
                    self.loop_run.loop_run_id.clone(),
                    status,
                    Some(summary),
                    None,
                )?;
            } else {
                inbox.update_status(&command.command_id, CommandStatus::Rejected)?;
                self.append_model_event(
                    "user_command_rejected",
                    &format!("{}:rejected", command.command_id),
                    json!({
                        "command_id": command.command_id,
                        "reason": if command.command_kind == CommandKind::RejectAction {
                            "action rejection target unavailable"
                        } else {
                            "command kind is not implemented at this safe boundary"
                        },
                    }),
                )?;
                counts.rejected_count += 1;
            }
        }
        Ok(counts)
    }
}

fn retryable_adaptation_context(
    budget: &LoopBudget,
    route: &RouteDecision,
    attempted_models: &[String],
    error: &LoopControllerError,
) -> AdaptationContext {
    let signal = match error {
        LoopControllerError::ModelAdapter(ModelAdapterError::Provider {
            class: ProviderErrorClass::Timeout,
        }) => QualitySignal::ProviderTimeout,
        _ => QualitySignal::ProviderUnavailable,
    };
    AdaptationContext {
        current_effect_level: EffectLevel::Fast,
        maximum_effect_level: EffectLevel::Fast,
        assessment: QualityAssessment::new(QualityStatus::Retryable, signal),
        remaining_attempts: budget.max_attempts.saturating_sub(budget.attempts_used),
        cooldown_active: false,
        budget_allows_upgrade: false,
        fallback_available: next_fallback_model(route, attempted_models).is_some(),
    }
}

fn quality_assessment_for_adapter_error(error: &ModelAdapterError) -> QualityAssessment {
    QualityAssessment::from_observation(match error {
        ModelAdapterError::Provider { class } => QualityObservation {
            provider_timeout: *class == ProviderErrorClass::Timeout,
            provider_unavailable: matches!(
                class,
                ProviderErrorClass::RateLimit
                    | ProviderErrorClass::Transport
                    | ProviderErrorClass::Upstream
            ),
            ..QualityObservation::default()
        },
        _ => QualityObservation::default(),
    })
}

fn max_route_risk(route_risk: RouteRiskLevel, goal_risk: RiskLevel) -> RouteRiskLevel {
    let goal_risk = match goal_risk {
        RiskLevel::Low => RouteRiskLevel::Low,
        RiskLevel::Medium => RouteRiskLevel::Medium,
        RiskLevel::High => RouteRiskLevel::High,
        RiskLevel::Critical => RouteRiskLevel::Critical,
    };
    route_risk.max(goal_risk)
}

fn is_retryable_model_error(error: &LoopControllerError) -> bool {
    matches!(
        error,
        LoopControllerError::ModelAdapter(ModelAdapterError::Provider {
            class: ProviderErrorClass::RateLimit
                | ProviderErrorClass::Timeout
                | ProviderErrorClass::Transport
                | ProviderErrorClass::Upstream,
        })
    )
}

fn retryable_model_error_class(error: &LoopControllerError) -> &'static str {
    match error {
        LoopControllerError::ModelAdapter(ModelAdapterError::Provider { class }) => match class {
            ProviderErrorClass::RateLimit => "rate_limit",
            ProviderErrorClass::Timeout => "timeout",
            ProviderErrorClass::Transport => "transport",
            ProviderErrorClass::Upstream => "upstream",
            _ => "non_retryable",
        },
        _ => "non_retryable",
    }
}

fn validate_effect_upgrade_candidate(
    parent: &crate::runtime_config::EffectBoundResolvedCandidate,
    child: &crate::runtime_config::EffectBoundResolvedCandidate,
    expected_route: &RouteDecision,
    target: EffectLevel,
) -> Result<(), LoopControllerError> {
    let mismatch = || {
        LoopControllerError::ModelAdapter(ModelAdapterError::ResolvedBindingMismatch {
            field: "upgrade_boundary",
        })
    };
    // These bindings are minted by the profile factory and include auth_ref
    // only for in-memory equality. They must never enter logs or fingerprints.
    if child.binding != parent.binding
        || !child.automatic_upgrade
        || child.level != target
        || &child.route != expected_route
        || child.request.model_id != parent.request.model_id
        || child.request.goal_id != parent.request.goal_id
        || child.request.loop_run_id != parent.request.loop_run_id
        || child.request.objective != parent.request.objective
        || child.request.observation != parent.request.observation
        || child.pack.endpoint_base_url() != parent.pack.endpoint_base_url()
        || child.pack.model_name() != parent.pack.model_name()
        || child.pack.metadata().prompt_pack_id == parent.pack.metadata().prompt_pack_id
    {
        return Err(mismatch());
    }
    let mut child_metadata = child.pack.metadata().clone();
    let parent_metadata = parent.pack.metadata();
    child_metadata.prompt_pack_id = parent_metadata.prompt_pack_id.clone();
    child_metadata.route_decision_id = parent_metadata.route_decision_id.clone();
    child_metadata.created_at = parent_metadata.created_at.clone();
    child_metadata.resolution_reason = parent_metadata.resolution_reason.clone();
    // Includes policy/tool/context hashes, every prompt/skill version, output
    // contract, rendered message hash, provider/model/endpoint/protocol and role.
    if &child_metadata != parent_metadata {
        return Err(mismatch());
    }
    Ok(())
}

fn run_resolved_routed_model_step_with<T, F, G>(
    controller: &mut ReadOnlyLoopController,
    route: &RouteDecision,
    step_id: &str,
    mut resolve_candidate: F,
    run_step: &mut G,
) -> Result<ResolvedStepOutcome, LoopControllerError>
where
    T: ResolvedStepTarget,
    F: FnMut(&RouteDecision, &str) -> Result<T, LoopControllerError>,
    G: FnMut(
        &mut ReadOnlyLoopController,
        T,
        &str,
        bool,
    ) -> Result<ResolvedStepOutcome, LoopControllerError>,
{
    route.validate()?;
    if !controller.goal.allowed_models.is_empty()
        && !controller
            .goal
            .allowed_models
            .contains(&route.selected_model)
    {
        return Err(ModelRouterError::NoCompatibleModels {
            task_id: route.task_id.clone(),
            reasons: "selected model is outside goal allowed_models".into(),
        }
        .into());
    }
    let mut attempted_models = Vec::new();
    let mut current_route = route.clone();
    let primary_model = route.selected_model.clone();
    let primary = match resolve_candidate(route, &primary_model) {
        Ok(primary) => primary,
        Err(error) => {
            controller.close_failed_routed_run()?;
            return Err(error);
        }
    };
    if let Err(error) = validate_resolved_candidate(&primary, route, &primary_model) {
        controller.close_failed_routed_run()?;
        return Err(error);
    }
    if primary.target().2 != route {
        controller.close_failed_routed_run()?;
        return Err(ModelAdapterError::ResolvedBindingMismatch { field: "route" }.into());
    }
    if controller.observation.is_none() {
        controller.bind_current_attempt_route(primary.target().2)?;
    }
    let mut route_ids = vec![primary.target().2.route_decision_id.clone()];
    let primary_pack = primary.target().1.clone();
    let mut result = run_step(controller, primary, step_id, true);
    attempted_models.push(primary_model);

    loop {
        let Err(error) = result else {
            return result;
        };
        if !is_retryable_model_error(&error) {
            return Err(ReadOnlyLoopController::with_stop_audit_error(
                error,
                controller.close_failed_routed_run(),
            ));
        }
        let Some(next_candidate) = next_fallback_model(route, &attempted_models) else {
            let context = retryable_adaptation_context(
                &controller.task_run.budget,
                route,
                &attempted_models,
                &error,
            );
            let audit = controller.append_model_event(
                "model_adaptation_stopped",
                &format!("{}:adaptation_stopped", route.route_decision_id),
                json!({
                    "route_decision_id": route.route_decision_id,
                    "step_id": step_id,
                    "action": "stop",
                    "reason": "fallback_chain_exhausted",
                    "status": context.assessment.status,
                    "signal": context.assessment.signal,
                }),
            );
            return Err(controller.stop_routed_after_audit(error, audit));
        };
        if !controller.goal.allowed_models.is_empty()
            && !controller
                .goal
                .allowed_models
                .iter()
                .any(|allowed| allowed == next_candidate)
        {
            return Err(ReadOnlyLoopController::with_stop_audit_error(
                error,
                controller.close_failed_routed_run(),
            ));
        }
        let adaptation = plan_adaptation(
            route,
            &attempted_models,
            retryable_adaptation_context(
                &controller.task_run.budget,
                route,
                &attempted_models,
                &error,
            ),
        )?;
        if adaptation.decision.action != AdaptationAction::Fallback {
            let audit = controller.append_model_event(
                "model_adaptation_stopped",
                &format!("{}:adaptation_stopped", route.route_decision_id),
                serde_json::json!({
                    "route_decision_id": route.route_decision_id,
                    "attempted_models": attempted_models,
                    "action": adaptation.decision.action,
                    "reason": adaptation.decision.reason_code,
                }),
            );
            let stop_error = if controller.task_run.budget.attempts_used
                >= controller.task_run.budget.max_attempts
            {
                LoopControllerError::TaskRun(AttemptLineageError::AttemptBudgetExhausted)
            } else {
                error
            };
            return Err(controller.stop_routed_after_audit(stop_error, audit));
        }
        let fallback_model = adaptation
            .next_model
            .expect("fallback adaptation must select a route candidate");
        if !controller.goal.allowed_models.is_empty()
            && !controller.goal.allowed_models.contains(&fallback_model)
        {
            return Err(ReadOnlyLoopController::with_stop_audit_error(
                error,
                controller.close_failed_routed_run(),
            ));
        }
        let fallback_index = attempted_models.len();
        let fallback_step_id = format!("{step_id}:fallback:{fallback_index}");
        if controller.observation.is_some() {
            if let Err(checkpoint) = controller.checkpoint_observation_retry() {
                if controller.observation_interrupted() {
                    return Err(LoopControllerError::ObservationAndCloseFailed {
                        original_error: Box::new(error),
                        close_error: Box::new(checkpoint),
                    });
                }
                return Err(checkpoint);
            }
        }
        // Probe on a copy. Only the actual model step charges the shared budget.
        let mut remaining = controller.budget.clone();
        if let Err(kind) = remaining
            .consume_step()
            .and_then(|_| remaining.consume_model_call())
        {
            let audit = controller.append_model_event(
                "loop_budget_exhausted",
                &format!("{fallback_step_id}:budget"),
                json!({"budget_kind": format!("{kind:?}")}),
            );
            return Err(controller
                .stop_routed_after_audit(LoopControllerError::BudgetExhausted(kind), audit));
        }
        if let Some(tokens) = controller.task_run.reported_token_budget.as_ref() {
            let call_id = format!(
                "call-{}-{fallback_step_id}",
                controller.loop_run.loop_run_id
            );
            if let Err(error) = tokens.check_send(&call_id) {
                controller.close_failed_routed_run()?;
                return Err(error.into());
            }
        }
        let candidate = match resolve_candidate(&current_route, &fallback_model) {
            Ok(candidate) => candidate,
            Err(error) => {
                controller.close_failed_routed_run()?;
                return Err(error);
            }
        };
        if let Err(error) = validate_resolved_candidate(&candidate, route, &fallback_model) {
            controller.close_failed_routed_run()?;
            return Err(error);
        }
        let candidate_route = candidate.target().2.clone();
        let candidate_request = candidate.target().0;
        let candidate_route_id = candidate_route.route_decision_id.clone();
        if route_ids.contains(&candidate_route_id)
            || !primary_pack.same_fallback_task(candidate.target().1)
            || candidate_route.privacy_requirement != route.privacy_requirement
            || candidate_route.risk_level != route.risk_level
            || candidate_route.approval_required != route.approval_required
            || candidate_request.goal_id != controller.goal.goal_id
            || candidate_request.loop_run_id != controller.loop_run.loop_run_id
        {
            controller.close_failed_routed_run()?;
            return Err(ModelAdapterError::ResolvedBindingMismatch {
                field: "fallback_boundary",
            }
            .into());
        }
        route_ids.push(candidate_route_id.clone());

        let parent_attempt_id = controller
            .task_run
            .current_attempt_id
            .clone()
            .ok_or_else(|| AttemptLineageError::AttemptNotFound("current_attempt_id".into()))?;
        let child_attempt = if controller.observation.is_some() {
            controller.prepare_action()?;
            controller.start_observation_child(
                &parent_attempt_id,
                observation::ChildRun::Fallback,
                candidate.target().1,
                candidate.target().2,
            )?
        } else {
            let parent_evidence_refs = controller
                .task_run
                .attempt(&parent_attempt_id)
                .map(|attempt| attempt.evidence_refs.clone())
                .unwrap_or_default();
            controller.task_run.finish_attempt(
                &parent_attempt_id,
                AttemptStatus::Failed,
                "model_retryable_failure",
                Vec::new(),
                parent_evidence_refs,
            )?;
            let child = controller.task_run.start_attempt(
                format!(
                    "{}:attempt:fallback:{}",
                    controller.loop_run.loop_run_id,
                    controller.task_run.attempts.len()
                ),
                AttemptReason::Fallback,
                Some(parent_attempt_id),
            )?;
            controller.budget = controller.task_run.budget.clone();
            controller.bind_attempt_route(&child.attempt_id, &candidate_route)?;
            child
        };
        if let Err(audit_error) = controller.append_model_event(
            "model_route_fallback",
            &format!("{}:route_fallback", child_attempt.attempt_id),
            json!({
                "from_route_decision_id": current_route.route_decision_id,
                "to_route_decision_id": candidate_route_id,
                "from_model": attempted_models.last(),
                "to_model": fallback_model,
                "parent_attempt_id": child_attempt.parent_attempt_id,
                "attempt_no": child_attempt.attempt_no,
                "attempted_models": attempted_models,
                "error_class": retryable_model_error_class(&error),
            }),
        ) {
            return Err(controller.stop_routed_after_audit(error, Err(audit_error)));
        }
        attempted_models.push(fallback_model);
        current_route = candidate_route;
        result = run_step(controller, candidate, &fallback_step_id, false);
    }
}

fn validate_resolved_candidate<T: ResolvedStepTarget>(
    candidate: &T,
    parent_route: &RouteDecision,
    model_id: &str,
) -> Result<(), LoopControllerError> {
    let (request, pack, route) = candidate.target();
    route.validate()?;
    if route.selected_model != model_id {
        return Err(LoopControllerError::ModelAdapter(
            ModelAdapterError::ResolvedBindingMismatch {
                field: "fallback_model",
            },
        ));
    }
    for (actual, expected, field) in [
        (
            route.task_id.as_str(),
            parent_route.task_id.as_str(),
            "task_id",
        ),
        (
            route.route_decision_id.as_str(),
            pack.metadata().route_decision_id.as_str(),
            "route_decision_id",
        ),
        (
            route.task_id.as_str(),
            pack.metadata().task_id.as_str(),
            "pack_task_id",
        ),
        (
            route.selected_provider.as_str(),
            pack.provider_id(),
            "provider_id",
        ),
        (
            route.selected_endpoint.as_str(),
            pack.endpoint_id(),
            "endpoint_id",
        ),
        (route.selected_model.as_str(), pack.model_id(), "model_id"),
        (
            request.model_id.as_str(),
            pack.model_id(),
            "request_model_id",
        ),
        (request.objective.as_str(), pack.objective(), "objective"),
        (
            request.observation.as_str(),
            pack.observation(),
            "observation",
        ),
    ] {
        if actual != expected {
            return Err(LoopControllerError::ModelAdapter(
                ModelAdapterError::ResolvedBindingMismatch { field },
            ));
        }
    }
    Ok(())
}

pub(crate) fn resolved_loop_step_id(base: &str, number: u32) -> String {
    if number == 1 {
        base.to_owned()
    } else {
        format!("{base}:loop:{number}")
    }
}

fn validate_resolved_request_binding(
    request: &ModelRequest,
    pack: &ResolvedPromptPack,
    goal: &GoalContract,
    loop_run: &LoopRun,
) -> Result<(), LoopControllerError> {
    for (actual, expected, field) in [
        (request.model_id.as_str(), pack.model_id(), "model_id"),
        (request.objective.as_str(), pack.objective(), "objective"),
        (
            request.observation.as_str(),
            pack.observation(),
            "observation",
        ),
        (request.goal_id.as_str(), goal.goal_id.as_str(), "goal_id"),
        (
            request.loop_run_id.as_str(),
            loop_run.loop_run_id.as_str(),
            "loop_run_id",
        ),
    ] {
        if actual != expected {
            return Err(LoopControllerError::ModelAdapter(
                ModelAdapterError::ResolvedBindingMismatch { field },
            ));
        }
    }
    Ok(())
}

impl ResolvedModelLoopStopReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::CompleteLoop => "complete_loop",
            Self::RequestHuman => "request_human",
            Self::ContinueObservationWithoutAction => "continue_observation_without_action",
        }
    }
}

fn model_call_failure_metadata(error: &ModelAdapterError) -> (&'static str, &'static str) {
    match error {
        ModelAdapterError::Provider { class } => (
            "provider_invocation",
            match class {
                ProviderErrorClass::InvalidRequest => "invalid_request",
                ProviderErrorClass::Authentication => "authentication",
                ProviderErrorClass::Permission => "permission",
                ProviderErrorClass::RateLimit => "rate_limit",
                ProviderErrorClass::Timeout => "timeout",
                ProviderErrorClass::Transport => "transport",
                ProviderErrorClass::Upstream => "upstream",
                ProviderErrorClass::ResponseParse => "response_parse",
            },
        ),
        ModelAdapterError::ProviderTextUnmappable
        | ModelAdapterError::DecisionOutputRejected { .. } => {
            ("provider_response", "response_unmappable")
        }
        ModelAdapterError::EmptyModelId | ModelAdapterError::EmptyObjective => {
            ("provider_request", "invalid_request")
        }
        ModelAdapterError::ResolvedBindingMismatch {
            field: "proposal_destination",
        } => ("local_delivery", "proposal_staging_failed"),
        ModelAdapterError::ResolvedBindingMismatch { .. } => {
            ("provider_request", "binding_mismatch")
        }
    }
}

fn observe_model_action(
    tracker: &mut NoProgressTracker,
    model_id: &str,
    goal_id: &str,
    observation: &str,
) -> bool {
    let mut hash = Sha256::new();
    hash.update(b"steerbox:model-action:v1\0");
    for field in [model_id, goal_id, observation] {
        hash.update((field.len() as u64).to_be_bytes());
        hash.update(field.as_bytes());
    }
    let fingerprint = format!("sha256:{:x}", hash.finalize());

    // Upgrade a matching legacy key before observe so its repetition count survives.
    if tracker
        .last_action_fingerprint
        .as_deref()
        .is_some_and(|old| {
            old.strip_prefix(model_id)
                .and_then(|rest| rest.strip_prefix('\n'))
                .and_then(|rest| rest.strip_prefix(goal_id))
                .and_then(|rest| rest.strip_prefix('\n'))
                == Some(observation)
        })
    {
        tracker.last_action_fingerprint = Some(fingerprint.clone());
    }
    tracker.observe(fingerprint, false)
}

fn with_goal_risk_floor(mut features: TaskFeatures, goal_risk: RiskLevel) -> TaskFeatures {
    features.risk_level = match (features.risk_level, goal_risk) {
        (RiskLevel::Critical, _) | (_, RiskLevel::Critical) => RiskLevel::Critical,
        (RiskLevel::High, _) | (_, RiskLevel::High) => RiskLevel::High,
        (RiskLevel::Medium, _) | (_, RiskLevel::Medium) => RiskLevel::Medium,
        _ => RiskLevel::Low,
    };
    features
}

fn tool_recipe_ref(registry: &ToolRegistry, tool_id: &str) -> Option<String> {
    registry
        .get(tool_id)
        .and_then(|profile| profile.recipe_ref.clone())
}

pub(crate) fn snapshot_restore_capability(
    snapshot_id: &str,
    relative_path: &str,
    expected_after_hash: &str,
) -> String {
    let material = [snapshot_id, relative_path, expected_after_hash].join("\u{1f}");
    format!(
        "workspace-snapshot-restore:{:x}",
        Sha256::digest(material.as_bytes())
    )
}

fn append_restore_ledger(
    ledger: &SideEffectLedger,
    snapshot_id: &str,
    goal: &GoalContract,
    loop_run: &LoopRun,
    status: &str,
) -> Result<(), LoopControllerError> {
    ledger.append(&SideEffectRecord {
        side_effect_id: format!("{snapshot_id}:restore"),
        goal_id: goal.goal_id.clone(),
        loop_run_id: loop_run.loop_run_id.clone(),
        tool_id: "restore_workspace_snapshot".into(),
        class: "workspace_write".into(),
        status: status.into(),
        summary: format!("workspace snapshot restore {status}"),
        created_at: chrono::Utc::now().to_rfc3339(),
    })?;
    Ok(())
}

fn tool_failure_payload(
    failure_event_id: &str,
    tool_call_id: &str,
    tool_id: &str,
    step_id: &str,
    recipe_ref: Option<&str>,
    error: &ToolExecutionError,
) -> serde_json::Value {
    let category = match error {
        ToolExecutionError::TimedOut => FailureCategory::Timeout,
        ToolExecutionError::InvalidWorkspace(_) | ToolExecutionError::OutsideWorkspace(_) => {
            FailureCategory::Permission
        }
        ToolExecutionError::UnsafeToolProfile(_) => FailureCategory::Permission,
        ToolExecutionError::NotRegistered(_)
        | ToolExecutionError::NotImplemented(_)
        | ToolExecutionError::InvalidArguments
        | ToolExecutionError::StartFailed
        | ToolExecutionError::WaitFailed
        | ToolExecutionError::OutputCollectionFailed
        | ToolExecutionError::VerificationContentMismatch => FailureCategory::Tool,
    };
    json!({
        "tool_id": tool_id,
        "tool_call_id": tool_call_id,
        "step_id": step_id,
        "recipe_ref": recipe_ref,
        "failure_category": category,
        "summary": redact_audit_text(&error.to_string()),
        "lesson_candidate": {
            "candidate_id": format!("{tool_call_id}:lesson"),
            "source_event_ids": [failure_event_id],
            "title": "Review failed tool call before retry",
            "summary": "Classify the failure and preserve the original evidence before retrying.",
            "confidence": "low",
            "lifecycle_state": "candidate"
        },
        "redaction_class": "summary"
    })
}

fn redacted_tool_success_payload(
    tool_id: &str,
    step_id: &str,
    tool_call_id: &str,
    recipe_ref: Option<&str>,
    output: &ToolCallOutput,
) -> serde_json::Value {
    let result = &output.result;
    json!({
        "tool_id": tool_id,
        "step_id": step_id,
        "tool_call_id": tool_call_id,
        "recipe_ref": recipe_ref,
        "executed": result.get("executed").and_then(serde_json::Value::as_bool),
        "exit_code": result.get("exit_code"),
        "stdout_truncated": result.get("stdout_truncated"),
        "stderr_truncated": result.get("stderr_truncated"),
        "output_redacted": true,
    })
}

fn append_loop_event(
    event_log: &mut EventLog,
    goal: &GoalContract,
    loop_run: &LoopRun,
    event_type: &str,
    event_id: &str,
    payload: serde_json::Value,
    attempt_id: Option<String>,
) -> Result<u64, LoopControllerError> {
    // Low-level callers can reopen a controller or hit an exhausted budget
    // again. Keep distinct evidence; projection still rejects two starts.
    let id = if matches!(event_type, "loop_started" | "loop_budget_exhausted") {
        event_log.invocation_id(&loop_run.loop_run_id, event_id)?
    } else {
        event_log.controller_id(&loop_run.loop_run_id, event_id)?
    };
    let mut event = EventEnvelope::new(
        "loop_run",
        id,
        event_type,
        &loop_run.loop_run_id,
        &loop_run.loop_run_id,
        redact_audit_payload(payload),
    )?;
    event.project_id = Some(goal.project_id.clone());
    event.goal_id = Some(goal.goal_id.clone());
    event.task_run_id = Some(loop_run.task_run_id.clone());
    event.attempt_id = attempt_id;
    event.loop_run_id = Some(loop_run.loop_run_id.clone());
    Ok(event_log.append(event)?)
}

fn model_decision_progress_summary(decision: ModelDecision) -> &'static str {
    match decision {
        ModelDecision::CompleteLoop => "fixture decision: complete loop",
        ModelDecision::ContinueObservation => "continue observation; loop remains running",
        ModelDecision::RequestHuman => "human intervention required; loop remains running",
    }
}

fn action_audit_summary(error: &LoopControllerError) -> String {
    // A custom sink can return arbitrary text. Only the caller gets its diagnostic.
    if matches!(error, LoopControllerError::ProgressReport(_)) {
        return error.stop_audit_summary().into();
    }
    redact_audit_text(&error.to_string())
}

fn model_action_error_class(error: &LoopControllerError) -> String {
    match error {
        LoopControllerError::MarkdownDraftRejected { .. } => "markdown_draft_rejected".into(),
        // A failed rejection debit interrupts the run, not the independent draft receipt.
        LoopControllerError::ObservationAndCloseFailed { original_error, .. }
            if matches!(
                original_error.as_ref(),
                LoopControllerError::MarkdownDraftRejected { .. }
            ) =>
        {
            "markdown_draft_rejected".into()
        }
        LoopControllerError::PolicyDenied { .. } => "policy_denied".into(),
        LoopControllerError::ToolExecution(_) => "tool_execution".into(),
        LoopControllerError::ModelContract(_) => "model_contract".into(),
        LoopControllerError::PolicyGate(_) => "policy_gate".into(),
        LoopControllerError::ModelAdapter(_) => "model_adapter".into(),
        _ => "action_execution".into(),
    }
}

fn memory_candidate_error(error: MemoryError) -> LoopControllerError {
    match error {
        MemoryError::InvalidField { field, reason } => {
            LoopControllerError::MemoryCandidateInvalid { field, reason }
        }
        MemoryError::DuplicateCandidate(candidate_id) => {
            LoopControllerError::MemoryCandidateInvalid {
                field: "candidate_id".into(),
                reason: format!("duplicate candidate: {candidate_id}"),
            }
        }
    }
}

fn memory_candidate_event_payload(
    candidate: &MemoryCandidate,
    write_id: &str,
) -> serde_json::Value {
    json!({
        "write_id": write_id,
        "candidate_id": candidate.candidate_id,
        "project_id": candidate.project_id,
        "goal_id": candidate.goal_id,
        "task_id": candidate.task_id,
        "scope": serde_json::to_value(candidate.scope).unwrap_or_else(|_| json!("unknown")),
        "confidence": serde_json::to_value(candidate.confidence).unwrap_or_else(|_| json!("unknown")),
        "lifecycle_state": serde_json::to_value(candidate.lifecycle_state).unwrap_or_else(|_| json!("unknown")),
        "source_event_count": candidate.source_event_refs.len(),
        "provenance_source_kind": candidate.provenance.source_kind,
    })
}

fn memory_store_failure_class(error: &MemoryStoreError) -> &'static str {
    match error {
        MemoryStoreError::Io { .. } => "storage_io",
        MemoryStoreError::InvalidJson { .. } => "storage_invalid_json",
        MemoryStoreError::InvalidCandidate { .. } => "storage_invalid_candidate",
        MemoryStoreError::DuplicateCandidate { .. } => "duplicate_candidate",
    }
}

pub(crate) fn workspace_file_hash(
    workspace: &std::path::Path,
    relative_path: &str,
) -> Result<String, LoopControllerError> {
    let failure = || {
        LoopControllerError::WorkspaceToolExecution(format!(
            "workspace file hash failed for {relative_path}"
        ))
    };
    let relative = std::path::Path::new(relative_path);
    if relative_path.is_empty()
        || relative.components().any(|component| {
            matches!(
                component,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            )
        })
    {
        return Err(failure());
    }
    // Canonicalize only the trusted root alias, not the file being hashed.
    let target = std::fs::canonicalize(workspace)
        .map_err(|_| failure())?
        .join(relative);
    let contents = read_regular_bounded(&target).map_err(|_| failure())?;
    Ok(workspace_content_hash(relative_path, &contents))
}

#[derive(Debug, PartialEq, Eq)]
enum MarkdownLinkFailure {
    Missing(usize),
    InvalidEvidence,
}

// Diagnostic actions may report problems. Only the verifier needs positive evidence.
fn read_only_verification_passed(recipe: Option<&str>, result: &serde_json::Value) -> bool {
    if result["executed"].as_bool() != Some(true) {
        return false;
    }
    match recipe {
        Some("git-status-readonly" | "git-diff-readonly" | "rg-fixed-search") => {
            result["exit_code"].as_i64() == Some(0)
        }
        Some("file-write-verification") => result["verified"].as_bool() == Some(true),
        Some("read-file-readonly") => result["content"].is_string(),
        Some("markdown-link-check") => check_markdown_links(result).is_ok(),
        _ => false,
    }
}

fn check_markdown_links(result: &serde_json::Value) -> Result<(), MarkdownLinkFailure> {
    match result["missing_local_links"].as_array() {
        Some(missing) if missing.is_empty() => Ok(()),
        Some(missing)
            if missing
                .iter()
                .all(|link| link.as_str().is_some_and(|s| !s.trim().is_empty())) =>
        {
            Err(MarkdownLinkFailure::Missing(missing.len()))
        }
        _ => Err(MarkdownLinkFailure::InvalidEvidence),
    }
}

fn controller_snapshot_id(loop_run_id: &str, step_id: &str, action_id: &str) -> String {
    let seed = format!("{loop_run_id}:{step_id}:{action_id}");
    format!("snapshot-{:x}", Sha256::digest(seed.as_bytes()))
}

fn redact_audit_text(value: &str) -> String {
    Redactor::default().redact_text_fail_closed(value)
}

fn redact_audit_payload(payload: serde_json::Value) -> serde_json::Value {
    Redactor::default()
        .redact_json_value(&payload)
        .unwrap_or_else(|_| json!({"redaction": FAIL_CLOSED_MARKER}))
}

fn build_model_tool_observation(
    action_id: Option<&str>,
    tool_id: Option<&str>,
    action_output: &ToolCallOutput,
    verification_output: Option<&ToolCallOutput>,
) -> Result<String, LoopControllerError> {
    let redacted_action = action_output.redacted_for_model()?;
    let redacted_verification = verification_output
        .map(ToolCallOutput::redacted_for_model)
        .transpose()?;
    let mut observation = serde_json::Map::new();
    observation.insert("kind".into(), json!("tool_result"));
    if let Some(action_id) = action_id {
        let action_id = validate_model_context_identifier(action_id, "action_id")?;
        observation.insert("action_id".into(), json!(action_id));
    }
    if let Some(tool_id) = tool_id {
        let tool_id = validate_model_context_identifier(tool_id, "tool_id")?;
        observation.insert("tool_id".into(), json!(tool_id));
    }
    observation.insert(
        "action_output".into(),
        serde_json::to_value(redacted_action).map_err(|_| {
            LoopControllerError::ModelToolContextRedaction(RedactionError::SerializationFailed)
        })?,
    );
    if let Some(verification_output) = redacted_verification {
        observation.insert(
            "verification_output".into(),
            serde_json::to_value(verification_output).map_err(|_| {
                LoopControllerError::ModelToolContextRedaction(RedactionError::SerializationFailed)
            })?,
        );
    }
    let observation = serde_json::to_string(&observation).map_err(|_| {
        LoopControllerError::ModelToolContextRedaction(RedactionError::SerializationFailed)
    })?;
    if observation.len() > MAX_MODEL_TOOL_CONTEXT_BYTES {
        return Err(LoopControllerError::ModelToolContextTooLarge {
            limit: MAX_MODEL_TOOL_CONTEXT_BYTES,
        });
    }
    Ok(observation)
}

fn validate_model_context_identifier(
    value: &str,
    field: &'static str,
) -> Result<String, LoopControllerError> {
    if value.is_empty()
        || value.len() > 128
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':'))
    {
        return Err(LoopControllerError::ModelToolContextIdentifierInvalid { field });
    }
    Ok(value.to_owned())
}

pub(crate) fn tool_call_identity(
    loop_run_id: &str,
    request_sequence: u64,
    step_id: &str,
    tool_id: &str,
) -> Result<String, LoopControllerError> {
    validate_tool_call_identity_inputs(loop_run_id, step_id, tool_id)?;
    let loop_run_id = loop_run_id.to_owned();
    let step_id = step_id.to_owned();
    let tool_id = tool_id.to_owned();
    let identity = format!("{loop_run_id}:tool:{request_sequence}:{step_id}:{tool_id}");
    if identity.len() > 512 {
        return Err(LoopControllerError::ModelToolContextIdentifierInvalid {
            field: "tool_call_id",
        });
    }
    Ok(identity)
}

fn validate_workspace_step_id(step_id: &str) -> Result<(), LoopControllerError> {
    validate_model_context_identifier(step_id, "step_id")?;
    if redact_audit_text(step_id) != step_id {
        return Err(LoopControllerError::ModelToolContextIdentifierInvalid { field: "step_id" });
    }
    Ok(())
}

fn validate_tool_call_identity_inputs(
    loop_run_id: &str,
    step_id: &str,
    tool_id: &str,
) -> Result<(), LoopControllerError> {
    validate_model_context_identifier(loop_run_id, "loop_run_id")?;
    validate_model_context_identifier(step_id, "step_id")?;
    validate_model_context_identifier(tool_id, "tool_id")?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn append_step_event(
    event_log: &mut EventLog,
    goal: &GoalContract,
    loop_run: &LoopRun,
    step: &LoopStep,
    event_type: &str,
    event_id: &str,
    payload: serde_json::Value,
    attempt_id: Option<String>,
) -> Result<u64, LoopControllerError> {
    let mut event = EventEnvelope::new(
        "loop_step",
        event_log.controller_id(&loop_run.loop_run_id, event_id)?,
        event_type,
        &step.step_id,
        &loop_run.loop_run_id,
        redact_audit_payload(payload),
    )?;
    event.project_id = Some(goal.project_id.clone());
    event.goal_id = Some(goal.goal_id.clone());
    event.task_run_id = Some(loop_run.task_run_id.clone());
    event.attempt_id = attempt_id;
    event.loop_run_id = Some(loop_run.loop_run_id.clone());
    event.step_id = Some(step.step_id.clone());
    Ok(event_log.append(event)?)
}

#[test]
fn read_only_verifiers_require_explicit_recipe_evidence() {
    let executed = json!({"executed":true});
    for recipe in [
        "file-write-verification",
        "read-file-readonly",
        "git-diff-readonly",
        "rg-fixed-search",
    ] {
        assert!(!read_only_verification_passed(Some(recipe), &executed));
    }
    let result = json!({"executed":true, "content":"", "exit_code":0, "verified":"true"});
    assert!(!read_only_verification_passed(None, &result));
    assert!(!read_only_verification_passed(Some("unknown"), &result));
    assert!(!read_only_verification_passed(
        Some("file-write-verification"),
        &result
    ));
    for recipe in ["read-file-readonly", "git-diff-readonly", "rg-fixed-search"] {
        assert!(read_only_verification_passed(Some(recipe), &result));
    }
    assert!(!read_only_verification_passed(
        Some("file-write-verification"),
        &json!({"executed":false, "verified":true}),
    ));
}

#[test]
fn markdown_verification_requires_an_explicit_empty_missing_list() {
    assert!(check_markdown_links(&json!({"missing_local_links":[]})).is_ok());
    assert_eq!(
        check_markdown_links(&json!({"missing_local_links":["one.md","two.md"]})),
        Err(MarkdownLinkFailure::Missing(2))
    );
    for invalid in [
        json!({}),
        json!({"missing_local_links":null}),
        json!({"missing_local_links":false}),
        json!({"missing_local_links":"[]"}),
        json!({"missing_local_links":["missing.md",null]}),
        json!({"missing_local_links":[" "]}),
    ] {
        assert_eq!(
            check_markdown_links(&invalid),
            Err(MarkdownLinkFailure::InvalidEvidence)
        );
    }
}

#[test]
fn legacy_action_fingerprint_keeps_repetition_limit_on_upgrade() {
    let mut tracker = NoProgressTracker::new(3, 2);
    assert!(!tracker.observe("model\ngoal\nfirst\nsecond", false));
    assert!(observe_model_action(
        &mut tracker,
        "model",
        "goal",
        "first\nsecond"
    ));
    assert_eq!(tracker.same_action_repetitions, 2);
    assert!(!tracker.last_action_fingerprint.unwrap().contains("first"));
}

#[cfg(all(test, unix))]
mod workspace_hash_tests {
    use super::workspace_file_hash;
    use sha2::{Digest, Sha256};
    use std::fs;
    use std::os::unix::fs::symlink;

    #[test]
    fn checkpoint_hash_preserves_domain_raw_bytes_root_alias_and_hardlinks() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("workspace")).unwrap();
        fs::write(root.path().join("original.md"), b"raw\r\n\0\xff").unwrap();
        fs::hard_link(
            root.path().join("original.md"),
            root.path().join("workspace/README.md"),
        )
        .unwrap();
        symlink(root.path().join("workspace"), root.path().join("alias")).unwrap();
        let expected = format!("sha256:{:x}", Sha256::digest(b"README.md\0raw\r\n\0\xff"));
        assert_eq!(
            workspace_file_hash(&root.path().join("alias"), "README.md").unwrap(),
            expected
        );
    }

    #[test]
    fn checkpoint_hash_accepts_exact_budget_and_rejects_plus_one() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("README.md"), vec![b'x'; 2 * 1024 * 1024]).unwrap();
        assert!(workspace_file_hash(root.path(), "README.md").is_ok());
        fs::write(
            root.path().join("README.md"),
            vec![b'x'; 2 * 1024 * 1024 + 1],
        )
        .unwrap();
        assert!(workspace_file_hash(root.path(), "README.md").is_err());
    }

    #[test]
    fn checkpoint_hash_rejects_leaf_and_ancestor_symlinks() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("original")).unwrap();
        fs::write(root.path().join("original/README.md"), b"fixture").unwrap();
        symlink(
            root.path().join("original/README.md"),
            root.path().join("README.md"),
        )
        .unwrap();
        symlink(root.path().join("original"), root.path().join("alias")).unwrap();
        assert!(workspace_file_hash(root.path(), "README.md").is_err());
        assert!(workspace_file_hash(root.path(), "alias/README.md").is_err());
    }
}

#[cfg(test)]
mod foreground_failure_tests {
    use super::*;
    use std::cell::Cell;

    fn controller(directory: &std::path::Path) -> ReadOnlyLoopController {
        ReadOnlyLoopController::start(
            EventLog::open(directory.join("events.jsonl")).unwrap(),
            GoalContract::new(
                "goal",
                "project",
                "fixture objective",
                vec![],
                vec![],
                vec![],
            ),
            "foreground",
            "task-run",
            LoopBudget::new(3, 0, 3, 1, 0, 3, 3, 3),
        )
        .unwrap()
    }

    #[test]
    fn iteration_limit_preserves_budget_error_at_each_later_audit_failure() {
        let event_types = [
            "loop_stop_condition",
            "resolved_loop_budget_exhausted",
            "resolved_loop_stopped",
        ];
        for failed_append in [2, 3] {
            let directory = tempfile::tempdir().unwrap();
            let mut controller = controller(directory.path());
            let mut previous = controller.event_log.read_all().unwrap().pop().unwrap();
            // EventLog reports overflow after persisting the record with sequence MAX.
            previous.sequence_no = Some(u64::MAX - failed_append as u64);
            let fault_path = directory.path().join("exhaustible-events.jsonl");
            std::fs::write(
                &fault_path,
                format!("{}\n", serde_json::to_string(&previous).unwrap()),
            )
            .unwrap();
            controller.event_log = EventLog::open(fault_path).unwrap();

            let error = controller.finish_resolved_iteration_limit(1, "step", "prompt-pack");
            assert!(matches!(
                error,
                LoopControllerError::StopConditionAuditFailed { original_error, audit_error }
                    if matches!(*original_error, LoopControllerError::BudgetExhausted(BudgetKind::Steps))
                        && matches!(*audit_error, LoopControllerError::EventLog(EventLogError::SequenceOverflow))
            ));
            let events = controller.event_log.read_all().unwrap();
            assert_eq!(events.last().unwrap().sequence_no, Some(u64::MAX));
            assert_eq!(
                events
                    .iter()
                    .skip(1)
                    .map(|event| event.event_type.as_str())
                    .collect::<Vec<_>>(),
                event_types[..failed_append]
            );
        }
    }

    #[test]
    fn foreground_failure_preserves_existing_state_and_closes_all_layers() {
        let directory = tempfile::tempdir().unwrap();
        let mut controller = controller(directory.path());
        controller.enable_reported_token_budget(100).unwrap();
        controller
            .task_run
            .reported_token_budget
            .as_mut()
            .unwrap()
            .settle("fixture-call", Some(3), Some(2))
            .unwrap();
        controller.budget.consume_step().unwrap();
        controller.budget.consume_model_call().unwrap();
        controller
            .task_run
            .artifact_refs
            .push("artifact:task".into());
        controller
            .task_run
            .evidence_refs
            .push("evidence:task".into());
        controller.task_run.attempts[0]
            .artifact_refs
            .push("artifact:attempt".into());
        controller
            .append_model_event(
                "model_call_started",
                "fixture-call:started",
                json!({"model_id": "fixture"}),
            )
            .unwrap();
        let budget = controller.budget.clone();
        let reported = controller.task_run.reported_token_budget.clone();
        let attempt_before = controller.task_run.attempts[0].clone();

        controller.close_failed_foreground_run().unwrap();

        assert_eq!(controller.status(), LoopStatus::Failed);
        assert_eq!(controller.task_run.status, TaskRunStatus::Failed);
        let attempt = &controller.task_run.attempts[0];
        assert_eq!(attempt.status, AttemptStatus::Failed);
        assert!(attempt.finished_at.is_some());
        assert_eq!(
            controller.loop_run.finished_at,
            controller.task_run.finished_at
        );
        assert!(controller.loop_run.finished_at.is_some());
        assert_eq!(controller.budget, budget);
        assert_eq!(controller.task_run.budget, budget);
        assert_eq!(controller.task_run.reported_token_budget, reported);
        assert_eq!(controller.task_run.artifact_refs, ["artifact:task"]);
        assert_eq!(controller.task_run.evidence_refs, ["evidence:task"]);
        assert_eq!(attempt.artifact_refs, attempt_before.artifact_refs);
        assert_eq!(
            attempt.evidence_refs,
            [
                attempt_before.evidence_refs,
                vec!["foreground:failed".into()]
            ]
            .concat()
        );
        assert_eq!(attempt.verification_status, "model_step_failed");
        let state = (controller.loop_run.clone(), controller.task_run.clone());
        controller.close_failed_foreground_run().unwrap();
        assert_eq!(
            (controller.loop_run.clone(), controller.task_run.clone()),
            state
        );
        let events = controller.event_log.read_all().unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|event| event.event_type == "loop_failed")
                .count(),
            1
        );
    }

    struct CountingAdapter(Cell<usize>);

    impl ModelAdapter for CountingAdapter {
        fn complete(
            &self,
            _: ModelRequest,
        ) -> Result<crate::model_adapter::ModelResponse, ModelAdapterError> {
            self.0.set(self.0.get() + 1);
            Ok(crate::model_adapter::ModelResponse {
                decision: ModelDecision::ContinueObservation,
                summary: "fixture".into(),
            })
        }
    }

    #[test]
    fn foreground_audit_failure_leaves_closed_state_without_fake_evidence_or_resend() {
        let directory = tempfile::tempdir().unwrap();
        let mut controller = controller(directory.path());
        let event_path = directory.path().join("events.jsonl");
        let saved_path = directory.path().join("events.saved.jsonl");
        std::fs::rename(&event_path, &saved_path).unwrap();
        std::fs::create_dir(&event_path).unwrap();
        let evidence = controller.task_run.attempts[0].evidence_refs.clone();

        assert!(matches!(
            controller.close_failed_foreground_run(),
            Err(LoopControllerError::EventLog(_))
        ));
        assert_eq!(controller.status(), LoopStatus::Failed);
        assert_eq!(controller.task_run.status, TaskRunStatus::Failed);
        assert_eq!(
            controller.task_run.attempts[0].status,
            AttemptStatus::Failed
        );
        assert_eq!(controller.task_run.attempts[0].evidence_refs, evidence);
        let state = (controller.loop_run.clone(), controller.task_run.clone());
        std::fs::remove_dir(&event_path).unwrap();
        std::fs::rename(&saved_path, &event_path).unwrap();
        controller.close_failed_foreground_run().unwrap();
        assert_eq!(
            (controller.loop_run.clone(), controller.task_run.clone()),
            state
        );
        let adapter = CountingAdapter(Cell::new(0));
        assert!(matches!(
            controller.run_model_step(&adapter, "fixture", "next-step", "fixture"),
            Err(LoopControllerError::Terminal)
        ));
        assert_eq!(adapter.0.get(), 0);
        assert_eq!(controller.event_log.read_all().unwrap().len(), 1);
    }

    #[test]
    fn foreground_failure_does_not_mutate_non_running_states() {
        for status in [
            LoopStatus::Completed,
            LoopStatus::Paused,
            LoopStatus::Cancelled,
            LoopStatus::Failed,
        ] {
            let directory = tempfile::tempdir().unwrap();
            let mut controller = controller(directory.path());
            match status {
                LoopStatus::Completed => {
                    controller.complete().unwrap();
                }
                LoopStatus::Failed => {
                    controller.fail("fixture failed").unwrap();
                }
                LoopStatus::Paused => controller.loop_run.pause(),
                LoopStatus::Cancelled => controller.loop_run.cancel(),
                LoopStatus::Running => unreachable!(),
            }
            let before = (
                controller.loop_run.clone(),
                controller.task_run.clone(),
                controller.budget.clone(),
                controller.event_log.read_all().unwrap(),
            );
            controller.close_failed_foreground_run().unwrap();
            assert_eq!(
                (
                    controller.loop_run.clone(),
                    controller.task_run.clone(),
                    controller.budget.clone(),
                    controller.event_log.read_all().unwrap()
                ),
                before
            );
        }
    }
}
