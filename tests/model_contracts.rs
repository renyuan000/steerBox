use steerbox::model_contracts::{ModelCallFailureRecord, ModelCallRecord, RouteDecision};

fn route_decision() -> RouteDecision {
    RouteDecision {
        route_decision_id: "route-1".into(),
        task_id: "task-1".into(),
        task_type: "code_change".into(),
        agent_role: "implementer".into(),
        candidate_models: vec!["fixture-small".into(), "fixture-strong".into()],
        selected_provider: "fixture".into(),
        selected_model: "fixture-small".into(),
        selected_endpoint: "local://fixture".into(),
        selection_reason: "local secret-free fixture is sufficient".into(),
        rejected_candidates: vec!["fixture-strong:over_budget".into()],
        cost_estimate: Some(0.0),
        latency_estimate_ms: Some(10),
        risk_level: "low".into(),
        privacy_requirement: "internal".into(),
        fallback_chain: vec!["fixture-strong".into(), "fixture-local".into()],
        prompt_profile_id: "coding-default".into(),
        prompt_profile_version: "1".into(),
        approval_required: false,
        created_at: "2026-10-10T00:00:00Z".into(),
    }
}

fn model_call_record() -> ModelCallRecord {
    ModelCallRecord {
        model_call_id: "call-1".into(),
        task_id: "task-1".into(),
        task_run_id: "task-run-1".into(),
        agent_role: "implementer".into(),
        provider_id: "fixture".into(),
        endpoint_id: "local://fixture".into(),
        model_id: "fixture-small".into(),
        route_decision_id: "route-1".into(),
        resolved_prompt_pack_id: "prompt-pack-1".into(),
        input_context_hash: "sha256:input".into(),
        output_artifact_ref: "trace://call-1/output".into(),
        latency_ms: Some(10),
        input_tokens: Some(20),
        output_tokens: Some(30),
        reasoning_tokens: None,
        reported_total_tokens: None,
        cache_read_tokens: None,
        cache_write_tokens: None,
        estimated_cost: Some(0.0),
        streaming: true,
        finish_reason: "stop".into(),
        tool_call_count: 0,
        verification_status: "not_run".into(),
        error_class: None,
        started_at: "2026-10-10T00:00:00Z".into(),
        completed_at: Some("2026-10-10T00:00:00Z".into()),
        created_at: "2026-10-10T00:00:00Z".into(),
    }
}

fn model_call_failure_record() -> ModelCallFailureRecord {
    ModelCallFailureRecord {
        schema_version: 1,
        model_call_id: "call-failure-1".into(),
        task_id: "task-1".into(),
        task_run_id: "task-run-1".into(),
        agent_role: "implementer".into(),
        provider_id: "fixture".into(),
        endpoint_id: "local://fixture".into(),
        model_id: "fixture-model".into(),
        route_decision_id: "route-1".into(),
        resolved_prompt_pack_id: "prompt-1".into(),
        started_at: "2026-10-10T00:00:00Z".into(),
        ended_at: "2026-10-10T00:00:01Z".into(),
        failure_stage: "provider_request".into(),
        failure_class: "timeout".into(),
        input_context_hash: None,
        output_artifact_ref: None,
        finish_reason: None,
        input_tokens: None,
        output_tokens: None,
        reasoning_tokens: None,
        reported_total_tokens: None,
        cache_read_tokens: None,
        cache_write_tokens: None,
        estimated_cost: None,
    }
}

