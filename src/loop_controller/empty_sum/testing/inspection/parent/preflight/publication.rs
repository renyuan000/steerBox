//! Separate decision and execution for a single reviewed candidate.
use super::*;
use crate::approval_contract::{record_fixed_publication, ApprovalRecord, FIXED_PUBLICATION_TOOL};
use crate::loop_controller::source_patch;

pub fn publication_approval(
    input: RepairReview<'_>,
    expected_publication: &str,
    decision: Option<ApprovalDecision>,
) -> Option<Value> {
    review::with_review(input, |_, build, ledger, evidence| {
        record(build, ledger, &evidence, expected_publication, decision)
    })
}

pub fn publish_repair(input: RepairReview<'_>, expected_publication: &str) -> Option<Value> {
    let (workspace, directory) = (input.workspace, input.directory);
    review::with_review(input, |config, build, ledger, evidence| {
        publish(
            config,
            build,
            ledger,
            &evidence,
            expected_publication,
            workspace,
            directory,
        )
    })
}

pub(super) fn publish(
    config: &RuntimeConfig,
    build: &BuildIntent,
    ledger: &PinnedApprovalLedger<'_>,
    evidence: &Value,
    expected: &str,
    workspace: &Path,
    directory: &Path,
) -> Option<Value> {
    let request = bound_request(build, ledger, evidence, expected)?;
    let root = root_id(build)?;
    let clear = || control::publication_clear(config, &root, &request.request_id);
    source_patch::publish_reviewed(
        config, ledger, workspace, directory, &request, evidence, &clear,
    )
}

// This is deliberately private to the preflight module. The evidence comes
// from compare() under the same event and approval locks, never from CLI JSON.
pub(super) fn record(
    build: &BuildIntent,
    ledger: &PinnedApprovalLedger<'_>,
    evidence: &Value,
    expected: &str,
    decision: Option<ApprovalDecision>,
) -> Option<Value> {
    let request = bound_request(build, ledger, evidence, expected)?;
    let result = record_fixed_publication(
        ledger.parent,
        ledger.metadata,
        ledger.raw_lines,
        ledger.records,
        request,
        decision,
    )
    .ok()?;
    Some(json!({
        "schema":"empty-sum-v1:publication-decision:1",
        "approval_request_id":result.request.request_id, "status":result.status,
        "scope":result.scope, "expires_at":result.request.expires_at,
        "publication_sha256":expected, "source_path":TARGET, "before_sha256":ORIGINAL,
        "after_sha256":evidence["after_sha256"], "proposal_sha256":evidence["proposal_sha256"],
        "source_published":false, "tests_run":false,
    }))
}

fn bound_request(
    build: &BuildIntent,
    ledger: &PinnedApprovalLedger<'_>,
    evidence: &Value,
    expected: &str,
) -> Option<ApprovalRequest> {
    if evidence["publication_sha256"].as_str()? != expected {
        return None;
    }
    let root = root_id(build)?;
    let sequence = evidence["settlement_sequence"].as_u64()?;
    let debit = ledger
        .events
        .get(usize::try_from(sequence.checked_sub(1)?).ok()?)?;
    if debit.event_id != format!("{root}:repair:model_settled")
        || debit.sequence_no != Some(sequence)
    {
        return None;
    }
    intent(
        &build.project_id,
        &root,
        expected,
        debit.recorded_at.parse().ok()?,
        ledger.records.values(),
    )
}

fn intent<'a>(
    project: &str,
    root: &str,
    publication: &str,
    settled: DateTime<Utc>,
    records: impl Iterator<Item = &'a ApprovalRecord>,
) -> Option<ApprovalRequest> {
    let now = Utc::now();
    if settled > now {
        return None;
    }
    let session = format!("publish-{root}");
    let id = format!("{session}:source:approval");
    let generic = format!("{root}-repair:step-1:edit_source:approval");
    let request = ApprovalRequest::at(
        &id,
        project,
        &session,
        &session,
        FIXED_PUBLICATION_TOOL,
        format!("empty-sum-repair-publication-v1:{publication}"),
        "source_write",
        "Publish the reviewed repair to src/totals.rs once",
        now,
        now + FIXED_BUILD_TTL,
    )
    .ok()?;
    for row in records {
        let prior = &row.request;
        if prior.request_id == id {
            if !prior.same_intent(&request) || prior.created_at < settled {
                return None;
            }
        } else if prior.request_id == generic
            || prior.session_id == session
            || prior.task_run_id == session
            || prior.capability == request.capability
        {
            return None;
        }
    }
    Some(request)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_a_unique_candidate_and_a_decision_after_settlement() {
        let root = format!("p13-{}", "1".repeat(64));
        let publication = digest(b"candidate");
        let settled = Utc::now() - chrono::Duration::seconds(2);
        let make = |prior: &[ApprovalRecord]| {
            intent("project", &root, &publication, settled, prior.iter())
        };
        let row = ApprovalRecord {
            request: make(&[]).unwrap(),
            status: ApprovalStatus::Pending,
            scope: None,
            resolved_at: None,
        };
        assert!(make(std::slice::from_ref(&row)).is_some());
        let changes: &[fn(&mut ApprovalRequest)] = &[
            |r| r.created_at -= chrono::Duration::minutes(1),
            |r| r.project_id.push('x'),
            |r| r.session_id.push('x'),
            |r| r.task_run_id.push('x'),
            |r| r.capability.push('x'),
            |r| r.tool_id = "edit_source".into(),
            |r| r.request_id.push('x'),
            |r| {
                r.request_id.push('x');
                r.session_id.push('x');
                r.task_run_id.push('x');
            },
        ];
        for change in changes {
            let mut other = row.clone();
            change(&mut other.request);
            assert!(make(&[other]).is_none());
        }
    }
}
