#![cfg(unix)]

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use steerbox::agent_watch::AgentWatch;
use steerbox::agent_watch_store::WatchStore;
use steerbox::audit_store::append_jsonl;
use steerbox::domain::{EventEnvelope, LoopBudget};
use steerbox::event_log::EventLog;
use steerbox::model_call_store::ModelCallStore;
use steerbox::recovery_input::cold_start::reference;
use steerbox::runtime_config::RuntimeConfig;
use steerbox::state_store::StateStore;
use steerbox::user_command_inbox::{CommandKind, UserCommand, UserCommandEntry, UserCommandInbox};

const LOOP_ID: &str = "private-loop-9281";
const TASK_ID: &str = "private-task-6134";
const TIMEOUT: &str = "--heartbeat-timeout-ms";
const OPTIONAL_STORES: [&str; 7] = [
    "approvals",
    "commands",
    "agents",
    "model_calls",
    "model_failures",
    "tools",
    "side_effects",
];

// Include directories to catch lock creation and cleanup. Reads may change atime.
#[derive(Debug, PartialEq, Eq)]
struct Entry {
    inode: u64,
    mode: u32,
    modified: (i64, i64),
    changed: (i64, i64),
    bytes: Vec<u8>,
}

fn snapshot(root: &Path) -> BTreeMap<PathBuf, Entry> {
    let mut entries = BTreeMap::new();
    let mut paths = vec![root.to_owned()];
    while let Some(path) = paths.pop() {
        let meta = fs::symlink_metadata(&path).unwrap();
        let bytes = if meta.is_symlink() {
            fs::read_link(&path)
                .unwrap()
                .as_os_str()
                .as_encoded_bytes()
                .to_vec()
        } else if meta.is_dir() {
            paths.extend(
                fs::read_dir(&path)
                    .unwrap()
                    .map(|entry| entry.unwrap().path()),
            );
            Vec::new()
        } else {
            assert!(meta.is_file(), "unexpected runtime entry: {path:?}");
            fs::read(&path).unwrap()
        };
        entries.insert(
            path,
            Entry {
                inode: meta.ino(),
                mode: meta.mode(),
                modified: (meta.mtime(), meta.mtime_nsec()),
                changed: (meta.ctime(), meta.ctime_nsec()),
                bytes,
            },
        );
    }
    entries
}

struct Project {
    root: tempfile::TempDir,
    config: RuntimeConfig,
}

impl Project {
    fn new() -> Self {
        fs::create_dir_all("/temp/steerbox").unwrap();
        let root = tempfile::Builder::new()
            .prefix("report-fixture-")
            .tempdir_in("/temp/steerbox")
            .unwrap();
        let name = root.path().file_name().unwrap().to_str().unwrap();
        let config = RuntimeConfig::default_for_project(name).unwrap();
        assert_eq!(config.data_root, root.path());
        config.write_json(config.config_path()).unwrap();
        Self { root, config }
    }

    fn history(&self, kinds: &[&str], save_state: bool) {
        let mut events = Vec::new();
        let mut bytes = Vec::new();
        for (index, &kind) in kinds.iter().enumerate() {
            let sequence = index as u64 + 1;
            let mut event = EventEnvelope::new(
                "loop_run",
                format!("private-event-{sequence}"),
                kind,
                LOOP_ID,
                "private-correlation",
                json!({"note": "private-body", "path": "/private-workspace/doc.md"}),
            )
            .unwrap();
            event.sequence_no = Some(sequence);
            event.project_id = Some(self.config.project_ref.clone());
            event.goal_id = Some("private-goal".into());
            event.task_run_id = Some(TASK_ID.into());
            event.loop_run_id = Some(LOOP_ID.into());
            serde_json::to_writer(&mut bytes, &event).unwrap();
            bytes.push(b'\n');
            events.push(event);
        }
        // Avoid seeding writer locks or auxiliary stores before taking the baseline.
        let path = self.config.events_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, bytes).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        if save_state {
            StateStore::rebuild(&events)
                .unwrap()
                .persist(self.config.state_path())
                .unwrap();
        }
    }

    fn pending_pause(&self) -> UserCommandEntry {
        let command = UserCommand::new(
            "private-command",
            "private-actor",
            &self.config.project_ref,
            "private-goal",
            TASK_ID,
            LOOP_ID,
            CommandKind::Pause,
            "private-correlation",
            json!({"note":"private-pause"}),
        )
        .unwrap();
        UserCommandInbox::open(self.config.commands_path())
            .submit(command)
            .unwrap()
    }

    fn invoke(&self, args: &[&str], exit: i32) -> Output {
        let root = self.root.path();
        let before = snapshot(root);
        let output = Command::new(env!("CARGO_BIN_EXE_steerbox"))
            .env_clear()
            .current_dir(root)
            .args(["recovery", "report"])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(snapshot(root), before, "report changed the runtime");
        for bytes in [&output.stdout, &output.stderr] {
            let text = String::from_utf8_lossy(bytes);
            for marker in ["private-", "report-fixture-", root.to_str().unwrap()] {
                assert!(!text.contains(marker), "report leaked fixture data");
            }
        }
        assert_eq!(output.status.code(), Some(exit), "{args:?}: {output:?}");
        output
    }

    fn report(&self, options: &[&str], exit: i32) -> Value {
        let report = self.report_with_stores(options, exit);
        for key in OPTIONAL_STORES {
            assert_eq!(report["sources"][key], "missing", "unexpected {key} status");
        }
        report
    }

    fn report_with_stores(&self, options: &[&str], exit: i32) -> Value {
        let config = self.config.config_path();
        let mut args = vec![config.to_str().unwrap()];
        args.extend_from_slice(options);
        let first = self.invoke(&args, exit);
        let second = self.invoke(&args, exit);
        assert_eq!(first.stdout, second.stdout, "report bytes changed");
        assert!(first.stderr.is_empty() && second.stderr.is_empty());
        let report: Value = serde_json::from_slice(&first.stdout).expect("one JSON report");
        assert_eq!(report["mode"], "diagnostic_only");
        assert_eq!(report["execution_resumed"], false);
        assert_eq!(report["resume_authorized"], false);
        assert_eq!(report["review_required"], exit == 2);
        assert!(report["loops"].is_array());
        let sources = report["sources"].as_object().unwrap();
        assert!(sources["events"].is_string());
        assert!(sources["state"].is_string());
        for key in OPTIONAL_STORES {
            assert!(sources[key].is_string(), "missing {key} status");
        }
        report
    }
}

fn assert_loop(report: &Value, status: &str, sequence: u64) {
    assert_eq!(report["sources"]["events"], "complete");
    let loops = report["loops"].as_array().unwrap();
    assert_eq!(loops.len(), 1);
    let row = &loops[0];
    assert_eq!(row["status"], status);
    assert_eq!(row["last_sequence_no"], sequence);
    assert_refs(row, &["task_run_ref", "loop_ref"]);
    assert_ne!(row["task_run_ref"], row["loop_ref"]);
}

fn assert_refs(row: &Value, keys: &[&str]) {
    for &key in keys {
        let hex = row[key].as_str().unwrap().strip_prefix("sha256:").unwrap();
        assert_eq!(hex.len(), 64);
        assert!(hex.bytes().all(|b| b.is_ascii_hexdigit()));
    }
}

#[test]
fn completed_loop_with_matching_state_needs_no_optional_stores() {
    let project = Project::new();
    project.history(&["loop_started", "loop_completed"], true);
    let report = project.report(&[], 0);
    assert_eq!(report["sources"]["state"], "matches");
    assert_loop(&report, "completed", 2);
    assert_eq!(report["actions"]["recovery_alerts"], json!([]));
}

mod applied_rejection {
    use super::*;
    use chrono::{Duration, Utc};
    use steerbox::approval_contract::{ApprovalDecision, ApprovalRequest, ApprovalStore};
    use steerbox::domain::GoalContract;
    use steerbox::loop_controller::ReadOnlyLoopController;

    const REQUEST: &str = "private-rejection-target";

    fn pending(project: &Project, id: &str) -> ApprovalStore {
        let store = ApprovalStore::open(project.config.approvals_path());
        let now = Utc::now();
        store
            .submit(
                ApprovalRequest::at(
                    id,
                    &project.config.project_ref,
                    LOOP_ID,
                    TASK_ID,
                    "edit_markdown",
                    "workspace-edit",
                    "metadata_only",
                    "private-summary",
                    now - Duration::minutes(1),
                    now + Duration::hours(1),
                )
                .unwrap(),
            )
            .unwrap();
        store
    }

    #[test]
    fn approval_alone_requires_review_after_a_settled_retry() {
        use steerbox::approval_contract::ApprovalScope;

        let project = completed_retry_with_journal(3, 2, true);
        let clean = project.report_with_stores(&[], 0);
        assert_eq!(clean["approvals"], json!([]));
        assert_eq!(settled_accounting(&clean)["review_required"], false);

        let check = |status: &str, scope: Option<&str>| {
            let report = project.report_with_stores(&[], 2);
            assert_eq!(report["sources"]["approvals"], "complete");
            assert_eq!(report["task_runs"], clean["task_runs"]);
            assert_eq!(report["models"], clean["models"]);
            assert_eq!(report["loops"], clean["loops"]);
            assert_eq!(
                report["approvals"],
                json!([{
                    "request_ref": reference(REQUEST), "task_run_ref": reference(TASK_ID),
                    "status": status, "scope": scope, "past_expiry": false,
                    "time_status": "not_detected", "outcome": "unknown",
                    "expiry_confidence":"wall_clock_only", "authorization_time_verified":false
                }])
            );
        };
        let store = pending(&project, REQUEST);
        check("pending", None);
        let approved = store
            .resolve(REQUEST, ApprovalDecision::Approve(ApprovalScope::Once))
            .unwrap();
        check("approved", Some("once"));
        assert!(store.consume(&approved.request).unwrap());
        check("consumed", Some("once"));
    }

    #[test]
    fn future_rejected_approval_requires_review_and_invalid_time_stays_unknown() {
        let project = completed_retry_with_journal(3, 2, true);
        let baseline = project.report_with_stores(&[], 0);
        assert_eq!(baseline["approvals"], json!([]));

        let store = pending(&project, REQUEST);
        let mut row = store.latest(REQUEST).unwrap();
        row.status = steerbox::approval_contract::ApprovalStatus::Rejected;
        row.resolved_at = Some(Utc::now() + Duration::days(2));
        append_jsonl(project.config.approvals_path(), &row).unwrap();
        let report = project.report_with_stores(&[], 2);
        assert_eq!(report["sources"]["approvals"], "complete");
        assert_eq!(report["approvals"][0]["status"], "rejected");
        assert_eq!(report["approvals"][0]["time_status"], "future_record");
        assert_eq!(report["approvals"][0]["past_expiry"], false);
        assert_eq!(
            report["approvals"][0]["expiry_confidence"],
            "wall_clock_only"
        );
        assert_eq!(report["approvals"][0]["authorization_time_verified"], false);
        assert_eq!(report["approvals"][0]["outcome"], "unknown");

        let mut invalid = serde_json::to_value(&row).unwrap();
        invalid["resolved_at"] = json!("private-invalid-time");
        append_jsonl(project.config.approvals_path(), &invalid).unwrap();
        let report = project.report_with_stores(&[], 2);
        assert_eq!(report["sources"]["approvals"], "invalid");
        assert_eq!(report["approvals"], json!([]));
    }

    fn completed() -> Project {
        let project = Project::new();
        let config = &project.config;
        let inbox = UserCommandInbox::open(config.commands_path());
        inbox
            .submit(
                UserCommand::new(
                    "private-command",
                    "private-actor",
                    &config.project_ref,
                    "private-goal",
                    TASK_ID,
                    LOOP_ID,
                    CommandKind::RejectAction,
                    "private-correlation",
                    json!({"approval_request_id": REQUEST}),
                )
                .unwrap(),
            )
            .unwrap();
        ReadOnlyLoopController::start(
            EventLog::open(config.events_path()).unwrap(),
            GoalContract::new(
                "private-goal",
                &config.project_ref,
                "inspect",
                vec![],
                vec![],
                vec![],
            ),
            LOOP_ID,
            TASK_ID,
            LoopBudget::new(1, 0, 0, 1, 0, 1, 1, 1),
        )
        .unwrap()
        .with_command_inbox(inbox)
        .with_approval_store(pending(&project, REQUEST))
        .complete()
        .unwrap();
        let events = EventLog::read_existing(config.events_path()).unwrap();
        assert_eq!(events[4].event_type, "user_command_applied");
        StateStore::rebuild(&events)
            .unwrap()
            .persist(config.state_path())
            .unwrap();
        project
    }

    fn reviewed(project: &Project) -> Value {
        let report = project.report_with_stores(&[], 2);
        assert_eq!(report["sources"]["state"], "matches");
        assert_eq!(report["sources"]["events"], "complete");
        assert_eq!(report["sources"]["commands"], "complete");
        assert_eq!(report["loops"][0]["status"], "completed");
        let command = &report["commands"][0];
        assert_eq!(command["kind"], "reject_action");
        assert_eq!(command["status"], "applied");
        assert_eq!(command["approval_ref"], reference(REQUEST));
        report
    }

    #[test]
    fn complete_chain_still_requires_review() {
        let report = reviewed(&completed());
        assert_eq!(report["approvals"][0]["status"], "rejected");
        assert_eq!(report["approvals"][0]["request_ref"], reference(REQUEST));
    }

    #[test]
    fn missing_receipt_requires_review() {
        let project = completed();
        rewrite_retry_history(&project, |events| {
            assert_eq!(events.remove(4).event_type, "user_command_applied");
        });
        let report = reviewed(&project);
        assert_eq!(report["approvals"][0]["status"], "rejected");
    }

    #[test]
    fn missing_approval_requires_review() {
        let project = completed();
        fs::remove_file(project.config.approvals_path()).unwrap();
        let report = reviewed(&project);
        assert_eq!(report["sources"]["approvals"], "missing");
        assert_eq!(report["approvals"], json!([]));
    }

    #[test]
    fn unrelated_rejected_approval_requires_review() {
        let project = completed();
        fs::remove_file(project.config.approvals_path()).unwrap();
        let other = "private-other-request";
        pending(&project, other)
            .resolve(other, ApprovalDecision::Reject)
            .unwrap();
        let report = reviewed(&project);
        assert_eq!(report["sources"]["approvals"], "complete");
        assert_eq!(report["approvals"][0]["status"], "rejected");
        assert_eq!(report["approvals"][0]["request_ref"], reference(other));
    }
}

#[test]
fn completed_loop_cannot_hide_an_uncertain_action_without_a_journal() {
    for kind in [
        "workspace_recovery_required",
        "side_effect_uncertain",
        "workspace_snapshot_restore_approval_consume_uncertain",
    ] {
        let project = Project::new();
        project.history(&["loop_started", kind, "loop_completed"], true);
        let report = project.report(&[], 2);
        assert_eq!(report["sources"]["state"], "matches");
        assert_loop(&report, "completed", 3);
        assert_eq!(
            report["actions"]["recovery_alerts"],
            json!([{
                "kind": kind, "sequence_no": 2, "loop_ref": reference(LOOP_ID),
                "task_run_ref": reference(TASK_ID)
            }])
        );
    }
}

#[test]
fn explicit_empty_goals_in_a_legacy_projection_still_match() {
    let project = Project::new();
    project.history(&["loop_started", "loop_completed"], true);
    let path = project.config.state_path();
    let mut state: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    state["goals"] = json!({});
    fs::write(path, serde_json::to_vec(&state).unwrap()).unwrap();
    let report = project.report(&[], 0);
    assert_eq!(report["sources"]["state"], "matches");
}

#[test]
fn completed_loop_cannot_hide_an_unfinished_run() {
    let project = Project::new();
    project.history(&["loop_started", "loop_completed"], false);
    let budget = steerbox::domain::LoopBudget::new(1, 0, 0, 1, 0, 1, 1, 1);
    let mut start = EventEnvelope::new(
        "task_run",
        "private-run-start",
        "task_run_started",
        TASK_ID,
        "private-correlation",
        json!({"budget":budget}),
    )
    .unwrap();
    start.task_run_id = Some(TASK_ID.into());
    start.task_id = Some("private-task".into());
    let mut log = steerbox::event_log::EventLog::open(project.config.events_path()).unwrap();
    log.append(start).unwrap();
    let mut attempt = EventEnvelope::new(
        "task_run",
        "private-attempt-start",
        "attempt_started",
        TASK_ID,
        "private-correlation",
        json!({"reason":"initial"}),
    )
    .unwrap();
    attempt.task_run_id = Some(TASK_ID.into());
    attempt.task_id = Some("private-task".into());
    attempt.attempt_id = Some("private-attempt".into());
    log.append(attempt).unwrap();
    StateStore::rebuild(&log.read_all().unwrap())
        .unwrap()
        .persist(project.config.state_path())
        .unwrap();
    drop(log);
    let report = project.report(&[], 2);
    assert_eq!(report["sources"]["state"], "matches");
    assert_loop(&report, "completed", 2);
    let row = &report["task_runs"][0];
    assert_refs(row, &["task_run_ref", "current_attempt_ref"]);
    assert_eq!(row["task_run_ref"], report["loops"][0]["task_run_ref"]);
    assert_eq!(row["status"], "running");
    assert_eq!(row["attempt_status"], "running");
    assert_eq!(row["attempts_used"], 1);
    assert_eq!(row["max_attempts"], 1);
    assert_eq!(row["liveness"], "unknown");
    assert_eq!(row["object_version"], 2);
    assert_eq!(row.get("parent_attempt_ref"), Some(&Value::Null));
    assert_eq!(row.get("reported_token_budget"), Some(&Value::Null));
    assert_eq!(
        row["model_accounting"].get("without_settlement"),
        Some(&Value::Null)
    );
}

