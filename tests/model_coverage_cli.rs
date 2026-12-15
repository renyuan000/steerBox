use serde_json::{json, Value};
use std::fs;
use std::process::{Command, Output};
use steerbox::domain::EventEnvelope;
use steerbox::event_log::EventLog;
use steerbox::model_call_store::ModelCallStore;
use steerbox::runtime_config::RuntimeConfig;

struct Fixture {
    dir: tempfile::TempDir,
    config: RuntimeConfig,
}

impl Fixture {
    fn new() -> Self {
        fs::create_dir_all("/temp/steerbox").unwrap();
        let dir = tempfile::Builder::new()
            .prefix("coverage-")
            .tempdir_in("/temp/steerbox")
            .unwrap();
        let name = dir.path().file_name().unwrap().to_str().unwrap();
        let config = RuntimeConfig::default_for_project(name).unwrap();
        config.write_json(config.config_path()).unwrap();
        Self { dir, config }
    }

    fn event(&self, kind: &str, id: &str, payload: Value) {
        self.task_event(Some("run"), "loop", kind, id, payload);
    }

    fn task_event(&self, task: Option<&str>, run: &str, kind: &str, id: &str, payload: Value) {
        let mut event = EventEnvelope::new("loop_run", id, kind, run, run, payload).unwrap();
        event.project_id = Some("project".into());
        event.goal_id = Some("goal".into());
        event.task_run_id = task.map(String::from);
        event.loop_run_id = Some(run.into());
        event.attempt_id = Some("attempt".into());
        let path = self.config.events_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        EventLog::open(path).unwrap().append(event).unwrap();
    }

    fn start(&self, step: &str, id: Option<&str>) {
        let mut payload = json!({
            "model_id":"model", "route_decision_id":format!("route-{step}"),
            "resolved_prompt_pack_id":format!("pack-{step}")
        });
        if let Some(id) = id {
            payload["model_call_id"] = json!(id);
        }
        self.event(
            "model_call_started",
            &format!("{step}:model_started"),
            payload,
        );
    }

    fn records(&self, success: &[Value], failure: &[Value]) {
        let [ok, failed, ..] = ModelCallStore::storage_paths_for(self.config.model_calls_path());
        fs::create_dir_all(ok.parent().unwrap()).unwrap();
        for (path, rows) in [(ok, success), (failed, failure)] {
            let body: String = rows.iter().map(|row| format!("{row}\n")).collect();
            fs::write(path, body).unwrap();
        }
    }

    fn invoke(&self) -> Output {
        self.invoke_with(&[])
    }

    fn invoke_with(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_steerbox"))
            .env_clear()
            .args(["model-call", "coverage"])
            .arg(self.config.config_path())
            .args(args)
            .output()
            .unwrap()
    }

    fn check(&self, expected: Value) {
        let output = self.invoke();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stdout).unwrap(),
            expected
        );
    }

    fn rejected(&self) {
        let output = self.invoke();
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
    }
}

fn record(step: &str, id: &str, failed: bool) -> Value {
    let mut row = json!({
        "model_call_id":id, "task_run_id":"run", "task_id":"task", "agent_role":"reviewer",
        "provider_id":"provider", "endpoint_id":"endpoint", "model_id":"model",
        "route_decision_id":format!("route-{step}"), "resolved_prompt_pack_id":format!("pack-{step}"),
        "started_at":"2026-01-01T00:00:00Z"
    });
    let fields = if failed {
        json!({"schema_version":1, "failure_stage":"provider_invocation",
            "failure_class":"timeout", "ended_at":"2026-01-01T00:00:01Z"})
    } else {
        json!({"input_context_hash":"sha256:fixture", "output_artifact_ref":"trace:fixture",
            "streaming":false, "finish_reason":"stop", "tool_call_count":0,
            "verification_status":"not_run", "created_at":"2026-01-01T00:00:01Z"})
    };
    row.as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    row
}

fn counts() -> Value {
    json!({
        "resolved_started_calls":0, "matched_success_calls":0, "matched_failure_calls":0,
        "started_without_record":0, "record_without_start":0, "started_without_model_terminal":0,
        "terminal_without_start":0, "audit_write_failures":0, "unclassified_legacy_events":0
    })
}

