use super::*;

#[path = "baseline.rs"]
mod baseline;

const CORRECT: &str = "pub fn sum(values: &[i32]) -> i64 {\n    values.iter().fold(0_i64, |total, &value| total + i64::from(value))\n}\n";
const WRONG: &str = "pub fn sum(values: &[i32]) -> i64 {\n    let (first, rest) = values.split_first().unwrap();\n    rest.iter().fold(i64::from(*first), |total, &value| total + i64::from(value))\n}\n";
const SYNTAX_ERROR: &str = "pub fn sum(values: &[i32]) -> i64 {\n    let total = ;\n    total\n}\n";
const TYPE_ERROR: &str =
    "pub fn sum(_: &[i32]) -> i64 {\n    let total: i64 = \"not an integer\";\n    total\n}\n";
const OTHER: &str = "candidate-other";

fn success(output: Output) -> Value {
    success_at("baseline", Ok(output))
}

fn success_at(stage: &'static str, output: std::io::Result<Output>) -> Value {
    let output = output.unwrap_or_else(|_| panic!("stage={stage} launch_failed"));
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
            "stage={stage} status={:?} stdout_bytes={} stderr_bytes={} stderr_class={stderr_class}",
            output.status.code(),
            output.stdout.len(),
            output.stderr.len()
        )
    };
    assert!(output.status.success(), "{}", diagnostic());
    serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|_| panic!("{} invalid_json", diagnostic()))
}

#[test]
fn success_diagnostics_use_fixed_stages_and_never_echo_output() {
    use std::os::unix::process::ExitStatusExt;
    let failure = Output {
        status: std::process::ExitStatus::from_raw(1 << 8),
        stdout: b"PRIVATE_STDOUT".to_vec(),
        stderr: b"PRIVATE_STDERR".to_vec(),
    };
    let panic = std::panic::catch_unwind(|| success_at("test_preflight", Ok(failure))).unwrap_err();
    let text = panic.downcast_ref::<String>().unwrap();
    assert!(text.contains("stage=test_preflight"));
    assert!(text.contains("status=Some(1)"));
    assert!(text.contains("stderr_class=other"));
    assert!(text.contains("stdout_bytes=14") && text.contains("stderr_bytes=14"));
    assert!(!text.contains("PRIVATE"));
}

fn timed_candidate_test(fixture: &Fixture, hash: &str) -> (Output, Value) {
    let wall_before = chrono::Utc::now();
    let monotonic_before = std::time::Instant::now();
    let result = fixture
        .verification_command("test-empty-sum", VERIFY, hash)
        .output();
    let elapsed = monotonic_before.elapsed();
    let wall_after = chrono::Utc::now();
    let clock = decision_clock_diagnostic(wall_before, wall_after, elapsed);
    let output =
        result.unwrap_or_else(|_| panic!("stage=test_execute launch_failed clock={clock}"));
    (output, clock)
}

fn drift(path: &Path) -> Vec<u8> {
    let original = fs::read(path).unwrap();
    let changed = if path
        .extension()
        .is_some_and(|extension| extension == "json")
    {
        let mut receipt: Value = serde_json::from_slice(&original).unwrap();
        receipt["verification_key"] = json!("drifted-key");
        serde_json::to_vec(&receipt).unwrap()
    } else {
        let mut bytes = original.clone();
        bytes[0] ^= 1;
        bytes
    };
    fs::write(path, changed).unwrap();
    original
}

fn consumed(fixture: &Fixture, stage: &str) -> usize {
    ApprovalStore::inspect(fixture.config.approvals_path())
        .unwrap()
        .iter()
        .filter(|record| {
            record.request.tool_id == format!("{stage}_empty_sum_v1")
                && record.status == ApprovalStatus::Consumed
        })
        .count()
}

struct Candidate {
    fixture: Fixture,
    hash: String,
    dir: PathBuf,
    intent: Value,
}

impl Candidate {
    fn new(source: &str) -> Self {
        let candidate = Self::published(source);
        let fixture = &candidate.fixture;
        fixture.verification_refused("build-empty-sum", VERIFY, &candidate.hash);
        fixture.approve_verification("build", VERIFY, &candidate.hash);
        fixture.approve_verification("build", OTHER, &candidate.hash);
        assert!(!candidate.dir.exists());
        assert_eq!(consumed(fixture, "build"), 0);
        candidate
    }

    fn published(source: &str) -> Self {
        for legacy in [
            SOURCE.to_owned(),
            SOURCE.replacen(EXPECTED, FIXED, 1),
            SOURCE.replacen("pub fn sum", "// comment only\npub fn sum", 1),
        ] {
            assert_ne!(digest(source), digest(legacy));
        }
        let fixture = Fixture::new();
        let publication = fixture.publish(&sources(), SOURCE, source, true);
        let preflight = assert_ready(&fixture, &publication, "empty-sum-v1:build:4");
        let intent = preflight["build_intent"].clone();
        assert_eq!(intent["artifact_policy"], "local_build_receipt");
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
        assert_eq!(intent["after_sha256"], digest(source));
        let hash = preflight["build_intent_sha256"]
            .as_str()
            .unwrap()
            .to_owned();
        let dir = fixture
            .project
            .path()
            .join(".steerbox")
            .join(format!("build-{}", hash.strip_prefix("sha256:").unwrap()));
        assert_eq!(consumed(&fixture, "build"), 0);
        assert_eq!(consumed(&fixture, "test"), 0);
        Self {
            fixture,
            hash,
            dir,
            intent,
        }
    }

