use crate::model_coverage_cli::reconcile;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use steerbox::domain::EventEnvelope;
use steerbox::model_contracts::{ModelCallFailureRecord, ModelCallRecord};
use steerbox::model_economics::usage_by_task;

pub(super) fn summarize(
    events: Option<&[EventEnvelope]>,
    calls: Option<&[ModelCallRecord]>,
    failures: Option<&[ModelCallFailureRecord]>,
) -> (Value, bool) {
    let report = |status: &str, rows: Vec<Value>, review: bool| {
        (
            json!({"status": status, "actual_cost": "unknown", "by_task": rows}),
            review,
        )
    };
    let Some(events) = events else {
        return report("unavailable", Vec::new(), true);
    };
    let (Some(calls), Some(failures)) = (calls, failures) else {
        // Keep only starts confirmed by the event stream. An unreadable journal
        // cannot establish either a missing record or a zero-cost call.
        // Count observations, not billable invocations. Some terminal kinds
        // need a journal row even to validate their lifecycle.
        let mut observed = BTreeMap::new();
        for event in events
            .iter()
            .filter(|e| e.event_type == "model_call_started")
        {
            let task = event
                .task_run_id
                .as_deref()
                .filter(|id| !id.trim().is_empty());
            *observed.entry(task).or_insert(0usize) += 1;
        }
        let rows = observed
            .into_iter()
            .map(|(id, count)| {
                json!({
                    "task_run_ref": id.map(super::reference),
                    "started_calls": count,
                    "unresolved": true,
                })
            })
            .collect();
        return report("unavailable", rows, true);
    };
    if calls.iter().any(|c| c.validate().is_err()) || failures.iter().any(|c| c.validate().is_err())
    {
        return report("invalid", Vec::new(), true);
    }
    let Ok(coverage) = reconcile(events, calls, failures, true) else {
        return report("conflict", Vec::new(), true);
    };
    let Ok(mut tasks) = usage_by_task(calls, failures, &BTreeMap::new()) else {
        return report("invalid", Vec::new(), true);
    };

    // Coverage includes journal-only and event-only runs. Its gap counters can overlap.
    let mut rows = Vec::with_capacity(coverage.len());
    let mut review = false;
    for (id, evidence) in coverage {
        let usage = id
            .and_then(|id| tasks.remove(id))
            .map(|task| task.usage)
            .unwrap_or_default();
        let unresolved = !evidence.complete() || usage.token_conflict_calls != 0;
        review |= unresolved;
        // Cache samples are u128 and can exceed the JSON number range.
        let Ok(usage) = serde_json::to_value(usage) else {
            return report("invalid", Vec::new(), true);
        };
        rows.push(json!({
            "task_run_ref": id.map(super::reference),
            "evidence_complete": evidence.complete(),
            "coverage": evidence,
            "usage": usage,
            "unresolved": unresolved,
        }));
    }
    let status = if rows.is_empty() {
        "no_evidence"
    } else if review {
        "unresolved"
    } else {
        "reconciled"
    };
    report(status, rows, review)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(id: &str) -> Value {
        json!({
            "model_call_id": id, "task_id": "private-task", "task_run_id": "private-run",
            "agent_role": "reviewer", "provider_id": "private-provider",
            "endpoint_id": "private-endpoint", "model_id": "private-model",
            "route_decision_id": "private-route", "resolved_prompt_pack_id": "private-pack",
            "started_at": "2026-01-01T00:00:00Z"
        })
    }

    fn event(id: &str, kind: &str) -> EventEnvelope {
        let suffix = kind.strip_prefix("model_call_").unwrap();
        let mut event = EventEnvelope::new(
            "loop_run",
            format!("{id}:model_{suffix}"),
            kind,
            "private-loop",
            "private-loop",
            identity(id),
        )
        .unwrap();
        event.loop_run_id = Some("private-loop".into());
        event.task_run_id = Some("private-run".into());
        event
    }

    fn success() -> ModelCallRecord {
        let mut call = identity("private-ok");
        call["input_context_hash"] = json!("private-hash");
        call["output_artifact_ref"] = json!("private-artifact");
        call["streaming"] = json!(false);
        call["finish_reason"] = json!("stop");
        call["tool_call_count"] = json!(0);
        call["verification_status"] = json!("not_run");
        call["created_at"] = json!("2026-01-01T00:00:01Z");
        call["input_tokens"] = json!(10);
        call["output_tokens"] = json!(2);
        call["cache_read_tokens"] = json!(4);
        call["estimated_cost"] = json!(123.45);
        serde_json::from_value(call).unwrap()
    }

    fn failure() -> ModelCallFailureRecord {
        let mut call = identity("private-failed");
        call["schema_version"] = json!(1);
        call["ended_at"] = json!("2026-01-01T00:00:01Z");
        call["failure_stage"] = json!("provider_invocation");
        call["failure_class"] = json!("timeout");
        serde_json::from_value(call).unwrap()
    }

    #[test]
    fn empty_is_not_unavailable() {
        let (report, review) = summarize(Some(&[]), Some(&[]), Some(&[]));
        assert!(!review);
        assert_eq!(report["status"], "no_evidence");
        assert_eq!(report["by_task"], json!([]));
        for (report, review) in [
            summarize(None, Some(&[]), Some(&[])),
            summarize(Some(&[]), None, Some(&[])),
            summarize(Some(&[]), Some(&[]), None),
        ] {
            assert!(review);
            assert_eq!(report["status"], "unavailable");
        }
    }

    #[test]
    fn unavailable_journal_does_not_hide_other_tasks_behind_a_special_terminal() {
        let mut other = event("private-second", "model_call_started");
        other.task_run_id = Some("private-second-task".into());
        let events = [
            event("private-ok", "model_call_started"),
            event("private-ok", "model_call_draft_rejected"),
            other,
        ];
        let (report, review) = summarize(Some(&events), Some(&[success()]), None);
        assert!(review);
        assert_eq!(report["status"], "unavailable");
        let rows = report["by_task"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        for (row, id) in rows.iter().zip(["private-run", "private-second-task"]) {
            assert_eq!(row["task_run_ref"], super::super::reference(id));
            assert_eq!(row["started_calls"], 1);
            assert_eq!(row["unresolved"], true);
            assert!(row.get("coverage").is_none());
            assert!(row.get("usage").is_none());
        }
    }

    #[test]
    fn matched_success_and_failure_count_as_records_not_charges() {
        let events = [
            event("private-ok", "model_call_started"),
            event("private-ok", "model_call_completed"),
            event("private-failed", "model_call_started"),
            event("private-failed", "model_call_failed"),
        ];
        let (report, review) = summarize(Some(&events), Some(&[success()]), Some(&[failure()]));
        assert!(!review);
        assert_eq!(report["status"], "reconciled");
        assert_eq!(report["actual_cost"], "unknown");
        assert!(!report.to_string().contains("private-"));
        assert!(!report.to_string().contains("123.45"));
        let row = &report["by_task"][0];
        assert_eq!(row["task_run_ref"], super::super::reference("private-run"));
        assert_eq!(row["usage"]["successful_calls"], 1);
        assert_eq!(row["usage"]["failed_calls"], 1);
        assert_eq!(row["usage"]["cache_read_tokens"], 4);
        assert_eq!(row["usage"]["estimated_usd"], Value::Null);
    }

    #[test]
    fn recorded_usage_survives_a_missing_terminal_or_conflicting_tokens() {
        let events = [
            event("private-ok", "model_call_started"),
            event("private-ok", "model_call_completed"),
        ];
        let (report, review) = summarize(Some(&events[..1]), Some(&[success()]), Some(&[]));
        assert!(review);
        let row = &report["by_task"][0];
        assert_eq!(row["coverage"]["started_without_record"], 0);
        assert_eq!(row["coverage"]["started_without_model_terminal"], 1);
        assert_eq!(row["usage"]["successful_calls"], 1);

        let mut call = success();
        call.reported_total_tokens = Some(1);
        let (report, review) = summarize(Some(&events), Some(&[call]), Some(&[]));
        assert!(review);
        let row = &report["by_task"][0];
        assert_eq!(row["coverage"]["matched_success_calls"], 1);
        assert_eq!(row["usage"]["token_conflict_calls"], 1);
        assert_eq!(row["unresolved"], true);
    }

    #[test]
    fn preserves_event_only_journal_only_and_unattributed_gaps() {
        let mut start = event("private-open", "model_call_started");
        start.task_run_id = Some("private-other".into());
        let mut legacy = event("private-legacy", "model_call_started");
        legacy.payload = json!({});
        legacy.task_run_id = None;
        let (report, review) = summarize(Some(&[start, legacy]), Some(&[success()]), Some(&[]));
        assert!(review);
        let rows = report["by_task"].as_array().unwrap();
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().all(|row| row["unresolved"] == true));
        assert_eq!(rows[0]["task_run_ref"], Value::Null);
        assert_eq!(rows[0]["coverage"]["unclassified_legacy_events"], 1);
        assert_eq!(rows[1]["coverage"]["started_without_record"], 1);
        assert_eq!(rows[1]["coverage"]["started_without_model_terminal"], 1);
        assert_eq!(rows[1]["usage"]["successful_calls"], 0);
        assert_eq!(rows[2]["coverage"]["record_without_start"], 1);
        assert_eq!(rows[2]["usage"]["successful_calls"], 1);
    }

    #[test]
    fn malformed_and_conflicting_records_do_not_publish_partial_usage() {
        let mut invalid = failure();
        invalid.schema_version = 0;
        let mut duplicate = failure();
        duplicate.model_call_id = success().model_call_id;
        for failure in [invalid, duplicate] {
            let (report, review) = summarize(Some(&[]), Some(&[success()]), Some(&[failure]));
            assert!(review);
            assert_eq!(report["by_task"], json!([]));
            assert!(!report.to_string().contains("private-"));
        }
    }
}
