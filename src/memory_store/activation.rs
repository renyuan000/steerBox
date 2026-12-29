use super::reconstruction::{check_event, timestamp};
use super::snapshot::MemorySnapshot;
use super::*;
use crate::audit_store::AuditParent;
use crate::memory::MemoryConfidence;
use crate::memory_record::{
    MemoryApplicability, MemoryContentRef, MemoryEvidenceRelation, MemoryLifecycle, MemoryRecord,
    MemoryRecordConfidence, MemoryRecordProvenance, MemoryRecordScope, MemoryRecordType,
    MemorySourceEventRef, MemorySourceKind, MemoryVisibility,
};
use crate::recovery_input::read_memory_events;
use crate::recovery_inspector::metadata_changed;
use std::path::Path;
use MemoryPromotionError::InvalidEvidence;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Validation {
    schema_version: u32,
    candidate_fingerprint: String,
    content_digest: String,
    applicability: MemoryApplicability,
    fresh_until: String,
    expires_at: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InvalidationKind {
    Revoked,
    Expired,
}

impl InvalidationKind {
    fn event_type(self) -> &'static str {
        match self {
            Self::Revoked => "memory_revoked",
            Self::Expired => "memory_expired",
        }
    }
}

pub(super) fn validate_environment(env: &MemoryApplicability) -> Result<(), MemoryPromotionError> {
    if env.project_id.trim().is_empty()
        || env.repository_ref.is_some() != env.revision_ref.is_some()
        || [&env.repository_ref, &env.revision_ref]
            .into_iter()
            .flatten()
            .any(|s| s.trim().is_empty())
        || env.environment_independent != env.environment_fingerprints.is_empty()
    {
        return Err(InvalidEvidence);
    }
    let mut keys = std::collections::HashSet::new();
    for item in &env.environment_fingerprints {
        if item.subject_ref.trim().is_empty()
            || item.fingerprint.trim().is_empty()
            || !keys.insert((item.kind, &item.subject_ref))
        {
            return Err(InvalidEvidence);
        }
    }
    Ok(())
}

pub(super) fn validate_publication(
    accepted: &AcceptedProjectMemory,
    events: &[EventEnvelope],
) -> Result<(), MemoryPromotionError> {
    let record = materialize(accepted, events)?;
    if freshness(
        &record.fresh_until,
        record.expires_at.as_deref(),
        Utc::now(),
    )? != "fresh"
    {
        return Err(InvalidEvidence);
    }
    Ok(())
}

impl MemoryStore {
    /// Host-only, with the same serialized project writer required by promotion.
    /// This publishes a reference, never the candidate text or environment values.
    pub fn activate_project_memory(
        &self,
        memory_id: &str,
        goal: &GoalContract,
        log: &mut EventLog,
        approval_path: &Path,
    ) -> Result<u64, MemoryPromotionError> {
        let writer = log.try_scoped_writer().map_err(|_| InvalidEvidence)?;
        log.ensure_memory_capacity(1).map_err(|_| InvalidEvidence)?;
        let snapshot = self.memory_snapshot(log, approval_path)?;
        if !log.matches_snapshot(snapshot.events.len()) {
            return Err(InvalidEvidence);
        }
        let accepted = snapshot.reconstruct(memory_id, goal)?;
        let (active, invalidated) = lifecycle(&snapshot.events, &accepted)?;
        if active.is_some() || invalidated {
            return Err(MemoryPromotionError::Replay);
        }
        let record = materialize(&accepted, &snapshot.events)?;
        let event = activation_event(&accepted, &record)?;
        let now = timestamp(&event)?;
        if now < timestamp(&accepted.publication)?
            || freshness(&record.fresh_until, record.expires_at.as_deref(), now)? != "fresh"
            || snapshot.events.iter().any(|e| e.event_id == event.event_id)
        {
            return Err(InvalidEvidence);
        }
        snapshot.recheck()?;
        log.append_with_writer(event, &writer)
            .map_err(|_| MemoryPromotionError::Audit)
    }

