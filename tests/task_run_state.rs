use serde_json::{json, Value};
use steerbox::domain::{
    AttemptReason, AttemptStatus, EventEnvelope, LoopBudget, LoopStatus, TaskRunStatus,
};
use steerbox::event_log::EventLog;
use steerbox::reported_token_budget::ReportedTokenBudgetError;
use steerbox::state_store::StateStore;

fn event(seq: u64, kind: &str, attempt: Option<&str>, payload: Value) -> EventEnvelope {
    let mut e =
        EventEnvelope::new("task_run", format!("e-{seq}"), kind, "run", "corr", payload).unwrap();
    e.sequence_no = Some(seq);
    e.portfolio_id = Some("portfolio".into());
    e.project_id = Some("project".into());
    e.goal_id = Some("goal".into());
    e.task_id = Some("task".into());
    e.task_run_id = Some("run".into());
    e.attempt_id = attempt.map(String::from);
    e
}

fn loop_event(seq: u64, kind: &str, loop_id: &str, task_run_id: &str) -> EventEnvelope {
    loop_event_attempt(seq, kind, loop_id, task_run_id, None)
}

fn loop_event_attempt(
    seq: u64,
    kind: &str,
    loop_id: &str,
    task_run_id: &str,
    attempt_id: Option<&str>,
) -> EventEnvelope {
    let mut e = EventEnvelope::new(
        "loop_run",
        format!("loop-{seq}"),
        kind,
        loop_id,
        loop_id,
        json!({"status":"running","goal_id":"goal","task_run_id":task_run_id}),
    )
    .unwrap();
    e.sequence_no = Some(seq);
    e.portfolio_id = Some("portfolio".into());
    e.project_id = Some("project".into());
    e.goal_id = Some("goal".into());
    e.task_id = Some("task".into());
    e.task_run_id = Some(task_run_id.into());
    e.attempt_id = attempt_id.map(str::to_owned);
    e.loop_run_id = Some(loop_id.into());
    e
}

fn history() -> Vec<EventEnvelope> {
    let mut budget = LoopBudget::new(10, 5, 4, 2, 3, 2, 2, 2);
    budget.steps_used = 3;
    vec![
        event(
            1,
            "task_run_started",
            None,
            json!({
                "budget": budget, "worker_id": "worker", "workspace_ref": "workspace"
            }),
        ),
        event(
            2,
            "attempt_started",
            Some("a"),
            json!({"reason": "initial"}),
        ),
        event(3, "task_run_heartbeat", Some("a"), json!({})),
        event(
            4,
            "attempt_finished",
            Some("a"),
            json!({
                "status": "failed", "verification_status": "failed",
                "artifact_refs": [], "evidence_refs": ["first"]
            }),
        ),
        event(
            5,
            "attempt_started",
            Some("b"),
            json!({
                "reason": "retry", "parent_attempt_id": "a",
                "route_decision_id": "route", "resolved_prompt_pack_id": "pack"
            }),
        ),
        event(
            6,
            "attempt_finished",
            Some("b"),
            json!({
                "status": "succeeded", "verification_status": "passed",
                "artifact_refs": ["patch"], "evidence_refs": ["check"]
            }),
        ),
        event(7, "task_run_succeeded", Some("b"), json!({})),
    ]
}

#[test]
fn proposed_repair_terminal_evidence_is_reserved_and_fails_closed() {
    let prefix = &history()[..3];
    let before = StateStore::rebuild(prefix).unwrap();
    assert_eq!(
        before.task_run("run").unwrap().status,
        TaskRunStatus::Running
    );
    for (kind, payload) in [
        ("task_run_repair_verified", json!({})),
        (
            "task_run_repair_verified",
            json!({"schema":"empty-sum-v1:repair-terminal-evidence:1"}),
        ),
        (
            "unrelated",
            json!({"schema":"empty-sum-v1:repair-terminal-evidence:1"}),
        ),
        (
            "attempt_finished",
            json!({"schema":"empty-sum-v1:repair-terminal-evidence:1"}),
        ),
    ] {
        let mut rows = prefix.to_vec();
        rows.push(event(4, kind, Some("a"), payload));
        assert!(StateStore::rebuild(&rows).is_err());
        assert_eq!(StateStore::rebuild(prefix).unwrap(), before);
    }
    let mut ordinary = prefix.to_vec();
    ordinary.push(event(4, "unrelated", Some("a"), json!({})));
    assert_eq!(StateStore::rebuild(&ordinary).unwrap(), before);
}

#[test]
fn replay_after_reopen_matches_direct_rebuild_and_persisted_state() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("events.jsonl");
    let snapshot = dir.path().join("state.json");
    let mut events = history();
    // Distinguish each lifecycle timestamp from the log's recording time.
    for (i, e) in events.iter_mut().enumerate() {
        e.occurred_at = format!("2026-01-01T00:00:{i:02}Z");
        e.recorded_at = "2026-01-01T00:01:00Z".into();
    }
    let expected = StateStore::rebuild(&events).unwrap();
    let mut log = EventLog::open(&path).unwrap();
    for mut e in events.iter().cloned() {
        let seq = e.sequence_no.take().unwrap();
        assert_eq!(log.append(e).unwrap(), seq);
    }
    drop(log);
    let rows = EventLog::open(&path).unwrap().read_all().unwrap();
    let board = steerbox::board_projection::BoardProjection::rebuild(&rows).unwrap();
    assert!(board.task("task").is_none());
    let state = StateStore::rebuild(&rows).unwrap();
    assert_eq!(state, expected);
    state.persist(&snapshot).unwrap();
    assert_eq!(StateStore::load(&snapshot).unwrap(), state);

    let run = state.task_run("run").unwrap();
    assert_eq!(run.task_id, "task");
    assert_eq!(run.task_run_id, "run");
    assert_eq!(run.started_at, events[0].occurred_at);
    assert_eq!(run.heartbeat_at.as_ref(), Some(&events[2].occurred_at));
    assert_eq!(run.finished_at.as_ref(), Some(&events[6].occurred_at));
    assert_eq!(run.status, TaskRunStatus::Succeeded);
    assert_eq!(run.current_attempt_id.as_deref(), Some("b"));
    let mut budget: LoopBudget =
        serde_json::from_value(events[0].payload["budget"].clone()).unwrap();
    budget.attempts_used = 2;
    assert_eq!(run.budget, budget);
    assert_eq!(run.attempts.len(), 2);
    let first = run.attempt("a").unwrap();
    assert_eq!(
        (first.attempt_no, first.reason),
        (1, AttemptReason::Initial)
    );
    assert_eq!(first.status, AttemptStatus::Failed);
    assert_eq!(first.evidence_refs, ["first"]);
    let last = run.attempt("b").unwrap();
    assert_eq!((last.attempt_no, last.reason), (2, AttemptReason::Retry));
    assert_eq!(last.parent_attempt_id.as_deref(), Some("a"));
    assert_eq!(last.started_at, events[4].occurred_at);
    assert_eq!(last.finished_at.as_ref(), Some(&events[5].occurred_at));
    assert_eq!(last.worker_id.as_deref(), Some("worker"));
    assert_eq!(last.workspace_ref.as_deref(), Some("workspace"));
    assert_eq!(last.route_decision_id.as_deref(), Some("route"));
    assert_eq!(last.resolved_prompt_pack_id.as_deref(), Some("pack"));
    assert_eq!(last.status, AttemptStatus::Succeeded);
    assert_eq!(run.verification_status, "passed");
    assert_eq!(run.artifact_refs, ["patch"]);
    assert_eq!(run.evidence_refs, ["check"]);
    assert_eq!(run.verification_status, last.verification_status);
    assert_eq!(run.artifact_refs, last.artifact_refs);
    assert_eq!(run.evidence_refs, last.evidence_refs);
}

