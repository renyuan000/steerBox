//! Reconstruct the candidate from the original receipt and a completed write.
use super::*;
use crate::approval_contract::{disclosure_fits, live_fixed_build, ApprovalStatus, ApprovalWindow};
use crate::loop_controller::{empty_sum, source_patch};
use crate::recovery_input::{proposal::review_final_proposal, verified_repair_publication};
use crate::tool_executor::source_patch::replay_candidate_digest;
use crate::workspace_read::read_verified_published_files;
use empty_sum::runner::{run_staged, stage_build, RepairGuard};

mod verification;
pub use verification::{close_repair_verification, inspect_recheck};

enum Selection<'a> {
    Prepare(Option<(&'a str, &'a str)>),
    Inspect {
        key: &'a str,
        build: &'a str,
        test: &'a str,
    },
}

pub(super) struct Candidate {
    pub(super) intent: BuildIntent,
    run: crate::domain::TaskRun,
    pub(super) sources: std::collections::BTreeMap<String, String>,
}

/// Review only. The digest cannot be passed to an ordinary publication build.
pub fn preflight_recheck(input: RepairReview<'_>, expected_publication: &str) -> Option<Value> {
    with_candidate(&input, expected_publication, None, |_, _, candidate| {
        Some(summary(&candidate.intent))
    })
}

/// Reconcile the recorded build and both artifacts without launching either.
pub fn preflight_recheck_test(
    input: RepairReview<'_>,
    expected_publication: &str,
    key: &str,
    expected: &str,
) -> Option<Value> {
    with_candidate(
        &input,
        expected_publication,
        Some((key, expected)),
        |_, ledger, candidate| test_review(&candidate, ledger),
    )
}

pub(super) fn test_review(
    candidate: &Candidate,
    ledger: &PinnedApprovalLedger<'_>,
) -> Option<Value> {
    let (verified, _) = reviewed_test(candidate, ledger, false)?;
    Some(json!({
        "status":"ready_for_test_approval", "tests_run":false,
        "test_intent":verified.intent, "test_intent_sha256":verified.sha256,
    }))
}

pub fn recheck_test_approval(
    input: RepairReview<'_>,
    expected_publication: &str,
    key: &str,
    expected_build: &str,
    expected_test: &str,
    decision: Option<ApprovalDecision>,
) -> Option<Value> {
    with_candidate(
        &input,
        expected_publication,
        Some((key, expected_build)),
        |config, ledger, candidate| {
            record_test(config, ledger, &candidate, expected_test, decision)
        },
    )
}

/// Run the fixed suite once, never retry an interrupted execution.
pub fn test_recheck(
    input: RepairReview<'_>,
    publication: &str,
    key: &str,
    build: &str,
    test: &str,
) -> Option<Value> {
    let (exec, config, root, window) = with_candidate(
        &input,
        publication,
        Some((key, build)),
        |config, ledger, candidate| {
            let (exec, window) = stage_test(config, ledger, &candidate, test)?;
            Some((exec, config.clone(), candidate.run.task_run_id, window))
        },
    )?;
    let started = exec.evidence["started_at"].as_str()?.to_owned();
    finish_checked(exec, Mode::Published, || {
        control::recheck_test_clear(&config, &root, key)
            && dispatch::after_recorded_start(window, &started, Utc::now())
    })
}

pub(super) fn stage_test(
    config: &RuntimeConfig,
    ledger: &PinnedApprovalLedger<'_>,
    candidate: &Candidate,
    expected: &str,
) -> Option<(Execution, ApprovalWindow)> {
    let run = &candidate.run;
    let key = &run.repair_build()?.verification_key;
    stage_test_with(ledger, candidate, expected, || {
        control::recheck_test_clear(config, &run.task_run_id, key)
    })
}

