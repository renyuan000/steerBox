use super::*;

const BEFORE: &str = "sum-before";

fn baseline(fixture: &Fixture, subcommand: &str) -> Command {
    let mut command = fixture.command(subcommand);
    command
        .arg("--baseline")
        .arg(fixture.config.config_path())
        .arg(KEY)
        .arg(fixture.workspace.path())
        .stdin(Stdio::null());
    command
}

fn pair(fixture: &Fixture, before: &str, after: &str, hash: &str) -> Command {
    let mut command = fixture.command("inspect-empty-sum-pair");
    command
        .arg(fixture.config.config_path())
        .arg(KEY)
        .arg(fixture.workspace.path())
        .args([before, after, hash])
        .stdin(Stdio::null());
    command
}

fn read_only(fixture: &Fixture, command: &mut Command) -> Output {
    let roots = [
        fixture.project.path(),
        fixture.workspace.path(),
        fixture.private.path(),
    ];
    let before = roots.map(snapshot);
    let output = command.output().unwrap();
    assert_eq!(roots.map(snapshot), before);
    for bytes in [&output.stdout, &output.stderr] {
        let text = String::from_utf8_lossy(bytes);
        assert!(!text.contains("pub fn sum"));
        assert!(!text.contains("values[0]"));
    }
    output
}

fn refused(fixture: &Fixture, command: &mut Command) {
    let output = read_only(fixture, command);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
}

fn preflight(candidate: &Candidate) -> Value {
    let fixture = &candidate.fixture;
    let mut command = baseline(fixture, "preflight-empty-sum");
    let report = success(read_only(fixture, &mut command));
    assert_eq!(report, success(read_only(fixture, &mut command)));
    assert_eq!(report["status"], "ready_for_approval");
    assert_eq!(report["isolation"], "not_checked");
    for field in [
        "build_authorized",
        "tests_authorized",
        "build_run",
        "tests_run",
    ] {
        assert_eq!(report[field], false, "{field}");
    }
    for field in ["verification_event_id", "verification_sequence"] {
        assert_eq!(report[field], candidate.intent[field], "{field}");
    }
    let mut expected = candidate.intent.clone();
    expected["schema"] = json!("empty-sum-v1:baseline:1");
    expected["published_intent_sha256"] = json!(candidate.hash);
    expected["source_sha256"] = json!(digest(SOURCE));
    assert_eq!(report["build_intent"], expected);
    assert_eq!(report["build_intent"]["after_sha256"], digest(CORRECT));
    let hash = digest(serde_json::to_vec(&expected).unwrap());
    assert_eq!(report["build_intent_sha256"], hash);
    assert_ne!(hash, candidate.hash);
    report
}

#[test]
fn baseline_requires_an_explicit_leading_flag_and_preserves_publication() {
    let candidate = Candidate::published(CORRECT);
    let fixture = &candidate.fixture;
    preflight(&candidate);
    let default = success(fixture.preflight());
    assert_eq!(default["build_intent"], candidate.intent);
    assert_eq!(default["build_intent_sha256"], candidate.hash);
    refused(
        fixture,
        fixture
            .command("--baseline")
            .arg("preflight-empty-sum")
            .arg(fixture.config.config_path())
            .arg(KEY)
            .arg(fixture.workspace.path()),
    );
    refused(
        fixture,
        fixture
            .command("preflight-empty-sum")
            .arg(fixture.config.config_path())
            .arg(KEY)
            .arg(fixture.workspace.path())
            .arg("--baseline"),
    );
    refused(
        fixture,
        baseline(fixture, "preflight-empty-sum").arg("--baseline"),
    );
    assert_eq!(
        fs::read(fixture.workspace.path().join(TARGET)).unwrap(),
        CORRECT.as_bytes()
    );
}

fn baseline_grant(fixture: &Fixture, stage: &str, hash: &str, status: ApprovalStatus) {
    let id = format!("verify-{BEFORE}:{stage}:approval");
    let records = ApprovalStore::inspect(fixture.config.approvals_path()).unwrap();
    let grant = records
        .into_iter()
        .find(|record| record.request.request_id == id)
        .unwrap_or_else(|| {
            let actual: Vec<_> = ApprovalStore::inspect(fixture.config.approvals_path())
                .unwrap()
                .into_iter()
                .map(|record| record.request.request_id)
                .collect();
            panic!("missing {id}; recorded request IDs: {actual:?}");
        });
    assert_eq!(grant.status, status);
    assert_eq!(grant.request.project_id, fixture.config.project_ref);
    assert_eq!(grant.request.session_id, format!("verify-{BEFORE}"));
    assert_eq!(grant.request.task_run_id, format!("verify-{BEFORE}"));
    assert_eq!(grant.request.tool_id, format!("{stage}_empty_sum_v1"));
    assert_eq!(
        grant.request.capability,
        format!("empty-sum-baseline-{stage}-v1:{hash}")
    );
    assert_eq!(
        grant.scope,
        (status != ApprovalStatus::Pending).then_some(ApprovalScope::Once)
    );
}

