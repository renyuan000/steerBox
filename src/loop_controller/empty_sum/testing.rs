//! Verify the completed build and authorize exactly one isolated test suite.
use super::runner::{create_private, finalization_complete, same_directory, save};
use super::{
    build_request, compiler, digest, test_executor, with_intent, with_mode_intent, ArtifactPolicy,
    BuildIntent, Mode, PinnedApprovalLedger, COMMENT, FIXED,
};
use crate::approval_contract::{
    consume_fixed_test, live_fixed_test, record_fixed_test, ApprovalDecision, ApprovalRequest,
    ApprovalScope, ApprovalStatus, FIXED_BUILD_TTL, FIXED_TEST_TOOL,
};
use crate::recovery_input::{decode_strict, persist_build_file, read_build_file};
use crate::workspace_read::read_single_link_regular_bounded;
use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use std::fs::{self, Metadata, Permissions};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

mod inspection;
mod lineage;
pub use inspection::{
    baseline_inspect, begin_reproduction, build_recheck, close_repair_verification,
    disclosure_approval, inspect, inspect_pair, inspect_recheck, inspect_repair_proposal,
    plan_repair, preflight_recheck, preflight_recheck_test, preflight_repair, publication_approval,
    publish_repair, recheck_build_approval, recheck_test_approval, record_failure,
    reproduce_inspect, request_repair_proposal, reserve_repair, start_repair_dispatch,
    test_recheck, RepairFeeOnce, RepairProposalRequest, RepairReview,
};

pub enum TestAction {
    Preflight,
    Request,
    Decide(ApprovalDecision),
    Run,
}

// Known candidates retain their calibrated binaries regardless of the receipt.
fn calibrated(version: &str) -> Option<[&'static str; 2]> {
    match version {
        COMMENT => Some([
            "sha256:98b3e9db34fd3d6d9cc7475f5d77cccfcae44c87308211ac2d2b4870b162014e",
            "sha256:d599ea08c653108bfb1f54b5d68ce22729390d3563b990412ccf970bbd9091c5",
        ]),
        FIXED => Some([
            "sha256:d68d1766fdaad65e66686af01ab07e0552062268b56c96999fd8ed8b13c30697",
            "sha256:b8b6cac8b5f3037e90785e690ffa5724454e0aed7b363a7ee07ea64621f0a451",
        ]),
        _ => None,
    }
}

struct VerifiedBuild {
    mode: Mode,
    dir: PathBuf,
    completed_at: DateTime<Utc>,
    root: Metadata,
    store: Metadata,
    intent: Value,
    sha256: String,
    programs: [Vec<u8>; 2],
}

fn private_dir(path: &Path) -> Option<Metadata> {
    let meta = fs::symlink_metadata(path).ok()?;
    // SAFETY: geteuid has no arguments and cannot fail.
    if meta.mode() & 0o7777 != 0o700 || meta.uid() != unsafe { libc::geteuid() } {
        return None;
    }
    same_directory(path, &meta)?;
    Some(meta)
}

fn program(dir: &Path, role: &str, expected: &str) -> Option<Vec<u8>> {
    let folder = dir.join(role);
    let root = private_dir(&folder)?;
    let path = folder.join("program");
    let meta = fs::symlink_metadata(&path).ok()?;
    if meta.mode() & 0o7777 != 0o700 {
        return None;
    }
    let bytes = read_single_link_regular_bounded(&path, 32 * 1024 * 1024).ok()?;
    if bytes.is_empty() || bytes.len() as u64 != meta.len() {
        return None;
    }
    same_directory(&folder, &root)?;
    if crate::recovery_inspector::metadata_changed(&meta, &fs::symlink_metadata(path).ok()?) {
        return None;
    }
    (digest(&bytes) == expected).then_some(bytes)
}

fn absent(path: &Path) -> Option<()> {
    (fs::symlink_metadata(path).err()?.kind() == std::io::ErrorKind::NotFound).then_some(())
}

