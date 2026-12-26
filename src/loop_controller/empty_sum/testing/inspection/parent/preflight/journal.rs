//! Confirm one replayed repair response without entering either journal writer.
use crate::audit_store::AuditParent;
use crate::domain::{EventEnvelope, TaskRun};
use crate::model_call_store::ModelCallStore;
use crate::model_contracts::{ModelCallFailureRecord, ModelCallRecord};
use crate::recovery_input::read_memory_records;
use crate::recovery_inspector::metadata_changed;
use crate::runtime_config::RuntimeConfig;
use chrono::{DateTime, Utc};
use std::fs::{File, Metadata};
use std::path::Path;

enum Journal {
    Missing,
    Present(File, Metadata),
}

impl Journal {
    fn pin(path: &Path) -> Option<Self> {
        let parent = AuditParent::open(path, false).ok()??;
        let Some(file) = parent.open_read().ok()? else {
            return Some(Self::Missing);
        };
        let pinned = file.metadata().ok()?;
        (pinned.len() < 4 * 1024 * 1024).then_some(Self::Present(file, pinned))
    }

    fn confirm_path(&self, path: &Path) -> Option<()> {
        match (self, Self::pin(path)?) {
            (Self::Missing, Self::Missing) => Some(()),
            (Self::Present(_, before), Self::Present(_, after)) => {
                (!metadata_changed(before, &after)).then_some(())
            }
            _ => None,
        }
    }
}

pub(super) fn confirm(
    config: &RuntimeConfig,
    run: &TaskRun,
    start: &EventEnvelope,
    terminal: &EventEnvelope,
) -> Option<()> {
    let claim = run.repair_claim()?;
    let relevant =
        |call: &str, task_run: &str| call == claim.model_call_id || task_run == run.task_run_id;
    let [ok, failed, ..] = ModelCallStore::storage_paths_for(config.model_calls_path());
    // Pin both paths before scanning either. A missing failure ledger must
    // still be absent after the successful outcome has been checked.
    let mut successes = Journal::pin(&ok)?;
    let mut failures = Journal::pin(&failed)?;
    let Journal::Present(file, _) = &mut successes else {
        return None;
    };
    let mut found = false;
    for row in read_memory_records::<ModelCallRecord>(file).ok()? {
        row.validate().ok()?;
        if relevant(&row.model_call_id, &row.task_run_id) {
            if found {
                return None;
            }
            check_response(config, run, start, terminal, &row)?;
            found = true;
        }
    }
    if !found {
        return None;
    }
    if let Journal::Present(file, _) = &mut failures {
        for row in read_memory_records::<ModelCallFailureRecord>(file).ok()? {
            row.validate().ok()?;
            if relevant(&row.model_call_id, &row.task_run_id) {
                return None;
            }
        }
    }
    successes.confirm_path(&ok)?;
    failures.confirm_path(&failed)
}

fn utc(value: &str) -> Option<DateTime<Utc>> {
    let time = DateTime::parse_from_rfc3339(value).ok()?;
    (time.offset().local_minus_utc() == 0).then(|| time.with_timezone(&Utc))
}

fn check_response(
    config: &RuntimeConfig,
    run: &TaskRun,
    start: &EventEnvelope,
    terminal: &EventEnvelope,
    row: &ModelCallRecord,
) -> Option<()> {
    let claim = run.repair_claim()?;
    let dispatch = run.repair_dispatch()?;
    let settlement = run.repair_settlement()?;
    let [tokens] = run.reported_token_budget()?.records() else {
        return None;
    };
    if tokens.model_call_id() != claim.model_call_id
        || settlement.claim_intent_sha256 != claim.intent_sha256
        || settlement.dispatch_sequence != dispatch.sequence
        || settlement.model_outcome != "model_call_completed"
        || settlement.terminal_sequence != terminal.sequence_no?
        || dispatch.sequence >= start.sequence_no?
        || start.sequence_no? >= settlement.terminal_sequence
    {
        return None;
    }
    for (event, kind) in [
        (start, "model_call_started"),
        (terminal, "model_call_completed"),
    ] {
        let mut expected = run.repair_call_event(&config.project_ref, kind, event.sequence_no?)?;
        expected.occurred_at.clone_from(&event.occurred_at);
        expected.recorded_at.clone_from(&event.recorded_at);
        if expected != *event {
            return None;
        }
    }
    let ended = row.completed_at.as_ref()?;
    let times = [
        utc(&start.occurred_at)?,
        utc(&start.recorded_at)?,
        utc(ended)?,
        utc(&terminal.occurred_at)?,
        utc(&terminal.recorded_at)?,
        Utc::now(),
    ];
    if !times.is_sorted() {
        return None;
    }

    // Mirror outcome::record. Only the completion instant comes from the
    // journal, and the writer uses that same instant for created_at.
    let identity = &claim.reservation.identity;
    let attempt = run.attempts.get(1)?;
    let expected = ModelCallRecord {
        model_call_id: claim.model_call_id.clone(),
        task_id: run.task_id.clone(),
        task_run_id: run.task_run_id.clone(),
        agent_role: "repair".into(),
        provider_id: identity.provider_id.clone(),
        endpoint_id: identity.endpoint_id.clone(),
        model_id: identity.model_id.clone(),
        route_decision_id: attempt.route_decision_id.clone()?,
        resolved_prompt_pack_id: attempt.resolved_prompt_pack_id.clone()?,
        input_context_hash: dispatch.input_hash.clone(),
        output_artifact_ref: settlement.output_artifact_ref.clone()?,
        latency_ms: None,
        input_tokens: tokens.input_tokens(),
        output_tokens: tokens.output_tokens(),
        reported_total_tokens: settlement.reported_total_tokens,
        reasoning_tokens: settlement.reasoning_tokens,
        cache_read_tokens: settlement.cache_read_tokens,
        cache_write_tokens: settlement.cache_write_tokens,
        estimated_cost: None,
        streaming: false,
        finish_reason: "response_received".into(),
        tool_call_count: 0,
        verification_status: "not_run".into(),
        error_class: None,
        started_at: start.occurred_at.clone(),
        completed_at: Some(ended.clone()),
        created_at: ended.clone(),
    };
    (row == &expected).then_some(())
}
