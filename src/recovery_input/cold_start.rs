//! Read-only inventory after an unclean shutdown. No writer locks or store constructors.
mod accounting;
mod actions;

use super::{decode_strict, reconcile, RecoveryInputError, AUDIT_CAP, EVENT_CAP, RECORD_CAP};
use crate::agent_watch::{AgentWatch, WatchStatus};
use crate::approval_contract::{ApprovalRecord, ApprovalStatus};
use crate::domain::{EventEnvelope, LoopStatus, LoopStepStatus, TaskRunStatus};
use crate::model_call_store::ModelCallStore;
use crate::model_contracts::{ModelCallFailureRecord, ModelCallRecord};
use crate::recovery_inspector::bounded_bytes;
use crate::runtime_config::RuntimeConfig;
use crate::state_store::StateStore;
use crate::user_command_inbox::{CommandKind, CommandStatus};
use chrono::{DateTime, Utc};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub fn reference(id: &str) -> String {
    format!("sha256:{:x}", Sha256::digest(id.as_bytes()))
}

#[derive(Default)]
struct Sources {
    status: BTreeMap<&'static str, &'static str>,
    review: bool,
}

// resolved_at is the decision time, retained on consumption; it is not a
// consumption timestamp. A negative result does not prove clock reliability.
fn approval_time_status(row: &ApprovalRecord, now: DateTime<Utc>) -> &'static str {
    if row.request.created_at > now || row.resolved_at.is_some_and(|at| at > now) {
        "future_record"
    } else {
        "not_detected"
    }
}

impl Sources {
    // Absence is distinct from a present but unreadable or partially written store.
    fn read<T: Default>(
        &mut self,
        key: &'static str,
        path: &Path,
        cap: usize,
        decode: impl FnOnce(&[u8]) -> Result<T, RecoveryInputError>,
    ) -> Option<T> {
        let result = bounded_bytes(path, cap).and_then(|bytes| {
            decode(&bytes).map_err(|e| match e {
                RecoveryInputError::LimitReached => "limit_reached",
                _ => "invalid",
            })
        });
        self.status
            .insert(key, result.as_ref().err().copied().unwrap_or("complete"));
        match result {
            Ok(value) => Some(value),
            Err("missing") if key != "events" && key != "state" => Some(T::default()),
            Err(_) => {
                self.review = true;
                None
            }
        }
    }

    fn journal<T: DeserializeOwned + Serialize>(
        &mut self,
        key: &'static str,
        path: &Path,
    ) -> Option<Vec<T>> {
        self.read(key, path, AUDIT_CAP, |bytes| {
            reconcile::lines(bytes)?
                .into_iter()
                .map(decode_strict)
                .collect()
        })
    }

