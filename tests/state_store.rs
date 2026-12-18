use std::fs;
use std::path::PathBuf;
use steerbox::domain::{EventEnvelope, GoalContract, LoopStatus, LoopStepStatus};
use steerbox::state_store::StateStore;

fn temp_path(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "steerbox-state-store-{name}-{}",
        std::process::id()
    ));
    let _ = fs::remove_file(&path);
    path
}

fn event(
    event_id: &str,
    event_type: &str,
    aggregate_type: &str,
    aggregate_id: &str,
    payload: serde_json::Value,
) -> EventEnvelope {
    EventEnvelope::new(
        aggregate_type,
        event_id,
        event_type,
        aggregate_id,
        "correlation-state-store",
        payload,
    )
    .expect("fixture event is safe")
}

fn goal_created(goal: &GoalContract, event_id: &str) -> EventEnvelope {
    let mut created = EventEnvelope::new(
        "goal",
        event_id,
        "goal_created",
        &goal.goal_id,
        "loop-goal",
        serde_json::json!({"goal":goal}),
    )
    .unwrap();
    created.project_id = Some(goal.project_id.clone());
    created.goal_id = Some(goal.goal_id.clone());
    created.loop_run_id = Some("loop-goal".into());
    created
}

#[test]
fn rebuilds_persists_and_reopens_goal_contract_from_creation_event() {
    let goal = GoalContract::new(
        "goal-persisted",
        "project-persisted",
        "update README and verify links",
        vec!["README.md".into()],
        vec!["src".into()],
        vec!["markdown_link_check".into()],
    );
    let state =
        StateStore::rebuild(&[goal_created(&goal, "goal-created")]).expect("goal event rebuilds");
    assert_eq!(state.goal("goal-persisted"), Some(&goal));

    let path = temp_path("goal-reopen");
    state.persist(&path).expect("goal state persists");
    let reopened = StateStore::load(&path).expect("goal state reopens");
    assert_eq!(reopened.goal("goal-persisted"), Some(&goal));
    fs::remove_file(path).expect("temporary goal state removes");
}

#[test]
fn goal_creation_rejects_conflicting_content_and_missing_criteria() {
    let goal = GoalContract::new(
        "goal-conflict",
        "project-conflict",
        "first objective",
        vec!["README.md".into()],
        vec!["src".into()],
        vec!["link check".into()],
    );
    let mut conflicting = goal.clone();
    conflicting.objective = "different objective".into();
    let error = StateStore::rebuild(&[
        goal_created(&goal, "goal-created-first"),
        goal_created(&conflicting, "goal-created-second"),
    ])
    .expect_err("conflicting goal content must not overwrite the projection");
    assert!(error.to_string().contains("conflicting content"));

    for key in [
        "scope",
        "out_of_scope",
        "success_criteria",
        "verification_plan",
    ] {
        let mut missing = goal_created(&goal, "missing");
        missing.payload["goal"].as_object_mut().unwrap().remove(key);
        assert!(StateStore::rebuild(&[missing]).is_err(), "{key}");
        let mut blank = goal_created(&goal, "blank");
        blank.payload["goal"][key] = serde_json::json!([" "]);
        assert!(StateStore::rebuild(&[blank]).is_err(), "{key}");
    }

    let mut incomplete = goal;
    incomplete.success_criteria.clear();
    assert!(StateStore::rebuild(&[goal_created(&incomplete, "goal-created-incomplete")]).is_err());
}

#[test]
fn old_state_json_without_goal_projection_remains_readable() {
    let path = temp_path("legacy-goals");
    let previous = StateStore::rebuild(&[
        event(
            "legacy-loop-start",
            "loop_started",
            "loop_run",
            "legacy-loop",
            serde_json::json!({"goal_id":"legacy-goal","task_run_id":"legacy-task"}),
        ),
        event(
            "legacy-step-start",
            "step_started",
            "loop_step",
            "legacy-step",
            serde_json::json!({"loop_run_id":"legacy-loop","step_no":1,"phase":"observe"}),
        ),
    ])
    .unwrap();
    let mut legacy = serde_json::to_value(&previous).unwrap();
    legacy.as_object_mut().unwrap().remove("goals");
    fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
    let state = StateStore::load(&path).expect("legacy state without goals loads");
    assert!(state.goal("missing").is_none());
    assert_eq!(
        state.loop_run("legacy-loop"),
        previous.loop_run("legacy-loop")
    );
    assert_eq!(
        state.step("legacy-loop", "legacy-step"),
        previous.step("legacy-loop", "legacy-step")
    );
    fs::remove_file(path).unwrap();
}

