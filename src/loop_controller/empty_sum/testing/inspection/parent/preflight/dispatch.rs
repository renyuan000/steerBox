//! Local start only. Never turn a replayed charge or approval into a send permit.
use super::*;
use crate::approval_contract::{
    consume_fixed_disclosure, disclosure_fits, live_fixed_disclosure, ApprovalStatus,
};
use crate::model_economics::reservation::CallReservation;

/// An explicit, separately obtained operator decision for a trusted host.
/// Never construct this from a model response, quote file or disclosure grant.
pub struct RepairFeeOnce {
    pub review_sha256: String,
    pub model_call_id: String,
    pub tariff: CallReservation,
    pub local_limit_nusd: u64,
    pub accept_unverified_input: bool,
}

/// Irreversibly charge the attempt and consume its grant without contacting a provider.
/// Returns the local event sequence only. On failure inspect both logs, never retry.
pub fn start_repair_dispatch(
    config: &Path,
    task: &str,
    workspace: &Path,
    key: &str,
    expected_build: &str,
    fee: RepairFeeOnce,
) -> Option<u64> {
    with_preview(
        config,
        task,
        workspace,
        key,
        expected_build,
        None,
        |build, ledger, reviewed| {
            let root = root_id(build)?;
            control::clear(
                reviewed.config,
                &root,
                &format!("disclose-{root}:model:approval"),
            )
            .then_some(())?;
            commit_start(build, ledger, &reviewed.report, fee)?.sequence_no
        },
    )
}

pub(super) fn commit_start(
    build: &BuildIntent,
    ledger: &PinnedApprovalLedger<'_>,
    report: &Value,
    fee: RepairFeeOnce,
) -> Option<EventEnvelope> {
    let request = disclosure::bound_request(build, ledger, report, &fee.review_sha256)?;
    let grant = live_fixed_disclosure(ledger.records, &request).ok()?;
    let mut consumed = grant.clone();
    consumed.status = ApprovalStatus::Consumed;
    if !ledger.can_append_original_event()
        || !disclosure_fits(ledger.metadata.len(), ledger.raw_lines, &consumed).ok()?
    {
        return None;
    }
    let row = charge(build, ledger.events, report, &fee)?;
    // Avoid spending the sole slot on an already unavailable or replaced
    // approval file. Consumption still reopens and checks the pinned identity.
    let writable = ledger.parent.open_existing_append().ok()?;
    if crate::recovery_inspector::metadata_changed(ledger.metadata, &writable.metadata().ok()?)
        || row.occurred_at.parse::<DateTime<Utc>>().ok()? < grant.resolved_at?
        || Utc::now() >= grant.request.expires_at
    {
        return None;
    }
    // A visible charge fences even an interrupted or unconfirmed consumption.
    ledger.append_original_events(&build.project_id, std::slice::from_ref(&row))?;
    let confirmed = consume_fixed_disclosure(
        ledger.parent,
        ledger.metadata,
        ledger.raw_lines,
        ledger.records,
        &request,
    )
    .ok()?;
    (confirmed == consumed && Utc::now() < grant.request.expires_at).then_some(row)
}

pub(in super::super) fn charge(
    build: &BuildIntent,
    history: &[EventEnvelope],
    report: &Value,
    fee: &RepairFeeOnce,
) -> Option<EventEnvelope> {
    let root = root_id(build)?;
    let index = usize::try_from(report["claim_sequence"].as_u64()?)
        .ok()?
        .checked_sub(1)?;
    let held = history.get(index)?;
    let claim: crate::domain::repair_claim::RepairClaim =
        serde_json::from_value(held.payload.get("repair_claim")?.clone()).ok()?;
    if held.event_id != format!("{root}:repair-claim:1")
        || !fee.accept_unverified_input
        || report["review_sha256"].as_str()? != fee.review_sha256
        || fee.model_call_id != claim.model_call_id
        || fee.tariff != claim.reservation
        || fee.local_limit_nusd < claim.reserved_nusd
    {
        return None;
    }
    let mut row = EventEnvelope::new(
        "task_run",
        format!("{root}:repair-dispatch:1"),
        "task_run_model_step_consumed",
        &root,
        &root,
        json!({
            "model_call_id":claim.model_call_id,
            "repair_dispatch":{
                "schema":"empty-sum-v1:repair-dispatch:1",
                "approval_request_id":format!("disclose-{root}:model:approval"),
                "preview":report,
            },
        }),
    )
    .ok()?;
    row.sequence_no = Some(history.len().checked_add(1)?.try_into().ok()?);
    row.project_id = Some(build.project_id.clone());
    row.task_id = held.task_id.clone();
    row.task_run_id = Some(root.clone());
    row.attempt_id = Some(format!("{root}:attempt:2"));
    let state = StateStore::replay(history.iter().chain([&row])).ok()?;
    let run = state.task_run(&root)?;
    (run.repair_dispatch()?.sequence == row.sequence_no?
        && run.budget.steps_used == 1
        && run.budget.model_calls_used == 1
        && run.reported_token_budget()?.records().is_empty())
    .then_some(row)
}

