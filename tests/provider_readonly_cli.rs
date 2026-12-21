#![cfg(unix)]

use std::{fs, path::PathBuf, process::Command};
use steerbox::runtime_config::RuntimeConfig;

fn arguments() -> Vec<String> {
    [
        "loop",
        "provider-readonly",
        "/missing/config.json",
        "project",
        "goal",
        "loop",
        "task",
        "fixture-model",
        "Inspect",
        "Observe",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect()
}

#[test]
fn readonly_cli_parses_all_flags_before_loading_config_without_echoing_inputs() {
    for flags in [
        vec!["--untrusted-sensitive-value"],
        vec!["--workspace"],
        vec!["--workspace", "/tmp", "--workspace", "/tmp"],
        vec![
            "--workspace",
            "/tmp",
            "--max-iterations",
            "0",
            "--path",
            "README.md",
        ],
        vec![
            "--workspace",
            "/tmp",
            "--max-iterations",
            "17",
            "--path",
            "README.md",
        ],
        vec![
            "--workspace",
            "/tmp",
            "--max-iterations",
            "4294967296",
            "--path",
            "README.md",
        ],
        vec![
            "--workspace",
            "/tmp",
            "--max-iterations",
            "1",
            "--path",
            "README.md",
            "--credential-source",
            "untrusted-sensitive-value",
        ],
    ] {
        let mut args = arguments();
        args.extend(flags.into_iter().map(str::to_owned));
        let output = Command::new(env!("CARGO_BIN_EXE_steerbox"))
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.starts_with("steerbox: invalid provider-readonly arguments"),
            "{stderr}"
        );
        assert!(!stderr.contains("untrusted-sensitive-value"));
        assert!(!stderr.contains("configuration file read failed"));
    }
}

struct Fixture {
    _directory: tempfile::TempDir,
    config: RuntimeConfig,
    workspace: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        fs::create_dir_all("/temp/steerbox").unwrap();
        let directory = tempfile::Builder::new()
            .prefix("readonly-cli-")
            .tempdir_in("/temp/steerbox")
            .unwrap();
        let workspace = directory.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("README.md"), "# Synthetic fixture\n").unwrap();
        let config = RuntimeConfig::from_json_str(&serde_json::json!({
            "schema_version":1,"project_ref":directory.path().file_name().unwrap().to_str().unwrap(),"data_root":directory.path(),
            "model_profiles":[{"model_id":"fixture-model","provider":"fixture","endpoint":"https://fixture.example.test/v1","auth_ref":"secret-ref:synthetic-cli","capabilities":["text"]}]
        }).to_string()).unwrap();
        config.write_json(config.config_path()).unwrap();
        Self {
            _directory: directory,
            config,
            workspace,
        }
    }

    fn invoke(&self) -> std::process::Output {
        let mut args = arguments();
        args[2] = self.config.config_path().display().to_string();
        args.extend([
            "--workspace".into(),
            self.workspace.display().to_string(),
            "--max-iterations".into(),
            "1".into(),
            "--path".into(),
            "README.md".into(),
        ]);
        Command::new(env!("CARGO_BIN_EXE_steerbox"))
            .args(args)
            .output()
            .unwrap()
    }
}

