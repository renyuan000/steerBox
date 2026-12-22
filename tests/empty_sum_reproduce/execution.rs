#![cfg(target_os = "linux")]

use super::*;
use serde_json::json;

fn digest(bytes: impl AsRef<[u8]>) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes.as_ref()))
}

fn report(f: &Fixture, stage: &str, args: &[&str], exit: i32) -> Value {
    let output = f.reproduce(stage).args(args).output().unwrap();
    assert_eq!(output.status.code(), Some(exit), "{stage}");
    if exit == 1 {
        assert_eq!(
            String::from_utf8_lossy(&output.stderr).lines().next(),
            Some("steerbox: fixed functional verification failed")
        );
    }
    serde_json::from_slice(&output.stdout).unwrap()
}

fn assert_consumed(f: &Fixture, stages: &[(&str, &str)]) {
    let records = ApprovalStore::inspect(f.config.approvals_path()).unwrap();
    assert_eq!(records.len(), stages.len());
    for &(stage, hash) in stages {
        let id = format!("verify-{VERIFY}:{stage}:approval");
        let grant = records.iter().find(|r| r.request.request_id == id).unwrap();
        assert_eq!(grant.status, ApprovalStatus::Consumed);
        assert_eq!(grant.scope, Some(ApprovalScope::Once));
        assert_eq!(grant.request.project_id, f.config.project_ref);
        assert_eq!(grant.request.task_run_id, format!("verify-{VERIFY}"));
        assert_eq!(grant.request.tool_id, format!("{stage}_empty_sum_v1"));
        assert_eq!(
            grant.request.capability,
            format!("empty-sum-reproduce-{stage}-v1:{hash}")
        );
    }
}

#[test]
#[ignore = "requires explicit isolated original build/test approval"]
fn original_empty_sum_failure_is_reproduced_once_without_publication() {
    run_original(false);
}

#[test]
#[ignore = "requires separate approval for one isolated original lifecycle test"]
fn original_failure_is_bound_to_a_preexisting_task_once() {
    run_original(true);
}

