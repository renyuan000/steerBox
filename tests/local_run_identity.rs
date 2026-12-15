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

fn check(command: &str, kind: &str) {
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
