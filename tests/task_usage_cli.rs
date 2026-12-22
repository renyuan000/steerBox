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
    let mut result = json!({
        "successful_calls":ok, "failed_calls":failed, "priced_calls":priced,
        "estimated_usd":subtotal, "cache_measured_calls":0, "cache_hit_calls":0,
        "cache_read_tokens":0, "input_tokens_in_cache_sample":0,
        "cache_hit_rate_by_call":null, "cache_hit_rate_by_input_token":null
    });
    if ok + failed > 0 {
        result["tokens"] = token_sample(ok + failed, (ok + failed) * 1_000_000);
    }
    result
}

fn token_sample(calls: u64, input: u64) -> Value {
    json!({"measured_calls":calls, "input_tokens":input, "output_tokens":0})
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
fn reasoning_samples_include_failures_without_double_charging_or_filling_gaps() {
    let fixture = Fixture::new("a-fail");
    let [ok, failed, ..] = ModelCallStore::storage_paths_for(fixture.config.model_calls_path());
    let mut success = call("a-ok", "run-a", "backup", false);
    success["output_tokens"] = json!(1_000_000);
    success["reasoning_tokens"] = json!(0);
    let mut failure = call("a-fail", "run-a", "primary", true);
    failure["output_tokens"] = json!(2_000_000);
    failure["reasoning_tokens"] = json!(1_500_000);
    let mut invalid = call("b-ok", "run-b", "backup", false);
    invalid["reasoning_tokens"] = json!(1);
    fs::write(ok, jsonl(&[success, invalid])).unwrap();
    fs::write(failed, jsonl(&[failure])).unwrap();
    let rows = fixture.report(
        true,
        &[price("a-ok", "backup", 2), price("a-fail", "primary", 3)],
    );
    assert_eq!(rows[0]["complete_estimate_usd"], 8.0);
    assert_eq!(
        rows[0]["usage"]["reasoning"],
        json!({"measured_calls":2,"reasoning_tokens":1_500_000,"output_tokens":3_000_000})
    );
    let models = rows[0]["models"].as_array().unwrap();
    assert_eq!(models.len(), 2);
    for row in models {
        assert_eq!(row["usage"]["reasoning"]["measured_calls"], 1);
    }
    assert!(rows[1]["usage"].get("reasoning").is_none());
}

#[test]
fn conflicting_counters_prevent_complete_task_estimate_even_with_prices() {
    let fixture = Fixture::new("a-fail");
    let [_, failed, ..] = ModelCallStore::storage_paths_for(fixture.config.model_calls_path());
    let mut row = call("a-fail", "run-a", "primary", true);
    row["output_tokens"] = json!(2);
    row["reasoning_tokens"] = json!(1);
    row["reported_total_tokens"] = json!(1_000_001);
    fs::write(failed, jsonl(&[row])).unwrap();
    let rows = fixture.report(
        true,
        &[
            price("a-ok", "backup", 2),
            price("a-fail", "primary", 3),
            price("b-ok", "backup", 7),
        ],
    );
    let mut expected = usage(1, 1, 1, Some(2.0));
    expected["token_conflict_calls"] = json!(1);
    expected["tokens"] = token_sample(1, 1_000_000);
    assert_eq!(rows[0]["usage"], expected);
    assert!(rows[0]["usage"].get("reasoning").is_none());
    assert_eq!(rows[0]["unpriced_calls"], 1);
    assert_eq!(rows[0].get("complete_estimate_usd"), Some(&Value::Null));
    assert_eq!(rows[1]["complete_estimate_usd"], 7.0);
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
fn cache_writes_include_failed_calls_and_explicit_zero_without_changing_reads_or_prices() {
    let fixture = Fixture::new("write-only");
    let [ok, failed, ..] = ModelCallStore::storage_paths_for(fixture.config.model_calls_path());
    let mut mixed = call("mixed", "run-a", "backup", false);
    mixed["cache_read_tokens"] = json!(250_000);
    mixed["cache_write_tokens"] = json!(250_000);
    let mut zero = call("zero", "run-a", "backup", false);
    zero["input_tokens"] = json!(500_000);
    zero["cache_write_tokens"] = json!(0);
    let mut write_only = call("write-only", "run-a", "primary", true);
    write_only["input_tokens"] = json!(500_000);
    write_only["cache_write_tokens"] = json!(250_000);
    fs::write(ok, jsonl(&[mixed, zero])).unwrap();
    fs::write(failed, jsonl(&[write_only])).unwrap();

    let mut mixed_price = price("mixed", "backup", 2);
    mixed_price["price"]["cache_read_usd_per_million"] = json!(1);
    mixed_price["price"]["cache_write_usd_per_million"] = json!(5);
    let mut write_price = price("write-only", "primary", 2);
    write_price["price"]["cache_write_usd_per_million"] = json!(6);
    let prices = [mixed_price, price("zero", "backup", 2), write_price];

    let mut backup = usage(2, 0, 2, Some(3.5));
    backup["tokens"] = token_sample(2, 1_500_000);
    backup["cache_measured_calls"] = json!(1);
    backup["cache_hit_calls"] = json!(1);
    backup["cache_read_tokens"] = json!(250_000);
    backup["input_tokens_in_cache_sample"] = json!(1_000_000);
    backup["cache_hit_rate_by_call"] = json!(1.0);
    backup["cache_hit_rate_by_input_token"] = json!(0.25);
    backup["cache_writes"] = json!({
        "measured_calls":2, "write_calls":1, "write_tokens":250_000, "input_tokens":1_500_000
    });
    let mut primary = usage(0, 1, 1, Some(2.0));
    primary["tokens"] = token_sample(1, 500_000);
    primary["cache_writes"] = json!({
        "measured_calls":1, "write_calls":1, "write_tokens":250_000, "input_tokens":500_000
    });
    let mut total = backup.clone();
    total["tokens"] = token_sample(3, 2_000_000);
    total["failed_calls"] = json!(1);
    total["priced_calls"] = json!(3);
    total["estimated_usd"] = json!(5.5);
    total["cache_writes"] = json!({
        "measured_calls":3, "write_calls":2, "write_tokens":500_000, "input_tokens":2_000_000
    });
    let models = vec![
        model_row("backup", backup, 0),
        model_row("primary", primary, 0),
    ];
    assert_eq!(fixture.report(false, &prices), models);
    let tasks = fixture.report(true, &prices);
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0]["models"], json!(models));
    assert_eq!(tasks[0]["usage"], total);
    assert_eq!(tasks[0]["complete_estimate_usd"], 5.5);
}

#[test]
fn cache_writes_keep_a_zero_only_sample_separate_from_an_unmeasured_task() {
    let fixture = Fixture::new("a-fail");
    let [_, failed, ..] = ModelCallStore::storage_paths_for(fixture.config.model_calls_path());
    let mut zero = call("a-fail", "run-a", "primary", true);
    zero["cache_write_tokens"] = json!(0);
    fs::write(failed, jsonl(&[zero])).unwrap();
    let tasks = fixture.report(true, &[]);
    let sample = json!({
        "measured_calls":1, "write_calls":0, "write_tokens":0, "input_tokens":1_000_000
    });
    assert_eq!(tasks[0]["usage"]["cache_writes"], sample);
    assert_eq!(tasks[0]["models"][1]["usage"]["cache_writes"], sample);
    assert!(tasks[1]["usage"].get("cache_writes").is_none());
}

