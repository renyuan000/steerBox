#![cfg(unix)]

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    cell::Cell,
    collections::BTreeMap,
    fs,
    io::{ErrorKind, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::Arc,
    time::Duration,
};
use steerbox::{
    approval_contract::{ApprovalScope, ApprovalStatus, ApprovalStore},
    event_log::EventLog,
    model_call_store::ModelCallStore,
    provider_adapter::{ProviderTransport, TransportError, TransportResponse},
    provider_runner::{BoundedReadOnlyRunConfig, ForegroundProviderRun, ProviderRunRequest},
    recovery_input::proposal::{ProposalDestination, ProposalSourceSelector},
    runtime_config::{RuntimeConfig, OPENAI_COMPATIBLE_CHAT_PROTOCOL},
    stream_reporter::StreamReporter,
};

const TARGET: &str = "src/totals.rs";
const SOURCE: &str = include_str!("../docs/fixtures/empty-sum-v1/src/totals.rs");
const INTERFACE: &str = include_str!("../docs/fixtures/empty-sum-v1/src/lib.rs");
const CHECKS: &str = include_str!("../docs/fixtures/empty-sum-v1/checks.rs");
const EXPECTED: &str = "let mut total = i64::from(values[0]);\n    for &value in &values[1..] {";
const FIXED: &str = "let mut total = 0_i64;\n    for &value in values {";
const KEY: &str = "sum-model";
const VERIFY: &str = "sum-check";

fn digest(bytes: impl AsRef<[u8]>) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes.as_ref()))
}

fn sources() -> Vec<(&'static str, &'static str)> {
    vec![(TARGET, SOURCE), ("src/lib.rs", INTERFACE)]
}

fn snapshot(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(root).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if entry.file_type().unwrap().is_dir() {
            files.extend(snapshot(&path));
            files.insert(path, None);
        } else {
            assert!(entry.file_type().unwrap().is_file());
            files.insert(path.clone(), Some(fs::read(path).unwrap()));
        }
    }
    files
}

fn success(stage: &str, output: Output) -> Value {
    let stderr_class = match output.stderr.as_slice() {
        b"" => "empty",
        b"steerbox: fixed test unavailable; inspect approval and test records before retry\n" => {
            "test_unavailable"
        }
        b"steerbox: fixed build unavailable; inspect approval and build records before retry\n" => {
            "build_unavailable"
        }
        b"steerbox: fixed functional verification failed\n" => "functional_failed",
        _ => "other",
    };
    let diagnostic = || {
        format!(
            "stage={stage} exit={:?} stdout_bytes={} stderr_bytes={} stderr_class={stderr_class}",
            output.status.code(),
            output.stdout.len(),
            output.stderr.len()
        )
    };
    assert!(output.status.success(), "{}", diagnostic());
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|_| panic!("{} invalid_json", diagnostic()))
}

fn approval_diagnostic(
    records: Result<Vec<steerbox::approval_contract::ApprovalRecord>, ()>,
    id: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Value {
    let Ok(records) = records else {
        return json!({"status":"unavailable","scope":"unknown","created_in_future":null,"expired":null,"resolved_in_future":null});
    };
    let Some(record) = records.iter().find(|row| row.request.request_id == id) else {
        return json!({"status":"missing","scope":"unknown","created_in_future":null,"expired":null,"resolved_in_future":null});
    };
    json!({"status":record.status, "scope":record.scope,
        "created_in_future":record.request.created_at > now,
        "expired":record.request.expires_at <= now,
        "resolved_in_future":record.resolved_at.map(|at| at > now)})
}

fn ledger_change(before: Option<&[u8]>, after: Option<&[u8]>) -> &'static str {
    match (before, after) {
        (Some(a), Some(b)) if a == b => "unchanged",
        (Some(a), Some(b)) if b.starts_with(a) => "appended",
        (Some(_), Some(_)) => "changed",
        _ => "unavailable",
    }
}

fn decision_clock_diagnostic(
    before: chrono::DateTime<chrono::Utc>,
    after: chrono::DateTime<chrono::Utc>,
    elapsed: Duration,
) -> Value {
    let elapsed_bucket = if elapsed < Duration::from_millis(100) {
        "under_100ms"
    } else if elapsed < Duration::from_secs(1) {
        "100ms_to_1s"
    } else if elapsed < Duration::from_secs(10) {
        "1s_to_10s"
    } else {
        "at_least_10s"
    };
    json!({"wall_went_backwards": after < before, "elapsed_bucket": elapsed_bucket})
}

#[test]
fn decision_clock_diagnostic_uses_fixed_buckets_and_no_timestamps() {
    let before = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    for (elapsed, expected) in [
        (Duration::ZERO, "under_100ms"),
        (Duration::from_millis(99), "under_100ms"),
        (Duration::from_millis(100), "100ms_to_1s"),
        (Duration::from_millis(999), "100ms_to_1s"),
        (Duration::from_secs(1), "1s_to_10s"),
        (Duration::from_secs(10), "at_least_10s"),
    ] {
        let value = decision_clock_diagnostic(before, before, elapsed);
        assert_eq!(value["wall_went_backwards"], false);
        assert_eq!(value["elapsed_bucket"], expected);
        assert!(!value.to_string().contains("2026"));
    }
    assert_eq!(
        decision_clock_diagnostic(
            before,
            before - chrono::Duration::nanoseconds(1),
            Duration::from_secs(1)
        )["wall_went_backwards"],
        true
    );
    assert_eq!(
        decision_clock_diagnostic(
            before,
            before + chrono::Duration::seconds(1),
            Duration::from_secs(1)
        )["wall_went_backwards"],
        false
    );
}

