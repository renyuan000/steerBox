//! One isolated build and suite per version. Only the relay is synthetic.
//! The CLI must be built alongside the library test in the same Cargo profile.
#![cfg(target_os = "linux")]

use super::*;
use crate::approval_contract::{ApprovalRecord, ApprovalStore};
use crate::model_economics::{reservation::CallReservation, ModelIdentity};
use chrono::{DateTime, Utc};
use std::collections::BTreeMap;
use std::process::{Command, Stdio};
use tempfile::TempDir;

const TASK: &str = "sum-original";
const BEFORE: &str = "sum-verify";
const AFTER: &str = "after-repair";
const CANDIDATE: &str = "sha256:141e5d3b0843ea109ea9d386cf1f2e84bf98256f2d2755d553bcbc2ab08e49aa";
const LIB: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/docs/fixtures/empty-sum-v1/src/lib.rs"
));
const CHECKS_BYTES: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/docs/fixtures/empty-sum-v1/checks.rs"
));

struct Joint {
    bin: PathBuf,
    _project: TempDir,
    work: TempDir,
    proposal: TempDir,
    config: RuntimeConfig,
}

fn cli(bin: &Path, cwd: &Path) -> Command {
    let mut cmd = Command::new(bin);
    cmd.env_clear().current_dir(cwd).stdin(Stdio::null());
    cmd
}

fn snapshot_tree(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut entries = BTreeMap::new();
    for entry in fs::read_dir(root).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            entries.extend(snapshot_tree(&path));
            entries.insert(path, None);
        } else {
            assert!(kind.is_file());
            entries.insert(path.clone(), Some(fs::read(path).unwrap()));
        }
    }
    entries
}

impl Joint {
    fn new() -> Self {
        let exe = std::env::current_exe().unwrap();
        let deps = exe.parent().unwrap();
        assert!(deps.ends_with("deps"));
        let bin = deps.parent().unwrap().join("steerbox");
        let meta = fs::symlink_metadata(&bin).expect("missing matching CLI build");
        assert!(meta.is_file() && meta.mode() & 0o111 != 0);

        fs::create_dir_all("/temp/steerbox").unwrap();
        let project = tempfile::Builder::new()
            .prefix("sum-joint-")
            .tempdir_in("/temp/steerbox")
            .unwrap();
        let work = tempfile::tempdir_in("/tmp").unwrap();
        let proposal = tempfile::tempdir_in("/tmp").unwrap();
        for dir in [&project, &work, &proposal] {
            fs::set_permissions(dir.path(), Permissions::from_mode(0o700)).unwrap();
        }
        fs::create_dir(work.path().join("src")).unwrap();
        fs::write(work.path().join(TARGET), ORIGINAL_BYTES).unwrap();
        fs::write(work.path().join("src/lib.rs"), LIB).unwrap();
        fs::write(work.path().join("checks.rs"), CHECKS_BYTES).unwrap();

        let name = project.path().file_name().unwrap().to_str().unwrap();
        let mut config = RuntimeConfig::default_for_project(name).unwrap();
        assert_eq!(config.data_root, project.path());
        let init = cli(&bin, project.path())
            .args(["init", name])
            .output()
            .unwrap();
        assert!(init.status.success() && config.config_path().is_file());
        config.reported_token_limit = Some(8192);
        config.model_profiles.push(
            serde_json::from_value(json!({
                "model_id":"fixture", "provider":"synthetic", "wire_model":"wire",
                "endpoint":"https://relay.invalid/v1", "endpoint_protocol":"openai-compatible-chat",
                "capabilities":["text"]
            }))
            .unwrap(),
        );
        config.write_json(config.config_path()).unwrap();
        Self {
            bin,
            _project: project,
            work,
            proposal,
            config,
        }
    }

    fn dev(&self, stage: &str, reproduce: bool, tail: &[&str]) -> Value {
        let mut cmd = cli(&self.bin, self.work.path());
        cmd.args(["dev", stage]);
        if reproduce {
            cmd.arg("--reproduce");
        }
        let output = cmd
            .arg(self.config.config_path())
            .arg(TASK)
            .arg(self.work.path())
            .args(tail)
            .output()
            .unwrap();
        let stderr_class = match output.stderr.as_slice() {
            b"" => "empty",
            b"steerbox: fixed disclosure approval unconfirmed, inspect approval history\n" => {
                "disclosure_unconfirmed"
            }
            b"steerbox: invalid fixed disclosure arguments\n" => "invalid_disclosure_arguments",
            b"steerbox: fixed functional verification failed\n" => "functional_failed",
            b"steerbox: fixed test unavailable; inspect approval and test records before retry\n" => {
                "test_unavailable"
            }
            _ => "other_redacted",
        };
        let failure = stage == "test-empty-sum" && reproduce;
        assert_eq!(
            output.status.code(),
            Some(i32::from(failure)),
            "{stage}: stdout_bytes={}, stderr_bytes={}, stderr_class={}",
            output.stdout.len(),
            output.stderr.len(),
            stderr_class
        );
        if failure {
            assert!(
                output
                    .stderr
                    .starts_with(b"steerbox: fixed functional verification failed\n"),
                "{stage}: stdout_bytes={}, stderr_bytes={}, stderr_class={}",
                output.stdout.len(),
                output.stderr.len(),
                stderr_class
            );
        } else {
            assert!(output.stderr.is_empty(), "{stage}: unexpected diagnostic");
        }
        serde_json::from_slice(&output.stdout).unwrap_or_else(|_| panic!("{stage}: missing JSON"))
    }