pub(super) fn stage_test_with(
    ledger: &PinnedApprovalLedger<'_>,
    candidate: &Candidate,
    expected: &str,
    permitted: impl Fn() -> bool,
) -> Option<(Execution, ApprovalWindow)> {
    let (verified, request) = reviewed_test(candidate, ledger, false)?;
    if verified.sha256 != expected || !ledger.can_append_original_event() {
        return None;
    }
    let grant = live_fixed_test(ledger.records, &request).ok()?;
    let window = ApprovalWindow::from_live(grant)?;
    let run = &candidate.run;
    let clear = || permitted() && window.contains(Utc::now());
    let mut consumed = grant.clone();
    consumed.status = ApprovalStatus::Consumed;
    if !disclosure_fits(ledger.metadata.len(), ledger.raw_lines, &consumed).ok()? || !clear() {
        return None;
    }
    let writable = ledger.parent.open_existing_append().ok()?;
    let sequence = u64::try_from(ledger.events.len()).ok()?.checked_add(1)?;
    let start = run.repair_test_start(&candidate.intent.project_id, expected, sequence)?;
    let at = start.occurred_at.parse::<DateTime<Utc>>().ok()?;
    if crate::recovery_inspector::metadata_changed(ledger.metadata, &writable.metadata().ok()?)
        || !window.contains(at)
    {
        return None;
    }
    StateStore::replay(ledger.events.iter().chain([&start])).ok()?;
    let exec = prepare(
        verified,
        ledger,
        &request,
        Some(RepairGuard {
            start: &start,
            clear: &clear,
        }),
    )?;
    Some((exec, window))
}

pub(super) fn record_test(
    config: &RuntimeConfig,
    ledger: &PinnedApprovalLedger<'_>,
    candidate: &Candidate,
    expected: &str,
    decision: Option<ApprovalDecision>,
) -> Option<Value> {
    let (verified, request) = reviewed_test(
        candidate,
        ledger,
        matches!(decision, Some(ApprovalDecision::Reject)),
    )?;
    let run = &candidate.run;
    let key = &run.repair_build()?.verification_key;
    if verified.sha256 != expected
        || (matches!(decision, Some(ApprovalDecision::Approve(_)))
            && !control::recheck_test_clear(config, &run.task_run_id, key))
    {
        return None;
    }
    let row = record_fixed_test(
        ledger.parent,
        ledger.metadata,
        ledger.raw_lines,
        ledger.records,
        request,
        decision,
    )
    .ok()?;
    Some(json!({
        "status":row.status, "scope":row.scope, "approval_request_id":row.request.request_id,
        "expires_at":row.request.expires_at, "test_intent_sha256":verified.sha256,
        "task_run_id":run.task_run_id, "attempt_id":run.current_attempt_id, "tests_run":false,
    }))
}

fn reviewed_test(
    candidate: &Candidate,
    ledger: &PinnedApprovalLedger<'_>,
    repeat_rejection: bool,
) -> Option<(VerifiedBuild, ApprovalRequest)> {
    let build = &candidate.intent;
    let start = candidate.run.repair_build()?;
    let key = &start.verification_key;
    let verified = verify(build, ledger, key)?;
    no_cross_key_test_approval(ledger.records, &verified.intent)?;
    let request = build_request(build, key, &start.build_intent_sha256)?;
    let test = test_request(build, key, &verified.sha256)?;
    if test.created_at < verified.completed_at {
        return None;
    }
    let completion = build.metadata["completion_sequence"].as_u64()?;
    let publication_end = ledger
        .events
        .get(usize::try_from(completion.checked_sub(1)?).ok()?)?;
    let completed = publication_end.recorded_at.parse::<DateTime<Utc>>().ok()?;
    check_test_requests(
        ledger.records,
        &request,
        &test,
        completed,
        verified.completed_at,
        repeat_rejection,
    )?;
    Some((verified, test))
}

// Match only another test request derived from these exact build receipts.
// A separately built candidate changes the receipt and build approval fields.
fn no_cross_key_test_approval(
    records: &std::collections::BTreeMap<String, crate::approval_contract::ApprovalRecord>,
    intent: &Value,
) -> Option<()> {
    if intent["schema"] != "empty-sum-v1:repair-test:1" {
        return None;
    }
    let selected = intent["verification_key"].as_str()?;
    if selected.starts_with('-') || !source_patch::valid_key(selected) {
        return None;
    }
    for row in records.values() {
        let request = &row.request;
        let Some(key) = request.session_id.strip_prefix("verify-") else {
            continue;
        };
        if key == selected || key.starts_with('-') || !source_patch::valid_key(key) {
            continue;
        }
        if request.tool_id != FIXED_TEST_TOOL
            || !request.capability.starts_with("empty-sum-recheck-test-v1:")
        {
            continue;
        }
        let mut alternate = intent.clone();
        alternate["verification_key"] = json!(key);
        let hash = digest(&serde_json::to_vec(&alternate).ok()?);
        if request.capability == format!("empty-sum-recheck-test-v1:{hash}") {
            return None;
        }
    }
    Some(())
}

