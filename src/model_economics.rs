use crate::model_contracts::{ModelCallFailureRecord, ModelCallRecord, RouteDecision};
use crate::model_registry::ModelRegistry;
use crate::model_router::{ModelRouteProfile, ModelRouter, RouteRequest};
use crate::provider_adapter::ProviderUsage;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub mod reservation;

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub struct ModelIdentity {
    pub provider_id: String,
    pub endpoint_id: String,
    pub model_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelPrice {
    pub identity: ModelIdentity,
    pub input_usd_per_million: f64,
    pub output_usd_per_million: f64,
    pub cache_read_usd_per_million: Option<f64>,
    pub cache_write_usd_per_million: Option<f64>,
}

impl ModelPrice {
    fn estimate_usd(
        &self,
        input: u64,
        output: u64,
        cache_read: Option<u64>,
        cache_write: Option<u64>,
    ) -> Option<f64> {
        fn bucket(count: Option<u64>, rate: Option<f64>) -> Option<(u64, f64)> {
            match (count, rate) {
                // With neither a count nor a separate rate, ordinary input pricing applies.
                (Some(0), _) | (None, None) => Some((0, 0.0)),
                (Some(count), Some(rate)) => Some((count, rate)),
                _ => None,
            }
        }
        let (read, read_rate) = bucket(cache_read, self.cache_read_usd_per_million)?;
        let (write, write_rate) = bucket(cache_write, self.cache_write_usd_per_million)?;
        let uncached = input.checked_sub(read)?.checked_sub(write)?;
        let charges = [
            (uncached, self.input_usd_per_million),
            (output, self.output_usd_per_million),
            (read, read_rate),
            (write, write_rate),
        ];
        // Scale once so rounding a per-token price cannot push an exact quote over budget.
        let subtotal: f64 = charges.iter().map(|&(n, rate)| n as f64 * rate).sum();
        let cost = if subtotal.is_finite() {
            subtotal / 1_000_000.0
        } else {
            // An intermediate product can overflow even when the USD total fits.
            charges
                .iter()
                .map(|&(n, rate)| n as f64 * (rate / 1_000_000.0))
                .sum()
        };
        if cost == 0.0 && subtotal > 0.0 {
            return None;
        }
        cost.is_finite().then_some(cost)
    }
}

fn validate_price(price: &ModelPrice) -> Result<(), &'static str> {
    let identity = &price.identity;
    if [
        &identity.provider_id,
        &identity.endpoint_id,
        &identity.model_id,
    ]
    .iter()
    .any(|id| id.trim().is_empty())
    {
        return Err("price identity must have a provider, endpoint and model");
    }
    if [
        Some(price.input_usd_per_million),
        Some(price.output_usd_per_million),
        price.cache_read_usd_per_million,
        price.cache_write_usd_per_million,
    ]
    .into_iter()
    .flatten()
    .any(|rate| !rate.is_finite() || rate < 0.0)
    {
        return Err("price rates must be finite and nonnegative");
    }
    Ok(())
}

fn price_index(
    prices: &[ModelPrice],
) -> Result<BTreeMap<ModelIdentity, &ModelPrice>, &'static str> {
    let mut index = BTreeMap::new();
    for price in prices {
        validate_price(price)?;
        if index.insert(price.identity.clone(), price).is_some() {
            return Err("duplicate price identity");
        }
    }
    Ok(index)
}

/// Quote only registered profiles. The caller supplies a cold-cache token
/// estimate and a USD budget. No provider is contacted and no profile is changed.
pub fn route_with_cold_cache_quote(
    registry: &ModelRegistry,
    profiles: &[ModelRouteProfile],
    request: &RouteRequest,
    prices: &[ModelPrice],
    input_tokens: u64,
    output_tokens: u64,
) -> Result<RouteDecision, Box<dyn std::error::Error>> {
    let prices = price_index(prices)?;
    let mut quoted = Vec::new();
    for profile in profiles {
        let model = registry
            .model(&profile.model_id)
            .ok_or("unknown model profile")?;
        let identity = ModelIdentity {
            provider_id: model.provider_id.clone(),
            endpoint_id: model.endpoint_id.clone(),
            model_id: model.model_id.clone(),
        };
        let Some(price) = prices.get(&identity) else {
            continue;
        };
        let cost = price
            .estimate_usd(input_tokens, output_tokens, Some(0), Some(0))
            .ok_or("invalid cold-cache estimate")?;
        // Bound both penalties before passing them to the existing i64 scorer.
        if cost > 1e12 || profile.estimated_latency_ms > 1_000_000_000_000 {
            return Err("quote outside supported scoring range".into());
        }
        let mut candidate = profile.clone();
        candidate.estimated_cost = cost;
        quoted.push(candidate);
    }
    Ok(ModelRouter::new(registry, quoted)?.route(request)?)
}