    /// Host-only activation of an explicit v2+ version. The single activation
    /// event marks the new version active and supersedes the exact parent
    /// publication/activation; the parent must currently be active.
    pub fn activate_project_memory_version(
        &self,
        memory_id: &str,
        object_version: u64,
        goal: &GoalContract,
        log: &mut EventLog,
        approval_path: &Path,
    ) -> Result<u64, MemoryPromotionError> {
        if object_version < 2 || !valid_memory_id(memory_id) {
            return Err(InvalidEvidence);
        }
        let writer = log.try_scoped_writer().map_err(|_| InvalidEvidence)?;
        log.ensure_memory_capacity(1).map_err(|_| InvalidEvidence)?;
        let snapshot = self.memory_snapshot(log, approval_path)?;
        if !log.matches_snapshot(snapshot.events.len()) {
            return Err(InvalidEvidence);
        }
        let accepted = snapshot.reconstruct_version(memory_id, object_version, goal)?;
        let (active, invalidated) = lifecycle(&snapshot.events, &accepted)?;
        if active.is_some() || invalidated {
            return Err(MemoryPromotionError::Replay);
        }
        let parent_version = object_version - 1;
        let parent_refs = parent_version_refs(
            &snapshot.events,
            &goal.project_id,
            memory_id,
            object_version,
        )?;
        if current_active_version(&snapshot.events, &goal.project_id, memory_id)?
            != Some(parent_version)
            || version_invalidated(
                &snapshot.events,
                &goal.project_id,
                memory_id,
                parent_version,
            )?
        {
            return Err(InvalidEvidence);
        }
        if accepted.publication.payload["parent_publication_event_id"].as_str()
            != Some(parent_refs.0.as_str())
            || accepted.publication.payload["parent_activation_event_id"].as_str()
                != Some(parent_refs.1.as_str())
        {
            return Err(InvalidEvidence);
        }
        let parent_accepted = snapshot.reconstruct_version(memory_id, parent_version, goal)?;
        let parent_activation = find_event(&snapshot.events, &parent_refs.1)?;
        validate_parent_evidence(
            &parent_accepted.candidate,
            &parent_accepted.publication,
            parent_activation,
            &snapshot.events,
            None,
        )?;
        if source_revoked(&accepted.candidate, &snapshot.events)? {
            return Err(InvalidEvidence);
        }
        let record = materialize(&accepted, &snapshot.events)?;
        let activation = activation_event(&accepted, &record)?;
        let now = timestamp(&activation)?;
        if now < timestamp(&accepted.publication)?
            || freshness(&record.fresh_until, record.expires_at.as_deref(), now)? != "fresh"
            || snapshot
                .events
                .iter()
                .any(|event| event.event_id == activation.event_id)
        {
            return Err(InvalidEvidence);
        }
        snapshot.recheck()?;
        log.append_with_writer(activation, &writer)
            .map_err(|_| MemoryPromotionError::Audit)
    }

    /// Host-only explicit revocation of an activated project memory version.
    pub fn revoke_project_memory(
        &self,
        memory_id: &str,
        goal: &GoalContract,
        log: &mut EventLog,
        approval_path: &Path,
        as_of: DateTime<Utc>,
    ) -> Result<u64, MemoryPromotionError> {
        self.invalidate_project_memory(
            memory_id,
            goal,
            log,
            approval_path,
            as_of,
            InvalidationKind::Revoked,
        )
    }

    /// Host-only explicit expiration of an activated project memory version.
    pub fn expire_project_memory(
        &self,
        memory_id: &str,
        goal: &GoalContract,
        log: &mut EventLog,
        approval_path: &Path,
        as_of: DateTime<Utc>,
    ) -> Result<u64, MemoryPromotionError> {
        self.invalidate_project_memory(
            memory_id,
            goal,
            log,
            approval_path,
            as_of,
            InvalidationKind::Expired,
        )
    }

