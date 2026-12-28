use std::{collections::BTreeMap, fs, path::Path, path::PathBuf, process::Command};
use steerbox::{
    domain::{EventEnvelope, FailureCategory, GoalContract, LoopBudget, TaskRun},
    event_log::EventLog,
    loop_controller::{LoopControllerError, ReadOnlyLoopController},
    policy_gate::PolicyGate,
    recipe_candidate::{project_recipe_candidate, RecipeCandidateError, RecipeCandidateScope},
    tool_executor::{ReadOnlyToolExecutor, ToolCallInput, ToolExecutionError},
    tool_registry::ToolRegistry,
};

fn scope() -> RecipeCandidateScope<'static> {
    RecipeCandidateScope {
        project_id: "project-1",
        goal_id: "goal-1",
        task_id: "task-1",
        task_run_id: "run-1",
        loop_run_id: "loop-1",
    }
}

fn controller_for_project(
    path: &Path,
    project: &str,
    loop_id: &str,
    task: &str,
    run: &str,
) -> ReadOnlyLoopController {
    let mut goal = GoalContract::new(
        "goal-1",
        project,
        "inspect repository",
        vec![".".into()],
        vec![],
        vec!["git status".into()],
    );
    goal.allowed_tools = vec!["git_status".into()];
    ReadOnlyLoopController::start_with_task_run(
        EventLog::open(path).unwrap(),
        goal,
        loop_id,
        TaskRun::new(run, task, LoopBudget::new(2, 20, 20, 2, 4, 4, 4, 4)).unwrap(),
    )
    .unwrap()
}

fn controller(path: &Path, loop_id: &str, task: &str, run: &str) -> ReadOnlyLoopController {
    controller_for_project(path, "project-1", loop_id, task, run)
}

fn fail_tool(controller: &mut ReadOnlyLoopController, missing: &Path, registry: &ToolRegistry) {
    let error = controller
        .execute_read_only_tool(
            registry,
            &PolicyGate::new(),
            &ReadOnlyToolExecutor,
            missing,
            ToolCallInput {
                tool_id: "git_status".into(),
                arguments: serde_json::json!({}),
            },
            "step-1",
        )
        .unwrap_err();
    assert!(matches!(
        error,
        LoopControllerError::ToolExecution(ToolExecutionError::InvalidWorkspace(_))
    ));
}

fn fixture() -> (
    tempfile::TempDir,
    ReadOnlyLoopController,
    Vec<EventEnvelope>,
) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("events.jsonl");
    let mut controller = controller(&path, "loop-1", "task-1", "run-1");
    fail_tool(
        &mut controller,
        &directory.path().join("missing"),
        &ToolRegistry::baseline().unwrap(),
    );
    let events = EventLog::open(&path).unwrap().read_all().unwrap();
    assert_eq!(events.len(), 4);
    assert_eq!(events[2].event_type, "tool_call_requested");
    assert_eq!(events[3].event_type, "tool_call_failed");
    (directory, controller, events)
}

// Mutations are persisted to an isolated synthetic log before querying the public API.
fn write_events(path: &Path, events: &[EventEnvelope]) {
    let mut bytes = Vec::new();
    for event in events {
        bytes.extend(serde_json::to_vec(event).unwrap());
        bytes.push(b'\n');
    }
    fs::write(path, bytes).unwrap();
}