/// Only calls with reported cache writes and a consistent inclusive input count.
#[derive(Default, Serialize)]
pub struct CacheWriteTotals {
    pub measured_calls: u64,
    pub write_calls: u64,
    pub write_tokens: u128,
    pub input_tokens: u128,
}

#[derive(Default, Serialize)]
pub struct ReasoningTotals {
    pub measured_calls: u64,
    pub reasoning_tokens: u128,
    pub output_tokens: u128,
}

#[derive(Default, Serialize)]
pub struct TokenTotals {
    pub measured_calls: u64,
    pub input_tokens: u128,
    pub output_tokens: u128,
}

#[derive(Default, Serialize)]
pub struct UsageTotals {
    pub successful_calls: u64,
    pub failed_calls: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens: Option<TokenTotals>,
    #[serde(skip_serializing_if = "is_zero")]
    pub token_conflict_calls: u64,
    pub cache_measured_calls: u64,
    pub cache_hit_calls: u64,
    pub cache_read_tokens: u128,
    pub input_tokens_in_cache_sample: u128,
    pub cache_hit_rate_by_call: Option<f64>,
    pub cache_hit_rate_by_input_token: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_writes: Option<CacheWriteTotals>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ReasoningTotals>,
    pub priced_calls: u64,
    pub estimated_usd: Option<f64>,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

pub fn usage_by_model(
    calls: &[ModelCallRecord],
    failures: &[ModelCallFailureRecord],
    prices: &[ModelPrice],
) -> Result<Vec<(ModelIdentity, UsageTotals)>, &'static str> {
    let prices = price_index(prices)?;
    aggregate_usage(
        calls,
        failures,
        |_, identity| identity,
        |_, identity| Ok(prices.get(identity).copied()),
    )
}

/// Apply caller-supplied historical rates by model_call_id. Missing snapshots
/// leave the call unpriced, even if another call used the same model.
pub fn usage_with_call_prices(
    calls: &[ModelCallRecord],
    failures: &[ModelCallFailureRecord],
    prices: &BTreeMap<String, ModelPrice>,
) -> Result<Vec<(ModelIdentity, UsageTotals)>, &'static str> {
    historical_usage(calls, failures, prices, |_, identity| identity)
}

pub struct TaskUsage {
    pub usage: UsageTotals,
    pub models: Vec<(ModelIdentity, UsageTotals)>,
}

/// Group recorded calls, not accepted deliveries. Duplicate IDs are global.
pub fn usage_by_task(
    calls: &[ModelCallRecord],
    failures: &[ModelCallFailureRecord],
    prices: &BTreeMap<String, ModelPrice>,
) -> Result<BTreeMap<String, TaskUsage>, &'static str> {
    let groups = historical_usage(calls, failures, prices, |task, model| {
        (task.to_owned(), model)
    })?;
    let mut tasks = BTreeMap::new();
    for ((task, model), row) in groups {
        let report = tasks.entry(task).or_insert_with(|| TaskUsage {
            usage: UsageTotals::default(),
            models: Vec::new(),
        });
        let total = &mut report.usage;
        total.successful_calls += row.successful_calls;
        total.failed_calls += row.failed_calls;
        total.token_conflict_calls += row.token_conflict_calls;
        if let Some(sample) = &row.tokens {
            let tokens = total.tokens.get_or_insert_default();
            tokens.measured_calls += sample.measured_calls;
            tokens.input_tokens += sample.input_tokens;
            tokens.output_tokens += sample.output_tokens;
        }
        total.cache_measured_calls += row.cache_measured_calls;
        total.cache_hit_calls += row.cache_hit_calls;
        total.cache_read_tokens += row.cache_read_tokens;
        total.input_tokens_in_cache_sample += row.input_tokens_in_cache_sample;
        if let Some(sample) = &row.cache_writes {
            let writes = total.cache_writes.get_or_insert_default();
            writes.measured_calls += sample.measured_calls;
            writes.write_calls += sample.write_calls;
            writes.write_tokens += sample.write_tokens;
            writes.input_tokens += sample.input_tokens;
        }
        if let Some(sample) = &row.reasoning {
            let reasoning = total.reasoning.get_or_insert_default();
            reasoning.measured_calls += sample.measured_calls;
            reasoning.reasoning_tokens += sample.reasoning_tokens;
            reasoning.output_tokens += sample.output_tokens;
        }
        if let Some(cost) = row.estimated_usd {
            total.add_cost(cost, row.priced_calls)?;
        }
        report.models.push((model, row));
    }
    for report in tasks.values_mut() {
        report.usage.finish_rates();
    }
    Ok(tasks)
}