#[test]
fn cancel_cli_queues_once_and_replays_the_applied_result() {
    use steerbox::domain::{GoalContract, LoopBudget};
    use steerbox::event_log::EventLog;
    use steerbox::loop_controller::ReadOnlyLoopController;
    use steerbox::user_command_inbox::{CommandPoller, ReadCommandReader, UserCommandInbox};

    let fixture = Fixture::new();
    fs::create_dir(fixture.config.events_path().parent().unwrap()).unwrap();
    let inbox = UserCommandInbox::open(fixture.config.commands_path());
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(fixture.config.events_path()).unwrap(),
        GoalContract::new("goal", "project", "inspect", vec![], vec![], vec![]),
        "loop",
        "task",
        LoopBudget::new(2, 4, 2, 1, 0, 3, 2, 1),
    )
    .unwrap()
    .with_command_inbox(inbox.clone());
    let cancel = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_steerbox"))
            .env_clear()
            .current_dir(&fixture.workspace)
            .args(["command", "cancel"])
            .arg(fixture.config.config_path())
            .args(args)
            .output()
            .unwrap()
    };
    for args in [
        &["unknown", "c1", "user"][..],
        &["loop", "c1"],
        &["loop", "c1", "user", "extra"],
    ] {
        assert!(!cancel(args).status.success());
    }
    assert!(!fixture.config.commands_path().exists());
    let submit = || {
        let output = cancel(&["loop", "c1", "user"]);
        assert!(output.status.success(), "{:?}", output.stderr);
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    assert_eq!(submit()["status"], "pending");
    assert_eq!(submit()["status"], "pending");
    assert!(!cancel(&["loop", "c1", "other"]).status.success());
    assert_eq!(inbox.read_all().unwrap().len(), 1);

    inbox
        .mark_cancel_waiting_for_boundary("project", "goal", "task", "loop", "c1")
        .unwrap()
        .unwrap();
    let shown = Command::new(env!("CARGO_BIN_EXE_steerbox"))
        .env_clear()
        .current_dir(&fixture.workspace)
        .args(["command", "show"])
        .arg(fixture.config.config_path())
        .arg("c1")
        .output()
        .unwrap();
    assert!(shown.status.success());
    let receipt: serde_json::Value = serde_json::from_slice(&shown.stdout).unwrap();
    assert_eq!(receipt["status"], "classified");
    assert_eq!(receipt["cancel_receipt"], "waiting_for_boundary");
    assert_eq!(submit(), receipt);

    let mut poller = CommandPoller::new(ReadCommandReader::new(std::io::empty()));
    let tick = controller.poll_and_apply_commands(&mut poller, 1).unwrap();
    assert_eq!(tick.applied_count, 1);
    assert_eq!(submit()["status"], "applied");
    assert!(submit().get("cancel_receipt").is_none());
    assert!(!cancel(&["loop", "c1", "other"]).status.success());
    let terminal = cancel(&["loop", "c2", "user"]);
    assert!(!terminal.status.success());
    assert!(String::from_utf8_lossy(&terminal.stderr).contains("already terminal"));
    assert_eq!(inbox.read_all().unwrap().len(), 3);
}

#[test]
fn readonly_cli_applies_prestart_cancel_before_any_model_or_tool_call() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.config.events_path().parent().unwrap()).unwrap();
    let config = fixture.config.config_path();
    let cli = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_steerbox"));
        command.env_clear().current_dir(&fixture.workspace);
        command
    };
    let query = |args: [&str; 2], value: &str| -> serde_json::Value {
        let output = cli().args(args).arg(&config).arg(value).output().unwrap();
        assert!(output.status.success(), "{args:?}: {:?}", output.status);
        serde_json::from_slice(&output.stdout).expect("CLI returns JSON")
    };
    let cancel = serde_json::json!({
        "command_id": "cancel-1", "actor_ref": "fixture-user",
        "project_id": "project", "goal_id": "goal",
        "loop_run_id": "loop", "task_run_id": "task",
        "command_kind": "cancel", "correlation_id": "cancel-1",
        "requested_at": "2026-12-14T00:00:00Z", "payload": {}
    });
    let submitted = query(["command", "submit"], &cancel.to_string());
    assert_eq!(submitted["status"], "pending");

    let mut args = arguments();
    args[2] = config.display().to_string();
    let run = cli()
        .args(args)
        .arg("--workspace")
        .arg(&fixture.workspace)
        .args(["--max-iterations", "1", "--path", "README.md"])
        .output()
        .unwrap();
    let shown = query(["command", "show"], "cancel-1");
    let snapshot = query(["execution", "show"], "loop");
    assert!(!run.status.success());
    assert!(String::from_utf8_lossy(&run.stderr).contains("cancelled at a safe boundary"));
    assert_eq!(String::from_utf8_lossy(&run.stderr).lines().count(), 1);
    assert_eq!(shown["command_id"], "cancel-1");
    assert_eq!(shown["status"], "applied");
    assert_eq!(snapshot["execution"]["loop_run_id"], "loop");
    assert_eq!(snapshot["execution"]["status"], "cancelled");
    let events: Vec<_> = snapshot["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["event_type"].as_str().unwrap())
        .collect();
    assert_eq!(events.iter().filter(|&&e| e == "loop_cancelled").count(), 1);
    assert!(events.contains(&"user_command_applied"));
    assert!(!events.iter().any(|event| {
        event.starts_with("model_call_")
            || event.starts_with("tool_call_")
            || matches!(*event, "loop_completed" | "loop_failed")
    }));
}

