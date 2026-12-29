use crate::approval_contract::{ApprovalRequest, ApprovalScope, ApprovalStatus, ApprovalStore};
use crate::domain::{EventEnvelope, GoalContract};
use crate::event_log::EventLog;
use crate::memory::{MemoryCandidate, MemoryCatalog, MemoryError, MemoryReviewError};
use crate::policy_gate::{PolicyDecision, PolicyGate, PolicyRequest};
use crate::tool_registry::ToolRegistry;
use chrono::{DateTime, Utc};
use serde_json::{from_str, json};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use thiserror::Error;

pub use crate::tool_registry::PROJECT_MEMORY_PROMOTION_TOOL;
mod activation;
mod reconstruction;
mod snapshot;
mod validation;
pub use reconstruction::AcceptedProjectMemory;
const PROMOTION_APPROVAL_SUMMARY: &str = "Accept one reviewed project memory candidate";

pub(crate) fn valid_memory_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 160
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b':' | b'.' | b'_' | b'-'))
}

pub(super) fn publication_event_id(memory_id: &str, version: u64) -> String {
    if version == 1 {
        format!("{memory_id}:memory_promoted")
    } else {
        format!("{memory_id}:v{version}:memory_promoted")
    }
}

pub(super) fn intent_event_id(memory_id: &str, version: u64) -> String {
    if version == 1 {
        format!("{memory_id}:memory_promotion_requested")
    } else {
        format!("{memory_id}:v{version}:memory_promotion_requested")
    }
}

pub(super) fn activation_event_id(memory_id: &str, version: u64) -> String {
    if version == 1 {
        format!("{memory_id}:memory_activated")
    } else {
        format!("{memory_id}:v{version}:memory_activated")
    }
}

pub(super) fn publication_object_version(
    publication: &EventEnvelope,
) -> Result<u64, MemoryPromotionError> {
    match publication.payload.get("object_version") {
        None => Ok(1),
        Some(value) => value
            .as_u64()
            .filter(|version| *version > 0)
            .ok_or(MemoryPromotionError::InvalidEvidence),
    }
}

pub(super) fn current_active_version(
    events: &[EventEnvelope],
    project_id: &str,
    memory_id: &str,
) -> Result<Option<u64>, MemoryPromotionError> {
    let mut versions = std::collections::BTreeMap::new();
    for event in events {
        if event.event_type != "memory_activated"
            || event.project_id.as_deref() != Some(project_id)
            || (event.aggregate_id != memory_id
                && event
                    .payload
                    .get("memory_id")
                    .and_then(serde_json::Value::as_str)
                    != Some(memory_id))
        {
            continue;
        }
        let version = event
            .payload
            .get("object_version")
            .and_then(serde_json::Value::as_u64)
            .filter(|version| *version > 0)
            .ok_or(MemoryPromotionError::InvalidEvidence)?;
        if event.aggregate_type != "memory_record"
            || event.aggregate_id != memory_id
            || event
                .payload
                .get("memory_id")
                .and_then(serde_json::Value::as_str)
                != Some(memory_id)
            || event.event_id != activation_event_id(memory_id, version)
            || versions.insert(version, event.sequence_no).is_some()
        {
            return Err(MemoryPromotionError::InvalidEvidence);
        }
    }
    Ok(versions.into_keys().max())
}

pub(super) fn version_invalidated(
    events: &[EventEnvelope],
    project_id: &str,
    memory_id: &str,
    version: u64,
) -> Result<bool, MemoryPromotionError> {
    version_invalidated_impl(events, project_id, memory_id, version, None)
}

/// Sequence boundary for parent invalidation historical/current checks.
pub(super) fn version_invalidated_before(
    events: &[EventEnvelope],
    project_id: &str,
    memory_id: &str,
    version: u64,
    before_sequence: u64,
) -> Result<bool, MemoryPromotionError> {
    version_invalidated_impl(
        events,
        project_id,
        memory_id,
        version,
        Some(before_sequence),
    )
}

fn version_invalidated_impl(
    events: &[EventEnvelope],
    project_id: &str,
    memory_id: &str,
    version: u64,
    before_sequence: Option<u64>,
) -> Result<bool, MemoryPromotionError> {
    let mut invalidated = false;
    for event in events {
        if event.project_id.as_deref() != Some(project_id)
            || !matches!(
                event.event_type.as_str(),
                "memory_revoked"
                    | "memory_expired"
                    | "memory_superseded"
                    | "memory_archived"
                    | "memory_stale"
                    | "memory_rejected"
            )
            || (event.aggregate_id != memory_id
                && event
                    .payload
                    .get("memory_id")
                    .and_then(serde_json::Value::as_str)
                    != Some(memory_id))
        {
            continue;
        }
        if event.aggregate_type != "memory_record"
            || event.aggregate_id != memory_id
            || event
                .payload
                .get("memory_id")
                .and_then(serde_json::Value::as_str)
                != Some(memory_id)
        {
            return Err(MemoryPromotionError::InvalidEvidence);
        }
        let event_version = event
            .payload
            .get("object_version")
            .and_then(serde_json::Value::as_u64)
            .filter(|value| *value > 0)
            .ok_or(MemoryPromotionError::InvalidEvidence)?;
        if event_version != version {
            continue;
        }
        let sequence = event
            .sequence_no
            .ok_or(MemoryPromotionError::InvalidEvidence)?;
        if before_sequence.is_some_and(|before| sequence >= before) {
            continue;
        }
        invalidated = true;
    }
    Ok(invalidated)
}

