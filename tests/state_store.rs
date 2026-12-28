use std::fs;
use std::path::PathBuf;
use steerbox::domain::{EventEnvelope, GoalContract, LoopBudget, LoopStatus, LoopStepStatus};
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

fn task_run_event(
    seq: u64,
    kind: &str,
    attempt: Option<&str>,
    payload: serde_json::Value,
) -> EventEnvelope {
    let mut event = EventEnvelope::new(
        "task_run",
        format!("task-event-{seq}"),
        kind,
        "task-run",
        "loop",
        payload,
    )
    .unwrap();
    event.sequence_no = Some(seq);
    event.project_id = Some("project".into());
    event.goal_id = Some("goal".into());
    event.task_id = Some("task".into());
    event.task_run_id = Some("task-run".into());
    event.attempt_id = attempt.map(str::to_owned);
    event.loop_run_id = Some("loop".into());
    event.occurred_at = format!("2026-01-01T00:00:{seq:02}Z");
    event.recorded_at = "2026-01-01T00:01:00Z".into();
    event
}

fn plan_revision_event(
    seq: u64,
    attempt: Option<&str>,
    payload: serde_json::Value,
) -> EventEnvelope {
    let mut event = EventEnvelope::new(
        "loop_run",
        format!("plan-event-{seq}"),
        "goal_revised_and_plan_replaced",
        "loop",
        "loop",
        payload,
    )
    .unwrap();
    event.sequence_no = Some(seq);
    event.project_id = Some("project".into());
    event.goal_id = Some("goal".into());
    event.task_run_id = Some("task-run".into());
    event.attempt_id = attempt.map(str::to_owned);
    event.loop_run_id = Some("loop".into());
    event.occurred_at = format!("2026-01-01T00:00:{seq:02}Z");
    event.recorded_at = "2026-01-01T00:01:00Z".into();
    event
}

fn retarget_task_events(
    events: &[EventEnvelope],
    run: &str,
    loop_id: &str,
    attempt: &str,
    start_sequence: u64,
    id_prefix: &str,
) -> Vec<EventEnvelope> {
    let remap: Vec<_> = events
        .iter()
        .enumerate()
        .map(|(index, event)| (event.event_id.clone(), format!("{id_prefix}-{index}")))
        .collect();
    events
        .iter()
        .enumerate()
        .map(|(index, event)| {
            let mut copy = event.clone();
            copy.event_id = remap[index].1.clone();
            copy.causation_id = event.causation_id.as_ref().and_then(|old| {
                remap
                    .iter()
                    .find(|(old_id, _)| old_id == old)
                    .map(|(_, new_id)| new_id.clone())
            });
            copy.sequence_no = Some(start_sequence + index as u64);
            copy.aggregate_id = if event.aggregate_type == "task_run" {
                run.into()
            } else {
                loop_id.into()
            };
            copy.correlation_id = loop_id.into();
            copy.task_run_id = Some(run.into());
            copy.loop_run_id = Some(loop_id.into());
            copy.attempt_id = event.attempt_id.as_ref().map(|_| attempt.into());
            copy
        })
        .collect()
}

fn task_run_prefix(max_goal_revisions: u32) -> Vec<EventEnvelope> {
    let budget = LoopBudget::new(10, 5, 4, 2, max_goal_revisions, 2, 2, 2);
    vec![
        task_run_event(
            1,
            "task_run_started",
            None,
            serde_json::json!({"budget": budget}),
        ),
        task_run_event(
            2,
            "attempt_started",
            Some("loop:attempt:1"),
            serde_json::json!({"reason": "initial"}),
        ),
    ]
}

fn goal_revision_payload() -> serde_json::Value {
    serde_json::json!({
        "schema_version": 1,
        "goal_revision": 2,
        "parent_goal_revision": 1,
        "goal_object_version": 2,
        "plan_id": "plan",
        "plan_revision": 2,
        "parent_plan_revision": 1,
        "plan_object_version": 2,
    })
}

fn advanced_goal_revision_payload() -> serde_json::Value {
    serde_json::json!({
        "schema_version": 1,
        "goal_revision": 3,
        "parent_goal_revision": 2,
        "goal_object_version": 3,
        "plan_id": "plan",
        "plan_revision": 3,
        "parent_plan_revision": 2,
        "plan_object_version": 3,
    })
}

fn internal_plan_payload(formal: &serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "goal_revision": formal["goal_revision"].clone(),
        "parent_goal_revision": formal["parent_goal_revision"].clone(),
        "goal_object_version": formal["goal_object_version"].clone(),
        "plan_id": formal["plan_id"].clone(),
        "plan_revision": formal["plan_revision"].clone(),
        "parent_plan_revision": formal["parent_plan_revision"].clone(),
        "object_version": formal["plan_object_version"].clone(),
        "stage": "planning",
        "goal_revisions_used": formal["goal_revision"].clone(),
    })
}