#[test]
fn approval_diagnostic_redacts_untrusted_values() {
    use std::os::unix::process::ExitStatusExt;
    use steerbox::approval_contract::{ApprovalRecord, ApprovalRequest};
    let now = chrono::Utc::now();
    let request = ApprovalRequest::at(
        "private-id",
        "private-project",
        "private-session",
        "private-task",
        "test_empty_sum_v1",
        "private-capability",
        "metadata_only",
        "private-summary",
        now,
        now + chrono::Duration::minutes(15),
    )
    .unwrap();
    let mut row = ApprovalRecord {
        request,
        status: ApprovalStatus::Pending,
        scope: None,
        resolved_at: None,
    };
    let pending = approval_diagnostic(Ok(vec![row.clone()]), "private-id", now);
    assert_eq!(pending["status"], "pending");
    assert_eq!(pending["resolved_in_future"], Value::Null);
    row.status = ApprovalStatus::Approved;
    row.scope = Some(ApprovalScope::Once);
    row.resolved_at = Some(now);
    let approved = approval_diagnostic(Ok(vec![row]), "private-id", now);
    assert_eq!(approved["status"], "approved");
    assert_eq!(approved["scope"], "once");
    for value in [
        pending,
        approved,
        approval_diagnostic(Err(()), "private-id", now),
    ] {
        assert!(!value.to_string().contains("private"));
    }
    assert_eq!(ledger_change(Some(b"a"), Some(b"a")), "unchanged");
    assert_eq!(ledger_change(Some(b"a"), Some(b"ab")), "appended");
    assert_eq!(ledger_change(Some(b"a"), Some(b"b")), "changed");
    assert_eq!(ledger_change(None, Some(b"b")), "unavailable");
    let output = Output {
        status: std::process::ExitStatus::from_raw(1 << 8),
        stdout: b"PRIVATE".to_vec(),
        stderr: b"PRIVATE".to_vec(),
    };
    let failure = std::panic::catch_unwind(|| success("test_decide", output)).unwrap_err();
    let text = failure.downcast_ref::<String>().unwrap();
    assert!(text.contains("stderr_class=other"));
    assert!(!text.contains("PRIVATE"));
}

struct Fixture {
    installed: Option<PathBuf>,
    project: tempfile::TempDir,
    workspace: tempfile::TempDir,
    private: tempfile::TempDir,
    config: RuntimeConfig,
}