fn run_original(with_parent: bool) {
    let mut f = Fixture::new();
    let workspace = snapshot(f.work.path());
    let hash = f.preflight();
    let build = hash.as_str();
    if with_parent {
        f.config.reported_token_limit = Some(8192);
        f.config.write_json(f.config.config_path()).unwrap();
        let start = f
            .command("begin-empty-sum-reproduction", &[], TASK, f.work.path())
            .arg(build)
            .output()
            .unwrap();
        assert!(start.status.success());
        assert_eq!(
            serde_json::from_slice::<Value>(&start.stdout).unwrap()["status"],
            "started"
        );
    }
    let events = fs::read(f.config.events_path()).unwrap();
    let name = format!("build-{}", build.strip_prefix("sha256:").unwrap());
    let dir = f.config.data_root.join(".steerbox").join(name);

    f.refused(f.reproduce("build-empty-sum").args([VERIFY, build]));
    f.success(REQUEST, &[VERIFY, build], "pending");
    let grant = f.success(DECIDE, &[VERIFY, build, "approve-once"], "approved");
    assert!(!dir.exists());
    let built = report(&f, "build-empty-sum", &[VERIFY, build], 0);
    let bytes = fs::read(dir.join("built.json")).unwrap();
    assert_eq!(built, serde_json::from_slice::<Value>(&bytes).unwrap());
    assert_eq!(built["status"], "built");
    assert_eq!(built["verification_key"], VERIFY);
    assert_eq!(built["approval_request_id"], grant["approval_request_id"]);
    assert_eq!(
        built["approval_request_id"],
        format!("verify-{VERIFY}:build:approval")
    );
    assert_eq!(built["tests_authorized"], false);
    assert_eq!(built["tests_run"], false);
    assert_eq!(built["build_intent_sha256"], build);
    assert_eq!(built["build_intent"]["reproduction_key"], TASK);
    assert_eq!(built["build_intent"]["source_sha256"], ORIGINAL);
    assert_eq!(
        digest(serde_json::to_vec(&built["build_intent"]).unwrap()),
        build
    );
    assert_consumed(&f, &[("build", build)]);
    f.refused(f.reproduce("build-empty-sum").args([VERIFY, build]));

    let before = snapshot(&dir);
    let ready = report(&f, "preflight-empty-sum-test", &[VERIFY, build], 0);
    assert_eq!(snapshot(&dir), before);
    assert_eq!(ready["status"], "ready_for_test_approval");
    assert_eq!(ready["tests_run"], false);
    let intent = &ready["test_intent"];
    assert_eq!(intent["schema"], "empty-sum-v1:reproduce-test:1");
    assert_eq!(intent["reproduction_key"], TASK);
    assert_eq!(intent["source_sha256"], ORIGINAL);
    assert_eq!(intent["build_intent_sha256"], build);
    assert_eq!(intent["built_sha256"], digest(bytes));
    assert_eq!(intent["artifacts"], built["artifacts"]);
    let test = ready["test_intent_sha256"].as_str().unwrap();
    assert_eq!(test, digest(serde_json::to_vec(intent).unwrap()));
    assert_ne!(test, build);
    f.refused(f.reproduce("request-empty-sum-test").args([VERIFY, build]));
    f.refused(f.reproduce("test-empty-sum").args([VERIFY, test]));
    let pending = report(&f, "request-empty-sum-test", &[VERIFY, test], 0);
    assert_eq!(pending["status"], "pending");
    let approved = report(
        &f,
        "decide-empty-sum-test",
        &[VERIFY, test, "approve-once"],
        0,
    );
    assert_eq!(approved["status"], "approved");
    for row in [&pending, &approved] {
        assert_eq!(row["test_intent_sha256"], test);
        assert_eq!(row["tests_run"], false);
        assert_eq!(
            row["approval_request_id"],
            format!("verify-{VERIFY}:test:approval")
        );
    }
    assert!(!dir.join("test").exists());

    // A refused command also exits 1. Require the actual test receipt and oracle results.
    let tested = report(&f, "test-empty-sum", &[VERIFY, test], 1);
    let path = dir.join("test/tested.json");
    let original = fs::read(&path).unwrap();
    assert_eq!(tested, serde_json::from_slice::<Value>(&original).unwrap());
    assert_eq!(tested["status"], "tested");
    assert_eq!(tested["tests_run"], true);
    assert_eq!(tested["test_intent"], *intent);
    assert_eq!(tested["test_intent_sha256"], test);
    assert_eq!(
        tested["approval_request_id"],
        approved["approval_request_id"]
    );
    assert_eq!(tested["delivery_status"], "incomplete");
    assert_eq!(tested["incomplete_reason"], "functional_test_failed");
    for row in [&tested, &tested["result"]] {
        assert_eq!(row["verdict"], "failed");
        assert_eq!(row["test_exit"], 101);
    }
    let mut suite = String::new();
    let mut probes = Vec::new();
    for (case, argv, exit, stdout) in [
        ("empty", vec![], 42, ""),
        ("singleton", vec!["7"], 0, "7\n"),
        (
            "mixed_signs",
            vec!["2147483647", "5", "-2"],
            0,
            "2147483650\n",
        ),
        ("negatives", vec!["-7", "-2"], 0, "-9\n"),
        ("nonempty_zero", vec!["-9", "9"], 0, "0\n"),
    ] {
        let label = if exit == 42 { "panic" } else { "passed" };
        suite.push_str(&format!(
            "{case} exit={exit} verdict={label} argv={}\n",
            argv.join(" ")
        ));
        probes.push(json!({
            "case": case, "argv": argv, "exit": exit, "stdout_sha256": digest(stdout)
        }));
    }
    assert_eq!(tested["result"]["probes"], json!(probes));
    assert_eq!(tested["result"]["suite_sha256"], digest(suite));
    assert_consumed(&f, &[("build", build), ("test", test)]);
    f.refused(f.reproduce("test-empty-sum").args([VERIFY, test]));
    f.refused(f.reproduce("request-empty-sum-test").args([VERIFY, test]));
    f.refused(f.reproduce("build-empty-sum").args([VERIFY, build]));
    f.refused(f.reproduce("inspect-empty-sum").args([VERIFY, test]));

    let inspect = || report(&f, "inspect-empty-sum", &[VERIFY, build], 0);
    let before = snapshot(f.project.path());
    let inspection = inspect();
    let projection = json!({
        "schema": "empty-sum-v1:test-diagnostic:1",
        "policy_version": 1,
        "source_kind": "test",
        "source_sha256": ORIGINAL,
        "build_intent_sha256": build,
        "test_intent_sha256": test,
        "receipt_sha256": digest(&original),
        "category": "functional_test_failed",
        "test_exit": 101,
        "failed_case": "empty",
        "probe_exit": 42,
        "complete": true
    });
    assert_eq!(
        inspection,
        json!({
            "schema": "empty-sum-v1:reproduction-inspection:1",
            "reproduction_key": TASK,
            "build_intent_sha256": build,
            "receipt_sha256": digest(&original),
            "status": "incomplete",
            "incomplete_reason": "functional_test_failed",
            "defect_reproduced": true,
            "test_exit": 101,
            "test_diagnostic": {
                "projection": projection,
                "projection_sha256": digest(serde_json::to_vec(&projection).unwrap())
            }
        })
    );
    assert_eq!(snapshot(f.project.path()), before);
    let record = || {
        let mut command = f.command("record-empty-sum-failure", &[], TASK, f.work.path());
        command.args([VERIFY, build]);
        command
    };
    for field in ["probe", "binding", "free_text"] {
        let mut changed = tested.clone();
        match field {
            "probe" => changed["result"]["probes"][0]["exit"] = json!(0),
            "binding" => changed["test_intent_sha256"] = json!(build),
            "free_text" => changed["message"] = json!("synthetic untrusted test output"),
            _ => unreachable!(),
        }
        fs::write(&path, serde_json::to_vec(&changed).unwrap()).unwrap();
        f.refused(f.reproduce("inspect-empty-sum").args([VERIFY, build]));
        if with_parent {
            f.refused(&mut record());
        }
        fs::write(&path, &original).unwrap();
        assert_eq!(inspect(), inspection);
    }
    assert_eq!(snapshot(f.project.path()), before);
    assert_eq!(snapshot(f.work.path()), workspace);
    assert_eq!(fs::read(f.config.events_path()).unwrap(), events);
    if with_parent {
        let output = record().output().unwrap();
        assert!(output.status.success());
        let parent: Value = serde_json::from_slice(&output.stdout).unwrap();
        let root = format!("p13-{}", build.strip_prefix("sha256:").unwrap());
        assert_eq!(
            parent,
            json!({
                "schema":"empty-sum-v1:failed-parent:1", "task_run_id":root,
                "attempt_id":format!("{root}:attempt:1"), "failure_sequence":5,
                "repair_authorized":false,
            })
        );
        let mut expected = inspection;
        expected["failed_parent"] = parent;
        let mut after = before;
        after.insert(
            f.config.events_path(),
            Some(fs::read(f.config.events_path()).unwrap()),
        );
        assert_eq!(inspect(), expected);
        f.refused(&mut record());
        let history = steerbox::event_log::EventLog::read_existing(f.config.events_path()).unwrap();
        assert_eq!(history.len(), 5);
        let state = steerbox::state_store::StateStore::rebuild(&history).unwrap();
        let run = state.task_run(&root).unwrap();
        assert_eq!(run.reported_token_budget().unwrap().limit(), 8192);
        assert_eq!(run.budget.attempts_used, 1);
        assert_eq!(run.budget.consecutive_verification_failures, 1);
        assert_eq!(run.budget.model_calls_used, 0);
        assert_eq!(snapshot(f.project.path()), after);
        assert_eq!(snapshot(f.work.path()), workspace);
    }
}
