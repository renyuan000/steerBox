//! Explicit trusted-host publication audit. This writes a metadata-only
//! `wiki_revision_published` EventLog record for an already-current snapshot
//! in `WikiPublicationStore`; it does not generate revisions, publish
//! candidates, consume approval, authorize reads, or perform auto-publication.

use super::store::{validate_publication, WikiPublicationStore, WikiStoreError};
use super::{WikiDecision, WikiError, WikiLifecycle, WikiPublication};
use crate::audit_store::AuditParent;
use crate::domain::EventEnvelope;
use crate::event_log::EventLog;
use crate::memory_record::MemoryRecordScope;
use crate::recovery_inspector::{metadata_changed, sealed_events_allow_empty};
use chrono::{DateTime, Utc};
use serde_json::json;
use sha2::{Digest, Sha256};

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
    let mut expected = EventEnvelope::new(
        "wiki_page",
        &event_id,
        "wiki_revision_published",
        &publication.page.wiki_page_id,
        &publication.page.wiki_page_id,
        payload.clone(),
    )
    .map_err(|_| Invalid(WikiError::Invalid))?;
    expected.project_id = Some(publication.page.project_id.clone());
    expected.occurred_at = as_of.to_rfc3339();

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