#[test]
fn readonly_cli_requires_initialized_store_parent_without_creating_it() {
    let fixture = Fixture::new();
    let parent = fixture.config.events_path().parent().unwrap().to_owned();
    assert!(!parent.exists());
    let output = fixture.invoke();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr)
        .contains("foreground provider request or profile is invalid"));
    assert!(!parent.exists());
}

#[test]
fn readonly_cli_rejects_each_directory_destination_before_creating_events() {
    for filename in [
        "events.jsonl",
        "commands.jsonl",
        "model-calls.jsonl",
        "model-calls.failures.jsonl",
        "model-calls.jsonl.lock",
        "model-calls.failures.jsonl.lock",
        "tool-calls.jsonl",
        "tool-calls.jsonl.lock",
        "state.json",
    ] {
        let fixture = Fixture::new();
        let parent = fixture.config.events_path().parent().unwrap().to_owned();
        fs::create_dir(&parent).unwrap();
        fs::create_dir(parent.join(filename)).unwrap();
        let before = fs::read_dir(&parent).unwrap().count();
        let output = fixture.invoke();
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("foreground provider request or profile is invalid"),
            "{filename}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(fs::read_dir(&parent).unwrap().count(), before, "{filename}");
    }
}

#[test]
fn readonly_cli_rejects_all_symlink_and_hardlink_destinations_without_writes() {
    use std::os::unix::fs::symlink;
    for filename in [
        "events.jsonl",
        "commands.jsonl",
        "model-calls.jsonl",
        "model-calls.failures.jsonl",
        "model-calls.jsonl.lock",
        "model-calls.failures.jsonl.lock",
        "tool-calls.jsonl",
        "tool-calls.jsonl.lock",
        "state.json",
    ] {
        for hardlink in [false, true] {
            let fixture = Fixture::new();
            let parent = fixture.config.events_path().parent().unwrap().to_owned();
            fs::create_dir(&parent).unwrap();
            let protected = fixture.config.data_root.join("protected.md");
            fs::write(&protected, "# Synthetic fixture\n").unwrap();
            if hardlink {
                fs::hard_link(&protected, parent.join(filename)).unwrap();
            } else {
                symlink(&protected, parent.join(filename)).unwrap();
            }
            let output = fixture.invoke();
            assert!(!output.status.success());
            assert!(String::from_utf8_lossy(&output.stderr)
                .contains("foreground provider request or profile is invalid"));
            assert_eq!(fs::read_dir(&parent).unwrap().count(), 1, "{filename}");
            assert_eq!(
                fs::read_to_string(protected).unwrap(),
                "# Synthetic fixture\n"
            );
        }
    }
}