fn verify(
    build: &BuildIntent,
    ledger: &PinnedApprovalLedger<'_>,
    key: &str,
) -> Option<VerifiedBuild> {
    // A missing test directory cannot undo a recorded consumption, even
    // when updated evaluators would yield a different intent digest.
    if ledger
        .records
        .get(&format!("verify-{key}:test:approval"))
        .is_some_and(|record| record.status == ApprovalStatus::Consumed)
    {
        return None;
    }
    let dir = build_directory(build, ledger)?;
    absent(&dir.join("test"))?;
    verified_build(build, ledger, key, dir)
}

fn consumed_approval_resolved_at(
    ledger: &PinnedApprovalLedger<'_>,
    request: &ApprovalRequest,
) -> Option<DateTime<Utc>> {
    let grant = ledger.records.get(&request.request_id)?;
    let resolved = grant.resolved_at?;
    if grant.request.request_id != request.request_id
        || grant.status != ApprovalStatus::Consumed
        || grant.scope != Some(ApprovalScope::Once)
        || !grant.request.same_intent(request)
        || grant.request.expires_at - grant.request.created_at != FIXED_BUILD_TTL
        || resolved < grant.request.created_at
        || resolved >= grant.request.expires_at
        || ledger.records.values().any(|other| {
            other.request.tool_id == request.tool_id
                && other.request.capability == request.capability
                && other.request.request_id != request.request_id
                && other.status == ApprovalStatus::Consumed
        })
    {
        return None;
    }
    Some(resolved)
}

fn build_directory(build: &BuildIntent, ledger: &PinnedApprovalLedger<'_>) -> Option<PathBuf> {
    let dir = ledger
        .runtime
        .join(".steerbox")
        .join(format!("build-{}", build.sha256.strip_prefix("sha256:")?));
    same_directory(dir.parent()?, &ledger.parent.directory_metadata().ok()?)?;
    private_dir(&dir)?;
    finalization_complete(&dir)?;
    Some(dir)
}

