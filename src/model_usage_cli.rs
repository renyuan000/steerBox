use crate::profile_cli::{private_fields, safe_id};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::error::Error;
use steerbox::audit_store::read_jsonl;
use steerbox::model_call_store::ModelCallStore;
use steerbox::model_contracts::{ModelCallFailureRecord, ModelCallRecord};
use steerbox::model_economics::{usage_with_call_prices, ModelIdentity, ModelPrice, UsageTotals};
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

pub(super) fn run(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let path = args.next().ok_or("missing config path")?;
    let mut prices = BTreeMap::new();
    if let Some(flag) = args.next() {
        if flag != "--prices" {
            return Err("unexpected model-call usage argument".into());
        }
        let prices_path = args.next().ok_or("missing price history path")?;
        if args.next().is_some() {
            return Err("unexpected model-call usage argument".into());
        }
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
    let report = usage_with_call_prices(&calls, &failures, &prices)?;
    let private = private_fields(&config);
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
    println!("{}", serde_json::to_string_pretty(&models)?);
    Ok(())
}
