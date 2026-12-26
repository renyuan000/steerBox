#![cfg(target_os = "linux")]

use super::*;
use serde_json::json;
use steerbox::approval_contract::ApprovalRecord;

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

fn assert_consumed(f: &Fixture, stages: &[(&str, &str)], pending: Option<&ApprovalRecord>) {
    let records = ApprovalStore::inspect(f.config.approvals_path()).unwrap();
    assert_eq!(records.len(), stages.len() + usize::from(pending.is_some()));
    if let Some(old) = pending {
        assert!(records.contains(old));
    }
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
    run_original(None);
}

#[test]
#[ignore = "requires separate approval for one isolated original lifecycle test"]
fn original_failure_is_bound_to_a_preexisting_task_once() {
    run_original(Some(check_single_repair_hold));
}

#[test]
#[ignore = "requires separate approval for one isolated CLI quote and reservation test"]
fn original_failure_supports_reviewed_cli_reservation_once() {
    run_original(Some(check_cli_repair_hold));
}

#[test]
#[ignore = "requires separate approval for one isolated original run and local dispatch accounting"]
fn original_failure_starts_local_dispatch_once() {
    run_original(Some(check_local_dispatch));
}

type AfterFailure = fn(&Fixture, &str, &str, &[steerbox::domain::EventEnvelope]);

fn run_original(after_failure: Option<AfterFailure>) {
    let with_parent = after_failure.is_some();
    let mut f = Fixture::new();
    let workspace = snapshot(f.work.path());
    let hash = f.preflight();
    let build = hash.as_str();
    let old_pending = if with_parent {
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
        // Sort after VERIFY so taking the first key is not equivalent to the earliest request.
        const OLD: &str = "sum-zprior";
        f.success(REQUEST, &[OLD, build], "pending");
        let bytes = fs::read(f.config.approvals_path()).unwrap();
        let old: ApprovalRecord = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            old.request.request_id,
            format!("verify-{OLD}:build:approval")
        );
        assert_eq!(
            old.request.capability,
            format!("empty-sum-reproduce-build-v1:{build}")
        );
        assert_eq!(old.status, ApprovalStatus::Pending);
        assert_eq!(old.scope, None);
        assert_eq!(old.resolved_at, None);
        Some(old)
    } else {
        None
    };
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
    assert_consumed(&f, &[("build", build)], old_pending.as_ref());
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
    let stages = [("build", build), ("test", test)];
    assert_consumed(&f, &stages, old_pending.as_ref());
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
    if let Some(mut old) = old_pending {
        let approvals_path = f.config.approvals_path();
        let approvals_before = fs::read_to_string(&approvals_path).unwrap();
        let (first, rest) = approvals_before.split_once('\n').unwrap();
        assert_eq!(serde_json::from_str::<ApprovalRecord>(first).unwrap(), old);
        let parent_events =
            steerbox::event_log::EventLog::read_existing(f.config.events_path()).unwrap();
        assert_eq!(parent_events.len(), 2);
        assert_eq!(parent_events[0].event_type, "task_run_started");
        assert_eq!(parent_events[1].event_type, "attempt_started");
        let parent_started_at = parent_events[0]
            .occurred_at
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();
        assert!(old.request.created_at >= parent_started_at);
        // Move only the pending request; keep its TTL and the current key's ledger bytes.
        let ttl = old.request.expires_at - old.request.created_at;
        old.request.created_at = parent_started_at - chrono::Duration::seconds(1);
        old.request.expires_at = old.request.created_at + ttl;
        assert!(old.request.expires_at > chrono::Utc::now());
        let synthetic = format!("{}\n{rest}", serde_json::to_string(&old).unwrap());
        fs::write(&approvals_path, &synthetic).unwrap();
        assert_consumed(&f, &stages, Some(&old));
        assert_eq!(inspect(), inspection);
        f.refused(&mut record());
        assert_eq!(fs::read(f.config.events_path()).unwrap(), events);
        fs::write(&approvals_path, &approvals_before).unwrap();
        assert_eq!(snapshot(f.project.path()), before);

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
        after_failure.unwrap()(&f, build, &root, &history);
        assert_eq!(snapshot(f.work.path()), workspace);
    }
}