fn verified_build(
    build: &BuildIntent,
    ledger: &PinnedApprovalLedger<'_>,
    key: &str,
    dir: PathBuf,
) -> Option<VerifiedBuild> {
    let request = build_request(build, key, &build.sha256)?;
    let resolved = consumed_approval_resolved_at(ledger, &request)?;
    let grant = ledger.records.get(&request.request_id)?;
    let store = ledger.parent.directory_metadata().ok()?;
    same_directory(dir.parent()?, &store)?;
    let root = private_dir(&dir)?;
    absent(&dir.join("uncertain.json"))?;
    let read = |name: &str| read_build_file(&dir.join(name)).ok();
    let plan = read("planned.json")?;
    let start = read("started.json")?;
    let end = read("built.json")?;
    let built: Value = decode_strict(&end).ok()?;
    let time = |field: &str| built[field].as_str()?.parse::<DateTime<Utc>>().ok();
    let planned = time("planned_at")?;
    let started = time("started_at")?;
    let completed = time("completed_at")?;
    if planned < resolved
        || planned >= grant.request.expires_at
        || started < planned
        || completed < started
        || completed > Utc::now()
    {
        return None;
    }
    let repair_start = if build.metadata["schema"] == "empty-sum-v1:repair-build:1" {
        // The caller replayed the full journal. Bind the receipt to the sole
        // start for this root before trusting the staged artifacts.
        let root_id = build.metadata["task_run_id"].as_str()?;
        let attempt = build.metadata["attempt_id"].as_str()?;
        let publication = build.metadata["publication_sha256"].as_str()?;
        let mut starts = ledger.events.iter().filter(|event| {
            event.event_type == "task_run_repair_build_started"
                && event.task_run_id.as_deref() == Some(root_id)
        });
        let event = starts.next()?;
        let payload = &event.payload;
        let published = payload["publication_sequence"].as_u64()?;
        let origin = ledger
            .events
            .get(usize::try_from(published.checked_sub(1)?).ok()?)?;
        let occurred = event.occurred_at.parse::<DateTime<Utc>>().ok()?;
        let recorded = event.recorded_at.parse::<DateTime<Utc>>().ok()?;
        if starts.next().is_some()
            || build.mode != Mode::Published
            || event.project_id.as_ref() != Some(&build.project_id)
            || event.aggregate_id != root_id
            || event.attempt_id.as_deref() != Some(attempt)
            || origin.event_type != "loop_started"
            || origin.sequence_no != Some(published)
            || origin.task_run_id.as_deref() != Some(root_id)
            || origin.task_id.as_ref()? != event.task_id.as_ref()?
            || origin.payload["repair_publication"]["publication_sha256"] != publication
            || payload["verification_key"] != key
            || payload["build_intent_sha256"] != build.sha256
            || payload["publication_sha256"] != publication
            || payload["approval_request_id"] != request.request_id
            || occurred < resolved
            || recorded < occurred
            || planned < recorded
            || started >= grant.request.expires_at
        {
            return None;
        }
        Some(event.sequence_no?)
    } else {
        None
    };
    let mut expected = json!({
        "schema": "empty-sum-v1:build-run:1", "verification_key": key,
        "approval_request_id": request.request_id, "build_intent_sha256": build.sha256,
        "build_intent": build.metadata, "tests_authorized": false, "tests_run": false,
        "planned_at": planned, "status": "planned",
    });
    if decode_strict::<Value>(&plan).ok()? != expected {
        return None;
    }
    expected["started_at"] = json!(started);
    expected["status"] = json!("started");
    if decode_strict::<Value>(&start).ok()? != expected {
        return None;
    }
    let version = build.source_sha256()?;
    for (file, hash) in [
        ("lib.rs", super::INTERFACE),
        ("totals.rs", version),
        ("checks.rs", super::CHECKS),
        ("probe.rs", build.metadata["recipe"]["probe"].as_str()?),
    ] {
        if digest(&read(file)?) != hash {
            return None;
        }
    }
    // The re-derived build intent, never a receipt field, selects this policy.
    let [checks, probe] = match build.artifact_policy {
        ArtifactPolicy::Calibrated => calibrated(version)?,
        ArtifactPolicy::LocalBuildReceipt => [
            built["artifacts"]["checks"]["sha256"].as_str()?,
            built["artifacts"]["probe"]["sha256"].as_str()?,
        ],
    };
    let programs = [
        program(&dir, "checks", checks)?,
        program(&dir, "probe", probe)?,
    ];
    expected["status"] = json!("built");
    expected["completed_at"] = json!(completed);
    expected["artifacts"] = json!({
        "checks": {"path":"checks/program","bytes":programs[0].len(),"sha256":checks},
        "probe": {"path":"probe/program","bytes":programs[1].len(),"sha256":probe},
    });
    if built != expected {
        return None;
    }
    finalization_complete(&dir)?;
    same_directory(&dir, &root)?;
    same_directory(dir.parent()?, &store)?;
    let mut intent = json!({
        "schema": "empty-sum-v1:test:1", "project_id": build.project_id, "verification_key": key,
        "build_intent_sha256": build.sha256, "build_approval_request_id": request.request_id,
        "planned_sha256": digest(&plan), "started_sha256": digest(&start), "built_sha256": digest(&end),
        "artifacts": built["artifacts"],
        "executor_sha256": digest(include_bytes!("test_executor.rs")),
        "oracle_sha256": build.metadata["recipe"]["oracle"],
        "results_sha256": build.metadata["recipe"]["results"],
    });
    if build.artifact_policy == ArtifactPolicy::LocalBuildReceipt {
        intent["artifact_policy"] = json!("local_build_receipt");
    }
    if let Some(sequence) = repair_start {
        intent["schema"] = json!("empty-sum-v1:repair-test:1");
        intent["task_run_id"] = build.metadata["task_run_id"].clone();
        intent["attempt_id"] = build.metadata["attempt_id"].clone();
        intent["publication_sha256"] = build.metadata["publication_sha256"].clone();
        intent["build_start_sequence"] = json!(sequence);
    } else if build.mode == Mode::Baseline {
        intent["schema"] = json!("empty-sum-v1:baseline-test:1");
        intent["publication_task_run_id"] = build.metadata["task_run_id"].clone();
        intent["source_sha256"] = json!(version);
    } else if build.mode == Mode::Reproduce {
        intent["schema"] = json!("empty-sum-v1:reproduce-test:1");
        intent["reproduction_key"] = build.metadata["reproduction_key"].clone();
        intent["source_sha256"] = json!(version);
    }
    let sha256 = digest(&serde_json::to_vec(&intent).ok()?);
    Some(VerifiedBuild {
        mode: build.mode,
        dir,
        completed_at: completed,
        root,
        store,
        programs,
        intent,
        sha256,
    })
}

