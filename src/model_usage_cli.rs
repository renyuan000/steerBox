use crate::model_coverage_cli::{reconcile, Coverage};
use crate::profile_cli::{private_fields, safe_id};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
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
    let [ok_path, failure_path, ..] = ModelCallStore::storage_paths_for(config.model_calls_path());
    let calls: Vec<ModelCallRecord> =
        read_jsonl(ok_path).map_err(|_| "invalid model call history")?;
    let failures: Vec<ModelCallFailureRecord> =
        read_jsonl(failure_path).map_err(|_| "invalid model call history")?;
    if calls.iter().any(|call| call.validate().is_err())
        || failures.iter().any(|call| call.validate().is_err())
    {
        return Err("invalid model call history".into());
    }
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
    private: &std::collections::BTreeSet<&str>,
) -> Result<Vec<ModelUsage>, Box<dyn Error>> {
    let mut models = Vec::new();
    for (identity, usage) in report {
        let endpoint = identity.endpoint_id.as_str();
        let label = endpoint.strip_prefix("foreground:").unwrap_or(endpoint);
        if private.contains(endpoint)
            || private.contains(label)
            || private.contains(identity.provider_id.as_str())
            || private.contains(identity.model_id.as_str())
            || !safe_id(&identity.provider_id, false)
            || !safe_id(label, true)
            || !safe_id(&identity.model_id, true)
        {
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