    fn build(&self) -> Value {
        let built = success_at(
            "build",
            self.fixture
                .verification_command("build-empty-sum", VERIFY, &self.hash)
                .output(),
        );
        assert_eq!(built, read_receipt(&self.dir, "built.json"));
        assert_eq!(built["schema"], "empty-sum-v1:build-run:1");
        assert_eq!(built["status"], "built");
        assert_eq!(built["build_intent"], self.intent);
        assert_eq!(built["build_intent_sha256"], self.hash);
        assert_eq!(built["verification_key"], VERIFY);
        assert_eq!(
            built["approval_request_id"],
            format!("verify-{VERIFY}:build:approval")
        );
        assert_eq!(built["tests_run"], false);
        assert_eq!(built["tests_authorized"], false);
        assert_receipt_stages(&self.dir, &built);
        for role in ["checks", "probe"] {
            let path = format!("{role}/program");
            let bytes = fs::read(self.dir.join(&path)).unwrap();
            assert!(!bytes.is_empty());
            assert_eq!(
                built["artifacts"][role],
                json!({"path":path,"bytes":bytes.len(),"sha256":digest(&bytes)})
            );
        }
        assert_eq!(consumed(&self.fixture, "build"), 1);
        assert_eq!(consumed(&self.fixture, "test"), 0);
        self.fixture
            .assert_grant("build", OTHER, &self.hash, ApprovalStatus::Approved);
        self.refuse_build_replays();
        built
    }

    fn refuse_build_replays(&self) {
        for key in [VERIFY, OTHER] {
            self.fixture
                .verification_refused("build-empty-sum", key, &self.hash);
        }
    }

    fn assert_inspection(&self, receipt: &str, reason: Option<&str>) {
        self.assert_inspection_labeled(receipt, reason, "other");
    }

    fn assert_inspection_labeled(&self, receipt: &str, reason: Option<&str>, phase: &'static str) {
        let fixture = &self.fixture;
        let history = snapshot(fixture.project.path());
        let workspace = snapshot(fixture.workspace.path());
        let private = snapshot(fixture.private.path());
        let expected = json!({
            "schema": "empty-sum-v1:inspection:1",
            "build_intent_sha256": self.hash,
            "publication_task_run_id": self.intent["task_run_id"],
            "proposal_task_run_id": "task-propose",
            "receipt_sha256": digest(fs::read(self.dir.join(receipt)).unwrap()),
            "status": if reason.is_some() { "incomplete" } else { "functional_tests_passed" },
            "incomplete_reason": reason,
        });
        for repeat in 1..=2 {
            let output = fixture
                .verification_command("inspect-empty-sum", VERIFY, &self.hash)
                .output()
                .unwrap_or_else(|_| {
                    panic!("inspection launch failed: phase={phase} repeat={repeat}")
                });
            let stderr_class = match output.stderr.as_slice() {
                b"" => "empty",
                b"steerbox: fixed verification evidence unavailable\n" => "evidence_unavailable",
                _ => "other",
            };
            let diagnostic = || {
                format!(
                "phase={phase} repeat={repeat} stderr_class={stderr_class} status={:?} stdout_bytes={} stderr_bytes={}",
                output.status.code(), output.stdout.len(), output.stderr.len()
            )
            };
            assert!(output.status.success(), "{}", diagnostic());
            let actual: Option<Value> = serde_json::from_slice(&output.stdout).ok();
            assert!(actual.as_ref() == Some(&expected), "{}", diagnostic());
            assert!(
                snapshot(fixture.project.path()) == history,
                "{}",
                diagnostic()
            );
            assert!(
                snapshot(fixture.workspace.path()) == workspace,
                "{}",
                diagnostic()
            );
            assert!(
                snapshot(fixture.private.path()) == private,
                "{}",
                diagnostic()
            );
        }
    }