fn goal_revision_event(
    seq: u64,
    attempt: Option<&str>,
    payload: serde_json::Value,
    causation_id: Option<&str>,
) -> EventEnvelope {
    let mut event = task_run_event(seq, "goal_revision_created", attempt, payload);
    event.causation_id = causation_id.map(str::to_owned);
    event.redaction_class = "metadata_only".into();
    event
}

fn revision_pair(
    internal_seq: u64,
    formal_seq: u64,
    attempt: Option<&str>,
    payload: serde_json::Value,
) -> (EventEnvelope, EventEnvelope) {
    let internal = plan_revision_event(internal_seq, attempt, internal_plan_payload(&payload));
    let formal = goal_revision_event(formal_seq, attempt, payload, Some(&internal.event_id));
    (internal, formal)
}

#[test]
fn goal_revision_created_replays_budget_heartbeat_and_object_version_once() {
    let mut events = task_run_prefix(2);
    let (internal, created) = revision_pair(3, 4, Some("loop:attempt:1"), goal_revision_payload());
    let occurred_at = created.occurred_at.clone();
    events.push(internal);
    events.push(created);
    let state = StateStore::rebuild(&events).unwrap();
    let run = state.task_run("task-run").unwrap();
    assert_eq!(run.budget.goal_revisions_used, 1);
    assert_eq!(run.heartbeat_at.as_deref(), Some(occurred_at.as_str()));
    assert_eq!(run.object_version, 3);

    let (internal, second) = revision_pair(
        5,
        6,
        Some("loop:attempt:1"),
        advanced_goal_revision_payload(),
    );
    let second_at = second.occurred_at.clone();
    events.push(internal);
    events.push(second);
    let state = StateStore::rebuild(&events).unwrap();
    let run = state.task_run("task-run").unwrap();
    assert_eq!(run.budget.goal_revisions_used, 2);
    assert_eq!(run.heartbeat_at.as_deref(), Some(second_at.as_str()));
    assert_eq!(run.object_version, 4);
}

#[test]
fn goal_revision_created_requires_strictly_increasing_object_versions() {
    let prefix = task_run_prefix(4);
    let first = goal_revision_payload();
    let (internal, formal) = revision_pair(3, 4, Some("loop:attempt:1"), first.clone());
    let mut events = prefix.clone();
    events.push(internal);
    events.push(formal);
    assert!(StateStore::rebuild(&events).is_ok());

    for field in ["goal_object_version", "plan_object_version"] {
        let mut payload = first.clone();
        payload[field] = serde_json::json!(1);
        let (internal, formal) = revision_pair(3, 4, Some("loop:attempt:1"), payload);
        let mut events = prefix.clone();
        events.push(internal);
        events.push(formal);
        assert!(
            StateStore::rebuild(&events).is_err(),
            "first revision {field}=1"
        );
    }

    for field in ["goal_object_version", "plan_object_version"] {
        let (internal, formal) = revision_pair(3, 4, Some("loop:attempt:1"), first.clone());
        let mut events = prefix.clone();
        events.push(internal);
        events.push(formal);
        let mut second = advanced_goal_revision_payload();
        second[field] = first[field].clone();
        let (internal, formal) = revision_pair(5, 6, Some("loop:attempt:1"), second);
        events.push(internal);
        events.push(formal);
        assert!(
            StateStore::rebuild(&events).is_err(),
            "second revision {field} did not increase"
        );
    }

    let (internal, formal) = revision_pair(3, 4, Some("loop:attempt:1"), first);
    let mut events = prefix;
    events.push(internal);
    events.push(formal);
    let mut second = advanced_goal_revision_payload();
    second["goal_object_version"] = serde_json::json!(5);
    second["plan_object_version"] = serde_json::json!(7);
    let (internal, formal) = revision_pair(5, 6, Some("loop:attempt:1"), second);
    events.push(internal);
    events.push(formal);
    let state = StateStore::rebuild(&events).unwrap();
    let run = state.task_run("task-run").unwrap();
    assert_eq!(run.budget.goal_revisions_used, 2);
}

#[test]
fn goal_revision_object_versions_are_scoped_per_task_run() {
    let mut high = goal_revision_payload();
    high["goal_object_version"] = serde_json::json!(10);
    high["plan_object_version"] = serde_json::json!(10);
    let mut events = task_run_prefix(4);
    let (internal, formal) = revision_pair(3, 4, Some("loop:attempt:1"), high);
    events.push(internal);
    events.push(formal);

    let mut second_events = task_run_prefix(2);
    let (internal, formal) = revision_pair(3, 4, Some("loop:attempt:1"), goal_revision_payload());
    second_events.push(internal);
    second_events.push(formal);
    events.extend(retarget_task_events(
        &second_events,
        "task-run-2",
        "loop-2",
        "loop-2:attempt:1",
        5,
        "task-run-2",
    ));
    let state = StateStore::rebuild(&events).unwrap();
    for run in ["task-run", "task-run-2"] {
        assert_eq!(state.task_run(run).unwrap().budget.goal_revisions_used, 1);
    }
}