#[test]
fn cache_report_excludes_unknowns_and_counts_priced_failures_once() {
    use steerbox::model_economics::{usage_by_model, ModelIdentity, ModelPrice};
    let mut hit = model_call_record();
    hit.cache_read_tokens = Some(10);
    let mut failure = model_call_failure_record();
    failure.model_id = hit.model_id.clone();
    failure.input_tokens = Some(80);
    failure.output_tokens = Some(0);
    failure.cache_read_tokens = Some(0);
    let mut unknown = model_call_record();
    unknown.model_call_id = "unmeasured".into();
    let mut other = model_call_record();
    other.model_call_id = "other".into();
    other.endpoint_id = "second-relay".into();
    other.input_tokens = Some(10);
    other.cache_read_tokens = Some(8);
    other.cache_write_tokens = Some(3);
    let prices = [ModelPrice {
        identity: ModelIdentity {
            provider_id: hit.provider_id.clone(),
            endpoint_id: hit.endpoint_id.clone(),
            model_id: hit.model_id.clone(),
        },
        input_usd_per_million: 2.0,
        output_usd_per_million: 3.0,
        cache_read_usd_per_million: Some(1.0),
        cache_write_usd_per_million: None,
    }];
    assert!(usage_by_model(&[hit.clone(), hit.clone()], &[], &prices).is_err());
    let report = usage_by_model(&[hit, unknown, other], &[failure], &prices).unwrap();
    assert_eq!(report.len(), 2);
    let (key, stats) = &report[0];
    assert_eq!(key, &prices[0].identity);
    assert_eq!((stats.successful_calls, stats.failed_calls), (2, 1));
    assert_eq!(stats.cache_measured_calls, 2);
    assert_eq!(stats.cache_hit_rate_by_call, Some(0.5));
    assert_eq!(stats.cache_hit_rate_by_input_token, Some(0.1));
    assert_eq!(stats.priced_calls, 2);
    assert!((stats.estimated_usd.unwrap() - 0.00028).abs() < 1e-12);
    assert_eq!(report[1].1.estimated_usd, None);
    assert_eq!(report[1].1.cache_measured_calls, 0);
    assert_eq!(report[1].1.cache_hit_rate_by_call, None);
}

#[test]
fn cache_measurement_and_pricing_have_independent_coverage() {
    use steerbox::model_economics::{
        usage_by_model, usage_with_call_prices, ModelIdentity, ModelPrice,
    };
    let calls = [
        ("unknown-read", None, Some(0)),
        ("unknown-write", Some(5), None),
        ("miss", Some(0), Some(0)),
        ("conflict", Some(20), Some(1)),
        ("overflow", Some(1), Some(u64::MAX)),
    ]
    .map(|(id, read, write)| ModelCallRecord {
        model_call_id: id.into(),
        input_tokens: Some(20),
        output_tokens: Some(0),
        cache_read_tokens: read,
        cache_write_tokens: write,
        ..model_call_record()
    });
    let price = || ModelPrice {
        identity: ModelIdentity {
            provider_id: calls[0].provider_id.clone(),
            endpoint_id: calls[0].endpoint_id.clone(),
            model_id: calls[0].model_id.clone(),
        },
        input_usd_per_million: 2.0,
        output_usd_per_million: 3.0,
        cache_read_usd_per_million: Some(1.0),
        cache_write_usd_per_million: Some(4.0),
    };
    let historical = calls
        .iter()
        .map(|call| (call.model_call_id.clone(), price()))
        .collect();
    for report in [
        usage_by_model(&calls, &[], &[price()]).unwrap(),
        usage_with_call_prices(&calls, &[], &historical).unwrap(),
    ] {
        let stats = &report[0].1;
        assert_eq!(stats.successful_calls, 5);
        assert_eq!(stats.cache_measured_calls, 2);
        assert_eq!(stats.cache_hit_rate_by_call, Some(0.5));
        assert_eq!(stats.cache_hit_rate_by_input_token, Some(0.125));
        assert_eq!(stats.priced_calls, 1);
        assert_eq!(stats.estimated_usd, Some(0.00004));
    }
}

