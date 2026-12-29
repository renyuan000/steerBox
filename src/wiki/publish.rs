//! Explicit trusted-host Wiki publication approval and audit. The approval
//! entry point inspects a consumed-once approval read-only, validates the exact
//! generated Draft, preflights the sealed EventLog and existing published audit
//! before any store mutation, appends the Published snapshot only when absent,
//! and reuses the existing `wiki_revision_published` audit. The audit entry
//! point remains store-read-only. Neither generates revisions, publishes
//! candidates, consumes approval, authorizes reads, or performs auto-publication.

use super::revision::{validate_generated_draft, WikiRevisionRejectionError};
use super::store::{validate_publication, WikiPublicationStore, WikiStoreError};
use super::{WikiDecision, WikiError, WikiLifecycle, WikiPublication, WikiVerification};
use crate::approval_contract::{ApprovalScope, ApprovalStatus, ApprovalStore};
use crate::audit_store::AuditParent;
use crate::domain::EventEnvelope;
use crate::event_log::EventLog;
use crate::memory_record::MemoryRecordScope;
use crate::recovery_inspector::{metadata_changed, sealed_events_allow_empty};
use chrono::{DateTime, Utc};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::path::Path;

#[derive(Debug, thiserror::Error)]
pub enum WikiPublishError {
    #[error("invalid wiki publication audit: {0}")]
    Invalid(#[from] WikiError),
    #[error("wiki publication store state does not match the audited publication: {0}")]
    Store(#[from] WikiStoreError),
    #[error("conflicting or duplicate wiki publication audit event")]
    Conflict,
    #[error("wiki publication audit write uncertain; reconcile the event log before retrying")]
    AuditWriteUncertain,
}

pub const PROJECT_WIKI_PUBLICATION_TOOL: &str = "publish_project_wiki_revision";

/// Deterministic capability digest binding the complete canonical page,
/// revision, evidence packs and source/evidence content of a publication.
pub fn project_wiki_publish_capability(publication: &WikiPublication) -> Result<String, WikiError> {
    publication
        .page
        .validate(&publication.revision, &publication.packs)?;
    let canonical = serde_json::to_vec(publication).map_err(|_| WikiError::Invalid)?;
    Ok(format!(
        "wiki-publish-v1:sha256:{:x}",
        Sha256::digest(canonical)
    ))
}

/// Publish an exact generated Draft/Pending v1 publication with one explicit
/// consumed-once approval. The approval ledger is inspected read-only and is
/// not consumed again; store and EventLog writes remain separate operations.
pub fn publish_project_wiki_revision(
    publication: &WikiPublication,
    approval_path: impl AsRef<Path>,
    approval_request_id: &str,
    store: &WikiPublicationStore,
    log: &mut EventLog,
    as_of: DateTime<Utc>,
) -> Result<u64, WikiPublishError> {
    use WikiPublishError::{Conflict, Invalid};
    let events = log.read_all().map_err(|_| Invalid(WikiError::Invalid))?;
    let (_candidate_id, generated_time, generated_sequence) =
        match validate_generated_draft(publication, &events) {
            Ok(validated) => validated,
            Err(WikiRevisionRejectionError::Conflict) => return Err(Conflict),
            Err(_) => return Err(Invalid(WikiError::Invalid)),
        };
    if as_of < generated_time {
        return Err(Invalid(WikiError::Invalid));
    }
    let capability = project_wiki_publish_capability(publication)?;
    let records = ApprovalStore::inspect(approval_path).map_err(|_| Invalid(WikiError::Invalid))?;
    let matching: Vec<_> = records
        .iter()
        .filter(|record| record.request.request_id == approval_request_id)
        .collect();
    if matching.len() != 1 {
        return Err(Invalid(WikiError::Invalid));
    }
    let approval = matching[0];
    let Some(resolved) = approval.resolved_at else {
        return Err(Invalid(WikiError::Invalid));
    };
    if approval.status != ApprovalStatus::Consumed
        || approval.scope != Some(ApprovalScope::Once)
        || approval.request.project_id != publication.page.project_id
        || approval.request.tool_id != PROJECT_WIKI_PUBLICATION_TOOL
        || approval.request.capability != capability
        || approval.request.created_at > resolved
        || resolved > as_of
        || as_of >= approval.request.expires_at
    {
        return Err(Invalid(WikiError::Invalid));
    }

    let mut published = publication.clone();
    published.page.lifecycle_state = WikiLifecycle::Published;
    published.revision.verification_status = WikiVerification::Passed;
    published.revision.publish_decision = WikiDecision::Published;
    published.page.updated_at = as_of.to_rfc3339();
    published
        .page
        .validate(&published.revision, &published.packs)
        .map_err(Invalid)?;
    preflight_published_audit(&published, log, as_of, generated_sequence)?;

    let current = store.current_publications()?;
    let matching: Vec<_> = current
        .iter()
        .filter(|entry| {
            entry.page.project_id == published.page.project_id
                && entry.page.wiki_page_id == published.page.wiki_page_id
        })
        .collect();
    if matching.len() > 1 {
        return Err(Invalid(WikiError::Invalid));
    }
    if let Some(existing) = matching.first() {
        if **existing != published {
            return Err(Invalid(WikiError::Invalid));
        }
    } else {
        store.append(&published)?;
    }
    record_project_wiki_revision_published(&published, store, log, as_of)
}

fn published_audit_event(
    publication: &WikiPublication,
    as_of: DateTime<Utc>,
) -> Result<EventEnvelope, WikiPublishError> {
    use WikiPublishError::Invalid;
    let event_id = format!(
        "wiki:revision:published:{:x}",
        Sha256::digest(format!(
            "{}\0{}\0{}",
            publication.page.project_id,
            publication.page.wiki_page_id,
            publication.revision.revision_id
        ))
    );
    let payload = json!({
        "project_id": publication.page.project_id,
        "wiki_page_id": publication.page.wiki_page_id,
        "revision_id": publication.revision.revision_id,
        "object_version": publication.page.object_version,
        "parent_revision_id": publication.revision.parent_revision_id,
        "evidence_pack_ids": publication.revision.evidence_pack_ids,
        "source_refs": publication.revision.source_refs,
    });
    let mut event = EventEnvelope::new(
        "wiki_page",
        event_id,
        "wiki_revision_published",
        &publication.page.wiki_page_id,
        &publication.page.wiki_page_id,
        payload,
    )
    .map_err(|_| Invalid(WikiError::Invalid))?;
    event.project_id = Some(publication.page.project_id.clone());
    event.occurred_at = as_of.to_rfc3339();
    Ok(event)
}

fn preflight_published_audit(
    publication: &WikiPublication,
    log: &mut EventLog,
    as_of: DateTime<Utc>,
    generated_sequence: u64,
) -> Result<(), WikiPublishError> {
    use WikiPublishError::{Conflict, Invalid};
    if publication.page.scope != MemoryRecordScope::Project
        || publication.page.lifecycle_state != WikiLifecycle::Published
        || publication.revision.publish_decision != WikiDecision::Published
    {
        return Err(Invalid(WikiError::Invalid));
    }
    match validate_publication(publication) {
        Ok(()) => {}
        Err(WikiStoreError::Invalid(error)) => return Err(Invalid(error)),
        Err(error) => return Err(WikiPublishError::Store(error)),
    }
    let expected = published_audit_event(publication, as_of)?;
    let event_id = expected.event_id.clone();
    let writer = log
        .try_scoped_writer()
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
    drop(writer);

    let mut existing = None;
    for event in &events {
        if event.event_type == "wiki_revision_published"
            && event.project_id.as_deref() == Some(publication.page.project_id.as_str())
            && event
                .payload
                .get("revision_id")
                .and_then(serde_json::Value::as_str)
                == Some(publication.revision.revision_id.as_str())
            && existing.replace(event).is_some()
        {
            return Err(Conflict);
        }
    }
    if let Some(event) = existing {
        let sequence = event.sequence_no.ok_or(Invalid(WikiError::Invalid))?;
        if sequence <= generated_sequence {
            return Err(Conflict);
        }
        let occurred = super::time(&event.occurred_at).map_err(|_| Conflict)?;
        if occurred.with_timezone(&Utc) != as_of {
            return Err(Conflict);
        }
        let mut actual = event.clone();
        actual.sequence_no = None;
        actual.occurred_at = String::new();
        actual.recorded_at = String::new();
        let mut canonical = expected;
        canonical.sequence_no = None;
        canonical.occurred_at = String::new();
        canonical.recorded_at = String::new();
        if actual != canonical {
            return Err(Conflict);
        }
        return Ok(());
    }
    if events.iter().any(|event| event.event_id == event_id) {
        return Err(Conflict);
    }
    Ok(())
}

/// Record one metadata-only, idempotent `wiki_revision_published` event for a
/// publication that is the exact current snapshot in the trusted store. The
/// store is never modified; authorization, source truth, approval and
/// default/auto publication remain outside this API.
pub fn record_project_wiki_revision_published(
    publication: &WikiPublication,
    store: &WikiPublicationStore,
    log: &mut EventLog,
    as_of: DateTime<Utc>,
) -> Result<u64, WikiPublishError> {
    use WikiPublishError::{Conflict, Invalid};
    if publication.page.scope != MemoryRecordScope::Project
        || publication.page.lifecycle_state != WikiLifecycle::Published
        || publication.revision.publish_decision != WikiDecision::Published
    {
        return Err(Invalid(WikiError::Invalid));
    }
    match validate_publication(publication) {
        Ok(()) => {}
        Err(WikiStoreError::Invalid(error)) => return Err(Invalid(error)),
        Err(error) => return Err(WikiPublishError::Store(error)),
    }
    let updated = super::time(&publication.page.updated_at)?.with_timezone(&Utc);
    if as_of < updated {
        return Err(Invalid(WikiError::Invalid));
    }
    let current = store.current_publications()?;
    let matching: Vec<_> = current
        .iter()
        .filter(|entry| {
            entry.page.project_id == publication.page.project_id
                && entry.page.wiki_page_id == publication.page.wiki_page_id
        })
        .collect();
    if matching.len() != 1 || *matching[0] != *publication {
        return Err(Invalid(WikiError::Invalid));
    }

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
    let expected = published_audit_event(publication, as_of)?;
    let event_id = expected.event_id.clone();

    let mut existing = None;
    for event in &events {
        if event.event_type == "wiki_revision_published"
            && event.project_id.as_deref() == Some(publication.page.project_id.as_str())
            && event
                .payload
                .get("revision_id")
                .and_then(serde_json::Value::as_str)
                == Some(publication.revision.revision_id.as_str())
            && existing.replace(event).is_some()
        {
            return Err(Conflict);
        }
    }
    if let Some(event) = existing {
        let sequence = event.sequence_no.ok_or(Invalid(WikiError::Invalid))?;
        let occurred = super::time(&event.occurred_at).map_err(|_| Conflict)?;
        if occurred.with_timezone(&Utc) < updated {
            return Err(Conflict);
        }
        let mut actual = event.clone();
        actual.sequence_no = None;
        actual.occurred_at = String::new();
        actual.recorded_at = String::new();
        let mut canonical = expected.clone();
        canonical.sequence_no = None;
        canonical.occurred_at = String::new();
        canonical.recorded_at = String::new();
        if actual != canonical {
            return Err(Conflict);
        }
        return Ok(sequence);
    }
    if events.iter().any(|event| event.event_id == event_id) {
        return Err(Conflict);
    }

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
        .map_err(|_| WikiPublishError::AuditWriteUncertain)
}