    fn assert_test_approval_predates_build_completion(
        &self,
        ledger_path: &Path,
        reason: Option<&str>,
    ) {
        let bytes = fs::read(ledger_path).unwrap();
        let build = read_receipt(&self.dir, "built.json");
        let completed: chrono::DateTime<chrono::Utc> =
            serde_json::from_value(build["completed_at"].clone()).unwrap();
        let created = completed - chrono::Duration::milliseconds(1);
        let test_id = format!("verify-{VERIFY}:test:approval");
        let mut changed = Vec::new();
        for line in bytes.split(|b| *b == b'\n').filter(|line| !line.is_empty()) {
            let mut record: steerbox::approval_contract::ApprovalRecord =
                serde_json::from_slice(line).unwrap();
            let request = &mut record.request;
            if request.request_id == test_id {
                assert!(request.created_at >= completed);
                let ttl = request.expires_at - request.created_at;
                request.created_at = created;
                request.expires_at = created + ttl;
            }
            serde_json::to_writer(&mut changed, &record).unwrap();
            changed.push(b'\n');
        }
        fs::write(ledger_path, changed).unwrap();
        let test = ApprovalStore::inspect(ledger_path)
            .unwrap()
            .into_iter()
            .find(|record| record.request.request_id == test_id)
            .unwrap();
        assert_eq!(test.request.created_at, created);
        assert_eq!(test.status, ApprovalStatus::Consumed);
        assert!((completed..test.request.expires_at).contains(&test.resolved_at.unwrap()));
        self.fixture
            .verification_refused("inspect-empty-sum", VERIFY, &self.hash);
        fs::write(ledger_path, bytes).unwrap();
        self.assert_inspection("test/tested.json", reason);
    }

    fn test_preflight(&self) -> Value {
        let before = snapshot(self.fixture.project.path());
        let metadata = artifact_metadata(&self.dir);
        let report = success_at(
            "test_preflight",
            self.fixture
                .verification_command("preflight-empty-sum-test", VERIFY, &self.hash)
                .output(),
        );
        assert_eq!(snapshot(self.fixture.project.path()), before);
        assert_eq!(artifact_metadata(&self.dir), metadata);
        assert_eq!(report["status"], "ready_for_test_approval");
        assert_eq!(report["tests_run"], false);
        let intent = &report["test_intent"];
        assert_eq!(intent["schema"], "empty-sum-v1:test:1");
        assert_eq!(intent["artifact_policy"], "local_build_receipt");
        assert_eq!(intent["build_intent_sha256"], self.hash);
        assert_eq!(
            intent["artifacts"],
            read_receipt(&self.dir, "built.json")["artifacts"]
        );
        for (field, file) in [
            ("planned_sha256", "planned.json"),
            ("started_sha256", "started.json"),
            ("built_sha256", "built.json"),
        ] {
            assert_eq!(
                intent[field],
                digest(fs::read(self.dir.join(file)).unwrap())
            );
        }
        assert_eq!(
            report["test_intent_sha256"],
            digest(serde_json::to_vec(intent).unwrap())
        );
        report
    }
}

