//! One operator decision about disclosure only. No transport or grant consumption.
use super::*;
use crate::approval_contract::{
    record_fixed_disclosure, ApprovalDecision, ApprovalRecord, FIXED_BUILD_TTL,
    FIXED_DISCLOSURE_TOOL,
};

pub fn disclosure_approval(
    config: &Path,
    task: &str,
    workspace: &Path,
    key: &str,
    expected_build: &str,
    expected_review: &str,
    decision: Option<ApprovalDecision>,
) -> Option<Value> {
    with_preview(
        config,
        task,
        workspace,
        key,
        expected_build,
        None,
        |build, ledger, reviewed| {
            let request = bound_request(build, ledger, &reviewed.report, expected_review)?;
            let record = record_fixed_disclosure(
                ledger.parent,
                ledger.metadata,
                ledger.raw_lines,
                ledger.records,
                request,
                decision,
            )
            .ok()?;
            Some(json!({
                "schema":"empty-sum-v1:disclosure-decision:1",
                "approval_request_id":record.request.request_id, "status":record.status,
                "scope":record.scope, "expires_at":record.request.expires_at,
                "review_sha256":expected_review, "source_path":TARGET, "source_sha256":ORIGINAL,
                "send_authorized":false, "model_called":false,
            }))
        },
    )
}

pub(super) fn bound_request(
    build: &BuildIntent,
    ledger: &PinnedApprovalLedger<'_>,
    report: &Value,
    expected_review: &str,
) -> Option<ApprovalRequest> {
    let root = root_id(build)?;
    let index = usize::try_from(report["claim_sequence"].as_u64()?)
        .ok()?
        .checked_sub(1)?;
    let claim = ledger.events.get(index)?;
    if claim.event_id != format!("{root}:repair-claim:1") {
        return None;
    }
    disclosure_request(
        &build.project_id,
        &root,
        report,
        expected_review,
        claim.recorded_at.parse().ok()?,
        ledger.records.values(),
    )
}

fn disclosure_request<'a>(
    project: &str,
    root: &str,
    report: &Value,
    expected_review: &str,
    claimed_at: DateTime<Utc>,
    records: impl Iterator<Item = &'a ApprovalRecord>,
) -> Option<ApprovalRequest> {
    let now = Utc::now();
    if claimed_at > now || report["review_sha256"].as_str()? != expected_review {
        return None;
    }
    // Keep this approval separate from the reserved execution identifiers.
    let session = format!("disclose-{root}");
    let id = format!("{session}:model:approval");
    let request = ApprovalRequest::at(
        &id,
        project,
        &session,
        &session,
        FIXED_DISCLOSURE_TOOL,
        format!("empty-sum-repair-disclosure-v1:{expected_review}"),
        "source_disclosure",
        "Disclose only the original src/totals.rs and fixed diagnostic facts once",
        now,
        now + FIXED_BUILD_TTL,
    )
    .ok()?;
    for record in records {
        let prior = &record.request;
        if prior.request_id == id {
            if !prior.same_intent(&request) || prior.created_at < claimed_at {
                return None;
            }
        } else if prior.session_id == session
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
    use crate::approval_contract::ApprovalStatus;

    #[test]
    fn binds_one_review_after_claim_and_excludes_other_grants() {
        let root = format!("p13-{}", "a".repeat(64));
        let hash = digest(b"review");
        let report = json!({"review_sha256":hash});
        let time = Utc::now() - chrono::Duration::seconds(5);
        let make = |expected: &str, prior: &[ApprovalRecord]| {
            disclosure_request("project", &root, &report, expected, time, prior.iter())
        };
        assert!(make(&digest(b"other"), &[]).is_none());
        let request = make(&hash, &[]).unwrap();
        assert_eq!(request.tool_id, FIXED_DISCLOSURE_TOOL);
        assert_eq!(
            request.request_id,
            format!("disclose-{root}:model:approval")
        );
        assert_eq!(
            request.capability,
            format!("empty-sum-repair-disclosure-v1:{hash}")
        );
        let pending = ApprovalRecord {
            request,
            status: ApprovalStatus::Pending,
            scope: None,
            resolved_at: None,
        };
        assert!(make(&hash, std::slice::from_ref(&pending)).is_some());
        let changes: &[fn(&mut ApprovalRequest)] = &[
            |r| r.created_at -= chrono::Duration::minutes(1),
            |r| r.project_id = "other".into(),
            |r| r.capability = "other".into(),
            |r| r.tool_id = "build_empty_sum_v1".into(),
            |r| r.request_id = "other".into(),
            |r| {
                r.request_id = "other".into();
                r.session_id = "other".into();
                r.task_run_id = "other".into();
            },
        ];
        for change in changes {
            let mut row = pending.clone();
            change(&mut row.request);
            assert!(make(&hash, &[row]).is_none());
        }
    }
}
