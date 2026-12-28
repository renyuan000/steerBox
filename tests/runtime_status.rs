use chrono::{Duration, Utc};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use steerbox::approval_contract::{ApprovalRecord, ApprovalRequest, ApprovalScope, ApprovalStatus};
use steerbox::audit_store::append_jsonl;
use steerbox::domain::{
    AttemptStatus, EventEnvelope, LoopBudget, LoopStatus, PlanExecutionStage, TaskRunStatus,
};
use steerbox::event_log::EventLog;
use steerbox::runtime_config::RuntimeConfig;
use steerbox::runtime_status::{RuntimeStatus, RuntimeStatusError, RUNTIME_STATUS_SCHEMA_VERSION};
use steerbox::user_command_inbox::{CommandKind, CommandStatus, UserCommand, UserCommandInbox};

const PROJECT: &str = "project-status";
const GOAL: &str = "goal-1";
const LOOP: &str = "loop-1";
const TASK_RUN: &str = "task-run-1";
const TASK_ID: &str = "task-1";
const ACTOR_MARKER: &str = "ACTOR-REF-SECRET-MARKER";
const COMMAND_PAYLOAD_MARKER: &str = "COMMAND-PAYLOAD-SECRET-MARKER";
const APPROVAL_SUMMARY_MARKER: &str = "APPROVAL-SUMMARY-SECRET-MARKER";
const APPROVAL_CAPABILITY_MARKER: &str = "APPROVAL-CAPABILITY-SECRET-MARKER";
const LEDGER_MARKER: &str = "LEDGER-CONTENT-SECRET-MARKER";

fn config(root: &tempfile::TempDir) -> RuntimeConfig {
    RuntimeConfig {
        schema_version: 1,
        project_ref: PROJECT.into(),
        data_root: root.path().to_owned(),
        reported_token_limit: None,
        model_profiles: vec![],
    }
}

fn event(
    sequence: u64,
    event_type: &str,
    aggregate_type: &str,
    aggregate_id: &str,
    payload: Value,
) -> EventEnvelope {
    let mut event = EventEnvelope::new(
        aggregate_type,
        format!("evt-{sequence}-{event_type}"),
        event_type,
        aggregate_id,
        "corr-status",
        payload,
    )
    .expect("fixture event");
    event.schema_version = 1;
    event.sequence_no = Some(sequence);
    event.occurred_at = format!("2026-01-01T00:00:{sequence:02}Z");
    event.recorded_at = event.occurred_at.clone();
    event.project_id = Some(PROJECT.into());
    event.goal_id = Some(GOAL.into());
    event.task_id = Some(TASK_ID.into());
    event.task_run_id = Some(TASK_RUN.into());
    event.loop_run_id = Some(LOOP.into());
    event
}

fn fixture_events() -> Vec<EventEnvelope> {
    let budget = LoopBudget::new(10, 5, 4, 2, 3, 2, 2, 2);
    let mut events = vec![
        event(
            1,
            "task_run_started",
            "task_run",
            TASK_RUN,
            json!({"budget": budget, "worker_id": "worker", "workspace_ref": "workspace"}),
        ),
        event(
            2,
            "loop_started",
            "loop_run",
            LOOP,
            json!({"status": "running"}),
        ),
        event(
            3,
            "attempt_started",
            "task_run",
            TASK_RUN,
            json!({"reason": "initial"}),
        ),
        event(4, "task_run_heartbeat", "task_run", TASK_RUN, json!({})),
        event(
            5,
            "plan_execution_started",
            "loop_run",
            LOOP,
            json!({
                "plan_id": "plan-1",
                "plan_revision": 1,
                "goal_revision": 1,
                "stage": "planning",
            }),
        ),
        event(
            6,
            "plan_execution_stage_changed",
            "loop_run",
            LOOP,
            json!({
                "plan_id": "plan-1",
                "plan_revision": 1,
                "goal_revision": 1,
                "from_stage": "planning",
                "to_stage": "executing",
                "object_version": 2,
            }),
        ),
        event(
            7,
            "plan_execution_stage_changed",
            "loop_run",
            LOOP,
            json!({
                "plan_id": "plan-1",
                "plan_revision": 1,
                "goal_revision": 1,
                "from_stage": "executing",
                "to_stage": "verifying",
                "object_version": 3,
            }),
        ),
        event(
            8,
            "plan_execution_completed",
            "loop_run",
            LOOP,
            json!({
                "plan_id": "plan-1",
                "plan_revision": 1,
                "goal_revision": 1,
                "from_stage": "verifying",
                "to_stage": "completed",
                "object_version": 4,
                "verification_sequence": 7,
            }),
        ),
        event(
            9,
            "attempt_finished",
            "task_run",
            TASK_RUN,
            json!({
                "status": "succeeded",
                "verification_status": "passed",
                "artifact_refs": [],
                "evidence_refs": ["check"],
            }),
        ),
        event(10, "task_run_succeeded", "task_run", TASK_RUN, json!({})),
        event(
            11,
            "loop_completed",
            "loop_run",
            LOOP,
            json!({"status": "completed"}),
        ),
    ];
    for index in [2, 3, 4, 5, 6, 7, 8, 9] {
        events[index].attempt_id = Some("attempt-1".into());
    }
    events
}

