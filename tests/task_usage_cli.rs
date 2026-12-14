use serde_json::{json, Value};
use std::fs;
use std::process::{Command, Output};
use steerbox::model_call_store::ModelCallStore;
use steerbox::runtime_config::RuntimeConfig;

struct Fixture {
    dir: tempfile::TempDir,
    config: RuntimeConfig,
}

fn identity(model: &str) -> Value {
    json!({"provider_id":"relay", "endpoint_id":"fixture", "model_id":model})
}

fn call(id: &str, run: &str, model: &str, failed: bool) -> Value {
    let mut row = identity(model);
    let fields = row.as_object_mut().unwrap();
    let common = json!({
        "model_call_id":id, "task_id":"same-task", "task_run_id":run,
        "agent_role":"reviewer", "route_decision_id":format!("route-{id}"),
        "resolved_prompt_pack_id":"pack", "started_at":"2026-01-01T00:00:00Z",
        "input_tokens":1_000_000, "output_tokens":0
    });
    fields.extend(common.as_object().unwrap().clone());
    let outcome = if failed {
        json!({
            "schema_version":1, "failure_stage":"provider_invocation",
            "failure_class":"timeout", "ended_at":"2026-01-01T00:00:01Z"
        })
    } else {
        json!({
            "input_context_hash":"sha256:fixture", "output_artifact_ref":"trace:fixture",
            "streaming":false, "finish_reason":"stop", "tool_call_count":0,
            "verification_status":"not_run", "created_at":"2026-01-01T00:00:01Z"
        })
    };
    fields.extend(outcome.as_object().unwrap().clone());
    row
}

fn price(id: &str, model: &str, usd: u32) -> Value {
    json!({"model_call_id":id, "price":{
        "identity":identity(model), "input_usd_per_million":usd, "output_usd_per_million":1
    }})
}

fn jsonl(rows: &[Value]) -> String {
    rows.iter().map(|row| format!("{row}\n")).collect()
}

impl Fixture {
    fn new(failed_id: &str) -> Self {
        fs::create_dir_all("/temp/steerbox").unwrap();
        let dir = tempfile::Builder::new()
            .prefix("task-usage-")
            .tempdir_in("/temp/steerbox")
            .unwrap();
        let name = dir.path().file_name().unwrap().to_str().unwrap();
        let config = RuntimeConfig::default_for_project(name).unwrap();
        config.write_json(config.config_path()).unwrap();
        let [ok, failed, ..] = ModelCallStore::storage_paths_for(config.model_calls_path());
        fs::create_dir_all(ok.parent().unwrap()).unwrap();
        fs::write(
            ok,
            jsonl(&[
                call("b-ok", "run-b", "backup", false),
                call("a-ok", "run-a", "backup", false),
            ]),
        )
        .unwrap();
        fs::write(failed, jsonl(&[call(failed_id, "run-a", "primary", true)])).unwrap();
        Self { dir, config }
    }

    fn invoke(&self, by_task: bool, prices: &[Value]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_steerbox"));
        cmd.env_clear()
            .args(["model-call", "usage"])
            .arg(self.config.config_path());
        if by_task {
            cmd.arg("--by-task");
        }
        if !prices.is_empty() {
            let path = self.dir.path().join("prices.jsonl");
            fs::write(&path, jsonl(prices)).unwrap();
            cmd.arg("--prices").arg(path);
        }
        assert!(!self.config.events_path().exists());
        let output = cmd.output().unwrap();
        assert!(!self.config.events_path().exists());
        output
    }

    fn report(&self, by_task: bool, prices: &[Value]) -> Vec<Value> {
        let output = self.invoke(by_task, prices);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }
}

fn usage(ok: u64, failed: u64, priced: u64, subtotal: Option<f64>) -> Value {
    json!({
        "successful_calls":ok, "failed_calls":failed, "priced_calls":priced,
        "estimated_usd":subtotal, "cache_measured_calls":0, "cache_hit_calls":0,
        "cache_read_tokens":0, "input_tokens_in_cache_sample":0,
        "cache_hit_rate_by_call":null, "cache_hit_rate_by_input_token":null
    })
}

fn model_row(model: &str, totals: Value, unpriced: u64) -> Value {
    json!({"identity":identity(model), "usage":totals, "unpriced_calls":unpriced})
}