#[test]
fn coverage_by_task_sorts_legacy_missing_and_matched_calls() {
    let fixture = Fixture::new();
    fixture.start("saved", Some("call-loop-saved"));
    fixture.event(
        "model_call_completed",
        "saved:model_completed",
        json!({"model_call_id":"call-loop-saved", "model_id":"model",
            "route_decision_id":"route-saved", "resolved_prompt_pack_id":"pack-saved"}),
    );
    fixture.records(&[record("saved", "call-loop-saved", false)], &[]);
    fixture.task_event(
        Some("alpha"),
        "loop-alpha",
        "model_call_started",
        "lost:model_started",
        json!({"model_id":"model", "route_decision_id":"route-lost",
            "resolved_prompt_pack_id":"pack-lost"}),
    );
    fixture.task_event(
        None,
        "loop-legacy",
        "model_call_started",
        "old:model_started",
        json!({"step_id":"old", "model_id":"model", "route_decision_id":"route-old"}),
    );

    let mut legacy = counts();
    legacy["unclassified_legacy_events"] = json!(1);
    let mut missing = counts();
    missing["resolved_started_calls"] = json!(1);
    missing["started_without_record"] = json!(1);
    missing["started_without_model_terminal"] = json!(1);
    let mut matched = counts();
    matched["resolved_started_calls"] = json!(1);
    matched["matched_success_calls"] = json!(1);
    let output = fixture.invoke_with(&["--by-task"]);
    assert!(output.status.success(), "{output:?}");
    let rows: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    let total = fixture.invoke();
    assert!(total.status.success());
    let global: Value = serde_json::from_slice(&total.stdout).unwrap();
    for key in counts().as_object().unwrap().keys() {
        let sum: u64 = rows
            .iter()
            .map(|row| row["coverage"][key].as_u64().unwrap())
            .sum();
        assert_eq!(global[key], sum, "{key}");
    }
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        json!([
            {"task_run_id":null, "coverage":legacy},
            {"task_run_id":"alpha", "coverage":missing},
            {"task_run_id":"run", "coverage":matched}
        ])
    );
}

#[test]
fn coverage_by_task_rejects_duplicate_call_ids_across_tasks() {
    let fixture = Fixture::new();
    let success = record("saved", "shared", false);
    let mut failure = record("lost", "distinct", true);
    failure["task_run_id"] = json!("other-run");
    fixture.records(
        std::slice::from_ref(&success),
        std::slice::from_ref(&failure),
    );
    let output = fixture.invoke_with(&["--by-task"]);
    assert!(output.status.success(), "{output:?}");

    failure["model_call_id"] = json!("shared");
    fixture.records(&[success], &[failure]);
    let output = fixture.invoke_with(&["--by-task"]);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
}

#[test]
fn unsafe_task_id_is_not_echoed_even_for_unclassified_history() {
    let fixture = Fixture::new();
    fixture.task_event(
        Some("private/path"),
        "old-loop",
        "model_call_started",
        "old:model_started",
        json!({}),
    );
    let mut expected = counts();
    expected["unclassified_legacy_events"] = json!(1);
    let aggregate = fixture.invoke();
    assert!(aggregate.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&aggregate.stdout).unwrap(),
        expected
    );
    let grouped = fixture.invoke_with(&["--by-task"]);
    assert!(!grouped.status.success());
    assert!(grouped.stdout.is_empty());
    assert!(!String::from_utf8_lossy(&grouped.stderr).contains("private/path"));
}

#[test]
fn coverage_by_task_rejects_extra_arguments() {
    let fixture = Fixture::new();
    for extra in ["extra", "--by-task", "--unknown"] {
        let output = fixture.invoke_with(&["--by-task", extra]);
        assert!(!output.status.success(), "{extra}");
        assert!(output.stdout.is_empty(), "{extra}");
    }
}

#[test]
fn empty_history_is_read_only() {
    let fixture = Fixture::new();
    let before = fs::read(fixture.config.config_path()).unwrap();
    fixture.check(counts());
    assert_eq!(fs::read_dir(fixture.dir.path()).unwrap().count(), 1);
    assert_eq!(fs::read(fixture.config.config_path()).unwrap(), before);
}

#[test]
fn old_fallback_step_keeps_its_full_suffix_and_matches_a_legacy_failure() {
    let fixture = Fixture::new();
    let step = "step-1:fallback:2";
    fixture.start(step, None);
    fixture.event(
        "model_call_failed",
        "step-1:fallback:2:model_failed",
        json!({"route_decision_id":"route-step-1:fallback:2", "error":"timeout"}),
    );
    fixture.records(&[], &[record(step, "call-loop-step-1:fallback:2", true)]);
    let mut expected = counts();
    expected["resolved_started_calls"] = json!(1);
    expected["matched_failure_calls"] = json!(1);
    fixture.check(expected);
}