#[test]
fn projects_real_failure_and_rebuilds_after_controller_drop_without_writes() {
    let (directory, mut controller, events) = fixture();
    let path = directory.path().join("events.jsonl");
    controller.fail("tool failed").unwrap();
    let bytes = fs::read(&path).unwrap();
    let budget = controller.budget().clone();
    let task = serde_json::to_value(controller.task_run()).unwrap();
    let files = fs::read_dir(directory.path()).unwrap().count();
    let candidate = controller
        .recipe_candidate_for_failure(&events[3].event_id)
        .unwrap();
    assert_eq!(candidate.schema_version, 1);
    assert_eq!(candidate.scope, "project");
    assert_eq!(candidate.lifecycle_state, "pending_review");
    assert_eq!(candidate.confidence, "low");
    assert_eq!(candidate.project_id, "project-1");
    assert_eq!(candidate.goal_id, "goal-1");
    assert_eq!(candidate.task_id, "task-1");
    assert_eq!(candidate.task_run_id, "run-1");
    assert_eq!(candidate.loop_run_id, "loop-1");
    assert_eq!(candidate.attempt_id, "loop-1:attempt:1");
    assert_eq!(candidate.step_id, "step-1");
    assert_eq!(candidate.tool_id, "git_status");
    assert_eq!(candidate.recipe_ref, "git-status-readonly");
    assert_eq!(candidate.failure_category, FailureCategory::Permission);
    assert_eq!(candidate.tool_call_id, events[3].payload["tool_call_id"]);
    assert_eq!(candidate.source_event.event_id, events[3].event_id);
    assert_eq!(candidate.source_event.sequence_no, 4);
    assert_eq!(candidate.request_event.event_id, events[2].event_id);
    assert_eq!(candidate.request_event.sequence_no, 3);
    assert_eq!(
        candidate.lesson_candidate_id,
        events[3].payload["lesson_candidate"]["candidate_id"]
    );
    assert_eq!(
        candidate.candidate_id,
        format!("{}:recipe", candidate.lesson_candidate_id)
    );
    assert_eq!(&budget, controller.budget());
    assert_eq!(task, serde_json::to_value(controller.task_run()).unwrap());
    assert_eq!(bytes, fs::read(&path).unwrap());
    assert_eq!(files, fs::read_dir(directory.path()).unwrap().count());
    drop(controller);
    assert_eq!(
        candidate,
        project_recipe_candidate(&path, scope(), &events[3].event_id).unwrap()
    );
    assert_eq!(bytes, fs::read(&path).unwrap());
}

#[test]
fn query_errors_leave_original_tool_failure_and_budget_unchanged() {
    let (directory, controller, events) = fixture();
    let path = directory.path().join("events.jsonl");
    let bytes = fs::read(&path).unwrap();
    let budget = controller.budget().clone();
    assert_eq!(
        controller.recipe_candidate_for_failure("unpersisted-failure"),
        Err(RecipeCandidateError::SourceNotFound)
    );
    assert_eq!(&budget, controller.budget());
    assert_eq!(bytes, fs::read(&path).unwrap());
    assert_eq!(events[3].payload["failure_category"], "permission");
    assert_eq!(events[3].event_type, "tool_call_failed");
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
}

#[test]
fn legacy_missing_task_identity_is_explicitly_unavailable_without_backfill() {
    let (directory, _, events) = fixture();
    let path = directory.path().join("legacy.jsonl");
    for index in [2, 3] {
        let mut legacy = events.clone();
        legacy[index].task_id = None;
        write_events(&path, &legacy);
        let before = fs::read(&path).unwrap();
        assert_eq!(
            project_recipe_candidate(&path, scope(), &events[3].event_id),
            Err(RecipeCandidateError::MissingTaskIdentity)
        );
        assert_eq!(before, fs::read(&path).unwrap());
    }
}

#[test]
fn rejects_every_foreign_scope_component() {
    let (directory, _, events) = fixture();
    let path = directory.path().join("events.jsonl");
    for foreign in [
        RecipeCandidateScope {
            project_id: "other",
            ..scope()
        },
        RecipeCandidateScope {
            goal_id: "other",
            ..scope()
        },
        RecipeCandidateScope {
            task_id: "other",
            ..scope()
        },
        RecipeCandidateScope {
            task_run_id: "other",
            ..scope()
        },
        RecipeCandidateScope {
            loop_run_id: "other",
            ..scope()
        },
    ] {
        assert_eq!(
            project_recipe_candidate(&path, foreign, &events[3].event_id),
            Err(RecipeCandidateError::ScopeMismatch)
        );
    }
}

#[test]
fn rejects_foreign_request_identity_and_attempt() {
    let (directory, _, events) = fixture();
    let path = directory.path().join("mutated.jsonl");
    for field in [
        "project_id",
        "goal_id",
        "task_id",
        "task_run_id",
        "aggregate_id",
        "correlation_id",
        "producer",
        "attempt_id",
        "step_id",
    ] {
        let mut value = serde_json::to_value(&events[2]).unwrap();
        value[field] = serde_json::json!("foreign");
        let mut mutated = events.clone();
        mutated[2] = serde_json::from_value(value).unwrap();
        write_events(&path, &mutated);
        assert!(
            project_recipe_candidate(&path, scope(), &events[3].event_id).is_err(),
            "{field}"
        );
    }
}

