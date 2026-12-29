use super::*;
use crate::{domain::EventEnvelope, event_log::EventLog, memory::MemoryQuery};
use serde_json::json;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WikiPublication {
    pub page: WikiPage,
    pub revision: WikiRevision,
    pub packs: Vec<EvidencePack>,
}

pub enum WikiSourceState<'a> {
    Current {
        project_id: &'a str,
        source: &'a EvidenceSource,
    },
    Revoked,
    Unavailable,
}

/// Trusted host boundary, not request data. Supply a consistent, authenticated
/// snapshot of current publications and independently resolved sources. Deny
/// reads without policy approval; never derive approval from page metadata.
pub trait WikiReadHost {
    fn authorized_scope(&self, topic_key: &str) -> Option<&MemoryQuery>;
    fn publications(&self) -> &[WikiPublication];
    fn now_utc(&self) -> chrono::DateTime<chrono::Utc>;
    fn source(&self, project_id: &str, source_ref: &str) -> WikiSourceState<'_>;
}

pub struct WikiCitation<'a> {
    pub evidence_pack_id: &'a str,
    pub evidence_digest: &'a str,
    pub source: &'a EvidenceSource,
}

/// No execution or model-use grant. Claim summaries are present only for a
/// current page; original page and evidence bodies are never included.
pub struct WikiHit<'a> {
    pub wiki_page_id: &'a str,
    pub revision_id: &'a str,
    pub object_version: u64,
    pub citations: BTreeMap<&'a str, WikiCitation<'a>>,
    pub claims: Option<&'a [WikiClaim]>,
}

/// Trusted controller identity attached to a revalidation/stale event. The
/// direct host query leaves these fields and payload references absent.
pub(crate) struct WikiRetrievalBinding<'a> {
    pub(crate) loop_run_id: &'a str,
    pub(crate) task_run_id: &'a str,
    pub(crate) goal_id: &'a str,
    pub(crate) task_id: &'a str,
    pub(crate) attempt_id: Option<&'a str>,
    pub(crate) retrieval_id: &'a str,
    pub(crate) policy_event_id: &'a str,
}

/// Exact topic lookup. Missing, out-of-scope and revoked sources yield no hit.
/// Do not choose between conflicting publications by input order.
pub fn query_project_wiki<'a>(
    host: &'a impl WikiReadHost,
    log: &mut EventLog,
    topic_key: &str,
) -> Result<Option<WikiHit<'a>>, WikiError> {
    id(topic_key)?;
    let scope = host.authorized_scope(topic_key).ok_or(Invalid)?;
    query_project_wiki_with_scope(host, log, topic_key, scope, None)
}

