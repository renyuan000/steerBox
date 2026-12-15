use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use steerbox::event_log::EventLog;
use steerbox::runtime_config::RuntimeConfig;

fn snapshot(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut entries = BTreeMap::new();
    for entry in fs::read_dir(root).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            entries.extend(snapshot(&path));
            entries.insert(path, None);
        } else {
            assert!(kind.is_file());
            entries.insert(path.clone(), Some(fs::read(path).unwrap()));
        }
    }
    entries
}

fn isolated_project() -> (tempfile::TempDir, RuntimeConfig) {
    fs::create_dir_all("/temp/steerbox").unwrap();
    let project = tempfile::Builder::new()
        .prefix("local-identity-")
        .tempdir_in("/temp/steerbox")
        .unwrap();
    let root = project.path();
    let config =
        RuntimeConfig::default_for_project(root.file_name().unwrap().to_str().unwrap()).unwrap();
    assert_eq!(config.data_root, root);
    config.write_json(config.config_path()).unwrap();
    fs::create_dir_all(config.events_path().parent().unwrap()).unwrap();
    let readme = root.join("README.md");
    fs::write(&readme, "before\n").unwrap();
    (project, config)
}

fn check(command: &str, kind: &str) {
    let (project, config) = isolated_project();
    let root = project.path();
    let readme = root.join("README.md");

    // A crash can leave just one child reservation and no event history.
    let (id, next_loop, next_task) = match kind {
        "loop" => ("child-loop", "fresh-loop", "child-task"),
        "task" => ("child-task", "child-loop", "fresh-task"),
        _ => unreachable!(),
    };
    let hash = Sha256::digest(id.as_bytes());
    let marker = config
        .events_path()
        .with_file_name(format!("markdown-repair-{kind}-{hash:x}.claim"));
    let contents = format!("{:x}\n", Sha256::digest(b"child-loop"));
    fs::write(&marker, &contents).unwrap();
    let run = |loop_id: &str, task_id: &str| {
        let (group, args): (&str, &[&str]) = match command {
            "readonly" => ("loop", &["step", "inspect project", "inspected"]),
            "fixture" => (
                "loop",
                &["local-fixture", "complete_loop", "observed", "done"],
            ),
            "markdown" => (
                "dev",
                &["step", "README.md", "before\n", "after\n", "approved"],
            ),
            _ => unreachable!(),
        };
        Command::new(env!("CARGO_BIN_EXE_steerbox"))
            .env_clear()
            .current_dir(root)
            .args([group, command])
            .arg(config.config_path())
            .args(["project", "goal", loop_id, task_id])
            .args(args)
            .output()
            .unwrap()
    };

    let before = snapshot(root);
    let denied = run("child-loop", "child-task");
    assert!(
        !denied.status.success(),
        "{command} reused {kind}: {denied:?}"
    );
    assert!(!String::from_utf8_lossy(&denied.stdout).contains("started"));
    assert!(!config.events_path().exists());
    assert_eq!(snapshot(root), before);

    let allowed = run(next_loop, next_task);
    assert!(allowed.status.success(), "{allowed:?}");
    let events = EventLog::open(config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    for name in ["loop_started", "loop_completed"] {
        let mut matching = events.iter().filter(|e| e.event_type == name);
        assert_eq!(
            matching.next().unwrap().loop_run_id.as_deref(),
            Some(next_loop)
        );
        assert!(matching.next().is_none());
    }
    assert_eq!(fs::read_to_string(marker).unwrap(), contents);
    let expected = if command == "markdown" {
        "after\n"
    } else {
        "before\n"
    };
    assert_eq!(fs::read_to_string(readme).unwrap(), expected);
}

#[test]
fn readonly_respects_child_loop() {
    check("readonly", "loop");
}

#[test]
fn readonly_respects_child_task() {
    check("readonly", "task");
}

#[test]
fn fixture_respects_child_loop() {
    check("fixture", "loop");
}

#[test]
fn fixture_respects_child_task() {
    check("fixture", "task");
}

#[test]
fn markdown_respects_child_loop() {
    check("markdown", "loop");
}

#[test]
fn markdown_respects_child_task() {
    check("markdown", "task");
}

fn check_writer(group: &str, command: &str, args: &[&str]) {
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let (project, config) = isolated_project();
    let run = |group: &str, command: &str, args: &[&str]| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_steerbox"))
            .env_clear()
            .current_dir(project.path())
            .args([group, command])
            .arg(config.config_path())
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
                panic!("{group} {command} blocked on the run writer");
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        child.wait_with_output().unwrap()
    };

    let mut log = EventLog::open(config.events_path()).unwrap();
    let guard = log.try_run_writer().unwrap();
    let denied = run(group, command, args);
    assert!(!denied.status.success(), "{denied:?}");
    assert!(
        String::from_utf8_lossy(&denied.stderr).contains("busy"),
        "{denied:?}"
    );
    assert!(!String::from_utf8_lossy(&denied.stdout).contains("started"));
    let readme = project.path().join("README.md");
    assert_eq!(fs::read_to_string(&readme).unwrap(), "before\n");

    let request = serde_json::json!({
        "command_id":"cmd", "actor_ref":"user", "project_id":"project",
        "goal_id":"goal", "task_run_id":"task", "loop_run_id":"loop",
        "command_kind":"steer", "correlation_id":"corr",
        "expected_object_version":null, "requested_at":"2026-10-11T00:00:00Z",
        "payload":{"instruction":"report progress"}
    })
    .to_string();
    for (action, arg) in [("submit", request.as_str()), ("show", "cmd")] {
        let output = run("command", action, &[arg]);
        assert!(output.status.success(), "{output:?}");
        let metadata: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(metadata["command_id"], "cmd");
        assert_eq!(metadata["status"], "pending");
    }
    let list = run("event", "list", &[]);
    assert!(list.status.success(), "{list:?}");
    assert_eq!(String::from_utf8(list.stdout).unwrap().trim(), "events=0");
    drop(guard);
    drop(log);

    let allowed = run(group, command, args);
    assert!(allowed.status.success(), "{allowed:?}");
    let events = EventLog::open(config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    if command == "append" {
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_id, "event-1");
    } else {
        for kind in ["loop_started", "loop_completed"] {
            assert_eq!(events.iter().filter(|e| e.event_type == kind).count(), 1);
        }
    }
    if command == "markdown" {
        assert_eq!(fs::read_to_string(readme).unwrap(), "after\n");
    }
}

#[test]
fn readonly_respects_run_writer() {
    check_writer(
        "loop",
        "readonly",
        &["project", "goal", "loop", "task", "step", "inspect", "done"],
    );
}

#[test]
fn fixture_respects_run_writer() {
    check_writer(
        "loop",
        "fixture",
        &[
            "project",
            "goal",
            "loop",
            "task",
            "local-fixture",
            "complete_loop",
            "observed",
            "done",
        ],
    );
}

#[test]
fn markdown_respects_run_writer() {
    check_writer(
        "dev",
        "markdown",
        &[
            "project",
            "goal",
            "loop",
            "task",
            "step",
            "README.md",
            "before\n",
            "after\n",
            "approved",
        ],
    );
}

#[test]
fn event_append_respects_run_writer() {
    check_writer(
        "event",
        "append",
        &["observation", "project", "project", "event-1", "corr"],
    );
}
