//! Read-only reconciliation against the same publication and approval snapshot as execution.
use super::super::repair_pair::{product_pair, ProductRun, TestVerdict};
use super::*;

mod parent;
pub use parent::{
    begin_reproduction, build_recheck, close_repair_verification, disclosure_approval,
    inspect_recheck, inspect_repair_proposal, plan_repair, preflight_recheck,
    preflight_recheck_test, preflight_repair, publication_approval, publish_repair,
    recheck_build_approval, recheck_test_approval, record_failure, request_repair_proposal,
    reserve_repair, start_repair_dispatch, test_recheck, RepairFeeOnce, RepairProposalRequest,
    RepairReview,
};

struct Inspection {
    receipt_sha256: String,
    reason: Option<&'static str>,
    test_exit: Option<i32>,
    test_diagnostic: Option<Value>,
    completed_at: Option<DateTime<Utc>>,
    failed_parent: Option<Value>,
    tested: Option<ProductRun>,
}

/// Recheck the current fixed recipe. No test execution, approval or retry is implied.
pub fn inspect(
    config: &Path,
    publication_key: &str,
    workspace: &Path,
    key: &str,
    expected: &str,
) -> Option<Value> {
    inspect_for(
        config,
        publication_key,
        workspace,
        key,
        expected,
        Mode::Published,
    )
}

pub fn baseline_inspect(
    config: &Path,
    publication_key: &str,
    workspace: &Path,
    key: &str,
    expected: &str,
) -> Option<Value> {
    inspect_for(
        config,
        publication_key,
        workspace,
        key,
        expected,
        Mode::Baseline,
    )
}

pub fn reproduce_inspect(
    config: &Path,
    task: &str,
    workspace: &Path,
    key: &str,
    expected: &str,
) -> Option<Value> {
    inspect_for(config, task, workspace, key, expected, Mode::Reproduce)
}

fn inspect_for(
    config: &Path,
    publication_key: &str,
    workspace: &Path,
    key: &str,
    expected: &str,
    mode: Mode,
) -> Option<Value> {
    if publication_key == key || !super::super::valid_key(key) {
        return None;
    }
    with_mode_intent(
        config,
        publication_key,
        workspace,
        mode,
        None,
        |build, ledger, sources| {
            if build.sha256 != expected {
                return None;
            }
            let result = inspect_run(&build, &ledger, key, sources.get(super::super::TARGET)?)?;
            if mode == Mode::Reproduce {
                let reproduced = result.test_exit == Some(101)
                    && result.reason == Some("functional_test_failed");
                let mut report = json!({
                    "schema":"empty-sum-v1:reproduction-inspection:1",
                    "reproduction_key":build.metadata["reproduction_key"],
                    "build_intent_sha256":build.sha256,
                    "receipt_sha256":result.receipt_sha256,
                    "status":"incomplete", "incomplete_reason":result.reason,
                    "defect_reproduced":reproduced,
                    "test_exit":result.test_exit,
                });
                if let Some(parent) = result.failed_parent {
                    report["failed_parent"] = parent;
                } else if let Some(hold) = result.test_diagnostic.as_ref().and_then(|diagnostic| {
                    parent::inspect_reservation(
                        &build,
                        ledger.events,
                        key,
                        diagnostic,
                        parent::first_request(&build, ledger.records.values().map(|r| &r.request))?,
                        result.completed_at?,
                    )
                }) {
                    report["repair_reservation"] = hold;
                }
                if let Some(diagnostic) = result.test_diagnostic {
                    report["test_diagnostic"] = diagnostic;
                }
                return Some(report);
            }
            Some(json!({
                "schema":"empty-sum-v1:inspection:1",
                "build_intent_sha256":build.sha256,
                "publication_task_run_id":build.metadata["task_run_id"],
                "proposal_task_run_id":build.metadata["proposal_source"]["task_run_id"],
                "receipt_sha256":result.receipt_sha256,
                "status":if result.reason.is_some() {"incomplete"} else {"functional_tests_passed"},
                "incomplete_reason":result.reason,
            }))
        },
    )
}

