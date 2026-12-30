use crate::model_coverage_cli::{read_history, reconcile, Coverage, ModelHistory};
use crate::profile_cli::{private_fields, safe_id};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use steerbox::audit_store::{read_jsonl, read_strict_jsonl};
use steerbox::model_contracts::{ModelCallFailureRecord, ModelCallRecord};
use steerbox::model_economics::{
    usage_by_task, usage_with_call_prices, ModelIdentity, ModelPrice, UsageTotals,
};
use steerbox::provider_adapter::MAX_TIMEOUT_MS;
use steerbox::runtime_config::{ModelProfileConfig, RuntimeConfig};

mod deliveries;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CallPrice {
    model_call_id: String,
    price: ModelPrice,
}

// Require named fields on both levels without losing duplicate keys in a Value.
struct BillObject<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for BillObject<T> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ObjectVisitor<T>(std::marker::PhantomData<T>);

        impl<'de, T: Deserialize<'de>> serde::de::Visitor<'de> for ObjectVisitor<T> {
            type Value = BillObject<T>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a billing object")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                T::deserialize(serde::de::value::MapAccessDeserializer::new(map)).map(BillObject)
            }
        }

        deserializer.deserialize_map(ObjectVisitor(std::marker::PhantomData))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BillLine {
    schema_version: u32,
    bill_line_id: String,
    model_call_id: String,
    task_run_id: String,
    identity: BillObject<ModelIdentity>,
    amount_usd_nanos: u64,
}

#[derive(Default, Serialize)]
struct Billing {
    billed_calls: u64,
    unbilled_calls: u64,
    subtotal_usd_nanos: Option<u64>,
    complete_usd_nanos: Option<u64>,
}

impl Billing {
    fn add(&mut self, amount: u64) -> Result<(), &'static str> {
        self.subtotal_usd_nanos = Some(
            self.subtotal_usd_nanos
                .unwrap_or_default()
                .checked_add(amount)
                .ok_or("billing subtotal overflow")?,
        );
        self.billed_calls += 1;
        Ok(())
    }

    fn finish(mut self, usage: &UsageTotals, complete: bool) -> Self {
        self.unbilled_calls = usage.successful_calls + usage.failed_calls - self.billed_calls;
        self.complete_usd_nanos = self
            .subtotal_usd_nanos
            .filter(|_| complete && self.unbilled_calls == 0);
        self
    }
}

#[derive(Default)]
struct TaskBills {
    total: Billing,
    models: BTreeMap<ModelIdentity, Billing>,
}

// A statement is a caller-normalized set of final charges, not a price list.
// Match every supplied line once, including charges for unsuccessful attempts.
fn match_bills(
    path: &str,
    calls: &[ModelCallRecord],
    failures: &[ModelCallFailureRecord],
) -> Result<BTreeMap<String, TaskBills>, &'static str> {
    let rows: Vec<BillObject<BillLine>> =
        read_strict_jsonl(path).map_err(|_| "invalid billing history")?;
    if rows.is_empty() {
        return Err("billing history has no records");
    }
    let mut ids = BTreeSet::new();
    let mut unmatched = BTreeMap::new();
    for BillObject(row) in rows {
        if row.schema_version != 1
            || [&row.bill_line_id, &row.model_call_id].iter().any(|id| {
                id.is_empty() || id.trim() != id.as_str() || id.chars().any(char::is_control)
            })
            || !ids.insert(row.bill_line_id)
            || unmatched
                .insert(
                    row.model_call_id,
                    (row.task_run_id, row.identity.0, row.amount_usd_nanos),
                )
                .is_some()
        {
            return Err("invalid or duplicate billing record");
        }
    }
    let mut tasks = BTreeMap::<String, TaskBills>::new();
    let success = calls.iter().map(|c| {
        (
            &c.model_call_id,
            &c.task_run_id,
            &c.provider_id,
            &c.endpoint_id,
            &c.model_id,
        )
    });
    let failed = failures.iter().map(|c| {
        (
            &c.model_call_id,
            &c.task_run_id,
            &c.provider_id,
            &c.endpoint_id,
            &c.model_id,
        )
    });
    for (id, task, provider, endpoint, model) in success.chain(failed) {
        let Some((owner, identity, amount)) = unmatched.remove(id) else {
            continue;
        };
        if owner != *task
            || identity.provider_id != *provider
            || identity.endpoint_id != *endpoint
            || identity.model_id != *model
        {
            return Err("billing record does not match call identity");
        }
        let group = tasks.entry(owner).or_default();
        group.total.add(amount)?;
        group.models.entry(identity).or_default().add(amount)?;
    }
    if !unmatched.is_empty() {
        return Err("billing history contains unmatched calls");
    }
    Ok(tasks)
}

