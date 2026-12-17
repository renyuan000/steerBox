use serde_json::json;
use std::process::Command;
use steerbox::domain::{EventEnvelope, FailureCategory, GoalContract, LoopBudget, LoopStatus};
use steerbox::event_log::EventLog;
use steerbox::loop_controller::ReadOnlyLoopController;
use steerbox::model_contracts::{
    ActionPathScope, ModelActionEnvelope, VerificationContract, MODEL_ACTION_SCHEMA_VERSION,
};
use steerbox::policy_gate::PolicyGate;
use steerbox::reflection_summary::{
    build_failure_reflection_summary, FailureReflectionSummary, ReflectionQueryResult,
    ReflectionScope, ReflectionSummaryCode, ReflectionSummaryError,
};
use steerbox::runtime_config::RuntimeConfig;
use steerbox::tool_executor::{ReadOnlyToolExecutor, ToolCallInput};
use steerbox::tool_registry::ToolRegistry;

const SCOPE: ReflectionScope<'static> = ReflectionScope {
    project_id: "project-reflection",
    goal_id: "goal-reflection",
    loop_run_id: "loop-reflection",
    task_run_id: "task-run-reflection",
};

fn controller_events(close: impl FnOnce(&mut ReadOnlyLoopController)) -> Vec<EventEnvelope> {
    let directory = tempfile::tempdir().unwrap();
    let event_path = directory.path().join("events.jsonl");
    let workspace = directory.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::write(workspace.join("README.md"), "abc").unwrap();
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(&event_path).unwrap(),
        GoalContract::new(
            SCOPE.goal_id,
            SCOPE.project_id,
            "inspect a local file",
            vec![
                "git_status".into(),
                "read_file".into(),
                "file_write_verification".into(),
            ],
            Vec::new(),
            vec!["review".into()],
        ),
        SCOPE.loop_run_id,
        SCOPE.task_run_id,
        LoopBudget::new(2, 1, 1, 1, 0, 4, 1, 1),
    )
    .unwrap();
    let registry = ToolRegistry::baseline().unwrap();
    let gate = PolicyGate::new();
    assert!(controller
        .execute_read_only_tool(
            &registry,
            &gate,
            &ReadOnlyToolExecutor,
            &directory.path().join("absent-workspace"),
            ToolCallInput {
                tool_id: "git_status".into(),
                arguments: json!({}),
            },
            "step-tool",
        )
        .is_err());
    controller
        .execute_model_action(
            &registry,
            &gate,
            &ReadOnlyToolExecutor,
            &workspace,
            &ModelActionEnvelope {
                schema_version: MODEL_ACTION_SCHEMA_VERSION,
                action_id: "action-read".into(),
                tool_id: "read_file".into(),
                parameters: json!({"path": "README.md"}),
                path_scope: ActionPathScope {
                    root: workspace.display().to_string(),
                    allowed_paths: vec!["README.md".into()],
                },
                verification: VerificationContract {
                    verifier_tool_id: "file_write_verification".into(),
                    parameters: json!({
                        "path": "README.md",
                        "expected_sha256": "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
                    }),
                },
            },
            "step-verify",
        )
        .unwrap();
    close(&mut controller);
    EventLog::open(&event_path).unwrap().read_all().unwrap()
}

fn cli_fixture() -> (tempfile::TempDir, std::path::PathBuf, RuntimeConfig) {
    std::fs::create_dir_all("/temp/steerbox").unwrap();
    let directory = tempfile::Builder::new()
        .prefix("reflection-cli-")
        .tempdir_in("/temp/steerbox")
        .unwrap();
    let project = directory.path().file_name().unwrap().to_str().unwrap();
    let config = RuntimeConfig::default_for_project(project).unwrap();
    let config_path = directory.path().join("config.json");
    config.write_json(&config_path).unwrap();
    (directory, config_path, config)
}

