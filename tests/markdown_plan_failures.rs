use std::fs;
use std::process::Command;
use steerbox::audit_store::SideEffectLedger;
use steerbox::domain::LoopStatus;
use steerbox::event_log::EventLog;
use steerbox::runtime_config::RuntimeConfig;
use steerbox::state_store::StateStore;

fn assert_rejected_edit(target: &str, requested_path: &str, expected_error: &str) {
    fs::create_dir_all("/temp/steerbox").unwrap();
    let dir = tempfile::Builder::new()
        .prefix("markdown-plan-")
        .tempdir_in("/temp/steerbox")
        .unwrap();
    let project = dir.path().file_name().unwrap().to_str().unwrap();
    let config = RuntimeConfig::default_for_project(project).unwrap();
    config.write_json(config.config_path()).unwrap();
    fs::create_dir(dir.path().join("docs")).unwrap();
    let file = dir.path().join(target);
    fs::write(&file, "current").unwrap();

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
            requested_path,
            "current",
            "replacement",
            "auto",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(stderr.contains(expected_error), "{stderr}");
    assert_eq!(fs::read_to_string(file).unwrap(), "current");
    assert!(SideEffectLedger::open(config.side_effects_path())
        .read_all()
        .unwrap()
        .is_empty());

    let events = EventLog::open(config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    let kinds: Vec<_> = events.iter().map(|e| e.event_type.as_str()).collect();
    assert!(!kinds.iter().any(|kind| matches!(
        *kind,
        "file_change_recorded" | "verification_completed" | "step_completed" | "loop_completed"
    )));
    assert!(
        kinds.ends_with(&["step_failed", "loop_failed"]),
        "{kinds:?}"
    );
    let terminal = events.last().unwrap();
    assert_eq!(terminal.payload["plan"]["stage"], "failed");
    assert_eq!(terminal.payload["verification"], "not_run");
    let state = StateStore::load(config.state_path()).unwrap();
    assert_eq!(state.loop_run("loop").unwrap().status, LoopStatus::Failed);
}

#[test]
fn existing_non_markdown_file_fails_plan_without_writing() {
    assert_rejected_edit(
        "notes.txt",
        "notes.txt",
        "only Markdown files may be edited",
    );
}

#[test]
fn invalid_relative_path_fails_plan_without_writing() {
    assert_rejected_edit(
        "README.md",
        "docs/../README.md",
        "workspace file is invalid",
    );
}
