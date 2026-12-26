use super::reference;
use crate::audit_store::{CheckpointWithIntent, SideEffectAuditStatus, SideEffectRecord};
use crate::domain::{EventEnvelope, ToolCallRecord};
use crate::tool_registry::SideEffectClass;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};

// Count journal rows separately from unresolved identities. Only fixed labels leave here.
fn count(counts: &mut BTreeMap<&'static str, usize>, status: &str) {
    let label = match status.trim().to_ascii_lowercase().as_str() {
        "planned" => "planned",
        "started" => "started",
        "completed" => "completed",
        "failed" => "failed",
        "blocked" => "blocked",
        "verification_failed" => "verification_failed",
        "uncertain" | "side_effect_uncertain" => "uncertain",
        _ => "unknown",
    };
    *counts.entry(label).or_default() += 1;
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.trim() == id && !id.chars().any(char::is_control)
}

fn known_class(tool: &str, class: &str) -> bool {
    let class = SideEffectClass::from_audit_label(class);
    match tool {
        "edit_markdown" | "edit_source" | "restore_workspace_snapshot" => {
            class == SideEffectClass::WorkspaceWrite
        }
        _ => matches!(
            class,
            SideEffectClass::None | SideEffectClass::WorkspaceRead
        ),
    }
}

fn tool_complete(rows: &[&ToolCallRecord]) -> bool {
    let [start, end] = rows else {
        return false;
    };
    start.status == "started"
        && end.status == "completed"
        && [
            &start.tool_call_id,
            &start.tool_id,
            &start.project_id,
            &start.goal_id,
            &start.task_run_id,
            &start.loop_run_id,
            &start.step_id,
        ]
        .iter()
        .all(|id| valid_id(id))
        && known_class(&start.tool_id, &start.side_effect_class)
        && start.tool_id == end.tool_id
        && start.project_id == end.project_id
        && start.goal_id == end.goal_id
        && start.task_run_id == end.task_run_id
        && start.loop_run_id == end.loop_run_id
        && start.step_id == end.step_id
        && start.side_effect_class == end.side_effect_class
}

fn effect_complete(rows: &[&SideEffectRecord]) -> bool {
    let Some(first) = rows.first() else {
        return false;
    };
    if !valid_id(&first.side_effect_id)
        || !valid_id(&first.loop_run_id)
        || !valid_id(&first.goal_id)
        || !valid_id(&first.tool_id)
        || !known_class(&first.tool_id, &first.class)
        || rows.iter().any(|row| {
            row.goal_id != first.goal_id || row.tool_id != first.tool_id || row.class != first.class
        })
    {
        return false;
    }
    // A later terminal cannot erase uncertainty, a repeated start or failed verification.
    match first.tool_id.as_str() {
        "edit_markdown" | "edit_source" => matches!(rows, [start, end]
            if start.status == "started" && end.status == "completed"),
        "restore_workspace_snapshot" => matches!(rows, [plan, start, end]
            if plan.status == "planned" && start.status == "started" && end.status == "completed"),
        // Read-only invocations can reuse a step and emit only terminal rows.
        _ => rows
            .iter()
            .all(|row| row.audit_status() == SideEffectAuditStatus::Completed),
    }
}

#[derive(Default)]
struct MarkdownEvidence<'a> {
    starts: Vec<&'a EventEnvelope>,
    ends: Vec<&'a EventEnvelope>,
    verification_requests: Vec<&'a EventEnvelope>,
    verification_completions: Vec<&'a EventEnvelope>,
    verified: Vec<&'a EventEnvelope>,
    verification_failures: Vec<&'a EventEnvelope>,
    tools: Vec<&'a ToolCallRecord>,
    verifier_tools: Vec<&'a ToolCallRecord>,
    effects: Vec<&'a SideEffectRecord>,
    checkpoints: Vec<&'a CheckpointWithIntent>,
    after_checkpoints: Vec<&'a CheckpointWithIntent>,
}