    fn approve(&self, kind: &str, reproduce: bool, args: &[&str]) {
        let pending = self.dev(&format!("request-empty-sum-{kind}"), reproduce, args);
        assert_eq!(pending["status"], "pending");
        let id = match kind {
            "build" | "test" => format!("verify-{BEFORE}:{kind}:approval"),
            "recheck-build" => format!("verify-{AFTER}:build:approval"),
            "recheck-test" => format!("verify-{AFTER}:test:approval"),
            "disclosure" | "publication" => {
                let root = args[1].strip_prefix("sha256:").unwrap();
                if kind == "disclosure" {
                    format!("disclose-p13-{root}:model:approval")
                } else {
                    format!("publish-p13-{root}:source:approval")
                }
            }
            _ => panic!("unexpected approval kind {kind}"),
        };
        assert_eq!(pending["approval_request_id"], id);
        let mut decision = args.to_vec();
        decision.push("approve-once");
        let approved = self.dev(&format!("decide-empty-sum-{kind}"), reproduce, &decision);
        assert_eq!(approved["status"], "approved");
        assert_eq!(approved["scope"], "once");
        assert_eq!(approved["approval_request_id"], id);
    }

    fn build_dir(&self, hash: &str) -> PathBuf {
        self.config
            .data_root
            .join(".steerbox")
            .join(format!("build-{}", hash.strip_prefix("sha256:").unwrap()))
    }

    fn check_build(&self, built: &Value, key: &str, hash: &str) {
        let dir = self.build_dir(hash);
        let bytes = fs::read(dir.join("built.json")).unwrap();
        assert_eq!(built, &serde_json::from_slice::<Value>(&bytes).unwrap());
        assert_eq!(built["status"], "built");
        assert_eq!(built["verification_key"], key);
        assert_eq!(built["build_intent_sha256"], hash);
        assert_eq!(
            digest(&serde_json::to_vec(&built["build_intent"]).unwrap()),
            hash
        );
        assert_eq!(built["tests_authorized"], false);
        assert_eq!(built["tests_run"], false);
        assert!(!dir.join("test").exists());
        for role in ["checks", "probe"] {
            let bytes = fs::read(dir.join(role).join("program")).unwrap();
            assert!(!bytes.is_empty());
            assert_eq!(built["artifacts"][role]["sha256"], digest(&bytes));
        }
    }

    fn reproduce(&self) -> String {
        let preview = self.dev("preflight-empty-sum", true, &[]);
        let hash = preview["build_intent_sha256"].as_str().unwrap();
        assert_eq!(preview["build_intent"]["source_sha256"], ORIGINAL);
        let begin = self.dev("begin-empty-sum-reproduction", false, &[hash]);
        assert_eq!(begin["status"], "started");
        self.approve("build", true, &[BEFORE, hash]);
        let built = self.dev("build-empty-sum", true, &[BEFORE, hash]);
        self.check_build(&built, BEFORE, hash);
        let ready = self.dev("preflight-empty-sum-test", true, &[BEFORE, hash]);
        let test = ready["test_intent_sha256"].as_str().unwrap();
        self.approve("test", true, &[BEFORE, test]);
        let failed = self.dev("test-empty-sum", true, &[BEFORE, test]);
        let bytes = fs::read(self.build_dir(hash).join("test/tested.json")).unwrap();
        assert_eq!(failed, serde_json::from_slice::<Value>(&bytes).unwrap());
        assert_eq!(failed["test_intent"], ready["test_intent"]);
        assert_eq!(failed["test_intent_sha256"], test);
        assert_eq!(failed["tests_run"], true);
        assert_eq!(failed["verdict"], "failed");
        assert_eq!(failed["test_exit"], 101);
        assert_eq!(failed["incomplete_reason"], "functional_test_failed");
        let probes = failed["result"]["probes"].as_array().unwrap();
        assert_eq!(probes.len(), 5);
        assert_eq!(probes[0]["case"], "empty");
        assert_eq!(probes[0]["exit"], 42);
        assert!(probes[1..].iter().all(|p| p["exit"] == 0));
        let inspection = self.dev("inspect-empty-sum", true, &[BEFORE, hash]);
        assert_eq!(inspection["defect_reproduced"], true);
        assert_eq!(inspection["receipt_sha256"], digest(&bytes));
        let recorded = self.dev("record-empty-sum-failure", false, &[BEFORE, hash]);
        assert_eq!(recorded["failure_sequence"], 5);
        assert_eq!(recorded["repair_authorized"], false);
        hash.to_owned()
    }
}

fn fixture_tariff() -> CallReservation {
    CallReservation {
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
    }
}

