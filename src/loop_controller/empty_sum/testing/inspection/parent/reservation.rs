use super::*;
use crate::domain::repair_claim::RepairClaim;
use crate::loop_controller::{empty_sum, source_patch};
use crate::model_call_store::ModelCallStore;
use crate::model_economics::reservation::CallReservation;

/// Reserve one child for a trusted host. Never dispatch, consume approval or publish.
/// None can mean an uncertain append; inspect history before taking further action.
pub fn reserve_repair(
    config: &Path,
    task: &str,
    workspace: &Path,
    key: &str,
    expected: &str,
    reservation: &CallReservation,
) -> Option<RepairClaim> {
    if task == key || !source_patch::valid_key(key) {
        return None;
    }
    let (config, workspace_ref, build) = empty_sum::reproduction(config, task, workspace)?;
    if build.sha256 != expected {
        return None;
    }
    let root = root_id(&build)?;
    let repair_loop = format!("{root}-repair");
    source_patch::with_original_inputs(
        &config,
        workspace,
        &workspace_ref,
        empty_sum::TARGET,
        false,
        || {
            crate::workspace_read::read_verified_published_files(
                workspace,
                empty_sum::TARGET,
                empty_sum::ORIGINAL,
                Some(&empty_sum::fixed_inputs()),
                &workspace_ref,
            )
        },
        |ledger, inputs| {
            crate::provider_runner::check_repair_reservations(
                &config.events_path(),
                &repair_loop,
                &root,
            )
            .ok()?;
            let verified = inspect_run(&build, &ledger, key, inputs.get(empty_sum::TARGET)?)?;
            let sequence = verified.failed_parent?["failure_sequence"].as_u64()?;
            let (event, claim) = prepare(
                &build,
                ledger.events,
                key,
                sequence,
                config.reported_token_limit?,
                reservation,
            )?;
            if ledger
                .records
                .values()
                .any(|r| r.request.task_run_id == root || r.request.session_id == repair_loop)
            {
                return None;
            }
            ModelCallStore::open(config.model_calls_path())
                .ok()?
                .with_unused_run_identity(&root, &claim.model_call_id, || {
                    ledger.append_original_events(&build.project_id, &[event])
                })
                .ok()??;
            Some(claim)
        },
    )
}

pub(super) fn prepare(
    build: &BuildIntent,
    events: &[EventEnvelope],
    key: &str,
    sequence: u64,
    limit: u64,
    reservation: &CallReservation,
) -> Option<(EventEnvelope, RepairClaim)> {
    let root = root_id(build)?;
    let child = format!("{root}:attempt:2");
    let state = StateStore::rebuild(events).ok()?;
    let run = state.task_run(&root)?;
    if run.reported_token_budget()?.limit() != limit {
        return None;
    }
    let claim = RepairClaim::derive(run, &build.project_id, sequence, key, reservation)?;
    let repair_loop = format!("{root}-repair");
    if events.iter().any(|e| {
        e.attempt_id.as_ref() == Some(&child)
            || e.loop_run_id.as_ref() == Some(&repair_loop)
            || (e.aggregate_type == "loop_run" && e.aggregate_id == repair_loop)
            || (e.event_type == "model_call_started"
                && e.loop_run_id
                    .as_deref()
                    .zip(e.payload["step_id"].as_str())
                    .is_some_and(|(id, step)| format!("call-{id}-{step}") == claim.model_call_id))
            || e.payload["model_call_id"].as_str() == Some(&claim.model_call_id)
            || e.payload["repair_claim"]["model_call_id"].as_str() == Some(&claim.model_call_id)
    }) {
        return None;
    }
    let mut event = EventEnvelope::new(
        "task_run",
        format!("{root}:repair-claim:1"),
        "attempt_started",
        &root,
        &root,
        claim.payload(&root),
    )
    .ok()?;
    event.sequence_no = Some((events.len() + 1).try_into().ok()?);
    event.project_id = Some(build.project_id.clone());
    event.task_id = Some(run.task_id.clone());
    event.task_run_id = Some(root.clone());
    event.attempt_id = Some(child);
    let mut combined = events.to_vec();
    combined.push(event.clone());
    let rebuilt = StateStore::rebuild(&combined).ok()?;
    (rebuilt.task_run(&root)?.repair_claim() == Some(&claim)).then_some((event, claim))
}
