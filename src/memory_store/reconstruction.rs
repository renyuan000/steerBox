use super::activation;
use super::*;
use crate::approval_contract::ApprovalRecord;
use std::path::Path;

use MemoryPromotionError::InvalidEvidence;

/// Historical acceptance only. The candidate retains its original lifecycle state.
#[derive(Debug)]
pub struct AcceptedProjectMemory {
    pub candidate: MemoryCandidate,
    pub publication: EventEnvelope,
}

impl MemoryStore {
    /// Trusted host only. Supply the original goal and a stable project snapshot.
    /// Reading the approval journal directly avoids creating ApprovalStore lock files.
    pub fn reconstruct_project_memory(
        &self,
        memory_id: &str,
        goal: &GoalContract,
        log: &EventLog,
        approval_path: &Path,
    ) -> Result<AcceptedProjectMemory, MemoryPromotionError> {
        let snapshot = self.memory_snapshot(log, approval_path)?;
        let accepted = snapshot.reconstruct(memory_id, goal)?;
        snapshot.recheck()?;
        Ok(accepted)
    }

    /// Explicit historical version reconstruction. v1 remains the existing
    /// path; v2+ validates the exact parent chain and independent evidence.
    pub fn reconstruct_project_memory_version(
        &self,
        memory_id: &str,
        object_version: u64,
        goal: &GoalContract,
        log: &EventLog,
        approval_path: &Path,
    ) -> Result<AcceptedProjectMemory, MemoryPromotionError> {
        let snapshot = self.memory_snapshot(log, approval_path)?;
        let accepted = snapshot.reconstruct_version(memory_id, object_version, goal)?;
        snapshot.recheck()?;
        Ok(accepted)
    }