fn find_event<'a>(
    events: &'a [EventEnvelope],
    event_id: &str,
) -> Result<&'a EventEnvelope, MemoryPromotionError> {
    let mut matches = events.iter().filter(|event| event.event_id == event_id);
    let event = matches
        .next()
        .ok_or(MemoryPromotionError::InvalidEvidence)?;
    if matches.next().is_some() {
        return Err(MemoryPromotionError::InvalidEvidence);
    }
    Ok(event)
}

pub(super) fn parent_version_refs(
    events: &[EventEnvelope],
    project_id: &str,
    memory_id: &str,
    version: u64,
) -> Result<(String, String), MemoryPromotionError> {
    let parent = version
        .checked_sub(1)
        .filter(|version| *version >= 1)
        .ok_or(MemoryPromotionError::InvalidEvidence)?;
    let parent_publication_id = publication_event_id(memory_id, parent);
    let parent_activation_id = activation_event_id(memory_id, parent);
    let publication = find_event(events, &parent_publication_id)?;
    let activation = find_event(events, &parent_activation_id)?;
    if publication.project_id.as_deref() != Some(project_id)
        || publication.aggregate_type != "memory_record"
        || publication.aggregate_id != memory_id
        || publication
            .payload
            .get("memory_id")
            .and_then(serde_json::Value::as_str)
            != Some(memory_id)
        || publication_object_version(publication)? != parent
        || activation.project_id.as_deref() != Some(project_id)
        || activation.aggregate_type != "memory_record"
        || activation.aggregate_id != memory_id
        || activation
            .payload
            .get("memory_id")
            .and_then(serde_json::Value::as_str)
            != Some(memory_id)
        || activation
            .payload
            .get("object_version")
            .and_then(serde_json::Value::as_u64)
            != Some(parent)
        || activation.sequence_no <= publication.sequence_no
    {
        return Err(MemoryPromotionError::InvalidEvidence);
    }
    Ok((parent_publication_id, parent_activation_id))
}

pub(super) fn require_parent_active(
    events: &[EventEnvelope],
    project_id: &str,
    memory_id: &str,
    version: u64,
) -> Result<(String, String), MemoryPromotionError> {
    let parent = version
        .checked_sub(1)
        .filter(|version| *version >= 1)
        .ok_or(MemoryPromotionError::InvalidEvidence)?;
    if current_active_version(events, project_id, memory_id)? != Some(parent)
        || version_invalidated(events, project_id, memory_id, parent)?
    {
        return Err(MemoryPromotionError::InvalidEvidence);
    }
    parent_version_refs(events, project_id, memory_id, version)
}

struct VersionPromotionBinding {
    fingerprint: String,
    review_sequence: u64,
    capability: String,
    parent_publication_event_id: String,
    parent_activation_event_id: String,
}

/// IDs supplied by the trusted host for one explicit promotion.
pub struct ProjectMemoryPromotion<'a> {
    pub promotion_id: &'a str,
    pub candidate_id: &'a str,
    pub review_id: &'a str,
    pub approval_request_id: &'a str,
}

/// IDs supplied by the trusted host for one explicit version promotion.
/// Parent publication/activation references are derived from the logical
/// memory ID and `object_version - 1`, never supplied independently.
pub struct ProjectMemoryVersionPromotion<'a> {
    pub memory_id: &'a str,
    pub object_version: u64,
    pub promotion_id: &'a str,
    pub candidate_id: &'a str,
    pub review_id: &'a str,
    pub approval_request_id: &'a str,
}

#[derive(Debug, Error)]
pub enum MemoryPromotionError {
    #[error("candidate store failed: {0}")]
    Store(#[from] MemoryStoreError),
    #[error("candidate review failed: {0}")]
    Review(#[from] MemoryReviewError),
    #[error("invalid project promotion scope or identity")]
    InvalidScope,
    #[error("candidate is missing from the project store")]
    CandidateNotFound,
    #[error("promotion, candidate, or audit identity was already used")]
    Replay,
    #[error("project promotion policy denied the operation")]
    PolicyDenied,
    #[error("a matching one-time approval is required")]
    ApprovalRequired,
    #[error("approval storage or consumption failed")]
    ApprovalStorage,
    #[error("project promotion audit failed")]
    Audit,
    #[error(
        "approval was consumed but publication was not acknowledged; reconcile the project log"
    )]
    PublicationUncertain,
    #[error("project memory evidence is missing, ambiguous, or inconsistent")]
    InvalidEvidence,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum MemoryStoreError {
    #[error("memory store I/O failed: {message}")]
    Io { message: String },
    #[error("memory candidate JSON is invalid at line {line}")]
    InvalidJson { line: usize },
    #[error("memory candidate is invalid at line {line}: {field}: {reason}")]
    InvalidCandidate {
        line: usize,
        field: String,
        reason: String,
    },
    #[error("memory candidate ID is duplicated at line {line}")]
    DuplicateCandidate { line: usize },
}

/// Append-only JSONL storage for unpromoted memory candidate metadata.
/// Reading validates schema and candidate fields but never resolves source events,
/// promotes candidates, or grants runtime authorization.
#[derive(Debug, Clone)]
pub struct MemoryStore {
    path: PathBuf,
}

impl MemoryStore {
    pub fn open(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn append(&self, candidate: &MemoryCandidate) -> Result<(), MemoryStoreError> {
        validate_candidate(candidate, 0)?;
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).map_err(io_error)?;
        }
        let _lock = self.acquire_lock()?;
        let existing = self.read_all_unlocked()?;
        if existing
            .iter()
            .any(|stored| stored.candidate_id == candidate.candidate_id)
        {
            return Err(MemoryStoreError::DuplicateCandidate { line: 0 });
        }

