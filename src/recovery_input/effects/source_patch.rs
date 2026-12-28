//! One local publication per run. File change precedes the independent byte check.
use super::*;
use crate::domain::{RepairPublication, TaskRun, VerificationResult, VerificationStatus};
use crate::recovery_input::reconcile::same_call_context;
#[cfg(all(test, unix))]
use sha2::{Digest, Sha256};

pub(super) fn matches_history(
    state: &RecoveryState,
    events: &[EventEnvelope],
    chain: Option<&[&SideEffectRecord]>,
    approvals: Option<&BTreeMap<String, ApprovalRecord>>,
    pending: &mut bool,
) -> bool {
    let context = PublicationContext {
        project_id: &state.goal.project_id,
        recovery_goal: Some(&state.goal),
        run: &state.loop_run.loop_run_id,
        task_id: &state.task_run.task_id,
        task_run_id: &state.task_run.task_run_id,
        attempt: state.task_run.current_attempt_id.as_deref(),
        repair: state
            .task_run
            .repair_publication()
            .map(|p| (&state.task_run, p)),
    };
    check_history(&context, events, chain, approvals, pending)
}

struct PublicationContext<'a> {
    project_id: &'a str,
    recovery_goal: Option<&'a crate::domain::GoalContract>,
    run: &'a str,
    task_id: &'a str,
    task_run_id: &'a str,
    attempt: Option<&'a str>,
    repair: Option<(&'a TaskRun, &'a RepairPublication)>,
}

/// Verify one historical publication. The caller validates the target and compares
/// current bytes; matching bytes do not establish which run last wrote them.
pub(crate) fn verified_publication(
    config: &crate::runtime_config::RuntimeConfig,
    key: &str,
    events_file: &mut std::fs::File,
    approvals_file: &mut std::fs::File,
) -> Option<VerifiedPublicationHistory> {
    use crate::recovery_input::{io, reconcile, AUDIT_CAP, EVENT_CAP};
    let history = io::read_pinned(events_file, EVENT_CAP).ok()?;
    let ledger = io::read_pinned(approvals_file, AUDIT_CAP).ok()?;
    let events = reconcile::decode_events(&reconcile::lines(&history).ok()?).ok()?;
    let approval_lines = reconcile::lines(&ledger).ok()?;
    let approvals = reconcile::decode_approvals(&approval_lines).ok()?;
    let run = format!("loop-{key}");
    let goal_id = format!("goal-{key}");
    let task = format!("task-{key}");
    let attempt = format!("{run}:attempt:1");
    let mut selected = Vec::new();
    // A conflicting claim on this run must not disappear during selection.
    for event in events.iter().filter(|event| {
        reconcile::belongs_to_loop(event, &run)
            || event.correlation_id == run
            || (event.aggregate_type == "loop_run" && event.aggregate_id == run)
            || event.task_run_id.as_deref() == Some(&task)
            || event.payload["task_run_id"] == task
            || event.attempt_id.as_deref() == Some(&attempt)
            || event.payload["attempt_id"] == attempt
    }) {
        if !reconcile::run_identity_matches(event, &run, &config.project_ref, &goal_id, &task)
            || !publication_identity_matches(event, &run, &task, &attempt)
        {
            return None;
        }
        selected.push(event);
    }
    let [begin, step, policy, auth, start, change, verified, done, end] = selected.as_slice()
    else {
        return None;
    };
    if begin.event_type != "loop_started"
        || begin.payload["status"] != "running"
        || begin.payload.get("repair_publication").is_some()
        || begin.local_event_id() != format!("{run}:started")
        || step.event_type != "step_started"
        || step.local_event_id() != "step-1:started"
        || step.payload["step_no"] != 1
        || step.payload["phase"] != "act"
        || policy.event_type != "policy_decision"
        || auth.event_type != "source_patch_authorized"
        || auth.payload["verification_required"] != "source_readback_v1"
        || start.event_type != "source_patch_started"
        || change.event_type != "file_change_recorded"
        || verified.event_type != "source_bytes_verified"
        || !verified.payload["verification_result"].is_object()
        || done.event_type != "step_completed"
        || done.local_event_id() != "step-1:completed"
        || end.event_type != "loop_completed"
        || end.payload["status"] != "completed"
        || end.local_event_id() != format!("{run}:completed")
    {
        return None;
    }
    let context = PublicationContext {
        project_id: &config.project_ref,
        recovery_goal: None,
        run: &run,
        task_id: &task,
        task_run_id: &task,
        attempt: Some(&attempt),
        repair: None,
    };
    let mut pending = false;
    if !check_history(&context, &events, None, Some(&approvals), &mut pending) || pending {
        return None;
    }
    Some(VerifiedPublicationHistory {
        proposal_source: publication_source(auth, &events).ok()?,
        authorized: (*auth).clone(),
        verified: (*verified).clone(),
        completion_sequence: end.sequence_no?,
        raw_lines: approval_lines.len(),
        approvals,
        events,
    })
}

pub(crate) struct VerifiedPublicationHistory {
    pub(crate) proposal_source: Option<crate::recovery_input::proposal::VerifiedProposalSource>,
    pub(crate) authorized: EventEnvelope,
    pub(crate) verified: EventEnvelope,
    pub(crate) completion_sequence: u64,
    pub(crate) raw_lines: usize,
    pub(crate) approvals: BTreeMap<String, ApprovalRecord>,
    pub(crate) events: Vec<EventEnvelope>,
}