    /// Host-only explicit revocation of one project source event. Memory and
    /// wiki evidence that references this source becomes ineligible; historical
    /// records remain reconstructable. This is an explicit host action, not
    /// automatic source-change detection or revalidation.
    pub fn revoke_project_memory_source(
        &self,
        project_id: &str,
        source_event_id: &str,
        log: &mut EventLog,
        as_of: DateTime<Utc>,
    ) -> Result<u64, MemoryPromotionError> {
        let writer = log.try_scoped_writer().map_err(|_| InvalidEvidence)?;
        log.ensure_memory_capacity(1).map_err(|_| InvalidEvidence)?;
        if project_id.trim().is_empty()
            || source_event_id.trim().is_empty()
            || source_event_id.len() > 512
            || source_event_id.bytes().any(|byte| byte.is_ascii_control())
        {
            return Err(InvalidEvidence);
        }
        let writer_meta = writer.metadata().map_err(|_| InvalidEvidence)?;
        let mut file = AuditParent::open(log.path(), false)
            .map_err(|_| InvalidEvidence)?
            .ok_or(InvalidEvidence)?
            .open_read()
            .map_err(|_| InvalidEvidence)?
            .ok_or(InvalidEvidence)?;
        let read_before = file.metadata().map_err(|_| InvalidEvidence)?;
        if metadata_changed(&writer_meta, &read_before) {
            return Err(InvalidEvidence);
        }
        let events = read_memory_events(&mut file).map_err(|_| InvalidEvidence)?;
        if !log.matches_snapshot(events.len()) {
            return Err(InvalidEvidence);
        }
        let mut matches = events
            .iter()
            .filter(|event| event.event_id == source_event_id);
        let source = matches.next().ok_or(InvalidEvidence)?;
        if matches.next().is_some()
            || source.project_id.as_deref() != Some(project_id)
            || matches!(
                source.event_type.as_str(),
                "verification_revoked" | "memory_source_revoked"
            )
        {
            return Err(InvalidEvidence);
        }
        let source_time = source
            .occurred_at
            .parse::<DateTime<Utc>>()
            .map_err(|_| InvalidEvidence)?;
        if as_of < source_time {
            return Err(InvalidEvidence);
        }
        if events.iter().any(|event| {
            event.project_id.as_deref() == Some(project_id)
                && matches!(
                    event.event_type.as_str(),
                    "verification_revoked" | "memory_source_revoked"
                )
                && (event.aggregate_id == source_event_id
                    || event.payload["source_event_id"] == source_event_id
                    || event.causation_id.as_deref() == Some(source_event_id))
        }) {
            return Err(MemoryPromotionError::Replay);
        }
        let event_id = format!("{source_event_id}:memory_source_revoked");
        if events.iter().any(|event| event.event_id == event_id) {
            return Err(MemoryPromotionError::Replay);
        }
        let mut event = EventEnvelope::new(
            "memory_source",
            event_id,
            "memory_source_revoked",
            source_event_id,
            source_event_id,
            json!({"source_event_id": source_event_id}),
        )
        .map_err(|_| InvalidEvidence)?;
        event.project_id = Some(project_id.into());
        event.causation_id = Some(source_event_id.into());
        // The host supplies the business timestamp; recorded_at remains the
        // actual durable write time generated by EventEnvelope.
        event.occurred_at = as_of.to_rfc3339();
        let read_after = file.metadata().map_err(|_| InvalidEvidence)?;
        let path_file = AuditParent::open(log.path(), false)
            .map_err(|_| InvalidEvidence)?
            .ok_or(InvalidEvidence)?
            .open_read()
            .map_err(|_| InvalidEvidence)?
            .ok_or(InvalidEvidence)?;
        let path_meta = path_file.metadata().map_err(|_| InvalidEvidence)?;
        if metadata_changed(&writer_meta, &read_after) || metadata_changed(&writer_meta, &path_meta)
        {
            return Err(InvalidEvidence);
        }
        log.append_with_writer(event, &writer)
            .map_err(|_| MemoryPromotionError::Audit)
    }

