//! Read-only reconciliation of resolved call events and both call journals.
use crate::profile_cli::{private_fields, safe_id};
use serde::Serialize;
use std::collections::BTreeMap;
use std::error::Error;
use steerbox::audit_store::read_jsonl;
use steerbox::domain::EventEnvelope;
use steerbox::model_call_store::ModelCallStore;
use steerbox::model_contracts::{ModelCallFailureRecord, ModelCallRecord};
use steerbox::runtime_config::RuntimeConfig;

const CONFLICT: &str = "duplicate or conflicting model call evidence";

#[derive(Default, Serialize)]
pub(super) struct Coverage {
    resolved_started_calls: usize,
    matched_success_calls: usize,
    matched_failure_calls: usize,
    started_without_record: usize,
    record_without_start: usize,
    started_without_model_terminal: usize,
    terminal_without_start: usize,
    audit_write_failures: usize,
    unclassified_legacy_events: usize,
}

impl Coverage {
    pub(super) fn complete(&self) -> bool {
        self.resolved_started_calls > 0
            && self.started_without_record == 0
            && self.record_without_start == 0
            && self.started_without_model_terminal == 0
            && self.terminal_without_start == 0
            && self.audit_write_failures == 0
            && self.unclassified_legacy_events == 0
    }
}

#[derive(Serialize)]
struct TaskCoverage<'a> {
    task_run_id: Option<&'a str>,
    coverage: Coverage,
}

#[derive(Default)]
struct Evidence<'a> {
    start: Option<&'a EventEnvelope>,
    terminal: Option<&'a EventEnvelope>,
}

fn step(event: &EventEnvelope) -> Option<&str> {
    let suffix = match event.event_type.as_str() {
        "model_call_started" => ":model_started",
        "model_call_completed" => ":model_completed",
        "model_call_failed" if event.payload["audit_failure"] == true => ":audit_failed",
        "model_call_failed" => ":model_failed",
        _ => return None,
    };
    event
        .event_id
        .strip_suffix(suffix)
        .filter(|id| !id.is_empty())
}

fn event_key(event: &EventEnvelope) -> Result<Option<String>, &'static str> {
    if let Some(id) = event.payload.get("model_call_id") {
        return id
            .as_str()
            .filter(|id| !id.trim().is_empty())
            .map(|id| Some(id.to_owned()))
            .ok_or(CONFLICT);
    }
    Ok(step(event)
        .zip(event.loop_run_id.as_deref())
        .map(|(step, run)| format!("call-{run}-{step}")))
}