    fn projection(
        &mut self,
        path: &Path,
        events: Option<&[EventEnvelope]>,
        calls: Option<&[ModelCallRecord]>,
        failures: Option<&[ModelCallFailureRecord]>,
        models: &Value,
    ) -> (Vec<Value>, Vec<Value>) {
        let stored = self.read::<StateStore>("state", path, RECORD_CAP, |bytes| {
            crate::recovery_inspector::decode_state_strict(bytes)
                .ok_or(RecoveryInputError::InvalidRecord)
        });
        if stored.is_some() {
            self.status.insert("state", "not_compared");
        }
        let Some(events) = events else {
            return Default::default();
        };
        let Ok(state) = StateStore::rebuild(events) else {
            self.status.insert("events", "invalid_lifecycle");
            self.review = true;
            return Default::default();
        };
        if let Some(stored) = stored {
            self.review |= state != stored;
            self.status.insert(
                "state",
                if state == stored {
                    "matches"
                } else {
                    "mismatch"
                },
            );
        }
        // Reuse the model reconciler's terminal and identity checks. A matching
        // token settlement alone does not establish a complete model history.
        let evidence_available = matches!(
            models["status"].as_str(),
            Some("reconciled" | "unresolved" | "no_evidence")
        );
        let coverage: BTreeMap<_, _> = models["by_task"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|row| {
                let unresolved = row["unresolved"].as_bool()?;
                let complete = row["evidence_complete"].as_bool().unwrap_or(!unresolved);
                Some((row["task_run_ref"].as_str()?, (complete, unresolved)))
            })
            .collect();
        let accounting = if evidence_available {
            accounting::index(events, calls, failures)
        } else {
            // Invalid journals cannot establish a token mismatch. Event-only
            // conflicts are still independently observable.
            accounting::index(events, None, None)
        };
        let runs = state
            .task_runs()
            .map(|run| {
                self.review |= run.status != TaskRunStatus::Succeeded;
                let run_ref = reference(&run.task_run_id);
                let tokens = run.reported_token_budget();
                let mut charges = accounting
                    .get(run.task_run_id.as_str())
                    .copied()
                    .unwrap_or_default();
                charges.conflict |= charges.total != run.budget.model_calls_used as usize;
                let missing = tokens.map(|_| charges.without_settlement);
                let without_evidence = evidence_available.then_some(charges.without_evidence);
                let (complete, needs_review) = coverage
                    .get(run_ref.as_str())
                    .copied()
                    .unwrap_or((charges.total == 0, charges.total != 0));
                let evidence_incomplete = charges.without_start != 0
                    || missing.is_some_and(|n| n != 0)
                    || without_evidence != Some(0)
                    || !complete
                    || charges.conflict;
                // A provider's counters may contradict each other even when
                // every journal agrees. Keep the local debit visible for review.
                let unresolved = evidence_incomplete
                    || needs_review
                    || tokens.is_some_and(|b| b.blocked().is_some());
                self.review |= unresolved;
                let mut row = json!({
                    "task_ref": reference(&run.task_id),
                    "task_run_ref": run_ref,
                    "object_version": run.object_version,
                    "budget": run.budget,
                    "reported_token_budget": tokens.map(|b| json!({
                        "limit": b.limit(),
                        "known_input_tokens": b.known_input_tokens(),
                        "known_output_tokens": b.known_output_tokens(),
                        "known_total_tokens": b.known_total_tokens(),
                        "settled_calls": b.records().len(),
                        "blocked": b.blocked(),
                    })),
                    "model_accounting": {
                        "charged_calls": charges.total,
                        "without_start": charges.without_start,
                        "without_settlement": missing,
                        "without_evidence": without_evidence,
                        "conflict": charges.conflict,
                        "review_required": unresolved,
                    },
                    "parent_attempt_ref": run.attempts.last()
                        .and_then(|a| a.parent_attempt_id.as_deref()).map(reference),
                    "status": run.status,
                    "current_attempt_ref": run.current_attempt_id.as_deref().map(reference),
                    "attempt_status": run.attempts.last().map(|attempt| attempt.status),
                    "attempts_used": run.budget.attempts_used,
                    "max_attempts": run.budget.max_attempts,
                    "liveness": "unknown",
                });
                // A dispatch charge does not establish delivery or actual cost.
                if let Some(claim) = run.repair_claim() {
                    self.review = true;
                    let status = if run.repair_dispatch().is_some() {
                        "dispatch_pending"
                    } else {
                        "reserved"
                    };
                    let mut reservation = json!({
                        "status": status,
                        "model_call_ref": reference(&claim.model_call_id),
                        "failure_sequence": claim.failure_sequence,
                        "reserved_nusd": claim.reserved_nusd,
                        "review_required": true,
                    });
                    // Replay verifies the tariff. Model coverage must also corroborate
                    // the sole outcome, all six counters and the response digest.
                    if let Some(settled) = run
                        .repair_settlement()
                        .filter(|_| charges.total == 1 && !evidence_incomplete)
                    {
                        reservation["status"] = json!("locally_settled");
                        reservation["local_charge_nusd"] = json!(settled.local_charge_nusd);
                        reservation["usage_uncertain"] = json!(settled.usage_uncertain);
                        reservation["cache_estimated"] = json!(settled.cache_estimated);
                        reservation["overrun"] = json!(settled.overrun);
                    }
                    row["repair_reservation"] = reservation;
                }
                if let Some(publication) = run.repair_publication() {
                    self.review = true;
                    row["repair_publication"] = json!({
                        "status": "started",
                        "start_sequence": publication.sequence,
                        "review_required": true,
                        "outcome": "unknown",
                    });
                }
                if let Some(build) = run.repair_build() {
                    self.review = true;
                    row["repair_build"] = json!({
                        "status": "started",
                        "start_sequence": build.sequence,
                        "review_required": true,
                        "outcome": "unknown",
                    });
                }
                if let Some(test) = run.repair_test() {
                    self.review = true;
                    row["repair_test"] = json!({
                        "status": "started",
                        "start_sequence": test.sequence,
                        "review_required": true,
                        "outcome": "unknown",
                    });
                }
                row
            })
            .collect();
        self.review |= state.loops().next().is_none()
            || state.steps().any(|s| s.status == LoopStepStatus::Running);
        let mut attempts = BTreeMap::new();
        for event in events {
            if let (Some(run), Some(task), Some(id)) =
                (&event.loop_run_id, &event.task_run_id, &event.attempt_id)
            {
                attempts.insert((run, task), id.as_str());
            }
        }
        let loops = state.loops().map(|row| {
            self.review |= row.status != LoopStatus::Completed;
            let step = row.current_step_id.as_deref().and_then(|id| state.step(&row.loop_run_id, id));
            json!({
                "loop_ref": reference(&row.loop_run_id), "task_run_ref": reference(&row.task_run_id),
                "last_observed_attempt_ref": attempts.get(&(&row.loop_run_id, &row.task_run_id)).copied().map(reference),
                "step_ref": row.current_step_id.as_deref().map(reference),
                "step_status": step.map(|s| s.status), "last_sequence_no": row.last_sequence_no,
                "status": row.status, "manual_takeover": row.manual_takeover, "liveness": "unknown",
            })
        }).collect();
        (loops, runs)
    }