#[test]
fn steps_consume_one_unit_and_refresh_heartbeat_until_the_limit() {
    let mut rows = history();
    rows.truncate(2);
    rows[0].payload["budget"]["max_steps"] = json!(5);
    for row in &mut rows {
        row.loop_run_id = Some("loop".into());
    }
    let initial = StateStore::rebuild(&rows).unwrap();
    let mut expected = initial.task_run("run").unwrap().clone();
    assert_eq!(expected.budget.steps_used, 3);
    for (seq, kind, used) in [
        (3, "task_run_step_consumed", 4),
        (4, "task_run_step_consumed", 5),
        (5, "task_run_heartbeat", 5),
    ] {
        let mut row = event(seq, kind, Some("a"), json!({}));
        row.loop_run_id = Some("loop".into());
        row.occurred_at = format!("2026-01-01T00:00:{seq:02}Z");
        expected.heartbeat_at = Some(row.occurred_at.clone());
        expected.budget.steps_used = used;
        expected.object_version += 1;
        rows.push(row);
        let state = StateStore::rebuild(&rows).unwrap();
        assert_eq!(state.task_run("run"), Some(&expected));
    }
    let mut extra = event(6, "task_run_step_consumed", Some("a"), json!({}));
    extra.loop_run_id = Some("loop".into());
    rows.push(extra);
    assert!(StateStore::rebuild(&rows).is_err());
}

#[test]
fn steps_require_task_run_current_running_attempt_and_empty_object() {
    let step = "task_run_step_consumed";
    let mut rows = history();
    rows[2].event_type = step.into();
    let state = StateStore::rebuild(&rows[..3]).unwrap();
    assert_eq!(state.task_run("run").unwrap().budget.steps_used, 4);

    reject_at(2, |e| {
        e.event_type = step.into();
        e.aggregate_type = "task".into();
    });
    for payload in [
        json!({"steps_used": 4}),
        json!({"count": 1}),
        json!([]),
        Value::Null,
    ] {
        reject_at(2, |e| *e = event(3, step, Some("a"), payload));
    }
    reject_at(1, |e| *e = event(2, step, Some("a"), json!({})));
    reject_at(2, |e| *e = event(3, step, None, json!({})));
    reject_at(4, |e| *e = event(5, step, Some("a"), json!({})));
    reject_at(5, |e| *e = event(6, step, Some("a"), json!({})));
    rows.push(event(8, step, Some("b"), json!({})));
    assert!(StateStore::rebuild(&rows).is_err());
}

const TOOL_CALL: &str = "task_run_tool_call_consumed";

#[test]
fn interrupted_action_and_verification_prefixes_charge_only_tool_budget() {
    let mut rows = model_history();
    rows[0].payload["budget"]["max_tool_calls"] = json!(2);
    let before = StateStore::rebuild(&rows).unwrap();
    let mut expected = before.task_run("run").unwrap().clone();
    assert_eq!(expected.budget.tool_calls_used, 0);
    assert_eq!(expected.status, TaskRunStatus::Running);
    assert_eq!(expected.attempts[0].status, AttemptStatus::Running);

    // Each charge must survive a stop before the corresponding tool result.
    for (seq, step_id, tool_id) in [
        (5, "step-1", "git_status"),
        (6, "step-1:verification", "markdown_link_check"),
    ] {
        let mut row = event(
            seq,
            TOOL_CALL,
            Some("a"),
            json!({"step_id":step_id,"tool_id":tool_id}),
        );
        row.occurred_at = format!("2026-01-01T00:00:{seq:02}Z");
        expected.budget.tool_calls_used += 1;
        expected.heartbeat_at = Some(row.occurred_at.clone());
        expected.object_version += 1;
        rows.push(row);
        let state = StateStore::rebuild(&rows).unwrap();
        assert_eq!(state.task_run("run"), Some(&expected));
    }
    reject_next(
        &rows,
        TOOL_CALL,
        json!({"step_id":"step-1:loop:2","tool_id":"git_status"}),
    );
    rows.push(event(
        7,
        "attempt_finished",
        Some("a"),
        history()[5].payload.clone(),
    ));
    rows.push(event(8, "task_run_succeeded", Some("a"), json!({})));
    let state = StateStore::rebuild(&rows).unwrap();
    let run = state.task_run("run").unwrap();
    assert_eq!(run.status, TaskRunStatus::Succeeded);
    assert_eq!(run.budget, expected.budget);
    assert_eq!(run.heartbeat_at, expected.heartbeat_at);
    assert_eq!(run.object_version, expected.object_version + 2);
}

#[test]
fn tool_charges_require_closed_payload_and_current_running_attempt() {
    let rows = history();
    for payload in [
        json!({"step_id":"step-1"}),
        json!({"tool_id":"git_status"}),
        json!({"step_id":" ","tool_id":"git_status"}),
        json!({"step_id":"step-1","tool_id":""}),
        json!({"step_id":1,"tool_id":"git_status"}),
        json!({"step_id":"step-1","tool_id":null}),
        json!({"step_id":"step-1","tool_id":"git_status","tool_calls_used":1}),
        json!({"step_id":"step-1","tool_id":"git_status","count":1}),
        json!(["step-1", "git_status"]),
        Value::Null,
    ] {
        reject_next(&rows[..2], TOOL_CALL, payload);
    }
    let valid = json!({"step_id":"step-1","tool_id":"git_status"});
    for (index, attempt) in [(1, Some("a")), (2, None), (4, Some("a")), (5, Some("a"))] {
        reject_at(index, |e| {
            *e = event(index as u64 + 1, TOOL_CALL, attempt, valid.clone());
        });
    }
    let mut closed = rows;
    closed.push(event(8, TOOL_CALL, Some("b"), valid));
    assert!(StateStore::rebuild(&closed).is_err());
}

#[test]
fn tool_steps_are_unique_per_run_even_across_tools_and_attempts() {
    let mut rows = history();
    rows.truncate(5);
    let charge = json!({"step_id":"step-1","tool_id":"git_status"});
    rows[2] = event(3, TOOL_CALL, Some("a"), charge.clone());
    reject_next(&rows[..3], TOOL_CALL, charge.clone());
    reject_next(
        &rows[..3],
        TOOL_CALL,
        json!({"step_id":"step-1","tool_id":"markdown_link_check"}),
    );

    let retry = StateStore::rebuild(&rows).unwrap();
    let run = retry.task_run("run").unwrap();
    assert_eq!(run.current_attempt_id.as_deref(), Some("b"));
    assert_eq!(run.budget.tool_calls_used, 1);
    assert!(run.budget.max_tool_calls > 1);
    rows.push(event(6, TOOL_CALL, Some("b"), charge));
    assert!(StateStore::rebuild(&rows).is_err());
    rows[5].payload["step_id"] = json!("step-1:loop:2");
    let next = StateStore::rebuild(&rows).unwrap();
    assert_eq!(next.task_run("run").unwrap().budget.tool_calls_used, 2);

    let mut other = rows[..3].to_vec();
    for (seq, row) in (7..).zip(&mut other) {
        row.task_run_id = Some("other".into());
        row.aggregate_id = "other".into();
        row.event_id = format!("e-{seq}");
        row.sequence_no = Some(seq);
    }
    rows.extend(other);
    let state = StateStore::rebuild(&rows).unwrap();
    assert_eq!(state.task_run("run"), next.task_run("run"));
    assert_eq!(state.task_run("other").unwrap().budget.tool_calls_used, 1);
}

const VERIFICATION_FAILURE: &str = "task_run_verification_failure_consumed";
const VERIFICATION_RESET: &str = "task_run_verification_failures_reset";