pub(super) fn reconcile<'a>(
    events: &'a [EventEnvelope],
    successes: &'a [ModelCallRecord],
    failures: &'a [ModelCallFailureRecord],
    by_task: bool,
) -> Result<BTreeMap<Option<&'a str>, Coverage>, &'static str> {
    // Group only counters. Call identities must remain unique across tasks.
    let group = |id: Option<&'a str>| id.filter(|s| by_task && !s.trim().is_empty());
    let mut reports = BTreeMap::<_, Coverage>::new();
    let mut evidence = BTreeMap::<String, Evidence>::new();
    for event in events {
        let kind = event.event_type.as_str();
        if !matches!(
            kind,
            "model_call_started" | "model_call_failed" | "model_call_completed"
        ) {
            continue;
        }
        let report = reports
            .entry(group(event.task_run_id.as_deref()))
            .or_default();
        let Some(key) = event_key(event)? else {
            report.unclassified_legacy_events += 1;
            continue;
        };
        if event.payload.get("audit_failure").is_some_and(|flag| {
            !flag.is_boolean()
                || (flag == true
                    && (kind != "model_call_failed" || !event.event_id.ends_with(":audit_failed")))
        }) {
            return Err(CONFLICT);
        }
        let explicit = event.payload.get("model_call_id").is_some();
        let valid = |key: &str| {
            event.payload[key]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty())
        };
        let resolved = explicit || valid("resolved_prompt_pack_id");
        if kind == "model_call_started" {
            if !resolved {
                report.unclassified_legacy_events += 1;
                continue;
            }
            if !valid("model_id")
                || !valid("route_decision_id")
                || !valid("resolved_prompt_pack_id")
                || event
                    .loop_run_id
                    .as_deref()
                    .is_none_or(|id| id.trim().is_empty())
                || event
                    .task_run_id
                    .as_deref()
                    .is_none_or(|id| id.trim().is_empty())
            {
                return Err(CONFLICT);
            }
            let entry = evidence.entry(key).or_default();
            if entry.terminal.is_some() || entry.start.replace(event).is_some() {
                return Err(CONFLICT);
            }
            report.resolved_started_calls += 1;
        } else {
            if !resolved && !evidence.contains_key(&key) {
                report.unclassified_legacy_events += 1;
                continue;
            }
            let entry = evidence.entry(key).or_default();
            if entry.terminal.replace(event).is_some() {
                return Err(CONFLICT);
            }
            if let Some(start) = entry.start {
                if start.task_run_id != event.task_run_id
                    || start.loop_run_id != event.loop_run_id
                    || start.attempt_id != event.attempt_id
                    || start.project_id != event.project_id
                    || start.goal_id != event.goal_id
                    || step(start).zip(step(event)).is_some_and(|(a, b)| a != b)
                {
                    return Err(CONFLICT);
                }
                for field in ["route_decision_id", "model_id", "resolved_prompt_pack_id"] {
                    if event.payload.get(field).is_some()
                        && event.payload[field] != start.payload[field]
                    {
                        return Err(CONFLICT);
                    }
                }
            } else {
                report.terminal_without_start += 1;
            }
            report.audit_write_failures += usize::from(event.payload["audit_failure"] == true);
        }
    }
    for row in evidence.values().filter(|row| row.terminal.is_none()) {
        let start = row.start.ok_or(CONFLICT)?;
        reports
            .entry(group(start.task_run_id.as_deref()))
            .or_default()
            .started_without_model_terminal += 1;
    }
    let mut seen = std::collections::BTreeSet::new();
    let ok = successes.iter().map(|r| {
        (
            &r.model_call_id,
            &r.task_run_id,
            &r.route_decision_id,
            &r.resolved_prompt_pack_id,
            &r.model_id,
            &r.provider_id,
            &r.endpoint_id,
            true,
        )
    });
    let failed = failures.iter().map(|r| {
        (
            &r.model_call_id,
            &r.task_run_id,
            &r.route_decision_id,
            &r.resolved_prompt_pack_id,
            &r.model_id,
            &r.provider_id,
            &r.endpoint_id,
            false,
        )
    });
    for (id, task, route, pack, model, provider, endpoint, success) in ok.chain(failed) {
        if !seen.insert(id) {
            return Err(CONFLICT);
        }
        let row = evidence.get(id);
        let start = row.and_then(|row| row.start);
        let terminal = row.and_then(|row| row.terminal);
        for event in start.into_iter().chain(terminal) {
            if event.task_run_id.as_ref() != Some(task) {
                return Err(CONFLICT);
            }
            for (field, value) in [
                ("route_decision_id", route),
                ("resolved_prompt_pack_id", pack),
                ("model_id", model),
                ("provider_id", provider),
                ("endpoint_id", endpoint),
            ] {
                if event
                    .payload
                    .get(field)
                    .is_some_and(|v| v.as_str() != Some(value.as_str()))
                {
                    return Err(CONFLICT);
                }
            }
        }
        if terminal.is_some_and(|event| {
            event.payload["audit_failure"] != true
                && (event.event_type == "model_call_completed") != success
        }) {
            return Err(CONFLICT);
        }
        let report = reports.entry(group(Some(task))).or_default();
        if start.is_none() {
            report.record_without_start += 1;
        } else if success {
            report.matched_success_calls += 1;
        } else {
            report.matched_failure_calls += 1;
        }
    }
    for report in reports.values_mut() {
        report.started_without_record = report.resolved_started_calls
            - report.matched_success_calls
            - report.matched_failure_calls;
    }
    Ok(reports)
}

pub(super) fn run(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let path = args.next().ok_or("missing config path")?;
    let by_task = match args.next().as_deref() {
        None => false,
        Some("--by-task") if args.next().is_none() => true,
        _ => return Err("unexpected model-call coverage argument".into()),
    };
    let config = RuntimeConfig::load(path).map_err(|_| "invalid configuration")?;
    println!("{}", report_json(&config, by_task)?);
    Ok(())
}

pub(super) fn report_json(config: &RuntimeConfig, by_task: bool) -> Result<String, Box<dyn Error>> {
    let [ok, failed, ..] = ModelCallStore::storage_paths_for(config.model_calls_path());
    let events = read_jsonl(config.events_path()).map_err(|_| "invalid event history")?;
    let calls: Vec<ModelCallRecord> = read_jsonl(ok).map_err(|_| "invalid model call history")?;
    let failures: Vec<ModelCallFailureRecord> =
        read_jsonl(failed).map_err(|_| "invalid model call history")?;
    if calls.iter().any(|c| c.validate().is_err()) || failures.iter().any(|c| c.validate().is_err())
    {
        return Err("invalid model call history".into());
    }
    let mut reports = reconcile(&events, &calls, &failures, by_task)?;
    if !by_task {
        return Ok(serde_json::to_string_pretty(
            &reports.remove(&None).unwrap_or_default(),
        )?);
    }
    let private = private_fields(config);
    if reports
        .keys()
        .flatten()
        .any(|id| private.contains(id) || !safe_id(id, false))
    {
        return Err("unsafe coverage metadata".into());
    }
    let rows: Vec<_> = reports
        .into_iter()
        .map(|(task_run_id, coverage)| TaskCoverage {
            task_run_id,
            coverage,
        })
        .collect();
    Ok(serde_json::to_string_pretty(&rows)?)
}