fn seed_events(config: &RuntimeConfig, events: Vec<EventEnvelope>) {
    let mut log = EventLog::open(config.events_path()).expect("open fixture log");
    for mut event in events {
        event.sequence_no = None;
        log.append(event).expect("append fixture event");
    }
}

fn loop_events(
    loop_run_id: &str,
    task_run_id: &str,
    task_id: &str,
    goal_id: &str,
) -> Vec<EventEnvelope> {
    let mut events = fixture_events();
    for (index, event) in events.iter_mut().enumerate() {
        event.event_id = format!("{loop_run_id}:{index}");
        event.loop_run_id = Some(loop_run_id.into());
        event.goal_id = Some(goal_id.into());
        event.task_id = Some(task_id.into());
        event.task_run_id = Some(task_run_id.into());
        if event.aggregate_type == "task_run" {
            event.aggregate_id = task_run_id.into();
        } else if event.aggregate_type == "loop_run" {
            event.aggregate_id = loop_run_id.into();
        }
    }
    events
}

fn command(
    command_id: &str,
    project_id: &str,
    loop_run_id: &str,
    kind: CommandKind,
    requested_at: &str,
) -> UserCommand {
    let mut command = UserCommand::new(
        command_id,
        ACTOR_MARKER,
        project_id,
        GOAL,
        TASK_RUN,
        loop_run_id,
        kind,
        command_id,
        json!({"note": COMMAND_PAYLOAD_MARKER}),
    )
    .expect("fixture command");
    command.requested_at = requested_at.into();
    command
}

fn snapshot(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    fn visit(root: &Path, directory: &Path, files: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
        for entry in fs::read_dir(directory).expect("read snapshot directory") {
            let entry = entry.expect("read snapshot entry");
            let path = entry.path();
            let relative = path
                .strip_prefix(root)
                .expect("snapshot path below root")
                .to_owned();
            if path.is_dir() {
                files.insert(relative, None);
                visit(root, &path, files);
            } else {
                files.insert(relative, Some(fs::read(&path).expect("read snapshot file")));
            }
        }
    }
    let mut files = BTreeMap::new();
    visit(root, root, &mut files);
    files
}

fn approval_request(
    request_id: &str,
    project_id: &str,
    task_run_id: &str,
    created_at: chrono::DateTime<Utc>,
    expires_at: chrono::DateTime<Utc>,
) -> ApprovalRequest {
    ApprovalRequest::at(
        request_id,
        project_id,
        "session-status",
        task_run_id,
        "tool-status",
        APPROVAL_CAPABILITY_MARKER,
        "metadata_only",
        APPROVAL_SUMMARY_MARKER,
        created_at,
        expires_at,
    )
    .expect("fixture approval request")
}

fn pending(request: ApprovalRequest) -> ApprovalRecord {
    ApprovalRecord {
        request,
        status: ApprovalStatus::Pending,
        scope: None,
        resolved_at: None,
    }
}

fn append_approval(config: &RuntimeConfig, record: &ApprovalRecord) {
    append_jsonl(config.approvals_path(), record).expect("append fixture approval");
}

#[test]
fn captures_loop_task_and_plan_fields() {
    let root = tempfile::tempdir().unwrap();
    let config = config(&root);
    let events = fixture_events();
    let expected_through = events.last().and_then(|event| event.sequence_no);
    let expected_count = events.len();
    seed_events(&config, events);

    let status = RuntimeStatus::capture(&config, None).unwrap();
    assert_eq!(status.schema_version, RUNTIME_STATUS_SCHEMA_VERSION);
    assert_eq!(status.schema_version, 1);
    assert_eq!(status.project_id, PROJECT);
    assert_eq!(status.captured_through_sequence, expected_through);
    assert_eq!(status.loops.len(), 1);

    let loop_status = &status.loops[0];
    assert_eq!(loop_status.loop_run_id, LOOP);
    assert_eq!(loop_status.goal_id, GOAL);
    assert_eq!(loop_status.task_run_id, TASK_RUN);
    assert_eq!(loop_status.status, LoopStatus::Completed);
    assert_eq!(loop_status.started_at, "2026-01-01T00:00:02Z");
    assert_eq!(
        loop_status.finished_at.as_deref(),
        Some("2026-01-01T00:00:11Z")
    );
    assert_eq!(loop_status.event_count, expected_count);

    let task = loop_status.task.as_ref().expect("task projection");
    assert_eq!(task.task_run_id, TASK_RUN);
    assert_eq!(task.task_id, TASK_ID);
    assert_eq!(task.status, TaskRunStatus::Succeeded);
    assert_eq!(task.current_attempt_id.as_deref(), Some("attempt-1"));
    assert_eq!(task.current_attempt_status, Some(AttemptStatus::Succeeded));
    assert_eq!(task.attempts_count, 1);
    assert_eq!(task.goal_revisions_used, 0);
    assert!(task.object_version > 0);
    assert_eq!(task.heartbeat_at.as_deref(), Some("2026-01-01T00:00:04Z"));
    assert_eq!(task.started_at, "2026-01-01T00:00:01Z");
    assert_eq!(task.finished_at.as_deref(), Some("2026-01-01T00:00:10Z"));

    let plan = loop_status.plan.as_ref().expect("plan projection");
    assert_eq!(plan.plan_id, "plan-1");
    assert_eq!(plan.plan_revision, 1);
    assert_eq!(plan.goal_revision, 1);
    assert_eq!(plan.stage, PlanExecutionStage::Completed);
    assert_eq!(plan.object_version, 4);
    assert_eq!(plan.terminal_sequence, Some(8));
    assert_eq!(plan.verification_sequence, Some(7));
}

