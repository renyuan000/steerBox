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
        .env_clear()
        .args(command)
        .args(args)
        .output()
        .unwrap()
}

const RELAY: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/examples/relay-profile.json");

mod token_limit {
    use super::*;

    fn invoke(config: &RuntimeConfig, args: &[&str], expected: Option<&str>, read_only: bool) {
        let path = config.config_path();
        let before = fs::read(&path).unwrap();
        // Make even an immediate rewrite of identical bytes observable.
        if read_only {
            fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH)
                .unwrap();
        }
        let output = run(&["config", "token-limit", path.to_str().unwrap()], args);
        if let Some(value) = expected {
            assert!(output.status.success(), "{args:?}");
            assert!(output.stderr.is_empty());
            assert_eq!(
                output.stdout,
                format!("reported_token_limit={value}\n").as_bytes()
            );
        } else {
            assert_eq!(output.status.code(), Some(1), "{args:?}");
            assert!(output.stdout.is_empty());
        }
        if read_only {
            assert!(fs::read(&path).unwrap() == before, "{args:?}");
            assert_eq!(
                fs::metadata(&path).unwrap().modified().unwrap(),
                std::time::UNIX_EPOCH,
                "{args:?}"
            );
        }
    }

    #[test]
    fn query_is_read_only_and_updates_preserve_other_config_fields() {
        let (_dir, mut config) = project();
        let (source_dir, mut source) = project();
        source.model_profiles = RuntimeConfig::load(RELAY).unwrap().model_profiles;
        source.reported_token_limit = None;
        let template = source_dir.path().join("template.json");
        source.write_json(&template).unwrap();
        let args = [
            config.project_ref.as_str(),
            "--template",
            template.to_str().unwrap(),
        ];
        assert!(run(&["init"], &args).status.success());
        config.model_profiles = source.model_profiles;
        let lock = config.data_root.join("config.json.lock");
        assert!(!lock.exists());
        invoke(&config, &[], Some("unset"), true);
        assert!(!lock.exists());

        let max = "18446744073709551615";
        for (old, new, value) in [("unset", "0", 0), ("0", max, u64::MAX), (max, "42", 42)] {
            let args = ["--expect", old, "--set", new];
            invoke(&config, &args, Some(new), false);
            config.reported_token_limit = Some(value);
            assert!(RuntimeConfig::load(config.config_path()).unwrap() == config);
            invoke(&config, &[], Some(new), true);
            invoke(&config, &["--expect", new, "--set", new], Some(new), true);
        }
    }

    #[test]
    fn rejects_stale_expectations_invalid_numbers_and_malformed_arguments() {
        let (_dir, config) = project();
        assert!(run(&["init"], &[&config.project_ref]).status.success());
        invoke(&config, &["--expect", "0", "--set", "7"], None, true);
        invoke(
            &config,
            &["--expect", "unset", "--set", "0"],
            Some("0"),
            false,
        );
        for stale in ["unset", "1"] {
            invoke(&config, &["--expect", stale, "--set", "7"], None, true);
        }
        for invalid in [
            "",
            "-0",
            "-1",
            "+0",
            " 0",
            "0 ",
            "0x0",
            "1.5",
            "18446744073709551616",
        ] {
            invoke(&config, &["--expect", invalid, "--set", "7"], None, true);
            invoke(&config, &["--expect", "0", "--set", invalid], None, true);
        }
        for args in [
            &["--expect"][..],
            &["--expect", "0"],
            &["--set", "7"],
            &["--expect", "0", "--set"],
            &["--expect", "0", "--set", "unset"],
            &["--expect", "0", "--set", "7", "extra"],
            &["--expect", "0", "--expect", "0", "--set", "7"],
            &["--expect", "0", "--set", "7", "--set", "8"],
        ] {
            invoke(&config, args, None, true);
        }
    }
}

mod import_profile {
    use super::*;
    use std::path::Path;

    const MODEL: &str = "selected-model";