fn run_reflection_cli(
    config_path: &std::path::Path,
    goal: &str,
    loop_id: &str,
    task: &str,
) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_steerbox"))
        .env_clear()
        .args(["execution", "reflection"])
        .arg(config_path)
        .args([goal, loop_id, task])
        .output()
        .unwrap()
}

fn write_events(path: &std::path::Path, events: &[EventEnvelope]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut contents = String::new();
    for event in events {
        contents.push_str(&serde_json::to_string(event).unwrap());
        contents.push('\n');
    }
    std::fs::write(path, contents).unwrap();
}

#[test]
fn reflection_cli_returns_metadata_references_without_failure_text() {
    let (_directory, config_path, config) = cli_fixture();
    let mut events = failed_run_events();
    for event in &mut events {
        event.project_id = Some(config.project_ref.clone());
    }
    write_events(&config.events_path(), &events);
    let output = run_reflection_cli(
        &config_path,
        SCOPE.goal_id,
        SCOPE.loop_run_id,
        SCOPE.task_run_id,
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result: ReflectionQueryResult = serde_json::from_slice(&output.stdout).unwrap();
    let ReflectionQueryResult::Summary(summary) = result else {
        panic!(
            "expected summary result: {}",
            String::from_utf8_lossy(&output.stdout)
        );
    };
    assert_eq!(summary.project_id, config.project_ref);
    assert_eq!(summary.failure_category, FailureCategory::Unknown);
    assert_eq!(
        summary.summary,
        "The loop termination cause was not attributed."
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains("original failure details"));
}

#[test]
fn reflection_cli_distinguishes_empty_history_and_unknown_run() {
    let (_directory, config_path, config) = cli_fixture();
    std::fs::create_dir_all(config.events_path().parent().unwrap()).unwrap();
    std::fs::write(config.events_path(), "").unwrap();
    let output = run_reflection_cli(
        &config_path,
        SCOPE.goal_id,
        SCOPE.loop_run_id,
        SCOPE.task_run_id,
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<ReflectionQueryResult>(&output.stdout).unwrap(),
        ReflectionQueryResult::ExecutionNotFound
    );

    let mut events = controller_events(|controller| {
        assert_eq!(controller.complete().unwrap().status, LoopStatus::Completed);
    });
    for event in &mut events {
        event.project_id = Some(config.project_ref.clone());
    }
    write_events(&config.events_path(), &events);
    let output = run_reflection_cli(
        &config_path,
        SCOPE.goal_id,
        SCOPE.loop_run_id,
        SCOPE.task_run_id,
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        serde_json::from_slice::<ReflectionQueryResult>(&output.stdout).unwrap(),
        ReflectionQueryResult::NoFailureSummary
    );
}

#[test]
fn reflection_cli_missing_history_fails_without_creating_runtime_files() {
    let (_directory, config_path, config) = cli_fixture();
    let output = run_reflection_cli(
        &config_path,
        SCOPE.goal_id,
        SCOPE.loop_run_id,
        SCOPE.task_run_id,
    );
    assert!(!output.status.success());
    assert!(!config.events_path().exists());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("reflection history unavailable or incomplete"),
        "{stderr}"
    );
    assert!(!stderr.contains(&config.data_root.display().to_string()));
}

#[test]
fn reflection_cli_rejects_an_unsealed_history_without_echoing_contents() {
    let (_directory, config_path, config) = cli_fixture();
    std::fs::create_dir_all(config.events_path().parent().unwrap()).unwrap();
    std::fs::write(config.events_path(), "PRIVATE_REFLECTION_MARKER").unwrap();
    let output = run_reflection_cli(
        &config_path,
        SCOPE.goal_id,
        SCOPE.loop_run_id,
        SCOPE.task_run_id,
    );
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("reflection history unavailable or incomplete"),
        "{stderr}"
    );
    assert!(!stderr.contains("PRIVATE_REFLECTION_MARKER"));
}