#[test]
fn rejects_forged_failure_or_lesson_links() {
    let (directory, _, events) = fixture();
    let path = directory.path().join("mutated.jsonl");
    for field in ["tool_id", "tool_call_id", "step_id", "failure_category"] {
        let mut mutated = events.clone();
        mutated[3].payload[field] = serde_json::json!("forged");
        write_events(&path, &mutated);
        assert!(
            project_recipe_candidate(&path, scope(), &events[3].event_id).is_err(),
            "{field}"
        );
    }
    for (field, value) in [
        ("candidate_id", serde_json::json!("forged:lesson")),
        ("lifecycle_state", serde_json::json!("accepted")),
        ("confidence", serde_json::json!("high")),
        ("source_event_ids", serde_json::json!([events[2].event_id])),
        ("source_event_ids", serde_json::json!(["never-persisted"])),
        ("source_event_ids", serde_json::json!([])),
        (
            "source_event_ids",
            serde_json::json!([events[3].event_id, events[3].event_id]),
        ),
    ] {
        let mut mutated = events.clone();
        mutated[3].payload["lesson_candidate"][field] = value;
        write_events(&path, &mutated);
        assert_eq!(
            project_recipe_candidate(&path, scope(), &events[3].event_id),
            Err(RecipeCandidateError::InvalidFailureEvidence),
            "{field}"
        );
    }
}

#[test]
fn requires_recipe_and_matching_registered_request_metadata() {
    let (directory, _, events) = fixture();
    let path = directory.path().join("mutated.jsonl");
    for missing in [serde_json::Value::Null, serde_json::json!("")] {
        let mut mutated = events.clone();
        mutated[3].payload["recipe_ref"] = missing;
        write_events(&path, &mutated);
        assert_eq!(
            project_recipe_candidate(&path, scope(), &events[3].event_id),
            Err(RecipeCandidateError::MissingRecipeRef)
        );
    }
    for (index, field) in [
        (3, "recipe_ref"),
        (2, "recipe_ref"),
        (2, "tool_id"),
        (2, "step_id"),
    ] {
        let mut mutated = events.clone();
        mutated[index].payload[field] = serde_json::json!("foreign");
        write_events(&path, &mutated);
        assert_eq!(
            project_recipe_candidate(&path, scope(), &events[3].event_id),
            Err(RecipeCandidateError::InvalidRequestEvidence)
        );
    }
}

#[test]
fn refuses_missing_reordered_or_reused_request_evidence() {
    let (directory, _, events) = fixture();
    let path = directory.path().join("mutated.jsonl");
    let mut missing = events.clone();
    missing[2].event_type = "unrelated".into();
    write_events(&path, &missing);
    assert_eq!(
        project_recipe_candidate(&path, scope(), &events[3].event_id),
        Err(RecipeCandidateError::InvalidRequestEvidence)
    );

    let mut reordered = events.clone();
    reordered.swap(2, 3);
    reordered[2].sequence_no = Some(3);
    reordered[3].sequence_no = Some(4);
    // Rebind to the future request so this tests order, not just a broken ID.
    let future_call = "loop-1:tool:4:step-1:git_status";
    reordered[2].payload["tool_call_id"] = serde_json::json!(future_call);
    reordered[2].payload["lesson_candidate"]["candidate_id"] =
        serde_json::json!(format!("{future_call}:lesson"));
    write_events(&path, &reordered);
    assert_eq!(
        project_recipe_candidate(&path, scope(), &events[3].event_id),
        Err(RecipeCandidateError::InvalidRequestEvidence)
    );

    let mut reused = events.clone();
    let mut duplicate = events[3].clone();
    duplicate.event_id = "second-failure".into();
    duplicate.sequence_no = Some(5);
    duplicate.payload["lesson_candidate"]["source_event_ids"] =
        serde_json::json!(["second-failure"]);
    reused.push(duplicate);
    write_events(&path, &reused);
    assert_eq!(
        project_recipe_candidate(&path, scope(), &events[3].event_id),
        Err(RecipeCandidateError::InvalidRequestEvidence)
    );
}