fn run_candidate(source: &str, verdict: &str, exit: i32) {
    let candidate = Candidate::new(source);
    candidate.build();
    let fixture = &candidate.fixture;
    fixture.verification_refused("inspect-empty-sum", VERIFY, &candidate.hash);
    let report = candidate.test_preflight();
    let test_hash = report["test_intent_sha256"].as_str().unwrap();
    let metadata = artifact_metadata(&candidate.dir);
    fixture.verification_refused("test-empty-sum", VERIFY, test_hash);
    let ledger = fixture.config.approvals_path();
    let before_request = fs::read(&ledger).unwrap();
    fixture.approve_verification("test", VERIFY, test_hash);
    let approved = fs::read(&ledger).unwrap();
    assert_eq!(artifact_metadata(&candidate.dir), metadata);
    assert!(!candidate.dir.join("test").exists());
    assert_eq!(consumed(fixture, "test"), 0);
    let test_dir = candidate.dir.join("test");
    let test_id = format!("verify-{VERIFY}:test:approval");
    let approval_before = approval_diagnostic(
        ApprovalStore::inspect(&ledger).map_err(|_| ()),
        &test_id,
        chrono::Utc::now(),
    );
    let (output, clock) = timed_candidate_test(fixture, test_hash);
    let stderr_class = match output.stderr.as_slice() {
        b"" => "empty",
        b"steerbox: fixed functional verification failed\n" => "functional_failed",
        b"steerbox: fixed test unavailable; inspect approval and test records before retry\n" => {
            "verification_unavailable"
        }
        _ => "unknown",
    };
    let test_consumed = ApprovalStore::inspect(&ledger).ok().and_then(|records| {
        records
            .iter()
            .find(|record| record.request.request_id == test_id)
            .map(|record| record.status == ApprovalStatus::Consumed)
    });
    let approval_after = approval_diagnostic(
        ApprovalStore::inspect(&ledger).map_err(|_| ()),
        &test_id,
        chrono::Utc::now(),
    );
    let diagnostics = || {
        let mut report = test_diagnostics(&test_dir);
        report["exit_code"] = json!(output.status.code());
        report["stderr_class"] = json!(stderr_class);
        report["stdout_bytes"] = json!(output.stdout.len());
        report["stderr_bytes"] = json!(output.stderr.len());
        report["test_consumed"] = json!(test_consumed);
        report["approval_before"] = approval_before.clone();
        report["approval_after"] = approval_after.clone();
        report["stage"] = json!("test_execute");
        report["clock"] = clock.clone();
        report
    };
    assert_eq!(output.status.code(), Some(exit), "{}", diagnostics());
    let expected_stderr = if verdict == "passed" {
        "empty"
    } else {
        "functional_failed"
    };
    assert_eq!(stderr_class, expected_stderr, "{}", diagnostics());
    assert_eq!(test_consumed, Some(true), "{}", diagnostics());
    let tested: Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|_| panic!("invalid test result: {}", diagnostics()));
    assert!(
        tested == read_receipt(&test_dir, "tested.json"),
        "test receipt mismatch: {}",
        diagnostics()
    );
    assert_receipt_stages(&test_dir, &tested);
    assert_eq!(tested["schema"], "empty-sum-v1:test-run:1");
    assert_eq!(tested["status"], "tested");
    assert_eq!(tested["tests_run"], true);
    assert_eq!(tested["test_intent"], report["test_intent"]);
    assert_eq!(tested["test_intent_sha256"], test_hash);
    assert_eq!(tested["verdict"], verdict);
    assert_eq!(tested["test_exit"], if exit == 0 { 0 } else { 101 });
    assert_eq!(tested["result"]["verdict"], verdict);
    let probes = tested["result"]["probes"].as_array().unwrap();
    assert_eq!(probes.len(), 5);
    assert_eq!(probes[0]["case"], "empty");
    assert_eq!(probes[0]["exit"], if exit == 0 { 0 } else { 42 });
    for probe in &probes[1..] {
        assert_eq!(probe["exit"], 0);
    }
    assert_eq!(artifact_metadata(&candidate.dir), metadata);
    fixture.assert_grant("test", VERIFY, test_hash, ApprovalStatus::Consumed);
    assert_eq!(consumed(fixture, "test"), 1);
    let reason = (verdict == "failed").then_some("functional_test_failed");
    candidate.assert_inspection("test/tested.json", reason);
    assert_eq!(artifact_metadata(&candidate.dir), metadata);
    fixture.verification_refused("inspect-empty-sum", OTHER, &candidate.hash);
    fixture.verification_refused("inspect-empty-sum", VERIFY, test_hash);

    // Replay intact ledger prefixes, leaving the terminal receipt untouched.
    let after_consumption = fs::read(&ledger).unwrap();
    for prefix in [before_request, approved] {
        assert!(after_consumption.starts_with(&prefix));
        fs::write(&ledger, prefix).unwrap();
        fixture.verification_refused("inspect-empty-sum", VERIFY, &candidate.hash);
        fs::write(&ledger, &after_consumption).unwrap();
        candidate.assert_inspection("test/tested.json", reason);
    }
    candidate.assert_test_approval_predates_build_completion(&ledger, reason);

    let terminal = test_dir.join("tested.json");
    let original = fs::read(&terminal).unwrap();
    let mut probe_drift = tested.clone();
    let wrong_digest = digest(b"8\n");
    assert_eq!(probes[1]["case"], "singleton");
    assert_ne!(probes[1]["stdout_sha256"], wrong_digest);
    probe_drift["result"]["probes"][1]["stdout_sha256"] = json!(wrong_digest);
    fs::write(&terminal, serde_json::to_vec(&probe_drift).unwrap()).unwrap();
    fixture.verification_refused("inspect-empty-sum", VERIFY, &candidate.hash);
    fs::write(&terminal, &original).unwrap();
    candidate.assert_inspection("test/tested.json", reason);

    let mut changed = tested;
    changed["test_intent_sha256"] = json!(candidate.hash);
    fs::write(&terminal, serde_json::to_vec(&changed).unwrap()).unwrap();
    fixture.verification_refused("inspect-empty-sum", VERIFY, &candidate.hash);
    fs::write(&terminal, original).unwrap();
    candidate.assert_inspection("test/tested.json", reason);

    let conflict = test_dir.join("uncertain.json");
    fs::copy(&terminal, &conflict).unwrap();
    fixture.verification_refused("inspect-empty-sum", VERIFY, &candidate.hash);
    fs::write(&conflict, b"{").unwrap();
    fixture.verification_refused("inspect-empty-sum", VERIFY, &candidate.hash);
    fs::remove_file(conflict).unwrap();
    candidate.assert_inspection("test/tested.json", reason);
    for subcommand in ["test-empty-sum", "request-empty-sum-test"] {
        fixture.verification_refused(subcommand, VERIFY, test_hash);
    }
    fixture.verification_refused("preflight-empty-sum-test", VERIFY, &candidate.hash);
    fs::rename(&test_dir, fixture.private.path().join("lost-test")).unwrap();
    fixture.verification_refused("test-empty-sum", VERIFY, test_hash);
    fs::rename(&candidate.dir, fixture.private.path().join("lost-build")).unwrap();
    candidate.refuse_build_replays();
    assert_eq!(consumed(fixture, "build"), 1);
    assert_eq!(consumed(fixture, "test"), 1);
}

#[test]
fn correct_noncalibrated_candidate_requires_separate_build_and_test_approval() {
    run_candidate(CORRECT, "passed", 0);
}

#[test]
fn compilable_noncalibrated_candidate_can_fail_independent_functional_tests() {
    run_candidate(WRONG, "failed", 1);
}

