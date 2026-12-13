use super::*;
use crate::approval_contract::ApprovalRecord;
use crate::audit_store::AuditParent;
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
        let events = history::<EventEnvelope>(log.path())?;
        let mut previous = 0;
        for event in &events {
            let sequence = event.sequence_no.ok_or(InvalidEvidence)?;
            if sequence <= previous {
                return Err(InvalidEvidence);
            }
            previous = sequence;
        }
        let publication = unique_event(&events, &format!("{memory_id}:memory_promoted"))?;
        let intent = unique_event(&events, &format!("{memory_id}:memory_promotion_requested"))?;
        let field = |key: &str| publication.payload[key].as_str().ok_or(InvalidEvidence);
        let promotion = ProjectMemoryPromotion {
            promotion_id: memory_id,
            candidate_id: field("candidate_id")?,
            review_id: field("review_event_id")?,
            approval_request_id: field("approval_request_id")?,
        };
        let review = unique_event(&events, promotion.review_id)?;
        let policy = unique_event(&events, field("policy_event_id")?)?;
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

        let mut candidates = history::<MemoryCandidate>(&self.path)?
            .into_iter()
            .filter(|item| item.candidate_id == promotion.candidate_id);
        let candidate = candidates
            .next()
            .ok_or(MemoryPromotionError::CandidateNotFound)?;
        if candidates.next().is_some() {
            return Err(InvalidEvidence);
        }
        let (fingerprint, sequence, capability) =
            Self::review_binding(&candidate, &promotion, goal, &request, &events)?;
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
            approval_path,
            &promotion,
            &request,
            capability,
            review,
            intent,
            policy,
        )?;
        Ok(AcceptedProjectMemory {
            candidate,
            publication: publication.clone(),
        })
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

fn check_event(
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

fn timestamp(event: &EventEnvelope) -> Result<DateTime<Utc>, MemoryPromotionError> {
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
    path: &Path,
    promotion: &ProjectMemoryPromotion<'_>,
    request: &PolicyRequest,
    capability: String,
    review: &EventEnvelope,
    intent: &EventEnvelope,
    policy: &EventEnvelope,
) -> Result<(), MemoryPromotionError> {
    let records = history::<ApprovalRecord>(path)?;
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

// Reject incomplete trailing records even when their JSON value happens to parse.
fn history<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Vec<T>, MemoryPromotionError> {
    let file = AuditParent::open(path, false)
        .map_err(io_error)?
        .ok_or(InvalidEvidence)?
        .open_read()
        .map_err(io_error)?
        .ok_or(InvalidEvidence)?;
    let mut reader = BufReader::new(file);
    let mut records = Vec::new();
    let mut line = String::new();
    while reader.read_line(&mut line).map_err(io_error)? != 0 {
        if !line.ends_with('\n') {
            return Err(InvalidEvidence);
        }
        if !line.trim().is_empty() {
            records.push(from_str(&line).map_err(|_| InvalidEvidence)?);
        }
        line.clear();
    }
    Ok(records)
}