impl Fixture {
    fn new() -> Self {
        let installed = std::env::var_os("STEERBOX_TEST_INSTALLED_BIN").map(PathBuf::from);
        if let Some(path) = &installed {
            assert!(path.is_absolute(), "installed binary must be absolute");
            let meta = fs::symlink_metadata(path).expect("installed binary missing");
            assert!(meta.is_file() && meta.mode() & 0o111 != 0);
        }
        fs::create_dir_all("/temp/steerbox").unwrap();
        let project = tempfile::Builder::new()
            .prefix("empty-sum-model-")
            .tempdir_in("/temp/steerbox")
            .unwrap();
        let name = project.path().file_name().unwrap().to_str().unwrap();
        let config = RuntimeConfig::default_for_project(name).unwrap();
        config.write_json(config.config_path()).unwrap();
        let workspace = tempfile::tempdir().unwrap();
        fs::create_dir(workspace.path().join("src")).unwrap();
        for (path, text) in sources().into_iter().chain([("checks.rs", CHECKS)]) {
            let path = workspace.path().join(path);
            fs::write(&path, text).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        Self {
            installed,
            project,
            workspace,
            private: tempfile::tempdir().unwrap(),
            config,
        }
    }

    fn command(&self, subcommand: &str) -> Command {
        let mut command = Command::new(
            self.installed
                .as_deref()
                .unwrap_or(Path::new(env!("CARGO_BIN_EXE_steerbox"))),
        );
        command
            .env_clear()
            .current_dir(self.project.path())
            .args(["dev", subcommand]);
        command
    }

    fn send(&self, mut command: Command, decision: &str) -> Output {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let sent = child.stdin.take().unwrap().write_all(decision.as_bytes());
        let output = child.wait_with_output().unwrap();
        if let Err(error) = sent {
            assert_eq!(error.kind(), ErrorKind::BrokenPipe);
            assert!(!output.status.success());
        }
        output
    }

    fn model_source(&self, manifest: &[(&str, &str)], raw: &str) -> ProposalSourceSelector {
        struct Script<'a> {
            root: &'a Path,
            raw: &'a str,
            turn: Cell<u8>,
        }
        impl ProviderTransport for Script<'_> {
            fn send(
                &self,
                _: &str,
                _: Option<&str>,
                _: &str,
                _: Duration,
                streaming: bool,
            ) -> Result<TransportResponse, TransportError> {
                assert!(!streaming);
                let turn = self.turn.get();
                self.turn.set(turn + 1);
                let content = match turn {
                    0 => json!({
                        "decision":"continue_observation", "summary":"Locate sum",
                        "action":{
                            "schema_version":1, "action_id":"locate-sum", "tool_id":"rg_fixed",
                            "parameters":{"path":TARGET,"query":"pub fn sum","expected_sha256":digest(SOURCE)},
                            "path_scope":{"root":self.root, "allowed_paths":[TARGET]},
                            "verification":{"verifier_tool_id":"file_write_verification",
                                "parameters":{"path":TARGET,"expected_sha256":digest(SOURCE)}}
                        }
                    })
                    .to_string(),
                    1 => json!({
                        "decision":"continue_observation", "summary":"Inspect sum",
                        "action":{
                            "schema_version":1, "action_id":"inspect-sum", "tool_id":"read_file",
                            "parameters":{"path":TARGET},
                            "path_scope":{"root":self.root, "allowed_paths":[TARGET]},
                            "verification":{"verifier_tool_id":"file_write_verification",
                                "parameters":{"path":TARGET,"expected_sha256":digest(SOURCE)}}
                        }
                    })
                    .to_string(),
                    2 => self.raw.to_owned(),
                    _ => panic!("unexpected extra provider request"),
                };
                Ok(TransportResponse::body(200, json!({
                    "id":format!("response-{turn}"), "model":"fixture-model",
                    "choices":[{"message":{"role":"assistant","content":content},"finish_reason":"stop"}],
                    "usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}
                }).to_string()))
            }
        }
        let config = RuntimeConfig::from_json_str(
            &json!({
                "schema_version":1, "project_ref":self.config.project_ref,
                "data_root":self.config.data_root, "reported_token_limit":100,
                "model_profiles":[{"model_id":"fixture-model","provider":"openai-compatible",
                    "endpoint_protocol":OPENAI_COMPATIBLE_CHAT_PROTOCOL,
                    "endpoint":"https://fixture.example.test/v1",
                    "auth_ref":"secret-ref:synthetic-readonly","capabilities":["text"]}]
            })
            .to_string(),
        )
        .unwrap();
        let directory = self.private.path().join("out");
        fs::create_dir(&directory).unwrap();
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
        let authorization = "synthetic-source-proposal-authorization";
        let destination = Arc::new(
            ProposalDestination::prepare(&directory, self.workspace.path(), &config.data_root)
                .unwrap()
                .with_authorization_reference(authorization),
        );
        let prepared = ForegroundProviderRun::prepare_source_proposal(
            &config,
            ProviderRunRequest {
                project_id: config.project_ref.clone(),
                goal_id: "goal-propose".into(),
                loop_run_id: "loop-propose".into(),
                task_run_id: "task-propose".into(),
                model_id: "fixture-model".into(),
                objective: "Propose a fix for empty input".into(),
                observation: "Inspect the sum function".into(),
            },
            BoundedReadOnlyRunConfig {
                workspace: self.workspace.path().to_owned(),
                allowed_paths: manifest
                    .iter()
                    .map(|(path, _)| (*path).to_owned())
                    .collect(),
                max_iterations: 3,
            },
            "openai-compatible",
            manifest.iter().map(|(_, text)| digest(text)).collect(),
        )
        .unwrap()
        .with_proposal_destination(Arc::clone(&destination))
        .unwrap();
        let original = snapshot(self.workspace.path());
        let outcome = prepared
            .run_with_transport(
                Script {
                    root: self.workspace.path(),
                    raw,
                    turn: Cell::new(0),
                },
                EventLog::open(config.events_path()).unwrap(),
                ModelCallStore::open(config.model_calls_path()).unwrap(),
                StreamReporter::new(Vec::new()),
            )
            .unwrap();
        assert_eq!(outcome.budget().model_calls_used, 3);
        assert_eq!(outcome.budget().tool_calls_used, 4);
        assert_eq!(snapshot(self.workspace.path()), original);
        assert!(ApprovalStore::inspect(config.approvals_path())
            .unwrap()
            .is_empty());
        destination
            .publish(outcome.source_proposal_decision().unwrap())
            .unwrap();
        let events = EventLog::open(config.events_path())
            .unwrap()
            .read_all()
            .unwrap();
        let tools: Vec<_> = events
            .iter()
            .filter(|e| e.event_type == "tool_call_requested")
            .map(|e| e.payload["tool_id"].as_str().unwrap())
            .collect();
        assert_eq!(
            tools,
            [
                "rg_fixed",
                "file_write_verification",
                "read_file",
                "file_write_verification"
            ]
        );
        let started = events
            .iter()
            .find(|event| {
                event.event_type == "loop_started"
                    && event.loop_run_id.as_deref() == Some("loop-propose")
            })
            .unwrap();
        ProposalSourceSelector {
            loop_run_id: started.loop_run_id.clone().unwrap(),
            task_run_id: started.task_run_id.clone().unwrap(),
            attempt_id: started.attempt_id.clone().unwrap(),
            directory,
            authorization: authorization.to_owned(),
        }
    }

    fn publish(
        &self,
        manifest: &[(&str, &str)],
        expected: &str,
        replacement: &str,
        model: bool,
    ) -> Value {
        let raw = json!({
            "decision":"complete_loop", "summary":"fix empty sum",
            "action":{
                "schema_version":1,"action_id":"fix","tool_id":"propose_source_patch",
                "parameters":{"path":TARGET,"expected":expected,"replacement":replacement},
                "path_scope":{"root":"/workspace","allowed_paths":[TARGET]},
                "verification":{"verifier_tool_id":"preview_source","parameters":{"path":TARGET}}
            }
        })
        .to_string();
        let source = model.then(|| self.model_source(manifest, &raw));
        let mut approval = None;
        let mut receipt = Value::Null;
        for subcommand in ["review-source-set", "apply-source-set"] {
            let mut command = self.command(subcommand);
            if let Some(approval) = &approval {
                command
                    .arg(self.config.config_path())
                    .arg(KEY)
                    .arg(self.workspace.path())
                    .arg("--approve-once")
                    .arg(approval);
            } else {
                command
                    .arg(self.workspace.path())
                    .arg("--bind-approval")
                    .arg(self.config.config_path())
                    .arg(KEY);
            }
            if let Some(source) = &source {
                command
                    .arg("--proposal-source")
                    .arg(&source.loop_run_id)
                    .arg(&source.task_run_id)
                    .arg(&source.attempt_id)
                    .arg(&source.directory)
                    .arg(&source.authorization);
            } else {
                command.arg("--unbound-manual");
            }
            for (path, text) in manifest {
                command.args(["--source", path]).arg(digest(text));
            }
            receipt = success("fixture_command", self.send(command, &raw));
            if approval.is_none() {
                approval = Some(receipt["approval_sha256"].as_str().unwrap().to_owned());
            }
        }
        assert_eq!(receipt["status"], "applied");
        assert_eq!(receipt["bytes_verified"], true);
        assert_eq!(receipt["tests_run"], false);
        let records = ApprovalStore::inspect(self.config.approvals_path()).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].scope, Some(ApprovalScope::Once));
        assert_eq!(records[0].status, ApprovalStatus::Consumed);
        receipt
    }

    fn preflight(&self) -> Output {
        let history = snapshot(self.project.path());
        let workspace = snapshot(self.workspace.path());
        let private = snapshot(self.private.path());
        let output = self
            .command("preflight-empty-sum")
            .arg(self.config.config_path())
            .arg(KEY)
            .arg(self.workspace.path())
            .output()
            .unwrap();
        assert_eq!(snapshot(self.project.path()), history);
        assert_eq!(snapshot(self.workspace.path()), workspace);
        assert_eq!(snapshot(self.private.path()), private);
        for bytes in [&output.stdout, &output.stderr] {
            let text = String::from_utf8_lossy(bytes);
            assert!(!text.contains("pub fn sum"));
            assert!(!text.contains("values[0]"));
        }
        output
    }

    fn assert_refused(&self) {
        let output = self.preflight();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(output.stdout.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&output.stderr).lines().next(),
            Some("steerbox: fixed source verification preflight refused")
        );
    }

    fn verification_command(&self, subcommand: &str, key: &str, intent: &str) -> Command {
        let mut command = self.command(subcommand);
        command
            .arg(self.config.config_path())
            .arg(KEY)
            .arg(self.workspace.path())
            .args([key, intent])
            .stdin(Stdio::null());
        command
    }

    fn verification_refused(&self, subcommand: &str, key: &str, intent: &str) {
        let history = snapshot(self.project.path());
        let workspace = snapshot(self.workspace.path());
        let private = snapshot(self.private.path());
        let output = self
            .verification_command(subcommand, key, intent)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        assert_eq!(snapshot(self.project.path()), history);
        assert_eq!(snapshot(self.workspace.path()), workspace);
        assert_eq!(snapshot(self.private.path()), private);
    }

    fn assert_grant(&self, stage: &str, key: &str, intent: &str, status: ApprovalStatus) {
        let records = ApprovalStore::inspect(self.config.approvals_path()).unwrap();
        let session = format!("verify-{key}");
        let id = format!("{session}:{stage}:approval");
        let grant = records.iter().find(|r| r.request.request_id == id).unwrap();
        assert_eq!(grant.status, status);
        assert_eq!(
            grant.scope,
            (status != ApprovalStatus::Pending).then_some(ApprovalScope::Once)
        );
        assert_eq!(grant.request.project_id, self.config.project_ref);
        assert_eq!(grant.request.session_id, session);
        assert_eq!(grant.request.task_run_id, session);
        assert_eq!(grant.request.tool_id, format!("{stage}_empty_sum_v1"));
        assert_eq!(
            grant.request.capability,
            format!("empty-sum-{stage}-v1:{intent}")
        );
    }

    fn approve_verification(&self, stage: &str, key: &str, intent: &str) {
        let mut history = snapshot(self.project.path());
        let workspace = snapshot(self.workspace.path());
        let private = snapshot(self.private.path());
        let intent_field = format!("{stage}_intent_sha256");
        let pending = success(
            &format!("{stage}_request"),
            self.verification_command(&format!("request-empty-sum-{stage}"), key, intent)
                .output()
                .unwrap(),
        );
        assert_eq!(pending["status"], "pending");
        assert_eq!(pending["scope"], Value::Null);
        assert_eq!(pending[&intent_field], intent);
        assert_eq!(pending["tests_run"], false);
        self.assert_grant(stage, key, intent, ApprovalStatus::Pending);
        self.verification_refused(&format!("{stage}-empty-sum"), key, intent);
        let ledger_path = self.config.approvals_path();
        let id = format!("verify-{key}:{stage}:approval");
        let before_bytes = fs::read(&ledger_path).ok();
        let before = approval_diagnostic(
            ApprovalStore::inspect(&ledger_path).map_err(|_| ()),
            &id,
            chrono::Utc::now(),
        );
        let wall_before = chrono::Utc::now();
        let monotonic_before = std::time::Instant::now();
        let decision = self
            .verification_command(&format!("decide-empty-sum-{stage}"), key, intent)
            .arg("approve-once")
            .output()
            .unwrap_or_else(|_| panic!("stage=decision launch_failed"));
        let elapsed = monotonic_before.elapsed();
        let wall_after = chrono::Utc::now();
        let after_bytes = fs::read(&ledger_path).ok();
        let after = approval_diagnostic(
            ApprovalStore::inspect(&ledger_path).map_err(|_| ()),
            &id,
            chrono::Utc::now(),
        );
        let diagnostic = json!({"before":before,"after":after,
            "ledger":ledger_change(before_bytes.as_deref(), after_bytes.as_deref()),
            "clock":decision_clock_diagnostic(wall_before, wall_after, elapsed)});
        if !decision.status.success() {
            let stderr_class = match decision.stderr.as_slice() {
                b"" => "empty",
                b"steerbox: fixed test unavailable; inspect approval and test records before retry\n" => "test_unavailable",
                b"steerbox: fixed build unavailable; inspect approval and build records before retry\n" => "build_unavailable",
                _ => "other",
            };
            panic!(
                "stage=decision exit={:?} stdout_bytes={} stderr_bytes={} stderr_class={} {}",
                decision.status.code(),
                decision.stdout.len(),
                decision.stderr.len(),
                stderr_class,
                diagnostic
            );
        }
        let approved = success(&format!("{stage}_decide"), decision);
        let mut expected = pending;
        expected["status"] = json!("approved");
        expected["scope"] = json!("once");
        assert_eq!(approved, expected);
        self.assert_grant(stage, key, intent, ApprovalStatus::Approved);
        // Registering and deciding may append only the approval ledger.
        let path = self.config.approvals_path();
        let ledger = fs::read(&path).unwrap();
        let previous = history.insert(path, Some(ledger.clone())).unwrap().unwrap();
        assert!(ledger.starts_with(&previous));
        assert_eq!(snapshot(self.project.path()), history);
        assert_eq!(snapshot(self.workspace.path()), workspace);
        assert_eq!(snapshot(self.private.path()), private);
    }
}

