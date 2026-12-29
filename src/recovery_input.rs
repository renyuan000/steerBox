//! Private, opt-in recovery inputs. Correspondence never grants execution authority.
pub mod cold_start;
mod effects;
#[cfg(target_os = "linux")]
pub(crate) use effects::source_patch::repair_publication_task_view;
pub(crate) use effects::source_patch::verified_publication;
#[cfg(target_os = "linux")]
pub(crate) use effects::source_patch::verified_repair_publication;
pub(crate) use effects::source_patch::verified_repair_publication_block;
mod io;
#[cfg(target_os = "linux")]
pub(crate) fn persist_build_file(path: &Path, bytes: &[u8]) -> Result<(), RecoveryInputError> {
    io::persist_new(path, bytes)
}
#[cfg(target_os = "linux")]
pub(crate) fn read_build_file(path: &Path) -> Result<Vec<u8>, RecoveryInputError> {
    io::read_private(path, RECORD_CAP)
}
pub mod markdown;
pub mod proposal;
mod reconcile;
pub mod restore_evidence;
mod validation;
#[cfg(all(test, target_os = "linux"))]
pub(crate) use reconcile::check_repair_start;
pub(crate) use validation::{decode as decode_strict, UniqueJson};

use crate::domain::{GoalContract, LoopRun, NoProgressTracker, PlanExecutionStage, TaskRun};
use crate::model_call_store::ModelCallStore;
use crate::runtime_config::RuntimeConfig;
use crate::strategy_selector::StrategyDecision;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::{Component, Path, PathBuf};
use thiserror::Error;

const RECORD_CAP: usize = 2 * 1024 * 1024;
const EVENT_CAP: usize = 16 * 1024 * 1024;
const AUDIT_CAP: usize = 4 * 1024 * 1024;

// Reserve one maximum-size, sealed event per pending write. The caller
// holds the project writer while checking and consuming this allowance.
pub(crate) fn memory_events_fit(bytes: u64, count: u64, pending: u32) -> bool {
    count.saturating_add(u64::from(pending)) <= u64::from(reconcile::RECORD_LIMIT)
        && bytes.saturating_add(u64::from(pending) * reconcile::LINE_CAP as u64) < EVENT_CAP as u64
}

#[test]
fn memory_event_reserve_includes_final_audit_rows() {
    assert!(memory_events_fit(0, 9_996, 4));
    assert!(!memory_events_fit(0, 9_997, 4));
    assert!(!memory_events_fit(12 * 1024 * 1024, 30, 4));
}

pub(crate) fn read_memory_events(
    file: &mut std::fs::File,
) -> Result<Vec<crate::domain::EventEnvelope>, RecoveryInputError> {
    let bytes = io::read_pinned(file, EVENT_CAP)?;
    reconcile::decode_events(&reconcile::lines(&bytes)?)
}

pub(crate) fn read_pinned_approvals(
    file: &mut std::fs::File,
) -> Result<
    (
        usize,
        std::collections::BTreeMap<String, crate::approval_contract::ApprovalRecord>,
    ),
    RecoveryInputError,
> {
    let bytes = io::read_pinned(file, AUDIT_CAP)?;
    let lines = reconcile::lines(&bytes)?;
    Ok((lines.len(), reconcile::decode_approvals(&lines)?))
}

pub(crate) fn read_memory_records<T: serde::de::DeserializeOwned + Serialize>(
    file: &mut std::fs::File,
) -> Result<Vec<T>, RecoveryInputError> {
    let bytes = io::read_pinned(file, EVENT_CAP)?;
    reconcile::lines(&bytes)?
        .into_iter()
        .map(validation::decode)
        .collect()
}

pub(crate) fn audit_append_fits(bytes: u64, lines: usize, encoded: usize) -> bool {
    lines < reconcile::RECORD_LIMIT as usize
        && encoded <= reconcile::LINE_CAP
        && bytes.saturating_add(encoded as u64) < AUDIT_CAP as u64
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum RecoveryInputError {
    #[error("recovery input is unsafe or unavailable")]
    UnsafeOrUnavailable,
    #[error("recovery input limit reached")]
    LimitReached,
    #[error("recovery input record is invalid")]
    InvalidRecord,
    #[error("recovery input write is unconfirmed; do not automatically retry")]
    WriteUnconfirmed,
    #[error("recovery input sources do not match")]
    SourcesChanged,
}

/// Plan metadata captured from the controller's current plan execution state.
/// It contains no plan or goal body and is not a recovery authorization.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RecoveryPlanState {
    pub(super) schema_version: u32,
    pub(super) plan_id: String,
    pub(super) plan_revision: u64,
    pub(super) goal_revision: u64,
    pub(super) stage: PlanExecutionStage,
    pub(super) object_version: u64,
}