#[test]
fn validates_entire_sealed_log_before_returning_candidate() {
    let (directory, _, events) = fixture();
    let path = directory.path().join("mutated.jsonl");
    for kind in 0..4 {
        let mut mutated = events.clone();
        let mut extra = events[0].clone();
        extra.event_id = "later-event".into();
        extra.sequence_no = Some(5);
        match kind {
            0 => extra.sequence_no = Some(7),
            1 => extra.event_id = events[1].event_id.clone(),
            2 => extra.schema_version = 2,
            3 => extra.event_id.clear(),
            _ => unreachable!(),
        }
        mutated.push(extra);
        write_events(&path, &mutated);
        assert_eq!(
            project_recipe_candidate(&path, scope(), &events[3].event_id),
            Err(RecipeCandidateError::HistoryUnavailable)
        );
    }
    write_events(&path, &events);
    let sealed = fs::read(&path).unwrap();
    for tail in [b"{".as_slice(), b"invalid-json\n".as_slice()] {
        let mut bytes = sealed.clone();
        bytes.extend(tail);
        fs::write(&path, bytes).unwrap();
        assert_eq!(
            project_recipe_candidate(&path, scope(), &events[3].event_id),
            Err(RecipeCandidateError::HistoryUnavailable)
        );
    }
}

#[test]
fn repeated_step_and_shared_log_keep_exact_failure_sources_separate() {
    let (directory, mut first, events) = fixture();
    let path = directory.path().join("events.jsonl");
    let registry = ToolRegistry::baseline().unwrap();
    let profile_before = serde_json::to_value(registry.get("git_status").unwrap()).unwrap();
    fail_tool(&mut first, &directory.path().join("missing"), &registry);
    let mut second = controller(&path, "loop-2", "task-2", "run-2");
    fail_tool(&mut second, &directory.path().join("missing"), &registry);
    let history = EventLog::open(&path).unwrap().read_all().unwrap();
    let failures: Vec<_> = history
        .iter()
        .filter(|event| event.event_type == "tool_call_failed")
        .collect();
    assert_eq!(failures.len(), 3);
    let a = first
        .recipe_candidate_for_failure(&events[3].event_id)
        .unwrap();
    let b = first
        .recipe_candidate_for_failure(&failures[1].event_id)
        .unwrap();
    let c = second
        .recipe_candidate_for_failure(&failures[2].event_id)
        .unwrap();
    assert_ne!(a.candidate_id, b.candidate_id);
    assert_ne!(b.candidate_id, c.candidate_id);
    for (candidate, failure) in [(&a, failures[0]), (&b, failures[1]), (&c, failures[2])] {
        assert_eq!(candidate.source_event.event_id, failure.event_id);
        assert_eq!(candidate.tool_call_id, failure.payload["tool_call_id"]);
    }
    assert_eq!(
        first.recipe_candidate_for_failure(&failures[2].event_id),
        Err(RecipeCandidateError::ScopeMismatch)
    );
    assert_eq!(
        second.recipe_candidate_for_failure(&failures[0].event_id),
        Err(RecipeCandidateError::ScopeMismatch)
    );
    assert_eq!(
        profile_before,
        serde_json::to_value(registry.get("git_status").unwrap()).unwrap()
    );
}

#[test]
fn never_copies_tool_error_lesson_body_or_arguments_into_projection_or_error() {
    let (directory, _, mut events) = fixture();
    let path = directory.path().join("synthetic.jsonl");
    let marker = "synthetic-untrusted-body-49382";
    events[3].payload["summary"] = serde_json::json!(marker);
    events[3].payload["lesson_candidate"]["summary"] = serde_json::json!(marker);
    events[3].payload["lesson_candidate"]["title"] = serde_json::json!(marker);
    events[2].payload["arguments"] = serde_json::json!({"body": marker});
    write_events(&path, &events);
    let candidate = project_recipe_candidate(&path, scope(), &events[3].event_id).unwrap();
    assert!(!serde_json::to_string(&candidate).unwrap().contains(marker));
    assert!(!format!("{candidate:?}").contains(marker));
    let error = project_recipe_candidate(&path, scope(), marker).unwrap_err();
    assert!(!format!("{error:?} {error}").contains(marker));
}