/// Compare a post-publication counterfactual with the published candidate
/// under one locked snapshot. Neither inspection starts or resumes execution.
pub fn inspect_pair(
    config: &Path,
    publication_key: &str,
    workspace: &Path,
    baseline_key: &str,
    candidate_key: &str,
    candidate_digest: &str,
) -> Option<Value> {
    if baseline_key == candidate_key
        || [baseline_key, candidate_key]
            .iter()
            .any(|&key| key == publication_key || !super::super::valid_key(key))
    {
        return None;
    }
    with_intent(
        config,
        publication_key,
        workspace,
        |candidate, ledger, sources| {
            if candidate.sha256 != candidate_digest {
                return None;
            }
            let baseline = candidate.clone().for_mode(Mode::Baseline)?;
            let published = sources.get(super::super::TARGET)?;
            let before = inspect_run(&baseline, &ledger, baseline_key, published)?.tested?;
            let after = inspect_run(&candidate, &ledger, candidate_key, published)?.tested?;
            product_pair(before, after)
        },
    )
}

fn inspect_run(
    build: &BuildIntent,
    ledger: &PinnedApprovalLedger<'_>,
    key: &str,
    published: &str,
) -> Option<Inspection> {
    let dir = build_directory(build, ledger)?;
    let root = private_dir(&dir)?;
    let result = if absent(&dir.join("uncertain.json")).is_some() {
        let verified = verified_build(build, ledger, key, dir.clone())?;
        test_result(build, ledger, key, &verified)?
    } else {
        build_failure(build, ledger, key, &dir, published)?
    };
    finalization_complete(&dir)?;
    same_directory(&dir, &root)?;
    same_directory(dir.parent()?, &ledger.parent.directory_metadata().ok()?)?;
    Some(result)
}

fn read(dir: &Path, file: &str) -> Option<(Value, String)> {
    let bytes = read_build_file(&dir.join(file)).ok()?;
    Some((decode_strict(&bytes).ok()?, digest(&bytes)))
}

fn timestamp(record: &Value, field: &str) -> Option<DateTime<Utc>> {
    record[field].as_str()?.parse().ok()
}

// Reconstruct each stage instead of trusting fields copied from the terminal receipt.
fn started_record(
    dir: &Path,
    ledger: &PinnedApprovalLedger<'_>,
    request: &ApprovalRequest,
    mut expected: Value,
) -> Option<Value> {
    let resolved = consumed_approval_resolved_at(ledger, request)?;
    let expires = ledger.records.get(&request.request_id)?.request.expires_at;
    let (plan, _) = read(dir, "planned.json")?;
    let (start, _) = read(dir, "started.json")?;
    let planned = timestamp(&plan, "planned_at")?;
    let started = timestamp(&start, "started_at")?;
    if planned < resolved || planned >= expires || started < planned || started > Utc::now() {
        return None;
    }
    expected["approval_request_id"] = json!(request.request_id);
    expected["status"] = json!("planned");
    expected["planned_at"] = json!(planned);
    if plan != expected {
        return None;
    }
    expected["status"] = json!("started");
    expected["started_at"] = json!(started);
    (start == expected).then_some(expected)
}

fn build_failure(
    build: &BuildIntent,
    ledger: &PinnedApprovalLedger<'_>,
    key: &str,
    dir: &Path,
    published: &str,
) -> Option<Inspection> {
    absent(&dir.join("built.json"))?;
    absent(&dir.join("test"))?;
    if ledger
        .records
        .get(&format!("verify-{key}:test:approval"))
        .is_some_and(|record| record.status == ApprovalStatus::Consumed)
    {
        return None;
    }
    let request = build_request(build, key, &build.sha256)?;
    let mut expected = started_record(
        dir,
        ledger,
        &request,
        json!({
            "schema":"empty-sum-v1:build-run:1", "verification_key":key,
            "build_intent_sha256":build.sha256, "build_intent":build.metadata,
            "tests_authorized":false, "tests_run":false,
        }),
    )?;
    let (receipt, receipt_sha256) = read(dir, "uncertain.json")?;
    let reason = match receipt["incomplete_reason"].as_str()? {
        "compile_stage_failed" => {
            let stage = receipt["failure"]["stage"].as_str()?;
            let code = receipt["failure"]["exit_code"].as_i64()?;
            if !matches!(stage, "checks" | "probe") || !(1..=255).contains(&code) {
                return None;
            }
            expected["failure"] = json!({"stage":stage,"category":"nonzero_exit","exit_code":code});
            if let Some(projected) = receipt["failure"].get("candidate_diagnostics") {
                if code != 1
                    || build.artifact_policy != ArtifactPolicy::LocalBuildReceipt
                    || build.mode != Mode::Published
                    || digest(published.as_bytes()) != build.source_sha256()?
                {
                    return None;
                }
                expected["failure"]["candidate_diagnostics"] = compiler::projection(
                    stage,
                    published,
                    projected.get("diagnostics")?.as_array()?,
                )?;
            }
            "compile_stage_failed"
        }
        "build_uncertain" => "build_uncertain",
        _ => return None,
    };
    expected["status"] = json!("uncertain");
    expected["delivery_status"] = json!("incomplete");
    expected["incomplete_reason"] = json!(reason);
    (receipt == expected).then_some(Inspection {
        receipt_sha256,
        reason: Some(reason),
        test_exit: None,
        test_diagnostic: None,
        completed_at: None,
        failed_parent: None,
        tested: None,
    })
}