    pub(super) fn reconstruct_snapshot(
        memory_id: &str,
        goal: &GoalContract,
        events: &[EventEnvelope],
        candidates: &[MemoryCandidate],
        approvals: &[ApprovalRecord],
    ) -> Result<AcceptedProjectMemory, MemoryPromotionError> {
        let publication = unique_event(events, &format!("{memory_id}:memory_promoted"))?;
        let intent = unique_event(events, &format!("{memory_id}:memory_promotion_requested"))?;
        let field = |key: &str| publication.payload[key].as_str().ok_or(InvalidEvidence);
        let promotion = ProjectMemoryPromotion {
            promotion_id: memory_id,
            candidate_id: field("candidate_id")?,
            review_id: field("review_event_id")?,
            approval_request_id: field("approval_request_id")?,
        };
        let review = unique_event(events, promotion.review_id)?;
        let policy = unique_event(events, field("policy_event_id")?)?;
        let request = PolicyRequest {
            project_id: goal.project_id.clone(),
            goal_id: goal.goal_id.clone(),
            human_steering_mode: goal.human_steering_mode,
            tool_id: PROJECT_MEMORY_PROMOTION_TOOL.into(),
            policy_event_id: policy.event_id.clone(),
            correlation_id: intent.correlation_id.clone(),
            task_run_id: intent.task_run_id.clone().ok_or(InvalidEvidence)?,
            loop_run_id: intent.loop_run_id.clone().ok_or(InvalidEvidence)?,
            step_id: intent.step_id.clone().ok_or(InvalidEvidence)?,
        };
        Self::validate_promotion_scope(&promotion, goal, &request)?;
        // The publisher constructs both memory envelopes before recording policy.
        // Sequence numbers reflect append order, timestamps reflect construction.
        if !(review.sequence_no < policy.sequence_no
            && policy.sequence_no < intent.sequence_no
            && intent.sequence_no < publication.sequence_no)
            || timestamp(intent)? > timestamp(publication)?
            || timestamp(publication)? > timestamp(policy)?
        {
            return Err(InvalidEvidence);
        }
        for other in events.iter().filter(|e| {
            e.project_id.as_ref() == Some(&goal.project_id)
                && e.event_id != publication.event_id
                && e.event_id != intent.event_id
                && e.payload
                    .get("object_version")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(1)
                    == 1
                && matches!(
                    e.event_type.as_str(),
                    "memory_promoted" | "memory_promotion_requested"
                )
        }) {
            if other.aggregate_id == memory_id
                || other.payload["promotion_id"] == memory_id
                || other.payload["memory_id"] == memory_id
                || other.payload["policy_event_id"] == policy.event_id
                || other.payload["approval_request_id"] == promotion.approval_request_id
                || other.causation_id.as_ref() == Some(&policy.event_id)
                || other.causation_id.as_ref() == Some(&intent.event_id)
                || (other.event_type == "memory_promoted"
                    && other.payload["candidate_id"] == promotion.candidate_id)
            {
                return Err(InvalidEvidence);
            }
        }

        let mut candidates = candidates
            .iter()
            .filter(|item| item.candidate_id == promotion.candidate_id);
        let candidate = candidates
            .next()
            .ok_or(MemoryPromotionError::CandidateNotFound)?;
        if candidates.next().is_some() {
            return Err(InvalidEvidence);
        }
        let (fingerprint, sequence, capability) =
            Self::review_binding(candidate, &promotion, goal, &request, events)?;
        if Some(sequence) != review.sequence_no || review.redaction_class != "summary" {
            return Err(InvalidEvidence);
        }
        let (expected_intent, expected_publication) = Self::promotion_events(
            &promotion,
            goal,
            &request,
            &fingerprint,
            sequence,
            &capability,
        )?;
        check_event(intent, expected_intent)?;
        check_event(publication, expected_publication)?;
        check_policy(policy, goal, &request)?;
        check_approval(
            approvals, &promotion, &request, capability, review, intent, policy,
        )?;
        Ok(AcceptedProjectMemory {
            candidate: candidate.clone(),
            publication: publication.clone(),
        })
    }
    pub(super) fn reconstruct_snapshot_version(
        memory_id: &str,
        object_version: u64,
        goal: &GoalContract,
        events: &[EventEnvelope],
        candidates: &[MemoryCandidate],
        approvals: &[ApprovalRecord],
    ) -> Result<AcceptedProjectMemory, MemoryPromotionError> {
        if object_version == 1 {
            return Self::reconstruct_snapshot(memory_id, goal, events, candidates, approvals);
        }
        if object_version < 2 {
            return Err(InvalidEvidence);
        }
        let publication_id = publication_event_id(memory_id, object_version);
        let intent_id = intent_event_id(memory_id, object_version);
        let publication = unique_event(events, &publication_id)?;
        let intent = unique_event(events, &intent_id)?;
        let field = |key: &str| publication.payload[key].as_str().ok_or(InvalidEvidence);
        let promotion = ProjectMemoryPromotion {
            promotion_id: field("promotion_id")?,
            candidate_id: field("candidate_id")?,
            review_id: field("review_event_id")?,
            approval_request_id: field("approval_request_id")?,
        };
        let parent_version = object_version - 1;
        if publication.project_id.as_deref() != Some(goal.project_id.as_str())
            || publication.aggregate_type != "memory_record"
            || publication.aggregate_id != memory_id
            || publication
                .payload
                .get("memory_id")
                .and_then(serde_json::Value::as_str)
                != Some(memory_id)
            || publication
                .payload
                .get("object_version")
                .and_then(serde_json::Value::as_u64)
                != Some(object_version)
            || publication
                .payload
                .get("parent_object_version")
                .and_then(serde_json::Value::as_u64)
                != Some(parent_version)
        {
            return Err(InvalidEvidence);
        }
        let parent_refs = parent_version_refs(events, &goal.project_id, memory_id, object_version)?;
        if publication
            .payload
            .get("parent_publication_event_id")
            .and_then(serde_json::Value::as_str)
            != Some(parent_refs.0.as_str())
            || publication
                .payload
                .get("parent_activation_event_id")
                .and_then(serde_json::Value::as_str)
                != Some(parent_refs.1.as_str())
        {
            return Err(InvalidEvidence);
        }
        let parent_activation = unique_event(events, &parent_refs.1)?;
        let publication_sequence = publication.sequence_no.ok_or(InvalidEvidence)?;
        if parent_activation.sequence_no >= Some(publication_sequence) {
            return Err(InvalidEvidence);
        }
        let parent_accepted = Self::reconstruct_snapshot_version(
            memory_id,
            parent_version,
            goal,
            events,
            candidates,
            approvals,
        )?;
        activation::validate_parent_evidence(
            &parent_accepted.candidate,
            &parent_accepted.publication,
            parent_activation,
            events,
            Some(publication_sequence),
        )?;
        for event in events {
            if event.event_type == "memory_promoted"
                && event.project_id.as_deref() == Some(goal.project_id.as_str())
                && event
                    .payload
                    .get("memory_id")
                    .and_then(serde_json::Value::as_str)
                    == Some(memory_id)
                && event
                    .payload
                    .get("object_version")
                    .and_then(serde_json::Value::as_u64)
                    == Some(object_version)
                && event.event_id != publication.event_id
            {
                return Err(InvalidEvidence);
            }
        }
        let review = unique_event(events, promotion.review_id)?;
        let policy = unique_event(events, field("policy_event_id")?)?;
        let request = PolicyRequest {
            project_id: goal.project_id.clone(),
            goal_id: goal.goal_id.clone(),
            human_steering_mode: goal.human_steering_mode,
            tool_id: PROJECT_MEMORY_PROMOTION_TOOL.into(),
            policy_event_id: policy.event_id.clone(),
            correlation_id: intent.correlation_id.clone(),
            task_run_id: intent.task_run_id.clone().ok_or(InvalidEvidence)?,
            loop_run_id: intent.loop_run_id.clone().ok_or(InvalidEvidence)?,
            step_id: intent.step_id.clone().ok_or(InvalidEvidence)?,
        };
        Self::validate_promotion_scope(&promotion, goal, &request)?;
        let parent_activation_sequence = parent_activation.sequence_no.ok_or(InvalidEvidence)?;
        if !(review.sequence_no < policy.sequence_no
            && policy.sequence_no < intent.sequence_no
            && intent.sequence_no < publication.sequence_no)
            || parent_activation_sequence >= policy.sequence_no.ok_or(InvalidEvidence)?
            || parent_activation_sequence >= intent.sequence_no.ok_or(InvalidEvidence)?
            || timestamp(intent)? > timestamp(publication)?
            || timestamp(publication)? > timestamp(policy)?
        {
            return Err(InvalidEvidence);
        }
        for other in events.iter().filter(|e| {
            e.project_id.as_ref() == Some(&goal.project_id)
                && e.event_id != publication.event_id
                && e.event_id != intent.event_id
                && matches!(
                    e.event_type.as_str(),
                    "memory_promoted" | "memory_promotion_requested"
                )
        }) {
            if other.payload["policy_event_id"] == policy.event_id
                || other.payload["approval_request_id"] == promotion.approval_request_id
                || other.causation_id.as_ref() == Some(&policy.event_id)
                || other.causation_id.as_ref() == Some(&intent.event_id)
                || (other.event_type == "memory_promoted"
                    && other.payload["candidate_id"] == promotion.candidate_id)
            {
                return Err(InvalidEvidence);
            }
        }
        let mut candidates = candidates
            .iter()
            .filter(|item| item.candidate_id == promotion.candidate_id);
        let candidate = candidates
            .next()
            .ok_or(MemoryPromotionError::CandidateNotFound)?;
        if candidates.next().is_some() {
            return Err(InvalidEvidence);
        }
        if activation::source_revoked_before(candidate, events, publication_sequence)? {
            return Err(InvalidEvidence);
        }
        let version_promotion = ProjectMemoryVersionPromotion {
            memory_id,
            object_version,
            promotion_id: promotion.promotion_id,
            candidate_id: promotion.candidate_id,
            review_id: promotion.review_id,
            approval_request_id: promotion.approval_request_id,
        };
        let (fingerprint, sequence, capability) = Self::version_review_binding(
            candidate,
            &version_promotion,
            goal,
            &request,
            events,
            &parent_refs.0,
            &parent_refs.1,
        )?;
        if Some(sequence) != review.sequence_no || review.redaction_class != "summary" {
            return Err(InvalidEvidence);
        }
        let binding = VersionPromotionBinding {
            fingerprint,
            review_sequence: sequence,
            capability: capability.clone(),
            parent_publication_event_id: parent_refs.0,
            parent_activation_event_id: parent_refs.1,
        };
        let (expected_intent, expected_publication) = Self::version_promotion_events(
            &version_promotion,
            goal,
            &request,
            &binding,
            &capability,
        )?;
        check_event(intent, expected_intent)?;
        check_event(publication, expected_publication)?;
        check_policy(policy, goal, &request)?;
        check_approval(
            approvals, &promotion, &request, capability, review, intent, policy,
        )?;
        Ok(AcceptedProjectMemory {
            candidate: candidate.clone(),
            publication: publication.clone(),
        })
    }
    /// Validate a parent publication against its candidate/review/policy chain
    /// without requiring the approval ledger (used by prepare, which has no
    /// approval path). Promote additionally reconstructs the parent with the
    /// complete approval chain before consuming the child approval.
    pub(super) fn validate_parent_publication_chain(
        candidate: &MemoryCandidate,
        publication: &EventEnvelope,
        goal: &GoalContract,
        events: &[EventEnvelope],
    ) -> Result<(), MemoryPromotionError> {
        if publication.event_type != "memory_promoted"
            || publication.project_id.as_deref() != Some(goal.project_id.as_str())
            || publication.aggregate_type != "memory_record"
            || candidate.project_id != goal.project_id
        {
            return Err(InvalidEvidence);
        }
        let memory_id = publication.aggregate_id.as_str();
        let version = publication_object_version(publication)?;
        if publication.event_id != publication_event_id(memory_id, version) {
            return Err(InvalidEvidence);
        }
        let field = |key: &str| publication.payload[key].as_str().ok_or(InvalidEvidence);
        let promotion = ProjectMemoryPromotion {
            promotion_id: field("promotion_id")?,
            candidate_id: field("candidate_id")?,
            review_id: field("review_event_id")?,
            approval_request_id: field("approval_request_id")?,
        };
        if promotion.candidate_id != candidate.candidate_id {
            return Err(InvalidEvidence);
        }
        let intent = unique_event(events, &intent_event_id(memory_id, version))?;
        let review = unique_event(events, promotion.review_id)?;
        let policy = unique_event(events, field("policy_event_id")?)?;
        let request = PolicyRequest {
            project_id: goal.project_id.clone(),
            goal_id: goal.goal_id.clone(),
            human_steering_mode: goal.human_steering_mode,
            tool_id: PROJECT_MEMORY_PROMOTION_TOOL.into(),
            policy_event_id: policy.event_id.clone(),
            correlation_id: intent.correlation_id.clone(),
            task_run_id: intent.task_run_id.clone().ok_or(InvalidEvidence)?,
            loop_run_id: intent.loop_run_id.clone().ok_or(InvalidEvidence)?,
            step_id: intent.step_id.clone().ok_or(InvalidEvidence)?,
        };
        Self::validate_promotion_scope(&promotion, goal, &request)?;
        if !(review.sequence_no < policy.sequence_no
            && policy.sequence_no < intent.sequence_no
            && intent.sequence_no < publication.sequence_no)
            || timestamp(intent)? > timestamp(publication)?
            || timestamp(publication)? > timestamp(policy)?
        {
            return Err(InvalidEvidence);
        }
        if version == 1 {
            let (fingerprint, sequence, capability) =
                Self::review_binding(candidate, &promotion, goal, &request, events)?;
            if Some(sequence) != review.sequence_no || review.redaction_class != "summary" {
                return Err(InvalidEvidence);
            }
            let (expected_intent, expected_publication) = Self::promotion_events(
                &promotion,
                goal,
                &request,
                &fingerprint,
                sequence,
                &capability,
            )?;
            check_event(intent, expected_intent)?;
            check_event(publication, expected_publication)?;
        } else {
            let parent_refs = parent_version_refs(events, &goal.project_id, memory_id, version)?;
            if publication
                .payload
                .get("parent_publication_event_id")
                .and_then(serde_json::Value::as_str)
                != Some(parent_refs.0.as_str())
                || publication
                    .payload
                    .get("parent_activation_event_id")
                    .and_then(serde_json::Value::as_str)
                    != Some(parent_refs.1.as_str())
            {
                return Err(InvalidEvidence);
            }
            let version_promotion = ProjectMemoryVersionPromotion {
                memory_id,
                object_version: version,
                promotion_id: promotion.promotion_id,
                candidate_id: promotion.candidate_id,
                review_id: promotion.review_id,
                approval_request_id: promotion.approval_request_id,
            };
            let (fingerprint, sequence, capability) = Self::version_review_binding(
                candidate,
                &version_promotion,
                goal,
                &request,
                events,
                &parent_refs.0,
                &parent_refs.1,
            )?;
            if Some(sequence) != review.sequence_no || review.redaction_class != "summary" {
                return Err(InvalidEvidence);
            }
            let binding = VersionPromotionBinding {
                fingerprint,
                review_sequence: sequence,
                capability: capability.clone(),
                parent_publication_event_id: parent_refs.0,
                parent_activation_event_id: parent_refs.1,
            };
            let (expected_intent, expected_publication) = Self::version_promotion_events(
                &version_promotion,
                goal,
                &request,
                &binding,
                &capability,
            )?;
            check_event(intent, expected_intent)?;
            check_event(publication, expected_publication)?;
        }
        check_policy(policy, goal, &request)?;
        Ok(())
    }
}