#[test]
fn missing_paths_are_not_created_and_nonfailure_sources_are_rejected() {
    let (directory, _, events) = fixture();
    let missing = directory.path().join("absent").join("events.jsonl");
    assert_eq!(
        project_recipe_candidate(&missing, scope(), &events[3].event_id),
        Err(RecipeCandidateError::HistoryUnavailable)
    );
    assert!(!directory.path().join("absent").exists());
    assert_eq!(
        project_recipe_candidate(
            &directory.path().join("events.jsonl"),
            scope(),
            &events[2].event_id
        ),
        Err(RecipeCandidateError::InvalidFailureEvidence)
    );
    assert_eq!(
        project_recipe_candidate(
            &missing,
            RecipeCandidateScope {
                task_id: "",
                ..scope()
            },
            &events[3].event_id
        ),
        Err(RecipeCandidateError::InvalidQuery)
    );
}

#[test]
fn matching_metadata_bodies_are_rejected_before_serialization() {
    let (directory, _, events) = fixture();
    let path = directory.path().join("mutated.jsonl");
    for body in [
        "body with spaces",
        "body\nwith-control",
        "body/with/path",
        "nonascii-\u{4e2d}",
        &"a".repeat(193),
    ] {
        for field in ["recipe_ref", "attempt_id"] {
            let mut mutated = events.clone();
            for index in [2, 3] {
                if field == "recipe_ref" {
                    mutated[index].payload[field] = serde_json::json!(body);
                } else {
                    mutated[index].attempt_id = Some(body.into());
                }
            }
            write_events(&path, &mutated);
            assert_eq!(
                project_recipe_candidate(&path, scope(), &events[3].event_id),
                Err(RecipeCandidateError::InvalidFailureEvidence),
                "{field}"
            );
        }
    }
    for field in ["recipe_ref", "attempt_id"] {
        let mut mutated = events.clone();
        let body = "a".repeat(if field == "recipe_ref" { 129 } else { 193 });
        for index in [2, 3] {
            if field == "recipe_ref" {
                mutated[index].payload[field] = serde_json::json!(body);
            } else {
                mutated[index].attempt_id = Some(body.clone());
            }
        }
        write_events(&path, &mutated);
        assert!(project_recipe_candidate(&path, scope(), &events[3].event_id).is_err());
    }
}

#[test]
fn arbitrary_event_ids_cannot_be_laundered_through_matching_lesson_sources() {
    let (directory, _, events) = fixture();
    let path = directory.path().join("mutated.jsonl");
    for event_id in [
        "arbitrary body",
        "safe-looking-but-not-a-produced-id",
        "invocation:999:step-1:tool_failed",
        "invocation:4:step-1:tool_failed",
        "@loop:loop-1:step-1:tool_failed",
        "@loop:other:step-1:tool_failed",
    ] {
        let mut mutated = events.clone();
        mutated[3].event_id = event_id.into();
        mutated[3].payload["lesson_candidate"]["source_event_ids"] = serde_json::json!([event_id]);
        write_events(&path, &mutated);
        assert_eq!(
            project_recipe_candidate(&path, scope(), event_id),
            Err(RecipeCandidateError::InvalidFailureEvidence)
        );
    }
    for event_id in [
        "arbitrary request body",
        "invocation:999:step-1:tool_requested",
        "invocation:3:step-1:tool_requested",
        "@loop:other:step-1:tool_requested",
    ] {
        let mut mutated = events.clone();
        mutated[2].event_id = event_id.into();
        write_events(&path, &mutated);
        assert_eq!(
            project_recipe_candidate(&path, scope(), &events[3].event_id),
            Err(RecipeCandidateError::InvalidRequestEvidence)
        );
    }
}

#[test]
fn rejects_unsafe_requested_scope_and_equal_persisted_scope() {
    let (directory, _, events) = fixture();
    let path = directory.path().join("mutated.jsonl");
    for field in [
        "project_id",
        "goal_id",
        "task_id",
        "task_run_id",
        "loop_run_id",
    ] {
        let mut expected = scope();
        match field {
            "project_id" => expected.project_id = "unsafe body",
            "goal_id" => expected.goal_id = "unsafe body",
            "task_id" => expected.task_id = "unsafe body",
            "task_run_id" => expected.task_run_id = "unsafe body",
            "loop_run_id" => expected.loop_run_id = "unsafe body",
            _ => unreachable!(),
        }
        let mut mutated = events.clone();
        for index in [2, 3] {
            let mut value = serde_json::to_value(&mutated[index]).unwrap();
            value[field] = serde_json::json!("unsafe body");
            mutated[index] = serde_json::from_value(value).unwrap();
        }
        write_events(&path, &mutated);
        assert_eq!(
            project_recipe_candidate(&path, expected, &events[3].event_id),
            Err(RecipeCandidateError::InvalidQuery)
        );
    }
}