#[test]
fn unexpected_probe_stderr_is_incomplete_without_a_verdict_or_replay() {
    let source = format!(
        "#[cfg(test)]\n{CORRECT}#[cfg(not(test))]\npub fn sum(_: &[i32]) -> i64 {{ eprintln!(\"PRIVATE_PROBE\"); 0 }}\n"
    );
    let candidate = Candidate::new(&source);
    candidate.build();
    let fixture = &candidate.fixture;
    let report = candidate.test_preflight();
    let hash = report["test_intent_sha256"].as_str().unwrap();
    fixture.approve_verification("test", VERIFY, hash);
    let dir = candidate.dir.join("test");
    let (output, clock) = timed_candidate_test(fixture, hash);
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
        let test_id = format!("verify-{VERIFY}:test:approval");
        let approval = match ApprovalStore::inspect(fixture.config.approvals_path()) {
            Ok(records) => match records.iter().find(|row| row.request.request_id == test_id) {
                Some(row) => match row.status {
                    ApprovalStatus::Pending => "pending",
                    ApprovalStatus::Approved => "approved",
                    ApprovalStatus::Rejected => "rejected",
                    ApprovalStatus::Consumed => "consumed",
                    ApprovalStatus::Expired => "expired",
                },
                None => "missing",
            },
            Err(_) => "unavailable",
        };
        let mut details = test_diagnostics(&dir);
        details["exit_code"] = json!(output.status.code());
        details["signal"] = json!(output.status.signal());
        details["stderr_class"] = json!(stderr_class);
        details["stdout_bytes"] = json!(output.stdout.len());
        details["stderr_bytes"] = json!(output.stderr.len());
        details["test_approval"] = json!(approval);
        details["stage"] = json!("test_execute");
        details["clock"] = clock.clone();
        details["finalization_pending"] =
            json!(fs::symlink_metadata(dir.join("finalization-pending.json"))
                .is_ok_and(|meta| meta.is_file()));
        details
    };
    assert_eq!(output.status.code(), Some(1), "{}", diagnostics());
    assert!(output.stdout.is_empty(), "{}", diagnostics());
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("PRIVATE_PROBE"),
        "{}",
        diagnostics()
    );
    let receipt: Value = fs::read(dir.join("uncertain.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_else(|| panic!("uncertain receipt unavailable: {}", diagnostics()));
    assert_eq!(receipt["status"], "uncertain");
    assert_eq!(receipt["delivery_status"], "incomplete");
    assert_eq!(receipt["incomplete_reason"], "test_execution_uncertain");
    assert_eq!(receipt["failure"]["stage"], "probe");
    assert_eq!(receipt["failure"]["category"], "stderr_present");
    assert!(!receipt.to_string().contains("PRIVATE_PROBE"));
    assert!(receipt.get("verdict").is_none());
    assert!(!dir.join("tested.json").exists());
    candidate.assert_inspection_labeled(
        "test/uncertain.json",
        Some("test_execution_uncertain"),
        "initial_uncertain",
    );
    let path = dir.join("uncertain.json");
    let original = fs::read(&path).unwrap();
    for (field, value) in [
        ("category", Some(json!("unknown"))),
        ("stage", Some(json!("unknown"))),
        ("case", Some(json!("unknown"))),
        ("signal", None),
        ("extra", Some(json!("unexpected"))),
        ("exit_code", Some(json!(256))),
        ("stdout_bytes", Some(json!(65537))),
    ] {
        let mut changed = receipt.clone();
        let failure = changed["failure"].as_object_mut().unwrap();
        if let Some(value) = value {
            failure.insert(field.to_owned(), value);
        } else {
            failure.remove(field).unwrap();
        }
        fs::write(&path, serde_json::to_vec(&changed).unwrap()).unwrap();
        fixture.verification_refused("inspect-empty-sum", VERIFY, &candidate.hash);
    }
    fs::write(&path, original).unwrap();
    candidate.assert_inspection_labeled(
        "test/uncertain.json",
        Some("test_execution_uncertain"),
        "restored_uncertain",
    );
    fixture.assert_grant("test", VERIFY, hash, ApprovalStatus::Consumed);
    fixture.verification_refused("test-empty-sum", VERIFY, hash);
    assert_eq!(consumed(fixture, "test"), 1);
}

fn assert_compile_failure(
    candidate: &Candidate,
    stage: &str,
    output: Output,
    projection: Option<Value>,
) -> Value {
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr.lines().next(),
        Some("steerbox: fixed build unavailable; inspect approval and build records before retry")
    );
    for marker in [
        "pub fn sum",
        "let total = ;",
        "not an integer",
        "mismatched types",
        "error[E",
        "/src-check/",
    ] {
        assert!(!stderr.contains(marker));
    }
    let mut expected = read_receipt(&candidate.dir, "started.json");
    expected["status"] = json!("uncertain");
    expected["delivery_status"] = json!("incomplete");
    expected["incomplete_reason"] = json!("compile_stage_failed");
    expected["failure"] = json!({"stage":stage, "category":"nonzero_exit", "exit_code":1});
    if let Some(projection) = projection {
        expected["failure"]["candidate_diagnostics"] = projection;
    }
    let receipt = read_receipt(&candidate.dir, "uncertain.json");
    assert_eq!(receipt["delivery_status"], "incomplete");
    assert_eq!(receipt, expected);
    candidate.assert_inspection("uncertain.json", Some("compile_stage_failed"));
    let receipt_path = candidate.dir.join("uncertain.json");
    let original = fs::read(&receipt_path).unwrap();
    let mut malformed = receipt.clone();
    malformed["failure"]["category"] = json!("unknown_compile_category");
    for changed in [
        malformed,
        {
            let mut missing = receipt.clone();
            missing["failure"]
                .as_object_mut()
                .unwrap()
                .remove("category");
            missing
        },
        {
            let mut extra = receipt.clone();
            extra["failure"]["unexpected"] = json!("extra");
            extra
        },
        {
            let mut out_of_range = receipt.clone();
            out_of_range["failure"]["exit_code"] = json!(256);
            out_of_range
        },
        {
            let mut out_of_range = receipt.clone();
            out_of_range["failure"]["exit_code"] = json!(0);
            out_of_range
        },
    ] {
        fs::write(&receipt_path, serde_json::to_vec(&changed).unwrap()).unwrap();
        candidate
            .fixture
            .verification_refused("inspect-empty-sum", VERIFY, &candidate.hash);
        fs::write(&receipt_path, &original).unwrap();
        candidate.assert_inspection("uncertain.json", Some("compile_stage_failed"));
    }
    receipt
}