#[test]
fn cache_writes_omit_missing_and_conflicting_samples_but_keep_read_only_hits() {
    let fixture = Fixture::new("conflict");
    let [ok, failed, ..] = ModelCallStore::storage_paths_for(fixture.config.model_calls_path());
    let mut read_only = call("read-only", "run-a", "backup", false);
    read_only["cache_read_tokens"] = json!(500_000);
    let mut missing = call("no-input", "run-a", "backup", false);
    missing.as_object_mut().unwrap().remove("input_tokens");
    missing["cache_write_tokens"] = json!(10);
    let mut excess = call("excess", "run-a", "backup", false);
    excess["cache_read_tokens"] = json!(500_000);
    excess["cache_write_tokens"] = json!(500_001);
    let mut conflict = call("conflict", "run-a", "backup", true);
    conflict["reported_total_tokens"] = json!(1_000_001);
    conflict["cache_write_tokens"] = json!(100);
    fs::write(ok, jsonl(&[read_only, missing, excess])).unwrap();
    fs::write(failed, jsonl(&[conflict])).unwrap();

    let mut expected = usage(3, 1, 0, None);
    expected["tokens"] = token_sample(2, 2_000_000);
    expected["token_conflict_calls"] = json!(1);
    expected["cache_measured_calls"] = json!(1);
    expected["cache_hit_calls"] = json!(1);
    expected["cache_read_tokens"] = json!(500_000);
    expected["input_tokens_in_cache_sample"] = json!(1_000_000);
    expected["cache_hit_rate_by_call"] = json!(1.0);
    expected["cache_hit_rate_by_input_token"] = json!(0.5);
    let tasks = fixture.report(true, &[]);
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0]["usage"], expected);
    assert_eq!(
        tasks[0]["models"],
        json!([model_row("backup", expected, 4)])
    );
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

mod failures {
    use super::*;

