use steerbox::board_projection::BoardProjection;
use steerbox::domain::{BoardColumn, EventEnvelope, TaskState};

fn event(id: &str, event_type: &str, payload: serde_json::Value) -> EventEnvelope {
    let mut event = EventEnvelope::new("task", id, event_type, "task-1", "corr-board", payload)
        .expect("fixture event is safe");
    event.project_id = Some("project-1".into());
    event.goal_id = Some("goal-1".into());
    event.task_id = Some("task-1".into());
    event
}

#[test]
fn board_projection_rebuilds_task_state_and_board_column() {
    let events = vec![
        event(
            "created",
            "task_created",
            serde_json::json!({"title": "docs"}),
        ),
        event(
            "running",
            "task_state_changed",
            serde_json::json!({"state": "ready"}),
        ),
        event(
            "queued",
            "task_state_changed",
            serde_json::json!({"state": "queued"}),
        ),
        event(
            "started",
            "task_state_changed",
            serde_json::json!({"state": "running"}),
        ),
        event(
            "verifying",
            "task_state_changed",
            serde_json::json!({"state": "verifying"}),
        ),
        event(
            "evidence",
            "task_evidence_added",
            serde_json::json!({"evidence_ref": "trace:1"}),
        ),
        event(
            "verified",
            "task_verification_passed",
            serde_json::json!({}),
        ),
        event("attempt", "attempt_finished", serde_json::json!({})),
        event(
            "succeeded",
            "task_state_changed",
            serde_json::json!({"state": "succeeded"}),
        ),
    ];
    let projection = BoardProjection::rebuild(&events).expect("projection rebuilds");
    let task = projection.task("task-1").expect("task exists");
    assert_eq!(task.domain_state, TaskState::Succeeded);
    assert_eq!(task.board_column(), BoardColumn::Done);
    assert_eq!(task.evidence_refs, vec!["trace:1"]);
}

#[test]
fn board_projection_requires_fresh_success_evidence_after_failed_task_is_requeued() {
    use serde_json::json;
    use steerbox::board_projection::BoardProjectionError;

    let state = |id: &str, next: &str| event(id, "task_state_changed", json!({"state": next}));
    let mut history = vec![
        event("created", "task_created", json!({"title": "docs"})),
        state("ready", "ready"),
        state("queued", "queued"),
        state("running", "running"),
        state("verifying", "verifying"),
        event("passed", "task_verification_passed", json!({})),
        event(
            "evidence",
            "task_evidence_added",
            json!({"evidence_ref": "trace:1"}),
        ),
        event("finished", "attempt_finished", json!({})),
        event("blocked", "task_policy_blocked", json!({"blocked": true})),
        state("failed", "failed"),
        state("requeued", "queued"),
    ];
    let projection = BoardProjection::rebuild(&history).unwrap();
    let task = projection.task("task-1").unwrap();
    assert_eq!(task.domain_state, TaskState::Queued);
    assert_eq!(task.evidence_refs, vec!["trace:1"]);
    assert!(task.policy_blocked);
    assert!(!task.verification_passed);
    assert!(!task.attempt_finished);

    history.extend([
        state("retry-running", "running"),
        state("retry-verifying", "verifying"),
        event("cleared", "task_policy_blocked", json!({"blocked": false})),
        event("retry-passed", "task_verification_passed", json!({})),
        event(
            "retry-evidence",
            "task_evidence_added",
            json!({"evidence_ref": "trace:2"}),
        ),
        event("retry-finished", "attempt_finished", json!({})),
        state("succeeded", "succeeded"),
    ]);
    // Omit one requirement at a time so a policy block cannot mask stale evidence.
    for omitted in [
        "cleared",
        "retry-passed",
        "retry-evidence",
        "retry-finished",
    ] {
        let mut incomplete = history.clone();
        incomplete.retain(|row| row.event_id != omitted);
        assert!(
            matches!(
                BoardProjection::rebuild(&incomplete),
                Err(BoardProjectionError::InvalidTransition { event_id, .. }) if event_id == "succeeded"
            ),
            "unexpected replay result without {omitted}"
        );
    }

    let projection = BoardProjection::rebuild(&history).unwrap();
    let task = projection.task("task-1").unwrap();
    assert_eq!(task.domain_state, TaskState::Succeeded);
    assert_eq!(task.board_column(), BoardColumn::Done);
    assert_eq!(task.evidence_refs, vec!["trace:1", "trace:2"]);
    assert!(!task.policy_blocked);
}