fn check_cli_repair_hold(
    f: &Fixture,
    build: &str,
    root: &str,
    parent: &[steerbox::domain::EventEnvelope],
) {
    const QUOTE: &str = "quote-empty-sum-repair";
    const RESERVE: &str = "reserve-empty-sum-repair";
    const PREVIEW: &str = "preflight-empty-sum-repair";
    let mut config = f.config.clone();
    config.model_profiles.push(
        serde_json::from_value(json!({
            "model_id":"fixture","provider":"synthetic","wire_model":"wire-sentinel",
            "endpoint":"https://relay.invalid/v1", "endpoint_protocol":"openai-compatible-chat",
            "capabilities":["text"]
        }))
        .unwrap(),
    );
    config.write_json(config.config_path()).unwrap();
    let quote_file = tempfile::NamedTempFile::new_in(f.project.path()).unwrap();
    let price = quote_file.path();
    fs::write(price, serde_json::to_vec(&json!({
        "identity":{"model_id":"fixture","provider_id":"synthetic","endpoint_id":"foreground:fixture"},
        "price_revision":"test-v1","max_input_tokens":4096,"max_output_tokens":1024,
        "input_nusd_per_token":2,"output_nusd_per_token":4,
        "cache_read_nusd_per_token":1,"cache_write_nusd_per_token":3,"max_cost_nusd":16384
    })).unwrap()).unwrap();
    let command = |stage: &str| {
        let mut cmd = f.command(stage, &[], TASK, f.work.path());
        cmd.args([VERIFY, build]);
        if stage != PREVIEW {
            cmd.arg(price);
        }
        cmd
    };
    let success = |cmd: &mut Command| {
        let output = cmd.output().unwrap();
        assert!(output.status.success(), "{cmd:?}");
        assert!(output.stderr.is_empty());
        let text = String::from_utf8(output.stdout).unwrap();
        for private in ["wire-sentinel", "relay.invalid", "pub fn sum", "checks.rs"] {
            assert!(!text.contains(private));
        }
        serde_json::from_str::<Value>(&text).unwrap()
    };
    let approvals = fs::read(config.approvals_path()).unwrap();
    let quoted = success(&mut command(QUOTE));
    assert_eq!(quoted["status"], "quoted");
    assert_eq!(quoted["preview"]["reserved_nusd"], 16384);
    assert_eq!(quoted["preview"]["send_authorized"], false);
    assert_eq!(
        steerbox::event_log::EventLog::read_existing(config.events_path()).unwrap(),
        parent
    );
    let review = quoted["preview"]["review_sha256"].as_str().unwrap();
    let claim = quoted["preview"]["claim_intent_sha256"].as_str().unwrap();
    f.refused(command(RESERVE).arg(build));
    let reserved = success(command(RESERVE).arg(review));
    assert_eq!(reserved["status"], "reserved");
    assert_eq!(reserved["preview"], quoted["preview"]);
    let rows = steerbox::event_log::EventLog::read_existing(config.events_path()).unwrap();
    assert_eq!(&rows[..5], parent);
    assert_eq!(rows.len(), 6);
    let state = steerbox::state_store::StateStore::rebuild(&rows).unwrap();
    let run = state.task_run(root).unwrap();
    assert_eq!(run.repair_claim().unwrap().intent_sha256, claim);
    assert_eq!(run.budget.model_calls_used, 0);
    let before = snapshot(f.project.path());
    f.refused(command(RESERVE).arg(review));
    f.refused(command(PREVIEW).arg(build));
    for _ in 0..2 {
        assert_eq!(success(command(PREVIEW).arg(claim)), quoted["preview"]);
    }
    assert_eq!(fs::read(config.approvals_path()).unwrap(), approvals);
    assert!(!config.model_calls_path().exists());
    assert_eq!(snapshot(f.project.path()), before);
}