fn test_result(
    build: &BuildIntent,
    ledger: &PinnedApprovalLedger<'_>,
    key: &str,
    verified: &VerifiedBuild,
) -> Option<Inspection> {
    let dir = verified.dir.join("test");
    let root = private_dir(&dir)?;
    finalization_complete(&dir)?;
    let request = test_request(build, key, &verified.sha256)?;
    if ledger.records.get(&request.request_id)?.request.created_at < verified.completed_at {
        return None;
    }
    let mut expected = started_record(
        &dir,
        ledger,
        &request,
        json!({
            "schema":"empty-sum-v1:test-run:1", "test_intent_sha256":verified.sha256,
            "test_intent":verified.intent,
        }),
    )?;
    let uncertain = absent(&dir.join("uncertain.json")).is_none();
    let (receipt, receipt_sha256) = if uncertain {
        absent(&dir.join("tested.json"))?;
        read(&dir, "uncertain.json")?
    } else {
        read(&dir, "tested.json")?
    };
    let reason = if uncertain {
        let failure = receipt["failure"].as_object()?;
        if !valid_failure(failure)
            || (receipt["failure"]["category"] == "authorization_unconfirmed"
                && verified.intent["schema"] != "empty-sum-v1:repair-test:1")
        {
            return None;
        }
        expected["failure"] = json!(failure);
        expected["status"] = json!("uncertain");
        Some("test_execution_uncertain")
    } else {
        let completed = timestamp(&receipt, "completed_at")?;
        if completed < timestamp(&expected, "started_at")? || completed > Utc::now() {
            return None;
        }
        for role in ["checks", "probe"] {
            program(
                &dir,
                role,
                verified.intent["artifacts"][role]["sha256"].as_str()?,
            )?;
        }
        expected["status"] = json!("tested");
        expected["tests_run"] = json!(true);
        expected["completed_at"] = json!(completed);
        let passed = check_results(&receipt["result"])?;
        if build.artifact_policy == ArtifactPolicy::Calibrated {
            match (build.metadata["after_sha256"].as_str()?, passed) {
                (FIXED, true) | (COMMENT, false) => {}
                _ => return None,
            }
        }
        expected["result"] = receipt["result"].clone();
        expected["verdict"] = receipt["result"]["verdict"].clone();
        expected["test_exit"] = receipt["result"]["test_exit"].clone();
        incomplete_reason(verified.mode, passed)
    };
    if let Some(reason) = reason {
        expected["delivery_status"] = json!("incomplete");
        expected["incomplete_reason"] = json!(reason);
    }
    finalization_complete(&dir)?;
    same_directory(&dir, &root)?;
    same_directory(&verified.dir, &verified.root)?;
    if receipt != expected {
        return None;
    }
    let tested = if uncertain {
        None
    } else {
        Some(product_run(build, verified, &receipt, &receipt_sha256)?)
    };
    let test_exit = if uncertain {
        None
    } else {
        Some(receipt["test_exit"].as_i64()?.try_into().ok()?)
    };
    let test_diagnostic =
        reproduction_diagnostic(build, &verified.sha256, &receipt_sha256, reason, test_exit);
    let completed_at = timestamp(&receipt, "completed_at");
    let failed_parent = test_diagnostic.as_ref().and_then(|diagnostic| {
        parent::inspect(
            build,
            ledger.events,
            diagnostic,
            parent::first_request(build, ledger.records.values().map(|r| &r.request))?,
            completed_at?,
        )
    });
    Some(Inspection {
        receipt_sha256,
        reason,
        test_exit,
        test_diagnostic,
        completed_at,
        failed_parent,
        tested,
    })
}