#[test]
fn internal_plan_revision_event_is_not_replayed_as_a_task_run_fact() {
    let mut events = task_run_prefix(2);
    events.push(plan_revision_event(
        3,
        Some("loop:attempt:1"),
        internal_plan_payload(&goal_revision_payload()),
    ));
    let state = StateStore::rebuild(&events).unwrap();
    let run = state.task_run("task-run").unwrap();
    assert_eq!(run.budget.goal_revisions_used, 0);
    assert_eq!(run.heartbeat_at, None);
    assert_eq!(run.object_version, 2);
}

#[test]
fn goal_revision_created_rejects_bad_revisions_chain_and_payloads() {
    let prefix = task_run_prefix(3);
    let base = goal_revision_payload();
    let mut bad = Vec::new();

    let mut payload = base.clone();
    payload["parent_goal_revision"] = serde_json::json!(2);
    payload["goal_revision"] = serde_json::json!(3);
    bad.push(payload);

    let mut payload = base.clone();
    payload["goal_revision"] = serde_json::json!(3);
    bad.push(payload);

    let mut payload = base.clone();
    payload["plan_revision"] = serde_json::json!(3);
    bad.push(payload);

    let mut payload = base.clone();
    payload["plan_revision"] = serde_json::json!(3);
    payload["parent_plan_revision"] = serde_json::json!(2);
    bad.push(payload);

    let mut payload = base.clone();
    payload["plan_revision"] = serde_json::json!(1);
    payload["parent_plan_revision"] = serde_json::json!(0);
    bad.push(payload);

    let mut payload = base.clone();
    payload["goal_object_version"] = serde_json::json!(0);
    bad.push(payload);

    let mut payload = base.clone();
    payload["plan_object_version"] = serde_json::json!(0);
    bad.push(payload);

    let mut payload = base.clone();
    payload["plan_id"] = serde_json::json!(" ");
    bad.push(payload);

    let mut payload = base.clone();
    payload["schema_version"] = serde_json::json!(2);
    bad.push(payload);

    let mut payload = base.clone();
    payload["extra"] = serde_json::json!(true);
    bad.push(payload);

    let mut payload = base.clone();
    payload["goal_revision"] = serde_json::json!("2");
    bad.push(payload);

    bad.push(serde_json::json!([]));

    for (index, payload) in bad.into_iter().enumerate() {
        let (internal, formal) = revision_pair(3, 4, Some("loop:attempt:1"), payload);
        let mut events = prefix.clone();
        events.push(internal);
        events.push(formal);
        assert!(StateStore::rebuild(&events).is_err(), "bad payload {index}");
    }

    for field in [
        "schema_version",
        "goal_revision",
        "parent_goal_revision",
        "goal_object_version",
        "plan_id",
        "plan_revision",
        "parent_plan_revision",
        "plan_object_version",
    ] {
        let mut payload = base.clone();
        payload.as_object_mut().unwrap().remove(field);
        let (internal, formal) = revision_pair(3, 4, Some("loop:attempt:1"), payload);
        let mut events = prefix.clone();
        events.push(internal);
        events.push(formal);
        assert!(StateStore::rebuild(&events).is_err(), "missing {field}");
    }

    let mut events = prefix.clone();
    let (internal, first) = revision_pair(3, 4, Some("loop:attempt:1"), base.clone());
    events.push(internal);
    events.push(first);
    let mut reset_plan = advanced_goal_revision_payload();
    reset_plan["plan_revision"] = serde_json::json!(2);
    reset_plan["parent_plan_revision"] = serde_json::json!(1);
    let (internal, formal) = revision_pair(5, 6, Some("loop:attempt:1"), reset_plan);
    events.push(internal);
    events.push(formal);
    assert!(StateStore::rebuild(&events).is_err());

    let mut events = prefix.clone();
    let (internal, first) = revision_pair(3, 4, Some("loop:attempt:1"), base.clone());
    events.push(internal);
    events.push(first);
    let mut changed_plan = advanced_goal_revision_payload();
    changed_plan["plan_id"] = serde_json::json!("other-plan");
    let (internal, formal) = revision_pair(5, 6, Some("loop:attempt:1"), changed_plan);
    events.push(internal);
    events.push(formal);
    assert!(StateStore::rebuild(&events).is_err());

    let mut events = prefix.clone();
    let (internal, first) = revision_pair(3, 4, Some("loop:attempt:1"), base);
    events.push(internal);
    events.push(first);
    let mut second = advanced_goal_revision_payload();
    second["goal_revision"] = serde_json::json!(4);
    second["parent_goal_revision"] = serde_json::json!(3);
    second["plan_revision"] = serde_json::json!(4);
    second["parent_plan_revision"] = serde_json::json!(3);
    let (internal, formal) = revision_pair(5, 6, Some("loop:attempt:1"), second);
    events.push(internal);
    events.push(formal);
    assert!(StateStore::rebuild(&events).is_err());
}