#[test]
fn usage_cli_combines_failure_and_success_without_repricing_unmatched_calls() {
    use std::{fs, process::Command};
    use steerbox::audit_store::append_jsonl;
    use steerbox::runtime_config::RuntimeConfig;
    fs::create_dir_all("/temp/steerbox").unwrap();
    let root = tempfile::Builder::new()
        .prefix("usage-")
        .tempdir_in("/temp/steerbox")
        .unwrap();
    let config =
        RuntimeConfig::default_for_project(root.path().file_name().unwrap().to_str().unwrap())
            .unwrap();
    config.write_json(config.config_path()).unwrap();
    let prices = root.path().join("rates.jsonl");
    let invoke = |priced: bool| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_steerbox"));
        cmd.env_clear()
            .args(["model-call", "usage"])
            .arg(config.config_path());
        if priced {
            cmd.arg("--prices").arg(&prices);
        }
        cmd.output().unwrap()
    };
    let empty = invoke(false);
    assert!(empty.status.success());
    assert_eq!(empty.stdout, b"[]\n");
    assert!(!config.model_calls_path().parent().unwrap().exists());
    let mut call = model_call_record();
    call.endpoint_id = "foreground:fixture-small".into();
    call.cache_read_tokens = Some(10);
    let mut failure = model_call_failure_record();
    failure.endpoint_id = call.endpoint_id.clone();
    failure.model_id = call.model_id.clone();
    let log = config.model_calls_path();
    append_jsonl(&log, &call).unwrap();
    append_jsonl(log.with_extension("failures.jsonl"), &failure).unwrap();
    let rate = serde_json::json!({"model_call_id":"call-1","price":{
        "identity":{"provider_id":"fixture","endpoint_id":"foreground:fixture-small","model_id":"fixture-small"},
        "input_usd_per_million":2.0,"output_usd_per_million":3.0,"cache_read_usd_per_million":1.0
    }});
    append_jsonl(&prices, &rate).unwrap();
    let result = invoke(true);
    assert!(result.status.success(), "{result:?}");
    let groups: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(groups[0]["unpriced_calls"], 1);
    let usage = &groups[0]["usage"];
    assert_eq!(usage["failed_calls"], 1);
    assert_eq!(usage["successful_calls"], 1);
    assert_eq!(usage["cache_hit_rate_by_input_token"], 0.5);
    assert_eq!(usage["estimated_usd"], 0.00012);
    assert_eq!(fs::read_dir(log.parent().unwrap()).unwrap().count(), 2);
    append_jsonl(&prices, &rate).unwrap();
    assert!(!invoke(true).status.success());
    call.model_call_id = "call-2".into();
    call.endpoint_id = "https://private.invalid/path".into();
    append_jsonl(&log, &call).unwrap();
    let rejected = invoke(false);
    assert!(!rejected.status.success());
    assert!(rejected.stdout.is_empty());
    assert!(!String::from_utf8_lossy(&rejected.stderr).contains("private.invalid"));
}

#[test]
fn task_usage_keeps_known_costs_but_excludes_conflicting_token_counts() {
    use serde_json::{json, Value};
    use std::{fs, process::Command};
    use steerbox::audit_store::append_jsonl;
    use steerbox::runtime_config::RuntimeConfig;

    fs::create_dir_all("/temp/steerbox").unwrap();
    let root = tempfile::Builder::new()
        .prefix("usage-totals-")
        .tempdir_in("/temp/steerbox")
        .unwrap();
    let config =
        RuntimeConfig::default_for_project(root.path().file_name().unwrap().to_str().unwrap())
            .unwrap();
    config.write_json(config.config_path()).unwrap();
    let log = config.model_calls_path();
    let failures = log.with_extension("failures.jsonl");
    let rates = root.path().join("rates.jsonl");
    let mut hit = model_call_record();
    hit.endpoint_id = "foreground:fixture-small".into();
    hit.reported_total_tokens = Some(50);
    hit.cache_read_tokens = Some(10);
    let mut miss = model_call_failure_record();
    miss.model_id = hit.model_id.clone();
    miss.endpoint_id = hit.endpoint_id.clone();
    miss.input_tokens = Some(80);
    miss.output_tokens = Some(0);
    miss.reported_total_tokens = Some(80);
    miss.cache_read_tokens = Some(0);
    let price = |id: &str| {
        append_jsonl(&rates, &json!({"model_call_id":id,"price":{
            "identity":{"provider_id":"fixture","endpoint_id":"foreground:fixture-small","model_id":"fixture-small"},
            "input_usd_per_million":2.0,"output_usd_per_million":3.0,"cache_read_usd_per_million":1.0
        }})).unwrap();
    };
    let report = || {
        let output = Command::new(env!("CARGO_BIN_EXE_steerbox"))
            .env_clear()
            .args(["model-call", "usage"])
            .arg(config.config_path())
            .args(["--by-task", "--prices"])
            .arg(&rates)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let mut rows: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(rows.len(), 1);
        rows.pop().unwrap()
    };
    append_jsonl(&log, &hit).unwrap();
    append_jsonl(&failures, &miss).unwrap();
    price(&hit.model_call_id);
    price(&miss.model_call_id);
    let complete = report();
    assert_eq!(complete["unpriced_calls"], 0);
    assert!((complete["complete_estimate_usd"].as_f64().unwrap() - 0.00028).abs() < 1e-12);

    hit.model_call_id = "bad-success".into();
    hit.reported_total_tokens = Some(51);
    miss.model_call_id = "bad-failure".into();
    miss.reported_total_tokens = Some(79);
    append_jsonl(&log, &hit).unwrap();
    append_jsonl(&failures, &miss).unwrap();
    price(&hit.model_call_id);
    price(&miss.model_call_id);
    let partial = report();
    assert_eq!(partial.get("complete_estimate_usd"), Some(&Value::Null));
    assert_eq!(partial["unpriced_calls"], 2);
    assert_eq!(partial["models"][0]["unpriced_calls"], 2);
    assert_eq!(partial["models"][0]["usage"]["token_conflict_calls"], 2);
    assert_eq!(partial["usage"]["token_conflict_calls"], 2);
    let usage = &partial["usage"];
    assert_eq!(usage["successful_calls"], 2);
    assert_eq!(usage["failed_calls"], 2);
    assert_eq!(usage["priced_calls"], 2);
    assert_eq!(usage["estimated_usd"], complete["complete_estimate_usd"]);
    assert_eq!(usage["cache_measured_calls"], 2);
    assert_eq!(usage["cache_hit_calls"], 1);
    assert_eq!(usage["cache_read_tokens"], 10);
    assert_eq!(usage["input_tokens_in_cache_sample"], 100);
}