struct Execution {
    dir: PathBuf,
    stage: Metadata,
    store: Metadata,
    root: Metadata,
    artifacts: [Metadata; 2],
    evidence: Value,
}

fn prepare(
    verified: VerifiedBuild,
    ledger: &PinnedApprovalLedger<'_>,
    request: &ApprovalRequest,
    guard: Option<super::runner::RepairGuard<'_>>,
) -> Option<Execution> {
    let grant = live_fixed_test(ledger.records, request).ok()?;
    if guard.is_some() != (verified.intent["schema"] == "empty-sum-v1:repair-test:1")
        || !compiler::tools_match()
    {
        return None;
    }
    let dir = verified.dir.join("test");
    if let Some(guard) = &guard {
        absent(&dir)?;
        same_directory(verified.dir.parent()?, &verified.store)?;
        same_directory(&verified.dir, &verified.root)?;
        (guard.clear)().then_some(())?;
        ledger.append_original_events(&request.project_id, std::slice::from_ref(guard.start))?;
    }
    create_private(&dir)?;
    let stage = private_dir(&dir)?;
    let planned = Utc::now();
    if let Some(guard) = &guard {
        let recorded = guard.start.recorded_at.parse::<DateTime<Utc>>().ok()?;
        if planned < recorded || planned >= grant.request.expires_at {
            return None;
        }
    }
    let mut evidence = json!({
        "schema":"empty-sum-v1:test-run:1", "approval_request_id":request.request_id,
        "test_intent_sha256": verified.sha256, "test_intent":verified.intent,
        "status":"planned", "planned_at":planned,
    });
    save(&dir, "planned.json", &evidence)?;
    let stage_program = |role: &str, bytes: &[u8]| {
        create_private(&dir.join(role))?;
        let path = dir.join(role).join("program");
        persist_build_file(&path, bytes).ok()?;
        let file = fs::File::open(&path).ok()?;
        file.set_permissions(Permissions::from_mode(0o700)).ok()?;
        file.sync_all().ok()?;
        let pinned = file.metadata().ok()?;
        program(
            &dir,
            role,
            verified.intent["artifacts"][role]["sha256"].as_str()?,
        )?;
        (!crate::recovery_inspector::metadata_changed(&pinned, &fs::symlink_metadata(path).ok()?))
            .then_some(pinned)
    };
    let artifacts = [
        stage_program("checks", &verified.programs[0])?,
        stage_program("probe", &verified.programs[1])?,
    ];
    same_directory(verified.dir.parent()?, &verified.store)?;
    same_directory(&verified.dir, &verified.root)?;
    same_directory(&dir, &stage)?;
    if guard.as_ref().is_some_and(|guard| !(guard.clear)()) {
        return None;
    }
    consume_fixed_test(
        ledger.parent,
        ledger.metadata,
        ledger.raw_lines,
        ledger.records,
        request,
    )
    .ok()?;
    let started = Utc::now();
    if guard.is_some() && (started < planned || started >= grant.request.expires_at) {
        return None;
    }
    evidence["status"] = json!("started");
    evidence["started_at"] = json!(started);
    save(&dir, "started.json", &evidence)?;
    Some(Execution {
        dir,
        stage,
        store: verified.store,
        root: verified.root,
        artifacts,
        evidence,
    })
}

enum Outcome {
    Report(Value),
    Execute(Box<Execution>),
}

