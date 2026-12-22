//! Explicit lifecycle writes only. Never run a build, test or model here.
use super::*;
use crate::loop_controller::{empty_sum, source_patch};

fn event(
    build: &BuildIntent,
    sequence: usize,
    kind: &str,
    payload: Value,
) -> Option<EventEnvelope> {
    let root = root_id(build)?;
    let mut row = EventEnvelope::new(
        "task_run",
        format!("{root}:{kind}"),
        kind,
        &root,
        &root,
        payload,
    )
    .ok()?;
    row.sequence_no = Some(sequence.try_into().ok()?);
    row.project_id = Some(build.project_id.clone());
    row.task_id = Some(build.metadata["reproduction_key"].as_str()?.into());
    row.attempt_id = (kind != "task_run_started").then(|| format!("{root}:attempt:1"));
    row.task_run_id = Some(root);
    Some(row)
}

pub fn begin_reproduction(
    config: &Path,
    key: &str,
    workspace: &Path,
    expected: &str,
) -> Option<Value> {
    let (config, workspace_ref, build) = empty_sum::reproduction(config, key, workspace)?;
    let limit = config.reported_token_limit.filter(|n| *n > 0)?;
    if build.sha256 != expected {
        return None;
    }
    let root = root_id(&build)?;
    let attempt = format!("{root}:attempt:1");
    let (_lock, metadata, mut history) =
        source_patch::original_history(&config, &workspace_ref, empty_sum::TARGET)?;
    let dir = config
        .data_root
        .join(".steerbox")
        .join(format!("build-{}", expected.strip_prefix("sha256:")?));
    absent(&dir)?;
    if history.iter().any(|e| belongs(e, &root, &attempt)) {
        return None;
    }
    crate::workspace_read::read_verified_published_files(
        workspace,
        empty_sum::TARGET,
        empty_sum::ORIGINAL,
        Some(&empty_sum::fixed_inputs()),
        &workspace_ref,
    )?;
    // A build request also needs the event lock. Do not create a new approval ledger.
    let approvals = config.approvals_path();
    let parent = crate::audit_store::AuditParent::open(&approvals, false).ok()??;
    let mut lock = approvals.as_os_str().to_owned();
    lock.push(".lock");
    let sidecar = parent.sibling(Path::new(&lock).file_name()?).ok()?;
    let guard = sidecar.open_read().ok()?;
    if let Some(file) = &guard {
        file.try_lock().ok()?;
    }
    match (guard.as_ref(), parent.open_read().ok()?) {
        (None, None) => {}
        (Some(_), Some(mut data)) => {
            let (_, records) = crate::recovery_input::read_pinned_approvals(&mut data).ok()?;
            if first_request(&build, records.values().map(|r| &r.request)).is_some()
                || records.values().any(|r| r.request.task_run_id == root)
            {
                return None;
            }
        }
        _ => return None,
    }
    let n = history.len();
    history.push(event(
        &build,
        n + 1,
        "task_run_started",
        json!({
            "budget":initial_budget(), "reported_token_limit":limit, "workspace_ref":workspace_ref,
        }),
    )?);
    history.push(event(
        &build,
        n + 2,
        "attempt_started",
        json!({"reason":"initial"}),
    )?);
    let state = StateStore::rebuild(&history).ok()?;
    if state.loops().any(|current| current.task_run_id == root)
        || state.task_run(&root)?.current_attempt_id.as_ref() != Some(&attempt)
    {
        return None;
    }
    source_patch::append_original_events(
        &config.events_path(),
        &metadata,
        &history[..n],
        &build.project_id,
        &history[n..],
    )?;
    Some(
        json!({"status":"started", "task_run_id":root, "attempt_id":attempt,
        "repair_authorized":false}),
    )
}

pub fn record_failure(
    config: &Path,
    task: &str,
    workspace: &Path,
    key: &str,
    expected: &str,
) -> Option<Value> {
    if task == key || !source_patch::valid_key(key) {
        return None;
    }
    with_mode_intent(
        config,
        task,
        workspace,
        Mode::Reproduce,
        None,
        |build, ledger, sources| {
            if build.sha256 != expected {
                return None;
            }
            let requested = first_request(&build, ledger.records.values().map(|r| &r.request))?;
            let result = inspect_run(&build, &ledger, key, sources.get(empty_sum::TARGET)?)?;
            let (pending, report) = failure_batch(
                &build,
                ledger.events,
                &result.test_diagnostic?,
                requested,
                result.completed_at?,
            )?;
            ledger.append_original_events(&build.project_id, &pending)?;
            Some(report)
        },
    )
}

pub(super) fn failure_batch(
    build: &BuildIntent,
    events: &[EventEnvelope],
    diagnostic: &Value,
    requested: DateTime<Utc>,
    completed: DateTime<Utc>,
) -> Option<([EventEnvelope; 3], Value)> {
    let refs = references(build, diagnostic)?;
    let n = events.len();
    let pending = [
        event(
            build,
            n + 1,
            "task_run_verification_failure_consumed",
            json!({}),
        )?,
        event(
            build,
            n + 2,
            "task_run_evidence",
            json!({"evidence_refs":refs}),
        )?,
        event(
            build,
            n + 3,
            "attempt_finished",
            json!({
                "status":"failed", "verification_status":"functional_test_failed",
                "artifact_refs":[], "evidence_refs":refs,
            }),
        )?,
    ];
    let mut combined = events.to_vec();
    combined.extend_from_slice(&pending);
    let report = super::inspect(build, &combined, diagnostic, requested, completed)?;
    Some((pending, report))
}