#[cfg(target_os = "linux")]
fn read_receipt(dir: &Path, name: &str) -> Value {
    serde_json::from_slice(&fs::read(dir.join(name)).unwrap()).unwrap()
}

// Never print arbitrary receipt fields, even on a malformed synthetic run.
#[cfg(target_os = "linux")]
fn diagnostic_failure(dir: &Path) -> Option<Value> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;

    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(dir.join("uncertain.json"))
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.nlink() != 1 || meta.len() > 65_536 {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(65_537).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 != meta.len() {
        return None;
    }
    let receipt: Value = serde_json::from_slice(&bytes).ok()?;
    let failure = receipt.get("failure")?.as_object()?;
    let label = |key: &str, allowed: &[&str]| {
        failure
            .get(key)?
            .as_str()
            .filter(|value| allowed.contains(value))
    };
    Some(json!({
        "stage": label("stage", &[
            "root", "tools", "checks_artifact", "probe_artifact", "checks", "results",
            "probe", "oracle", "suite", "final_root", "final_checks_artifact", "final_probe_artifact",
        ]),
        "category": label("category", &[
            "io", "missing", "invalid_metadata", "metadata_changed", "tool_unverified", "authorization_unconfirmed",
            "signal", "stdout_limit", "stderr_present", "output_changed", "unexpected_exit", "invalid_label",
        ]),
        "case": label("case", &["empty", "singleton", "mixed_signs", "negatives", "nonempty_zero"]),
        "exit_code": failure.get("exit_code").and_then(Value::as_i64),
        "signal": failure.get("signal").and_then(Value::as_i64),
        "errno": failure.get("errno").and_then(Value::as_i64),
        "stdout_bytes": failure.get("stdout_bytes").and_then(Value::as_u64),
        "stderr_bytes": failure.get("stderr_bytes").and_then(Value::as_u64),
    }))
}

#[cfg(target_os = "linux")]
fn test_diagnostics(dir: &Path) -> Value {
    if !fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir()) {
        return json!({"test_dir":false});
    }
    let present =
        |name: &str| fs::symlink_metadata(dir.join(name)).is_ok_and(|meta| meta.is_file());
    json!({
        "test_dir": true, "planned": present("planned.json"), "started": present("started.json"),
        "tested": present("tested.json"), "uncertain": present("uncertain.json"),
        "failure": diagnostic_failure(dir),
    })
}