    fn template() -> (tempfile::TempDir, RuntimeConfig) {
        let (dir, mut source) = project();
        let mut selected = RuntimeConfig::load(RELAY).unwrap().model_profiles.remove(0);
        selected.model_id = MODEL.into();
        selected.endpoint = "https://private-import.example.invalid/v1".into();
        selected.auth_ref = Some("env:SYNTHETIC_IMPORT_PRIVATE".into());
        let mut other = selected.clone();
        other.model_id = "unselected-model".into();
        source.model_profiles = vec![other, selected];
        source.reported_token_limit = Some(999);
        source.write_json(source.config_path()).unwrap();
        (dir, source)
    }

    fn invoke(target: &Path, args: &[&str], expected: Option<&str>) {
        let before = fs::read(target).unwrap();
        let output = run(
            &["config", "import-profile", target.to_str().unwrap()],
            args,
        );
        for bytes in [&output.stdout, &output.stderr] {
            let text = String::from_utf8_lossy(bytes);
            for marker in [
                "private-import",
                "SYNTHETIC_IMPORT_PRIVATE",
                "private-argument",
                "unselected-model",
                "/temp/steerbox/",
            ] {
                assert!(!text.contains(marker), "import leaked fixture metadata");
            }
        }
        if let Some(message) = expected {
            assert!(output.status.success());
            assert!(output.stderr.is_empty());
            assert!(output.stdout == message.as_bytes());
        } else {
            assert_eq!(output.status.code(), Some(1));
            assert!(output.stdout.is_empty());
        }
        if expected != Some("profile=imported\n") {
            assert!(fs::read(target).unwrap() == before);
        }
    }

    #[test]
    fn busy_project_rejects_import_then_accepts_it_after_unlock() {
        let (_dir, dest) = project();
        assert!(run(&["init"], &[&dest.project_ref]).status.success());
        let target = dest.config_path();
        let lock = fs::File::create(dest.data_root.join("config.json.lock")).unwrap();
        lock.try_lock().unwrap();
        let args = ["--template", RELAY, "--model", "relay-chat"];
        invoke(&target, &args, None);
        drop(lock);
        invoke(&target, &args, Some("profile=imported\n"));
        assert_no_staged_config(&dest);
    }

    #[test]
    fn imports_only_selected_profile_into_empty_and_populated_projects() {
        let (_source_dir, source) = template();
        let template_path = source.config_path();
        let original = fs::read(&template_path).unwrap();
        let template = template_path.to_str().unwrap();
        let args = ["--template", template, "--model", MODEL];
        for populated in [false, true] {
            let (_dir, mut expected) = project();
            let mut init = vec![expected.project_ref.as_str()];
            let seed = source.data_root.join("seed.json");
            if populated {
                let mut existing = RuntimeConfig::load(RELAY).unwrap();
                existing.reported_token_limit = Some(123);
                existing.write_json(&seed).unwrap();
                init.extend(["--template", seed.to_str().unwrap()]);
                expected.model_profiles = existing.model_profiles;
                expected.reported_token_limit = Some(123);
            }
            assert!(run(&["init"], &init).status.success());
            let target = expected.config_path();
            assert!(RuntimeConfig::load(&target).unwrap() == expected);
            invoke(&target, &args, Some("profile=imported\n"));
            let mut actual = RuntimeConfig::load(&target).unwrap();
            let selected = actual
                .model_profiles
                .iter()
                .position(|p| p.model_id == MODEL)
                .expect("selected profile was imported");
            assert!(actual.model_profiles.remove(selected) == source.model_profiles[1]);
            assert!(actual == expected);
            invoke(&target, &args, Some("profile=unchanged\n"));
            assert!(fs::read(&template_path).unwrap() == original);
            assert_no_staged_config(&expected);
        }
    }

