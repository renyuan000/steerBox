use super::{BTreeMap, EventEnvelope, ModelCallFailureRecord, ModelCallRecord};

#[derive(Clone, Copy, Default)]
pub(super) struct Charges {
    pub total: usize,
    pub without_start: usize,
    pub without_settlement: usize,
    pub without_evidence: usize,
    pub conflict: bool,
    limit: Option<u64>,
    spent: u64,
}

impl Charges {
    // Missing usage requires review via the replayed budget, but does not prove exhaustion.
    fn add_usage(&mut self, input: Option<u64>, output: Option<u64>) {
        self.spent = self
            .spent
            .saturating_add(input.unwrap_or_default())
            .saturating_add(output.unwrap_or_default());
    }

    fn exhausted(&self) -> bool {
        self.limit.is_some_and(|limit| self.spent >= limit)
    }
}

struct Charge<'a> {
    event: &'a EventEnvelope,
    start_position: Option<usize>,
    settled: bool,
}

// Count local charges only. A repair can inherit tokens from a prior run.
pub(super) fn index<'a>(
    events: &'a [EventEnvelope],
    calls: Option<&[ModelCallRecord]>,
    failures: Option<&[ModelCallFailureRecord]>,
) -> BTreeMap<&'a str, Charges> {
    let mut usage = BTreeMap::new();
    if let (Some(calls), Some(failures)) = (calls, failures) {
        for (task, id, input, output) in calls
            .iter()
            .map(|c| {
                (
                    c.task_run_id.as_str(),
                    c.model_call_id.as_str(),
                    c.input_tokens,
                    c.output_tokens,
                )
            })
            .chain(failures.iter().map(|c| {
                (
                    c.task_run_id.as_str(),
                    c.model_call_id.as_str(),
                    c.input_tokens,
                    c.output_tokens,
                )
            }))
        {
            usage
                .entry((task, id))
                .and_modify(|row| *row = None)
                .or_insert(Some((input, output)));
        }
    }
    let mut totals = BTreeMap::<_, Charges>::new();
    let mut charges = BTreeMap::new();
    let mut attempt_bindings = BTreeMap::new();
    for event in events {
        let Some(task) = event.task_run_id.as_deref() else {
            continue;
        };
        if event.event_type == "task_run_started" {
            let row = totals.entry(task).or_default();
            row.limit = event.payload["reported_token_limit"].as_u64();
            if let Some(usage) = event.payload["repair"].get("usage") {
                row.add_usage(
                    usage["input_tokens"].as_u64(),
                    usage["output_tokens"].as_u64(),
                );
            }
            continue;
        }
        if event.event_type == "attempt_started" {
            if let Some(attempt) = event.attempt_id.as_deref() {
                attempt_bindings.insert((task, attempt), &event.payload);
            }
            continue;
        }
        if !matches!(
            event.event_type.as_str(),
            "task_run_model_step_consumed" | "model_call_started" | "task_run_model_settled"
        ) {
            continue;
        }
        let row = totals.entry(task).or_default();
        let Some(id) = event.payload["model_call_id"].as_str() else {
            row.conflict = true;
            continue;
        };
        let key = (task, id);
        if event.event_type == "task_run_model_step_consumed" {
            row.total += 1;
            match usage.get(&key) {
                None => row.without_evidence += 1,
                Some(None) => row.conflict = true,
                Some(Some(_)) => {}
            }
            row.without_start += 1;
            row.without_settlement += 1;
            let charge = Charge {
                event,
                start_position: None,
                settled: false,
            };
            row.conflict |= charges.insert(key, charge).is_some();
            continue;
        }
        let Some(charge) = charges.get_mut(&key) else {
            row.conflict = true;
            continue;
        };
        if !super::reconcile::same_call_context(event, charge.event) {
            row.conflict = true;
            continue;
        }
        if event.event_type == "model_call_started" {
            if charge.start_position.is_some() || charge.settled {
                row.conflict = true;
                continue;
            }
            let limit = &event.payload["reported_token_limit"];
            row.conflict |= limit.as_u64() != row.limit || (!limit.is_null() && !limit.is_u64());
            row.conflict |= row.exhausted();
            // Later steps in the same attempt may resolve a different prompt pack.
            if let Some(binding) = event
                .attempt_id
                .as_deref()
                .and_then(|attempt| attempt_bindings.remove(&(task, attempt)))
            {
                for field in ["route_decision_id", "resolved_prompt_pack_id"] {
                    row.conflict |= binding[field]
                        .as_str()
                        .is_some_and(|id| event.payload[field] != id);
                }
            }
            charge.start_position = Some(row.total - row.without_start);
            row.without_start -= 1;
        } else {
            if charge.settled {
                row.conflict = true;
                continue;
            }
            charge.settled = true;
            // Settlement order follows local starts, excluding inherited usage.
            row.conflict |= charge.start_position != Some(row.total - row.without_settlement);
            row.without_settlement -= 1;
            let reported = (
                event.payload["input_tokens"].as_u64(),
                event.payload["output_tokens"].as_u64(),
            );
            row.conflict |= matches!(usage.get(&key), Some(Some(actual)) if *actual != reported);
            row.add_usage(reported.0, reported.1);
            // A late settlement may overshoot only if no later call has started.
            let started = row.total - row.without_start;
            let settled = row.total - row.without_settlement;
            row.conflict |= started > settled && row.exhausted();
        }
    }
    totals
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_declared_bindings_constrain_the_first_start_of_each_attempt() {
        let mut events = Vec::new();
        for attempt in ["initial", "retry"] {
            for kind in [
                "attempt_started",
                "task_run_model_step_consumed",
                "model_call_started",
            ] {
                let payload = match (kind, attempt) {
                    ("attempt_started", "initial") => json!({"reason":"initial"}),
                    ("attempt_started", _) => json!({"route_decision_id":"route"}),
                    ("model_call_started", _) => json!({
                        "model_call_id":attempt, "route_decision_id":"route",
                        "resolved_prompt_pack_id":"pack"
                    }),
                    _ => json!({"model_call_id":attempt}),
                };
                let mut event = EventEnvelope::new(
                    "task_run",
                    format!("{attempt}:{kind}"),
                    kind,
                    "task",
                    "correlation",
                    payload,
                )
                .unwrap();
                event.task_run_id = Some("task".into());
                event.attempt_id = Some(attempt.into());
                events.push(event);
            }
        }
        assert!(!index(&events, None, None)["task"].conflict);
        events.last_mut().unwrap().payload["route_decision_id"] = json!("other");
        assert!(index(&events, None, None)["task"].conflict);
    }

    #[test]
    fn local_settlements_must_follow_start_order_within_each_task() {
        let event = |task: &str, kind: &str, id: &str| {
            let mut row = EventEnvelope::new(
                "task_run",
                format!("{task}:{kind}:{id}"),
                kind,
                task,
                "correlation",
                json!({"model_call_id":id, "reported_token_limit":20}),
            )
            .unwrap();
            row.task_run_id = Some(task.into());
            row
        };
        let mut events = [
            event("task", "task_run_started", "task"),
            event("other", "task_run_started", "other"),
            event("task", "task_run_model_step_consumed", "a"),
            event("task", "model_call_started", "a"),
            event("other", "task_run_model_step_consumed", "c"),
            event("other", "model_call_started", "c"),
            event("task", "task_run_model_step_consumed", "b"),
            event("task", "model_call_started", "b"),
            event("other", "task_run_model_settled", "c"),
            event("task", "task_run_model_settled", "a"),
            event("task", "task_run_model_settled", "b"),
        ];
        let ordered = index(&events, None, None);
        assert!(!ordered["task"].conflict && !ordered["other"].conflict);
        let mut overflow = events.clone();
        overflow[9].payload["input_tokens"] = json!(u64::MAX);
        overflow[9].payload["output_tokens"] = json!(1);
        assert!(index(&overflow[..10], None, None)["task"].conflict);
        events.swap(9, 10);
        let reversed = index(&events, None, None);
        assert!(reversed["task"].conflict);
        assert_eq!(reversed["task"].without_settlement, 0);
        assert!(!reversed["other"].conflict);
    }
}
