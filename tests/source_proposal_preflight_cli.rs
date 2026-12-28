#![cfg(unix)]

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::ErrorKind,
    net::TcpListener,
    os::unix::ffi::OsStrExt,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Output},
};
use steerbox::domain::EventEnvelope;
use tempfile::TempDir;

const PREFLIGHT: &str = "preflight-source-proposal";
const EXECUTE: &str = "provider-source-proposal";
const AUTH: &str = "STEERBOX_SYNTHETIC_PROPOSAL_AUTH";
const OTHER_AUTH: &str = "STEERBOX_SYNTHETIC_ALTERNATE_AUTH";
const FILE: &str = "src/private_input.rs";
const SOURCE: &str = "fn private_source_marker() {}\n";

fn digest(text: &str) -> String {
    format!("sha256:{:x}", Sha256::digest(text.as_bytes()))
}

fn workspace_root(path: &Path) -> String {
    let canonical = fs::canonicalize(path).unwrap();
    let meta = fs::metadata(&canonical).unwrap();
    let mut hasher = Sha256::new();
    hasher.update(b"steerbox:workspace:v1\0");
    hasher.update(meta.dev().to_be_bytes());
    hasher.update(meta.ino().to_be_bytes());
    hasher.update(canonical.as_os_str().as_bytes());
    format!("sha256:{:x}", hasher.finalize())
}

// Include directories so even a transient history file can change the snapshot.
type Snapshot = BTreeMap<PathBuf, (u64, u32, i64, i64, Vec<u8>)>;

fn snapshot(path: &Path, entries: &mut Snapshot) {
    let meta = fs::symlink_metadata(path).unwrap();
    let bytes = if meta.is_dir() {
        for entry in fs::read_dir(path).unwrap() {
            snapshot(&entry.unwrap().path(), entries);
        }
        Vec::new()
    } else {
        assert!(meta.is_file());
        fs::read(path).unwrap()
    };
    entries.insert(
        path.into(),
        (
            meta.ino(),
            meta.mode(),
            meta.ctime(),
            meta.ctime_nsec(),
            bytes,
        ),
    );
}

struct Fixture {
    data: TempDir,
    root: TempDir,
    listeners: [TcpListener; 2],
}