#[test]
fn commands_keep_only_latest_active_project_rows_and_apply_loop_filter() {
    let root = tempfile::tempdir().unwrap();
    let config = config(&root);
    seed_events(&config, fixture_events());
    let inbox = UserCommandInbox::open(config.commands_path());

    inbox
        .submit(command(
            "cmd-classified",
            PROJECT,
            LOOP,
            CommandKind::Resume,
            "2026-01-01T00:00:01Z",
        ))
        .unwrap();
    inbox
        .update_status("cmd-classified", CommandStatus::Classified)
        .unwrap();

    inbox
        .submit(command(
            "cmd-dup",
            PROJECT,
            LOOP,
            CommandKind::Steer,
            "2026-01-01T00:00:02Z",
        ))
        .unwrap();
    inbox
        .update_status("cmd-dup", CommandStatus::WaitingHuman)
        .unwrap();

    inbox
        .submit(command(
            "cmd-pending",
            PROJECT,
            LOOP,
            CommandKind::Pause,
            "2026-01-01T00:00:04Z",
        ))
        .unwrap();
    inbox
        .submit(command(
            "cmd-waiting",
            PROJECT,
            LOOP,
            CommandKind::Cancel,
            "2026-01-01T00:00:04Z",
        ))
        .unwrap();
    inbox
        .update_status("cmd-waiting", CommandStatus::WaitingHuman)
        .unwrap();

    inbox
        .submit(command(
            "cmd-other-loop",
            PROJECT,
            "loop-2",
            CommandKind::Pause,
            "2026-01-01T00:00:05Z",
        ))
        .unwrap();
    inbox
        .submit(command(
            "cmd-other-project",
            "other-project",
            LOOP,
            CommandKind::Pause,
            "2026-01-01T00:00:06Z",
        ))
        .unwrap();
    inbox
        .submit(command(
            "cmd-applied",
            PROJECT,
            LOOP,
            CommandKind::Pause,
            "2026-01-01T00:00:07Z",
        ))
        .unwrap();
    inbox
        .update_status("cmd-applied", CommandStatus::Applied)
        .unwrap();
    inbox
        .submit(command(
            "cmd-rejected",
            PROJECT,
            LOOP,
            CommandKind::Pause,
            "2026-01-01T00:00:08Z",
        ))
        .unwrap();
    inbox
        .update_status("cmd-rejected", CommandStatus::Rejected)
        .unwrap();

    let raw_commands = fs::read_to_string(config.commands_path()).unwrap();
    assert!(raw_commands.contains(ACTOR_MARKER));
    assert!(raw_commands.contains(COMMAND_PAYLOAD_MARKER));

    let status = RuntimeStatus::capture(&config, None).unwrap();
    let ids: Vec<_> = status
        .commands
        .iter()
        .map(|entry| entry.command_id.as_str())
        .collect();
    assert_eq!(
        ids,
        [
            "cmd-classified",
            "cmd-dup",
            "cmd-pending",
            "cmd-waiting",
            "cmd-other-loop"
        ]
    );
    let statuses: Vec<_> = status.commands.iter().map(|entry| entry.status).collect();
    assert_eq!(
        statuses,
        [
            CommandStatus::Classified,
            CommandStatus::WaitingHuman,
            CommandStatus::Pending,
            CommandStatus::WaitingHuman,
            CommandStatus::Pending,
        ]
    );
    for entry in &status.commands {
        assert_eq!(entry.task_run_id, TASK_RUN);
        assert!(!entry.updated_at.is_empty());
    }

    let filtered = RuntimeStatus::capture(&config, Some(LOOP)).unwrap();
    let filtered_ids: Vec<_> = filtered
        .commands
        .iter()
        .map(|entry| entry.command_id.as_str())
        .collect();
    assert_eq!(
        filtered_ids,
        ["cmd-classified", "cmd-dup", "cmd-pending", "cmd-waiting"]
    );

    let serialized = serde_json::to_string(&status).unwrap();
    assert!(!serialized.contains(ACTOR_MARKER));
    assert!(!serialized.contains(COMMAND_PAYLOAD_MARKER));
    assert!(!serialized.contains("\"actor_ref\""));
    assert!(!serialized.contains("\"payload\""));
}

