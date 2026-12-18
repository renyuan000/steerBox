use super::{digest, id, time, WikiError, MAX_ITEMS};
use crate::memory_record::{MemoryRecordConfidence, MemoryRecordScope};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RedactionStatus {
    Pending,
    Redacted,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CompletenessStatus {
    Incomplete,
    Complete,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct EvidenceSource {
    pub source_ref: String,
    pub source_version: String,
    pub excerpt_hash: String,
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct EvidencePack {
    pub schema_version: u32,
    pub evidence_pack_id: String,
    pub project_id: String,
    pub scope: MemoryRecordScope,
    pub query_ref: String,
    pub retrieval_policy_ref: String,
    pub sources: Vec<EvidenceSource>,
    pub retrieved_at: String,
    pub source_trust: MemoryRecordConfidence,
    pub redaction_status: RedactionStatus,
    pub completeness_status: CompletenessStatus,
}

impl EvidencePack {
    /// Bind the complete v1 compact JSON, including the order of sources.
    pub fn fingerprint(&self) -> Result<String, WikiError> {
        use super::{Digest, Sha256};
        self.validate()?;
        let bytes = serde_json::to_vec(self).map_err(|_| WikiError::Invalid)?;
        Ok(format!("sha256:{:x}", Sha256::digest(bytes)))
    }

    /// Checks metadata only; the host must resolve and authorize the referenced sources.
    pub fn validate(&self) -> Result<(), WikiError> {
        if self.schema_version != 1
            || self.scope != MemoryRecordScope::Project
            || self.redaction_status != RedactionStatus::Redacted
            || self.completeness_status != CompletenessStatus::Complete
            || self.sources.is_empty()
            || self.sources.len() > MAX_ITEMS
        {
            return Err(WikiError::Invalid);
        }
        id(&self.evidence_pack_id)?;
        id(&self.project_id)?;
        id(&self.query_ref)?;
        id(&self.retrieval_policy_ref)?;
        time(&self.retrieved_at)?;

        let mut seen = HashSet::with_capacity(self.sources.len());
        for source in &self.sources {
            let reference = source.source_ref.as_str();
            if let Some(scoped) = reference.strip_prefix("event:@loop:") {
                let (run, local) = scoped.split_once(':').ok_or(WikiError::Invalid)?;
                id(run)?;
                id(local)?;
                if reference.len() > 192 {
                    return Err(WikiError::Invalid);
                }
                super::summary(reference)?;
            } else {
                id(reference)?;
                let source_id = reference
                    .strip_prefix("event:")
                    .or_else(|| reference.strip_prefix("artifact:"))
                    .ok_or(WikiError::Invalid)?;
                id(source_id)?;
            }
            if !seen.insert(reference) {
                return Err(WikiError::Invalid);
            }
            id(&source.source_version)?;
            digest(&source.excerpt_hash)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pack() -> EvidencePack {
        EvidencePack {
            schema_version: 1,
            evidence_pack_id: "pack-1".into(),
            project_id: "project-1".into(),
            scope: MemoryRecordScope::Project,
            query_ref: "query-1".into(),
            retrieval_policy_ref: "policy-1".into(),
            sources: vec![EvidenceSource {
                source_ref: "event:source-1".into(),
                source_version: "v1".into(),
                excerpt_hash: format!("sha256:{}", "a".repeat(64)),
            }],
            retrieved_at: "2026-01-01T00:00:00Z".into(),
            source_trust: MemoryRecordConfidence::Medium,
            redaction_status: RedactionStatus::Redacted,
            completeness_status: CompletenessStatus::Complete,
        }
    }

    #[test]
    fn source_identity_includes_kind_but_not_version() {
        let mut pack = pack();
        let mut source = pack.sources[0].clone();
        source.source_ref = "artifact:source-1".into();
        pack.sources.push(source);
        assert!(pack.validate().is_ok());
        pack.sources[1].source_ref = "event:source-1".into();
        pack.sources[1].source_version = "v2".into();
        assert!(matches!(pack.validate(), Err(WikiError::Invalid)));
    }

    #[test]
    fn pending_or_incomplete_metadata_round_trips_but_cannot_validate() {
        for (redaction, completeness) in [
            (RedactionStatus::Pending, CompletenessStatus::Complete),
            (RedactionStatus::Redacted, CompletenessStatus::Incomplete),
        ] {
            let mut pack = pack();
            pack.redaction_status = redaction;
            pack.completeness_status = completeness;
            let bytes = serde_json::to_vec(&pack).unwrap();
            let decoded: EvidencePack = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(decoded, pack);
            assert!(matches!(decoded.validate(), Err(WikiError::Invalid)));
        }
    }
}
