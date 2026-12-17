use super::{read_strict_jsonl, safe_id, BillObject, TaskReport};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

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
    deliveries: usize,
    accepted: usize,
    failed: usize,
    cancelled: usize,
    pending: usize,
    complete_usd_nanos: Option<u64>,
    per_accepted_delivery: Option<CostRatio>,
}

// Preserve fractions of a nanodollar without floating-point conversion.
#[derive(Serialize)]
struct CostRatio {
    usd_nanos: u64,
    divisor: usize,
}

pub(super) fn report<'a>(path: &str, tasks: &'a [TaskReport]) -> Result<Report<'a>, &'static str> {
    let rows: Vec<BillObject<Delivery>> =
        read_strict_jsonl(path).map_err(|_| "invalid delivery history")?;
    if rows.is_empty() {
        return Err("delivery history has no records");
    }

    // Billing already includes all attempts, including unsuccessful calls.
    // Model rows are breakdowns of the same charges.
    let mut remaining = BTreeSet::new();
    let mut total = 0_u64;
    let mut complete = true;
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
        if !remaining.insert(id) {
            return Err("duplicate task in delivery report");
        }
        match task
            .billing
            .as_ref()
            .and_then(|bill| bill.complete_usd_nanos)
        {
            Some(amount) => total = total.checked_add(amount).ok_or("delivery cost overflow")?,
            None => complete = false,
        }
    }

    let mut cost = DeliveryCost {
        outcome_source: "external",
        deliveries: rows.len(),
        accepted: 0,
        failed: 0,
        cancelled: 0,
        pending: 0,
        complete_usd_nanos: complete.then_some(total),
        per_accepted_delivery: None,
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
            || row
                .task_run_ids
                .iter()
                .any(|id| !remaining.remove(id.as_str()))
        {
            return Err("invalid or conflicting delivery record");
        }
        match row.outcome.as_str() {
            "accepted" => cost.accepted += 1,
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