const PARENT: &str = "private-parent";
const RETRY: &str = "private-retry";
const CALL: &str = "private-call";

fn retry_event(
    project: &Project,
    kind: &str,
    attempt: Option<&str>,
    payload: Value,
) -> EventEnvelope {
    let mut row = EventEnvelope::new(
        "task_run",
        format!("private-{kind}-{}", attempt.unwrap_or("run")),
        kind,
        TASK_ID,
        LOOP_ID,
        payload,
    )
    .unwrap();
    row.project_id = Some(project.config.project_ref.clone());
    row.goal_id = Some("private-goal".into());
    row.loop_run_id = Some(LOOP_ID.into());
    row.task_id = Some("private-task".into());
    row.task_run_id = Some(TASK_ID.into());
    row.attempt_id = attempt.map(String::from);
    row
}

fn charged_retry(limit: Option<u64>) -> (Project, LoopBudget, EventEnvelope) {
    let project = Project::new();
    project.history(&["loop_started"], false);
    let mut budget = LoopBudget::new(8, 7, 6, 2, 5, 4, 3, 2);
    let mut start = json!({"budget": budget});
    if let Some(limit) = limit {
        start["reported_token_limit"] = json!(limit);
    }
    let event =
        |kind: &str, attempt: Option<&str>, payload| retry_event(&project, kind, attempt, payload);
    let mut log = EventLog::open(project.config.events_path()).unwrap();
    for row in [
        event("task_run_started", None, start),
        event("attempt_started", Some(PARENT), json!({"reason":"initial"})),
        event(
            "attempt_finished",
            Some(PARENT),
            json!({
                "status":"failed", "verification_status":"failed",
                "artifact_refs":[], "evidence_refs":[]
            }),
        ),
        event(
            "attempt_started",
            Some(RETRY),
            json!({
                "reason":"retry", "parent_attempt_id":PARENT,
                "route_decision_id":"private-route",
                "resolved_prompt_pack_id":"private-pack"
            }),
        ),
        event(
            "task_run_model_step_consumed",
            Some(RETRY),
            json!({"model_call_id":CALL}),
        ),
    ] {
        log.append(row).unwrap();
    }
    drop(log);
    budget.attempts_used = 2;
    budget.steps_used = 1;
    budget.model_calls_used = 1;

    let mut started = event(
        "model_call_started",
        Some(RETRY),
        json!({
            "model_call_id":CALL, "model_id":"private-model",
            "route_decision_id":"private-route",
            "resolved_prompt_pack_id":"private-pack",
            "reported_token_limit":limit
        }),
    );
    started.aggregate_type = "loop_run".into();
    started.aggregate_id = LOOP_ID.into();
    started.event_id = "private-step:model_started".into();
    started.task_id = None;
    (project, budget, started)
}

#[test]
fn cold_start_tracks_model_charge_start_and_settlement_across_retry() {
    for limit in [None, Some(20)] {
        let (project, budget, started) = charged_retry(limit);
        let path = project.config.events_path();
        let check = |without_start: u32, settled: u32| {
            let report = project.report(&[], 2);
            assert_eq!(report["sources"]["state"], "missing");
            assert_eq!(report["models"]["actual_cost"], "unknown");
            assert_eq!(report["task_runs"].as_array().unwrap().len(), 1);
            let row = &report["task_runs"][0];
            assert_refs(
                row,
                &["task_ref", "parent_attempt_ref", "current_attempt_ref"],
            );
            assert_eq!(row["task_ref"], reference("private-task"));
            assert_eq!(row["task_run_ref"], reference(TASK_ID));
            assert_eq!(row["parent_attempt_ref"], reference(PARENT));
            assert_eq!(row["current_attempt_ref"], reference(RETRY));
            assert_eq!(row["status"], "running");
            assert_eq!(row["attempt_status"], "running");
            assert_eq!(row["object_version"], 5 + settled);
            assert_eq!(row["budget"], json!(budget));
            let accounting = &row["model_accounting"];
            assert_eq!(accounting["charged_calls"], 1);
            assert_eq!(accounting["without_start"], without_start);
            assert_eq!(
                accounting.get("without_settlement"),
                Some(&json!(limit.map(|_| 1 - settled)))
            );
            assert_eq!(accounting["conflict"], false);
            assert_eq!(accounting["review_required"], true);
            assert_eq!(accounting["without_evidence"], 1);
            if without_start == 0 {
                assert_eq!(report["models"]["status"], "unresolved");
            }
            let tokens = limit.map(|limit| {
                json!({
                    "limit": limit,
                    "known_input_tokens": 3 * settled,
                    "known_output_tokens": 2 * settled,
                    "known_total_tokens": 5 * settled,
                    "blocked": null,
                    "settled_calls": settled
                })
            });
            assert_eq!(row.get("reported_token_budget"), Some(&json!(tokens)));
        };
        check(1, 0);
        EventLog::open(&path).unwrap().append(started).unwrap();
        check(0, 0);

        if limit.is_some() {
            let usage = json!({"model_call_id":CALL, "input_tokens":3, "output_tokens":2});
            let settled = retry_event(&project, "task_run_model_settled", Some(RETRY), usage);
            EventLog::open(&path).unwrap().append(settled).unwrap();
            check(0, 1);
        }
    }
}

#[test]
fn cold_start_inherits_repair_usage_without_charging_a_local_call() {
    let project = Project::new();
    project.history(&["loop_started"], false);
    let start = retry_event(
        &project,
        "task_run_started",
        None,
        json!({
            "budget": LoopBudget::new(1, 2, 1, 1, 0, 1, 1, 1),
            "reported_token_limit": 10,
            "repair": {
                "parent_loop_run_id": "private-parent",
                "parent_task_run_id": "private-prior-run",
                "usage": {
                    "model_call_id": "call-private-parent-step-1",
                    "input_tokens": 3, "output_tokens": 2
                }
            }
        }),
    );
    EventLog::open(project.config.events_path())
        .unwrap()
        .append(start)
        .unwrap();
    let report = project.report(&[], 2);
    let run = &report["task_runs"][0];
    assert!(run.get("repair_reservation").is_none());
    assert_eq!(run["budget"]["model_calls_used"], 0);
    assert_eq!(run["reported_token_budget"]["known_total_tokens"], 5);
    assert_eq!(run["reported_token_budget"]["settled_calls"], 1);
    let accounting = &run["model_accounting"];
    assert_eq!(accounting["charged_calls"], 0);
    assert_eq!(accounting["without_settlement"], 0);
    assert_eq!(accounting["without_evidence"], 0);
    assert_eq!(accounting["review_required"], false);
    assert_eq!(report["review_required"], true);
}

// Build the v1 wire history without running a recipe or invoking a provider.
fn repair_parent_and_claim() -> (Project, EventEnvelope) {
    let project = Project::new();
    let build = reference("private-build");
    let root = format!("p13-{}", build.strip_prefix("sha256:").unwrap());
    let parent = format!("{root}:attempt:1");
    let child = format!("{root}:attempt:2");
    let call = format!("call-{root}-repair-step-1");
    let workspace = reference("private-workspace");
    let refs = ["build", "test", "receipt", "diagnostic"].map(|role| {
        let digest = reference(&format!("private-{role}"));
        format!("p13:v1:{role}:{digest}")
    });
    let event = |kind: &str, attempt: Option<&str>, payload| {
        let mut row = retry_event(&project, kind, attempt, payload);
        row.aggregate_id = root.clone();
        row.task_run_id = Some(root.clone());
        row.loop_run_id = None;
        row.goal_id = None;
        row.occurred_at = "2026-01-01T00:00:00Z".into();
        row.recorded_at.clone_from(&row.occurred_at);
        row
    };
    let mut log = EventLog::open(project.config.events_path()).unwrap();
    for (kind, payload) in [
        (
            "task_run_started",
            json!({
                "budget": LoopBudget::new(4, 3, 1, 2, 0, 2, 2, 2),
                "reported_token_limit": 500, "workspace_ref": workspace,
            }),
        ),
        ("attempt_started", json!({"reason":"initial"})),
        ("task_run_verification_failure_consumed", json!({})),
        ("task_run_evidence", json!({"evidence_refs":refs})),
        (
            "attempt_finished",
            json!({
                "status":"failed", "verification_status":"functional_test_failed",
                "artifact_refs":[], "evidence_refs":refs,
            }),
        ),
    ] {
        let attempt = (kind != "task_run_started").then_some(parent.as_str());
        log.append(event(kind, attempt, payload)).unwrap();
    }
    let quote = json!({
        "identity": {
            "provider_id":"private-provider", "endpoint_id":"foreground:private-model",
            "model_id":"private-model",
        },
        "price_revision":"private-rate", "max_input_tokens":400, "max_output_tokens":100,
        "input_nusd_per_token":2, "output_nusd_per_token":4,
        "cache_read_nusd_per_token":1, "cache_write_nusd_per_token":3, "max_cost_nusd":2000,
    });
    let intent = json!({
        "schema":"empty-sum-v1:repair-claim:1", "project_id":project.config.project_ref,
        "task_id":"private-task", "task_run_id":root, "workspace_ref":workspace,
        "parent_attempt_id":parent, "attempt_id":child, "failure_sequence":5,
        "evidence_refs":refs, "verification_key":"private-verification", "model_call_id":call,
        "reported_token_limit":500, "reservation":quote, "reserved_nusd":1600,
    });
    let digest = reference(&intent.to_string());
    let mut claim = event(
        "attempt_started",
        Some(&child),
        json!({
            "reason":"retry", "parent_attempt_id":parent,
            "route_decision_id":format!("route:{digest}"),
            "resolved_prompt_pack_id":format!("empty-sum-v1:repair:{digest}"),
            "repair_claim": {
                "schema":intent["schema"], "failure_sequence":5,
                "verification_key":intent["verification_key"], "model_call_id":call,
                "reservation":quote, "reserved_nusd":1600, "intent_sha256":digest,
            },
        }),
    );
    claim.event_id = format!("{root}:repair-claim:1");
    (project, claim)
}

fn repair_claim_and_dispatch() -> (Project, EventEnvelope) {
    let (project, mut dispatch) = repair_parent_and_claim();
    let mut log = EventLog::open(project.config.events_path()).unwrap();
    let sequence = log.append(dispatch.clone()).unwrap();
    assert_eq!(sequence, 6);
    let root = &dispatch.aggregate_id;
    let claim = &dispatch.payload["repair_claim"];
    let mut preview = json!({
        "schema":"empty-sum-v1:repair-preflight:1",
        "status":"review_required", "send_authorized":false, "disclosure_authorized":false,
        "input_bound_verified":false,
        "claim_intent_sha256":claim["intent_sha256"], "claim_sequence":sequence,
        "diagnostic_sha256":reference("private-diagnostic"),
        "source_path":"src/totals.rs",
        "source_sha256":"sha256:b4e2df7be1472b3ae67c4c13c781df7d861cd77de9e363a22715222f84f40ed5",
        "profile_sha256":reference("private-profile"),
        "protocol":"openai-compatible-chat", "input_hash":reference("private-input"),
        "max_input_tokens":400, "max_output_tokens":100, "reserved_nusd":1600,
    });
    preview["review_sha256"] = json!(reference(&preview.to_string()));
    dispatch.event_type = "task_run_model_step_consumed".into();
    dispatch.event_id = format!("{root}:repair-dispatch:1");
    dispatch.payload = json!({
        "model_call_id":claim["model_call_id"],
        "repair_dispatch":{
            "schema":"empty-sum-v1:repair-dispatch:1",
            "approval_request_id":format!("disclose-{root}:model:approval"),
            "preview":preview,
        },
    });
    (project, dispatch)
}

fn repair_invocation(failed: bool) -> (Project, EventEnvelope, EventEnvelope, Value) {
    let (project, mut dispatch) = repair_claim_and_dispatch();
    let root = dispatch.aggregate_id.clone();
    dispatch.correlation_id = root.clone();
    let mut log = EventLog::open(project.config.events_path()).unwrap();
    let sequence = log.append(dispatch.clone()).unwrap();
    assert_eq!(sequence, 7);
    let preview = &dispatch.payload["repair_dispatch"]["preview"];
    let intent = preview["claim_intent_sha256"].as_str().unwrap();
    let mut start = dispatch.clone();
    start.event_type = "model_call_started".into();
    start.event_id = format!("{root}:repair:model_started");
    start.occurred_at = "2026-01-01T00:00:01Z".into();
    start.recorded_at.clone_from(&start.occurred_at);
    start.payload = json!({
        "schema":"empty-sum-v1:repair-call:1", "dispatch_sequence":sequence,
        "review_sha256":preview["review_sha256"], "input_hash":preview["input_hash"],
        "reported_token_limit":500, "model_call_id":dispatch.payload["model_call_id"],
        "provider_id":"private-provider", "endpoint_id":"foreground:private-model",
        "model_id":"private-model", "route_decision_id":format!("route:{intent}"),
        "resolved_prompt_pack_id":format!("empty-sum-v1:repair:{intent}"),
    });
    let mut end = start.clone();
    let outcome = if failed { "failed" } else { "completed" };
    end.event_type = format!("model_call_{outcome}");
    end.event_id = format!("{root}:repair:model_{outcome}");
    end.occurred_at = "2026-01-01T00:00:02Z".into();
    end.recorded_at.clone_from(&end.occurred_at);
    let mut record = json!({
        "task_id":start.task_id, "task_run_id":root, "agent_role":"implementer",
        "model_call_id":start.payload["model_call_id"], "model_id":start.payload["model_id"],
        "provider_id":start.payload["provider_id"], "endpoint_id":start.payload["endpoint_id"],
        "route_decision_id":start.payload["route_decision_id"],
        "resolved_prompt_pack_id":start.payload["resolved_prompt_pack_id"],
        "input_context_hash":preview["input_hash"], "started_at":start.occurred_at,
        "input_tokens":3, "output_tokens":2,
    });
    if failed {
        record["schema_version"] = json!(1);
        record["failure_stage"] = json!("provider_request");
        record["failure_class"] = json!("timeout");
        record["ended_at"] = json!(end.occurred_at);
    } else {
        record["output_artifact_ref"] = json!(reference("private-output"));
        record["streaming"] = json!(false);
        record["finish_reason"] = json!("stop");
        record["tool_call_count"] = json!(0);
        record["verification_status"] = json!("not_run");
        record["created_at"] = json!(end.occurred_at);
        record["completed_at"] = json!(end.occurred_at);
    }
    (project, start, end, record)
}

fn append_repair_outcome(project: &Project, record: Value) {
    let store = ModelCallStore::open(project.config.model_calls_path()).unwrap();
    if record.get("failure_stage").is_some() {
        store
            .append_failure(&serde_json::from_value(record).unwrap())
            .unwrap();
    } else {
        store
            .append(&serde_json::from_value(record).unwrap())
            .unwrap();
    }
}

fn model_coverage(project: &Project) -> Output {
    model_report(project, "coverage", &[])
}

fn model_report(project: &Project, command: &str, flags: &[&str]) -> Output {
    let before = snapshot(project.root.path());
    let output = Command::new(env!("CARGO_BIN_EXE_steerbox"))
        .env_clear()
        .current_dir(project.root.path())
        .args(["model-call", command])
        .arg(project.config.config_path())
        .args(flags)
        .output()
        .unwrap();
    assert_eq!(
        snapshot(project.root.path()),
        before,
        "{command} wrote files"
    );
    output
}

fn check_coverage_without_lf(project: &Project, path: &Path, source: &str, repair: bool) {
    let usage = || model_report(project, "usage", &["--by-task", "--reconcile"]);
    let sealed = model_coverage(project);
    assert!(sealed.status.success(), "sealed {source}");
    let sealed_usage = usage();
    assert!(sealed_usage.status.success(), "sealed usage {source}");
    let bytes = fs::read(path).unwrap();
    let tail = bytes.strip_suffix(b"\n").unwrap();
    fs::write(path, tail).unwrap();
    let output = model_coverage(project);
    let unsealed_usage = usage();
    if repair {
        assert!(!output.status.success(), "unsealed {source}");
        assert!(output.stdout.is_empty());
        assert!(!unsealed_usage.status.success(), "unsealed usage {source}");
        assert!(unsealed_usage.stdout.is_empty());
        let report = project.report_with_stores(&[], 2);
        assert_eq!(report["sources"][source], "invalid");
        assert_eq!(report["models"]["status"], "unavailable");
    } else {
        assert!(output.status.success(), "legacy {source}");
        assert_eq!(output.stdout, sealed.stdout);
        assert!(unsealed_usage.status.success(), "legacy usage {source}");
        assert_eq!(unsealed_usage.stdout, sealed_usage.stdout);
    }
    fs::write(path, bytes).unwrap();
}