fn with_projection_digest(mut projection: Value) -> Value {
    projection.as_object_mut().unwrap().remove("sha256");
    let hash = digest(serde_json::to_vec(&projection).unwrap());
    projection["sha256"] = json!(hash);
    projection
}

#[test]
fn fixed_type_error_projects_and_revalidates_candidate_diagnostics() {
    let candidate = Candidate::new(TYPE_ERROR);
    let fixture = &candidate.fixture;
    let output = fixture
        .verification_command("build-empty-sum", VERIFY, &candidate.hash)
        .output()
        .unwrap();
    let expected = with_projection_digest(json!({
        "schema": "steerbox-rustc-candidate-diagnostic:1",
        "source_sha256": digest(TYPE_ERROR),
        "stage": "checks",
        "exit_code": 1,
        "diagnostics": [{"code": "E0308", "line": 2, "column": 22}],
    }));
    let receipt = assert_compile_failure(&candidate, "checks", output, Some(expected));
    let path = candidate.dir.join("uncertain.json");
    let original = fs::read(&path).unwrap();
    let projection = &receipt["failure"]["candidate_diagnostics"];
    let mut stale = projection.clone();
    stale["diagnostics"][0]["code"] = json!("E0425");

    // Rehash invalid projections to test validation independently of digest drift.
    let mut wrong_source = projection.clone();
    wrong_source["source_sha256"] = json!(digest(SOURCE));
    let mut wrong_stage = projection.clone();
    wrong_stage["stage"] = json!("probe");
    let mut unsupported = projection.clone();
    unsupported["diagnostics"][0]["code"] = json!("E9999");
    let mut wrong_line = projection.clone();
    wrong_line["diagnostics"][0]["line"] = json!(TYPE_ERROR.lines().count() + 1);
    let mut wrong_column = projection.clone();
    wrong_column["diagnostics"][0]["column"] = json!(TYPE_ERROR.len() + 1);
    let mut end_of_line = projection.clone();
    end_of_line["diagnostics"][0]["column"] =
        json!(TYPE_ERROR.lines().nth(1).unwrap().chars().count() + 1);
    let mut extra = projection.clone();
    extra["repairable"] = json!(true);
    for invalid in [
        stale,
        with_projection_digest(wrong_source),
        with_projection_digest(wrong_stage),
        with_projection_digest(unsupported),
        with_projection_digest(wrong_line),
        with_projection_digest(wrong_column),
        with_projection_digest(end_of_line),
        with_projection_digest(extra),
    ] {
        let mut changed = receipt.clone();
        changed["failure"]["candidate_diagnostics"] = invalid;
        fs::write(&path, serde_json::to_vec(&changed).unwrap()).unwrap();
        fixture.verification_refused("inspect-empty-sum", VERIFY, &candidate.hash);
        fs::write(&path, &original).unwrap();
        candidate.assert_inspection("uncertain.json", Some("compile_stage_failed"));
    }
    assert!(!candidate.dir.join("built.json").exists());
    assert!(!candidate.dir.join("probe/program").exists());
    fixture.verification_refused("preflight-empty-sum-test", VERIFY, &candidate.hash);
    candidate.refuse_build_replays();
    assert_eq!(consumed(fixture, "build"), 1);
    assert_eq!(consumed(fixture, "test"), 0);
}