    fn approvals(&mut self, path: &Path, now: DateTime<Utc>) -> Vec<Value> {
        let grants = self
            .read("approvals", path, AUDIT_CAP, |bytes| {
                reconcile::decode_approvals(&reconcile::lines(bytes)?)
            })
            .unwrap_or_default();
        grants
            .into_values()
            .map(|row| {
                self.review |= matches!(
                    row.status,
                    ApprovalStatus::Pending | ApprovalStatus::Approved | ApprovalStatus::Consumed
                );
                let time_status = approval_time_status(&row, now);
                self.review |= time_status == "future_record";
                json!({
                    "request_ref": reference(&row.request.request_id),
                    "task_run_ref": reference(&row.request.task_run_id), "status": row.status,
                    "scope": row.scope, "past_expiry": row.request.expires_at <= now,
                    "time_status": time_status,
                    "expiry_confidence": "wall_clock_only",
                    "authorization_time_verified": false,
                    "outcome": "unknown",
                })
            })
            .collect()
    }

    fn commands(&mut self, path: &Path) -> Vec<Value> {
        let inbox = self
            .read("commands", path, AUDIT_CAP, |bytes| {
                let (rows, valid) = reconcile::decode_commands(&reconcile::lines(bytes)?)?;
                valid
                    .then_some(rows)
                    .ok_or(RecoveryInputError::InvalidRecord)
            })
            .unwrap_or_default();
        let mut entries: Vec<_> = inbox.into_values().collect();
        entries.sort_by(|a, b| a.command.command_id.cmp(&b.command.command_id));
        entries.into_iter().map(|row| {
            let cmd = row.command;
            // The inbox can say Applied before the final receipt is durable.
            // Cold start has no per-run RecoveryState to reconcile that chain.
            let applied_rejection = row.status == CommandStatus::Applied
                && cmd.command_kind == CommandKind::RejectAction;
            self.review |= matches!(row.status, CommandStatus::Pending | CommandStatus::Classified | CommandStatus::WaitingHuman | CommandStatus::Conflict)
                || applied_rejection
                || (row.status == CommandStatus::Applied && matches!(cmd.command_kind, CommandKind::Pause | CommandKind::Cancel | CommandKind::Takeover));
            let mut entry = json!({
                "command_ref": reference(&cmd.command_id), "loop_ref": reference(&cmd.loop_run_id),
                "task_run_ref": reference(&cmd.task_run_id), "kind": cmd.command_kind, "status": row.status,
            });
            if applied_rejection {
                entry["approval_ref"] = json!(cmd.rejection_target().map(reference));
            }
            entry
        }).collect()
    }

