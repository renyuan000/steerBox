use super::*;

const CORRECT: &str = "pub fn sum(values: &[i32]) -> i64 {\n    values.iter().fold(0_i64, |total, &value| total + i64::from(value))\n}\n";
const WRONG: &str = "pub fn sum(values: &[i32]) -> i64 {\n    let (first, rest) = values.split_first().unwrap();\n    rest.iter().fold(i64::from(*first), |total, &value| total + i64::from(value))\n}\n";
const SYNTAX_ERROR: &str = "pub fn sum(values: &[i32]) -> i64 {\n    let total = ;\n    total\n}\n";
const OTHER: &str = "candidate-other";

fn success(output: Output) -> Value {
    assert!(
        output.status.success(),
        "exit={:?}, stderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
            .lines()
            .next()
            .unwrap_or("")
    );
    serde_json::from_slice(&output.stdout).unwrap()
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
        fixture.verification_refused("build-empty-sum", VERIFY, &hash);
        fixture.approve_verification("build", VERIFY, &hash);
        fixture.approve_verification("build", OTHER, &hash);
        assert!(!dir.exists());
        assert_eq!(consumed(&fixture, "build"), 0);
        Self {
            fixture,
            hash,
            dir,
            intent,
        }
    }

    fn build(&self) -> Value {
        let built = success(
            self.fixture
                .verification_command("build-empty-sum", VERIFY, &self.hash)
                .output()
                .unwrap(),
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

    fn test_preflight(&self) -> Value {
        let before = snapshot(self.fixture.project.path());
        let metadata = artifact_metadata(&self.dir);
        let report = success(
            self.fixture
                .verification_command("preflight-empty-sum-test", VERIFY, &self.hash)
                .output()
                .unwrap(),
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
    let report = candidate.test_preflight();
    let test_hash = report["test_intent_sha256"].as_str().unwrap();
    let metadata = artifact_metadata(&candidate.dir);
    fixture.verification_refused("test-empty-sum", VERIFY, test_hash);
    fixture.approve_verification("test", VERIFY, test_hash);
    assert_eq!(artifact_metadata(&candidate.dir), metadata);
    assert!(!candidate.dir.join("test").exists());
    assert_eq!(consumed(fixture, "test"), 0);
    let output = fixture
        .verification_command("test-empty-sum", VERIFY, test_hash)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(exit), "{output:?}");
    let tested: Value = serde_json::from_slice(&output.stdout).unwrap();
    let test_dir = candidate.dir.join("test");
    assert_eq!(tested, read_receipt(&test_dir, "tested.json"));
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
    let output = fixture
        .verification_command("test-empty-sum", VERIFY, hash)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(!String::from_utf8_lossy(&output.stderr).contains("PRIVATE_PROBE"));
    let dir = candidate.dir.join("test");
    let receipt = read_receipt(&dir, "uncertain.json");
    assert_eq!(receipt["status"], "uncertain");
    assert_eq!(receipt["delivery_status"], "incomplete");
    assert_eq!(receipt["incomplete_reason"], "test_execution_uncertain");
    assert_eq!(receipt["failure"]["stage"], "probe");
    assert_eq!(receipt["failure"]["category"], "stderr_present");
    assert!(!receipt.to_string().contains("PRIVATE_PROBE"));
    assert!(receipt.get("verdict").is_none());
    assert!(!dir.join("tested.json").exists());
    fixture.assert_grant("test", VERIFY, hash, ApprovalStatus::Consumed);
    fixture.verification_refused("test-empty-sum", VERIFY, hash);
    assert_eq!(consumed(fixture, "test"), 1);
}

fn assert_compile_failure(candidate: &Candidate, stage: &str, output: Output) -> Value {
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr.lines().next(),
        Some("steerbox: fixed build unavailable; inspect approval and build records before retry")
    );
    for marker in ["pub fn sum", "let total = ;", "error[E", "/src-check/"] {
        assert!(!stderr.contains(marker));
    }
    let mut expected = read_receipt(&candidate.dir, "started.json");
    expected["status"] = json!("uncertain");
    expected["delivery_status"] = json!("incomplete");
    expected["incomplete_reason"] = json!("compile_stage_failed");
    expected["failure"] = json!({"stage":stage, "category":"nonzero_exit", "exit_code":1});
    let receipt = read_receipt(&candidate.dir, "uncertain.json");
    assert_eq!(receipt["delivery_status"], "incomplete");
    assert_eq!(receipt, expected);
    receipt
}

#[test]
fn syntax_error_consumes_build_once_without_probe_artifact_or_test_approval() {
    let candidate = Candidate::new(SYNTAX_ERROR);
    let fixture = &candidate.fixture;
    let output = fixture
        .verification_command("build-empty-sum", VERIFY, &candidate.hash)
        .output()
        .unwrap();
    let uncertain = assert_compile_failure(&candidate, "checks", output);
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
    let uncertain = assert_compile_failure(&candidate, "probe", output);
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

    let pending = success(
        fixture
            .verification_command("request-empty-sum-test", VERIFY, test_hash)
            .output()
            .unwrap(),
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

    let approved = success(
        fixture
            .verification_command("decide-empty-sum-test", VERIFY, test_hash)
            .arg("approve-once")
            .output()
            .unwrap(),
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