#[test]
fn repair_call_coverage_requires_sealed_events_and_both_journals_without_locks() {
    for failed in [false, true] {
        let (project, start, end, record) = repair_invocation(failed);
        let events = project.config.events_path();
        let [ok, failures, ok_lock, failure_lock] =
            ModelCallStore::storage_paths_for(project.config.model_calls_path());
        let mut log = EventLog::open(&events).unwrap();
        log.append(start).unwrap();
        // Seed the outcome without creating either model lock.
        let (path, source) = if failed {
            (&failures, "model_failures")
        } else {
            (&ok, "model_calls")
        };
        append_jsonl(path, &record).unwrap();
        log.append(end).unwrap();
        drop(log);
        assert!(!ok_lock.exists() && !failure_lock.exists());
        check_coverage_without_lf(&project, &events, "events", true);
        check_coverage_without_lf(&project, path, source, true);
    }
}

#[test]
fn repair_call_coverage_enforces_lf_from_claim_or_dispatch_only() {
    let (project, claim) = repair_parent_and_claim();
    let events = project.config.events_path();
    let [ok, failure, ..] = ModelCallStore::storage_paths_for(project.config.model_calls_path());
    let (_, dispatch) = repair_claim_and_dispatch();
    for failed in [false, true] {
        let (_, _, _, mut record) = repair_invocation(failed);
        record["task_run_id"] = json!(TASK_ID);
        record["model_call_id"] = json!(if failed { "old-failure" } else { "old-success" });
        append_jsonl(if failed { &failure } else { &ok }, &record).unwrap();
    }
    let prefix = fs::read(&events).unwrap();
    for binding in [None, Some(claim), Some(dispatch)] {
        fs::write(&events, &prefix).unwrap();
        if let Some(row) = &binding {
            EventLog::open(&events)
                .unwrap()
                .append(row.clone())
                .unwrap();
        }
        for (path, source) in [
            (&events, "events"),
            (&ok, "model_calls"),
            (&failure, "model_failures"),
        ] {
            check_coverage_without_lf(&project, path, source, binding.is_some());
        }
    }
}

#[test]
fn cold_start_reconciles_loop_free_repair_call_prefixes_and_both_outcomes() {
    for failed in [false, true] {
        let (project, start, end, record) = repair_invocation(failed);
        let mut log = EventLog::open(project.config.events_path()).unwrap();
        assert_eq!(log.append(start).unwrap(), 8);
        let check = |journal: bool, terminal: bool| {
            let report = project.report_with_stores(&[], 2);
            assert_eq!(report["sources"]["events"], "complete");
            assert_eq!(report["loops"], json!([]));
            assert_eq!(report["models"]["actual_cost"], "unknown");
            assert_eq!(
                report["models"]["status"],
                if journal && terminal {
                    "reconciled"
                } else {
                    "unresolved"
                }
            );
            let model = &report["models"]["by_task"][0];
            let run = &report["task_runs"][0];
            assert_eq!(model["task_run_ref"], run["task_run_ref"]);
            assert_eq!(run["repair_reservation"]["status"], "dispatch_pending");
            assert_eq!(run["repair_reservation"]["review_required"], true);
            assert_eq!(run["reported_token_budget"]["settled_calls"], 0);
            let accounting = &run["model_accounting"];
            assert_eq!(accounting["charged_calls"], 1);
            assert_eq!(accounting["without_start"], 0);
            assert_eq!(accounting["without_evidence"], u8::from(!journal));
            assert_eq!(accounting["without_settlement"], 1);
            assert_eq!(accounting["conflict"], false);
            assert_eq!(accounting["review_required"], true);
            let coverage = &model["coverage"];
            assert_eq!(
                coverage,
                &json!({
                    "resolved_started_calls":1,
                    "started_without_record":u8::from(!journal),
                    "started_without_model_terminal":u8::from(!terminal),
                    "matched_failure_calls":u8::from(journal && failed),
                    "matched_success_calls":u8::from(journal && !failed),
                    "record_without_start":0, "terminal_without_start":0,
                    "audit_write_failures":0, "unclassified_legacy_events":0,
                })
            );
            let output = model_coverage(&project);
            assert!(output.status.success());
            assert_eq!(
                serde_json::from_slice::<Value>(&output.stdout).unwrap(),
                *coverage
            );
        };
        check(false, false);
        append_repair_outcome(&project, record);
        check(true, false);
        assert_eq!(log.append(end).unwrap(), 9);
        check(true, true);

        // The coverage check must replay the whole log, including unrelated
        // lifecycle events after an otherwise complete repair invocation.
        let orphan = retry_event(&project, "task_run_heartbeat", Some(PARENT), json!({}));
        log.append(orphan).unwrap();
        assert_repair_coverage_conflict(&project);
    }
}

fn assert_repair_coverage_conflict(project: &Project) {
    let output = model_coverage(project);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let report = project.report_with_stores(&[], 2);
    assert_eq!(report["models"]["status"], "conflict");
    assert_eq!(report["models"]["by_task"], json!([]));
    for run in report["task_runs"].as_array().unwrap() {
        let reservation = &run["repair_reservation"];
        assert_ne!(reservation["status"], "locally_settled");
        assert!(reservation.get("local_charge_nusd").is_none());
    }
}

fn repair_settlement(failed: bool) -> (Project, EventEnvelope, Value) {
    let (project, start, end, mut record) = repair_invocation(failed);
    let mut log = EventLog::open(project.config.events_path()).unwrap();
    assert_eq!(log.append(start).unwrap(), 8);
    assert_eq!(log.append(end.clone()).unwrap(), 9);
    let intent = end.payload["route_decision_id"]
        .as_str()
        .unwrap()
        .strip_prefix("route:")
        .unwrap();
    record["input_tokens"] = json!(10);
    record["output_tokens"] = json!(4);
    record["reported_total_tokens"] = json!(14);
    record["reasoning_tokens"] = json!(2);
    record["cache_read_tokens"] = json!(3);
    record["cache_write_tokens"] = json!(1);
    let mut event = end.clone();
    event.event_type = "task_run_model_settled".into();
    event.event_id = format!("{}:repair:model_settled", end.aggregate_id);
    event.occurred_at = "2026-01-01T00:00:03Z".into();
    event.recorded_at.clone_from(&event.occurred_at);
    // Inclusive input: six uncached, three reads, one write. 6*2 + 3*1 + 1*3 + 4*4.
    event.payload = json!({
        "model_call_id":end.payload["model_call_id"], "input_tokens":10, "output_tokens":4,
        "repair_settlement":{
            "schema":"empty-sum-v1:repair-settlement:1", "claim_intent_sha256":intent,
            "dispatch_sequence":7, "terminal_sequence":9, "model_outcome":end.event_type,
            "reported_total_tokens":14, "reasoning_tokens":2,
            "cache_read_tokens":3, "cache_write_tokens":1,
            "output_artifact_ref":record["output_artifact_ref"],
            "local_charge_nusd":34, "usage_uncertain":false, "cache_estimated":false,
            "overrun":false,
        }
    });
    (project, event, record)
}

fn append_valid_repair_settlement(project: &Project, event: EventEnvelope) {
    let mut log = EventLog::open(project.config.events_path()).unwrap();
    assert_eq!(log.append(event).unwrap(), 10);
    StateStore::rebuild(&log.read_all().unwrap()).unwrap();
}

// Construct the publication wire contract independently of the production publisher.
fn repair_publication_start(rows: &[EventEnvelope], after: &str) -> EventEnvelope {
    let origin = &rows[0];
    let root = origin.task_run_id.as_deref().unwrap();
    let child = format!("{root}:attempt:2");
    let id = format!("{root}-repair");
    let claim = &rows[5].payload["repair_claim"];
    let preview = &rows[6].payload["repair_dispatch"]["preview"];
    let debit = &rows[9];
    let sequence = debit.sequence_no.unwrap();
    let intent = json!([
        "empty-sum-v1:publication:1",
        origin.project_id,
        root,
        child,
        origin.payload["workspace_ref"],
        claim["intent_sha256"],
        claim["model_call_id"],
        sequence,
        preview["review_sha256"],
        debit.payload["repair_settlement"]["output_artifact_ref"],
        preview["source_path"],
        preview["source_sha256"],
        after,
    ]);
    let mut start = EventEnvelope::new(
        "loop_run",
        format!("{id}:started"),
        "loop_started",
        &id,
        &id,
        json!({
            "status":"running",
            "repair_publication":{
                "schema":"empty-sum-v1:publication-start:1",
                "settlement_sequence":sequence,
                "approval_request_id":format!("publish-{root}:source:approval"),
                "publication_sha256":reference(&intent.to_string()),
                "after_sha256":after,
            },
        }),
    )
    .unwrap();
    start.sequence_no = Some(sequence + 1);
    start.project_id.clone_from(&origin.project_id);
    start.task_id.clone_from(&origin.task_id);
    start.task_run_id = Some(root.into());
    start.attempt_id = Some(child);
    start.goal_id = Some(format!("goal-{id}"));
    start.loop_run_id = Some(id);
    start.occurred_at = "2026-01-01T00:00:04Z".into();
    start.recorded_at.clone_from(&start.occurred_at);
    start
}

#[test]
fn cold_start_repair_publication_charges_once_and_preserves_model_settlement() {
    let (project, debit, record) = repair_settlement(false);
    append_repair_outcome(&project, record);
    append_valid_repair_settlement(&project, debit);
    let path = project.config.events_path();
    let prefix = EventLog::read_existing(&path).unwrap();
    let before = StateStore::rebuild(&prefix).unwrap();
    let after = reference("private-candidate");
    let start = repair_publication_start(&prefix, &after);
    let root = start.task_run_id.as_deref().unwrap();
    let prior = before.task_run(root).unwrap();
    assert!(prior.repair_publication().is_none());
    assert_eq!(prior.budget.steps_used, 1);
    assert_eq!(prior.budget.tool_calls_used, 0);
    let mut log = EventLog::open(&path).unwrap();
    assert_eq!(log.append(start.clone()).unwrap(), 11);
    drop(log);
    let mut rows = EventLog::read_existing(&path).unwrap();
    let state = StateStore::rebuild(&rows).unwrap();
    let run = state.task_run(root).unwrap();
    let publication = run.repair_publication().unwrap();
    assert_eq!(publication.sequence, 11);
    assert_eq!(publication.after_sha256, after);
    assert_eq!(
        start.payload["repair_publication"]["publication_sha256"],
        publication.publication_sha256
    );
    let mut budget = prior.budget.clone();
    budget.steps_used = 2;
    budget.tool_calls_used = 1;
    assert_eq!(run.budget, budget);
    assert_eq!(run.object_version, prior.object_version + 1);
    assert_eq!(run.heartbeat_at.as_ref(), Some(&start.occurred_at));
    assert_eq!(run.attempts, prior.attempts);
    assert_eq!(run.current_attempt_id, start.attempt_id);
    assert_eq!(run.repair_settlement(), prior.repair_settlement());
    assert_eq!(run.reported_token_budget(), prior.reported_token_budget());

    for saved in [false, true] {
        if saved {
            state.persist(project.config.state_path()).unwrap();
        }
        let report = project.report_with_stores(&[], 2);
        assert_loop(&report, "running", 11);
        assert_eq!(
            report["sources"]["state"],
            if saved { "matches" } else { "missing" }
        );
        let task = &report["task_runs"][0];
        assert_eq!(task["task_run_ref"], reference(root));
        assert_eq!(task["status"], "running");
        assert_eq!(task["attempt_status"], "running");
        assert_eq!(task["budget"], json!(budget));
        assert_eq!(
            task["repair_publication"],
            json!({"status":"started","start_sequence":11,"review_required":true,"outcome":"unknown"})
        );
        assert_eq!(task["repair_reservation"]["status"], "locally_settled");
        assert_eq!(task["repair_reservation"]["local_charge_nusd"], 34);
        assert_eq!(task["reported_token_budget"]["settled_calls"], 1);
        assert_eq!(report["models"]["status"], "reconciled");
        assert_eq!(report["models"]["actual_cost"], "unknown");
    }

    // A loop terminal alone cannot settle the publication or finish the child.
    let mut end = start.clone();
    end.event_type = "loop_completed".into();
    end.event_id = format!("{}:completed", start.aggregate_id);
    end.sequence_no = Some(12);
    end.payload = json!({"status":"completed"});
    rows.push(end);
    let completed = StateStore::rebuild(&rows).unwrap();
    let task = completed.task_run(root).unwrap();
    assert_eq!(task.status, run.status);
    assert_eq!(task.attempts, run.attempts);
    assert_eq!(task.budget, budget);
    assert_eq!(task.repair_publication(), Some(publication));
}

#[test]
fn repair_publication_rejects_corrupt_or_misbound_starts() {
    let (project, debit, _) = repair_settlement(false);
    append_valid_repair_settlement(&project, debit);
    let mut rows = EventLog::read_existing(project.config.events_path()).unwrap();
    let start = repair_publication_start(&rows, &reference("private-candidate"));
    let original = rows[6].payload["repair_dispatch"]["preview"]["source_sha256"]
        .as_str()
        .unwrap();
    // Even a matching digest cannot make a no-op into a new candidate.
    let unchanged = repair_publication_start(&rows, original);
    rows.push(start);
    StateStore::rebuild(&rows).unwrap();
    let corrupt = |edit: fn(&mut EventEnvelope)| {
        let mut altered = rows.clone();
        edit(&mut altered[10]);
        assert!(StateStore::rebuild(&altered).is_err(), "{:?}", altered[10]);
    };
    corrupt(|e| e.event_id.push_str("-other"));
    corrupt(|e| e.aggregate_id.push_str("-other"));
    corrupt(|e| e.correlation_id.push_str("-other"));
    corrupt(|e| e.loop_run_id = Some(LOOP_ID.into()));
    corrupt(|e| e.goal_id = Some("private-other-goal".into()));
    corrupt(|e| e.project_id = Some("private-other-project".into()));
    corrupt(|e| e.task_id = Some("private-other-task".into()));
    corrupt(|e| e.task_run_id = Some(TASK_ID.into()));
    corrupt(|e| e.attempt_id = Some(format!("{}:attempt:1", e.task_run_id.as_ref().unwrap())));
    corrupt(|e| e.step_id = Some("step-1".into()));
    corrupt(|e| e.sequence_no = Some(10));
    corrupt(|e| e.occurred_at = "2026-01-01T00:00:02Z".into());
    corrupt(|e| e.recorded_at = "2026-01-01T00:00:03Z".into());
    corrupt(|e| e.payload = json!({"status":"running"}));
    corrupt(|e| e.payload["status"] = json!("completed"));
    corrupt(|e| e.payload["extra"] = Value::Null);
    corrupt(|e| e.payload["repair_publication"]["extra"] = Value::Null);
    corrupt(|e| e.payload["repair_publication"]["schema"] = json!("other"));
    corrupt(|e| e.payload["repair_publication"]["settlement_sequence"] = json!(9));
    corrupt(|e| e.payload["repair_publication"]["approval_request_id"] = json!("other"));
    corrupt(|e| e.payload["repair_publication"]["publication_sha256"] = json!(reference("other")));
    corrupt(|e| e.payload["repair_publication"]["after_sha256"] = json!(reference("other")));
    rows[10] = unchanged;
    assert!(StateStore::rebuild(&rows).is_err());
}

#[test]
fn repair_publication_requires_a_prior_successful_certain_in_budget_settlement() {
    for case in ["failed", "uncertain", "overrun", "early"] {
        let (project, mut debit, _) = repair_settlement(case == "failed");
        match case {
            "uncertain" => {
                debit.payload["output_tokens"] = Value::Null;
                let fields = &mut debit.payload["repair_settlement"];
                fields["usage_uncertain"] = json!(true);
                fields["local_charge_nusd"] = json!(1600);
            }
            "overrun" => {
                debit.payload["output_tokens"] = json!(101);
                let fields = &mut debit.payload["repair_settlement"];
                fields["reported_total_tokens"] = json!(111);
                fields["overrun"] = json!(true);
                fields["local_charge_nusd"] = json!(18 + 101 * 4);
            }
            _ => {}
        }
        append_valid_repair_settlement(&project, debit);
        let mut rows = EventLog::read_existing(project.config.events_path()).unwrap();
        let mut start = repair_publication_start(&rows, &reference("private-candidate"));
        if case == "early" {
            rows.pop();
            start.sequence_no = Some(10);
        }
        StateStore::rebuild(&rows).unwrap();
        rows.push(start);
        assert!(StateStore::rebuild(&rows).is_err(), "{case}");
    }
}