#[test]
fn approvals_keep_only_effective_pending_and_approved_rows() {
    let root = tempfile::tempdir().unwrap();
    let config = config(&root);
    seed_events(&config, fixture_events());
    let now = Utc::now();
    let base = now - Duration::hours(2);
    let future = now + Duration::hours(1);
    let past = now - Duration::minutes(5);

    let pending_request = approval_request(
        "appr-pending",
        PROJECT,
        TASK_RUN,
        base + Duration::minutes(1),
        future,
    );
    append_approval(&config, &pending(pending_request));

    let approved_request = approval_request(
        "appr-approved",
        PROJECT,
        TASK_RUN,
        base + Duration::minutes(2),
        future,
    );
    let resolved_at = approved_request.created_at + Duration::minutes(1);
    append_approval(&config, &pending(approved_request.clone()));
    append_approval(
        &config,
        &ApprovalRecord {
            request: approved_request,
            status: ApprovalStatus::Approved,
            scope: Some(ApprovalScope::Task),
            resolved_at: Some(resolved_at),
        },
    );

    let pending_expired = approval_request(
        "appr-pending-expired",
        PROJECT,
        TASK_RUN,
        base + Duration::minutes(3),
        past,
    );
    append_approval(&config, &pending(pending_expired));

    let approved_expired = approval_request(
        "appr-approved-expired",
        PROJECT,
        TASK_RUN,
        base + Duration::minutes(4),
        past,
    );
    let approved_expired_resolved = approved_expired.created_at + Duration::minutes(1);
    append_approval(&config, &pending(approved_expired.clone()));
    append_approval(
        &config,
        &ApprovalRecord {
            request: approved_expired,
            status: ApprovalStatus::Approved,
            scope: Some(ApprovalScope::Once),
            resolved_at: Some(approved_expired_resolved),
        },
    );

    let expired_request = approval_request(
        "appr-expired",
        PROJECT,
        TASK_RUN,
        base + Duration::minutes(5),
        future,
    );
    append_approval(&config, &pending(expired_request.clone()));
    append_approval(
        &config,
        &ApprovalRecord {
            request: expired_request,
            status: ApprovalStatus::Expired,
            scope: None,
            resolved_at: None,
        },
    );

    let consumed_request = approval_request(
        "appr-consumed",
        PROJECT,
        TASK_RUN,
        base + Duration::minutes(6),
        future,
    );
    let consumed_resolved = consumed_request.created_at + Duration::minutes(1);
    append_approval(&config, &pending(consumed_request.clone()));
    append_approval(
        &config,
        &ApprovalRecord {
            request: consumed_request.clone(),
            status: ApprovalStatus::Approved,
            scope: Some(ApprovalScope::Once),
            resolved_at: Some(consumed_resolved),
        },
    );
    append_approval(
        &config,
        &ApprovalRecord {
            request: consumed_request,
            status: ApprovalStatus::Consumed,
            scope: Some(ApprovalScope::Once),
            resolved_at: Some(consumed_resolved),
        },
    );

    let rejected_request = approval_request(
        "appr-rejected",
        PROJECT,
        TASK_RUN,
        base + Duration::minutes(7),
        future,
    );
    let rejected_resolved = rejected_request.created_at + Duration::minutes(1);
    append_approval(&config, &pending(rejected_request.clone()));
    append_approval(
        &config,
        &ApprovalRecord {
            request: rejected_request,
            status: ApprovalStatus::Rejected,
            scope: None,
            resolved_at: Some(rejected_resolved),
        },
    );

    let other_project = approval_request(
        "appr-other-project",
        "other-project",
        TASK_RUN,
        base + Duration::minutes(8),
        future,
    );
    append_approval(&config, &pending(other_project));

    let future_created = approval_request(
        "appr-future-created",
        PROJECT,
        TASK_RUN,
        now + Duration::minutes(10),
        now + Duration::minutes(20),
    );
    append_approval(&config, &pending(future_created));

    let future_resolved_request = approval_request(
        "appr-future-resolved",
        PROJECT,
        TASK_RUN,
        base + Duration::minutes(11),
        future,
    );
    append_approval(&config, &pending(future_resolved_request.clone()));
    append_approval(
        &config,
        &ApprovalRecord {
            request: future_resolved_request,
            status: ApprovalStatus::Approved,
            scope: Some(ApprovalScope::Task),
            resolved_at: Some(now + Duration::minutes(10)),
        },
    );

    let other_task = approval_request(
        "appr-other-task",
        PROJECT,
        "other-task",
        base + Duration::minutes(9),
        future,
    );
    append_approval(&config, &pending(other_task));

    let raw_approvals = fs::read_to_string(config.approvals_path()).unwrap();
    assert!(raw_approvals.contains(APPROVAL_SUMMARY_MARKER));
    assert!(raw_approvals.contains(APPROVAL_CAPABILITY_MARKER));

    let status = RuntimeStatus::capture(&config, None).unwrap();
    let ids: Vec<_> = status
        .approvals
        .iter()
        .map(|entry| entry.request_id.as_str())
        .collect();
    assert_eq!(ids, ["appr-pending", "appr-approved", "appr-other-task"]);
    let statuses: Vec<_> = status.approvals.iter().map(|entry| entry.status).collect();
    assert_eq!(
        statuses,
        [
            ApprovalStatus::Pending,
            ApprovalStatus::Approved,
            ApprovalStatus::Pending
        ]
    );
    assert_eq!(status.approvals[1].scope, Some(ApprovalScope::Task));
    assert_eq!(
        status.approvals[1].resolved_at,
        Some(status.approvals[1].created_at + Duration::minutes(1))
    );
    for entry in &status.approvals {
        assert_eq!(entry.tool_id, "tool-status");
        assert!(entry.expires_at > status.captured_at);
    }

    let filtered = RuntimeStatus::capture(&config, Some(LOOP)).unwrap();
    let filtered_ids: Vec<_> = filtered
        .approvals
        .iter()
        .map(|entry| entry.request_id.as_str())
        .collect();
    assert_eq!(filtered_ids, ["appr-pending", "appr-approved"]);

    let serialized = serde_json::to_string(&status).unwrap();
    assert!(!serialized.contains(APPROVAL_SUMMARY_MARKER));
    assert!(!serialized.contains(APPROVAL_CAPABILITY_MARKER));
    assert!(!serialized.contains("\"summary\""));
    assert!(!serialized.contains("\"capability\""));
}