#[test]
fn syntax_error_consumes_build_once_without_probe_artifact_or_test_approval() {
    let candidate = Candidate::new(SYNTAX_ERROR);
    let fixture = &candidate.fixture;
    let output = fixture
        .verification_command("build-empty-sum", VERIFY, &candidate.hash)
        .output()
        .unwrap();
    let uncertain = assert_compile_failure(&candidate, "checks", output, None);
    assert_eq!(uncertain["status"], "uncertain");
    assert_eq!(uncertain["build_intent"], candidate.intent);
    assert_eq!(uncertain["tests_run"], false);
    assert!(!candidate.dir.join("built.json").exists());
    assert!(candidate.dir.join("started.json").exists());
    for role in ["checks", "probe"] {
        assert_eq!(fs::read_dir(candidate.dir.join(role)).unwrap().count(), 0);
    }
    fixture.assert_grant("build", VERIFY, &candidate.hash, ApprovalStatus::Consumed);
    assert_eq!(consumed(fixture, "build"), 1);
    assert_eq!(consumed(fixture, "test"), 0);
    fixture.verification_refused("preflight-empty-sum-test", VERIFY, &candidate.hash);
    fixture.verification_refused("request-empty-sum-test", VERIFY, &candidate.hash);
    assert!(ApprovalStore::inspect(fixture.config.approvals_path())
        .unwrap()
        .iter()
        .all(|r| r.request.tool_id != "test_empty_sum_v1"));
    candidate.refuse_build_replays();
    fs::rename(&candidate.dir, fixture.private.path().join("lost-build")).unwrap();
    candidate.refuse_build_replays();
}

#[test]
fn failed_probe_compile_keeps_checks_and_consumes_build_once_without_test_approval() {
    let source = format!("#[cfg(test)]\n{CORRECT}");
    let candidate = Candidate::new(&source);
    let fixture = &candidate.fixture;
    let output = fixture
        .verification_command("build-empty-sum", VERIFY, &candidate.hash)
        .output()
        .unwrap();
    let uncertain = assert_compile_failure(&candidate, "probe", output, None);
    assert_eq!(uncertain["status"], "uncertain");
    assert_eq!(uncertain["build_intent"], candidate.intent);
    assert_eq!(uncertain["build_intent_sha256"], candidate.hash);
    assert_eq!(uncertain["verification_key"], VERIFY);
    assert_eq!(uncertain["tests_run"], false);
    assert_eq!(uncertain["tests_authorized"], false);
    assert!(candidate.dir.join("planned.json").is_file());
    assert!(candidate.dir.join("started.json").is_file());
    assert!(!candidate.dir.join("built.json").exists());
    let checks = candidate.dir.join("checks/program");
    let metadata = fs::symlink_metadata(&checks).unwrap();
    assert!(metadata.is_file());
    assert_eq!(metadata.mode() & 0o7777, 0o700);
    assert_eq!(metadata.nlink(), 1);
    let checks_bytes = fs::read(&checks).unwrap();
    assert!(!checks_bytes.is_empty());
    assert!(!candidate.dir.join("probe/program").exists());
    assert_eq!(
        fs::read_dir(candidate.dir.join("probe")).unwrap().count(),
        0
    );
    fixture.assert_grant("build", VERIFY, &candidate.hash, ApprovalStatus::Consumed);
    fixture.assert_grant("build", OTHER, &candidate.hash, ApprovalStatus::Approved);
    assert_eq!(consumed(fixture, "build"), 1);
    assert_eq!(consumed(fixture, "test"), 0);
    fixture.verification_refused("preflight-empty-sum-test", VERIFY, &candidate.hash);
    fixture.verification_refused("request-empty-sum-test", VERIFY, &candidate.hash);
    assert!(ApprovalStore::inspect(fixture.config.approvals_path())
        .unwrap()
        .iter()
        .all(|record| record.request.tool_id != "test_empty_sum_v1"));
    assert!(!candidate.dir.join("test").exists());
    candidate.refuse_build_replays();
    assert_eq!(fs::read(&checks).unwrap(), checks_bytes);
    let lost = fixture.private.path().join("lost-build");
    fs::rename(&candidate.dir, &lost).unwrap();
    candidate.refuse_build_replays();
    assert!(!candidate.dir.exists());
    assert_eq!(fs::read(lost.join("checks/program")).unwrap(), checks_bytes);
    assert_eq!(consumed(fixture, "build"), 1);
    assert_eq!(consumed(fixture, "test"), 0);
    fixture.assert_grant("build", OTHER, &candidate.hash, ApprovalStatus::Approved);
}