pub(super) fn check_test_requests(
    records: &std::collections::BTreeMap<String, crate::approval_contract::ApprovalRecord>,
    request: &ApprovalRequest,
    test: &ApprovalRequest,
    completed: DateTime<Utc>,
    built: DateTime<Utc>,
    repeat_rejection: bool,
) -> Option<()> {
    // Only the exact matching test decision may share the build's session.
    for row in records.values() {
        let prior = &row.request;
        if prior.request_id == request.request_id {
            if prior.created_at < completed {
                return None;
            }
        } else if prior.request_id == test.request_id {
            if !prior.same_intent(test)
                || prior.created_at < built
                || prior.created_at > test.created_at
                || prior.expires_at <= test.created_at
                || prior.expires_at - prior.created_at != FIXED_BUILD_TTL
            {
                return None;
            }
            match row.status {
                ApprovalStatus::Pending if row.scope.is_none() && row.resolved_at.is_none() => {}
                ApprovalStatus::Approved => {
                    live_fixed_test(records, test).ok()?;
                }
                ApprovalStatus::Rejected
                    if repeat_rejection
                        && row.scope.is_none()
                        && row
                            .resolved_at
                            .is_some_and(|at| prior.created_at <= at && at <= test.created_at) => {}
                _ => return None,
            }
        } else if prior.session_id == request.session_id
            || prior.task_run_id == request.task_run_id
            || prior.capability == request.capability
            || prior.capability == test.capability
        {
            return None;
        }
    }
    Some(())
}

pub fn recheck_build_approval(
    input: RepairReview<'_>,
    expected_publication: &str,
    verification_key: &str,
    expected_build: &str,
    decision: Option<ApprovalDecision>,
) -> Option<Value> {
    with_candidate(
        &input,
        expected_publication,
        None,
        |config, ledger, candidate| {
            record(
                config,
                ledger,
                &candidate.intent,
                &input,
                verification_key,
                expected_build,
                decision,
            )
        },
    )
}

/// Start at most one build. An unconfirmed result requires receipt review.
pub fn build_recheck(
    input: RepairReview<'_>,
    expected_publication: &str,
    verification_key: &str,
    expected_build: &str,
) -> Option<Value> {
    let (staged, config, root, window) = with_candidate(
        &input,
        expected_publication,
        None,
        |config, ledger, candidate| {
            let (start, window) = prepare_start(
                config,
                ledger,
                &candidate,
                &input,
                verification_key,
                expected_build,
            )?;
            let root = candidate.run.task_run_id;
            let clear = || {
                control::recheck_clear(config, &root, verification_key)
                    && window.contains(Utc::now())
            };
            let staged = stage_build(
                candidate.intent,
                ledger,
                candidate.sources,
                verification_key,
                expected_build,
                Some(RepairGuard {
                    start: &start,
                    clear: &clear,
                }),
            )?;
            Some((staged, config.clone(), root, window))
        },
    )?;
    let started = staged.started_at()?.to_owned();
    run_staged(staged, || {
        control::recheck_clear(&config, &root, verification_key)
            && dispatch::after_recorded_start(window, &started, Utc::now())
    })
}