fn check_local_dispatch(
    f: &Fixture,
    build: &str,
    root: &str,
    parent: &[steerbox::domain::EventEnvelope],
) {
    use steerbox::event_log::EventLog;
    use steerbox::loop_controller::empty_sum::{start_repair_dispatch, RepairFeeOnce};
    use steerbox::model_call_store::ModelCallStore;
    use steerbox::model_economics::{reservation::CallReservation, ModelIdentity};
    use steerbox::state_store::StateStore;

    check_cli_repair_hold(f, build, root, parent);
    let held = EventLog::read_existing(f.config.events_path()).unwrap();
    let intent = held[5].payload["repair_claim"]["intent_sha256"]
        .as_str()
        .unwrap();
    let cli_report = |stage: &str, args: &[&str]| {
        let output = f
            .command(stage, &[], TASK, f.work.path())
            .args([VERIFY, build])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{stage}: {:?}", output.status);
        assert!(output.stderr.is_empty());
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let preview = cli_report("preflight-empty-sum-repair", &[intent]);
    let review = preview["review_sha256"].as_str().unwrap();
    let call = format!("call-{root}-repair-step-1");
    let request = format!("disclose-{root}:model:approval");
    // Independent synthetic operator terms, never inferred from the disclosure grant.
    let tariff = CallReservation {
        identity: ModelIdentity {
            provider_id: "synthetic".into(),
            endpoint_id: "foreground:fixture".into(),
            model_id: "fixture".into(),
        },
        price_revision: "test-v1".into(),
        max_input_tokens: 4096,
        max_output_tokens: 1024,
        input_nusd_per_token: 2,
        output_nusd_per_token: 4,
        cache_read_nusd_per_token: 1,
        cache_write_nusd_per_token: 3,
        max_cost_nusd: 16384,
    };
    let start = |local_limit_nusd| {
        start_repair_dispatch(
            &f.config.config_path(),
            TASK,
            f.work.path(),
            VERIFY,
            build,
            RepairFeeOnce {
                review_sha256: review.to_owned(),
                model_call_id: call.clone(),
                tariff: tariff.clone(),
                local_limit_nusd,
                accept_unverified_input: true,
            },
        )
    };
    let refused = |limit| {
        let roots = [f.project.path(), f.work.path()];
        let before = roots.map(snapshot);
        assert_eq!(start(limit), None);
        assert!(
            roots.map(snapshot) == before,
            "refused dispatch wrote files"
        );
    };
    refused(16384);
    let pending = cli_report("request-empty-sum-disclosure", &[review]);
    assert_eq!(pending["status"], "pending");
    assert_eq!(pending.get("scope"), Some(&Value::Null));
    refused(16384);
    let approved = cli_report("decide-empty-sum-disclosure", &[review, "approve-once"]);
    assert_eq!(approved["status"], "approved");
    assert_eq!(approved["scope"], "once");
    for decision in [&pending, &approved] {
        assert_eq!(decision["approval_request_id"], request);
        assert_eq!(decision["review_sha256"], review);
        assert_eq!(decision["send_authorized"], false);
        assert_eq!(decision["model_called"], false);
    }
    refused(16383);
    assert_eq!(
        EventLog::read_existing(f.config.events_path()).unwrap(),
        held
    );
    let approvals = f.config.approvals_path();
    let before = fs::read(&approvals).unwrap();
    let mut expected = ApprovalStore::inspect(&approvals).unwrap();
    let grant = expected
        .iter_mut()
        .find(|r| r.request.request_id == request)
        .unwrap();
    assert_eq!(grant.status, ApprovalStatus::Approved);
    assert_eq!(grant.scope, Some(ApprovalScope::Once));
    assert_eq!(
        grant.request.capability,
        format!("empty-sum-repair-disclosure-v1:{review}")
    );
    grant.status = ApprovalStatus::Consumed;

    assert_eq!(start(16384), Some(7));
    let after = fs::read(&approvals).unwrap();
    let appended = after.strip_prefix(before.as_slice()).unwrap();
    assert_eq!(
        serde_json::from_slice::<ApprovalRecord>(appended).unwrap(),
        *grant
    );
    assert_eq!(ApprovalStore::inspect(&approvals).unwrap(), expected);
    let rows = EventLog::read_existing(f.config.events_path()).unwrap();
    assert_eq!(rows.len(), 7);
    assert_eq!(&rows[..6], held.as_slice());
    assert_eq!(rows[6].event_id, format!("{root}:repair-dispatch:1"));
    assert_eq!(rows[6].event_type, "task_run_model_step_consumed");
    assert_eq!(rows[6].payload["model_call_id"], call);
    let dispatch = &rows[6].payload["repair_dispatch"];
    assert_eq!(dispatch["approval_request_id"], request);
    assert_eq!(dispatch["preview"], preview);
    let state = StateStore::rebuild(&rows).unwrap();
    let run = state.task_run(root).unwrap();
    assert_eq!(run.repair_dispatch().unwrap().sequence, 7);
    assert_eq!(run.budget.attempts_used, 2);
    assert_eq!(run.budget.steps_used, 1);
    assert_eq!(run.budget.model_calls_used, 1);
    assert!(run.reported_token_budget().unwrap().records().is_empty());
    refused(16384);
    let [success, failure, _, _] = ModelCallStore::storage_paths_for(f.config.model_calls_path());
    assert!(!success.exists() && !failure.exists());
}

fn check_single_repair_hold(
    f: &Fixture,
    build: &str,
    root: &str,
    parent: &[steerbox::domain::EventEnvelope],
) {
    use steerbox::loop_controller::empty_sum::reserve_repair;
    use steerbox::model_economics::{reservation::CallReservation, ModelIdentity};
    let quote = CallReservation {
        identity: ModelIdentity {
            provider_id: "synthetic".into(),
            endpoint_id: "foreground:fixture".into(),
            model_id: "fixture".into(),
        },
        price_revision: "test-v1".into(),
        max_input_tokens: 4096,
        max_output_tokens: 1024,
        input_nusd_per_token: 2,
        output_nusd_per_token: 4,
        cache_read_nusd_per_token: 1,
        cache_write_nusd_per_token: 3,
        max_cost_nusd: 16384,
    };
    let reserve = |key, price: &CallReservation| {
        reserve_repair(
            &f.config.config_path(),
            TASK,
            f.work.path(),
            key,
            build,
            price,
        )
    };
    let approvals = fs::read(f.config.approvals_path()).unwrap();
    let mut too_low = quote.clone();
    too_low.max_cost_nusd -= 1;
    assert!(reserve(VERIFY, &too_low).is_none());
    assert!(reserve("sum-zprior", &quote).is_none());
    let claim = reserve(VERIFY, &quote).unwrap();
    assert_eq!(claim.reserved_nusd, 16384);
    assert_eq!(fs::read(f.config.approvals_path()).unwrap(), approvals);
    let rows = steerbox::event_log::EventLog::read_existing(f.config.events_path()).unwrap();
    assert_eq!(rows.len(), 6);
    assert_eq!(&rows[..5], parent);
    let state = steerbox::state_store::StateStore::rebuild(&rows).unwrap();
    let run = state.task_run(root).unwrap();
    assert_eq!(run.repair_claim(), Some(&claim));
    assert_eq!(run.budget.model_calls_used, 0);
    assert_eq!(run.budget.attempts_used, 2);
    assert_eq!(run.budget.consecutive_verification_failures, 1);
    assert_eq!(run.reported_token_budget().unwrap().known_total_tokens(), 0);
    assert!(!f.config.model_calls_path().exists());
    let before = snapshot(f.project.path());
    let output = f
        .reproduce("inspect-empty-sum")
        .args([VERIFY, build])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(snapshot(f.project.path()), before);
    let inspection: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(inspection.get("failed_parent").is_none());
    assert_eq!(
        inspection["repair_reservation"],
        json!({
            "schema":"empty-sum-v1:reservation-inspection:1",
            "status":"reserved",
            "failed_parent":{
                "schema":"empty-sum-v1:failed-parent:1", "task_run_id":root,
                "attempt_id":format!("{root}:attempt:1"), "failure_sequence":5,
                "repair_authorized":false,
            },
            "attempt_id":format!("{root}:attempt:2"), "claim_sequence":6,
            "reserved_nusd":16384, "review_required":true, "repair_authorized":false,
        })
    );
    for bytes in [&output.stdout, &output.stderr] {
        let text = String::from_utf8_lossy(bytes);
        for private in [
            claim.model_call_id.as_str(),
            quote.identity.provider_id.as_str(),
            quote.identity.endpoint_id.as_str(),
            quote.identity.model_id.as_str(),
            quote.price_revision.as_str(),
            "max_input_tokens",
            "max_output_tokens",
            "_nusd_per_token",
            "max_cost_nusd",
        ] {
            assert!(
                !text.contains(private),
                "inspection exposed private metadata"
            );
        }
    }
    assert!(reserve(VERIFY, &quote).is_none());
    assert_eq!(snapshot(f.project.path()), before);
}