/// Trusted-host controller bridge: reuse the already validated scope instead of
/// asking a mutable host for a second authorization decision.
pub(crate) fn query_project_wiki_with_scope<'a>(
    host: &'a impl WikiReadHost,
    log: &mut EventLog,
    topic_key: &str,
    scope: &MemoryQuery,
    binding: Option<&WikiRetrievalBinding<'_>>,
) -> Result<Option<WikiHit<'a>>, WikiError> {
    id(topic_key)?;
    id(&scope.project_id)?;
    if scope.task_id.is_some() && scope.goal_id.is_none() {
        return Err(Invalid);
    }
    for value in [&scope.goal_id, &scope.task_id].into_iter().flatten() {
        id(value)?;
    }
    let mut matches = host.publications().iter().filter(|entry| {
        let page = &entry.page;
        page.scope == MemoryRecordScope::Project
            && page.project_id == scope.project_id
            && page.topic_key == topic_key
            && (page.goal_id.is_none() || page.goal_id == scope.goal_id)
            && (page.task_id.is_none() || page.task_id == scope.task_id)
            && page.lifecycle_state == WikiLifecycle::Published
            && entry.revision.publish_decision == WikiDecision::Published
    });
    let Some(entry) = matches.next() else {
        return Ok(None);
    };
    if matches.next().is_some() {
        return Err(Invalid);
    }
    let WikiPublication {
        page,
        revision,
        packs,
    } = entry;
    page.validate(revision, packs)?;

    let writer = log.try_scoped_writer().map_err(|_| Invalid)?;
    log.ensure_memory_capacity(1).map_err(|_| Invalid)?;
    let events = EventLog::read_existing(log.path()).map_err(|_| Invalid)?;
    if !log.matches_snapshot(events.len()) {
        return Err(Invalid);
    }
    let now = host.now_utc();
    if now < time(&page.updated_at)? {
        return Err(Invalid);
    }
    let expired = page
        .expires_at
        .as_deref()
        .map(time)
        .transpose()?
        .is_some_and(|end| now >= end);
    let low = page.confidence == MemoryRecordConfidence::Low
        || packs
            .iter()
            .any(|p| p.source_trust == MemoryRecordConfidence::Low);
    let failure = source_failure(host, entry, &events);
    let current = failure.is_none() && !expired && !low;
    let reason = failure.unwrap_or(if expired {
        "expired"
    } else if low {
        "low_confidence"
    } else {
        "current"
    });
    let event_id = format!("wiki:query:{}", events.len() + 1);
    if events.iter().any(|e| e.event_id == event_id) {
        return Err(Invalid);
    }
    let mut payload = json!({
        "revision_id": revision.revision_id,
        "object_version": page.object_version,
        "reason": reason,
        "evidence_pack_ids": revision.evidence_pack_ids,
        "source_refs": revision.source_refs,
    });
    if let Some(binding) = binding {
        payload["retrieval_id"] = json!(binding.retrieval_id);
        payload["policy_event_id"] = json!(binding.policy_event_id);
        payload["page_goal_id"] = json!(page.goal_id);
        payload["page_task_id"] = json!(page.task_id);
    }
    let mut event = EventEnvelope::new(
        "wiki_page",
        &event_id,
        if current {
            "wiki_page_revalidated"
        } else {
            "wiki_page_staled"
        },
        &page.wiki_page_id,
        &event_id,
        payload,
    )
    .map_err(|_| Invalid)?;
    event.project_id = Some(page.project_id.clone());
    if let Some(binding) = binding {
        // Recovery identity compares a run-bound event with the current loop,
        // which requires the controller's goal, not the page's optional scope.
        event.goal_id = Some(binding.goal_id.to_owned());
        event.task_id = Some(binding.task_id.to_owned());
        event.loop_run_id = Some(binding.loop_run_id.to_owned());
        event.task_run_id = Some(binding.task_run_id.to_owned());
        event.attempt_id = binding.attempt_id.map(str::to_owned);
        event.correlation_id = binding.loop_run_id.to_owned();
    } else {
        event.goal_id = page.goal_id.clone();
        event.task_id = page.task_id.clone();
    }
    event.occurred_at = now.to_rfc3339();
    log.append_with_writer(event, &writer)
        .map_err(|_| WikiError::AuditWriteUncertain)?;

    if failure.is_some() {
        return Ok(None);
    }
    Ok(Some(hit(entry, current)))
}

fn hit(entry: &WikiPublication, current: bool) -> WikiHit<'_> {
    let WikiPublication {
        page,
        revision,
        packs,
    } = entry;
    let mut citations = BTreeMap::new();
    for pack in packs {
        for source in &pack.sources {
            citations.insert(
                source.source_ref.as_str(),
                WikiCitation {
                    evidence_pack_id: &pack.evidence_pack_id,
                    evidence_digest: &revision.evidence_digests[&pack.evidence_pack_id],
                    source,
                },
            );
        }
    }
    WikiHit {
        wiki_page_id: &page.wiki_page_id,
        revision_id: &revision.revision_id,
        object_version: page.object_version,
        citations,
        claims: current.then_some(revision.structured_claims.as_slice()),
    }
}

fn source_failure(
    host: &impl WikiReadHost,
    entry: &WikiPublication,
    events: &[EventEnvelope],
) -> Option<&'static str> {
    let project = entry.page.project_id.as_str();
    let sources: HashSet<_> = entry
        .revision
        .source_refs
        .iter()
        .filter_map(|s| s.strip_prefix("event:"))
        .collect();
    for event in events
        .iter()
        .filter(|e| e.project_id.as_deref() == Some(project))
    {
        match event.event_type.as_str() {
            "wiki_page_revoked" if event.aggregate_id == entry.page.wiki_page_id => {
                return Some("page_revoked");
            }
            "verification_revoked" | "memory_source_revoked"
                if [
                    Some(event.aggregate_id.as_str()),
                    event.causation_id.as_deref(),
                    event.payload["source_event_id"].as_str(),
                ]
                .into_iter()
                .flatten()
                .any(|id| sources.contains(id)) =>
            {
                return Some("source_revoked");
            }
            _ => {}
        }
    }
    for expected in entry.packs.iter().flat_map(|pack| &pack.sources) {
        match host.source(project, &expected.source_ref) {
            WikiSourceState::Current { project_id, source }
                if project_id == project && source == expected => {}
            WikiSourceState::Current { .. } => return Some("source_changed"),
            WikiSourceState::Revoked => return Some("source_revoked"),
            WikiSourceState::Unavailable => return Some("source_unavailable"),
        }
    }
    None
}
