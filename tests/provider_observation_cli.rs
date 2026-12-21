use std::{
    fs,
    process::{Command, Output},
};
use steerbox::{model_call_store::ModelCallStore, runtime_config::RuntimeConfig};

const PROTOCOLS: [&str; 3] = [
    "openai-compatible-chat",
    "openai-responses",
    "anthropic-messages",
];

struct Fixture {
    _directory: tempfile::TempDir,
    config: RuntimeConfig,
}

impl Fixture {
    fn new(protocol: &str) -> Self {
        fs::create_dir_all("/temp/steerbox").unwrap();
        let directory = tempfile::Builder::new()
            .prefix("observation-cli-")
            .tempdir_in("/temp/steerbox")
            .unwrap();
        let config = RuntimeConfig::from_json_str(&serde_json::json!({
            "schema_version":1, "project_ref":directory.path().file_name().unwrap().to_str().unwrap(),
            "data_root":directory.path(), "model_profiles":[{
                "model_id":"fixture-model", "provider":"relay", "endpoint_protocol":protocol,
                "endpoint":"https://fixture.example.test/v1", "auth_ref":"env:SYNTHETIC_PREFLIGHT_ONLY",
                "capabilities":["text"]
            }]
        }).to_string()).unwrap();
        config.write_json(config.config_path()).unwrap();
        Self {
            _directory: directory,
            config,
        }
    }

    fn args(&self, command: &str) -> Vec<String> {
        vec![
            "loop".into(),
            command.into(),
            self.config.config_path().display().to_string(),
            "project".into(),
            "goal".into(),
            "loop".into(),
            "task".into(),
            "fixture-model".into(),
            "Inspect".into(),
            "Synthetic observation must not be echoed".into(),
        ]
    }
}

fn invoke(args: &[String]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_steerbox"))
        .args(args)
        .env_clear()
        .env("SYNTHETIC_PREFLIGHT_ONLY", "synthetic\ninvalid")
        .output()
        .unwrap()
}