#[test]
fn explicit_call_id_matches_success_and_counts_orphan_records() {
    let fixture = Fixture::new();
    fixture.start("edit", Some("explicit-id"));
    fixture.event(
        "model_call_completed",
        "edit:model_completed",
        json!({"model_call_id":"explicit-id", "model_id":"model",
            "route_decision_id":"route-edit", "resolved_prompt_pack_id":"pack-edit"}),
    );
    fixture.records(
        &[record("edit", "explicit-id", false)],
        &[record("orphan", "other-id", true)],
    );
    let mut expected = counts();
    expected["resolved_started_calls"] = json!(1);
    expected["matched_success_calls"] = json!(1);
    expected["record_without_start"] = json!(1);
    fixture.check(expected);
}

fn call_identity() -> Value {
    json!({
        "model_call_id":"opaque", "provider_id":"provider", "endpoint_id":"endpoint",
        "model_id":"model", "route_decision_id":"route-edit", "resolved_prompt_pack_id":"pack-edit"
    })
}

fn draft_payload() -> Value {
    let mut payload = call_identity();
    payload["draft_rejection_sequence"] = json!(2);
    payload
}

fn draft_terminal(fixture: &Fixture, payload: Value) {
    fixture.event(
        "model_call_draft_rejected",
        "edit:model_draft_rejected",
        payload,
    );
}

fn draft_record() -> Value {
    let mut row = record("edit", "opaque", false);
    row["error_class"] = json!("markdown_draft_rejected");
    row
}

fn draft_fixture() -> Fixture {
    let fixture = Fixture::new();
    fixture.start("edit", Some("opaque"));
    fixture.records(&[draft_record()], &[]);
    fixture.event(
        "markdown_draft_rejected",
        "edit:draft_rejected",
        json!({"missing_local_links":1}),
    );
    fixture
}

#[test]
fn rejected_draft_closes_successful_call_but_legacy_action_rejection_does_not() {
    let fixture = draft_fixture();
    let mut expected = counts();
    expected["resolved_started_calls"] = json!(1);
    expected["matched_success_calls"] = json!(1);
    expected["started_without_model_terminal"] = json!(1);
    fixture.check(expected.clone());

    draft_terminal(&fixture, draft_payload());
    expected["started_without_model_terminal"] = json!(0);
    fixture.check(expected.clone());
    let output = fixture.invoke_with(&["--by-task"]);
    assert!(output.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        json!([{"task_run_id":"run","coverage":expected}])
    );
}

#[test]
fn draft_terminal_requires_explicit_identity_and_positive_integer_sequence() {
    let payload = draft_payload();
    for field in payload.as_object().unwrap().keys() {
        let fixture = draft_fixture();
        let mut missing = payload.clone();
        missing.as_object_mut().unwrap().remove(field);
        draft_terminal(&fixture, missing);
        fixture.rejected();
    }
    for sequence in [
        json!(0),
        json!(-1),
        json!(1.5),
        json!("2"),
        Value::Null,
        json!(1),
        json!(3),
        json!(999),
    ] {
        let fixture = draft_fixture();
        let mut invalid = payload.clone();
        invalid["draft_rejection_sequence"] = sequence;
        draft_terminal(&fixture, invalid);
        fixture.rejected();
    }
    for id in [
        "edit:model_completed",
        ":model_draft_rejected",
        "other:model_draft_rejected",
    ] {
        let fixture = draft_fixture();
        fixture.event("model_call_draft_rejected", id, payload.clone());
        fixture.rejected();
    }
}

#[test]
fn draft_terminal_rejects_identity_conflicts_and_failure_records() {
    for field in [
        "model_call_id",
        "provider_id",
        "endpoint_id",
        "model_id",
        "route_decision_id",
        "resolved_prompt_pack_id",
    ] {
        for value in [" ", "other"] {
            let fixture = draft_fixture();
            let mut payload = draft_payload();
            payload[field] = json!(value);
            draft_terminal(&fixture, payload);
            fixture.rejected();
        }
    }
    let fixture = draft_fixture();
    draft_terminal(&fixture, draft_payload());
    fixture.records(&[], &[record("edit", "opaque", true)]);
    fixture.rejected();
}

