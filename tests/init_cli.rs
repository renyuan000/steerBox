use std::fs;
use std::process::{Command, Output};
use steerbox::runtime_config::RuntimeConfig;

const COMMANDS: [&[&str]; 3] = [&["init"], &["setup"], &["runtime", "init"]];

fn project() -> (tempfile::TempDir, RuntimeConfig) {
    fs::create_dir_all("/temp/steerbox").unwrap();
    let dir = tempfile::Builder::new()
        .prefix("init-cli-")
        .tempdir_in("/temp/steerbox")
        .unwrap();
    let name = dir.path().file_name().unwrap().to_str().unwrap();
    let config = RuntimeConfig::default_for_project(name).unwrap();
    (dir, config)
}

fn run(command: &[&str], args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_steerbox"))
        .args(command)
        .args(args)
        .output()
        .unwrap()
}

fn assert_no_staged_config(config: &RuntimeConfig) {
    for entry in fs::read_dir(&config.data_root).unwrap() {
        let name = entry.unwrap().file_name();
        assert!(!name.to_string_lossy().starts_with(".config-"), "{name:?}");
    }
}

#[test]
fn all_init_commands_create_the_same_runtime_layout() {
    for command in COMMANDS {
        let (_dir, config) = project();
        let output = run(command, &[&config.project_ref]);
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!(
                "initialized project={} data_root={}\nconfig={}\nevent_log={}\n",
                config.project_ref,
                config.data_root.display(),
                config.config_path().display(),
                config.events_path().display()
            )
        );
        let saved = RuntimeConfig::load(config.config_path()).unwrap();
        assert_eq!(saved.project_ref, config.project_ref);
        assert_eq!(saved.data_root, config.data_root);
        assert!(saved.events_path().is_file());
    }
}

#[test]
fn failed_event_log_open_preserves_history_and_allows_retry() {
    for command in COMMANDS {
        let (dir, config) = project();
        let events = config.events_path();
        fs::create_dir_all(events.parent().unwrap()).unwrap();
        let history = b"unfinished record";
        fs::write(&events, history).unwrap();

        let failed = run(command, &[&config.project_ref]);
        assert_eq!(failed.status.code(), Some(1), "{failed:?}");
        assert!(failed.stdout.is_empty());
        assert_eq!(fs::read(&events).unwrap(), history);
        assert!(!config.config_path().exists());

        let preserved = dir.path().join("preserved.jsonl");
        fs::rename(&events, &preserved).unwrap();
        let retry = run(command, &[&config.project_ref]);
        assert!(retry.status.success(), "{retry:?}");
        let saved = RuntimeConfig::load(config.config_path()).unwrap();
        assert_eq!(saved.project_ref, config.project_ref);
        assert!(events.is_file());
        assert_eq!(fs::read(preserved).unwrap(), history);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn partial_config_write_leaves_no_config_and_allows_retry() {
    use std::os::unix::process::CommandExt;

    let (_dir, config) = project();
    let mut child = Command::new(env!("CARGO_BIN_EXE_steerbox"));
    child.args(["init", &config.project_ref]);
    // SAFETY: only async-signal-safe calls in the child. Return EFBIG on the
    // second write instead of terminating the process with SIGXFSZ.
    unsafe {
        child.pre_exec(|| {
            let limit = libc::rlimit {
                rlim_cur: 16,
                rlim_max: 16,
            };
            if libc::signal(libc::SIGXFSZ, libc::SIG_IGN) == libc::SIG_ERR
                || libc::setrlimit(libc::RLIMIT_FSIZE, &limit) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let failed = child.output().unwrap();
    assert_eq!(failed.status.code(), Some(1), "{failed:?}");
    assert!(config.events_path().is_file());
    assert!(!config.config_path().exists());
    assert_no_staged_config(&config);

    let retry = run(&["setup"], &[&config.project_ref]);
    assert!(retry.status.success(), "{retry:?}");
    RuntimeConfig::load(config.config_path()).unwrap();
}

#[test]
fn concurrent_initializers_have_one_winner() {
    let (_dir, config) = project();
    let children = ["init", "setup"].map(|cmd| {
        Command::new(env!("CARGO_BIN_EXE_steerbox"))
            .args([cmd, &config.project_ref])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    });
    let results = children.map(|child| child.wait_with_output().unwrap());
    assert_eq!(results.iter().filter(|r| r.status.success()).count(), 1);
    let failed = results.iter().find(|r| !r.status.success()).unwrap();
    assert!(String::from_utf8_lossy(&failed.stderr).contains("configuration already exists"));
    assert_no_staged_config(&config);
    assert_eq!(
        RuntimeConfig::load(config.config_path())
            .unwrap()
            .project_ref,
        config.project_ref
    );
}

#[test]
fn existing_config_is_never_replaced() {
    let (_dir, config) = project();
    let path = config.config_path();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, b"legacy config").unwrap();
    for command in COMMANDS {
        let output = run(command, &[&config.project_ref]);
        assert_eq!(output.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&output.stderr).contains("configuration already exists"));
        assert_eq!(fs::read(&path).unwrap(), b"legacy config");
        assert!(!config.events_path().exists());
    }
}

#[test]
fn invalid_arguments_fail_before_writing_and_show_usage() {
    for command in COMMANDS {
        let (dir, config) = project();
        let missing = run(command, &[]);
        assert_eq!(missing.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&missing.stderr);
        assert!(stderr.contains("missing project_ref"));
        for entry in COMMANDS {
            assert!(stderr.contains(&format!("steerbox {} <project_ref>", entry.join(" "))));
        }
        assert_eq!(run(command, &[""]).status.code(), Some(1));
        if command == ["runtime", "init"] {
            continue;
        }
        for args in [&[config.project_ref.as_str(), "extra"][..], &["--force"]] {
            let output = run(command, args);
            assert_eq!(output.status.code(), Some(1), "{output:?}");
            assert!(output.stdout.is_empty());
        }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