impl Fixture {
    fn new() -> Self {
        fs::create_dir_all("/temp/steerbox").unwrap();
        let f = Self {
            data: tempfile::Builder::new()
                .prefix("proposal-")
                .tempdir_in("/temp/steerbox")
                .unwrap(),
            root: tempfile::tempdir().unwrap(),
            listeners: [0, 1].map(|_| {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                listener.set_nonblocking(true).unwrap();
                listener
            }),
        };
        for path in [
            f.data.path().join(".steerbox"),
            f.workspace(),
            f.workspace().join("src"),
            f.output(),
        ] {
            fs::create_dir(&path).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        f.write_source(FILE, SOURCE);
        f.configure(&f.config(0));
        f
    }

    fn workspace(&self) -> PathBuf {
        self.root.path().join("workspace")
    }

    fn write_source(&self, relative: &str, source: &str) {
        let path = self.workspace().join(relative);
        fs::write(&path, source).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    fn output(&self) -> PathBuf {
        self.root.path().join("private-output")
    }

    fn config(&self, index: usize) -> Value {
        let data = self.data.path();
        json!({
            "schema_version": 1, "project_ref": data.file_name().unwrap().to_str().unwrap(),
            "data_root": data, "model_profiles": [{
                "model_id": "synthetic-model", "provider": "openai",
                "endpoint_protocol": "openai-compatible-chat",
                "endpoint": format!("https://{}/v1", self.listeners[index].local_addr().unwrap()),
                "auth_ref": format!("env:{AUTH}"), "capabilities": ["text"]
            }]
        })
    }

    fn configure(&self, config: &Value) {
        let path = self.data.path().join("config.json");
        fs::write(&path, config.to_string()).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    fn args(&self) -> Vec<String> {
        [
            self.data.path().join("config.json").to_str().unwrap(),
            "project",
            "goal",
            "proposal-loop",
            "proposal-task",
            "synthetic-model",
            "private-objective",
            "private-observation",
            "--workspace",
            self.workspace().to_str().unwrap(),
            "--max-iterations",
            "2",
            "--share-source-with",
            "openai",
            "--source",
            FILE,
            &digest(SOURCE),
            "--proposal-dir",
            self.output().to_str().unwrap(),
            "--credential-source",
            "env",
        ]
        .map(String::from)
        .into()
    }

    fn state(&self) -> Snapshot {
        let mut entries = Snapshot::new();
        snapshot(self.root.path(), &mut entries);
        snapshot(self.data.path(), &mut entries);
        entries
    }

    fn invoke(&self, mode: &str, args: &[String]) -> Output {
        self.invoke_with_auth(mode, args, mode == EXECUTE)
    }

    fn invoke_with_auth(&self, mode: &str, args: &[String], with_auth: bool) -> Output {
        let before = self.state();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_steerbox"));
        cmd.env_clear()
            .current_dir(self.root.path())
            .args(["loop", mode])
            .args(args);
        if with_auth {
            // A missing environment variable must not mask a bypassed gate.
            cmd.env(AUTH, "synthetic-local-only");
            cmd.env(OTHER_AUTH, "synthetic-local-only-alternate");
        }
        let out = cmd.output().unwrap();
        for listener in &self.listeners {
            assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
        }
        assert_eq!(self.state(), before);
        for stream in [&out.stdout, &out.stderr] {
            let text = std::str::from_utf8(stream).unwrap();
            for marker in [
                "private-",
                "private_",
                "127.0.0.1",
                AUTH,
                OTHER_AUTH,
                "synthetic-local-only",
                self.data.path().to_str().unwrap(),
                self.root.path().to_str().unwrap(),
            ] {
                assert!(!text.contains(marker), "disclosed {marker}");
            }
        }
        out
    }

    fn ready(&self, args: &[String]) -> String {
        let out = self.invoke(PREFLIGHT, args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.stderr.is_empty());
        let summary: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(summary["status"], "ready");
        let limit = args
            .iter()
            .position(|arg| arg == "--max-iterations")
            .unwrap();
        assert_eq!(
            summary["max_calls"],
            args[limit + 1].parse::<u32>().unwrap()
        );
        let approval = summary["authorization_sha256"].as_str().unwrap();
        let hex = approval.strip_prefix("sha256:").unwrap();
        assert_eq!(hex.len(), 64);
        assert!(hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        approval.into()
    }

    fn reject(&self, mode: &str, args: &[String]) -> String {
        let out = self.invoke(mode, args);
        assert_eq!(out.status.code(), Some(1), "{mode} {args:?}");
        assert!(out.stdout.is_empty());
        let error = std::str::from_utf8(&out.stderr)
            .unwrap()
            .lines()
            .next()
            .unwrap();
        assert_ne!(error, "steerbox: unsupported command");
        assert!(!error.contains("sha256:"), "{error}");
        error.to_owned()
    }

    fn stale(&self, args: &[String], approval: &str) -> String {
        let mut execution = args.to_vec();
        execution.extend(["--authorize-proposal".into(), approval.into()]);
        self.reject(EXECUTE, &execution)
    }

    fn assert_drift(&self, args: &[String], approval: &str, field: &str) {
        assert_ne!(self.ready(args), approval, "unbound field: {field}");
        assert_eq!(
            self.stale(args, approval),
            "steerbox: matching source proposal authorization required",
            "{field}"
        );
    }
}

#[test]
fn offline_preflight_is_repeatable_and_execution_requires_explicit_approval() {
    let f = Fixture::new();
    let args = f.args();
    let approval = f.ready(&args);
    assert_eq!(f.ready(&args), approval);
    f.reject(EXECUTE, &args);
    f.stale(&args, "sha256:bad");
    f.stale(&args, &digest("unrelated"));
    let mut authorized = args;
    authorized.extend(["--authorize-proposal".into(), approval]);
    f.reject(PREFLIGHT, &authorized);
}

#[test]
fn retain_task_flag_changes_authorization_scope_and_reports_handoff() {
    let f = Fixture::new();
    let args = f.args();
    let base = f.ready(&args);
    let mut retained = args.clone();
    retained.extend(["--retain-task".into(), "once".into()]);
    let approval = f.ready(&retained);
    assert_ne!(base, approval);
    let out = f.invoke(PREFLIGHT, &retained);
    assert!(out.status.success());
    let summary: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(summary["task_handoff"], json!(true));
    assert_eq!(summary["workspace_write_authorized"], json!(false));
    assert_eq!(summary["authorization_sha256"], json!(approval));
    assert_eq!(
        summary["workspace_ref"],
        json!(workspace_root(&f.workspace()))
    );
    assert_eq!(summary["task_handoff_budget"]["max_attempts"], json!(3));
    assert_eq!(summary["task_handoff_budget"]["max_steps"], json!(4));
    assert_eq!(summary["task_handoff_budget"]["max_model_calls"], json!(3));
    assert_eq!(summary["task_handoff_budget"]["max_tool_calls"], json!(5));

    let mut duplicate = retained.clone();
    duplicate.extend(["--retain-task".into(), "once".into()]);
    assert_eq!(
        f.reject(PREFLIGHT, &duplicate),
        "steerbox: source proposal scope refused"
    );
    let mut bad = args.clone();
    bad.extend(["--retain-task".into(), "always".into()]);
    assert_eq!(
        f.reject(PREFLIGHT, &bad),
        "steerbox: source proposal scope refused"
    );
    let mut old = retained.clone();
    old.extend(["--authorize-proposal".into(), base]);
    assert_eq!(
        f.reject(EXECUTE, &old),
        "steerbox: matching source proposal authorization required"
    );
}

#[test]
fn retain_task_twice_extends_handoff_budget_and_keeps_once_distinct() {
    let f = Fixture::new();
    let args = f.args();
    let base = f.ready(&args);
    let mut once = args.clone();
    once.extend(["--retain-task".into(), "once".into()]);
    let once_approval = f.ready(&once);
    let mut twice = args.clone();
    twice.extend(["--retain-task".into(), "twice".into()]);
    let twice_approval = f.ready(&twice);
    assert_ne!(base, once_approval);
    assert_ne!(once_approval, twice_approval);
    assert_ne!(base, twice_approval);
    let out = f.invoke(PREFLIGHT, &twice);
    assert!(out.status.success());
    let summary: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(summary["task_handoff"], json!(true));
    assert_eq!(summary["task_handoff_cycles"], json!(2));
    assert_eq!(summary["task_handoff_budget"]["max_attempts"], json!(6));
    assert_eq!(summary["task_handoff_budget"]["max_steps"], json!(8));
    assert_eq!(summary["task_handoff_budget"]["max_model_calls"], json!(6));
    assert_eq!(summary["task_handoff_budget"]["max_tool_calls"], json!(10));
    assert_eq!(
        summary["task_handoff_budget"]["max_no_progress_steps"],
        json!(8)
    );
    assert_eq!(
        summary["task_handoff_budget"]["max_same_action_repetitions"],
        json!(4)
    );
    assert_eq!(
        summary["task_handoff_budget"]["max_consecutive_verification_failures"],
        json!(2)
    );
    assert_eq!(summary["authorization_sha256"], json!(twice_approval));
    let mut duplicate = twice.clone();
    duplicate.extend(["--retain-task".into(), "twice".into()]);
    assert_eq!(
        f.reject(PREFLIGHT, &duplicate),
        "steerbox: source proposal scope refused"
    );
    let mut mixed = twice.clone();
    mixed.extend(["--continue-task".into(), "proposal-task:attempt:3".into()]);
    assert_eq!(
        f.reject(PREFLIGHT, &mixed),
        "steerbox: source proposal scope refused"
    );
    let mut stale = twice.clone();
    stale.extend(["--authorize-proposal".into(), once_approval]);
    assert_eq!(
        f.reject(EXECUTE, &stale),
        "steerbox: matching source proposal authorization required"
    );
}

#[test]
fn retain_task_digest_binds_workspace_identity() {
    let f = Fixture::new();
    let args = f.args();
    let mut retained = args.clone();
    retained.extend(["--retain-task".into(), "once".into()]);
    let first = f.ready(&retained);
    let before = workspace_root(&f.workspace());

    // Recreate the workspace at the same path with a different inode.
    let workspace = f.workspace();
    let saved = f.root.path().join("workspace-old");
    fs::rename(&workspace, &saved).unwrap();
    fs::create_dir(&workspace).unwrap();
    fs::set_permissions(&workspace, fs::Permissions::from_mode(0o700)).unwrap();
    fs::create_dir(workspace.join("src")).unwrap();
    fs::set_permissions(workspace.join("src"), fs::Permissions::from_mode(0o700)).unwrap();
    let source = workspace.join(FILE);
    fs::write(&source, SOURCE).unwrap();
    fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).unwrap();
    let after = workspace_root(&workspace);
    assert_ne!(before, after);

    let second = f.ready(&retained);
    assert_ne!(first, second);
    let out = f.invoke(PREFLIGHT, &retained);
    assert!(out.status.success());
    let summary: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(summary["workspace_ref"], json!(after));
    assert_eq!(summary["authorization_sha256"], json!(second));
}

#[test]
fn after_verification_feedback_changes_the_authorization_scope_without_history() {
    let f = Fixture::new();
    let args = f.args();
    let base = f.ready(&args);
    let feedback_path = f.root.path().join("feedback.json");
    let feedback = json!({"model_feedback": {
        "schema":"steerbox-source-feedback:1", "status":"verified",
        "path":FILE, "before_sha256":digest("previous source"),
        "after_sha256":digest(SOURCE), "bytes_verified":true, "tests_run":false,
        "verification_event_id":"step-1:bytes_verified", "verification_sequence":7,
        "loop_run_id":"loop-fix", "task_run_id":"task-fix",
        "attempt_id":"loop-fix:attempt:1",
    }});
    fs::write(&feedback_path, feedback.to_string()).unwrap();
    let mut with_feedback = args.clone();
    with_feedback.extend([
        "--after-verification".into(),
        feedback_path.to_str().unwrap().into(),
    ]);
    let approved = f.ready(&with_feedback);
    assert_ne!(base, approved);

    let mut stale = feedback.clone();
    stale["model_feedback"]["after_sha256"] = json!(digest("stale source"));
    fs::write(&feedback_path, stale.to_string()).unwrap();
    assert_eq!(
        f.reject(PREFLIGHT, &with_feedback),
        "steerbox: source proposal scope refused"
    );

    let mut wrong_path = feedback.clone();
    wrong_path["model_feedback"]["path"] = json!("src/other.rs");
    fs::write(&feedback_path, wrong_path.to_string()).unwrap();
    assert_eq!(
        f.reject(PREFLIGHT, &with_feedback),
        "steerbox: source proposal scope refused"
    );
    fs::write(&feedback_path, b"{").unwrap();
    assert_eq!(
        f.reject(PREFLIGHT, &with_feedback),
        "steerbox: source proposal scope refused"
    );
    let mut oversize = feedback.clone();
    oversize["padding"] = json!("x".repeat(64 * 1024));
    fs::write(&feedback_path, oversize.to_string()).unwrap();
    assert_eq!(
        f.reject(PREFLIGHT, &with_feedback),
        "steerbox: source proposal scope refused"
    );
    fs::remove_file(&feedback_path).unwrap();
    assert_eq!(
        f.reject(PREFLIGHT, &with_feedback),
        "steerbox: source proposal scope refused"
    );

    fs::write(&feedback_path, feedback.to_string()).unwrap();
    let mut old_authorization = with_feedback.clone();
    old_authorization.extend(["--authorize-proposal".into(), base]);
    assert_eq!(
        f.reject(EXECUTE, &old_authorization),
        "steerbox: matching source proposal authorization required"
    );
}

#[test]
fn verification_history_flag_binds_feedback_to_the_exact_event_chain() {
    let f = Fixture::new();
    let project = f
        .data
        .path()
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let mut args = f.args();
    args[1] = project.clone();
    let feedback_path = f.root.path().join("feedback.json");
    let feedback = json!({"model_feedback": {
        "schema":"steerbox-source-feedback:1", "status":"verified",
        "path":FILE, "before_sha256":digest("previous source"),
        "after_sha256":digest(SOURCE), "bytes_verified":true, "tests_run":false,
        "verification_event_id":"step-1:bytes_verified", "verification_sequence":4,
        "loop_run_id":"loop-fix", "task_run_id":"task-fix",
        "attempt_id":"loop-fix:attempt:1",
    }});
    fs::write(&feedback_path, feedback.to_string()).unwrap();
    let mut with_feedback = args.clone();
    with_feedback.extend([
        "--after-verification".into(),
        feedback_path.to_str().unwrap().into(),
    ]);
    let base = f.ready(&with_feedback);
    let mut with_history = with_feedback.clone();
    with_history.extend(["--require-verification-history".into(), "once".into()]);
    assert_eq!(
        f.reject(PREFLIGHT, &with_history),
        "steerbox: source proposal scope refused"
    );
    let mut history_only = args.clone();
    history_only.extend(["--require-verification-history".into(), "once".into()]);
    assert_eq!(
        f.reject(PREFLIGHT, &history_only),
        "steerbox: source proposal scope refused"
    );
    let mut bad_value = with_feedback.clone();
    bad_value.extend(["--require-verification-history".into(), "twice".into()]);
    assert_eq!(
        f.reject(PREFLIGHT, &bad_value),
        "steerbox: source proposal scope refused"
    );
    let mut duplicate = with_history.clone();
    duplicate.extend(["--require-verification-history".into(), "once".into()]);
    assert_eq!(
        f.reject(PREFLIGHT, &duplicate),
        "steerbox: source proposal scope refused"
    );

    let root = workspace_root(&f.workspace());
    let event = |kind: &str, id: &str, sequence: u64, payload: Value| {
        let mut event =
            EventEnvelope::new("loop_run", id, kind, "loop-fix", "loop-fix", payload).unwrap();
        event.project_id = Some(project.clone());
        event.goal_id = Some("goal".into());
        event.task_id = Some("task".into());
        event.task_run_id = Some("task-fix".into());
        event.loop_run_id = Some("loop-fix".into());
        event.attempt_id = Some("loop-fix:attempt:1".into());
        event.sequence_no = Some(sequence);
        event
    };
    let events = [
        event(
            "source_patch_authorized",
            "authorized",
            1,
            json!({
                "path":FILE,
                "before_sha256":digest("previous source"),
                "after_sha256":digest(SOURCE),
                "workspace_root_hash":root
            }),
        ),
        event(
            "source_patch_started",
            "started",
            2,
            json!({"tool_id":"edit_source","path":FILE,"workspace_root_hash":root}),
        ),
        event(
            "file_change_recorded",
            "changed",
            3,
            json!({"tool_id":"edit_source","path":FILE,"workspace_root_hash":root}),
        ),
        event(
            "source_bytes_verified",
            "step-1:bytes_verified",
            4,
            json!({
                "tool_id":"edit_source",
                "path":FILE,
                "after_sha256":digest(SOURCE),
                "tests_run":false,
                "workspace_root_hash":root,
                "verification_result":{
                    "verification_id":"loop-fix:step-1:source_bytes",
                    "task_id":"task",
                    "task_run_id":"task-fix",
                    "attempt_id":"loop-fix:attempt:1",
                    "check_type":"source_bytes",
                    "command_or_evaluator_ref":"source_readback_v1",
                    "status":"passed",
                    "artifact_refs":[digest(SOURCE)],
                    "started_at":"2026-01-01T00:00:00Z",
                    "finished_at":"2026-01-01T00:00:01Z"
                }
            }),
        ),
    ];
    let mut bytes = Vec::new();
    for event in &events {
        bytes.extend(serde_json::to_vec(event).unwrap());
        bytes.push(b'\n');
    }
    let event_path = f.data.path().join(".steerbox").join("events.jsonl");
    fs::write(&event_path, bytes).unwrap();
    fs::set_permissions(&event_path, fs::Permissions::from_mode(0o600)).unwrap();
    let mut wrong_project = with_history.clone();
    wrong_project[1] = "other-project".into();
    assert_eq!(
        f.reject(PREFLIGHT, &wrong_project),
        "steerbox: source proposal scope refused"
    );
    let other_workspace = f.root.path().join("other-workspace");
    fs::create_dir(&other_workspace).unwrap();
    fs::set_permissions(&other_workspace, fs::Permissions::from_mode(0o700)).unwrap();
    let other_source = other_workspace.join(FILE);
    fs::create_dir_all(other_source.parent().unwrap()).unwrap();
    fs::write(&other_source, SOURCE).unwrap();
    fs::set_permissions(&other_source, fs::Permissions::from_mode(0o600)).unwrap();
    let mut wrong_workspace = with_history.clone();
    let workspace_index = wrong_workspace
        .iter()
        .position(|value| value == "--workspace")
        .unwrap();
    wrong_workspace[workspace_index + 1] = other_workspace.to_str().unwrap().to_owned();
    assert_eq!(
        f.reject(PREFLIGHT, &wrong_workspace),
        "steerbox: source proposal scope refused"
    );
    let out = f.invoke(PREFLIGHT, &with_history);
    assert!(out.status.success());
    assert!(out.stderr.is_empty());
    let summary: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(summary["history_checked"], true);
    let approved = summary["authorization_sha256"].as_str().unwrap().to_owned();
    assert_ne!(base, approved);
}

#[test]
fn switching_endpoints_for_the_same_provider_invalidates_approval() {
    let f = Fixture::new();
    let args = f.args();
    let approval = f.ready(&args);
    f.configure(&f.config(1));
    f.assert_drift(&args, &approval, "endpoint");
}

#[test]
fn approval_binds_changes_to_an_unselected_profile() {
    let f = Fixture::new();
    let args = f.args();
    let mut config = f.config(0);
    let selected = config["model_profiles"][0].clone();
    let mut other = selected.clone();
    other["model_id"] = json!("synthetic-other");
    config["model_profiles"] = json!([selected, other]);
    f.configure(&config);
    let approval = f.ready(&args);

    config["model_profiles"][1]["wire_model"] = json!("private-other-alias");
    f.configure(&config);
    f.assert_drift(&args, &approval, "unselected profile");
}

#[test]
fn approval_binds_credential_reference_wire_alias_protocol_and_budget() {
    let f = Fixture::new();
    let args = f.args();
    let approval = f.ready(&args);
    for (field, value) in [
        ("auth_ref", json!(format!("env:{OTHER_AUTH}"))),
        ("wire_model", json!("private-wire-alias")),
        ("endpoint_protocol", json!("openai-responses")),
        ("reported_token_limit", json!(4096)),
    ] {
        let mut config = f.config(0);
        if field == "reported_token_limit" {
            config[field] = value;
        } else {
            config["model_profiles"][0][field] = value;
        }
        f.configure(&config);
        f.assert_drift(&args, &approval, field);
    }
}

#[test]
fn production_cli_rejects_loopback_http_before_authorization() {
    let f = Fixture::new();
    let mut args = f.args();
    let approval = f.ready(&args);
    let mut config = f.config(0);
    config["model_profiles"][0]["endpoint"] = json!(format!(
        "http://{}/v1",
        f.listeners[0].local_addr().unwrap()
    ));
    f.configure(&config);

    let refused = "steerbox: source proposal scope refused";
    assert_eq!(f.reject(PREFLIGHT, &args), refused);
    args.extend(["--authorize-proposal".into(), approval]);
    assert_eq!(f.reject(EXECUTE, &args), refused);
}

#[test]
fn approval_binds_the_private_output_directory() {
    let f = Fixture::new();
    let mut args = f.args();
    let approval = f.ready(&args);
    let other = f.root.path().join("private-alternate");
    fs::create_dir(&other).unwrap();
    fs::set_permissions(&other, fs::Permissions::from_mode(0o700)).unwrap();
    args[18] = other.display().to_string();
    f.assert_drift(&args, &approval, "proposal directory");
}

#[test]
fn approval_binds_request_and_each_source_version() {
    let f = Fixture::new();
    let args = f.args();
    let approval = f.ready(&args);
    for (index, value) in [
        (4, "private-new-task"),
        (6, "private-new-goal"),
        (7, "private-new-context"),
        (11, "16"),
    ] {
        let mut changed = args.clone();
        changed[index] = value.into();
        f.assert_drift(&changed, &approval, value);
    }
    let mut pair = args;
    let path = "src/private_second.rs";
    f.write_source(path, SOURCE);
    pair.splice(17..17, ["--source".into(), path.into(), digest(SOURCE)]);
    let both = f.ready(&pair);
    assert_ne!(both, approval);
    f.stale(&pair, &approval);
    let changed = "fn private_changed() {}\n";
    f.write_source(path, changed);
    f.reject(PREFLIGHT, &pair);
    f.stale(&pair, &both);
    pair[19] = digest(changed);
    assert_ne!(f.ready(&pair), both);
    f.stale(&pair, &both);
}

#[test]
fn scope_flags_are_required_and_bounded() {
    let f = Fixture::new();
    let args = f.args();
    let approval = f.ready(&args);
    for range in [8..10, 10..12, 12..14, 14..17, 17..19, 19..21] {
        let mut missing = args.clone();
        missing.drain(range);
        f.reject(PREFLIGHT, &missing);
        f.stale(&missing, &approval);
    }
    for (index, value) in [
        (9, "workspace"),
        (11, "1"),
        (11, "17"),
        (13, "wrong-provider"),
        (15, "../private_input.rs"),
        (16, "sha256:bad"),
        (20, "file"),
    ] {
        let mut invalid = args.clone();
        invalid[index] = value.into();
        f.reject(PREFLIGHT, &invalid);
        f.stale(&invalid, &approval);
    }
}

#[test]
fn output_requires_a_private_external_directory_and_absent_fixed_target() {
    let f = Fixture::new();
    let mut args = f.args();
    let approval = f.ready(&args);
    let reject = |args: &[String]| {
        f.reject(PREFLIGHT, args);
        f.stale(args, &approval);
    };
    for dir in [
        PathBuf::from("private-output"),
        f.root.path().join("missing"),
        f.workspace(),
        f.data.path().to_owned(),
    ] {
        args[18] = dir.display().to_string();
        reject(&args);
    }
    args[18] = f.output().display().to_string();
    fs::set_permissions(f.output(), fs::Permissions::from_mode(0o750)).unwrap();
    reject(&args);
    fs::set_permissions(f.output(), fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(f.output().join("proposal.json"), "private-existing").unwrap();
    reject(&args);
}

#[test]
fn credential_availability_check_is_opt_in_offline_and_preflight_only() {
    let f = Fixture::new();
    let args = f.args();
    let base_out = f.invoke(PREFLIGHT, &args);
    assert!(base_out.status.success());
    assert!(base_out.stderr.is_empty());
    let base: Value = serde_json::from_slice(&base_out.stdout).unwrap();
    assert_eq!(base["credentials_checked"], false);
    let approval = base["authorization_sha256"].as_str().unwrap().to_owned();

    let mut checked_args = args.clone();
    checked_args.extend(["--check-credential".into(), "once".into()]);
    assert_eq!(
        f.reject(PREFLIGHT, &checked_args),
        "steerbox: source proposal credential unavailable"
    );

    let out = f.invoke_with_auth(PREFLIGHT, &checked_args, true);
    assert!(out.status.success());
    assert!(out.stderr.is_empty());
    let summary: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(summary["status"], "ready");
    assert_eq!(summary["credentials_checked"], true);
    assert_eq!(summary["authorization_sha256"], approval);

    for extras in [
        vec!["--check-credential".to_owned()],
        vec!["--check-credential".into(), "twice".into()],
        vec![
            "--check-credential".into(),
            "once".into(),
            "--check-credential".into(),
            "once".into(),
        ],
    ] {
        let mut invalid = args.clone();
        invalid.extend(extras);
        assert_eq!(
            f.reject(PREFLIGHT, &invalid),
            "steerbox: source proposal scope refused"
        );
    }

    let mut execute_with_check = args;
    execute_with_check.extend([
        "--authorize-proposal".into(),
        approval,
        "--check-credential".into(),
        "once".into(),
    ]);
    assert_eq!(
        f.reject(EXECUTE, &execute_with_check),
        "steerbox: credential check is preflight-only"
    );
}
