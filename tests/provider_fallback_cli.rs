//! Offline acceptance plan:
//! 1. Exercise both production command parsers with synthetic profiles.
//! 2. Preflight all nine primary/backup protocol pairs and a two-hop chain.
//! 3. Verify default authentication failure stops at the primary.
//! 4. See provider_fallback_run.rs for the injected cross-protocol send order.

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
const CHAIN: [&str; 4] = ["--fallback-model", "second", "--fallback-model", "third"];
const OBSERVATION: &str = "synthetic-fallback-observation";

struct Fixture {
    directory: tempfile::TempDir,
    config: RuntimeConfig,
    original_config: Vec<u8>,
}

impl Fixture {
    fn new(primary: &str, backup: &str) -> Self {
        fs::create_dir_all("/temp/steerbox").unwrap();
        let directory = tempfile::Builder::new()
            .prefix("fallback-cli-")
            .tempdir_in("/temp/steerbox")
            .unwrap();
        let profile = |id: &str, protocol: &str| {
            serde_json::json!({
                "model_id": id,
                "wire_model": format!("wire-{id}"),
                "provider": format!("relay-{id}"),
                "endpoint_protocol": protocol,
                "endpoint": format!("https://{id}.example.test/v1"),
                "auth_ref": "env:SYNTHETIC_FALLBACK_ONLY",
                "capabilities": ["text"]
            })
        };
        let config = RuntimeConfig::from_json_str(
            &serde_json::json!({
                "schema_version": 1,
                "data_root": directory.path(),
                "project_ref": directory.path().file_name().unwrap().to_str().unwrap(),
                "model_profiles": [
                    profile("first", primary),
                    profile("third", PROTOCOLS[2]),
                    profile("second", backup)
                ]
            })
            .to_string(),
        )
        .unwrap();
        config.write_json(config.config_path()).unwrap();
        let original_config = fs::read(config.config_path()).unwrap();
        Self {
            directory,
            config,
            original_config,
        }
    }

    fn invoke(&self, command: &str, options: &[&str], missing_config: bool) -> Output {
        let path = if missing_config {
            self.directory.path().join("absent.json")
        } else {
            self.config.config_path()
        };
        let output = Command::new(env!("CARGO_BIN_EXE_steerbox"))
            .env_clear()
            .args(["loop", command])
            .arg(path)
            .args([
                "project",
                "goal",
                "loop",
                "task",
                "first",
                "Inspect",
                OBSERVATION,
            ])
            .args(options)
            .output()
            .unwrap();
        for stream in [&output.stdout, &output.stderr] {
            let text = String::from_utf8_lossy(stream);
            assert!(!text.contains(OBSERVATION));
            assert!(!text.contains("SYNTHETIC_FALLBACK_ONLY"));
        }
        output
    }

    fn assert_config_only(&self) {
        assert_eq!(
            fs::read(self.config.config_path()).unwrap(),
            self.original_config
        );
        assert_eq!(fs::read_dir(self.directory.path()).unwrap().count(), 1);
    }