pub(super) fn prepare_start(
    config: &RuntimeConfig,
    ledger: &PinnedApprovalLedger<'_>,
    candidate: &Candidate,
    input: &RepairReview<'_>,
    key: &str,
    expected: &str,
) -> Option<(EventEnvelope, ApprovalWindow)> {
    let request = bound_request(ledger, &candidate.intent, input, key, expected)?;
    let grant = live_fixed_build(ledger.records, &request).ok()?;
    let window = ApprovalWindow::from_live(grant)?;
    let mut consumed = grant.clone();
    consumed.status = ApprovalStatus::Consumed;
    if !ledger.can_append_original_event()
        || !disclosure_fits(ledger.metadata.len(), ledger.raw_lines, &consumed).ok()?
        || !control::recheck_clear(config, &candidate.run.task_run_id, key)
    {
        return None;
    }
    let writable = ledger.parent.open_existing_append().ok()?;
    let sequence = u64::try_from(ledger.events.len()).ok()?.checked_add(1)?;
    let start = candidate
        .run
        .repair_build_start(&config.project_ref, key, expected, sequence)?;
    let at = start.occurred_at.parse::<DateTime<Utc>>().ok()?;
    if crate::recovery_inspector::metadata_changed(ledger.metadata, &writable.metadata().ok()?)
        || !window.contains(at)
        || ledger.events.iter().any(|e| e.event_id == start.event_id)
    {
        return None;
    }
    StateStore::replay(ledger.events.iter().chain([&start])).ok()?;
    Some((start, window))
}

fn with_candidate<T>(
    input: &RepairReview<'_>,
    expected_publication: &str,
    built: Option<(&str, &str)>,
    finish: impl FnOnce(&RuntimeConfig, &PinnedApprovalLedger<'_>, Candidate) -> Option<T>,
) -> Option<T> {
    with_history(
        input,
        expected_publication,
        Selection::Prepare(built),
        |config, ledger, candidate, _, _| finish(config, ledger, candidate),
    )
}

fn with_history<T>(
    input: &RepairReview<'_>,
    expected_publication: &str,
    selection: Selection<'_>,
    finish: impl FnOnce(
        &RuntimeConfig,
        &PinnedApprovalLedger<'_>,
        Candidate,
        ProductRun,
        &BuildIntent,
    ) -> Option<T>,
) -> Option<T> {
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
        let mut receipt = inspect_run(&original, ledger, input.key, source)?;
        let before = receipt.tested.take()?;
        let report =
            review::original_report(&config, &original, ledger, input.key, receipt, source)?;
        let verified = select_candidate(
            &config,
            &original,
            ledger,
            &report,
            input,
            expected_publication,
            selection,
        )?;
        finish(&config, ledger, verified, before, &original)
    })
}

#[cfg(test)]
pub(super) fn candidate(
    config: &RuntimeConfig,
    original: &BuildIntent,
    ledger: &PinnedApprovalLedger<'_>,
    report: &Value,
    input: &RepairReview<'_>,
    expected_publication: &str,
    built: Option<(&str, &str)>,
) -> Option<Candidate> {
    select_candidate(
        config,
        original,
        ledger,
        report,
        input,
        expected_publication,
        Selection::Prepare(built),
    )
}

