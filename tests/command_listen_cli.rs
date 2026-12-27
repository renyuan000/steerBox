#![cfg(unix)]

use serde_json::{json, Value};
use std::{
    fs,
    io::Write,
    process::{Command, Stdio},
};
use steerbox::{
    runtime_config::RuntimeConfig,
    user_command_inbox::{CommandKind, CommandStatus, UserCommand, UserCommandInbox},
};

fn fixture() -> (tempfile::TempDir, RuntimeConfig) {
    fs::create_dir_all("/temp/steerbox").unwrap();
    let root = tempfile::Builder::new()
        .prefix("command-listen-")
        .tempdir_in("/temp/steerbox")
        .unwrap();
    let project = root.path().file_name().unwrap().to_str().unwrap();
    let mut config = RuntimeConfig::default_for_project(project).unwrap();
    config.data_root = root.path().to_path_buf();
    config.write_json(root.path().join("config.json")).unwrap();
    (root, config)
}

fn invoke(config: &RuntimeConfig, input: &[u8], extra: &[&str]) -> std::process::Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_steerbox"))
        .env_clear()
        .args(["command", "listen"])
        .arg(config.config_path())
        .args(extra)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(input).unwrap();
    drop(stdin);
    child.wait_with_output().unwrap()
}

#[test]
fn listen_submits_user_commands_from_os_stdin_and_prints_metadata_only() {
    let (_root, config) = fixture();
    let command = UserCommand::new(
        "listen-cancel-1",
        "operator",
        &config.project_ref,
        "goal",
        "task",
        "loop",
        CommandKind::Pause,
        "listen-cancel-1",
        json!({"sentinel":"private-payload-sentinel"}),
    )
    .unwrap();
    let input = format!("{}\n", serde_json::to_string(&command).unwrap());
    let output = invoke(&config, input.as_bytes(), &[]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    let line = String::from_utf8(output.stdout).unwrap();
    assert!(!line.contains("private-payload-sentinel"));
    let metadata: Value = serde_json::from_str(line.trim()).unwrap();
    assert_eq!(metadata["command_id"], "listen-cancel-1");
    assert_eq!(metadata["command_kind"], "pause");
    assert_eq!(metadata["status"], "pending");
    assert_eq!(metadata["payload_omitted"], true);
    assert!(metadata.get("payload").is_none());

    let entry = UserCommandInbox::open(config.commands_path())
        .latest("listen-cancel-1")
        .unwrap();
    assert_eq!(entry.status, CommandStatus::Pending);
    assert_eq!(entry.command.command_kind, CommandKind::Pause);
    assert_eq!(
        entry.command.payload,
        json!({"sentinel":"private-payload-sentinel"})
    );
}

#[test]
fn listen_rejects_bad_stdin_and_extra_arguments() {
    let (_root, config) = fixture();
    for input in [
        b"not-json\n".as_slice(),
        b"{\"command_id\":\"missing-fields\"}\n".as_slice(),
        b"partial-line-without-lf".as_slice(),
    ] {
        let output = invoke(&config, input, &[]);
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        assert!(!output.stderr.is_empty());
        assert!(UserCommandInbox::open(config.commands_path())
            .read_all()
            .unwrap()
            .is_empty());
    }

    let output = invoke(&config, b"", &["--unexpected"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(UserCommandInbox::open(config.commands_path())
        .read_all()
        .unwrap()
        .is_empty());
}