    fn preflight(&self, options: &[&str], expected: Option<(usize, u64)>) {
        let output = self.invoke("preflight-provider", options, false);
        self.assert_config_only();
        assert!(
            output.status.success(),
            "{options:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stderr.is_empty());
        let stdout = String::from_utf8(output.stdout).unwrap();
        for field in [
            "preflight=passed",
            "scope=observation",
            "credentials=not_checked",
            "transport=not_checked",
            "history=not_checked",
        ] {
            assert!(
                stdout.split_whitespace().any(|item| item == field),
                "{stdout}"
            );
        }
        if let Some((count, timeout)) = expected {
            let summary = format!("fallback_count={count} total_timeout_ms={timeout}");
            assert!(
                format!("{} ", stdout.trim_end()).contains(&format!(" {summary} ")),
                "{stdout}"
            );
        } else {
            assert!(stdout.contains("recovery=disabled"));
        }
    }
}

#[test]
fn no_fallback_keeps_offline_preflight() {
    Fixture::new(PROTOCOLS[0], PROTOCOLS[1]).preflight(&[], None);
}

#[test]
fn one_fallback_accepts_all_primary_and_backup_protocol_pairs() {
    for primary in PROTOCOLS {
        for backup in PROTOCOLS {
            Fixture::new(primary, backup).preflight(&CHAIN[..2], Some((1, 120000)));
        }
    }
}

#[test]
fn repeated_fallback_profiles_pass_three_protocol_preflight() {
    let fixture = Fixture::new(PROTOCOLS[0], PROTOCOLS[1]);
    fixture.preflight(&CHAIN, Some((2, 120000)));
    fixture.preflight(
        &[
            "--total-timeout-ms",
            "5000",
            "--fallback-model",
            "third",
            "--credential-source",
            "env",
            "--fallback-model",
            "second",
        ],
        Some((2, 5000)),
    );
    fixture.preflight(
        &["--fallback-model", "second", "--total-timeout-ms", "1"],
        Some((1, 1)),
    );
}

#[test]
fn each_fallback_resolves_by_profile_id_before_runtime_files_are_opened() {
    let fixture = Fixture::new(PROTOCOLS[0], PROTOCOLS[1]);
    for command in ["provider", "preflight-provider"] {
        for (first, last) in [
            ("missing", "third"),
            ("second", "missing"),
            ("second", "wire-third"),
        ] {
            let options = ["--fallback-model", first, "--fallback-model", last];
            let output = fixture.invoke(command, &options, false);
            fixture.assert_config_only();
            assert!(!output.status.success());
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                stderr.contains("model profile not found"),
                "{command}: {stderr}"
            );
        }
    }
}

#[test]
fn malformed_fallback_and_recovery_conflicts_fail_before_config_load() {
    let fixture = Fixture::new(PROTOCOLS[0], PROTOCOLS[1]);
    let recovery = ["--recover-once", "--total-timeout-ms", "5000"];
    for command in ["provider", "preflight-provider"] {
        for options in [
            vec!["--fallback-model"],
            vec!["--fallback-model", ""],
            vec!["--fallback-model", "--recover-once"],
            [&CHAIN[..], &["--fallback-model", "fourth"]].concat(),
            [&CHAIN[..], &["--total-timeout-ms", "0"]].concat(),
            [&CHAIN[..], &["--total-timeout-ms", "120001"]].concat(),
            [
                &CHAIN[..],
                &["--total-timeout-ms", "1", "--total-timeout-ms", "2"],
            ]
            .concat(),
            [&CHAIN[..], &recovery[..]].concat(),
            [&recovery[..], &CHAIN[..]].concat(),
        ] {
            let output = fixture.invoke(command, &options, true);
            assert!(!output.status.success());
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(stderr.contains("invalid provider options"), "{stderr}");
            assert!(!stderr.contains("configuration file read failed"));
            fixture.assert_config_only();
        }
    }
}

#[test]
fn unconfigured_resolver_stops_at_primary_without_fallback_or_recovery() {
    for protocol in PROTOCOLS {
        let fixture = Fixture::new(protocol, PROTOCOLS[1]);
        fs::create_dir(fixture.config.events_path().parent().unwrap()).unwrap();
        let output = fixture.invoke("provider", &CHAIN, false);
        assert!(!output.status.success());
        assert!(!String::from_utf8_lossy(&output.stdout).contains("loop_status=Completed"));
        let calls = ModelCallStore::open(fixture.config.model_calls_path()).unwrap();
        let failures = calls.read_failures().unwrap();
        assert_eq!(
            failures.len(),
            1,
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(failures[0].model_id, "first");
        assert_eq!(failures[0].failure_class, "authentication");
        assert!(calls.read_all().unwrap().is_empty());
        let events = fs::read_to_string(fixture.config.events_path()).unwrap();
        assert!(!events.contains("model_route_fallback"));
        assert!(!events.contains("model_recovery_planned"));
        assert!(!events.contains("loop_completed"));
        assert!(fixture.config.state_path().is_file());
    }
}
