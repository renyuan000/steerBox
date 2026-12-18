use super::{EvidencePack, EvidenceSource, WikiClaim, WikiError};
use crate::loop_controller::source_patch::VerifiedSourcePublication;
use crate::memory_record::{MemoryRecordConfidence, MemoryRecordScope};
use crate::{domain::EventEnvelope, loop_controller::source_patch::with_source_evidence};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Clone, Serialize)]
pub struct WikiPageCandidate {
    pub schema_version: u32,
    pub candidate_id: String,
    pub candidate_state: &'static str,
    pub topic_key: String,
    pub risk_class: &'static str,
    pub validation_plan: &'static str,
    pub freshness_status: &'static str,
    pub conflict_refs: Vec<String>,
    pub proposed_scope: MemoryRecordScope,
    pub project_id: String,
    pub proposed_title: String,
    pub proposed_claims: Vec<WikiClaim>,
    pub evidence_pack_ids: Vec<String>,
    pub source_refs: Vec<String>,
    pub evidence_pack: EvidencePack,
    pub created_at: String,
}

impl std::fmt::Debug for WikiPageCandidate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WikiPageCandidate { .. }")
    }
}

fn stable_id(parts: impl Serialize) -> Result<String, WikiError> {
    let bytes = serde_json::to_vec(&parts).map_err(|_| WikiError::Invalid)?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

fn candidate(
    verified: &VerifiedSourcePublication,
    event: &EventEnvelope,
    created: &str,
) -> Result<WikiPageCandidate, WikiError> {
    if event.event_type != "source_bytes_verified"
        || event.event_id != verified.verification_event_id
        || event.project_id.as_ref() != Some(&verified.project_id)
        || event.payload["tests_run"] != false
        || event.payload["after_sha256"] != verified.after_sha256
    {
        return Err(WikiError::Invalid);
    }
    let source_ref = format!("event:{}", event.event_id);
    let source_id = stable_id(("wiki-source-v1", event, &verified.loop_run_id))?;
    let pack_id = format!("pack-{source_id}");
    let pack = EvidencePack {
        schema_version: 1,
        evidence_pack_id: pack_id.clone(),
        project_id: verified.project_id.clone(),
        scope: MemoryRecordScope::Project,
        query_ref: format!("source-verification-{source_id}"),
        retrieval_policy_ref: "verified-source-v1".into(),
        sources: vec![EvidenceSource {
            source_ref: source_ref.clone(),
            source_version: format!("sequence-{}", verified.verification_sequence),
            // verified-source-v1 cites the bytes attested by the event.
            excerpt_hash: verified.after_sha256.clone(),
        }],
        retrieved_at: created.into(),
        source_trust: MemoryRecordConfidence::High,
        redaction_status: super::RedactionStatus::Redacted,
        completeness_status: super::CompletenessStatus::Complete,
    };
    pack.validate()?;
    let claim = WikiClaim {
        claim_id: format!("claim-{source_id}"),
        summary: "Source bytes matched the approved change; functionality was not tested.".into(),
        source_refs: vec![source_ref.clone()],
    };
    Ok(WikiPageCandidate {
        schema_version: 1,
        candidate_id: format!("candidate-{source_id}"),
        candidate_state: "new",
        topic_key: format!("source-readback-{source_id}"),
        risk_class: "high",
        validation_plan: "source_readback_v1",
        freshness_status: "verified_at_creation",
        conflict_refs: Vec::new(),
        proposed_scope: MemoryRecordScope::Project,
        project_id: verified.project_id.clone(),
        proposed_title: "Source change readback".into(),
        proposed_claims: vec![claim],
        evidence_pack_ids: vec![pack_id],
        source_refs: vec![source_ref],
        evidence_pack: pack,
        created_at: created.into(),
    })
}

/// Explicit trusted-host operation. A readback never proves tests passed or publishes a page.
pub fn record_source_wiki_candidate(
    config_path: &Path,
    key: &str,
    workspace: &Path,
    versions: Option<&BTreeMap<String, String>>,
) -> Result<WikiPageCandidate, WikiError> {
    let result = with_source_evidence(config_path, key, workspace, versions, |verified, events| {
        let source = events
            .iter()
            .find(|event| event.event_id == verified.verification_event_id)?;
        // EventLog::controller_id scopes a local ID only after a prior owner.
        // A different spelling would detach revocations from the same evidence.
        let local = source.local_event_id();
        let prior_owner = events
            .iter()
            .take_while(|e| e.sequence_no < source.sequence_no)
            .find(|e| e.event_id == local);
        match prior_owner {
            None if source.event_id == local => {}
            Some(owner) if source.event_id != local && owner.loop_run_id != source.loop_run_id => {}
            _ => return None,
        }
        let completion = events
            .iter()
            .find(|e| e.sequence_no == Some(verified.completion_sequence))?;
        if events.iter().any(|event| {
            event.project_id.as_ref() == Some(&verified.project_id)
                && matches!(
                    event.event_type.as_str(),
                    "verification_revoked" | "memory_source_revoked"
                )
                && (event.aggregate_id == source.event_id
                    || event.payload["source_event_id"] == source.event_id
                    || event.causation_id.as_deref() == Some(source.event_id.as_str()))
        }) {
            return None;
        }
        let now = chrono::Utc::now();
        let mut matching = events.iter().filter(|e| {
            e.event_type == "wiki_page_candidate_created"
                && e.causation_id.as_ref() == Some(&source.event_id)
        });
        let existing = matching.next();
        let created = existing.map_or_else(|| now.to_rfc3339(), |e| e.occurred_at.clone());
        let at = super::time(&created).ok()?;
        if matching.next().is_some() || at > now {
            return None;
        }
        for event in [source, completion] {
            if at < super::time(&event.occurred_at).ok()?
                || at < super::time(&event.recorded_at).ok()?
            {
                return None;
            }
        }
        let candidate = candidate(verified, source, &created).ok()?;
        let payload = serde_json::to_value(&candidate).ok()?;
        let mut event = EventEnvelope::new(
            "wiki_candidate",
            format!("wiki:{}:created", candidate.candidate_id),
            "wiki_page_candidate_created",
            candidate.candidate_id.clone(),
            candidate.candidate_id.clone(),
            payload,
        )
        .ok()?;
        event.project_id = Some(verified.project_id.clone());
        event.causation_id = Some(source.event_id.clone());
        event.occurred_at = created.clone();
        event.recorded_at = created;
        if events.iter().any(|e| {
            (e.event_id == event.event_id
                || e.aggregate_id == event.aggregate_id
                || e.payload["candidate_id"] == candidate.candidate_id)
                && Some(e) != existing
        }) {
            return None;
        }
        if let Some(previous) = existing {
            event.sequence_no = previous.sequence_no;
            return (previous == &event && previous.sequence_no? > verified.completion_sequence)
                .then_some((candidate, None));
        }
        Some((candidate, Some(event)))
    });
    result
        .ok_or(WikiError::Invalid)?
        .map_err(|_| WikiError::AuditWriteUncertain)
}