fn test_request(build: &BuildIntent, key: &str, expected: &str) -> Option<ApprovalRequest> {
    let now = Utc::now();
    let session = format!("verify-{key}");
    let (capability, summary) = match build.mode {
        Mode::Published if build.metadata["schema"] == "empty-sum-v1:repair-build:1" => (
            "empty-sum-recheck-test-v1",
            "Run the fixed test suite and numerical probe on the published empty-sum repair in isolation",
        ),
        Mode::Published => (
            "empty-sum-test-v1",
            "Run the fixed empty-sum test suite and numerical probe in isolation",
        ),
        Mode::Baseline => (
            "empty-sum-baseline-test-v1",
            "Run the original empty-sum baseline tests and numerical probe in isolation",
        ),
        Mode::Reproduce => (
            "empty-sum-reproduce-test-v1",
            "Test the unmodified empty-sum workspace and numerical probe in isolation",
        ),
    };
    ApprovalRequest::at(
        format!("{session}:test:approval"),
        &build.project_id,
        &session,
        &session,
        FIXED_TEST_TOOL,
        format!("{capability}:{expected}"),
        "metadata_only",
        summary,
        now,
        now + FIXED_BUILD_TTL,
    )
    .ok()
}

pub fn test_stage(
    config: &Path,
    publication_key: &str,
    workspace: &Path,
    key: &str,
    expected: &str,
    action: TestAction,
) -> Option<Value> {
    test_for(
        config,
        publication_key,
        workspace,
        key,
        expected,
        action,
        Mode::Published,
    )
}

pub fn baseline_test_stage(
    config: &Path,
    publication_key: &str,
    workspace: &Path,
    key: &str,
    expected: &str,
    action: TestAction,
) -> Option<Value> {
    test_for(
        config,
        publication_key,
        workspace,
        key,
        expected,
        action,
        Mode::Baseline,
    )
}

pub fn reproduce_test_stage(
    config: &Path,
    task: &str,
    workspace: &Path,
    key: &str,
    expected: &str,
    action: TestAction,
) -> Option<Value> {
    test_for(
        config,
        task,
        workspace,
        key,
        expected,
        action,
        Mode::Reproduce,
    )
}

fn test_for(
    config: &Path,
    publication_key: &str,
    workspace: &Path,
    key: &str,
    expected: &str,
    action: TestAction,
    mode: Mode,
) -> Option<Value> {
    if key == publication_key {
        return None;
    }
    let outcome = with_mode_intent(
        config,
        publication_key,
        workspace,
        mode,
        None,
        |build, ledger, _| {
            let verified = verify(&build, &ledger, key)?;
            if matches!(action, TestAction::Preflight) {
                return (expected == build.sha256).then(|| {
                    Outcome::Report(json!({
                        "status":"ready_for_test_approval","tests_run":false,
                        "test_intent":verified.intent,"test_intent_sha256":verified.sha256,
                    }))
                });
            }
            if expected != verified.sha256 {
                return None;
            }
            let request = test_request(&build, key, expected)?;
            let decision = match action {
                TestAction::Request => None,
                TestAction::Decide(decision) => Some(decision),
                TestAction::Run => {
                    return Some(Outcome::Execute(Box::new(prepare(
                        verified, &ledger, &request, None,
                    )?)))
                }
                TestAction::Preflight => return None,
            };
            let record = record_fixed_test(
                ledger.parent,
                ledger.metadata,
                ledger.raw_lines,
                ledger.records,
                request,
                decision,
            )
            .ok()?;
            Some(Outcome::Report(json!({
                "status": record.status, "scope":record.scope, "test_intent_sha256":expected,
                "approval_request_id":record.request.request_id, "expires_at":record.request.expires_at,
                "tests_run":false,
            })))
        },
    )?;
    match outcome {
        Outcome::Report(report) => Some(report),
        Outcome::Execute(exec) => match mode {
            Mode::Published => finish(*exec),
            Mode::Baseline | Mode::Reproduce => finish_for(*exec, mode),
        },
    }
}

fn incomplete_reason(mode: Mode, passed: bool) -> Option<&'static str> {
    match (mode, passed) {
        (_, false) => Some("functional_test_failed"),
        (Mode::Baseline, true) => Some("baseline_expected_failure_not_observed"),
        (Mode::Reproduce, true) => Some("original_expected_failure_not_observed"),
        (Mode::Published, true) => None,
    }
}

fn finish(exec: Execution) -> Option<Value> {
    finish_for(exec, Mode::Published)
}