#[test]
fn repair_publication_excludes_duplicate_starts_and_competing_loop_bindings() {
    let (project, debit, _) = repair_settlement(false);
    append_valid_repair_settlement(&project, debit);
    let mut rows = EventLog::read_existing(project.config.events_path()).unwrap();
    let start = repair_publication_start(&rows, &reference("private-candidate"));
    let mut other = start.clone();
    other.payload = json!({"status":"running"});
    other.attempt_id = None;
    other.task_run_id = Some(TASK_ID.into());
    // Another task cannot take the reserved loop, even without the dedicated payload.
    rows.push(other.clone());
    assert!(StateStore::rebuild(&rows).is_err());
    rows.pop();
    rows.push(start.clone());
    StateStore::rebuild(&rows).unwrap();
    let mut duplicate = start.clone();
    duplicate.sequence_no = Some(12);
    rows.push(duplicate);
    assert!(StateStore::rebuild(&rows).is_err());
    // A fresh ordinary loop is valid for a different task only.
    other.sequence_no = Some(12);
    other.event_id = format!("{LOOP_ID}:started");
    other.aggregate_id = LOOP_ID.into();
    other.correlation_id = LOOP_ID.into();
    other.loop_run_id = Some(LOOP_ID.into());
    other.goal_id = Some(format!("goal-{LOOP_ID}"));
    rows[11] = other;
    StateStore::rebuild(&rows).unwrap();
    rows[11].task_run_id = start.task_run_id;
    assert!(StateStore::rebuild(&rows).is_err());
}

#[test]
fn repair_publication_rejects_reserved_loop_bound_to_another_task_before_overwrite() {
    let (project, debit, _) = repair_settlement(false);
    append_valid_repair_settlement(&project, debit);
    let mut rows = EventLog::read_existing(project.config.events_path()).unwrap();
    let mut start = repair_publication_start(&rows, &reference("candidate"));
    let loop_id = start.loop_run_id.clone().unwrap();

    // Another TaskRun explicitly claims the reserved loop ID before the P13
    // publication start. The publisher must reject instead of overwriting the
    // loop binding and hiding the cross-task conflict.
    let mut other = EventEnvelope::new(
        "task_run",
        "other-task-start",
        "task_run_started",
        "other-task",
        "other-correlation",
        json!({
            "budget": steerbox::domain::LoopBudget::new(1, 0, 0, 1, 0, 1, 1, 1),
            "workspace_ref": "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
        }),
    )
    .unwrap();
    other.sequence_no = Some(11);
    other.project_id = Some(project.config.project_ref.clone());
    other.goal_id = Some("other-goal".into());
    other.task_id = Some("other-task".into());
    other.task_run_id = Some("other-task".into());
    other.loop_run_id = Some(loop_id);
    other.occurred_at = "2026-01-01T00:00:03Z".into();
    other.recorded_at = other.occurred_at.clone();
    start.sequence_no = Some(12);
    rows.push(other);
    rows.push(start);
    assert!(matches!(
        StateStore::rebuild(&rows),
        Err(steerbox::state_store::StateStoreError::InvalidField { field, .. })
            if field == "repair_publication"
    ));
}

#[test]
fn publication_loop_never_owns_a_second_model_call() {
    let (project, debit, _) = repair_settlement(false);
    append_valid_repair_settlement(&project, debit);
    let mut rows = EventLog::read_existing(project.config.events_path()).unwrap();
    let start = repair_publication_start(&rows, &reference("candidate"));
    rows.push(start.clone());
    StateStore::rebuild(&rows).unwrap();
    for kind in [
        "model_call_started",
        "model_call_completed",
        "model_call_failed",
    ] {
        for aggregate_only in [false, true] {
            let mut other = start.clone();
            other.event_type = kind.into();
            other.event_id = format!("different:{kind}");
            other.task_run_id = Some("other".into());
            other.attempt_id = None;
            other.sequence_no = Some(12);
            other.payload = json!({"model_call_id":"different-call"});
            if aggregate_only {
                other.loop_run_id = None;
            } else {
                other.aggregate_type = "model_call".into();
                other.aggregate_id = "different-call".into();
            }
            let mut suffix = rows.clone();
            suffix.push(other.clone());
            assert!(StateStore::rebuild(&suffix).is_err(), "{kind}");
            other.sequence_no = None;
            StateStore::rebuild(std::slice::from_ref(&other)).unwrap();
            // Same ordinary event is a conflict even when the claim comes later.
            let mut prior = rows.clone();
            prior.insert(0, other);
            assert!(StateStore::rebuild(&prior).is_err(), "{kind} before claim");
        }
    }
}

#[test]
fn cold_start_reconciles_repair_settlement_for_both_outcomes_without_an_invoice() {
    for failed in [false, true] {
        let (project, event, record) = repair_settlement(failed);
        append_repair_outcome(&project, record);
        append_valid_repair_settlement(&project, event);
        let output = model_coverage(&project);
        assert!(output.status.success());
        let coverage: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(coverage["matched_success_calls"], u8::from(!failed));
        assert_eq!(coverage["matched_failure_calls"], u8::from(failed));
        let report = project.report_with_stores(&[], 2);
        assert_eq!(report["models"]["status"], "reconciled");
        assert_eq!(report["models"]["actual_cost"], "unknown");
        assert_eq!(report["models"]["by_task"][0]["coverage"], coverage);
        let run = &report["task_runs"][0];
        let reservation = &run["repair_reservation"];
        assert_eq!(reservation["status"], "locally_settled");
        assert_eq!(reservation["local_charge_nusd"], 34);
        assert_eq!(reservation["reserved_nusd"], 1600);
        assert_eq!(reservation["usage_uncertain"], false);
        assert_eq!(reservation["review_required"], true);
        assert_eq!(run["reported_token_budget"]["settled_calls"], 1);
        assert_eq!(run["reported_token_budget"]["known_total_tokens"], 14);
        assert_eq!(run["model_accounting"]["charged_calls"], 1);
        assert_eq!(run["model_accounting"]["without_settlement"], 0);
    }
}

#[test]
fn repair_settlement_preserves_unknown_usage_and_distinguishes_measured_zero() {
    for measured_zero in [false, true] {
        let (project, mut event, mut record) = repair_settlement(true);
        for field in ["input_tokens", "output_tokens"] {
            event.payload[field] = Value::Null;
            record[field] = Value::Null;
        }
        let settled = &mut event.payload["repair_settlement"];
        for field in [
            "reported_total_tokens",
            "reasoning_tokens",
            "cache_read_tokens",
            "cache_write_tokens",
        ] {
            settled[field] = Value::Null;
            record[field] = Value::Null;
        }
        settled["local_charge_nusd"] = json!(1600);
        settled["usage_uncertain"] = json!(true);
        if measured_zero {
            record["cache_read_tokens"] = json!(0);
        }
        append_repair_outcome(&project, record);
        append_valid_repair_settlement(&project, event);
        if measured_zero {
            assert_repair_coverage_conflict(&project);
        } else {
            let report = project.report_with_stores(&[], 2);
            let reservation = &report["task_runs"][0]["repair_reservation"];
            assert_eq!(reservation["status"], "locally_settled");
            assert_eq!(reservation["local_charge_nusd"], 1600);
            assert_eq!(reservation["usage_uncertain"], true);
            assert_eq!(report["models"]["actual_cost"], "unknown");
        }
    }
}

#[test]
fn consistent_repair_evidence_keeps_the_full_debit_for_contradictory_totals() {
    for failed in [false, true] {
        let (project, mut event, mut record) = repair_settlement(failed);
        record["reported_total_tokens"] = json!(514);
        let fields = &mut event.payload["repair_settlement"];
        fields["reported_total_tokens"] = json!(514);
        fields["local_charge_nusd"] = json!(2034);
        fields["usage_uncertain"] = json!(true);
        fields["overrun"] = json!(true);
        append_repair_outcome(&project, record);
        append_valid_repair_settlement(&project, event);
        let report = project.report_with_stores(&[], 2);
        assert_eq!(report["models"]["status"], "unresolved");
        assert_eq!(report["models"]["actual_cost"], "unknown");
        let run = &report["task_runs"][0];
        assert_eq!(run["model_accounting"]["review_required"], true);
        let reservation = &run["repair_reservation"];
        assert_eq!(reservation["local_charge_nusd"], 2034);
        assert_eq!(reservation["status"], "locally_settled");
        assert_eq!(reservation["usage_uncertain"], true);
        assert_eq!(reservation["overrun"], true);
    }
}

#[test]
fn repair_settlement_replay_rejects_a_changed_local_price() {
    let (project, mut event, record) = repair_settlement(false);
    append_repair_outcome(&project, record);
    event.payload["repair_settlement"]["local_charge_nusd"] = json!(35);
    let mut log = EventLog::open(project.config.events_path()).unwrap();
    assert_eq!(log.append(event).unwrap(), 10);
    assert!(StateStore::rebuild(&log.read_all().unwrap()).is_err());
    assert_repair_coverage_conflict(&project);
}

#[test]
fn repair_settlement_requires_every_usage_counter_and_output_digest_to_match() {
    for failed in [false, true] {
        for (field, value) in [
            ("input_tokens", json!(11)),
            ("output_tokens", json!(5)),
            ("reported_total_tokens", Value::Null),
            ("reasoning_tokens", json!(1)),
            ("cache_read_tokens", json!(2)),
            ("cache_write_tokens", json!(0)),
            (
                "output_artifact_ref",
                json!(reference("private-other-output")),
            ),
        ] {
            let (project, event, mut record) = repair_settlement(failed);
            record[field] = value;
            append_repair_outcome(&project, record);
            append_valid_repair_settlement(&project, event);
            assert_repair_coverage_conflict(&project);
        }
    }
}

#[test]
fn repair_settlement_requires_one_journal_row_in_the_correct_direction() {
    for failed in [false, true] {
        let (project, event, record) = repair_settlement(failed);
        append_valid_repair_settlement(&project, event);
        assert_repair_coverage_conflict(&project);

        let (_, _, mut opposite) = repair_settlement(!failed);
        // The temporary project's claim digest differs. Keep the original binding.
        for field in ["route_decision_id", "resolved_prompt_pack_id"] {
            opposite[field] = record[field].clone();
        }
        append_repair_outcome(&project, opposite);
        assert_repair_coverage_conflict(&project);
        let [ok, failure, ..] =
            ModelCallStore::storage_paths_for(project.config.model_calls_path());
        // Bypass writer exclusivity to simulate conflicting historical journals.
        append_jsonl(if failed { &failure } else { &ok }, &record).unwrap();
        assert_repair_coverage_conflict(&project);

        let (project, event, record) = repair_settlement(failed);
        append_valid_repair_settlement(&project, event);
        let [ok, failure, ..] =
            ModelCallStore::storage_paths_for(project.config.model_calls_path());
        for _ in 0..2 {
            append_jsonl(if failed { &failure } else { &ok }, &record).unwrap();
        }
        assert_repair_coverage_conflict(&project);
    }
}

#[test]
fn ordinary_coverage_keeps_its_existing_rules_without_repair_call_events() {
    let project = completed_retry_with_journal(3, 2, true);
    let before = model_coverage(&project);
    assert!(before.status.success());
    let mut log = EventLog::open(project.config.events_path()).unwrap();
    // A heartbeat after task completion fails replay, independently of the loop's call evidence.
    let heartbeat = retry_event(&project, "task_run_heartbeat", Some(RETRY), json!({}));
    log.append(heartbeat).unwrap();
    assert!(StateStore::rebuild(&log.read_all().unwrap()).is_err());
    let after = model_coverage(&project);
    assert!(after.status.success());
    assert_eq!(after.stdout, before.stdout);
}

#[test]
fn cold_start_rejects_repair_call_journal_identity_drift() {
    for (field, value) in [
        ("model_call_id", json!("private-other-call")),
        ("task_id", json!("private-other-task")),
        ("task_run_id", json!("private-other-run")),
        (
            "input_context_hash",
            json!(reference("private-other-input")),
        ),
        ("provider_id", json!("private-other-provider")),
        ("endpoint_id", json!("foreground:other")),
        ("model_id", json!("private-other-model")),
        ("route_decision_id", json!("private-other-route")),
        ("resolved_prompt_pack_id", json!("private-other-pack")),
    ] {
        for failed in [false, true] {
            let (project, start, end, mut record) = repair_invocation(failed);
            record[field] = value.clone();
            let mut log = EventLog::open(project.config.events_path()).unwrap();
            log.append(start).unwrap();
            append_repair_outcome(&project, record);
            log.append(end).unwrap();
            StateStore::rebuild(&log.read_all().unwrap()).unwrap();
            assert_repair_coverage_conflict(&project);
        }
    }
    // Failure records allow an absent hash in general, but a repair must bind it.
    let (project, start, _, mut record) = repair_invocation(true);
    record.as_object_mut().unwrap().remove("input_context_hash");
    EventLog::open(project.config.events_path())
        .unwrap()
        .append(start)
        .unwrap();
    append_repair_outcome(&project, record);
    assert_repair_coverage_conflict(&project);
}

#[test]
fn cold_start_repair_call_cannot_be_disguised_as_an_ordinary_loop() {
    for keep in ["both", "task_only", "call_only"] {
        let (project, mut start, mut end, mut record) = repair_invocation(false);
        start.payload.as_object_mut().unwrap().remove("schema");
        start.loop_run_id = Some(LOOP_ID.into());
        if keep == "task_only" {
            record["model_call_id"] = json!(CALL);
            start.payload["model_call_id"] = json!(CALL);
        } else if keep == "call_only" {
            record["task_run_id"] = json!(TASK_ID);
            start.task_run_id = Some(TASK_ID.into());
        }
        end.task_run_id.clone_from(&start.task_run_id);
        end.loop_run_id.clone_from(&start.loop_run_id);
        end.payload = start.payload.clone();
        let mut log = EventLog::open(project.config.events_path()).unwrap();
        log.append(start).unwrap();
        append_repair_outcome(&project, record);
        log.append(end).unwrap();
        assert_repair_coverage_conflict(&project);
    }
}

#[test]
fn cold_start_repair_call_journal_requires_a_dedicated_start() {
    for failed in [false, true] {
        let (project, _, _, record) = repair_invocation(failed);
        append_repair_outcome(&project, record);
        assert_repair_coverage_conflict(&project);
    }
}

#[test]
fn ordinary_repair_call_lookalike_is_allowed_until_a_real_claim_appears() {
    let (project, claim) = repair_parent_and_claim();
    let (_source, mut start, mut end, record) = repair_invocation(false);
    assert_eq!(start.task_run_id, claim.task_run_id);
    assert_eq!(
        record["model_call_id"],
        claim.payload["repair_claim"]["model_call_id"]
    );
    for event in [&mut start, &mut end] {
        event.project_id.clone_from(&claim.project_id);
        event.loop_run_id = Some(LOOP_ID.into());
        event.payload.as_object_mut().unwrap().remove("schema");
    }
    let mut log = EventLog::open(project.config.events_path()).unwrap();
    log.append(start.clone()).unwrap();
    append_repair_outcome(&project, record.clone());
    log.append(end.clone()).unwrap();
    let output = model_coverage(&project);
    assert!(output.status.success());
    let coverage: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(coverage["matched_success_calls"], 1);
    let report = project.report_with_stores(&[], 2);
    assert_eq!(report["models"]["status"], "reconciled");

    // The claim comes after both model events, with no dispatch to identify the call.
    log.append(claim).unwrap();
    assert_repair_coverage_conflict(&project);

    // A surviving dispatch must also prevent a downgrade if the claim is missing.
    let orphan = Project::new();
    let (_, mut dispatch) = repair_claim_and_dispatch();
    dispatch.project_id.clone_from(&start.project_id);
    let mut orphan_log = EventLog::open(orphan.config.events_path()).unwrap();
    orphan_log.append(dispatch).unwrap();
    orphan_log.append(start).unwrap();
    append_repair_outcome(&orphan, record);
    orphan_log.append(end).unwrap();
    assert_repair_coverage_conflict(&orphan);
}

#[test]
fn cold_start_rejects_repair_call_streaming_or_mismatched_journal_times() {
    for failed in [false, true] {
        let finish = if failed { "ended_at" } else { "completed_at" };
        let mut changes = vec![
            ("started_at", json!("2026-01-01T00:00:00Z")),
            (finish, json!("2026-01-01T00:00:00.999Z")),
            (finish, json!("2026-01-01T00:00:02.001Z")),
            (finish, json!("invalid-time")),
        ];
        if !failed {
            changes.push(("completed_at", Value::Null));
            changes.push(("streaming", json!(true)));
        }
        for (field, value) in changes {
            let (project, start, end, mut record) = repair_invocation(failed);
            record[field] = value;
            let mut log = EventLog::open(project.config.events_path()).unwrap();
            log.append(start).unwrap();
            append_repair_outcome(&project, record);
            log.append(end).unwrap();
            StateStore::rebuild(&log.read_all().unwrap()).unwrap();
            assert_repair_coverage_conflict(&project);
        }
    }
}