#[derive(Serialize)]
struct ModelUsage {
    identity: ModelIdentity,
    usage: UsageTotals,
    unpriced_calls: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    billing: Option<Billing>,
}

#[derive(Serialize)]
struct TaskReport {
    task_run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    coverage: Option<Coverage>,
    usage: UsageTotals,
    unpriced_calls: u64,
    complete_estimate_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    billing: Option<Billing>,
    models: Vec<ModelUsage>,
}

fn safe_model(provider: &str, endpoint: &str, model: &str, private: &BTreeSet<&str>) -> bool {
    let label = endpoint.strip_prefix("foreground:").unwrap_or(endpoint);
    !private.contains(endpoint)
        && !private.contains(label)
        && !private.contains(provider)
        && !private.contains(model)
        && safe_id(provider, false)
        && safe_id(label, true)
        && safe_id(model, true)
}

#[derive(Serialize, PartialEq, Eq, PartialOrd, Ord)]
struct FailureGroup<'a> {
    task_run_id: &'a str,
    provider_id: &'a str,
    endpoint_id: &'a str,
    model_id: &'a str,
    failure_stage: &'a str,
    failure_class: &'a str,
}

#[derive(Serialize)]
struct FailureCount<'a> {
    #[serde(flatten)]
    group: FailureGroup<'a>,
    count: usize,
}