#[test]
fn manual_source_with_identical_correct_content_is_refused_before_build() {
    let fixture = Fixture::new();
    fixture.publish(&sources(), SOURCE, CORRECT, false);
    assert_eq!(
        fs::read(fixture.workspace.path().join(TARGET)).unwrap(),
        CORRECT.as_bytes()
    );
    fixture.assert_refused();
    for subcommand in ["request-empty-sum-build", "build-empty-sum"] {
        fixture.verification_refused(subcommand, VERIFY, &digest(CORRECT));
    }
    assert_eq!(consumed(&fixture, "build"), 0);
    assert_eq!(consumed(&fixture, "test"), 0);
    assert_eq!(
        ApprovalStore::inspect(fixture.config.approvals_path())
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn dynamic_artifact_and_receipt_drift_do_not_consume_test_approval() {
    let candidate = Candidate::new(CORRECT);
    candidate.build();
    let fixture = &candidate.fixture;
    let report = candidate.test_preflight();
    let test_hash = report["test_intent_sha256"].as_str().unwrap();
    // Both programs and the receipt are checked before registering an approval.
    for relative in [
        "checks/program",
        "probe/program",
        "planned.json",
        "started.json",
        "built.json",
    ] {
        let path = candidate.dir.join(relative);
        let original = drift(&path);
        fixture.verification_refused("preflight-empty-sum-test", VERIFY, &candidate.hash);
        fixture.verification_refused("request-empty-sum-test", VERIFY, test_hash);
        assert_eq!(consumed(fixture, "test"), 0);
        fs::write(&path, &original).unwrap();
    }
    assert_eq!(candidate.test_preflight(), report);
    fixture.approve_verification("test", VERIFY, test_hash);
    for relative in [
        "checks/program",
        "probe/program",
        "planned.json",
        "started.json",
        "built.json",
    ] {
        let path = candidate.dir.join(relative);
        let original = drift(&path);
        fixture.verification_refused("test-empty-sum", VERIFY, test_hash);
        fixture.assert_grant("test", VERIFY, test_hash, ApprovalStatus::Approved);
        assert!(!candidate.dir.join("test").exists());
        fs::write(&path, &original).unwrap();
    }
    // Valid JSON with changed receipt bytes changes the approved test intent.
    let path = candidate.dir.join("built.json");
    let mut bytes = fs::read(&path).unwrap();
    bytes.push(b'\n');
    fs::write(path, bytes).unwrap();
    let changed = candidate.test_preflight();
    assert_ne!(changed["test_intent_sha256"], test_hash);
    fixture.verification_refused("test-empty-sum", VERIFY, test_hash);
    fixture.assert_grant("test", VERIFY, test_hash, ApprovalStatus::Approved);
    assert_eq!(consumed(fixture, "test"), 0);
    assert!(!candidate.dir.join("test").exists());
}

#[test]
fn pending_finalization_marker_blocks_each_test_phase_without_consuming_approval() {
    let candidate = Candidate::new(CORRECT);
    candidate.build();
    let fixture = &candidate.fixture;
    let report = candidate.test_preflight();
    let test_hash = report["test_intent_sha256"].as_str().unwrap();
    let marker = candidate.dir.join("finalization-pending.json");

    fs::write(&marker, br#"{"status":"finalization_pending"}"#).unwrap();
    fixture.verification_refused("preflight-empty-sum-test", VERIFY, &candidate.hash);
    fixture.verification_refused("request-empty-sum-test", VERIFY, test_hash);
    assert_eq!(consumed(fixture, "test"), 0);
    fs::remove_file(&marker).unwrap();

    let pending = success_at(
        "test_request",
        fixture
            .verification_command("request-empty-sum-test", VERIFY, test_hash)
            .output(),
    );
    assert_eq!(pending["status"], "pending");
    fixture.assert_grant("test", VERIFY, test_hash, ApprovalStatus::Pending);

    fs::write(&marker, br#"{"status":"finalization_pending"}"#).unwrap();
    for decision in ["approve-once", "reject"] {
        let history = snapshot(fixture.project.path());
        let workspace = snapshot(fixture.workspace.path());
        let private = snapshot(fixture.private.path());
        let output = fixture
            .verification_command("decide-empty-sum-test", VERIFY, test_hash)
            .arg(decision)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(output.stdout.is_empty());
        assert_eq!(snapshot(fixture.project.path()), history);
        assert_eq!(snapshot(fixture.workspace.path()), workspace);
        assert_eq!(snapshot(fixture.private.path()), private);
    }
    fixture.assert_grant("test", VERIFY, test_hash, ApprovalStatus::Pending);
    assert_eq!(consumed(fixture, "test"), 0);
    fs::remove_file(&marker).unwrap();

    let approved = success_at(
        "test_decide",
        fixture
            .verification_command("decide-empty-sum-test", VERIFY, test_hash)
            .arg("approve-once")
            .output(),
    );
    assert_eq!(approved["status"], "approved");
    fixture.assert_grant("test", VERIFY, test_hash, ApprovalStatus::Approved);

    fs::write(&marker, br#"{"status":"finalization_pending"}"#).unwrap();
    fixture.verification_refused("test-empty-sum", VERIFY, test_hash);
    fixture.assert_grant("test", VERIFY, test_hash, ApprovalStatus::Approved);
    assert_eq!(consumed(fixture, "test"), 0);
    assert!(!candidate.dir.join("test").exists());
    fs::remove_file(&marker).unwrap();
    assert_eq!(candidate.test_preflight(), report);
}