#[cfg(target_os = "linux")]
#[test]
fn test_diagnostics_only_display_known_labels_and_numeric_metadata() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    fs::write(dir.join("started.json"), b"PRIVATE").unwrap();
    fs::write(
        dir.join("uncertain.json"),
        serde_json::to_vec(&json!({
            "body":"PRIVATE", "failure":{
                "stage":"probe", "category":"stderr_present", "case":"empty",
                "exit_code":7, "stderr_bytes":8, "stdout_bytes":0, "errno":"PRIVATE",
                "signal":{"private":1}, "stderr":"PRIVATE", "argv":["PRIVATE"]
            }
        }))
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        test_diagnostics(dir),
        json!({
            "test_dir":true, "planned":false, "started":true, "tested":false, "uncertain":true,
            "failure":{"stage":"probe", "category":"stderr_present", "case":"empty",
                "exit_code":7, "stderr_bytes":8, "stdout_bytes":0, "errno":null, "signal":null}
        })
    );
    fs::write(
        dir.join("uncertain.json"),
        br#"{"failure":{"stage":"PRIVATE","category":"PRIVATE","case":"PRIVATE"}}"#,
    )
    .unwrap();
    let report = test_diagnostics(dir);
    for key in ["stage", "category", "case"] {
        assert_eq!(report["failure"][key], Value::Null);
    }
    fs::write(
        dir.join("uncertain.json"),
        br#"{"failure":{"stage":"probe","category":"authorization_unconfirmed"}}"#,
    )
    .unwrap();
    let report = test_diagnostics(dir);
    assert_eq!(report["failure"]["category"], "authorization_unconfirmed");
}

#[cfg(target_os = "linux")]
fn assert_receipt_stages(dir: &Path, receipt: &Value) {
    let [planned, started_at, completed] =
        ["planned_at", "started_at", "completed_at"].map(|field| {
            receipt[field]
                .as_str()
                .unwrap()
                .parse::<chrono::DateTime<chrono::Utc>>()
                .unwrap()
        });
    let observed = chrono::Utc::now();
    assert!(
        planned <= started_at && started_at <= completed && completed <= observed,
        "invalid receipt chronology: {planned} / {started_at} / {completed} / {observed}"
    );
    let mut started = receipt.clone();
    let object = started.as_object_mut().unwrap();
    if receipt["verdict"] == "failed" {
        assert_eq!(object.remove("delivery_status"), Some(json!("incomplete")));
        assert_eq!(
            object.remove("incomplete_reason"),
            Some(json!("functional_test_failed"))
        );
    } else {
        assert!(!object.contains_key("delivery_status"));
        assert!(!object.contains_key("incomplete_reason"));
    }
    for field in [
        "completed_at",
        "artifacts",
        "tests_run",
        "verdict",
        "test_exit",
        "result",
    ] {
        object.remove(field);
    }
    if receipt["schema"] == "empty-sum-v1:build-run:1" {
        started["tests_run"] = json!(false);
    }
    started["status"] = json!("started");
    assert_eq!(read_receipt(dir, "started.json"), started);
    let mut planned = started;
    planned.as_object_mut().unwrap().remove("started_at");
    planned["status"] = json!("planned");
    assert_eq!(read_receipt(dir, "planned.json"), planned);
    assert!(!dir.join("uncertain.json").exists());
}

#[cfg(target_os = "linux")]
fn artifact_metadata(dir: &Path) -> Vec<(u64, u64, i64, i64, i64, i64)> {
    ["checks/program", "probe/program"]
        .iter()
        .map(|path| {
            let m = fs::symlink_metadata(dir.join(path)).unwrap();
            assert!(m.is_file());
            assert_eq!(m.mode() & 0o7777, 0o700);
            assert_eq!(m.nlink(), 1);
            (
                m.ino(),
                m.len(),
                m.mtime(),
                m.mtime_nsec(),
                m.ctime(),
                m.ctime_nsec(),
            )
        })
        .collect()
}

fn assert_ready(fixture: &Fixture, receipt: &Value, schema: &str) -> Value {
    let preflight = success("build_preflight", fixture.preflight());
    assert_eq!(
        success("build_preflight_repeat", fixture.preflight()),
        preflight
    );
    assert_eq!(preflight["status"], "ready_for_approval");
    for field in [
        "build_authorized",
        "tests_authorized",
        "build_run",
        "tests_run",
    ] {
        assert_eq!(preflight[field], false, "{field}");
    }
    assert_eq!(preflight["isolation"], "not_checked");
    let intent = &preflight["build_intent"];
    assert_eq!(intent["schema"], schema);
    assert_eq!(intent["path"], TARGET);
    assert_eq!(intent["before_sha256"], digest(SOURCE));
    assert_eq!(intent["after_sha256"], receipt["after_sha256"]);
    for field in ["verification_event_id", "verification_sequence"] {
        assert_eq!(intent[field], receipt[field], "{field}");
    }
    use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
    let root = fixture.workspace.path().canonicalize().unwrap();
    let metadata = root.metadata().unwrap();
    let mut hash = Sha256::new();
    hash.update(b"steerbox:workspace:v1\0");
    hash.update(metadata.dev().to_be_bytes());
    hash.update(metadata.ino().to_be_bytes());
    hash.update(root.as_os_str().as_bytes());
    assert_eq!(
        intent["workspace_root_hash"],
        format!("sha256:{:x}", hash.finalize())
    );
    assert_eq!(
        intent["fixed_inputs"],
        json!({
            "src/lib.rs":digest(INTERFACE), "checks.rs":digest(CHECKS)
        })
    );
    assert_eq!(
        preflight["build_intent_sha256"],
        digest(serde_json::to_vec(intent).unwrap())
    );
    preflight
}