#[test]
fn duplicate_or_competing_draft_terminals_are_rejected() {
    for kind in [
        "model_call_draft_rejected",
        "model_call_completed",
        "model_call_failed",
    ] {
        let fixture = draft_fixture();
        draft_terminal(&fixture, draft_payload());
        fixture.event(
            kind,
            &format!("edit:{}", kind.replace("model_call_", "model_")),
            draft_payload(),
        );
        fixture.rejected();
    }
}

#[test]
fn draft_rejection_requires_one_real_event_in_the_same_context_and_step() {
    for (field, value) in [
        ("event_type", "model_action_failed"),
        ("event_id", "other:draft_rejected"),
        ("project_id", "other-project"),
        ("goal_id", "other-goal"),
        ("task_run_id", "other-task"),
        ("loop_run_id", "other-loop"),
        ("attempt_id", "other-attempt"),
    ] {
        let fixture = draft_fixture();
        draft_terminal(&fixture, draft_payload());
        let path = fixture.config.events_path();
        let mut events = EventLog::open(&path).unwrap().read_all().unwrap();
        let mut forged = serde_json::to_value(&events[1]).unwrap();
        forged[field] = json!(value);
        events[1] = serde_json::from_value(forged).unwrap();
        write_events(&path, &events);
        fixture.rejected();
    }
}

fn write_events(path: &std::path::Path, events: &[EventEnvelope]) {
    let body: String = events
        .iter()
        .map(|event| format!("{}\n", serde_json::to_string(event).unwrap()))
        .collect();
    fs::write(path, body).unwrap();
}

#[test]
fn draft_rejection_must_be_unique_and_ordered_in_both_sequence_and_history() {
    for case in [
        "duplicate",
        "before",
        "after",
        "late-start",
        "early-terminal",
        "missing",
    ] {
        let fixture = draft_fixture();
        draft_terminal(&fixture, draft_payload());
        let path = fixture.config.events_path();
        let mut events = EventLog::open(&path).unwrap().read_all().unwrap();
        match case {
            "duplicate" => events.push(events[1].clone()),
            "before" => events.swap(0, 1),
            "after" => events.swap(1, 2),
            "late-start" => events[0].sequence_no = Some(4),
            "early-terminal" => events[2].sequence_no = Some(1),
            "missing" => events[1].sequence_no = None,
            _ => unreachable!(),
        }
        write_events(&path, &events);
        fixture.rejected();
    }
}

#[test]
fn completed_terminal_cannot_close_a_draft_rejection_record() {
    let fixture = Fixture::new();
    fixture.start("edit", Some("opaque"));
    fixture.records(&[draft_record()], &[]);
    fixture.event(
        "model_call_completed",
        "edit:model_completed",
        json!({"model_call_id":"opaque"}),
    );
    fixture.rejected();
}

fn change_draft_history(change: impl FnOnce(&mut Vec<EventEnvelope>)) -> Fixture {
    let fixture = draft_fixture();
    draft_terminal(&fixture, draft_payload());
    change_history(fixture, change)
}

fn change_history(fixture: Fixture, change: impl FnOnce(&mut Vec<EventEnvelope>)) -> Fixture {
    let path = fixture.config.events_path();
    let mut events = EventLog::open(&path).unwrap().read_all().unwrap();
    change(&mut events);
    write_events(&path, &events);
    fixture
}

#[test]
fn draft_rejection_requires_a_positive_missing_link_count() {
    for payload in [
        json!({}),
        json!({"missing_local_links":null}),
        json!({"missing_local_links":0}),
        json!({"missing_local_links":-1}),
        json!({"missing_local_links":1.5}),
        json!({"missing_local_links":"1"}),
    ] {
        change_draft_history(|events| events[1].payload = payload).rejected();
    }
}

#[test]
fn draft_chain_checks_explicit_step_and_loop_envelope_on_each_event() {
    let fixture = change_draft_history(|events| {
        for event in events {
            event.step_id = Some("edit".into());
        }
    });
    let mut expected = counts();
    expected["resolved_started_calls"] = json!(1);
    expected["matched_success_calls"] = json!(1);
    fixture.check(expected);

    for index in 0..3 {
        for change in [
            |e: &mut EventEnvelope| e.step_id = Some("other".into()),
            |e: &mut EventEnvelope| e.aggregate_type = "loop_step".into(),
            |e: &mut EventEnvelope| e.aggregate_id = "other".into(),
            |e: &mut EventEnvelope| e.correlation_id = "other".into(),
        ] {
            change_draft_history(|events| change(&mut events[index])).rejected();
        }
    }
    change_draft_history(|events| {
        for event in events {
            event.correlation_id = "unrelated".into();
        }
    })
    .rejected();
}

