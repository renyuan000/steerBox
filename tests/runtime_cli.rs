use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};
use steerbox::audit_store::{CheckpointStore, RunSummary, SideEffectLedger, TraceStore};
use steerbox::domain::ToolCallRecord;
use steerbox::event_log::EventLog;
use steerbox::model_call_store::ModelCallStore;
use steerbox::model_contracts::ModelCallRecord;
use steerbox::runtime_config::RuntimeConfig;
use steerbox::state_store::StateStore;
use steerbox::tool_call_store::ToolCallRecordStore;
use steerbox::user_command_inbox::{CommandKind, CommandStatus, UserCommandInbox};

fn project_ref() -> String {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock is after epoch")
        .as_nanos();
    format!("cli-e2e-{nonce}")
}

#[test]
fn approval_expiry_cli_is_explicit_idempotent_and_metadata_only() {
    use steerbox::approval_contract::{ApprovalRequest, ApprovalStatus, ApprovalStore};
    fs::create_dir_all("/temp/steerbox").unwrap();
    let dir = tempfile::Builder::new()
        .prefix("approval-expiry-")
        .tempdir_in("/temp/steerbox")
        .unwrap();
    let project = dir.path().file_name().unwrap().to_str().unwrap();
    let config = RuntimeConfig::default_for_project(project).unwrap();
    config.write_json(config.config_path()).unwrap();
    let store = ApprovalStore::open(config.approvals_path());
    let now = chrono::Utc::now();
    let req = ApprovalRequest::at(
        "hidden-request",
        project,
        "session",
        "task",
        "read_file",
        "workspace-source",
        "D1",
        "hidden rationale",
        now - chrono::Duration::minutes(20),
        now - chrono::Duration::minutes(5),
    )
    .unwrap();
    store.submit(req).unwrap();
    let invoke = |options: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_steerbox"))
            .env_clear()
            .args(["approval", "expire-due"])
            .arg(config.config_path())
            .args(options)
            .output()
            .unwrap()
    };
    assert!(!invoke(&["extra"]).status.success());
    assert_eq!(
        store.latest("hidden-request").unwrap().status,
        ApprovalStatus::Pending
    );
    for expected in ["expired=1\n", "expired=0\n"] {
        let output = invoke(&[]);
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
        assert_eq!(output.stdout, expected.as_bytes());
    }
    assert_eq!(
        store.latest("hidden-request").unwrap().status,
        ApprovalStatus::Expired
    );
    assert!(!config.model_calls_path().exists());
}

#[test]
fn approval_status_does_not_create_storage_or_echo_invalid_history() {
    fs::create_dir_all("/temp/steerbox").unwrap();
    let dir = tempfile::Builder::new()
        .prefix("approval-inspect-")
        .tempdir_in("/temp/steerbox")
        .unwrap();
    let project = dir.path().file_name().unwrap().to_str().unwrap();
    let config = RuntimeConfig::default_for_project(project).unwrap();
    config.write_json(config.config_path()).unwrap();
    let path = config.approvals_path();
    let parent = path.parent().unwrap();
    let invoke = || {
        Command::new(env!("CARGO_BIN_EXE_steerbox"))
            .env_clear()
            .args(["approval", "status"])
            .arg(config.config_path())
            .output()
            .unwrap()
    };
    let empty = invoke();
    assert!(empty.status.success());
    assert_eq!(empty.stdout, b"[]\n");
    assert!(!parent.exists());
    fs::create_dir(parent).unwrap();
    fs::write(&path, "private-invalid-record\n").unwrap();
    let invalid = invoke();
    assert!(!invalid.status.success());
    assert!(invalid.stdout.is_empty());
    assert!(!String::from_utf8_lossy(&invalid.stderr).contains("private-invalid-record"));
    assert_eq!(fs::read_dir(parent).unwrap().count(), 1);
}

#[test]
fn approval_status_is_project_scoped_read_only_and_distinguishes_effective_expiry() {
    use serde_json::{json, Value};
    use steerbox::approval_contract::{ApprovalRequest, ApprovalStore};

    fs::create_dir_all("/temp/steerbox").unwrap();
    let dir = tempfile::Builder::new()
        .prefix("approval-status-")
        .tempdir_in("/temp/steerbox")
        .unwrap();
    let project = dir.path().file_name().unwrap().to_str().unwrap();
    let config = RuntimeConfig::default_for_project(project).unwrap();
    config.write_json(config.config_path()).unwrap();
    let path = config.approvals_path();
    let store = ApprovalStore::open(&path);
    let now = chrono::Utc::now();
    let past = now - chrono::Duration::minutes(5);
    let future = now + chrono::Duration::minutes(15);
    for (id, owner, task, expires) in [
        ("z-live", project, "task-live", future),
        ("m-foreign", "other-project", "task-foreign", past),
        ("a-due", project, "task-due", past),
    ] {
        let request = ApprovalRequest::at(
            id,
            owner,
            "hidden-session",
            task,
            "read_file",
            "workspace-source",
            "D1",
            "hidden approval rationale",
            now - chrono::Duration::minutes(20),
            expires,
        )
        .unwrap();
        store.submit(request).unwrap();
    }

    let invoke = |command: &str| {
        let output = Command::new(env!("CARGO_BIN_EXE_steerbox"))
            .env_clear()
            .args(["approval", command])
            .arg(config.config_path())
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
        assert!(!String::from_utf8_lossy(&output.stdout).contains("hidden approval rationale"));
        output.stdout
    };
    let check_status = |stored: &str| {
        let before = fs::read(&path).unwrap();
        let output = invoke("status");
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(
            serde_json::from_slice::<Value>(&output).unwrap(),
            json!([
                {
                    "request_id": "a-due", "task_run_id": "task-due", "tool_id": "read_file",
                    "status": stored, "effective_status": "expired", "expires_at": past
                },
                {
                    "request_id": "z-live", "task_run_id": "task-live", "tool_id": "read_file",
                    "status": "pending", "effective_status": "pending", "expires_at": future
                }
            ])
        );
    };
    check_status("pending");
    assert_eq!(invoke("expire-due"), b"expired=1\n");
    check_status("expired");
}

#[test]
fn approval_cli_switches_registered_reviewers_and_rejects_invalid_selection() {
    fs::create_dir_all("/temp/steerbox").unwrap();
    let directory = tempfile::Builder::new()
        .prefix("approval-model-")
        .tempdir_in("/temp/steerbox")
        .unwrap();
    let project = directory.path().file_name().unwrap().to_str().unwrap();
    let config = RuntimeConfig::from_json_str(&serde_json::json!({
        "schema_version": 1,
        "project_ref": project,
        "data_root": directory.path(),
        "model_profiles": [
            {"model_id":"review-a", "provider":"relay-a", "endpoint":"https://a.example.test/v1", "capabilities":["text"]},
            {"model_id":"review-b", "provider":"relay-b", "endpoint":"https://b.example.test/v1", "capabilities":["text"]},
            {"model_id":"image-only", "provider":"relay-b", "endpoint":"https://b.example.test/v1", "capabilities":["vision"]}
        ]
    }).to_string()).unwrap();
    let config_path = config.config_path();
    config.write_json(&config_path).unwrap();
    let invoke = |options: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_steerbox"))
            .args(["approval", "model"])
            .arg(&config_path)
            .args(options)
            .output()
            .unwrap()
    };
    let check = |options: &[&str], expected: &str| {
        let output = invoke(options);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), expected);
    };
    check(&[], "approval_model=unset");
    check(&["--set", "review-a"], "approval_model=review-a");
    check(&["--set", "review-b"], "approval_model=review-b");
    for invalid in ["missing", "image-only"] {
        assert!(!invoke(&["--set", invalid]).status.success());
        check(&[], "approval_model=review-b");
    }
    check(&["--clear"], "approval_model=unset");
    check(&[], "approval_model=unset");
    assert!(!config.model_calls_path().exists());
}

fn model_call_record(id: &str) -> ModelCallRecord {
    ModelCallRecord {
        model_call_id: id.into(),
        task_id: "task-cli".into(),
        task_run_id: "task-run-cli".into(),
        agent_role: "implementer".into(),
        provider_id: "fixture-provider".into(),
        endpoint_id: "fixture-endpoint".into(),
        model_id: "fixture-model".into(),
        route_decision_id: format!("route-{id}"),
        resolved_prompt_pack_id: "prompt-cli".into(),
        input_context_hash: "sha256:fixture".into(),
        output_artifact_ref: format!("trace://{id}/output"),
        latency_ms: Some(5),
        input_tokens: Some(10),
        output_tokens: Some(12),
        reasoning_tokens: None,
        reported_total_tokens: None,
        cache_read_tokens: None,
        cache_write_tokens: None,
        estimated_cost: Some(0.0),
        streaming: false,
        finish_reason: "stop".into(),
        tool_call_count: 0,
        verification_status: "not_run".into(),
        error_class: None,
        started_at: "2026-10-11T00:00:00Z".into(),
        completed_at: Some("2026-10-11T00:00:01Z".into()),
        created_at: "2026-10-11T00:00:01Z".into(),
    }
}