fn failed_run_events() -> Vec<EventEnvelope> {
    controller_events(|controller| {
        assert_eq!(
            controller.fail("original failure details").unwrap().status,
            LoopStatus::Failed
        );
    })
}

fn event<'a>(events: &'a [EventEnvelope], kind: &str) -> &'a EventEnvelope {
    events
        .iter()
        .find(|event| event.event_type == kind)
        .unwrap()
}

fn event_mut<'a>(events: &'a mut [EventEnvelope], kind: &str) -> &'a mut EventEnvelope {
    events
        .iter_mut()
        .find(|event| event.event_type == kind)
        .unwrap()
}

fn reflect(
    events: &[EventEnvelope],
) -> Result<Option<FailureReflectionSummary>, ReflectionSummaryError> {
    build_failure_reflection_summary(events, SCOPE)
}

#[test]
fn controller_failure_and_verification_are_referenced_by_sequence() {
    let mut events = failed_run_events();
    let started = event(&events, "loop_started");
    let terminal = event(&events, "loop_failed");
    let failure = event(&events, "tool_call_failed");
    let verification = event(&events, "model_action_verified");
    let summary = reflect(&events).unwrap().unwrap();

    assert_eq!(summary.schema_version, 1);
    assert_eq!(summary.project_id, SCOPE.project_id);
    assert_eq!(summary.goal_id, SCOPE.goal_id);
    assert_eq!(summary.loop_run_id, SCOPE.loop_run_id);
    assert_eq!(summary.task_run_id, SCOPE.task_run_id);
    assert_eq!(started.payload["status"], "running");
    assert_eq!(started.attempt_id, terminal.attempt_id);
    assert_eq!(Some(&summary.attempt_id), terminal.attempt_id.as_ref());
    assert_eq!(Some(summary.terminal_sequence), terminal.sequence_no);
    assert_eq!(summary.failure_sequences, [failure.sequence_no.unwrap()]);
    assert_eq!(
        summary.verification_sequences,
        [verification.sequence_no.unwrap()]
    );
    assert_eq!(failure.payload["failure_category"], "permission");
    assert_eq!(summary.failure_category, FailureCategory::Unknown);
    assert_eq!(summary.summary_code, ReflectionSummaryCode::UnknownFailure);
    assert_eq!(
        summary.summary,
        "The loop termination cause was not attributed."
    );
    events.reverse();
    assert_eq!(reflect(&events).unwrap(), Some(summary));
}

#[test]
fn orphan_terminal_attempt_is_rejected() {
    let mut events = failed_run_events();
    // A plausible generated ID is not proof that a fallback attempt existed.
    let terminal = events.last_mut().unwrap();
    assert_eq!(terminal.event_type, "loop_failed");
    let fallback = format!("{}:attempt:fallback:1", SCOPE.loop_run_id);
    terminal.attempt_id = Some(fallback.clone());

    assert_eq!(
        reflect(&events),
        Err(ReflectionSummaryError::UnknownAttempt)
    );
}

#[test]
fn missing_or_contradictory_scoped_start_is_rejected() {
    let initial = failed_run_events();
    let start_index = initial
        .iter()
        .position(|event| event.event_type == "loop_started")
        .unwrap();

    let mut missing = initial.clone();
    missing.remove(start_index);
    for event in &mut missing {
        if let Some(sequence) = &mut event.sequence_no {
            if *sequence > start_index as u64 + 1 {
                *sequence -= 1;
            }
        }
    }
    assert_eq!(reflect(&missing), Err(ReflectionSummaryError::MissingStart));

    let mut contradictory = initial;
    let mut duplicate_start = event(&contradictory, "loop_started").clone();
    duplicate_start.event_id = "loop-reflection:contradictory-start".into();
    duplicate_start.sequence_no = Some(contradictory.len() as u64 + 1);
    contradictory.push(duplicate_start);
    assert_eq!(
        reflect(&contradictory),
        Err(ReflectionSummaryError::ConflictingStarts)
    );

    let mut foreign_start = failed_run_events();
    event_mut(&mut foreign_start, "loop_started").project_id = Some("foreign-project".into());
    assert_eq!(
        reflect(&foreign_start),
        Err(ReflectionSummaryError::InvalidEventIdentity)
    );

    let mut reordered = failed_run_events();
    let start_sequence = event(&reordered, "loop_started").sequence_no.unwrap();
    let terminal_sequence = event(&reordered, "loop_failed").sequence_no.unwrap();
    event_mut(&mut reordered, "loop_started").sequence_no = Some(terminal_sequence);
    event_mut(&mut reordered, "loop_failed").sequence_no = Some(start_sequence);
    assert_eq!(
        reflect(&reordered),
        Err(ReflectionSummaryError::InvalidEventOrder)
    );
}