// Metadata association only: no workspace reads and no recovery authorization.
pub(super) fn markdown_checkpoints(
    project: &str,
    events: Option<&[EventEnvelope]>,
    tools: Option<&[ToolCallRecord]>,
    effects: Option<&[SideEffectRecord]>,
    checkpoints: Option<&[CheckpointWithIntent]>,
) -> Vec<Value> {
    let mut groups = BTreeMap::<(String, String), MarkdownEvidence>::new();
    let mut owners = HashMap::<&str, Vec<_>>::new();
    for event in events.unwrap_or_default() {
        if event.event_type == "loop_started" {
            owners
                .entry(event.aggregate_id.as_str())
                .or_default()
                .push(event);
        }
        let (suffix, kind) = match event.event_type.as_str() {
            "model_action_started" if event.payload["tool_id"] == "edit_markdown" => {
                (":action_started", 0)
            }
            "file_change_recorded" if event.payload["tool_id"] == "edit_markdown" => {
                (":file_change_recorded", 1)
            }
            "tool_call_requested" if event.payload["tool_id"] == "markdown_link_check" => {
                (":verification:tool_requested", 2)
            }
            "tool_call_completed" if event.payload["tool_id"] == "markdown_link_check" => {
                (":verification:tool_completed", 3)
            }
            "model_action_verified" if event.payload["tool_id"] == "edit_markdown" => {
                (":action_verified", 4)
            }
            "model_action_failed"
                if event.payload["tool_id"] == "edit_markdown"
                    && event.payload["phase"] == "verification" =>
            {
                (":verification_failed", 5)
            }
            _ => continue,
        };
        let Some(run) = event.loop_run_id.as_deref() else {
            continue;
        };
        let local = event.local_event_id();
        let prefix = format!("invocation:{}:", event.sequence_no.unwrap_or_default());
        let Some(step) = local
            .strip_prefix(&prefix)
            .unwrap_or(local)
            .strip_suffix(suffix)
        else {
            continue;
        };
        let group = groups.entry((run.to_owned(), step.to_owned())).or_default();
        match kind {
            0 => group.starts.push(event),
            1 => group.ends.push(event),
            2 => group.verification_requests.push(event),
            3 => group.verification_completions.push(event),
            4 => group.verified.push(event),
            _ => group.verification_failures.push(event),
        }
    }
    for row in tools
        .unwrap_or_default()
        .iter()
        .filter(|r| r.tool_id == "edit_markdown")
    {
        groups
            .entry((row.loop_run_id.clone(), row.step_id.clone()))
            .or_default()
            .tools
            .push(row);
    }
    for row in tools
        .unwrap_or_default()
        .iter()
        .filter(|r| r.tool_id == "markdown_link_check")
    {
        if let Some(step) = row.step_id.strip_suffix(":verification") {
            groups
                .entry((row.loop_run_id.clone(), step.to_owned()))
                .or_default()
                .verifier_tools
                .push(row);
        }
    }
    for row in effects
        .unwrap_or_default()
        .iter()
        .filter(|r| r.tool_id == "edit_markdown")
    {
        if let Some(step) = row.side_effect_id.strip_suffix(":side-effect") {
            groups
                .entry((row.loop_run_id.clone(), step.to_owned()))
                .or_default()
                .effects
                .push(row);
        }
    }
    for row in checkpoints.unwrap_or_default() {
        let cp = &row.checkpoint;
        if let Some(step) = cp.checkpoint_id.strip_suffix(":checkpoint:before-write") {
            groups
                .entry((cp.loop_run_id.clone(), step.to_owned()))
                .or_default()
                .checkpoints
                .push(row);
        } else if let Some(step) = cp.checkpoint_id.strip_suffix(":checkpoint:after-write") {
            groups
                .entry((cp.loop_run_id.clone(), step.to_owned()))
                .or_default()
                .after_checkpoints
                .push(row);
        }
    }
    let mut result = Vec::new();
    for ((run, step), group) in groups {
        if group.starts.is_empty()
            && group.ends.is_empty()
            && group.tools.is_empty()
            && group.effects.is_empty()
            && group.checkpoints.is_empty()
            && group.after_checkpoints.is_empty()
            && group.verified.is_empty()
            && group.verification_failures.is_empty()
        {
            continue;
        }
        let start = match group.starts.as_slice() {
            [start] => Some(*start),
            _ => None,
        };
        let owner = owners
            .get(run.as_str())
            .and_then(|rows| match rows.as_slice() {
                [row] => tool_identity(row),
                _ => None,
            });
        let bound = start.and_then(|event| {
            let seq = event.sequence_no?;
            let identity =
                crate::loop_controller::tool_call_identity(&run, seq, &step, "edit_markdown")
                    .ok()?;
            let [first, ..] = group.tools.as_slice() else {
                return None;
            };
            (events.is_some()
                && tools.is_some()
                && owner.is_some()
                && owner.is_some_and(|(owner_project, _, _)| owner_project == project)
                && owners.get(run.as_str()).is_some_and(|rows| {
                    matches!(rows.as_slice(), [owner] if owner.sequence_no.is_some_and(|n| n < seq))
                })
                && tool_identity(event) == owner
                && first.status == "started"
                && first.tool_call_id == identity
                && first.loop_run_id == run
                && first.step_id == step
                && owner
                    == Some((
                        first.project_id.as_str(),
                        first.goal_id.as_str(),
                        first.task_run_id.as_str(),
                    ))
                && known_class(&first.tool_id, &first.side_effect_class)
                && group.tools.len() <= 2
                && group
                    .tools
                    .iter()
                    .filter(|row| row.status == "started")
                    .count()
                    == 1
                && group.tools.iter().all(|row| {
                    row.tool_call_id == identity
                        && row.project_id == first.project_id
                        && row.goal_id == first.goal_id
                        && row.task_run_id == first.task_run_id
                        && row.loop_run_id == run
                        && row.step_id == step
                        && row.side_effect_class == first.side_effect_class
                }))
            .then_some((event, *first))
        });
        let finished = bound.is_some_and(|(event, tool)| {
            let [end] = group.ends.as_slice() else {
                return false;
            };
            let ([request], [check], [verified]) = (
                group.verification_requests.as_slice(),
                group.verification_completions.as_slice(),
                group.verified.as_slice(),
            ) else {
                return false;
            };
            let (
                Some(write_seq),
                Some(end_seq),
                Some(request_seq),
                Some(check_seq),
                Some(verified_seq),
            ) = (
                event.sequence_no,
                end.sequence_no,
                request.sequence_no,
                check.sequence_no,
                verified.sequence_no,
            )
            else {
                return false;
            };
            let verifier_step = format!("{step}:verification");
            let Ok(verifier_id) = crate::loop_controller::tool_call_identity(
                &run,
                request_seq,
                &verifier_step,
                "markdown_link_check",
            ) else {
                return false;
            };
            tool_complete(&group.tools)
                && effect_complete(&group.effects)
                && group.verification_failures.is_empty()
                && tool_complete(&group.verifier_tools)
                && group.verifier_tools.iter().all(|row| {
                    row.tool_call_id == verifier_id
                        && row.project_id == tool.project_id
                        && row.goal_id == tool.goal_id
                        && row.task_run_id == tool.task_run_id
                        && row.loop_run_id == run
                        && row.step_id == verifier_step
                        && row.tool_id == "markdown_link_check"
                })
                && group
                    .effects
                    .iter()
                    .all(|effect| effect.goal_id == tool.goal_id)
                && group.effects.iter().all(|effect| {
                    chrono::DateTime::parse_from_rfc3339(&effect.created_at)
                        .ok()
                        .zip(chrono::DateTime::parse_from_rfc3339(&request.occurred_at).ok())
                        .is_some_and(|(effect_time, request_time)| effect_time <= request_time)
                })
                && tool_identity(end) == owner
                && super::reconcile::same_call_context(event, end)
                && end.sequence_no > event.sequence_no
                && end
                    .payload
                    .get("tool_call_id")
                    .is_none_or(|id| id.as_str() == Some(tool.tool_call_id.as_str()))
                && end.payload.get("action_id") == event.payload.get("action_id")
                && [*request, *check, *verified].iter().all(|row| {
                    tool_identity(row) == owner && super::reconcile::same_call_context(event, row)
                })
                && write_seq < end_seq
                && end_seq < request_seq
                && request_seq < check_seq
                && check_seq < verified_seq
                && event.payload["action_id"].as_str().is_some_and(valid_id)
                && verified.payload["action_id"] == event.payload["action_id"]
                && verified.payload["verifier_tool_id"] == "markdown_link_check"
                && verified.payload["verification_sequence"].as_u64() == Some(check_seq)
                && check.payload["executed"] == true
                && check.payload["recipe_ref"] == "markdown-link-check"
                && verified.payload["recipe_ref"] == "markdown-edit-workspace"
                && end.payload["recipe_ref"] == "markdown-edit-workspace"
                && check
                    .payload
                    .get("tool_call_id")
                    .is_none_or(|value| value.as_str() == Some(verifier_id.as_str()))
        });
        let matched = bound.is_some_and(|(event, tool)| {
            let [record] = group.checkpoints.as_slice() else {
                return false;
            };
            let cp = &record.checkpoint;
            let before = cp
                .diff_boundary
                .strip_prefix("before=")
                .and_then(|s| s.strip_suffix(";after=pending"));
            let path_valid = cp.files.first().is_some_and(|file| {
                let path = std::path::Path::new(file);
                valid_id(file)
                    && path
                        .components()
                        .all(|c| matches!(c, std::path::Component::Normal(_)))
                    && (file.ends_with(".md")
                        || file.ends_with(".markdown")
                        || path
                            .extension()
                            .is_some_and(|ext| ext.eq_ignore_ascii_case("md")))
            });
            let refs = match cp.side_effect_refs.as_slice() {
                [first] => first == &format!("{step}:side-effect"),
                [first, snapshot] => {
                    first == &format!("{step}:side-effect")
                        && snapshot.strip_prefix("snapshot:").is_some_and(|id| {
                            !id.is_empty()
                                && id.len() <= 80
                                && id
                                    .bytes()
                                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                        })
                }
                _ => false,
            };
            let effect_matches = match group.effects.as_slice() {
                [start] => start.status == "started",
                [start, end] => start.status == "started" && end.status == "completed",
                _ => false,
            } && group.effects.iter().all(|effect| {
                effect.goal_id == tool.goal_id
                    && effect.loop_run_id == run
                    && effect.side_effect_id == format!("{step}:side-effect")
                    && effect.tool_id == "edit_markdown"
                    && known_class(&effect.tool_id, &effect.class)
            }) && group
                .effects
                .first()
                .and_then(|effect| chrono::DateTime::parse_from_rfc3339(&effect.created_at).ok())
                .zip(chrono::DateTime::parse_from_rfc3339(&event.occurred_at).ok())
                .is_some_and(|(effect, started)| effect >= started)
                && group.effects.windows(2).all(|pair| {
                    chrono::DateTime::parse_from_rfc3339(&pair[0].created_at)
                        .ok()
                        .zip(chrono::DateTime::parse_from_rfc3339(&pair[1].created_at).ok())
                        .is_some_and(|(first, second)| first <= second)
                });
            event.payload["action_id"].as_str().is_some_and(valid_id)
                && effect_matches
                && cp.goal_id == tool.goal_id
                && cp.step_id.as_deref() == Some(step.as_str())
                && chrono::DateTime::parse_from_rfc3339(&cp.created_at)
                    .ok()
                    .zip(chrono::DateTime::parse_from_rfc3339(&event.occurred_at).ok())
                    .is_some_and(|(checkpoint, started)| checkpoint <= started)
                && cp.recoverability == "local_workspace_restore_or_escalate"
                && cp.files.len() == 1
                && path_valid
                && before.is_some_and(|hash| {
                    crate::workspace_snapshot::validate_content_hash(hash).is_ok()
                })
                && record.expected_after_hash.as_deref().is_some_and(|hash| {
                    crate::workspace_snapshot::validate_content_hash(hash).is_ok()
                })
                && refs
        });
        let observed = bound.is_some_and(|(event, _)| {
            let ([intent], [after], [end], [verified]) = (
                group.checkpoints.as_slice(),
                group.after_checkpoints.as_slice(),
                group.ends.as_slice(),
                group.verified.as_slice(),
            ) else {
                return false;
            };
            let before = &intent.checkpoint;
            let cp = &after.checkpoint;
            let Some(expected) = intent.expected_after_hash.as_deref() else {
                return false;
            };
            let Some(hash) = before.diff_boundary.strip_suffix(";after=pending") else {
                return false;
            };
            let expected_boundary = format!("{hash};after={expected}");
            let before_time = chrono::DateTime::parse_from_rfc3339(&before.created_at).ok();
            let after_time = chrono::DateTime::parse_from_rfc3339(&cp.created_at).ok();
            let end_time = chrono::DateTime::parse_from_rfc3339(&end.occurred_at).ok();
            let verified_time = chrono::DateTime::parse_from_rfc3339(&verified.occurred_at).ok();
            cp.goal_id == before.goal_id
                && cp.loop_run_id == before.loop_run_id
                && cp.step_id == before.step_id
                && cp.files == before.files
                && cp.side_effect_refs == before.side_effect_refs
                && cp.recoverability == "verified_local_workspace_restore_or_escalate"
                && cp.diff_boundary == expected_boundary
                && after.expected_after_hash.is_none()
                && end.payload["path"].as_str() == cp.files.first().map(String::as_str)
                && super::reconcile::same_call_context(event, end)
                && before_time.zip(after_time).is_some_and(|(a, b)| a <= b)
                && end_time.zip(after_time).is_some_and(|(a, b)| a <= b)
                && after_time.zip(verified_time).is_some_and(|(a, b)| a <= b)
        });
        if finished && matched && observed {
            continue;
        }
        result.push(json!({
            "loop_run_ref": reference(&run), "step_ref": reference(&step),
            "checkpoint_status": if matched { "matched" } else { "unknown" },
            "checkpoint_ref": matched.then(|| reference(&group.checkpoints[0].checkpoint.checkpoint_id)),
            "verification_status": "unconfirmed",
            "workspace_state": "unknown", "review_required": true, "resume_authorized": false,
        }));
    }
    result
}