#[test]
fn later_events_cannot_reuse_draft_chain_sequences_or_repeat_the_rejection() {
    for index in 0..3 {
        change_draft_history(|events| {
            let mut unrelated = events[index].clone();
            unrelated.event_type = "observation".into();
            unrelated.event_id = "later".into();
            events.push(unrelated);
        })
        .rejected();
    }
    change_draft_history(|events| {
        let mut duplicate = events[1].clone();
        duplicate.sequence_no = Some(4);
        events.push(duplicate);
    })
    .rejected();
}

#[test]
fn draft_terminal_requires_rejection_without_tool_execution_or_verification() {
    let missing = draft_fixture();
    draft_terminal(&missing, draft_payload());
    missing.records(&[], &[]);
    missing.rejected();

    for (field, value) in [
        ("error_class", Value::Null),
        ("error_class", json!("policy_denied")),
        ("verification_status", json!("passed")),
        ("tool_call_count", json!(1)),
    ] {
        let fixture = draft_fixture();
        draft_terminal(&fixture, draft_payload());
        let mut row = draft_record();
        row[field] = value;
        fixture.records(&[row], &[]);
        fixture.rejected();
    }
}

fn verification_record() -> Value {
    let mut row = record("edit", "opaque", false);
    row["error_class"] = json!("verification_failed");
    row["verification_status"] = json!("failed");
    row["tool_call_count"] = json!(2);
    row
}

const WRITE: usize = 1;
const CHANGE: usize = 2;
const VERIFY: usize = 3;
const FAILURE: usize = 4;
const RECOVERY: usize = 5;
const ACTION_FAILED: usize = 6;
const TERMINAL: usize = 7;
const STEP_FAILED: usize = 8;

fn verification_fixture() -> Fixture {
    let fixture = Fixture::new();
    fixture.start("edit", Some("opaque"));
    fixture.records(&[verification_record()], &[]);
    fixture.event(
        "model_action_started",
        "edit:action_started",
        json!({"action_id":"write", "tool_id":"edit_markdown"}),
    );
    fixture.event(
        "file_change_recorded",
        "edit:file_change_recorded",
        json!({"action_id":"write", "tool_id":"edit_markdown", "path":"README.md"}),
    );
    fixture.event(
        "tool_call_completed",
        "edit:verification:tool_completed",
        json!({"tool_id":"markdown_link_check", "output_redacted":true}),
    );
    fixture.event(
        "model_action_failed",
        "edit:verification_failed",
        json!({"action_id":"write", "tool_id":"edit_markdown",
            "phase":"verification", "verification_sequence":4,
            "verification_failure":"missing_local_links", "missing_local_links":1}),
    );
    fixture.event(
        "workspace_recovery_required",
        "edit:workspace_recovery_required",
        json!({"relative_path":"README.md", "recovery_action":"restore_required",
            "side_effect_status":"uncertain", "side_effect_refs":["edit:side-effect"],
            "snapshot_id":null}),
    );
    fixture.event(
        "model_action_failed",
        "edit:action_failed",
        json!({"action_id":"write", "verification_status":"failed"}),
    );
    fixture
}

fn verification_terminal(fixture: &Fixture) {
    let mut payload = call_identity();
    payload["verification_failure_sequence"] = json!(5);
    fixture.event(
        "model_call_verification_failed",
        "edit:model_verification_failed",
        payload,
    );
}

fn verification_history(change: impl FnOnce(&mut Vec<EventEnvelope>)) -> Fixture {
    let fixture = verification_fixture();
    verification_terminal(&fixture);
    fixture.event("step_failed", "edit:step_action_failed", json!({}));
    change_history(fixture, |events| {
        let step = events.last_mut().unwrap();
        step.aggregate_type = "loop_step".into();
        step.aggregate_id = "edit".into();
        step.step_id = Some("edit".into());
        change(events);
    })
}