    fn invalidate_project_memory(
        &self,
        memory_id: &str,
        goal: &GoalContract,
        log: &mut EventLog,
        approval_path: &Path,
        as_of: DateTime<Utc>,
        kind: InvalidationKind,
    ) -> Result<u64, MemoryPromotionError> {
        let writer = log.try_scoped_writer().map_err(|_| InvalidEvidence)?;
        log.ensure_memory_capacity(1).map_err(|_| InvalidEvidence)?;
        let snapshot = self.memory_snapshot(log, approval_path)?;
        if !log.matches_snapshot(snapshot.events.len()) {
            return Err(InvalidEvidence);
        }
        let version = current_active_version(&snapshot.events, &goal.project_id, memory_id)?
            .ok_or(InvalidEvidence)?;
        let accepted = snapshot.reconstruct_version(memory_id, version, goal)?;
        let (active, invalidated) = lifecycle(&snapshot.events, &accepted)?;
        let active = active.ok_or(InvalidEvidence)?;
        if invalidated {
            return Err(MemoryPromotionError::Replay);
        }
        let record = materialize(&accepted, &snapshot.events)?;
        check_event(active, activation_event(&accepted, &record)?)?;
        let activated_at = timestamp(active)?;
        if activated_at < timestamp(&accepted.publication)?
            || freshness(
                &record.fresh_until,
                record.expires_at.as_deref(),
                activated_at,
            )? != "fresh"
            || as_of < activated_at
            || as_of < timestamp(&accepted.publication)?
        {
            return Err(InvalidEvidence);
        }
        if kind == InvalidationKind::Expired {
            let expires_at = record
                .expires_at
                .as_deref()
                .ok_or(InvalidEvidence)?
                .parse::<DateTime<Utc>>()
                .map_err(|_| InvalidEvidence)?;
            if as_of < expires_at {
                return Err(InvalidEvidence);
            }
        } else if freshness(&record.fresh_until, record.expires_at.as_deref(), as_of)? == "expired"
        {
            return Err(InvalidEvidence);
        }
        let event_id = if version == 1 {
            format!("{}:{}", record.memory_id, kind.event_type())
        } else {
            format!("{}:v{}:{}", record.memory_id, version, kind.event_type())
        };
        if snapshot
            .events
            .iter()
            .any(|event| event.event_id == event_id)
        {
            return Err(MemoryPromotionError::Replay);
        }
        let mut event = EventEnvelope::new(
            "memory_record",
            event_id,
            kind.event_type(),
            &record.memory_id,
            &accepted.publication.correlation_id,
            json!({"memory_id":record.memory_id, "object_version":version}),
        )
        .map_err(|_| InvalidEvidence)?;
        event
            .project_id
            .clone_from(&accepted.publication.project_id);
        event.causation_id = Some(active.event_id.clone());
        // The host supplies the business timestamp; recorded_at remains the
        // actual durable write time generated by EventEnvelope.
        event.occurred_at = as_of.to_rfc3339();
        snapshot.recheck()?;
        log.append_with_writer(event, &writer)
            .map_err(|_| MemoryPromotionError::Audit)
    }

    pub(crate) fn active_record(
        &self,
        memory_id: &str,
        original_goal: &GoalContract,
        log: &EventLog,
        approval_path: &Path,
        current: &MemoryApplicability,
        as_of: DateTime<Utc>,
    ) -> Result<(Option<MemoryRecord>, &'static str), MemoryPromotionError> {
        let snapshot = self.memory_snapshot(log, approval_path)?;
        if !log.matches_snapshot(snapshot.events.len()) {
            return Err(InvalidEvidence);
        }
        let Some(version) =
            current_active_version(&snapshot.events, &original_goal.project_id, memory_id)?
        else {
            return Ok((None, "inactive"));
        };
        let accepted = snapshot.reconstruct_version(memory_id, version, original_goal)?;
        if version > 1 {
            let parent_version = version - 1;
            let parent_accepted =
                snapshot.reconstruct_version(memory_id, parent_version, original_goal)?;
            let parent_activation = find_event(
                &snapshot.events,
                &activation_event_id(memory_id, parent_version),
            )?;
            let child_activation =
                find_event(&snapshot.events, &activation_event_id(memory_id, version))?;
            let child_sequence = child_activation.sequence_no.ok_or(InvalidEvidence)?;
            validate_parent_evidence(
                &parent_accepted.candidate,
                &parent_accepted.publication,
                parent_activation,
                &snapshot.events,
                Some(child_sequence),
            )?;
        }
        let result = project(&snapshot, &accepted, current, as_of)?;
        snapshot.recheck()?;
        Ok(result)
    }
}