fn retry_history(retry_run: &str) -> Vec<EventEnvelope> {
    use serde_json::json;

    let state = |id: &str, next: &str| event(id, "task_state_changed", json!({"state": next}));
    let mut history = vec![
        event("created", "task_created", json!({"title": "docs"})),
        state("ready", "ready"),
        state("queued", "queued"),
    ];
    for (run, attempt, outcome) in [
        ("run-1", "attempt-1", "failed"),
        (retry_run, "attempt-2", "succeeded"),
    ] {
        let id = |name: &str| format!("{attempt}:{name}");
        for mut row in [
            state(&id("running"), "running"),
            state(&id("verifying"), "verifying"),
            event(&id("passed"), "task_verification_passed", json!({})),
            event(
                &id("evidence"),
                "task_evidence_added",
                json!({"evidence_ref": id("trace")}),
            ),
            event(&id("finished"), "attempt_finished", json!({})),
            state(&id(outcome), outcome),
        ] {
            row.task_run_id = Some(run.into());
            row.attempt_id = Some(attempt.into());
            history.push(row);
        }
        if outcome == "failed" {
            history.push(state("requeued", "queued"));
        }
    }
    history
}

#[test]
fn board_projection_binds_each_running_event_to_its_run_and_attempt() {
    let history = retry_history("run-2");
    for (run, attempt) in [("run-1", "attempt-1"), ("run-2", "attempt-2")] {
        let start = history
            .iter()
            .position(|row| row.event_id == format!("{attempt}:running"))
            .unwrap();
        let projection = BoardProjection::rebuild(&history[..=start]).unwrap();
        let task = projection.task("task-1").unwrap();
        assert_eq!(task.domain_state, TaskState::Running);
        assert_eq!(task.task_run_id.as_deref(), Some(run));
        assert_eq!(task.current_attempt_id.as_deref(), Some(attempt));
    }
    let projection = BoardProjection::rebuild(&history).unwrap();
    let task = projection.task("task-1").unwrap();
    assert_eq!(task.domain_state, TaskState::Succeeded);
    let run: &Option<String> = &task.task_run_id;
    let attempt: &Option<String> = &task.current_attempt_id;
    assert_eq!(run.as_deref(), Some("run-2"));
    assert_eq!(attempt.as_deref(), Some("attempt-2"));
}

#[test]
fn board_projection_rejects_incomplete_or_mismatched_identity_at_the_event() {
    let history = retry_history("run-2");
    for (index, row) in history.iter().enumerate() {
        let (Some(run), Some(attempt)) = (row.task_run_id.as_deref(), row.attempt_id.as_deref())
        else {
            continue;
        };
        let running = row.payload["state"] == "running";
        let mut cases = vec![(None, Some(attempt)), (Some(run), None), (None, None)];
        if !running {
            cases.extend([
                (Some("other-run"), Some(attempt)),
                (Some(run), Some("other-attempt")),
            ]);
        }
        for (run, attempt) in cases {
            // An unbound running event looks like legacy history until the bound verifying event.
            let end = if running && run.is_none() && attempt.is_none() {
                index + 1
            } else {
                index
            };
            let mut prefix = history[..=end].to_vec();
            let changed = &mut prefix[index];
            changed.task_run_id = run.map(String::from);
            changed.attempt_id = attempt.map(String::from);
            assert!(
                BoardProjection::rebuild(&prefix).is_err(),
                "{} accepted run={run:?} attempt={attempt:?}",
                row.event_id
            );
        }
    }
}

#[test]
fn board_projection_rejects_late_attempt_events_during_retry_verification() {
    let history = retry_history("run-1");
    let verifying = history
        .iter()
        .position(|row| row.event_id == "attempt-2:verifying")
        .unwrap();
    let prefix = &history[..=verifying];
    BoardProjection::rebuild(prefix).expect("a new attempt may share the task run");
    for kind in [
        "task_verification_passed",
        "task_evidence_added",
        "attempt_finished",
    ] {
        // Deliver the original event only once, after the retry has started verifying.
        let mut delayed = prefix.to_vec();
        let index = delayed
            .iter()
            .position(|row| row.event_type == kind)
            .unwrap();
        let stale = delayed.remove(index);
        BoardProjection::rebuild(&delayed).expect("valid history before the late event");
        delayed.push(stale);
        assert!(BoardProjection::rebuild(&delayed).is_err(), "{kind}");
    }
}