#[test]
fn verification_failure_only_closes_the_success_record_with_an_explicit_terminal() {
    let fixture = verification_fixture();
    let mut expected = counts();
    expected["resolved_started_calls"] = json!(1);
    expected["matched_success_calls"] = json!(1);
    expected["started_without_model_terminal"] = json!(1);
    fixture.check(expected.clone());

    verification_terminal(&fixture);
    expected["started_without_model_terminal"] = json!(0);
    fixture.check(expected.clone());
    let scoped = verification_history(|events| {
        events[RECOVERY].payload["snapshot_id"] = json!("saved");
        events[RECOVERY].payload["side_effect_refs"] =
            json!(["edit:side-effect", "snapshot:saved"]);
        for event in events {
            event.event_id = format!("@loop:loop:{}", event.event_id);
        }
    });
    for history in [&fixture, &scoped] {
        let output = history.invoke_with(&["--by-task"]);
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stdout).unwrap(),
            json!([{"task_run_id":"run", "coverage":expected}])
        );
    }
}

#[test]
fn explicit_terminal_without_start_only_counts_the_orphan_terminal() {
    let fixture = Fixture::new();
    fixture.event(
        "model_call_completed",
        "orphan:model_completed",
        json!({"model_call_id":"orphan-id"}),
    );
    let mut expected = counts();
    expected["terminal_without_start"] = json!(1);
    fixture.check(expected);
}

#[test]
fn missing_records_and_missing_terminals_are_independent() {
    let fixture = Fixture::new();
    fixture.start("lost", None);
    fixture.start("saved", None);
    fixture.records(&[record("saved", "call-loop-saved", false)], &[]);
    let mut expected = counts();
    expected["resolved_started_calls"] = json!(2);
    expected["matched_success_calls"] = json!(1);
    expected["started_without_record"] = json!(1);
    expected["started_without_model_terminal"] = json!(2);
    fixture.check(expected);
}

#[test]
fn audit_write_failure_is_terminal_but_not_a_persisted_failure_record() {
    let fixture = Fixture::new();
    fixture.start("step", None);
    fixture.event(
        "model_call_failed",
        "step:audit_failed",
        json!({"model_call_id":"call-loop-step", "route_decision_id":"route-step",
            "audit_failure":true, "error":"synthetic write failure"}),
    );
    let mut expected = counts();
    expected["resolved_started_calls"] = json!(1);
    expected["started_without_record"] = json!(1);
    expected["audit_write_failures"] = json!(1);
    fixture.check(expected);
}

#[test]
fn legacy_start_without_pack_is_not_a_missing_resolved_record() {
    let fixture = Fixture::new();
    fixture.event(
        "model_call_started",
        "old:model_started",
        json!({"step_id":"old", "model_id":"model", "route_decision_id":"route-old"}),
    );
    let mut expected = counts();
    expected["unclassified_legacy_events"] = json!(1);
    fixture.check(expected);
}

#[test]
fn invalid_legacy_pack_is_unclassified_and_missing_model_cannot_match() {
    let fixture = Fixture::new();
    fixture.event(
        "model_call_started",
        "old:model_started",
        json!({"resolved_prompt_pack_id":null}),
    );
    let mut expected = counts();
    expected["unclassified_legacy_events"] = json!(1);
    fixture.check(expected);
    fixture.event(
        "model_call_started",
        "step:model_started",
        json!({"route_decision_id":"route-step","resolved_prompt_pack_id":"pack-step"}),
    );
    fixture.records(&[record("step", "call-loop-step", false)], &[]);
    fixture.rejected();
}

#[test]
fn opaque_id_does_not_override_step_or_audit_conflicts() {
    for (id, audit) in [
        ("other:model_completed", false),
        ("step:model_completed", true),
    ] {
        let fixture = Fixture::new();
        fixture.start("step", Some("opaque"));
        fixture.event(
            "model_call_completed",
            id,
            json!({"model_call_id":"opaque", "audit_failure":audit}),
        );
        fixture.rejected();
    }
}

#[test]
fn duplicate_call_ids_across_logs_or_starts_reject_the_whole_report() {
    let fixture = Fixture::new();
    let id = "call-loop-step";
    fixture.start("step", None);
    let ok = record("step", id, false);
    fixture.records(std::slice::from_ref(&ok), &[]);
    let mut expected = counts();
    expected["resolved_started_calls"] = json!(1);
    expected["matched_success_calls"] = json!(1);
    expected["started_without_model_terminal"] = json!(1);
    fixture.check(expected);
    fixture.records(std::slice::from_ref(&ok), &[record("step", id, true)]);
    fixture.rejected();
    fixture.records(&[ok], &[]);
    fixture.start("another", Some(id));
    fixture.rejected();
}