    fn agents(&mut self, path: &Path, now: u64, timeout: u64) -> Vec<Value> {
        let watches = self
            .read("agents", path, 8 * 1024 * 1024 + 1, |bytes| {
                let watches: Vec<AgentWatch> = decode_strict(bytes)?;
                let mut ids = BTreeSet::new();
                for row in &watches {
                    if row.validate().is_err() || !ids.insert(row.task_id()) {
                        return Err(RecoveryInputError::InvalidRecord);
                    }
                }
                Ok(watches)
            })
            .unwrap_or_default();
        watches.iter().map(|watch| {
            let row = watch.report(now, timeout);
            self.review |= row.status != WatchStatus::Completed || row.paused || row.side_effect_unknown;
            json!({
                "agent_ref": reference(&row.agent_id), "task_ref": reference(&row.task_id),
                "attempt_ref": row.delegation.as_ref().map(|d| reference(&d.attempt_id)),
                "phase": row.delegation.map(|d| d.phase), "status": row.status,
                "approval_ref": row.pending_approval_id.as_deref().map(reference),
                "paused": row.paused, "lost": row.lost, "side_effect_unknown": row.side_effect_unknown,
            })
        }).collect()
    }
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn check_build_projection(config: &RuntimeConfig, events: &[EventEnvelope]) {
    let mut sources = Sources::default();
    let (_, runs) = sources.projection(
        &config.state_path(),
        Some(events),
        Some(&[]),
        Some(&[]),
        &json!({"status": "no_evidence", "by_task": []}),
    );
    let mut builds = runs.iter().filter(|row| row.get("repair_build").is_some());
    let run = builds.next().expect("repair build missing from report");
    assert!(builds.next().is_none());
    assert_eq!(
        run["repair_build"],
        json!({
            "status": "started", "start_sequence": 20,
            "outcome": "unknown", "review_required": true,
        })
    );
    assert!(sources.review);
    assert_eq!(run["repair_publication"]["status"], "started");
    assert_eq!(run["repair_publication"]["start_sequence"], 11);
    assert_eq!(run["repair_reservation"]["status"], "dispatch_pending");
    assert_eq!(run["repair_reservation"]["review_required"], true);
    if let Some(start) = events
        .iter()
        .find(|event| event.event_type == "task_run_repair_test_started")
    {
        assert_eq!(run["task_run_ref"], reference(&start.aggregate_id));
        assert_eq!(
            run["repair_test"],
            json!({
                "status": "started", "start_sequence": start.sequence_no.unwrap(),
                "outcome": "unknown", "review_required": true,
            })
        );
        assert_eq!(run["budget"]["steps_used"], 4);
        assert_eq!(run["budget"]["tool_calls_used"], 3);
        assert_eq!(run["budget"]["model_calls_used"], 1);
        assert_eq!(run["attempts_used"], 2);
    } else {
        assert!(run.get("repair_test").is_none());
    }
}

/// The model summarizer receives private evidence and must emit only safe diagnostic metadata.
pub fn inspect(
    config_path: &Path,
    timeout: u64,
    summarize_models: impl FnOnce(
        Option<&[EventEnvelope]>,
        Option<&[ModelCallRecord]>,
        Option<&[ModelCallFailureRecord]>,
    ) -> (Value, bool),
) -> Result<(Value, bool), &'static str> {
    if timeout == 0 {
        return Err("invalid heartbeat timeout");
    }
    let bytes = bounded_bytes(config_path, RECORD_CAP).map_err(|_| "configuration unavailable")?;
    let config = RuntimeConfig::from_json_str(
        std::str::from_utf8(&bytes).map_err(|_| "invalid configuration")?,
    )
    .map_err(|_| "invalid configuration")?;
    let now = Utc::now();
    let mut sources = Sources::default();
    let events = sources.read("events", &config.events_path(), EVENT_CAP, |bytes| {
        reconcile::decode_events(&reconcile::lines(bytes)?)
    });
    let approvals = sources.approvals(&config.approvals_path(), now);
    let commands = sources.commands(&config.commands_path());
    let agents = sources.agents(
        &config.events_path().with_file_name("agent-watch.json"),
        now.timestamp_millis().max(0) as u64,
        timeout,
    );
    let [success, failure, _, _] = ModelCallStore::storage_paths_for(config.model_calls_path());
    let calls = sources.journal("model_calls", &success);
    let failures = sources.journal("model_failures", &failure);
    let (models, model_review) =
        summarize_models(events.as_deref(), calls.as_deref(), failures.as_deref());
    let (loops, runs) = sources.projection(
        &config.state_path(),
        events.as_deref(),
        calls.as_deref(),
        failures.as_deref(),
        &models,
    );
    let tools = sources.journal("tools", &config.tool_calls_path());
    let effects = sources.journal("side_effects", &config.side_effects_path());
    let checkpoints = sources.journal("checkpoints", &config.checkpoints_path());
    let (mut actions, action_review) = actions::summarize(
        tools.as_deref().unwrap_or_default(),
        effects.as_deref().unwrap_or_default(),
    );
    let tool_gap = events
        .as_deref()
        .zip(tools.as_deref())
        .map(|(history, rows)| actions::tool_event_gap(history, rows));
    actions["tool_event_gap"] = json!(tool_gap);
    let markdown = actions::markdown_checkpoints(
        &config.project_ref,
        events.as_deref(),
        tools.as_deref(),
        effects.as_deref(),
        checkpoints.as_deref(),
    );
    sources.review |= !markdown.is_empty();
    actions["pending_markdown_checkpoints"] = json!(markdown);
    // A recovery notice can survive even when the following ledger append
    // did not. Neither a terminal loop nor an empty ledger resolves it.
    let alerts = events.as_deref().map(|history| {
        history
            .iter()
            .filter(|event| {
                matches!(
                    event.event_type.as_str(),
                    "workspace_recovery_required"
                        | "side_effect_uncertain"
                        | "workspace_snapshot_restore_approval_consume_uncertain"
                )
            })
            .map(|event| {
                json!({
                    "kind": event.event_type, "sequence_no": event.sequence_no,
                    "loop_ref": event.loop_run_id.as_deref().map(reference),
                    "task_run_ref": event.task_run_id.as_deref().map(reference),
                })
            })
            .collect::<Vec<_>>()
    });
    sources.review |= alerts.as_ref().is_none_or(|rows| !rows.is_empty());
    actions["recovery_alerts"] = json!(alerts);
    let review = sources.review || model_review || action_review || tool_gap != Some(false);
    let report = json!({
        "schema_version": 1, "mode": "diagnostic_only", "review_required": review,
        "execution_resumed": false, "resume_authorized": false,
        "complete_recovery_coverage": false, "cross_store_atomic": false,
        "sources": sources.status, "heartbeat_timeout_ms": timeout,
        "loops": loops, "task_runs": runs, "approvals": approvals, "commands": commands, "agents": agents,
        "models": models, "actions": actions,
    });
    Ok((report, review))
}