// Require explicit identities even when a payload supplies a fallback value.
fn tool_identity(event: &EventEnvelope) -> Option<(&str, &str, &str)> {
    let run = event.loop_run_id.as_deref()?;
    let project = event.project_id.as_deref()?;
    let goal = event.goal_id.as_deref()?;
    let task = event.task_run_id.as_deref()?;
    if ![run, project, goal, task].into_iter().all(valid_id)
        || !super::reconcile::run_identity_matches(event, run, project, goal, task)
    {
        return None;
    }
    Some((project, goal, task))
}

#[derive(Default)]
struct ToolHistory<'a> {
    owner: Option<(&'a str, &'a str, &'a str)>,
    events: Vec<&'a EventEnvelope>,
    rows: HashMap<String, ToolCallRecord>,
}

// Match within each loop, in log order. Do not rescan the full history per loop.
pub(super) fn tool_event_gap(events: &[EventEnvelope], tools: &[ToolCallRecord]) -> bool {
    let mut runs = HashMap::<_, ToolHistory>::new();
    for event in events {
        if event.event_type == "loop_started" {
            // A second start cannot establish a new owner for the same loop.
            runs.entry(event.aggregate_id.as_str())
                .and_modify(|history| history.owner = None)
                .or_insert_with(|| ToolHistory {
                    owner: tool_identity(event),
                    ..ToolHistory::default()
                });
            continue;
        }
        let tool_event = matches!(
            event.event_type.as_str(),
            "tool_call_requested"
                | "tool_call_completed"
                | "tool_call_failed"
                | "model_action_started"
                | "source_patch_started"
                | "file_change_recorded"
                | "source_bytes_verified"
        ) || (event.event_type == "model_action_failed"
            && event.payload["phase"] == "execute");
        if !tool_event {
            continue;
        }
        let Some(history) = event.loop_run_id.as_deref().and_then(|id| runs.get_mut(id)) else {
            return true;
        };
        if history.owner.is_none() || tool_identity(event) != history.owner {
            return true;
        }
        history.events.push(event);
    }
    for row in tools {
        let Some(history) = runs.get_mut(row.loop_run_id.as_str()) else {
            return true;
        };
        let owner = (
            row.project_id.as_str(),
            row.goal_id.as_str(),
            row.task_run_id.as_str(),
        );
        if history.owner != Some(owner) {
            return true;
        }
        // Both the start and terminal must match before retaining the latest row.
        history.rows.insert(row.tool_call_id.clone(), row.clone());
    }
    runs.into_iter().any(|(run, history)| {
        let mut pending = false;
        !super::reconcile::match_tool_events(
            history.events.into_iter(),
            run,
            history.rows,
            &mut pending,
        ) || pending
    })
}