fn tool_call_record(id: &str, status: &str) -> ToolCallRecord {
    ToolCallRecord {
        tool_call_id: id.into(),
        tool_id: "git_status".into(),
        project_id: "project-cli".into(),
        goal_id: "goal-cli".into(),
        task_run_id: "task-run-cli".into(),
        loop_run_id: "loop-cli".into(),
        step_id: "step-cli".into(),
        side_effect_class: "none".into(),
        status: status.into(),
        summary: "metadata-only tool call".into(),
        created_at: "2026-10-19T00:00:00Z".into(),
    }
}

#[test]
fn reject_action_cli_reports_pending_before_boundary_and_applied_afterwards() {
    use steerbox::approval_contract::{ApprovalRequest, ApprovalStatus, ApprovalStore};
    use steerbox::domain::{GoalContract, LoopBudget};
    use steerbox::loop_controller::ReadOnlyLoopController;
    fs::create_dir_all("/temp/steerbox").unwrap();
    let dir = tempfile::Builder::new()
        .prefix("reject-cli-")
        .tempdir_in("/temp/steerbox")
        .unwrap();
    let project = dir.path().file_name().unwrap().to_str().unwrap();
    let config = RuntimeConfig::default_for_project(project).unwrap();
    config.write_json(config.config_path()).unwrap();
    let store = ApprovalStore::open(config.approvals_path());
    let now = chrono::Utc::now();
    let id = "private-request-42";
    store
        .submit(
            ApprovalRequest::at(
                id,
                project,
                "loop",
                "task",
                "edit_markdown",
                "workspace-edit",
                "metadata_only",
                "synthetic pending edit",
                now - chrono::Duration::minutes(1),
                now + chrono::Duration::minutes(10),
            )
            .unwrap(),
        )
        .unwrap();
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(config.events_path()).unwrap(),
        GoalContract::new("goal", project, "inspect", vec![], vec![], vec![]),
        "loop",
        "task",
        LoopBudget::new(2, 1, 1, 1, 1, 2, 2, 2),
    )
    .unwrap()
    .with_command_inbox(UserCommandInbox::open(config.commands_path()))
    .with_approval_store(store);
    let command = |action: &str, args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_steerbox"))
            .env_clear()
            .args(["command", action])
            .arg(config.config_path())
            .args(args)
            .output()
            .unwrap()
    };
    let submit = |key: &str| command("reject-action", &["loop", id, key, "operator"]);
    let receipt = |output: std::process::Output, status: &str| {
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!String::from_utf8_lossy(&output.stdout).contains(id));
        let row: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(row["command_kind"], "reject_action");
        assert_eq!(row["status"], status);
        assert_eq!(row["payload_omitted"], true);
        assert!(row.get("payload").is_none());
    };
    assert!(
        !command("reject-action", &["loop", " ", "deny", "operator"])
            .status
            .success()
    );
    receipt(submit("deny"), "pending");
    let status = || ApprovalStore::inspect(config.approvals_path()).unwrap()[0].status;
    assert_eq!(status(), ApprovalStatus::Pending);
    controller.run_observation("observe", "metadata").unwrap();
    assert_eq!(status(), ApprovalStatus::Rejected);
    receipt(command("show", &["deny"]), "applied");
    controller.complete().unwrap();
    receipt(submit("deny"), "applied");
    assert!(!submit("new").status.success());
    assert!(!config.model_calls_path().exists());
}

#[test]
fn command_cli_submits_and_shows_metadata_without_payload() {
    let project_ref = project_ref();
    let config = RuntimeConfig::default_for_project(project_ref.clone()).expect("config builds");
    let _ = fs::remove_dir_all(&config.data_root);
    let binary = env!("CARGO_BIN_EXE_steerbox");

    let init = Command::new(binary)
        .args(["runtime", "init", &project_ref])
        .output()
        .expect("runtime init starts");
    assert!(
        init.status.success(),
        "init stderr: {}",
        String::from_utf8_lossy(&init.stderr)
    );

    let command_json = r#"{"command_id":"command-cli-1","actor_ref":"user-cli","project_id":"project-cli","goal_id":"goal-cli","task_run_id":"task-run-cli","loop_run_id":"loop-cli","command_kind":"steer","correlation_id":"corr-cli-1","expected_object_version":null,"requested_at":"2026-10-11T00:00:00Z","payload":{"instruction":"pause after current safe boundary"}}"#;
    let submit = Command::new(binary)
        .args([
            "command",
            "submit",
            &config.config_path().display().to_string(),
            command_json,
        ])
        .output()
        .expect("command submit starts");
    assert!(
        submit.status.success(),
        "submit stderr: {}",
        String::from_utf8_lossy(&submit.stderr)
    );
    let submit_json: serde_json::Value =
        serde_json::from_slice(&submit.stdout).expect("submit metadata is JSON");
    assert_eq!(submit_json["command_id"], "command-cli-1");
    assert_eq!(submit_json["status"], "pending");
    assert_eq!(submit_json["payload_omitted"], true);
    assert!(submit_json.get("payload").is_none());
    assert!(!String::from_utf8_lossy(&submit.stdout).contains("pause after current safe boundary"));

    let show = Command::new(binary)
        .args([
            "command",
            "show",
            &config.config_path().display().to_string(),
            "command-cli-1",
        ])
        .output()
        .expect("command show starts");
    assert!(
        show.status.success(),
        "show stderr: {}",
        String::from_utf8_lossy(&show.stderr)
    );
    let show_json: serde_json::Value =
        serde_json::from_slice(&show.stdout).expect("show metadata is JSON");
    assert_eq!(show_json["command_id"], "command-cli-1");
    assert_eq!(show_json["status"], "pending");
    assert!(show_json.get("payload").is_none());

    let entries = UserCommandInbox::open(config.commands_path())
        .read_all()
        .expect("command inbox reopens");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].status, CommandStatus::Pending);
    assert_eq!(entries[0].command.command_kind, CommandKind::Steer);
    assert_eq!(
        entries[0].command.payload["instruction"],
        "pause after current safe boundary"
    );

    let _ = fs::remove_dir_all(PathBuf::from("/temp/steerbox").join(project_ref));
}

#[test]
fn command_cli_rejects_unknown_command_fields() {
    let project_ref = project_ref();
    let config = RuntimeConfig::default_for_project(project_ref.clone()).expect("config builds");
    let _ = fs::remove_dir_all(&config.data_root);
    let binary = env!("CARGO_BIN_EXE_steerbox");

    let init = Command::new(binary)
        .args(["runtime", "init", &project_ref])
        .output()
        .expect("runtime init starts");
    assert!(init.status.success());

    let command_json = r#"{"command_id":"command-cli-unknown","actor_ref":"user-cli","project_id":"project-cli","goal_id":"goal-cli","task_run_id":"task-run-cli","loop_run_id":"loop-cli","command_kind":"steer","correlation_id":"corr-cli-unknown","requested_at":"2026-10-11T00:00:00Z","payload":{},"unexpected":"reject me"}"#;
    let submit = Command::new(binary)
        .args([
            "command",
            "submit",
            &config.config_path().display().to_string(),
            command_json,
        ])
        .output()
        .expect("command submit starts");
    assert!(!submit.status.success());
    assert!(String::from_utf8_lossy(&submit.stderr).contains("unknown field"));
    assert!(!config.commands_path().exists());

    let _ = fs::remove_dir_all(PathBuf::from("/temp/steerbox").join(project_ref));
}

#[test]
fn event_list_cli_reads_a_bounded_page() {
    let project_ref = project_ref();
    let config = RuntimeConfig::default_for_project(project_ref.clone()).expect("config builds");
    let _ = fs::remove_dir_all(&config.data_root);
    let binary = env!("CARGO_BIN_EXE_steerbox");

    let init = Command::new(binary)
        .args(["runtime", "init", &project_ref])
        .output()
        .expect("runtime init starts");
    assert!(init.status.success());

    for (index, event_type) in ["first", "second", "third"].iter().enumerate() {
        let append = Command::new(binary)
            .args([
                "event",
                "append",
                &config.config_path().display().to_string(),
                event_type,
                "task",
                "task-cli",
                &format!("event-cli-{index}"),
                &format!("corr-cli-{index}"),
                "{}",
            ])
            .output()
            .expect("event append starts");
        assert!(
            append.status.success(),
            "append stderr: {}",
            String::from_utf8_lossy(&append.stderr)
        );
    }

    let page = Command::new(binary)
        .args([
            "event",
            "list",
            &config.config_path().display().to_string(),
            "1",
            "1",
        ])
        .output()
        .expect("event page starts");
    assert!(
        page.status.success(),
        "page stderr: {}",
        String::from_utf8_lossy(&page.stderr)
    );
    let page_text = String::from_utf8_lossy(&page.stdout);
    assert!(page_text.contains("offset=1 limit=1 events=1"));
    assert!(page_text.contains("type=second"));
    assert!(!page_text.contains("type=first"));
    assert!(!page_text.contains("type=third"));

    let _ = fs::remove_dir_all(PathBuf::from("/temp/steerbox").join(project_ref));
}

#[test]
fn top_level_help_is_explicit_and_does_not_consume_extra_arguments() {
    let bin = env!("CARGO_BIN_EXE_steerbox");
    for flag in ["--help", "-h"] {
        let help = Command::new(bin).arg(flag).output().unwrap();
        assert!(help.status.success());
        let usage = String::from_utf8(help.stderr).unwrap();
        assert!(usage.starts_with("Usage:"));
        assert!(usage.contains("steerbox loop provider-markdown"));
        assert!(usage.contains("steerbox recovery report"));
    }
    for args in [&[][..], &["--help", "private-extra"][..]] {
        let invalid = Command::new(bin).args(args).output().unwrap();
        assert_eq!(invalid.status.code(), Some(1));
        let stderr = String::from_utf8(invalid.stderr).unwrap();
        assert!(stderr.contains("steerbox --help"));
        assert!(!stderr.contains("private-extra"));
        assert!(!stderr.contains("Usage:"));
    }
}