fn invoke_once(f: &Joint, build: &str, root: &str) -> String {
    let quote = f.config.data_root.join("quote.json");
    fs::write(&quote, serde_json::to_vec(&fixture_tariff()).unwrap()).unwrap();
    let price = quote.to_str().unwrap();
    let quoted = f.dev("quote-empty-sum-repair", false, &[BEFORE, build, price]);
    assert_eq!(quoted["status"], "quoted");
    let preview = &quoted["preview"];
    assert_eq!(preview["reserved_nusd"], 16384);
    assert_eq!(preview["send_authorized"], false);
    let review = preview["review_sha256"].as_str().unwrap();
    let claim = preview["claim_intent_sha256"].as_str().unwrap();
    let reserved = f.dev(
        "reserve-empty-sum-repair",
        false,
        &[BEFORE, build, price, review],
    );
    assert_eq!(reserved["status"], "reserved");
    assert_eq!(&reserved["preview"], preview);
    let preflight = f.dev("preflight-empty-sum-repair", false, &[BEFORE, build, claim]);
    assert_eq!(&preflight, preview);
    f.approve("disclosure", false, &[BEFORE, build, review]);

    let call = format!("call-{root}-repair-step-1");
    let fee = RepairFeeOnce {
        review_sha256: review.into(),
        model_call_id: call.clone(),
        tariff: fixture_tariff(),
        local_limit_nusd: 16384,
        accept_unverified_input: true,
    };
    let relay = Relay {
        case: "ok",
        calls: AtomicUsize::new(0),
        hash: preview["input_hash"].as_str().unwrap().into(),
        config: &f.config,
    };
    // Keep the real locked preview, charge and single-use start. Never construct
    // an HTTP transport or resolve a credential, even on error.
    let pending = with_preview(
        &f.config.config_path(),
        TASK,
        f.work.path(),
        BEFORE,
        build,
        Some(claim),
        |intent, ledger, reviewed| {
            assert_eq!(&reviewed.report, preview);
            assert!(reviewed.request.auth_ref.is_none());
            let output = ProposalDestination::prepare(
                f.proposal.path(),
                f.work.path(),
                &reviewed.config.data_root,
            )
            .ok()?;
            begin_with_wire(
                intent,
                ledger,
                reviewed,
                fee,
                f.work.path(),
                output,
                |request, fee, protocol| {
                    assert_eq!(protocol, "openai-compatible-chat");
                    request.config.freeze_repair(
                        &fee.tariff.identity.model_id,
                        request.request.clone(),
                        fee.tariff.max_output_tokens.try_into().ok()?,
                        &relay,
                        &relay,
                    )
                },
            )
        },
    )
    .expect("fresh repair start");
    assert_eq!(relay.calls.load(Ordering::SeqCst), 0);
    let result = pending
        .execute(f.work.path())
        .expect("single repair outcome");
    assert_eq!(relay.calls.load(Ordering::SeqCst), 1);
    assert_eq!(result["start_sequence"], 8);
    assert_eq!(result["terminal_sequence"], 9);
    assert_eq!(result["settlement_sequence"], 10);
    assert_eq!(result["local_charge_nusd"], 270);
    assert_eq!(result["cache_estimated"], true);
    assert_eq!(result["actual_cost"], "unknown");
    assert_eq!(result["source_published"], false);
    let artifact = digest(&fs::read(f.proposal.path().join("proposal.json")).unwrap());
    assert_eq!(result["proposal_sha256"], artifact);
    let store = ModelCallStore::open(f.config.model_calls_path()).unwrap();
    let calls = store.read_all().unwrap();
    assert_eq!(calls.len(), 1);
    assert!(store.read_failures().unwrap().is_empty());
    let row = &calls[0];
    assert_eq!(row.model_call_id, call);
    assert_eq!(row.task_run_id, root);
    assert_eq!(row.input_context_hash, relay.hash);
    assert_eq!(row.output_artifact_ref, artifact);
    assert_eq!(row.input_tokens, Some(50));
    assert_eq!(row.output_tokens, Some(30));
    assert_eq!(row.cache_read_tokens, Some(20));
    assert_eq!(row.cache_write_tokens, None);
    assert_eq!(row.reasoning_tokens, Some(7));
    assert_eq!(row.reported_total_tokens, Some(80));
    assert_eq!(row.estimated_cost, None);
    review.to_owned()
}

fn check_history(
    config: &RuntimeConfig,
    root: &str,
    hash: &str,
) -> BTreeMap<String, ApprovalRecord> {
    let events = EventLog::read_existing(config.events_path()).unwrap();
    assert_eq!(events.len(), 20);
    for (index, kind) in [
        (5, "attempt_started"),
        (6, "task_run_model_step_consumed"),
        (7, "model_call_started"),
        (8, "model_call_completed"),
        (9, "task_run_model_settled"),
        (10, "loop_started"),
        (18, "loop_completed"),
        (19, "task_run_repair_build_started"),
    ] {
        assert_eq!(events[index].event_type, kind);
    }
    let state = StateStore::rebuild(&events).unwrap();
    let run = state.task_run(root).unwrap();
    assert_eq!(run.status, crate::domain::TaskRunStatus::Running);
    assert_eq!(run.attempts.len(), 2);
    assert_eq!(run.budget.model_calls_used, 1);
    assert_eq!(run.budget.steps_used, 3);
    assert_eq!(run.budget.tool_calls_used, 2);
    assert_eq!(
        run.reported_token_budget().unwrap().known_total_tokens(),
        80
    );
    assert_eq!(run.repair_publication().unwrap().sequence, 11);
    let start = run.repair_build().unwrap();
    assert_eq!(start.sequence, 20);
    assert_eq!(start.verification_key, AFTER);
    assert_eq!(start.build_intent_sha256, hash);
    let grants = consumed_grants(config);
    assert_eq!(grants.len(), 5);
    grants
}

fn consumed_grants(config: &RuntimeConfig) -> BTreeMap<String, ApprovalRecord> {
    let mut grants = BTreeMap::new();
    for grant in ApprovalStore::inspect(config.approvals_path()).unwrap() {
        assert_eq!(grant.status, ApprovalStatus::Consumed);
        assert_eq!(grant.scope, Some(ApprovalScope::Once));
        let id = grant.request.request_id.clone();
        assert!(grants.insert(id, grant).is_none());
    }
    grants
}

fn check_repaired_suite(tested: &Value, ready: &Value, dir: &Path) {
    let receipt = fs::read(dir.join("test/tested.json")).unwrap();
    assert_eq!(tested, &serde_json::from_slice::<Value>(&receipt).unwrap());
    assert_eq!(tested["schema"], "empty-sum-v1:test-run:1");
    assert_eq!(tested["status"], "tested");
    assert_eq!(tested["tests_run"], true);
    assert_eq!(tested["test_intent"], ready["test_intent"]);
    assert_eq!(tested["test_intent_sha256"], ready["test_intent_sha256"]);
    assert_eq!(
        tested["approval_request_id"],
        format!("verify-{AFTER}:test:approval")
    );
    for row in [tested, &tested["result"]] {
        assert_eq!(row["verdict"], "passed");
        assert_eq!(row["test_exit"], 0);
    }
    let mut probes = Vec::new();
    let mut suite = String::new();
    for (case, argv, stdout) in [
        ("empty", vec![], "0\n"),
        ("singleton", vec!["7"], "7\n"),
        ("mixed_signs", vec!["2147483647", "5", "-2"], "2147483650\n"),
        ("negatives", vec!["-7", "-2"], "-9\n"),
        ("nonempty_zero", vec!["-9", "9"], "0\n"),
    ] {
        suite.push_str(&format!(
            "{case} exit=0 verdict=passed argv={}\n",
            argv.join(" ")
        ));
        probes.push(json!({
            "case":case, "exit":0, "argv":argv, "stdout_sha256":digest(stdout.as_bytes())
        }));
    }
    assert_eq!(tested["result"]["probes"], json!(probes));
    assert_eq!(tested["result"]["suite_sha256"], digest(suite.as_bytes()));
}

