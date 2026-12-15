use super::RecoveryState;
use crate::audit_store::{
    CheckpointWithIntent, RecoveryCheckpoint, SideEffectAuditStatus as Status, SideEffectRecord,
};
use crate::domain::EventEnvelope;
use crate::tool_registry::SideEffectClass;
use std::collections::HashMap;

pub(super) fn reconcile(
    state: &RecoveryState,
    events: &[EventEnvelope],
    effects: Option<&[SideEffectRecord]>,
    checkpoints: Option<&[CheckpointWithIntent]>,
    pending: &mut bool,
) -> bool {
    let run = state.loop_run.loop_run_id.as_str();
    let mut chains = HashMap::<_, Vec<&SideEffectRecord>>::new();
    for row in effects.unwrap_or_default() {
        if row.loop_run_id == run && row.goal_id != state.goal.goal_id {
            return false;
        }
        if matches!(row.audit_status(), Status::Unknown | Status::Uncertain) {
            *pending = true;
        }
        // Read-only invocations can reuse the same step and only emit a terminal.
        if matches!(
            row.tool_id.as_str(),
            "edit_markdown" | "restore_workspace_snapshot"
        ) {
            if SideEffectClass::from_audit_label(&row.class) != SideEffectClass::WorkspaceWrite {
                return false;
            }
            chains
                .entry((row.loop_run_id.as_str(), row.side_effect_id.as_str()))
                .or_default()
                .push(row);
        } else if matches!(row.audit_status(), Status::Started | Status::Planned) {
            *pending = true;
        }
    }
    for chain in chains.values() {
        let first = chain[0];
        if chain
            .iter()
            .any(|r| r.goal_id != first.goal_id || r.tool_id != first.tool_id)
        {
            return false;
        }
        let states: Vec<_> = chain.iter().map(|r| r.status.as_str()).collect();
        match (first.tool_id.as_str(), states.as_slice()) {
            (
                "edit_markdown",
                ["started", "completed"]
                | ["started", "completed", "verification_failed"]
                | ["started", "failed"],
            ) => {}
            (
                "restore_workspace_snapshot",
                ["planned", "started", "completed" | "failed" | "blocked"],
            ) => {}
            // Legacy single terminal rows are not proof of a paired invocation.
            (_, ["completed" | "failed" | "blocked"]) => {}
            (_, ["planned"] | ["started"] | ["planned", "started"]) => *pending = true,
            _ if chain
                .iter()
                .any(|r| matches!(r.audit_status(), Status::Unknown | Status::Uncertain)) =>
            {
                *pending = true
            }
            _ => return false,
        }
    }
    let mut by_step = HashMap::<_, Vec<_>>::new();
    for row in checkpoints
        .unwrap_or_default()
        .iter()
        .filter(|r| r.checkpoint.loop_run_id == run)
    {
        if row.checkpoint.goal_id != state.goal.goal_id {
            return false;
        }
        if let Some(step) = row.checkpoint.step_id.as_deref() {
            by_step.entry(step).or_default().push(row);
        }
    }
    let mut captures = HashMap::new();
    let mut writes = HashMap::new();
    let mut restores = HashMap::new();
    for event in events
        .iter()
        .filter(|e| e.loop_run_id.as_deref() == Some(run))
    {
        let id = event.local_event_id();
        match event.event_type.as_str() {
            "workspace_snapshot_restore_requested" | "workspace_snapshot_restored" => {
                let Some(snapshot) = event.payload["snapshot_id"].as_str() else {
                    return false;
                };
                let restore = restores
                    .entry(format!("{snapshot}:restore"))
                    .or_insert((None, None));
                let slot = if event.event_type == "workspace_snapshot_restored" {
                    &mut restore.1
                } else {
                    &mut restore.0
                };
                if slot.replace(event).is_some() {
                    return false;
                }
            }
            "workspace_snapshot_captured" => {
                let Some(step) = id.strip_suffix(":snapshot_captured") else {
                    return false;
                };
                if captures.insert(step, event).is_some() {
                    return false;
                }
            }
            "model_action_started" if event.payload["tool_id"] == "edit_markdown" => {
                let Some(step) = id.strip_suffix(":action_started") else {
                    return false;
                };
                if writes.insert(step, event).is_some() {
                    return false;
                }
            }
            _ => {}
        }
    }
    for (&(owner, id), chain) in &chains {
        if owner != run {
            continue;
        }
        if chain[0].tool_id == "edit_markdown" {
            if chain[0].status == "started"
                && !id
                    .strip_suffix(":side-effect")
                    .is_some_and(|step| writes.contains_key(step))
            {
                *pending = true;
            }
            continue;
        }
        let Some((Some(request), result)) = restores.remove(id) else {
            *pending = true;
            continue;
        };
        let completed = chain.last().is_some_and(|r| r.status == "completed");
        if let Some(done) = result {
            if !completed
                || request.sequence_no >= done.sequence_no
                || request.payload["step_id"] != done.payload["step_id"]
                || request.payload["relative_path"] != done.payload["relative_path"]
            {
                return false;
            }
        } else if completed {
            *pending = true;
        }
    }
    if effects.is_some() && !restores.is_empty() {
        *pending = true;
    }
    for (step, start) in writes {
        let key = format!("{step}:side-effect");
        let chain = chains.get(&(run, key.as_str()));
        if effects.is_some() && chain.is_none_or(|c| c[0].status != "started") {
            *pending = true;
        }
        if checkpoints.is_none() {
            continue;
        }
        let Some(pair) = by_step.remove(step) else {
            *pending = true;
            continue;
        };
        let before = &pair[0].checkpoint;
        let [path] = before.files.as_slice() else {
            return false;
        };
        let mut refs = vec![key.clone()];
        if let Some(capture) = captures.get(step) {
            let Some(id) = capture.payload["snapshot_id"].as_str() else {
                return false;
            };
            if id.is_empty()
                || capture.sequence_no >= start.sequence_no
                || capture.payload["relative_path"] != *path
                || capture.payload["before_hash"].as_str().is_none_or(|hash| {
                    crate::workspace_snapshot::validate_content_hash(hash).is_err()
                })
            {
                return false;
            }
            refs.push(format!("snapshot:{id}"));
        }
        if before.side_effect_refs != refs
            || before.checkpoint_id != format!("{step}:checkpoint:before-write")
        {
            return false;
        }
        if pair.len() == 1 {
            *pending = true;
            continue;
        }
        if pair.len() != 2
            || !checkpoint_pair(
                step,
                pair[0],
                pair[1],
                chain.map(|c| c.last().unwrap().status.as_str()),
                pending,
            )
        {
            return false;
        }
    }
    if by_step
        .values()
        .flatten()
        .any(|r| r.expected_after_hash.is_some())
    {
        *pending = true;
    }
    true
}