fn request_baseline(fixture: &Fixture, stage: &str, hash: &str) {
    let pending = success(
        baseline(fixture, &format!("request-empty-sum-{stage}"))
            .args([BEFORE, hash])
            .output()
            .unwrap(),
    );
    assert_eq!(pending["status"], "pending");
    let intent_field = format!("{stage}_intent_sha256");
    assert_eq!(pending[&intent_field], hash);
    baseline_grant(fixture, stage, hash, ApprovalStatus::Pending);
}

fn approve_baseline(fixture: &Fixture, stage: &str, hash: &str) {
    let approved = success(
        baseline(fixture, &format!("decide-empty-sum-{stage}"))
            .args([BEFORE, hash, "approve-once"])
            .output()
            .unwrap(),
    );
    assert_eq!(approved["status"], "approved");
    baseline_grant(fixture, stage, hash, ApprovalStatus::Approved);
}

#[test]
fn baseline_and_candidate_build_approvals_bind_distinct_intents_and_keys() {
    let candidate = Candidate::published(CORRECT);
    let fixture = &candidate.fixture;
    let report = preflight(&candidate);
    let hash = report["build_intent_sha256"].as_str().unwrap();
    let request = "request-empty-sum-build";
    let decide = "decide-empty-sum-build";
    refused(
        fixture,
        baseline(fixture, request).args([BEFORE, candidate.hash.as_str()]),
    );
    fixture.verification_refused(request, VERIFY, hash);
    refused(fixture, baseline(fixture, request).args([KEY, hash]));

    request_baseline(fixture, "build", hash);
    fixture.verification_refused(request, BEFORE, &candidate.hash);
    let pending = success(
        fixture
            .verification_command(request, VERIFY, &candidate.hash)
            .output()
            .unwrap(),
    );
    assert_eq!(pending["status"], "pending");
    fixture.assert_grant("build", VERIFY, &candidate.hash, ApprovalStatus::Pending);
    refused(fixture, baseline(fixture, request).args([VERIFY, hash]));

    // Neither pending approval may be decided through the other source selector.
    refused(
        fixture,
        baseline(fixture, decide).args([VERIFY, candidate.hash.as_str(), "approve-once"]),
    );
    refused(
        fixture,
        fixture
            .verification_command(decide, BEFORE, hash)
            .arg("approve-once"),
    );
    baseline_grant(fixture, "build", hash, ApprovalStatus::Pending);
    approve_baseline(fixture, "build", hash);
    fixture.assert_grant("build", VERIFY, &candidate.hash, ApprovalStatus::Pending);
    assert_eq!(consumed(fixture, "build"), 0);
    assert_eq!(consumed(fixture, "test"), 0);
}

#[test]
fn pair_inspection_refuses_missing_receipts_without_writing() {
    let candidate = Candidate::published(CORRECT);
    let fixture = &candidate.fixture;
    let output = read_only(fixture, &mut pair(fixture, BEFORE, VERIFY, &candidate.hash));
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&output.stderr).lines().next(),
        Some("steerbox: fixed repair pair evidence unavailable")
    );
}