// Called only after check_results and exact receipt reconciliation. The fixed
// failing suite has one empty-input panic; never copy messages from the receipt.
fn reproduction_diagnostic(
    build: &BuildIntent,
    test_intent: &str,
    receipt: &str,
    reason: Option<&str>,
    exit: Option<i32>,
) -> Option<Value> {
    if build.mode != Mode::Reproduce
        || reason != Some("functional_test_failed")
        || exit != Some(101)
    {
        return None;
    }
    let projection = json!({
        "schema":"empty-sum-v1:test-diagnostic:1", "policy_version":1,
        "source_kind":"test", "source_sha256":build.source_sha256()?,
        "build_intent_sha256":build.sha256, "test_intent_sha256":test_intent,
        "receipt_sha256":receipt, "category":"functional_test_failed",
        "test_exit":101, "failed_case":"empty", "probe_exit":42, "complete":true,
    });
    let hash = digest(&serde_json::to_vec(&projection).ok()?);
    Some(json!({"projection":projection, "projection_sha256":hash}))
}

fn product_root(build: &BuildIntent) -> Option<String> {
    match build.mode {
        Mode::Reproduce => parent::root_id(build),
        Mode::Baseline | Mode::Published => {
            build.metadata["task_run_id"].as_str().map(str::to_owned)
        }
    }
}

fn product_run(
    build: &BuildIntent,
    verified: &VerifiedBuild,
    receipt: &Value,
    receipt_sha256: &str,
) -> Option<ProductRun> {
    let intent = &verified.intent;
    let definition = json!({
        "schema": "empty-sum-v1:definition:1",
        "fixed_inputs": build.metadata["fixed_inputs"],
        "probe": build.metadata["recipe"]["probe"],
        "results": intent["results_sha256"],
        "executor": intent["executor_sha256"],
    });
    // check_results already matched every ordered probe. The suite digest
    // also contains outcomes, so it cannot identify the shared inputs.
    let cases: Vec<_> = receipt["result"]["probes"]
        .as_array()?
        .iter()
        .map(|row| json!({"case":row["case"], "argv":row["argv"]}))
        .collect();
    let inputs = json!({
        "schema": "empty-sum-v1:inputs:1",
        "checks_argv": ["--test-threads=1"],
        "probes": cases,
    });
    Some(ProductRun {
        project_id: build.project_id.clone(),
        publication_task_run_id: product_root(build)?,
        workspace_root_hash: build.metadata["workspace_root_hash"].as_str()?.to_owned(),
        source_sha256: build.source_sha256()?.to_owned(),
        test_definition_sha256: digest(&serde_json::to_vec(&definition).ok()?),
        test_input_sha256: digest(&serde_json::to_vec(&inputs).ok()?),
        oracle_sha256: intent["oracle_sha256"].as_str()?.to_owned(),
        build_intent_sha256: build.sha256.clone(),
        build_receipt_sha256: intent["built_sha256"].as_str()?.to_owned(),
        artifact_sha256: digest(&serde_json::to_vec(&intent["artifacts"]).ok()?),
        test_intent_sha256: verified.sha256.clone(),
        test_receipt_sha256: receipt_sha256.to_owned(),
        started_at: timestamp(receipt, "started_at")?,
        completed_at: timestamp(receipt, "completed_at")?,
        verdict: match receipt["verdict"].as_str()? {
            "failed" => TestVerdict::Failed,
            "passed" => TestVerdict::Passed,
            _ => return None,
        },
        test_exit: receipt["test_exit"].as_i64()?.try_into().ok()?,
    })
}