#[test]
fn loops_from_another_or_missing_project_are_rejected() {
    {
        let root = tempfile::tempdir().unwrap();
        let config = config(&root);
        let mut events = fixture_events();
        for event in &mut events {
            event.project_id = Some("other-project-secret-marker".into());
        }
        seed_events(&config, events);
        let error = RuntimeStatus::capture(&config, None).unwrap_err();
        assert!(matches!(error, RuntimeStatusError::ProjectMismatch));
        let display = error.to_string();
        assert!(!display.contains("other-project-secret-marker"));
    }

    {
        let root = tempfile::tempdir().unwrap();
        let config = config(&root);
        let mut events = fixture_events();
        for event in &mut events {
            event.project_id = None;
        }
        seed_events(&config, events);
        let error = RuntimeStatus::capture(&config, None).unwrap_err();
        assert!(matches!(error, RuntimeStatusError::ProjectMismatch));
        assert!(!error.to_string().contains(PROJECT));
    }
}

#[test]
fn loop_filter_selects_only_one_loop_in_every_section() {
    let root = tempfile::tempdir().unwrap();
    let config = config(&root);
    let mut events = fixture_events();
    events.extend(loop_events("loop-2", "task-run-2", "task-2", "goal-2"));
    seed_events(&config, events);

    let inbox = UserCommandInbox::open(config.commands_path());
    inbox
        .submit(command(
            "cmd-loop-1",
            PROJECT,
            LOOP,
            CommandKind::Pause,
            "2026-01-01T00:00:01Z",
        ))
        .unwrap();
    inbox
        .submit(command(
            "cmd-loop-2",
            PROJECT,
            "loop-2",
            CommandKind::Resume,
            "2026-01-01T00:00:02Z",
        ))
        .unwrap();

    let now = Utc::now();
    let created = now - Duration::minutes(10);
    let expires = now + Duration::hours(1);
    append_approval(
        &config,
        &pending(approval_request(
            "appr-loop-1",
            PROJECT,
            TASK_RUN,
            created,
            expires,
        )),
    );
    append_approval(
        &config,
        &pending(approval_request(
            "appr-loop-2",
            PROJECT,
            "task-run-2",
            created + Duration::minutes(1),
            expires,
        )),
    );

    let all = RuntimeStatus::capture(&config, None).unwrap();
    let loops: Vec<_> = all
        .loops
        .iter()
        .map(|entry| entry.loop_run_id.as_str())
        .collect();
    assert_eq!(loops, ["loop-1", "loop-2"]);
    let commands: Vec<_> = all
        .commands
        .iter()
        .map(|entry| entry.command_id.as_str())
        .collect();
    assert_eq!(commands, ["cmd-loop-1", "cmd-loop-2"]);
    let approvals: Vec<_> = all
        .approvals
        .iter()
        .map(|entry| entry.request_id.as_str())
        .collect();
    assert_eq!(approvals, ["appr-loop-1", "appr-loop-2"]);

    for (loop_run_id, command_id, request_id) in [
        ("loop-1", "cmd-loop-1", "appr-loop-1"),
        ("loop-2", "cmd-loop-2", "appr-loop-2"),
    ] {
        let filtered = RuntimeStatus::capture(&config, Some(loop_run_id)).unwrap();
        assert_eq!(filtered.loops.len(), 1);
        assert_eq!(filtered.loops[0].loop_run_id, loop_run_id);
        assert_eq!(filtered.commands.len(), 1);
        assert_eq!(filtered.commands[0].command_id, command_id);
        assert_eq!(filtered.approvals.len(), 1);
        assert_eq!(filtered.approvals[0].request_id, request_id);
    }
}