/// Replay the contiguous publication against the projected start. This checks
/// event evidence only, never a live approval or the current workspace.
pub(crate) fn verified_repair_publication_block<'a>(
    project: &str,
    task: &TaskRun,
    block: [&'a EventEnvelope; 9],
) -> Option<(&'a EventEnvelope, &'a EventEnvelope)> {
    use crate::recovery_input::reconcile;
    use chrono::{DateTime, Utc};

    let publication = task.repair_publication()?;
    let root = &task.task_run_id;
    let run = format!("{root}-repair");
    let goal = format!("goal-{run}");
    let attempt = task.current_attempt_id.as_deref()?;
    let [begin, step, policy, auth, start, change, verified, done, end] = block;
    let binding = &begin.payload["repair_publication"];
    let settlement = binding["settlement_sequence"].as_u64()?;
    if begin.event_type != "loop_started"
        || begin.event_id != format!("{run}:started")
        || begin.aggregate_type != "loop_run"
        || begin.aggregate_id != run
        || begin.project_id.as_deref() != Some(project)
        || begin.goal_id.as_ref() != Some(&goal)
        || begin.task_run_id.as_ref() != Some(root)
        || begin.loop_run_id.as_ref() != Some(&run)
        || begin.correlation_id != run
        || begin.task_id.as_ref() != Some(&task.task_id)
        || begin.attempt_id.as_deref() != Some(attempt)
        || begin.step_id.is_some()
        || begin.payload["status"] != "running"
        || binding["schema"] != "empty-sum-v1:publication-start:1"
        || binding["approval_request_id"] != format!("publish-{root}:source:approval")
        || binding["publication_sha256"] != publication.publication_sha256
        || binding["after_sha256"] != publication.after_sha256
        || settlement >= publication.sequence
        || task.publication_digest(project, settlement, &publication.after_sha256)?
            != publication.publication_sha256
        || step.event_type != "step_started"
        || step.local_event_id() != "step-1:started"
        || step.payload["step_no"] != 1
        || step.payload["phase"] != "act"
        || policy.event_type != "policy_decision"
        || policy.payload["tool_id"] != "edit_source"
        || policy.payload["risk_level"] != "high"
        || policy.payload["decision"] != "require_human_approval"
        || policy.payload["side_effect_class"] != "workspace_write"
        || auth.event_type != "source_patch_authorized"
        || auth.payload["approval_request_id"] != binding["approval_request_id"]
        || start.event_type != "source_patch_started"
        || start.payload["side_effect_class"] != "workspace_write"
        || change.event_type != "file_change_recorded"
        || change.payload["tool_id"] != "edit_source"
        || change.payload["recipe_ref"] != "source-patch-workspace"
        || verified.event_type != "source_bytes_verified"
        || done.event_type != "step_completed"
        || done.local_event_id() != "step-1:completed"
        || end.event_type != "loop_completed"
        || end.local_event_id() != format!("{run}:completed")
        || end.payload["status"] != "completed"
    {
        return None;
    }
    let utc = |value: &str| {
        DateTime::parse_from_rfc3339(value)
            .ok()
            .filter(|time| time.offset().local_minus_utc() == 0)
    };
    let mut previous = None;
    for (index, event) in block.into_iter().enumerate() {
        let occurred = utc(&event.occurred_at)?;
        let recorded = utc(&event.recorded_at)?;
        if event.sequence_no? != publication.sequence.checked_add(index as u64)?
            || event.schema_version != 1
            || event.portfolio_id.is_some()
            || event.causation_id.is_some()
            || previous.is_some_and(|at| at > occurred)
            || occurred > recorded
            || !reconcile::run_identity_matches(event, &run, project, &goal, root)
            // Only the projected P13 start carries the original task_id.
            || (index != 0 && !publication_identity_matches(event, &run, &task.task_id, attempt))
        {
            return None;
        }
        previous = Some(recorded);
    }
    let read_at = verified.payload["verification_result"]["started_at"]
        .as_str()?
        .parse::<DateTime<Utc>>()
        .ok()?;
    let context = PublicationContext {
        project_id: project,
        recovery_goal: None,
        run: &run,
        task_id: &task.task_id,
        task_run_id: root,
        attempt: Some(attempt),
        repair: Some((task, publication)),
    };
    // For a settled repair the projected task supplies the intent. Approval
    // consumption is checked separately against the full locked history.
    if utc(&change.recorded_at)? > read_at
        || !valid_intent(&context, auth, None, &[])
        || ![policy, auth, start, change, verified]
            .into_iter()
            .all(valid_source_local_id)
        || ![start, change, verified]
            .into_iter()
            .all(|event| matches_source_action(auth, event))
        || !valid_readback(&context, auth, change, verified)
    {
        return None;
    }
    Some((verified, end))
}

#[cfg(target_os = "linux")]
fn repair_terminal_tail_event(event: &EventEnvelope, root: &str) -> bool {
    let expected = match event.event_type.as_str() {
        "task_run_repair_verified" => format!("{root}:repair:verified"),
        "attempt_finished" => format!("{root}:repair:attempt_finished"),
        "task_run_succeeded" => format!("{root}:repair:task_run_succeeded"),
        _ => return false,
    };
    event.event_id == expected
        && event.aggregate_type == "task_run"
        && event.aggregate_id == root
        && event.correlation_id == root
        && event.task_run_id.as_deref() == Some(root)
}

#[cfg(target_os = "linux")]
fn publication_task_view(task: &TaskRun) -> Option<TaskRun> {
    use crate::domain::{AttemptStatus, TaskRunStatus};
    if task.status == TaskRunStatus::Running {
        return Some(task.clone());
    }
    if task.status != TaskRunStatus::Succeeded || task.repair_verified().is_none() {
        return None;
    }
    let mut view = task.clone();
    let child = view.attempts.get_mut(1)?;
    if child.status != AttemptStatus::Succeeded
        || task.current_attempt_id.as_deref() != Some(child.attempt_id.as_str())
    {
        return None;
    }
    view.status = TaskRunStatus::Running;
    child.status = AttemptStatus::Running;
    view.finished_at = None;
    Some(view)
}

#[cfg(target_os = "linux")]
pub(crate) fn repair_publication_task_view(task: &TaskRun) -> Option<TaskRun> {
    publication_task_view(task)
}