#[test]
fn matching_but_unbound_attempt_ids_are_rejected() {
    let (directory, _, mut events) = fixture();
    let path = directory.path().join("mutated.jsonl");
    for event in &mut events[2..] {
        event.attempt_id = Some("unbound-attempt".into());
    }
    write_events(&path, &events);
    assert_eq!(
        project_recipe_candidate(&path, scope(), &events[3].event_id),
        Err(RecipeCandidateError::InvalidRequestEvidence)
    );
}

#[test]
fn real_retry_success_is_separate_unless_it_claims_the_failed_call() {
    let (directory, mut controller, events) = fixture();
    let path = directory.path().join("events.jsonl");
    controller
        .execute_read_only_tool(
            &ToolRegistry::baseline().unwrap(),
            &PolicyGate::new(),
            &ReadOnlyToolExecutor,
            directory.path(),
            ToolCallInput {
                tool_id: "git_status".into(),
                arguments: serde_json::json!({}),
            },
            "step-1",
        )
        .unwrap();
    let mut history = EventLog::open(&path).unwrap().read_all().unwrap();
    let success = history.last_mut().unwrap();
    assert_eq!(success.event_type, "tool_call_completed");
    assert_eq!(success.payload["step_id"], "step-1");
    let success_call_id = success.payload["tool_call_id"].as_str().unwrap().to_owned();
    assert_ne!(success_call_id, events[3].payload["tool_call_id"]);
    let candidate = controller
        .recipe_candidate_for_failure(&events[3].event_id)
        .unwrap();
    assert_eq!(candidate.request_event.sequence_no, 3);
    success.payload["tool_call_id"] = events[3].payload["tool_call_id"].clone();
    let mutated = directory.path().join("mutated.jsonl");
    write_events(&mutated, &history);
    assert_eq!(
        project_recipe_candidate(&mutated, scope(), &events[3].event_id),
        Err(RecipeCandidateError::InvalidRequestEvidence)
    );
}

#[test]
fn explicit_identity_separates_independent_outcomes_before_any_followup_request() {
    let (directory, _, events) = fixture();
    let path = directory.path().join("mutated.jsonl");
    for event_type in ["tool_call_completed", "tool_call_failed"] {
        let mut mutated = events.clone();
        let mut other = events[2].clone();
        other.event_type = event_type.into();
        other.event_id = format!("step-1:independent-{event_type}");
        other.sequence_no = Some(5);
        other.payload = serde_json::json!({
            "tool_id":"git_status",
            "step_id":"step-1",
            "tool_call_id":"independent-call",
            "recipe_ref":"git-status-readonly",
            "executed":true,
            "exit_code":0,
            "output_redacted":true
        });
        mutated.push(other);
        write_events(&path, &mutated);
        assert!(
            project_recipe_candidate(&path, scope(), &events[3].event_id).is_ok(),
            "{event_type}"
        );
    }
}

#[test]
fn non_string_explicit_success_identity_fails_closed() {
    let (directory, _, events) = fixture();
    let path = directory.path().join("mutated.jsonl");
    for (index, value) in [serde_json::Value::Null, 7.into(), serde_json::json!([])]
        .into_iter()
        .enumerate()
    {
        let mut mutated = events.clone();
        let mut success = events[2].clone();
        success.event_type = "tool_call_completed".into();
        success.event_id = format!("step-1:bad-identity-{index}");
        success.sequence_no = Some(5);
        success.payload = serde_json::json!({
            "tool_id":"git_status",
            "tool_call_id": value,
            "recipe_ref":"git-status-readonly",
            "executed":true,
            "exit_code":0,
            "output_redacted":true
        });
        mutated.push(success);
        write_events(&path, &mutated);
        assert_eq!(
            project_recipe_candidate(&path, scope(), &events[3].event_id),
            Err(RecipeCandidateError::InvalidRequestEvidence),
            "{index}"
        );
    }
}