    #[test]
    fn rejects_conflicts_missing_models_and_invalid_arguments_without_writes() {
        let (_source_dir, mut source) = template();
        let (_dir, dest) = project();
        let path = source.config_path();
        let template = path.to_str().unwrap();
        let target = dest.config_path();
        assert!(run(&["init"], &[&dest.project_ref]).status.success());
        for args in [
            &["--template", template, "--model", "private-argument"][..],
            &["--template", template],
            &["--model", MODEL],
            &["--template", template, "--model"],
            &["--template", template, "--model", MODEL, "--model", MODEL],
            &[
                "--template",
                template,
                "--model",
                MODEL,
                "--template",
                template,
            ],
            &["--template", template, "--model", MODEL, "--unknown"],
        ] {
            invoke(&target, args, None);
        }
        let args = ["--template", template, "--model", MODEL];
        invoke(&target, &args, Some("profile=imported\n"));
        source.model_profiles[1].endpoint =
            "https://private-import-conflict.example.invalid/v1".into();
        source.write_json(&path).unwrap();
        invoke(&target, &args, None);
        assert_no_staged_config(&dest);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_destination_and_template_without_replacing_links() {
        use std::os::unix::fs::symlink;

        for link_target in [true, false] {
            let (_source_dir, source) = template();
            let (_dir, dest) = project();
            assert!(run(&["init"], &[&dest.project_ref]).status.success());
            let target = dest.config_path();
            let template = source.config_path();
            let original = fs::read(&template).unwrap();
            let link = if link_target { &target } else { &template };
            let backing = link.with_file_name("private-import-backing.json");
            fs::rename(link, &backing).unwrap();
            symlink(&backing, link).unwrap();
            invoke(
                &target,
                &["--template", template.to_str().unwrap(), "--model", MODEL],
                None,
            );
            assert!(fs::read_link(link).unwrap() == backing);
            assert!(fs::read(&template).unwrap() == original);
            assert_no_staged_config(&dest);
        }
    }
}

#[test]
fn relay_template_initializes_a_new_project_and_passes_offline_preflight() {
    let source = RuntimeConfig::load(RELAY).unwrap();
    let original = fs::read(RELAY).unwrap();
    for command in ["init", "setup"] {
        let (_dir, mut expected) = project();
        let output = run(&[command], &[&expected.project_ref, "--template", RELAY]);
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
        assert_ne!(source.project_ref, expected.project_ref);
        assert_ne!(source.data_root, expected.data_root);
        expected.model_profiles = source.model_profiles.clone();
        expected.reported_token_limit = source.reported_token_limit;
        let path = expected.config_path();
        assert!(RuntimeConfig::load(&path).unwrap() == expected);
        assert!(expected.events_path().is_file());
        let config = path.to_str().unwrap();
        let profiles = run(&["config", "profiles"], &[config]);
        assert!(profiles.status.success());
        assert!(profiles.stderr.is_empty());
        let rows: serde_json::Value = serde_json::from_slice(&profiles.stdout).unwrap();
        assert!(
            rows == serde_json::json!([{
                "model_id": "relay-chat",
                "wire_model": "synthetic-chat-model",
                "protocol": "openai-compatible-chat",
                "provider": "synthetic-relay",
                "credential_ref_configured": source.model_profiles[0].auth_ref.is_some(),
                "capabilities": ["text"]
            }])
        );
        let preflight = run(
            &["loop", "preflight-provider"],
            &[
                config,
                &expected.project_ref,
                "goal",
                "loop",
                "task",
                "relay-chat",
                "inspect",
                "offline",
            ],
        );
        assert!(preflight.status.success());
        assert!(preflight.stderr.is_empty());
        let summary = String::from_utf8(preflight.stdout).unwrap();
        assert!(summary.contains("preflight=passed"));
        assert!(summary.contains("credentials=not_checked transport=not_checked"));
        assert!(fs::read(expected.events_path()).unwrap().is_empty());
        assert!(!expected.model_calls_path().exists());
        assert!(fs::read(RELAY).unwrap() == original);
    }
}

#[test]
fn template_copies_budget_and_profiles_without_overwriting_existing_project() {
    let (source_dir, mut source) = project();
    source.model_profiles = RuntimeConfig::load(RELAY).unwrap().model_profiles;
    source.reported_token_limit = Some(12345);
    let template = source_dir.path().join("template.json");
    source.write_json(&template).unwrap();
    let original = fs::read(&template).unwrap();
    for (first, second) in [("init", "setup"), ("setup", "init")] {
        let (_dir, mut expected) = project();
        let args = [
            expected.project_ref.as_str(),
            "--template",
            template.to_str().unwrap(),
        ];
        assert!(run(&[first], &args).status.success());
        expected.model_profiles = source.model_profiles.clone();
        expected.reported_token_limit = Some(12345);
        assert!(RuntimeConfig::load(expected.config_path()).unwrap() == expected);
        let before = fs::read(expected.config_path()).unwrap();
        fs::write(expected.events_path(), b"preserve history").unwrap();
        let duplicate = run(&[second], &[&expected.project_ref, "--template", RELAY]);
        assert_eq!(duplicate.status.code(), Some(1));
        assert!(duplicate.stdout.is_empty());
        assert!(String::from_utf8_lossy(&duplicate.stderr).contains("configuration already exists"));
        assert!(fs::read(expected.config_path()).unwrap() == before);
        assert_eq!(
            fs::read(expected.events_path()).unwrap(),
            b"preserve history"
        );
        assert_no_staged_config(&expected);
    }
    assert!(fs::read(&template).unwrap() == original);
    assert_eq!(fs::read_dir(source_dir.path()).unwrap().count(), 1);
}

#[test]
fn template_failures_leave_destination_empty_and_hide_input() {
    let source = tempfile::tempdir().unwrap();
    let path = source.path().join("private-template-name.json");
    let missing = source.path().join("missing-private-template.json");
    let template = path.to_str().unwrap();
    let mut invalid: serde_json::Value = serde_json::from_slice(&fs::read(RELAY).unwrap()).unwrap();
    invalid["model_profiles"][0]["endpoint_protocol"] = serde_json::json!("private-protocol");
    invalid["model_profiles"][0]["endpoint"] = serde_json::json!("https://private-host.invalid");
    invalid["model_profiles"][0]["auth_ref"] = serde_json::json!("env:PRIVATE_TEMPLATE_REF");
    let mut wrong_root = invalid.clone();
    wrong_root["model_profiles"][0]["endpoint_protocol"] = serde_json::json!("openai-responses");
    wrong_root["data_root"] = serde_json::json!("/private-root");
    for command in ["init", "setup"] {
        let (dir, dest) = project();
        for body in [
            invalid.to_string(),
            wrong_root.to_string(),
            invalid["model_profiles"].to_string(),
            "{private-malformed".into(),
        ] {
            fs::write(&path, &body).unwrap();
            let rejected = run(&[command], &[&dest.project_ref, "--template", template]);
            assert_eq!(rejected.status.code(), Some(1));
            assert!(rejected.stdout.is_empty());
            let stderr = String::from_utf8_lossy(&rejected.stderr);
            assert!(stderr.contains("invalid configuration template"));
            assert!(!stderr.to_ascii_lowercase().contains("private"));
            assert!(!stderr.contains("relay-fixture"));
            assert!(fs::read_to_string(&path).unwrap() == body);
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        }
        for args in [
            &[dest.project_ref.as_str(), "--template"][..],
            &[&dest.project_ref, "--template", RELAY, "--template", RELAY],
            &[&dest.project_ref, "--template", missing.to_str().unwrap()],
        ] {
            let output = run(&[command], args);
            assert_eq!(output.status.code(), Some(1));
            assert!(output.stdout.is_empty());
            assert!(!String::from_utf8_lossy(&output.stderr).contains("private"));
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        }
    }
}

fn assert_no_staged_config(config: &RuntimeConfig) {
    for entry in fs::read_dir(&config.data_root).unwrap() {
        let name = entry.unwrap().file_name();
        assert!(!name.to_string_lossy().starts_with(".config-"), "{name:?}");
        assert!(!name.to_string_lossy().starts_with(".profile-"), "{name:?}");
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
fn readable_history_requires_append_access_before_init_publishes_config() {
    use std::os::unix::fs::{chown, MetadataExt, PermissionsExt};
    use std::os::unix::process::CommandExt;
    use steerbox::domain::EventEnvelope;
    use steerbox::event_log::EventLog;

    // A root-only build tree may be inaccessible after dropping privileges.
    let root = unsafe { libc::geteuid() } == 0;
    let bin_dir = tempfile::tempdir_in("/tmp").unwrap();
    let mut binary = std::path::PathBuf::from(env!("CARGO_BIN_EXE_steerbox"));
    if root {
        let copy = bin_dir.path().join("steerbox");
        fs::copy(&binary, &copy).unwrap();
        fs::set_permissions(&copy, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(bin_dir.path(), fs::Permissions::from_mode(0o711)).unwrap();
        binary = copy;
    }

    for command in COMMANDS {
        let (dir, config) = project();
        assert_eq!(config.data_root, dir.path());
        let events = config.events_path();
        let probe = dir.path().join("probe.json");
        config.write_json(&probe).unwrap();
        let event = EventEnvelope::new(
            "task",
            "init-history",
            "synthetic_event",
            "task-1",
            "corr-1",
            serde_json::json!({}),
        )
        .unwrap();
        EventLog::open(&events).unwrap().append(event).unwrap();
        let history = fs::read(&events).unwrap();
        let log = fs::File::open(&events).unwrap();
        log.set_permissions(fs::Permissions::from_mode(0o400))
            .unwrap();
        if root {
            for path in [
                events.as_path(),
                events.parent().unwrap(),
                &probe,
                dir.path(),
            ] {
                chown(path, Some(65534), Some(65534)).unwrap();
            }
        }
        let assert_history = |mode: u32| {
            let current = fs::metadata(&events).unwrap();
            assert_eq!(current.ino(), log.metadata().unwrap().ino());
            assert_eq!(current.mode() & 0o777, mode);
            assert_eq!(fs::read(&events).unwrap(), history);
        };
        let invoke = |args: &[&str]| {
            let mut child = Command::new(&binary);
            if root {
                child.gid(65534).uid(65534);
            }
            child
                .env_clear()
                .current_dir(dir.path())
                .args(args)
                .output()
                .unwrap()
        };
        let listed = invoke(&["event", "list", "probe.json"]);
        assert!(listed.status.success(), "{listed:?}");
        assert!(String::from_utf8_lossy(&listed.stdout).contains("sequence=1 type=synthetic_event"));

        let args = [command, &[config.project_ref.as_str()]].concat();
        let failed = invoke(&args);
        assert_eq!(failed.status.code(), Some(1), "{failed:?}");
        assert!(failed.stdout.is_empty());
        let error = String::from_utf8_lossy(&failed.stderr);
        assert!(error.contains("event log I/O failed") && error.contains("PermissionDenied"));
        assert!(!config.config_path().try_exists().unwrap());
        assert_no_staged_config(&config);
        assert_history(0o400);

        log.set_permissions(fs::Permissions::from_mode(0o600))
            .unwrap();
        let retry = invoke(&args);
        assert!(retry.status.success(), "{retry:?}");
        assert!(RuntimeConfig::load(config.config_path()).unwrap() == config);
        assert_no_staged_config(&config);
        assert_history(0o600);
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
            let output = run(
                command,
                &[&config.project_ref, "--template", "example.json"],
            );
            assert_eq!(output.status.code(), Some(1));
            assert!(String::from_utf8_lossy(&output.stderr).contains("unexpected init argument"));
        }
        for args in [&[config.project_ref.as_str(), "extra"][..], &["--force"]] {
            let output = run(command, args);
            assert_eq!(output.status.code(), Some(1), "{output:?}");
            assert!(output.stdout.is_empty());
        }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