/// The caller rebuilt this task from the locked history and checks the original
/// failure and settled proposal separately. The returned references grant no authority.
#[cfg(target_os = "linux")]
pub(crate) fn verified_repair_publication<'a>(
    project: &str,
    task: &TaskRun,
    events: &'a [EventEnvelope],
    approvals: &BTreeMap<String, ApprovalRecord>,
    build_start: Option<&EventEnvelope>,
    test_start: Option<&EventEnvelope>,
) -> Option<(&'a EventEnvelope, u64)> {
    use crate::recovery_input::reconcile;
    use chrono::{DateTime, Utc};

    let publication = task.repair_publication()?;
    let root = &task.task_run_id;
    let run = format!("{root}-repair");
    let goal = format!("goal-{run}");
    let attempt = task.current_attempt_id.as_deref()?;
    let offset = usize::try_from(publication.sequence.checked_sub(1)?).ok()?;
    let (prefix, rest) = events.split_at_checked(offset)?;
    // The publisher holds the event lock across the entire step. Do not
    // filter out interleaved events to manufacture a complete publication.
    let (block, tail) = rest.split_first_chunk::<9>()?;
    let view = publication_task_view(task)?;
    let (verified, end) = verified_repair_publication_block(project, &view, block.each_ref())?;
    let [_, _, _, auth, start, ..] = block;
    let grant = approvals.get(auth.payload["approval_request_id"].as_str()?)?;
    if end.recorded_at.parse::<DateTime<Utc>>().ok()? > Utc::now()
        || start.recorded_at.parse::<DateTime<Utc>>().ok()? >= grant.request.expires_at
        || competing_publication(prefix, tail, task.workspace_ref.as_deref()?)
    {
        return None;
    }
    let call = &task.repair_claim()?.model_call_id;
    if build_start.is_some() != task.repair_build().is_some()
        || test_start.is_some() != task.repair_test().is_some()
    {
        return None;
    }
    // The caller replayed the entire locked slice. Only the exact rows at the
    // projected positions can be exempted, even if another copy is identical.
    let check_start = |event: &EventEnvelope, sequence: u64, prior: &EventEnvelope| {
        let index = usize::try_from(sequence.checked_sub(1)?).ok()?;
        let occurred = event.occurred_at.parse::<DateTime<Utc>>().ok()?;
        (sequence > prior.sequence_no?
            && std::ptr::eq(events.get(index)?, event)
            && event.sequence_no == Some(sequence)
            && event.schema_version == 1
            && event.aggregate_type == "task_run"
            && event.aggregate_id == *root
            && event.correlation_id == *root
            && event.project_id.as_deref() == Some(project)
            && event.task_id.as_ref() == Some(&task.task_id)
            && event.task_run_id.as_ref() == Some(root)
            && event.attempt_id.as_deref() == Some(attempt)
            && prior.recorded_at.parse::<DateTime<Utc>>().ok()? <= occurred
            && occurred <= event.recorded_at.parse::<DateTime<Utc>>().ok()?)
        .then_some(())
    };
    if let Some(build) = build_start {
        let projected = task.repair_build()?;
        check_start(build, projected.sequence, end)?;
        if build.event_type != "task_run_repair_build_started"
            || build.event_id != format!("{root}:repair:build_started")
            || build.payload["schema"] != "empty-sum-v1:repair-build-start:1"
            || build.payload["verification_key"] != projected.verification_key
            || build.payload["build_intent_sha256"] != projected.build_intent_sha256
            || build.payload["publication_sha256"] != publication.publication_sha256
        {
            return None;
        }
    }
    if let Some(test) = test_start {
        let build = task.repair_build()?;
        let projected = task.repair_test()?;
        check_start(test, projected.sequence, build_start?)?;
        if test.event_type != "task_run_repair_test_started"
            || test.event_id != format!("{root}:repair:test_started")
            || test.payload["schema"] != "empty-sum-v1:repair-test-start:1"
            || test.payload["build_start_sequence"].as_u64()? != build.sequence
            || test.payload["build_intent_sha256"] != build.build_intent_sha256
            || test.payload["test_intent_sha256"] != projected.test_intent_sha256
            || test.payload["publication_sha256"] != publication.publication_sha256
            || test.payload["verification_key"] != build.verification_key
            || test.payload["approval_request_id"]
                != format!("verify-{}:test:approval", build.verification_key)
        {
            return None;
        }
    }
    if tail.iter().any(|event| {
        if build_start.is_some_and(|build| std::ptr::eq(event, build))
            || test_start.is_some_and(|test| std::ptr::eq(event, test))
        {
            return false;
        }
        if repair_terminal_tail_event(event, root)
            && test_start.is_some_and(|start| {
                event
                    .sequence_no
                    .zip(start.sequence_no)
                    .is_some_and(|(event, start)| event > start)
            })
            && event.project_id.as_deref() == Some(project)
            && event.task_id.as_ref() == Some(&task.task_id)
            && event.attempt_id.as_deref() == Some(attempt)
        {
            return false;
        }
        let p = &event.payload;
        reconcile::belongs_to_loop(event, &run)
            || event.correlation_id == run
            || event.correlation_id == *root
            || (event.aggregate_type == "loop_run" && event.aggregate_id == run)
            || (event.aggregate_type == "task_run" && event.aggregate_id == *root)
            || event.task_run_id.as_ref() == Some(root)
            || p["task_run_id"] == *root
            || p["parent_task_run_id"] == *root
            || p["parent_loop_run_id"] == run
            || p["repair"]["parent_task_run_id"] == *root
            || p["repair"]["parent_loop_run_id"] == run
            || p["repair"]["usage"]["model_call_id"] == *call
            || event.goal_id.as_ref() == Some(&goal)
            || p["goal_id"] == goal
            || task.attempts.iter().any(|a| {
                event.attempt_id.as_ref() == Some(&a.attempt_id) || p["attempt_id"] == a.attempt_id
            })
            || p["model_call_id"] == *call
            || p["repair_claim"]["model_call_id"] == *call
            || p["approval_request_id"] == grant.request.request_id
            || p["publication_sha256"] == publication.publication_sha256
    }) {
        return None;
    }
    let context = PublicationContext {
        project_id: project,
        recovery_goal: None,
        run: &run,
        task_id: &task.task_id,
        task_run_id: root,
        attempt: Some(attempt),
        repair: Some((task, publication)),
    };
    let mut pending = false;
    if !check_history(&context, events, None, Some(approvals), &mut pending) || pending {
        return None;
    }
    Some((verified, end.sequence_no?))
}

#[cfg(target_os = "linux")]
fn competing_publication(
    prefix: &[EventEnvelope],
    tail: &[EventEnvelope],
    workspace: &str,
) -> bool {
    use crate::domain::repair_claim::TARGET;
    prefix.iter().chain(tail).any(|event| {
        match event.event_type.as_str() {
            "source_patch_authorized" | "source_patch_started" | "source_bytes_verified" => {}
            "file_change_recorded" if event.payload["tool_id"] == "edit_source" => {}
            "file_change_recorded" => {
                return event.payload["workspace_root_hash"] == workspace
                    && event.payload["path"] == TARGET;
            }
            _ => return false,
        }
        let (Some(root), Some(path)) = (
            event.payload["workspace_root_hash"].as_str(),
            event.payload["path"].as_str(),
        ) else {
            return true;
        };
        crate::workspace_snapshot::validate_content_hash(root).is_err()
            || root.bytes().any(|b| b.is_ascii_uppercase())
            || path.is_empty()
            || (root == workspace && path == TARGET)
    })
}

fn publication_identity_matches(
    event: &EventEnvelope,
    run: &str,
    task: &str,
    attempt: &str,
) -> bool {
    // Policy decisions carry a step but no attempt.
    let (kind, aggregate, step, attempt) = match event.event_type.as_str() {
        "policy_decision" => ("policy", "edit_source", Some("step-1"), None),
        "step_started" | "step_completed" => ("loop_step", "step-1", Some("step-1"), Some(attempt)),
        _ => ("loop_run", run, None, Some(attempt)),
    };
    event.aggregate_type == kind
        && event.aggregate_id == aggregate
        && event.correlation_id == run
        && event.loop_run_id.as_deref() == Some(run)
        && event.project_id.is_some()
        && event.goal_id.is_some()
        && event.task_run_id.is_some()
        && event.task_id.as_deref().is_none_or(|id| id == task)
        && event.step_id.as_deref() == step
        && event.attempt_id.as_deref() == attempt
        && event.payload.is_object()
        && ["project_id", "goal_id", "task_run_id", "loop_run_id"]
            .iter()
            .all(|key| event.payload.get(*key).is_none_or(|id| !id.is_null()))
        && event.payload.get("task_id").is_none_or(|id| id == task)
        && event
            .payload
            .get("correlation_id")
            .is_none_or(|id| id == run)
        && event
            .payload
            .get("aggregate_type")
            .is_none_or(|id| id == kind)
        && event
            .payload
            .get("aggregate_id")
            .is_none_or(|id| id == aggregate)
        && event
            .payload
            .get("step_id")
            .is_none_or(|id| step.is_some_and(|expected| id == expected))
        && event.payload.get("step_no").is_none_or(|n| n == 1)
        && event
            .payload
            .get("attempt_id")
            .is_none_or(|id| attempt.is_some_and(|expected| id == expected))
}

fn valid_source_local_id(event: &EventEnvelope) -> bool {
    let expected = match event.event_type.as_str() {
        "policy_decision" => "step-1:policy",
        "source_patch_authorized" => "step-1:authorized",
        "source_patch_started" => "step-1:publish",
        "file_change_recorded" => "step-1:file_change_recorded",
        "source_bytes_verified" => "step-1:bytes_verified",
        _ => return false,
    };
    event.local_event_id() == expected
}

fn matches_source_action(auth: &EventEnvelope, event: &EventEnvelope) -> bool {
    same_call_context(auth, event)
        && event.payload["tool_id"] == "edit_source"
        && event.payload["action_id"] == "source-step-1"
        && event.payload["path"] == auth.payload["path"]
        && event.payload["workspace_root_hash"] == auth.payload["workspace_root_hash"]
        && event.payload.get("source_binding") == auth.payload.get("source_binding")
        && event.payload.get("proposal_source") == auth.payload.get("proposal_source")
        && event.payload.get("publication_sha256") == auth.payload.get("publication_sha256")
}

