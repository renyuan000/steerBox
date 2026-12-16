use super::reference;
use crate::audit_store::{SideEffectAuditStatus, SideEffectRecord};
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