#[cfg(test)]
pub(in super::super) fn check_locked_start(
    build: &BuildIntent,
    history: &[EventEnvelope],
    report: &Value,
    fee: impl Fn() -> RepairFeeOnce,
) {
    use crate::approval_contract::{record_fixed_disclosure, ApprovalDecision, ApprovalScope};
    use crate::event_log::EventLog;
    use crate::loop_controller::source_patch;

    for interrupted in [false, true] {
        let runtime = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let mut config = RuntimeConfig::default_for_project("project").unwrap();
        config.data_root = runtime.path().to_owned();
        let root = source_patch::identity(&config, workspace.path()).unwrap();
        let mut log = EventLog::open(config.events_path()).unwrap();
        for row in history {
            log.append(row.clone()).unwrap();
        }
        drop(log);
        // Exercise the two real pinned ledgers after the synthetic input check.
        // No build, source publication, or external request is performed here.
        let locked = |initialize, action: &mut dyn FnMut(&PinnedApprovalLedger<'_>)| {
            source_patch::with_original_inputs(
                &config,
                workspace.path(),
                &root,
                TARGET,
                initialize,
                || Some(()),
                |ledger, ()| {
                    action(&ledger);
                    Some(())
                },
            )
            .unwrap();
        };
        let expected = &fee().review_sha256;
        for decision in [None, Some(ApprovalDecision::Approve(ApprovalScope::Once))] {
            locked(decision.is_none(), &mut |ledger| {
                assert!(commit_start(build, ledger, report, fee()).is_none());
                let request = disclosure::bound_request(build, ledger, report, expected).unwrap();
                record_fixed_disclosure(
                    ledger.parent,
                    ledger.metadata,
                    ledger.raw_lines,
                    ledger.records,
                    request,
                    decision.clone(),
                )
                .unwrap();
            });
        }
        locked(false, &mut |ledger| {
            assert_eq!(ledger.events.len(), 6);
            let events = fs::read(config.events_path()).unwrap();
            let approvals = fs::read(config.approvals_path()).unwrap();
            let mut refused = fee();
            refused.local_limit_nusd = 0;
            assert!(commit_start(build, ledger, report, refused).is_none());
            assert_eq!(fs::read(config.events_path()).unwrap(), events);
            assert_eq!(fs::read(config.approvals_path()).unwrap(), approvals);
            if interrupted {
                let row = charge(build, ledger.events, report, &fee()).unwrap();
                ledger
                    .append_original_events(&build.project_id, &[row])
                    .unwrap();
            } else {
                assert_eq!(
                    commit_start(build, ledger, report, fee())
                        .unwrap()
                        .sequence_no,
                    Some(7)
                );
            }
        });
        let before = fs::read(config.events_path()).unwrap();
        let approvals = fs::read(config.approvals_path()).unwrap();
        locked(false, &mut |ledger| {
            assert_eq!(ledger.events.len(), 7);
            let request = disclosure::bound_request(build, ledger, report, expected).unwrap();
            let status = ledger.records[&request.request_id].status;
            assert_eq!(
                status,
                if interrupted {
                    ApprovalStatus::Approved
                } else {
                    ApprovalStatus::Consumed
                }
            );
            assert!(commit_start(build, ledger, report, fee()).is_none());
        });
        assert_eq!(fs::read(config.events_path()).unwrap(), before);
        assert_eq!(fs::read(config.approvals_path()).unwrap(), approvals);
    }
}