fn check_history(
    context: &PublicationContext<'_>,
    events: &[EventEnvelope],
    chain: Option<&[&SideEffectRecord]>,
    approvals: Option<&BTreeMap<String, ApprovalRecord>>,
    pending: &mut bool,
) -> bool {
    let run = context.run;
    let mut step_start = None;
    let mut step_end = None;
    let mut policy = None;
    let mut authorization = None;
    let mut start = None;
    let mut change = None;
    let mut verified = None;
    for event in events
        .iter()
        .filter(|e| e.loop_run_id.as_deref() == Some(run))
    {
        let source = event.payload["tool_id"] == "edit_source";
        let slot = match event.event_type.as_str() {
            "step_started" if event.step_id.as_deref() == Some("step-1") => {
                step_start = Some(event);
                continue;
            }
            "step_completed" | "step_failed" if event.step_id.as_deref() == Some("step-1") => {
                step_end = Some(event);
                continue;
            }
            "tool_call_requested"
            | "tool_call_completed"
            | "tool_call_failed"
            | "model_action_failed"
                if source =>
            {
                return false
            }
            "policy_decision" if source => &mut policy,
            "source_patch_authorized" => &mut authorization,
            "source_patch_started" => &mut start,
            "file_change_recorded" if source => &mut change,
            "source_bytes_verified" => &mut verified,
            _ => continue,
        };
        if !valid_source_local_id(event) || slot.replace(event).is_some() {
            return false;
        }
    }
    let effect = chain.filter(|rows| rows[0].tool_id == "edit_source");
    // Only the projected TaskRun can select the dedicated approval namespace.
    let request_id = if let Some((_, publication)) = context.repair {
        let Some(id) = repair_request_id(context, events, approvals, authorization) else {
            return false;
        };
        let Some(attempt) = context.attempt else {
            return false;
        };
        if step_start.is_some_and(|step| step.sequence_no <= Some(publication.sequence))
            || [authorization, start, change, verified]
                .into_iter()
                .flatten()
                .any(|event| !publication_identity_matches(event, run, context.task_id, attempt))
        {
            return false;
        }
        *pending |= authorization.is_none() || approvals.is_none();
        id
    } else {
        format!("{run}:step-1:edit_source:approval")
    };
    let grant = approvals.and_then(|records| records.get(&request_id));
    let Some(auth) = authorization else {
        *pending |= policy.is_some() || grant.is_some() || effect.is_some();
        return start.is_none() && change.is_none() && verified.is_none();
    };
    let (Some(step), Some(policy)) = (step_start, policy) else {
        return false;
    };
    if step.sequence_no >= policy.sequence_no
        || !same_call_context(step, auth)
        || policy.sequence_no >= auth.sequence_no
        || policy.step_id.as_deref() != Some("step-1")
        || policy.payload["decision"] != "require_human_approval"
        || policy.payload["side_effect_class"] != "workspace_write"
        || auth.attempt_id.is_none()
        || auth.payload["approval_request_id"] != request_id
        || auth
            .payload
            .get("verification_required")
            .is_some_and(|v| v != "source_readback_v1")
        || !valid_intent(context, auth, grant, events)
        || (approvals.is_some() && grant.is_none())
        || step_end.is_some_and(|end| {
            !same_call_context(auth, end)
                || verified.or(change).or(start).unwrap_or(auth).sequence_no >= end.sequence_no
        })
    {
        return false;
    }
    *pending |= step_end.is_none();
    let Some(start) = start else {
        *pending = true;
        return change.is_none() && verified.is_none() && effect.is_none();
    };
    let mut previous = auth;
    for event in [Some(start), change, verified].into_iter().flatten() {
        if event.sequence_no <= previous.sequence_no || !matches_source_action(auth, event) {
            return false;
        }
        previous = event;
    }
    if start.payload["side_effect_class"] != "workspace_write" {
        return false;
    }
    let status = effect
        .and_then(|rows| rows.get(1))
        .map(|r| r.status.as_str());
    let Some(end) = verified else {
        *pending = true;
        return change.is_none() || status != Some("failed");
    };
    change.is_some_and(|change| valid_readback(context, auth, change, end))
        && status.is_none_or(|s| s == "completed")
}

// StateStore has already reconstructed the start and its digest from the settlement.
// Check the independent approval ledger at event time, never against today's clock.
fn repair_request_id(
    context: &PublicationContext<'_>,
    events: &[EventEnvelope],
    approvals: Option<&BTreeMap<String, ApprovalRecord>>,
    auth: Option<&EventEnvelope>,
) -> Option<String> {
    use crate::approval_contract::{FIXED_BUILD_TTL, FIXED_PUBLICATION_TOOL};
    use chrono::{DateTime, Utc};

    let (task, publication) = context.repair?;
    let event_at = |sequence: u64| {
        events
            .get(usize::try_from(sequence.checked_sub(1)?).ok()?)
            .filter(|event| event.sequence_no == Some(sequence))
    };
    let begin = event_at(publication.sequence)?;
    let binding = &begin.payload["repair_publication"];
    let root = &task.task_run_id;
    let session = format!("publish-{root}");
    let id = format!("{session}:source:approval");
    if context.run != format!("{root}-repair")
        || begin.loop_run_id.as_deref() != Some(context.run)
        || binding["approval_request_id"] != id
        || binding["publication_sha256"] != publication.publication_sha256
        || auth.is_some_and(|event| !same_call_context(begin, event))
    {
        return None;
    }
    // An events-only assessment remains pending. A supplied ledger must match.
    let Some(records) = approvals else {
        return Some(id);
    };
    let grant = records.get(&id)?;
    let req = &grant.request;
    let settled = event_at(binding["settlement_sequence"].as_u64()?)?;
    let settled_at = settled.recorded_at.parse::<DateTime<Utc>>().ok()?;
    let started = begin.occurred_at.parse::<DateTime<Utc>>().ok()?;
    let resolved = grant.resolved_at?;
    if req.request_id != id
        || req.project_id != context.project_id
        || req.session_id != session
        || req.task_run_id != session
        || req.tool_id != FIXED_PUBLICATION_TOOL
        || req.data_class != "source_write"
        || req.summary != "Publish the reviewed repair to src/totals.rs once"
        || req.capability
            != format!(
                "empty-sum-repair-publication-v1:{}",
                publication.publication_sha256
            )
        || req.expires_at - req.created_at != FIXED_BUILD_TTL
        || req.created_at < settled_at
        || resolved < req.created_at
        || resolved > started
        || started >= req.expires_at
        || grant.scope != Some(ApprovalScope::Once)
        || records.values().any(|other| {
            let r = &other.request;
            r.request_id != id
                && (r.session_id == session
                    || r.task_run_id == session
                    || r.capability == req.capability)
        })
        || records.contains_key(&format!("{}:step-1:edit_source:approval", context.run))
    {
        return None;
    }
    if let Some(auth) = auth {
        let at = auth.occurred_at.parse::<DateTime<Utc>>().ok()?;
        if grant.status != ApprovalStatus::Consumed || at < started || at >= req.expires_at {
            return None;
        }
    } else if !matches!(
        grant.status,
        ApprovalStatus::Approved | ApprovalStatus::Consumed
    ) {
        return None;
    }
    Some(id)
}

