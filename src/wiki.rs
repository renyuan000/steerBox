//! Project snapshots and trusted-host queries. Validating citations neither authenticates the
//! supplied evidence nor authorizes publication, retrieval or model use.
use crate::memory_record::{MemoryRecordConfidence, MemoryRecordScope};
use crate::redaction::Redactor;
use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};

mod candidate;
mod evidence;
mod query;
pub use candidate::{record_source_wiki_candidate, WikiPageCandidate};
pub use evidence::*;
pub use query::*;

const MAX_ITEMS: usize = 256;

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum WikiError {
    #[error("invalid project wiki metadata or evidence")]
    Invalid,
    #[error("wiki audit write uncertain; reconcile the event log before retrying")]
    AuditWriteUncertain,
}

use WikiError::Invalid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WikiLifecycle {
    Draft,
    Published,
    Stale,
    Superseded,
    Revoked,
    Archived,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WikiVerification {
    Pending,
    Passed,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WikiDecision {
    Pending,
    Published,
    Rejected,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WikiPage {
    pub schema_version: u32,
    pub object_version: u64,
    pub wiki_page_id: String,
    pub project_id: String,
    pub scope: MemoryRecordScope,
    pub topic_key: String,
    pub title: String,
    pub current_revision_id: String,
    pub lifecycle_state: WikiLifecycle,
    pub source_count: u32,
    /// Integer percent. The initial contract requires a citation for every claim.
    pub citation_coverage: u8,
    pub confidence: MemoryRecordConfidence,
    pub goal_id: Option<String>,
    pub task_id: Option<String>,
    pub updated_at: String,
    pub expires_at: Option<String>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WikiRevision {
    pub schema_version: u32,
    pub object_version: u64,
    pub revision_id: String,
    pub wiki_page_id: String,
    pub project_id: String,
    pub parent_revision_id: Option<String>,
    pub content_ref: String,
    pub structured_claims: Vec<WikiClaim>,
    pub evidence_pack_ids: Vec<String>,
    #[serde(deserialize_with = "decode_bindings")]
    pub evidence_digests: BTreeMap<String, String>,
    pub source_refs: Vec<String>,
    /// Rejected claim IDs only, never their unreviewed text.
    pub rejected_claims: Vec<String>,
    pub conflict_refs: Vec<String>,
    pub generated_by: String,
    pub generator_prompt_version: String,
    pub verification_status: WikiVerification,
    pub publish_decision: WikiDecision,
    pub created_at: String,
}

fn decode_bindings<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<BTreeMap<String, String>, D::Error> {
    let raw = crate::recovery_input::UniqueJson::deserialize(input)?;
    serde_json::from_value(raw.0).map_err(serde::de::Error::custom)
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WikiClaim {
    pub claim_id: String,
    pub summary: String,
    pub source_refs: Vec<String>,
}

// A deserialized snapshot may still contain unvalidated text.
macro_rules! opaque_debug {
    ($($ty:ty),+) => {$(
        impl std::fmt::Debug for $ty {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(concat!(stringify!($ty), " { .. }"))
            }
        }
    )+};
}

opaque_debug!(
    WikiPage,
    WikiRevision,
    WikiClaim,
    EvidencePack,
    EvidenceSource
);

pub(crate) fn valid_topic_key(value: &str) -> bool {
    id(value).is_ok()
}

fn id(value: &str) -> Result<(), WikiError> {
    if value.is_empty()
        || value.len() > 192
        || !value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-' | b':'))
    {
        return Err(Invalid);
    }
    summary(value)
}

fn time(value: &str) -> Result<DateTime<FixedOffset>, WikiError> {
    let parsed = DateTime::parse_from_rfc3339(value).map_err(|_| Invalid)?;
    if parsed.offset().local_minus_utc() != 0 {
        return Err(Invalid);
    }
    Ok(parsed)
}

fn digest(value: &str) -> Result<(), WikiError> {
    let hex = value.strip_prefix("sha256:").ok_or(Invalid)?;
    if hex.len() != 64
        || !hex
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    {
        return Err(Invalid);
    }
    Ok(())
}

fn summary(value: &str) -> Result<(), WikiError> {
    if value.is_empty()
        || value.trim() != value
        || value.chars().any(char::is_control)
        || Redactor::with_max_input_bytes(4096)
            .redact_text(value)
            .map_err(|_| Invalid)?
            != value
    {
        return Err(Invalid);
    }
    Ok(())
}

fn ids(values: &[String]) -> Result<HashSet<&str>, WikiError> {
    for value in values {
        id(value)?;
    }
    unique(values)
}

// Citation syntax is checked once in EvidencePack; references must match exactly.
fn unique(values: &[String]) -> Result<HashSet<&str>, WikiError> {
    if values.len() > MAX_ITEMS {
        return Err(Invalid);
    }
    let mut seen = HashSet::new();
    for value in values {
        if !seen.insert(value.as_str()) {
            return Err(Invalid);
        }
    }
    Ok(seen)
}

impl WikiPage {
    /// Check the current revision against exactly its cited evidence packs.
    /// Historical snapshots can be checked after expiry; this is not a live read.
    pub fn validate(
        &self,
        revision: &WikiRevision,
        packs: &[EvidencePack],
    ) -> Result<(), WikiError> {
        for value in [
            &self.wiki_page_id,
            &self.project_id,
            &self.current_revision_id,
            &self.topic_key,
        ] {
            id(value)?;
        }
        summary(&self.title)?;
        for value in [&self.goal_id, &self.task_id].into_iter().flatten() {
            id(value)?;
        }
        let updated = time(&self.updated_at)?;
        let created = time(&revision.created_at)?;
        let historical = !matches!(
            self.lifecycle_state,
            WikiLifecycle::Draft | WikiLifecycle::Published
        );
        let published = revision.publish_decision == WikiDecision::Published;
        if self.schema_version != 1
            || self.object_version == 0
            || self.task_id.is_some() && self.goal_id.is_none()
            || self.current_revision_id != revision.revision_id
            || self.wiki_page_id != revision.wiki_page_id
            || self.project_id != revision.project_id
            || self.object_version != revision.object_version
            || self.source_count as usize != revision.source_refs.len()
            || self.citation_coverage != 100
            || updated < created
            || self
                .expires_at
                .as_deref()
                .map(time)
                .transpose()?
                .is_some_and(|t| t <= created || (!historical && t <= updated))
            || (self.lifecycle_state == WikiLifecycle::Draft && published)
            || (self.lifecycle_state != WikiLifecycle::Draft && !published)
        {
            return Err(Invalid);
        }
        revision.validate(packs)
    }
}

impl WikiRevision {
    pub fn validate(&self, packs: &[EvidencePack]) -> Result<(), WikiError> {
        for value in [
            &self.revision_id,
            &self.wiki_page_id,
            &self.project_id,
            &self.content_ref,
            &self.generated_by,
            &self.generator_prompt_version,
        ] {
            id(value)?;
        }
        if let Some(parent) = &self.parent_revision_id {
            id(parent)?;
            if parent == &self.revision_id {
                return Err(Invalid);
            }
        }
        if self.schema_version != 1
            || self.object_version == 0
            || (self.object_version > 1) != self.parent_revision_id.is_some()
            || (self.publish_decision == WikiDecision::Published
                && (self.verification_status != WikiVerification::Passed
                    || !self.conflict_refs.is_empty()))
        {
            return Err(Invalid);
        }
        ids(&self.conflict_refs)?;
        if self.evidence_digests.len() != packs.len() {
            return Err(Invalid);
        }
        let sources = validate_citations(
            &self.project_id,
            &self.created_at,
            &self.evidence_pack_ids,
            &self.evidence_digests,
            &self.source_refs,
            packs,
        )?;
        let rejected = ids(&self.rejected_claims)?;
        validate_claims(&self.structured_claims, &sources, &rejected)
    }
}

fn validate_citations<'a>(
    project: &str,
    created_at: &str,
    pack_ids: &[String],
    bindings: &BTreeMap<String, String>,
    source_refs: &'a [String],
    packs: &[EvidencePack],
) -> Result<HashSet<&'a str>, WikiError> {
    let created = time(created_at)?;
    let mut missing = ids(pack_ids)?;
    let sources = unique(source_refs)?;
    if packs.is_empty() || missing.len() != packs.len() {
        return Err(Invalid);
    }
    let mut found = HashSet::new();
    for pack in packs {
        if pack.project_id != project
            || !missing.remove(pack.evidence_pack_id.as_str())
            || time(&pack.retrieved_at)? > created
            || bindings.get(&pack.evidence_pack_id) != Some(&pack.fingerprint()?)
        {
            return Err(Invalid);
        }
        for source in &pack.sources {
            // One source must resolve to a single version and hash in this revision.
            if !found.insert(source.source_ref.as_str()) || found.len() > MAX_ITEMS {
                return Err(Invalid);
            }
        }
    }
    if sources != found {
        return Err(Invalid);
    }
    Ok(sources)
}

fn validate_claims(
    claims: &[WikiClaim],
    sources: &HashSet<&str>,
    rejected: &HashSet<&str>,
) -> Result<(), WikiError> {
    if claims.is_empty() || claims.len() > MAX_ITEMS {
        return Err(Invalid);
    }
    let mut names = HashSet::new();
    let mut used = HashSet::new();
    for claim in claims {
        id(&claim.claim_id)?;
        summary(&claim.summary)?;
        let refs = unique(&claim.source_refs)?;
        if !names.insert(&claim.claim_id)
            || rejected.contains(claim.claim_id.as_str())
            || refs.is_empty()
            || !refs.is_subset(sources)
        {
            return Err(Invalid);
        }
        used.extend(refs);
    }
    if used != *sources {
        return Err(Invalid);
    }
    Ok(())
}