#[test]
fn usage_cli_failed_calls_distinguish_unknown_cache_from_zero_when_pricing() {
    use serde_json::{json, Value};
    use std::{fs, process::Command};
    use steerbox::audit_store::append_jsonl;
    use steerbox::runtime_config::RuntimeConfig;

    fs::create_dir_all("/temp/steerbox").unwrap();
    let root = tempfile::Builder::new()
        .prefix("usage-failure-")
        .tempdir_in("/temp/steerbox")
        .unwrap();
    let config =
        RuntimeConfig::default_for_project(root.path().file_name().unwrap().to_str().unwrap())
            .unwrap();
    config.write_json(config.config_path()).unwrap();
    let log = config.model_calls_path();
    let failures = log.with_extension("failures.jsonl");
    let mut hit = model_call_record();
    hit.endpoint_id = "foreground:fixture-small".into();
    hit.cache_read_tokens = Some(5);
    let unknown = ModelCallFailureRecord {
        endpoint_id: hit.endpoint_id.clone(),
        model_id: hit.model_id.clone(),
        input_tokens: Some(80),
        output_tokens: Some(0),
        ..model_call_failure_record()
    };
    let miss = ModelCallFailureRecord {
        model_call_id: "failed-miss".into(),
        input_tokens: Some(20),
        cache_read_tokens: Some(0),
        ..unknown.clone()
    };
    let rates = root.path().join("cache-rates.jsonl");
    let flat = root.path().join("flat-rates.jsonl");
    let mut price = json!({
        "identity": {
            "provider_id": hit.provider_id, "endpoint_id": hit.endpoint_id, "model_id": hit.model_id
        },
        "input_usd_per_million": 2.0, "output_usd_per_million": 3.0
    });
    append_jsonl(
        &flat,
        &json!({"model_call_id": unknown.model_call_id, "price": price}),
    )
    .unwrap();
    price["cache_read_usd_per_million"] = json!(1.0);
    for id in [
        &unknown.model_call_id,
        &miss.model_call_id,
        &hit.model_call_id,
    ] {
        append_jsonl(&rates, &json!({"model_call_id": id, "price": price})).unwrap();
    }
    let report = |path: &std::path::Path| {
        let output = Command::new(env!("CARGO_BIN_EXE_steerbox"))
            .env_clear()
            .args(["model-call", "usage"])
            .arg(config.config_path())
            .arg("--prices")
            .arg(path)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let mut groups: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(groups.len(), 1);
        groups.pop().unwrap()
    };

    append_jsonl(&failures, &unknown).unwrap();
    let group = report(&rates);
    let usage = &group["usage"];
    assert_eq!(usage["failed_calls"], 1);
    assert_eq!(usage["cache_measured_calls"], 0);
    assert_eq!(usage["cache_hit_rate_by_call"], Value::Null);
    assert_eq!(usage["cache_hit_rate_by_input_token"], Value::Null);
    assert_eq!(usage["priced_calls"], 0);
    assert_eq!(group["unpriced_calls"], 1);
    assert_eq!(usage["estimated_usd"], Value::Null);

    // The same unknown read count is unmeasured but priceable at a flat input rate.
    let group = report(&flat);
    assert_eq!(group["usage"]["cache_measured_calls"], 0);
    assert_eq!(group["usage"]["priced_calls"], 1);
    assert_eq!(group["unpriced_calls"], 0);
    assert_eq!(group["usage"]["estimated_usd"], 0.00016);

    append_jsonl(&failures, &miss).unwrap();
    append_jsonl(&log, &hit).unwrap();
    let group = report(&rates);
    let usage = &group["usage"];
    assert_eq!(usage["successful_calls"], 1);
    assert_eq!(usage["failed_calls"], 2);
    assert_eq!(usage["cache_measured_calls"], 2);
    assert_eq!(usage["cache_hit_calls"], 1);
    assert_eq!(usage["cache_read_tokens"], 5);
    assert_eq!(usage["input_tokens_in_cache_sample"], 40);
    assert_eq!(usage["cache_hit_rate_by_call"], 0.5);
    assert_eq!(usage["cache_hit_rate_by_input_token"], 0.125);
    assert_eq!(usage["priced_calls"], 2);
    assert_eq!(group["unpriced_calls"], 1);
    // Successful hit: 15*2 + 5*1 + 30*3; failed miss: 20*2 (micro-USD).
    assert!((usage["estimated_usd"].as_f64().unwrap() - 0.000165).abs() < 1e-12);
}