#[test]
fn conflicting_record_identity_rejects_output_even_with_matching_call_id() {
    let fixture = Fixture::new();
    let id = "call-loop-example";
    fixture.start("example", None);
    fixture.records(&[record("example", id, false)], &[]);
    let mut expected = counts();
    expected["resolved_started_calls"] = json!(1);
    expected["matched_success_calls"] = json!(1);
    expected["started_without_model_terminal"] = json!(1);
    fixture.check(expected);
    for field in [
        "task_run_id",
        "model_id",
        "route_decision_id",
        "resolved_prompt_pack_id",
    ] {
        let mut row = record("example", id, false);
        row[field] = json!("different");
        fixture.records(&[row], &[]);
        fixture.rejected();
    }
}

#[test]
fn verification_terminal_requires_all_identity_fields_and_exact_failure_sequence() {
    for field in [
        "model_call_id",
        "provider_id",
        "endpoint_id",
        "model_id",
        "route_decision_id",
        "resolved_prompt_pack_id",
        "verification_failure_sequence",
    ] {
        verification_history(|events| {
            events[TERMINAL]
                .payload
                .as_object_mut()
                .unwrap()
                .remove(field);
        })
        .rejected();
    }
    for (field, value) in [
        ("model_call_id", json!("other")),
        ("provider_id", json!("other")),
        ("endpoint_id", json!("other")),
        ("model_id", json!("other")),
        ("route_decision_id", json!("other")),
        ("resolved_prompt_pack_id", json!("other")),
    ] {
        verification_history(|events| events[TERMINAL].payload[field] = value).rejected();
    }
    for sequence in [
        json!(0),
        json!(2),
        json!(4),
        json!(6),
        json!(8),
        json!("5"),
        json!(5.5),
    ] {
        verification_history(|events| {
            events[TERMINAL].payload["verification_failure_sequence"] = sequence;
        })
        .rejected();
    }
    verification_history(|events| events[TERMINAL].payload["extra"] = json!(true)).rejected();
}

#[test]
fn verification_terminal_requires_a_real_missing_link_failure_in_the_same_context() {
    for (field, value) in [
        ("phase", json!("write")),
        ("verification_failure", json!("invalid_link_evidence")),
        ("missing_local_links", Value::Null),
        ("missing_local_links", json!(0)),
        ("missing_local_links", json!(-1)),
        ("missing_local_links", json!(1.5)),
        ("missing_local_links", json!("1")),
    ] {
        verification_history(|events| events[FAILURE].payload[field] = value).rejected();
    }
    for (index, field, value) in [
        (FAILURE, "event_type", "other"),
        (FAILURE, "event_id", "other:verification_failed"),
        (FAILURE, "project_id", "other"),
        (FAILURE, "goal_id", "other"),
        (FAILURE, "task_run_id", "other"),
        (FAILURE, "loop_run_id", "other"),
        (FAILURE, "attempt_id", "other"),
        (FAILURE, "step_id", "other"),
        (CHANGE, "task_run_id", "other"),
        (VERIFY, "attempt_id", "other"),
        (RECOVERY, "step_id", "other"),
        (ACTION_FAILED, "correlation_id", "other"),
        (TERMINAL, "event_id", "edit:model_completed"),
        (TERMINAL, "aggregate_type", "loop_step"),
    ] {
        verification_history(|events| {
            let mut forged = serde_json::to_value(&events[index]).unwrap();
            forged[field] = json!(value);
            events[index] = serde_json::from_value(forged).unwrap();
        })
        .rejected();
    }
}

#[test]
fn verification_requires_the_same_write_verifier_and_recovery_target() {
    for (index, field, value) in [
        (WRITE, "action_id", json!("other")),
        (CHANGE, "action_id", json!("other")),
        (CHANGE, "tool_id", json!("other")),
        (CHANGE, "path", json!("other.md")),
        (VERIFY, "tool_id", json!("other")),
        (FAILURE, "tool_id", json!("other")),
        (FAILURE, "action_id", json!("other")),
        (FAILURE, "verification_sequence", json!(5)),
        (FAILURE, "verification_sequence", Value::Null),
        (RECOVERY, "relative_path", json!("other.md")),
        (RECOVERY, "recovery_action", json!("other")),
        (RECOVERY, "side_effect_status", json!("confirmed")),
        (RECOVERY, "side_effect_refs", json!(["other:side-effect"])),
        (RECOVERY, "snapshot_id", json!("unbound")),
        (ACTION_FAILED, "action_id", json!("other")),
        (ACTION_FAILED, "verification_status", json!("passed")),
    ] {
        verification_history(|events| events[index].payload[field] = value).rejected();
    }
    for invalid in [Value::Null, json!(""), json!(" "), json!(42)] {
        verification_history(|events| {
            for index in [WRITE, CHANGE, FAILURE, ACTION_FAILED] {
                events[index].payload["action_id"] = invalid.clone();
            }
        })
        .rejected();
    }
    verification_history(|events| {
        events[CHANGE].payload["path"] = json!("");
        events[RECOVERY].payload["relative_path"] = json!("");
    })
    .rejected();
}