#[test]
fn task_usage_includes_failed_primary_and_separates_runs_in_sorted_order() {
    let rows = Fixture::new("a-fail").report(
        true,
        &[
            price("a-ok", "backup", 2),
            price("a-fail", "primary", 3),
            price("b-ok", "backup", 7),
        ],
    );
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["task_run_id"], "run-a");
    assert_eq!(rows[0]["usage"], usage(1, 1, 2, Some(5.0)));
    assert_eq!(rows[0]["unpriced_calls"], 0);
    assert_eq!(rows[0]["complete_estimate_usd"], 5.0);
    let models = rows[0]["models"].as_array().unwrap();
    assert_eq!(models.len(), 2);
    assert!(models.contains(&model_row("primary", usage(0, 1, 1, Some(3.0)), 0)));
    assert!(models.contains(&model_row("backup", usage(1, 0, 1, Some(2.0)), 0)));
    assert_eq!(
        rows[1],
        json!({
            "task_run_id":"run-b", "usage":usage(1, 0, 1, Some(7.0)),
            "unpriced_calls":0, "complete_estimate_usd":7.0,
            "models":[model_row("backup", usage(1, 0, 1, Some(7.0)), 0)]
        })
    );
}

#[test]
fn missing_prices_keep_known_subtotals_but_not_complete_estimates() {
    let fixture = Fixture::new("a-fail");
    let rows = fixture.report(true, &[price("a-ok", "backup", 2)]);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["usage"], usage(1, 1, 1, Some(2.0)));
    assert_eq!(rows[0]["unpriced_calls"], 1);
    assert!(rows[0]["models"].as_array().unwrap().contains(&model_row(
        "primary",
        usage(0, 1, 0, None),
        1
    )));
    assert_eq!(rows[1]["usage"], usage(1, 0, 0, None));
    assert_eq!(rows[1]["unpriced_calls"], 1);
    for row in rows {
        assert_eq!(row.get("complete_estimate_usd"), Some(&Value::Null));
    }
    let unpriced = fixture.report(true, &[]);
    assert_eq!(unpriced[0]["usage"], usage(1, 1, 0, None));
    assert_eq!(unpriced[0]["unpriced_calls"], 2);
    assert_eq!(unpriced[0].get("complete_estimate_usd"), Some(&Value::Null));
}

#[test]
fn task_rates_weight_measured_samples_across_models() {
    let fixture = Fixture::new("unknown");
    let [ok, failed, ..] = ModelCallStore::storage_paths_for(fixture.config.model_calls_path());
    let mut hit = call("hit", "run-a", "backup", false);
    hit["cache_read_tokens"] = json!(500_000);
    let mut misses = Vec::new();
    for id in ["miss-a", "miss-b"] {
        let mut miss = call(id, "run-a", "primary", true);
        miss["input_tokens"] = json!(500_000);
        miss["cache_read_tokens"] = json!(0);
        misses.push(miss);
    }
    misses.push(call("unknown", "run-a", "primary", true));
    fs::write(ok, jsonl(&[hit])).unwrap();
    fs::write(failed, jsonl(&misses)).unwrap();
    let rows = fixture.report(true, &[]);
    let totals = &rows[0]["usage"];
    assert_eq!(totals["failed_calls"], 3);
    assert_eq!(totals["cache_measured_calls"], 3);
    assert_eq!(totals["cache_hit_rate_by_call"], 1.0 / 3.0);
    assert_eq!(totals["cache_hit_rate_by_input_token"], 0.25);
}

#[test]
fn unsafe_task_id_rejects_the_whole_report_without_echoing_it() {
    let fixture = Fixture::new("a-fail");
    let [ok, ..] = ModelCallStore::storage_paths_for(fixture.config.model_calls_path());
    let unsafe_id = "env:UNSAFE_TEST_ONLY";
    fs::write(ok, jsonl(&[call("b-ok", unsafe_id, "backup", false)])).unwrap();
    let output = fixture.invoke(true, &[]);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(!String::from_utf8_lossy(&output.stderr).contains(unsafe_id));
}

#[test]
fn duplicate_call_id_across_tasks_and_logs_rejects_the_entire_report() {
    let output = Fixture::new("b-ok").invoke(true, &[]);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("duplicate"));
}

#[test]
fn legacy_usage_keeps_flat_model_rows_across_tasks() {
    let fixture = Fixture::new("a-fail");
    let rows = fixture.report(false, &[price("a-ok", "backup", 2)]);
    assert_eq!(rows.len(), 2);
    assert!(rows.contains(&model_row("backup", usage(2, 0, 1, Some(2.0)), 1)));
    assert!(rows.contains(&model_row("primary", usage(0, 1, 0, None), 1)));
    let unpriced = fixture.report(false, &[]);
    assert_eq!(unpriced.len(), 2);
    assert!(unpriced.contains(&model_row("backup", usage(2, 0, 0, None), 2)));
}