fn usage_cli_with_record(
    model_id: &str,
    unmatched_rate: Option<f64>,
    private_label: Option<&str>,
) -> std::process::Output {
    use serde_json::json;
    use steerbox::audit_store::append_jsonl;
    use steerbox::runtime_config::RuntimeConfig;

    std::fs::create_dir_all("/temp/steerbox").unwrap();
    let root = tempfile::Builder::new()
        .prefix("usage-")
        .tempdir_in("/temp/steerbox")
        .unwrap();
    let config = RuntimeConfig::from_json_str(
        &json!({
            "schema_version": 1,
            "project_ref": root.path().file_name().unwrap().to_str().unwrap(),
            "data_root": root.path(),
            "model_profiles": [{
                "model_id": "other-model",
                "provider": "openai-compatible",
                "endpoint": "https://fixture.invalid/v1",
                "auth_ref": private_label,
                "capabilities": ["text"]
            }]
        })
        .to_string(),
    )
    .unwrap();
    config.write_json(config.config_path()).unwrap();
    let call = ModelCallRecord {
        model_id: model_id.into(),
        endpoint_id: format!("foreground:{model_id}"),
        ..model_call_record()
    };
    append_jsonl(config.model_calls_path(), &call).unwrap();
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_steerbox"));
    cmd.env_clear()
        .args(["model-call", "usage"])
        .arg(config.config_path());
    if let Some(rate) = unmatched_rate {
        let prices = root.path().join("rates.jsonl");
        let row = json!({
            "model_call_id": "other-call",
            "price": {
                "identity": {
                    "provider_id": call.provider_id,
                    "endpoint_id": call.endpoint_id,
                    "model_id": call.model_id
                },
                "input_usd_per_million": rate,
                "output_usd_per_million": 3.0
            }
        });
        append_jsonl(&prices, &row).unwrap();
        cmd.arg("--prices").arg(prices);
    }
    cmd.output().unwrap()
}

#[test]
fn usage_cli_rejects_negative_rate_even_for_unmatched_call() {
    let output = usage_cli_with_record("fixture-small", Some(-1.0), None);
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
}

#[test]
fn usage_cli_accepts_valid_unmatched_rate_without_pricing_same_model() {
    let output = usage_cli_with_record("fixture-small", Some(2.0), None);
    assert!(output.status.success(), "{output:?}");
    let rows: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["unpriced_calls"], 1);
    assert_eq!(rows[0]["usage"]["priced_calls"], 0);
    assert_eq!(
        rows[0]["usage"].get("estimated_usd"),
        Some(&serde_json::Value::Null)
    );
}

#[test]
fn usage_cli_accepts_foreground_endpoint_for_128_byte_model_id() {
    let model = "a".repeat(128);
    let output = usage_cli_with_record(&model, None, None);
    assert!(output.status.success(), "{output:?}");
    let rows: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["identity"]["model_id"], model);
    assert_eq!(
        rows[0]["identity"]["endpoint_id"],
        format!("foreground:{model}")
    );
}

