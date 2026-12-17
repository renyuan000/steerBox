//! Read-only reconciliation against the same publication and approval snapshot as execution.
use super::*;

struct Inspection {
    receipt_sha256: String,
    reason: Option<&'static str>,
}

/// Recheck the current fixed recipe. No test execution, approval or retry is implied.
pub fn inspect(
    config: &Path,
    publication_key: &str,
    workspace: &Path,
    key: &str,
    expected: &str,
) -> Option<Value> {
    if publication_key == key || !super::super::valid_key(key) {
        return None;
    }
    with_intent(config, publication_key, workspace, |build, ledger, _| {
        if build.sha256 != expected {
            return None;
        }
        let dir = build_directory(&build, &ledger)?;
        let root = private_dir(&dir)?;
        let result = if absent(&dir.join("uncertain.json")).is_some() {
            let verified = verified_build(&build, &ledger, key, dir.clone())?;
            test_result(&build, &ledger, key, &verified)?
        } else {
            build_failure(&build, &ledger, key, &dir)?
        };
        finalization_complete(&dir)?;
        same_directory(&dir, &root)?;
        same_directory(dir.parent()?, &ledger.parent.directory_metadata().ok()?)?;
        Some(json!({
            "schema":"empty-sum-v1:inspection:1",
            "build_intent_sha256":build.sha256,
            "publication_task_run_id":build.metadata["task_run_id"],
            "proposal_task_run_id":build.metadata["proposal_source"]["task_run_id"],
            "receipt_sha256":result.receipt_sha256,
            "status":if result.reason.is_some() {"incomplete"} else {"functional_tests_passed"},
            "incomplete_reason":result.reason,
        }))
    })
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
    let request = test_request(&build.project_id, key, &verified.sha256)?;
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
        if !valid_failure(failure) {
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
        (!passed).then_some("functional_test_failed")
    };
    if let Some(reason) = reason {
        expected["delivery_status"] = json!("incomplete");
        expected["incomplete_reason"] = json!(reason);
    }
    same_directory(&dir, &root)?;
    same_directory(&verified.dir, &verified.root)?;
    (receipt == expected).then_some(Inspection {
        receipt_sha256,
        reason,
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
