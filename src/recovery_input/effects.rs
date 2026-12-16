use super::RecoveryState;
use crate::approval_contract::{ApprovalRecord, ApprovalScope, ApprovalStatus};
use crate::audit_store::{
    CheckpointWithIntent, RecoveryCheckpoint, SideEffectAuditStatus as Status, SideEffectRecord,
};
use crate::domain::EventEnvelope;
use crate::tool_registry::SideEffectClass;
use std::collections::{BTreeMap, HashMap, HashSet};

pub(super) mod source_patch;

pub(super) fn reconcile(
    state: &RecoveryState,
    events: &[EventEnvelope],
    effects: Option<&[SideEffectRecord]>,
    checkpoints: Option<&[CheckpointWithIntent]>,
    approvals: Option<&BTreeMap<String, ApprovalRecord>>,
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
            "edit_markdown" | "edit_source" | "restore_workspace_snapshot"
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
            ("edit_source", ["started", "completed" | "failed"]) => {}
            ("edit_source", ["started"] | ["started", "uncertain"]) => *pending = true,
            ("edit_source", _) => return false,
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
            ("restore_workspace_snapshot", [_] | ["planned", "started", _])
                if matches!(
                    chain.last().unwrap().audit_status(),
                    Status::Unknown | Status::Uncertain
                ) =>
            {
                *pending = true;
            }
            ("restore_workspace_snapshot", _) => return false,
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
    let mut policies = HashMap::new();
    let mut writes = HashMap::new();
    let mut restores = HashMap::new();
    for event in events
        .iter()
        .filter(|e| e.loop_run_id.as_deref() == Some(run))
    {
        let id = event.local_event_id();
        match event.event_type.as_str() {
            "policy_decision" if approvals.is_some() => {
                policies.insert(event.event_id.as_str(), event);
            }
            "workspace_snapshot_restore_requested"
            | "workspace_snapshot_restored"
            | "workspace_snapshot_restore_failed"
            | "workspace_snapshot_restore_blocked"
            | "workspace_snapshot_restore_approval_consume_uncertain" => {
                let Some(snapshot) = event.payload["snapshot_id"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                else {
                    return false;
                };
                let restore = restores
                    .entry(format!("{snapshot}:restore"))
                    .or_insert((None, None));
                let slot = if event.event_type == "workspace_snapshot_restore_requested" {
                    &mut restore.0
                } else {
                    &mut restore.1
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
            "source_patch_started" => {
                if writes.insert("step-1", event).is_some() {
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
    let source = chains.get(&(run, "step-1:side-effect"));
    if !source_patch::matches_history(state, events, source.map(Vec::as_slice), approvals, pending)
    {
        return false;
    }
    for (&(owner, id), chain) in &chains {
        if owner != run {
            continue;
        }
        if chain[0].tool_id == "edit_source" {
            if id != "step-1:side-effect" {
                return false;
            }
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
        if !restores.contains_key(id) {
            *pending = true;
        }
    }
    let mut used = HashSet::new();
    for (id, (request, result)) in restores {
        let Some(request) = request else {
            return false;
        };
        let chain = chains.get(&(run, id.as_str()));
        if effects.is_some() && chain.is_none_or(|rows| rows.len() != 3) {
            *pending = true;
        }
        let status = chain
            .and_then(|rows| rows.last())
            .map(|r| r.audit_status())
            .filter(|s| !matches!(s, Status::Planned | Status::Started | Status::Unknown));
        let outcome = if let Some(end) = result {
            let Some(expected) = restore_outcome(request, end) else {
                return false;
            };
            if status.is_some_and(|actual| actual != expected) {
                return false;
            }
            *pending |= expected == Status::Uncertain;
            Some(expected)
        } else {
            *pending = true;
            status
        };
        if let Some(grants) = approvals {
            let payload = &request.payload;
            let (Some(key), Some(step), Some(policy)) = (
                payload["approval_request_id"].as_str(),
                payload["step_id"].as_str(),
                payload["policy_event_id"].as_str(),
            ) else {
                return false;
            };
            let (Some(grant), Some(capture), Some(decision)) =
                (grants.get(key), captures.get(step), policies.remove(policy))
            else {
                return false;
            };
            if !used.insert(key) || !restore_grant_matches(state, request, capture, decision, grant)
            {
                return false;
            }
            // Either journal may be the last surviving evidence of an attempted write.
            match outcome {
                Some(Status::Completed | Status::Failed) => {
                    if grant.status != ApprovalStatus::Consumed {
                        return false;
                    }
                }
                Some(Status::Blocked) if grant.status == ApprovalStatus::Approved => return false,
                _ => *pending |= grant.status == ApprovalStatus::Consumed,
            }
        }
    }
    if let Some(grants) = approvals {
        *pending |= grants.values().any(|grant| {
            let req = &grant.request;
            req.project_id == state.goal.project_id
                && req.session_id == run
                && req.task_run_id == state.task_run.task_run_id
                && req.tool_id == "restore_workspace_snapshot"
                && grant.status == ApprovalStatus::Consumed
                && !used.contains(req.request_id.as_str())
        });
    }
    for (step, start) in writes {
        let key = format!("{step}:side-effect");
        let chain = chains.get(&(run, key.as_str()));
        if chain.is_some_and(|c| start.payload["tool_id"] != c[0].tool_id) {
            return false;
        }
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
        if start.event_type == "source_patch_started"
            && (start.payload["path"] != *path
                || before.recoverability != crate::audit_store::WORKSPACE_WRITE_UNCERTAIN
                || captures.contains_key(step)
                || pair.get(1).is_some_and(|r| {
                    r.checkpoint.recoverability != "verified_local_workspace_restore_or_escalate"
                }))
        {
            return false;
        }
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

fn restore_grant_matches(
    state: &RecoveryState,
    request: &EventEnvelope,
    capture: &EventEnvelope,
    policy: &EventEnvelope,
    grant: &ApprovalRecord,
) -> bool {
    let payload = &request.payload;
    let (Some(snapshot), Some(path), Some(hash)) = (
        payload["snapshot_id"].as_str(),
        payload["relative_path"].as_str(),
        payload["expected_after_hash"].as_str(),
    ) else {
        return false;
    };
    let req = &grant.request;
    capture.sequence_no < policy.sequence_no
        && policy.sequence_no < request.sequence_no
        && capture.payload["snapshot_id"] == snapshot
        && capture.payload["relative_path"] == path
        && policy.step_id.as_deref() == payload["step_id"].as_str()
        && policy.payload["tool_id"] == "restore_workspace_snapshot"
        && policy.payload["decision"] == "require_human_approval"
        && req.project_id == state.goal.project_id
        && req.session_id == state.loop_run.loop_run_id
        && req.task_run_id == state.task_run.task_run_id
        && req.tool_id == "restore_workspace_snapshot"
        && req.data_class == "metadata_only"
        && grant.scope == Some(ApprovalScope::Once)
        && grant
            .resolved_at
            .is_some_and(|at| req.created_at <= at && at < req.expires_at)
        && crate::workspace_snapshot::validate_content_hash(hash).is_ok()
        && req.capability
            == crate::loop_controller::snapshot_restore_capability(snapshot, path, hash)
}

fn restore_outcome(request: &EventEnvelope, end: &EventEnvelope) -> Option<Status> {
    let matches_field = |name: &str| {
        request.payload[name]
            .as_str()
            .is_some_and(|value| !value.trim().is_empty() && end.payload[name] == value)
    };
    if request.sequence_no >= end.sequence_no
        || !matches_field("step_id")
        || request.attempt_id != end.attempt_id
    {
        return None;
    }
    let same_path = matches_field("relative_path");
    let same_grant = matches_field("approval_request_id");
    match end.event_type.as_str() {
        "workspace_snapshot_restored" if same_path => Some(Status::Completed),
        "workspace_snapshot_restore_failed" if same_path => Some(Status::Failed),
        "workspace_snapshot_restore_blocked"
            if same_grant && end.payload["reason"] == "approval_not_consumed" =>
        {
            Some(Status::Blocked)
        }
        "workspace_snapshot_restore_approval_consume_uncertain"
            if same_grant && end.payload["reason"] == "approval_consume_uncertain" =>
        {
            Some(Status::Uncertain)
        }
        _ => None,
    }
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