fn valid_readback(
    context: &PublicationContext<'_>,
    auth: &EventEnvelope,
    change: &EventEnvelope,
    end: &EventEnvelope,
) -> bool {
    if end.payload["tests_run"] != false
        || end.payload["after_sha256"] != auth.payload["after_sha256"]
    {
        return false;
    }
    let Some(value) = end.payload.get("verification_result") else {
        // Legacy publishers recorded neither the requirement nor a structured result.
        return auth.payload.get("verification_required").is_none();
    };
    if !value.is_object() {
        return false;
    }
    let Ok(result) = serde_json::from_value::<VerificationResult>(value.clone()) else {
        return false;
    };
    auth.payload["verification_required"] == result.command_or_evaluator_ref
        && result.verification_id == format!("{}:step-1:source_bytes", context.run)
        && result.task_id == context.task_id
        && result.task_run_id == context.task_run_id
        && Some(&result.attempt_id) == end.attempt_id.as_ref()
        && Some(result.attempt_id.as_str()) == context.attempt
        && result.check_type == "source_bytes"
        && result.command_or_evaluator_ref == "source_readback_v1"
        && result.status == VerificationStatus::Passed
        && result.artifact_refs.len() == 1
        && auth.payload["after_sha256"] == result.artifact_refs[0]
        && chrono::DateTime::parse_from_rfc3339(&change.occurred_at)
            .is_ok_and(|at| at <= result.started_at)
        && result.started_at <= result.finished_at
        && chrono::DateTime::parse_from_rfc3339(&end.occurred_at)
            .is_ok_and(|at| result.finished_at <= at)
        && !["exit_code", "output_summary", "failure_category"]
            .iter()
            .any(|key| value.get(key).is_some())
}

fn publication_source(
    auth: &EventEnvelope,
    events: &[EventEnvelope],
) -> Result<Option<crate::recovery_input::proposal::VerifiedProposalSource>, ()> {
    use crate::recovery_input::proposal::{completed_proposal_history, VerifiedProposalSource};
    match (
        auth.payload.get("source_binding"),
        auth.payload.get("proposal_source"),
    ) {
        (None, None) => Ok(None),
        (Some(kind), None) if kind == "unbound_manual" => Ok(None),
        (Some(kind), Some(value)) if kind == "verified_model_proposal" => {
            let source: VerifiedProposalSource =
                serde_json::from_value(value.clone()).map_err(|_| ())?;
            let expected =
                completed_proposal_history(events, &source.loop_run_id, &source.task_run_id)
                    .map_err(|_| ())?;
            if source != expected
                || auth.project_id.as_ref() != Some(&source.project_id)
                || auth
                    .sequence_no
                    .is_none_or(|sequence| source.terminal_sequence >= sequence)
                || auth.payload.get("source_set_sha256").is_none()
            {
                return Err(());
            }
            Ok(Some(source))
        }
        _ => Err(()),
    }
}