#[test]
fn cold_start_rejects_repair_call_without_dispatch_or_matching_schema() {
    let (_source, start, end, record) = repair_invocation(false);
    let orphan = Project::new();
    let mut log = EventLog::open(orphan.config.events_path()).unwrap();
    log.append(start).unwrap();
    append_repair_outcome(&orphan, record);
    log.append(end).unwrap();
    assert_repair_coverage_conflict(&orphan);

    for change in [
        "call",
        "hash",
        "ordinary_start",
        "ordinary_terminal",
        "ordinary_pair",
        "loop",
    ] {
        let (project, mut start, mut end, mut record) = repair_invocation(false);
        match change {
            // Even internally consistent evidence must match the original dispatch.
            "call" => {
                record["model_call_id"] = json!("private-other-call");
                start.payload["model_call_id"] = record["model_call_id"].clone();
                end.payload = start.payload.clone();
            }
            "hash" => {
                record["input_context_hash"] = json!(reference("private-other-input"));
                start.payload["input_hash"] = record["input_context_hash"].clone();
                end.payload = start.payload.clone();
            }
            "ordinary_start" => start.payload["schema"] = json!("other"),
            "ordinary_terminal" => end.payload["schema"] = json!("other"),
            "ordinary_pair" => {
                start.payload.as_object_mut().unwrap().remove("schema");
                end.payload = start.payload.clone();
            }
            "loop" => {
                start.loop_run_id = Some(LOOP_ID.into());
                end.loop_run_id = Some(LOOP_ID.into());
            }
            _ => unreachable!(),
        }
        let mut log = EventLog::open(project.config.events_path()).unwrap();
        log.append(start).unwrap();
        append_repair_outcome(&project, record);
        log.append(end).unwrap();
        assert_repair_coverage_conflict(&project);
    }
}