#[test]
fn goal_revision_created_requires_matching_internal_plan_event() {
    let prefix = task_run_prefix(3);
    let base = goal_revision_payload();

    let (internal, mut formal) = revision_pair(3, 4, Some("loop:attempt:1"), base.clone());
    formal.causation_id = None;
    let mut events = prefix.clone();
    events.push(internal);
    events.push(formal);
    assert!(StateStore::rebuild(&events).is_err());

    let (internal, mut formal) = revision_pair(3, 4, Some("loop:attempt:1"), base.clone());
    formal.loop_run_id = None;
    let mut events = prefix.clone();
    events.push(internal);
    events.push(formal);
    assert!(StateStore::rebuild(&events).is_err());

    let (internal, mut formal) = revision_pair(3, 4, Some("loop:attempt:1"), base.clone());
    formal.redaction_class = "summary".into();
    let mut events = prefix.clone();
    events.push(internal);
    events.push(formal);
    assert!(StateStore::rebuild(&events).is_err());

    let (_, mut formal) = revision_pair(3, 4, Some("loop:attempt:1"), base.clone());
    formal.causation_id = Some("missing-plan-event".into());
    let mut events = prefix.clone();
    events.push(formal);
    assert!(StateStore::rebuild(&events).is_err());

    for case in [
        "aggregate_type",
        "aggregate_id",
        "event_type",
        "task_run_id",
        "loop_run_id",
        "attempt_id",
        "missing_attempt",
        "schema_version",
        "same_sequence",
        "later_sequence",
    ] {
        let (mut internal, formal) = revision_pair(3, 4, Some("loop:attempt:1"), base.clone());
        match case {
            "aggregate_type" => internal.aggregate_type = "task_run".into(),
            "aggregate_id" => internal.aggregate_id = "other-loop".into(),
            "event_type" => internal.event_type = "other_event".into(),
            "task_run_id" => internal.task_run_id = Some("other-run".into()),
            "loop_run_id" => internal.loop_run_id = Some("other-loop".into()),
            "attempt_id" => internal.attempt_id = Some("other-attempt".into()),
            "missing_attempt" => internal.attempt_id = None,
            "schema_version" => internal.schema_version = 2,
            "same_sequence" => internal.sequence_no = Some(4),
            "later_sequence" => internal.sequence_no = Some(5),
            _ => unreachable!(),
        }
        let mut events = prefix.clone();
        events.push(internal);
        events.push(formal);
        assert!(StateStore::rebuild(&events).is_err(), "internal {case}");
    }

    for field in [
        "goal_revision",
        "parent_goal_revision",
        "goal_object_version",
        "plan_id",
        "plan_revision",
        "parent_plan_revision",
        "object_version",
    ] {
        let (mut internal, formal) = revision_pair(3, 4, Some("loop:attempt:1"), base.clone());
        internal.payload[field] = if field == "plan_id" {
            serde_json::json!("other-plan")
        } else {
            serde_json::json!(99)
        };
        let mut events = prefix.clone();
        events.push(internal);
        events.push(formal);
        assert!(
            StateStore::rebuild(&events).is_err(),
            "internal field {field}"
        );
    }

    let (mut internal, formal) = revision_pair(3, 4, Some("loop:attempt:1"), base);
    internal.payload = serde_json::json!([]);
    let mut events = prefix;
    events.push(internal);
    events.push(formal);
    assert!(StateStore::rebuild(&events).is_err());
}