fn finish_for(exec: Execution, mode: Mode) -> Option<Value> {
    finish_checked(exec, mode, || true)
}

fn finish_checked(exec: Execution, mode: Mode, clear: impl Fn() -> bool) -> Option<Value> {
    let Execution {
        dir,
        stage,
        store,
        root,
        artifacts,
        mut evidence,
    } = exec;
    let check = || {
        same_directory(dir.parent()?.parent()?, &store)?;
        same_directory(dir.parent()?, &root)?;
        same_directory(&dir, &stage)
    };
    check()?;
    clear().then_some(())?;
    let result = test_executor::execute(&dir, &artifacts, clear);
    check()?;
    let result = match result {
        Ok(result) => result,
        Err(failure) => {
            evidence = uncertain_evidence(evidence, failure);
            save(&dir, "uncertain.json", &evidence)?;
            return None;
        }
    };
    evidence["status"] = json!("tested");
    evidence["tests_run"] = json!(true);
    evidence["completed_at"] = json!(Utc::now());
    evidence["verdict"] = result["verdict"].clone();
    if let Some(reason) = incomplete_reason(mode, result["verdict"] == "passed") {
        evidence["delivery_status"] = json!("incomplete");
        evidence["incomplete_reason"] = json!(reason);
    }
    evidence["test_exit"] = result["test_exit"].clone();
    evidence["result"] = result;
    super::runner::finalize_test(&dir, &stage, &evidence)?;
    // Preserve the observed verdict even when the baseline did not reproduce the defect.
    if mode != Mode::Published && (evidence["verdict"] != "failed" || evidence["test_exit"] != 101)
    {
        return None;
    }
    Some(evidence)
}

fn uncertain_evidence(mut evidence: Value, failure: test_executor::Failure) -> Value {
    evidence["status"] = json!("uncertain");
    evidence["delivery_status"] = json!("incomplete");
    evidence["incomplete_reason"] = json!("test_execution_uncertain");
    evidence["failure"] = json!(failure);
    evidence
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uncertain_receipt_preserves_exact_safe_failure_metadata() {
        let failure = test_executor::Failure::synthetic_missing_check_artifact();
        assert_eq!(
            uncertain_evidence(json!({"status":"started"}), failure),
            json!({
                "status":"uncertain",
                "delivery_status":"incomplete", "incomplete_reason":"test_execution_uncertain",
                "failure":{
                    "stage":"checks_artifact", "category":"missing", "case":null,
                    "exit_code":null, "signal":null, "errno":null,
                    "stdout_bytes":null, "stderr_bytes":null,
                },
            })
        );
    }

    #[test]
    fn execution_failure_records_uncertainty_without_a_verdict() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().canonicalize().unwrap();
        let build = store.join("build");
        let dir = build.join("test");
        create_private(&build).unwrap();
        create_private(&dir).unwrap();
        create_private(&dir.join("checks")).unwrap();
        let stage = fs::symlink_metadata(&dir).unwrap();
        let evidence = json!({"status":"started", "approval_request_id":"synthetic"});
        save(&dir, "started.json", &evidence).unwrap();
        let exec = Execution {
            dir: dir.clone(),
            store: fs::symlink_metadata(store).unwrap(),
            root: fs::symlink_metadata(build).unwrap(),
            artifacts: [stage.clone(), stage.clone()],
            stage,
            evidence,
        };
        let (stage, category) = if super::super::compiler::tools_match() {
            ("checks_artifact", "missing")
        } else {
            ("tools", "tool_unverified")
        };
        assert_eq!(finish(exec), None);
        let record = read_build_file(&dir.join("uncertain.json")).unwrap();
        assert_eq!(
            decode_strict::<Value>(&record).unwrap(),
            json!({
                "status":"uncertain", "approval_request_id":"synthetic",
                "delivery_status":"incomplete", "incomplete_reason":"test_execution_uncertain",
                "failure":{
                    "stage":stage, "category":category, "case":null,
                    "exit_code":null, "signal":null, "errno":null,
                    "stdout_bytes":null, "stderr_bytes":null,
                },
            })
        );
        assert!(!dir.join("tested.json").exists());
    }
}
