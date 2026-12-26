//! Check repair journal capacity and evidence without entering either writer.
use crate::audit_store::AuditParent;
use crate::domain::{EventEnvelope, TaskRun};
use crate::model_call_store::ModelCallStore;
use crate::model_contracts::{ModelCallFailureRecord, ModelCallRecord};
use crate::recovery_input::{audit_append_fits, read_memory_records};
use crate::recovery_inspector::metadata_changed;
use crate::runtime_config::RuntimeConfig;
use chrono::{DateTime, Utc};
use serde::{de::DeserializeOwned, Serialize};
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

    fn records<T: DeserializeOwned + Serialize>(&mut self, reserve: bool) -> Option<Vec<T>> {
        let Self::Present(file, pinned) = self else {
            return Some(Vec::new());
        };
        let rows = read_memory_records(file).ok()?;
        // Recovery accepts < 4 MiB and <= 10,000 rows. Allow one sealed
        // outcome of up to 8 KiB on either side before entering transport.
        if reserve && !audit_append_fits(pinned.len(), rows.len(), 8 * 1024) {
            return None;
        }
        Some(rows)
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

fn scan(
    config: &RuntimeConfig,
    reserve: bool,
    mut success: impl FnMut(&ModelCallRecord) -> Option<()>,
    mut failure: impl FnMut(&ModelCallFailureRecord) -> Option<()>,
) -> Option<()> {
    let [ok, failed, ..] = ModelCallStore::storage_paths_for(config.model_calls_path());
    // Pin both paths before scanning either, including absent journals.
    let mut successes = Journal::pin(&ok)?;
    let mut failures = Journal::pin(&failed)?;
    for row in successes.records::<ModelCallRecord>(reserve)? {
        row.validate().ok()?;
        success(&row)?;
    }
    for row in failures.records::<ModelCallFailureRecord>(reserve)? {
        row.validate().ok()?;
        failure(&row)?;
    }
    successes.confirm_path(&ok)?;
    failures.confirm_path(&failed)
}

/// The caller already holds both append locks through with_unused_run_identity.
pub(super) fn ready(config: &RuntimeConfig) -> bool {
    scan(config, true, |_| Some(()), |_| Some(())).is_some()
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
    let mut found = false;
    scan(
        config,
        false,
        |row| {
            if relevant(&row.model_call_id, &row.task_run_id) {
                if found {
                    return None;
                }
                check_response(config, run, start, terminal, row)?;
                found = true;
            }
            Some(())
        },
        |row| (!relevant(&row.model_call_id, &row.task_run_id)).then_some(()),
    )?;
    found.then_some(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::fs;

    fn fixture() -> (tempfile::TempDir, RuntimeConfig, ModelCallStore) {
        let dir = tempfile::tempdir().unwrap();
        let mut config = RuntimeConfig::default_for_project("project").unwrap();
        config.data_root = dir.path().into();
        let store = ModelCallStore::open(config.model_calls_path()).unwrap();
        (dir, config, store)
    }

    fn row(failed: bool) -> Value {
        let mut row = json!({
            "model_call_id":"c", "task_id":"t", "task_run_id":"r", "agent_role":"a",
            "provider_id":"p", "endpoint_id":"e", "model_id":"m", "route_decision_id":"d",
            "resolved_prompt_pack_id":"k", "started_at":"2026-01-01T00:00:00Z"
        });
        if failed {
            row["model_call_id"] = json!("failed");
            row["schema_version"] = json!(1);
            row["failure_stage"] = json!("provider_request");
            row["failure_class"] = json!("timeout");
            row["ended_at"] = row["started_at"].clone();
        } else {
            row["input_context_hash"] = json!("i");
            row["output_artifact_ref"] = json!("o");
            row["streaming"] = json!(false);
            row["finish_reason"] = json!("stop");
            row["tool_call_count"] = json!(0);
            row["verification_status"] = json!("not_run");
            row["created_at"] = row["started_at"].clone();
        }
        row
    }

    #[test]
    fn ready_is_read_only_under_both_append_locks_and_rejects_blank_lines() {
        let (_dir, config, store) = fixture();
        let [ok, failed, ok_lock, failed_lock] = store.storage_paths();
        assert!(ready(&config));
        assert!(!ok_lock.exists() && !failed_lock.exists());
        let locked = || {
            store
                .with_unused_run_identity("other", "unused", || Some(ready(&config)))
                .unwrap()
                .unwrap()
        };
        assert!(locked());
        assert!(!ok.exists() && !failed.exists());
        for (path, failure) in [(&ok, false), (&failed, true)] {
            let mut record = row(failure);
            crate::audit_store::append_jsonl(path, &record).unwrap();
            assert!(locked());
            let sealed = fs::read(path).unwrap();
            let mut blank = sealed.clone();
            blank.push(b'\n');
            fs::write(path, &blank).unwrap();
            // The ordinary identity scan skips empty lines, recovery rejects them.
            assert!(!locked());
            assert_eq!(fs::read(path).unwrap(), blank);
            fs::write(path, sealed.strip_suffix(b"\n").unwrap()).unwrap();
            assert!(!ready(&config));
            record["model_call_id"] = json!("");
            fs::write(path, format!("{record}\n")).unwrap();
            assert!(!ready(&config));
            fs::write(path, sealed).unwrap();
        }
    }

    #[test]
    fn scan_rechecks_both_paths_after_reading() {
        for replace_success in [false, true] {
            let (_dir, config, store) = fixture();
            let [ok, failed, ..] = store.storage_paths();
            crate::audit_store::append_jsonl(&ok, &row(false)).unwrap();
            let result = scan(
                &config,
                true,
                |_| {
                    if replace_success {
                        fs::rename(&ok, ok.with_extension("old")).unwrap();
                        crate::audit_store::append_jsonl(&ok, &row(false)).unwrap();
                    } else {
                        crate::audit_store::append_jsonl(&failed, &row(true)).unwrap();
                    }
                    Some(())
                },
                |_| Some(()),
            );
            assert!(result.is_none());
            assert!(ready(&config));
        }
    }

    #[test]
    fn ready_reserves_one_more_row_in_each_journal() {
        for failed in [false, true] {
            let (_dir, config, store) = fixture();
            let path = &store.storage_paths()[usize::from(failed)];
            let mut record = row(failed);
            crate::audit_store::append_jsonl(path, &record).unwrap();
            let mut bytes = Vec::new();
            for i in 1..=10_000 {
                record["model_call_id"] = json!(i.to_string());
                serde_json::to_writer(&mut bytes, &record).unwrap();
                bytes.push(b'\n');
                if i >= 9_999 {
                    assert!(bytes.len() + 8192 < 4 * 1024 * 1024);
                    fs::write(path, &bytes).unwrap();
                    assert_eq!(ready(&config), i == 9_999);
                }
            }
        }
    }

    #[test]
    fn ready_keeps_eight_kib_below_the_exclusive_recovery_limit() {
        const LIMIT: usize = 4 * 1024 * 1024 - 8 * 1024;
        for failed in [false, true] {
            let (_dir, config, store) = fixture();
            let path = &store.storage_paths()[usize::from(failed)];
            let mut record = row(failed);
            crate::audit_store::append_jsonl(path, &record).unwrap();
            let mut bytes = Vec::new();
            // Pad four valid JSON lines, each below recovery's 1 MiB line cap.
            for i in 1..=4 {
                record["model_call_id"] = json!(i.to_string());
                serde_json::to_writer(&mut bytes, &record).unwrap();
                bytes.resize(i * (LIMIT / 4) - 1, b' ');
                bytes.push(b'\n');
            }
            assert_eq!(bytes.len(), LIMIT);
            fs::write(path, &bytes).unwrap();
            assert!(!ready(&config));
            // Reopening an existing journal does not need another reservation.
            assert!(scan(&config, false, |_| Some(()), |_| Some(())).is_some());
            bytes.remove(LIMIT - 2);
            fs::write(path, &bytes).unwrap();
            assert!(ready(&config));
        }
    }
}