fn check_approvals(
    f: &Joint,
    events: &[EventEnvelope],
    original: &str,
    repaired: &str,
    previous: &BTreeMap<String, ApprovalRecord>,
) {
    // Use the CLI hashes only to locate receipts. Recompute each capability
    // from the persisted intent or the inputs to its canonical digest.
    let read = |dir: &Path, name: &str| -> Value {
        serde_json::from_slice(&fs::read(dir.join(name)).unwrap()).unwrap()
    };
    let hash = |value: &Value| digest(&serde_json::to_vec(value).unwrap());
    let before = f.build_dir(original);
    let after = f.build_dir(repaired);
    let built = read(&after, "built.json");
    let tested = read(&after, "test/tested.json");
    let original_build = hash(&read(&before, "built.json")["build_intent"]);
    let original_test = hash(&read(&before, "test/tested.json")["test_intent"]);
    let repair_build = hash(&built["build_intent"]);
    let repair_test = hash(&tested["test_intent"]);
    assert_eq!(original_build, original);
    assert_eq!(repair_build, repaired);
    let root = format!("p13-{}", original_build.strip_prefix("sha256:").unwrap());
    let mut preview = events[6].payload["repair_dispatch"]["preview"].clone();
    let recorded = preview
        .as_object_mut()
        .unwrap()
        .remove("review_sha256")
        .unwrap();
    let review = hash(&preview);
    assert_eq!(recorded, review);
    let proposal = digest(&fs::read(f.proposal.path().join("proposal.json")).unwrap());
    let publication = hash(&json!([
        "empty-sum-v1:publication:1",
        f.config.project_ref,
        root,
        format!("{root}:attempt:2"),
        events[0].payload["workspace_ref"],
        events[5].payload["repair_claim"]["intent_sha256"],
        format!("call-{root}-repair-step-1"),
        10,
        review,
        proposal,
        TARGET,
        ORIGINAL,
        CANDIDATE,
    ]));
    let test_id = format!("verify-{AFTER}:test:approval");
    let expected = [
        (
            format!("verify-{BEFORE}:build:approval"),
            format!("empty-sum-reproduce-build-v1:{original_build}"),
        ),
        (
            format!("verify-{BEFORE}:test:approval"),
            format!("empty-sum-reproduce-test-v1:{original_test}"),
        ),
        (
            format!("disclose-{root}:model:approval"),
            format!("empty-sum-repair-disclosure-v1:{review}"),
        ),
        (
            format!("publish-{root}:source:approval"),
            format!("empty-sum-repair-publication-v1:{publication}"),
        ),
        (
            format!("verify-{AFTER}:build:approval"),
            format!("empty-sum-recheck-build-v1:{repair_build}"),
        ),
        (
            test_id.clone(),
            format!("empty-sum-recheck-test-v1:{repair_test}"),
        ),
    ];
    let mut grants = consumed_grants(&f.config);
    assert_eq!(grants.len(), expected.len());
    for (id, capability) in expected {
        assert_eq!(grants[&id].request.capability, capability, "{id}");
    }
    let grant = grants.remove(&test_id).unwrap();
    assert_eq!(&grants, previous);

    let start = &events[20];
    let plan = read(&after, "test/planned.json");
    let started = read(&after, "test/started.json");
    for row in [&plan, &started, &tested] {
        assert_eq!(row["approval_request_id"], test_id);
        assert_eq!(row["test_intent_sha256"], repair_test);
        assert_eq!(row["planned_at"], plan["planned_at"]);
    }
    assert_eq!(tested["started_at"], started["started_at"]);
    let time = |s: &str| s.parse::<DateTime<Utc>>().unwrap();
    let launched = time(started["started_at"].as_str().unwrap());
    let times = [
        time(built["completed_at"].as_str().unwrap()),
        grant.request.created_at,
        grant.resolved_at.unwrap(),
        time(&start.occurred_at),
        time(&start.recorded_at),
        time(plan["planned_at"].as_str().unwrap()),
        launched,
        time(tested["completed_at"].as_str().unwrap()),
    ];
    assert!(times.is_sorted(), "repair test chronology: {times:?}");
    assert!(launched < grant.request.expires_at);
}