#[test]
fn rebuilds_current_loop_and_step_state_from_events() {
    let events = vec![
        event(
            "loop-started",
            "loop_started",
            "loop_run",
            "loop-1",
            serde_json::json!({"status": "running", "goal_id": "goal-1", "task_run_id": "run-1"}),
        ),
        event(
            "step-started",
            "step_started",
            "loop_step",
            "step-1",
            serde_json::json!({"loop_run_id": "loop-1", "step_no": 1, "phase": "observe"}),
        ),
        event(
            "step-completed",
            "step_completed",
            "loop_step",
            "step-1",
            serde_json::json!({"loop_run_id": "loop-1", "summary": "repository inspected"}),
        ),
        event(
            "loop-completed",
            "loop_completed",
            "loop_run",
            "loop-1",
            serde_json::json!({"status": "completed"}),
        ),
    ];

    let state = StateStore::rebuild(&events).expect("state rebuilds");
    let loop_state = state.loop_run("loop-1").expect("loop projection exists");
    assert_eq!(loop_state.goal_id, "goal-1");
    assert_eq!(loop_state.task_run_id, "run-1");
    assert_eq!(loop_state.status, LoopStatus::Completed);
    assert_eq!(loop_state.current_step_id.as_deref(), Some("step-1"));
    assert_eq!(loop_state.last_sequence_no, None);

    let step_state = state
        .step("loop-1", "step-1")
        .expect("step projection exists");
    assert_eq!(step_state.loop_run_id, "loop-1");
    assert_eq!(step_state.status, LoopStepStatus::Completed);
    assert_eq!(step_state.summary.as_deref(), Some("repository inspected"));
}

#[test]
fn rebuild_rejects_conflicting_loop_identity() {
    let events = vec![
        event(
            "loop-started",
            "loop_started",
            "loop_run",
            "loop-1",
            serde_json::json!({"status": "running", "goal_id": "goal-1", "task_run_id": "run-1"}),
        ),
        event(
            "loop-completed",
            "loop_completed",
            "loop_run",
            "loop-1",
            serde_json::json!({"status": "completed", "goal_id": "goal-2"}),
        ),
    ];

    let error = StateStore::rebuild(&events).expect_err("conflicting identity is rejected");
    assert!(error.to_string().contains("goal_id"));
}

#[test]
fn rebuilds_pause_resume_and_cancel_lifecycle() {
    let events = vec![
        event(
            "loop-started",
            "loop_started",
            "loop_run",
            "loop-1",
            serde_json::json!({"goal_id": "goal-1", "task_run_id": "run-1"}),
        ),
        event(
            "loop-paused",
            "loop_paused",
            "loop_run",
            "loop-1",
            serde_json::json!({}),
        ),
        event(
            "loop-resumed",
            "loop_resumed",
            "loop_run",
            "loop-1",
            serde_json::json!({}),
        ),
        event(
            "loop-cancelled",
            "loop_cancelled",
            "loop_run",
            "loop-1",
            serde_json::json!({}),
        ),
    ];

    let state = StateStore::rebuild(&events).expect("lifecycle rebuilds");
    assert_eq!(
        state.loop_run("loop-1").expect("loop exists").status,
        LoopStatus::Cancelled
    );
}

#[test]
fn state_store_persists_and_reopens_current_projection() {
    let events = vec![event(
        "loop-started",
        "loop_started",
        "loop_run",
        "loop-1",
        serde_json::json!({"goal_id": "goal-1", "task_run_id": "run-1"}),
    )];
    let state = StateStore::rebuild(&events).expect("state rebuilds");
    let path = temp_path("reopen");
    state.persist(&path).expect("state persists");
    let reopened = StateStore::load(&path).expect("state reopens");
    assert_eq!(reopened, state);
    fs::remove_file(path).expect("temporary state removes");
}

#[test]
fn state_store_persists_and_reopens_paused_loop_status() {
    let events = vec![
        event(
            "loop-started-paused",
            "loop_started",
            "loop_run",
            "loop-paused-reopen",
            serde_json::json!({
                "goal_id": "goal-paused-reopen",
                "task_run_id": "run-paused-reopen"
            }),
        ),
        event(
            "loop-paused-reopen-event",
            "loop_paused",
            "loop_run",
            "loop-paused-reopen",
            serde_json::json!({}),
        ),
    ];
    let state = StateStore::rebuild(&events).expect("paused state rebuilds");
    let path = temp_path("paused-reopen");
    state.persist(&path).expect("paused state persists");

    let reopened = StateStore::load(&path).expect("paused state reopens");
    let loop_state = reopened
        .loop_run("loop-paused-reopen")
        .expect("paused loop projection exists");
    assert_eq!(loop_state.status, LoopStatus::Paused);
    assert_eq!(loop_state.goal_id, "goal-paused-reopen");
    assert_eq!(loop_state.task_run_id, "run-paused-reopen");
    fs::remove_file(path).expect("temporary paused state removes");
}

#[test]
fn concurrent_state_persists_do_not_share_a_temporary_file() {
    let path = temp_path("concurrent");
    let state = StateStore::default();
    let writers = (0..8)
        .map(|_| {
            let state = state.clone();
            let path = path.clone();
            std::thread::spawn(move || state.persist(path))
        })
        .collect::<Vec<_>>();

    for writer in writers {
        writer
            .join()
            .expect("writer thread completes")
            .expect("state persists");
    }
    assert_eq!(StateStore::load(&path).expect("final state loads"), state);
    fs::remove_file(path).expect("temporary state removes");
}