#[test]
fn approved_without_resolved_at_is_not_reported() {
    let root = tempfile::tempdir().unwrap();
    let config = config(&root);
    seed_events(&config, fixture_events());
    let now = Utc::now();
    let request = approval_request(
        "appr-missing-resolved",
        PROJECT,
        TASK_RUN,
        now - Duration::minutes(10),
        now + Duration::minutes(10),
    );
    append_approval(&config, &pending(request.clone()));
    append_approval(
        &config,
        &ApprovalRecord {
            request,
            status: ApprovalStatus::Approved,
            scope: Some(ApprovalScope::Task),
            resolved_at: None,
        },
    );
    let before = fs::read(config.approvals_path()).unwrap();
    let error = RuntimeStatus::capture(&config, None).unwrap_err();
    assert!(matches!(error, RuntimeStatusError::Approvals(_)));
    assert!(!error.to_string().contains("appr-missing-resolved"));
    assert_eq!(fs::read(config.approvals_path()).unwrap(), before);
}

#[test]
fn corrupt_ledgers_do_not_echo_markers_and_cli_stderr_is_redacted() {
    let corrupt = format!("\"{LEDGER_MARKER}\"\n");
    for kind in ["events", "commands", "approvals"] {
        let root = tempfile::tempdir().unwrap();
        let config = config(&root);
        if kind != "events" {
            seed_events(&config, fixture_events());
        }
        let path = match kind {
            "events" => {
                fs::create_dir_all(config.events_path().parent().unwrap()).unwrap();
                config.events_path()
            }
            "commands" => config.commands_path(),
            _ => config.approvals_path(),
        };
        fs::write(&path, &corrupt).unwrap();
        let before = fs::read(&path).unwrap();
        let error = RuntimeStatus::capture(&config, None).unwrap_err();
        assert!(
            !error.to_string().contains(LEDGER_MARKER),
            "{kind} display leaked marker: {error}"
        );
        assert!(std::error::Error::source(&error).is_some());
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    for kind in ["events", "commands", "approvals"] {
        let (_root, config, config_path) = cli_config(&format!("corrupt-{kind}"));
        if kind != "events" {
            let mut events = fixture_events();
            for event in &mut events {
                event.project_id = Some(config.project_ref.clone());
            }
            seed_events(&config, events);
        }
        let path = match kind {
            "events" => {
                fs::create_dir_all(config.events_path().parent().unwrap()).unwrap();
                config.events_path()
            }
            "commands" => config.commands_path(),
            _ => config.approvals_path(),
        };
        fs::write(&path, &corrupt).unwrap();
        let before = fs::read(&path).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_steerbox"))
            .arg("status")
            .arg(&config_path)
            .output()
            .unwrap();
        assert!(!output.status.success(), "{kind} unexpectedly succeeded");
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("steerbox:"));
        assert!(
            !stderr.contains(LEDGER_MARKER),
            "{kind} stderr leaked marker: {stderr}"
        );
        assert_eq!(fs::read(&path).unwrap(), before);
    }
}

#[test]
fn capture_does_not_create_or_modify_project_files() {
    let root = tempfile::tempdir().unwrap();
    let config = config(&root);
    seed_events(&config, fixture_events());
    assert!(!config.commands_path().exists());
    assert!(!config.approvals_path().exists());

    let before = snapshot(root.path());
    let status = RuntimeStatus::capture(&config, None).unwrap();
    assert!(status.commands.is_empty());
    assert!(status.approvals.is_empty());
    assert_eq!(snapshot(root.path()), before);
    assert!(!config.commands_path().exists());
    assert!(!config.approvals_path().exists());

    let inbox = UserCommandInbox::open(config.commands_path());
    inbox
        .submit(command(
            "cmd-existing",
            PROJECT,
            LOOP,
            CommandKind::Pause,
            "2026-01-01T00:00:01Z",
        ))
        .unwrap();
    let now = Utc::now();
    let request = approval_request(
        "appr-existing",
        PROJECT,
        TASK_RUN,
        now - Duration::minutes(1),
        now + Duration::minutes(10),
    );
    append_approval(&config, &pending(request));
    let before = snapshot(root.path());
    let status = RuntimeStatus::capture(&config, None).unwrap();
    assert_eq!(status.commands.len(), 1);
    assert_eq!(status.approvals.len(), 1);
    assert_eq!(snapshot(root.path()), before);
}