#[test]
fn readonly_cli_default_credentials_fail_closed_and_persist_failed_projection() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.config.events_path().parent().unwrap()).unwrap();
    let output = fixture.invoke();
    assert!(!output.status.success());
    let events = steerbox::event_log::EventLog::open(fixture.config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    assert!(events.iter().any(|event| event.event_type == "loop_failed"));
    let state = steerbox::state_store::StateStore::load(fixture.config.state_path()).unwrap();
    assert_eq!(
        state.loop_run("loop").unwrap().status,
        steerbox::domain::LoopStatus::Failed
    );
    assert!(!fixture.config.tool_calls_path().exists());
    assert!(!String::from_utf8_lossy(&output.stdout).contains("decision=CompleteLoop"));
}

#[test]
fn readonly_cli_rejects_runtime_store_aliases_and_workspace_parent_without_writes() {
    for target in [
        "model-calls.jsonl",
        "model-calls.failures.jsonl",
        "model-calls.jsonl.lock",
        "model-calls.failures.jsonl.lock",
        "tool-calls.jsonl",
        "tool-calls.jsonl.lock",
        "state.json",
    ] {
        let fixture = Fixture::new();
        let parent = fixture.config.events_path().parent().unwrap().to_owned();
        fs::create_dir(&parent).unwrap();
        fs::write(fixture.config.events_path(), "synthetic-not-json\n").unwrap();
        fs::hard_link(fixture.config.events_path(), parent.join(target)).unwrap();
        let output = fixture.invoke();
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("foreground provider request or profile is invalid"),
            "{target}"
        );
        assert_eq!(fs::read_dir(parent).unwrap().count(), 2);
        assert_eq!(
            fs::read_to_string(fixture.config.events_path()).unwrap(),
            "synthetic-not-json\n"
        );
    }
    let fixture = Fixture::new();
    std::os::unix::fs::symlink(
        &fixture.workspace,
        fixture.config.events_path().parent().unwrap(),
    )
    .unwrap();
    let output = fixture.invoke();
    assert!(!output.status.success());
    assert_eq!(fs::read_dir(&fixture.workspace).unwrap().count(), 1);
}

#[test]
fn model_call_storage_names_are_pure_and_match_open_store_names() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("absent").join("model-calls.jsonl");
    let paths = steerbox::model_call_store::ModelCallStore::storage_paths_for(&path);
    assert!(!path.parent().unwrap().exists());
    assert_eq!(paths[1], path.with_extension("failures.jsonl"));
    let store = steerbox::model_call_store::ModelCallStore::open(path).unwrap();
    assert_eq!(paths, store.storage_paths());
}

#[test]
fn readonly_cli_explicit_env_source_fails_closed_for_removed_synthetic_variable() {
    let mut fixture = Fixture::new();
    fixture.config.model_profiles[0].auth_ref =
        Some("env:STEERBOX_SYNTHETIC_READONLY_CLI_MISSING_CREDENTIAL".into());
    fixture
        .config
        .write_json(fixture.config.config_path())
        .unwrap();
    fs::create_dir(fixture.config.events_path().parent().unwrap()).unwrap();
    let mut args = arguments();
    args[2] = fixture.config.config_path().display().to_string();
    args.extend([
        "--workspace".into(),
        fixture.workspace.display().to_string(),
        "--max-iterations".into(),
        "1".into(),
        "--path".into(),
        "README.md".into(),
        "--credential-source".into(),
        "env".into(),
    ]);
    let output = Command::new(env!("CARGO_BIN_EXE_steerbox"))
        .args(args)
        .env_remove("STEERBOX_SYNTHETIC_READONLY_CLI_MISSING_CREDENTIAL")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let calls = steerbox::model_call_store::ModelCallStore::open(fixture.config.model_calls_path())
        .unwrap();
    assert!(calls.read_all().unwrap().is_empty());
    assert_eq!(calls.read_failures().unwrap().len(), 1);
    assert!(!fixture.config.tool_calls_path().exists());
    let state = steerbox::state_store::StateStore::load(fixture.config.state_path()).unwrap();
    assert_eq!(
        state.loop_run("loop").unwrap().status,
        steerbox::domain::LoopStatus::Failed
    );
}
