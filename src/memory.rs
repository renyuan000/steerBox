use crate::domain::EventEnvelope;
use crate::event_log::EventLog;
use crate::redaction::Redactor;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

const MEMORY_SCHEMA_VERSION: u32 = 1;
const REVIEW_PRODUCER: &str = "steerbox-host-memory-review";

#[derive(Debug, Error, PartialEq, Eq)]
pub enum MemoryReviewError {
    #[error("invalid review candidate: {0}")]
    Candidate(#[from] MemoryError),
    #[error("candidate is not eligible for this project review")]
    Ineligible,
    #[error("review event ID is blank, missing, or ambiguous")]
    InvalidReviewId,
    #[error("review does not attest to this candidate and its sources")]
    InvalidEvidence,
    #[error("project review log read failed")]
    Read,
    #[error("project review log append failed")]
    Append,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MemoryScope {
    Project,
    Goal,
    Task,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MemoryConfidence {
    Low,
    Medium,
    High,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MemoryCandidateState {
    New,
    Reviewing,
    Rejected,
    Accepted,
    Superseded,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MemoryPromotionDecision {
    Accept,
    Reject,
    Defer,
    Supersede,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MemoryProvenance {
    pub producer: String,
    pub source_kind: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MemoryCandidate {
    pub schema_version: u32,
    pub candidate_id: String,
    pub scope: MemoryScope,
    pub project_id: String,
    pub goal_id: Option<String>,
    pub task_id: Option<String>,
    pub claim_summary: String,
    pub provenance: MemoryProvenance,
    pub source_event_refs: Vec<String>,
    pub confidence: MemoryConfidence,
    pub lifecycle_state: MemoryCandidateState,
}

impl MemoryCandidate {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        candidate_id: impl Into<String>,
        scope: MemoryScope,
        project_id: impl Into<String>,
        goal_id: Option<&str>,
        task_id: Option<&str>,
        claim_summary: impl Into<String>,
        provenance: MemoryProvenance,
        source_event_refs: Vec<String>,
        confidence: MemoryConfidence,
        lifecycle_state: MemoryCandidateState,
    ) -> Result<Self, MemoryError> {
        let raw_summary = claim_summary.into();
        let claim_summary = Redactor::default().redact_text(&raw_summary).map_err(|_| {
            MemoryError::InvalidField {
                field: "claim_summary".into(),
                reason: "exceeds local redaction limit".into(),
            }
        })?;
        let candidate = Self {
            schema_version: MEMORY_SCHEMA_VERSION,
            candidate_id: candidate_id.into(),
            scope,
            project_id: project_id.into(),
            goal_id: goal_id.map(str::to_owned),
            task_id: task_id.map(str::to_owned),
            claim_summary,
            provenance,
            source_event_refs,
            confidence,
            lifecycle_state,
        };
        candidate.validate()?;
        Ok(candidate)
    }

    pub fn validate(&self) -> Result<(), MemoryError> {
        if self.schema_version != MEMORY_SCHEMA_VERSION {
            return Err(MemoryError::InvalidField {
                field: "schema_version".into(),
                reason: "unsupported schema version".into(),
            });
        }
        validate_non_blank("candidate_id", &self.candidate_id)?;
        validate_non_blank("project_id", &self.project_id)?;
        validate_non_blank("claim_summary", &self.claim_summary)?;
        let redacted_summary = Redactor::default()
            .redact_text(&self.claim_summary)
            .map_err(|_| MemoryError::InvalidField {
                field: "claim_summary".into(),
                reason: "exceeds local redaction limit".into(),
            })?;
        if redacted_summary != self.claim_summary {
            return Err(MemoryError::InvalidField {
                field: "claim_summary".into(),
                reason: "must be locally redacted".into(),
            });
        }
        validate_non_blank("provenance.producer", &self.provenance.producer)?;
        validate_non_blank("provenance.source_kind", &self.provenance.source_kind)?;

        if self.source_event_refs.is_empty()
            || self
                .source_event_refs
                .iter()
                .any(|reference| reference.trim().is_empty())
            || has_duplicate_strings(&self.source_event_refs)
        {
            return Err(MemoryError::InvalidField {
                field: "source_event_refs".into(),
                reason: "must contain at least one non-empty reference".into(),
            });
        }

        match self.scope {
            MemoryScope::Project => {
                if self.goal_id.is_some() {
                    return Err(MemoryError::InvalidField {
                        field: "goal_id".into(),
                        reason: "must be absent for project scope".into(),
                    });
                }
                if self.task_id.is_some() {
                    return Err(MemoryError::InvalidField {
                        field: "task_id".into(),
                        reason: "must be absent for project scope".into(),
                    });
                }
            }
            MemoryScope::Goal => {
                let goal_id = self
                    .goal_id
                    .as_deref()
                    .ok_or_else(|| MemoryError::InvalidField {
                        field: "goal_id".into(),
                        reason: "required for goal scope".into(),
                    })?;
                validate_non_blank("goal_id", goal_id)?;
                if self.task_id.is_some() {
                    return Err(MemoryError::InvalidField {
                        field: "task_id".into(),
                        reason: "must be absent for goal scope".into(),
                    });
                }
            }
            MemoryScope::Task => {
                if let Some(goal_id) = self.goal_id.as_deref() {
                    validate_non_blank("goal_id", goal_id)?;
                }
                let task_id = self
                    .task_id
                    .as_deref()
                    .ok_or_else(|| MemoryError::InvalidField {
                        field: "task_id".into(),
                        reason: "required for task scope".into(),
                    })?;
                validate_non_blank("task_id", task_id)?;
            }
        }
        Ok(())
    }

    /// Callers must supply an already authorized event set for this explicit identity check.
    /// Checks envelope identities only, without inspecting payloads or establishing payload
    /// authenticity or source trust. Does not read logs, mutate catalogs, promote candidates,
    /// or grant authorization. `MemoryCatalog::insert` does not invoke this check.
    pub fn validate_source_events(&self, events: &[EventEnvelope]) -> Result<(), MemoryError> {
        self.validate()?;
        let invalid_source = |reason: &'static str| MemoryError::InvalidField {
            field: "source_event_refs".into(),
            reason: reason.into(),
        };
        for reference in &self.source_event_refs {
            let mut matching = events.iter().filter(|event| event.event_id == *reference);
            let event = matching
                .next()
                .ok_or_else(|| invalid_source("referenced event is missing"))?;
            if matching.next().is_some() {
                return Err(invalid_source("referenced event is ambiguous"));
            }
            if event.project_id.as_deref() != Some(self.project_id.as_str()) {
                return Err(invalid_source("referenced event project does not match"));
            }
            if self.scope != MemoryScope::Project
                && self.goal_id.is_some()
                && event.goal_id.as_deref() != self.goal_id.as_deref()
            {
                return Err(invalid_source("referenced event goal does not match"));
            }
            if self.scope == MemoryScope::Task
                && event.task_id.as_deref() != self.task_id.as_deref()
            {
                return Err(invalid_source("referenced event task does not match"));
            }
        }
        Ok(())
    }

    /// SHA-256 of the complete compact JSON struct, including schema, lifecycle,
    /// optional fields and source order. Keep the v1 field order stable.
    pub fn fingerprint(&self) -> Result<String, MemoryError> {
        let encoded = serde_json::to_vec(self).map_err(|_| MemoryError::InvalidField {
            field: "candidate".into(),
            reason: "cannot encode fingerprint".into(),
        })?;
        Ok(format!("sha256:{:x}", Sha256::digest(encoded)))
    }

    /// Trusted host only, after independently reviewing this exact candidate.
    /// The caller owns the authorized project log and serializes its writers.
    /// This records evidence without changing lifecycle or granting approval.
    pub fn record_passing_review(
        &self,
        project_id: &str,
        review_id: &str,
        log: &mut EventLog,
    ) -> Result<u64, MemoryReviewError> {
        let events = log.read_all().map_err(|_| MemoryReviewError::Read)?;
        if events.iter().any(|event| event.event_id == review_id) {
            return Err(MemoryReviewError::InvalidReviewId);
        }
        let event = self.review_event(project_id, review_id, &events)?;
        log.append(event).map_err(|_| MemoryReviewError::Append)
    }

    /// Resolve one review in the trusted project log. Producer identity is a
    /// host convention, not authentication of an untrusted log.
    pub fn validate_passing_review(
        &self,
        project_id: &str,
        review_id: &str,
        log: &EventLog,
    ) -> Result<u64, MemoryReviewError> {
        let events = log.read_all().map_err(|_| MemoryReviewError::Read)?;
        self.validate_review_snapshot(project_id, review_id, &events)
    }

    pub(crate) fn validate_review_snapshot(
        &self,
        project_id: &str,
        review_id: &str,
        events: &[EventEnvelope],
    ) -> Result<u64, MemoryReviewError> {
        let mut matches = events
            .iter()
            .enumerate()
            .filter(|(_, e)| e.event_id == review_id);
        let (index, event) = matches.next().ok_or(MemoryReviewError::InvalidReviewId)?;
        if matches.next().is_some() {
            return Err(MemoryReviewError::InvalidReviewId);
        }
        let expected = self.review_event(project_id, review_id, events)?;
        if event.schema_version != expected.schema_version
            || event.producer != expected.producer
            || event.event_type != expected.event_type
            || event.aggregate_type != expected.aggregate_type
            || event.aggregate_id != expected.aggregate_id
            || event.project_id != expected.project_id
            || event.correlation_id != expected.correlation_id
            || event.portfolio_id.is_some()
            || event.goal_id.is_some()
            || event.task_id.is_some()
            || event.task_run_id.is_some()
            || event.attempt_id.is_some()
            || event.loop_run_id.is_some()
            || event.step_id.is_some()
            || event.causation_id.is_some()
            || event.payload != expected.payload
            || events[index..]
                .iter()
                .any(|e| self.source_event_refs.contains(&e.event_id))
        {
            return Err(MemoryReviewError::InvalidEvidence);
        }
        event.sequence_no.ok_or(MemoryReviewError::InvalidEvidence)
    }

    fn review_event(
        &self,
        project_id: &str,
        review_id: &str,
        events: &[EventEnvelope],
    ) -> Result<EventEnvelope, MemoryReviewError> {
        if review_id.trim().is_empty() {
            return Err(MemoryReviewError::InvalidReviewId);
        }
        if self.scope != MemoryScope::Project
            || self.project_id != project_id
            || !matches!(
                self.lifecycle_state,
                MemoryCandidateState::New | MemoryCandidateState::Reviewing
            )
        {
            return Err(MemoryReviewError::Ineligible);
        }
        self.validate_source_events(events)?;
        let mut event = EventEnvelope::new(
            "memory_candidate",
            review_id,
            "memory_candidate_reviewed",
            &self.candidate_id,
            review_id,
            serde_json::json!({
                "candidate_id": self.candidate_id,
                "candidate_fingerprint": self.fingerprint()?,
                "scope": self.scope,
                "status": "passed",
            }),
        )
        .map_err(|_| MemoryReviewError::InvalidEvidence)?;
        event.project_id = Some(project_id.to_owned());
        event.producer = REVIEW_PRODUCER.into();
        if let Some(digest) = self.validation_evidence_digest(events)? {
            event.payload["validation_evidence_digest"] = digest.into();
        }
        Ok(event)
    }

    // Preserve the original review and approval wire format for unversioned history.
    // A validation-aware review binds the exact sources, not just their identifiers.
    pub(crate) fn validation_evidence_digest(
        &self,
        events: &[EventEnvelope],
    ) -> Result<Option<String>, MemoryReviewError> {
        let sources: Vec<_> = events
            .iter()
            .filter(|e| self.source_event_refs.contains(&e.event_id))
            .collect();
        if !sources
            .iter()
            .any(|e| e.payload.get("memory_validation").is_some())
        {
            return Ok(None);
        }
        let bytes = serde_json::to_vec(&sources).map_err(|_| MemoryReviewError::InvalidEvidence)?;
        Ok(Some(format!("sha256:{:x}", Sha256::digest(bytes))))
    }

    fn visible_to(&self, query: &MemoryQuery) -> bool {
        if self.project_id != query.project_id
            || matches!(
                self.lifecycle_state,
                MemoryCandidateState::Rejected | MemoryCandidateState::Superseded
            )
        {
            return false;
        }

        match self.scope {
            MemoryScope::Project => true,
            MemoryScope::Goal => self.goal_id.as_deref() == query.goal_id.as_deref(),
            MemoryScope::Task => {
                self.goal_id.as_deref() == query.goal_id.as_deref()
                    && self.task_id.as_deref() == query.task_id.as_deref()
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryQuery {
    pub project_id: String,
    pub goal_id: Option<String>,
    pub task_id: Option<String>,
}

impl MemoryQuery {
    pub fn new(
        project_id: impl Into<String>,
        goal_id: Option<&str>,
        task_id: Option<&str>,
    ) -> Result<Self, MemoryError> {
        let query = Self {
            project_id: project_id.into(),
            goal_id: goal_id.map(str::to_owned),
            task_id: task_id.map(str::to_owned),
        };
        validate_non_blank("project_id", &query.project_id)?;
        if let Some(goal_id) = query.goal_id.as_deref() {
            validate_non_blank("goal_id", goal_id)?;
        }
        if let Some(task_id) = query.task_id.as_deref() {
            validate_non_blank("task_id", task_id)?;
        }
        Ok(query)
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MemoryCatalog {
    candidates: Vec<MemoryCandidate>,
}

impl MemoryCatalog {
    pub fn insert(&mut self, candidate: MemoryCandidate) -> Result<(), MemoryError> {
        candidate.validate()?;
        if self
            .candidates
            .iter()
            .any(|existing| existing.candidate_id == candidate.candidate_id)
        {
            return Err(MemoryError::DuplicateCandidate(candidate.candidate_id));
        }
        self.candidates.push(candidate);
        Ok(())
    }

    /// Returns scoped candidate metadata, not trusted or active memory.
    /// Results must not be automatically injected into runtime context.
    /// This does not authorize access or promote candidates; callers must enforce PolicyGate.
    pub fn retrieve(&self, query: &MemoryQuery) -> Vec<MemoryCandidate> {
        let mut visible = self
            .candidates
            .iter()
            .filter(|candidate| candidate.visible_to(query))
            .cloned()
            .collect::<Vec<_>>();
        visible.sort_by(|left, right| left.candidate_id.cmp(&right.candidate_id));
        visible
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum MemoryError {
    #[error("invalid memory field {field}: {reason}")]
    InvalidField { field: String, reason: String },
    #[error("duplicate memory candidate: {0}")]
    DuplicateCandidate(String),
}

fn validate_non_blank(field: &str, value: &str) -> Result<(), MemoryError> {
    if value.trim().is_empty() {
        return Err(MemoryError::InvalidField {
            field: field.into(),
            reason: "must not be blank".into(),
        });
    }
    Ok(())
}

fn has_duplicate_strings(values: &[String]) -> bool {
    values
        .iter()
        .enumerate()
        .any(|(index, value)| values[index + 1..].contains(value))
}