fn select_candidate(
    config: &RuntimeConfig,
    original: &BuildIntent,
    ledger: &PinnedApprovalLedger<'_>,
    report: &Value,
    input: &RepairReview<'_>,
    expected_publication: &str,
    selection: Selection<'_>,
) -> Option<Candidate> {
    let root = root_id(original)?;
    let state = StateStore::rebuild(ledger.events).ok()?;
    let run = state.task_run(&root)?;
    let (built, test_start) = match (selection, run.repair_test()) {
        (Selection::Prepare(built), None) => (built, None),
        (Selection::Inspect { key, build, test }, Some(start))
            if start.test_intent_sha256 == test =>
        {
            let pos = usize::try_from(start.sequence.checked_sub(1)?).ok()?;
            (Some((key, build)), Some(ledger.events.get(pos)?))
        }
        _ => return None,
    };
    let publication = run.repair_publication()?;
    let claim = run.repair_claim()?;
    let proposal = run.repair_settlement()?.output_artifact_ref.as_deref()?;
    let workspace_ref = run.workspace_ref.as_deref()?;
    if publication.publication_sha256 != expected_publication
        || run.task_id != input.task
        || original.sha256 != input.expected_build
        || original.metadata["workspace_root_hash"] != workspace_ref
        || claim.verification_key != input.key
    {
        return None;
    }
    let build_start = match (run.repair_build(), built) {
        (None, None) => None,
        (Some(start), Some((key, hash)))
            if start.verification_key == key && start.build_intent_sha256 == hash =>
        {
            let position = usize::try_from(start.sequence.checked_sub(1)?).ok()?;
            Some(ledger.events.get(position)?)
        }
        _ => return None,
    };
    let (event, completion) = verified_repair_publication(
        &original.project_id,
        run,
        ledger.events,
        ledger.records,
        build_start,
        test_start,
    )?;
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
    let publication_task = crate::recovery_input::repair_publication_task_view(run)?;
    if after != publication.after_sha256
        || publication_task.publication_digest(&original.project_id, debit, &after)?
            != expected_publication
    {
        return None;
    }
    let fixed = empty_sum::fixed_inputs();
    let sources = read_verified_published_files(
        input.workspace,
        TARGET,
        &after,
        Some(&fixed),
        workspace_ref,
    )?;
    if source_patch::identity(config, input.workspace).ok()? != workspace_ref {
        return None;
    }
    let (artifact_policy, policy) = if matches!(after.as_str(), FIXED | COMMENT) {
        (ArtifactPolicy::Calibrated, "calibrated")
    } else {
        (ArtifactPolicy::LocalBuildReceipt, "local_build_receipt")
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
    let intent = BuildIntent {
        sha256: digest(&serde_json::to_vec(&intent).ok()?),
        metadata: intent,
        project_id: original.project_id.clone(),
        artifact_policy,
        mode: Mode::Published,
    };
    if built.is_some_and(|(_, expected)| intent.sha256 != expected) {
        return None;
    }
    Some(Candidate {
        intent,
        run: run.clone(),
        sources,
    })
}

pub(super) fn summary(intent: &BuildIntent) -> Value {
    json!({
        "status":"review_only", "build_authorized":false, "tests_authorized":false,
        "build_run":false, "tests_run":false, "isolation":"not_checked",
        "build_intent_sha256":intent.sha256,
        "build_intent":intent.metadata,
    })
}

fn bound_request(
    ledger: &PinnedApprovalLedger<'_>,
    intent: &BuildIntent,
    input: &RepairReview<'_>,
    key: &str,
    expected: &str,
) -> Option<ApprovalRequest> {
    let request = build_request(intent, key, expected)?;
    let root = intent.metadata["task_run_id"].as_str()?;
    let sequence = intent.metadata["completion_sequence"].as_u64()?;
    let end = ledger
        .events
        .get(usize::try_from(sequence.checked_sub(1)?).ok()?)?;
    let completed = end.recorded_at.parse::<DateTime<Utc>>().ok()?;
    if intent.metadata["schema"] != "empty-sum-v1:repair-build:1"
        || input.task == key
        || input.key == key
        || key.starts_with('-')
        || end.event_type != "loop_completed"
        || end.task_run_id.as_deref()? != root
        || completed > request.created_at
    {
        return None;
    }
    for row in ledger.records.values() {
        let prior = &row.request;
        if prior.request_id == request.request_id {
            if prior.created_at < completed {
                return None;
            }
        } else if prior.session_id == request.session_id
            || prior.task_run_id == request.task_run_id
            || prior.capability == request.capability
        {
            return None;
        }
    }
    Some(request)
}

pub(super) fn record(
    config: &RuntimeConfig,
    ledger: &PinnedApprovalLedger<'_>,
    intent: &BuildIntent,
    input: &RepairReview<'_>,
    key: &str,
    expected: &str,
    decision: Option<ApprovalDecision>,
) -> Option<Value> {
    let request = bound_request(ledger, intent, input, key, expected)?;
    let root = intent.metadata["task_run_id"].as_str()?;
    if matches!(decision, Some(ApprovalDecision::Approve(_)))
        && !control::recheck_clear(config, root, key)
    {
        return None;
    }
    let row = empty_sum::record_fixed_build(
        ledger.parent,
        ledger.metadata,
        ledger.raw_lines,
        ledger.records,
        request,
        decision,
    )
    .ok()?;
    Some(json!({
        "status":row.status, "scope":row.scope, "approval_request_id":row.request.request_id,
        "expires_at":row.request.expires_at, "build_intent_sha256":intent.sha256,
        "task_run_id":root, "attempt_id":intent.metadata["attempt_id"],
        "build_run":false, "tests_run":false, "tests_authorized":false,
    }))
}