fn valid_intent(
    context: &PublicationContext<'_>,
    auth: &EventEnvelope,
    grant: Option<&ApprovalRecord>,
    events: &[EventEnvelope],
) -> bool {
    let p = &auth.payload;
    let (Some(root), Some(path), Some(before), Some(after)) = (
        p["workspace_root_hash"].as_str(),
        p["path"].as_str(),
        p["before_sha256"].as_str(),
        p["after_sha256"].as_str(),
    ) else {
        return false;
    };
    if context
        .recovery_goal
        .is_some_and(|goal| !goal.is_within_scope(path))
        || before == after
        || [root, before, after].iter().any(|s| {
            crate::workspace_snapshot::validate_content_hash(s).is_err()
                || s.bytes().any(|b| b.is_ascii_uppercase())
        })
    {
        return false;
    }
    if let Some((task, publication)) = context.repair {
        use crate::domain::repair_claim::{ORIGINAL, TARGET};
        return task.workspace_ref.as_deref() == Some(root)
            && path == TARGET
            && before == ORIGINAL
            && after == publication.after_sha256
            && p["verification_required"] == "source_readback_v1"
            && p["source_binding"] == "settled_repair_v1"
            && p["publication_sha256"] == publication.publication_sha256
            && p.get("proposal_source").is_none()
            && p.get("source_set_sha256").is_none()
            && p.get("approval_sha256").is_none();
    }
    if p.get("publication_sha256").is_some() {
        return false;
    }
    let set = match (p.get("source_set_sha256"), p.get("approval_sha256")) {
        (None, None) => None,
        (Some(value), Some(_))
            if value.as_str().is_some_and(|hash| {
                crate::workspace_snapshot::validate_content_hash(hash).is_ok()
                    && !hash.bytes().any(|b| b.is_ascii_uppercase())
            }) && p["verification_required"] == "source_readback_v1" =>
        {
            value.as_str()
        }
        _ => return false,
    };
    // These are raw file digests, not the path-bound hashes in the checkpoints.
    let scoped = set.map(|set| (set, context.project_id, context.run));
    let Ok(source) = publication_source(auth, events) else {
        return false;
    };
    let Ok(approval) = crate::loop_controller::source_patch::approval_digest(
        root,
        path,
        before,
        after,
        scoped,
        source.as_ref(),
    ) else {
        return false;
    };
    if set.is_some() && p["approval_sha256"] != approval {
        return false;
    }
    let Some(intent) = approval.strip_prefix("sha256:") else {
        return false;
    };
    let Some(grant) = grant else { return true };
    let req = &grant.request;
    req.project_id == context.project_id
        && req.session_id == context.run
        && req.task_run_id == context.task_run_id
        && req.tool_id == "edit_source"
        && req.data_class == "metadata_only"
        && grant.status == ApprovalStatus::Consumed
        && grant.scope == Some(ApprovalScope::Once)
        && grant
            .resolved_at
            .is_some_and(|at| req.created_at <= at && at < req.expires_at)
        && req.capability == format!("source-edit:{intent}")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::domain::{
        AttemptReason, AttemptStatus, GoalContract, LoopBudget, LoopRun, NoProgressTracker,
        TaskRun, TaskRunStatus,
    };
    use crate::loop_controller::source_patch::apply_once;
    use crate::recovery_input::{
        RecoveryInput, RecoveryInputPaths, RecoverySource, RecoveryVerdict,
    };
    use crate::runtime_config::RuntimeConfig;
    use serde_json::{json, Value};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    #[cfg(target_os = "linux")]
    #[test]
    fn competing_publication_handles_historical_workspace_and_path_metadata() {
        use crate::domain::repair_claim::TARGET;

        let workspace = format!("sha256:{}", "a".repeat(64));
        let other = format!("sha256:{}", "b".repeat(64));
        let event = |kind: &str, payload: Value| {
            EventEnvelope::new("loop_run", "synthetic", kind, "run", "run", payload).unwrap()
        };
        let conflict = |row: EventEnvelope, expected: bool| {
            assert_eq!(
                competing_publication(std::slice::from_ref(&row), &[], &workspace),
                expected
            );
            assert_eq!(
                competing_publication(&[], std::slice::from_ref(&row), &workspace),
                expected
            );
        };
        for kind in [
            "source_patch_authorized",
            "source_patch_started",
            "source_bytes_verified",
            "file_change_recorded",
        ] {
            let payload = |root: &str, path: &str| json!({"workspace_root_hash": root, "path": path, "tool_id": "edit_source"});
            conflict(event(kind, payload(&other, TARGET)), false);
            conflict(event(kind, payload(&workspace, TARGET)), true);
            conflict(event(kind, payload(&workspace, "src/other.rs")), false);
            conflict(
                event(kind, json!({"path": TARGET, "tool_id": "edit_source"})),
                true,
            );
            conflict(
                event(
                    kind,
                    json!({"workspace_root_hash": workspace, "tool_id": "edit_source"}),
                ),
                true,
            );
        }
        // Other tools use the existing exact workspace-and-target rule, even
        // when their historical records have incomplete source metadata.
        conflict(
            event("file_change_recorded", json!({"tool_id":"other"})),
            false,
        );
        conflict(
            event(
                "file_change_recorded",
                json!({"tool_id":"other", "workspace_root_hash":workspace, "path":TARGET}),
            ),
            true,
        );
        conflict(
            event(
                "file_change_recorded",
                json!({"tool_id":"other", "workspace_root_hash":workspace, "path":"src/other.rs"}),
            ),
            false,
        );
        conflict(event("unrelated", json!({})), false);
    }

    struct Fixture {
        _project: tempfile::TempDir,
        config: RuntimeConfig,
        paths: RecoveryInputPaths,
    }

    impl Fixture {
        fn new() -> Self {
            Self::with_scoped_second(false)
        }

        fn with_scoped_second(scoped: bool) -> Self {
            fs::create_dir_all("/temp/steerbox").unwrap();
            let project = tempfile::Builder::new()
                .prefix("recover-source-")
                .tempdir_in("/temp/steerbox")
                .unwrap();
            let name = project.path().file_name().unwrap().to_str().unwrap();
            let config = RuntimeConfig::default_for_project(name).unwrap();
            config.write_json(config.config_path()).unwrap();
            let workspace = tempfile::tempdir().unwrap();
            let root = workspace.path().canonicalize().unwrap();
            fs::create_dir(root.join("src")).unwrap();
            let digest = |s: &str| format!("sha256:{:x}", Sha256::digest(s.as_bytes()));
            // Both runs deliberately share the local IDs, path and approved version.
            for key in ["first", "second"] {
                let target = root.join("src/lib.rs");
                fs::write(&target, "fn old() {}").unwrap();
                fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
                if key == "second" && scoped {
                    use crate::loop_controller::source_patch::{
                        apply_scoped_once, review_for_approval,
                    };
                    let versions = BTreeMap::from([("src/lib.rs".into(), digest("fn old() {}"))]);
                    let response = json!({
                        "decision":"complete_loop","summary":"change name","action":{
                            "schema_version":1,"action_id":"rename","tool_id":"propose_source_patch",
                            "parameters":{"path":"src/lib.rs","expected":"old","replacement":"new"},
                            "path_scope":{"root":"/workspace","allowed_paths":["src/lib.rs"]},
                            "verification":{"verifier_tool_id":"preview_source","parameters":{"path":"src/lib.rs"}}
                        }
                    }).to_string();
                    let review = review_for_approval(
                        &config.config_path(),
                        key,
                        &root,
                        &versions,
                        None,
                        response.as_bytes(),
                    )
                    .unwrap();
                    apply_scoped_once(
                        &config.config_path(),
                        key,
                        &root,
                        &versions,
                        None,
                        review["approval_sha256"].as_str().unwrap(),
                        response.as_bytes(),
                    )
                    .unwrap();
                    continue;
                }
                apply_once(
                    &config.config_path(),
                    key,
                    &root,
                    "src/lib.rs",
                    &digest("fn old() {}"),
                    &digest("fn new() {}"),
                    br#"{"expected":"old","replacement":"new"}"#.as_slice(),
                )
                .unwrap();
            }
            let paths = RecoveryInputPaths::events_only(config.events_path())
                .with_source(RecoverySource::ToolCalls, config.tool_calls_path())
                .with_source(RecoverySource::SideEffects, config.side_effects_path())
                .with_source(RecoverySource::Checkpoints, config.checkpoints_path())
                .with_source(RecoverySource::Approvals, config.approvals_path());
            Self {
                _project: project,
                config,
                paths,
            }
        }

        #[track_caller]
        fn check(&self, key: &str, expected: RecoveryVerdict) {
            // apply_once returns only public metadata. Mirror its completed local state;
            // all persisted evidence, including approval consumption, is from the run.
            let goal = GoalContract::new(
                format!("goal-{key}"),
                &self.config.project_ref,
                "verify source",
                vec!["src/lib.rs".into()],
                vec![],
                vec!["source_bytes_verified".into()],
            );
            let id = format!("loop-{key}");
            let task = format!("task-{key}");
            let mut loop_run = LoopRun::new(&id, &goal.goal_id, &task);
            loop_run.complete();
            let mut task_run =
                TaskRun::new(&task, &task, LoopBudget::new(1, 1, 0, 1, 0, 1, 1, 1)).unwrap();
            let attempt = format!("{id}:attempt:1");
            task_run
                .start_attempt(&attempt, AttemptReason::Initial, None)
                .unwrap();
            task_run.budget.consume_step().unwrap();
            task_run.budget.consume_tool_call().unwrap();
            task_run
                .finish_attempt(
                    &attempt,
                    AttemptStatus::Succeeded,
                    "bytes_verified_tests_not_run",
                    vec![],
                    vec![],
                )
                .unwrap();
            task_run.status = TaskRunStatus::Succeeded;
            task_run.finished_at = loop_run.finished_at.clone();
            let state = RecoveryState {
                goal,
                loop_run,
                task_run,
                next_step_no: 2,
                no_progress: NoProgressTracker::new(1, 1),
                strategy: None,
                strategy_revision: 0,
                plan: None,
            };
            let input = RecoveryInput::capture(state, &self.paths).unwrap();
            let result = input.assess(&self.paths);
            assert!(!result.resume_authorized);
            assert!(!result.complete_recovery_coverage);
            assert_eq!(
                result.verdict,
                expected,
                "run={key}; {}",
                self.timeline(&id)
            );
        }

        fn timeline(&self, id: &str) -> String {
            let events: Vec<_> = fs::read_to_string(self.config.events_path())
                .unwrap()
                .lines()
                .filter_map(|line| serde_json::from_str::<EventEnvelope>(line).ok())
                .filter(|event| event.loop_run_id.as_deref() == Some(id))
                .map(|event| {
                    let verification_times = event
                        .payload
                        .get("verification_result")
                        .and_then(|value| {
                            serde_json::from_value::<VerificationResult>(value.clone()).ok()
                        })
                        .map(|result| (result.started_at, result.finished_at));
                    (
                        event.sequence_no,
                        event.event_type,
                        event.occurred_at,
                        event.recorded_at,
                        verification_times,
                    )
                })
                .collect();
            let approval =
                crate::approval_contract::ApprovalStore::inspect(self.config.approvals_path())
                    .ok()
                    .and_then(|rows| rows.into_iter().find(|r| r.request.session_id == id))
                    .map(|r| (r.request.created_at, r.resolved_at, r.request.expires_at));
            format!("event times={events:?}; approval times={approval:?}")
        }

        fn mutate(&self, path: PathBuf, edit: impl FnOnce(&mut Vec<Value>)) {
            let mut rows: Vec<Value> = fs::read_to_string(&path)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            edit(&mut rows);
            let mut bytes = Vec::new();
            for (index, row) in rows.iter_mut().enumerate() {
                if path == self.config.events_path() {
                    row["sequence_no"] = json!(index + 1);
                }
                serde_json::to_writer(&mut bytes, row).unwrap();
                bytes.push(b'\n');
            }
            fs::write(path, bytes).unwrap();
        }
    }

    #[test]
    fn legacy_publications_without_source_metadata_remain_verifiable() {
        let f = Fixture::with_scoped_second(true);
        f.mutate(f.config.events_path(), |rows| {
            for row in rows {
                let payload = row["payload"].as_object_mut().unwrap();
                payload.remove("source_binding");
                payload.remove("proposal_source");
            }
        });
        for key in ["first", "second"] {
            let publication = verified_publication(
                &f.config,
                key,
                &mut fs::File::open(f.config.events_path()).unwrap(),
                &mut fs::File::open(f.config.approvals_path()).unwrap(),
            )
            .unwrap_or_else(|| {
                panic!(
                    "legacy publication must retain its manual approval binding; run={key}; {}",
                    f.timeline(&format!("loop-{key}"))
                );
            });
            assert!(publication.proposal_source.is_none());
        }
    }

    #[test]
    fn source_readback_rejects_reversed_verification_times() {
        let f = Fixture::new();
        let events: Vec<EventEnvelope> = fs::read_to_string(f.config.events_path())
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let event = |kind| {
            events
                .iter()
                .find(|event| {
                    event.loop_run_id.as_deref() == Some("loop-first") && event.event_type == kind
                })
                .unwrap()
                .clone()
        };
        let auth = event("source_patch_authorized");
        let mut change = event("file_change_recorded");
        let mut verified = event("source_bytes_verified");
        let context = PublicationContext {
            project_id: &f.config.project_ref,
            recovery_goal: None,
            run: "loop-first",
            task_id: "task-first",
            task_run_id: "task-first",
            attempt: Some("loop-first:attempt:1"),
            repair: None,
        };
        change.occurred_at = "2026-01-01T00:00:00Z".into();
        verified.payload["verification_result"]["started_at"] = json!("2026-01-01T00:00:01Z");
        verified.payload["verification_result"]["finished_at"] = json!("2026-01-01T00:00:02Z");
        verified.occurred_at = "2026-01-01T00:00:03Z".into();
        assert!(valid_readback(&context, &auth, &change, &verified));
        for field in ["started_at", "finished_at", "occurred_at"] {
            let mut reversed = verified.clone();
            match field {
                "started_at" => {
                    reversed.payload["verification_result"][field] = json!("2025-12-31T23:59:59Z")
                }
                "finished_at" => {
                    reversed.payload["verification_result"][field] = json!("2026-01-01T00:00:00Z")
                }
                _ => reversed.occurred_at = "2026-01-01T00:00:01Z".into(),
            }
            assert!(
                !valid_readback(&context, &auth, &change, &reversed),
                "reversed {field} must fail closed"
            );
        }
    }

    #[test]
    fn missing_source_binding_on_one_publication_event_is_rejected() {
        for kind in [
            "source_patch_authorized",
            "source_patch_started",
            "file_change_recorded",
            "source_bytes_verified",
        ] {
            let f = Fixture::with_scoped_second(true);
            f.mutate(f.config.events_path(), |rows| {
                let row = rows
                    .iter_mut()
                    .find(|row| row["loop_run_id"] == "loop-second" && row["event_type"] == kind)
                    .unwrap();
                assert!(row["payload"]
                    .as_object_mut()
                    .unwrap()
                    .remove("source_binding")
                    .is_some());
            });
            assert!(
                verified_publication(
                    &f.config,
                    "second",
                    &mut fs::File::open(f.config.events_path()).unwrap(),
                    &mut fs::File::open(f.config.approvals_path()).unwrap(),
                )
                .is_none(),
                "incomplete source metadata in {kind} must be rejected"
            );
            assert!(verified_publication(
                &f.config,
                "first",
                &mut fs::File::open(f.config.events_path()).unwrap(),
                &mut fs::File::open(f.config.approvals_path()).unwrap(),
            )
            .is_some());
        }
    }

    #[test]
    fn reinspection_rejects_conflicting_publication_identities() {
        let f = Fixture::with_scoped_second(true);
        let path = f.config.events_path();
        let original = fs::read(&path).unwrap();
        let verify = |key: &str| {
            verified_publication(
                &f.config,
                key,
                &mut fs::File::open(&path).unwrap(),
                &mut fs::File::open(f.config.approvals_path()).unwrap(),
            )
        };
        assert!(verify("first").is_some());
        let verified = verify("second").unwrap().verified;
        assert_ne!(verified.event_id, verified.local_event_id());
        for (kind, field, value) in [
            ("loop_started", "aggregate_id", json!("loop-first")),
            ("step_started", "aggregate_type", json!("loop_run")),
            ("step_started", "payload.step_no", json!(2)),
            ("policy_decision", "aggregate_id", json!("other")),
            (
                "policy_decision",
                "attempt_id",
                json!("loop-second:attempt:1"),
            ),
            (
                "source_patch_authorized",
                "correlation_id",
                json!("loop-first"),
            ),
            ("source_patch_started", "step_id", json!("step-1")),
            ("file_change_recorded", "payload.project_id", json!("other")),
            (
                "source_bytes_verified",
                "payload.goal_id",
                json!("goal-first"),
            ),
            (
                "source_bytes_verified",
                "payload.task_run_id",
                json!("task-first"),
            ),
            (
                "source_bytes_verified",
                "payload.attempt_id",
                json!("loop-first:attempt:1"),
            ),
            ("step_completed", "step_id", Value::Null),
            ("loop_completed", "payload.loop_run_id", json!("loop-first")),
        ] {
            f.mutate(path.clone(), |rows| {
                let row = rows
                    .iter_mut()
                    .find(|row| row["loop_run_id"] == "loop-second" && row["event_type"] == kind)
                    .unwrap();
                if let Some(key) = field.strip_prefix("payload.") {
                    row["payload"][key] = value;
                } else {
                    row[field] = value;
                }
            });
            assert!(verify("second").is_none(), "{kind}: {field}");
            fs::write(&path, &original).unwrap();
        }
    }

    #[test]
    fn scoped_approval_cannot_lose_or_replace_its_reviewed_set() {
        for case in 0..4 {
            let f = Fixture::with_scoped_second(true);
            f.check("second", RecoveryVerdict::AuditReconciliationRequired);
            f.mutate(f.config.events_path(), |rows| {
                let auth = rows
                    .iter_mut()
                    .find(|r| {
                        r["loop_run_id"] == "loop-second"
                            && r["event_type"] == "source_patch_authorized"
                    })
                    .unwrap();
                let payload = auth["payload"].as_object_mut().unwrap();
                assert!(payload.contains_key("approval_sha256"));
                assert!(payload.contains_key("source_set_sha256"));
                match case {
                    0 => {
                        payload.remove("approval_sha256");
                    }
                    1 => {
                        payload.remove("source_set_sha256");
                    }
                    2 => {
                        payload.remove("approval_sha256");
                        payload.remove("source_set_sha256");
                    }
                    _ => {
                        let swapped = format!("sha256:{}", "b".repeat(64));
                        let intent = crate::loop_controller::source_patch::intent_digest(
                            payload["workspace_root_hash"].as_str().unwrap(),
                            payload["path"].as_str().unwrap(),
                            payload["before_sha256"].as_str().unwrap(),
                            payload["after_sha256"].as_str().unwrap(),
                            Some((&swapped, &f.config.project_ref, "loop-second")),
                        )
                        .unwrap();
                        payload.insert("source_set_sha256".into(), json!(swapped));
                        payload.insert("approval_sha256".into(), json!(format!("sha256:{intent}")));
                    }
                }
            });
            f.check("second", RecoveryVerdict::InconsistentState);
            f.check("first", RecoveryVerdict::AuditReconciliationRequired);
        }
    }

    #[test]
    fn completed_source_runs_reconcile_independently_without_resume() {
        let f = Fixture::new();
        for key in ["first", "second"] {
            f.check(key, RecoveryVerdict::AuditReconciliationRequired);
        }
        f.mutate(f.config.events_path(), |rows| {
            rows.retain(|r| {
                r["loop_run_id"] != "loop-second" || r["event_type"] != "source_bytes_verified"
            });
        });
        f.check("second", RecoveryVerdict::PendingAudit);
        f.check("first", RecoveryVerdict::AuditReconciliationRequired);
    }

    #[test]
    fn source_verification_result_must_match_the_run_and_published_bytes() {
        let f = Fixture::new();
        let check = |result: Option<Value>, expected| {
            f.mutate(f.config.events_path(), |rows| {
                let event = rows
                    .iter_mut()
                    .find(|r| {
                        r["loop_run_id"] == "loop-first"
                            && r["event_type"] == "source_bytes_verified"
                    })
                    .unwrap();
                let payload = event["payload"].as_object_mut().unwrap();
                if let Some(result) = result {
                    payload.insert("verification_result".into(), result);
                } else {
                    payload.remove("verification_result");
                }
            });
            f.check("first", expected);
        };
        let before = format!("sha256:{:x}", Sha256::digest(b"fn old() {}"));
        let after = format!("sha256:{:x}", Sha256::digest(b"fn new() {}"));
        let valid = fs::read_to_string(f.config.events_path())
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|r| {
                r["loop_run_id"] == "loop-first" && r["event_type"] == "source_bytes_verified"
            })
            .unwrap()["payload"]["verification_result"]
            .clone();
        check(
            Some(valid.clone()),
            RecoveryVerdict::AuditReconciliationRequired,
        );
        for field in valid.as_object().unwrap().keys() {
            let mut missing = valid.clone();
            missing.as_object_mut().unwrap().remove(field);
            check(Some(missing), RecoveryVerdict::InconsistentState);
        }
        for (field, value) in [
            ("verification_id", json!("loop-second:step-1:source_bytes")),
            ("task_id", json!("task-second")),
            ("task_run_id", json!("task-second")),
            ("attempt_id", json!("loop-second:attempt:1")),
            ("check_type", json!("source_tests")),
            ("command_or_evaluator_ref", json!("source_readback_v2")),
            ("status", json!("failed")),
            ("artifact_refs", json!([before])),
            ("artifact_refs", json!([after, before])),
            ("started_at", json!("invalid")),
            ("finished_at", json!("invalid")),
            ("started_at", json!("2000-01-01T00:00:00Z")),
            ("finished_at", json!("2099-01-01T00:00:00Z")),
            ("exit_code", Value::Null),
            ("unrecognized", json!(true)),
            ("exit_code", json!(0)),
            ("output_summary", json!("ok")),
            ("failure_category", json!("mismatch")),
        ] {
            let mut changed = valid.clone();
            changed[field] = value;
            check(Some(changed), RecoveryVerdict::InconsistentState);
        }
        check(Some(Value::Null), RecoveryVerdict::InconsistentState);
        check(Some(json!([])), RecoveryVerdict::InconsistentState);
        check(
            Some(json!([
                valid["verification_id"],
                valid["task_id"],
                valid["task_run_id"],
                valid["attempt_id"],
                valid["check_type"],
                valid["command_or_evaluator_ref"],
                valid["status"],
                null,
                null,
                valid["artifact_refs"],
                null,
                valid["started_at"],
                valid["finished_at"]
            ])),
            RecoveryVerdict::InconsistentState,
        );
        check(None, RecoveryVerdict::InconsistentState);
        f.mutate(f.config.events_path(), |rows| {
            let auth = rows
                .iter_mut()
                .find(|r| {
                    r["loop_run_id"] == "loop-first" && r["event_type"] == "source_patch_authorized"
                })
                .unwrap();
            auth["payload"]
                .as_object_mut()
                .unwrap()
                .remove("verification_required");
        });
        f.check("first", RecoveryVerdict::AuditReconciliationRequired);
        check(Some(valid), RecoveryVerdict::InconsistentState);
    }

    #[test]
    fn source_ledger_terminals_must_be_present_and_unique() {
        for ledger in [
            RuntimeConfig::tool_calls_path,
            RuntimeConfig::side_effects_path,
            RuntimeConfig::checkpoints_path,
        ] {
            let f = Fixture::new();
            let path = ledger(&f.config);
            f.mutate(path.clone(), |rows| rows.push(rows.last().unwrap().clone()));
            f.check("second", RecoveryVerdict::InconsistentState);
            f.mutate(path, |rows| rows.truncate(rows.len() - 2));
            f.check("second", RecoveryVerdict::PendingAudit);
        }
    }

    #[test]
    fn source_rejects_duplicate_or_misbound_evidence() {
        for case in 0..8 {
            let f = Fixture::new();
            f.mutate(f.config.events_path(), |rows| {
                let index = |kind: &str| {
                    rows.iter()
                        .position(|r| r["loop_run_id"] == "loop-first" && r["event_type"] == kind)
                        .unwrap()
                };
                let verified = index("source_bytes_verified");
                let changed = index("file_change_recorded");
                let auth = index("source_patch_authorized");
                let completed = index("step_completed");
                match case {
                    0 => {
                        let mut duplicate = rows[verified].clone();
                        duplicate["event_id"] = json!("@loop:loop-first:step-1:bytes_verified");
                        rows.insert(verified + 1, duplicate);
                    }
                    1 => rows.swap(verified, changed),
                    2 => rows[changed]["payload"]["path"] = json!("src/other.rs"),
                    3 => rows[verified]["payload"]["tests_run"] = json!(true),
                    4 => rows[verified]["payload"]["action_id"] = json!("other"),
                    5 => {
                        // Even coordinated edits cannot replace the consumed capability.
                        for i in [auth, verified] {
                            rows[i]["payload"]["after_sha256"] =
                                json!(format!("sha256:{}", "a".repeat(64)));
                        }
                    }
                    6 => {
                        rows[verified]["event_id"] = json!("step-1:tool_completed");
                        rows[verified]["event_type"] = json!("tool_call_completed");
                    }
                    7 => rows.swap(verified, completed),
                    _ => unreachable!(),
                }
            });
            f.check("first", RecoveryVerdict::InconsistentState);
        }
    }
}
