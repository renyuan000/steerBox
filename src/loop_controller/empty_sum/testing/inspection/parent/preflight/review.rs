//! Compare a private decision with the current original and its settled repair.
//! No publish grant or proof of the original file delivery is inferred.
use super::*;
use crate::loop_controller::source_patch;
use crate::recovery_input::proposal::review_final_proposal;
use crate::tool_executor::source_patch::prepare_scoped;

/// Select the exact original run and its separately staged model proposal.
pub struct RepairReview<'a> {
    pub config: &'a Path,
    pub task: &'a str,
    pub workspace: &'a Path,
    pub key: &'a str,
    pub expected_build: &'a str,
    pub expected_review: &'a str,
    pub directory: &'a Path,
}

pub fn inspect_repair_proposal(
    config: &Path,
    task: &str,
    workspace: &Path,
    key: &str,
    expected_build: &str,
    expected_review: &str,
    directory: &Path,
) -> Option<Value> {
    let input = RepairReview {
        config,
        task,
        workspace,
        key,
        expected_build,
        expected_review,
        directory,
    };
    with_review(input, |_, _, _, evidence| Some(evidence))
}

pub(super) fn with_review(
    input: RepairReview<'_>,
    finish: impl FnOnce(&RuntimeConfig, &BuildIntent, &PinnedApprovalLedger<'_>, Value) -> Option<Value>,
) -> Option<Value> {
    let RepairReview {
        config,
        task,
        workspace,
        key,
        expected_build,
        expected_review,
        directory,
    } = input;
    reservation::with_repair_inputs(
        config,
        task,
        workspace,
        key,
        expected_build,
        |config, build, ledger, verified, source| {
            let report = original_report(config, build, ledger, key, verified, source)?;
            let evidence = compare(
                build,
                ledger,
                config,
                &report,
                expected_review,
                workspace,
                directory,
            )?;
            if source_patch::identity(config, workspace).ok()?
                != build.metadata["workspace_root_hash"].as_str()?
            {
                return None;
            }
            finish(config, build, ledger, evidence)
        },
    )
}

pub(super) fn original_report(
    config: &RuntimeConfig,
    build: &BuildIntent,
    ledger: &PinnedApprovalLedger<'_>,
    key: &str,
    verified: Inspection,
    source: &str,
) -> Option<Value> {
    let diagnostic = verified.test_diagnostic?;
    let id = format!("{}:repair-claim:1", root_id(build)?);
    let index = ledger.events.iter().position(|e| e.event_id == id)?;
    // Reservation deliberately rejects subsequent use. Verify its prefix
    // first, then verify the dedicated model suffix separately.
    let (hold, _) = reservation::verified_reservation(
        build,
        &ledger.events[..=index],
        key,
        &diagnostic,
        first_request(build, ledger.records.values().map(|r| &r.request))?,
        verified.completed_at?,
    )?;
    preview(config, &hold, source, &diagnostic)
}

pub(super) fn compare(
    build: &BuildIntent,
    ledger: &PinnedApprovalLedger<'_>,
    config: &RuntimeConfig,
    report: &Value,
    expected_review: &str,
    workspace: &Path,
    directory: &Path,
) -> Option<Value> {
    let root = root_id(build)?;
    let state = StateStore::rebuild(ledger.events).ok()?;
    let run = state.task_run(&root)?;
    if run.repair_publication().is_some() {
        return None;
    }
    let (start, debit) = settlement(config, build, ledger, run, report, expected_review)?;
    let claim = run.repair_claim()?;
    let charge = run.repair_dispatch()?;
    let settled = run.repair_settlement()?;
    let artifact = settled.output_artifact_ref.as_deref()?;
    let versions = std::collections::BTreeMap::from([(TARGET.to_owned(), ORIGINAL.to_owned())]);
    review_final_proposal(directory, workspace, &config.data_root, artifact, |bytes| {
        let (_, patch) = prepare_scoped(workspace, &versions, bytes).ok()?;
        let workspace_ref = source_patch::identity(config, workspace).ok()?;
        if run.workspace_ref.as_deref()? != workspace_ref {
            return None;
        }
        let publication = run.publication_digest(&build.project_id, debit, &patch.after_sha256)?;
        Some(json!({
            "schema":"empty-sum-v1:repair-review:1", "status":"matched",
            "publication_sha256":publication,
            "review_sha256":expected_review, "proposal_sha256":artifact,
            "source_path":TARGET, "before_sha256":ORIGINAL, "after_sha256":patch.after_sha256,
            "failure_sequence":claim.failure_sequence, "dispatch_sequence":charge.sequence,
            "start_sequence":start, "terminal_sequence":settled.terminal_sequence,
            "settlement_sequence":debit, "local_charge_nusd":settled.local_charge_nusd,
            "actual_cost":"unknown","review_required":true, "publication_authorized":false,
            "source_published":false,"tests_run":false,
        }))
    })
}

pub(super) fn settlement(
    config: &RuntimeConfig,
    build: &BuildIntent,
    ledger: &PinnedApprovalLedger<'_>,
    run: &crate::domain::TaskRun,
    report: &Value,
    expected_review: &str,
) -> Option<(u64, u64)> {
    let root = root_id(build)?;
    let claim = run.repair_claim()?;
    let charge = run.repair_dispatch()?;
    let settled = run.repair_settlement()?;
    if run.task_run_id != root
        || settled.usage_uncertain
        || settled.overrun
        || charge.review_sha256 != expected_review
    {
        return None;
    }
    let request = disclosure::bound_request(build, ledger, report, expected_review)?;
    let approved = consumed_approval_resolved_at(ledger, &request)?;
    let expires = ledger.records.get(&request.request_id)?.request.expires_at;
    let child = run.current_attempt_id.as_deref()?;
    let parent = &run.attempts.first()?.attempt_id;
    let repair_loop = format!("{root}-repair");
    let from = usize::try_from(report["claim_sequence"].as_u64()?).ok()?;
    let until = match run.repair_publication() {
        Some(p) => usize::try_from(p.sequence.checked_sub(1)?).ok()?,
        None => ledger.events.len(),
    };
    let mut related = ledger.events.get(from..until)?.iter().filter(|e| {
        belongs(e, &root, parent)
            || reservation::conflicts(e, child, &repair_loop, &claim.model_call_id)
    });
    let dispatch = related.next()?;
    let start = related.next()?;
    let end = related.next()?;
    let debit = related.next()?;
    if related.next().is_some()
        || dispatch.sequence_no? != charge.sequence
        || dispatch.payload["repair_dispatch"]["preview"] != *report
        || dispatch.occurred_at.parse::<DateTime<Utc>>().ok()? < approved
        || start.event_type != "model_call_started"
        || start.occurred_at.parse::<DateTime<Utc>>().ok()? >= expires
        || start.recorded_at.parse::<DateTime<Utc>>().ok()? >= expires
        || end.event_type != "model_call_completed"
        || end.sequence_no? != settled.terminal_sequence
        || debit.event_type != "task_run_model_settled"
        || debit.recorded_at.parse::<DateTime<Utc>>().ok()? > Utc::now()
    {
        return None;
    }
    journal::confirm(config, run, start, end)?;
    Some((start.sequence_no?, debit.sequence_no?))
}