#[test]
fn interrupted_markdown_verification_failure_charges_only_the_failure_budget() {
    let mut rows = model_history();
    rows.truncate(3);
    rows[0].payload["budget"]["max_consecutive_verification_failures"] = json!(1);
    for (seq, step, tool) in [
        (4, "step-1", "edit_markdown"),
        (5, "step-1:verification", "markdown_link_check"),
    ] {
        rows.push(event(
            seq,
            TOOL_CALL,
            Some("a"),
            json!({"step_id":step,"tool_id":tool}),
        ));
    }
    let before = StateStore::rebuild(&rows).unwrap();
    let mut expected = before.task_run("run").unwrap().clone();
    assert_eq!(expected.budget.consecutive_verification_failures, 0);
    let mut charge = event(6, VERIFICATION_FAILURE, Some("a"), json!({}));
    charge.occurred_at = "2026-01-01T00:00:06Z".into();
    expected.budget.consecutive_verification_failures = 1;
    expected.heartbeat_at = Some(charge.occurred_at.clone());
    expected.object_version += 1;
    rows.push(charge);
    let interrupted = StateStore::rebuild(&rows).unwrap();
    assert_eq!(interrupted.task_run("run"), Some(&expected));
    reject_next(&rows, VERIFICATION_FAILURE, json!({}));

    rows.push(event(
        7,
        "attempt_finished",
        Some("a"),
        history()[3].payload.clone(),
    ));
    rows.push(event(8, "task_run_failed", Some("a"), json!({})));
    let state = StateStore::rebuild(&rows).unwrap();
    let run = state.task_run("run").unwrap();
    assert_eq!(run.status, TaskRunStatus::Failed);
    assert_eq!(run.budget, expected.budget);
    assert_eq!(run.heartbeat_at, expected.heartbeat_at);
    assert_eq!(run.object_version, expected.object_version + 2);
}

#[test]
fn verification_failure_requires_empty_object_and_current_running_attempt() {
    let mut rows = history();
    for payload in [
        json!({"count": 1}),
        json!({"consecutive_verification_failures": 1}),
        json!({"step_id": "step-1:verification"}),
        json!([]),
        Value::Null,
    ] {
        reject_next(&rows[..2], VERIFICATION_FAILURE, payload);
    }
    for (index, attempt) in [(1, Some("a")), (2, None), (4, Some("a")), (5, Some("a"))] {
        reject_at(index, |e| {
            *e = event(index as u64 + 1, VERIFICATION_FAILURE, attempt, json!({}));
        });
    }
    rows.push(event(8, VERIFICATION_FAILURE, Some("b"), json!({})));
    assert!(StateStore::rebuild(&rows).is_err());
}

#[test]
fn verification_failure_rejects_reused_event_id_even_with_budget_remaining() {
    let mut rows = history();
    rows.truncate(5);
    rows[2] = event(3, VERIFICATION_FAILURE, Some("a"), json!({}));
    rows.push(event(6, VERIFICATION_FAILURE, Some("b"), json!({})));
    let state = StateStore::rebuild(&rows).unwrap();
    let run = state.task_run("run").unwrap();
    assert_eq!(run.budget.consecutive_verification_failures, 2);
    rows[5].event_id = rows[2].event_id.clone();
    assert!(StateStore::rebuild(&rows).is_err());
}

#[test]
fn verification_reset_clears_only_the_streak_and_requires_a_new_failure_before_reuse() {
    let mut rows = model_history();
    reject_next(&rows, VERIFICATION_RESET, json!({}));
    rows.push(event(5, VERIFICATION_FAILURE, Some("a"), json!({})));
    rows.push(event(6, VERIFICATION_FAILURE, Some("a"), json!({})));
    let before = StateStore::rebuild(&rows).unwrap();
    let mut expected = before.task_run("run").unwrap().clone();
    assert_eq!(expected.budget.consecutive_verification_failures, 2);

    let mut reset = event(7, VERIFICATION_RESET, Some("a"), json!({}));
    reset.occurred_at = "2026-01-01T00:00:07Z".into();
    expected.budget.consecutive_verification_failures = 0;
    expected.heartbeat_at = Some(reset.occurred_at.clone());
    expected.object_version += 1;
    rows.push(reset);
    let interrupted = StateStore::rebuild(&rows).unwrap();
    assert_eq!(interrupted.task_run("run"), Some(&expected));
    reject_next(&rows, VERIFICATION_RESET, json!({}));

    rows.push(event(8, VERIFICATION_FAILURE, Some("a"), json!({})));
    rows.push(event(9, VERIFICATION_RESET, Some("a"), json!({})));
    let next = StateStore::rebuild(&rows).unwrap();
    assert_eq!(next.task_run("run").unwrap().budget, expected.budget);
    rows[8].event_id = rows[6].event_id.clone();
    assert!(StateStore::rebuild(&rows).is_err());
}

#[test]
fn verification_reset_on_retry_preserves_the_failed_parent_and_survives_completion() {
    let mut rows = history();
    rows[2] = event(3, VERIFICATION_FAILURE, Some("a"), json!({}));
    let legacy = StateStore::rebuild(&rows).unwrap();
    let original = legacy.task_run("run").unwrap();
    assert_eq!(original.budget.consecutive_verification_failures, 1);

    // Neither finishing the parent nor starting the child clears the shared streak.
    let retry = StateStore::rebuild(&rows[..5]).unwrap();
    let mut expected = retry.task_run("run").unwrap().clone();
    assert_eq!(expected.budget.consecutive_verification_failures, 1);
    assert_eq!(expected.current_attempt_id.as_deref(), Some("b"));
    let reset = event(6, VERIFICATION_RESET, Some("b"), json!({}));
    expected.budget.consecutive_verification_failures = 0;
    expected.heartbeat_at = Some(reset.occurred_at.clone());
    expected.object_version += 1;
    rows.insert(5, reset);
    let interrupted = StateStore::rebuild(&rows[..6]).unwrap();
    assert_eq!(interrupted.task_run("run"), Some(&expected));

    rows[6] = event(7, "attempt_finished", Some("b"), rows[6].payload.clone());
    rows[7] = event(8, "task_run_succeeded", Some("b"), json!({}));
    let completed = StateStore::rebuild(&rows).unwrap();
    let run = completed.task_run("run").unwrap();
    assert_eq!(run.status, TaskRunStatus::Succeeded);
    assert_eq!(run.attempts[0], original.attempts[0]);
    assert_eq!(run.budget, expected.budget);
    assert_eq!(run.heartbeat_at, expected.heartbeat_at);
    assert_eq!(run.object_version, expected.object_version + 2);
}

#[test]
fn verification_reset_requires_empty_object_and_current_running_attempt() {
    let mut rows = history();
    rows[2] = event(3, VERIFICATION_FAILURE, Some("a"), json!({}));
    for payload in [
        json!({"count": 0}),
        json!({"consecutive_verification_failures": 0}),
        json!({"verification_status": "passed"}),
        json!([]),
        Value::Null,
    ] {
        reject_next(&rows[..3], VERIFICATION_RESET, payload);
    }
    for (len, attempt) in [
        (1, Some("a")),
        (3, None),
        (4, Some("a")),
        (5, Some("a")),
        (6, Some("b")),
        (7, Some("b")),
    ] {
        let mut prefix = rows[..len].to_vec();
        let seq = len as u64 + 1;
        prefix.push(event(seq, VERIFICATION_RESET, attempt, json!({})));
        assert!(StateStore::rebuild(&prefix).is_err(), "{len} {attempt:?}");
    }
}

#[test]
fn model_step_and_settlement_advance_once_and_only_the_step_refreshes_heartbeat() {
    let mut rows = model_history();
    rows[0].payload["reported_token_limit"] = json!(5);
    let before = StateStore::rebuild(&rows[..2]).unwrap();
    let mut expected = before.task_run("run").unwrap().clone();
    assert_eq!(expected.object_version, 2);
    assert_eq!(expected.reported_token_budget().unwrap().limit(), 5);
    expected.budget.steps_used += 1;
    expected.budget.model_calls_used += 1;
    expected.heartbeat_at = Some(rows[2].occurred_at.clone());
    expected.object_version += 1;
    let charged = StateStore::rebuild(&rows[..3]).unwrap();
    assert_eq!(charged.task_run("run"), Some(&expected));

    let state = StateStore::rebuild(&rows).unwrap();
    let run = state.task_run("run").unwrap();
    assert_eq!(run.object_version, 4);
    assert_eq!(run.budget, expected.budget);
    assert_eq!(run.heartbeat_at, expected.heartbeat_at);
    let tokens = run.reported_token_budget().unwrap();
    assert_eq!(tokens.known_input_tokens(), 3);
    assert_eq!(tokens.known_output_tokens(), 2);
    assert_eq!(tokens.known_total_tokens(), 5);
    assert_eq!(tokens.records().len(), 1);
    assert_eq!(tokens.records()[0].model_call_id(), "call");
    assert_eq!(tokens.blocked(), None);
    reject_next(&rows, MODEL_STEP, json!({"model_call_id":"next"}));
}

