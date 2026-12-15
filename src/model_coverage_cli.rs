//! Read-only reconciliation of resolved call events and both call journals.
use crate::profile_cli::{private_fields, safe_id};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use steerbox::audit_store::read_jsonl;
use steerbox::domain::EventEnvelope;
use steerbox::model_call_store::ModelCallStore;
use steerbox::model_contracts::{ModelCallFailureRecord, ModelCallRecord};
use steerbox::runtime_config::RuntimeConfig;

const CONFLICT: &str = "duplicate or conflicting model call evidence";
const DRAFT_REJECTED: &str = "model_call_draft_rejected";
const CALL_IDS: [&str; 6] = [
    "model_call_id",
    "provider_id",
    "endpoint_id",
    "model_id",
    "route_decision_id",
    "resolved_prompt_pack_id",
];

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
    start_position: usize,
    terminal: Option<&'a EventEnvelope>,
}

fn step(event: &EventEnvelope) -> Option<&str> {
    let suffix = match event.event_type.as_str() {
        "model_call_started" => ":model_started",
        "model_call_completed" => ":model_completed",
        DRAFT_REJECTED => ":model_draft_rejected",
        "model_call_failed" if event.payload["audit_failure"] == true => ":audit_failed",
        "model_call_failed" => ":model_failed",
        _ => return None,
    };
    event
        .local_event_id()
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

fn same_context(a: &EventEnvelope, b: &EventEnvelope) -> bool {
    a.task_run_id == b.task_run_id
        && a.loop_run_id == b.loop_run_id
        && a.attempt_id == b.attempt_id
        && a.project_id == b.project_id
        && a.goal_id == b.goal_id
}

fn draft_envelope(event: &EventEnvelope, run: &str, draft_step: &str) -> bool {
    event.aggregate_type == "loop_run"
        && event.aggregate_id == run
        && event.correlation_id == run
        && event.step_id.as_deref().is_none_or(|id| id == draft_step)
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
    let mut draft_steps = BTreeMap::new();
    let mut sequence_counts = BTreeMap::<u64, usize>::new();
    let mut rejections = BTreeMap::new();
    for (index, event) in events.iter().enumerate() {
        if let Some(seq) = event.sequence_no {
            *sequence_counts.entry(seq).or_default() += 1;
        }
        let kind = event.event_type.as_str();
        if kind == "markdown_draft_rejected" {
            if let (Some(run), Some(id)) = (
                event.loop_run_id.as_deref(),
                event.local_event_id().strip_suffix(":draft_rejected"),
            ) {
                // A second rejection for this step makes the reference ambiguous.
                rejections
                    .entry((run, id))
                    .and_modify(|slot| *slot = None)
                    .or_insert(Some(index));
            }
            continue;
        }
        if !matches!(
            kind,
            "model_call_started" | "model_call_failed" | "model_call_completed" | DRAFT_REJECTED
        ) {
            continue;
        }
        let valid = |key: &str| {
            event.payload[key]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty())
        };
        if kind == DRAFT_REJECTED {
            let draft_step = step(event)
                .filter(|s| !s.trim().is_empty())
                .ok_or(CONFLICT)?;
            let run = event
                .loop_run_id
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .ok_or(CONFLICT)?;
            let id = event.payload["model_call_id"].as_str().ok_or(CONFLICT)?;
            if CALL_IDS.iter().any(|field| !valid(field)) {
                return Err(CONFLICT);
            }
            let row = evidence.get(id).ok_or(CONFLICT)?;
            let start = row.start.ok_or(CONFLICT)?;
            let sequence = event.payload["draft_rejection_sequence"]
                .as_u64()
                .ok_or(CONFLICT)?;
            let key = (run, draft_step);
            let position = rejections.get(&key).copied().flatten().ok_or(CONFLICT)?;
            let rejection = &events[position];
            let started = start.sequence_no.ok_or(CONFLICT)?;
            let ended = event.sequence_no.ok_or(CONFLICT)?;
            if position <= row.start_position
                || !(0 < started && started < sequence && sequence < ended)
                || rejection.sequence_no != Some(sequence)
                || !matches!(rejection.payload["missing_local_links"].as_u64(), Some(1..))
                || step(start) != Some(draft_step)
                || ![start, rejection, event]
                    .iter()
                    .all(|e| draft_envelope(e, run, draft_step))
                || !same_context(rejection, event)
                || [&event.project_id, &event.attempt_id]
                    .iter()
                    .any(|id| id.as_deref().is_none_or(|s| s.trim().is_empty()))
            {
                return Err(CONFLICT);
            }
            if draft_steps
                .insert(key, (id, [started, sequence, ended]))
                .is_some()
            {
                return Err(CONFLICT);
            }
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
            entry.start_position = index;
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
                if !same_context(start, event)
                    || step(start).zip(step(event)).is_some_and(|(a, b)| a != b)
                {
                    return Err(CONFLICT);
                }
                for field in CALL_IDS {
                    if kind != DRAFT_REJECTED && matches!(field, "provider_id" | "endpoint_id") {
                        continue;
                    }
                    if event.payload.get(field).is_some()
                        && start.payload.get(field).is_some()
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
    let mut seen = BTreeSet::new();
    let ok = successes.iter().map(|r| {
        (
            &r.model_call_id,
            &r.task_run_id,
            &r.route_decision_id,
            &r.resolved_prompt_pack_id,
            &r.model_id,
            &r.provider_id,
            &r.endpoint_id,
            Some(r),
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
            None,
        )
    });
    for (id, task, route, pack, model, provider, endpoint, success) in ok.chain(failed) {
        if !seen.insert(id.as_str()) {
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
        if terminal.is_some_and(|event| match event.event_type.as_str() {
            DRAFT_REJECTED => success.is_none_or(|record| {
                record.error_class.as_deref() != Some("markdown_draft_rejected")
                    || record.verification_status != "not_run"
                    || record.tool_call_count != 0
            }),
            "model_call_completed" => success.is_none_or(|record| {
                record.error_class.as_deref() == Some("markdown_draft_rejected")
            }),
            _ => event.payload["audit_failure"] != true && success.is_some(),
        }) {
            return Err(CONFLICT);
        }
        let report = reports.entry(group(Some(task))).or_default();
        if start.is_none() {
            report.record_without_start += 1;
        } else if success.is_some() {
            report.matched_success_calls += 1;
        } else {
            report.matched_failure_calls += 1;
        }
    }
    // Check the final counts so duplicates after the terminal also invalidate the chain.
    for (key, (id, sequences)) in draft_steps {
        if !seen.contains(id)
            || rejections[&key].is_none()
            || sequences
                .iter()
                .any(|seq| sequence_counts.get(seq) != Some(&1))
        {
            return Err(CONFLICT);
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
