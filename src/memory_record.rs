//! Versioned, project-scoped accepted-memory metadata contracts.
//!
//! These types validate shape and local invariants only. They do not resolve
//! source events or artifacts, grant visibility, establish lifecycle state, or
//! authorize memory use. Lifecycle values are snapshots, not event projections.

use crate::memory::{MemoryPromotionDecision, MemoryScope};
use crate::redaction::Redactor;
use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MemoryRecordType {
    Episodic,
    Semantic,
    Procedural,
    Relation,
    CodeFact,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MemoryRecordScope {
    Project,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MemoryRecordConfidence {
    Low,
    Medium,
    High,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MemoryLifecycle {
    Accepted,
    Active,
    Stale,
    Superseded,
    Expired,
    Revoked,
    Archived,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MemoryVisibility {
    ProjectOnly,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", deny_unknown_fields, rename_all = "snake_case")]
pub enum MemoryContentRef {
    RedactedSummary { value: String },
    Artifact { artifact_ref: String },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MemorySourceKind {
    ToolFailure,
    VerificationResult,
    UserConfirmation,
    RepositoryEvidence,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MemoryEvidenceRelation {
    Origin,
    Support,
    Counterevidence,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MemorySourceArtifactRef {
    pub artifact_ref: String,
    pub relation: MemoryEvidenceRelation,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository_binding: Option<RepositoryEvidence>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RepositoryEvidence {
    pub repository_ref: String,
    pub commit: String,
    pub path: String,
    pub content_digest: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MemorySourceEventRef {
    pub event_id: String,
    pub relation: MemoryEvidenceRelation,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MemoryRecordProvenance {
    pub producer: String,
    pub source_kind: MemorySourceKind,
    pub observed_at: String,
    pub validation_event_id: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum EnvironmentFingerprintKind {
    ToolVersion,
    Configuration,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MemoryEnvironmentFingerprint {
    pub kind: EnvironmentFingerprintKind,
    pub subject_ref: String,
    pub fingerprint: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MemoryApplicability {
    pub project_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision_ref: Option<String>,
    pub environment_independent: bool,
    pub environment_fingerprints: Vec<MemoryEnvironmentFingerprint>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MemoryRecord {
    pub memory_id: String,
    pub schema_version: u32,
    pub object_version: u64,
    pub memory_type: MemoryRecordType,
    pub scope: MemoryRecordScope,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub portfolio_id: Option<String>,
    pub project_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_project_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_project_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub goal_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_run_id: Option<String>,
    pub title: String,
    pub content_ref: MemoryContentRef,
    pub content_digest: String,
    pub source_event_refs: Vec<MemorySourceEventRef>,
    pub source_artifact_refs: Vec<MemorySourceArtifactRef>,
    pub provenance: MemoryRecordProvenance,
    pub confidence: MemoryRecordConfidence,
    pub applicability: MemoryApplicability,
    pub visibility: MemoryVisibility,
    /// Snapshot only; validation does not establish that this state is current.
    pub lifecycle_state: MemoryLifecycle,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supersedes_memory_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    pub validated_at: String,
    pub fresh_until: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct MemoryPromotion {
    pub schema_version: u32,
    pub promotion_id: String,
    pub candidate_id: String,
    /// Shape only; this does not prove the candidate's actual scope.
    pub from_scope: MemoryScope,
    pub to_scope: MemoryRecordScope,
    pub decision: MemoryPromotionDecision,
    pub decision_basis: String,
    pub validation_refs: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approver_ref: Option<String>,
    pub policy_decision_ref: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rollback_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_memory_id: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum MemoryRecordError {
    #[error("unsupported memory schema version")]
    UnsupportedSchemaVersion,
    #[error("invalid memory field: {0}")]
    InvalidField(&'static str),
    #[error("invalid memory scope for Phase 1")]
    UnsupportedScope,
}

impl MemoryRecord {
    pub fn validate(&self) -> Result<(), MemoryRecordError> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(MemoryRecordError::UnsupportedSchemaVersion);
        }
        if self.scope != MemoryRecordScope::Project {
            return Err(MemoryRecordError::UnsupportedScope);
        }
        for (field, value) in [
            ("memory_id", self.memory_id.as_str()),
            ("project_id", self.project_id.as_str()),
            ("title", self.title.as_str()),
            ("provenance.producer", self.provenance.producer.as_str()),
            (
                "applicability.project_id",
                self.applicability.project_id.as_str(),
            ),
        ] {
            validate_text(field, value)?;
        }
        if self.object_version == 0 {
            return Err(MemoryRecordError::InvalidField("object_version"));
        }
        if self.applicability.project_id != self.project_id {
            return Err(MemoryRecordError::InvalidField("applicability.project_id"));
        }
        if self
            .source_project_id
            .as_deref()
            .is_some_and(|project_id| project_id != self.project_id)
            || self
                .target_project_id
                .as_deref()
                .is_some_and(|project_id| project_id != self.project_id)
        {
            return Err(MemoryRecordError::InvalidField("project_reference"));
        }
        if self.visibility != MemoryVisibility::ProjectOnly {
            return Err(MemoryRecordError::InvalidField("visibility"));
        }
        if self.applicability.repository_ref.is_some() != self.applicability.revision_ref.is_some()
        {
            return Err(MemoryRecordError::InvalidField(
                "applicability.repository_binding",
            ));
        }
        if self.applicability.environment_independent
            != self.applicability.environment_fingerprints.is_empty()
        {
            return Err(MemoryRecordError::InvalidField(
                "applicability.environment_independent",
            ));
        }
        for (field, value) in [
            ("portfolio_id", self.portfolio_id.as_deref()),
            ("source_project_id", self.source_project_id.as_deref()),
            ("target_project_id", self.target_project_id.as_deref()),
            ("goal_id", self.goal_id.as_deref()),
            ("task_id", self.task_id.as_deref()),
            ("task_run_id", self.task_run_id.as_deref()),
            ("supersedes_memory_id", self.supersedes_memory_id.as_deref()),
            (
                "applicability.repository_ref",
                self.applicability.repository_ref.as_deref(),
            ),
            (
                "applicability.revision_ref",
                self.applicability.revision_ref.as_deref(),
            ),
        ] {
            if let Some(value) = value {
                validate_text(field, value)?;
            }
        }
        let mut event_ids = Vec::new();
        for event_ref in &self.source_event_refs {
            validate_text("source_event_refs.event_id", &event_ref.event_id)?;
            if event_ids.contains(&event_ref.event_id.as_str()) {
                return Err(MemoryRecordError::InvalidField("source_event_refs"));
            }
            event_ids.push(event_ref.event_id.as_str());
        }
        if event_ids.is_empty() {
            return Err(MemoryRecordError::InvalidField("source_event_refs"));
        }
        if !self.source_event_refs.iter().any(|event_ref| {
            event_ref.event_id == self.provenance.validation_event_id
                && event_ref.relation == MemoryEvidenceRelation::Support
        }) {
            return Err(MemoryRecordError::InvalidField("validation_event_id"));
        }
        validate_text(
            "provenance.validation_event_id",
            &self.provenance.validation_event_id,
        )?;
        for (index, item) in self.source_artifact_refs.iter().enumerate() {
            if self.source_artifact_refs[..index]
                .iter()
                .any(|previous| previous.artifact_ref == item.artifact_ref)
            {
                return Err(MemoryRecordError::InvalidField("source_artifact_refs"));
            }
        }
        for item in &self.source_artifact_refs {
            validate_text("source_artifact_refs.artifact_ref", &item.artifact_ref)?;
            if let Some(repository) = &item.repository_binding {
                validate_text(
                    "repository_binding.repository_ref",
                    &repository.repository_ref,
                )?;
                validate_commit(&repository.commit)?;
                validate_repository_path(&repository.path)?;
                validate_digest(&repository.content_digest)?;
            }
        }
        if self.provenance.source_kind == MemorySourceKind::RepositoryEvidence
            && !self
                .source_artifact_refs
                .iter()
                .any(|item| item.repository_binding.is_some())
        {
            return Err(MemoryRecordError::InvalidField(
                "source_artifact_refs.repository_binding",
            ));
        }
        for fingerprint in &self.applicability.environment_fingerprints {
            validate_text(
                "environment_fingerprint.subject_ref",
                &fingerprint.subject_ref,
            )?;
            validate_text(
                "environment_fingerprint.fingerprint",
                &fingerprint.fingerprint,
            )?;
        }
        let validated = parse_utc("validated_at", &self.validated_at)?;
        let fresh_until = parse_utc("fresh_until", &self.fresh_until)?;
        if fresh_until <= validated {
            return Err(MemoryRecordError::InvalidField("fresh_until"));
        }
        parse_utc("provenance.observed_at", &self.provenance.observed_at)?;
        let created = parse_utc("created_at", &self.created_at)?;
        let updated = parse_utc("updated_at", &self.updated_at)?;
        if updated < created {
            return Err(MemoryRecordError::InvalidField("updated_at"));
        }
        if let Some(expires_at) = &self.expires_at {
            if parse_utc("expires_at", expires_at)? < fresh_until {
                return Err(MemoryRecordError::InvalidField("expires_at"));
            }
        }
        if let MemoryContentRef::RedactedSummary { value } = &self.content_ref {
            validate_text("content_ref.value", value)?;
            let redacted = Redactor::default()
                .redact_text(value)
                .map_err(|_| MemoryRecordError::InvalidField("content_ref.value"))?;
            if &redacted != value {
                return Err(MemoryRecordError::InvalidField("content_ref.value"));
            }
            if digest(value.as_bytes()) != self.content_digest {
                return Err(MemoryRecordError::InvalidField("content_digest"));
            }
        } else {
            validate_digest(&self.content_digest)?;
            if let MemoryContentRef::Artifact { artifact_ref } = &self.content_ref {
                validate_text("content_ref.artifact_ref", artifact_ref)?;
            }
        }
        Ok(())
    }
}

impl MemoryPromotion {
    pub fn validate(&self) -> Result<(), MemoryRecordError> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(MemoryRecordError::UnsupportedSchemaVersion);
        }
        for (field, value) in [
            ("promotion_id", self.promotion_id.as_str()),
            ("candidate_id", self.candidate_id.as_str()),
            ("policy_decision_ref", self.policy_decision_ref.as_str()),
        ] {
            validate_text(field, value)?;
        }
        if self.to_scope != MemoryRecordScope::Project {
            return Err(MemoryRecordError::UnsupportedScope);
        }
        validate_summary("decision_basis", &self.decision_basis)?;
        parse_utc("created_at", &self.created_at)?;
        for reference in self
            .validation_refs
            .iter()
            .chain(self.approver_ref.iter())
            .chain(self.rollback_ref.iter())
            .chain(self.target_memory_id.iter())
        {
            validate_text("promotion_reference", reference)?;
        }
        if self.decision == MemoryPromotionDecision::Accept
            && (self.validation_refs.is_empty() || self.target_memory_id.is_none())
        {
            return Err(MemoryRecordError::InvalidField(
                "accepted_promotion_evidence",
            ));
        }
        if self.decision != MemoryPromotionDecision::Accept && self.target_memory_id.is_some() {
            return Err(MemoryRecordError::InvalidField("target_memory_id"));
        }
        Ok(())
    }
}

fn validate_summary(field: &'static str, value: &str) -> Result<(), MemoryRecordError> {
    validate_text(field, value)?;
    let redacted = Redactor::default()
        .redact_text(value)
        .map_err(|_| MemoryRecordError::InvalidField(field))?;
    if redacted != value {
        return Err(MemoryRecordError::InvalidField(field));
    }
    Ok(())
}

fn validate_text(field: &'static str, value: &str) -> Result<(), MemoryRecordError> {
    if value.trim().is_empty() || value.trim() != value {
        return Err(MemoryRecordError::InvalidField(field));
    }
    Ok(())
}

fn parse_utc(field: &'static str, value: &str) -> Result<DateTime<FixedOffset>, MemoryRecordError> {
    let timestamp = DateTime::<FixedOffset>::parse_from_rfc3339(value)
        .map_err(|_| MemoryRecordError::InvalidField(field))?;
    if timestamp.offset().local_minus_utc() != 0 {
        return Err(MemoryRecordError::InvalidField(field));
    }
    Ok(timestamp)
}

fn validate_digest(value: &str) -> Result<(), MemoryRecordError> {
    let Some(hex) = value.strip_prefix("sha256:") else {
        return Err(MemoryRecordError::InvalidField("content_digest"));
    };
    if hex.len() != 64 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(MemoryRecordError::InvalidField("content_digest"));
    }
    Ok(())
}

fn validate_commit(value: &str) -> Result<(), MemoryRecordError> {
    if !matches!(value.len(), 40 | 64) || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(MemoryRecordError::InvalidField("repository_binding.commit"));
    }
    Ok(())
}

fn validate_repository_path(value: &str) -> Result<(), MemoryRecordError> {
    validate_text("repository_binding.path", value)?;
    if value.starts_with('/')
        || value.contains('\\')
        || (value.as_bytes().get(1) == Some(&b':') && value.as_bytes()[0].is_ascii_alphabetic())
        || value
            .split('/')
            .any(|component| component.is_empty() || matches!(component, "." | ".."))
    {
        return Err(MemoryRecordError::InvalidField("repository_binding.path"));
    }
    Ok(())
}

fn digest(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}