pub(super) fn failures(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let path = args.next().ok_or("missing config path")?;
    if args.next().as_deref() != Some("--by-task") || args.next().is_some() {
        return Err("expected model-call failures <config.json> --by-task".into());
    }
    let config = RuntimeConfig::load(path).map_err(|_| "invalid configuration")?;
    let ModelHistory {
        calls, failures, ..
    } = read_history(&config, false)?;
    let report = failure_counts(&calls, &failures, &private_fields(&config))?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

fn failure_counts<'a>(
    calls: &[ModelCallRecord],
    failures: &'a [ModelCallFailureRecord],
    private: &BTreeSet<&str>,
) -> Result<Vec<FailureCount<'a>>, &'static str> {
    let mut ids = BTreeSet::new();
    for id in calls
        .iter()
        .map(|c| &c.model_call_id)
        .chain(failures.iter().map(|c| &c.model_call_id))
    {
        if !ids.insert(id) {
            return Err("duplicate model call ID in history");
        }
    }
    let mut groups = BTreeMap::new();
    for row in failures {
        let group = FailureGroup {
            task_run_id: &row.task_run_id,
            provider_id: &row.provider_id,
            endpoint_id: &row.endpoint_id,
            model_id: &row.model_id,
            failure_stage: &row.failure_stage,
            failure_class: &row.failure_class,
        };
        if [group.task_run_id, group.failure_stage, group.failure_class]
            .into_iter()
            .any(|id| private.contains(id) || !safe_id(id, false))
            || !safe_model(
                group.provider_id,
                group.endpoint_id,
                group.model_id,
                private,
            )
        {
            return Err("unsafe failure metadata");
        }
        *groups.entry(group).or_insert(0) += 1;
    }
    Ok(groups
        .into_iter()
        .map(|(group, count)| FailureCount { group, count })
        .collect())
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
struct ReliabilityGroup {
    task_run_id: String,
    provider_id: String,
    endpoint_id: String,
    model_id: String,
}

#[derive(Default)]
struct ReliabilityAccumulator {
    successful_calls: usize,
    failed_calls: usize,
    latencies: Vec<u64>,
    failures: BTreeMap<(String, String), usize>,
}

#[derive(Serialize, PartialEq, Eq)]
struct ReliabilityFailure {
    failure_stage: String,
    failure_class: String,
    count: usize,
}

#[derive(Serialize)]
struct ReliabilityRow {
    #[serde(flatten)]
    group: ReliabilityGroup,
    successful_calls: usize,
    failed_calls: usize,
    latency_samples: usize,
    latency_unmeasured_calls: usize,
    p50_ms: Option<u64>,
    p90_ms: Option<u64>,
    p95_ms: Option<u64>,
    p99_ms: Option<u64>,
    max_ms: Option<u64>,
    failures: Vec<ReliabilityFailure>,
}

fn percentile(sorted: &[u64], percent: usize) -> Option<u64> {
    let len = sorted.len();
    if len == 0 || percent == 0 || percent > 100 {
        return None;
    }
    let rank = (len * percent).div_ceil(100).max(1);
    sorted.get(rank - 1).copied()
}

fn reliability_report(
    calls: &[ModelCallRecord],
    failures: &[ModelCallFailureRecord],
    private: &BTreeSet<&str>,
) -> Result<Vec<ReliabilityRow>, &'static str> {
    let mut ids = BTreeSet::new();
    for id in calls
        .iter()
        .map(|call| &call.model_call_id)
        .chain(failures.iter().map(|failure| &failure.model_call_id))
    {
        if !ids.insert(id) {
            return Err("duplicate model call ID in history");
        }
    }
    let mut groups: BTreeMap<ReliabilityGroup, ReliabilityAccumulator> = BTreeMap::new();
    let group_of = |task: &str,
                    provider: &str,
                    endpoint: &str,
                    model: &str|
     -> Result<ReliabilityGroup, &'static str> {
        if private.contains(task)
            || !safe_id(task, false)
            || !safe_model(provider, endpoint, model, private)
        {
            return Err("unsafe reliability metadata");
        }
        Ok(ReliabilityGroup {
            task_run_id: task.to_owned(),
            provider_id: provider.to_owned(),
            endpoint_id: endpoint.to_owned(),
            model_id: model.to_owned(),
        })
    };
    for call in calls {
        let group = group_of(
            &call.task_run_id,
            &call.provider_id,
            &call.endpoint_id,
            &call.model_id,
        )?;
        let acc = groups.entry(group).or_default();
        acc.successful_calls += 1;
        if let Some(latency_ms) = call.latency_ms {
            acc.latencies.push(latency_ms);
        }
    }
    for failure in failures {
        let group = group_of(
            &failure.task_run_id,
            &failure.provider_id,
            &failure.endpoint_id,
            &failure.model_id,
        )?;
        if [
            failure.failure_stage.as_str(),
            failure.failure_class.as_str(),
        ]
        .into_iter()
        .any(|id| private.contains(id) || !safe_id(id, false))
        {
            return Err("unsafe reliability metadata");
        }
        let acc = groups.entry(group).or_default();
        acc.failed_calls += 1;
        *acc.failures
            .entry((failure.failure_stage.clone(), failure.failure_class.clone()))
            .or_default() += 1;
    }
    let mut rows = Vec::with_capacity(groups.len());
    for (group, mut acc) in groups {
        acc.latencies.sort_unstable();
        let latencies = &acc.latencies;
        rows.push(ReliabilityRow {
            group,
            successful_calls: acc.successful_calls,
            failed_calls: acc.failed_calls,
            latency_samples: latencies.len(),
            latency_unmeasured_calls: acc.successful_calls - latencies.len(),
            p50_ms: percentile(latencies, 50),
            p90_ms: percentile(latencies, 90),
            p95_ms: percentile(latencies, 95),
            p99_ms: percentile(latencies, 99),
            max_ms: latencies.last().copied(),
            failures: acc
                .failures
                .into_iter()
                .map(
                    |((failure_stage, failure_class), count)| ReliabilityFailure {
                        failure_stage,
                        failure_class,
                        count,
                    },
                )
                .collect(),
        });
    }
    Ok(rows)
}