#[cfg(test)]
mod approval_time_tests {
    use super::*;
    use crate::approval_contract::{ApprovalRequest, ApprovalScope};
    use chrono::{Duration, TimeZone};

    #[test]
    fn sampled_time_detects_future_creation_and_resolution_at_full_precision() {
        let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let request = ApprovalRequest::at(
            "request",
            "project",
            "loop",
            "task",
            "tool",
            "capability",
            "metadata_only",
            "private",
            now,
            now + Duration::minutes(1),
        )
        .unwrap();
        let mut row = ApprovalRecord {
            request,
            status: ApprovalStatus::Approved,
            scope: Some(ApprovalScope::Once),
            resolved_at: Some(now),
        };
        assert_eq!(approval_time_status(&row, now), "not_detected");
        row.request.created_at = now + Duration::nanoseconds(1);
        assert_eq!(approval_time_status(&row, now), "future_record");
        row.request.created_at = now - Duration::seconds(1);
        row.resolved_at = Some(now + Duration::nanoseconds(1));
        assert_eq!(approval_time_status(&row, now), "future_record");
        row.resolved_at = None;
        assert_eq!(approval_time_status(&row, now), "not_detected");
    }

    #[test]
    fn consumed_future_decision_and_expiry_nanosecond_boundaries() {
        let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("approvals.jsonl");
        for (offset, expired, decision_offset, time_status) in [
            (-1, true, -1_000_000_000, "not_detected"),
            (0, true, -1_000_000_000, "not_detected"),
            (1, false, -1_000_000_000, "not_detected"),
            (60_000_000_000, false, 1, "future_record"),
        ] {
            let request = ApprovalRequest::at(
                "request",
                "project",
                "loop",
                "task",
                "tool",
                "capability",
                "metadata_only",
                "private",
                now - Duration::minutes(1),
                now + Duration::nanoseconds(offset),
            )
            .unwrap();
            let mut pending = ApprovalRecord {
                request,
                status: ApprovalStatus::Pending,
                scope: None,
                resolved_at: None,
            };
            let mut bytes = serde_json::to_vec(&pending).unwrap();
            bytes.push(b'\n');
            pending.status = ApprovalStatus::Approved;
            pending.scope = Some(ApprovalScope::Once);
            pending.resolved_at = Some(now + Duration::nanoseconds(decision_offset));
            bytes.extend(serde_json::to_vec(&pending).unwrap());
            bytes.push(b'\n');
            pending.status = ApprovalStatus::Consumed;
            bytes.extend(serde_json::to_vec(&pending).unwrap());
            bytes.push(b'\n');
            std::fs::write(&path, bytes).unwrap();
            let mut sources = Sources::default();
            let rows = sources.approvals(&path, now);
            assert_eq!(sources.status["approvals"], "complete");
            assert!(sources.review);
            assert_eq!(rows[0]["status"], "consumed");
            assert_eq!(rows[0]["time_status"], time_status);
            assert_eq!(rows[0]["past_expiry"], expired);
            assert_eq!(rows[0]["expiry_confidence"], "wall_clock_only");
            assert_eq!(rows[0]["authorization_time_verified"], false);
        }
    }
}
