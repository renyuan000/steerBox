//! Read-only reconciliation of resolved call events and both call journals.
use crate::profile_cli::{private_fields, safe_id};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use steerbox::audit_store::read_jsonl_with_seal;
use steerbox::domain::EventEnvelope;
use steerbox::model_call_store::ModelCallStore;
use steerbox::model_contracts::{ModelCallFailureRecord, ModelCallRecord};
use steerbox::runtime_config::RuntimeConfig;
use steerbox::state_store::StateStore;

const CONFLICT: &str = "duplicate or conflicting model call evidence";
const DRAFT_REJECTED: &str = "model_call_draft_rejected";
const VERIFICATION_FAILED: &str = "model_call_verification_failed";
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
        VERIFICATION_FAILED => ":model_verification_failed",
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

fn repair_call(event: &EventEnvelope) -> bool {
    event.payload["schema"] == "empty-sum-v1:repair-call:1"
}

fn repair_binding(event: &EventEnvelope) -> Option<&serde_json::Value> {
    let payload = &event.payload;
    match event.event_type.as_str() {
        "attempt_started" if payload["repair_claim"].is_object() => Some(&payload["repair_claim"]),
        "task_run_model_step_consumed" if payload["repair_dispatch"].is_object() => Some(payload),
        _ => None,
    }
}

#[derive(Default)]
struct RepairIdentities<'a> {
    tasks: BTreeSet<&'a str>,
    calls: BTreeSet<&'a str>,
}

impl<'a> RepairIdentities<'a> {
    // A claim can follow conflicting evidence. Index the actual reservations
    // before classifying calls, without reserving lookalike ordinary IDs.
    fn collect(events: &'a [EventEnvelope]) -> Self {
        let mut ids = Self::default();
        for event in events {
            let Some(binding) = repair_binding(event) else {
                continue;
            };
            ids.tasks.extend(event.task_run_id.as_deref());
            ids.calls.extend(binding["model_call_id"].as_str());
        }
        ids
    }

    fn matches(&self, task: Option<&str>, call: Option<&str>) -> bool {
        task.is_some_and(|id| self.tasks.contains(id))
            || call.is_some_and(|id| self.calls.contains(id))
    }

    fn uses_reserved_loop(&self, event: &EventEnvelope) -> bool {
        let reserved = |id: &str| {
            id.strip_suffix("-repair")
                .is_some_and(|root| self.tasks.contains(root))
        };
        event.loop_run_id.as_deref().is_some_and(reserved)
            || (event.aggregate_type == "loop_run" && reserved(&event.aggregate_id))
    }
}

fn repair_times_match(
    start: &EventEnvelope,
    terminal: Option<&EventEnvelope>,
    started_at: &str,
    ended_at: Option<&str>,
) -> bool {
    let utc = |value: &str| {
        chrono::DateTime::parse_from_rfc3339(value)
            .ok()
            .filter(|time| time.offset().local_minus_utc() == 0)
    };
    let (Some(began), Some(ended)) = (utc(started_at), ended_at.and_then(utc)) else {
        return false;
    };
    started_at == start.occurred_at
        && began <= ended
        && terminal.is_none_or(|event| utc(&event.occurred_at).is_some_and(|at| ended <= at))
}

fn draft_envelope(event: &EventEnvelope, run: &str, draft_step: &str) -> bool {
    event.aggregate_type == "loop_run"
        && event.aggregate_id == run
        && event.correlation_id == run
        && event.step_id.as_deref().is_none_or(|id| id == draft_step)
}

fn verification_step(event: &EventEnvelope) -> Option<&str> {
    let local = event.local_event_id();
    match event.event_type.as_str() {
        "model_action_started" => local.strip_suffix(":action_started"),
        "file_change_recorded" => local.strip_suffix(":file_change_recorded"),
        "workspace_recovery_required" => local.strip_suffix(":workspace_recovery_required"),
        "tool_call_completed" => local.strip_suffix(":verification:tool_completed"),
        "model_action_failed" => local
            .strip_suffix(":verification_failed")
            .or_else(|| local.strip_suffix(":action_failed")),
        "step_failed" => local.strip_suffix(":step_action_failed"),
        _ => step(event),
    }
}