const MODEL_STEP: &str = "task_run_model_step_consumed";
const SETTLED: &str = "task_run_model_settled";
const AUDIT_BLOCKED: &str = "task_run_audit_blocked";

fn model_history() -> Vec<EventEnvelope> {
    let mut rows = history();
    rows.truncate(4);
    rows[0].payload["reported_token_limit"] = json!(10);
    rows[1].payload["route_decision_id"] = json!("route");
    rows[1].payload["resolved_prompt_pack_id"] = json!("pack");
    rows[2] = event(3, MODEL_STEP, Some("a"), json!({"model_call_id":"call"}));
    rows[2].occurred_at = "2026-01-01T00:00:03Z".into();
    rows[3] = event(
        4,
        SETTLED,
        Some("a"),
        json!({"model_call_id":"call","input_tokens":3,"output_tokens":2}),
    );
    rows[3].occurred_at = "2026-01-01T00:00:04Z".into();
    rows
}

fn repair_model_history() -> Vec<EventEnvelope> {
    let mut rows = model_history();
    for row in &mut rows {
        row.loop_run_id = Some("child".into());
    }
    rows[0].payload["budget"] = json!(LoopBudget::new(1, 2, 1, 1, 0, 1, 1, 1));
    rows[0].payload["repair"] = json!({
        "parent_loop_run_id": "parent",
        "parent_task_run_id": "prior-run",
        "usage": {"model_call_id":"call-parent-step-1", "input_tokens":3, "output_tokens":2}
    });
    rows[2].payload["model_call_id"] = json!("call-child-step-1");
    rows[3].payload =
        json!({"model_call_id":"call-child-step-1","input_tokens":1,"output_tokens":4});
    rows
}

#[test]
fn repair_start_replays_parent_usage_without_local_consumption() {
    let mut rows = repair_model_history();
    let started = StateStore::rebuild(&rows[..1]).unwrap();
    let run = started.task_run("run").unwrap();
    assert!(started.task_run("prior-run").is_none());
    assert_eq!(run.object_version, 1);
    assert_eq!(run.heartbeat_at, None);
    assert!(run.attempts.is_empty());
    assert_eq!(run.budget, LoopBudget::new(1, 2, 1, 1, 0, 1, 1, 1));
    let tokens = run.reported_token_budget().unwrap();
    assert_eq!(tokens.limit(), 10);
    assert_eq!(tokens.known_total_tokens(), 5);
    assert_eq!(tokens.blocked(), None);
    let parent = &rows[0].payload["repair"]["usage"];
    assert_eq!(json!(tokens.records()), json!([parent]));

    let charged = StateStore::rebuild(&rows[..3]).unwrap();
    let child = charged.task_run("run").unwrap();
    assert_eq!(child.object_version, 3);
    assert_eq!(child.reported_token_budget(), Some(tokens));
    assert_eq!(child.attempts[0].reason, AttemptReason::Initial);
    assert_eq!(child.attempts[0].parent_attempt_id, None);
    assert_eq!(child.budget.attempts_used, 1);
    assert_eq!(
        (child.budget.steps_used, child.budget.model_calls_used),
        (1, 1)
    );
    reject_next(
        &rows[..2],
        MODEL_STEP,
        json!({"model_call_id":"call-parent-step-1"}),
    );
    reject_next(&rows[..3], SETTLED, parent.clone());
    let success = history()[5].payload.clone();
    reject_next(&rows[..3], "attempt_finished", success.clone());
    reject_next(&rows, SETTLED, rows[3].payload.clone());

    rows.push(event(5, "attempt_finished", Some("a"), success));
    rows.push(event(6, "task_run_succeeded", Some("a"), json!({})));
    let state = StateStore::rebuild(&rows).unwrap();
    let run = state.task_run("run").unwrap();
    assert_eq!(run.status, TaskRunStatus::Succeeded);
    assert_eq!(run.object_version, 6);
    assert_eq!(run.budget, child.budget);
    let tokens = run.reported_token_budget().unwrap();
    assert_eq!(tokens.known_total_tokens(), 10);
    assert_eq!(
        json!(tokens.records()),
        json!([rows[0].payload["repair"]["usage"], rows[3].payload])
    );
}

#[track_caller]
fn reject_repair_start(change: impl FnOnce(&mut EventEnvelope)) {
    let mut rows = repair_model_history();
    change(&mut rows[0]);
    assert!(StateStore::rebuild(&rows[..1]).is_err(), "{:?}", rows[0]);
}

#[test]
fn repair_start_requires_distinct_run_identities_and_exact_parent_call() {
    for child in [None, Some(" "), Some("parent")] {
        reject_repair_start(|e| e.loop_run_id = child.map(String::from));
    }
    for task in ["", " ", "run"] {
        reject_repair_start(|e| e.payload["repair"]["parent_task_run_id"] = json!(task));
    }
    reject_repair_start(|e| {
        e.payload["repair"]["parent_loop_run_id"] = json!(" ");
        e.payload["repair"]["usage"]["model_call_id"] = json!("call- -step-1");
    });
    for call in [
        "call-other-step-1",
        "call-parent-step-2",
        "call-child-step-1",
    ] {
        reject_repair_start(|e| e.payload["repair"]["usage"]["model_call_id"] = json!(call));
    }
}

#[test]
fn repair_start_requires_closed_objects_and_complete_usage_with_headroom() {
    reject_repair_start(|e| e.payload["repair"] = Value::Null);
    reject_repair_start(|e| {
        e.payload["repair"] = json!(["parent", "prior-run", e.payload["repair"]["usage"]]);
    });
    reject_repair_start(|e| e.payload["repair"]["usage"] = json!(["call-parent-step-1", 3, 2]));
    reject_repair_start(|e| e.payload["repair"]["extra"] = json!(true));
    reject_repair_start(|e| e.payload["repair"]["usage"]["extra"] = json!(true));
    for field in ["parent_loop_run_id", "parent_task_run_id", "usage"] {
        reject_repair_start(|e| e.payload["repair"][field] = Value::Null);
        reject_repair_start(|e| {
            e.payload["repair"].as_object_mut().unwrap().remove(field);
        });
    }
    for field in ["model_call_id", "input_tokens", "output_tokens"] {
        reject_repair_start(|e| e.payload["repair"]["usage"][field] = Value::Null);
        reject_repair_start(|e| {
            e.payload["repair"]["usage"]
                .as_object_mut()
                .unwrap()
                .remove(field);
        });
    }
    reject_repair_start(|e| {
        e.payload
            .as_object_mut()
            .unwrap()
            .remove("reported_token_limit");
    });
    for limit in [Value::Null, json!(0), json!(4), json!(5)] {
        reject_repair_start(|e| e.payload["reported_token_limit"] = limit);
    }
    reject_repair_start(|e| e.payload["repair"]["usage"]["input_tokens"] = json!(u64::MAX));
    let mut rows = repair_model_history();
    rows[0].payload["reported_token_limit"] = json!(6);
    StateStore::rebuild(&rows[..3]).unwrap();
}

#[test]
fn repair_start_rejects_any_local_consumption() {
    for counter in [
        "steps_used",
        "tool_calls_used",
        "model_calls_used",
        "attempts_used",
        "goal_revisions_used",
        "no_progress_steps_used",
        "same_action_repetitions_used",
        "consecutive_verification_failures",
    ] {
        reject_repair_start(|e| e.payload["budget"][counter] = json!(1));
    }
}

#[track_caller]
fn reject_next(prefix: &[EventEnvelope], kind: &str, payload: Value) {
    let mut rows = prefix.to_vec();
    rows.push(event(rows.len() as u64 + 1, kind, Some("a"), payload));
    assert!(StateStore::rebuild(&rows).is_err(), "accepted {kind}");
}