#[test]
fn unknown_evidence_attempt_is_rejected() {
    let mut events = failed_run_events();
    let failure = events
        .iter_mut()
        .find(|event| event.event_type == "tool_call_failed")
        .unwrap();
    failure.attempt_id = Some("unobserved-attempt".into());
    assert_eq!(
        reflect(&events),
        Err(ReflectionSummaryError::UnknownAttempt)
    );
}

#[test]
fn unsupported_controller_attempt_transition_fails_closed() {
    for kind in [
        "model_route_fallback",
        "model_recovery_planned",
        "model_effect_upgraded",
        "markdown_draft_attempt_switched",
    ] {
        let mut events = failed_run_events();
        let mut transition = event(&events, "loop_failed").clone();
        transition.event_id = format!("loop-reflection:{kind}");
        transition.event_type = kind.into();
        transition.sequence_no = Some(events.len() as u64 + 1);
        transition.attempt_id = Some(format!("{}:attempt:child:1", SCOPE.loop_run_id));
        transition.payload = json!({"parent_attempt_id": events[0].attempt_id});
        events.push(transition);
        assert_eq!(
            reflect(&events),
            Err(ReflectionSummaryError::UnsupportedAttemptTransition),
            "{kind}"
        );
    }
}

#[test]
fn verification_action_failure_is_listed_as_failure_and_verification_evidence() {
    let mut events = failed_run_events();
    let mut failure = event(&events, "model_action_verified").clone();
    let terminal = events.pop().unwrap();
    failure.event_id = "loop-reflection:verification-failed".into();
    failure.event_type = "model_action_failed".into();
    failure.sequence_no = Some(events.len() as u64 + 1);
    failure.payload = json!({"phase": "verification"});
    events.push(failure.clone());
    let mut terminal = terminal;
    terminal.sequence_no = Some(events.len() as u64 + 1);
    events.push(terminal);

    let summary = reflect(&events).unwrap().unwrap();
    assert!(summary
        .failure_sequences
        .contains(&failure.sequence_no.unwrap()));
    assert!(summary
        .verification_sequences
        .contains(&failure.sequence_no.unwrap()));
}

#[test]
fn completed_or_unfinished_run_has_no_failure_summary() {
    let mut events = controller_events(|controller| {
        assert_eq!(controller.complete().unwrap().status, LoopStatus::Completed);
    });
    assert_eq!(reflect(&events).unwrap(), None);
    assert_eq!(events.pop().unwrap().event_type, "loop_completed");
    assert_eq!(reflect(&events).unwrap(), None);
}

