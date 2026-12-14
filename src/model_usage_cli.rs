use crate::model_coverage_cli::{reconcile, Coverage};
use crate::profile_cli::{private_fields, safe_id};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use steerbox::audit_store::read_jsonl;
use steerbox::model_call_store::ModelCallStore;
use steerbox::model_contracts::{ModelCallFailureRecord, ModelCallRecord};
use steerbox::model_economics::{
    usage_by_task, usage_with_call_prices, ModelIdentity, ModelPrice, UsageTotals,
};
use steerbox::runtime_config::RuntimeConfig;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CallPrice {
    model_call_id: String,
    price: ModelPrice,
}

#[derive(Serialize)]
struct ModelUsage {
    identity: ModelIdentity,
    usage: UsageTotals,
    unpriced_calls: u64,
}

#[derive(Serialize)]
struct TaskReport {
    task_run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    coverage: Option<Coverage>,
    usage: UsageTotals,
    unpriced_calls: u64,
    complete_estimate_usd: Option<f64>,
    models: Vec<ModelUsage>,
}

fn read_history(
    config: &RuntimeConfig,
) -> Result<(Vec<ModelCallRecord>, Vec<ModelCallFailureRecord>), &'static str> {
    let [ok_path, failure_path, ..] = ModelCallStore::storage_paths_for(config.model_calls_path());
    let calls: Vec<ModelCallRecord> =
        read_jsonl(ok_path).map_err(|_| "invalid model call history")?;
    let failures: Vec<ModelCallFailureRecord> =
        read_jsonl(failure_path).map_err(|_| "invalid model call history")?;
    if calls.iter().any(|call| call.validate().is_err())
        || failures.iter().any(|call| call.validate().is_err())
    {
        return Err("invalid model call history");
    }
    Ok((calls, failures))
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
    let (calls, failures) = read_history(&config)?;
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

pub(super) fn run(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let path = args.next().ok_or("missing config path")?;
    let mut prices = BTreeMap::new();
    let mut by_task = false;
    let mut reconcile_events = false;
    while let Some(flag) = args.next() {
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
    let config = RuntimeConfig::load(path).map_err(|_| "invalid configuration")?;
    let (calls, failures) = read_history(&config)?;
    let private = private_fields(&config);
    if by_task {
        let events = if reconcile_events {
            read_jsonl(config.events_path()).map_err(|_| "invalid event history")?
        } else {
            Vec::new()
        };
        let mut coverage = if reconcile_events {
            reconcile(&events, &calls, &failures, true)?
                .into_iter()
                .map(|(id, evidence)| (id.map(str::to_owned), evidence))
                .collect()
        } else {
            BTreeMap::new()
        };
        let unattributed = coverage.contains_key(&None);
        let mut tasks = Vec::new();
        for (task_run_id, report) in usage_by_task(&calls, &failures, &prices)? {
            if private.contains(task_run_id.as_str()) || !safe_id(&task_run_id, false) {
                return Err("unsafe usage metadata".into());
            }
            let usage = report.usage;
            let unpriced_calls = usage.successful_calls + usage.failed_calls - usage.priced_calls;
            let task_run_id = Some(task_run_id);
            let evidence = coverage.remove(&task_run_id);
            let complete = !reconcile_events
                || (!unattributed && evidence.as_ref().is_some_and(Coverage::complete));
            tasks.push(TaskReport {
                task_run_id,
                coverage: evidence,
                complete_estimate_usd: usage
                    .estimated_usd
                    .filter(|_| complete && unpriced_calls == 0),
                usage,
                unpriced_calls,
                models: model_rows(report.models, &private)?,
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
                usage: UsageTotals::default(),
                unpriced_calls: 0,
                models: Vec::new(),
            });
        }
        if reconcile_events {
            tasks.sort_by(|a, b| a.task_run_id.cmp(&b.task_run_id));
        }
        println!("{}", serde_json::to_string_pretty(&tasks)?);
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