#[test]
fn model_step_requires_bindings_and_available_budgets_but_token_limit_is_optional() {
    let mut rows = model_history();
    rows[0]
        .payload
        .as_object_mut()
        .unwrap()
        .remove("reported_token_limit");
    let legacy = StateStore::rebuild(&rows[..3]).unwrap();
    let run = legacy.task_run("run").unwrap();
    assert!(run.reported_token_budget().is_none());
    assert_eq!((run.budget.steps_used, run.budget.model_calls_used), (4, 1));
    assert!(StateStore::rebuild(&rows).is_err());
    reject_next(&rows[..3], AUDIT_BLOCKED, json!({}));
    for invalid in [Value::Null, json!(-1), json!(1.5), json!("5"), json!(true)] {
        reject_at(0, |e| e.payload["reported_token_limit"] = invalid);
    }
    rows[0].payload["reported_token_limit"] = json!(0);
    let state = StateStore::rebuild(&rows[..2]).unwrap();
    let tokens = state
        .task_run("run")
        .unwrap()
        .reported_token_budget()
        .unwrap();
    assert_eq!(tokens.limit(), 0);
    assert!(StateStore::rebuild(&rows[..3]).is_err());

    for binding in ["route_decision_id", "resolved_prompt_pack_id"] {
        let mut rows = model_history();
        rows[1].payload.as_object_mut().unwrap().remove(binding);
        assert!(StateStore::rebuild(&rows[..3]).is_err());
    }
    for (field, limit) in [("max_steps", 3), ("max_model_calls", 0)] {
        let mut rows = model_history();
        rows[0].payload["budget"][field] = json!(limit);
        assert!(StateStore::rebuild(&rows[..3]).is_err());
    }
}

#[test]
fn model_payloads_are_closed_and_settlement_requires_one_pending_call() {
    let rows = model_history();
    for payload in [
        json!({}),
        json!({"model_call_id":" "}),
        json!({"model_call_id":1}),
        json!({"model_call_id":"call","steps_used":1}),
        json!({"model_call_id":"call","repair_dispatch":null}),
        json!({"model_call_id":"call","repair_dispatch":{}}),
        json!(["call"]),
    ] {
        reject_next(&rows[..2], MODEL_STEP, payload);
    }
    for payload in [
        json!({"model_call_id":"call","output_tokens":2}),
        json!({"model_call_id":"call","input_tokens":3}),
        json!({"model_call_id":"call","input_tokens":-1,"output_tokens":2}),
        json!({"model_call_id":"call","input_tokens":3,"output_tokens":"2"}),
        json!({"model_call_id":"call","input_tokens":3,"output_tokens":2,"extra":0}),
        json!({"model_call_id":"other","input_tokens":3,"output_tokens":2}),
        json!(["call", 3, 2]),
    ] {
        reject_next(&rows[..3], SETTLED, payload);
    }
    reject_next(&rows[..2], SETTLED, rows[3].payload.clone());
    reject_next(&rows[..3], MODEL_STEP, rows[2].payload.clone());
    reject_next(&rows, MODEL_STEP, rows[2].payload.clone());
    reject_next(&rows, SETTLED, rows[3].payload.clone());
}

#[test]
fn pending_model_calls_cannot_be_settled_by_another_attempt_or_run() {
    let mut rows = model_history();
    let usage = rows.pop().unwrap().payload;
    let mut retry = rows.clone();
    retry.extend_from_slice(&history()[3..5]);
    StateStore::rebuild(&retry).unwrap();
    retry.push(event(6, SETTLED, Some("b"), usage));
    assert!(StateStore::rebuild(&retry).is_err());

    let mut other = model_history();
    other.remove(2);
    for (seq, row) in (4..).zip(&mut other) {
        row.task_run_id = Some("other".into());
        row.aggregate_id = "other".into();
        row.event_id = format!("e-{seq}");
        row.sequence_no = Some(seq);
    }
    rows.extend(other);
    StateStore::rebuild(&rows[..5]).unwrap();
    assert!(StateStore::rebuild(&rows).is_err());
}

#[test]
fn incomplete_or_overflowing_usage_is_recorded_and_blocks_further_sends() {
    use ReportedTokenBudgetError::{Overflow, UnknownUsage};
    for (input, output, error) in [
        (None, Some(2), UnknownUsage),
        (Some(3), None, UnknownUsage),
        (None, None, UnknownUsage),
        (Some(u64::MAX), Some(1), Overflow),
    ] {
        let mut rows = model_history();
        rows[3].payload["input_tokens"] = json!(input);
        rows[3].payload["output_tokens"] = json!(output);
        let state = StateStore::rebuild(&rows).unwrap();
        let run = state.task_run("run").unwrap();
        assert_eq!(run.object_version, 4);
        let tokens = run.reported_token_budget().unwrap();
        assert_eq!(tokens.blocked(), Some(error));
        assert_eq!(tokens.records().len(), 1);
        assert_eq!(tokens.records()[0].input_tokens(), input);
        assert_eq!(tokens.records()[0].output_tokens(), output);
        reject_next(&rows, MODEL_STEP, json!({"model_call_id":"next"}));
    }
}

#[test]
fn unsettled_charges_allow_interruption_and_failure_but_not_success() {
    let mut rows = model_history();
    let success = history()[5].payload.clone();
    let failure = history()[3].payload.clone();
    let interrupted = StateStore::rebuild(&rows[..3]).unwrap();
    let charged = interrupted.task_run("run").unwrap();
    assert_eq!(charged.status, TaskRunStatus::Running);
    reject_next(&rows[..3], "attempt_finished", success.clone());
    reject_next(&rows[..3], AUDIT_BLOCKED, json!({"reason":"audit"}));
    rows.push(event(5, "attempt_finished", Some("a"), success.clone()));
    rows.push(event(6, "task_run_succeeded", Some("a"), json!({})));
    StateStore::rebuild(&rows).unwrap();

    rows.truncate(3);
    rows.push(event(4, AUDIT_BLOCKED, Some("a"), json!({})));
    let blocked = StateStore::rebuild(&rows).unwrap();
    let run = blocked.task_run("run").unwrap();
    assert_eq!(run.object_version, charged.object_version + 1);
    assert_eq!(run.budget, charged.budget);
    assert_eq!(run.heartbeat_at, charged.heartbeat_at);
    assert_eq!(
        run.reported_token_budget().unwrap().blocked(),
        Some(ReportedTokenBudgetError::AuditFailure)
    );
    reject_next(&rows, "attempt_finished", success);
    reject_next(&rows, MODEL_STEP, json!({"model_call_id":"next"}));
    rows.push(event(5, "attempt_finished", Some("a"), failure));
    reject_next(&rows, AUDIT_BLOCKED, json!({}));
    reject_next(&rows, MODEL_STEP, json!({"model_call_id":"next"}));
    rows.push(event(6, "task_run_failed", Some("a"), json!({})));
    let failed = StateStore::rebuild(&rows).unwrap();
    assert_eq!(
        failed.task_run("run").unwrap().status,
        TaskRunStatus::Failed
    );
}

#[test]
fn running_evidence_only_extends_attempt_refs_and_finish_preserves_the_prefix() {
    let kind = "task_run_evidence";
    let mut rows = model_history();
    let state = StateStore::rebuild(&rows).unwrap();
    let mut expected = state.task_run("run").unwrap().clone();
    for (seq, reference) in [(5, "model"), (6, "audit")] {
        expected.attempts[0].evidence_refs.push(reference.into());
        expected.object_version += 1;
        let payload = json!({"evidence_refs":expected.attempts[0].evidence_refs});
        rows.push(event(seq, kind, Some("a"), payload));
        let state = StateStore::rebuild(&rows).unwrap();
        assert_eq!(state.task_run("run"), Some(&expected));
    }
    for refs in [
        json!([]),
        json!([" "]),
        json!(["model", "model"]),
        json!([1]),
        Value::Null,
    ] {
        reject_next(&rows[..4], kind, json!({"evidence_refs":refs}));
    }
    reject_next(
        &rows[..4],
        kind,
        json!({"evidence_refs":["model"],"extra":0}),
    );
    let mut finish = history()[5].payload.clone();
    for refs in [json!(["model"]), json!(["other", "audit"])] {
        reject_next(&rows, kind, json!({"evidence_refs":refs}));
        finish["evidence_refs"] = refs;
        reject_next(&rows, "attempt_finished", finish.clone());
    }
    finish["evidence_refs"] = json!(["model", "audit", "check"]);
    rows.push(event(7, "attempt_finished", Some("a"), finish));
    StateStore::rebuild(&rows).unwrap();
    reject_next(
        &rows,
        kind,
        json!({"evidence_refs":["model","audit","check","late"]}),
    );
}