#[test]
fn nonfailure_terminals_reject_contradictory_status_and_late_evidence() {
    for (event_type, status) in [
        ("loop_completed", "failed"),
        ("loop_cancelled", "completed"),
    ] {
        let mut events = controller_events(|controller| {
            assert_eq!(controller.complete().unwrap().status, LoopStatus::Completed);
        });
        let terminal = events.last_mut().unwrap();
        terminal.event_type = event_type.into();
        terminal.payload["status"] = json!(status);
        assert_eq!(
            reflect(&events),
            Err(ReflectionSummaryError::InvalidTerminalStatus)
        );
    }

    for terminal_type in ["loop_completed", "loop_cancelled"] {
        let mut events = controller_events(|controller| {
            assert_eq!(controller.complete().unwrap().status, LoopStatus::Completed);
        });
        if terminal_type == "loop_cancelled" {
            let terminal = events.last_mut().unwrap();
            terminal.event_type = terminal_type.into();
            terminal.payload = json!({"command_id": "cancel-1"});
        }
        assert_eq!(reflect(&events).unwrap(), None);
        let mut late = event(&events, "tool_call_failed").clone();
        late.sequence_no = Some(events.len() as u64 + 1);
        events.push(late);
        assert_eq!(
            reflect(&events),
            Err(ReflectionSummaryError::EvidenceAfterTerminal)
        );
    }
}

#[test]
fn failed_terminal_rejects_duplicates_completion_and_cancellation_in_either_order() {
    let initial = failed_run_events();
    let failed = initial.last().unwrap();
    for kind in ["loop_failed", "loop_completed", "loop_cancelled"] {
        for before in [true, false] {
            let mut conflict = failed.clone();
            conflict.event_type = kind.into();
            conflict.payload["status"] = json!(kind.strip_prefix("loop_").unwrap());
            let mut events = initial.clone();
            let terminal_index = events
                .iter()
                .position(|event| event.event_type == "loop_failed")
                .unwrap();
            if before {
                events.insert(terminal_index, conflict);
            } else {
                events.push(conflict);
            }
            for (index, event) in events.iter_mut().enumerate() {
                event.sequence_no = Some(index as u64 + 1);
            }
            assert_eq!(
                reflect(&events),
                Err(ReflectionSummaryError::ConflictingTerminals)
            );
        }
    }
}

#[test]
fn foreground_markdown_envelope_cannot_be_used_without_task_and_attempt() {
    let mut events = failed_run_events();
    let terminal = events.last_mut().unwrap();
    terminal.task_run_id = None;
    terminal.attempt_id = None;
    terminal.payload = json!({"status": "failed", "verification": "not_run"});
    assert_eq!(
        reflect(&events),
        Err(ReflectionSummaryError::InvalidEventIdentity)
    );
}

#[test]
fn rejects_foreign_or_ambiguous_identity_inside_the_requested_loop() {
    let initial = failed_run_events();
    let failure_idx = initial
        .iter()
        .position(|event| event.event_type == "tool_call_failed")
        .unwrap();
    for index in [failure_idx, initial.len() - 1] {
        for mismatch in 0..7 {
            let mut events = initial.clone();
            let event = &mut events[index];
            match mismatch {
                0 => event.project_id = Some("foreign-project".into()),
                1 => event.goal_id = None,
                2 => event.task_run_id = Some("foreign-task".into()),
                3 => event.task_run_id = None,
                4 => event.attempt_id = None,
                5 => event.loop_run_id = Some("foreign-loop".into()),
                _ => event.loop_run_id = None,
            }
            assert_eq!(
                reflect(&events),
                Err(ReflectionSummaryError::InvalidEventIdentity)
            );
        }
    }
}

#[test]
fn unrelated_loop_and_unrecognized_tail_are_ignored() {
    let mut events = failed_run_events();
    let expected = reflect(&events).unwrap();
    let next = events.last().unwrap().sequence_no.unwrap() + 1;
    let mut foreign = event(&events, "tool_call_failed").clone();
    foreign.sequence_no = Some(next);
    foreign.loop_run_id = Some("another-loop".into());
    foreign.aggregate_id = "another-loop".into();
    foreign.correlation_id = "another-loop".into();
    events.push(foreign);

    let mut unrelated = event(&events, "model_action_verified").clone();
    unrelated.event_type = "verification_completed".into();
    unrelated.sequence_no = Some(next + 1);
    events.push(unrelated);
    assert_eq!(reflect(&events).unwrap(), expected);
}