fn check_restart(
    f: &Joint,
    root: &str,
    prior: &[EventEnvelope],
    events: &[EventEnvelope],
    test: &Value,
    hash: &str,
) {
    let config = &f.config;
    assert_eq!(&events[..20], prior);
    let start = &events[20];
    let id = format!("verify-{AFTER}:test:approval");
    assert_eq!(start.event_type, "task_run_repair_test_started");
    assert_eq!(start.event_id, format!("{root}:repair:test_started"));
    assert_eq!(start.sequence_no, Some(21));
    assert_eq!(start.aggregate_type, "task_run");
    assert_eq!(start.aggregate_id, root);
    assert_eq!(start.correlation_id, root);
    assert_eq!(start.task_run_id.as_deref(), Some(root));
    assert_eq!(start.project_id.as_ref(), Some(&config.project_ref));
    assert_eq!(start.task_id.as_deref(), Some(TASK));
    assert_eq!(start.attempt_id.as_deref(), test["attempt_id"].as_str());
    assert_eq!(
        start.payload,
        json!({
            "schema":"empty-sum-v1:repair-test-start:1",
            "build_start_sequence":20, "build_intent_sha256":test["build_intent_sha256"],
            "test_intent_sha256":hash, "publication_sha256":test["publication_sha256"],
            "verification_key":AFTER, "approval_request_id":id
        })
    );

    // Rebuild the stale publication projection in a fresh process, with no execution.
    let output = cli(&f.bin, f.work.path())
        .args(["recovery", "rebuild-state"])
        .arg(config.config_path())
        .arg("--apply")
        .output()
        .unwrap();
    assert!(output.status.success() && output.stderr.is_empty());
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        json!({"status":"rebuilt","execution_resumed":false})
    );
    assert_eq!(
        EventLog::read_existing(config.events_path()).unwrap(),
        events
    );
    let persisted = StateStore::load(config.state_path()).unwrap();
    assert_eq!(persisted, StateStore::rebuild(events).unwrap());
    let run = persisted.task_run(root).unwrap();
    let before = StateStore::rebuild(prior).unwrap();
    let previous = before.task_run(root).unwrap();
    assert_eq!(run.object_version, previous.object_version + 1);
    assert_eq!(run.heartbeat_at.as_ref(), Some(&start.occurred_at));
    assert_eq!(run.status, crate::domain::TaskRunStatus::Running);
    assert_eq!(run.current_attempt_id, start.attempt_id);
    assert_eq!(run.repair_claim(), previous.repair_claim());
    assert_eq!(run.repair_settlement(), previous.repair_settlement());
    assert_eq!(run.repair_publication(), previous.repair_publication());
    assert_eq!(run.repair_build(), previous.repair_build());
    let started = run.repair_test().unwrap();
    assert_eq!(started.sequence, 21);
    assert_eq!(started.test_intent_sha256, hash);
    assert_eq!(run.budget.steps_used, 4);
    assert_eq!(run.budget.tool_calls_used, 3);
    assert_eq!(run.budget.model_calls_used, 1);
    assert_eq!(run.budget.attempts_used, 2);
    assert_eq!(
        run.reported_token_budget().unwrap().known_total_tokens(),
        80
    );
}