#[test]
fn legacy_success_without_identity_remains_compatible_when_unambiguous() {
    let (directory, _, events) = fixture();
    let path = directory.path().join("mutated.jsonl");
    let mut success = events[2].clone();
    success.event_type = "tool_call_completed".into();
    success.event_id = "legacy-success-without-identity".into();
    success.sequence_no = Some(5);
    success.payload = serde_json::json!({
        "tool_id":"git_status",
        "recipe_ref":"git-status-readonly",
        "executed":true,
        "exit_code":0,
        "output_redacted":true
    });
    let mut mutated = events;
    mutated.push(success);
    write_events(&path, &mutated);
    assert!(project_recipe_candidate(&path, scope(), &mutated[3].event_id).is_ok());
}

#[test]
fn contradictory_success_without_tool_call_id_is_rejected_in_both_orders() {
    let (directory, _, events) = fixture();
    let path = directory.path().join("mutated.jsonl");
    for success_first in [true, false] {
        let mut mutated = events.clone();
        let mut success = events[2].clone();
        success.event_type = "tool_call_completed".into();
        success.task_id = None;
        success.event_id = "step-1:tool_completed".into();
        success.payload = serde_json::json!({"tool_id":"git_status", "recipe_ref":"git-status-readonly", "executed":true, "exit_code":0, "output_redacted":true});
        assert!(success.payload.get("tool_call_id").is_none());
        if success_first {
            success.sequence_no = Some(4);
            mutated[3].sequence_no = Some(5);
            mutated.insert(3, success);
        } else {
            success.sequence_no = Some(5);
            mutated.push(success);
        }
        write_events(&path, &mutated);
        assert_eq!(
            project_recipe_candidate(&path, scope(), &events[3].event_id),
            Err(RecipeCandidateError::InvalidRequestEvidence)
        );
    }
}

#[test]
fn another_request_for_the_same_step_cannot_steal_an_earlier_failure() {
    let (directory, _, events) = fixture();
    let path = directory.path().join("mutated.jsonl");
    let mut mutated = events.clone();
    let mut request = events[2].clone();
    request.sequence_no = Some(4);
    request.event_id = "invocation:4:step-1:tool_requested".into();
    mutated[3].sequence_no = Some(5);
    mutated.insert(3, request);
    write_events(&path, &mutated);
    assert_eq!(
        project_recipe_candidate(&path, scope(), &events[3].event_id),
        Err(RecipeCandidateError::InvalidRequestEvidence)
    );
}

#[test]
fn projection_preserves_reflection_failure_event_compatibility() {
    use steerbox::reflection_summary::{build_failure_reflection_summary, ReflectionScope};
    let (directory, mut controller, failure_events) = fixture();
    controller.fail("tool failed").unwrap();
    let events = EventLog::open(directory.path().join("events.jsonl"))
        .unwrap()
        .read_all()
        .unwrap();
    assert!(events[2].step_id.is_none());
    assert!(events[3].step_id.is_none());
    let result = build_failure_reflection_summary(
        &events,
        ReflectionScope {
            project_id: "project-1",
            goal_id: "goal-1",
            task_run_id: "run-1",
            loop_run_id: "loop-1",
        },
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        result.failure_sequences,
        [failure_events[3].sequence_no.unwrap()]
    );
    assert_eq!(result.failure_category, FailureCategory::Unknown);
    controller
        .recipe_candidate_for_failure(&failure_events[3].event_id)
        .unwrap();
}

fn tree(path: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut entries = BTreeMap::new();
    if path.is_dir() {
        entries.insert(path.to_path_buf(), Vec::new());
        for entry in fs::read_dir(path).unwrap() {
            entries.extend(tree(&entry.unwrap().path()));
        }
    } else {
        entries.insert(path.to_path_buf(), fs::read(path).unwrap());
    }
    entries
}