#[test]
fn usage_cli_rejects_model_label_matching_another_profiles_private_reference() {
    let label = "synthetic_label";
    assert!(usage_cli_with_record(label, None, None).status.success());
    let rejected = usage_cli_with_record(label, None, Some(label));
    assert!(!rejected.status.success());
    assert!(rejected.stdout.is_empty());
    assert!(!String::from_utf8_lossy(&rejected.stderr).contains(label));
}

#[test]
fn historical_rates_are_bound_to_each_call_and_its_relay() {
    use steerbox::model_economics::{usage_with_call_prices, ModelIdentity, ModelPrice};
    let mut first = model_call_record();
    first.input_tokens = Some(100);
    first.output_tokens = Some(0);
    let mut second = first.clone();
    second.model_call_id = "second".into();
    let mut missing = first.clone();
    missing.model_call_id = "missing".into();
    let rate = |input_usd_per_million| ModelPrice {
        identity: ModelIdentity {
            provider_id: first.provider_id.clone(),
            endpoint_id: first.endpoint_id.clone(),
            model_id: first.model_id.clone(),
        },
        input_usd_per_million,
        output_usd_per_million: 0.0,
        cache_read_usd_per_million: None,
        cache_write_usd_per_million: None,
    };
    let mut prices = std::collections::BTreeMap::from([
        (first.model_call_id.clone(), rate(1.0)),
        (second.model_call_id.clone(), rate(3.0)),
    ]);
    let calls = [first, second, missing];
    let report = usage_with_call_prices(&calls, &[], &prices).unwrap();
    let stats = &report[0].1;
    assert_eq!((stats.successful_calls, stats.priced_calls), (3, 2));
    assert!((stats.estimated_usd.unwrap() - 0.0004).abs() < 1e-12);
    prices.get_mut("second").unwrap().identity.endpoint_id = "other-relay".into();
    assert!(usage_with_call_prices(&calls, &[], &prices).is_err());
}

#[test]
fn audit_cache_counts_distinguish_missing_from_zero() {
    let mut success = model_call_record();
    let mut failure = model_call_failure_record();
    let old_success = serde_json::to_value(&success).unwrap();
    let old_failure = serde_json::to_value(&failure).unwrap();
    for value in [&old_success, &old_failure] {
        assert!(value.get("cache_read_tokens").is_none());
        assert!(value.get("cache_write_tokens").is_none());
    }
    assert_eq!(
        serde_json::from_value::<ModelCallRecord>(old_success).unwrap(),
        success
    );
    assert_eq!(
        serde_json::from_value::<ModelCallFailureRecord>(old_failure).unwrap(),
        failure
    );

    success.cache_read_tokens = Some(0);
    failure.cache_write_tokens = Some(0);
    let success = serde_json::to_value(success).unwrap();
    let failure = serde_json::to_value(failure).unwrap();
    assert_eq!(success["cache_read_tokens"], 0);
    assert!(success.get("cache_write_tokens").is_none());
    assert_eq!(failure["cache_write_tokens"], 0);
    assert!(failure.get("cache_read_tokens").is_none());
}

#[test]
fn route_decision_round_trips_with_fallback_and_prompt_metadata() {
    let decision = route_decision();
    let encoded = serde_json::to_string(&decision).expect("route decision serializes");
    let decoded: RouteDecision = serde_json::from_str(&encoded).expect("route decision parses");

    assert_eq!(decoded, decision);
    assert_eq!(decoded.fallback_chain, ["fixture-strong", "fixture-local"]);
    assert_eq!(decoded.prompt_profile_version, "1");
}

#[test]
fn model_call_record_round_trips_with_audit_timestamps_and_verification() {
    let record = model_call_record();
    let encoded = serde_json::to_string(&record).expect("model call record serializes");
    let decoded: ModelCallRecord =
        serde_json::from_str(&encoded).expect("model call record parses");

    assert_eq!(decoded, record);
    assert_eq!(decoded.provider_id, "fixture");
    assert_eq!(decoded.endpoint_id, "local://fixture");
    assert_eq!(decoded.verification_status, "not_run");
    assert!(decoded.streaming);
    assert!(decoded.completed_at.is_some());
}

