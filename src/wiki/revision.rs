//! Deterministic draft revision generation from an existing source-readback
//! `WikiPageCandidate`. Generation records metadata-only EventLog evidence and
//! returns a Draft/Pending `WikiPublication`; it does not append to the
//! publication store, publish a candidate, consume approval, authorize reads,
//! or perform default/auto publication.

use super::{
    WikiDecision, WikiError, WikiLifecycle, WikiPage, WikiPageCandidate, WikiPublication,
    WikiRevision, WikiVerification,
};
use crate::audit_store::AuditParent;
use crate::domain::EventEnvelope;
use crate::event_log::EventLog;
use crate::memory_record::MemoryRecordScope;
use crate::recovery_inspector::{metadata_changed, sealed_events_allow_empty};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};

const GENERATED_BY: &str = "steerbox-host-wiki-generator";
const GENERATOR_PROMPT_VERSION: &str = "source-readback-v1";

#[derive(Debug, thiserror::Error)]
pub enum WikiRevisionGenerationError {
    #[error("invalid wiki revision generation: {0}")]
    Invalid(#[from] WikiError),
    #[error("conflicting or duplicate wiki revision generation event")]
    Conflict,
    #[error("wiki revision generation write uncertain; reconcile the event log before retrying")]
    AuditWriteUncertain,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedWikiRevision {
    pub publication: WikiPublication,
    pub event_sequence: u64,
}

/// Generate one deterministic Draft/Pending revision from a unique exact
/// `wiki_page_candidate_created` event, then record a metadata-only
/// `wiki_revision_generated` audit event. No publication store is written.
pub fn generate_project_wiki_revision(
    candidate: &WikiPageCandidate,
    log: &mut EventLog,
    as_of: DateTime<Utc>,
) -> Result<GeneratedWikiRevision, WikiRevisionGenerationError> {
    use WikiRevisionGenerationError::{Conflict, Invalid};
    validate_candidate_inputs(candidate)?;
    let created = super::time(&candidate.created_at)?.with_timezone(&Utc);
    if as_of < created {
        return Err(Invalid(WikiError::Invalid));
    }
    let candidate_payload =
        serde_json::to_value(candidate).map_err(|_| Invalid(WikiError::Invalid))?;
    let (page_id, revision_id, content_ref, event_id) = draft_ids(candidate);
    let event_payload = generated_payload(candidate, &page_id, &revision_id);

    let writer = log
        .try_scoped_writer()
        .map_err(|_| Invalid(WikiError::Invalid))?;
    log.ensure_memory_capacity(1)
        .map_err(|_| Invalid(WikiError::Invalid))?;
    let writer_meta = writer.metadata().map_err(|_| Invalid(WikiError::Invalid))?;
    let mut file = AuditParent::open(log.path(), false)
        .map_err(|_| Invalid(WikiError::Invalid))?
        .ok_or(Invalid(WikiError::Invalid))?
        .open_read()
        .map_err(|_| Invalid(WikiError::Invalid))?
        .ok_or(Invalid(WikiError::Invalid))?;
    let read_before = file.metadata().map_err(|_| Invalid(WikiError::Invalid))?;
    if metadata_changed(&writer_meta, &read_before) {
        return Err(Invalid(WikiError::Invalid));
    }
    let events = sealed_events_allow_empty(&mut file).ok_or(Invalid(WikiError::Invalid))?;
    if !log.matches_snapshot(events.len()) {
        return Err(Invalid(WikiError::Invalid));
    }

    let mut candidate_event = None;
    for event in &events {
        if event.event_type != "wiki_page_candidate_created"
            || event.project_id.as_deref() != Some(candidate.project_id.as_str())
        {
            continue;
        }
        if (event.aggregate_id == candidate.candidate_id
            || event.payload.get("candidate_id").and_then(Value::as_str)
                == Some(candidate.candidate_id.as_str()))
            && candidate_event.replace(event).is_some()
        {
            return Err(Conflict);
        }
    }
    let candidate_event = candidate_event.ok_or(Invalid(WikiError::Invalid))?;
    if candidate_event.aggregate_type != "wiki_candidate"
        || candidate_event.aggregate_id != candidate.candidate_id
        || candidate_event.payload != candidate_payload
    {
        return Err(Invalid(WikiError::Invalid));
    }
    let candidate_event_time = super::time(&candidate_event.occurred_at)
        .map_err(|_| Invalid(WikiError::Invalid))?
        .with_timezone(&Utc);
    if candidate_event_time < created || as_of < candidate_event_time {
        return Err(Invalid(WikiError::Invalid));
    }
    let candidate_sequence = candidate_event
        .sequence_no
        .ok_or(Invalid(WikiError::Invalid))?;
    if source_revoked(candidate, candidate_event, &events) {
        return Err(Invalid(WikiError::Invalid));
    }

    let mut existing = None;
    for event in &events {
        if event.event_type == "wiki_revision_generated"
            && event.project_id.as_deref() == Some(candidate.project_id.as_str())
            && (event.event_id == event_id
                || event.payload.get("candidate_id").and_then(Value::as_str)
                    == Some(candidate.candidate_id.as_str()))
            && existing.replace(event).is_some()
        {
            return Err(Conflict);
        }
    }
    if let Some(event) = existing {
        if event.event_id != event_id {
            return Err(Conflict);
        }
        let event_sequence = event.sequence_no.ok_or(Invalid(WikiError::Invalid))?;
        if event_sequence <= candidate_sequence {
            return Err(Conflict);
        }
        let occurred = super::time(&event.occurred_at).map_err(|_| Conflict)?;
        let occurred = occurred.with_timezone(&Utc);
        if occurred < created || occurred < candidate_event_time {
            return Err(Conflict);
        }
        let publication = build_draft(candidate, &page_id, &revision_id, &content_ref, occurred)?;
        let canonical = build_event(
            candidate,
            &page_id,
            event_id.clone(),
            event_payload.clone(),
            candidate_event,
            occurred,
        )?;
        let mut actual = event.clone();
        actual.sequence_no = None;
        actual.occurred_at = String::new();
        actual.recorded_at = String::new();
        let mut expected = canonical;
        expected.sequence_no = None;
        expected.occurred_at = String::new();
        expected.recorded_at = String::new();
        if actual != expected {
            return Err(Conflict);
        }
        return Ok(GeneratedWikiRevision {
            publication,
            event_sequence,
        });
    }
    if events.iter().any(|event| event.event_id == event_id) {
        return Err(Conflict);
    }

    let publication = build_draft(candidate, &page_id, &revision_id, &content_ref, as_of)?;
    let expected = build_event(
        candidate,
        &page_id,
        event_id,
        event_payload,
        candidate_event,
        as_of,
    )?;
    let read_after = file.metadata().map_err(|_| Invalid(WikiError::Invalid))?;
    let path_file = AuditParent::open(log.path(), false)
        .map_err(|_| Invalid(WikiError::Invalid))?
        .ok_or(Invalid(WikiError::Invalid))?
        .open_read()
        .map_err(|_| Invalid(WikiError::Invalid))?
        .ok_or(Invalid(WikiError::Invalid))?;
    let path_meta = path_file
        .metadata()
        .map_err(|_| Invalid(WikiError::Invalid))?;
    if metadata_changed(&writer_meta, &read_after) || metadata_changed(&writer_meta, &path_meta) {
        return Err(Invalid(WikiError::Invalid));
    }
    let sequence = log
        .append_with_writer(expected, &writer)
        .map_err(|_| WikiRevisionGenerationError::AuditWriteUncertain)?;
    Ok(GeneratedWikiRevision {
        publication,
        event_sequence: sequence,
    })
}

fn validate_candidate_inputs(
    candidate: &WikiPageCandidate,
) -> Result<(), WikiRevisionGenerationError> {
    use WikiRevisionGenerationError::Invalid;
    if candidate.schema_version != 1
        || candidate.proposed_scope != MemoryRecordScope::Project
        || candidate.evidence_pack_ids.len() != 1
        || candidate.evidence_pack.evidence_pack_id != candidate.evidence_pack_ids[0]
        || candidate.evidence_pack.project_id != candidate.project_id
        || candidate.candidate_state != "new"
        || candidate.validation_plan != "source_readback_v1"
        || candidate.freshness_status != "verified_at_creation"
        || candidate.risk_class != "high"
    {
        return Err(Invalid(WikiError::Invalid));
    }
    super::id(&candidate.candidate_id)?;
    candidate.evidence_pack.validate().map_err(Invalid)?;
    Ok(())
}

fn draft_ids(candidate: &WikiPageCandidate) -> (String, String, String, String) {
    let seed = format!("{}\0{}", candidate.project_id, candidate.candidate_id);
    let page_id = format!("wiki-page-{:x}", Sha256::digest(format!("page\0{seed}")));
    let revision_id = format!(
        "wiki-revision-{:x}",
        Sha256::digest(format!("revision\0{seed}"))
    );
    let content_ref = format!("content-{:x}", Sha256::digest(format!("content\0{seed}")));
    let event_id = format!(
        "wiki:revision:generated:{:x}",
        Sha256::digest(format!("event\0{seed}\0{revision_id}"))
    );
    (page_id, revision_id, content_ref, event_id)
}

fn generated_payload(candidate: &WikiPageCandidate, page_id: &str, revision_id: &str) -> Value {
    json!({
        "candidate_id": candidate.candidate_id,
        "project_id": candidate.project_id,
        "wiki_page_id": page_id,
        "revision_id": revision_id,
        "object_version": 1,
        "parent_revision_id": null,
        "evidence_pack_ids": candidate.evidence_pack_ids,
        "source_refs": candidate.source_refs,
        "risk_class": candidate.risk_class,
    })
}

fn source_revoked(
    candidate: &WikiPageCandidate,
    candidate_event: &EventEnvelope,
    events: &[EventEnvelope],
) -> bool {
    let mut source_ids = HashSet::new();
    for source_ref in candidate.source_refs.iter().chain(
        candidate
            .evidence_pack
            .sources
            .iter()
            .map(|source| &source.source_ref),
    ) {
        source_ids.insert(source_ref.clone());
        if let Some(stripped) = source_ref.strip_prefix("event:") {
            source_ids.insert(stripped.to_owned());
        }
    }
    source_ids.insert(candidate_event.event_id.clone());
    if let Some(causation) = &candidate_event.causation_id {
        source_ids.insert(causation.clone());
    }
    events.iter().any(|event| {
        event.project_id.as_deref() == Some(candidate.project_id.as_str())
            && matches!(
                event.event_type.as_str(),
                "verification_revoked" | "memory_source_revoked"
            )
            && [
                Some(event.aggregate_id.as_str()),
                event.causation_id.as_deref(),
                event.payload.get("source_event_id").and_then(Value::as_str),
            ]
            .into_iter()
            .flatten()
            .any(|id| source_ids.contains(id))
    })
}

fn build_draft(
    candidate: &WikiPageCandidate,
    page_id: &str,
    revision_id: &str,
    content_ref: &str,
    generated_at: DateTime<Utc>,
) -> Result<WikiPublication, WikiRevisionGenerationError> {
    use WikiRevisionGenerationError::Invalid;
    let pack = candidate.evidence_pack.clone();
    let fingerprint = pack.fingerprint().map_err(Invalid)?;
    let timestamp = generated_at.to_rfc3339();
    let revision = WikiRevision {
        schema_version: 1,
        object_version: 1,
        revision_id: revision_id.to_owned(),
        wiki_page_id: page_id.to_owned(),
        project_id: candidate.project_id.clone(),
        parent_revision_id: None,
        content_ref: content_ref.to_owned(),
        structured_claims: candidate.proposed_claims.clone(),
        evidence_pack_ids: candidate.evidence_pack_ids.clone(),
        evidence_digests: BTreeMap::from([(pack.evidence_pack_id.clone(), fingerprint)]),
        source_refs: candidate.source_refs.clone(),
        rejected_claims: Vec::new(),
        conflict_refs: candidate.conflict_refs.clone(),
        generated_by: GENERATED_BY.into(),
        generator_prompt_version: GENERATOR_PROMPT_VERSION.into(),
        verification_status: WikiVerification::Pending,
        publish_decision: WikiDecision::Pending,
        created_at: timestamp.clone(),
    };
    let page = WikiPage {
        schema_version: 1,
        object_version: 1,
        wiki_page_id: page_id.to_owned(),
        project_id: candidate.project_id.clone(),
        scope: candidate.proposed_scope,
        topic_key: candidate.topic_key.clone(),
        title: candidate.proposed_title.clone(),
        current_revision_id: revision_id.to_owned(),
        lifecycle_state: WikiLifecycle::Draft,
        source_count: candidate.source_refs.len() as u32,
        citation_coverage: 100,
        confidence: pack.source_trust,
        goal_id: None,
        task_id: None,
        updated_at: timestamp,
        expires_at: None,
    };
    page.validate(&revision, std::slice::from_ref(&pack))
        .map_err(Invalid)?;
    Ok(WikiPublication {
        page,
        revision,
        packs: vec![pack],
    })
}

fn build_event(
    candidate: &WikiPageCandidate,
    page_id: &str,
    event_id: String,
    payload: Value,
    candidate_event: &EventEnvelope,
    occurred_at: DateTime<Utc>,
) -> Result<EventEnvelope, WikiRevisionGenerationError> {
    use WikiRevisionGenerationError::Invalid;
    let mut event = EventEnvelope::new(
        "wiki_page",
        event_id,
        "wiki_revision_generated",
        page_id,
        page_id,
        payload,
    )
    .map_err(|_| Invalid(WikiError::Invalid))?;
    event.project_id = Some(candidate.project_id.clone());
    event.causation_id = Some(candidate_event.event_id.clone());
    event.occurred_at = occurred_at.to_rfc3339();
    Ok(event)
}
