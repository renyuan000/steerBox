use super::{read_strict_jsonl, safe_id, BillObject, TaskReport};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Delivery {
    schema_version: u32,
    delivery_id: String,
    task_run_ids: Vec<String>,
    outcome: String,
    evidence_ref: String,
}

#[derive(Serialize)]
pub(super) struct Report<'a> {
    tasks: &'a [TaskReport],
    delivery_cost: DeliveryCost,
    delivery_tokens: DeliveryTokens,
}

#[derive(Serialize)]
struct AcceptedDeliveryCost {
    task_run_count: usize,
    complete_usd_nanos: Option<u64>,
}

#[derive(Default, Serialize)]
struct DeliveryTokens {
    recorded_calls: u64,
    measured_calls: u64,
    complete: bool,
    input_tokens: Option<u128>,
    output_tokens: Option<u128>,
    per_accepted_delivery: Option<TokenRatio>,
}

#[derive(Serialize)]
struct TokenRatio {
    input_tokens: u128,
    output_tokens: u128,
    divisor: usize,
}

#[derive(Serialize)]
struct DeliveryCost {
    outcome_source: &'static str,
    cost_basis: Option<&'static str>,
    deliveries: usize,
    accepted: usize,
    failed: usize,
    cancelled: usize,
    pending: usize,
    complete_usd_nanos: Option<u64>,
    per_accepted_delivery: Option<CostRatio>,
    accepted_delivery_costs: Vec<AcceptedDeliveryCost>,
}

// Preserve fractions of a nanodollar without floating-point conversion.
#[derive(Serialize)]
struct CostRatio {
    usd_nanos: u64,
    divisor: usize,
}

pub(super) fn report<'a>(
    path: &str,
    tasks: &'a [TaskReport],
    has_bills: bool,
) -> Result<Report<'a>, &'static str> {
    let rows: Vec<BillObject<Delivery>> =
        read_strict_jsonl(path).map_err(|_| "invalid delivery history")?;
    if rows.is_empty() {
        return Err("delivery history has no records");
    }

    // Billing already includes all attempts, including unsuccessful calls.
    // Model rows are breakdowns of the same charges.
    let mut remaining = BTreeMap::new();
    let mut total = 0_u64;
    let mut complete = has_bills;
    let mut tokens = DeliveryTokens::default();
    let mut events_complete = true;
    for task in tasks {
        let Some(id) = task.task_run_id.as_deref() else {
            complete = false;
            events_complete = false;
            continue;
        };
        events_complete &= task
            .coverage
            .as_ref()
            .is_some_and(super::Coverage::complete);
        tokens.recorded_calls += task.usage.successful_calls + task.usage.failed_calls;
        if let Some(sample) = &task.usage.tokens {
            tokens.measured_calls += sample.measured_calls;
            *tokens.input_tokens.get_or_insert(0) += sample.input_tokens;
            *tokens.output_tokens.get_or_insert(0) += sample.output_tokens;
        }
        let task_cost = task
            .billing
            .as_ref()
            .and_then(|bill| bill.complete_usd_nanos);
        if remaining.insert(id, task_cost).is_some() {
            return Err("duplicate task in delivery report");
        }
        match task_cost {
            Some(amount) => total = total.checked_add(amount).ok_or("delivery cost overflow")?,
            None => complete = false,
        }
    }

    let mut cost = DeliveryCost {
        outcome_source: "external",
        cost_basis: has_bills.then_some("submitted_model_call_bills"),
        deliveries: rows.len(),
        accepted: 0,
        failed: 0,
        cancelled: 0,
        pending: 0,
        complete_usd_nanos: complete.then_some(total),
        per_accepted_delivery: None,
        accepted_delivery_costs: Vec::new(),
    };
    let mut deliveries = BTreeSet::new();
    let mut evidence = BTreeSet::new();
    for BillObject(row) in rows {
        if row.schema_version != 1
            || !safe_id(&row.delivery_id, false)
            || !safe_id(&row.evidence_ref, false)
            || !deliveries.insert(row.delivery_id)
            || !evidence.insert(row.evidence_ref)
            || row.task_run_ids.is_empty()
        {
            return Err("invalid or conflicting delivery record");
        }
        let mut amount = Some(0_u64);
        for id in &row.task_run_ids {
            let task_cost = remaining
                .remove(id.as_str())
                .ok_or("invalid or conflicting delivery record")?;
            amount = match (amount, task_cost) {
                (Some(sum), Some(charge)) => {
                    Some(sum.checked_add(charge).ok_or("delivery cost overflow")?)
                }
                _ => None,
            };
        }
        match row.outcome.as_str() {
            "accepted" => {
                cost.accepted += 1;
                cost.accepted_delivery_costs.push(AcceptedDeliveryCost {
                    task_run_count: row.task_run_ids.len(),
                    complete_usd_nanos: amount,
                });
            }
            "failed" => cost.failed += 1,
            "cancelled" => cost.cancelled += 1,
            "pending" => cost.pending += 1,
            _ => return Err("invalid delivery outcome"),
        }
    }
    if !remaining.is_empty() {
        return Err("delivery history omits recorded tasks");
    }
    if complete && cost.accepted > 0 && cost.pending == 0 {
        cost.per_accepted_delivery = Some(CostRatio {
            usd_nanos: total,
            divisor: cost.accepted,
        });
    }
    tokens.complete = events_complete
        && tokens.measured_calls > 0
        && tokens.measured_calls == tokens.recorded_calls;
    if tokens.complete && cost.accepted > 0 && cost.pending == 0 {
        tokens.per_accepted_delivery = Some(TokenRatio {
            input_tokens: tokens.input_tokens.ok_or("missing measured input")?,
            output_tokens: tokens.output_tokens.ok_or("missing measured output")?,
            divisor: cost.accepted,
        });
    }
    Ok(Report {
        tasks,
        delivery_cost: cost,
        delivery_tokens: tokens,
    })
}