fn project(
    snapshot: &MemorySnapshot,
    accepted: &AcceptedProjectMemory,
    current: &MemoryApplicability,
    as_of: DateTime<Utc>,
) -> Result<(Option<MemoryRecord>, &'static str), MemoryPromotionError> {
    let (active, invalidated) = lifecycle(&snapshot.events, accepted)?;
    let Some(event) = active else {
        return Ok((None, "inactive"));
    };
    let mut record = materialize(accepted, &snapshot.events)?;
    check_event(event, activation_event(accepted, &record)?)?;
    let activated_at = timestamp(event)?;
    if activated_at < timestamp(&accepted.publication)?
        || activated_at > as_of
        || freshness(
            &record.fresh_until,
            record.expires_at.as_deref(),
            activated_at,
        )? != "fresh"
    {
        return Err(InvalidEvidence);
    }
    if invalidated {
        return Ok((None, "invalidated"));
    }
    let status = freshness(&record.fresh_until, record.expires_at.as_deref(), as_of)?;
    if status != "fresh" {
        return Ok((None, status));
    }
    validate_environment(current)?;
    let needed = &record.applicability;
    if needed.project_id != current.project_id
        || (needed.repository_ref.is_some()
            && (needed.repository_ref != current.repository_ref
                || needed.revision_ref != current.revision_ref))
        || !needed.environment_fingerprints.iter().all(|required| {
            let mut found = current.environment_fingerprints.iter().filter(|item| {
                item.kind == required.kind && item.subject_ref == required.subject_ref
            });
            found.next() == Some(required) && found.next().is_none()
        })
    {
        return Ok((None, "environment_changed"));
    }
    record.lifecycle_state = MemoryLifecycle::Active;
    record.updated_at.clone_from(&event.occurred_at);
    Ok((Some(record), "active"))
}

pub(super) fn source_revoked(
    item: &MemoryCandidate,
    events: &[EventEnvelope],
) -> Result<bool, MemoryPromotionError> {
    source_revoked_impl(item, events, None)
}

/// Historical parent-source check: only revocations strictly before the child
/// publication boundary block reconstruction; later revocations keep history.
pub(super) fn source_revoked_before(
    item: &MemoryCandidate,
    events: &[EventEnvelope],
    before_sequence: u64,
) -> Result<bool, MemoryPromotionError> {
    source_revoked_impl(item, events, Some(before_sequence))
}

