use crate::model_coverage_cli::{reconcile, Coverage};
use crate::profile_cli::{private_fields, safe_id};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use steerbox::audit_store::{read_jsonl, read_strict_jsonl};
use steerbox::model_call_store::ModelCallStore;
use steerbox::model_contracts::{ModelCallFailureRecord, ModelCallRecord};
use steerbox::model_economics::{
    usage_by_task, usage_with_call_prices, ModelIdentity, ModelPrice, UsageTotals,
};
use steerbox::runtime_config::RuntimeConfig;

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