#[test]
#[ignore = "installation calibration: authorizes two isolated builds and test runs"]
fn installed_pair_verifies_original_failure_then_published_repair() {
    let candidate = Candidate::published(CORRECT);
    let fixture = &candidate.fixture;
    assert!(
        fixture.installed.is_some(),
        "set STEERBOX_TEST_INSTALLED_BIN"
    );
    let workspace = snapshot(fixture.workspace.path());
    let report = preflight(&candidate);
    let hash = report["build_intent_sha256"].as_str().unwrap();
    let dir = candidate
        .dir
        .with_file_name(format!("build-{}", hash.strip_prefix("sha256:").unwrap()));

    request_baseline(fixture, "build", hash);
    approve_baseline(fixture, "build", hash);
    let private_before_build = snapshot(fixture.private.path());
    let built = success(
        baseline(fixture, "build-empty-sum")
            .args([BEFORE, hash])
            .output()
            .unwrap(),
    );
    assert_eq!(snapshot(fixture.private.path()), private_before_build);
    assert_eq!(built, read_receipt(&dir, "built.json"));
    assert_eq!(built["build_intent"], report["build_intent"]);
    baseline_grant(fixture, "build", hash, ApprovalStatus::Consumed);
    let test = success(read_only(
        fixture,
        baseline(fixture, "preflight-empty-sum-test").args([BEFORE, hash]),
    ));
    assert_eq!(test["status"], "ready_for_test_approval");
    assert_eq!(test["tests_run"], false);
    assert_eq!(test["test_intent"]["build_intent_sha256"], hash);
    assert_eq!(test["test_intent"]["source_sha256"], digest(SOURCE));
    let test_hash = test["test_intent_sha256"].as_str().unwrap();
    assert_eq!(
        test_hash,
        digest(serde_json::to_vec(&test["test_intent"]).unwrap())
    );
    request_baseline(fixture, "test", test_hash);
    approve_baseline(fixture, "test", test_hash);
    let private_before_test = snapshot(fixture.private.path());
    let output = baseline(fixture, "test-empty-sum")
        .args([BEFORE, test_hash])
        .output()
        .unwrap();
    assert_eq!(snapshot(fixture.private.path()), private_before_test);
    assert_eq!(output.status.code(), Some(1));
    let failed: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(failed, read_receipt(&dir, "test/tested.json"));
    assert_eq!(failed["verdict"], "failed");
    assert_eq!(failed["test_exit"], 101);
    baseline_grant(fixture, "test", test_hash, ApprovalStatus::Consumed);
    let inspection = success(read_only(
        fixture,
        baseline(fixture, "inspect-empty-sum").args([BEFORE, hash]),
    ));
    assert_eq!(inspection["build_intent_sha256"], hash);
    assert_eq!(snapshot(fixture.workspace.path()), workspace);
    assert!(!candidate.dir.exists());
    refused(fixture, &mut pair(fixture, BEFORE, VERIFY, &candidate.hash));

    fixture.approve_verification("build", VERIFY, &candidate.hash);
    let private_before_candidate_build = snapshot(fixture.private.path());
    let built = success(
        fixture
            .verification_command("build-empty-sum", VERIFY, &candidate.hash)
            .output()
            .unwrap(),
    );
    assert_eq!(
        snapshot(fixture.private.path()),
        private_before_candidate_build
    );
    assert_eq!(built, read_receipt(&candidate.dir, "built.json"));
    assert_eq!(built["build_intent"], candidate.intent);
    let test = candidate.test_preflight();
    let after_hash = test["test_intent_sha256"].as_str().unwrap();
    assert_ne!(after_hash, test_hash);
    fixture.verification_refused("request-empty-sum-test", VERIFY, test_hash);
    fixture.approve_verification("test", VERIFY, after_hash);
    let private_before_candidate_test = snapshot(fixture.private.path());
    let passed = success(
        fixture
            .verification_command("test-empty-sum", VERIFY, after_hash)
            .output()
            .unwrap(),
    );
    assert_eq!(
        snapshot(fixture.private.path()),
        private_before_candidate_test
    );
    assert_eq!(passed, read_receipt(&candidate.dir, "test/tested.json"));
    assert_eq!(passed["verdict"], "passed");
    assert_eq!(passed["test_exit"], 0);
    assert_eq!(consumed(fixture, "build"), 2);
    assert_eq!(consumed(fixture, "test"), 2);
    assert_eq!(snapshot(fixture.workspace.path()), workspace);

    for (before, after, digest) in [
        (VERIFY, BEFORE, candidate.hash.as_str()),
        (VERIFY, VERIFY, candidate.hash.as_str()),
        (BEFORE, VERIFY, hash),
    ] {
        refused(fixture, &mut pair(fixture, before, after, digest));
    }
    let result = success(read_only(
        fixture,
        &mut pair(fixture, BEFORE, VERIFY, &candidate.hash),
    ));
    assert_eq!(result["status"], "repair_verified");
    assert_eq!(
        result["publication_task_run_id"],
        candidate.intent["task_run_id"]
    );
    for (side, root, intent, exit) in [
        ("before", &dir, hash, 101),
        ("after", &candidate.dir, candidate.hash.as_str(), 0),
    ] {
        assert_eq!(result[side]["test_exit"], exit);
        assert_eq!(result[side]["build_intent_sha256"], intent);
        for (field, path) in [
            ("build_receipt_sha256", "built.json"),
            ("test_receipt_sha256", "test/tested.json"),
        ] {
            assert_eq!(
                result[side][field],
                digest(fs::read(root.join(path)).unwrap())
            );
        }
    }
}