impl RecoveryPlanState {
    pub fn schema_version(&self) -> u32 {
        self.schema_version
    }
    pub fn plan_id(&self) -> &str {
        &self.plan_id
    }
    pub fn plan_revision(&self) -> u64 {
        self.plan_revision
    }
    pub fn goal_revision(&self) -> u64 {
        self.goal_revision
    }
    pub fn stage(&self) -> PlanExecutionStage {
        self.stage
    }
    pub fn object_version(&self) -> u64 {
        self.object_version
    }
}

impl fmt::Debug for RecoveryPlanState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RecoveryPlanState { private: true }")
    }
}

/// Contains private task text. Host access is not permission to send it to a model.
#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct RecoveryState {
    pub(super) goal: GoalContract,
    pub(super) loop_run: LoopRun,
    pub(super) task_run: TaskRun,
    pub(super) next_step_no: u32,
    pub(super) no_progress: NoProgressTracker,
    pub(super) strategy: Option<StrategyDecision>,
    pub(super) strategy_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) plan: Option<RecoveryPlanState>,
}

impl RecoveryState {
    pub fn goal(&self) -> &GoalContract {
        &self.goal
    }
    pub fn loop_run(&self) -> &LoopRun {
        &self.loop_run
    }
    pub fn task_run(&self) -> &TaskRun {
        &self.task_run
    }
    pub fn next_step_no(&self) -> u32 {
        self.next_step_no
    }
    pub fn no_progress(&self) -> &NoProgressTracker {
        &self.no_progress
    }
    pub fn strategy(&self) -> Option<&StrategyDecision> {
        self.strategy.as_ref()
    }
    pub fn strategy_revision(&self) -> u64 {
        self.strategy_revision
    }
    pub fn plan(&self) -> Option<&RecoveryPlanState> {
        self.plan.as_ref()
    }
}

impl fmt::Debug for RecoveryState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RecoveryState { private: true }")
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RecoverySource {
    Events,
    ModelCalls,
    ModelFailures,
    ToolCalls,
    SideEffects,
    Traces,
    Checkpoints,
    Commands,
    Approvals,
}
const V1_SOURCE_COUNT: usize = 7;
const V2_SOURCE_COUNT: usize = 8;
const SOURCES: [RecoverySource; 9] = [
    RecoverySource::Events,
    RecoverySource::ModelCalls,
    RecoverySource::ModelFailures,
    RecoverySource::ToolCalls,
    RecoverySource::SideEffects,
    RecoverySource::Traces,
    RecoverySource::Checkpoints,
    RecoverySource::Commands,
    RecoverySource::Approvals,
];

/// Paths supplied by the trusted host, never from the saved record or a model action.
#[derive(Clone)]
pub struct RecoveryInputPaths {
    paths: [Option<PathBuf>; SOURCES.len()],
}

impl fmt::Debug for RecoveryInputPaths {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RecoveryInputPaths { private: true }")
    }
}