fn cli_fixture() -> (tempfile::TempDir, String, Vec<EventEnvelope>, PathBuf) {
    fs::create_dir_all("/temp/steerbox").unwrap();
    let directory = tempfile::Builder::new()
        .prefix("recipe-cli-")
        .tempdir_in("/temp/steerbox")
        .unwrap();
    let project = directory
        .path()
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let data = directory.path().to_path_buf();
    let events_path = data.join(".steerbox").join("events.jsonl");
    fs::create_dir_all(events_path.parent().unwrap()).unwrap();
    let mut controller =
        controller_for_project(&events_path, &project, "loop-1", "task-1", "run-1");
    fail_tool(
        &mut controller,
        &directory.path().join("missing"),
        &ToolRegistry::baseline().unwrap(),
    );
    let events = EventLog::open(&events_path).unwrap().read_all().unwrap();
    drop(controller);
    let config_path = data.join("config.json");
    let config = serde_json::json!({
        "schema_version": 1,
        "project_ref": project,
        "data_root": data,
        "model_profiles": [{
            "model_id": "synthetic-model",
            "provider": "openai",
            "endpoint_protocol": "openai-compatible-chat",
            "endpoint": "https://synthetic.invalid/v1",
            "auth_ref": "env:STEERBOX_SYNTHETIC_RECIPE",
            "capabilities": ["text"]
        }]
    });
    fs::write(&config_path, config.to_string()).unwrap();
    (directory, project, events, config_path)
}

fn run_recipe_cli(config: &Path, event_key: &str, extra: bool) -> std::process::Output {
    let mut args = vec![
        "execution".to_owned(),
        "recipe-candidate".to_owned(),
        config.display().to_string(),
        "goal-1".to_owned(),
        "task-1".to_owned(),
        "loop-1".to_owned(),
        "run-1".to_owned(),
        event_key.to_owned(),
    ];
    if extra {
        args.push("unexpected".to_owned());
    }
    Command::new(env!("CARGO_BIN_EXE_steerbox"))
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn cli_projects_metadata_only_candidate_without_mutation() {
    let (directory, project, events, config_path) = cli_fixture();
    let before = tree(directory.path());
    let out = run_recipe_cli(&config_path, &events[3].event_id, false);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stderr.is_empty());
    let candidate: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(candidate["schema_version"], 1);
    assert!(candidate["candidate_id"]
        .as_str()
        .unwrap()
        .ends_with(":recipe"));
    assert_eq!(candidate["project_id"], project);
    assert_eq!(candidate["goal_id"], "goal-1");
    assert_eq!(candidate["task_id"], "task-1");
    assert_eq!(candidate["task_run_id"], "run-1");
    assert_eq!(candidate["loop_run_id"], "loop-1");
    assert_eq!(candidate["attempt_id"], "loop-1:attempt:1");
    assert_eq!(candidate["step_id"], "step-1");
    assert_eq!(candidate["tool_id"], "git_status");
    assert_eq!(candidate["recipe_ref"], "git-status-readonly");
    assert_eq!(candidate["failure_category"], "permission");
    assert_eq!(candidate["source_event"]["event_id"], events[3].event_id);
    assert_eq!(candidate["request_event"]["event_id"], events[2].event_id);
    assert_eq!(tree(directory.path()), before);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(!text.contains(directory.path().to_str().unwrap()));
    assert!(!text.contains("missing"));
}

#[test]
fn cli_recipe_candidate_rejects_bad_scope_input_and_does_not_write() {
    let (directory, _project, events, config_path) = cli_fixture();
    let before = tree(directory.path());
    let missing = run_recipe_cli(&config_path, "missing-source-event", false);
    assert_eq!(missing.status.code(), Some(1));
    assert!(missing.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&missing.stderr),
        "steerbox: source event not found\n"
    );
    let extra = run_recipe_cli(&config_path, &events[3].event_id, true);
    assert_eq!(extra.status.code(), Some(1));
    assert!(extra.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&extra.stderr),
        "steerbox: invalid recipe candidate arguments\n"
    );
    let scope_mismatch = Command::new(env!("CARGO_BIN_EXE_steerbox"))
        .args([
            "execution",
            "recipe-candidate",
            config_path.to_str().unwrap(),
            "other-goal",
            "task-1",
            "loop-1",
            "run-1",
            events[3].event_id.as_str(),
        ])
        .output()
        .unwrap();
    assert_eq!(scope_mismatch.status.code(), Some(1));
    assert!(scope_mismatch.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&scope_mismatch.stderr),
        "steerbox: tool evidence is outside the requested scope\n"
    );
    assert_eq!(tree(directory.path()), before);
    assert!(!String::from_utf8_lossy(&missing.stderr).contains(directory.path().to_str().unwrap()));
}