#[test]
fn contracts_do_not_serialize_authentication_material_or_accept_auth_fields() {
    let decision = route_decision();
    let record = model_call_record();
    decision
        .validate_secret_free()
        .expect("route decision is secret-free");
    record
        .validate_secret_free()
        .expect("model call record is secret-free");
    let decision_json = serde_json::to_value(&decision).expect("route decision becomes JSON");
    let record_json = serde_json::to_value(&record).expect("model call record becomes JSON");

    for encoded in [decision_json.to_string(), record_json.to_string()] {
        for forbidden in [
            "api_key",
            "access_token",
            "authorization",
            "client_secret",
            "password",
        ] {
            assert!(
                !encoded.contains(forbidden),
                "forbidden field leaked: {forbidden}"
            );
        }
    }

    let mut malicious = serde_json::to_value(decision).expect("decision becomes JSON");
    malicious["api_key"] = serde_json::Value::String("fixture-secret-must-not-parse".into());
    assert!(serde_json::from_value::<RouteDecision>(malicious).is_err());
}

#[test]
fn valid_contracts_pass_semantic_validation_without_changing_serialization() {
    let decision = route_decision();
    let record = model_call_record();
    let route_json = serde_json::to_value(&decision).expect("route serializes");
    let record_json = serde_json::to_value(&record).expect("record serializes");

    decision.validate().expect("valid route is accepted");
    record.validate().expect("valid record is accepted");

    assert_eq!(serde_json::to_value(decision).unwrap(), route_json);
    assert_eq!(serde_json::to_value(record).unwrap(), record_json);
}

#[test]
fn model_call_failure_record_round_trips_without_sentinel_fields() {
    let failure = model_call_failure_record();
    failure
        .validate()
        .expect("valid failure record is accepted");
    let encoded = serde_json::to_string(&failure).expect("failure record serializes");
    let decoded: ModelCallFailureRecord =
        serde_json::from_str(&encoded).expect("failure record decodes");

    assert_eq!(decoded, failure);
    assert!(!encoded.contains("unknown"));
    assert!(!encoded.contains("error"));
    assert!(!encoded.contains("synthetic-secret"));
}

#[test]
fn model_call_failure_record_preserves_only_available_optional_facts() {
    let mut failure = model_call_failure_record();
    failure.input_context_hash = Some("sha256:input".into());
    failure.output_artifact_ref = Some("trace://call-failure-1/partial-output".into());
    failure.finish_reason = Some("length".into());
    failure.input_tokens = Some(20);
    failure.output_tokens = Some(3);
    failure.estimated_cost = Some(0.001);

    failure
        .validate()
        .expect("available optional facts are accepted");
    let decoded: ModelCallFailureRecord =
        serde_json::from_str(&serde_json::to_string(&failure).unwrap()).unwrap();
    assert_eq!(decoded, failure);
}

#[test]
fn model_call_failure_record_rejects_unknown_and_forbidden_fields() {
    let mut unknown = serde_json::to_value(model_call_failure_record()).unwrap();
    unknown["unexpected"] = serde_json::json!(true);
    assert!(serde_json::from_value::<ModelCallFailureRecord>(unknown).is_err());

    let mut sensitive = serde_json::to_value(model_call_failure_record()).unwrap();
    sensitive["token"] = serde_json::json!("synthetic-secret");
    assert!(serde_json::from_value::<ModelCallFailureRecord>(sensitive).is_err());
}

#[test]
fn model_call_failure_record_rejects_blank_identity_timing_and_failure_fields() {
    for field in [
        "model_call_id",
        "task_id",
        "task_run_id",
        "agent_role",
        "provider_id",
        "endpoint_id",
        "model_id",
        "route_decision_id",
        "resolved_prompt_pack_id",
        "started_at",
        "ended_at",
        "failure_stage",
        "failure_class",
    ] {
        let mut value = serde_json::to_value(model_call_failure_record()).unwrap();
        value[field] = serde_json::json!(" \t\n ");
        let failure: ModelCallFailureRecord = serde_json::from_value(value).unwrap();
        let error = failure
            .validate()
            .expect_err("blank failure field must fail");
        assert!(error.to_string().contains(field));
        assert!(!error.to_string().contains("synthetic"));
    }
}