impl RecoveryInputPaths {
    /// All other sources are explicitly unconfigured, not implicitly audited.
    pub fn events_only(events: impl Into<PathBuf>) -> Self {
        let mut paths = [const { None }; SOURCES.len()];
        paths[0] = Some(events.into());
        Self { paths }
    }
    /// Pure path calculation: does not load configuration or credential contents.
    pub fn from_config(config: &RuntimeConfig) -> Self {
        let [model, failures, _, _] = ModelCallStore::storage_paths_for(config.model_calls_path());
        Self {
            paths: [
                Some(config.events_path()),
                Some(model),
                Some(failures),
                Some(config.tool_calls_path()),
                Some(config.side_effects_path()),
                Some(config.traces_path()),
                Some(config.checkpoints_path()),
                Some(config.commands_path()),
                None, // Approval reconciliation requires an explicitly attached store.
            ],
        }
    }
    pub fn with_source(mut self, kind: RecoverySource, path: impl Into<PathBuf>) -> Self {
        let index = SOURCES
            .iter()
            .position(|source| *source == kind)
            .expect("fixed source kind");
        self.paths[index] = Some(path.into());
        self
    }
    pub(crate) fn matches_events(&self, path: &Path) -> bool {
        self.paths[0]
            .as_deref()
            .is_some_and(|events| same_path(events, path))
    }
    pub(crate) fn commands(&self) -> Option<&Path> {
        self.paths[V1_SOURCE_COUNT].as_deref()
    }
    pub(crate) fn approvals(&self) -> Option<&Path> {
        self.paths[V2_SOURCE_COUNT].as_deref()
    }
    fn schema(&self) -> (u32, usize) {
        if self.approvals().is_some() {
            (3, SOURCES.len())
        } else if self.commands().is_some() {
            (2, V2_SOURCE_COUNT)
        } else {
            (1, V1_SOURCE_COUNT)
        }
    }
    fn validate(&self) -> Result<(), RecoveryInputError> {
        if self.paths[0].is_none() {
            return Err(RecoveryInputError::InvalidRecord);
        }
        for (index, path) in self.paths.iter().enumerate() {
            if let Some(path) = path {
                validate_path(path)?;
                if self.paths[..index]
                    .iter()
                    .flatten()
                    .any(|prior| same_path(prior, path))
                {
                    return Err(RecoveryInputError::InvalidRecord);
                }
            }
        }
        Ok(())
    }
}

fn validate_path(path: &Path) -> Result<(), RecoveryInputError> {
    if !path.is_absolute()
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir))
    {
        return Err(RecoveryInputError::UnsafeOrUnavailable);
    }
    Ok(())
}
fn same_path(left: &Path, right: &Path) -> bool {
    left.components().eq(right.components())
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, tag = "presence", rename_all = "snake_case")]
enum SourceContent {
    Unconfigured,
    Missing,
    Present {
        bytes: u64,
        sha256: String,
        records: u32,
    },
}
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct SourceBoundary {
    kind: RecoverySource,
    content: SourceContent,
}

/// Host-only record. There is deliberately no resumed-controller constructor.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryInput {
    schema_version: u32,
    state: RecoveryState,
    sources: Vec<SourceBoundary>,
    event_sequence: u64,
}
impl fmt::Debug for RecoveryInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RecoveryInput { private: true, resume_authorized: false }")
    }
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryVerdict {
    InputsMatchOnly,
    SourcesChanged,
    SourcesUnavailable,
    InvalidSources,
    InconsistentState,
    PendingAudit,
    AuditReconciliationRequired,
}
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RecoveryAssessment {
    pub verdict: RecoveryVerdict,
    pub resume_authorized: bool,
    pub complete_recovery_coverage: bool,
}

/// Diagnostic prerequisites only; it never grants authority to resume.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ResumePreflight {
    pub assessment: RecoveryAssessment,
    pub requested_unconfigured_sources: Vec<RecoverySource>,
    pub saved_unconfigured_sources: Vec<RecoverySource>,
    pub runtime_ownership_verified: bool,
    pub resume_authorized: bool,
}