#[test]
fn cancellation_requires_cancelled_attempt_and_copies_its_summary() {
    let mut rows = history();
    rows.truncate(4);
    let kind = "task_run_cancelled";
    reject_next(&rows[..3], kind, json!({}));
    reject_next(&rows, kind, json!({}));
    rows[3].payload["status"] = json!("cancelled");
    rows[3].payload["artifact_refs"] = json!(["partial"]);
    reject_next(&rows, kind, json!({"status":"cancelled"}));
    rows.push(event(5, kind, Some("a"), json!({})));
    let state = StateStore::rebuild(&rows).unwrap();
    let run = state.task_run("run").unwrap();
    assert_eq!(run.object_version, 5);
    assert_eq!(run.status, TaskRunStatus::Cancelled);
    assert_eq!(run.finished_at.as_ref(), Some(&rows[4].occurred_at));
    assert_eq!(run.verification_status, "failed");
    assert_eq!(run.artifact_refs, ["partial"]);
    assert_eq!(run.evidence_refs, ["first"]);
}

fn bind_retry(rows: &mut [EventEnvelope], root: &str, child: &str) {
    let parent = format!("{root}:attempt:1");
    for (index, row) in rows.iter_mut().enumerate() {
        row.sequence_no = Some(index as u64 + 1);
        row.event_id = format!("event-{index}");
        row.aggregate_id = root.into();
        row.task_run_id = Some(root.into());
        row.attempt_id = (index != 0).then(|| parent.clone());
    }
    let retry = rows.last_mut().unwrap();
    retry.attempt_id = Some(child.into());
    retry.payload["parent_attempt_id"] = json!(parent);
}

#[test]
fn ordinary_provider_retry_can_share_a_p13_shaped_task_and_loop_id() {
    let root = format!("p13-{}", "a".repeat(64));
    let child = format!("{root}:attempt:recovery:1");
    let mut rows = model_history();
    rows.extend_from_slice(&history()[3..5]);
    rows[4].payload["verification_status"] = json!("provider_recovery");
    bind_retry(&mut rows, &root, &child);
    for row in &mut rows {
        row.loop_run_id = Some(root.clone());
    }
    let state = StateStore::rebuild(&rows).unwrap();
    let run = state.task_run(&root).unwrap();
    assert_eq!(run.current_attempt_id.as_ref(), Some(&child));
    assert_eq!(run.attempts[1].parent_attempt_id, rows[1].attempt_id);
    assert_eq!(run.attempts[1].reason, AttemptReason::Retry);
    assert_eq!(run.budget.model_calls_used, 1);
    assert_eq!(run.reported_token_budget().unwrap().known_total_tokens(), 5);
    assert!(run.repair_claim().is_none());
    rows[4].payload["verification_status"] = json!("functional_test_failed");
    let state = StateStore::rebuild(&rows).unwrap();
    let ordinary = state.task_run(&root).unwrap();
    assert_eq!(ordinary.current_attempt_id.as_ref(), Some(&child));
    assert!(ordinary.repair_claim().is_none());
}

#[test]
fn legacy_provider_retry_with_unbound_start_can_reopen_a_p13_shaped_run() {
    use steerbox::domain::GoalContract;
    use steerbox::loop_controller::ReadOnlyLoopController;

    let root = format!("p13-{}", "a".repeat(64));
    let child = format!("{root}:attempt:recovery:1");
    let mut rows = model_history();
    rows.extend_from_slice(&history()[3..5]);
    rows[4].payload["verification_status"] = json!("provider_recovery");
    bind_retry(&mut rows, &root, &child);
    for row in &mut rows {
        row.loop_run_id = Some(root.clone());
    }
    rows[0].loop_run_id = None;

    // The provider and the fixed reproduction can also share this event ID.
    rows[0].event_id = format!("{root}:task_run_started");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("events.jsonl");
    let mut log = EventLog::open(&path).unwrap();
    for row in rows.iter().cloned() {
        log.append(row).unwrap();
    }
    drop(log);
    let log = EventLog::open(&path).unwrap();
    let state = StateStore::rebuild(&log.read_all().unwrap()).unwrap();
    let run = state.task_run(&root).unwrap();
    assert_eq!(run.status, TaskRunStatus::Running);
    assert_eq!(run.current_attempt_id.as_ref(), Some(&child));
    assert_eq!(run.attempts[1].reason, AttemptReason::Retry);
    assert_eq!(run.attempts[1].status, AttemptStatus::Running);
    assert!(run.repair_claim().is_none());

    let goal = GoalContract::new(
        "goal",
        "project",
        "inspect",
        vec![".".into()],
        vec![],
        vec!["done".into()],
    );
    let controller = ReadOnlyLoopController::start_with_task_run(log, goal, &root, run.clone())
        .expect("an omitted legacy loop binding must not reserve a P13 repair");
    assert_eq!(controller.task_run(), run);
    drop(controller);

    let after = EventLog::read_existing(&path).unwrap();
    assert_eq!(after.len(), rows.len() + 1);
    assert_eq!(&after[..rows.len()], rows.as_slice());
    let started = &after[rows.len()];
    assert_eq!(started.event_type, "loop_started");
    assert_eq!(started.loop_run_id.as_ref(), Some(&root));
    assert_eq!(started.task_run_id.as_ref(), Some(&root));
    assert_eq!(started.attempt_id.as_ref(), Some(&child));
    let rebuilt = StateStore::rebuild(&after).unwrap();
    assert_eq!(rebuilt.task_run(&root), Some(run));
}

#[test]
fn p13_parent_cannot_downgrade_to_an_unclaimed_retry_with_partial_evidence() {
    let hex = "a".repeat(64);
    let root = format!("p13-{hex}");
    let refs = ["build", "test", "receipt", "diagnostic"]
        .map(|role| format!("p13:v1:{role}:sha256:{hex}"));
    for (count, verification) in [
        (4, "functional_test_failed"),
        (3, "failed"),
        (0, "functional_test_failed"),
    ] {
        let mut rows = history();
        rows.truncate(5);
        rows[0].payload = json!({
            "budget": LoopBudget::new(4, 3, 1, 2, 0, 2, 2, 2),
            "workspace_ref": format!("sha256:{hex}"), "reported_token_limit": 500
        });
        rows[2].event_type = VERIFICATION_FAILURE.into();
        rows[3].payload["verification_status"] = json!(verification);
        rows[3].payload["evidence_refs"] = json!(&refs[..count]);
        if count != 0 {
            let evidence = json!({"evidence_refs": &refs[..count]});
            rows.insert(3, event(4, "task_run_evidence", Some("a"), evidence));
        }
        bind_retry(&mut rows, &root, &format!("{root}:attempt:2"));
        StateStore::rebuild(&rows[..rows.len() - 1]).unwrap();
        for binding in [None, Some(root.clone())] {
            rows.last_mut().unwrap().loop_run_id = binding;
            assert!(
                matches!(
                    StateStore::rebuild(&rows),
                    Err(steerbox::state_store::StateStoreError::InvalidField { reason, .. })
                        if reason == "missing repair reservation"
                ),
                "refs={count}, status={verification}, child loop={:?}",
                rows.last().unwrap().loop_run_id
            );
        }
    }
}