#[test]
fn board_resume_requires_a_new_attempt_in_the_same_task_run() {
    let mut history = retry_history("run-1");
    history.retain(|row| row.event_id != "requeued");
    let wait = history
        .iter_mut()
        .find(|row| row.event_id == "attempt-1:failed")
        .unwrap();
    wait.event_id = "waiting".into();
    wait.payload = serde_json::json!({"state":"waiting_human"});
    let resume = history
        .iter()
        .position(|row| row.event_id == "attempt-2:running")
        .unwrap();
    for (run, attempt) in [("run-1", "attempt-1"), ("run-2", "attempt-2")] {
        let mut invalid = history[..=resume].to_vec();
        invalid[resume].task_run_id = Some(run.into());
        invalid[resume].attempt_id = Some(attempt.into());
        assert!(
            BoardProjection::rebuild(&invalid).is_err(),
            "{run}/{attempt}"
        );
    }

    let resumed = BoardProjection::rebuild(&history[..=resume]).unwrap();
    let task = resumed.task("task-1").unwrap();
    assert_eq!(task.current_attempt_id.as_deref(), Some("attempt-2"));
    assert!(!task.verification_passed);
    assert!(!task.attempt_finished);
    assert_eq!(task.evidence_refs, ["attempt-1:trace"]);
    assert_eq!(
        BoardProjection::rebuild(&history)
            .unwrap()
            .task("task-1")
            .unwrap()
            .domain_state,
        TaskState::Succeeded
    );
    for kind in [
        "task_verification_passed",
        "task_evidence_added",
        "attempt_finished",
    ] {
        let mut late = history[..=resume + 1].to_vec();
        let index = late.iter().position(|row| row.event_type == kind).unwrap();
        let old = late.remove(index);
        BoardProjection::rebuild(&late).unwrap();
        late.push(old);
        assert!(BoardProjection::rebuild(&late).is_err(), "{kind}");
    }
}

#[test]
fn board_rejects_reused_or_removed_binding_and_stale_policy_clearance() {
    let history = retry_history("run-1");
    let start = history
        .iter()
        .position(|row| row.event_id == "attempt-2:running")
        .unwrap();
    for (run, attempt) in [
        (None, None),
        (Some("run-1"), Some("attempt-1")),
        (Some("run-1"), Some(" ")),
    ] {
        let mut retry = history[..=start].to_vec();
        retry[start].task_run_id = run.map(String::from);
        retry[start].attempt_id = attempt.map(String::from);
        assert!(BoardProjection::rebuild(&retry).is_err());
    }
    let mut retry = history[..=start].to_vec();
    let mut policy = event(
        "policy",
        "task_policy_blocked",
        serde_json::json!({"blocked":true}),
    );
    policy.task_run_id = Some("run-1".into());
    policy.attempt_id = Some("attempt-2".into());
    retry.push(policy.clone());
    assert!(
        BoardProjection::rebuild(&retry)
            .unwrap()
            .task("task-1")
            .unwrap()
            .policy_blocked
    );
    policy.event_id = "stale".into();
    policy.attempt_id = Some("attempt-1".into());
    policy.payload = serde_json::json!({"blocked":false});
    retry.push(policy);
    assert!(BoardProjection::rebuild(&retry).is_err());
}

#[test]
fn board_projection_rejects_task_event_before_creation() {
    let error = BoardProjection::rebuild(&[event(
        "state",
        "task_state_changed",
        serde_json::json!({"state": "ready"}),
    )])
    .expect_err("missing task creation must fail");
    assert!(error.to_string().contains("precedes task_created"));
}

#[test]
fn board_projection_rejects_cross_project_task_update() {
    let created = event(
        "created",
        "task_created",
        serde_json::json!({"title":"docs"}),
    );
    let mut changed = event(
        "changed",
        "task_state_changed",
        serde_json::json!({"state":"ready"}),
    );
    changed.project_id = Some("other-project".into());
    assert!(BoardProjection::rebuild(&[created, changed]).is_err());
}

#[test]
fn board_projection_requires_task_identity_on_attempt_event() {
    let created = event(
        "created",
        "task_created",
        serde_json::json!({"title":"docs"}),
    );
    let mut finished = event("finished", "attempt_finished", serde_json::json!({}));
    finished.aggregate_type = "attempt".into();
    finished.task_id = None;
    assert!(BoardProjection::rebuild(&[created, finished]).is_err());
}