#[test]
fn missing_event_log_is_an_error_and_creates_nothing() {
    {
        let root = tempfile::tempdir().unwrap();
        let config = config(&root);
        let before = snapshot(root.path());
        let error = RuntimeStatus::capture(&config, None).unwrap_err();
        assert!(matches!(error, RuntimeStatusError::EventLog(_)));
        assert_eq!(snapshot(root.path()), before);
        assert!(!config.events_path().exists());
        assert!(!config.events_path().parent().unwrap().exists());
    }

    {
        let root = tempfile::tempdir().unwrap();
        let config = config(&root);
        fs::create_dir_all(config.events_path().parent().unwrap()).unwrap();
        let before = snapshot(root.path());
        let error = RuntimeStatus::capture(&config, None).unwrap_err();
        assert!(matches!(error, RuntimeStatusError::EventLog(_)));
        assert_eq!(snapshot(root.path()), before);
        assert!(!config.events_path().exists());
    }
}

#[test]
fn existing_empty_event_log_is_a_valid_empty_snapshot() {
    let root = tempfile::tempdir().unwrap();
    let config = config(&root);
    fs::create_dir_all(config.events_path().parent().unwrap()).unwrap();
    fs::write(config.events_path(), "").unwrap();
    let before = snapshot(root.path());

    let status = RuntimeStatus::capture(&config, None).unwrap();
    assert_eq!(status.schema_version, 1);
    assert_eq!(status.project_id, PROJECT);
    assert_eq!(status.captured_through_sequence, None);
    assert!(status.loops.is_empty());
    assert!(status.commands.is_empty());
    assert!(status.approvals.is_empty());
    assert_eq!(snapshot(root.path()), before);
    assert!(!config.commands_path().exists());
    assert!(!config.approvals_path().exists());
}

#[test]
fn unknown_loop_is_an_error() {
    let root = tempfile::tempdir().unwrap();
    let config = config(&root);
    seed_events(&config, fixture_events());

    let error = RuntimeStatus::capture(&config, Some("missing-loop")).unwrap_err();
    assert!(
        matches!(error, RuntimeStatusError::UnknownLoop(loop_run_id) if loop_run_id == "missing-loop")
    );
}

#[test]
fn illegal_plan_history_is_an_error_not_a_missing_plan() {
    let root = tempfile::tempdir().unwrap();
    let config = config(&root);
    let mut events = fixture_events();
    events[5].payload["from_stage"] = json!("verifying");
    seed_events(&config, events);

    let error = RuntimeStatus::capture(&config, None).unwrap_err();
    assert!(matches!(error, RuntimeStatusError::Plan(_)));
}

#[test]
fn corrupt_sources_are_errors_and_are_not_repaired() {
    {
        let root = tempfile::tempdir().unwrap();
        let config = config(&root);
        fs::create_dir_all(config.events_path().parent().unwrap()).unwrap();
        fs::write(config.events_path(), "not-json\n").unwrap();
        let before = fs::read(config.events_path()).unwrap();
        assert!(RuntimeStatus::capture(&config, None).is_err());
        assert_eq!(fs::read(config.events_path()).unwrap(), before);
    }

    {
        let root = tempfile::tempdir().unwrap();
        let config = config(&root);
        seed_events(&config, fixture_events());
        fs::write(config.commands_path(), "not-json\n").unwrap();
        let before = fs::read(config.commands_path()).unwrap();
        assert!(RuntimeStatus::capture(&config, None).is_err());
        assert_eq!(fs::read(config.commands_path()).unwrap(), before);
    }

    {
        let root = tempfile::tempdir().unwrap();
        let config = config(&root);
        seed_events(&config, fixture_events());
        fs::write(config.approvals_path(), "not-json\n").unwrap();
        let before = fs::read(config.approvals_path()).unwrap();
        assert!(RuntimeStatus::capture(&config, None).is_err());
        assert_eq!(fs::read(config.approvals_path()).unwrap(), before);
    }
}