#[test]
fn model_fixed_and_comment_publications_bind_preflight_without_execution() {
    for (expected, replacement) in [
        (EXPECTED, FIXED),
        ("pub fn sum", "// comment only\npub fn sum"),
    ] {
        let fixture = Fixture::new();
        let receipt = fixture.publish(&sources(), expected, replacement, true);
        assert_eq!(receipt["source_binding"], "verified_model_proposal");
        let preflight = assert_ready(&fixture, &receipt, "empty-sum-v1:build:3");
        for field in ["source_binding", "proposal_source"] {
            assert!(!receipt[field].is_null(), "{field}");
            assert_eq!(preflight["build_intent"][field], receipt[field], "{field}");
        }
        let manifest: BTreeMap<_, _> = sources()
            .into_iter()
            .map(|(path, text)| (path, digest(text)))
            .collect();
        assert_eq!(
            preflight["build_intent"]["source_set_sha256"],
            digest(serde_json::to_vec(&manifest).unwrap())
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn model_fixed_and_comment_run_isolated_build_and_test_once() {
    let mut passing_result = None;
    for (expected, replacement, verdict, hashes) in [
        (
            EXPECTED,
            FIXED,
            "passed",
            [
                "sha256:d68d1766fdaad65e66686af01ab07e0552062268b56c96999fd8ed8b13c30697",
                "sha256:b8b6cac8b5f3037e90785e690ffa5724454e0aed7b363a7ee07ea64621f0a451",
            ],
        ),
        (
            "pub fn sum",
            "// comment only\npub fn sum",
            "failed",
            [
                "sha256:98b3e9db34fd3d6d9cc7475f5d77cccfcae44c87308211ac2d2b4870b162014e",
                "sha256:d599ea08c653108bfb1f54b5d68ce22729390d3563b990412ccf970bbd9091c5",
            ],
        ),
    ] {
        let fixture = Fixture::new();
        let publication = fixture.publish(&sources(), expected, replacement, true);
        let preflight = assert_ready(&fixture, &publication, "empty-sum-v1:build:3");
        let intent = &preflight["build_intent"];
        assert_eq!(intent["source_binding"], "verified_model_proposal");
        assert_eq!(intent["proposal_source"], publication["proposal_source"]);
        let manifest: BTreeMap<_, _> = sources()
            .into_iter()
            .map(|(path, text)| (path, digest(text)))
            .collect();
        assert_eq!(
            intent["source_set_sha256"],
            digest(serde_json::to_vec(&manifest).unwrap())
        );
        let build_hash = preflight["build_intent_sha256"].as_str().unwrap();
        let dir = fixture.project.path().join(".steerbox").join(format!(
            "build-{}",
            build_hash.strip_prefix("sha256:").unwrap()
        ));
        let workspace = snapshot(fixture.workspace.path());
        let private = snapshot(fixture.private.path());
        let events = fs::read(fixture.config.events_path()).unwrap();
        fixture.verification_refused("build-empty-sum", VERIFY, build_hash);
        fixture.approve_verification("build", VERIFY, build_hash);
        // A second key cannot replay the same intent after the first build consumes it.
        fixture.approve_verification("build", "sum-other", build_hash);
        assert!(!dir.exists());
        let built = success(
            "build_execute",
            fixture
                .verification_command("build-empty-sum", VERIFY, build_hash)
                .output()
                .unwrap(),
        );
        assert_eq!(built, read_receipt(&dir, "built.json"));
        assert_eq!(built["schema"], "empty-sum-v1:build-run:1");
        assert_eq!(built["status"], "built");
        assert_eq!(built["verification_key"], VERIFY);
        assert_eq!(
            built["approval_request_id"],
            format!("verify-{VERIFY}:build:approval")
        );
        assert_eq!(built["build_intent_sha256"], build_hash);
        assert_eq!(built["build_intent"], *intent);
        assert_eq!(built["tests_authorized"], false);
        assert_eq!(built["tests_run"], false);
        assert_receipt_stages(&dir, &built);
        let approvals = ApprovalStore::inspect(fixture.config.approvals_path()).unwrap();
        let consumed = approvals
            .iter()
            .find(|row| row.request.request_id == built["approval_request_id"])
            .unwrap();
        let resolved = consumed.resolved_at.unwrap();
        let planned = built["planned_at"]
            .as_str()
            .unwrap()
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();
        assert!(
            resolved <= planned && planned < consumed.request.expires_at,
            "build grant and receipt out of order: {resolved} / {planned} / {}",
            consumed.request.expires_at
        );
        for (role, calibrated) in ["checks", "probe"].into_iter().zip(hashes) {
            let path = format!("{role}/program");
            let bytes = fs::read(dir.join(&path)).unwrap();
            assert!(!bytes.is_empty());
            assert_eq!(digest(&bytes), calibrated);
            assert_eq!(
                built["artifacts"][role],
                json!({
                    "path":path,"sha256":calibrated,"bytes":bytes.len()
                })
            );
        }
        for (path, text) in [
            ("lib.rs", INTERFACE.to_owned()),
            ("checks.rs", CHECKS.to_owned()),
            ("totals.rs", SOURCE.replacen(expected, replacement, 1)),
            (
                "probe.rs",
                include_str!("../scripts/empty_sum_probe.rs").to_owned(),
            ),
        ] {
            assert_eq!(fs::read(dir.join(path)).unwrap(), text.as_bytes());
        }
        fixture.assert_grant("build", VERIFY, build_hash, ApprovalStatus::Consumed);
        fixture.assert_grant("build", "sum-other", build_hash, ApprovalStatus::Approved);
        assert_eq!(
            ApprovalStore::inspect(fixture.config.approvals_path())
                .unwrap()
                .len(),
            3
        );
        assert!(!dir.join("test").exists());
        for key in [VERIFY, "sum-other"] {
            fixture.verification_refused("build-empty-sum", key, build_hash);
        }

        let history = snapshot(fixture.project.path());
        let metadata = artifact_metadata(&dir);
        let test_preflight = success(
            "test_preflight",
            fixture
                .verification_command("preflight-empty-sum-test", VERIFY, build_hash)
                .output()
                .unwrap(),
        );
        assert_eq!(
            success(
                "test_preflight_repeat",
                fixture
                    .verification_command("preflight-empty-sum-test", VERIFY, build_hash)
                    .output()
                    .unwrap()
            ),
            test_preflight
        );
        // Preflight must not recreate or rewrite even byte-identical executables.
        assert_eq!(artifact_metadata(&dir), metadata);
        assert_eq!(snapshot(fixture.project.path()), history);
        assert_eq!(test_preflight["status"], "ready_for_test_approval");
        assert_eq!(test_preflight["tests_run"], false);
        let test_intent = &test_preflight["test_intent"];
        let test_hash = test_preflight["test_intent_sha256"].as_str().unwrap();
        assert_eq!(test_hash, digest(serde_json::to_vec(test_intent).unwrap()));
        assert_eq!(
            test_intent,
            &json!({
                "schema":"empty-sum-v1:test:1", "project_id":fixture.config.project_ref,
                "verification_key":VERIFY, "build_intent_sha256":build_hash,
                "build_approval_request_id":built["approval_request_id"],
                "planned_sha256":digest(fs::read(dir.join("planned.json")).unwrap()),
                "started_sha256":digest(fs::read(dir.join("started.json")).unwrap()),
                "built_sha256":digest(fs::read(dir.join("built.json")).unwrap()),
                "artifacts":built["artifacts"],
                "executor_sha256":digest(include_bytes!("../src/loop_controller/empty_sum/test_executor.rs")),
                "oracle_sha256":intent["recipe"]["oracle"],
                "results_sha256":intent["recipe"]["results"]
            })
        );
        fixture.verification_refused("test-empty-sum", VERIFY, test_hash);
        fixture.approve_verification("test", VERIFY, test_hash);
        assert!(!dir.join("test").exists());
        let test_dir = dir.join("test");
        let output = fixture
            .verification_command("test-empty-sum", VERIFY, test_hash)
            .output()
            .unwrap_or_else(|_| panic!("test launch failed: {}", test_diagnostics(&test_dir)));
        let diagnostics = || {
            use std::os::unix::process::ExitStatusExt;

            let stderr_class = match output.stderr.as_slice() {
                b"" => "empty",
                b"steerbox: fixed functional verification failed\n" => "functional_failed",
                b"steerbox: fixed test unavailable; inspect approval and test records before retry\n" => {
                    "verification_unavailable"
                }
                _ => "unknown",
            };
            let dir_class = match fs::symlink_metadata(&test_dir) {
                Ok(meta) if meta.is_dir() => "directory",
                Ok(_) => "other_type",
                Err(error) if error.kind() == ErrorKind::NotFound => "missing",
                Err(error) if error.kind() == ErrorKind::PermissionDenied => "permission_denied",
                Err(_) => "metadata_error",
            };
            let id = format!("verify-{VERIFY}:test:approval");
            let (approval_status, approval_scope) =
                match ApprovalStore::inspect(fixture.config.approvals_path()) {
                    Ok(records) => match records.iter().find(|row| row.request.request_id == id) {
                        Some(row) => (json!(row.status), json!(row.scope)),
                        None => (json!("missing"), Value::Null),
                    },
                    Err(_) => (json!("unavailable"), Value::Null),
                };
            let mut details = test_diagnostics(&test_dir);
            details["directory_class"] = json!(dir_class);
            details["exit_code"] = json!(output.status.code());
            details["signal"] = json!(output.status.signal());
            details["stderr_class"] = json!(stderr_class);
            details["stdout_bytes"] = json!(output.stdout.len());
            details["stderr_bytes"] = json!(output.stderr.len());
            details["test_approval"] = approval_status;
            details["test_scope"] = approval_scope;
            details
        };
        assert_eq!(
            output.status.code(),
            Some(if verdict == "passed" { 0 } else { 1 }),
            "{}",
            diagnostics()
        );
        if verdict == "passed" {
            assert!(output.stderr.is_empty(), "{}", diagnostics());
        } else {
            assert!(
                String::from_utf8_lossy(&output.stderr).lines().next()
                    == Some("steerbox: fixed functional verification failed"),
                "{}",
                diagnostics()
            );
        }
        let tested: Value = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|_| panic!("invalid test result: {}", diagnostics()));
        assert_eq!(tested, read_receipt(&test_dir, "tested.json"));
        assert_receipt_stages(&test_dir, &tested);
        assert_eq!(tested["schema"], "empty-sum-v1:test-run:1");
        assert_eq!(tested["status"], "tested");
        assert_eq!(tested["tests_run"], true);
        assert_eq!(
            tested["approval_request_id"],
            format!("verify-{VERIFY}:test:approval")
        );
        assert_eq!(tested["test_intent_sha256"], test_hash);
        assert_eq!(tested["test_intent"], *test_intent);
        assert_eq!(tested["verdict"], verdict);
        let test_exit = if verdict == "passed" { 0 } else { 101 };
        assert_eq!(tested["test_exit"], test_exit);
        assert_eq!(tested["result"]["verdict"], verdict);
        assert_eq!(tested["result"]["test_exit"], test_exit);
        let cases = [
            (
                "empty",
                vec![],
                if verdict == "passed" { 0 } else { 42 },
                if verdict == "passed" { "0\n" } else { "" },
            ),
            ("singleton", vec!["7"], 0, "7\n"),
            (
                "mixed_signs",
                vec!["2147483647", "5", "-2"],
                0,
                "2147483650\n",
            ),
            ("negatives", vec!["-7", "-2"], 0, "-9\n"),
            ("nonempty_zero", vec!["-9", "9"], 0, "0\n"),
        ];
        let mut rows = String::new();
        let probes: Vec<_> = cases
            .into_iter()
            .map(|(case, argv, exit, stdout)| {
                let label = if exit == 42 { "panic" } else { "passed" };
                rows.push_str(&format!(
                    "{case} exit={exit} verdict={label} argv={}\n",
                    argv.join(" ")
                ));
                json!({"case":case,"argv":argv,"exit":exit,"stdout_sha256":digest(stdout)})
            })
            .collect();
        assert_eq!(tested["result"]["probes"], json!(probes));
        assert_eq!(tested["result"]["suite_sha256"], digest(rows));
        assert!(tested["result"]["transcript_sha256"]
            .as_str()
            .unwrap()
            .starts_with("sha256:"));
        assert_eq!(artifact_metadata(&dir), metadata);
        artifact_metadata(&test_dir);
        for role in ["checks", "probe"] {
            assert_eq!(
                fs::read(test_dir.join(role).join("program")).unwrap(),
                fs::read(dir.join(role).join("program")).unwrap()
            );
        }
        fixture.assert_grant("test", VERIFY, test_hash, ApprovalStatus::Consumed);
        let approvals = ApprovalStore::inspect(fixture.config.approvals_path()).unwrap();
        let decision = approvals
            .iter()
            .find(|row| row.request.request_id == tested["approval_request_id"])
            .unwrap();
        let at = |value: &Value| {
            value
                .as_str()
                .unwrap()
                .parse::<chrono::DateTime<chrono::Utc>>()
                .unwrap()
        };
        let built_at = at(&built["completed_at"]);
        let requested = decision.request.created_at;
        let resolved = decision.resolved_at.unwrap();
        let planned = at(&tested["planned_at"]);
        assert!(
            built_at <= requested
                && requested <= resolved
                && resolved <= planned
                && planned < decision.request.expires_at,
            "test approval chronology: {built_at} / {requested} / {resolved} / {planned}"
        );
        let before_inspection = snapshot(fixture.project.path());
        let inspect_at = chrono::Utc::now();
        let result = fixture
            .verification_command("inspect-empty-sum", VERIFY, build_hash)
            .output()
            .unwrap();
        let returned = chrono::Utc::now();
        let completed = at(&tested["completed_at"]);
        if !result.status.success() {
            eprintln!("inspection chronology: {completed} / {inspect_at} / {returned}");
        }
        let inspection = success("inspect", result);
        assert_eq!(
            inspection,
            json!({
                "schema":"empty-sum-v1:inspection:1",
                "publication_task_run_id":intent["task_run_id"],
                "proposal_task_run_id":"task-propose",
                "build_intent_sha256":build_hash,
                "receipt_sha256":digest(fs::read(test_dir.join("tested.json")).unwrap()),
                "status":if verdict == "passed" {"functional_tests_passed"} else {"incomplete"},
                "incomplete_reason":(verdict == "failed").then_some("functional_test_failed"),
            })
        );
        assert_eq!(snapshot(fixture.project.path()), before_inspection);
        if verdict == "passed" {
            passing_result = Some(tested["result"].clone());
        } else {
            // A fully consistent passing result still contradicts the calibrated defect.
            let path = test_dir.join("tested.json");
            let original = fs::read(&path).unwrap();
            let mut contradictory = tested.clone();
            contradictory["result"] = passing_result.take().unwrap();
            contradictory["verdict"] = json!("passed");
            contradictory["test_exit"] = json!(0);
            let fields = contradictory.as_object_mut().unwrap();
            fields.remove("delivery_status").unwrap();
            fields.remove("incomplete_reason").unwrap();
            fs::write(&path, serde_json::to_vec(&contradictory).unwrap()).unwrap();
            fixture.verification_refused("inspect-empty-sum", VERIFY, build_hash);
            fs::write(&path, original).unwrap();
            assert_eq!(snapshot(fixture.project.path()), before_inspection);
        }
        for subcommand in ["test-empty-sum", "request-empty-sum-test"] {
            fixture.verification_refused(subcommand, VERIFY, test_hash);
        }
        fixture.verification_refused("preflight-empty-sum-test", VERIFY, build_hash);
        fixture.verification_refused("build-empty-sum", VERIFY, build_hash);
        assert_eq!(snapshot(fixture.workspace.path()), workspace);
        assert_eq!(snapshot(fixture.private.path()), private);
        assert_eq!(fs::read(fixture.config.events_path()).unwrap(), events);
        assert_eq!(
            ApprovalStore::inspect(fixture.config.approvals_path())
                .unwrap()
                .len(),
            4
        );
        eprintln!("model-source verdict={verdict} build_receipts=verified test_receipts=verified replays=refused");
        if fixture.installed.is_some() {
            println!("installed_model_source=verified proposal=synthetic verdict={verdict}");
        }
    }
}

#[test]
fn model_publication_requires_exact_complete_original_manifest() {
    for case in 0..4 {
        let fixture = Fixture::new();
        let mut manifest = sources();
        match case {
            0 => {
                manifest.remove(1);
            }
            1 => {
                fs::write(
                    fixture.workspace.path().join("src/units.rs"),
                    "pub const UNIT: i32 = 1;\n",
                )
                .unwrap();
                manifest.push(("src/units.rs", "pub const UNIT: i32 = 1;\n"));
            }
            2 => {
                fs::write(
                    fixture.workspace.path().join("src/lib.rs"),
                    "pub mod totals;\n// changed\n",
                )
                .unwrap();
                manifest[1].1 = "pub mod totals;\n// changed\n";
            }
            3 => {
                fs::write(
                    fixture.workspace.path().join("checks.rs"),
                    "// changed checks\n",
                )
                .unwrap();
            }
            _ => unreachable!(),
        }
        fixture.publish(&manifest, EXPECTED, FIXED, true);
        fixture.assert_refused();
    }
}

#[test]
fn model_publication_rechecks_every_current_input() {
    for (path, _) in sources().into_iter().chain([("checks.rs", CHECKS)]) {
        let fixture = Fixture::new();
        let receipt = fixture.publish(&sources(), EXPECTED, FIXED, true);
        assert_ready(&fixture, &receipt, "empty-sum-v1:build:3");
        fs::write(fixture.workspace.path().join(path), "// drift\n").unwrap();
        fixture.assert_refused();
    }
}

#[test]
fn unbound_source_set_is_refused_and_verified_candidate_binds_dynamic_build() {
    let fixture = Fixture::new();
    fixture.publish(&sources(), EXPECTED, FIXED, false);
    fixture.assert_refused();
    let fixture = Fixture::new();
    let receipt = fixture.publish(
        &sources(),
        EXPECTED,
        "let mut total = 1_i64;\n    for &value in values {",
        true,
    );
    let preflight = assert_ready(&fixture, &receipt, "empty-sum-v1:build:4");
    assert_eq!(
        preflight["build_intent"]["artifact_policy"],
        "local_build_receipt"
    );
    assert_eq!(
        preflight["build_intent"]["source_binding"],
        "verified_model_proposal"
    );
}

#[test]
fn model_publication_rechecks_completed_proposal_history() {
    let fixture = Fixture::new();
    let receipt = fixture.publish(&sources(), EXPECTED, FIXED, true);
    let preflight = assert_ready(&fixture, &receipt, "empty-sum-v1:build:3");
    let mut events = EventLog::open(fixture.config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    let event = events
        .iter_mut()
        .find(|event| {
            event.event_type == "model_call_completed"
                && event.payload.get("staged_proposal").is_some()
        })
        .unwrap();
    event.payload["model_call_id"] = json!("different-model-call");
    let mut bytes = Vec::new();
    for event in events {
        serde_json::to_writer(&mut bytes, &event).unwrap();
        bytes.push(b'\n');
    }
    fs::write(fixture.config.events_path(), bytes).unwrap();
    fixture.assert_refused();
    let history = snapshot(fixture.project.path());
    let workspace = snapshot(fixture.workspace.path());
    for subcommand in ["request-empty-sum-build", "decide-empty-sum-build"] {
        let mut command = fixture.command(subcommand);
        command
            .arg(fixture.config.config_path())
            .arg(KEY)
            .arg(fixture.workspace.path())
            .arg("sum-check")
            .arg(preflight["build_intent_sha256"].as_str().unwrap());
        if subcommand == "decide-empty-sum-build" {
            command.arg("approve-once");
        }
        let output = command.output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(output.stdout.is_empty());
        assert_eq!(snapshot(fixture.project.path()), history);
        assert_eq!(snapshot(fixture.workspace.path()), workspace);
    }
}

#[test]
fn legacy_calibrated_publication_keeps_original_build_intent_schema() {
    for (expected, replacement) in [
        (EXPECTED, FIXED),
        ("pub fn sum", "// comment only\npub fn sum"),
    ] {
        let fixture = Fixture::new();
        let mut command = fixture.command("apply-source");
        let candidate = SOURCE.replacen(expected, replacement, 1);
        command
            .arg(fixture.config.config_path())
            .arg(KEY)
            .arg(fixture.workspace.path())
            .args([
                TARGET,
                &digest(SOURCE),
                "--approve-once",
                &digest(&candidate),
            ]);
        let receipt = success(
            "fixture_command",
            fixture.send(
                command,
                &json!({"expected":expected,"replacement":replacement}).to_string(),
            ),
        );
        let preflight = assert_ready(&fixture, &receipt, "empty-sum-v1:build:2");
        for field in ["source_binding", "source_set_sha256", "proposal_source"] {
            assert!(preflight["build_intent"].get(field).is_none(), "{field}");
        }
    }
}

#[cfg(target_os = "linux")]
#[path = "empty_sum_model_source/candidate.rs"]
mod candidate;