        let encoded = serde_json::to_string(candidate)
            .map_err(|_| MemoryStoreError::InvalidJson { line: 0 })?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(io_error)?;
        writeln!(file, "{encoded}").map_err(io_error)
    }

    pub fn read_all(&self) -> Result<Vec<MemoryCandidate>, MemoryStoreError> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).map_err(io_error)?;
        }
        let _lock = self.acquire_lock()?;
        self.read_all_unlocked()
    }

    pub fn read_catalog(&self) -> Result<MemoryCatalog, MemoryStoreError> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).map_err(io_error)?;
        }
        let _lock = self.acquire_lock()?;
        self.read_catalog_unlocked()
    }

    /// Builds the exact request the host must submit for human review.
    /// The host supplies the trusted project stores and current goal context.
    pub fn prepare_project_promotion(
        &self,
        promotion: &ProjectMemoryPromotion<'_>,
        goal: &GoalContract,
        request: &PolicyRequest,
        log: &EventLog,
        created_at: DateTime<Utc>,
        expires_at: DateTime<Utc>,
    ) -> Result<ApprovalRequest, MemoryPromotionError> {
        let _lock = self.acquire_lock()?;
        let (_, _, capability) = self.promotion_binding(promotion, goal, request, log)?;
        ApprovalRequest::at(
            promotion.approval_request_id,
            &goal.project_id,
            &request.loop_run_id,
            &request.task_run_id,
            PROJECT_MEMORY_PROMOTION_TOOL,
            capability,
            "metadata_only",
            PROMOTION_APPROVAL_SUMMARY,
            created_at,
            expires_at,
        )
        .map_err(|_| MemoryPromotionError::ApprovalRequired)
    }

    pub fn promote_project_candidate(
        &self,
        promotion: &ProjectMemoryPromotion<'_>,
        goal: &GoalContract,
        request: &PolicyRequest,
        log: &mut EventLog,
        approvals: &ApprovalStore,
    ) -> Result<u64, MemoryPromotionError> {
        let _lock = self.acquire_lock()?;
        let writer = log.lock_writer().map_err(|_| MemoryPromotionError::Audit)?;
        let (fingerprint, review_sequence, capability) =
            self.promotion_binding(promotion, goal, request, log)?;
        log.refresh_memory_writer(&writer)
            .map_err(|_| MemoryPromotionError::Audit)?;
        log.with_writer(writer, |log| {
            log.ensure_memory_capacity(3)
                .map_err(|_| MemoryPromotionError::Audit)?;
            let registry = ToolRegistry::project_memory_promotion()
                .map_err(|_| MemoryPromotionError::PolicyDenied)?;
            let gate = PolicyGate::new();
            let policy = gate.evaluate(&registry, goal, request);
            if policy.decision != PolicyDecision::RequireHumanApproval {
                gate.record_decision(log, request, &policy)
                    .map_err(|_| MemoryPromotionError::Audit)?;
                return Err(MemoryPromotionError::PolicyDenied);
            }

            let records = approvals
                .read_all()
                .map_err(|_| MemoryPromotionError::ApprovalStorage)?;
            let record = records
                .iter()
                .find(|record| record.request.request_id == promotion.approval_request_id)
                .ok_or(MemoryPromotionError::ApprovalRequired)?;
            let bound = &record.request;
            let matches_action = |r: &ApprovalRequest| {
                r.project_id == goal.project_id
                    && r.tool_id == PROJECT_MEMORY_PROMOTION_TOOL
                    && r.capability == capability
                    && r.data_class == "metadata_only"
                    && r.summary == PROMOTION_APPROVAL_SUMMARY
            };
            if record.status != ApprovalStatus::Approved
                || record.scope != Some(ApprovalScope::Once)
                || !matches_action(bound)
                || bound.session_id != request.loop_run_id
                || bound.task_run_id != request.task_run_id
                || records.iter().any(|other| {
                    other.status == ApprovalStatus::Approved
                        && matches!(
                            other.scope,
                            Some(ApprovalScope::Task | ApprovalScope::Session)
                        )
                        && matches_action(&other.request)
                        && other.request.session_id == bound.session_id
                        && (other.scope == Some(ApprovalScope::Session)
                            || other.request.task_run_id == bound.task_run_id)
                })
            {
                return Err(MemoryPromotionError::ApprovalRequired);
            }

            let snapshot = self.memory_snapshot(log, approvals.path())?;
            if !log.matches_snapshot(snapshot.events.len())
                || !snapshot.matches_candidate(promotion.candidate_id, &fingerprint)
            {
                return Err(MemoryPromotionError::InvalidEvidence);
            }
            let (intent, event) = Self::promotion_events(
                promotion,
                goal,
                request,
                &fingerprint,
                review_sequence,
                &capability,
            )?;
            // Keep a pending request retryable. Persist the policy gate before spending the grant.
            snapshot.recheck()?;
            gate.record_decision(log, request, &policy)
                .map_err(|_| MemoryPromotionError::Audit)?;
            log.append(intent)
                .map_err(|_| MemoryPromotionError::Audit)?;
            if !approvals
                .consume(bound)
                .map_err(|_| MemoryPromotionError::ApprovalStorage)?
            {
                return Err(MemoryPromotionError::ApprovalRequired);
            }
            let consumed = approvals
                .read_all()
                .map_err(|_| MemoryPromotionError::PublicationUncertain)?;
            if !consumed.iter().any(|current| {
                current.request == *bound
                    && current.scope == Some(ApprovalScope::Once)
                    && current.status == ApprovalStatus::Consumed
            }) {
                return Err(MemoryPromotionError::ApprovalRequired);
            }
            log.append(event)
                .map_err(|_| MemoryPromotionError::PublicationUncertain)
        })
    }

    /// Builds the exact one-time approval request for an explicit v2+ memory version.
    pub fn prepare_project_promotion_version(
        &self,
        promotion: &ProjectMemoryVersionPromotion<'_>,
        goal: &GoalContract,
        request: &PolicyRequest,
        log: &EventLog,
        created_at: DateTime<Utc>,
        expires_at: DateTime<Utc>,
    ) -> Result<ApprovalRequest, MemoryPromotionError> {
        let _lock = self.acquire_lock()?;
        let binding = self.version_promotion_binding(promotion, goal, request, log)?;
        ApprovalRequest::at(
            promotion.approval_request_id,
            &goal.project_id,
            &request.loop_run_id,
            &request.task_run_id,
            PROJECT_MEMORY_PROMOTION_TOOL,
            binding.capability,
            "metadata_only",
            PROMOTION_APPROVAL_SUMMARY,
            created_at,
            expires_at,
        )
        .map_err(|_| MemoryPromotionError::ApprovalRequired)
    }

    /// Publishes one independent v2+ version with its own candidate, review,
    /// policy decision, one-time approval consumption and publication event.
    pub fn promote_project_candidate_version(
        &self,
        promotion: &ProjectMemoryVersionPromotion<'_>,
        goal: &GoalContract,
        request: &PolicyRequest,
        log: &mut EventLog,
        approvals: &ApprovalStore,
    ) -> Result<u64, MemoryPromotionError> {
        let _lock = self.acquire_lock()?;
        let writer = log.lock_writer().map_err(|_| MemoryPromotionError::Audit)?;
        let binding = self.version_promotion_binding(promotion, goal, request, log)?;
        log.refresh_memory_writer(&writer)
            .map_err(|_| MemoryPromotionError::Audit)?;
        log.with_writer(writer, |log| {
            log.ensure_memory_capacity(3)
                .map_err(|_| MemoryPromotionError::Audit)?;
            let registry = ToolRegistry::project_memory_promotion()
                .map_err(|_| MemoryPromotionError::PolicyDenied)?;
            let gate = PolicyGate::new();
            let policy = gate.evaluate(&registry, goal, request);
            if policy.decision != PolicyDecision::RequireHumanApproval {
                gate.record_decision(log, request, &policy)
                    .map_err(|_| MemoryPromotionError::Audit)?;
                return Err(MemoryPromotionError::PolicyDenied);
            }

            let records = approvals
                .read_all()
                .map_err(|_| MemoryPromotionError::ApprovalStorage)?;
            let record = records
                .iter()
                .find(|record| record.request.request_id == promotion.approval_request_id)
                .ok_or(MemoryPromotionError::ApprovalRequired)?;
            let bound = &record.request;
            let matches_action = |r: &ApprovalRequest| {
                r.project_id == goal.project_id
                    && r.tool_id == PROJECT_MEMORY_PROMOTION_TOOL
                    && r.capability == binding.capability
                    && r.data_class == "metadata_only"
                    && r.summary == PROMOTION_APPROVAL_SUMMARY
            };
            if record.status != ApprovalStatus::Approved
                || record.scope != Some(ApprovalScope::Once)
                || !matches_action(bound)
                || bound.session_id != request.loop_run_id
                || bound.task_run_id != request.task_run_id
                || records.iter().any(|other| {
                    other.status == ApprovalStatus::Approved
                        && matches!(
                            other.scope,
                            Some(ApprovalScope::Task | ApprovalScope::Session)
                        )
                        && matches_action(&other.request)
                        && other.request.session_id == bound.session_id
                        && (other.scope == Some(ApprovalScope::Session)
                            || other.request.task_run_id == bound.task_run_id)
                })
            {
                return Err(MemoryPromotionError::ApprovalRequired);
            }

            let snapshot = self.memory_snapshot(log, approvals.path())?;
            let parent_version = promotion.object_version - 1;
            let parent_accepted =
                snapshot.reconstruct_version(promotion.memory_id, parent_version, goal)?;
            let parent_activation = find_event(
                &snapshot.events,
                &activation_event_id(promotion.memory_id, parent_version),
            )?;
            activation::validate_parent_evidence(
                &parent_accepted.candidate,
                &parent_accepted.publication,
                parent_activation,
                &snapshot.events,
                None,
            )?;
            require_parent_active(
                &snapshot.events,
                &goal.project_id,
                promotion.memory_id,
                promotion.object_version,
            )?;
            if !log.matches_snapshot(snapshot.events.len())
                || !snapshot.matches_candidate(promotion.candidate_id, &binding.fingerprint)
            {
                return Err(MemoryPromotionError::InvalidEvidence);
            }
            let (intent, event) = Self::version_promotion_events(
                promotion,
                goal,
                request,
                &binding,
                &binding.capability,
            )?;
            snapshot.recheck()?;
            gate.record_decision(log, request, &policy)
                .map_err(|_| MemoryPromotionError::Audit)?;
            log.append(intent)
                .map_err(|_| MemoryPromotionError::Audit)?;
            if !approvals
                .consume(bound)
                .map_err(|_| MemoryPromotionError::ApprovalStorage)?
            {
                return Err(MemoryPromotionError::ApprovalRequired);
            }
            let consumed = approvals
                .read_all()
                .map_err(|_| MemoryPromotionError::PublicationUncertain)?;
            if !consumed.iter().any(|current| {
                current.request == *bound
                    && current.scope == Some(ApprovalScope::Once)
                    && current.status == ApprovalStatus::Consumed
            }) {
                return Err(MemoryPromotionError::ApprovalRequired);
            }
            log.append(event)
                .map_err(|_| MemoryPromotionError::PublicationUncertain)
        })
    }

    fn version_promotion_binding(
        &self,
        promotion: &ProjectMemoryVersionPromotion<'_>,
        goal: &GoalContract,
        request: &PolicyRequest,
        log: &EventLog,
    ) -> Result<VersionPromotionBinding, MemoryPromotionError> {
        if promotion.object_version < 2
            || !valid_memory_id(promotion.memory_id)
            || !valid_memory_id(promotion.promotion_id)
            || !valid_memory_id(promotion.candidate_id)
            || !valid_memory_id(promotion.review_id)
            || !valid_memory_id(promotion.approval_request_id)
            || request.project_id != goal.project_id
            || request.goal_id != goal.goal_id
            || request.human_steering_mode != goal.human_steering_mode
            || request.tool_id != PROJECT_MEMORY_PROMOTION_TOOL
            || [
                goal.project_id.as_str(),
                goal.goal_id.as_str(),
                request.loop_run_id.as_str(),
                request.task_run_id.as_str(),
                request.step_id.as_str(),
                request.correlation_id.as_str(),
                request.policy_event_id.as_str(),
            ]
            .iter()
            .any(|id| id.trim().is_empty())
        {
            return Err(MemoryPromotionError::InvalidScope);
        }
        let events = log.read_all().map_err(|_| MemoryPromotionError::Audit)?;
        let parent_refs = require_parent_active(
            &events,
            &goal.project_id,
            promotion.memory_id,
            promotion.object_version,
        )?;
        let parent_publication = find_event(&events, &parent_refs.0)?;
        let parent_candidate_id = parent_publication
            .payload
            .get("candidate_id")
            .and_then(serde_json::Value::as_str)
            .ok_or(MemoryPromotionError::InvalidEvidence)?;
        let parent_candidate = self
            .read_all_unlocked()?
            .into_iter()
            .find(|candidate| {
                candidate.candidate_id == parent_candidate_id
                    && candidate.project_id == goal.project_id
            })
            .ok_or(MemoryPromotionError::CandidateNotFound)?;
        let parent_activation = find_event(&events, &parent_refs.1)?;
        Self::validate_parent_publication_chain(
            &parent_candidate,
            parent_publication,
            goal,
            &events,
        )?;
        activation::validate_parent_evidence(
            &parent_candidate,
            parent_publication,
            parent_activation,
            &events,
            None,
        )?;
        let candidate = self
            .read_all_unlocked()?
            .into_iter()
            .find(|candidate| {
                candidate.candidate_id == promotion.candidate_id
                    && candidate.project_id == goal.project_id
            })
            .ok_or(MemoryPromotionError::CandidateNotFound)?;
        let publication_id = publication_event_id(promotion.memory_id, promotion.object_version);
        let intent_id = intent_event_id(promotion.memory_id, promotion.object_version);
        if request.policy_event_id == publication_id
            || request.policy_event_id == intent_id
            || events.iter().any(|event| {
                event.event_id == request.policy_event_id
                    || event.event_id == intent_id
                    || event.event_id == publication_id
                    || (event.event_type == "memory_promoted"
                        && event.project_id.as_deref() == Some(goal.project_id.as_str())
                        && (event.payload["candidate_id"] == promotion.candidate_id
                            || event
                                .payload
                                .get("approval_request_id")
                                .and_then(serde_json::Value::as_str)
                                == Some(promotion.approval_request_id)
                            || event
                                .payload
                                .get("review_event_id")
                                .and_then(serde_json::Value::as_str)
                                == Some(promotion.review_id)
                            || (event
                                .payload
                                .get("memory_id")
                                .and_then(serde_json::Value::as_str)
                                == Some(promotion.memory_id)
                                && event
                                    .payload
                                    .get("object_version")
                                    .and_then(serde_json::Value::as_u64)
                                    == Some(promotion.object_version))))
            })
        {
            return Err(MemoryPromotionError::Replay);
        }
        let (fingerprint, review_sequence, capability) = Self::version_review_binding(
            &candidate,
            promotion,
            goal,
            request,
            &events,
            &parent_refs.0,
            &parent_refs.1,
        )?;
        if activation::source_revoked(&candidate, &events)? {
            return Err(MemoryPromotionError::InvalidEvidence);
        }
        let binding = VersionPromotionBinding {
            fingerprint,
            review_sequence,
            capability,
            parent_publication_event_id: parent_refs.0,
            parent_activation_event_id: parent_refs.1,
        };
        let (_, publication_event) = Self::version_promotion_events(
            promotion,
            goal,
            request,
            &binding,
            &binding.capability,
        )?;
        let accepted = AcceptedProjectMemory {
            candidate: candidate.clone(),
            publication: publication_event,
        };
        activation::validate_publication(&accepted, &events)?;
        Ok(binding)
    }

    fn version_review_binding(
        candidate: &MemoryCandidate,
        promotion: &ProjectMemoryVersionPromotion<'_>,
        goal: &GoalContract,
        request: &PolicyRequest,
        events: &[EventEnvelope],
        parent_publication_event_id: &str,
        parent_activation_event_id: &str,
    ) -> Result<(String, u64, String), MemoryPromotionError> {
        let review_sequence =
            candidate.validate_review_snapshot(&goal.project_id, promotion.review_id, events)?;
        let fingerprint = candidate.fingerprint().map_err(MemoryReviewError::from)?;
        let validation_digest = candidate
            .validation_evidence_digest(events)?
            .ok_or(MemoryPromotionError::InvalidEvidence)?;
        let basis = json!({
            "request": request,
            "memory_id": promotion.memory_id,
            "object_version": promotion.object_version,
            "parent_object_version": promotion.object_version - 1,
            "parent_publication_event_id": parent_publication_event_id,
            "parent_activation_event_id": parent_activation_event_id,
            "promotion_id": promotion.promotion_id,
            "approval_request_id": promotion.approval_request_id,
            "candidate_fingerprint": fingerprint,
            "review_id": promotion.review_id,
            "review_sequence": review_sequence,
            "validation_evidence_digest": validation_digest,
        });
        let binding = serde_json::to_vec(&basis).map_err(|_| MemoryPromotionError::InvalidScope)?;
        let capability = format!(
            "project-memory-version-promotion-v1:{:x}",
            Sha256::digest(binding)
        );
        Ok((fingerprint, review_sequence, capability))
    }

    fn version_promotion_events(
        promotion: &ProjectMemoryVersionPromotion<'_>,
        goal: &GoalContract,
        request: &PolicyRequest,
        binding: &VersionPromotionBinding,
        capability: &str,
    ) -> Result<(EventEnvelope, EventEnvelope), MemoryPromotionError> {
        let parent_version = promotion.object_version - 1;
        let mut intent = EventEnvelope::new(
            "memory_promotion",
            intent_event_id(promotion.memory_id, promotion.object_version),
            "memory_promotion_requested",
            promotion.memory_id,
            &request.correlation_id,
            json!({
                "memory_id": promotion.memory_id,
                "object_version": promotion.object_version,
                "parent_object_version": parent_version,
                "parent_publication_event_id": binding.parent_publication_event_id,
                "parent_activation_event_id": binding.parent_activation_event_id,
                "promotion_id": promotion.promotion_id,
                "candidate_id": promotion.candidate_id,
                "candidate_fingerprint": binding.fingerprint,
                "review_event_id": promotion.review_id,
                "review_sequence": binding.review_sequence,
                "approval_request_id": promotion.approval_request_id,
                "capability": capability,
            }),
        )
        .map_err(|_| MemoryPromotionError::Audit)?;
        intent.project_id = Some(goal.project_id.clone());
        intent.goal_id = Some(goal.goal_id.clone());
        intent.task_run_id = Some(request.task_run_id.clone());
        intent.loop_run_id = Some(request.loop_run_id.clone());
        intent.step_id = Some(request.step_id.clone());
        intent.causation_id = Some(request.policy_event_id.clone());

        let mut event = EventEnvelope::new(
            "memory_record",
            publication_event_id(promotion.memory_id, promotion.object_version),
            "memory_promoted",
            promotion.memory_id,
            &request.correlation_id,
            json!({
                "memory_id": promotion.memory_id,
                "object_version": promotion.object_version,
                "parent_object_version": parent_version,
                "parent_publication_event_id": binding.parent_publication_event_id,
                "parent_activation_event_id": binding.parent_activation_event_id,
                "promotion_id": promotion.promotion_id,
                "candidate_id": promotion.candidate_id,
                "candidate_fingerprint": binding.fingerprint,
                "scope": "project",
                "lifecycle_state": "accepted",
                "review_event_id": promotion.review_id,
                "review_sequence": binding.review_sequence,
                "policy_event_id": request.policy_event_id,
                "approval_request_id": promotion.approval_request_id,
            }),
        )
        .map_err(|_| MemoryPromotionError::Audit)?;
        event.project_id = Some(goal.project_id.clone());
        event.causation_id = Some(intent.event_id.clone());
        Ok((intent, event))
    }

    fn promotion_events(
        promotion: &ProjectMemoryPromotion<'_>,
        goal: &GoalContract,
        request: &PolicyRequest,
        fingerprint: &str,
        review_sequence: u64,
        capability: &str,
    ) -> Result<(EventEnvelope, EventEnvelope), MemoryPromotionError> {
        let mut intent = EventEnvelope::new(
            "memory_promotion",
            format!("{}:memory_promotion_requested", promotion.promotion_id),
            "memory_promotion_requested",
            promotion.promotion_id,
            &request.correlation_id,
            json!({
                "candidate_id": promotion.candidate_id,
                "candidate_fingerprint": fingerprint,
                "review_event_id": promotion.review_id,
                "review_sequence": review_sequence,
                "approval_request_id": promotion.approval_request_id,
                "capability": capability,
            }),
        )
        .map_err(|_| MemoryPromotionError::Audit)?;
        intent.project_id = Some(goal.project_id.clone());
        intent.goal_id = Some(goal.goal_id.clone());
        intent.task_run_id = Some(request.task_run_id.clone());
        intent.loop_run_id = Some(request.loop_run_id.clone());
        intent.step_id = Some(request.step_id.clone());
        intent.causation_id = Some(request.policy_event_id.clone());

        let mut event = EventEnvelope::new(
            "memory_record",
            format!("{}:memory_promoted", promotion.promotion_id),
            "memory_promoted",
            promotion.promotion_id,
            &request.correlation_id,
            json!({
                "memory_id": promotion.promotion_id,
                "promotion_id": promotion.promotion_id,
                "candidate_id": promotion.candidate_id,
                "candidate_fingerprint": fingerprint,
                "scope": "project",
                "lifecycle_state": "accepted",
                "review_event_id": promotion.review_id,
                "review_sequence": review_sequence,
                "policy_event_id": request.policy_event_id,
                "approval_request_id": promotion.approval_request_id,
            }),
        )
        .map_err(|_| MemoryPromotionError::Audit)?;
        event.project_id = Some(goal.project_id.clone());
        event.causation_id = Some(intent.event_id.clone());

        Ok((intent, event))
    }

    fn validate_promotion_scope(
        promotion: &ProjectMemoryPromotion<'_>,
        goal: &GoalContract,
        request: &PolicyRequest,
    ) -> Result<(), MemoryPromotionError> {
        if request.project_id != goal.project_id
            || request.goal_id != goal.goal_id
            || request.human_steering_mode != goal.human_steering_mode
            || request.tool_id != PROJECT_MEMORY_PROMOTION_TOOL
            || [
                goal.project_id.as_str(),
                goal.goal_id.as_str(),
                request.loop_run_id.as_str(),
                request.task_run_id.as_str(),
                request.step_id.as_str(),
                request.correlation_id.as_str(),
                request.policy_event_id.as_str(),
                promotion.promotion_id,
                promotion.candidate_id,
                promotion.review_id,
                promotion.approval_request_id,
            ]
            .iter()
            .any(|id| id.trim().is_empty())
        {
            return Err(MemoryPromotionError::InvalidScope);
        }
        Ok(())
    }

    fn promotion_binding(
        &self,
        promotion: &ProjectMemoryPromotion<'_>,
        goal: &GoalContract,
        request: &PolicyRequest,
        log: &EventLog,
    ) -> Result<(String, u64, String), MemoryPromotionError> {
        Self::validate_promotion_scope(promotion, goal, request)?;
        let candidate = self
            .read_all_unlocked()?
            .into_iter()
            .find(|candidate| {
                candidate.candidate_id == promotion.candidate_id
                    && candidate.project_id == goal.project_id
            })
            .ok_or(MemoryPromotionError::CandidateNotFound)?;
        let promoted_id = format!("{}:memory_promoted", promotion.promotion_id);
        let intent_id = format!("{}:memory_promotion_requested", promotion.promotion_id);
        let events = log.read_all().map_err(|_| MemoryPromotionError::Audit)?;
        if request.policy_event_id == promoted_id
            || request.policy_event_id == intent_id
            || events.iter().any(|event| {
                event.event_id == request.policy_event_id
                    || event.event_id == intent_id
                    || event.event_id == promoted_id
                    || (event.event_type == "memory_promoted"
                        && event.project_id.as_deref() == Some(goal.project_id.as_str())
                        && event.payload["candidate_id"] == promotion.candidate_id)
            })
        {
            return Err(MemoryPromotionError::Replay);
        }
        let binding = Self::review_binding(&candidate, promotion, goal, request, &events)?;
        if activation::source_revoked(&candidate, &events)? {
            return Err(MemoryPromotionError::InvalidEvidence);
        }
        if events.iter().any(|e| {
            e.event_id == promotion.review_id
                && e.payload.get("validation_evidence_digest").is_some()
        }) {
            if !valid_memory_id(promotion.promotion_id) {
                return Err(MemoryPromotionError::InvalidScope);
            }
            let (_, publication) = Self::promotion_events(
                promotion, goal, request, &binding.0, binding.1, &binding.2,
            )?;
            let accepted = AcceptedProjectMemory {
                candidate,
                publication,
            };
            activation::validate_publication(&accepted, &events)?;
        }
        Ok(binding)
    }

    fn review_binding(
        candidate: &MemoryCandidate,
        promotion: &ProjectMemoryPromotion<'_>,
        goal: &GoalContract,
        request: &PolicyRequest,
        events: &[EventEnvelope],
    ) -> Result<(String, u64, String), MemoryPromotionError> {
        let review_sequence =
            candidate.validate_review_snapshot(&goal.project_id, promotion.review_id, events)?;
        let fingerprint = candidate.fingerprint().map_err(MemoryReviewError::from)?;
        let mut basis = json!({
            "request": request,
            "promotion_id": promotion.promotion_id,
            "approval_request_id": promotion.approval_request_id,
            "candidate_fingerprint": fingerprint,
            "review_id": promotion.review_id,
            "review_sequence": review_sequence,
        });
        let version = if let Some(digest) = candidate.validation_evidence_digest(events)? {
            basis["validation_evidence_digest"] = digest.into();
            basis["object_version"] = 1.into();
            2
        } else {
            1
        };
        let binding = serde_json::to_vec(&basis).map_err(|_| MemoryPromotionError::InvalidScope)?;
        let capability = format!(
            "project-memory-promotion-v{version}:{:x}",
            Sha256::digest(binding)
        );
        Ok((fingerprint, review_sequence, capability))
    }

    fn read_all_unlocked(&self) -> Result<Vec<MemoryCandidate>, MemoryStoreError> {
        if !self.path.exists() {
            return Ok(Vec::new());
        }
        let reader = BufReader::new(File::open(&self.path).map_err(io_error)?);
        let mut records = Vec::new();
        for (index, line) in reader.lines().enumerate() {
            let line_number = index + 1;
            let line = line.map_err(io_error)?;
            if line.trim().is_empty() {
                continue;
            }
            let candidate = from_str::<MemoryCandidate>(&line)
                .map_err(|_| MemoryStoreError::InvalidJson { line: line_number })?;
            validate_candidate(&candidate, line_number)?;
            if records
                .iter()
                .any(|stored: &MemoryCandidate| stored.candidate_id == candidate.candidate_id)
            {
                return Err(MemoryStoreError::DuplicateCandidate { line: line_number });
            }
            records.push(candidate);
        }
        Ok(records)
    }

    fn read_catalog_unlocked(&self) -> Result<MemoryCatalog, MemoryStoreError> {
        if !self.path.exists() {
            return Ok(MemoryCatalog::default());
        }
        let reader = BufReader::new(File::open(&self.path).map_err(io_error)?);
        let mut catalog = MemoryCatalog::default();
        for (index, line) in reader.lines().enumerate() {
            let line_number = index + 1;
            let line = line.map_err(io_error)?;
            if line.trim().is_empty() {
                continue;
            }
            let candidate = from_str::<MemoryCandidate>(&line)
                .map_err(|_| MemoryStoreError::InvalidJson { line: line_number })?;
            validate_candidate(&candidate, line_number)?;
            catalog
                .insert(candidate)
                .map_err(|error| map_memory_error(line_number, error))?;
        }
        Ok(catalog)
    }

    fn acquire_lock(&self) -> Result<File, MemoryStoreError> {
        let mut lock_path = self.path.as_os_str().to_os_string();
        lock_path.push(".lock");
        let lock_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(PathBuf::from(lock_path))
            .map_err(io_error)?;
        lock_file.lock().map_err(io_error)?;
        Ok(lock_file)
    }
}

fn validate_candidate(candidate: &MemoryCandidate, line: usize) -> Result<(), MemoryStoreError> {
    candidate
        .validate()
        .map_err(|error| map_memory_error(line, error))
}

fn map_memory_error(line: usize, error: MemoryError) -> MemoryStoreError {
    match error {
        MemoryError::InvalidField { field, reason } => MemoryStoreError::InvalidCandidate {
            line,
            field,
            reason,
        },
        MemoryError::DuplicateCandidate(_) => MemoryStoreError::DuplicateCandidate { line },
    }
}

fn io_error(error: std::io::Error) -> MemoryStoreError {
    MemoryStoreError::Io {
        message: error.to_string(),
    }
}