fn checkpoint_pair(
    step: &str,
    intent: &CheckpointWithIntent,
    result: &CheckpointWithIntent,
    status: Option<&str>,
    pending: &mut bool,
) -> bool {
    let before = &intent.checkpoint;
    let after = &result.checkpoint;
    if before.files != after.files
        || before.side_effect_refs != after.side_effect_refs
        || result.expected_after_hash.is_some()
    {
        return false;
    }
    let (suffix, outcome, recovery) = match after.recoverability.as_str() {
        "verified_local_workspace_restore_or_escalate" => ("after-write", "completed", false),
        "verification_failed_local_workspace_restore_or_escalate" => {
            ("verification-failed", "verification_failed", true)
        }
        "write_failed_local_workspace_restore_or_escalate" => ("write-failed", "failed", true),
        crate::audit_store::WORKSPACE_WRITE_UNCERTAIN => ("write-failed", "uncertain", true),
        _ => return false,
    };
    *pending |= recovery;
    if after.checkpoint_id != format!("{step}:checkpoint:{suffix}")
        || status.is_some_and(|s| s != "started" && s != outcome)
    {
        return false;
    }
    let observed = RecoveryCheckpoint::from_metadata(after.clone());
    let Some(hash) = observed.before_hash.as_deref() else {
        return false;
    };
    let unavailable =
        outcome == "uncertain" && after.diff_boundary == format!("before={hash};after=unavailable");
    if (!observed.hash_metadata_consistent() && !unavailable)
        || before.diff_boundary != format!("before={hash};after=pending")
    {
        return false;
    }
    let Some(expected) = intent.expected_after_hash.as_deref() else {
        *pending = true;
        return true;
    };
    match outcome {
        "failed" => observed.after_hash == observed.before_hash,
        "uncertain" => true,
        _ => observed.after_hash.as_deref() == Some(expected),
    }
}