fn cli_config(label: &str) -> (tempfile::TempDir, RuntimeConfig, PathBuf) {
    fs::create_dir_all("/temp/steerbox").unwrap();
    let root = tempfile::Builder::new()
        .prefix(&format!("runtime-status-{label}-"))
        .tempdir_in("/temp/steerbox")
        .unwrap();
    let project_ref = root
        .path()
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let config = RuntimeConfig {
        schema_version: 1,
        project_ref: project_ref.clone(),
        data_root: root.path().to_owned(),
        reported_token_limit: None,
        model_profiles: vec![],
    };
    let config_path = root.path().join("config.json");
    fs::write(&config_path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
    (root, config, config_path)
}

#[test]
fn cli_status_outputs_parseable_normal_and_filtered_json() {
    let (_root, config, config_path) = cli_config("normal");
    let mut events = fixture_events();
    events.extend(loop_events("loop-2", "task-run-2", "task-2", "goal-2"));
    for event in &mut events {
        event.project_id = Some(config.project_ref.clone());
    }
    let expected_through = events.len() as u64;
    seed_events(&config, events);
    let inbox = UserCommandInbox::open(config.commands_path());
    inbox
        .submit(command(
            "cmd-loop",
            &config.project_ref,
            LOOP,
            CommandKind::Pause,
            "2026-01-01T00:00:01Z",
        ))
        .unwrap();
    inbox
        .submit(command(
            "cmd-other",
            &config.project_ref,
            "loop-2",
            CommandKind::Pause,
            "2026-01-01T00:00:02Z",
        ))
        .unwrap();
    let now = Utc::now();
    let created = now - Duration::minutes(10);
    let expires = now + Duration::hours(1);
    append_approval(
        &config,
        &pending(approval_request(
            "appr-loop-1",
            &config.project_ref,
            TASK_RUN,
            created,
            expires,
        )),
    );
    append_approval(
        &config,
        &pending(approval_request(
            "appr-loop-2",
            &config.project_ref,
            "task-run-2",
            created + Duration::minutes(1),
            expires,
        )),
    );

    let normal = Command::new(env!("CARGO_BIN_EXE_steerbox"))
        .arg("status")
        .arg(&config_path)
        .output()
        .unwrap();
    assert!(
        normal.status.success(),
        "{}",
        String::from_utf8_lossy(&normal.stderr)
    );
    let normal_json: Value = serde_json::from_slice(&normal.stdout).unwrap();
    assert_eq!(normal_json["schema_version"], 1);
    assert_eq!(
        normal_json["project_id"].as_str(),
        Some(config.project_ref.as_str())
    );
    let loops = normal_json["loops"].as_array().unwrap();
    assert_eq!(loops.len(), 2);
    assert_eq!(loops[0]["loop_run_id"], LOOP);
    assert_eq!(loops[1]["loop_run_id"], "loop-2");
    assert_eq!(normal_json["commands"].as_array().unwrap().len(), 2);
    assert_eq!(normal_json["approvals"].as_array().unwrap().len(), 2);
    assert!(normal_json["captured_at"].as_str().is_some());
    assert_eq!(normal_json["captured_through_sequence"], expected_through);

    let filtered = Command::new(env!("CARGO_BIN_EXE_steerbox"))
        .arg("status")
        .arg(&config_path)
        .arg("--loop")
        .arg(LOOP)
        .output()
        .unwrap();
    assert!(
        filtered.status.success(),
        "{}",
        String::from_utf8_lossy(&filtered.stderr)
    );
    let filtered_json: Value = serde_json::from_slice(&filtered.stdout).unwrap();
    let loops = filtered_json["loops"].as_array().unwrap();
    assert_eq!(loops.len(), 1);
    assert_eq!(loops[0]["loop_run_id"], LOOP);
    let commands = filtered_json["commands"].as_array().unwrap();
    assert_eq!(commands.len(), 1);
    assert_eq!(commands[0]["command_id"], "cmd-loop");
    let approvals = filtered_json["approvals"].as_array().unwrap();
    assert_eq!(approvals.len(), 1);
    assert_eq!(approvals[0]["request_id"], "appr-loop-1");
}

#[test]
fn cli_status_rejects_missing_unknown_and_extra_arguments() {
    let (_root, _config, config_path) = cli_config("reject");
    let config_path = config_path.to_string_lossy().into_owned();
    let cases: Vec<Vec<String>> = vec![
        vec!["status".into()],
        vec!["status".into(), config_path.clone(), "--unknown".into()],
        vec!["status".into(), config_path.clone(), "--loop".into()],
        vec![
            "status".into(),
            config_path.clone(),
            "--loop".into(),
            LOOP.into(),
            "extra".into(),
        ],
        vec![
            "status".into(),
            config_path.clone(),
            "--loop".into(),
            LOOP.into(),
            "--loop".into(),
            LOOP.into(),
        ],
        vec![
            "status".into(),
            config_path.clone(),
            "--loop".into(),
            "missing-loop".into(),
        ],
    ];
    for args in cases {
        let output = Command::new(env!("CARGO_BIN_EXE_steerbox"))
            .args(&args)
            .output()
            .unwrap();
        assert!(
            !output.status.success(),
            "arguments {args:?} unexpectedly succeeded"
        );
        assert!(
            output.stdout.is_empty(),
            "rejected arguments printed status output"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("steerbox:"),
            "missing error prefix for {args:?}: {stderr}"
        );
    }
}