#[test]
fn model_call_failure_record_rejects_raw_error_text_in_failure_class() {
    for marker in [
        "password=synthetic-secret",
        "api_key=synthetic-secret",
        "access_token=synthetic-secret",
        "client_secret=synthetic-secret",
        "authorization=synthetic-secret",
        "bearer token synthetic-secret",
    ] {
        let mut failure = model_call_failure_record();
        failure.failure_class = marker.into();
        let error = failure
            .validate()
            .expect_err("raw provider error text must fail");
        assert!(!error.to_string().contains("synthetic-secret"));
    }

    let mut failure = model_call_failure_record();
    failure.provider_id = "fixture\nprovider".into();
    let error = failure
        .validate()
        .expect_err("control characters must fail");
    assert!(!error.to_string().contains("fixture"));
}

#[test]
fn route_required_identity_and_binding_fields_reject_whitespace() {
    for field in [
        "route_decision_id",
        "task_id",
        "task_type",
        "agent_role",
        "selected_provider",
        "selected_model",
        "selected_endpoint",
        "prompt_profile_id",
        "prompt_profile_version",
    ] {
        let mut value = serde_json::to_value(route_decision()).unwrap();
        value[field] = serde_json::json!(" \t\n ");
        let decision: RouteDecision = serde_json::from_value(value).unwrap();
        let error = decision.validate().expect_err("blank identity must fail");
        assert!(
            error.to_string().contains(field),
            "field must be identified"
        );
    }
}

#[test]
fn model_call_required_identity_and_reference_fields_reject_whitespace() {
    for field in [
        "model_call_id",
        "task_id",
        "task_run_id",
        "agent_role",
        "provider_id",
        "endpoint_id",
        "model_id",
        "route_decision_id",
        "resolved_prompt_pack_id",
        "input_context_hash",
        "output_artifact_ref",
    ] {
        let mut value = serde_json::to_value(model_call_record()).unwrap();
        value[field] = serde_json::json!(" \t\n ");
        let record: ModelCallRecord = serde_json::from_value(value).unwrap();
        let error = record.validate().expect_err("blank reference must fail");
        assert!(
            error.to_string().contains(field),
            "field must be identified"
        );
    }
}

#[test]
fn route_selected_model_must_be_a_candidate_without_echoing_external_values() {
    let mut decision = route_decision();
    decision.selected_model = "fake-external-model-do-not-echo".into();
    let error = decision
        .validate()
        .expect_err("unknown selection must fail");

    assert!(error.to_string().contains("selected_model"));
    assert!(!error
        .to_string()
        .contains("fake-external-model-do-not-echo"));
}

#[test]
fn fallback_chain_rejects_empty_selected_and_duplicate_entries() {
    for chain in [
        vec![" \t ".into()],
        vec!["fixture-small".into()],
        vec!["fixture-local".into(), "fixture-local".into()],
    ] {
        let mut decision = route_decision();
        decision.fallback_chain = chain;
        let error = decision.validate().expect_err("invalid fallback must fail");
        assert!(error.to_string().contains("fallback_chain"));
    }
}

#[test]
fn fallback_chain_allows_ordered_models_outside_primary_candidates() {
    let mut decision = route_decision();
    decision.fallback_chain = vec!["fixture-extra-first".into(), "fixture-extra-second".into()];
    decision
        .validate()
        .expect("fallback models need not be primary candidates");
    assert_eq!(
        decision.fallback_chain,
        ["fixture-extra-first", "fixture-extra-second"]
    );
}

#[test]
fn route_and_model_call_reject_negative_or_nonfinite_costs_before_serialization() {
    for cost in [-0.01, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let mut decision = route_decision();
        decision.cost_estimate = Some(cost);
        let error = decision
            .validate()
            .expect_err("invalid route cost must fail");
        assert!(error.to_string().contains("cost_estimate"));

        let mut record = model_call_record();
        record.estimated_cost = Some(cost);
        let error = record.validate().expect_err("invalid call cost must fail");
        assert!(error.to_string().contains("estimated_cost"));
    }
}

#[test]
fn route_and_model_call_accept_absent_zero_and_positive_costs() {
    for cost in [None, Some(0.0), Some(0.001)] {
        let mut decision = route_decision();
        decision.cost_estimate = cost;
        decision.validate().expect("valid route cost is accepted");

        let mut record = model_call_record();
        record.estimated_cost = cost;
        record.validate().expect("valid call cost is accepted");
    }
}