#[test]
fn missing_zero_duplicate_and_post_terminal_sequences_fail_closed() {
    let initial = failed_run_events();
    let terminal = initial.last().unwrap();
    let terminal_sequence = terminal.sequence_no.unwrap();
    for invalid in [None, Some(0)] {
        let mut events = initial.clone();
        events.last_mut().unwrap().sequence_no = invalid;
        assert_eq!(
            reflect(&events),
            Err(ReflectionSummaryError::InvalidSequence)
        );
    }

    let mut events = initial.clone();
    let mut duplicate = events[0].clone();
    duplicate.sequence_no = Some(terminal_sequence);
    events.push(duplicate);
    assert_eq!(
        reflect(&events),
        Err(ReflectionSummaryError::DuplicateSequence)
    );

    for kind in ["tool_call_failed", "model_action_verified"] {
        let mut late = event(&initial, kind).clone();
        late.event_id = format!("late-{}", late.event_type);
        late.sequence_no = Some(terminal_sequence + 1);
        let mut events = initial.clone();
        events.push(late);
        assert_eq!(
            reflect(&events),
            Err(ReflectionSummaryError::EvidenceAfterTerminal)
        );
    }
}

#[test]
fn scoped_schema_and_global_sequence_gaps_fail_closed() {
    let mut unsupported = failed_run_events();
    unsupported.last_mut().unwrap().schema_version = 2;
    assert_eq!(
        reflect(&unsupported),
        Err(ReflectionSummaryError::UnsupportedSchema)
    );

    let mut gap = failed_run_events();
    for event in gap.iter_mut().skip(1) {
        event.sequence_no = Some(event.sequence_no.unwrap() + 1);
    }
    assert_eq!(reflect(&gap), Err(ReflectionSummaryError::SequenceGap));
}

#[test]
fn failed_terminal_requires_the_production_status_field() {
    let mut events = failed_run_events();
    for payload in [json!({}), json!({"status": "completed"})] {
        events.last_mut().unwrap().payload = payload;
        assert_eq!(
            reflect(&events),
            Err(ReflectionSummaryError::InvalidTerminalStatus)
        );
    }
}

#[test]
fn serialization_ignores_payload_prose_and_raw_event_ids() {
    let mut events = failed_run_events();
    let expected = reflect(&events).unwrap().unwrap();
    let marker = "MALICIOUS_PRIVATE_BODY_DO_NOT_COPY";
    for event in &mut events {
        event.event_id = format!("{marker}\n<untrusted>");
        event.payload["summary"] = json!(marker);
        event.payload["error"] = json!({"private": marker});
        event.payload["failure_category"] = json!("network");
    }
    let summary = reflect(&events).unwrap().unwrap();
    assert_eq!(summary, expected);
    let encoded = serde_json::to_string(&summary).unwrap();
    assert!(!encoded.contains(marker));
    assert!(!encoded.contains("event_id"));
}

#[test]
fn emitted_identity_strings_are_bounded_and_safe() {
    let mut events = failed_run_events();
    let long_id = "a".repeat(129);
    for bad in ["", "unsafe/path", "unsafe\ntext", long_id.as_str()] {
        let scope = ReflectionScope {
            project_id: bad,
            ..SCOPE
        };
        assert_eq!(
            build_failure_reflection_summary(&events, scope),
            Err(ReflectionSummaryError::InvalidRequestedIdentity)
        );
    }

    let mut with_bad_attempt = events.clone();
    with_bad_attempt.last_mut().unwrap().attempt_id = Some("a".repeat(193));
    assert_eq!(
        reflect(&with_bad_attempt),
        Err(ReflectionSummaryError::InvalidEventIdentity)
    );

    // A valid-looking identifier is still rejected when it disagrees with scope.
    events.last_mut().unwrap().goal_id = Some("foreign-goal".into());
    assert_eq!(
        reflect(&events),
        Err(ReflectionSummaryError::InvalidEventIdentity)
    );
}