fn write_evidence_gap(tools: &[ToolCallRecord], effects: &[SideEffectRecord]) -> bool {
    let mut writes = BTreeSet::new();
    for row in tools.iter().filter(|row| row.status == "started") {
        if matches!(row.tool_id.as_str(), "edit_markdown" | "edit_source")
            && !writes.insert((
                &row.loop_run_id,
                &row.goal_id,
                &row.tool_id,
                row.step_id.as_str(),
            ))
        {
            return true;
        }
    }
    for row in effects.iter().filter(|row| row.status == "started") {
        if matches!(row.tool_id.as_str(), "edit_markdown" | "edit_source") {
            let Some(step) = row.side_effect_id.strip_suffix(":side-effect") else {
                return true;
            };
            if !writes.remove(&(&row.loop_run_id, &row.goal_id, &row.tool_id, step)) {
                return true;
            }
        }
    }
    !writes.is_empty()
}

pub(super) fn summarize(tools: &[ToolCallRecord], effects: &[SideEffectRecord]) -> (Value, bool) {
    let mut tool_counts = BTreeMap::new();
    let mut calls = BTreeMap::<_, Vec<_>>::new();
    for row in tools {
        count(&mut tool_counts, &row.status);
        calls
            .entry(row.tool_call_id.as_str())
            .or_default()
            .push(row);
    }
    let unresolved_tools: Vec<_> = calls
        .into_iter()
        .filter(|(_, rows)| !tool_complete(rows))
        .map(|(id, _)| reference(id))
        .collect();

    // Unlike tool call IDs, effect IDs can be step-local across different loops.
    let mut effect_counts = BTreeMap::new();
    let mut chains = BTreeMap::<_, Vec<_>>::new();
    for row in effects {
        count(&mut effect_counts, &row.status);
        chains
            .entry((row.loop_run_id.as_str(), row.side_effect_id.as_str()))
            .or_default()
            .push(row);
    }
    let unresolved_effects: Vec<_> = chains
        .into_iter()
        .filter(|(_, rows)| !effect_complete(rows))
        .map(|((run, id), _)| {
            json!({
                "loop_run_ref": reference(run),
                "side_effect_ref": reference(id),
            })
        })
        .collect();

    let write_gap = write_evidence_gap(tools, effects);
    let review = write_gap || !unresolved_tools.is_empty() || !unresolved_effects.is_empty();
    (
        json!({
            "write_evidence_gap": write_gap,
            "tools": {
                "records": tools.len(),
                "status_counts": tool_counts,
                "unresolved_refs": unresolved_tools,
            },
            "side_effects": {
                "records": effects.len(),
                "status_counts": effect_counts,
                "unresolved_refs": unresolved_effects,
            },
        }),
        review,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(status: &str) -> ToolCallRecord {
        ToolCallRecord {
            tool_call_id: "private-call".into(),
            tool_id: "read_file".into(),
            project_id: "private-project".into(),
            goal_id: "private-goal".into(),
            task_run_id: "private-task".into(),
            loop_run_id: "private-loop".into(),
            step_id: "private-step".into(),
            side_effect_class: "workspace_read".into(),
            status: status.into(),
            summary: "/private-path".into(),
            created_at: "private-time".into(),
        }
    }

    fn effect(status: &str) -> SideEffectRecord {
        SideEffectRecord {
            side_effect_id: "private-effect".into(),
            goal_id: "private-goal".into(),
            loop_run_id: "private-loop".into(),
            tool_id: "edit_markdown".into(),
            class: "workspace_write".into(),
            status: status.into(),
            summary: "/private-path".into(),
            created_at: "private-time".into(),
        }
    }

    #[test]
    fn empty_or_consistent_evidence_has_no_local_findings() {
        assert!(!summarize(&[], &[]).1);
        let mut tools = [tool("started"), tool("completed")];
        assert!(!summarize(&tools, &[]).1);
        for row in &mut tools {
            row.tool_id = "edit_markdown".into();
            row.side_effect_class = "workspacewrite".into();
        }
        let mut effects = [effect("started"), effect("completed")];
        assert!(summarize(&tools, &effects).1);
        for row in &mut effects {
            row.side_effect_id = "private-step:side-effect".into();
        }
        assert!(summarize(&[], &effects).1);
        assert!(summarize(&tools, &[]).1);
        let (report, review) = summarize(&tools, &effects);
        assert!(!review);
        assert_eq!(report["tools"]["records"], 2);
        assert_eq!(report["side_effects"]["status_counts"]["completed"], 1);
        let mut read = effect("completed");
        read.tool_id = "read_file".into();
        read.class = "workspace_read".into();
        assert!(!summarize(&[], &[read.clone(), read]).1);
    }

    #[test]
    fn tool_identity_and_order_must_match() {
        let mut wrong = tool("completed");
        wrong.task_run_id = "private-other".into();
        for rows in [
            vec![tool("started")],
            vec![tool("completed"), tool("started")],
            vec![tool("started"), wrong],
            vec![tool("started"), tool("started"), tool("completed")],
            vec![tool("started"), tool("failed")],
            vec![tool("started"), tool("blocked")],
        ] {
            let (report, review) = summarize(&rows, &[]);
            assert!(review);
            assert_eq!(
                report["tools"]["unresolved_refs"],
                json!([reference("private-call")])
            );
        }
    }

    #[test]
    fn uncertainty_and_unknown_text_survive_only_as_diagnostics() {
        let tools = [tool("started"), tool("private-status"), tool("completed")];
        let effects = [
            effect("started"),
            effect("side_effect_uncertain"),
            effect("completed"),
        ];
        let (report, review) = summarize(&tools, &effects);
        assert!(review);
        assert_eq!(report["tools"]["status_counts"]["unknown"], 1);
        assert_eq!(report["side_effects"]["status_counts"]["uncertain"], 1);
        assert_eq!(
            report["side_effects"]["unresolved_refs"][0]["side_effect_ref"],
            reference("private-effect")
        );
        assert!(!report.to_string().contains("private-"));
    }

    #[test]
    fn effects_cannot_close_across_loops_or_after_verification_failure() {
        let mut other = effect("completed");
        other.loop_run_id = "private-other".into();
        let (report, review) = summarize(&[], &[effect("started"), other]);
        assert!(review);
        assert_eq!(
            report["side_effects"]["unresolved_refs"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert!(
            summarize(
                &[],
                &[
                    effect("started"),
                    effect("completed"),
                    effect("verification_failed")
                ]
            )
            .1
        );
        let mut restore = [effect("planned"), effect("started"), effect("completed")];
        for row in &mut restore {
            row.tool_id = "restore_workspace_snapshot".into();
        }
        assert!(!summarize(&[], &restore).1);
        assert!(summarize(&[], &restore[1..]).1);
    }
}