#[test]
fn readonly_cli_reopens_event_state_and_trace_artifacts() {
    use steerbox::domain::{AttemptStatus, LoopStatus, LoopStepStatus, TaskRunStatus};

    let project_ref = project_ref();
    let config = RuntimeConfig::default_for_project(project_ref.clone()).expect("config builds");
    let _ = fs::remove_dir_all(&config.data_root);
    let binary = env!("CARGO_BIN_EXE_steerbox");

    let init = Command::new(binary)
        .args(["runtime", "init", &project_ref])
        .output()
        .expect("runtime init starts");
    assert!(
        init.status.success(),
        "init stderr: {}",
        String::from_utf8_lossy(&init.stderr)
    );

    let loop_run = Command::new(binary)
        .args([
            "loop",
            "readonly",
            &config.config_path().display().to_string(),
            "project-cli",
            "goal-cli",
            "loop-cli",
            "task-cli",
            "step-cli",
            "inspect repository",
            "repository inspected",
        ])
        .output()
        .expect("readonly loop starts");
    assert!(
        loop_run.status.success(),
        "loop stderr: {}",
        String::from_utf8_lossy(&loop_run.stderr)
    );
    let loop_stdout = String::from_utf8_lossy(&loop_run.stdout);
    assert!(loop_stdout.contains("loop loop-cli started"));
    assert!(loop_stdout.contains("loop loop-cli completed"));

    let events = EventLog::open(config.events_path())
        .expect("event log opens")
        .read_all()
        .expect("events read");
    let kinds: Vec<_> = events
        .iter()
        .map(|event| event.event_type.as_str())
        .collect();
    assert_eq!(
        kinds,
        [
            "task_run_started",
            "attempt_started",
            "loop_started",
            "task_run_step_consumed",
            "step_started",
            "step_completed",
            "loop_completed",
            "attempt_finished",
            "task_run_succeeded",
            "checkpoint_created",
        ]
    );
    let state = StateStore::load(config.state_path()).expect("state reopens");
    assert_eq!(state, StateStore::rebuild(&events).expect("events replay"));
    let run = state.task_run("task-cli").expect("task run exists");
    assert_eq!(run.task_run_id, "task-cli");
    assert_eq!(run.task_id, run.task_run_id);
    assert_eq!(run.status, TaskRunStatus::Succeeded);
    assert_eq!(run.object_version, 5);
    assert_eq!(run.budget.attempts_used, 1);
    assert_eq!(run.budget.steps_used, 1);
    assert_eq!(run.verification_status, "not_run");
    assert_eq!(run.attempts.len(), 1);
    let attempt = &run.attempts[0];
    assert_eq!(attempt.attempt_no, 1);
    assert_eq!(attempt.status, AttemptStatus::Succeeded);
    assert_eq!(attempt.verification_status, "not_run");
    let loop_state = state.loop_run("loop-cli").expect("loop state exists");
    assert_eq!(loop_state.task_run_id, run.task_run_id);
    assert_eq!(loop_state.status, LoopStatus::Completed);
    assert_eq!(
        state.step("loop-cli", "step-cli").unwrap().status,
        LoopStepStatus::Completed
    );
    let traces = TraceStore::open(config.traces_path())
        .read_all()
        .expect("traces read");
    assert!(!traces.is_empty());
    let checkpoints = CheckpointStore::open(config.checkpoints_path())
        .read_all()
        .expect("checkpoints read");
    assert_eq!(checkpoints.len(), 1);
    assert_eq!(checkpoints[0].loop_run_id, "loop-cli");

    let history = Command::new(binary)
        .args([
            "execution",
            "list",
            &config.config_path().display().to_string(),
        ])
        .output()
        .expect("execution list starts");
    assert!(
        history.status.success(),
        "history stderr: {}",
        String::from_utf8_lossy(&history.stderr)
    );
    let history_text = String::from_utf8_lossy(&history.stdout);
    assert!(history_text.contains("loop-cli"));
    assert!(history_text.contains("completed"));

    let execution = Command::new(binary)
        .args([
            "execution",
            "show",
            &config.config_path().display().to_string(),
            "loop-cli",
        ])
        .output()
        .expect("execution show starts");
    assert!(
        execution.status.success(),
        "execution stderr: {}",
        String::from_utf8_lossy(&execution.stderr)
    );
    let execution_text = String::from_utf8_lossy(&execution.stdout);
    assert!(execution_text.contains("loop_started"));
    assert!(execution_text.contains("loop_completed"));
    assert!(!execution_text.contains("repository inspected"));

    let page = Command::new(binary)
        .args([
            "execution",
            "page",
            &config.config_path().display().to_string(),
            "loop-cli",
            "1",
            "2",
        ])
        .output()
        .expect("execution page starts");
    assert!(
        page.status.success(),
        "page stderr: {}",
        String::from_utf8_lossy(&page.stderr)
    );
    let page_json: serde_json::Value =
        serde_json::from_slice(&page.stdout).expect("page output is JSON");
    assert_eq!(page_json["loop_run_id"], "loop-cli");
    assert_eq!(page_json["offset"], 1);
    assert_eq!(page_json["limit"], 2);
    assert_eq!(page_json["total"], 10);
    assert_eq!(page_json["has_more"], true);
    assert_eq!(page_json["events"][0]["event_type"], "attempt_started");
    assert_eq!(page_json["events"][1]["event_type"], "loop_started");
    assert_eq!(
        page_json["events"].as_array().expect("page events").len(),
        2
    );
    assert!(!String::from_utf8_lossy(&page.stdout).contains("repository inspected"));
    assert!(page_json["events"]
        .as_array()
        .unwrap()
        .iter()
        .all(|event| event.get("payload").is_none()));

    // These offsets address one detached snapshot, not a live cursor or streaming read.
    for (offset, limit, expected_len) in [("0", "0", 0), ("99", "2", 0), ("9", "2", 1)] {
        let output = Command::new(binary)
            .args([
                "execution",
                "page",
                &config.config_path().display().to_string(),
                "loop-cli",
                offset,
                limit,
            ])
            .output()
            .expect("snapshot page starts");
        assert!(output.status.success());
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).expect("page JSON");
        assert_eq!(json["has_more"], false);
        assert_eq!(json["total"], 10);
        assert_eq!(json["events"].as_array().unwrap().len(), expected_len);
        if offset == "9" {
            assert_eq!(json["offset"], 9);
            assert_eq!(json["events"][0]["event_type"], "checkpoint_created");
        }
        assert!(json["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|event| event.get("payload").is_none()));
        assert!(!String::from_utf8_lossy(&output.stdout).contains("repository inspected"));
    }

    for (offset, limit, error_field) in [
        ("not-a-number", "2", "offset"),
        ("-1", "2", "offset"),
        ("0", "not-a-number", "limit"),
        ("0", "-1", "limit"),
    ] {
        let output = Command::new(binary)
            .args([
                "execution",
                "page",
                &config.config_path().display().to_string(),
                "loop-cli",
                offset,
                limit,
            ])
            .output()
            .expect("invalid page starts");
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains(&format!("invalid {error_field}")));
    }

    let missing_page = Command::new(binary)
        .args([
            "execution",
            "page",
            &config.config_path().display().to_string(),
            "missing-loop",
            "0",
            "10",
        ])
        .output()
        .expect("missing execution page starts");
    assert!(!missing_page.status.success());
    assert!(missing_page.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&missing_page.stderr).contains("execution not found: missing-loop")
    );

    let _ = fs::remove_dir_all(PathBuf::from("/temp/steerbox").join(project_ref));
}

