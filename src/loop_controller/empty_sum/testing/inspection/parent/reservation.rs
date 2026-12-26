use super::*;
use crate::domain::repair_claim::RepairClaim;
use crate::loop_controller::{empty_sum, source_patch};
use crate::model_call_store::ModelCallStore;
use crate::model_economics::reservation::CallReservation;

mod quote;

/// Without a review digest, quote only. With one, commit the exact reviewed hold.
/// Neither operation consumes disclosure approval or sends a model request.
pub fn plan_repair(
    config: &Path,
    task: &str,
    workspace: &Path,
    key: &str,
    expected_build: &str,
    quote_path: &Path,
    expected_review: Option<&str>,
) -> Option<Value> {
    let price = quote::read(quote_path)?;
    with_repair_inputs(
        config,
        task,
        workspace,
        key,
        expected_build,
        |config, build, ledger, verified, source| {
            if !ledger.can_append_original_event() {
                return None;
            }
            let root = root_id(build)?;
            let limit = config.reported_token_limit?;
            let failure = verified.failed_parent?["failure_sequence"].as_u64()?;
            let (event, claim) = prepare(build, ledger.events, key, failure, limit, &price)?;
            let hold = VerifiedReservation {
                claim,
                token_limit: limit,
                sequence: event.sequence_no?,
            };
            let diagnostic = verified.test_diagnostic?;
            ModelCallStore::open(config.model_calls_path())
                .ok()?
                .with_unused_run_identity(&root, &hold.claim.model_call_id, || {
                    let preview = preflight::preview(config, &hold, source, &diagnostic)?;
                    finish_plan(preview, expected_review, || {
                        ledger.append_original_events(&build.project_id, &[event])
                    })
                })
                .ok()?
        },
    )
}

pub(super) fn finish_plan(
    preview: Value,
    expected_review: Option<&str>,
    append: impl FnOnce() -> Option<()>,
) -> Option<Value> {
    let status = if let Some(expected) = expected_review {
        if preview["review_sha256"].as_str()? != expected {
            return None;
        }
        append()?;
        "reserved"
    } else {
        "quoted"
    };
    Some(json!({"schema":"empty-sum-v1:repair-plan:1", "status":status, "preview":preview}))
}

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
    with_repair_inputs(
        config,
        task,
        workspace,
        key,
        expected,
        |config, build, ledger, verified, _| {
            let root = root_id(build)?;
            let sequence = verified.failed_parent?["failure_sequence"].as_u64()?;
            let (event, claim) = prepare(
                build,
                ledger.events,
                key,
                sequence,
                config.reported_token_limit?,
                reservation,
            )?;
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

pub(super) fn with_repair_inputs<T>(
    config: &Path,
    task: &str,
    workspace: &Path,
    key: &str,
    expected: &str,
    finish: impl FnOnce(
        &crate::runtime_config::RuntimeConfig,
        &BuildIntent,
        &PinnedApprovalLedger<'_>,
        Inspection,
        &str,
    ) -> Option<T>,
) -> Option<T> {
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
            let source = inputs.get(empty_sum::TARGET)?;
            let verified = inspect_run(&build, &ledger, key, source)?;
            if ledger
                .records
                .values()
                .any(|r| r.request.task_run_id == root || r.request.session_id == repair_loop)
            {
                return None;
            }
            finish(&config, &build, &ledger, verified, source)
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
    if events
        .iter()
        .any(|e| conflicts(e, &child, &repair_loop, &claim.model_call_id))
    {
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

pub(super) fn conflicts(e: &EventEnvelope, child: &str, repair_loop: &str, call: &str) -> bool {
    e.attempt_id.as_deref() == Some(child)
        || e.loop_run_id.as_deref() == Some(repair_loop)
        || (e.aggregate_type == "loop_run" && e.aggregate_id == repair_loop)
        || (e.event_type == "model_call_started"
            && e.loop_run_id
                .as_deref()
                .zip(e.payload["step_id"].as_str())
                .is_some_and(|(id, step)| format!("call-{id}-{step}") == call))
        || e.payload["model_call_id"].as_str() == Some(call)
        || e.payload["repair_claim"]["model_call_id"].as_str() == Some(call)
        || e.payload["repair"]["usage"]["model_call_id"].as_str() == Some(call)
        || e.payload["repair"]["parent_loop_run_id"].as_str() == Some(repair_loop)
        || repair_loop
            .strip_suffix("-repair")
            .is_some_and(|root| e.payload["repair"]["parent_task_run_id"].as_str() == Some(root))
}

// The diagnostic comes from the original test receipt, never from the claim.
pub(in super::super) fn inspect_reservation(
    build: &BuildIntent,
    events: &[EventEnvelope],
    key: &str,
    diagnostic: &Value,
    requested: DateTime<Utc>,
    completed: DateTime<Utc>,
) -> Option<Value> {
    let (hold, parent) =
        verified_reservation(build, events, key, diagnostic, requested, completed)?;
    Some(json!({
        "schema":"empty-sum-v1:reservation-inspection:1", "status":"reserved",
        "failed_parent":parent, "attempt_id":format!("{}:attempt:2",root_id(build)?),
        "claim_sequence":hold.sequence, "reserved_nusd":hold.claim.reserved_nusd,
        "review_required":true, "repair_authorized":false,
    }))
}

pub(super) struct VerifiedReservation {
    pub(super) sequence: u64,
    pub(super) claim: RepairClaim,
    pub(super) token_limit: u64,
}

pub(super) fn verified_reservation(
    build: &BuildIntent,
    events: &[EventEnvelope],
    key: &str,
    diagnostic: &Value,
    requested: DateTime<Utc>,
    completed: DateTime<Utc>,
) -> Option<(VerifiedReservation, Value)> {
    let root = root_id(build)?;
    let claim_id = format!("{root}:repair-claim:1");
    let index = events.iter().position(|e| e.event_id == claim_id)?;
    let row = &events[index];
    let parent = super::inspect(build, &events[..index], diagnostic, requested, completed)?;
    let state = StateStore::rebuild(events).ok()?;
    let run = state.task_run(&root)?;
    let claim = run.repair_claim()?;
    let child = run.current_attempt_id.as_deref()?;
    let initial = parent["attempt_id"].as_str()?;
    let repair_loop = format!("{root}-repair");
    if claim.verification_key != key
        || claim.failure_sequence != parent["failure_sequence"].as_u64()?
        || row.sequence_no? != index as u64 + 1
        || row.attempt_id.as_deref() != Some(child)
        || row.recorded_at.parse::<DateTime<Utc>>().ok()? > Utc::now()
        || events.iter().enumerate().any(|(i, e)| {
            i != index
                && (e.event_id == claim_id
                    || conflicts(e, child, &repair_loop, &claim.model_call_id)
                    || (i > index && belongs(e, &root, initial)))
        })
    {
        return None;
    }
    let hold = VerifiedReservation {
        sequence: row.sequence_no?,
        claim: claim.clone(),
        token_limit: run.reported_token_budget()?.limit(),
    };
    Some((hold, parent))
}