// Mirror the executor's failure precedence. A signal precedes output checks,
// and a metadata read error can leave either byte count unavailable.
fn valid_failure(f: &serde_json::Map<String, Value>) -> bool {
    let fields = [
        "stage",
        "category",
        "case",
        "exit_code",
        "signal",
        "errno",
        "stdout_bytes",
        "stderr_bytes",
    ];
    if f.len() != fields.len() || fields.iter().any(|key| !f.contains_key(*key)) {
        return false;
    }
    let (Some(stage), Some(category)) = (f["stage"].as_str(), f["category"].as_str()) else {
        return false;
    };
    let case = !f["case"].is_null();
    if case
        && !matches!(
            f["case"].as_str(),
            Some("empty" | "singleton" | "mixed_signs" | "negatives" | "nonempty_zero")
        )
    {
        return false;
    }
    // The probe artifact is checked before the suite and again for each case.
    if stage != "probe_artifact" && case != matches!(stage, "probe" | "oracle") {
        return false;
    }
    let valid = |key: &str, range: std::ops::RangeInclusive<u64>| {
        f[key].is_null() || f[key].as_u64().is_some_and(|n| range.contains(&n))
    };
    const LIMIT: u64 = 65_536;
    if !valid("exit_code", 0..=255)
        || !valid("signal", 1..=64)
        || !valid("errno", 1..=i32::MAX as u64)
        || !valid("stdout_bytes", 0..=LIMIT)
        || !valid("stderr_bytes", 0..=LIMIT)
        || (category != "io" && !f["errno"].is_null())
        || (category == "signal") == f["signal"].is_null()
    {
        return false;
    }
    let code = f["exit_code"].as_u64();
    let out = f["stdout_bytes"].as_u64();
    let err = f["stderr_bytes"].as_u64();
    let unobserved = code.is_none() && out.is_none() && err.is_none();
    let capture = match stage {
        "tools" => return unobserved && category == "tool_unverified",
        "root" => return unobserved && matches!(category, "io" | "invalid_metadata"),
        "final_root" => return unobserved && matches!(category, "io" | "metadata_changed"),
        "checks_artifact" | "probe_artifact" | "final_checks_artifact" | "final_probe_artifact" => {
            return unobserved
                && matches!(
                    category,
                    "io" | "missing" | "metadata_changed" | "invalid_metadata"
                );
        }
        "checks" | "probe" | "results" | "oracle" | "suite" => (code, out, err),
        _ => return false,
    };
    match (category, capture) {
        ("authorization_unconfirmed", (None, None, None)) => matches!(stage, "checks" | "probe"),
        ("signal", (None, _, _)) => true,
        ("io", _) => unobserved || (code.is_some() && out != Some(LIMIT)),
        ("stdout_limit", (Some(_), Some(LIMIT), _)) => true,
        ("stderr_present", (Some(_), Some(n), Some(bytes))) => n < LIMIT && bytes > 0,
        (
            "output_changed" | "unexpected_exit" | "invalid_label",
            (Some(exit), Some(n), Some(0)),
        ) if n < LIMIT => match category {
            "output_changed" => true,
            "invalid_label" => stage == "oracle" && exit == 0,
            _ if stage == "checks" => !matches!(exit, 0 | 101),
            _ if stage == "probe" && f["case"] == "empty" => true,
            _ => exit != 0,
        },
        _ => false,
    }
}

