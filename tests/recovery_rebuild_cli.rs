use serde_json::Value;
use std::fs;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};
use steerbox::domain::{EventEnvelope, GoalContract};
use steerbox::event_log::EventLog;
use steerbox::runtime_config::RuntimeConfig;
use steerbox::state_store::StateStore;

struct Project {
    _root: tempfile::TempDir,
    config: RuntimeConfig,
}

impl Project {
    fn new() -> Self {
        let project = Self::empty();
        project.record("loop-a", "task-a");
        project
    }

    fn empty() -> Self {
        fs::create_dir_all("/temp/steerbox").unwrap();
        let root = tempfile::Builder::new()
            .prefix("rebuild-state-")
            .tempdir_in("/temp/steerbox")
            .unwrap();
        let name = root.path().file_name().unwrap().to_str().unwrap();
        let config = RuntimeConfig::default_for_project(name).unwrap();
        assert_eq!(config.data_root, root.path());
        config.write_json(config.config_path()).unwrap();
        Self {
            _root: root,
            config,
        }
    }

    fn cli(&self, group: &str, action: &str) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_steerbox"));
        cmd.env_clear()
            .current_dir(&self.config.data_root)
            .args([group, action])
            .arg(self.config.config_path());
        cmd
    }

    fn record(&self, run: &str, task: &str) {
        let output = self
            .cli("loop", "readonly")
            .args(["project", "goal", run, task, "step", "inspect", "done"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        self.assert_current();
    }

    fn assert_current(&self) {
        let events = EventLog::open(self.config.events_path())
            .unwrap()
            .read_all()
            .unwrap();
        let actual = StateStore::load(self.config.state_path()).unwrap();
        assert_eq!(actual, StateStore::rebuild(&events).unwrap());
    }

    fn rebuild(&self, args: &[&str]) -> Output {
        let history = fs::read(self.config.events_path()).unwrap();
        let mut child = self
            .cli("recovery", "rebuild-state")
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("rebuild-state did not return within five seconds");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let output = child.wait_with_output().unwrap();
        assert_eq!(fs::read(self.config.events_path()).unwrap(), history);
        output
    }

    fn expect_status(&self, expected: &str) {
        let output = self.rebuild(&["--apply"]);
        assert!(output.status.success(), "{output:?}");
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["status"], expected);
        assert_eq!(report["execution_resumed"], false);
        self.assert_current();
    }

    fn rejected(&self) -> String {
        let before = fs::read(self.config.state_path()).unwrap();
        let output = self.rebuild(&["--apply"]);
        assert!(!output.status.success(), "{output:?}");
        assert_eq!(fs::read(self.config.state_path()).unwrap(), before);
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(
            !error.trim().is_empty() && !error.contains("unsupported command"),
            "{error}"
        );
        error
    }
}

#[test]
fn rebuilds_missing_state() {
    let project = Project::new();
    fs::remove_file(project.config.state_path()).unwrap();
    project.expect_status("rebuilt");
}

#[test]
fn rebuilds_an_exact_earlier_prefix() {
    let project = Project::new();
    let path = project.config.state_path();
    let prefix = fs::read(&path).unwrap();
    project.record("loop-b", "task-b");
    assert_ne!(prefix, fs::read(&path).unwrap());
    fs::write(path, prefix).unwrap();
    project.expect_status("rebuilt");
}

#[test]
fn rebuilds_goal_only_prefix_after_a_later_event_was_appended() {
    let project = Project::empty();
    let mut log = EventLog::open(project.config.events_path()).unwrap();
    let goal = GoalContract::new(
        "goal-only",
        "project",
        "persist a goal before loop start",
        vec![".".into()],
        vec![".steerbox".into()],
        vec!["verify".into()],
    );
    let mut event = EventEnvelope::new(
        "goal",
        "goal-only:created",
        "goal_created",
        &goal.goal_id,
        "loop-goal-only",
        serde_json::json!({"goal":goal}),
    )
    .unwrap();
    event.goal_id = Some("goal-only".into());
    event.project_id = Some("project".into());
    event.loop_run_id = Some("loop-goal-only".into());
    log.append(event).unwrap();
    let events = log.read_all().unwrap();
    StateStore::rebuild(&events)
        .unwrap()
        .persist(project.config.state_path())
        .unwrap();
    let prefix = fs::read(project.config.state_path()).unwrap();

    project.record("loop-b", "task-b");
    fs::write(project.config.state_path(), prefix).unwrap();
    project.expect_status("rebuilt");
    assert!(StateStore::load(project.config.state_path())
        .unwrap()
        .goal("goal-only")
        .is_some());
}