pub(super) fn reliability(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let path = args.next().ok_or("missing config path")?;
    if args.next().as_deref() != Some("--by-task") || args.next().is_some() {
        return Err("expected model-call reliability <config.json> --by-task".into());
    }
    let config = RuntimeConfig::load(path).map_err(|_| "invalid configuration")?;
    let ModelHistory {
        calls, failures, ..
    } = read_history(&config, false)?;
    let report = reliability_report(&calls, &failures, &private_fields(&config))?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

#[derive(Serialize)]
struct TimeoutRecommendation {
    #[serde(flatten)]
    group: ReliabilityGroup,
    configured_timeout_ms: Option<u64>,
    latency_samples: usize,
    p95_ms: Option<u64>,
    p99_ms: Option<u64>,
    recommended_timeout_ms: Option<u64>,
    reason: &'static str,
}

const MIN_TIMEOUT_RECOMMENDATION_SAMPLES: usize = 30;

fn timeout_recommendations(
    calls: &[ModelCallRecord],
    failures: &[ModelCallFailureRecord],
    profiles: &[ModelProfileConfig],
    private: &BTreeSet<&str>,
) -> Result<Vec<TimeoutRecommendation>, &'static str> {
    let rows = reliability_report(calls, failures, private)?;
    let mut recommendations = Vec::with_capacity(rows.len());
    for row in rows {
        let profile = profiles
            .iter()
            .find(|profile| profile.model_id == row.group.model_id);
        let (configured, recommended, reason) = match profile {
            None => (None, None, "profile_not_found"),
            Some(profile) => match profile.timeout_ms {
                None => (None, None, "fixed_timeout_not_configured"),
                Some(fixed) if row.latency_samples < MIN_TIMEOUT_RECOMMENDATION_SAMPLES => {
                    (Some(fixed), None, "insufficient_samples")
                }
                Some(fixed) => {
                    let p95 = row.p95_ms.ok_or("missing latency samples")?;
                    let desired = p95.saturating_mul(3) / 2;
                    if desired <= fixed {
                        (Some(fixed), None, "no_increase")
                    } else if desired > MAX_TIMEOUT_MS {
                        (Some(fixed), Some(MAX_TIMEOUT_MS), "capped")
                    } else {
                        (Some(fixed), Some(desired), "increase")
                    }
                }
            },
        };
        recommendations.push(TimeoutRecommendation {
            group: row.group,
            configured_timeout_ms: configured,
            latency_samples: row.latency_samples,
            p95_ms: row.p95_ms,
            p99_ms: row.p99_ms,
            recommended_timeout_ms: recommended,
            reason,
        });
    }
    Ok(recommendations)
}