// Independent byte expectations from scripts/check_empty_sum_oracle.sh.
// The raw test transcript is not retained, so only its digest format can be checked.
fn check_results(result: &Value) -> Option<bool> {
    let (passed, exit, verdict) = match result["verdict"].as_str()? {
        "passed" => (true, 0, "passed"),
        "failed" => (false, 101, "failed"),
        _ => return None,
    };
    let transcript = result["transcript_sha256"]
        .as_str()?
        .strip_prefix("sha256:")?;
    if transcript.len() != 64
        || !transcript
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    let cases: [(&str, &[&str], &str); 5] = [
        ("empty", &[], if passed { "0\n" } else { "" }),
        ("singleton", &["7"], "7\n"),
        ("mixed_signs", &["2147483647", "5", "-2"], "2147483650\n"),
        ("negatives", &["-7", "-2"], "-9\n"),
        ("nonempty_zero", &["-9", "9"], "0\n"),
    ];
    let mut rows = String::new();
    let mut probes = Vec::new();
    for (name, args, output) in cases {
        let (code, label) = if output.is_empty() {
            (42, "panic")
        } else {
            (0, "passed")
        };
        rows.push_str(&format!(
            "{name} exit={code} verdict={label} argv={}\n",
            args.join(" ")
        ));
        probes.push(json!({"case":name, "exit":code, "argv":args, "stdout_sha256":digest(output.as_bytes())}));
    }
    let expected = json!({
        "verdict":verdict, "test_exit":exit, "transcript_sha256":result["transcript_sha256"],
        "probes":probes, "suite_sha256":digest(rows.as_bytes()),
    });
    (result == &expected).then_some(passed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_reproduction_derives_the_product_root_from_the_original_build() {
        let mut build = BuildIntent {
            metadata: json!({"reproduction_key":"original"}),
            sha256: format!("sha256:{}", "a".repeat(64)),
            project_id: "project".into(),
            artifact_policy: ArtifactPolicy::LocalBuildReceipt,
            mode: Mode::Reproduce,
        };
        let root = format!("p13-{}", "a".repeat(64));
        assert_eq!(product_root(&build).unwrap(), root);
        build.metadata["task_run_id"] = json!("publication");
        assert_eq!(product_root(&build).unwrap(), root);
        for mode in [Mode::Baseline, Mode::Published] {
            build.mode = mode;
            assert_eq!(product_root(&build).unwrap(), "publication");
            let missing = BuildIntent {
                metadata: json!({}),
                ..build.clone()
            };
            assert!(product_root(&missing).is_none());
        }
    }

    #[test]
    fn only_a_reproduced_original_failure_has_a_test_diagnostic() {
        let build = BuildIntent {
            metadata: json!({"message":"private-marker"}),
            sha256: digest(b"build"),
            project_id: "private-project".into(),
            artifact_policy: ArtifactPolicy::LocalBuildReceipt,
            mode: Mode::Reproduce,
        };
        let test = digest(b"test");
        let receipt = digest(b"receipt bytes");
        let failed = Some("functional_test_failed");
        let diagnostic =
            reproduction_diagnostic(&build, &test, &receipt, failed, Some(101)).unwrap();
        let projection = &diagnostic["projection"];
        assert_eq!(projection["source_sha256"], super::super::super::ORIGINAL);
        assert_eq!(projection["build_intent_sha256"], build.sha256);
        assert_eq!(projection["test_intent_sha256"], test);
        assert_eq!(projection["receipt_sha256"], receipt);
        assert_eq!(projection["failed_case"], "empty");
        assert_eq!(projection["probe_exit"], 42);
        assert_eq!(
            diagnostic["projection_sha256"],
            digest(&serde_json::to_vec(projection).unwrap())
        );
        assert!(!diagnostic.to_string().contains("private-"));
        for (mode, reason, exit) in [
            (Mode::Baseline, failed, Some(101)),
            (Mode::Published, failed, Some(101)),
            (Mode::Reproduce, Some("test_execution_uncertain"), None),
            (Mode::Reproduce, None, Some(101)),
            (Mode::Reproduce, failed, Some(0)),
        ] {
            let other = BuildIntent {
                mode,
                ..build.clone()
            };
            assert!(reproduction_diagnostic(&other, &test, &receipt, reason, exit).is_none());
        }
    }

    #[test]
    fn veto_before_launch_has_no_process_observations() {
        let mut f = json!({
            "stage":"checks", "category":"authorization_unconfirmed", "case":null,
            "exit_code":null, "signal":null, "errno":null, "stdout_bytes":null,
            "stderr_bytes":null,
        });
        let valid = |value: &Value| valid_failure(value.as_object().unwrap());
        assert!(valid(&f));
        f["stage"] = json!("probe");
        assert!(!valid(&f));
        f["case"] = json!("empty");
        assert!(valid(&f));
        f["stdout_bytes"] = json!(0);
        assert!(!valid(&f));
        f["stdout_bytes"] = Value::Null;
        f["stage"] = json!("oracle");
        assert!(!valid(&f));
    }

    #[test]
    fn diagnostic_fields_must_match_the_observed_failure() {
        let mut f = json!({
            "stage":"checks", "category":"signal", "case":null, "exit_code":null,
            "signal":9, "errno":null, "stdout_bytes":65536, "stderr_bytes":0,
        });
        let valid = |value: &Value| valid_failure(value.as_object().unwrap());
        assert!(valid(&f));
        f["exit_code"] = json!(7);
        assert!(!valid(&f));
        f["signal"] = Value::Null;
        assert!(!valid(&f));
        f["category"] = json!("stdout_limit");
        assert!(valid(&f));
        f["category"] = json!("unexpected_exit");
        assert!(!valid(&f));
        f["stdout_bytes"] = json!(0);
        assert!(valid(&f));
        f["exit_code"] = json!(0);
        assert!(!valid(&f));
        f["exit_code"] = json!(7);
        f["errno"] = json!(5);
        assert!(!valid(&f));
        f["category"] = json!("io");
        assert!(valid(&f));
    }
}