#[test]
fn cold_start_reports_repair_reservation_without_a_send_or_charge() {
    let (project, claim) = repair_parent_and_claim();
    let before = project.report(&[], 2);
    let parent = &before["task_runs"][0];
    assert_eq!(parent["attempt_status"], "failed");
    assert!(parent.get("repair_reservation").is_none());

    let call = claim.payload["repair_claim"]["model_call_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut log = EventLog::open(project.config.events_path()).unwrap();
    assert_eq!(log.append(claim).unwrap(), 6);
    let unsaved = project.report(&[], 2);
    assert_eq!(unsaved["sources"]["state"], "missing");
    StateStore::rebuild(&log.read_all().unwrap())
        .unwrap()
        .persist(project.config.state_path())
        .unwrap();
    drop(log);
    let report = project.report(&[], 2);
    assert_eq!(report["sources"]["state"], "matches");
    assert_eq!(report["task_runs"], unsaved["task_runs"]);
    let run = &report["task_runs"][0];
    assert_eq!(run["attempts_used"], 2);
    assert_eq!(run["parent_attempt_ref"], parent["current_attempt_ref"]);
    assert_eq!(
        run["repair_reservation"],
        json!({
            "status":"reserved",
            "model_call_ref":reference(&call), "failure_sequence":5,
            "reserved_nusd":1600, "review_required":true,
        })
    );
    assert!(!report.to_string().contains(&call));
    assert_eq!(run["budget"]["model_calls_used"], 0);
    assert_eq!(run["reported_token_budget"]["settled_calls"], 0);
    assert_eq!(run["model_accounting"], parent["model_accounting"]);
    assert_eq!(run["model_accounting"]["charged_calls"], 0);
    assert_eq!(run["model_accounting"]["without_settlement"], 0);
    assert_eq!(report["models"]["status"], "no_evidence");
    assert_eq!(report["models"]["actual_cost"], "unknown");

    append_jsonl(project.config.model_calls_path(), &json!({})).unwrap();
    let broken = project.report_with_stores(&[], 2);
    assert_eq!(broken["models"]["status"], "unavailable");
    let row = &broken["task_runs"][0];
    assert_eq!(row["repair_reservation"], run["repair_reservation"]);
    assert_eq!(row["model_accounting"]["review_required"], true);
    assert_eq!(
        row["model_accounting"].get("without_evidence"),
        Some(&Value::Null)
    );
}

#[test]
fn cold_start_reports_repair_dispatch_pending_without_delivery_or_authority() {
    let (project, dispatch) = repair_claim_and_dispatch();
    let held = project.report(&[], 2);
    let before = &held["task_runs"][0];
    let mut budget = before["budget"].clone();
    budget["steps_used"] = json!(1);
    budget["model_calls_used"] = json!(1);
    let mut log = EventLog::open(project.config.events_path()).unwrap();
    assert_eq!(log.append(dispatch.clone()).unwrap(), 7);
    let state = StateStore::rebuild(&log.read_all().unwrap()).unwrap();
    drop(log);

    for saved in [false, true] {
        if saved {
            state.persist(project.config.state_path()).unwrap();
        }
        let report = project.report(&[], 2);
        assert_eq!(report["sources"]["events"], "complete");
        assert_eq!(
            report["sources"]["state"],
            if saved { "matches" } else { "missing" }
        );
        assert_eq!(report["loops"], json!([]));
        assert_eq!(report["approvals"], json!([]));
        assert_eq!(report["models"]["status"], "no_evidence");
        assert_eq!(report["models"]["actual_cost"], "unknown");
        assert_eq!(report["task_runs"].as_array().unwrap().len(), 1);
        let run = &report["task_runs"][0];
        assert_eq!(run["current_attempt_ref"], before["current_attempt_ref"]);
        assert_eq!(run["attempt_status"], "running");
        assert_eq!(run["budget"], budget);
        assert_eq!(
            run["reported_token_budget"],
            before["reported_token_budget"]
        );
        assert_eq!(run["reported_token_budget"]["settled_calls"], 0);
        assert_eq!(run["reported_token_budget"]["known_total_tokens"], 0);
        assert_eq!(
            run["repair_reservation"],
            json!({
                "status":"dispatch_pending", "review_required":true,
                "model_call_ref":reference(dispatch.payload["model_call_id"].as_str().unwrap()),
                "failure_sequence":5, "reserved_nusd":1600,
            })
        );
        assert_eq!(
            run["model_accounting"],
            json!({
                "charged_calls":1, "without_start":1, "without_settlement":1,
                "without_evidence":1, "conflict":false, "review_required":true,
            })
        );
        let text = report.to_string();
        let preview = &dispatch.payload["repair_dispatch"]["preview"];
        for marker in [
            dispatch.aggregate_id.as_str(),
            "src/totals.rs",
            "openai-compatible-chat",
            r#""send_authorized":true"#,
            r#""disclosure_authorized":true"#,
            preview["review_sha256"].as_str().unwrap(),
            preview["input_hash"].as_str().unwrap(),
            preview["profile_sha256"].as_str().unwrap(),
        ] {
            assert!(!text.contains(marker), "report leaked dispatch data");
        }
    }
}

#[test]
fn cold_start_rejects_forged_repair_dispatch_even_with_a_valid_snapshot() {
    for (field, forged) in [
        (
            "diagnostic_sha256",
            json!(reference("private-other-diagnostic")),
        ),
        ("send_authorized", json!(true)),
        ("review_sha256", json!(reference("private-other-review"))),
    ] {
        let (project, mut dispatch) = repair_claim_and_dispatch();
        let mut log = EventLog::open(project.config.events_path()).unwrap();
        let mut valid = log.read_all().unwrap();
        dispatch.sequence_no = Some(7);
        valid.push(dispatch.clone());
        let state = StateStore::rebuild(&valid).unwrap();

        let preview = &mut dispatch.payload["repair_dispatch"]["preview"];
        preview[field] = forged;
        if field != "review_sha256" {
            // A self-consistent digest cannot replace reconstruction from the claim.
            preview.as_object_mut().unwrap().remove("review_sha256");
            preview["review_sha256"] = json!(reference(&preview.to_string()));
        }
        log.append(dispatch).unwrap();
        drop(log);
        for saved in [false, true] {
            if saved {
                state.persist(project.config.state_path()).unwrap();
            }
            let report = project.report(&[], 2);
            assert_eq!(report["sources"]["events"], "invalid_lifecycle", "{field}");
            assert_eq!(
                report["sources"]["state"],
                if saved { "not_compared" } else { "missing" }
            );
            assert_eq!(report["task_runs"], json!([]));
            assert_eq!(report["approvals"], json!([]));
            assert_eq!(report["models"]["actual_cost"], "unknown");
        }
    }
}

#[test]
fn cold_start_rejects_settlement_after_pending_repair_dispatch() {
    let (project, mut settlement) = repair_claim_and_dispatch();
    let mut log = EventLog::open(project.config.events_path()).unwrap();
    assert_eq!(log.append(settlement.clone()).unwrap(), 7);
    settlement.event_id = "private-settlement".into();
    settlement.event_type = "task_run_model_settled".into();
    settlement.payload = json!({
        "model_call_id":settlement.payload["model_call_id"], "input_tokens":3, "output_tokens":2,
    });
    assert_eq!(log.append(settlement).unwrap(), 8);
    drop(log);
    let report = project.report(&[], 2);
    assert_eq!(report["sources"]["events"], "invalid_lifecycle");
    assert_eq!(report["task_runs"], json!([]));
    assert_eq!(report["models"]["actual_cost"], "unknown");
}

#[test]
fn cold_start_rejects_invalid_repair_history_even_with_a_valid_saved_hold() {
    for tamper_amount in [true, false] {
        let (project, mut claim) = repair_parent_and_claim();
        let mut log = EventLog::open(project.config.events_path()).unwrap();
        let mut valid = log.read_all().unwrap();
        claim.sequence_no = Some(6);
        valid.push(claim.clone());
        StateStore::rebuild(&valid)
            .unwrap()
            .persist(project.config.state_path())
            .unwrap();
        if tamper_amount {
            claim.payload["repair_claim"]["reserved_nusd"] = json!(1);
        } else {
            log.append(claim.clone()).unwrap();
            claim.event_id = "private-heartbeat".into();
            claim.event_type = "task_run_heartbeat".into();
            claim.payload = json!({});
        }
        log.append(claim).unwrap();
        drop(log);
        let report = project.report(&[], 2);
        assert_eq!(report["sources"]["events"], "invalid_lifecycle");
        assert_eq!(report["sources"]["state"], "not_compared");
        assert_eq!(report["task_runs"], json!([]));
    }
}

#[test]
fn cold_start_rejects_parent_start_for_retry_charge() {
    let (project, budget, mut started) = charged_retry(Some(20));
    started.attempt_id = Some(PARENT.into());
    EventLog::open(project.config.events_path())
        .unwrap()
        .append(started)
        .unwrap();
    let report = project.report(&[], 2);
    let row = &report["task_runs"][0];
    assert_eq!(row["current_attempt_ref"], reference(RETRY));
    assert_eq!(row["budget"], json!(budget));
    let accounting = &row["model_accounting"];
    assert_eq!(accounting["charged_calls"], 1);
    assert_eq!(accounting["without_start"], 1);
    assert_eq!(accounting["without_settlement"], 1);
    assert_eq!(accounting["without_evidence"], 1);
    assert_eq!(accounting["conflict"], true);
    assert_eq!(accounting["review_required"], true);
}

fn completed_retry_with_journal(input: u64, output: u64, model_terminal: bool) -> Project {
    let (project, _, started) = charged_retry(Some(20));
    let mut log = EventLog::open(project.config.events_path()).unwrap();
    let mut completed = started.clone();
    log.append(started).unwrap();
    completed.event_type = "model_call_completed".into();
    completed.event_id = "private-step:model_completed".into();
    completed.payload = json!({
        "model_call_id": CALL, "model_id": "private-model",
        "provider_id": "private-provider", "endpoint_id": "private-endpoint",
        "route_decision_id": "private-route", "resolved_prompt_pack_id": "private-pack",
        "input_context_hash": "private-hash", "output_artifact_ref": "private-artifact",
        "decision": "complete_loop", "summary": "private-result"
    });
    let record = serde_json::from_value(json!({
        "model_call_id": CALL, "task_id": "private-task", "task_run_id": TASK_ID,
        "agent_role": "reviewer", "model_id": "private-model",
        "provider_id": "private-provider", "endpoint_id": "private-endpoint",
        "route_decision_id": "private-route", "resolved_prompt_pack_id": "private-pack",
        "input_context_hash": "private-hash", "output_artifact_ref": "private-artifact",
        "input_tokens": input, "output_tokens": output, "streaming": false,
        "finish_reason": "stop", "tool_call_count": 0, "verification_status": "not_run",
        "started_at": completed.occurred_at, "created_at": completed.occurred_at
    }))
    .unwrap();
    ModelCallStore::open(project.config.model_calls_path())
        .unwrap()
        .append(&record)
        .unwrap();
    let mut closed = completed.clone();
    closed.event_type = "loop_completed".into();
    closed.event_id = "private-loop:completed".into();
    closed.payload = json!({"status":"completed"});
    if model_terminal {
        log.append(completed).unwrap();
    }
    let event = |kind: &str, payload| retry_event(&project, kind, Some(RETRY), payload);
    for row in [
        closed,
        event(
            "task_run_model_settled",
            json!({"model_call_id":CALL, "input_tokens":3, "output_tokens":2}),
        ),
        event(
            "attempt_finished",
            json!({
                "status":"succeeded", "verification_status":"not_run",
                "artifact_refs":[], "evidence_refs":[]
            }),
        ),
        event("task_run_succeeded", json!({})),
    ] {
        log.append(row).unwrap();
    }
    StateStore::rebuild(&log.read_all().unwrap())
        .unwrap()
        .persist(project.config.state_path())
        .unwrap();
    project
}

fn settled_accounting(report: &Value) -> &Value {
    assert_eq!(report["sources"]["state"], "matches");
    assert_eq!(report["loops"][0]["status"], "completed");
    let run = &report["task_runs"][0];
    assert_eq!(run["status"], "succeeded");
    assert_eq!(run["current_attempt_ref"], reference(RETRY));
    assert_eq!(run["reported_token_budget"]["known_input_tokens"], 3);
    assert_eq!(run["reported_token_budget"]["known_output_tokens"], 2);
    assert_eq!(run["reported_token_budget"]["settled_calls"], 1);
    let accounting = &run["model_accounting"];
    assert_eq!(accounting["charged_calls"], 1);
    assert_eq!(accounting["without_start"], 0);
    assert_eq!(accounting["without_settlement"], 0);
    accounting
}

#[test]
fn cold_start_matches_settlement_to_model_journal() {
    let project = completed_retry_with_journal(3, 2, true);
    let report = project.report_with_stores(&[], 0);
    assert_eq!(report["models"]["status"], "reconciled");
    let model = &report["models"]["by_task"][0];
    assert_eq!(model["task_run_ref"], reference(TASK_ID));
    assert_eq!(model["coverage"]["matched_success_calls"], 1);
    let accounting = settled_accounting(&report);
    assert_eq!(accounting["without_evidence"], 0);
    assert_eq!(accounting["conflict"], false);
    assert_eq!(accounting["review_required"], false);
}

fn rewrite_retry_history(project: &Project, edit: impl FnOnce(&mut Vec<EventEnvelope>)) {
    let path = project.config.events_path();
    let mut events = EventLog::open(&path).unwrap().read_all().unwrap();
    edit(&mut events);
    let mut bytes = Vec::new();
    for (index, event) in events.iter_mut().enumerate() {
        event.sequence_no = Some(index as u64 + 1);
        serde_json::to_writer(&mut bytes, event).unwrap();
        bytes.push(b'\n');
    }
    fs::write(path, bytes).unwrap();
    StateStore::rebuild(&events)
        .unwrap()
        .persist(project.config.state_path())
        .unwrap();
}

#[test]
fn cold_start_rejects_unbacked_initial_model_charges() {
    let project = completed_retry_with_journal(3, 2, true);
    rewrite_retry_history(&project, |events| {
        let start = events
            .iter_mut()
            .find(|e| e.event_type == "task_run_started")
            .unwrap();
        start.payload["budget"]["steps_used"] = json!(1);
        start.payload["budget"]["model_calls_used"] = json!(1);
    });
    let report = project.report_with_stores(&[], 2);
    assert_eq!(report["models"]["status"], "reconciled");
    assert_eq!(report["task_runs"][0]["budget"]["model_calls_used"], 2);
    let accounting = settled_accounting(&report);
    assert_eq!(accounting["conflict"], true);
    assert_eq!(accounting["review_required"], true);
}

#[test]
fn cold_start_checks_first_model_binding_of_retry_attempt() {
    for field in ["route_decision_id", "resolved_prompt_pack_id"] {
        let project = completed_retry_with_journal(3, 2, true);
        rewrite_retry_history(&project, |events| {
            let attempt = events
                .iter_mut()
                .find(|e| {
                    e.event_type == "attempt_started" && e.attempt_id.as_deref() == Some(RETRY)
                })
                .unwrap();
            attempt.payload[field] = json!("private-mismatch");
        });
        let report = project.report_with_stores(&[], 2);
        assert_eq!(report["models"]["status"], "reconciled");
        let accounting = settled_accounting(&report);
        assert_eq!(accounting["conflict"], true, "{field}");
        assert_eq!(accounting["review_required"], true);
    }
}

#[test]
fn cold_start_checks_headroom_even_when_settlements_lag() {
    use steerbox::model_contracts::ModelCallRecord;

    // The second call can overshoot, but must start with headroom after the first five tokens.
    for (inherited, limit, conflict) in [(0, 5, true), (0, 6, false), (5, 10, true), (5, 11, false)]
    {
        let project = completed_retry_with_journal(3, 2, true);
        let path = project.config.model_calls_path();
        let mut second: ModelCallRecord =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        second.model_call_id = "private-second-call".into();
        second.resolved_prompt_pack_id = "private-second-pack".into();
        second.input_tokens = Some(1);
        second.output_tokens = Some(1);
        ModelCallStore::open(path).unwrap().append(&second).unwrap();
        rewrite_retry_history(&project, |events| {
            for event in events.iter_mut() {
                if matches!(
                    event.event_type.as_str(),
                    "task_run_started" | "model_call_started"
                ) {
                    event.payload["reported_token_limit"] = json!(limit);
                }
                if inherited != 0 && event.event_type == "task_run_started" {
                    event.payload["repair"] = json!({
                        "parent_loop_run_id": "private-parent", "parent_task_run_id": "private-prior-run",
                        "usage": {"model_call_id":"call-private-parent-step-1", "input_tokens":3, "output_tokens":2}
                    });
                }
            }
            let first: Vec<_> = events
                .iter()
                .filter(|e| e.payload["model_call_id"] == CALL)
                .cloned()
                .collect();
            assert_eq!(first.len(), 4);
            for mut event in first {
                event.event_id.push_str(":second");
                event.payload["model_call_id"] = json!(second.model_call_id);
                if event.payload.get("resolved_prompt_pack_id").is_some() {
                    event.payload["resolved_prompt_pack_id"] =
                        json!(second.resolved_prompt_pack_id);
                }
                let before = if event.event_type == "task_run_model_settled" {
                    event.payload["input_tokens"] = json!(1);
                    event.payload["output_tokens"] = json!(1);
                    "attempt_finished"
                } else {
                    "loop_completed"
                };
                let pos = events.iter().rposition(|e| e.event_type == before).unwrap();
                events.insert(pos, event);
            }
        });
        let report = project.report_with_stores(&[], if conflict { 2 } else { 0 });
        assert_eq!(report["sources"]["state"], "matches");
        assert_eq!(report["models"]["status"], "reconciled");
        let run = &report["task_runs"][0];
        assert_eq!(
            run["reported_token_budget"]["known_total_tokens"],
            inherited + 7
        );
        assert_eq!(run["budget"]["model_calls_used"], 2);
        let accounting = &run["model_accounting"];
        assert_eq!(accounting["charged_calls"], 2);
        assert_eq!(accounting["without_settlement"], 0);
        assert_eq!(accounting["conflict"], conflict);
        assert_eq!(accounting["review_required"], conflict);
    }
}

#[test]
fn cold_start_detects_model_start_limit_mismatch_after_rebuild() {
    let project = completed_retry_with_journal(3, 2, true);
    let path = project.config.events_path();
    let mut events = EventLog::open(&path).unwrap().read_all().unwrap();
    let start = events
        .iter_mut()
        .find(|event| event.event_type == "model_call_started")
        .unwrap();
    assert_eq!(start.payload["model_call_id"], CALL);
    assert_eq!(start.payload["reported_token_limit"], 20);
    start.payload["reported_token_limit"] = json!(1);
    StateStore::rebuild(&events).unwrap();
    let mut bytes = Vec::new();
    for event in &events {
        serde_json::to_writer(&mut bytes, event).unwrap();
        bytes.push(b'\n');
    }
    fs::write(path, bytes).unwrap();

    let report = project.report_with_stores(&[], 2);
    assert_eq!(report["sources"]["state"], "matches");
    let run = &report["task_runs"][0];
    assert_eq!(run["reported_token_budget"]["limit"], 20);
    assert_eq!(run["model_accounting"]["conflict"], true);
    assert_eq!(run["model_accounting"]["review_required"], true);
}

#[test]
fn cold_start_does_not_infer_usage_conflict_from_an_invalid_success() {
    use steerbox::model_contracts::ModelCallRecord;

    let project = completed_retry_with_journal(3, 2, true);
    let path = project.config.model_calls_path();
    let mut record: ModelCallRecord = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    record.validate().unwrap();
    assert_eq!(record.model_call_id, CALL);
    assert_eq!(
        (record.input_tokens, record.output_tokens),
        (Some(3), Some(2))
    );
    record.model_id.clear();
    record.input_tokens = Some(2);
    record.output_tokens = Some(3);
    assert!(record.validate().is_err());
    let mut bytes = serde_json::to_vec(&record).unwrap();
    bytes.push(b'\n');
    fs::write(path, bytes).unwrap();

    let report = project.report_with_stores(&[], 2);
    assert_eq!(report["sources"]["model_calls"], "complete");
    assert_eq!(report["models"]["status"], "invalid");
    let accounting = settled_accounting(&report);
    assert_eq!(accounting.get("without_evidence"), Some(&Value::Null));
    assert_eq!(accounting["conflict"], false);
    assert_eq!(accounting["review_required"], true);
}

#[test]
fn cold_start_requires_task_review_when_only_model_terminal_is_missing() {
    let project = completed_retry_with_journal(3, 2, false);
    let report = project.report_with_stores(&[], 2);
    assert_eq!(report["models"]["status"], "unresolved");
    let coverage = &report["models"]["by_task"][0]["coverage"];
    assert_eq!(coverage["matched_success_calls"], 1);
    assert_eq!(coverage["started_without_model_terminal"], 1);
    let accounting = settled_accounting(&report);
    assert_eq!(accounting["without_evidence"], 0);
    assert_eq!(accounting["review_required"], true);
}

#[test]
fn cold_start_detects_swapped_journal_tokens_despite_equal_total() {
    let project = completed_retry_with_journal(2, 3, true);
    let report = project.report_with_stores(&[], 2);
    assert_eq!(report["models"]["status"], "reconciled");
    let accounting = settled_accounting(&report);
    assert_eq!(accounting["without_evidence"], 0);
    assert_eq!(accounting["conflict"], true);
    assert_eq!(accounting["review_required"], true);
}

#[test]
fn cold_start_keeps_evidence_unknown_if_either_model_journal_is_corrupt() {
    for (index, source) in ["model_calls", "model_failures"].into_iter().enumerate() {
        let project = completed_retry_with_journal(3, 2, true);
        let paths = ModelCallStore::storage_paths_for(project.config.model_calls_path());
        // Keep the valid success row; neither journal permits partial reconciliation.
        append_jsonl(&paths[index], &json!({})).unwrap();
        let report = project.report_with_stores(&[], 2);
        assert_eq!(report["sources"][source], "invalid");
        assert_eq!(report["models"]["status"], "unavailable");
        let accounting = settled_accounting(&report);
        assert_eq!(accounting.get("without_evidence"), Some(&Value::Null));
        assert_eq!(accounting["conflict"], false);
        assert_eq!(accounting["review_required"], true);
    }
}

#[test]
fn interrupted_running_loop_has_unknown_liveness() {
    for saved in [false, true] {
        let project = Project::new();
        project.history(&["loop_started"], saved);
        let report = project.report(&[TIMEOUT, "1"], 2);
        assert_eq!(
            report["sources"]["state"],
            if saved { "matches" } else { "missing" }
        );
        assert_loop(&report, "running", 1);
        assert_eq!(report["loops"][0]["liveness"], "unknown");
    }
}

#[test]
fn human_pause_survives_cold_start() {
    for saved in [false, true] {
        let project = Project::new();
        project.history(&["loop_started", "loop_paused"], saved);
        let report = project.report(&[], 2);
        assert_eq!(
            report["sources"]["state"],
            if saved { "matches" } else { "missing" }
        );
        assert_loop(&report, "paused", 2);
        assert_eq!(report["loops"][0]["manual_takeover"], false);
    }
}

#[test]
fn submitted_takeover_survives_cold_start_without_granting_resume() {
    use steerbox::domain::GoalContract;
    use steerbox::loop_controller::{LoopControllerError, ReadOnlyLoopController};

    let project = Project::new();
    let config = &project.config;
    let inbox = UserCommandInbox::open(config.commands_path());
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(config.events_path()).unwrap(),
        GoalContract::new(
            "private-goal",
            &config.project_ref,
            "inspect",
            vec![],
            vec![],
            vec![],
        ),
        LOOP_ID,
        TASK_ID,
        LoopBudget::new(1, 0, 0, 1, 0, 1, 1, 1),
    )
    .unwrap()
    .with_command_inbox(inbox);
    let output = Command::new(env!("CARGO_BIN_EXE_steerbox"))
        .env_clear()
        .args(["command", "takeover"])
        .arg(config.config_path())
        .args([LOOP_ID, "private-command", "private-actor"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let receipt: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(receipt["status"], "pending");
    assert_eq!(receipt["command_kind"], "takeover");
    assert_eq!(receipt["loop_run_id"], LOOP_ID);
    assert_eq!(receipt["task_run_id"], TASK_ID);
    assert_eq!(receipt["payload_omitted"], true);
    assert!(matches!(
        controller.run_observation("step", "must not run"),
        Err(LoopControllerError::Paused)
    ));
    drop(controller);
    // Re-submitting the equivalent JSON intent returns the original receipt.
    let before = snapshot(project.root.path());
    let retry = UserCommand::new(
        "private-command",
        "private-actor",
        &config.project_ref,
        "private-goal",
        TASK_ID,
        LOOP_ID,
        CommandKind::Takeover,
        "private-command",
        json!({}),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_steerbox"))
        .env_clear()
        .args(["command", "submit"])
        .arg(config.config_path())
        .arg(serde_json::to_string(&retry).unwrap())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let repeated: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(repeated["requested_at"], receipt["requested_at"]);
    assert_eq!(repeated["status"], "applied");
    assert_eq!(snapshot(project.root.path()), before);
    let history = EventLog::read_existing(config.events_path()).unwrap();
    assert_eq!(history.len(), 5);
    let query = steerbox::execution_query::ExecutionQuery::from_events(&history).unwrap();
    assert!(query.record(LOOP_ID).unwrap().manual_takeover);
    let state = StateStore::rebuild(&history).unwrap();
    for saved in [false, true] {
        if saved {
            state.persist(config.state_path()).unwrap();
            assert_eq!(StateStore::load(config.state_path()).unwrap(), state);
        }
        let report = project.report_with_stores(&[], 2);
        assert_loop(&report, "paused", 3);
        assert_eq!(report["loops"][0]["manual_takeover"], true);
        assert_eq!(report["commands"][0]["kind"], "takeover");
        assert_eq!(report["commands"][0]["status"], "applied");
        assert_eq!(
            report["sources"]["state"],
            if saved { "matches" } else { "missing" }
        );
    }
}

#[test]
fn missing_events_require_review_without_initializing_stores() {
    let project = Project::new();
    let report = project.report(&[], 2);
    assert_eq!(report["sources"]["events"], "missing");
    assert_eq!(report["actions"].get("recovery_alerts"), Some(&Value::Null));
    assert!(report["loops"].as_array().unwrap().is_empty());
    assert_eq!(report["models"]["status"], "unavailable");
    assert_eq!(report["models"]["by_task"], json!([]));
}

#[test]
fn missing_events_do_not_hide_pause_consumption_or_supervision() {
    let project = Project::new();
    project.pending_pause();
    let config = &project.config;
    let mut approval = json!({
        "request": {
            "request_id": "private-request", "project_id": config.project_ref,
            "session_id": LOOP_ID, "task_run_id": TASK_ID, "tool_id": "edit_markdown",
            "capability": "private-capability", "data_class": "metadata_only",
            "summary": "private-reason", "created_at": "2026-01-01T00:00:00Z",
            "expires_at": "2026-01-01T00:10:00Z"
        },
        "status": "pending", "scope": null, "resolved_at": null
    });
    append_jsonl(config.approvals_path(), &approval).unwrap();
    approval["scope"] = json!("once");
    approval["resolved_at"] = json!("2026-01-01T00:01:00Z");
    for status in ["approved", "consumed"] {
        approval["status"] = json!(status);
        append_jsonl(config.approvals_path(), &approval).unwrap();
    }

    let watches = WatchStore::new(config.events_path().with_file_name("agent-watch.json"));
    let mut started = AgentWatch::queued(
        "private-worker",
        TASK_ID,
        "private-attempt",
        "private-provider",
        "private-account",
        1,
    )
    .unwrap();
    started.start_attempt("private-attempt", 2).unwrap();
    watches.register(started).unwrap();
    let mut paused = AgentWatch::new(
        "private-watcher",
        "private-other-task",
        "private-provider",
        "private-account",
        1,
    )
    .unwrap();
    paused.pause(2).unwrap();
    watches.register(paused).unwrap();

    let report = project.report_with_stores(&[TIMEOUT, "1"], 2);
    assert_eq!(report["sources"]["events"], "missing");
    for key in ["commands", "approvals", "agents"] {
        assert_eq!(report["sources"][key], "complete");
    }
    assert_eq!(report["commands"].as_array().unwrap().len(), 1);
    let command = &report["commands"][0];
    assert_eq!(command["kind"], "pause");
    assert_eq!(command["status"], "pending");
    assert_refs(command, &["command_ref", "loop_ref"]);
    assert_eq!(report["approvals"].as_array().unwrap().len(), 1);
    let grant = &report["approvals"][0];
    assert_eq!(grant["status"], "consumed");
    assert_eq!(grant["outcome"], "unknown");
    assert_refs(grant, &["request_ref"]);

    let agents = report["agents"].as_array().unwrap();
    assert_eq!(agents.len(), 2);
    let running = agents.iter().find(|a| a["status"] == "running").unwrap();
    let paused = agents.iter().find(|a| a["status"] == "paused").unwrap();
    assert_refs(running, &["task_ref", "attempt_ref"]);
    assert_eq!(running["phase"], "started");
    assert_eq!(running["lost"], true);
    assert_eq!(running["paused"], false);
    assert_eq!(running["side_effect_unknown"], false);
    assert_refs(paused, &["task_ref"]);
    assert_eq!(paused["paused"], true);
    assert_eq!(paused["lost"], false);
    assert_eq!(paused["side_effect_unknown"], false);
}

#[test]
fn conflicting_intent_for_one_command_id_invalidates_history() {
    let project = Project::new();
    project.history(&["loop_started", "loop_completed"], true);
    let mut conflicting = project.pending_pause();
    conflicting.command.command_kind = CommandKind::Resume;
    append_jsonl(project.config.commands_path(), &conflicting).unwrap();
    let report = project.report_with_stores(&[], 2);
    assert_eq!(report["sources"]["commands"], "invalid");
}

#[test]
fn symlinked_model_journal_is_neither_complete_nor_missing() {
    let project = Project::new();
    project.history(&["loop_started", "loop_completed"], true);
    let target = project.root.path().join("private-journal");
    fs::write(&target, b"").unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
    let journal = project.config.model_calls_path();
    fs::create_dir_all(journal.parent().unwrap()).unwrap();
    symlink(target, journal).unwrap();
    let report = project.report_with_stores(&[], 2);
    let status = report["sources"]["model_calls"].as_str().unwrap();
    assert!(!matches!(status, "complete" | "missing" | ""));
}

#[test]
fn corrupt_or_unsealed_tail_overrides_a_clean_completed_projection() {
    let project = Project::new();
    project.history(&["loop_started", "loop_completed"], true);
    let path = project.config.events_path();
    let mut history = fs::read(&path).unwrap();
    let mut malformed = history.clone();
    malformed.extend_from_slice(b"{private-broken-tail}\n");
    assert_eq!(history.pop(), Some(b'\n'));
    for corrupt in [malformed, history] {
        fs::write(&path, corrupt).unwrap();
        let report = project.report(&[], 2);
        let status = report["sources"]["events"].as_str().unwrap();
        assert!(!matches!(status, "complete" | "missing" | ""));
    }
}

#[test]
fn completed_write_requires_its_own_effect_chain() {
    for tool in ["edit_source", "edit_markdown"] {
        for owner in [LOOP_ID, "private-other"] {
            check_write_evidence(tool, owner);
        }
    }
}

#[test]
fn pending_markdown_checkpoint_diagnostic_is_read_only_and_conservative() {
    for scenario in [
        "matched",
        "missing",
        "wrong_goal",
        "wrong_step",
        "wrong_hash",
        "wrong_path",
        "wrong_time",
        "wrong_project",
        "missing_effect",
        "wrong_effect",
        "duplicate_effect",
        "bad_effect_order",
        "duplicate",
        "corrupt",
        "unsealed",
        "legacy",
        "checkpoint_only",
        "missing_tool",
    ] {
        let project = Project::new();
        let mut log = EventLog::open(project.config.events_path()).unwrap();
        for (kind, suffix) in [
            ("loop_started", "start"),
            ("model_action_started", "action_started"),
        ] {
            if scenario == "checkpoint_only" && kind == "model_action_started" {
                continue;
            }
            let mut event = EventEnvelope::new(
                "loop_run",
                format!("private-step:{suffix}"),
                kind,
                LOOP_ID,
                "private-correlation",
                json!({"tool_id":"edit_markdown","action_id":"private-action"}),
            )
            .unwrap();
            event.project_id = Some(if scenario == "wrong_project" {
                "private-other-project".into()
            } else {
                project.config.project_ref.clone()
            });
            event.goal_id = Some("private-goal".into());
            event.task_run_id = Some(TASK_ID.into());
            event.loop_run_id = Some(LOOP_ID.into());
            log.append(event).unwrap();
        }
        StateStore::rebuild(&log.read_all().unwrap())
            .unwrap()
            .persist(project.config.state_path())
            .unwrap();
        if scenario != "checkpoint_only" && scenario != "missing_tool" {
            append_jsonl(project.config.tool_calls_path(), &json!({
                "tool_call_id":format!("{LOOP_ID}:tool:2:private-step:edit_markdown"),
                "tool_id":"edit_markdown", "project_id":if scenario == "wrong_project" { "private-other-project" } else { &project.config.project_ref },
                "goal_id":"private-goal", "task_run_id":TASK_ID, "loop_run_id":LOOP_ID,
                "step_id":"private-step", "side_effect_class":"workspacewrite", "status":"started",
                "summary":"private-summary", "created_at":"2026-01-01T00:00:00Z"
            })).unwrap();
        }
        if scenario != "missing_effect"
            && scenario != "checkpoint_only"
            && scenario != "missing_tool"
        {
            let effect = json!({
                "side_effect_id":"private-step:side-effect",
                "goal_id":if scenario == "wrong_effect" { "private-other" } else { "private-goal" },
                "loop_run_id":LOOP_ID, "tool_id":"edit_markdown", "class":"workspace_write",
                "status":if scenario == "bad_effect_order" { "completed" } else { "started" },
                "summary":"private-summary", "created_at":chrono::Utc::now().to_rfc3339()
            });
            append_jsonl(project.config.side_effects_path(), &effect).unwrap();
            if scenario == "duplicate_effect" {
                append_jsonl(project.config.side_effects_path(), &effect).unwrap();
            }
        }
        let hash = format!("sha256:{}", "a".repeat(64));
        let mut checkpoint = json!({
            "checkpoint_id":"private-step:checkpoint:before-write", "goal_id":"private-goal",
            "loop_run_id":LOOP_ID, "step_id":"private-step", "files":["private-document.md"],
            "diff_boundary":format!("before={hash};after=pending"),
            "recoverability":"local_workspace_restore_or_escalate",
            "side_effect_refs":["private-step:side-effect"], "created_at":"2026-01-01T00:00:00Z",
            "expected_after_hash":hash
        });
        match scenario {
            "wrong_goal" => checkpoint["goal_id"] = json!("private-other"),
            "wrong_step" => checkpoint["step_id"] = json!("private-other"),
            "wrong_hash" => checkpoint["expected_after_hash"] = json!("invalid"),
            "wrong_path" => checkpoint["files"] = json!(["../private-document.md"]),
            "wrong_time" => checkpoint["created_at"] = json!("9999-01-01T00:00:00Z"),
            "legacy" => {
                checkpoint
                    .as_object_mut()
                    .unwrap()
                    .remove("expected_after_hash");
            }
            _ => {}
        }
        let path = project.config.checkpoints_path();
        if scenario != "missing" {
            append_jsonl(&path, &checkpoint).unwrap();
            if scenario == "duplicate" {
                append_jsonl(&path, &checkpoint).unwrap();
            }
            if scenario == "corrupt" {
                fs::write(&path, b"{invalid}\n").unwrap();
            }
            if scenario == "unsealed" {
                fs::write(&path, serde_json::to_vec(&checkpoint).unwrap()).unwrap();
            }
        }
        let report = project.report_with_stores(&[], 2);
        let rows = report["actions"]["pending_markdown_checkpoints"]
            .as_array()
            .unwrap();
        assert_eq!(rows.len(), 1, "{scenario}");
        assert_eq!(
            rows[0]["checkpoint_status"],
            if scenario == "matched" {
                "matched"
            } else {
                "unknown"
            },
            "{scenario}"
        );
        assert_eq!(rows[0]["workspace_state"], "unknown");
        assert_eq!(rows[0]["verification_status"], "unconfirmed");
        assert_eq!(rows[0]["review_required"], true);
        assert_eq!(rows[0]["resume_authorized"], false);
        assert_eq!(rows[0]["checkpoint_ref"].is_string(), scenario == "matched");
    }
}

fn check_write_evidence(tool: &str, owner: &str) -> Project {
    let project = Project::new();
    let (start, end) = if tool == "edit_source" {
        (
            ("source_patch_started", "publish"),
            ("source_bytes_verified", "bytes_verified"),
        )
    } else {
        (
            ("model_action_started", "action_started"),
            ("file_change_recorded", "file_change_recorded"),
        )
    };
    let mut log = steerbox::event_log::EventLog::open(project.config.events_path()).unwrap();
    let mut events = vec![("loop_started", "start"), start, end];
    if tool == "edit_markdown" {
        events.extend([
            ("tool_call_requested", "verification:tool_requested"),
            ("tool_call_completed", "verification:tool_completed"),
            ("model_action_verified", "action_verified"),
        ]);
    }
    events.push(("loop_completed", "end"));
    for (kind, suffix) in events {
        let event_tool = if matches!(kind, "tool_call_requested" | "tool_call_completed") {
            "markdown_link_check"
        } else {
            tool
        };
        let mut event = EventEnvelope::new(
            "loop_run",
            format!("private-step:{suffix}"),
            kind,
            LOOP_ID,
            "private-correlation",
            json!({"tool_id":event_tool,"side_effect_class":if event_tool == "markdown_link_check" { "none" } else { "workspace_write" },
                "action_id":"private-action", "verifier_tool_id":"markdown_link_check", "verification_sequence":5,
                "path":"private-document.md", "executed":true,
                "recipe_ref":if event_tool == "markdown_link_check" { "markdown-link-check" } else { "markdown-edit-workspace" }}),
        )
        .unwrap();
        event.project_id = Some(project.config.project_ref.clone());
        event.goal_id = Some("private-goal".into());
        event.task_run_id = Some(TASK_ID.into());
        event.loop_run_id = Some(LOOP_ID.into());
        log.append(event).unwrap();
    }
    StateStore::rebuild(&log.read_all().unwrap())
        .unwrap()
        .persist(project.config.state_path())
        .unwrap();
    if tool == "edit_markdown" {
        let events = log.read_all().unwrap();
        let hash = format!("sha256:{}", "a".repeat(64));
        let before = json!({
            "checkpoint_id":"private-step:checkpoint:before-write", "goal_id":"private-goal",
            "loop_run_id":LOOP_ID, "step_id":"private-step", "files":["private-document.md"],
            "diff_boundary":format!("before={hash};after=pending"),
            "recoverability":"local_workspace_restore_or_escalate", "side_effect_refs":["private-step:side-effect"],
            "created_at":"2026-01-01T00:00:00Z", "expected_after_hash":hash
        });
        let after = json!({
            "checkpoint_id":"private-step:checkpoint:after-write", "goal_id":"private-goal",
            "loop_run_id":LOOP_ID, "step_id":"private-step", "files":["private-document.md"],
            "diff_boundary":format!("before={hash};after={hash}"),
            "recoverability":"verified_local_workspace_restore_or_escalate", "side_effect_refs":["private-step:side-effect"],
            "created_at":events[2].occurred_at
        });
        append_jsonl(project.config.checkpoints_path(), &before).unwrap();
        append_jsonl(project.config.checkpoints_path(), &after).unwrap();
    }
    for status in ["started", "completed"] {
        append_jsonl(
            project.config.tool_calls_path(),
            &json!({
                "tool_call_id":format!("{LOOP_ID}:tool:2:private-step:{tool}"), "tool_id":tool,
                "project_id":project.config.project_ref, "goal_id":"private-goal",
                "task_run_id":TASK_ID, "loop_run_id":LOOP_ID, "step_id":"private-step",
                "side_effect_class":"workspacewrite", "status":status,
                "summary":"private-summary", "created_at":"2026-01-01T00:00:00Z"
            }),
        )
        .unwrap();
    }
    if tool == "edit_markdown" {
        for status in ["started", "completed"] {
            append_jsonl(project.config.tool_calls_path(), &json!({
                "tool_call_id":format!("{LOOP_ID}:tool:4:private-step:verification:markdown_link_check"),
                "tool_id":"markdown_link_check", "project_id":project.config.project_ref,
                "goal_id":"private-goal", "task_run_id":TASK_ID, "loop_run_id":LOOP_ID,
                "step_id":"private-step:verification", "side_effect_class":"none", "status":status,
                "summary":"private-summary", "created_at":"2026-01-01T00:00:00Z"
            })).unwrap();
        }
        append_jsonl(project.config.side_effects_path(), &json!({
            "side_effect_id":"private-step:verification:side-effect", "goal_id":"private-goal",
            "loop_run_id":LOOP_ID, "tool_id":"markdown_link_check", "class":"none",
            "status":"completed", "summary":"private-summary", "created_at":"2026-01-01T00:00:00Z"
        })).unwrap();
    }
    let report = project.report_with_stores(&[], 2);
    assert_eq!(report["actions"]["tool_event_gap"], false);
    assert_eq!(report["actions"]["write_evidence_gap"], true);
    for status in ["started", "completed"] {
        let effect_time = if tool == "edit_markdown" {
            let events = log.read_all().unwrap();
            events[if status == "started" { 1 } else { 2 }]
                .occurred_at
                .clone()
        } else {
            chrono::Utc::now().to_rfc3339()
        };
        append_jsonl(
            project.config.side_effects_path(),
            &json!({
                "side_effect_id":"private-step:side-effect", "goal_id":"private-goal",
                "loop_run_id":owner, "tool_id":tool,
                "class":"workspace_write", "status":status, "summary":"private-summary",
                "created_at":effect_time
            }),
        )
        .unwrap();
    }
    let report = project.report_with_stores(&[], if owner == LOOP_ID { 0 } else { 2 });
    assert_eq!(report["actions"]["tool_event_gap"], false);
    assert_eq!(report["actions"]["write_evidence_gap"], owner != LOOP_ID);
    project
}

#[test]
fn markdown_write_stays_pending_until_verification_is_bound() {
    for scenario in [
        "unverified",
        "missing_verified_event",
        "missing_sequence",
        "wrong_verification_sequence",
        "wrong_action_id",
        "missing_verifier_ledger",
        "not_executed",
        "wrong_recipe",
        "missing_checkpoint",
        "duplicate_checkpoint",
        "duplicate_after_checkpoint",
        "mismatched_after_checkpoint",
        "effect_time_reversed",
        "effect_after_verification",
        "effect_after_request",
    ] {
        let project = check_write_evidence("edit_markdown", LOOP_ID);
        let events_path = project.config.events_path();
        let mut events = steerbox::audit_store::read_jsonl::<Value>(&events_path).unwrap();
        match scenario {
            "unverified" => events.truncate(3),
            "missing_verified_event" => events.truncate(5),
            "missing_sequence" => {
                events[5]["payload"]
                    .as_object_mut()
                    .unwrap()
                    .remove("verification_sequence");
            }
            "wrong_verification_sequence" => {
                events[5]["payload"]["verification_sequence"] = json!(4)
            }
            "wrong_action_id" => events[5]["payload"]["action_id"] = json!("private-other"),
            "not_executed" => events[4]["payload"]["executed"] = json!(false),
            "wrong_recipe" => events[4]["payload"]["recipe_ref"] = json!("private-other"),
            "effect_after_request" => {
                let request = chrono::DateTime::parse_from_rfc3339(
                    events[3]["occurred_at"].as_str().unwrap(),
                )
                .unwrap();
                events[5]["occurred_at"] =
                    json!((request + chrono::Duration::seconds(2)).to_rfc3339());
            }
            _ => {}
        }
        let mut bytes = Vec::new();
        for event in &events {
            serde_json::to_writer(&mut bytes, event).unwrap();
            bytes.push(b'\n');
        }
        fs::write(&events_path, bytes).unwrap();
        let history = EventLog::read_existing(&events_path).unwrap();
        StateStore::rebuild(&history)
            .unwrap()
            .persist(project.config.state_path())
            .unwrap();
        if matches!(scenario, "unverified" | "missing_verifier_ledger") {
            let path = project.config.tool_calls_path();
            let rows = steerbox::audit_store::read_jsonl::<Value>(&path).unwrap();
            let mut bytes = Vec::new();
            for row in rows.iter().filter(|row| row["tool_id"] == "edit_markdown") {
                serde_json::to_writer(&mut bytes, row).unwrap();
                bytes.push(b'\n');
            }
            fs::write(path, bytes).unwrap();
        }
        if scenario == "missing_checkpoint" {
            fs::remove_file(project.config.checkpoints_path()).unwrap();
        }
        if scenario == "duplicate_checkpoint" {
            let path = project.config.checkpoints_path();
            let rows = steerbox::audit_store::read_jsonl::<Value>(&path).unwrap();
            append_jsonl(path, &rows[0]).unwrap();
        }
        if scenario == "duplicate_after_checkpoint" {
            let path = project.config.checkpoints_path();
            let rows = steerbox::audit_store::read_jsonl::<Value>(&path).unwrap();
            append_jsonl(path, &rows[1]).unwrap();
        }
        if scenario == "mismatched_after_checkpoint" {
            let path = project.config.checkpoints_path();
            let mut rows = steerbox::audit_store::read_jsonl::<Value>(&path).unwrap();
            rows[1]["files"] = json!(["private-other.md"]);
            let mut bytes = Vec::new();
            for row in rows {
                serde_json::to_writer(&mut bytes, &row).unwrap();
                bytes.push(b'\n');
            }
            fs::write(path, bytes).unwrap();
        }
        if matches!(
            scenario,
            "effect_time_reversed" | "effect_after_verification" | "effect_after_request"
        ) {
            let path = project.config.side_effects_path();
            let mut rows = steerbox::audit_store::read_jsonl::<Value>(&path).unwrap();
            rows.last_mut().unwrap()["created_at"] = if scenario == "effect_after_request" {
                let request = chrono::DateTime::parse_from_rfc3339(
                    events[3]["occurred_at"].as_str().unwrap(),
                )
                .unwrap();
                json!((request + chrono::Duration::seconds(1)).to_rfc3339())
            } else if scenario == "effect_time_reversed" {
                json!("2000-01-01T00:00:00Z")
            } else {
                json!("9999-01-01T00:00:00Z")
            };
            let mut bytes = Vec::new();
            for row in rows {
                serde_json::to_writer(&mut bytes, &row).unwrap();
                bytes.push(b'\n');
            }
            fs::write(path, bytes).unwrap();
        }
        let report = project.report_with_stores(&[], 2);
        let pending = report["actions"]["pending_markdown_checkpoints"]
            .as_array()
            .unwrap();
        assert_eq!(pending.len(), 1, "{scenario}");
        if matches!(
            scenario,
            "missing_checkpoint" | "duplicate_checkpoint" | "effect_time_reversed"
        ) {
            assert_eq!(pending[0]["checkpoint_status"], "unknown", "{scenario}");
        }
        assert_eq!(pending[0]["workspace_state"], "unknown");
        assert_eq!(pending[0]["resume_authorized"], false);
    }
}

#[test]
fn independent_markdown_link_check_with_verification_step_is_read_only() {
    let project = Project::new();
    let mut log = EventLog::open(project.config.events_path()).unwrap();
    for (kind, suffix) in [
        ("loop_started", "start"),
        ("tool_call_requested", "verification:tool_requested"),
        ("tool_call_completed", "verification:tool_completed"),
        ("loop_completed", "end"),
    ] {
        let mut event = EventEnvelope::new(
            "loop_run",
            format!("private-step:{suffix}"),
            kind,
            LOOP_ID,
            "private-correlation",
            json!({"tool_id":"markdown_link_check", "side_effect_class":"none"}),
        )
        .unwrap();
        event.project_id = Some(project.config.project_ref.clone());
        event.goal_id = Some("private-goal".into());
        event.task_run_id = Some(TASK_ID.into());
        event.loop_run_id = Some(LOOP_ID.into());
        log.append(event).unwrap();
    }
    StateStore::rebuild(&log.read_all().unwrap())
        .unwrap()
        .persist(project.config.state_path())
        .unwrap();
    for status in ["started", "completed"] {
        append_jsonl(project.config.tool_calls_path(), &json!({
            "tool_call_id":format!("{LOOP_ID}:tool:2:private-step:verification:markdown_link_check"),
            "tool_id":"markdown_link_check", "project_id":project.config.project_ref,
            "goal_id":"private-goal", "task_run_id":TASK_ID, "loop_run_id":LOOP_ID,
            "step_id":"private-step:verification", "side_effect_class":"none", "status":status,
            "summary":"private-summary", "created_at":"2026-01-01T00:00:00Z"
        })).unwrap();
    }
    let report = project.report_with_stores(&[], 0);
    assert_eq!(report["actions"]["tool_event_gap"], false);
    assert_eq!(report["actions"]["pending_markdown_checkpoints"], json!([]));
}

#[test]
fn orphan_markdown_verification_or_after_checkpoint_requires_review() {
    for scenario in ["verification_only", "after_checkpoint_only"] {
        let project = Project::new();
        project.history(&["loop_started"], true);
        if scenario == "verification_only" {
            let mut log = EventLog::open(project.config.events_path()).unwrap();
            let mut event = EventEnvelope::new(
                "loop_run",
                "private-step:action_verified",
                "model_action_verified",
                LOOP_ID,
                "private-correlation",
                json!({"tool_id":"edit_markdown"}),
            )
            .unwrap();
            event.project_id = Some(project.config.project_ref.clone());
            event.goal_id = Some("private-goal".into());
            event.task_run_id = Some(TASK_ID.into());
            event.loop_run_id = Some(LOOP_ID.into());
            log.append(event).unwrap();
        } else {
            append_jsonl(project.config.checkpoints_path(), &json!({
                "checkpoint_id":"private-step:checkpoint:after-write", "goal_id":"private-goal",
                "loop_run_id":LOOP_ID, "step_id":"private-step", "files":["private-document.md"],
                "diff_boundary":"before=unknown;after=unknown", "recoverability":"verified_local_workspace_restore_or_escalate",
                "side_effect_refs":["private-step:side-effect"], "created_at":"2026-01-01T00:00:00Z"
            })).unwrap();
        }
        let report = project.report_with_stores(&[], 2);
        let rows = report["actions"]["pending_markdown_checkpoints"]
            .as_array()
            .unwrap();
        assert_eq!(rows.len(), 1, "{scenario}");
        assert_eq!(rows[0]["checkpoint_status"], "unknown");
        assert_eq!(rows[0]["review_required"], true);
        assert_eq!(rows[0]["resume_authorized"], false);
    }
}

#[test]
fn completed_tool_must_match_event_identity() {
    for field in ["project_id", "goal_id", "task_run_id"] {
        let project = check_write_evidence("edit_source", LOOP_ID);
        let mut paths = vec![project.config.tool_calls_path()];
        // Keep the write and its effect consistent so only the event binding fails.
        if field == "goal_id" {
            paths.push(project.config.side_effects_path());
        }
        for path in paths {
            let rows = steerbox::audit_store::read_jsonl::<Value>(&path).unwrap();
            assert_eq!(rows.len(), 2);
            let mut bytes = Vec::new();
            for mut row in rows {
                row[field] = json!("private-other");
                serde_json::to_writer(&mut bytes, &row).unwrap();
                bytes.push(b'\n');
            }
            fs::write(path, bytes).unwrap();
        }
        let report = project.report_with_stores(&[], 2);
        assert_eq!(report["actions"]["tool_event_gap"], true, "{field}");
        assert_eq!(report["actions"]["write_evidence_gap"], false, "{field}");
    }
}

fn change_source_identity(project: &Project, field: &str, value: Value, change_ledger: bool) {
    let mut paths = vec![project.config.events_path()];
    if change_ledger {
        paths.push(project.config.tool_calls_path());
    }
    for path in paths {
        let mut rows = steerbox::audit_store::read_jsonl::<Value>(&path).unwrap();
        let pair = if path == project.config.events_path() {
            assert_eq!(rows.len(), 4);
            assert_eq!(rows[1]["event_type"], "source_patch_started");
            assert_eq!(rows[2]["event_type"], "source_bytes_verified");
            &mut rows[1..3]
        } else {
            assert_eq!(rows.len(), 2);
            &mut rows[..]
        };
        for row in pair {
            row[field] = value.clone();
        }
        let mut bytes = Vec::new();
        for row in rows {
            serde_json::to_writer(&mut bytes, &row).unwrap();
            bytes.push(b'\n');
        }
        fs::write(path, bytes).unwrap();
    }
}

#[test]
fn matching_tool_events_and_ledger_cannot_change_the_loop_task() {
    let project = check_write_evidence("edit_source", LOOP_ID);
    change_source_identity(&project, "task_run_id", json!("private-other"), true);
    let report = project.report_with_stores(&[], 2);
    assert_eq!(report["sources"]["state"], "matches");
    assert_eq!(report["actions"]["tool_event_gap"], true);
    assert_eq!(report["actions"]["write_evidence_gap"], false);
    assert_eq!(report["actions"]["tools"]["unresolved_refs"], json!([]));
}

#[test]
fn tool_events_cannot_omit_identity_even_when_both_ends_agree() {
    for field in ["project_id", "goal_id", "task_run_id", "loop_run_id"] {
        let project = check_write_evidence("edit_source", LOOP_ID);
        change_source_identity(&project, field, Value::Null, false);
        let report = project.report_with_stores(&[], 2);
        assert_eq!(report["sources"]["state"], "matches", "{field}");
        assert_eq!(report["actions"]["tool_event_gap"], true, "{field}");
        assert_eq!(report["actions"]["write_evidence_gap"], false, "{field}");
    }
}

#[test]
fn broken_model_journal_preserves_only_observed_starts() {
    use steerbox::model_call_store::ModelCallStore;

    for (index, source) in ["model_calls", "model_failures"].into_iter().enumerate() {
        let project = Project::new();
        project.history(&["loop_started"], false);
        let mut log = steerbox::event_log::EventLog::open(project.config.events_path()).unwrap();
        for id in ["private-first", "private-second"] {
            let mut event = EventEnvelope::new(
                "loop_run",
                format!("{id}:model_started"),
                "model_call_started",
                LOOP_ID,
                "private-correlation",
                json!({
                    "model_call_id":id, "provider_id":"private-provider",
                    "endpoint_id":"private-endpoint", "model_id":"private-model",
                    "route_decision_id":"private-route", "resolved_prompt_pack_id":"private-pack"
                }),
            )
            .unwrap();
            event.project_id = Some(project.config.project_ref.clone());
            event.goal_id = Some("private-goal".into());
            event.loop_run_id = Some(LOOP_ID.into());
            event.task_run_id = Some(TASK_ID.into());
            log.append(event).unwrap();
        }
        drop(log);
        let paths = ModelCallStore::storage_paths_for(project.config.model_calls_path());
        let journal = &paths[index];
        fs::create_dir_all(journal.parent().unwrap()).unwrap();
        fs::write(journal, b"{").unwrap();
        fs::set_permissions(journal, fs::Permissions::from_mode(0o600)).unwrap();

        let report = project.report_with_stores(&[], 2);
        assert_loop(&report, "running", 1);
        assert_eq!(report["sources"][source], "invalid");
        let models = &report["models"];
        assert_eq!(models["status"], "unavailable");
        assert_eq!(models["actual_cost"], "unknown");
        let rows = models["by_task"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["task_run_ref"], report["loops"][0]["task_run_ref"]);
        assert_eq!(rows[0]["started_calls"], 2);
        assert!(rows[0].get("coverage").is_none());
    }
}

#[test]
fn killed_worker_leaves_pause_and_unsettled_model_request_visible() {
    use std::os::unix::process::ExitStatusExt;
    use steerbox::event_log::EventLog;

    // Use an isolated process so no destructor or graceful shutdown can save progress.
    const CHILD: &str = "STEERBOX_SYNTHETIC_REPORT_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let config = RuntimeConfig::load("config.json").unwrap();
        let mut log = EventLog::open(config.events_path()).unwrap();
        let mut event = EventEnvelope::new(
            "loop_run",
            "private-step:model_started",
            "model_call_started",
            LOOP_ID,
            "private-correlation",
            json!({
                "model_call_id":"private-call", "provider_id":"private-provider",
                "endpoint_id":"private-endpoint", "model_id":"private-model",
                "route_decision_id":"private-route", "resolved_prompt_pack_id":"private-pack"
            }),
        )
        .unwrap();
        event.project_id = Some(config.project_ref.clone());
        event.goal_id = Some("private-goal".into());
        event.loop_run_id = Some(LOOP_ID.into());
        event.task_run_id = Some(TASK_ID.into());
        event.attempt_id = Some("private-attempt".into());
        assert_eq!(log.append(event).unwrap(), 2);
        let pause = UserCommand::new(
            "private-command",
            "private-actor",
            config.project_ref.clone(),
            "private-goal",
            TASK_ID,
            LOOP_ID,
            CommandKind::Pause,
            "private-correlation",
            json!({}),
        )
        .unwrap();
        UserCommandInbox::open(config.commands_path())
            .submit(pause)
            .unwrap();
        // SAFETY: SIGKILL targets only this disposable child after both acknowledgements.
        unsafe { libc::raise(libc::SIGKILL) };
        panic!("child unexpectedly survived");
    }
    let project = Project::new();
    project.history(&["loop_started"], false);
    let result = Command::new(std::env::current_exe().unwrap())
        .env_clear()
        .env(CHILD, "1")
        .current_dir(project.root.path())
        .args([
            "--exact",
            "killed_worker_leaves_pause_and_unsettled_model_request_visible",
        ])
        .output()
        .unwrap();
    assert_eq!(result.status.signal(), Some(libc::SIGKILL), "{result:?}");
    let report = project.report_with_stores(&[], 2);
    assert_loop(&report, "running", 1);
    assert_refs(&report["loops"][0], &["last_observed_attempt_ref"]);
    assert_eq!(report["sources"]["state"], "missing");
    assert_eq!(report["commands"][0]["kind"], "pause");
    assert_eq!(report["commands"][0]["status"], "pending");
    assert_eq!(report["models"]["status"], "unresolved");
    assert_eq!(report["models"]["actual_cost"], "unknown");
    assert_eq!(
        report["models"]["by_task"][0]["coverage"]["started_without_record"],
        1
    );
}

struct KillOnDrop(Option<std::process::Child>);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if let Some(child) = self.0.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn wait_for_killed_child(command: &mut Command) -> Output {
    use std::time::{Duration, Instant};

    let child = command
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut child = KillOnDrop(Some(child));
    let started = Instant::now();
    loop {
        if child.0.as_mut().unwrap().try_wait().unwrap().is_some() {
            return child.0.take().unwrap().wait_with_output().unwrap();
        }
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "synthetic child exceeded its timeout"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn delegation_snapshot_survives_writer_sigkill_and_cold_start() {
    use std::io::Write;
    use std::os::unix::process::ExitStatusExt;
    use std::process::Stdio;

    const CHILD: &str = "STEERBOX_SYNTHETIC_DELEGATION_CRASH";
    const PHASE: &str = "STEERBOX_SYNTHETIC_DELEGATION_PHASE";
    const STATE_DURABLE: &[u8] = b"\nSTEERBOX_SYNTHETIC_STATE_DURABLE\n";

    if std::env::var_os(CHILD).is_some() {
        let phase = std::env::var(PHASE).unwrap();
        let config = RuntimeConfig::load("config.json").unwrap();
        let watches = WatchStore::new(config.events_path().with_file_name("agent-watch.json"));
        let watch = AgentWatch::queued(
            "private-worker",
            "private-delegated-task",
            "private-delegated-attempt",
            "private-provider",
            "private-account",
            1,
        )
        .unwrap();
        watches.register(watch).unwrap();
        watches
            .update("private-delegated-task", |watch| {
                watch.start_attempt("private-delegated-attempt", 2)
            })
            .unwrap();
        watches
            .update("private-delegated-task", |watch| {
                watch.submit_result("private-delegated-attempt", "private-result", 3)
            })
            .unwrap();
        if phase != "result_ready" {
            watches
                .update("private-delegated-task", |watch| {
                    watch.receive_result("private-delegated-attempt", "private-result", 4)
                })
                .unwrap();
        }
        if phase == "accepted" {
            watches
                .update("private-delegated-task", |watch| {
                    watch.accept_result(
                        "private-delegated-attempt",
                        "private-result",
                        "private-review",
                        5,
                    )
                })
                .unwrap();
        }

        let mut stdout = std::io::stdout().lock();
        stdout.write_all(STATE_DURABLE).unwrap();
        stdout.flush().unwrap();
        // SAFETY: SIGKILL targets only this disposable synthetic writer after sync returns.
        unsafe { libc::raise(libc::SIGKILL) };
        panic!("child unexpectedly survived");
    }

    for phase in ["result_ready", "received", "accepted"] {
        let project = Project::new();
        project.history(&["loop_started", "loop_completed"], true);
        let baseline = project.report(&[], 0);
        assert_eq!(baseline["review_required"], false);

        let output = wait_for_killed_child(
            Command::new(std::env::current_exe().unwrap())
                .env_clear()
                .env(CHILD, "1")
                .env(PHASE, phase)
                .current_dir(project.root.path())
                .args([
                    "--exact",
                    "delegation_snapshot_survives_writer_sigkill_and_cold_start",
                    "--nocapture",
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        );
        assert_eq!(output.status.signal(), Some(libc::SIGKILL));
        assert!(output
            .stdout
            .windows(STATE_DURABLE.len())
            .any(|window| window == STATE_DURABLE));
        let expected_exit = if phase == "accepted" { 0 } else { 2 };
        let config = project.config.config_path();
        let args = [config.to_str().unwrap(), TIMEOUT, "1"];
        let after = project.invoke(&args, expected_exit);
        let after_again = project.invoke(&args, expected_exit);
        let report: Value = serde_json::from_slice(&after.stdout).unwrap();
        let repeated: Value = serde_json::from_slice(&after_again.stdout).unwrap();
        assert_eq!(report, repeated, "{phase}: repeated report changed");
        assert_eq!(report["review_required"], phase != "accepted");
        assert_eq!(report["execution_resumed"], false);
        assert_eq!(report["resume_authorized"], false);
        assert_eq!(report["sources"]["agents"], "complete");
        assert_eq!(report["sources"]["state"], "matches");
        assert_loop(&report, "completed", 2);
        let agents = report["agents"].as_array().unwrap();
        assert_eq!(agents.len(), 1);
        let agent = &agents[0];
        assert_refs(agent, &["task_ref", "attempt_ref"]);
        assert_eq!(agent["phase"], phase);
        assert_eq!(
            agent["status"],
            if phase == "accepted" {
                "completed"
            } else {
                "awaiting_review"
            }
        );
        assert_eq!(agent["lost"], false);
        assert_eq!(agent["paused"], false);
        assert_eq!(agent["side_effect_unknown"], false);
        if phase == "received" {
            assert_eq!(report["review_required"], true);
            assert_eq!(agent["phase"], "received");
        }
    }
}

#[test]
fn invalid_arguments_exit_one() {
    let project = Project::new();
    let config = project.config.config_path();
    let path = config.to_str().unwrap();
    for args in [
        &[][..],
        &[path, "--apply"],
        &[path, "unexpected"],
        &[path, TIMEOUT],
        &[path, TIMEOUT, "0"],
        &[path, TIMEOUT, "-1"],
        &[path, TIMEOUT, "1.5"],
        &[path, TIMEOUT, "1", TIMEOUT, "2"],
    ] {
        project.invoke(args, 1);
    }
}

#[test]
fn repair_claim_rejects_cross_task_model_charge_in_both_orders() {
    let (project, claim) = repair_parent_and_claim();
    let parent = EventLog::open(project.config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    let mut start = retry_event(
        &project,
        "task_run_started",
        None,
        json!({"budget":LoopBudget::new(4, 3, 1, 2, 0, 2, 2, 2)}),
    );
    // retry_event otherwise gives both task starts the same event ID.
    start.event_id = "private-ordinary-start".into();
    let attempt = retry_event(
        &project,
        "attempt_started",
        Some(PARENT),
        json!({
            "reason":"initial", "route_decision_id":"private-route",
            "resolved_prompt_pack_id":"private-pack",
        }),
    );
    let charge = retry_event(
        &project,
        "task_run_model_step_consumed",
        Some(PARENT),
        json!({"model_call_id":claim.payload["repair_claim"]["model_call_id"]}),
    );
    assert_ne!(charge.task_run_id, claim.task_run_id);
    let rebuild = |mut rows: Vec<EventEnvelope>| {
        for (index, row) in rows.iter_mut().enumerate() {
            row.sequence_no = Some(index as u64 + 1);
        }
        StateStore::rebuild(&rows)
    };
    let ordinary = rebuild(vec![start.clone(), attempt.clone(), charge.clone()]).unwrap();
    assert_eq!(
        ordinary.task_run(TASK_ID).unwrap().budget.model_calls_used,
        1
    );

    // The claim binds the parent finish at sequence 5. Only the last two events swap.
    let mut prefix = parent;
    prefix.extend([start, attempt]);
    let mut other = charge.clone();
    other.payload["model_call_id"] = json!(format!("call-p13-{}-repair-step-1", "a".repeat(64)));
    assert_ne!(
        other.payload["model_call_id"],
        charge.payload["model_call_id"]
    );
    for claim_first in [true, false] {
        let replay = |step: &EventEnvelope| {
            let mut rows = prefix.clone();
            if claim_first {
                rows.extend([claim.clone(), step.clone()]);
            } else {
                rows.extend([step.clone(), claim.clone()]);
            }
            rebuild(rows)
        };
        let state = replay(&other).unwrap();
        let held = state.task_run(&claim.aggregate_id).unwrap();
        assert!(held.repair_claim().is_some());
        assert_eq!(state.task_run(TASK_ID).unwrap().budget.model_calls_used, 1);
        assert!(replay(&charge).is_err(), "claim_first={claim_first}");
    }
}