#[test]
fn explicit_loop_bindings_must_agree_even_when_legacy_events_omit_them() {
    let mut legacy = history();
    legacy[1].loop_run_id = Some("late".into());
    StateStore::rebuild(&legacy).unwrap();
    legacy[4].loop_run_id = Some("other".into());
    assert!(StateStore::rebuild(&legacy).is_err());
    let mut rows = history();
    rows.insert(3, event(4, "task_run_step_consumed", Some("a"), json!({})));
    for (index, row) in rows.iter_mut().enumerate() {
        row.sequence_no = Some(index as u64 + 1);
        row.event_id = format!("loop-event-{index}");
        row.loop_run_id = Some("loop".into());
    }
    let state = StateStore::rebuild(&rows).unwrap();
    let run = state.task_run("run").unwrap();
    assert_eq!(run.status, TaskRunStatus::Succeeded);
    assert_eq!(run.budget.steps_used, 4);
    for index in 1..rows.len() {
        let mut prefix = rows[..=index].to_vec();
        prefix[index].loop_run_id = Some("other".into());
        assert!(StateStore::rebuild(&prefix).is_err());
        prefix[index].loop_run_id = None;
        StateStore::rebuild(&prefix).unwrap();
    }
}

#[test]
fn sequential_loops_accept_terminal_or_new_child_attempt() {
    let mut base = history();
    base.truncate(2);

    // The prior Attempt is terminal before the second loop starts.
    let mut terminal = base.clone();
    terminal.push(loop_event_attempt(
        3,
        "loop_started",
        "loop-1",
        "run",
        Some("a"),
    ));
    terminal.push(loop_event_attempt(
        4,
        "loop_completed",
        "loop-1",
        "run",
        Some("a"),
    ));
    terminal.push(event(
        5,
        "attempt_finished",
        Some("a"),
        json!({
            "status":"waiting_human", "verification_status":"not_run",
            "artifact_refs":[], "evidence_refs":[]
        }),
    ));
    terminal.push(loop_event_attempt(
        6,
        "loop_started",
        "loop-2",
        "run",
        Some("a"),
    ));
    let state = StateStore::rebuild(&terminal).unwrap();
    assert_eq!(state.loops().count(), 2);
    assert_eq!(
        state.loop_run("loop-1").unwrap().status,
        LoopStatus::Completed
    );
    assert_eq!(
        state.loop_run("loop-2").unwrap().status,
        LoopStatus::Running
    );
    assert_eq!(
        state.task_run("run").unwrap().status,
        TaskRunStatus::Running
    );

    // A new child Attempt started after the prior loop is also sufficient.
    let mut child = base.clone();
    child.push(loop_event_attempt(
        3,
        "loop_started",
        "loop-1",
        "run",
        Some("a"),
    ));
    child.push(loop_event_attempt(
        4,
        "loop_completed",
        "loop-1",
        "run",
        Some("a"),
    ));
    child.push(event(
        5,
        "attempt_finished",
        Some("a"),
        json!({
            "status":"waiting_human", "verification_status":"not_run",
            "artifact_refs":[], "evidence_refs":[]
        }),
    ));
    child.push(event(
        6,
        "attempt_started",
        Some("b"),
        json!({
            "reason":"retry", "parent_attempt_id":"a",
            "route_decision_id":"route", "resolved_prompt_pack_id":"pack"
        }),
    ));
    child.push(loop_event_attempt(
        7,
        "loop_started",
        "loop-2",
        "run",
        Some("b"),
    ));
    let state = StateStore::rebuild(&child).unwrap();
    assert_eq!(state.loops().count(), 2);
    assert_eq!(
        state.task_run("run").unwrap().current_attempt_id.as_deref(),
        Some("b")
    );
}

#[test]
fn sequential_loops_reject_same_running_attempt_and_conflicting_bindings() {
    let mut base = history();
    base.truncate(2);
    base.push(loop_event_attempt(
        3,
        "loop_started",
        "loop-1",
        "run",
        Some("a"),
    ));
    base.push(loop_event_attempt(
        4,
        "loop_completed",
        "loop-1",
        "run",
        Some("a"),
    ));

    // loop_completed before attempt_finished is an interrupted prefix: the same
    // Running Attempt cannot own a second loop.
    let mut same_attempt = base.clone();
    same_attempt.push(loop_event_attempt(
        5,
        "loop_started",
        "loop-2",
        "run",
        Some("a"),
    ));
    assert!(matches!(
        StateStore::rebuild(&same_attempt),
        Err(steerbox::state_store::StateStoreError::InvalidTransition { .. })
    ));

    // An active loop still rejects a concurrent second loop.
    let mut concurrent = base[..3].to_vec();
    concurrent.push(loop_event_attempt(
        4,
        "loop_started",
        "loop-2",
        "run",
        Some("a"),
    ));
    assert!(matches!(
        StateStore::rebuild(&concurrent),
        Err(steerbox::state_store::StateStoreError::InvalidTransition { .. })
    ));

    let mut reused = base.clone();
    reused.push(loop_event_attempt(
        5,
        "loop_started",
        "loop-1",
        "run",
        Some("a"),
    ));
    assert!(StateStore::rebuild(&reused).is_err());

    // A task lifecycle event cannot bind the same loop ID to another TaskRun.
    let mut cross_task = base;
    let mut other = EventEnvelope::new(
        "task_run",
        "other-start",
        "task_run_started",
        "other",
        "corr",
        json!({
            "budget": LoopBudget::new(1, 0, 0, 1, 0, 1, 1, 1),
            "workspace_ref": "workspace"
        }),
    )
    .unwrap();
    other.sequence_no = Some(5);
    other.project_id = Some("project".into());
    other.goal_id = Some("goal".into());
    other.task_id = Some("task".into());
    other.task_run_id = Some("other".into());
    other.loop_run_id = Some("loop-1".into());
    cross_task.push(other);
    assert!(StateStore::rebuild(&cross_task).is_err());
}

#[test]
fn loop_started_attempt_must_be_the_current_attempt() {
    // TaskRun has current attempt b (a failed earlier). A loop claiming the old
    // attempt a is rejected; one claiming b is accepted.
    let mut stale = history();
    stale.truncate(5);
    stale.push(loop_event_attempt(
        6,
        "loop_started",
        "loop-stale",
        "run",
        Some("a"),
    ));
    assert!(matches!(
        StateStore::rebuild(&stale),
        Err(steerbox::state_store::StateStoreError::InvalidTransition { .. })
    ));

    let mut current = history();
    current.truncate(5);
    current.push(loop_event_attempt(
        6,
        "loop_started",
        "loop-current",
        "run",
        Some("b"),
    ));
    assert!(StateStore::rebuild(&current).is_ok());
}

#[test]
fn loop_origin_scope_must_match_task_run_project_goal_and_portfolio() {
    let mut base = history();
    base.truncate(2);

    let matching = loop_event_attempt(3, "loop_started", "loop-1", "run", Some("a"));
    let mut rows = base.clone();
    rows.push(matching);
    assert!(StateStore::rebuild(&rows).is_ok());

    for (field, value) in [
        ("project_id", "other-project"),
        ("goal_id", "other-goal"),
        ("portfolio_id", "other-portfolio"),
    ] {
        let mut loop_start = loop_event_attempt(3, "loop_started", "loop-1", "run", Some("a"));
        match field {
            "project_id" => loop_start.project_id = Some(value.into()),
            "goal_id" => loop_start.goal_id = Some(value.into()),
            "portfolio_id" => loop_start.portfolio_id = Some(value.into()),
            _ => unreachable!(),
        }
        let mut rows = base.clone();
        rows.push(loop_start);
        assert!(
            StateStore::rebuild(&rows).is_err(),
            "loop {field} must match TaskRun origin"
        );
    }
}

#[test]
fn second_loop_rejects_a_completed_task_run_but_preserves_single_loop_legacy() {
    // The existing fixture ends a TaskRun successfully and then adds one loop.
    // A first legacy loop remains valid; a second loop requires a Running TaskRun.
    let mut rows = history();
    rows.push(loop_event(8, "loop_started", "loop-1", "run"));
    assert!(StateStore::rebuild(&rows).is_ok());
    rows.push(loop_event(9, "loop_started", "loop-1", "run"));
    assert!(StateStore::rebuild(&rows).is_err());

    let mut two = history();
    two.push(loop_event(8, "loop_started", "loop-1", "run"));
    two.push(loop_event(9, "loop_completed", "loop-1", "run"));
    two.push(loop_event(10, "loop_started", "loop-2", "run"));
    assert!(matches!(
        StateStore::rebuild(&two),
        Err(steerbox::state_store::StateStoreError::InvalidTransition { .. })
    ));
}