fn unique_event<'a>(
    events: &'a [EventEnvelope],
    id: &str,
) -> Result<&'a EventEnvelope, MemoryPromotionError> {
    let mut matches = events.iter().filter(|event| event.event_id == id);
    let event = matches.next().ok_or(InvalidEvidence)?;
    if matches.next().is_some() {
        return Err(InvalidEvidence);
    }
    Ok(event)
}

pub(super) fn check_event(
    actual: &EventEnvelope,
    mut expected: EventEnvelope,
) -> Result<(), MemoryPromotionError> {
    expected.sequence_no = actual.sequence_no;
    expected.occurred_at.clone_from(&actual.occurred_at);
    expected.recorded_at.clone_from(&actual.recorded_at);
    if actual != &expected {
        return Err(InvalidEvidence);
    }
    timestamp(actual)?;
    Ok(())
}

pub(super) fn timestamp(event: &EventEnvelope) -> Result<DateTime<Utc>, MemoryPromotionError> {
    if event.recorded_at != event.occurred_at {
        return Err(InvalidEvidence);
    }
    event.recorded_at.parse().map_err(|_| InvalidEvidence)
}

fn check_policy(
    event: &EventEnvelope,
    goal: &GoalContract,
    request: &PolicyRequest,
) -> Result<(), MemoryPromotionError> {
    let registry = ToolRegistry::project_memory_promotion().map_err(|_| InvalidEvidence)?;
    let result = PolicyGate::new().evaluate(&registry, goal, request);
    if result.decision != PolicyDecision::RequireHumanApproval {
        return Err(MemoryPromotionError::PolicyDenied);
    }
    let mut expected = EventEnvelope::new(
        "policy",
        &request.policy_event_id,
        "policy_decision",
        &request.tool_id,
        &request.correlation_id,
        json!(result),
    )
    .map_err(|_| InvalidEvidence)?;
    expected.project_id = Some(request.project_id.clone());
    expected.goal_id = Some(request.goal_id.clone());
    expected.task_run_id = Some(request.task_run_id.clone());
    expected.loop_run_id = Some(request.loop_run_id.clone());
    expected.step_id = Some(request.step_id.clone());
    check_event(event, expected)
}