fn historical_usage<K: Ord>(
    calls: &[ModelCallRecord],
    failures: &[ModelCallFailureRecord],
    prices: &BTreeMap<String, ModelPrice>,
    group_key: impl Fn(&str, ModelIdentity) -> K,
) -> Result<Vec<(K, UsageTotals)>, &'static str> {
    for price in prices.values() {
        validate_price(price)?;
    }
    aggregate_usage(calls, failures, group_key, |id, identity| {
        let Some(price) = prices.get(id) else {
            return Ok(None);
        };
        if &price.identity != identity {
            return Err("call price does not match recorded model identity");
        }
        Ok(Some(price))
    })
}

fn aggregate_usage<'a, K: Ord>(
    calls: &[ModelCallRecord],
    failures: &[ModelCallFailureRecord],
    group_key: impl Fn(&str, ModelIdentity) -> K,
    lookup: impl Fn(&str, &ModelIdentity) -> Result<Option<&'a ModelPrice>, &'static str>,
) -> Result<Vec<(K, UsageTotals)>, &'static str> {
    let mut groups = BTreeMap::<_, UsageTotals>::new();
    let mut observed_ids = BTreeSet::new();
    let success = calls.iter().map(|call| {
        (
            &call.task_run_id,
            &call.model_call_id,
            &call.provider_id,
            &call.endpoint_id,
            &call.model_id,
            call.input_tokens,
            call.output_tokens,
            call.reported_total_tokens,
            call.cache_read_tokens,
            call.cache_write_tokens,
            call.reasoning_tokens,
            true,
        )
    });
    let failures = failures.iter().map(|call| {
        (
            &call.task_run_id,
            &call.model_call_id,
            &call.provider_id,
            &call.endpoint_id,
            &call.model_id,
            call.input_tokens,
            call.output_tokens,
            call.reported_total_tokens,
            call.cache_read_tokens,
            call.cache_write_tokens,
            call.reasoning_tokens,
            false,
        )
    });
    for (
        task,
        id,
        provider,
        endpoint,
        model,
        input,
        output,
        total,
        read,
        write,
        reasoning,
        success,
    ) in success.chain(failures)
    {
        if !observed_ids.insert(id) {
            return Err("duplicate model call ID in usage history");
        }
        let identity = ModelIdentity {
            provider_id: provider.clone(),
            endpoint_id: endpoint.clone(),
            model_id: model.clone(),
        };
        let price = lookup(id, &identity)?;
        let group = groups.entry(group_key(task, identity)).or_default();
        if success {
            group.successful_calls += 1;
        } else {
            group.failed_calls += 1;
        }
        let usage = ProviderUsage {
            prompt_tokens: input,
            completion_tokens: output,
            total_tokens: total,
            reasoning_tokens: reasoning,
            cache_read_tokens: read,
            cache_write_tokens: write,
        };
        if usage.has_token_conflict() {
            group.token_conflict_calls += 1;
            continue;
        }
        // Use one cohort for both directions, independent of cache and price availability.
        if let (Some(input), Some(output)) = (input, output) {
            let tokens = group.tokens.get_or_insert_default();
            tokens.measured_calls += 1;
            tokens.input_tokens += u128::from(input);
            tokens.output_tokens += u128::from(output);
        }
        if let (Some(count), Some(output)) = (reasoning, output) {
            if count <= output {
                let sample = group.reasoning.get_or_insert_default();
                sample.measured_calls += 1;
                sample.reasoning_tokens += u128::from(count);
                sample.output_tokens += u128::from(output);
            }
        }
        if let Some(input) = input {
            // Check the known components together without inferring a missing measurement.
            let known =
                u128::from(read.unwrap_or_default()) + u128::from(write.unwrap_or_default());
            if known > u128::from(input) {
                continue;
            }
            if let Some(read) = read {
                group.cache_measured_calls += 1;
                group.cache_hit_calls += u64::from(read > 0);
                group.cache_read_tokens += u128::from(read);
                group.input_tokens_in_cache_sample += u128::from(input);
            }
            if let Some(write) = write {
                let writes = group.cache_writes.get_or_insert_default();
                writes.measured_calls += 1;
                writes.write_calls += u64::from(write > 0);
                writes.write_tokens += u128::from(write);
                writes.input_tokens += u128::from(input);
            }
        }
        if let (Some(price), Some(input), Some(output)) = (price, input, output) {
            if let Some(cost) = price.estimate_usd(input, output, read, write) {
                group.add_cost(cost, 1)?;
            }
        }
    }
    for group in groups.values_mut() {
        group.finish_rates();
    }
    Ok(groups.into_iter().collect())
}