#[test]
#[ignore = "requires explicit approval for two isolated builds and two isolated test suites"]
fn offline_repair_through_recheck_test_once() {
    let f = Joint::new();
    let original = f.reproduce();
    let root = format!("p13-{}", original.strip_prefix("sha256:").unwrap());
    let review = invoke_once(&f, &original, &root);
    let directory = f.proposal.path().to_str().unwrap();
    let mut args = vec![BEFORE, original.as_str(), review.as_str(), directory];
    let inspected = f.dev("inspect-empty-sum-repair", false, &args);
    assert_eq!(inspected["status"], "matched");
    assert_eq!(inspected["actual_cost"], "unknown");
    assert_eq!(inspected["publication_authorized"], false);
    assert_eq!(inspected["before_sha256"], ORIGINAL);
    assert_eq!(inspected["after_sha256"], CANDIDATE);
    let publication = inspected["publication_sha256"].as_str().unwrap();
    args.push(publication);
    f.approve("publication", false, &args);
    let source = f.work.path().join(TARGET);
    assert_eq!(digest(&fs::read(&source).unwrap()), ORIGINAL);
    let written = f.dev("publish-empty-sum-repair", false, &args);
    assert_eq!(written["publication_sha256"], publication);
    assert_eq!(written["state_projection"], "updated");
    assert_eq!(written["tests_run"], false);
    assert_eq!(digest(&fs::read(&source).unwrap()), CANDIDATE);

    let plan = f.dev("preflight-empty-sum-recheck", false, &args);
    let intent = &plan["build_intent"];
    assert_eq!(intent["task_run_id"], root);
    assert_eq!(intent["attempt_id"], format!("{root}:attempt:2"));
    assert_eq!(intent["original_build_sha256"], original);
    assert_eq!(intent["publication_sha256"], publication);
    assert_eq!(intent["proposal_sha256"], inspected["proposal_sha256"]);
    assert_eq!(intent["after_sha256"], CANDIDATE);
    assert_eq!(intent["completion_sequence"], 19);
    assert_eq!(intent["artifact_policy"], "local_build_receipt");
    let hash = plan["build_intent_sha256"].as_str().unwrap();
    assert_eq!(hash, digest(&serde_json::to_vec(intent).unwrap()));
    assert_ne!(hash, original);
    args.extend([AFTER, hash]);
    f.approve("recheck-build", false, &args);
    let built = f.dev("build-empty-sum-recheck", false, &args);
    f.check_build(&built, AFTER, hash);
    assert_eq!(&built["build_intent"], intent);

    // A read-only review must leave the build and its approval history intact.
    let snapshot = || {
        [
            f.config.events_path(),
            f.config.approvals_path(),
            f.config.model_calls_path(),
            f.config.state_path(),
        ]
        .map(|path| digest(&fs::read(path).unwrap()))
    };
    let before = snapshot();
    let ready = f.dev("preflight-empty-sum-recheck-test", false, &args);
    assert_eq!(snapshot(), before);
    assert_eq!(ready["status"], "ready_for_test_approval");
    assert_eq!(ready["tests_run"], false);
    let test = &ready["test_intent"];
    assert_eq!(test["schema"], "empty-sum-v1:repair-test:1");
    for field in [
        "task_run_id",
        "attempt_id",
        "publication_sha256",
        "artifact_policy",
    ] {
        assert_eq!(test[field], intent[field]);
    }
    assert_eq!(test["verification_key"], AFTER);
    assert_eq!(test["build_start_sequence"], 20);
    assert_eq!(test["build_intent_sha256"], hash);
    assert_eq!(
        test["build_approval_request_id"],
        built["approval_request_id"]
    );
    assert_eq!(test["artifacts"], built["artifacts"]);
    let dir = f.build_dir(hash);
    for stage in ["planned", "started", "built"] {
        let bytes = fs::read(dir.join(format!("{stage}.json"))).unwrap();
        assert_eq!(test[format!("{stage}_sha256")], digest(&bytes));
    }
    assert_eq!(
        ready["test_intent_sha256"],
        digest(&serde_json::to_vec(test).unwrap())
    );
    assert!(!dir.join("test").exists());
    let prior_grants = check_history(&f.config, &root, hash);
    let prior = EventLog::read_existing(f.config.events_path()).unwrap();
    let test_hash = ready["test_intent_sha256"].as_str().unwrap();
    let mut approved_args = args.clone();
    approved_args.push(test_hash);
    f.approve("recheck-test", false, &approved_args);
    assert_eq!(
        EventLog::read_existing(f.config.events_path()).unwrap(),
        prior
    );
    assert!(!dir.join("test").exists());
    let tested = f.dev("test-empty-sum-recheck", false, &approved_args);
    check_repaired_suite(&tested, &ready, &dir);
    let events = EventLog::read_existing(f.config.events_path()).unwrap();
    assert_eq!(events.len(), 21);
    check_approvals(&f, &events, &original, hash, &prior_grants);
    check_restart(&f, &root, &prior, &events, test, test_hash);

    // Inspect both actual receipts after reopening the state in a new process.
    let trees = || [&f._project, &f.work, &f.proposal].map(|root| snapshot_tree(root.path()));
    let untouched = trees();
    let verification = f.dev("inspect-empty-sum-recheck", false, &approved_args);
    assert_eq!(trees(), untouched);
    assert_eq!(verification["schema"], "empty-sum-v1:repair-verification:1");
    assert_eq!(verification["status"], "repair_verified");
    assert_eq!(verification["baseline_kind"], "pre_publication_failure");
    assert_eq!(verification["task_run_id"], root);
    assert_eq!(verification["attempt_id"], format!("{root}:attempt:2"));
    assert_eq!(verification["failure_sequence"], 5);
    assert_eq!(verification["test_start_sequence"], 21);
    assert_eq!(verification["publication_sha256"], publication);
    assert_eq!(verification["task_closed"], false);
    assert_eq!(verification["terminal_prefix"], "none");
    let original_dir = f.build_dir(&original);
    let originals = fs::read(original_dir.join("test/tested.json")).unwrap();
    let repaired = fs::read(dir.join("test/tested.json")).unwrap();
    let original_receipt: Value = serde_json::from_slice(&originals).unwrap();
    let repaired_receipt: Value = serde_json::from_slice(&repaired).unwrap();
    for (row, build_hash, build_dir, receipt, bytes, source_hash, verdict, exit) in [
        (
            &verification["before"],
            original.as_str(),
            &original_dir,
            &original_receipt,
            &originals,
            ORIGINAL,
            "failed",
            101,
        ),
        (
            &verification["after"],
            hash,
            &dir,
            &repaired_receipt,
            &repaired,
            CANDIDATE,
            "passed",
            0,
        ),
    ] {
        let build_bytes = fs::read(build_dir.join("built.json")).unwrap();
        let build_receipt: Value = serde_json::from_slice(&build_bytes).unwrap();
        let test_intent = &receipt["test_intent"];
        assert_eq!(row["project_id"], f.config.project_ref);
        assert_eq!(row["publication_task_run_id"], root);
        assert_eq!(
            row["workspace_root_hash"],
            events[0].payload["workspace_ref"]
        );
        assert_eq!(row["source_sha256"], source_hash);
        assert_eq!(row["build_intent_sha256"], build_hash);
        assert_eq!(row["build_receipt_sha256"], digest(&build_bytes));
        assert_eq!(row["build_receipt_sha256"], test_intent["built_sha256"]);
        assert_eq!(
            row["artifact_sha256"],
            digest(&serde_json::to_vec(&build_receipt["artifacts"]).unwrap())
        );
        assert_eq!(test_intent["artifacts"], build_receipt["artifacts"]);
        assert_eq!(
            row["test_intent_sha256"],
            digest(&serde_json::to_vec(test_intent).unwrap())
        );
        assert_eq!(row["test_intent_sha256"], receipt["test_intent_sha256"]);
        assert_eq!(row["test_receipt_sha256"], digest(bytes));
        assert_eq!(row["oracle_sha256"], test_intent["oracle_sha256"]);
        let definition = json!({
            "schema":"empty-sum-v1:definition:1",
            "fixed_inputs":build_receipt["build_intent"]["fixed_inputs"],
            "probe":build_receipt["build_intent"]["recipe"]["probe"],
            "results":test_intent["results_sha256"],
            "executor":test_intent["executor_sha256"]
        });
        assert_eq!(
            row["test_definition_sha256"],
            digest(&serde_json::to_vec(&definition).unwrap())
        );
        let probes: Vec<Value> = receipt["result"]["probes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|probe| json!({"case":probe["case"],"argv":probe["argv"]}))
            .collect();
        let inputs = json!({
            "schema":"empty-sum-v1:inputs:1",
            "checks_argv":["--test-threads=1"], "probes":probes
        });
        assert_eq!(
            row["test_input_sha256"],
            digest(&serde_json::to_vec(&inputs).unwrap())
        );
        assert_eq!(row["verdict"], verdict);
        assert_eq!(row["test_exit"], exit);
        for field in ["started_at", "completed_at"] {
            let from_report = row[field]
                .as_str()
                .unwrap()
                .parse::<DateTime<Utc>>()
                .unwrap();
            let from_receipt = receipt[field]
                .as_str()
                .unwrap()
                .parse::<DateTime<Utc>>()
                .unwrap();
            assert_eq!(from_report, from_receipt);
        }
    }
    for field in [
        "test_definition_sha256",
        "test_input_sha256",
        "oracle_sha256",
    ] {
        assert_eq!(verification["before"][field], verification["after"][field]);
    }
    for field in [
        "source_sha256",
        "build_intent_sha256",
        "build_receipt_sha256",
        "artifact_sha256",
        "test_intent_sha256",
        "test_receipt_sha256",
    ] {
        assert_ne!(verification["before"][field], verification["after"][field]);
    }
    let mut wrong = approved_args.clone();
    *wrong.last_mut().unwrap() = ORIGINAL;
    let refused_inspection = cli(&f.bin, f.work.path())
        .args(["dev", "inspect-empty-sum-recheck"])
        .arg(f.config.config_path())
        .arg(TASK)
        .arg(f.work.path())
        .args(&wrong)
        .output()
        .unwrap();
    assert_eq!(refused_inspection.status.code(), Some(1));
    assert!(refused_inspection.stdout.is_empty());
    assert_eq!(
        refused_inspection.stderr.as_slice(),
        b"steerbox: fixed recheck verification unavailable\n"
    );
    assert_eq!(trees(), untouched);

    // Probe the fence only through a read-only command. Never reissue a test.
    let after = snapshot();
    let refused = cli(&f.bin, f.work.path())
        .args(["dev", "preflight-empty-sum-recheck-test"])
        .arg(f.config.config_path())
        .arg(TASK)
        .arg(f.work.path())
        .args(&args)
        .output()
        .unwrap();
    assert_eq!(refused.status.code(), Some(1));
    assert!(refused.stdout.is_empty());
    assert_eq!(
        refused.stderr.as_slice(),
        b"steerbox: fixed recheck test evidence unavailable\n"
    );
    assert_eq!(snapshot(), after);
    check_repaired_suite(&tested, &ready, &dir);
    assert_eq!(digest(&fs::read(source).unwrap()), CANDIDATE);
    assert!(fs::read(f.work.path().join("src/lib.rs")).unwrap() == LIB);
    assert!(fs::read(f.work.path().join("checks.rs")).unwrap() == CHECKS_BYTES);

    let pre_events = EventLog::read_existing(f.config.events_path()).unwrap();
    assert_eq!(pre_events.len(), 21);
    let pre_state = StateStore::rebuild(&pre_events).unwrap();
    let pre_run = pre_state.task_run(&root).unwrap();
    let pre_model_digest = digest(&fs::read(f.config.model_calls_path()).unwrap());
    let pre_approval_digest = digest(&fs::read(f.config.approvals_path()).unwrap());
    let pre_proposal = snapshot_tree(f.proposal.path());

    // A pending human veto must win over the closure attempt.
    let commands_before = fs::read(f.config.commands_path()).ok();
    let command = UserCommand::new(
        "close-veto",
        "operator",
        &f.config.project_ref,
        "goal",
        &root,
        &root,
        CommandKind::Pause,
        "close-veto",
        json!({}),
    )
    .unwrap();
    UserCommandInbox::open(f.config.commands_path())
        .submit(command)
        .unwrap();
    let vetoed_close = cli(&f.bin, f.work.path())
        .args(["dev", "close-empty-sum-recheck"])
        .arg(f.config.config_path())
        .arg(TASK)
        .arg(f.work.path())
        .args(&approved_args)
        .output()
        .unwrap();
    assert_eq!(vetoed_close.status.code(), Some(1));
    assert!(vetoed_close.stdout.is_empty());
    assert_eq!(
        EventLog::read_existing(f.config.events_path())
            .unwrap()
            .len(),
        21
    );
    assert!(commands_before.is_none());
    match commands_before {
        Some(bytes) => fs::write(f.config.commands_path(), bytes).unwrap(),
        None => fs::remove_file(f.config.commands_path()).unwrap(),
    }

    // A held approval lock must fail closed before any terminal append.
    let mut approval_lock_name = f
        .config
        .approvals_path()
        .file_name()
        .unwrap()
        .to_os_string();
    approval_lock_name.push(".lock");
    let approval_lock_path = f
        .config
        .approvals_path()
        .parent()
        .unwrap()
        .join(approval_lock_name);
    let approval_lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .open(&approval_lock_path)
        .unwrap();
    approval_lock.try_lock().unwrap();
    let approval_locked_close = cli(&f.bin, f.work.path())
        .args(["dev", "close-empty-sum-recheck"])
        .arg(f.config.config_path())
        .arg(TASK)
        .arg(f.work.path())
        .args(&approved_args)
        .output()
        .unwrap();
    assert_eq!(approval_locked_close.status.code(), Some(1));
    assert!(approval_locked_close.stdout.is_empty());
    assert_eq!(
        EventLog::read_existing(f.config.events_path())
            .unwrap()
            .len(),
        21
    );
    approval_lock.unlock().unwrap();

    // A held command history lock must fail closed before any terminal append.
    fs::write(f.config.commands_path(), b"").unwrap();
    let command_lock = std::fs::File::open(f.config.commands_path()).unwrap();
    command_lock.try_lock().unwrap();
    let command_locked_close = cli(&f.bin, f.work.path())
        .args(["dev", "close-empty-sum-recheck"])
        .arg(f.config.config_path())
        .arg(TASK)
        .arg(f.work.path())
        .args(&approved_args)
        .output()
        .unwrap();
    assert_eq!(command_locked_close.status.code(), Some(1));
    assert!(command_locked_close.stdout.is_empty());
    assert_eq!(
        EventLog::read_existing(f.config.events_path())
            .unwrap()
            .len(),
        21
    );
    command_lock.unlock().unwrap();
    fs::remove_file(f.config.commands_path()).unwrap();

    // A held model-call append lock must fail closed before any terminal append.
    let model_lock_path =
        crate::model_call_store::ModelCallStore::storage_paths_for(f.config.model_calls_path())[2]
            .clone();
    let model_lock = std::fs::File::open(&model_lock_path).unwrap();
    model_lock.try_lock().unwrap();
    let locked_close = cli(&f.bin, f.work.path())
        .args(["dev", "close-empty-sum-recheck"])
        .arg(f.config.config_path())
        .arg(TASK)
        .arg(f.work.path())
        .args(&approved_args)
        .output()
        .unwrap();
    assert_eq!(locked_close.status.code(), Some(1));
    assert!(locked_close.stdout.is_empty());
    assert_eq!(
        EventLog::read_existing(f.config.events_path())
            .unwrap()
            .len(),
        21
    );
    model_lock.unlock().unwrap();

    let closed = f.dev("close-empty-sum-recheck", false, &approved_args);
    assert_eq!(closed["schema"], "empty-sum-v1:repair-closure:1");
    assert_eq!(closed["status"], "closed");
    assert_eq!(closed["task_run_id"], root);
    assert_eq!(closed["attempt_id"], format!("{root}:attempt:2"));
    assert_eq!(closed["repair_verified_sequence"], 22);
    assert_eq!(closed["attempt_finished_sequence"], 23);
    assert_eq!(closed["task_run_succeeded_sequence"], 24);
    assert_eq!(closed["task_closed"], true);
    assert_eq!(closed["actual_cost"], "unknown");
    assert_eq!(
        closed["local_settlement_nusd"],
        pre_run.repair_settlement().unwrap().local_charge_nusd
    );
    assert_eq!(closed["state_projection"], "updated");
    let events = EventLog::read_existing(f.config.events_path()).unwrap();
    assert_eq!(events.len(), 24);
    let before_inspection = fs::read(f.config.events_path()).unwrap();
    let closed_inspection = f.dev("inspect-empty-sum-recheck", false, &approved_args);
    assert_eq!(
        closed_inspection["schema"],
        "empty-sum-v1:repair-verification:1"
    );
    assert_eq!(closed_inspection["status"], "repair_verified");
    assert_eq!(closed_inspection["task_closed"], false);
    assert_eq!(closed_inspection["terminal_prefix"], "closed");
    assert_eq!(fs::read(f.config.events_path()).unwrap(), before_inspection);
    assert_eq!(events[21].event_type, "task_run_repair_verified");
    assert_eq!(events[21].event_id, format!("{root}:repair:verified"));
    assert_eq!(events[22].event_type, "attempt_finished");
    assert_eq!(
        events[22].event_id,
        format!("{root}:repair:attempt_finished")
    );
    assert_eq!(events[23].event_type, "task_run_succeeded");
    assert_eq!(
        events[23].event_id,
        format!("{root}:repair:task_run_succeeded")
    );
    assert_eq!(
        events[22].payload["verification_status"],
        "empty-sum-v1:repair-verified:1"
    );
    let state = StateStore::rebuild(&events).unwrap();
    let run = state.task_run(&root).unwrap();
    assert_eq!(run.status, crate::domain::TaskRunStatus::Succeeded);
    assert_eq!(run.finished_at.is_some(), true);
    assert_eq!(run.repair_verified().unwrap().sequence, 22);
    assert_eq!(run.attempts.len(), 2);
    assert_eq!(run.attempts[0].status, crate::domain::AttemptStatus::Failed);
    assert_eq!(
        run.attempts[1].status,
        crate::domain::AttemptStatus::Succeeded
    );
    assert_eq!(run.budget, pre_run.budget);
    assert_eq!(
        run.reported_token_budget().unwrap().known_total_tokens(),
        80
    );
    let evidence_only = StateStore::rebuild(&events[..22]).unwrap();
    let evidence_run = evidence_only.task_run(&root).unwrap();
    assert_eq!(evidence_run.status, crate::domain::TaskRunStatus::Running);
    assert!(evidence_run.finished_at.is_none());
    assert_eq!(evidence_run.repair_verified().unwrap().sequence, 22);
    assert_eq!(
        evidence_run.attempts[1].status,
        crate::domain::AttemptStatus::Running
    );
    assert_eq!(evidence_run.budget, pre_run.budget);
    let attempt_finished = StateStore::rebuild(&events[..23]).unwrap();
    let attempt_run = attempt_finished.task_run(&root).unwrap();
    assert_eq!(attempt_run.status, crate::domain::TaskRunStatus::Running);
    assert!(attempt_run.finished_at.is_none());
    assert_eq!(
        attempt_run.attempts[1].status,
        crate::domain::AttemptStatus::Succeeded
    );
    let mut wrong_correlation = events.clone();
    wrong_correlation[21].correlation_id = "other".into();
    assert!(StateStore::rebuild(&wrong_correlation).is_err());
    let mut wrong_loop = events.clone();
    wrong_loop[21].loop_run_id = Some("other".into());
    assert!(StateStore::rebuild(&wrong_loop).is_err());
    let mut missing_sequence = events.clone();
    missing_sequence[22].sequence_no = None;
    assert!(StateStore::rebuild(&missing_sequence).is_err());
    let mut missing_finish_sequence = events.clone();
    missing_finish_sequence[22].sequence_no = Some(22);
    assert!(StateStore::rebuild(&missing_finish_sequence).is_err());
    assert_eq!(StateStore::load(f.config.state_path()).unwrap(), state);
    assert_eq!(
        digest(&fs::read(f.config.model_calls_path()).unwrap()),
        pre_model_digest
    );
    assert_eq!(
        digest(&fs::read(f.config.approvals_path()).unwrap()),
        pre_approval_digest
    );
    assert_eq!(snapshot_tree(f.proposal.path()), pre_proposal);

    let refused_close = cli(&f.bin, f.work.path())
        .args(["dev", "close-empty-sum-recheck"])
        .arg(f.config.config_path())
        .arg(TASK)
        .arg(f.work.path())
        .args(&approved_args)
        .output()
        .unwrap();
    assert_eq!(refused_close.status.code(), Some(1));
    assert!(refused_close.stdout.is_empty());
    assert_eq!(
        refused_close.stderr.as_slice(),
        b"steerbox: fixed recheck closure unavailable; inspect persisted history before retrying\n"
    );
    assert_eq!(
        EventLog::read_existing(f.config.events_path())
            .unwrap()
            .len(),
        24
    );
}