fn check_verification_chain(
    chain: &[&EventEnvelope],
    terminal: &EventEnvelope,
    sequence_counts: &BTreeMap<u64, usize>,
) -> Result<(), &'static str> {
    let run = terminal.loop_run_id.as_deref().ok_or(CONFLICT)?;
    let step_id = step(terminal).ok_or(CONFLICT)?;
    let [start, write, change, tool, failure, recovery, action, end, tail @ ..] = chain else {
        return Err(CONFLICT);
    };
    // The call terminal may have been flushed just before a crash at step close.
    if start.event_type != "model_call_started"
        || write.event_type != "model_action_started"
        || change.event_type != "file_change_recorded"
        || tool.event_type != "tool_call_completed"
        || failure.event_type != "model_action_failed"
        || !failure.local_event_id().ends_with(":verification_failed")
        || recovery.event_type != "workspace_recovery_required"
        || action.event_type != "model_action_failed"
        || !action.local_event_id().ends_with(":action_failed")
        || end.event_type != VERIFICATION_FAILED
        || !(tail.is_empty() || (tail.len() == 1 && tail[0].event_type == "step_failed"))
        || start.payload["model_call_id"] != terminal.payload["model_call_id"]
        || terminal.payload.as_object().ok_or(CONFLICT)?.len() != CALL_IDS.len() + 1
        || [
            &terminal.project_id,
            &terminal.goal_id,
            &terminal.attempt_id,
        ]
        .iter()
        .any(|id| id.as_deref().is_none_or(|s| s.trim().is_empty()))
    {
        return Err(CONFLICT);
    }
    let action_id = change.payload["action_id"]
        .as_str()
        .filter(|id| !id.trim().is_empty())
        .ok_or(CONFLICT)?;
    let path = change.payload["path"]
        .as_str()
        .filter(|path| !path.trim().is_empty())
        .ok_or(CONFLICT)?;
    if [write, change, failure]
        .iter()
        .any(|e| e.payload["tool_id"] != "edit_markdown" || e.payload["action_id"] != action_id)
        || tool.payload["tool_id"] != "markdown_link_check"
        || failure.payload["phase"] != "verification"
        || failure.payload["verification_failure"] != "missing_local_links"
        || !matches!(failure.payload["missing_local_links"].as_u64(), Some(1..))
        || failure.payload["verification_sequence"].as_u64() != tool.sequence_no
        || terminal.payload["verification_failure_sequence"].as_u64() != failure.sequence_no
        || action.payload["action_id"] != action_id
        || action.payload["verification_status"] != "failed"
        || recovery.payload["relative_path"] != path
        || recovery.payload["recovery_action"] != "restore_required"
        || recovery.payload["side_effect_status"] != "uncertain"
    {
        return Err(CONFLICT);
    }
    let mut refs = vec![format!("{step_id}:side-effect")];
    if !recovery.payload["snapshot_id"].is_null() {
        let snapshot = recovery.payload["snapshot_id"]
            .as_str()
            .filter(|id| !id.trim().is_empty())
            .ok_or(CONFLICT)?;
        refs.push(format!("snapshot:{snapshot}"));
    }
    if recovery.payload["side_effect_refs"] != serde_json::json!(refs) {
        return Err(CONFLICT);
    }
    let mut previous = 0;
    for event in chain {
        let sequence = event.sequence_no.ok_or(CONFLICT)?;
        let (aggregate, id) = if event.event_type == "step_failed" {
            ("loop_step", step_id)
        } else {
            ("loop_run", run)
        };
        if sequence <= previous
            || sequence_counts.get(&sequence) != Some(&1)
            || !same_context(event, terminal)
            || event.aggregate_type != aggregate
            || event.aggregate_id != id
            || event.correlation_id != run
            || event.step_id.as_deref().is_some_and(|id| id != step_id)
        {
            return Err(CONFLICT);
        }
        previous = sequence;
    }
    Ok(())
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
    let repairs = RepairIdentities::collect(events);
    let mut replayed: Option<StateStore> = None;
    let mut settlements = BTreeSet::new();
    let mut chains = BTreeMap::<_, Vec<_>>::new();
    let mut draft_steps = BTreeMap::new();
    let mut sequence_counts = BTreeMap::<u64, usize>::new();
    let mut rejections = BTreeMap::new();
    for (index, event) in events.iter().enumerate() {
        if let Some(seq) = event.sequence_no {
            *sequence_counts.entry(seq).or_default() += 1;
        }
        let kind = event.event_type.as_str();
        let repair = repair_call(event);
        if repair
            && (!matches!(
                kind,
                "model_call_started" | "model_call_completed" | "model_call_failed"
            ) || event.aggregate_type != "task_run"
                || event.loop_run_id.is_some())
        {
            return Err(CONFLICT);
        }
        if kind == "task_run_model_settled" && event.payload.get("repair_settlement").is_some() {
            let id = event.payload["model_call_id"].as_str().ok_or(CONFLICT)?;
            if !evidence
                .get(id)
                .and_then(|row| row.terminal)
                .is_some_and(repair_call)
                || !settlements.insert(id)
            {
                return Err(CONFLICT);
            }
            continue;
        }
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
        // Keep log order, including conflicting evidence appended after a terminal.
        if let (Some(run), Some(id)) = (event.loop_run_id.as_deref(), verification_step(event)) {
            chains.entry((run, id)).or_default().push(event);
        }
        if !matches!(
            kind,
            "model_call_started"
                | "model_call_failed"
                | "model_call_completed"
                | DRAFT_REJECTED
                | VERIFICATION_FAILED
        ) {
            continue;
        }
        // The publication loop cannot own model events, even under another task or call.
        if repairs.uses_reserved_loop(event) {
            return Err(CONFLICT);
        }
        let valid = |key: &str| {
            event.payload[key]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty())
        };
        let markdown = matches!(kind, DRAFT_REJECTED | VERIFICATION_FAILED);
        if (repair || kind == VERIFICATION_FAILED) && CALL_IDS.iter().any(|field| !valid(field)) {
            return Err(CONFLICT);
        }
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
        let key = event_key(event)?;
        if repairs.matches(event.task_run_id.as_deref(), key.as_deref()) != repair {
            return Err(CONFLICT);
        }
        let Some(key) = key else {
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
                || (!repair
                    && event
                        .loop_run_id
                        .as_deref()
                        .is_none_or(|id| id.trim().is_empty()))
                || event
                    .task_run_id
                    .as_deref()
                    .is_none_or(|id| id.trim().is_empty())
            {
                return Err(CONFLICT);
            }
            if repair && replayed.is_none() {
                // One full replay verifies dispatch, terminal and the frozen tariff.
                replayed = Some(StateStore::rebuild(events).map_err(|_| CONFLICT)?);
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
                if repair != repair_call(start)
                    || !same_context(start, event)
                    || step(start).zip(step(event)).is_some_and(|(a, b)| a != b)
                {
                    return Err(CONFLICT);
                }
                for field in CALL_IDS {
                    if !markdown && !repair && matches!(field, "provider_id" | "endpoint_id") {
                        continue;
                    }
                    if event.payload.get(field).is_some()
                        && start.payload.get(field).is_some()
                        && event.payload[field] != start.payload[field]
                    {
                        return Err(CONFLICT);
                    }
                }
            } else if markdown || repair {
                return Err(CONFLICT);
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
            &r.task_id,
            Some(r.input_context_hash.as_str()),
            (r.started_at.as_str(), r.completed_at.as_deref()),
            [
                r.input_tokens,
                r.output_tokens,
                r.reported_total_tokens,
                r.reasoning_tokens,
                r.cache_read_tokens,
                r.cache_write_tokens,
            ],
            Some(r.output_artifact_ref.as_str()),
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
            &r.task_id,
            r.input_context_hash.as_deref(),
            (r.started_at.as_str(), Some(r.ended_at.as_str())),
            [
                r.input_tokens,
                r.output_tokens,
                r.reported_total_tokens,
                r.reasoning_tokens,
                r.cache_read_tokens,
                r.cache_write_tokens,
            ],
            r.output_artifact_ref.as_deref(),
            None,
        )
    });
    for (
        id,
        task,
        route,
        pack,
        model,
        provider,
        endpoint,
        task_id,
        input,
        times,
        usage,
        artifact,
        success,
    ) in ok.chain(failed)
    {
        if !seen.insert(id.as_str()) {
            return Err(CONFLICT);
        }
        if settlements.remove(id.as_str()) {
            let run = replayed
                .as_ref()
                .and_then(|s| s.task_run(task))
                .ok_or(CONFLICT)?;
            let settled = run.repair_settlement().ok_or(CONFLICT)?;
            let [tokens] = run.reported_token_budget().ok_or(CONFLICT)?.records() else {
                return Err(CONFLICT);
            };
            let outcome = if success.is_some() {
                "model_call_completed"
            } else {
                "model_call_failed"
            };
            let reported = [
                tokens.input_tokens(),
                tokens.output_tokens(),
                settled.reported_total_tokens,
                settled.reasoning_tokens,
                settled.cache_read_tokens,
                settled.cache_write_tokens,
            ];
            if tokens.model_call_id() != id.as_str()
                || settled.model_outcome != outcome
                || settled.output_artifact_ref.as_deref() != artifact
                || usage != reported
            {
                return Err(CONFLICT);
            }
        }
        let row = evidence.get(id);
        let start = row.and_then(|row| row.start);
        let terminal = row.and_then(|row| row.terminal);
        if repairs.matches(Some(task), Some(id)) {
            let begun = start.filter(|event| repair_call(event)).ok_or(CONFLICT)?;
            if success.is_some_and(|record| record.streaming)
                || !repair_times_match(begun, terminal, times.0, times.1)
            {
                return Err(CONFLICT);
            }
        }
        for event in start.into_iter().chain(terminal) {
            if event.task_run_id.as_ref() != Some(task) {
                return Err(CONFLICT);
            }
            if repair_call(event)
                && (event.task_id.as_ref() != Some(task_id)
                    || input.is_none()
                    || event.payload["input_hash"].as_str() != input)
            {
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
            VERIFICATION_FAILED => success.is_none_or(|record| {
                record.error_class.as_deref() != Some("verification_failed")
                    || record.verification_status != "failed"
                    || record.tool_call_count != 2
            }),
            "model_call_completed" => success.is_none_or(|record| {
                record.error_class.as_deref() == Some("markdown_draft_rejected")
                    || (record.error_class.as_deref() == Some("verification_failed")
                        && event
                            .loop_run_id
                            .as_deref()
                            .zip(step(event))
                            .and_then(|key| chains.get(&key))
                            .is_some_and(|chain| {
                                chain.iter().any(|e| {
                                    e.event_type == "model_action_failed"
                                        && e.payload["verification_failure"]
                                            == "missing_local_links"
                                        && same_context(e, event)
                                })
                            }))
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
    // Each settlement needs a journal row even if other calls are still pending.
    if !settlements.is_empty() {
        return Err(CONFLICT);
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
    for (id, row) in evidence {
        let Some(end) = row.terminal.filter(|e| e.event_type == VERIFICATION_FAILED) else {
            continue;
        };
        let run = end.loop_run_id.as_deref().ok_or(CONFLICT)?;
        let step_id = step(end).filter(|s| !s.trim().is_empty()).ok_or(CONFLICT)?;
        if !seen.contains(id.as_str()) || step(row.start.ok_or(CONFLICT)?) != Some(step_id) {
            return Err(CONFLICT);
        }
        let chain = chains.get(&(run, step_id)).ok_or(CONFLICT)?;
        check_verification_chain(chain, end, &sequence_counts)?;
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

pub(super) struct ModelHistory {
    pub(super) events: Vec<EventEnvelope>,
    pub(super) calls: Vec<ModelCallRecord>,
    pub(super) failures: Vec<ModelCallFailureRecord>,
}

pub(super) fn read_history(
    config: &RuntimeConfig,
    reconcile_events: bool,
) -> Result<ModelHistory, &'static str> {
    let [ok, failed, ..] = ModelCallStore::storage_paths_for(config.model_calls_path());
    // Journal-only reports must remain independent of the event log.
    let (events, events_sealed) = if reconcile_events {
        read_jsonl_with_seal(config.events_path()).map_err(|_| "invalid event history")?
    } else {
        (Vec::new(), true)
    };
    let repair = events.iter().any(|event| repair_binding(event).is_some());
    if repair && !events_sealed {
        return Err("invalid event history");
    }
    let (calls, calls_sealed) =
        read_jsonl_with_seal::<ModelCallRecord>(ok).map_err(|_| "invalid model call history")?;
    let (failures, failures_sealed) = read_jsonl_with_seal::<ModelCallFailureRecord>(failed)
        .map_err(|_| "invalid model call history")?;
    if repair && (!calls_sealed || !failures_sealed) {
        return Err("invalid model call history");
    }
    if calls.iter().any(|c| c.validate().is_err()) || failures.iter().any(|c| c.validate().is_err())
    {
        return Err("invalid model call history");
    }
    Ok(ModelHistory {
        events,
        calls,
        failures,
    })
}

pub(super) fn report_json(config: &RuntimeConfig, by_task: bool) -> Result<String, Box<dyn Error>> {
    let ModelHistory {
        events,
        calls,
        failures,
    } = read_history(config, true)?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn model_event(kind: &str, run: &str, aggregate: &str) -> EventEnvelope {
        let mut event = EventEnvelope::new(
            "loop_run",
            format!("step-2:{kind}"),
            kind,
            aggregate,
            "ordinary",
            json!({
                "model_call_id":"other-call", "model_id":"fixture",
                "route_decision_id":"route", "resolved_prompt_pack_id":"pack"
            }),
        )
        .unwrap();
        event.task_run_id = Some("other-task".into());
        event.loop_run_id = Some(run.into());
        event
    }

    #[test]
    fn repair_binding_excludes_model_events_on_either_loop_identity_in_any_order() {
        let root = format!("p13-{}", "a".repeat(64));
        let run = format!("{root}-repair");
        let call = format!("call-{run}-step-1");
        for (kind, payload) in [
            (
                "attempt_started",
                json!({"repair_claim":{"model_call_id":call}}),
            ),
            (
                "task_run_model_step_consumed",
                json!({"repair_dispatch":{}, "model_call_id":call}),
            ),
        ] {
            let mut binding =
                EventEnvelope::new("task_run", "binding", kind, &root, &root, payload).unwrap();
            binding.task_run_id = Some(root.clone());
            for model in [
                "model_call_started",
                "model_call_completed",
                "model_call_failed",
            ] {
                for event in [
                    model_event(model, &run, "other-loop"),
                    model_event(model, "other-loop", &run),
                ] {
                    // The same evidence is valid (but incomplete) without a reservation.
                    assert!(reconcile(std::slice::from_ref(&event), &[], &[], true).is_ok());
                    for history in [[binding.clone(), event.clone()], [event, binding.clone()]] {
                        assert_eq!(reconcile(&history, &[], &[], true).err(), Some(CONFLICT));
                    }
                }
            }
            let mut terminal = model_event("model_call_failed", "other-loop", &run);
            terminal.loop_run_id = None;
            assert_eq!(
                reconcile(&[binding.clone(), terminal], &[], &[], false).err(),
                Some(CONFLICT)
            );
            let mut unrelated = model_event("model_call_started", "other-loop", &run);
            unrelated.aggregate_type = "task_run".into();
            assert!(reconcile(&[binding, unrelated], &[], &[], false).is_ok());
        }
    }

    #[test]
    fn ordinary_repair_lookalike_keeps_its_model_history_without_a_binding() {
        let root = format!("p13-{}", "b".repeat(64));
        let run = format!("{root}-repair");
        let mut start = model_event("model_call_started", &run, &run);
        let mut end = model_event("model_call_completed", &run, &run);
        for event in [&mut start, &mut end] {
            event.task_run_id = Some(root.clone());
            event.payload["model_call_id"] = json!(format!("call-{run}-step-1"));
        }
        let events = [start, end];
        let reports = reconcile(&events, &[], &[], true).unwrap();
        let coverage = &reports[&Some(root.as_str())];
        assert_eq!(coverage.resolved_started_calls, 1);
        assert_eq!(coverage.started_without_model_terminal, 0);
        assert_eq!(coverage.started_without_record, 1);
    }
}