#[test]
fn readonly_checkpoint_ids_are_unique_across_step_and_loop_names() {
    fs::create_dir_all("/temp/steerbox").unwrap();
    let dir = tempfile::Builder::new()
        .prefix("readonly-checkpoint-")
        .tempdir_in("/temp/steerbox")
        .unwrap();
    let config =
        RuntimeConfig::default_for_project(dir.path().file_name().unwrap().to_str().unwrap())
            .unwrap();
    config.write_json(config.config_path()).unwrap();
    for (id, step) in [
        ("first", "first:checkpoint"),
        ("second", "third:checkpoint"),
        ("third", "step"),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_steerbox"))
            .args(["loop", "readonly"])
            .arg(config.config_path())
            .args(["project", "goal", id, id, step, "inspect", "observed"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }
    let rows = EventLog::read_existing(config.events_path()).unwrap();
    let mut ids = std::collections::HashSet::new();
    assert!(rows.iter().all(|row| ids.insert(&row.event_id)));
    let checkpoints = CheckpointStore::open(config.checkpoints_path())
        .read_all()
        .unwrap();
    assert_eq!(checkpoints.len(), 3);
    for checkpoint in checkpoints {
        let row = rows
            .iter()
            .find(|row| row.event_id == checkpoint.checkpoint_id)
            .unwrap();
        assert_eq!(row.event_type, "checkpoint_created");
        assert_eq!(row.loop_run_id.as_ref(), Some(&checkpoint.loop_run_id));
        assert_eq!(row.task_run_id, row.loop_run_id);
        assert_eq!(row.task_id, row.task_run_id);
        assert_eq!(
            row.attempt_id,
            Some(format!("{}:attempt:1", checkpoint.loop_run_id))
        );
    }
}

#[test]
fn readonly_cli_rejects_reused_loop_or_task_run_without_appending() {
    use steerbox::domain::EventEnvelope;

    fs::create_dir_all("/temp/steerbox").unwrap();
    let isolated = || {
        let dir = tempfile::Builder::new()
            .prefix("readonly-conflict-")
            .tempdir_in("/temp/steerbox")
            .unwrap();
        let project = dir.path().file_name().unwrap().to_str().unwrap();
        let config = RuntimeConfig::default_for_project(project).unwrap();
        config.write_json(config.config_path()).unwrap();
        (dir, config)
    };
    let run = |config: &RuntimeConfig, loop_id: &str, task_id: &str| {
        Command::new(env!("CARGO_BIN_EXE_steerbox"))
            .args(["loop", "readonly"])
            .arg(config.config_path())
            .args([
                "project", "goal", loop_id, task_id, "step", "inspect", "observed",
            ])
            .output()
            .unwrap()
    };
    let check_conflicts = |config: &RuntimeConfig, history: &str| {
        let before = fs::read(config.events_path()).unwrap();
        let state = fs::read(config.state_path()).ok();
        for (loop_id, task_id) in [("loop", "fresh-task"), ("fresh-loop", "task")] {
            let output = run(config, loop_id, task_id);
            assert_eq!(
                output.status.code(),
                Some(1),
                "{history}: {loop_id}, {task_id}"
            );
            assert_eq!(
                fs::read(config.events_path()).unwrap(),
                before,
                "{history}: {loop_id}, {task_id}"
            );
            assert_eq!(fs::read(config.state_path()).ok(), state, "{history}");
            assert!(String::from_utf8_lossy(&output.stderr).contains("identity already exists"));
        }
    };

    let (_dir, config) = isolated();
    let first = run(&config, "loop", "task");
    assert!(first.status.success(), "{first:?}");
    let events = EventLog::open(config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    let mut start = events[0].clone();
    assert_eq!(start.event_type, "task_run_started");
    assert_eq!(start.loop_run_id.as_deref(), Some("loop"));
    assert_eq!(start.task_run_id.as_deref(), Some("task"));
    // A rejected invocation is not an implicit state repair operation.
    fs::write(config.state_path(), b"preserve for diagnosis").unwrap();
    check_conflicts(&config, "completed");

    // A crash can leave only the initial reservation, before loop_started or state persistence.
    start.sequence_no = None;
    let mut legacy = EventEnvelope::new(
        "loop_run",
        "legacy-start",
        "loop_started",
        "loop",
        "loop",
        serde_json::json!({"task_run_id": "task"}),
    )
    .unwrap();
    legacy.project_id = Some("project".into());
    legacy.goal_id = Some("goal".into());
    legacy.loop_run_id = Some("loop".into());
    for event in [start, legacy] {
        let (_dir, config) = isolated();
        let mut log = EventLog::open(config.events_path()).unwrap();
        log.append(event).unwrap();
        let rows = log.read_all().unwrap();
        drop(log);
        assert_eq!(rows.len(), 1);
        StateStore::rebuild(&rows).expect("single start is valid history");
        check_conflicts(&config, &rows[0].event_type);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn local_loop_progress_failure_projects_the_recorded_terminal_state() {
    use std::process::Stdio;
    use steerbox::domain::{AttemptStatus, LoopStatus, TaskRunStatus};

    fs::create_dir_all("/temp/steerbox").unwrap();
    for mode in ["readonly", "fixture"] {
        for block_projection in [false, true] {
            let dir = tempfile::Builder::new()
                .prefix("loop-progress-failure-")
                .tempdir_in("/temp/steerbox")
                .unwrap();
            let project = dir.path().file_name().unwrap().to_str().unwrap();
            let config = RuntimeConfig::default_for_project(project).unwrap();
            config.write_json(config.config_path()).unwrap();
            if block_projection {
                fs::create_dir_all(config.state_path()).unwrap();
            }
            let output = Command::new(env!("CARGO_BIN_EXE_steerbox"))
                .args(["loop", mode])
                .arg(config.config_path())
                .args([project, "goal", "loop", "task"])
                .args(if mode == "readonly" {
                    ["step", "objective", "observation"]
                } else {
                    ["fixture-model", "complete_loop", "observation"]
                })
                .stdout(Stdio::from(
                    fs::OpenOptions::new()
                        .write(true)
                        .open("/dev/full")
                        .unwrap(),
                ))
                .output()
                .unwrap();

            assert_eq!(output.status.code(), Some(1));
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(stderr.contains("progress reporting failed:"), "{stderr}");
            assert_eq!(
                stderr.contains("state projection also failed"),
                block_projection
            );
            let events = EventLog::open(config.events_path())
                .unwrap()
                .read_all()
                .unwrap();
            let expected = StateStore::rebuild(&events).unwrap();
            if mode == "readonly" {
                let kinds: Vec<_> = events
                    .iter()
                    .map(|event| event.event_type.as_str())
                    .collect();
                assert!(kinds.ends_with(&["loop_failed", "attempt_finished", "task_run_failed"]));
                let run = expected.task_run("task").expect("failed task run");
                assert_eq!(run.status, TaskRunStatus::Failed);
                assert_eq!(run.attempts.len(), 1);
                assert_eq!(run.attempts[0].status, AttemptStatus::Failed);
                assert_eq!(run.budget.steps_used, 0);
            } else {
                assert_eq!(events.last().unwrap().event_type, "loop_failed");
            }
            assert_eq!(
                expected.loop_run("loop").unwrap().status,
                LoopStatus::Failed
            );
            if block_projection {
                assert!(config.state_path().is_dir());
            } else {
                assert_eq!(StateStore::load(config.state_path()).unwrap(), expected);
            }
            assert!(!config.traces_path().exists());
            assert!(!config.checkpoints_path().exists());
        }
    }
}

#[test]
fn fixture_cli_persists_state_trace_and_checkpoint() {
    let project_ref = project_ref();
    let config = RuntimeConfig::default_for_project(project_ref.clone()).expect("config builds");
    let _ = fs::remove_dir_all(&config.data_root);
    let binary = env!("CARGO_BIN_EXE_steerbox");

    let init = Command::new(binary)
        .args(["runtime", "init", &project_ref])
        .output()
        .expect("runtime init starts");
    assert!(
        init.status.success(),
        "init stderr: {}",
        String::from_utf8_lossy(&init.stderr)
    );

    let loop_run = Command::new(binary)
        .args([
            "loop",
            "fixture",
            &config.config_path().display().to_string(),
            "project-fixture",
            "goal-fixture",
            "loop-fixture",
            "task-fixture",
            "local-fixture",
            "complete_loop",
            "fixture observation",
            "fixture complete",
        ])
        .output()
        .expect("fixture loop starts");
    assert!(
        loop_run.status.success(),
        "loop stderr: {}",
        String::from_utf8_lossy(&loop_run.stderr)
    );

    let state = StateStore::load(config.state_path()).expect("state reopens");
    assert_eq!(
        state
            .loop_run("loop-fixture")
            .expect("loop state exists")
            .status,
        steerbox::domain::LoopStatus::Completed
    );
    assert_eq!(
        TraceStore::open(config.traces_path())
            .read_all()
            .expect("traces read")
            .len(),
        1
    );
    assert_eq!(
        CheckpointStore::open(config.checkpoints_path())
            .read_all()
            .expect("checkpoints read")
            .len(),
        1
    );

    let _ = fs::remove_dir_all(PathBuf::from("/temp/steerbox").join(project_ref));
}

fn fixture_decision_output(
    decision: &str,
) -> (
    String,
    Vec<steerbox::domain::EventEnvelope>,
    steerbox::domain::LoopStatus,
) {
    let project_ref = project_ref();
    let config = RuntimeConfig::default_for_project(project_ref.clone()).expect("config builds");
    let binary = env!("CARGO_BIN_EXE_steerbox");
    let init = Command::new(binary)
        .args(["runtime", "init", &project_ref])
        .output()
        .expect("runtime init starts");
    assert!(init.status.success());
    let run = Command::new(binary)
        .args([
            "loop",
            "fixture",
            &config.config_path().display().to_string(),
            "project-fixture",
            "goal-fixture",
            "loop-fixture-decision",
            "task-fixture",
            "local-fixture",
            decision,
            "fake observation",
            "fake summary",
        ])
        .output()
        .expect("fixture starts");
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let events = EventLog::open(config.events_path())
        .expect("event log opens")
        .read_all()
        .expect("events read");
    assert_eq!(
        events
            .iter()
            .find(|event| event.event_type == "model_call_completed")
            .expect("model completion event")
            .payload["decision"],
        decision,
    );
    let status = StateStore::load(config.state_path())
        .expect("state loads")
        .loop_run("loop-fixture-decision")
        .expect("loop exists")
        .status;
    let stdout = String::from_utf8(run.stdout).expect("UTF-8 output");
    assert!(stdout.contains("model local-fixture started"));
    assert!(stdout.contains("model local-fixture completed"));
    fs::remove_dir_all(&config.data_root).expect("fixture data removed");
    (stdout, events, status)
}

#[test]
fn fixture_cli_complete_reports_the_audited_terminal_state() {
    let (stdout, events, status) = fixture_decision_output("complete_loop");
    assert_eq!(status, steerbox::domain::LoopStatus::Completed);
    assert_eq!(
        stdout
            .matches("loop loop-fixture-decision completed")
            .count(),
        1
    );
    assert!(events
        .iter()
        .any(|event| event.event_type == "loop_completed"));
    assert!(!events
        .iter()
        .any(|event| event.event_type == "human_intervention_required"));
}

#[test]
fn fixture_cli_continue_does_not_report_a_false_terminal_state() {
    let (stdout, events, status) = fixture_decision_output("continue_observation");
    assert_eq!(status, steerbox::domain::LoopStatus::Running);
    assert!(!stdout.contains("loop loop-fixture-decision completed"));
    assert!(stdout.contains("continue observation; loop remains running"));
    assert!(stdout.contains("loop_status=Running"));
    assert!(events
        .iter()
        .any(|event| event.event_type == "model_call_completed"));
    assert!(!events
        .iter()
        .any(|event| event.event_type == "loop_completed"));
    assert!(!events
        .iter()
        .any(|event| event.event_type == "human_intervention_required"));
}

#[test]
fn fixture_cli_request_human_reports_intervention_without_claiming_pause_or_completion() {
    let (stdout, events, status) = fixture_decision_output("request_human");
    assert_eq!(status, steerbox::domain::LoopStatus::Running);
    assert!(!stdout.contains("loop loop-fixture-decision completed"));
    assert!(!stdout.contains("loop loop-fixture-decision paused"));
    assert!(stdout.contains("human intervention required"));
    assert!(stdout.contains("loop_status=Running"));
    assert!(events
        .iter()
        .any(|event| event.event_type == "human_intervention_required"));
    assert!(!events
        .iter()
        .any(|event| event.event_type == "loop_completed" || event.event_type == "loop_paused"));
}

#[test]
fn dev_markdown_cli_explains_that_ask_mode_needs_a_resolver() {
    let binary = env!("CARGO_BIN_EXE_steerbox");
    let run = Command::new(binary)
        .args([
            "dev",
            "markdown",
            "/temp/steerbox/missing-config.json",
            "project-ask",
            "goal-ask",
            "loop-ask",
            "task-ask",
            "step-ask",
            "README.md",
            "before",
            "after",
            "ask",
        ])
        .output()
        .expect("ask mode starts");

    assert!(!run.status.success());
    assert!(String::from_utf8_lossy(&run.stderr).contains("interactive approval resolver"));
}

#[test]
fn dev_markdown_cli_rejects_trailing_argument_without_changing_runtime() {
    fs::create_dir_all("/temp/steerbox").unwrap();
    for mode in ["auto", "approved"] {
        let dir = tempfile::Builder::new()
            .prefix("dev-trailing-")
            .tempdir_in("/temp/steerbox")
            .unwrap();
        let project = dir.path().file_name().unwrap().to_str().unwrap();
        let config = RuntimeConfig::default_for_project(project).unwrap();
        config.write_json(config.config_path()).unwrap();
        let target = dir.path().join("README.md");
        fs::write(&target, "before").unwrap();
        let config_before = fs::read(config.config_path()).unwrap();

        let output = Command::new(env!("CARGO_BIN_EXE_steerbox"))
            .env_clear()
            .args(["dev", "markdown"])
            .arg(config.config_path())
            .args([
                project,
                "goal",
                "loop",
                "task",
                "step",
                "README.md",
                "before",
                "after",
                mode,
                "synthetic-extra",
            ])
            .output()
            .unwrap();

        assert_eq!(output.status.code(), Some(1), "{mode}");
        assert!(output.stdout.is_empty(), "{mode}");
        assert_eq!(
            String::from_utf8_lossy(&output.stderr).lines().next(),
            Some("steerbox: unexpected dev markdown argument"),
            "{mode}"
        );
        assert_eq!(fs::read(&target).unwrap(), b"before", "{mode}");
        assert_eq!(
            fs::read(config.config_path()).unwrap(),
            config_before,
            "{mode}"
        );
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2, "{mode}");
    }
}

#[test]
fn dev_markdown_checkpoint_failure_projects_recorded_running_state() {
    assert_dev_markdown_checkpoint_failure(false);
}

#[test]
fn dev_markdown_goal_trace_failure_projects_the_already_recorded_goal() {
    fs::create_dir_all("/temp/steerbox").unwrap();
    let dir = tempfile::Builder::new()
        .prefix("markdown-goal-trace-failure-")
        .tempdir_in("/temp/steerbox")
        .unwrap();
    let project = dir.path().file_name().unwrap().to_str().unwrap();
    let config = RuntimeConfig::default_for_project(project).unwrap();
    config.write_json(config.config_path()).unwrap();
    let target = dir.path().join("README.md");
    fs::write(&target, "before\n").unwrap();
    fs::create_dir_all(config.traces_path()).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_steerbox"))
        .args(["dev", "markdown"])
        .arg(config.config_path())
        .args([
            project,
            "goal",
            "loop",
            "task",
            "step",
            "README.md",
            "before\n",
            "after\n",
            "auto",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(fs::read(&target).unwrap(), b"before\n");
    let events = EventLog::open(config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    assert_eq!(
        events
            .iter()
            .map(|event| event.event_type.as_str())
            .collect::<Vec<_>>(),
        ["goal_created"]
    );
    let state = StateStore::load(config.state_path()).unwrap();
    assert!(state.goal("goal").is_some());
    assert!(!state.loops().any(|loop_run| loop_run.loop_run_id == "loop"));

    fs::remove_dir(config.traces_path()).unwrap();
    let resumed = Command::new(env!("CARGO_BIN_EXE_steerbox"))
        .args(["dev", "markdown"])
        .arg(config.config_path())
        .args([
            project,
            "goal",
            "next",
            "next-task",
            "next-step",
            "README.md",
            "before\n",
            "after\n",
            "auto",
        ])
        .output()
        .unwrap();
    assert!(resumed.status.success(), "{resumed:?}");
    let traces = TraceStore::open(config.traces_path()).read_all().unwrap();
    assert_eq!(traces.len(), 2);
    assert_eq!(traces[0].trace_id, "goal:created");
    assert_eq!(traces[0].loop_run_id.as_deref(), Some("loop"));
    let summary = RunSummary::read_json(config.run_summary_path("next")).unwrap();
    assert_eq!(
        summary.trace_ids,
        ["goal:created", "next-step:verification"]
    );
}

#[test]
fn dev_markdown_checkpoint_failure_keeps_primary_error_when_projection_fails() {
    assert_dev_markdown_checkpoint_failure(true);
}

fn assert_dev_markdown_checkpoint_failure(block_projection: bool) {
    use steerbox::domain::{LoopStatus, LoopStepStatus};

    fs::create_dir_all("/temp/steerbox").unwrap();
    let dir = tempfile::Builder::new()
        .prefix("markdown-checkpoint-failure-")
        .tempdir_in("/temp/steerbox")
        .unwrap();
    let project = dir.path().file_name().unwrap().to_str().unwrap();
    let config = RuntimeConfig::default_for_project(project).unwrap();
    config.write_json(config.config_path()).unwrap();
    let target = dir.path().join("README.md");
    fs::write(&target, "before\n").unwrap();
    fs::create_dir_all(config.checkpoints_path()).unwrap();
    if block_projection {
        fs::create_dir_all(config.state_path()).unwrap();
    }

    let output = Command::new(env!("CARGO_BIN_EXE_steerbox"))
        .args(["dev", "markdown"])
        .arg(config.config_path())
        .args([
            project,
            "goal",
            "loop",
            "task",
            "step",
            "README.md",
            "before\n",
            "after\n",
            "auto",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(fs::read(&target).unwrap(), b"before\n");
    let events = EventLog::open(config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    for kind in ["loop_started", "step_started"] {
        assert_eq!(
            events
                .iter()
                .filter(|event| event.event_type == kind)
                .count(),
            1
        );
    }
    assert!(!events.iter().any(|event| matches!(
        event.event_type.as_str(),
        "loop_completed"
            | "loop_failed"
            | "loop_cancelled"
            | "step_completed"
            | "step_failed"
            | "file_change_recorded"
    )));
    let expected = StateStore::rebuild(&events).unwrap();
    assert!(expected.goal("goal").is_some());
    let traces = TraceStore::open(config.traces_path())
        .read_all()
        .expect("goal trace reads after the failed step");
    assert!(traces.iter().any(|trace| {
        trace.trace_id == "goal:created" && trace.goal_id.as_deref() == Some("goal")
    }));
    // Running describes the incomplete event history after the child exited.
    assert_eq!(
        expected.loop_run("loop").unwrap().status,
        LoopStatus::Running
    );
    assert_eq!(
        expected.step("loop", "step").unwrap().status,
        LoopStepStatus::Running
    );

    let primary = "steerbox: audit store I/O failed: audit file open failed: IsADirectory";
    let diagnostic = stderr.lines().next().unwrap_or_default();
    if block_projection {
        assert!(config.state_path().is_dir());
        assert_eq!(
            diagnostic,
            format!("{primary}; state projection also failed")
        );
    } else {
        assert_eq!(diagnostic, primary);
        let persisted = StateStore::load(config.state_path())
            .expect("checkpoint failure should persist the recorded loop and step state");
        assert_eq!(persisted, expected);
        assert!(persisted.goal("goal").is_some());
    }
}

#[test]
fn dev_markdown_ledger_failure_preserves_published_edit_and_projects_recorded_state() {
    use steerbox::domain::{LoopStatus, LoopStepStatus};

    fs::create_dir_all("/temp/steerbox").unwrap();
    let dir = tempfile::Builder::new()
        .prefix("markdown-ledger-failure-")
        .tempdir_in("/temp/steerbox")
        .unwrap();
    let project = dir.path().file_name().unwrap().to_str().unwrap();
    let config = RuntimeConfig::default_for_project(project).unwrap();
    config.write_json(config.config_path()).unwrap();
    let target = dir.path().join("README.md");
    fs::write(&target, "before\n").unwrap();
    fs::create_dir_all(config.side_effects_path()).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_steerbox"))
        .args(["dev", "markdown"])
        .arg(config.config_path())
        .args([
            project,
            "goal",
            "loop",
            "task",
            "step",
            "README.md",
            "before\n",
            "after\n",
            "auto",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("audit store I/O failed"));
    assert_eq!(fs::read(target).unwrap(), b"after\n");
    let events = EventLog::open(config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    assert_eq!(events.last().unwrap().event_type, "checkpoint_created");
    assert_eq!(
        CheckpointStore::open(config.checkpoints_path())
            .read_all()
            .unwrap()
            .len(),
        1
    );
    let state = StateStore::load(config.state_path()).unwrap();
    assert_eq!(state, StateStore::rebuild(&events).unwrap());
    assert_eq!(state.loop_run("loop").unwrap().status, LoopStatus::Running);
    assert_eq!(
        state.step("loop", "step").unwrap().status,
        LoopStepStatus::Running
    );
    assert!(!config.run_summary_path("loop").exists());
}

#[test]
fn markdown_stale_input_fails_the_plan_before_writing() {
    fs::create_dir_all("/temp/steerbox").unwrap();
    let dir = tempfile::Builder::new()
        .prefix("plan-stale-")
        .tempdir_in("/temp/steerbox")
        .unwrap();
    let project = dir.path().file_name().unwrap().to_str().unwrap();
    let config = RuntimeConfig::default_for_project(project).unwrap();
    config.write_json(config.config_path()).unwrap();
    let target = dir.path().join("README.md");
    fs::write(&target, "current").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_steerbox"))
        .args([
            "dev",
            "markdown",
            config.config_path().to_str().unwrap(),
            project,
            "goal",
            "loop",
            "task",
            "step",
            "README.md",
            "stale",
            "replacement",
            "auto",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("expected file content did not match"));
    assert_eq!(fs::read_to_string(target).unwrap(), "current");
    let events = EventLog::open(config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    assert!(!events.iter().any(|e| matches!(
        e.event_type.as_str(),
        "file_change_recorded" | "verification_completed" | "loop_completed"
    )));
    let terminal = events.last().unwrap();
    assert_eq!(terminal.event_type, "loop_failed");
    assert_eq!(terminal.payload["plan"]["stage"], "failed");
    assert_eq!(terminal.payload["verification"], "not_run");
    let state = StateStore::load(config.state_path()).unwrap();
    assert_eq!(
        state.loop_run("loop").unwrap().status,
        steerbox::domain::LoopStatus::Failed
    );
}

#[test]
fn dev_markdown_cli_runs_guarded_edit_and_persists_verification() {
    let project_ref = project_ref();
    let config = RuntimeConfig::default_for_project(project_ref.clone()).expect("config builds");
    let _ = fs::remove_dir_all(&config.data_root);
    let binary = env!("CARGO_BIN_EXE_steerbox");

    let init = Command::new(binary)
        .args(["runtime", "init", &project_ref])
        .output()
        .expect("runtime init starts");
    assert!(
        init.status.success(),
        "init stderr: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    fs::write(
        config.data_root.join("README.md"),
        "See [guide](guide.md).\n",
    )
    .expect("readme writes");
    fs::write(config.data_root.join("guide.md"), "guide\n").expect("guide writes");

    let run = Command::new(binary)
        .args([
            "dev",
            "markdown",
            &config.config_path().display().to_string(),
            "project-dev",
            "goal-dev",
            "loop-dev",
            "task-dev",
            "step-dev",
            "README.md",
            "See [guide](guide.md).\n",
            "See [guide](guide.md) and [notes](notes.md).\n",
            "approved",
        ])
        .output()
        .expect("dev loop starts");
    assert!(!run.status.success());
    assert!(String::from_utf8_lossy(&run.stderr).contains("verification failed"));
    assert_eq!(
        fs::read_to_string(config.data_root.join("README.md")).expect("edited readme reads"),
        "See [guide](guide.md) and [notes](notes.md).\n"
    );

    let events = EventLog::open(config.events_path())
        .expect("event log opens")
        .read_all()
        .expect("events read");
    let goal_event = events
        .iter()
        .find(|event| event.event_type == "goal_created")
        .expect("goal creation is recorded");
    let loop_start = events
        .iter()
        .find(|event| event.event_type == "loop_started")
        .expect("loop start is recorded");
    assert!(goal_event.sequence_no < loop_start.sequence_no);
    assert_eq!(
        goal_event.payload["goal"]["objective"],
        "update a Markdown document and verify links"
    );
    assert_eq!(
        goal_event.payload["goal"]["scope"],
        serde_json::json!(["."])
    );
    assert_eq!(
        goal_event.payload["goal"]["out_of_scope"],
        serde_json::json!([".steerbox"])
    );
    assert_eq!(
        goal_event.payload["goal"]["success_criteria"],
        serde_json::json!(["markdown_link_check"])
    );
    assert_eq!(
        goal_event.payload["goal"]["verification_plan"],
        serde_json::json!(["markdown_link_check"])
    );
    assert_eq!(
        goal_event.payload["goal"]["human_steering_mode"],
        "human_steerable_loop"
    );
    let state = StateStore::load(config.state_path()).expect("goal state reopens");
    let goal = state.goal("goal-dev").expect("goal projection exists");
    assert_eq!(goal.project_id, "project-dev");
    assert_eq!(
        goal.objective,
        goal_event.payload["goal"]["objective"].as_str().unwrap()
    );
    let goal_trace = TraceStore::open(config.traces_path())
        .read_all()
        .expect("goal trace reads")
        .into_iter()
        .find(|trace| trace.trace_id == "goal-dev:created")
        .expect("goal trace exists");
    assert_eq!(goal_trace.goal_id.as_deref(), Some("goal-dev"));
    assert_eq!(goal_trace.loop_run_id.as_deref(), Some("loop-dev"));
    assert!(goal_trace.summary.contains("update a Markdown document"));
    assert!(events
        .iter()
        .any(|event| event.event_type == "checkpoint_created"));
    assert!(events
        .iter()
        .any(|event| event.event_type == "file_change_recorded"));
    let verification = events
        .iter()
        .find(|event| event.event_type == "verification_completed")
        .unwrap();
    assert_eq!(
        events.last().unwrap().payload["verification_sequence"],
        verification.sequence_no.unwrap()
    );
    let stages: Vec<_> = events
        .iter()
        .filter_map(|e| e.payload["plan"]["stage"].as_str())
        .collect();
    assert_eq!(stages, ["planning", "executing", "verifying", "failed"]);
    assert_eq!(
        StateStore::load(config.state_path())
            .expect("state reopens")
            .loop_run("loop-dev")
            .expect("loop exists")
            .status,
        steerbox::domain::LoopStatus::Failed
    );
    assert_eq!(
        CheckpointStore::open(config.checkpoints_path())
            .read_all()
            .expect("checkpoints read")
            .len(),
        1
    );
    assert_eq!(
        SideEffectLedger::open(config.side_effects_path())
            .read_all()
            .expect("side effects read")
            .len(),
        1
    );
    let summary = RunSummary::read_json(config.run_summary_path("loop-dev"))
        .expect("failed run summary reopens");
    assert_eq!(summary.final_status, "failed");
    assert_eq!(summary.verification_status, "failed");
    assert_eq!(summary.step_ids, vec!["step-dev"]);
    assert_eq!(summary.file_changes, vec!["README.md"]);
    assert_eq!(
        summary.checkpoint_ids,
        vec!["step-dev:checkpoint:before-write"]
    );
    assert_eq!(summary.side_effect_ids, vec!["step-dev:side-effect"]);

    let _ = fs::remove_dir_all(PathBuf::from("/temp/steerbox").join(project_ref));
}

#[test]
fn dev_markdown_cli_completes_and_writes_run_summary_when_verification_passes() {
    let project_ref = project_ref();
    let config = RuntimeConfig::default_for_project(project_ref.clone()).expect("config builds");
    let _ = fs::remove_dir_all(&config.data_root);
    let binary = env!("CARGO_BIN_EXE_steerbox");

    let init = Command::new(binary)
        .args(["runtime", "init", &project_ref])
        .output()
        .expect("runtime init starts");
    assert!(
        init.status.success(),
        "init stderr: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    fs::write(
        config.data_root.join("README.md"),
        "See [guide](guide.md).\n",
    )
    .expect("readme writes");
    fs::write(config.data_root.join("guide.md"), "guide\n").expect("guide writes");

    let run = Command::new(binary)
        .args([
            "dev",
            "markdown",
            &config.config_path().display().to_string(),
            "project-dev-pass",
            "goal-dev-pass",
            "loop-dev-pass",
            "task-dev-pass",
            "step-dev-pass",
            "README.md",
            "See [guide](guide.md).\n",
            "See [guide](guide.md) and [guide2](guide.md).\n",
            "auto",
        ])
        .output()
        .expect("dev loop starts");
    assert!(
        run.status.success(),
        "dev stderr: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    let summary = RunSummary::read_json(config.run_summary_path("loop-dev-pass"))
        .expect("successful run summary reopens");
    assert_eq!(summary.final_status, "completed");
    assert_eq!(summary.verification_status, "passed");
    assert_eq!(summary.step_ids, vec!["step-dev-pass"]);
    assert_eq!(summary.file_changes, vec!["README.md"]);
    assert_eq!(summary.event_count, 9);
    let events = EventLog::open(config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    let plans: Vec<_> = events
        .iter()
        .filter_map(|e| e.payload.get("plan"))
        .collect();
    assert_eq!(plans.len(), 4);
    for (i, stage) in ["planning", "executing", "verifying", "completed"]
        .iter()
        .enumerate()
    {
        assert_eq!(plans[i]["stage"], *stage);
        assert_eq!(plans[i]["object_version"], i + 1);
        assert_eq!(plans[i]["plan_revision"], plans[0]["plan_revision"]);
    }
    assert_eq!(plans[0]["plan_revision"]["goal_id"], "goal-dev-pass");
    let goal_event = events
        .iter()
        .find(|event| event.event_type == "goal_created")
        .expect("goal creation is recorded");
    let loop_start = events
        .iter()
        .find(|event| event.event_type == "loop_started")
        .expect("loop start is recorded");
    assert!(goal_event.sequence_no < loop_start.sequence_no);
    let goal = StateStore::load(config.state_path())
        .expect("state reopens")
        .goal("goal-dev-pass")
        .cloned()
        .expect("goal projection exists");
    assert_eq!(goal.project_id, "project-dev-pass");
    assert_eq!(
        goal.human_steering_mode,
        steerbox::domain::HumanSteeringMode::AutonomousLoop
    );
    assert_eq!(goal.success_criteria, ["markdown_link_check"]);
    assert_eq!(goal.scope, ["."]);
    assert_eq!(goal.out_of_scope, [".steerbox"]);
    let traces = TraceStore::open(config.traces_path())
        .read_all()
        .expect("traces reopen");
    let goal_trace = traces
        .iter()
        .find(|trace| trace.trace_id == "goal-dev-pass:created")
        .expect("goal trace exists");
    assert_eq!(goal_trace.kind, "goal");
    assert_eq!(goal_trace.loop_run_id.as_deref(), Some("loop-dev-pass"));
    let verification_event = events
        .iter()
        .find(|event| event.event_type == "verification_completed")
        .unwrap();
    let terminal = events.last().unwrap();
    assert_eq!(terminal.event_type, "loop_completed");
    assert_eq!(
        terminal.payload["verification_sequence"],
        verification_event.sequence_no.unwrap()
    );
    assert_eq!(summary.event_ids.len(), summary.event_count);
    assert_eq!(
        summary.verification_event_ids,
        vec!["README.md:verification_completed"]
    );
    assert_eq!(
        summary.trace_ids,
        vec!["goal-dev-pass:created", "step-dev-pass:verification"]
    );

    let second = Command::new(binary)
        .args([
            "dev",
            "markdown",
            &config.config_path().display().to_string(),
            "project-dev-pass",
            "goal-dev-pass",
            "loop-dev-pass-2",
            "task-dev-pass-2",
            "step-dev-pass-2",
            "README.md",
            "See [guide](guide.md) and [guide2](guide.md).\n",
            "Second [guide](guide.md).\n",
            "auto",
        ])
        .output()
        .expect("second loop for the same goal starts");
    assert!(
        second.status.success(),
        "second loop stderr: {}",
        String::from_utf8_lossy(&second.stderr)
    );
    let events = EventLog::open(config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type == "goal_created")
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type == "loop_started")
            .count(),
        2
    );
    StateStore::rebuild(&events).expect("reused goal history remains rebuildable");

    let history_before_conflict = fs::read(config.events_path()).unwrap();
    let readme_before_conflict = fs::read(config.data_root.join("README.md")).unwrap();
    let conflict = Command::new(binary)
        .args([
            "dev",
            "markdown",
            &config.config_path().display().to_string(),
            "project-dev-pass",
            "goal-dev-pass",
            "loop-dev-pass-conflict",
            "task-dev-pass-conflict",
            "step-dev-pass-conflict",
            "README.md",
            "Second [guide](guide.md).\n",
            "must not write\n",
            "approved",
        ])
        .output()
        .expect("conflicting goal reuse is rejected");
    assert!(!conflict.status.success());
    assert!(String::from_utf8_lossy(&conflict.stderr).contains("different contract"));
    assert_eq!(
        fs::read(config.events_path()).unwrap(),
        history_before_conflict
    );
    assert_eq!(
        fs::read(config.data_root.join("README.md")).unwrap(),
        readme_before_conflict
    );

    let _ = fs::remove_dir_all(PathBuf::from("/temp/steerbox").join(project_ref));
}

#[test]
fn dev_markdown_missing_links_reports_verification_and_state_projection_failures() {
    check_missing_links_close_failure("state projection", RuntimeConfig::state_path);
}

#[test]
fn dev_markdown_missing_links_reports_verification_and_run_summary_failures() {
    check_missing_links_close_failure("run summary", |config| config.run_summary_path("loop"));
}

fn check_missing_links_close_failure(stage: &str, fault: fn(&RuntimeConfig) -> PathBuf) {
    fs::create_dir_all("/temp/steerbox").unwrap();
    let dir = tempfile::Builder::new()
        .prefix("markdown-missing-links-")
        .tempdir_in("/temp/steerbox")
        .unwrap();
    let project = dir.path().file_name().unwrap().to_str().unwrap();
    let config = RuntimeConfig::default_for_project(project).unwrap();
    config.write_json(config.config_path()).unwrap();
    let target = dir.path().join("README.md");
    fs::write(&target, "See [guide](guide.md).\n").unwrap();
    fs::write(dir.path().join("guide.md"), "guide\n").unwrap();
    let blocked = fault(&config);
    fs::create_dir_all(&blocked).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_steerbox"))
        .args(["dev", "markdown"])
        .arg(config.config_path())
        .args([
            project,
            "goal",
            "loop",
            "task",
            "step",
            "README.md",
            "See [guide](guide.md).\n",
            "See [guide](guide.md) and [notes](notes.md).\n",
            "approved",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    let expected =
        format!("steerbox: markdown verification failed (missing_links); {stage} also failed");
    assert_eq!(stderr.lines().next(), Some(expected.as_str()));
    assert_eq!(stderr.lines().count(), 1);
    assert!(!stderr.contains("notes.md"));
    assert!(output.stdout.is_empty());
    assert_eq!(
        fs::read_to_string(&target).unwrap(),
        "See [guide](guide.md) and [notes](notes.md).\n"
    );

    let events = EventLog::open(config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    for kind in [
        "checkpoint_created",
        "file_change_recorded",
        "verification_completed",
        "step_failed",
        "loop_failed",
    ] {
        assert_eq!(
            events
                .iter()
                .filter(|event| event.event_type == kind)
                .count(),
            1,
            "event {kind} should be written once"
        );
    }
    assert!(!events.iter().any(|event| {
        matches!(
            event.event_type.as_str(),
            "step_completed" | "loop_completed"
        )
    }));
    let verification = events
        .iter()
        .find(|event| event.event_type == "verification_completed")
        .unwrap();
    assert_eq!(verification.payload["status"], "failed");
    assert_eq!(verification.payload["reason"], "missing_links");
    assert_eq!(
        verification.payload["missing_links"],
        serde_json::json!(["notes.md"])
    );
    assert!(blocked.is_dir());
    let traces = TraceStore::open(config.traces_path()).read_all().unwrap();
    if blocked == config.state_path() {
        assert_eq!(traces.len(), 1);
        assert!(!config.run_summary_path("loop").exists());
    } else {
        let state = StateStore::load(config.state_path()).unwrap();
        assert_eq!(
            state.loop_run("loop").unwrap().status,
            steerbox::domain::LoopStatus::Failed
        );
        assert_eq!(traces.len(), 2);
        assert_eq!(traces[1].summary, "markdown links failed");
    }
    assert_eq!(
        CheckpointStore::open(config.checkpoints_path())
            .read_all()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        SideEffectLedger::open(config.side_effects_path())
            .read_all()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn board_list_cli_rebuilds_read_only_projection_from_events() {
    let project_ref = project_ref();
    let config = RuntimeConfig::default_for_project(project_ref.clone()).expect("config builds");
    let _ = fs::remove_dir_all(&config.data_root);
    let binary = env!("CARGO_BIN_EXE_steerbox");
    let init = Command::new(binary)
        .args(["runtime", "init", &project_ref])
        .output()
        .expect("runtime init starts");
    assert!(init.status.success());

    let mut event = steerbox::domain::EventEnvelope::new(
        "task",
        "task-created-cli",
        "task_created",
        "task-cli",
        "corr-cli",
        serde_json::json!({"title":"CLI board task"}),
    )
    .expect("task event builds");
    event.project_id = Some("project-cli".into());
    event.goal_id = Some("goal-cli".into());
    event.task_id = Some("task-cli".into());
    let mut log = EventLog::open(config.events_path()).expect("event log opens");
    log.append(event).expect("task event appends");

    let board = Command::new(binary)
        .args(["board", "list", &config.config_path().display().to_string()])
        .output()
        .expect("board list starts");
    assert!(
        board.status.success(),
        "board stderr: {}",
        String::from_utf8_lossy(&board.stderr)
    );
    let output = String::from_utf8_lossy(&board.stdout);
    assert!(output.contains("task-cli"));
    assert!(output.contains("CLI board task"));
    let _ = fs::remove_dir_all(PathBuf::from("/temp/steerbox").join(project_ref));
}

#[test]
fn model_call_page_cli_reads_bounded_audit_records() {
    let project_ref = project_ref();
    let config = RuntimeConfig::default_for_project(project_ref.clone()).expect("config builds");
    let _ = fs::remove_dir_all(&config.data_root);
    let binary = env!("CARGO_BIN_EXE_steerbox");

    let init = Command::new(binary)
        .args(["runtime", "init", &project_ref])
        .output()
        .expect("runtime init starts");
    assert!(init.status.success());
    assert!(!config.model_calls_path().exists());

    let missing = Command::new(binary)
        .args([
            "model-call",
            "page",
            &config.config_path().display().to_string(),
            "0",
            "10",
        ])
        .output()
        .expect("missing model-call page starts");
    assert!(
        missing.status.success(),
        "missing page stderr: {}",
        String::from_utf8_lossy(&missing.stderr)
    );
    let missing_json: serde_json::Value =
        serde_json::from_slice(&missing.stdout).expect("missing page JSON");
    assert_eq!(missing_json["offset"], 0);
    assert_eq!(missing_json["limit"], 10);
    assert_eq!(missing_json["count"], 0);
    assert!(missing_json["model_calls"].as_array().unwrap().is_empty());

    let store = ModelCallStore::open(config.model_calls_path()).expect("model call store opens");
    store
        .append(&model_call_record("call-1"))
        .expect("first model call appends");
    store
        .append(&model_call_record("call-2"))
        .expect("second model call appends");

    for (offset, limit) in [(0, 0), (99, 2)] {
        let output = Command::new(binary)
            .args([
                "model-call",
                "page",
                &config.config_path().display().to_string(),
                &offset.to_string(),
                &limit.to_string(),
            ])
            .output()
            .expect("empty model-call page starts");
        assert!(output.status.success());
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).expect("page JSON");
        assert_eq!(json["offset"], offset);
        assert_eq!(json["limit"], limit);
        assert_eq!(json["count"], 0);
        assert!(json["model_calls"].as_array().unwrap().is_empty());
    }

    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(config.model_calls_path())
        .expect("model call log reopens");
    writeln!(file, "not-json").expect("malformed trailing line writes");
    drop(file);

    let bounded = Command::new(binary)
        .args([
            "model-call",
            "page",
            &config.config_path().display().to_string(),
            "1",
            "1",
        ])
        .output()
        .expect("bounded model-call page starts");
    assert!(
        bounded.status.success(),
        "bounded page stderr: {}",
        String::from_utf8_lossy(&bounded.stderr)
    );
    let bounded_json: serde_json::Value =
        serde_json::from_slice(&bounded.stdout).expect("bounded page JSON");
    assert_eq!(bounded_json["count"], 1);
    assert_eq!(bounded_json["model_calls"][0]["model_call_id"], "call-2");

    let _ = fs::remove_dir_all(PathBuf::from("/temp/steerbox").join(project_ref));
}

#[test]
fn tool_call_page_cli_reads_bounded_metadata_only_records() {
    let project_ref = project_ref();
    let config = RuntimeConfig::default_for_project(project_ref.clone()).expect("config builds");
    let _ = fs::remove_dir_all(&config.data_root);
    let binary = env!("CARGO_BIN_EXE_steerbox");

    let init = Command::new(binary)
        .args(["runtime", "init", &project_ref])
        .output()
        .expect("runtime init starts");
    assert!(init.status.success());
    assert_eq!(
        config.tool_calls_path(),
        config.data_root.join(".steerbox").join("tool-calls.jsonl")
    );
    assert!(!config.tool_calls_path().exists());

    let missing = Command::new(binary)
        .args([
            "tool-call",
            "page",
            &config.config_path().display().to_string(),
            "0",
            "10",
        ])
        .output()
        .expect("missing tool-call page starts");
    assert!(missing.status.success());
    let missing_json: serde_json::Value =
        serde_json::from_slice(&missing.stdout).expect("missing page JSON");
    assert_eq!(missing_json["offset"], 0);
    assert_eq!(missing_json["limit"], 10);
    assert_eq!(missing_json["count"], 0);
    assert!(missing_json["tool_calls"].as_array().unwrap().is_empty());
    assert!(!config.tool_calls_path().exists());

    let store = ToolCallRecordStore::open(config.tool_calls_path()).expect("tool call store opens");
    store
        .append(&tool_call_record("call-1", "started"))
        .expect("first tool call appends");
    let mut completed = tool_call_record("call-2", "completed");
    completed.summary = "password=synthetic-cli-summary-marker".into();
    store.append(&completed).expect("second tool call appends");

    let page = Command::new(binary)
        .args([
            "tool-call",
            "page",
            &config.config_path().display().to_string(),
            "1",
            "1",
        ])
        .output()
        .expect("tool-call page starts");
    assert!(
        page.status.success(),
        "page stderr: {}",
        String::from_utf8_lossy(&page.stderr)
    );
    let page_json: serde_json::Value = serde_json::from_slice(&page.stdout).expect("page JSON");
    assert_eq!(page_json["offset"], 1);
    assert_eq!(page_json["limit"], 1);
    assert_eq!(page_json["count"], 1);
    assert_eq!(page_json["tool_calls"][0]["tool_call_id"], "call-2");
    assert_eq!(page_json["tool_calls"][0]["status"], "completed");
    assert!(page_json["tool_calls"][0].get("arguments").is_none());
    assert!(page_json["tool_calls"][0].get("raw_output").is_none());
    assert!(page_json["tool_calls"][0].get("error_body").is_none());
    assert!(!String::from_utf8_lossy(&page.stdout).contains("synthetic-cli-summary-marker"));

    for (offset, limit) in [("0", "0"), ("2", "1024")] {
        let empty = Command::new(binary)
            .args([
                "tool-call",
                "page",
                &config.config_path().display().to_string(),
                offset,
                limit,
            ])
            .output()
            .expect("empty tool-call page starts");
        assert!(empty.status.success());
        let empty_json: serde_json::Value =
            serde_json::from_slice(&empty.stdout).expect("empty page JSON");
        assert_eq!(empty_json["count"], 0);
        assert!(empty_json["tool_calls"].as_array().unwrap().is_empty());
    }

    let too_large = Command::new(binary)
        .args([
            "tool-call",
            "page",
            &config.config_path().display().to_string(),
            "0",
            "1025",
        ])
        .output()
        .expect("oversized tool-call page starts");
    assert!(!too_large.status.success());
    assert!(String::from_utf8_lossy(&too_large.stderr).contains("exceeds maximum"));

    let _ = fs::remove_dir_all(PathBuf::from("/temp/steerbox").join(project_ref));
}

#[test]
fn tool_call_page_cli_does_not_echo_malformed_record_contents() {
    let project_ref = project_ref();
    let config = RuntimeConfig::default_for_project(project_ref.clone()).expect("config builds");
    let binary = env!("CARGO_BIN_EXE_steerbox");
    let init = Command::new(binary)
        .args(["runtime", "init", &project_ref])
        .output()
        .expect("runtime init starts");
    assert!(init.status.success());
    let store = ToolCallRecordStore::open(config.tool_calls_path()).expect("tool store opens");
    store
        .append(&tool_call_record("call-1", "started"))
        .expect("fixture creates owner-only log");
    fs::write(config.tool_calls_path(), "\"synthetic-cli-parse-marker\"\n")
        .expect("malformed fixture writes");

    let output = Command::new(binary)
        .args([
            "tool-call",
            "page",
            &config.config_path().display().to_string(),
            "0",
            "1",
        ])
        .output()
        .expect("malformed tool-call page starts");
    fs::remove_dir_all(&config.data_root).expect("fixture cleans up");
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("line 1"));
    assert!(!stderr.contains("synthetic-cli-parse-marker"));
}

#[test]
fn provider_cli_rejects_unknown_credential_source_before_loading_config() {
    let binary = env!("CARGO_BIN_EXE_steerbox");
    let output = Command::new(binary)
        .args([
            "loop",
            "provider",
            "/tmp/steerbox-nonexistent-config.json",
            "project-cli",
            "goal-cli",
            "loop-cli",
            "task-run-cli",
            "fixture-model",
            "objective",
            "observation",
            "--credential-source",
            "file",
        ])
        .output()
        .expect("provider command starts");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("credential source must be `env`"),
        "{stderr}"
    );
    assert!(
        !stderr.contains("configuration file read failed"),
        "{stderr}"
    );
}