impl UsageTotals {
    fn add_cost(&mut self, cost: f64, count: u64) -> Result<(), &'static str> {
        let total = self.estimated_usd.unwrap_or_default() + cost;
        if !total.is_finite() {
            return Err("aggregate estimated cost overflow");
        }
        self.priced_calls += count;
        self.estimated_usd = Some(total);
        Ok(())
    }

    fn finish_rates(&mut self) {
        if self.cache_measured_calls > 0 {
            self.cache_hit_rate_by_call =
                Some(self.cache_hit_calls as f64 / self.cache_measured_calls as f64);
        }
        if self.input_tokens_in_cache_sample > 0 {
            self.cache_hit_rate_by_input_token =
                Some(self.cache_read_tokens as f64 / self.input_tokens_in_cache_sample as f64);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity() -> ModelIdentity {
        ModelIdentity {
            provider_id: "relay-a".into(),
            endpoint_id: "relay-a-chat".into(),
            model_id: "local/sonnet".into(),
        }
    }

    #[test]
    fn relay_quote_respects_binding_price_privacy_and_budget() {
        use crate::model_registry::{EndpointProfile, ModelProfile, ProviderProfile};
        use crate::model_router::{PrivacyRequirement, RiskLevel};
        let mut registry = ModelRegistry::default();
        let mut profiles = Vec::new();
        let mut prices = Vec::new();
        for (relay, rate) in [("a", 9.0), ("b", 3.0)] {
            registry
                .register_provider(ProviderProfile::new(relay, relay, None).unwrap())
                .unwrap();
            registry
                .register_endpoint(
                    EndpointProfile::new(relay, relay, "local://fixture", "fixture").unwrap(),
                )
                .unwrap();
            registry
                .register_model(
                    ModelProfile::new(relay, relay, relay, "shared-model", vec!["text".into()])
                        .unwrap(),
                )
                .unwrap();
            profiles.push(ModelRouteProfile {
                model_id: relay.into(),
                supported_task_types: vec![],
                supported_agent_roles: vec![],
                max_risk_level: RiskLevel::High,
                privacy_clearance: PrivacyRequirement::Internal,
                estimated_cost: 0.0,
                estimated_latency_ms: 10,
                quality_score: 80,
                reliability_score: 80,
                preferred_for_high_risk: false,
                fallback_priority: 0,
            });
            prices.push(ModelPrice {
                identity: ModelIdentity {
                    provider_id: relay.into(),
                    endpoint_id: relay.into(),
                    model_id: relay.into(),
                },
                input_usd_per_million: rate,
                output_usd_per_million: 10.0,
                cache_read_usd_per_million: Some(0.1),
                cache_write_usd_per_million: None,
            });
        }
        let mut request = RouteRequest {
            task_id: "task".into(),
            task_type: "review".into(),
            agent_role: "reviewer".into(),
            risk_level: RiskLevel::Low,
            required_capabilities: vec!["text".into()],
            privacy_requirement: PrivacyRequirement::Internal,
            budget_limit: None,
            latency_target_ms: None,
            prompt_profile_id: "review".into(),
            prompt_profile_version: "1".into(),
        };
        let quote = |req: &RouteRequest, rates: &[ModelPrice]| {
            route_with_cold_cache_quote(&registry, &profiles, req, rates, 100_000, 0)
        };
        let result = quote(&request, &prices).unwrap();
        assert_eq!(result.selected_provider, "b");
        assert!((result.cost_estimate.unwrap() - 0.3).abs() < 1e-12);
        assert_eq!(profiles[1].estimated_cost, 0.0);
        let mut bounded = request.clone();
        bounded.budget_limit = Some(1.9);
        prices[0].input_usd_per_million = 19.0;
        let exact = quote(&bounded, &prices[..1]).unwrap();
        assert_eq!(exact.cost_estimate, Some(1.9));
        bounded.budget_limit = Some(f64::from_bits(1.9_f64.to_bits() - 1));
        assert!(quote(&bounded, &prices[..1]).is_err());
        bounded.budget_limit = Some(0.0);
        assert!(quote(&bounded, &prices[..1]).is_err());
        let empty = route_with_cold_cache_quote(&registry, &profiles, &bounded, &prices, 0, 0);
        assert_eq!(empty.unwrap().cost_estimate, Some(0.0));
        prices[0].input_usd_per_million = 9.0;
        prices[1].identity.endpoint_id = "mismatch".into();
        let result = quote(&request, &prices).unwrap();
        assert_eq!(result.selected_provider, "a");
        assert!(result.fallback_chain.is_empty());
        request.budget_limit = Some(0.4);
        assert!(quote(&request, &prices).is_err());
        request.budget_limit = None;
        request.privacy_requirement = PrivacyRequirement::Restricted;
        assert!(quote(&request, &prices).is_err());
        prices[0].input_usd_per_million = -1.0;
        assert!(price_index(&prices).is_err());
    }

    #[test]
    fn price_uses_uncached_input_and_separate_cache_rates() {
        let price = ModelPrice {
            identity: identity(),
            input_usd_per_million: 10.0,
            output_usd_per_million: 20.0,
            cache_read_usd_per_million: Some(1.0),
            cache_write_usd_per_million: Some(5.0),
        };
        let cost = price.estimate_usd(1_000_000, 100_000, Some(400_000), Some(100_000));
        assert!((cost.unwrap() - 7.9).abs() < 1e-12);
    }

    #[test]
    fn unknown_cache_price_does_not_fabricate_a_total() {
        let price = ModelPrice {
            identity: identity(),
            input_usd_per_million: 10.0,
            output_usd_per_million: 20.0,
            cache_read_usd_per_million: None,
            cache_write_usd_per_million: Some(5.0),
        };
        assert_eq!(price.estimate_usd(10, 20, Some(1), Some(0)), None);
        let cost = price.estimate_usd(10, 20, Some(0), Some(0)).unwrap();
        assert!((cost - 0.0005).abs() < 1e-12);
    }

    #[test]
    fn missing_counts_require_missing_rates_and_zero_counts_are_known() {
        let mut price = ModelPrice {
            identity: identity(),
            input_usd_per_million: 2.0,
            output_usd_per_million: 3.0,
            cache_read_usd_per_million: None,
            cache_write_usd_per_million: None,
        };
        assert_eq!(price.estimate_usd(1_000_000, 0, None, None), Some(2.0));
        assert_eq!(price.estimate_usd(1, 0, None, Some(1)), None);
        price.cache_write_usd_per_million = Some(0.0);
        assert_eq!(price.estimate_usd(1, 0, None, None), None);
        assert_eq!(price.estimate_usd(1, 0, None, Some(1)), Some(0.0));
        price.cache_read_usd_per_million = Some(0.0);
        assert_eq!(price.estimate_usd(1, 0, None, Some(0)), None);
        assert_eq!(price.estimate_usd(0, 0, Some(0), Some(0)), Some(0.0));
    }

    #[test]
    fn scaling_preserves_representable_charges_and_never_quotes_underflow_as_free() {
        let mut price = ModelPrice {
            identity: identity(),
            input_usd_per_million: f64::from_bits(1),
            output_usd_per_million: 0.0,
            cache_read_usd_per_million: None,
            cache_write_usd_per_million: None,
        };
        assert_eq!(price.estimate_usd(1, 0, None, None), None);
        assert_eq!(
            price.estimate_usd(1_000_000, 0, None, None),
            Some(f64::from_bits(1))
        );
        price.input_usd_per_million = 1e308;
        assert!(price.estimate_usd(10, 0, None, None).unwrap().is_finite());
        assert_eq!(price.estimate_usd(u64::MAX, 0, None, None), None);
    }

    #[test]
    fn cache_components_cannot_exceed_inclusive_input() {
        let price = ModelPrice {
            identity: identity(),
            input_usd_per_million: 10.0,
            output_usd_per_million: 20.0,
            cache_read_usd_per_million: Some(1.0),
            cache_write_usd_per_million: Some(1.0),
        };
        assert_eq!(price.estimate_usd(10, 20, Some(8), Some(3)), None);
    }
}