fn source_revoked_impl(
    item: &MemoryCandidate,
    events: &[EventEnvelope],
    before_sequence: Option<u64>,
) -> Result<bool, MemoryPromotionError> {
    for event in events.iter().filter(|e| {
        matches!(
            e.event_type.as_str(),
            "verification_revoked" | "memory_source_revoked"
        ) && e.project_id.as_ref() == Some(&item.project_id)
    }) {
        for id in &item.source_event_refs {
            if id == &event.aggregate_id
                || event.payload["source_event_id"] == *id
                || event.causation_id.as_ref() == Some(id)
            {
                let source = events
                    .iter()
                    .find(|e| e.event_id == *id)
                    .ok_or(InvalidEvidence)?;
                if event.sequence_no <= source.sequence_no {
                    return Err(InvalidEvidence);
                }
                if let Some(boundary) = before_sequence {
                    if event.sequence_no >= Some(boundary) {
                        continue;
                    }
                }
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// Reconstruct/canonical-check the exact active parent activation against its
/// publication and candidate, then apply the requested source-revocation
/// boundary. `None` means any revoked parent source blocks (pre-publication /
/// pre-activation); `Some(seq)` preserves history for later revocations.
pub(super) fn validate_parent_evidence(
    candidate: &MemoryCandidate,
    publication: &EventEnvelope,
    activation: &EventEnvelope,
    events: &[EventEnvelope],
    before_sequence: Option<u64>,
) -> Result<(), MemoryPromotionError> {
    let accepted = AcceptedProjectMemory {
        candidate: candidate.clone(),
        publication: publication.clone(),
    };
    let record = materialize(&accepted, events)?;
    check_event(activation, activation_event(&accepted, &record)?)?;
    let parent_version = publication_object_version(publication)?;
    let project_id = publication.project_id.as_deref().ok_or(InvalidEvidence)?;
    let memory_id = publication.aggregate_id.as_str();
    let invalidated = match before_sequence {
        Some(boundary) => {
            version_invalidated_before(events, project_id, memory_id, parent_version, boundary)?
        }
        None => version_invalidated(events, project_id, memory_id, parent_version)?,
    };
    if invalidated {
        return Err(InvalidEvidence);
    }
    let revoked = match before_sequence {
        Some(boundary) => source_revoked_before(candidate, events, boundary)?,
        None => source_revoked(candidate, events)?,
    };
    if revoked {
        return Err(InvalidEvidence);
    }
    Ok(())
}

fn lifecycle<'a>(
    events: &'a [EventEnvelope],
    accepted: &AcceptedProjectMemory,
) -> Result<(Option<&'a EventEnvelope>, bool), MemoryPromotionError> {
    let publication = &accepted.publication;
    let id = &publication.aggregate_id;
    let version = publication_object_version(publication)?;
    let mut active = None;
    let mut invalidated = false;
    for event in events {
        let kind = event.event_type.as_str();
        if event.aggregate_id != *id && event.payload["memory_id"] != *id {
            continue;
        }
        if !matches!(
            kind,
            "memory_activated"
                | "memory_revoked"
                | "memory_expired"
                | "memory_superseded"
                | "memory_archived"
                | "memory_stale"
                | "memory_rejected"
        ) {
            continue;
        }
        if event.project_id != publication.project_id
            || event.aggregate_type != "memory_record"
            || event.aggregate_id != *id
            || event.payload["memory_id"] != *id
        {
            return Err(InvalidEvidence);
        }
        let event_version = event
            .payload
            .get("object_version")
            .and_then(serde_json::Value::as_u64)
            .filter(|value| *value > 0)
            .ok_or(InvalidEvidence)?;
        if kind == "memory_activated" {
            if event.event_id != activation_event_id(id, event_version) {
                return Err(InvalidEvidence);
            }
            if event_version < version {
                continue;
            }
            if event.sequence_no <= publication.sequence_no {
                return Err(InvalidEvidence);
            }
            if event_version == version {
                if active.replace(event).is_some() || invalidated {
                    return Err(InvalidEvidence);
                }
            } else {
                invalidated = true;
            }
        } else if event_version == version {
            if event.sequence_no <= publication.sequence_no {
                return Err(InvalidEvidence);
            }
            invalidated = true;
        }
    }
    Ok((
        active,
        invalidated || source_revoked(&accepted.candidate, events)?,
    ))
}

fn activation_event(
    accepted: &AcceptedProjectMemory,
    record: &MemoryRecord,
) -> Result<EventEnvelope, MemoryPromotionError> {
    let publication = &accepted.publication;
    let version = record.object_version;
    let payload = if version == 1 {
        json!({"memory_id":record.memory_id, "object_version":record.object_version,
            "content_digest":record.content_digest, "publication_sequence":publication.sequence_no,
            "candidate_fingerprint":publication.payload["candidate_fingerprint"],
            "lifecycle_state":"active"})
    } else {
        let parent_version = version - 1;
        let parent_publication = publication
            .payload
            .get("parent_publication_event_id")
            .and_then(serde_json::Value::as_str)
            .ok_or(InvalidEvidence)?;
        let parent_activation = publication
            .payload
            .get("parent_activation_event_id")
            .and_then(serde_json::Value::as_str)
            .ok_or(InvalidEvidence)?;
        json!({
            "memory_id": record.memory_id,
            "object_version": version,
            "parent_object_version": parent_version,
            "parent_publication_event_id": parent_publication,
            "parent_activation_event_id": parent_activation,
            "supersedes_object_version": parent_version,
            "publication_event_id": publication.event_id,
            "publication_sequence": publication.sequence_no,
            "content_digest": record.content_digest,
            "candidate_fingerprint": publication.payload["candidate_fingerprint"],
            "lifecycle_state": "active",
        })
    };
    let mut event = EventEnvelope::new(
        "memory_record",
        activation_event_id(&record.memory_id, version),
        "memory_activated",
        &record.memory_id,
        &publication.correlation_id,
        payload,
    )
    .map_err(|_| InvalidEvidence)?;
    event.project_id.clone_from(&publication.project_id);
    event.causation_id = Some(publication.event_id.clone());
    Ok(event)
}

fn materialize(
    accepted: &AcceptedProjectMemory,
    events: &[EventEnvelope],
) -> Result<MemoryRecord, MemoryPromotionError> {
    let item = &accepted.candidate;
    let publication = &accepted.publication;
    let sources = events
        .iter()
        .filter(|e| item.source_event_refs.contains(&e.event_id));
    let mut refs = Vec::new();
    let mut validation = None;
    for event in sources {
        // Validation must follow every observation it attests to.
        if validation.is_some() {
            return Err(InvalidEvidence);
        }
        let relation = match event.event_type.as_str() {
            "tool_call_failed" => MemoryEvidenceRelation::Origin,
            "verification_completed"
                if event.aggregate_type == "verification"
                    && event.payload["status"] == "passed" =>
            {
                if event.payload.get("memory_validation").is_some() {
                    validation = Some(event);
                }
                MemoryEvidenceRelation::Support
            }
            _ => return Err(InvalidEvidence),
        };
        refs.push(MemorySourceEventRef {
            event_id: event.event_id.clone(),
            relation,
        });
    }
    let source = validation.ok_or(InvalidEvidence)?;
    let review = events
        .iter()
        .find(|e| publication.payload["review_event_id"] == e.event_id)
        .ok_or(InvalidEvidence)?;
    if source.producer != "steerbox-runtime"
        || source.aggregate_id != item.candidate_id
        || item.source_event_refs.last() != Some(&source.event_id)
        || source.redaction_class != "summary"
        || timestamp(source)? > timestamp(review)?
    {
        return Err(InvalidEvidence);
    }
    let raw = &source.payload["memory_validation"];
    let proof: Validation = serde_json::from_value(raw.clone()).map_err(|_| InvalidEvidence)?;
    validate_environment(&proof.applicability)?;
    if proof.schema_version != 1
        || proof.candidate_fingerprint != item.fingerprint().map_err(|_| InvalidEvidence)?
        || !raw.is_object()
        || !raw["applicability"].is_object()
    {
        return Err(InvalidEvidence);
    }
    let record = MemoryRecord {
        memory_id: publication.aggregate_id.clone(),
        schema_version: 1,
        object_version: publication_object_version(publication)?,
        memory_type: MemoryRecordType::Episodic,
        scope: MemoryRecordScope::Project,
        portfolio_id: None,
        project_id: item.project_id.clone(),
        source_project_id: None,
        target_project_id: None,
        goal_id: None,
        task_id: None,
        task_run_id: None,
        title: "Verified project observation".into(),
        content_ref: MemoryContentRef::RedactedSummary {
            value: item.claim_summary.clone(),
        },
        content_digest: proof.content_digest,
        source_event_refs: refs,
        source_artifact_refs: vec![],
        provenance: MemoryRecordProvenance {
            producer: source.producer.clone(),
            source_kind: MemorySourceKind::VerificationResult,
            observed_at: source.occurred_at.clone(),
            validation_event_id: source.event_id.clone(),
        },
        confidence: match item.confidence {
            MemoryConfidence::Low => MemoryRecordConfidence::Low,
            MemoryConfidence::Medium => MemoryRecordConfidence::Medium,
            MemoryConfidence::High => MemoryRecordConfidence::High,
        },
        applicability: proof.applicability,
        visibility: MemoryVisibility::ProjectOnly,
        lifecycle_state: MemoryLifecycle::Accepted,
        supersedes_memory_id: None,
        expires_at: proof.expires_at,
        validated_at: source.occurred_at.clone(),
        fresh_until: proof.fresh_until,
        created_at: publication.occurred_at.clone(),
        updated_at: publication.occurred_at.clone(),
    };
    record.validate().map_err(|_| InvalidEvidence)?;
    Ok(record)
}

fn freshness(
    fresh_until: &str,
    expires_at: Option<&str>,
    now: DateTime<Utc>,
) -> Result<&'static str, MemoryPromotionError> {
    let parse = |s: &str| s.parse::<DateTime<Utc>>().map_err(|_| InvalidEvidence);
    if let Some(expires) = expires_at {
        if now >= parse(expires)? {
            return Ok("expired");
        }
    }
    Ok(if now >= parse(fresh_until)? {
        "stale"
    } else {
        "fresh"
    })
}

#[test]
fn freshness_uses_exclusive_utc_deadlines() {
    let fresh = "2026-12-18T10:00:00Z";
    let expires = "2026-12-18T12:00:00Z";
    let at = |s: &str| freshness(fresh, Some(expires), s.parse().unwrap()).unwrap();
    assert_eq!(at("2026-12-18T09:59:59.999999999Z"), "fresh");
    assert_eq!(at(fresh), "stale");
    assert_eq!(at(expires), "expired");
    assert_eq!(
        freshness(fresh, None, expires.parse().unwrap()).unwrap(),
        "stale"
    );
}
