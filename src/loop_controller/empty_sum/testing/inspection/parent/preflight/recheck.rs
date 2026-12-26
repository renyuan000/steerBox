//! Reconstruct the candidate from the original receipt and a completed write.
use super::*;
use crate::loop_controller::{empty_sum, source_patch};
use crate::recovery_input::{proposal::review_final_proposal, verified_repair_publication};
use crate::tool_executor::source_patch::replay_candidate_digest;
use crate::workspace_read::read_verified_published_files;

/// Review only. The digest cannot be passed to an ordinary publication build.
pub fn preflight_recheck(input: RepairReview<'_>, expected_publication: &str) -> Option<Value> {
    if input.task == input.key || !source_patch::valid_key(input.key) {
        return None;
    }
    let (config, workspace_ref, original) =
        empty_sum::reproduction(input.config, input.task, input.workspace)?;
    if original.sha256 != input.expected_build {
        return None;
    }
    let root = root_id(&original)?;
    let id = format!("{root}-repair");
    source_patch::with_existing_inputs(&config, input.workspace, &workspace_ref, |ledger| {
        crate::provider_runner::check_repair_reservations(&config.events_path(), &id, &root)
            .ok()?;
        if ledger
            .records
            .values()
            .any(|r| r.request.task_run_id == root || r.request.session_id == id)
        {
            return None;
        }
        // The target now contains the candidate. Only the recipe's embedded,
        // digest-checked original may supply the pre-fix source.
        let source = std::str::from_utf8(empty_sum::ORIGINAL_BYTES).ok()?;
        let receipt = inspect_run(&original, ledger, input.key, source)?;
        let report =
            review::original_report(&config, &original, ledger, input.key, receipt, source)?;
        candidate(
            &config,
            &original,
            ledger,
            &report,
            &input,
            expected_publication,
        )
    })
}

pub(super) fn candidate(
    config: &RuntimeConfig,
    original: &BuildIntent,
    ledger: &PinnedApprovalLedger<'_>,
    report: &Value,
    input: &RepairReview<'_>,
    expected_publication: &str,
) -> Option<Value> {
    let root = root_id(original)?;
    let state = StateStore::rebuild(ledger.events).ok()?;
    let run = state.task_run(&root)?;
    let publication = run.repair_publication()?;
    let claim = run.repair_claim()?;
    let proposal = run.repair_settlement()?.output_artifact_ref.as_deref()?;
    let workspace_ref = run.workspace_ref.as_deref()?;
    if publication.publication_sha256 != expected_publication
        || original.sha256 != input.expected_build
        || original.metadata["workspace_root_hash"] != workspace_ref
        || claim.verification_key != input.key
    {
        return None;
    }
    let (event, completion) =
        verified_repair_publication(&original.project_id, run, ledger.events, ledger.records)?;
    let (_, debit) =
        review::settlement(config, original, ledger, run, report, input.expected_review)?;
    let after = review_final_proposal(
        input.directory,
        input.workspace,
        &config.data_root,
        proposal,
        |bytes| {
            replay_candidate_digest(
                TARGET,
                std::str::from_utf8(empty_sum::ORIGINAL_BYTES).ok()?,
                bytes,
            )
        },
    )?;
    if after != publication.after_sha256
        || run.publication_digest(&original.project_id, debit, &after)? != expected_publication
    {
        return None;
    }
    let fixed = empty_sum::fixed_inputs();
    read_verified_published_files(input.workspace, TARGET, &after, Some(&fixed), workspace_ref)?;
    if source_patch::identity(config, input.workspace).ok()? != workspace_ref {
        return None;
    }
    let policy = if matches!(after.as_str(), FIXED | COMMENT) {
        "calibrated"
    } else {
        "local_build_receipt"
    };
    let intent = json!({
        "schema":"empty-sum-v1:repair-build:1",
        "project_id":original.project_id, "loop_run_id":event.loop_run_id.as_deref()?,
        "task_run_id":root, "attempt_id":run.current_attempt_id.as_deref()?,
        "workspace_root_hash":workspace_ref, "source_binding":"settled_repair_v1",
        "original_build_sha256":original.sha256, "failure_sequence":claim.failure_sequence,
        "model_call_id":claim.model_call_id, "settlement_sequence":debit,
        "proposal_sha256":proposal, "publication_sha256":expected_publication,
        "approval_request_id":format!("publish-{root}:source:approval"),
        "verification_event_id":event.event_id, "verification_sequence":event.sequence_no?,
        "completion_sequence":completion, "path":TARGET, "before_sha256":ORIGINAL, "after_sha256":after,
        "fixed_inputs":fixed, "artifact_policy":policy, "recipe":empty_sum::recipe(),
    });
    Some(json!({
        "status":"review_only", "build_authorized":false, "tests_authorized":false,
        "build_run":false, "tests_run":false, "isolation":"not_checked",
        "build_intent_sha256":digest(&serde_json::to_vec(&intent).ok()?),
        "build_intent":intent,
    }))
}