#[test]
fn rebuild_accepts_legacy_state_without_goals_field_as_prefix() {
    let project = Project::new();
    let mut legacy =
        serde_json::to_value(StateStore::load(project.config.state_path()).unwrap()).unwrap();
    legacy.as_object_mut().unwrap().remove("goals");
    let path = project.config.state_path();

    project.record("loop-b", "task-b");
    fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
    project.expect_status("rebuilt");
}

#[test]
fn matching_state_is_not_rewritten() {
    let project = Project::new();
    let path = project.config.state_path();
    // Equivalent compact JSON exposes an unnecessary pretty-print rewrite.
    let compact = serde_json::to_vec(&StateStore::load(&path).unwrap()).unwrap();
    fs::write(&path, &compact).unwrap();
    project.expect_status("unchanged");
    assert_eq!(fs::read(path).unwrap(), compact);
}

#[test]
fn busy_writer_prevents_rebuild_until_released() {
    let project = Project::new();
    let path = project.config.state_path();
    let prefix = fs::read(&path).unwrap();
    project.record("loop-b", "task-b");
    fs::write(path, prefix).unwrap();
    let mut log = EventLog::open(project.config.events_path()).unwrap();
    let guard = log.try_run_writer().unwrap();
    let error = project.rejected();
    assert!(error.contains("busy"), "{error}");
    drop(guard);
    drop(log);
    project.expect_status("rebuilt");
}

#[test]
fn corrupt_history_is_not_truncated_or_projected() {
    let project = Project::new();
    let path = project.config.events_path();
    let mut history = fs::read(&path).unwrap();
    history.extend_from_slice(b"{broken\n");
    fs::write(path, history).unwrap();
    project.rejected();
}

#[test]
fn rejects_valid_state_with_conflicting_task_identity() {
    let project = Project::new();
    let path = project.config.state_path();
    let mut state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(state["loops"]["loop-a"]["task_run_id"], "task-a");
    state["loops"]["loop-a"]["task_run_id"] = Value::from("unrelated-task");
    fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
    StateStore::load(path).unwrap();
    project.rejected();
}

#[test]
fn empty_projection_is_not_a_verified_prefix() {
    let project = Project::new();
    fs::write(project.config.state_path(), br#"{"loops":{},"steps":{}}"#).unwrap();
    project.rejected();
}

#[test]
fn rejects_duplicate_loop_map_key_even_when_both_values_match() {
    let project = Project::new();
    let path = project.config.state_path();
    let state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let row = &state["loops"]["loop-a"];
    let steps = &state["steps"];
    let duplicate = format!(r#"{{"loops":{{"loop-a":{row},"loop-a":{row}}},"steps":{steps}}}"#);
    fs::write(path, duplicate).unwrap();
    project.rejected();
}

#[test]
fn rejects_unknown_fields_in_an_otherwise_rebuildable_prefix() {
    let project = Project::new();
    let path = project.config.state_path();
    let mut prefix: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    project.record("loop-b", "task-b");
    prefix["loops"]["loop-a"]["future_field"] = Value::from(true);
    fs::write(path, serde_json::to_vec(&prefix).unwrap()).unwrap();
    project.rejected();
}

#[test]
fn rejects_unterminated_final_event_even_when_json_is_complete() {
    let project = Project::new();
    let path = project.config.events_path();
    let mut history = fs::read(&path).unwrap();
    assert_eq!(history.pop(), Some(b'\n'));
    fs::write(path, history).unwrap();
    project.rejected();
}

#[test]
fn rejects_sequence_gap_in_final_event() {
    let project = Project::new();
    let path = project.config.events_path();
    let mut events = EventLog::open(&path).unwrap().read_all().unwrap();
    let last = events.last_mut().unwrap();
    last.sequence_no = Some(last.sequence_no.unwrap() + 1);
    let mut history = Vec::new();
    for event in events {
        serde_json::to_writer(&mut history, &event).unwrap();
        history.push(b'\n');
    }
    fs::write(path, history).unwrap();
    project.rejected();
}

#[test]
fn missing_apply_does_not_publish_state() {
    let project = Project::new();
    let path = project.config.state_path();
    fs::remove_file(&path).unwrap();
    let output = project.rebuild(&[]);
    assert!(!output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("--apply"));
    assert!(!path.try_exists().unwrap());
}