    fn snapshot(dir: &std::path::Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
        let mut files = Vec::new();
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                files.extend(snapshot(&path));
                files.push((path, Vec::new()));
            } else {
                files.push((path.clone(), fs::read(path).unwrap()));
            }
        }
        files.sort();
        files
    }

    fn invoke(fixture: &Fixture, args: &[&str]) -> Output {
        let before = snapshot(fixture.dir.path());
        let output = Command::new(env!("CARGO_BIN_EXE_steerbox"))
            .env_clear()
            .args(["model-call", "failures"])
            .arg(fixture.config.config_path())
            .args(args)
            .output()
            .unwrap();
        assert!(
            before == snapshot(fixture.dir.path()),
            "query changed files"
        );
        for bytes in [&output.stdout, &output.stderr] {
            let text = String::from_utf8_lossy(bytes);
            assert!(!text.contains("PRIVATE_FIXTURE"));
            assert!(!text.contains(fixture.dir.path().to_str().unwrap()));
        }
        output
    }

    fn report(fixture: &Fixture) -> Vec<Value> {
        let output = invoke(fixture, &["--by-task"]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn reject(fixture: &Fixture, args: &[&str]) {
        let output = invoke(fixture, args);
        assert!(!output.status.success(), "{args:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
    }

    #[test]
    fn groups_only_failures_by_all_six_keys_in_lexical_order() {
        let fixture = Fixture::new("unused");
        let [_, failed, ..] = ModelCallStore::storage_paths_for(fixture.config.model_calls_path());
        let mut records = Vec::new();
        let mut expected = Vec::new();
        for (task, provider, endpoint, model, stage, class, count) in [
            (
                "run-a",
                "p-a",
                "e-a",
                "m-a",
                "provider_invocation",
                "invalid_request",
                1,
            ),
            (
                "run-a",
                "p-a",
                "e-a",
                "m-a",
                "provider_invocation",
                "timeout",
                2,
            ),
            (
                "run-a",
                "p-a",
                "e-a",
                "m-a",
                "provider_invocation",
                "transport",
                1,
            ),
            (
                "run-a",
                "p-a",
                "e-a",
                "m-a",
                "provider_request",
                "invalid_request",
                1,
            ),
            (
                "run-a",
                "p-a",
                "e-a",
                "m-b",
                "provider_invocation",
                "timeout",
                1,
            ),
            (
                "run-a",
                "p-a",
                "e-b",
                "m-a",
                "provider_invocation",
                "timeout",
                1,
            ),
            (
                "run-a",
                "p-b",
                "e-a",
                "m-a",
                "provider_invocation",
                "timeout",
                1,
            ),
            (
                "run-b",
                "p-a",
                "e-a",
                "m-a",
                "provider_invocation",
                "timeout",
                1,
            ),
        ] {
            expected.push(json!({
                "task_run_id":task, "provider_id":provider, "endpoint_id":endpoint,
                "model_id":model, "failure_stage":stage, "failure_class":class, "count":count
            }));
            for _ in 0..count {
                let id = format!("PRIVATE_FIXTURE-{}", records.len());
                let mut row = call(&id, task, model, true);
                row["provider_id"] = json!(provider);
                row["endpoint_id"] = json!(endpoint);
                row["failure_stage"] = json!(stage);
                row["failure_class"] = json!(class);
                records.push(row);
            }
        }
        records.reverse();
        fs::write(failed, jsonl(&records)).unwrap();
        assert_eq!(report(&fixture), expected);
    }

    #[test]
    fn missing_history_and_success_only_history_return_empty_arrays() {
        let fixture = Fixture::new("unused");
        let [ok, failed, ..] = ModelCallStore::storage_paths_for(fixture.config.model_calls_path());
        fs::remove_file(failed).unwrap();
        assert!(report(&fixture).is_empty());
        fs::remove_file(&ok).unwrap();
        fs::remove_dir(ok.parent().unwrap()).unwrap();
        assert!(report(&fixture).is_empty());
    }

    #[test]
    fn duplicate_ids_within_either_ledger_or_across_ledgers_reject_the_report() {
        for (first_failed, second_failed) in [(false, false), (true, true), (false, true)] {
            let fixture = Fixture::new("unused");
            let [ok, failed, ..] =
                ModelCallStore::storage_paths_for(fixture.config.model_calls_path());
            let mut rows = vec![call("valid", "run-a", "primary", true)];
            rows.push(call("PRIVATE_FIXTURE", "run-a", "primary", first_failed));
            rows.push(call("PRIVATE_FIXTURE", "run-b", "backup", second_failed));
            let (failures, successes): (Vec<_>, Vec<_>) = rows
                .into_iter()
                .partition(|row| row.get("failure_class").is_some());
            fs::write(ok, jsonl(&successes)).unwrap();
            fs::write(failed, jsonl(&failures)).unwrap();
            reject(&fixture, &["--by-task"]);
        }
    }

    #[test]
    fn unsafe_group_keys_reject_the_entire_report_without_echoing_values() {
        let fixture = Fixture::new("unused");
        let [_, failed, ..] = ModelCallStore::storage_paths_for(fixture.config.model_calls_path());
        for key in [
            "task_run_id",
            "provider_id",
            "endpoint_id",
            "model_id",
            "failure_stage",
            "failure_class",
        ] {
            let mut row = call("invalid", "run-b", "backup", true);
            row[key] = json!("env:PRIVATE_FIXTURE");
            fs::write(
                &failed,
                jsonl(&[call("valid", "run-a", "primary", true), row]),
            )
            .unwrap();
            reject(&fixture, &["--by-task"]);
        }
    }

    #[test]
    fn requires_exactly_one_by_task_flag() {
        let fixture = Fixture::new("a-fail");
        for args in [
            &[][..],
            &["--unknown"],
            &["--by-task", "--by-task"],
            &["--by-task", "--reconcile"],
            &["--by-task", "--prices", "PRIVATE_FIXTURE"],
            &["--by-task", "PRIVATE_FIXTURE"],
        ] {
            reject(&fixture, args);
        }
    }
}

mod reconcile {
    use super::*;
    use steerbox::domain::EventEnvelope;
    use steerbox::event_log::EventLog;

    fn invoke(fixture: &Fixture, command: &str, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_steerbox"))
            .env_clear()
            .args(["model-call", command])
            .arg(fixture.config.config_path())
            .args(args)
            .output()
            .unwrap()
    }

    fn rows(fixture: &Fixture, command: &str, args: &[&str]) -> Vec<Value> {
        let output = invoke(fixture, command, args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn event(fixture: &Fixture, row: &Value, kind: &str) {
        let task = row["task_run_id"].as_str().unwrap();
        let id = row["model_call_id"].as_str().unwrap();
        let suffix = kind.strip_prefix("model_call_").unwrap();
        let mut payload = json!({});
        for key in [
            "model_call_id",
            "provider_id",
            "endpoint_id",
            "model_id",
            "route_decision_id",
            "resolved_prompt_pack_id",
        ] {
            payload[key] = row[key].clone();
        }
        let event_id = format!("{id}:model_{suffix}");
        let mut event =
            EventEnvelope::new("loop_run", event_id, kind, task, task, payload).unwrap();
        event.task_run_id = Some(task.into());
        event.loop_run_id = Some(task.into());
        event.attempt_id = Some(format!("attempt-{id}"));
        EventLog::open(fixture.config.events_path())
            .unwrap()
            .append(event)
            .unwrap();
    }

    fn assert_coverage(fixture: &Fixture, report: &[Value]) {
        let expected = rows(fixture, "coverage", &["--by-task"]);
        assert_eq!(report.len(), expected.len());
        for (row, reference) in report.iter().zip(expected) {
            assert_eq!(row["task_run_id"], reference["task_run_id"]);
            assert_eq!(row["coverage"], reference["coverage"]);
        }
    }

    #[test]
    fn mixed_providers_keep_subtotals_and_require_complete_evidence_per_task() {
        let fixture = Fixture::new("a-fail");
        let [ok, failed, ..] = ModelCallStore::storage_paths_for(fixture.config.model_calls_path());
        let mut primary = call("a-fail", "run-a", "primary", true);
        primary["provider_id"] = json!("other-relay");
        let mut primary_price = price("a-fail", "primary", 3);
        primary_price["price"]["identity"]["provider_id"] = json!("other-relay");
        event(&fixture, &primary, "model_call_started");
        event(&fixture, &primary, "model_call_failed");
        fs::write(failed, jsonl(&[primary])).unwrap();

        let mut records = Vec::new();
        let mut prices = vec![primary_price];
        for (task, id) in [
            ("run-a", "a-ok"),
            ("run-b", "b-ok"),
            ("run-c", "c-ok"),
            ("run-d", "d-ok"),
            ("run-d", "d-missing"),
        ] {
            let row = call(id, task, "backup", false);
            if task != "run-b" {
                event(&fixture, &row, "model_call_started");
            }
            if task != "run-c" {
                event(&fixture, &row, "model_call_completed");
            }
            if id != "d-missing" {
                records.push(row);
                prices.push(price(id, "backup", 2));
            }
        }
        fs::write(ok, jsonl(&records)).unwrap();
        let path = fixture.dir.path().join("prices.jsonl");
        fs::write(&path, jsonl(&prices)).unwrap();
        let path = path.to_str().unwrap();
        let baseline = rows(&fixture, "usage", &["--by-task", "--prices", path]);
        let report = rows(
            &fixture,
            "usage",
            &["--by-task", "--reconcile", "--prices", path],
        );
        assert_coverage(&fixture, &report);
        assert_eq!(report.len(), 4);
        assert_eq!(baseline.len(), 4);
        for (row, mut original) in report.iter().zip(baseline) {
            let task = row["task_run_id"].as_str().unwrap();
            assert_eq!(original["task_run_id"], task);
            assert!(original.get("coverage").is_none());
            if task == "run-a" {
                assert_eq!(original["complete_estimate_usd"], 5.0);
                assert_eq!(row["models"].as_array().unwrap().len(), 2);
            } else {
                let gap = match task {
                    "run-b" => "record_without_start",
                    "run-c" => "started_without_model_terminal",
                    "run-d" => "started_without_record",
                    _ => panic!("unexpected task {task}"),
                };
                assert_eq!(row["coverage"][gap], 1);
                assert_eq!(original["complete_estimate_usd"], 2.0);
                original["complete_estimate_usd"] = Value::Null;
            }
            original["coverage"] = row["coverage"].clone();
            assert_eq!(row, &original);
        }
    }

    #[test]
    fn event_only_task_is_visible_without_records_or_prices() {
        let fixture = Fixture::new("a-fail");
        let [ok, failed, ..] = ModelCallStore::storage_paths_for(fixture.config.model_calls_path());
        fs::write(ok, "").unwrap();
        fs::write(failed, "").unwrap();
        let row = call("pending", "run-only", "primary", false);
        event(&fixture, &row, "model_call_started");
        let report = rows(&fixture, "usage", &["--by-task", "--reconcile"]);
        assert_coverage(&fixture, &report);
        assert_eq!(report.len(), 1);
        let task = &report[0];
        assert_eq!(task["task_run_id"], "run-only");
        assert_eq!(task["coverage"]["started_without_record"], 1);
        assert_eq!(task["coverage"]["started_without_model_terminal"], 1);
        assert_eq!(task["usage"], usage(0, 0, 0, None));
        assert_eq!(task["models"], json!([]));
        assert_eq!(task.get("complete_estimate_usd"), Some(&Value::Null));
    }

    #[test]
    fn unattributed_legacy_event_prevents_claiming_complete_cost() {
        let fixture = Fixture::new("a-fail");
        let row = call("b-ok", "run-b", "backup", false);
        event(&fixture, &row, "model_call_started");
        event(&fixture, &row, "model_call_completed");
        let legacy = EventEnvelope::new(
            "loop_run",
            "legacy",
            "model_call_started",
            "old",
            "old",
            json!({}),
        )
        .unwrap();
        EventLog::open(fixture.config.events_path())
            .unwrap()
            .append(legacy)
            .unwrap();
        let path = fixture.dir.path().join("prices.jsonl");
        fs::write(&path, jsonl(&[price("b-ok", "backup", 7)])).unwrap();
        let report = rows(
            &fixture,
            "usage",
            &[
                "--by-task",
                "--reconcile",
                "--prices",
                path.to_str().unwrap(),
            ],
        );
        assert_coverage(&fixture, &report);
        assert_eq!(report[0]["task_run_id"], Value::Null);
        assert_eq!(report[0]["coverage"]["unclassified_legacy_events"], 1);
        assert_eq!(report[2]["task_run_id"], "run-b");
        assert_eq!(report[2]["usage"]["estimated_usd"], 7.0);
        assert_eq!(report[2].get("complete_estimate_usd"), Some(&Value::Null));
    }

    #[test]
    fn invalid_reconciliation_arguments_emit_no_report() {
        let fixture = Fixture::new("a-fail");
        for args in [
            &["--reconcile"][..],
            &["--by-task", "--reconcile", "--reconcile"],
            &["--by-task", "--reconcile", "--by-task"],
            &["--by-task", "--reconcile", "--prices"],
            &["--by-task", "--reconcile", "--unknown"],
        ] {
            let output = invoke(&fixture, "usage", args);
            assert!(!output.status.success(), "{args:?}");
            assert!(output.stdout.is_empty(), "{args:?}");
        }
    }

    mod bills {
        use super::*;

        fn bill(id: &str, run: &str, model: &str, nanos: u64) -> Value {
            json!({
                "schema_version":1, "bill_line_id":format!("PRIVATE_FIXTURE-{id}"),
                "model_call_id":id, "task_run_id":run, "identity":identity(model),
                "amount_usd_nanos":nanos
            })
        }

        fn billing(
            billed: u64,
            missing: u64,
            subtotal: Option<u64>,
            complete: Option<u64>,
        ) -> Value {
            json!({
                "billed_calls":billed, "unbilled_calls":missing,
                "subtotal_usd_nanos":subtotal, "complete_usd_nanos":complete
            })
        }

        fn covered() -> Fixture {
            let fixture = Fixture::new("a-fail");
            for (id, run, model, failed) in [
                ("a-ok", "run-a", "backup", false),
                ("a-fail", "run-a", "primary", true),
                ("b-ok", "run-b", "backup", false),
            ] {
                let row = call(id, run, model, failed);
                let terminal = if failed {
                    "model_call_failed"
                } else {
                    "model_call_completed"
                };
                event(&fixture, &row, "model_call_started");
                event(&fixture, &row, terminal);
            }
            fixture
        }

        fn query(fixture: &Fixture, args: &[&str]) -> Output {
            let output = invoke(fixture, "usage", args);
            for bytes in [&output.stdout, &output.stderr] {
                let text = String::from_utf8_lossy(bytes);
                let dir = fixture.dir.path().to_str().unwrap();
                for private in ["PRIVATE_FIXTURE", dir, "a-fail", "a-ok", "b-ok"] {
                    assert!(!text.contains(private), "billing query leaked input");
                }
            }
            output
        }

        fn report(fixture: &Fixture, bills: &[Value], prices: &[Value]) -> Vec<Value> {
            let path = fixture.dir.path().join("PRIVATE_FIXTURE.jsonl");
            fs::write(&path, jsonl(bills)).unwrap();
            let path = path.to_str().unwrap();
            let mut args = vec!["--by-task", "--reconcile", "--bills", path];
            let price_path = fixture.dir.path().join("prices.jsonl");
            if !prices.is_empty() {
                fs::write(&price_path, jsonl(prices)).unwrap();
                args.extend(["--prices", price_path.to_str().unwrap()]);
            }
            let output = query(fixture, &args);
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            serde_json::from_slice(&output.stdout).unwrap()
        }

        fn delivery_bills() -> [Value; 3] {
            [
                bill("a-ok", "run-a", "backup", 123),
                bill("a-fail", "run-a", "primary", 37),
                bill("b-ok", "run-b", "backup", 40),
            ]
        }

        fn delivery(id: &str, runs: &[&str], outcome: &str) -> Value {
            json!({
                "schema_version":1, "delivery_id":format!("PRIVATE_FIXTURE-job-{id}"),
                "task_run_ids":runs, "outcome":outcome,
                "evidence_ref":format!("PRIVATE_FIXTURE-check-{id}")
            })
        }

        fn delivery_query(fixture: &Fixture, bills: &[Value], deliveries: &[Value]) -> Output {
            let bills_path = fixture.dir.path().join("PRIVATE_FIXTURE-bills.jsonl");
            let path = fixture.dir.path().join("PRIVATE_FIXTURE-deliveries.jsonl");
            fs::write(&bills_path, jsonl(bills)).unwrap();
            fs::write(&path, jsonl(deliveries)).unwrap();
            query(
                fixture,
                &[
                    "--by-task",
                    "--reconcile",
                    "--bills",
                    bills_path.to_str().unwrap(),
                    "--deliveries",
                    path.to_str().unwrap(),
                ],
            )
        }

        fn delivery_query_without_bills(
            fixture: &Fixture,
            deliveries: &[Value],
            prices: &[Value],
        ) -> Output {
            let path = fixture.dir.path().join("PRIVATE_FIXTURE-deliveries.jsonl");
            fs::write(&path, jsonl(deliveries)).unwrap();
            let prices_path = fixture.dir.path().join("PRIVATE_FIXTURE-prices.jsonl");
            let mut args = vec!["--by-task", "--reconcile"];
            let deliveries_path = path.to_str().unwrap();
            let price_path = prices_path.to_str().unwrap();
            if !prices.is_empty() {
                fs::write(&prices_path, jsonl(prices)).unwrap();
                args.extend(["--prices", price_path]);
            }
            args.extend(["--deliveries", deliveries_path]);
            query(fixture, &args)
        }

        #[track_caller]
        fn check_delivery_cost(
            fixture: &Fixture,
            bills: &[Value],
            deliveries: &[Value],
            mut expected: Value,
            events_complete: bool,
        ) {
            expected["cost_basis"] = json!("submitted_model_call_bills");
            let tasks = report(fixture, bills, &[]);
            let output = delivery_query(fixture, bills, deliveries);
            assert!(output.status.success(), "{:?}", output.stderr);
            let actual: Value = serde_json::from_slice(&output.stdout).unwrap();
            let mut tokens = json!({
                "recorded_calls":3, "measured_calls":3, "complete":events_complete,
                "input_tokens":3_000_000, "output_tokens":0, "per_accepted_delivery":null
            });
            if events_complete && expected["accepted"] != 0 && expected["pending"] == 0 {
                tokens["per_accepted_delivery"] = json!({
                    "input_tokens":3_000_000, "output_tokens":0, "divisor":expected["accepted"]
                });
            }
            assert_eq!(
                actual,
                json!({"tasks":tasks, "delivery_cost":expected, "delivery_tokens":tokens})
            );
        }

        #[test]
        fn delivery_tokens_distinguish_unknown_from_zero() {
            let fixture = covered();
            let [ok, failed, ..] =
                ModelCallStore::storage_paths_for(fixture.config.model_calls_path());
            for measured in [false, true] {
                let sample = |id, run, model, failure| {
                    let mut row = call(id, run, model, failure);
                    if measured {
                        row["input_tokens"] = json!(0);
                    } else {
                        row.as_object_mut().unwrap().remove("input_tokens");
                    }
                    row
                };
                let success = [
                    sample("a-ok", "run-a", "backup", false),
                    sample("b-ok", "run-b", "backup", false),
                ];
                let failure = sample("a-fail", "run-a", "primary", true);
                fs::write(&ok, jsonl(&success)).unwrap();
                fs::write(&failed, jsonl(&[failure])).unwrap();
                let out = delivery_query(
                    &fixture,
                    &delivery_bills(),
                    &[delivery("all", &["run-a", "run-b"], "accepted")],
                );
                assert!(out.status.success());
                let report: Value = serde_json::from_slice(&out.stdout).unwrap();
                assert_eq!(report["delivery_cost"]["complete_usd_nanos"], 200);
                let expected = if measured {
                    json!({"recorded_calls":3,"measured_calls":3,"complete":true,
                           "input_tokens":0,"output_tokens":0,
                           "per_accepted_delivery":{"input_tokens":0,"output_tokens":0,"divisor":1}})
                } else {
                    for task in report["tasks"].as_array().unwrap() {
                        assert!(task["usage"].get("tokens").is_none());
                    }
                    json!({"recorded_calls":3,"measured_calls":0,"complete":false,
                           "input_tokens":null,"output_tokens":null,"per_accepted_delivery":null})
                };
                assert_eq!(report["delivery_tokens"], expected);
            }
        }

        #[test]
        fn delivery_tokens_include_failed_attempts_and_require_complete_measurement() {
            let fixture = covered();
            let [_, failed, ..] =
                ModelCallStore::storage_paths_for(fixture.config.model_calls_path());
            let mut row = call("a-fail", "run-a", "primary", true);
            row["output_tokens"] = json!(35);
            row["reasoning_tokens"] = json!(24);
            let query_tokens = |failure: &Value| {
                fs::write(&failed, jsonl(std::slice::from_ref(failure))).unwrap();
                let out = delivery_query(
                    &fixture,
                    &delivery_bills(),
                    &[
                        delivery("a", &["run-a"], "accepted"),
                        delivery("b", &["run-b"], "failed"),
                    ],
                );
                assert!(out.status.success());
                let report: Value = serde_json::from_slice(&out.stdout).unwrap();
                assert_eq!(report["delivery_cost"]["complete_usd_nanos"], 200);
                report
            };
            let report = query_tokens(&row);
            assert_eq!(
                report["delivery_tokens"]["per_accepted_delivery"],
                json!({"input_tokens":3_000_000,"output_tokens":35,"divisor":1})
            );
            assert_eq!(report["tasks"][0]["usage"]["tokens"]["output_tokens"], 35);
            assert_eq!(
                report["tasks"][0]["models"][1]["usage"]["tokens"]["output_tokens"],
                35
            );
            row["reported_total_tokens"] = json!(1_000_034);
            assert_eq!(query_tokens(&row)["delivery_tokens"]["measured_calls"], 2);
            row.as_object_mut().unwrap().remove("reported_total_tokens");
            row.as_object_mut().unwrap().remove("output_tokens");
            let incomplete = query_tokens(&row);
            assert_eq!(
                incomplete["delivery_tokens"],
                json!({"recorded_calls":3,"measured_calls":2,"complete":false,
                       "input_tokens":2_000_000,"output_tokens":0,"per_accepted_delivery":null})
            );
        }

        #[test]
        fn external_outcomes_count_failed_calls_and_failed_deliveries_once() {
            let fixture = covered();
            let bills = delivery_bills();
            for (outcome, accepted, failed) in [("failed", 1, 1), ("accepted", 2, 0)] {
                let mut costs = vec![json!({"task_run_count":1,"complete_usd_nanos":160})];
                if accepted == 2 {
                    costs.push(json!({"task_run_count":1,"complete_usd_nanos":40}));
                }
                check_delivery_cost(
                    &fixture,
                    &bills,
                    &[
                        delivery("a", &["run-a"], "accepted"),
                        delivery("b", &["run-b"], outcome),
                    ],
                    json!({
                        "outcome_source":"external", "deliveries":2, "accepted":accepted,
                        "failed":failed, "cancelled":0, "pending":0, "complete_usd_nanos":200,
                        "per_accepted_delivery":{"usd_nanos":200, "divisor":accepted},
                        "accepted_delivery_costs":costs
                    }),
                    true,
                );
            }
        }

        #[test]
        fn accepted_delivery_costs_follow_manifest_order_not_the_cohort_average() {
            let fixture = covered();
            let bills = delivery_bills();
            let deliveries = [
                delivery("b", &["run-b"], "accepted"),
                delivery("a", &["run-a"], "accepted"),
            ];
            // The cohort average is 100, but run-a includes both 123 and the failed call's 37.
            let mut expected = json!({
                "outcome_source":"external", "deliveries":2, "accepted":2,
                "failed":0, "cancelled":0, "pending":0, "complete_usd_nanos":200,
                "per_accepted_delivery":{"usd_nanos":200,"divisor":2},
                "accepted_delivery_costs":[
                    {"task_run_count":1,"complete_usd_nanos":40},
                    {"task_run_count":1,"complete_usd_nanos":160}
                ]
            });
            check_delivery_cost(&fixture, &bills, &deliveries, expected.clone(), true);

            let [ok, _, backup] = bills;
            expected["complete_usd_nanos"] = Value::Null;
            expected["per_accepted_delivery"] = Value::Null;
            expected["accepted_delivery_costs"][1]["complete_usd_nanos"] = Value::Null;
            check_delivery_cost(&fixture, &[ok, backup], &deliveries, expected, true);
        }

        #[test]
        fn one_accepted_delivery_spans_runs_and_requires_every_bill() {
            let fixture = covered();
            let bills = delivery_bills();
            let deliveries = [delivery("a", &["run-b", "run-a"], "accepted")];
            let mut expected = json!({
                "outcome_source":"external", "deliveries":1, "accepted":1,
                "failed":0, "cancelled":0, "pending":0, "complete_usd_nanos":200,
                "per_accepted_delivery":{"usd_nanos":200, "divisor":1},
                "accepted_delivery_costs":[{"task_run_count":2,"complete_usd_nanos":200}]
            });
            check_delivery_cost(&fixture, &bills, &deliveries, expected.clone(), true);
            expected["complete_usd_nanos"] = Value::Null;
            expected["per_accepted_delivery"] = Value::Null;
            expected["accepted_delivery_costs"] =
                json!([{"task_run_count":2,"complete_usd_nanos":null}]);
            let [ok, _, backup] = bills;
            check_delivery_cost(&fixture, &[ok, backup], &deliveries, expected, true);
        }

        #[test]
        fn installed_empty_sum_delivery_cost() {
            use std::path::{Path, PathBuf};

            let manifest_entry = |runs: &[&str], outcome: &str, digit: &str| {
                let mut row = delivery("empty-sum-v1", runs, outcome);
                row["delivery_id"] = json!("empty-sum-v1");
                row["evidence_ref"] = json!(format!("sha256:{}", digit.repeat(64)));
                row
            };
            let snapshots = [
                manifest_entry(&["task-comment"], "failed", "a"),
                manifest_entry(&["task-comment", "task-fixed"], "accepted", "b"),
            ];
            let (binary, manifest, installed) = match (
                std::env::var_os("STEERBOX_TEST_INSTALLED_BIN"),
                std::env::var_os("STEERBOX_TEST_SUM_MANIFEST"),
            ) {
                (Some(binary), Some(manifest)) => {
                    assert!(Path::new(&binary).is_absolute());
                    assert!(Path::new(&manifest).is_absolute());
                    let contents = fs::read_to_string(manifest).unwrap();
                    (PathBuf::from(binary), contents, true)
                }
                (None, None) => (
                    PathBuf::from(env!("CARGO_BIN_EXE_steerbox")),
                    jsonl(&snapshots),
                    false,
                ),
                _ => panic!("installed sum check requires both binary and manifest"),
            };
            let lines: Vec<_> = manifest.lines().collect();
            let [comment, fixed] = lines.as_slice() else {
                panic!("expected two delivery snapshots");
            };
            let mut previous = None;
            for (line, mut expected) in lines.iter().zip(snapshots) {
                let row: Value = serde_json::from_str(line).unwrap();
                let evidence = row["evidence_ref"].as_str().unwrap();
                let hash = evidence.strip_prefix("sha256:").unwrap();
                assert_eq!(hash.len(), 64);
                assert!(hash
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
                assert_ne!(previous.as_deref(), Some(evidence));
                previous = Some(evidence.to_owned());
                expected["evidence_ref"] = json!(evidence);
                assert_eq!(row, expected);
            }

            let fixture = Fixture::new("unused");
            let [ok, failed, ..] =
                ModelCallStore::storage_paths_for(fixture.config.model_calls_path());
            fs::write(failed, "").unwrap();
            // Both calls completed. Only the independent delivery outcome changes.
            let calls = [
                call("sum-comment", "task-comment", "primary", false),
                call("sum-fixed", "task-fixed", "primary", false),
            ];
            let bills = [
                bill("sum-comment", "task-comment", "primary", 37),
                bill("sum-fixed", "task-fixed", "primary", 123),
            ];
            let record_events = |row: &Value| {
                event(&fixture, row, "model_call_started");
                event(&fixture, row, "model_call_completed");
            };
            let bills_path = fixture.dir.path().join("bills.jsonl");
            let delivery_path = fixture.dir.path().join("delivery.jsonl");
            let query_cost = |line: &str, bills: &[Value]| {
                fs::write(&delivery_path, format!("{line}\n")).unwrap();
                fs::write(&bills_path, jsonl(bills)).unwrap();
                let output = Command::new(&binary)
                    .env_clear()
                    .current_dir(fixture.dir.path())
                    .args(["model-call", "usage"])
                    .arg(fixture.config.config_path())
                    .args(["--by-task", "--reconcile", "--bills"])
                    .arg(&bills_path)
                    .arg("--deliveries")
                    .arg(&delivery_path)
                    .output()
                    .unwrap();
                assert!(output.status.success(), "{:?}", output.stderr);
                let report: Value = serde_json::from_slice(&output.stdout).unwrap();
                let delivery: Value = serde_json::from_str(line).unwrap();
                let count = delivery["task_run_ids"].as_array().unwrap().len();
                let mut tokens = json!({
                    "recorded_calls":count,"measured_calls":count,"complete":true,
                    "input_tokens":count * 1_000_000,"output_tokens":0,"per_accepted_delivery":null
                });
                if delivery["outcome"] == "accepted" {
                    tokens["per_accepted_delivery"] =
                        json!({"input_tokens":2_000_000,"output_tokens":0,"divisor":1});
                }
                assert_eq!(report["delivery_tokens"], tokens);
                report["delivery_cost"].clone()
            };

            fs::write(&ok, jsonl(&calls[..1])).unwrap();
            record_events(&calls[0]);
            assert_eq!(
                query_cost(comment, &bills[..1]),
                json!({
                    "cost_basis":"submitted_model_call_bills",
                    "outcome_source":"external", "deliveries":1, "accepted":0, "failed":1,
                    "cancelled":0, "pending":0, "complete_usd_nanos":37,
                    "per_accepted_delivery":null, "accepted_delivery_costs":[]
                })
            );

            fs::write(&ok, jsonl(&calls)).unwrap();
            record_events(&calls[1]);
            let mut accepted = json!({
                "cost_basis":"submitted_model_call_bills",
                "outcome_source":"external", "deliveries":1, "accepted":1, "failed":0,
                "cancelled":0, "pending":0, "complete_usd_nanos":160,
                "per_accepted_delivery":{"usd_nanos":160, "divisor":1},
                "accepted_delivery_costs":[{"task_run_count":2,"complete_usd_nanos":160}]
            });
            assert_eq!(query_cost(fixed, &bills), accepted);
            // Keep both calls and bills unchanged so call count cannot stand in for acceptance.
            let mut rejected: Value = serde_json::from_str(fixed).unwrap();
            rejected["outcome"] = json!("failed");
            assert_eq!(
                query_cost(&rejected.to_string(), &bills),
                json!({
                    "cost_basis":"submitted_model_call_bills",
                    "outcome_source":"external", "deliveries":1, "accepted":0, "failed":1,
                    "cancelled":0, "pending":0, "complete_usd_nanos":160,
                    "per_accepted_delivery":null, "accepted_delivery_costs":[]
                })
            );
            accepted["complete_usd_nanos"] = Value::Null;
            accepted["per_accepted_delivery"] = Value::Null;
            accepted["accepted_delivery_costs"] =
                json!([{"task_run_count":2,"complete_usd_nanos":null}]);
            assert_eq!(query_cost(fixed, &bills[1..]), accepted);
            if installed {
                println!("installed_sum_delivery=passed billing=synthetic");
            }
        }

        #[test]
        fn complete_bills_cannot_replace_missing_or_unattributed_events() {
            let missing = Fixture::new("a-fail");
            let unattributed = covered();
            let legacy = EventEnvelope::new(
                "loop_run",
                "legacy",
                "model_call_started",
                "old",
                "old",
                json!({}),
            )
            .unwrap();
            EventLog::open(unattributed.config.events_path())
                .unwrap()
                .append(legacy)
                .unwrap();
            for fixture in [&missing, &unattributed] {
                check_delivery_cost(
                    fixture,
                    &delivery_bills(),
                    &[delivery("a", &["run-a", "run-b"], "accepted")],
                    json!({
                        "outcome_source":"external", "deliveries":1, "accepted":1,
                        "failed":0, "cancelled":0, "pending":0, "complete_usd_nanos":null,
                        "per_accepted_delivery":null,
                        "accepted_delivery_costs":[{"task_run_count":2,"complete_usd_nanos":null}]
                    }),
                    false,
                );
            }
        }

        #[test]
        fn delivery_manifest_must_include_event_only_runs_without_assuming_zero_cost() {
            let fixture = covered();
            let orphan = call("pending", "run-only", "primary", false);
            event(&fixture, &orphan, "model_call_started");
            let bills = delivery_bills();
            let known = delivery("a", &["run-a", "run-b"], "accepted");
            let omitted = delivery_query(&fixture, &bills, std::slice::from_ref(&known));
            assert!(!omitted.status.success());
            assert!(omitted.stdout.is_empty());
            check_delivery_cost(
                &fixture,
                &bills,
                &[known, delivery("b", &["run-only"], "failed")],
                json!({
                    "outcome_source":"external", "deliveries":2, "accepted":1,
                    "failed":1, "cancelled":0, "pending":0, "complete_usd_nanos":null,
                    "per_accepted_delivery":null,
                    "accepted_delivery_costs":[{"task_run_count":2,"complete_usd_nanos":200}]
                }),
                false,
            );
        }

        #[test]
        fn pending_or_no_accepted_delivery_keeps_total_without_unit_cost() {
            let fixture = covered();
            for (first, second, counts, costs) in [
                ("failed", "cancelled", [0, 1, 1, 0], json!([])),
                (
                    "accepted",
                    "pending",
                    [1, 0, 0, 1],
                    json!([{"task_run_count":1,"complete_usd_nanos":160}]),
                ),
            ] {
                let [accepted, failed, cancelled, pending] = counts;
                check_delivery_cost(
                    &fixture,
                    &delivery_bills(),
                    &[
                        delivery("a", &["run-a"], first),
                        delivery("b", &["run-b"], second),
                    ],
                    json!({
                        "outcome_source":"external", "deliveries":2, "accepted":accepted,
                        "failed":failed, "cancelled":cancelled, "pending":pending,
                        "complete_usd_nanos":200, "per_accepted_delivery":null,
                        "accepted_delivery_costs":costs
                    }),
                    true,
                );
            }
        }

        #[test]
        fn deliveries_require_exact_run_coverage_and_unique_external_evidence() {
            let fixture = covered();
            let a = delivery("a", &["run-a"], "accepted");
            let b = delivery("b", &["run-b"], "failed");
            let mut invalid = vec![
                vec![],
                vec![a.clone()],
                vec![a.clone(), delivery("b", &["run-a", "run-b"], "failed")],
                vec![delivery("a", &["run-a", "run-a", "run-b"], "accepted")],
                vec![a.clone(), delivery("b", &["run-b", "unknown"], "failed")],
                vec![a.clone(), b.clone(), delivery("c", &[], "pending")],
            ];
            for key in ["delivery_id", "evidence_ref"] {
                let mut duplicate = b.clone();
                duplicate[key] = a[key].clone();
                invalid.push(vec![a.clone(), duplicate]);
            }
            for (key, value) in [
                ("evidence_ref", json!("")),
                ("outcome", json!("success")),
                ("schema_version", json!(2)),
                ("unknown", json!(true)),
            ] {
                let mut bad = b.clone();
                bad[key] = value;
                invalid.push(vec![a.clone(), bad]);
            }
            for deliveries in invalid {
                let output = delivery_query(&fixture, &delivery_bills(), &deliveries);
                assert!(!output.status.success());
                assert!(output.stdout.is_empty());
            }
        }

        #[test]
        fn deliveries_require_a_single_manifest_and_reconciliation() {
            let fixture = covered();
            let bills = fixture.dir.path().join("PRIVATE_FIXTURE-bills.jsonl");
            let manifest = fixture.dir.path().join("PRIVATE_FIXTURE-deliveries.jsonl");
            let valid = [delivery("a", &["run-a", "run-b"], "accepted")];
            assert!(delivery_query(&fixture, &delivery_bills(), &valid)
                .status
                .success());
            let path = manifest.to_str().unwrap();
            let base = [
                "--by-task",
                "--reconcile",
                "--bills",
                bills.to_str().unwrap(),
            ];
            reject(&fixture, &["--reconcile", "--deliveries", path]);
            reject(&fixture, &["--by-task", "--deliveries", path]);
            reject(&fixture, &[&base[..], &["--deliveries"]].concat());
            let args = [&base[..], &["--deliveries", path]].concat();
            reject(&fixture, &[&args[..], &["--deliveries", path]].concat());
            fs::write(&manifest, format!("{}\n", jsonl(&valid))).unwrap();
            reject(&fixture, &args);
            reject(
                &fixture,
                &["--by-task", "--reconcile", "--deliveries", path],
            );
        }

        #[test]
        fn prices_cannot_replace_missing_delivery_bills() {
            let fixture = covered();
            let without_bills = delivery_query_without_bills(
                &fixture,
                &[
                    delivery("a", &["run-a"], "accepted"),
                    delivery("b", &["run-b"], "failed"),
                ],
                &[
                    price("a-ok", "backup", 123),
                    price("a-fail", "primary", 37),
                    price("b-ok", "backup", 40),
                ],
            );
            assert!(
                without_bills.status.success(),
                "{}",
                String::from_utf8_lossy(&without_bills.stderr)
            );
            let report: Value = serde_json::from_slice(&without_bills.stdout).unwrap();
            assert_eq!(report["delivery_cost"]["accepted"], 1);
            assert_eq!(report["delivery_cost"]["failed"], 1);
            for field in ["cost_basis", "complete_usd_nanos", "per_accepted_delivery"] {
                assert_eq!(report["delivery_cost"].get(field), Some(&Value::Null));
            }
            assert_eq!(
                report["delivery_cost"]["accepted_delivery_costs"],
                json!([{"task_run_count":1,"complete_usd_nanos":null}])
            );
            assert_eq!(report["tasks"][0]["usage"]["successful_calls"], 1);
            assert_eq!(report["tasks"][0]["usage"]["failed_calls"], 1);
            assert_eq!(report["tasks"][0]["complete_estimate_usd"], 160.0);
            assert!(report["tasks"][0].get("billing").is_none());
            assert_eq!(report["tasks"][0]["usage"]["cache_measured_calls"], 0);
            assert_eq!(report["delivery_tokens"]["complete"], true);
            assert_eq!(
                report["delivery_tokens"]["per_accepted_delivery"],
                json!({
                    "input_tokens":3_000_000, "output_tokens":0, "divisor":1
                })
            );
        }

        #[test]
        fn unbilled_deliveries_keep_cache_samples_from_failed_calls() {
            let fixture = covered();
            let [ok, failed, ..] =
                ModelCallStore::storage_paths_for(fixture.config.model_calls_path());
            let mut hit = call("a-fail", "run-a", "primary", true);
            hit["cache_read_tokens"] = json!(500_000);
            let mut miss = call("a-ok", "run-a", "backup", false);
            miss["cache_read_tokens"] = json!(0);
            fs::write(failed, jsonl(&[hit])).unwrap();
            fs::write(ok, jsonl(&[miss, call("b-ok", "run-b", "backup", false)])).unwrap();
            let output = delivery_query_without_bills(
                &fixture,
                &[delivery("job", &["run-a", "run-b"], "accepted")],
                &[],
            );
            assert!(output.status.success());
            let report: Value = serde_json::from_slice(&output.stdout).unwrap();
            let first = &report["tasks"][0];
            assert_eq!(first["usage"]["cache_measured_calls"], 2);
            assert_eq!(first["usage"]["cache_hit_rate_by_call"], 0.5);
            assert_eq!(first["usage"]["cache_hit_rate_by_input_token"], 0.25);
            assert_eq!(
                report["tasks"][1]["usage"]["cache_hit_rate_by_call"],
                Value::Null
            );
            assert!(first["models"]
                .as_array()
                .unwrap()
                .iter()
                .all(|model| model.get("billing").is_none()));
            assert_eq!(report["delivery_tokens"]["recorded_calls"], 3);
            assert_eq!(report["delivery_cost"]["accepted"], 1);
            assert_eq!(report["delivery_cost"]["complete_usd_nanos"], Value::Null);
            assert_eq!(
                report["delivery_cost"]["per_accepted_delivery"],
                Value::Null
            );
        }

        #[test]
        fn delivery_sum_rejects_overflow_across_individually_valid_tasks() {
            let fixture = covered();
            let bills = [
                bill("a-ok", "run-a", "backup", u64::MAX),
                bill("a-fail", "run-a", "primary", 0),
                bill("b-ok", "run-b", "backup", 1),
            ];
            assert_eq!(report(&fixture, &bills, &[]).len(), 2);
            let deliveries = [
                delivery("a", &["run-a"], "accepted"),
                delivery("b", &["run-b"], "failed"),
            ];
            let output = delivery_query(&fixture, &bills, &deliveries);
            assert!(!output.status.success());
            assert!(output.stdout.is_empty());
        }

        fn model(task: &Value, name: &str) -> Value {
            let models = task["models"].as_array().unwrap();
            let expected = identity(name);
            let row = models
                .iter()
                .find(|row| row["identity"] == expected)
                .unwrap();
            row["billing"].clone()
        }

        #[test]
        fn bills_join_both_ledgers_by_run_and_model_without_changing_estimates() {
            let fixture = covered();
            let bills = [
                bill("b-ok", "run-b", "backup", 0),
                bill("a-fail", "run-a", "primary", 37),
                bill("a-ok", "run-a", "backup", 123),
            ];
            let prices = [price("a-ok", "backup", 2), price("a-fail", "primary", 3)];
            let actual = report(&fixture, &bills, &prices);
            let path = fixture.dir.path().join("prices.jsonl");
            let path = path.to_str().unwrap();
            let mut legacy = rows(
                &fixture,
                "usage",
                &["--by-task", "--reconcile", "--prices", path],
            );
            assert_coverage(&fixture, &legacy);
            assert_eq!(legacy.len(), 2);
            assert_eq!(legacy[0]["task_run_id"], "run-a");
            assert_eq!(legacy[0]["usage"], usage(1, 1, 2, Some(5.0)));
            assert_eq!(legacy[0]["complete_estimate_usd"], 5.0);
            assert_eq!(legacy[1]["task_run_id"], "run-b");
            assert_eq!(legacy[1].get("complete_estimate_usd"), Some(&Value::Null));
            for task in &legacy {
                assert!(task.get("billing").is_none());
                for row in task["models"].as_array().unwrap() {
                    assert!(row.get("billing").is_none());
                }
            }
            legacy[0]["billing"] = billing(2, 0, Some(160), Some(160));
            legacy[1]["billing"] = billing(1, 0, Some(0), Some(0));
            for row in legacy[0]["models"].as_array_mut().unwrap() {
                let nanos = match row["identity"]["model_id"].as_str().unwrap() {
                    "backup" => 123,
                    "primary" => 37,
                    _ => panic!("unexpected model"),
                };
                row["billing"] = billing(1, 0, Some(nanos), Some(nanos));
            }
            legacy[1]["models"][0]["billing"] = billing(1, 0, Some(0), Some(0));
            assert_eq!(actual, legacy);
        }

        #[test]
        fn token_conflict_blocks_estimation_but_not_reconciled_billing() {
            let fixture = covered();
            let [_, failed, ..] =
                ModelCallStore::storage_paths_for(fixture.config.model_calls_path());
            let mut row = call("a-fail", "run-a", "primary", true);
            row["reported_total_tokens"] = json!(1_000_001);
            fs::write(failed, jsonl(&[row])).unwrap();
            let bills = [
                bill("a-ok", "run-a", "backup", 123),
                bill("a-fail", "run-a", "primary", 37),
            ];
            let prices = [price("a-ok", "backup", 2), price("a-fail", "primary", 3)];
            let actual = report(&fixture, &bills, &prices);
            let task = &actual[0];
            let mut expected = usage(1, 1, 1, Some(2.0));
            expected["token_conflict_calls"] = json!(1);
            expected["tokens"] = token_sample(1, 1_000_000);
            assert_eq!(task["task_run_id"], "run-a");
            assert_eq!(task["usage"], expected);
            assert_eq!(task["unpriced_calls"], 1);
            assert_eq!(task.get("complete_estimate_usd"), Some(&Value::Null));
            assert_eq!(task["billing"], billing(2, 0, Some(160), Some(160)));
            assert_eq!(model(task, "primary"), billing(1, 0, Some(37), Some(37)));
        }

        #[test]
        fn missing_bills_preserve_known_subtotals_and_never_imply_zero() {
            let fixture = covered();
            let actual = report(&fixture, &[bill("a-fail", "run-a", "primary", 37)], &[]);
            assert_eq!(actual.len(), 2);
            assert_eq!(actual[0]["billing"], billing(1, 1, Some(37), None));
            assert_eq!(
                model(&actual[0], "primary"),
                billing(1, 0, Some(37), Some(37))
            );
            assert_eq!(model(&actual[0], "backup"), billing(0, 1, None, None));
            assert_eq!(actual[1]["billing"], billing(0, 1, None, None));
            assert_eq!(model(&actual[1], "backup"), billing(0, 1, None, None));
        }

        #[test]
        fn orphan_events_block_task_and_model_totals_but_are_not_unbilled_calls() {
            let fixture = covered();
            for run in ["run-a", "run-only"] {
                let orphan = call(&format!("pending-{run}"), run, "backup", false);
                event(&fixture, &orphan, "model_call_started");
            }
            let bills = [
                bill("a-ok", "run-a", "backup", 123),
                bill("a-fail", "run-a", "primary", 37),
                bill("b-ok", "run-b", "backup", 7),
            ];
            let actual = report(&fixture, &bills, &[]);
            assert_coverage(&fixture, &actual);
            assert_eq!(actual.len(), 3);
            assert_eq!(actual[0]["coverage"]["started_without_record"], 1);
            assert_eq!(actual[0]["billing"], billing(2, 0, Some(160), None));
            assert_eq!(model(&actual[0], "backup"), billing(1, 0, Some(123), None));
            assert_eq!(model(&actual[0], "primary"), billing(1, 0, Some(37), None));
            assert_eq!(actual[1]["billing"], billing(1, 0, Some(7), Some(7)));
            assert_eq!(model(&actual[1], "backup"), billing(1, 0, Some(7), Some(7)));
            assert_eq!(actual[2]["task_run_id"], "run-only");
            assert_eq!(actual[2]["billing"], billing(0, 0, None, None));
            assert_eq!(actual[2]["models"], json!([]));
        }

        #[test]
        fn unattributed_event_blocks_all_complete_amounts_but_keeps_subtotals() {
            let fixture = covered();
            let legacy = EventEnvelope::new(
                "loop_run",
                "legacy",
                "model_call_started",
                "old",
                "old",
                json!({}),
            )
            .unwrap();
            EventLog::open(fixture.config.events_path())
                .unwrap()
                .append(legacy)
                .unwrap();
            let bills = [
                bill("a-ok", "run-a", "backup", 123),
                bill("a-fail", "run-a", "primary", 37),
                bill("b-ok", "run-b", "backup", 0),
            ];
            let actual = report(&fixture, &bills, &[price("b-ok", "backup", 7)]);
            assert_coverage(&fixture, &actual);
            assert_eq!(actual.len(), 3);
            assert_eq!(actual[0].get("task_run_id"), Some(&Value::Null));
            assert_eq!(actual[0]["coverage"]["unclassified_legacy_events"], 1);
            assert_eq!(actual[0]["billing"], billing(0, 0, None, None));
            assert_eq!(actual[1]["billing"], billing(2, 0, Some(160), None));
            assert_eq!(model(&actual[1], "backup"), billing(1, 0, Some(123), None));
            assert_eq!(model(&actual[1], "primary"), billing(1, 0, Some(37), None));
            assert_eq!(actual[2]["billing"], billing(1, 0, Some(0), None));
            assert_eq!(model(&actual[2], "backup"), billing(1, 0, Some(0), None));
            assert_eq!(actual[2]["usage"]["estimated_usd"], 7.0);
            assert_eq!(actual[2].get("complete_estimate_usd"), Some(&Value::Null));
        }

        #[track_caller]
        fn reject(fixture: &Fixture, args: &[&str]) {
            let output = query(fixture, args);
            assert!(!output.status.success());
            assert!(output.stdout.is_empty());
            let diagnostic = std::str::from_utf8(&output.stderr).unwrap();
            assert!(diagnostic.starts_with("steerbox: "));
            assert!(diagnostic.ends_with('\n'));
            assert_eq!(diagnostic.lines().count(), 1);
            for value in [
                "run-a",
                "run-b",
                "relay",
                "fixture",
                "primary",
                "backup",
                "987654321",
                "18446744073709551615",
            ] {
                assert!(
                    !diagnostic.contains(value),
                    "billing error exposed row data"
                );
            }
        }

        #[track_caller]
        fn reject_file(fixture: &Fixture, contents: &str) {
            let path = fixture.dir.path().join("PRIVATE_FIXTURE.jsonl");
            fs::write(&path, contents).unwrap();
            let path = path.to_str().unwrap();
            reject(fixture, &["--by-task", "--reconcile", "--bills", path]);
        }

        #[test]
        fn unknown_calls_and_mismatched_task_or_identity_reject_the_entire_file() {
            let fixture = covered();
            let ok = bill("a-ok", "run-a", "backup", 123);
            let failed = bill("a-fail", "run-a", "primary", 987654321);
            let mut invalid = vec![
                bill("PRIVATE_FIXTURE-unknown", "run-a", "primary", 987654321),
                bill("a-fail", "run-b", "primary", 987654321),
            ];
            for key in ["provider_id", "endpoint_id", "model_id"] {
                let mut row = failed.clone();
                row["identity"][key] = json!("PRIVATE_FIXTURE-other");
                invalid.push(row);
            }
            for row in invalid {
                reject_file(&fixture, &jsonl(&[ok.clone(), row]));
            }
        }

        #[test]
        fn call_and_line_ids_must_each_be_globally_unique() {
            let fixture = covered();
            let ok = bill("a-ok", "run-a", "backup", 123);
            let mut same_call = ok.clone();
            same_call["bill_line_id"] = json!("PRIVATE_FIXTURE-other");
            let mut same_line = bill("b-ok", "run-b", "backup", 7);
            same_line["bill_line_id"] = ok["bill_line_id"].clone();
            for duplicate in [ok.clone(), same_call, same_line] {
                reject_file(&fixture, &jsonl(&[ok.clone(), duplicate]));
            }
            let duplicate_history = Fixture::new("b-ok");
            reject_file(&duplicate_history, &jsonl(&[ok]));
        }

        #[test]
        fn invalid_jsonl_schema_ids_and_amounts_are_rejected_without_echo() {
            let fixture = covered();
            let valid = bill("a-ok", "run-a", "backup", 987654321);
            reject_file(&fixture, "");
            reject_file(&fixture, &format!("{valid}\n{{PRIVATE_FIXTURE\n"));
            for key in valid.as_object().unwrap().keys() {
                let mut row = valid.clone();
                row.as_object_mut().unwrap().remove(key);
                reject_file(&fixture, &jsonl(&[row]));
            }
            for (key, value) in [
                ("schema_version", json!(2)),
                ("bill_line_id", json!(" ")),
                ("bill_line_id", json!("PRIVATE_FIXTURE\tline")),
                ("model_call_id", json!("")),
                ("task_run_id", json!("")),
                ("amount_usd_nanos", json!(-1)),
                ("amount_usd_nanos", json!(0.5)),
                ("amount_usd_nanos", json!("987654321")),
                ("amount_usd_nanos", Value::Null),
                ("PRIVATE_FIXTURE-extra", json!(true)),
            ] {
                let mut row = valid.clone();
                row[key] = value;
                reject_file(&fixture, &jsonl(&[row]));
            }
            let mut extra = valid;
            extra["identity"]["PRIVATE_FIXTURE-extra"] = json!(true);
            reject_file(&fixture, &jsonl(&[extra]));
        }

        #[test]
        fn task_sum_overflow_across_models_rejects_the_entire_report() {
            let fixture = covered();
            let mut bills = [
                bill("a-ok", "run-a", "backup", u64::MAX),
                bill("a-fail", "run-a", "primary", 0),
            ];
            let actual = report(&fixture, &bills, &[]);
            assert_eq!(
                actual[0]["billing"],
                billing(2, 0, Some(u64::MAX), Some(u64::MAX))
            );
            bills[1]["amount_usd_nanos"] = json!(1);
            reject_file(&fixture, &jsonl(&bills));
        }

        #[test]
        fn bills_require_both_flags_and_exactly_one_readable_file() {
            let fixture = covered();
            let path = fixture.dir.path().join("PRIVATE_FIXTURE.jsonl");
            let path = path.to_str().unwrap();
            reject(&fixture, &["--by-task", "--reconcile", "--bills", path]);
            fs::write(path, jsonl(&[bill("a-ok", "run-a", "backup", 123)])).unwrap();
            for args in [
                &["--bills", path][..],
                &["--by-task", "--bills", path],
                &["--reconcile", "--bills", path],
                &["--by-task", "--reconcile", "--bills"],
                &["--by-task", "--reconcile", "--bills", path, "--bills", path],
                &[
                    "--by-task",
                    "--reconcile",
                    "--bills",
                    path,
                    "PRIVATE_FIXTURE",
                ],
            ] {
                reject(&fixture, args);
            }
        }
    }
}