#[test]
fn three_protocol_preflight_is_offline_and_does_not_create_runtime_files() {
    for protocol in PROTOCOLS {
        for timeout in [None, Some("1"), Some("120000")] {
            let fixture = Fixture::new(protocol);
            let before = fs::read(fixture.config.config_path()).unwrap();
            let mut args = fixture.args("preflight-provider");
            args.extend(["--credential-source".into(), "env".into()]);
            if let Some(timeout) = timeout {
                args.extend([
                    "--total-timeout-ms".into(),
                    timeout.into(),
                    "--recover-once".into(),
                ]);
            }
            let output = invoke(&args);
            assert!(
                output.status.success(),
                "{protocol}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let recovery = timeout
                .map(|t| format!("once total_timeout_ms={t}"))
                .unwrap_or_else(|| "disabled".into());
            assert_eq!(String::from_utf8_lossy(&output.stdout), format!(
                "preflight=passed scope=observation recovery={recovery} credentials=not_checked transport=not_checked history=not_checked\n"));
            assert!(output.stderr.is_empty());
            assert_eq!(fs::read(fixture.config.config_path()).unwrap(), before);
            assert_eq!(fs::read_dir(&fixture.config.data_root).unwrap().count(), 1);
            assert!(!fixture.config.events_path().parent().unwrap().exists());
        }
    }
}

#[test]
fn recovery_flags_are_strictly_validated_before_loading_config_for_both_commands() {
    let fixture = Fixture::new(PROTOCOLS[0]);
    for command in ["provider", "preflight-provider"] {
        for invalid in [
            vec!["--recover-once"],
            vec!["--total-timeout-ms", "10"],
            vec!["--recover-once", "--total-timeout-ms"],
            vec![
                "--recover-once",
                "--recover-once",
                "--total-timeout-ms",
                "10",
            ],
            vec![
                "--recover-once",
                "--total-timeout-ms",
                "10",
                "--total-timeout-ms",
                "20",
            ],
            vec!["--recover-once", "--total-timeout-ms", "0"],
            vec!["--recover-once", "--total-timeout-ms", "120001"],
            vec![
                "--recover-once",
                "--total-timeout-ms",
                "18446744073709551616",
            ],
            vec!["--recover-once", "--total-timeout-ms", "-1"],
            vec!["--recover-once", "--total-timeout-ms", "+1"],
            vec!["--recover-once", "--total-timeout-ms", "1.5"],
            vec!["--recover-once", "--total-timeout-ms", ""],
            vec!["--credential-source", "env", "--credential-source", "env"],
            vec![
                "--recover-once",
                "--total-timeout-ms",
                "10",
                "--api-key",
                "private-value",
            ],
        ] {
            let mut args = fixture.args(command);
            args[2] = fixture
                .config
                .data_root
                .join("absent.json")
                .display()
                .to_string();
            args.extend(invalid.into_iter().map(String::from));
            let output = invoke(&args);
            assert!(!output.status.success());
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(stderr.contains("invalid provider options"), "{stderr}");
            assert!(!stderr.contains("configuration file read failed"));
            assert!(!stderr.contains("private-value"));
            assert!(!fixture.config.events_path().parent().unwrap().exists());
        }
    }
}

#[test]
fn all_protocols_default_to_fail_closed_credentials_without_recovery() {
    for recover in [false, true] {
        for protocol in PROTOCOLS {
            let fixture = Fixture::new(protocol);
            fs::create_dir(fixture.config.events_path().parent().unwrap()).unwrap();
            let mut args = fixture.args("provider");
            if recover {
                args.extend([
                    "--recover-once".into(),
                    "--total-timeout-ms".into(),
                    "5000".into(),
                ]);
            }
            let output = invoke(&args);
            assert!(!output.status.success());
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                !stderr.contains("does not match"),
                "wrong transport: {protocol}: {stderr}"
            );
            assert!(!stderr.contains("synthetic\ninvalid"));
            assert!(!String::from_utf8_lossy(&output.stdout).contains("loop_status=Completed"));
            let calls = ModelCallStore::open(fixture.config.model_calls_path()).unwrap();
            assert!(calls.read_all().unwrap().is_empty());
            let failures = calls.read_failures().unwrap();
            assert_eq!(failures.len(), 1, "{protocol}");
            assert_eq!(failures[0].failure_class, "authentication", "{protocol}");
            let events = fs::read_to_string(fixture.config.events_path()).unwrap();
            assert!(!events.contains("model_recovery_planned"));
            assert!(!events.contains("loop_completed"));
            assert!(fixture.config.state_path().is_file());
        }
    }
}

#[test]
fn preflight_rejects_only_the_step_ids_reserved_by_the_selected_observation() {
    let fixture = Fixture::new(PROTOCOLS[0]);
    for (id, retry, allowed) in [
        ("step-1", false, false),
        ("step-1", true, false),
        ("step-2", false, true),
        ("step-2", true, false),
        ("step-3", true, true),
    ] {
        let mut args = fixture.args("preflight-provider");
        args[5] = id.into();
        if retry {
            args.extend([
                "--recover-once".into(),
                "--total-timeout-ms".into(),
                "1000".into(),
            ]);
        }
        let output = invoke(&args);
        assert_eq!(output.status.success(), allowed, "{id} retry={retry}");
        assert!(!fixture.config.events_path().parent().unwrap().exists());
        assert!(!String::from_utf8_lossy(&output.stderr).contains("Synthetic observation"));
    }
}

#[test]
fn invalid_model_preflight_does_not_create_runtime_files_or_echo_observation() {
    let fixture = Fixture::new(PROTOCOLS[0]);
    let mut args = fixture.args("preflight-provider");
    args[7] = "missing-model".into();
    let output = invoke(&args);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("model profile not found"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("Synthetic observation"));
    assert!(!fixture.config.events_path().parent().unwrap().exists());
}