impl RecoveryInput {
    pub(crate) fn capture(
        state: RecoveryState,
        paths: &RecoveryInputPaths,
    ) -> Result<Self, RecoveryInputError> {
        validation::validate(&state)?;
        let scan = reconcile::scan(paths, &state)?;
        let record = Self {
            schema_version: paths.schema().0,
            state,
            sources: scan.sources,
            event_sequence: scan.event_sequence,
        };
        record.validate()?;
        Ok(record)
    }
    pub fn state(&self) -> &RecoveryState {
        &self.state
    }
    /// New private file only. Failure may leave uncertain bytes; never blindly retry.
    pub fn persist_new(
        &self,
        path: impl AsRef<Path>,
        sources: &RecoveryInputPaths,
    ) -> Result<(), RecoveryInputError> {
        let path = path.as_ref();
        validate_path(path)?;
        sources.validate()?;
        if sources
            .paths
            .iter()
            .flatten()
            .any(|source| same_path(path, source))
        {
            return Err(RecoveryInputError::UnsafeOrUnavailable);
        }
        self.validate()?;
        let scan = reconcile::scan(sources, &self.state)?;
        if scan.sources != self.sources || scan.event_sequence != self.event_sequence {
            return Err(RecoveryInputError::SourcesChanged);
        }
        let mut bytes = serde_json::to_vec(self).map_err(|_| RecoveryInputError::InvalidRecord)?;
        bytes.push(b'\n');
        if bytes.len() >= RECORD_CAP {
            return Err(RecoveryInputError::LimitReached);
        }
        io::persist_new(path, &bytes)
    }
    pub fn load(path: impl AsRef<Path>) -> Result<Self, RecoveryInputError> {
        validate_path(path.as_ref())?;
        let bytes = io::read_private(path.as_ref(), RECORD_CAP)?;
        if !bytes.ends_with(b"\n") {
            return Err(RecoveryInputError::InvalidRecord);
        }
        let record: Self = validation::decode(&bytes)?;
        record.validate()?;
        Ok(record)
    }
    fn validate(&self) -> Result<(), RecoveryInputError> {
        let expected = match self.schema_version {
            1 => V1_SOURCE_COUNT,
            2 => V2_SOURCE_COUNT,
            3 => SOURCES.len(),
            _ => return Err(RecoveryInputError::InvalidRecord),
        };
        if self.schema_version > 1
            && self
                .sources
                .last()
                .is_none_or(|boundary| matches!(boundary.content, SourceContent::Unconfigured))
        {
            return Err(RecoveryInputError::InvalidRecord);
        }
        if self.sources.len() != expected || self.event_sequence == 0 {
            return Err(RecoveryInputError::InvalidRecord);
        }
        for (boundary, kind) in self.sources.iter().zip(SOURCES) {
            if boundary.kind != kind {
                return Err(RecoveryInputError::InvalidRecord);
            }
            if let SourceContent::Present {
                bytes,
                sha256,
                records,
            } = &boundary.content
            {
                let cap = if kind == RecoverySource::Events {
                    EVENT_CAP
                } else {
                    AUDIT_CAP
                };
                if *bytes >= cap as u64
                    || *records > reconcile::RECORD_LIMIT
                    || sha256.len() != 64
                    || !sha256
                        .bytes()
                        .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
                {
                    return Err(RecoveryInputError::InvalidRecord);
                }
                if kind == RecoverySource::Events
                    && (*records == 0 || u64::from(*records) != self.event_sequence)
                {
                    return Err(RecoveryInputError::InvalidRecord);
                }
            } else if kind == RecoverySource::Events {
                return Err(RecoveryInputError::InvalidRecord);
            }
        }
        validation::validate(&self.state)
    }
    pub fn assess(&self, paths: &RecoveryInputPaths) -> RecoveryAssessment {
        let verdict = if self.validate().is_err() {
            RecoveryVerdict::InconsistentState
        } else {
            match reconcile::scan(paths, &self.state) {
                Err(RecoveryInputError::UnsafeOrUnavailable | RecoveryInputError::LimitReached) => {
                    RecoveryVerdict::SourcesUnavailable
                }
                Err(_) => RecoveryVerdict::InvalidSources,
                Ok(scan)
                    if scan.sources != self.sources
                        || scan.event_sequence != self.event_sequence =>
                {
                    RecoveryVerdict::SourcesChanged
                }
                Ok(scan) => scan.verdict,
            }
        };
        RecoveryAssessment {
            verdict,
            resume_authorized: false,
            complete_recovery_coverage: false,
        }
    }

    /// Re-scan the saved boundaries and report explicitly absent source inputs.
    /// Matching inputs are not a grant: process ownership, cross-ledger atomicity,
    /// and the complete continuation contract are not established by this API.
    pub fn preflight_resume(&self, paths: &RecoveryInputPaths) -> ResumePreflight {
        ResumePreflight {
            assessment: self.assess(paths),
            requested_unconfigured_sources: SOURCES
                .iter()
                .zip(paths.paths.iter())
                .filter_map(|(source, path)| path.is_none().then_some(*source))
                .collect(),
            saved_unconfigured_sources: SOURCES
                .iter()
                .filter(|source| {
                    self.sources
                        .iter()
                        .find(|item| item.kind == **source)
                        .is_none_or(|item| matches!(item.content, SourceContent::Unconfigured))
                })
                .copied()
                .collect(),
            runtime_ownership_verified: false,
            resume_authorized: false,
        }
    }
}