#[test]
fn goal_revision_created_rejects_repeated_id_sequence_and_closed_attempt() {
    let mut events = task_run_prefix(3);
    let (internal, first) = revision_pair(3, 4, Some("loop:attempt:1"), goal_revision_payload());
    let first_id = first.event_id.clone();
    events.push(internal);
    events.push(first);
    let (internal, mut second) = revision_pair(
        5,
        6,
        Some("loop:attempt:1"),
        advanced_goal_revision_payload(),
    );
    second.event_id = first_id;
    events.push(internal);
    events.push(second);
    assert!(StateStore::rebuild(&events).is_err());

    let mut events = task_run_prefix(3);
    let (internal, first) = revision_pair(3, 4, Some("loop:attempt:1"), goal_revision_payload());
    events.push(internal);
    events.push(first);
    let (internal, mut second) = revision_pair(
        5,
        6,
        Some("loop:attempt:1"),
        advanced_goal_revision_payload(),
    );
    second.sequence_no = Some(4);
    events.push(internal);
    events.push(second);
    assert!(StateStore::rebuild(&events).is_err());

    let mut events = task_run_prefix(3);
    let (internal, formal) = revision_pair(3, 5, Some("loop:attempt:1"), goal_revision_payload());
    events.push(internal);
    events.push(task_run_event(
        4,
        "attempt_finished",
        Some("loop:attempt:1"),
        serde_json::json!({
            "status": "failed",
            "verification_status": "failed",
            "artifact_refs": [],
            "evidence_refs": [],
        }),
    ));
    events.push(formal);
    assert!(StateStore::rebuild(&events).is_err());
}

#[test]
fn goal_revision_created_requires_budget_and_current_running_attempt() {
    let (internal, formal) = revision_pair(3, 4, Some("loop:attempt:1"), goal_revision_payload());
    let mut events = task_run_prefix(0);
    events.push(internal);
    events.push(formal);
    assert!(StateStore::rebuild(&events).is_err());

    let mut events = task_run_prefix(1);
    let (internal, first) = revision_pair(3, 4, Some("loop:attempt:1"), goal_revision_payload());
    events.push(internal);
    events.push(first);
    let (internal, second) = revision_pair(
        5,
        6,
        Some("loop:attempt:1"),
        advanced_goal_revision_payload(),
    );
    events.push(internal);
    events.push(second);
    assert!(StateStore::rebuild(&events).is_err());

    for attempt in [Some("other"), None] {
        let (internal, formal) = revision_pair(3, 4, attempt, goal_revision_payload());
        let mut events = task_run_prefix(1);
        events.push(internal);
        events.push(formal);
        assert!(StateStore::rebuild(&events).is_err());
    }
}

fn plan_invalidated_payload(goal_payload: &serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "schema_version": 1,
        "invalidated_goal_revision": goal_payload["parent_goal_revision"].clone(),
        "plan_id": goal_payload["plan_id"].clone(),
        "invalidated_plan_revision": goal_payload["parent_plan_revision"].clone(),
        "replacement_goal_revision": goal_payload["goal_revision"].clone(),
        "replacement_plan_revision": goal_payload["plan_revision"].clone(),
    })
}

fn plan_invalidated_event(
    seq: u64,
    attempt: Option<&str>,
    payload: serde_json::Value,
    causation_id: Option<&str>,
) -> EventEnvelope {
    let mut event = task_run_event(seq, "plan_invalidated", attempt, payload);
    event.causation_id = causation_id.map(str::to_owned);
    event.redaction_class = "metadata_only".into();
    // Most fixtures use seq 4 for the source goal revision; helpers that use a
    // different seq override this after construction.
    event.occurred_at = "2026-01-01T00:00:04Z".into();
    event
}

fn revision_with_invalidation(
    internal_seq: u64,
    goal_seq: u64,
    invalidation_seq: u64,
    attempt: Option<&str>,
    payload: serde_json::Value,
) -> (EventEnvelope, EventEnvelope, EventEnvelope) {
    let internal_id_payload = payload.clone();
    let (internal, goal) = revision_pair(internal_seq, goal_seq, attempt, payload);
    let internal_id = internal.event_id.clone();
    let mut invalidated = plan_invalidated_event(
        invalidation_seq,
        attempt,
        plan_invalidated_payload(&internal_id_payload),
        Some(&internal_id),
    );
    invalidated.occurred_at = goal.occurred_at.clone();
    (internal, goal, invalidated)
}

#[test]
fn plan_invalidated_replays_as_versioned_non_budget_fact_without_heartbeat_change() {
    let mut events = task_run_prefix(2);
    let (internal, goal, invalidated) =
        revision_with_invalidation(3, 4, 5, Some("loop:attempt:1"), goal_revision_payload());
    let goal_at = goal.occurred_at.clone();
    events.push(internal);
    events.push(goal);
    events.push(invalidated);
    let state = StateStore::rebuild(&events).unwrap();
    let run = state.task_run("task-run").unwrap();
    assert_eq!(run.budget.goal_revisions_used, 1);
    assert_eq!(run.heartbeat_at.as_deref(), Some(goal_at.as_str()));
    assert_eq!(run.object_version, 4);

    let (internal, goal, invalidated) = revision_with_invalidation(
        6,
        7,
        8,
        Some("loop:attempt:1"),
        advanced_goal_revision_payload(),
    );
    let goal_at = goal.occurred_at.clone();
    events.push(internal);
    events.push(goal);
    events.push(invalidated);
    let state = StateStore::rebuild(&events).unwrap();
    let run = state.task_run("task-run").unwrap();
    assert_eq!(run.budget.goal_revisions_used, 2);
    assert_eq!(run.heartbeat_at.as_deref(), Some(goal_at.as_str()));
    assert_eq!(run.object_version, 6);
}

