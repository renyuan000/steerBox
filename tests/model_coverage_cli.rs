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