fn check_approval(
    records: &[ApprovalRecord],
    promotion: &ProjectMemoryPromotion<'_>,
    request: &PolicyRequest,
    capability: String,
    review: &EventEnvelope,
    intent: &EventEnvelope,
    policy: &EventEnvelope,
) -> Result<(), MemoryPromotionError> {
    let chain: Vec<_> = records
        .iter()
        .filter(|r| r.request.request_id == promotion.approval_request_id)
        .collect();
    let [pending, approved, consumed] = chain.as_slice() else {
        return Err(InvalidEvidence);
    };
    let resolved = approved.resolved_at.ok_or(InvalidEvidence)?;
    let expected = ApprovalRequest::at(
        promotion.approval_request_id,
        &request.project_id,
        &request.loop_run_id,
        &request.task_run_id,
        PROJECT_MEMORY_PROMOTION_TOOL,
        capability,
        "metadata_only",
        PROMOTION_APPROVAL_SUMMARY,
        pending.request.created_at,
        pending.request.expires_at,
    )
    .map_err(|_| InvalidEvidence)?;
    if chain.iter().any(|r| r.request != expected)
        || pending.status != ApprovalStatus::Pending
        || pending.scope.is_some()
        || pending.resolved_at.is_some()
        || approved.status != ApprovalStatus::Approved
        || approved.scope != Some(ApprovalScope::Once)
        || consumed.status != ApprovalStatus::Consumed
        || consumed.scope != Some(ApprovalScope::Once)
        || consumed.resolved_at != Some(resolved)
        || timestamp(review)? > expected.created_at
        || expected.created_at > resolved
        || resolved > timestamp(intent)?
        || timestamp(policy)? >= expected.expires_at
    {
        return Err(InvalidEvidence);
    }
    Ok(())
}
