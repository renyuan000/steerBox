use serde_json::{json, Value};
use steerbox::domain::{AttemptReason, AttemptStatus, EventEnvelope, LoopBudget, TaskRunStatus};
use steerbox::event_log::EventLog;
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