#[test]
fn plan_invalidated_requires_source_goal_event_unique_and_ordered() {
    let (internal, goal, invalidated) =
        revision_with_invalidation(3, 4, 5, Some("loop:attempt:1"), goal_revision_payload());
    let internal_id = internal.event_id.clone();
    let mut missing_goal = task_run_prefix(2);
    missing_goal.push(internal.clone());
    missing_goal.push(plan_invalidated_event(
        4,
        Some("loop:attempt:1"),
        plan_invalidated_payload(&goal_revision_payload()),
        Some(&internal_id),
    ));
    assert!(StateStore::rebuild(&missing_goal).is_err());

    let mut before_goal = task_run_prefix(2);
    let internal_before = plan_revision_event(
        3,
        Some("loop:attempt:1"),
        internal_plan_payload(&goal_revision_payload()),
    );
    let internal_before_id = internal_before.event_id.clone();
    let goal_after = goal_revision_event(
        5,
        Some("loop:attempt:1"),
        goal_revision_payload(),
        Some(&internal_before_id),
    );
    let mut invalidation_before = plan_invalidated_event(
        4,
        Some("loop:attempt:1"),
        plan_invalidated_payload(&goal_revision_payload()),
        Some(&internal_before_id),
    );
    invalidation_before.event_id = "plan-invalidated-before-goal".into();
    invalidation_before.occurred_at = goal_after.occurred_at.clone();
    before_goal.push(internal_before);
    before_goal.push(invalidation_before);
    before_goal.push(goal_after);
    assert!(StateStore::rebuild(&before_goal).is_err());

    let mut duplicate = task_run_prefix(2);
    duplicate.push(internal.clone());
    duplicate.push(goal.clone());
    duplicate.push(invalidated.clone());
    let mut replay = invalidated.clone();
    replay.event_id = "plan-invalidated-replay".into();
    replay.sequence_no = Some(6);
    duplicate.push(replay);
    assert!(StateStore::rebuild(&duplicate).is_err());

    let mut repeated_id = task_run_prefix(2);
    repeated_id.push(internal.clone());
    repeated_id.push(goal.clone());
    repeated_id.push(invalidated.clone());
    let mut repeated = invalidated;
    repeated.sequence_no = Some(6);
    repeated_id.push(repeated);
    assert!(StateStore::rebuild(&repeated_id).is_err());

    let mut out_of_order = task_run_prefix(2);
    out_of_order.push(internal);
    out_of_order.push(goal);
    let mut repeated = plan_invalidated_event(
        4,
        Some("loop:attempt:1"),
        plan_invalidated_payload(&goal_revision_payload()),
        Some("plan-event-3"),
    );
    repeated.event_id = "plan-invalidated-out-of-order".into();
    out_of_order.push(repeated);
    assert!(StateStore::rebuild(&out_of_order).is_err());

    let mut stale = task_run_prefix(3);
    let (internal, goal, invalidated) =
        revision_with_invalidation(3, 4, 5, Some("loop:attempt:1"), goal_revision_payload());
    stale.push(internal.clone());
    stale.push(goal);
    stale.push(invalidated);
    let (internal_second, goal_second, _) = revision_with_invalidation(
        6,
        7,
        8,
        Some("loop:attempt:1"),
        advanced_goal_revision_payload(),
    );
    stale.push(internal_second);
    stale.push(goal_second);
    stale.push(plan_invalidated_event(
        8,
        Some("loop:attempt:1"),
        plan_invalidated_payload(&goal_revision_payload()),
        Some(&internal.event_id),
    ));
    assert!(StateStore::rebuild(&stale).is_err());
}

