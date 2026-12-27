use super::activation::validate_environment;
use super::reconstruction::timestamp;
use super::*;
use crate::audit_store::AuditParent;
use crate::memory::{MemoryCandidateState, MemoryScope};
use crate::memory_record::MemoryApplicability;
use crate::recovery_input::read_memory_events;
use std::collections::HashSet;
use MemoryPromotionError::InvalidEvidence;

impl MemoryStore {
    /// Trusted host only, after independent verification. The last source ID
    /// names this new event; recording it neither approves nor publishes memory.
    pub fn record_project_validation(
        &self,
        log: &mut EventLog,
        candidate: &MemoryCandidate,
        applicability: &MemoryApplicability,
        fresh_until: DateTime<Utc>,
        expires_at: Option<DateTime<Utc>>,
    ) -> Result<u64, MemoryPromotionError> {
        candidate.validate().map_err(|_| InvalidEvidence)?;
        if candidate.scope != MemoryScope::Project
            || candidate.project_id != applicability.project_id
            || !matches!(
                candidate.lifecycle_state,
                MemoryCandidateState::New | MemoryCandidateState::Reviewing
            )
        {
            return Err(MemoryPromotionError::InvalidScope);
        }
        validate_environment(applicability)?;
        let refs = &candidate.source_event_refs;
        if refs.iter().any(|id| id.trim() != id) {
            return Err(InvalidEvidence);
        }
        let (id, prior) = refs.split_last().ok_or(InvalidEvidence)?;
        let writer = log.try_scoped_writer().map_err(|_| InvalidEvidence)?;
        log.ensure_memory_capacity(1).map_err(|_| InvalidEvidence)?;
        let mut file = AuditParent::open(log.path(), false)
            .map_err(|_| InvalidEvidence)?
            .ok_or(InvalidEvidence)?
            .open_read()
            .map_err(|_| InvalidEvidence)?
            .ok_or(InvalidEvidence)?;
        let events = read_memory_events(&mut file).map_err(|_| InvalidEvidence)?;
        if !log.matches_snapshot(events.len()) {
            return Err(InvalidEvidence);
        }
        let mut pending: HashSet<_> = prior.iter().collect();
        for source in &events {
            if source.event_id == *id {
                return Err(MemoryPromotionError::Replay);
            }
            if !pending.remove(&source.event_id) {
                continue;
            }
            let passed = source.event_type == "verification_completed"
                && source.aggregate_type == "verification"
                && source.payload["status"] == "passed";
            if source.project_id.as_deref() != Some(candidate.project_id.as_str())
                || (source.event_type != "tool_call_failed" && !passed)
                || source.payload.get("memory_validation").is_some()
            {
                return Err(InvalidEvidence);
            }
        }
        if !pending.is_empty() || super::activation::source_revoked(candidate, &events)? {
            return Err(InvalidEvidence);
        }

        let digest = Sha256::digest(candidate.claim_summary.as_bytes());
        let mut event = EventEnvelope::new(
            "verification",
            id,
            "verification_completed",
            &candidate.candidate_id,
            id,
            json!({"status": "passed", "memory_validation": {
                "schema_version": 1,
                "candidate_fingerprint": candidate.fingerprint().map_err(|_| InvalidEvidence)?,
                "content_digest": format!("sha256:{digest:x}"),
                "applicability": applicability,
                "fresh_until": fresh_until,
                "expires_at": expires_at,
            }}),
        )
        .map_err(|_| InvalidEvidence)?;
        if fresh_until <= timestamp(&event)? || expires_at.is_some_and(|end| end < fresh_until) {
            return Err(InvalidEvidence);
        }
        event.project_id = Some(candidate.project_id.clone());
        log.append_with_writer(event, &writer)
            .map_err(|_| MemoryPromotionError::Audit)
    }
}
