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

/// IDs supplied by the trusted host for one explicit promotion.
pub struct ProjectMemoryPromotion<'a> {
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

    /// Publishes a metadata-only accepted record in the trusted project log.
    /// The store lock serializes promotions through this store. The host must
    /// serialize other EventLog writers and use one canonical store per project.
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