#[test]
fn plan_invalidated_rejects_closed_payload_binding_and_internal_mismatches() {
    let prefix = task_run_prefix(4);
    let base_payload = goal_revision_payload();
    let base = plan_invalidated_payload(&base_payload);
    let build = |payload: serde_json::Value| {
        let (internal, goal) = revision_pair(3, 4, Some("loop:attempt:1"), base_payload.clone());
        let internal_id = internal.event_id.clone();
        let invalidated =
            plan_invalidated_event(5, Some("loop:attempt:1"), payload, Some(&internal_id));
        let mut events = prefix.clone();
        events.push(internal);
        events.push(goal);
        events.push(invalidated);
        events
    };

    let mut bad = Vec::new();
    for (field, value) in [
        ("schema_version", serde_json::json!(2)),
        ("invalidated_goal_revision", serde_json::json!(0)),
        ("invalidated_plan_revision", serde_json::json!(0)),
        ("replacement_goal_revision", serde_json::json!(4)),
        ("replacement_plan_revision", serde_json::json!(4)),
        ("plan_id", serde_json::json!(" ")),
        ("extra", serde_json::json!(true)),
        ("invalidated_goal_revision", serde_json::json!("1")),
    ] {
        let mut payload = base.clone();
        payload[field] = value;
        bad.push(payload);
    }
    bad.push(serde_json::json!([]));
    for payload in bad {
        assert!(StateStore::rebuild(&build(payload)).is_err());
    }

    for field in [
        "schema_version",
        "invalidated_goal_revision",
        "plan_id",
        "invalidated_plan_revision",
        "replacement_goal_revision",
        "replacement_plan_revision",
    ] {
        let mut payload = base.clone();
        payload.as_object_mut().unwrap().remove(field);
        assert!(StateStore::rebuild(&build(payload)).is_err());
    }

    for (fields, label) in [
        (
            vec![
                ("invalidated_goal_revision", serde_json::json!(2)),
                ("replacement_goal_revision", serde_json::json!(3)),
            ],
            "goal revision",
        ),
        (
            vec![
                ("invalidated_plan_revision", serde_json::json!(2)),
                ("replacement_plan_revision", serde_json::json!(3)),
            ],
            "plan revision",
        ),
        (
            vec![
                ("invalidated_goal_revision", serde_json::json!(8)),
                ("replacement_goal_revision", serde_json::json!(9)),
            ],
            "replacement goal revision",
        ),
        (
            vec![
                ("invalidated_plan_revision", serde_json::json!(8)),
                ("replacement_plan_revision", serde_json::json!(9)),
            ],
            "replacement plan revision",
        ),
        (
            vec![("plan_id", serde_json::json!("other-plan"))],
            "plan id",
        ),
    ] {
        let mut payload = base.clone();
        for (field, value) in fields {
            payload[field] = value;
        }
        assert!(
            StateStore::rebuild(&build(payload)).is_err(),
            "mismatched {label}"
        );
    }

    let mut missing_causation = base.clone();
    missing_causation["schema_version"] = serde_json::json!(1);
    let (internal, goal) = revision_pair(3, 4, Some("loop:attempt:1"), goal_revision_payload());
    let internal_id = internal.event_id.clone();
    let mut invalidation =
        plan_invalidated_event(5, Some("loop:attempt:1"), base.clone(), Some(&internal_id));
    invalidation.causation_id = None;
    let mut events = prefix.clone();
    events.push(internal);
    events.push(goal);
    events.push(invalidation);
    assert!(StateStore::rebuild(&events).is_err());

    let (internal, goal) = revision_pair(3, 4, Some("loop:attempt:1"), goal_revision_payload());
    let internal_id = internal.event_id.clone();
    let mut invalidation =
        plan_invalidated_event(5, Some("loop:attempt:1"), base.clone(), Some(&internal_id));
    invalidation.loop_run_id = None;
    let mut events = prefix.clone();
    events.push(internal);
    events.push(goal);
    events.push(invalidation);
    assert!(StateStore::rebuild(&events).is_err());

    let (internal, goal) = revision_pair(3, 4, Some("loop:attempt:1"), goal_revision_payload());
    let internal_id = internal.event_id.clone();
    let mut invalidation =
        plan_invalidated_event(5, Some("loop:attempt:1"), base.clone(), Some(&internal_id));
    invalidation.redaction_class = "summary".into();
    let mut events = prefix.clone();
    events.push(internal);
    events.push(goal);
    events.push(invalidation);
    assert!(StateStore::rebuild(&events).is_err());

    let mut events = prefix.clone();
    let (internal, goal) = revision_pair(3, 4, Some("loop:attempt:1"), goal_revision_payload());
    events.push(internal);
    events.push(goal);
    events.push(plan_invalidated_event(
        5,
        Some("loop:attempt:1"),
        base.clone(),
        Some("missing-plan-event"),
    ));
    assert!(StateStore::rebuild(&events).is_err());

    for case in [
        "aggregate_type",
        "event_type",
        "task_run_id",
        "loop_run_id",
        "attempt_id",
        "missing_attempt",
        "schema_version",
        "later_sequence",
    ] {
        let (internal, goal) = revision_pair(3, 4, Some("loop:attempt:1"), goal_revision_payload());
        let mut alt = internal.clone();
        alt.event_id = "plan-event-alt".into();
        alt.sequence_no = Some(5);
        match case {
            "aggregate_type" => alt.aggregate_type = "task_run".into(),
            "event_type" => alt.event_type = "other_event".into(),
            "task_run_id" => alt.task_run_id = Some("other-run".into()),
            "loop_run_id" => alt.loop_run_id = Some("other-loop".into()),
            "attempt_id" => alt.attempt_id = Some("other-attempt".into()),
            "missing_attempt" => alt.attempt_id = None,
            "schema_version" => alt.schema_version = 2,
            "later_sequence" => alt.sequence_no = Some(7),
            _ => unreachable!(),
        }
        let invalidated =
            plan_invalidated_event(6, Some("loop:attempt:1"), base.clone(), Some(&alt.event_id));
        let mut events = prefix.clone();
        events.push(internal);
        events.push(goal);
        events.push(alt);
        events.push(invalidated);
        assert!(StateStore::rebuild(&events).is_err(), "internal {case}");
    }

    for field in [
        "goal_revision",
        "parent_goal_revision",
        "plan_id",
        "plan_revision",
        "parent_plan_revision",
    ] {
        let (internal, goal) = revision_pair(3, 4, Some("loop:attempt:1"), goal_revision_payload());
        let mut alt = internal.clone();
        alt.event_id = "plan-event-alt".into();
        alt.sequence_no = Some(5);
        alt.payload[field] = if field == "plan_id" {
            serde_json::json!("other-plan")
        } else {
            serde_json::json!(99)
        };
        let invalidated =
            plan_invalidated_event(6, Some("loop:attempt:1"), base.clone(), Some(&alt.event_id));
        let mut events = prefix.clone();
        events.push(internal);
        events.push(goal);
        events.push(alt);
        events.push(invalidated);
        assert!(
            StateStore::rebuild(&events).is_err(),
            "internal field {field}"
        );
    }

    let (internal, goal) = revision_pair(3, 4, Some("loop:attempt:1"), goal_revision_payload());
    let internal_id = internal.event_id.clone();
    let mut invalidation =
        plan_invalidated_event(5, Some("loop:attempt:1"), base.clone(), Some(&internal_id));
    invalidation.project_id = Some("other-project".into());
    let mut events = prefix.clone();
    events.push(internal);
    events.push(goal.clone());
    events.push(invalidation);
    assert!(StateStore::rebuild(&events).is_err());

    let (internal, goal) = revision_pair(3, 4, Some("loop:attempt:1"), goal_revision_payload());
    let internal_id = internal.event_id.clone();
    let mut invalidation =
        plan_invalidated_event(5, Some("loop:attempt:1"), base.clone(), Some(&internal_id));
    invalidation.task_id = Some("other-task".into());
    let mut events = prefix.clone();
    events.push(internal);
    events.push(goal.clone());
    events.push(invalidation);
    assert!(StateStore::rebuild(&events).is_err());

    let (internal, goal) = revision_pair(3, 4, Some("loop:attempt:1"), goal_revision_payload());
    let internal_id = internal.event_id.clone();
    let mut invalidation =
        plan_invalidated_event(5, Some("loop:attempt:1"), base, Some(&internal_id));
    invalidation.attempt_id = Some("other-attempt".into());
    let mut events = prefix.clone();
    events.push(internal);
    events.push(goal);
    events.push(invalidation);
    assert!(StateStore::rebuild(&events).is_err());

    for case in ["correlation", "occurred_at"] {
        let (internal, goal) = revision_pair(3, 4, Some("loop:attempt:1"), goal_revision_payload());
        let internal_id = internal.event_id.clone();
        let mut invalidation = plan_invalidated_event(
            5,
            Some("loop:attempt:1"),
            plan_invalidated_payload(&goal_revision_payload()),
            Some(&internal_id),
        );
        if case == "correlation" {
            invalidation.correlation_id = "other-correlation".into();
        } else {
            invalidation.occurred_at = "2026-01-01T00:00:06Z".into();
        }
        let mut events = prefix.clone();
        events.push(internal);
        events.push(goal);
        events.push(invalidation);
        assert!(
            StateStore::rebuild(&events).is_err(),
            "accepted invalid plan invalidation {case}"
        );
    }

    let mut events = task_run_prefix(2);
    let (internal, goal) = revision_pair(3, 4, Some("loop:attempt:1"), goal_revision_payload());
    events.push(internal);
    events.push(goal);
    events.push(task_run_event(
        5,
        "attempt_finished",
        Some("loop:attempt:1"),
        serde_json::json!({
            "status": "failed",
            "verification_status": "failed",
            "artifact_refs": [],
            "evidence_refs": [],
        }),
    ));
    events.push(plan_invalidated_event(
        6,
        Some("loop:attempt:1"),
        plan_invalidated_payload(&goal_revision_payload()),
        Some("plan-event-3"),
    ));
    assert!(StateStore::rebuild(&events).is_err());
}
