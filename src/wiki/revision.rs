//! Deterministic draft revision generation from an existing source-readback
//! `WikiPageCandidate`. Generation records metadata-only EventLog evidence and
//! returns a Draft/Pending `WikiPublication`; it does not append to the
//! publication store, publish a candidate, consume approval, authorize reads,
//! or perform default/auto publication.

use super::{
    EvidencePack, WikiClaim, WikiDecision, WikiError, WikiLifecycle, WikiPage, WikiPageCandidate,
    WikiPublication, WikiRevision, WikiVerification,
};
use crate::audit_store::AuditParent;
use crate::domain::EventEnvelope;
use crate::event_log::EventLog;
use crate::memory_record::MemoryRecordScope;
use crate::recovery_inspector::{metadata_changed, sealed_events_allow_empty};
use chrono::{DateTime, Utc};
use serde::Deserialize;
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

pub const WIKI_REVISION_REJECTION_REASON_CODES: [&str; 8] = [
    "conflict",
    "insufficient_evidence",
    "source_revoked",
    "stale",
    "verification_failed",
    "policy_rejected",
    "superseded",
    "manual_rejection",
];

#[derive(Debug, thiserror::Error)]
pub enum WikiRevisionRejectionError {
    #[error("invalid wiki revision rejection: {0}")]
    Invalid(#[from] WikiError),
    #[error("conflicting or duplicate wiki revision rejection event")]
    Conflict,
    #[error("wiki revision rejection write uncertain; reconcile the event log before retrying")]
    AuditWriteUncertain,
}

/// Record one metadata-only, idempotent `wiki_revision_rejected` audit event
/// for a generated Draft/Pending publication. The publication store, approval,
/// publication, authorization and default/auto retrieval remain untouched.
pub fn record_project_wiki_revision_rejected(
    publication: &WikiPublication,
    reason_code: &str,
    log: &mut EventLog,
    as_of: DateTime<Utc>,
) -> Result<u64, WikiRevisionRejectionError> {
    use WikiRevisionRejectionError::{Conflict, Invalid};
    if !WIKI_REVISION_REJECTION_REASON_CODES.contains(&reason_code) {
        return Err(Invalid(WikiError::Invalid));
    }
    let page = &publication.page;
    let revision = &publication.revision;
    if page.scope != MemoryRecordScope::Project
        || page.lifecycle_state != WikiLifecycle::Draft
        || revision.verification_status != WikiVerification::Pending
        || revision.publish_decision != WikiDecision::Pending
        || page.object_version != 1
        || revision.parent_revision_id.is_some()
        || page.current_revision_id != revision.revision_id
    {
        return Err(Invalid(WikiError::Invalid));
    }
    page.validate(revision, &publication.packs)
        .map_err(Invalid)?;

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

    let mut generated = None;
    for event in &events {
        if event.event_type == "wiki_revision_generated"
            && event.project_id.as_deref() == Some(page.project_id.as_str())
            && event.payload.get("wiki_page_id").and_then(Value::as_str)
                == Some(page.wiki_page_id.as_str())
            && event.payload.get("revision_id").and_then(Value::as_str)
                == Some(revision.revision_id.as_str())
            && generated.replace(event).is_some()
        {
            return Err(Conflict);
        }
    }
    let generated = generated.ok_or(Invalid(WikiError::Invalid))?;
    let (candidate_id, generated_time, generated_sequence) =
        validate_generated_for_rejection(publication, generated, &events)?;
    if as_of < generated_time {
        return Err(Invalid(WikiError::Invalid));
    }
    let (event_id, payload) = rejection_identity(publication, &candidate_id, reason_code);

    let mut existing = None;
    for event in &events {
        if event.event_type == "wiki_revision_rejected"
            && event.project_id.as_deref() == Some(page.project_id.as_str())
            && (event.event_id == event_id
                || (event.payload.get("candidate_id").and_then(Value::as_str)
                    == Some(candidate_id.as_str())
                    && event.payload.get("wiki_page_id").and_then(Value::as_str)
                        == Some(page.wiki_page_id.as_str())
                    && event.payload.get("revision_id").and_then(Value::as_str)
                        == Some(revision.revision_id.as_str())))
            && existing.replace(event).is_some()
        {
            return Err(Conflict);
        }
    }
    if let Some(event) = existing {
        if event.event_id != event_id {
            return Err(Conflict);
        }
        let sequence = event.sequence_no.ok_or(Invalid(WikiError::Invalid))?;
        if sequence <= generated_sequence {
            return Err(Conflict);
        }
        let occurred = super::time(&event.occurred_at).map_err(|_| Conflict)?;
        let occurred = occurred.with_timezone(&Utc);
        if occurred < generated_time {
            return Err(Conflict);
        }
        let canonical = build_rejection_event(
            publication,
            event_id.clone(),
            payload.clone(),
            generated,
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
        return Ok(sequence);
    }
    if events.iter().any(|event| event.event_id == event_id) {
        return Err(Conflict);
    }

    let expected = build_rejection_event(publication, event_id, payload, generated, as_of)?;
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
    log.append_with_writer(expected, &writer)
        .map_err(|_| WikiRevisionRejectionError::AuditWriteUncertain)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CandidatePayload {
    schema_version: u32,
    candidate_id: String,
    candidate_state: String,
    topic_key: String,
    risk_class: String,
    validation_plan: String,
    freshness_status: String,
    conflict_refs: Vec<String>,
    proposed_scope: MemoryRecordScope,
    project_id: String,
    proposed_title: String,
    proposed_claims: Vec<WikiClaim>,
    evidence_pack_ids: Vec<String>,
    source_refs: Vec<String>,
    evidence_pack: EvidencePack,
    created_at: String,
}

fn candidate_from_payload(
    candidate_id: &str,
    payload: &Value,
) -> Result<WikiPageCandidate, WikiRevisionRejectionError> {
    use WikiRevisionRejectionError::Invalid;
    let parsed: CandidatePayload =
        serde_json::from_value(payload.clone()).map_err(|_| Invalid(WikiError::Invalid))?;
    if parsed.candidate_id != candidate_id
        || parsed.candidate_state != "new"
        || parsed.risk_class != "high"
        || parsed.validation_plan != "source_readback_v1"
        || parsed.freshness_status != "verified_at_creation"
        || parsed.proposed_scope != MemoryRecordScope::Project
    {
        return Err(Invalid(WikiError::Invalid));
    }
    let candidate = WikiPageCandidate {
        schema_version: parsed.schema_version,
        candidate_id: parsed.candidate_id,
        candidate_state: "new",
        topic_key: parsed.topic_key,
        risk_class: "high",
        validation_plan: "source_readback_v1",
        freshness_status: "verified_at_creation",
        conflict_refs: parsed.conflict_refs,
        proposed_scope: parsed.proposed_scope,
        project_id: parsed.project_id,
        proposed_title: parsed.proposed_title,
        proposed_claims: parsed.proposed_claims,
        evidence_pack_ids: parsed.evidence_pack_ids,
        source_refs: parsed.source_refs,
        evidence_pack: parsed.evidence_pack,
        created_at: parsed.created_at,
    };
    validate_candidate_inputs(&candidate).map_err(|_| Invalid(WikiError::Invalid))?;
    let roundtrip = serde_json::to_value(&candidate).map_err(|_| Invalid(WikiError::Invalid))?;
    if &roundtrip != payload {
        return Err(Invalid(WikiError::Invalid));
    }
    Ok(candidate)
}

pub(crate) fn validate_generated_draft(
    publication: &WikiPublication,
    events: &[EventEnvelope],
) -> Result<(String, DateTime<Utc>, u64), WikiRevisionRejectionError> {
    use WikiRevisionRejectionError::{Conflict, Invalid};
    let page = &publication.page;
    let revision = &publication.revision;
    let mut generated = None;
    for event in events {
        if event.event_type == "wiki_revision_generated"
            && event.project_id.as_deref() == Some(page.project_id.as_str())
            && event.payload.get("wiki_page_id").and_then(Value::as_str)
                == Some(page.wiki_page_id.as_str())
            && event.payload.get("revision_id").and_then(Value::as_str)
                == Some(revision.revision_id.as_str())
            && generated.replace(event).is_some()
        {
            return Err(Conflict);
        }
    }
    let generated = generated.ok_or(Invalid(WikiError::Invalid))?;
    validate_generated_for_rejection(publication, generated, events)
}

fn validate_generated_for_rejection(
    publication: &WikiPublication,
    generated: &EventEnvelope,
    events: &[EventEnvelope],
) -> Result<(String, DateTime<Utc>, u64), WikiRevisionRejectionError> {
    use WikiRevisionRejectionError::{Conflict, Invalid};
    let page = &publication.page;
    let revision = &publication.revision;
    let payload = generated
        .payload
        .as_object()
        .ok_or(Invalid(WikiError::Invalid))?;
    const KEYS: [&str; 9] = [
        "candidate_id",
        "project_id",
        "wiki_page_id",
        "revision_id",
        "object_version",
        "parent_revision_id",
        "evidence_pack_ids",
        "source_refs",
        "risk_class",
    ];
    if payload.len() != KEYS.len() || !KEYS.iter().all(|key| payload.contains_key(*key)) {
        return Err(Invalid(WikiError::Invalid));
    }
    let candidate_id = payload
        .get("candidate_id")
        .and_then(Value::as_str)
        .ok_or(Invalid(WikiError::Invalid))?;
    super::id(candidate_id)?;
    if payload.get("project_id").and_then(Value::as_str) != Some(page.project_id.as_str())
        || payload.get("wiki_page_id").and_then(Value::as_str) != Some(page.wiki_page_id.as_str())
        || payload.get("revision_id").and_then(Value::as_str) != Some(revision.revision_id.as_str())
        || payload.get("object_version") != Some(&Value::from(1u64))
        || payload.get("parent_revision_id") != Some(&Value::Null)
        || payload.get("risk_class").and_then(Value::as_str) != Some("high")
    {
        return Err(Invalid(WikiError::Invalid));
    }
    let generated_time = super::time(&generated.occurred_at)
        .map_err(|_| Invalid(WikiError::Invalid))?
        .with_timezone(&Utc);
    let generated_sequence = generated.sequence_no.ok_or(Invalid(WikiError::Invalid))?;

    let mut candidate_event = None;
    for event in events {
        if event.event_type == "wiki_page_candidate_created"
            && event.project_id.as_deref() == Some(page.project_id.as_str())
            && (event.aggregate_id == candidate_id
                || event.payload.get("candidate_id").and_then(Value::as_str) == Some(candidate_id))
            && candidate_event.replace(event).is_some()
        {
            return Err(Conflict);
        }
    }
    let candidate_event = candidate_event.ok_or(Invalid(WikiError::Invalid))?;
    if candidate_event.aggregate_type != "wiki_candidate"
        || candidate_event.aggregate_id != candidate_id
        || generated.causation_id.as_deref() != Some(candidate_event.event_id.as_str())
    {
        return Err(Invalid(WikiError::Invalid));
    }
    let candidate = candidate_from_payload(candidate_id, &candidate_event.payload)?;
    if candidate.project_id != page.project_id {
        return Err(Invalid(WikiError::Invalid));
    }
    let candidate_created = super::time(&candidate.created_at)
        .map_err(|_| Invalid(WikiError::Invalid))?
        .with_timezone(&Utc);
    let candidate_time = super::time(&candidate_event.occurred_at)
        .map_err(|_| Invalid(WikiError::Invalid))?
        .with_timezone(&Utc);
    let candidate_sequence = candidate_event
        .sequence_no
        .ok_or(Invalid(WikiError::Invalid))?;
    if candidate_time < candidate_created
        || candidate_time > generated_time
        || candidate_sequence >= generated_sequence
    {
        return Err(Invalid(WikiError::Invalid));
    }

    let (page_id, revision_id, content_ref, event_id) = draft_ids(&candidate);
    let draft = build_draft(
        &candidate,
        &page_id,
        &revision_id,
        &content_ref,
        generated_time,
    )
    .map_err(|_| Invalid(WikiError::Invalid))?;
    if &draft != publication {
        return Err(Invalid(WikiError::Invalid));
    }
    if generated.event_id != event_id {
        return Err(Invalid(WikiError::Invalid));
    }
    let expected_payload = generated_payload(&candidate, &page_id, &revision_id);
    if generated.payload != expected_payload {
        return Err(Invalid(WikiError::Invalid));
    }
    let mut expected = EventEnvelope::new(
        "wiki_page",
        &event_id,
        "wiki_revision_generated",
        &page_id,
        &page_id,
        expected_payload,
    )
    .map_err(|_| Invalid(WikiError::Invalid))?;
    expected.project_id = Some(page.project_id.clone());
    expected.causation_id = Some(candidate_event.event_id.clone());
    let mut actual = generated.clone();
    actual.sequence_no = None;
    actual.occurred_at = String::new();
    actual.recorded_at = String::new();
    let mut canonical = expected;
    canonical.sequence_no = None;
    canonical.occurred_at = String::new();
    canonical.recorded_at = String::new();
    if actual != canonical {
        return Err(Invalid(WikiError::Invalid));
    }
    Ok((candidate_id.to_owned(), generated_time, generated_sequence))
}

fn rejection_identity(
    publication: &WikiPublication,
    candidate_id: &str,
    reason_code: &str,
) -> (String, Value) {
    let seed = format!(
        "{}\0{}\0{}\0{}",
        publication.page.project_id,
        candidate_id,
        publication.page.wiki_page_id,
        publication.revision.revision_id
    );
    let event_id = format!(
        "wiki:revision:rejected:{:x}",
        Sha256::digest(format!("reject\0{seed}"))
    );
    let payload = json!({
        "candidate_id": candidate_id,
        "wiki_page_id": publication.page.wiki_page_id,
        "revision_id": publication.revision.revision_id,
        "object_version": publication.page.object_version,
        "parent_revision_id": publication.revision.parent_revision_id,
        "evidence_pack_ids": publication.revision.evidence_pack_ids,
        "source_refs": publication.revision.source_refs,
        "reason_code": reason_code,
    });
    (event_id, payload)
}

fn build_rejection_event(
    publication: &WikiPublication,
    event_id: String,
    payload: Value,
    generated: &EventEnvelope,
    occurred_at: DateTime<Utc>,
) -> Result<EventEnvelope, WikiRevisionRejectionError> {
    use WikiRevisionRejectionError::Invalid;
    let mut event = EventEnvelope::new(
        "wiki_page",
        event_id,
        "wiki_revision_rejected",
        &publication.page.wiki_page_id,
        &publication.page.wiki_page_id,
        payload,
    )
    .map_err(|_| Invalid(WikiError::Invalid))?;
    event.project_id = Some(publication.page.project_id.clone());
    event.causation_id = Some(generated.event_id.clone());
    event.occurred_at = occurred_at.to_rfc3339();
    Ok(event)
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
    draft_ids_for(&candidate.project_id, &candidate.candidate_id)
}

fn draft_ids_for(project_id: &str, candidate_id: &str) -> (String, String, String, String) {
    let seed = format!("{project_id}\0{candidate_id}");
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