#[test]
fn whole_lifecycle_must_match_the_actual_loop_in_both_directions() {
    let mut rows = history();
    for row in &mut rows {
        row.loop_run_id = Some("bound".into());
    }
    StateStore::rebuild(&rows).unwrap();
    for (id, task, valid) in [
        ("bound", "run", true),
        ("other", "run", false),
        ("bound", "other", false),
    ] {
        let mut start =
            EventEnvelope::new("loop_run", "start", "loop_started", id, id, json!({})).unwrap();
        start.goal_id = Some("goal".into());
        start.loop_run_id = Some(id.into());
        start.task_run_id = Some(task.into());
        let mut events = rows.clone();
        events.push(start);
        assert_eq!(StateStore::rebuild(&events).is_ok(), valid);
        events.rotate_right(1);
        assert_eq!(StateStore::rebuild(&events).is_ok(), valid);
    }
}

#[test]
fn heartbeat_and_terminal_events_do_not_create_another_attempt() {
    let mut events = history();
    events.truncate(4);
    let active = StateStore::rebuild(&events[..3]).unwrap();
    let run = active.task_run("run").unwrap();
    assert_eq!(run.heartbeat_at.as_ref(), Some(&events[2].occurred_at));
    assert_eq!(run.status, TaskRunStatus::Running);
    assert_eq!(run.attempt("a").unwrap().status, AttemptStatus::Running);

    for (kind, status, expected) in [
        ("task_run_failed", "failed", TaskRunStatus::Failed),
        (
            "task_run_waiting",
            "waiting_human",
            TaskRunStatus::WaitingHuman,
        ),
    ] {
        let mut rows = events.clone();
        rows[3].payload["status"] = json!(status);
        rows.push(event(5, kind, Some("a"), json!({})));
        let state = StateStore::rebuild(&rows).unwrap();
        let run = state.task_run("run").unwrap();
        assert_eq!(run.status, expected);
        assert_eq!(run.attempts.len(), 1);
        assert_eq!(run.budget.attempts_used, 1);
        assert_eq!(run.verification_status, "failed");
        assert_eq!(run.evidence_refs, ["first"]);
    }
}

#[test]
fn synthetic_events_allow_missing_sequences_and_increasing_gaps() {
    let mut rows = history();
    for e in &mut rows {
        e.portfolio_id = None;
        e.project_id = None;
        e.goal_id = None;
        e.sequence_no = None;
    }
    let synthetic = StateStore::rebuild(&rows).unwrap();
    let run = synthetic.task_run("run").unwrap();
    assert_eq!(run.status, TaskRunStatus::Succeeded);
    for (i, e) in rows.iter_mut().enumerate() {
        e.sequence_no = Some(1 + 2 * i as u64);
    }
    let sparse = StateStore::rebuild(&rows).unwrap();
    assert_eq!(sparse.task_run("run"), Some(run));
}

// Stop at the mutated row so a later error cannot mask an accepted bad event.
#[track_caller]
fn reject_at(index: usize, change: impl FnOnce(&mut EventEnvelope)) {
    let mut rows = history();
    change(&mut rows[index]);
    assert!(StateStore::rebuild(&rows[..=index]).is_err());
}

#[test]
fn rejects_wrong_schema_time_identity_and_sequence() {
    reject_at(0, |e| e.schema_version = 2);
    reject_at(0, |e| e.occurred_at = "not-a-time".into());
    reject_at(2, |e| e.occurred_at = "2026-01-01T08:00:00+08:00".into());
    reject_at(0, |e| e.task_id = None);
    reject_at(0, |e| e.task_run_id = None);
    reject_at(0, |e| e.aggregate_id = "other".into());
    reject_at(0, |e| e.attempt_id = Some("a".into()));
    reject_at(1, |e| e.attempt_id = None);
    reject_at(1, |e| e.task_id = Some("other".into()));
    reject_at(1, |e| e.portfolio_id = Some("other".into()));
    reject_at(2, |e| e.project_id = Some("other".into()));
    reject_at(3, |e| e.goal_id = Some("other".into()));
    reject_at(2, |e| e.task_run_id = Some("other".into()));
    reject_at(2, |e| e.attempt_id = Some("other".into()));
    reject_at(5, |e| e.attempt_id = Some("a".into()));
    reject_at(6, |e| e.attempt_id = Some("a".into()));
    reject_at(2, |e| e.sequence_no = Some(2));
    reject_at(3, |e| e.sequence_no = Some(1));
}

#[test]
fn rejects_invalid_attempt_lineage_and_budget_resets() {
    reject_at(0, |e| e.payload = json!({}));
    reject_at(0, |e| e.payload["budget"]["unexpected"] = json!(1));
    reject_at(0, |e| e.payload["budget"]["attempts_used"] = json!(1));
    reject_at(1, |e| e.payload["parent_attempt_id"] = json!("a"));
    reject_at(4, |e| e.attempt_id = Some("a".into()));
    reject_at(4, |e| e.payload = json!({"reason": "retry"}));
    reject_at(4, |e| e.payload["parent_attempt_id"] = json!("unknown"));
    let mut rows = history();
    rows[0].payload["budget"]["max_attempts"] = json!(1);
    StateStore::rebuild(&rows[..4]).unwrap();
    assert!(StateStore::rebuild(&rows[..5]).is_err());
    rows[4] = event(5, "task_run_started", None, rows[0].payload.clone());
    assert!(StateStore::rebuild(&rows[..5]).is_err());
}

#[test]
fn rejects_out_of_order_or_inconsistent_transitions() {
    reject_at(0, |e| {
        *e = event(1, "attempt_started", Some("a"), json!({"reason":"initial"}))
    });
    reject_at(2, |e| {
        *e = event(3, "task_run_failed", Some("a"), json!({}))
    });
    reject_at(3, |e| e.payload["status"] = json!("running"));
    reject_at(3, |e| e.payload["verification_status"] = json!(" "));
    reject_at(4, |e| {
        *e = event(5, "task_run_heartbeat", Some("a"), json!({}))
    });
    reject_at(6, |e| e.event_type = "task_run_failed".into());
    let mut rows = history();
    rows[0].payload["budget"]["max_attempts"] = json!(3);
    rows.push(event(
        8,
        "attempt_started",
        Some("c"),
        json!({
            "reason": "retry", "parent_attempt_id": "b"
        }),
    ));
    StateStore::rebuild(&rows[..7]).unwrap();
    assert!(StateStore::rebuild(&rows).is_err());

    // A finished parent and spare budget do not permit overlapping attempts.
    rows[5] = event(
        6,
        "attempt_started",
        Some("c"),
        json!({
            "reason": "retry", "parent_attempt_id": "a"
        }),
    );
    assert!(StateStore::rebuild(&rows[..6]).is_err());
}

#[test]
fn legacy_board_events_and_snapshots_do_not_invent_runs() {
    let mut board =
        EventEnvelope::new("task", "old", "attempt_finished", "task", "corr", json!({})).unwrap();
    board.task_id = Some("task".into());
    assert_eq!(
        StateStore::rebuild(&[board]).unwrap(),
        StateStore::default()
    );
    let mut rows = history();
    rows[3].aggregate_type = "task".into();
    let active = StateStore::rebuild(&rows[..4]).unwrap();
    let attempt = active.task_run("run").unwrap().attempt("a").unwrap();
    assert_eq!(attempt.status, AttemptStatus::Running);

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.json");
    let started = EventEnvelope::new(
        "loop_run",
        "start",
        "loop_started",
        "loop",
        "corr",
        json!({"goal_id": "goal", "task_run_id": "run"}),
    )
    .unwrap();
    let previous = StateStore::rebuild(&[started]).unwrap();
    let mut legacy = serde_json::to_value(&previous).unwrap();
    legacy.as_object_mut().unwrap().remove("task_runs");
    std::fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
    let state = StateStore::load(&path).unwrap();
    assert_eq!(state.loop_run("loop").unwrap().task_run_id, "run");
    assert!(state.task_run("run").is_none());
}