#[test]
fn verification_chain_rejects_duplicates_reordering_and_non_unique_sequences() {
    for index in 0..TERMINAL {
        verification_history(|events| {
            events.remove(index);
        })
        .rejected();
    }
    for index in 0..=STEP_FAILED {
        verification_history(|events| {
            let mut duplicate = events[index].clone();
            duplicate.sequence_no = Some(10);
            events.push(duplicate);
        })
        .rejected();
        verification_history(|events| {
            let mut extra = events[index].clone();
            extra.event_type = "observation".into();
            extra.event_id = "later".into();
            events.push(extra);
        })
        .rejected();
    }
    for index in 0..STEP_FAILED {
        verification_history(|events| events.swap(index, index + 1)).rejected();
    }
    verification_history(|events| events[TERMINAL].sequence_no = Some(10)).rejected();
    verification_history(|events| events[FAILURE].sequence_no = None).rejected();
}

#[test]
fn existing_completed_and_draft_terminals_keep_their_legacy_rules() {
    let fixture = Fixture::new();
    fixture.start("edit", Some("opaque"));
    fixture.records(&[verification_record()], &[]);
    fixture.event(
        "model_call_completed",
        "edit:model_completed",
        call_identity(),
    );
    let mut expected = counts();
    expected["resolved_started_calls"] = json!(1);
    expected["matched_success_calls"] = json!(1);
    fixture.check(expected.clone());

    let draft = draft_fixture();
    draft_terminal(&draft, draft_payload());
    draft.event("model_action_failed", "edit:action_failed", json!({}));
    draft.check(expected);
}

#[test]
fn completed_cannot_override_recorded_link_failure() {
    let fixture = verification_fixture();
    fixture.event(
        "model_call_completed",
        "edit:model_completed",
        call_identity(),
    );
    fixture.rejected();
}

#[test]
fn failed_verification_counts_one_bill_but_incomplete_history_only_has_a_subtotal() {
    let fixture = verification_fixture();
    let bills = fixture.dir.path().join("synthetic-bills.jsonl");
    let bill = json!({
        "schema_version":1, "bill_line_id":"bill-1", "model_call_id":"opaque",
        "task_run_id":"run", "amount_usd_nanos":100,
        "identity":{"provider_id":"provider", "endpoint_id":"endpoint", "model_id":"model"}
    });
    fs::write(&bills, format!("{bill}\n")).unwrap();
    let query = || {
        let output = Command::new(env!("CARGO_BIN_EXE_steerbox"))
            .env_clear()
            .args(["model-call", "usage"])
            .arg(fixture.config.config_path())
            .args(["--by-task", "--reconcile", "--bills"])
            .arg(&bills)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let report: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report.len(), 1);
        assert_eq!(report[0]["coverage"]["matched_success_calls"], 1);
        assert_eq!(report[0]["billing"]["billed_calls"], 1);
        assert_eq!(report[0]["billing"]["subtotal_usd_nanos"], 100);
        report[0]["billing"]["complete_usd_nanos"].clone()
    };
    assert_eq!(query(), Value::Null);
    verification_terminal(&fixture);
    assert_eq!(query(), 100);
}

#[test]
fn verification_terminal_requires_matching_success_ledger() {
    let fixture = verification_fixture();
    verification_terminal(&fixture);
    fixture.records(&[], &[]);
    fixture.rejected();
    fixture.records(&[], &[record("edit", "opaque", true)]);
    fixture.rejected();
    for (field, value) in [
        ("error_class", Value::Null),
        ("error_class", json!("markdown_draft_rejected")),
        ("verification_status", json!("passed")),
        ("tool_call_count", json!(1)),
        ("task_run_id", json!("other")),
    ] {
        let mut row = verification_record();
        row[field] = value;
        fixture.records(&[row], &[]);
        fixture.rejected();
    }
}