pub(super) fn timeout(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let path = args.next().ok_or("missing config path")?;
    if args.next().as_deref() != Some("--by-task") || args.next().is_some() {
        return Err("expected model-call timeout <config.json> --by-task".into());
    }
    let config = RuntimeConfig::load(path).map_err(|_| "invalid configuration")?;
    let ModelHistory {
        calls, failures, ..
    } = read_history(&config, false)?;
    let report = timeout_recommendations(
        &calls,
        &failures,
        &config.model_profiles,
        &private_fields(&config),
    )?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

pub(super) fn run(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let path = args.next().ok_or("missing config path")?;
    let mut prices = BTreeMap::new();
    let mut by_task = false;
    let mut reconcile_events = false;
    let mut bills_path = None;
    let mut deliveries_path = None;
    while let Some(flag) = args.next() {
        if flag == "--deliveries" && deliveries_path.is_none() {
            deliveries_path = Some(args.next().ok_or("missing delivery history path")?);
            continue;
        }
        if flag == "--bills" && bills_path.is_none() {
            bills_path = Some(args.next().ok_or("missing billing history path")?);
            continue;
        }
        if flag == "--reconcile" && !reconcile_events {
            reconcile_events = true;
            continue;
        }
        if flag == "--by-task" && !by_task {
            by_task = true;
            continue;
        }
        if flag != "--prices" || !prices.is_empty() {
            return Err("unexpected model-call usage argument".into());
        }
        let prices_path = args.next().ok_or("missing price history path")?;
        let rows: Vec<CallPrice> = read_jsonl(prices_path).map_err(|_| "invalid price history")?;
        if rows.is_empty() {
            return Err("price history has no records".into());
        }
        for row in rows {
            if row.model_call_id.trim().is_empty()
                || prices.insert(row.model_call_id, row.price).is_some()
            {
                return Err("invalid or duplicate price history call ID".into());
            }
        }
    }
    if reconcile_events && !by_task {
        return Err("--reconcile requires --by-task".into());
    }
    if bills_path.is_some() && !reconcile_events {
        return Err("--bills requires --by-task --reconcile".into());
    }
    if deliveries_path.is_some() && !reconcile_events {
        return Err("--deliveries requires --by-task --reconcile".into());
    }
    let config = RuntimeConfig::load(path).map_err(|_| "invalid configuration")?;
    let ModelHistory {
        events,
        calls,
        failures,
    } = read_history(&config, reconcile_events)?;
    let private = private_fields(&config);
    if by_task {
        let mut coverage = if reconcile_events {
            reconcile(&events, &calls, &failures, true)?
                .into_iter()
                .map(|(id, evidence)| (id.map(str::to_owned), evidence))
                .collect()
        } else {
            BTreeMap::new()
        };
        let unattributed = coverage.contains_key(&None);
        let mut statements = bills_path
            .as_deref()
            .map(|path| match_bills(path, &calls, &failures))
            .transpose()?;
        let mut tasks = Vec::new();
        for (task_run_id, report) in usage_by_task(&calls, &failures, &prices)? {
            if private.contains(task_run_id.as_str()) || !safe_id(&task_run_id, false) {
                return Err("unsafe usage metadata".into());
            }
            let usage = report.usage;
            let unpriced_calls = usage.successful_calls + usage.failed_calls - usage.priced_calls;
            let bills = statements
                .as_mut()
                .map(|s| s.remove(&task_run_id).unwrap_or_default());
            let task_run_id = Some(task_run_id);
            let evidence = coverage.remove(&task_run_id);
            let complete = !reconcile_events
                || (!unattributed && evidence.as_ref().is_some_and(Coverage::complete));
            let mut models = model_rows(report.models, &private)?;
            let billing = bills.map(|mut group| {
                for model in &mut models {
                    let billed = group.models.remove(&model.identity).unwrap_or_default();
                    model.billing = Some(billed.finish(&model.usage, complete));
                }
                group.total.finish(&usage, complete)
            });
            tasks.push(TaskReport {
                task_run_id,
                coverage: evidence,
                complete_estimate_usd: usage
                    .estimated_usd
                    .filter(|_| complete && unpriced_calls == 0),
                usage,
                unpriced_calls,
                billing,
                models,
            });
        }
        // A crash can leave only an event, with no usage row to join it to.
        for (id, evidence) in coverage {
            if id
                .as_deref()
                .is_some_and(|id| private.contains(id) || !safe_id(id, false))
            {
                return Err("unsafe usage metadata".into());
            }
            tasks.push(TaskReport {
                task_run_id: id,
                coverage: Some(evidence),
                complete_estimate_usd: None,
                billing: bills_path.as_ref().map(|_| Billing::default()),
                usage: UsageTotals::default(),
                unpriced_calls: 0,
                models: Vec::new(),
            });
        }
        if reconcile_events {
            tasks.sort_by(|a, b| a.task_run_id.cmp(&b.task_run_id));
        }
        if let Some(path) = deliveries_path {
            let report = deliveries::report(&path, &tasks, bills_path.is_some())?;
            println!("{}", serde_json::to_string_pretty(&report)?);
        } else {
            println!("{}", serde_json::to_string_pretty(&tasks)?);
        }
    } else {
        let report = usage_with_call_prices(&calls, &failures, &prices)?;
        println!(
            "{}",
            serde_json::to_string_pretty(&model_rows(report, &private)?)?
        );
    }
    Ok(())
}

fn model_rows(
    report: Vec<(ModelIdentity, UsageTotals)>,
    private: &BTreeSet<&str>,
) -> Result<Vec<ModelUsage>, Box<dyn Error>> {
    let mut models = Vec::new();
    for (identity, usage) in report {
        if !safe_model(
            &identity.provider_id,
            &identity.endpoint_id,
            &identity.model_id,
            private,
        ) {
            return Err("unsafe usage metadata".into());
        }
        models.push(ModelUsage {
            identity,
            billing: None,
            unpriced_calls: usage.successful_calls + usage.failed_calls - usage.priced_calls,
            usage,
        });
    }
    Ok(models)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn failure(id: &str, task: &str, provider: &str) -> ModelCallFailureRecord {
        serde_json::from_value(json!({
            "schema_version":1, "model_call_id":id, "task_id":"task", "task_run_id":task,
            "agent_role":"reviewer", "provider_id":provider, "endpoint_id":"foreground:model",
            "model_id":"model", "route_decision_id":"route", "resolved_prompt_pack_id":"pack",
            "started_at":"2026-01-01T00:00:00Z", "ended_at":"2026-01-01T00:00:01Z",
            "failure_stage":"provider_invocation", "failure_class":"timeout"
        }))
        .unwrap()
    }

    #[test]
    fn bills_reject_blank_lines_and_positional_arrays() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("statement.jsonl");
        let failed = [failure("failed", "run", "relay")];
        let identity =
            json!({"provider_id":"relay","endpoint_id":"foreground:model","model_id":"model"});
        let mut line = json!({"schema_version":1,"bill_line_id":"item","model_call_id":"failed",
            "task_run_id":"run","identity":identity,"amount_usd_nanos":0});
        let check = |text: String| {
            std::fs::write(&path, text).unwrap();
            match_bills(path.to_str().unwrap(), &[], &failed).is_ok()
        };
        assert!(check(format!("{line}\r\n")));
        let blank = check(format!("{line}\n  \n"));
        let mut duplicate = line.to_string();
        duplicate.insert_str(1, r#""amount_usd_nanos":42,"#);
        assert!(!check(duplicate));
        let positional = check(json!([1, "item", "failed", "run", identity, 0]).to_string());
        line["identity"] = json!(["relay", "foreground:model", "model"]);
        let positional_identity = check(line.to_string());
        assert_eq!([blank, positional, positional_identity], [false; 3]);
    }

    #[test]
    fn failures_are_sorted_and_counted_by_task_and_provider() {
        let rows = [
            failure("one", "b", "first"),
            failure("two", "a", "second"),
            failure("three", "a", "first"),
            failure("four", "a", "first"),
        ];
        let report = failure_counts(&[], &rows, &BTreeSet::new()).unwrap();
        let expected = |task: &str, provider: &str, count: usize| {
            json!({"task_run_id":task, "provider_id":provider, "endpoint_id":"foreground:model",
                "model_id":"model", "failure_stage":"provider_invocation",
                "failure_class":"timeout", "count":count})
        };
        assert_eq!(
            serde_json::to_value(report).unwrap(),
            json!([
                expected("a", "first", 2),
                expected("a", "second", 1),
                expected("b", "first", 1)
            ])
        );
    }

    fn call(id: &str, task: &str, provider: &str, latency_ms: Option<u64>) -> ModelCallRecord {
        serde_json::from_value(json!({
            "model_call_id": id,
            "task_id": "task",
            "task_run_id": task,
            "agent_role": "observer",
            "provider_id": provider,
            "endpoint_id": "foreground:model",
            "model_id": "model",
            "route_decision_id": "route",
            "resolved_prompt_pack_id": "pack",
            "input_context_hash": "hash",
            "output_artifact_ref": "trace://output",
            "latency_ms": latency_ms,
            "input_tokens": null,
            "output_tokens": null,
            "reported_total_tokens": null,
            "reasoning_tokens": null,
            "cache_read_tokens": null,
            "cache_write_tokens": null,
            "estimated_cost": null,
            "streaming": false,
            "finish_reason": "stop",
            "tool_call_count": 0,
            "verification_status": "not_run",
            "error_class": null,
            "started_at": "2026-01-01T00:00:00Z",
            "completed_at": null,
            "created_at": "2026-01-01T00:00:00Z"
        }))
        .unwrap()
    }

    fn profile_with_timeout(timeout_ms: Option<u64>) -> ModelProfileConfig {
        let mut value = json!({
            "model_id": "model",
            "provider": "relay",
            "endpoint": "https://relay.example.invalid/v1",
            "endpoint_protocol": "openai-compatible-chat",
            "capabilities": ["text"]
        });
        if let Some(timeout_ms) = timeout_ms {
            value["timeout_ms"] = timeout_ms.into();
        }
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn timeout_recommendations_require_samples_and_never_lower_the_fixed_value() {
        let profiles = vec![profile_with_timeout(Some(120_000))];
        let slow = (0..30)
            .map(|index| call(&format!("slow-{index}"), "a", "relay", Some(200_000)))
            .collect::<Vec<_>>();
        let report = timeout_recommendations(&slow, &[], &profiles, &BTreeSet::new()).unwrap();
        assert_eq!(report[0].configured_timeout_ms, Some(120_000));
        assert_eq!(report[0].recommended_timeout_ms, Some(300_000));
        assert_eq!(report[0].reason, "increase");

        let fast = (0..30)
            .map(|index| call(&format!("fast-{index}"), "a", "relay", Some(50_000)))
            .collect::<Vec<_>>();
        let report = timeout_recommendations(&fast, &[], &profiles, &BTreeSet::new()).unwrap();
        assert_eq!(report[0].recommended_timeout_ms, None);
        assert_eq!(report[0].reason, "no_increase");

        let few = (0..29)
            .map(|index| call(&format!("few-{index}"), "a", "relay", Some(200_000)))
            .collect::<Vec<_>>();
        let report = timeout_recommendations(&few, &[], &profiles, &BTreeSet::new()).unwrap();
        assert_eq!(report[0].recommended_timeout_ms, None);
        assert_eq!(report[0].reason, "insufficient_samples");

        let unconfigured = vec![profile_with_timeout(None)];
        let report = timeout_recommendations(&fast, &[], &unconfigured, &BTreeSet::new()).unwrap();
        assert_eq!(report[0].recommended_timeout_ms, None);
        assert_eq!(report[0].reason, "fixed_timeout_not_configured");
    }

    #[test]
    fn reliability_reports_latency_percentiles_and_failure_counts() {
        let calls = vec![
            call("one", "a", "relay", Some(100)),
            call("two", "a", "relay", Some(200)),
            call("three", "a", "relay", None),
            call("four", "b", "relay", Some(300)),
        ];
        let mut failures = vec![
            failure("failed-a", "a", "relay"),
            failure("failed-b", "b", "relay"),
        ];
        failures[0].failure_class = "transport".into();
        let report = reliability_report(&calls, &failures, &BTreeSet::new()).unwrap();
        assert_eq!(report.len(), 2);
        let first = &report[0];
        assert_eq!(first.group.task_run_id, "a");
        assert_eq!(first.successful_calls, 3);
        assert_eq!(first.failed_calls, 1);
        assert_eq!(first.latency_samples, 2);
        assert_eq!(first.latency_unmeasured_calls, 1);
        assert_eq!(
            (
                first.p50_ms,
                first.p90_ms,
                first.p95_ms,
                first.p99_ms,
                first.max_ms
            ),
            (Some(100), Some(200), Some(200), Some(200), Some(200))
        );
        assert_eq!(first.failures.len(), 1);
        assert_eq!(first.failures[0].failure_class, "transport");
        assert_eq!(report[1].max_ms, Some(300));
    }

    #[test]
    fn reliability_rejects_duplicate_ids_private_and_unsafe_labels() {
        let calls = vec![call("one", "a", "relay", Some(100))];
        let failures = vec![failure("one", "a", "relay")];
        assert!(reliability_report(&calls, &failures, &BTreeSet::new()).is_err());
        let calls = vec![call("one", "private", "relay", Some(100))];
        assert!(reliability_report(&calls, &[], &BTreeSet::from(["private"])).is_err());
        let calls = vec![call("one", "a", "relay", Some(100))];
        let mut unsafe_failure = failure("different", "a", "relay");
        unsafe_failure.failure_class = "env:SYNTHETIC".into();
        assert!(reliability_report(&calls, &[unsafe_failure], &BTreeSet::new()).is_err());
    }

    #[test]
    fn failures_reject_duplicates_and_private_or_unsafe_labels() {
        let mut rows = [failure("one", "a", "first"), failure("one", "b", "second")];
        assert!(failure_counts(&[], &rows, &BTreeSet::new()).is_err());
        rows[1].model_call_id = "two".into();
        assert!(failure_counts(&[], &rows, &BTreeSet::from(["second"])).is_err());
        rows[1].failure_class = "env:SYNTHETIC".into();
        assert!(failure_counts(&[], &rows, &BTreeSet::new()).is_err());
    }
}
