//! Read-only reconciliation of the original and repaired test evidence.
use super::*;
use crate::domain::repair_terminal::{self, RepairTerminalEvidence, RepairTerminalRun};
use crate::loop_controller::empty_sum::repair_pair::{matches_repair, TestVerdict};
use crate::model_call_store::{ExistingModelOutcome, ModelCallStore, ModelCallStoreError};

fn same_full_recipe(before: &Value, after: &Value) -> bool {
    matches!((before.get("recipe"), after.get("recipe")),
        (Some(Value::Object(left)), Some(Value::Object(right))) if !left.is_empty() && left == right)
}

fn ordered_test_start(
    resolved: DateTime<Utc>,
    occurred: DateTime<Utc>,
    recorded: DateTime<Utc>,
    planned: DateTime<Utc>,
    started: DateTime<Utc>,
    expires: DateTime<Utc>,
) -> bool {
    resolved <= occurred
        && occurred <= recorded
        && recorded <= planned
        && planned <= started
        && started < expires
}

// Constructed only after the locked inspection has reconciled both runs.
// It does not by itself authorize closure or authenticate later snapshots.
pub(super) struct VerifiedRepair {
    task_run_id: String,
    attempt_id: Option<String>,
    model_call_id: String,
    failure_sequence: u64,
    claim_sequence: u64,
    dispatch_sequence: u64,
    model_terminal_sequence: u64,
    settlement_sequence: u64,
    publication_start_sequence: u64,
    publication_completion_sequence: u64,
    build_start_sequence: u64,
    test_start_sequence: u64,
    verification_key: String,
    publication_sha256: String,
    recipe_sha256: String,
    before: ProductRun,
    after: ProductRun,
}

fn terminal_prefix(events: &[EventEnvelope], root: &str) -> Option<&'static str> {
    let identities = [
        (
            format!("{root}:repair:verified"),
            "task_run_repair_verified",
        ),
        (
            format!("{root}:repair:attempt_finished"),
            "attempt_finished",
        ),
        (
            format!("{root}:repair:task_run_succeeded"),
            "task_run_succeeded",
        ),
    ];
    let mut found: [Option<&EventEnvelope>; 3] = [None, None, None];
    for event in events {
        for (index, (event_id, event_type)) in identities.iter().enumerate() {
            if event.event_id == *event_id {
                if found[index].is_some()
                    || event.event_type != *event_type
                    || event.task_run_id.as_deref() != Some(root)
                    || event.aggregate_type != "task_run"
                    || event.aggregate_id != root
                    || event.correlation_id != root
                {
                    return None;
                }
                found[index] = Some(event);
            }
        }
    }
    let adjacent = |before: &EventEnvelope, after: &EventEnvelope| {
        before
            .sequence_no
            .zip(after.sequence_no)
            .is_some_and(|(before, after)| before.checked_add(1) == Some(after))
    };
    match found {
        [None, None, None] => Some("none"),
        [Some(_), None, None] => Some("evidence_only"),
        [Some(verified), Some(attempt), None] if adjacent(verified, attempt) => {
            Some("evidence_and_attempt")
        }
        [Some(verified), Some(attempt), Some(succeeded)]
            if adjacent(verified, attempt) && adjacent(attempt, succeeded) =>
        {
            Some("closed")
        }
        _ => None,
    }
}

impl VerifiedRepair {
    fn report(self, terminal_prefix: &str) -> Value {
        json!({
            "schema":"empty-sum-v1:repair-verification:1",
            "status":"repair_verified", "baseline_kind":"pre_publication_failure",
            "task_run_id":self.task_run_id,
            "attempt_id":self.attempt_id,
            "failure_sequence":self.failure_sequence,
            "test_start_sequence":self.test_start_sequence,
            "publication_sha256":self.publication_sha256,
            "before":self.before, "after":self.after, "task_closed":false,
            "terminal_prefix":terminal_prefix,
        })
    }
}

/// Invoke the consumer before releasing the event and approval history locks.
pub(super) fn with_verified_repair<T>(
    input: RepairReview<'_>,
    publication: &str,
    key: &str,
    build: &str,
    test: &str,
    finish: impl FnOnce(&RuntimeConfig, &PinnedApprovalLedger<'_>, VerifiedRepair) -> Option<T>,
) -> Option<T> {
    with_history(
        &input,
        publication,
        Selection::Inspect { key, build, test },
        |config, ledger, candidate, before, original| {
            let intent = &candidate.intent;
            // Revalidate the original build while the same event and approval
            // locks are held. The earlier ProductRun lacks the full recipe.
            if original.sha256 != before.build_intent_sha256
                || original.sha256 != input.expected_build
            {
                return None;
            }
            let original_dir = build_directory(original, ledger)?;
            let original_verified = verified_build(original, ledger, input.key, original_dir)?;
            if original_verified.intent["built_sha256"] != before.build_receipt_sha256
                || !same_full_recipe(&original.metadata, &intent.metadata)
            {
                return None;
            }
            let dir = build_directory(intent, ledger)?;
            let verified = verified_build(intent, ledger, key, dir)?;
            if verified.sha256 != test {
                return None;
            }
            no_cross_key_test_approval(ledger.records, &verified.intent)?;
            let request = test_request(intent, key, test)?;
            let grant = ledger.records.get(&request.request_id)?;
            let resolved = consumed_approval_resolved_at(ledger, &request)?;
            if grant.request.created_at < verified.completed_at {
                return None;
            }
            let build_request = build_request(intent, key, build)?;
            let completed = intent.metadata["completion_sequence"].as_u64()?;
            let publication_end = ledger
                .events
                .get(usize::try_from(completed.checked_sub(1)?).ok()?)?;
            let completed_at = publication_end.recorded_at.parse::<DateTime<Utc>>().ok()?;
            if ledger
                .records
                .get(&build_request.request_id)?
                .request
                .created_at
                < completed_at
            {
                return None;
            }
            if ledger.records.values().any(|row| {
                let prior = &row.request;
                prior.request_id != request.request_id
                    && prior.request_id != build_request.request_id
                    && (prior.session_id == request.session_id
                        || prior.task_run_id == request.task_run_id
                        || prior.capability == request.capability
                        || prior.capability == build_request.capability)
            }) {
                return None;
            }
            let start = candidate.run.repair_test()?;
            let event = ledger
                .events
                .get(usize::try_from(start.sequence.checked_sub(1)?).ok()?)?;
            let occurred = event.occurred_at.parse::<DateTime<Utc>>().ok()?;
            let recorded = event.recorded_at.parse::<DateTime<Utc>>().ok()?;
            let (planned, _) = read(&verified.dir.join("test"), "planned.json")?;
            let (started, _) = read(&verified.dir.join("test"), "started.json")?;
            let planned = timestamp(&planned, "planned_at")?;
            let started = timestamp(&started, "started_at")?;
            if !ordered_test_start(
                resolved,
                occurred,
                recorded,
                planned,
                started,
                grant.request.expires_at,
            ) {
                return None;
            }
            let after = test_result(intent, ledger, key, &verified)?.tested?;
            if !matches_repair(&before, &after)
                || before.build_receipt_sha256 == after.build_receipt_sha256
                || before.artifact_sha256 == after.artifact_sha256
                || before.test_receipt_sha256 == after.test_receipt_sha256
            {
                return None;
            }
            let root = candidate.run.task_run_id.as_str();
            let claim = candidate.run.repair_claim()?;
            let dispatch = candidate.run.repair_dispatch()?;
            let settlement = candidate.run.repair_settlement()?;
            let publication_start = candidate.run.repair_publication()?;
            let build_start = candidate.run.repair_build()?;
            let claim_event = {
                let mut rows = ledger.events.iter().filter(|event| {
                    event.event_type == "attempt_started"
                        && event.event_id == format!("{root}:repair-claim:1")
                });
                let event = rows.next()?;
                if rows.next().is_some() {
                    return None;
                }
                event
            };
            let settlement_event = {
                let mut rows = ledger.events.iter().filter(|event| {
                    event.event_type == "task_run_model_settled"
                        && event.event_id == format!("{root}:repair:model_settled")
                });
                let event = rows.next()?;
                if rows.next().is_some() {
                    return None;
                }
                event
            };
            let recipe = intent.metadata.get("recipe")?;
            let recipe_sha256 = empty_sum::digest(&serde_json::to_vec(recipe).ok()?);
            if build_start.verification_key != key
                || publication_start.sequence.checked_add(8) != Some(completed)
                || candidate.run.repair_test()?.sequence != start.sequence
            {
                return None;
            }
            let verified = VerifiedRepair {
                task_run_id: candidate.run.task_run_id.clone(),
                attempt_id: candidate.run.current_attempt_id.clone(),
                model_call_id: claim.model_call_id.clone(),
                failure_sequence: claim.failure_sequence,
                claim_sequence: claim_event.sequence_no?,
                dispatch_sequence: dispatch.sequence,
                model_terminal_sequence: settlement.terminal_sequence,
                settlement_sequence: settlement_event.sequence_no?,
                publication_start_sequence: publication_start.sequence,
                publication_completion_sequence: completed,
                build_start_sequence: build_start.sequence,
                test_start_sequence: start.sequence,
                verification_key: build_start.verification_key.clone(),
                publication_sha256: publication.to_owned(),
                recipe_sha256,
                before,
                after,
            };
            finish(config, ledger, verified)
        },
    )
}

fn unique_event<'a>(
    events: &'a [EventEnvelope],
    event_type: &str,
    event_id: &str,
) -> Option<&'a EventEnvelope> {
    let mut rows = events
        .iter()
        .filter(|event| event.event_type == event_type && event.event_id == event_id);
    let event = rows.next()?;
    rows.next().is_none().then_some(event)
}

fn terminal_run(product: &ProductRun) -> Option<RepairTerminalRun> {
    let verdict = match product.verdict {
        TestVerdict::Failed => "failed",
        TestVerdict::Passed => "passed",
    };
    Some(RepairTerminalRun {
        source_sha256: product.source_sha256.clone(),
        build_intent_sha256: product.build_intent_sha256.clone(),
        build_receipt_sha256: product.build_receipt_sha256.clone(),
        artifact_sha256: product.artifact_sha256.clone(),
        test_intent_sha256: product.test_intent_sha256.clone(),
        test_receipt_sha256: product.test_receipt_sha256.clone(),
        verdict: verdict.into(),
        test_exit: product.test_exit,
    })
}

struct TerminalIdentity<'a> {
    root: &'a str,
    project: &'a str,
    task_id: &'a str,
    attempt_id: &'a str,
    timestamp: &'a str,
}

fn terminal_event(
    identity: &TerminalIdentity<'_>,
    event_id: String,
    event_type: &str,
    sequence: u64,
    payload: serde_json::Value,
) -> Option<EventEnvelope> {
    let mut event = EventEnvelope::new(
        "task_run",
        event_id,
        event_type,
        identity.root,
        identity.root,
        payload,
    )
    .ok()?;
    event.project_id = Some(identity.project.into());
    event.task_id = Some(identity.task_id.into());
    event.task_run_id = Some(identity.root.into());
    event.attempt_id = Some(identity.attempt_id.into());
    event.sequence_no = Some(sequence);
    event.occurred_at = identity.timestamp.into();
    event.recorded_at = identity.timestamp.into();
    Some(event)
}

fn terminal_events(
    run: &crate::domain::TaskRun,
    project: &str,
    evidence: &RepairTerminalEvidence,
    evidence_sequence: u64,
    timestamp: &str,
) -> Option<[EventEnvelope; 3]> {
    let root = run.task_run_id.as_str();
    let child = run.attempts.get(1)?;
    if run.attempts.len() != 2
        || run.current_attempt_id.as_deref() != Some(child.attempt_id.as_str())
        || child.status != crate::domain::AttemptStatus::Running
    {
        return None;
    }
    let mut evidence_refs = child.evidence_refs.clone();
    evidence_refs.push(repair_terminal::evidence_ref(root, evidence_sequence));
    let identity = TerminalIdentity {
        root,
        project,
        task_id: &run.task_id,
        attempt_id: &child.attempt_id,
        timestamp,
    };
    let verified = terminal_event(
        &identity,
        format!("{root}:repair:verified"),
        "task_run_repair_verified",
        evidence_sequence,
        serde_json::to_value(evidence).ok()?,
    )?;
    let finished = terminal_event(
        &identity,
        format!("{root}:repair:attempt_finished"),
        "attempt_finished",
        evidence_sequence.checked_add(1)?,
        json!({
            "status":"succeeded",
            "verification_status":repair_terminal::VERIFIED_STATUS,
            "artifact_refs":[],
            "evidence_refs":evidence_refs,
        }),
    )?;
    let succeeded = terminal_event(
        &identity,
        format!("{root}:repair:task_run_succeeded"),
        "task_run_succeeded",
        evidence_sequence.checked_add(2)?,
        json!({}),
    )?;
    Some([verified, finished, succeeded])
}

/// Close one already verified repair with a contiguous evidence/attempt/task
/// terminal batch. Every fact is rederived under the event, approval and model
/// call locks; no build, test, model call or project approval is repeated.
pub fn close_repair_verification(
    input: RepairReview<'_>,
    publication: &str,
    key: &str,
    build: &str,
    test: &str,
) -> Option<Value> {
    let workspace = input.workspace;
    with_verified_repair(
        input,
        publication,
        key,
        build,
        test,
        |config, ledger, verified| {
            let root = verified.task_run_id.as_str();
            let terminal_ids = [
                format!("{root}:repair:verified"),
                format!("{root}:repair:attempt_finished"),
                format!("{root}:repair:task_run_succeeded"),
            ];
            if ledger
                .events
                .iter()
                .any(|event| terminal_ids.contains(&event.event_id))
            {
                return None;
            }
            let evidence_sequence = u64::try_from(ledger.events.len()).ok()?.checked_add(1)?;
            let state = StateStore::rebuild(ledger.events).ok()?;
            let run = state.task_run(root)?;
            let claim = run.repair_claim()?;
            let dispatch = run.repair_dispatch()?;
            let settlement = run.repair_settlement()?;
            let publication_start = run.repair_publication()?;
            let build_start = run.repair_build()?;
            let test_start = run.repair_test()?;
            let child = run.attempts.get(1)?;
            let workspace_ref = run.workspace_ref.as_deref()?;
            if run.status != crate::domain::TaskRunStatus::Running
                || run.finished_at.is_some()
                || run.repair_verified().is_some()
                || run.attempts.len() != 2
                || run.current_attempt_id.as_deref() != Some(child.attempt_id.as_str())
                || child.status != crate::domain::AttemptStatus::Running
                || verified.attempt_id.as_deref() != Some(child.attempt_id.as_str())
                || claim.model_call_id != verified.model_call_id
                || dispatch.sequence != verified.dispatch_sequence
                || settlement.terminal_sequence != verified.model_terminal_sequence
                || publication_start.sequence != verified.publication_start_sequence
                || publication_start.publication_sha256 != verified.publication_sha256
                || publication_start.sequence.checked_add(8)
                    != Some(verified.publication_completion_sequence)
                || build_start.sequence != verified.build_start_sequence
                || build_start.verification_key != verified.verification_key
                || test_start.sequence != verified.test_start_sequence
                || test_start.test_intent_sha256 != verified.after.test_intent_sha256
                || verified.before.workspace_root_hash != workspace_ref
                || verified.after.workspace_root_hash != workspace_ref
                || verified.before.test_definition_sha256 != verified.after.test_definition_sha256
                || verified.before.test_input_sha256 != verified.after.test_input_sha256
                || verified.before.oracle_sha256 != verified.after.oracle_sha256
                || publication_start.after_sha256 != verified.after.source_sha256
            {
                return None;
            }
            let fixed = empty_sum::fixed_inputs();
            crate::workspace_read::read_verified_published_files(
                workspace,
                crate::domain::repair_claim::TARGET,
                &verified.after.source_sha256,
                Some(&fixed),
                workspace_ref,
            )?;
            if source_patch::identity(config, workspace).ok()? != workspace_ref {
                return None;
            }
            let start = unique_event(
                ledger.events,
                "model_call_started",
                &format!("{root}:repair:model_started"),
            )?;
            let terminal = unique_event(
                ledger.events,
                "model_call_completed",
                &format!("{root}:repair:model_completed"),
            )?;
            if terminal.sequence_no? != verified.model_terminal_sequence {
                return None;
            }
            let store = ModelCallStore::open(config.model_calls_path()).ok()?;
            let local_charge_nusd = settlement.local_charge_nusd;
            let report = store
                .with_existing_outcome(root, &verified.model_call_id, |outcome| {
                    let ExistingModelOutcome::Success(row) = outcome else {
                        return Err(ModelCallStoreError::SnapshotUnavailable);
                    };
                    crate::model_call_store::repair::check_response(
                        &config.project_ref,
                        run,
                        start,
                        terminal,
                        row,
                    )
                    .ok_or(ModelCallStoreError::SnapshotUnavailable)?;
                    let before =
                        terminal_run(&verified.before).ok_or(ModelCallStoreError::SnapshotUnavailable)?;
                    let after =
                        terminal_run(&verified.after).ok_or(ModelCallStoreError::SnapshotUnavailable)?;
                    let evidence = RepairTerminalEvidence {
                        schema: repair_terminal::SCHEMA.into(),
                        failure_sequence: verified.failure_sequence,
                        claim_sequence: verified.claim_sequence,
                        dispatch_sequence: verified.dispatch_sequence,
                        model_terminal_sequence: verified.model_terminal_sequence,
                        settlement_sequence: verified.settlement_sequence,
                        model_call_id: verified.model_call_id.clone(),
                        publication_start_sequence: verified.publication_start_sequence,
                        publication_completion_sequence: verified.publication_completion_sequence,
                        publication_sha256: verified.publication_sha256.clone(),
                        build_start_sequence: verified.build_start_sequence,
                        test_start_sequence: verified.test_start_sequence,
                        publication_approval_id: format!("publish-{root}:source:approval"),
                        build_approval_id: format!(
                            "verify-{}:build:approval",
                            verified.verification_key
                        ),
                        test_approval_id: format!(
                            "verify-{}:test:approval",
                            verified.verification_key
                        ),
                        workspace_ref: verified.after.workspace_root_hash.clone(),
                        candidate_sha256: verified.after.source_sha256.clone(),
                        recipe_sha256: verified.recipe_sha256.clone(),
                        test_definition_sha256: verified.after.test_definition_sha256.clone(),
                        test_input_sha256: verified.after.test_input_sha256.clone(),
                        oracle_sha256: verified.after.oracle_sha256.clone(),
                        before,
                        after,
                    };
                    evidence
                        .validate_local(evidence_sequence)
                        .ok()
                        .ok_or(ModelCallStoreError::SnapshotUnavailable)?;
                    if run
                        .reported_token_budget
                        .as_ref()
                        .is_none_or(|tokens| !crate::state_store::reported_tokens_settled(tokens))
                    {
                        return Err(ModelCallStoreError::SnapshotUnavailable);
                    }
                    let timestamp = chrono::Utc::now().to_rfc3339();
                    let events = terminal_events(
                        run,
                        &config.project_ref,
                        &evidence,
                        evidence_sequence,
                        &timestamp,
                    )
                    .ok_or(ModelCallStoreError::SnapshotUnavailable)?;
                    let projected = StateStore::replay(ledger.events.iter().chain(events.iter()))
                        .ok()
                        .ok_or(ModelCallStoreError::SnapshotUnavailable)?;
                    let closed = projected
                        .task_run(root)
                        .ok_or(ModelCallStoreError::SnapshotUnavailable)?;
                    if closed.status != crate::domain::TaskRunStatus::Succeeded
                        || closed.finished_at.is_none()
                        || closed.repair_verified().map(|value| value.sequence)
                            != Some(evidence_sequence)
                        || closed.repair_verified().map(|value| &value.evidence) != Some(&evidence)
                    {
                        return Err(ModelCallStoreError::SnapshotUnavailable);
                    }
                    let report = super::super::control::with_recheck_test_clear(
                        config,
                        root,
                        &verified.verification_key,
                        || {
                            if !ledger.can_append_original_events(3) {
                                return None;
                            }
                            ledger.append_original_events(&config.project_ref, &events)?;
                            let saved = projected.persist(config.state_path()).is_ok();
                            Some(json!({
                                "schema":"empty-sum-v1:repair-closure:1",
                                "status":"closed",
                                "task_run_id":root,
                                "attempt_id":child.attempt_id,
                                "repair_verified_sequence":evidence_sequence,
                                "attempt_finished_sequence":evidence_sequence.checked_add(1)?,
                                "task_run_succeeded_sequence":evidence_sequence.checked_add(2)?,
                                "publication_sha256":verified.publication_sha256,
                                "candidate_sha256":evidence.candidate_sha256,
                                "local_settlement_nusd":local_charge_nusd,
                                "actual_cost":"unknown",
                                "task_closed":true,
                                "state_projection":if saved {"updated"} else {"failed_or_uncertain"},
                            }))
                        },
                    )
                    .ok_or(ModelCallStoreError::SnapshotUnavailable)?;
                    Ok(report)
                })
                .ok()?;
            Some(report)
        },
    )
}

/// Reconcile existing records only. This neither closes the task nor runs code.
pub fn inspect_recheck(
    input: RepairReview<'_>,
    publication: &str,
    key: &str,
    build: &str,
    test: &str,
) -> Option<Value> {
    with_verified_repair(
        input,
        publication,
        key,
        build,
        test,
        |_, ledger, verified| {
            let prefix = terminal_prefix(ledger.events, &verified.task_run_id)?;
            Some(verified.report(prefix))
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approval_contract::{ApprovalRecord, ApprovalStatus};
    use crate::loop_controller::empty_sum::repair_pair::TestVerdict;

    #[test]
    fn typed_report_preserves_the_existing_inspection_output() {
        let time = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let product = |after: bool| ProductRun {
            project_id: "project".into(),
            publication_task_run_id: "root".into(),
            workspace_root_hash: digest(b"workspace"),
            source_sha256: if after {
                digest(b"after")
            } else {
                empty_sum::ORIGINAL.into()
            },
            test_definition_sha256: digest(b"definition"),
            test_input_sha256: digest(b"inputs"),
            oracle_sha256: digest(b"oracle"),
            build_intent_sha256: digest(if after {
                b"build-after"
            } else {
                b"build-before"
            }),
            build_receipt_sha256: digest(if after {
                b"receipt-after"
            } else {
                b"receipt-before"
            }),
            artifact_sha256: digest(if after {
                b"artifact-after"
            } else {
                b"artifact-before"
            }),
            test_intent_sha256: digest(if after { b"test-after" } else { b"test-before" }),
            test_receipt_sha256: digest(if after {
                b"result-after"
            } else {
                b"result-before"
            }),
            started_at: time,
            completed_at: time,
            verdict: if after {
                TestVerdict::Passed
            } else {
                TestVerdict::Failed
            },
            test_exit: if after { 0 } else { 101 },
        };
        let before = product(false);
        let after = product(true);
        assert!(matches_repair(&before, &after));
        let expected = json!({
            "schema":"empty-sum-v1:repair-verification:1",
            "status":"repair_verified", "baseline_kind":"pre_publication_failure",
            "task_run_id":"root", "attempt_id":"attempt",
            "failure_sequence":5, "test_start_sequence":21,
            "publication_sha256":"publication",
            "before":before, "after":after, "task_closed":false,
            "terminal_prefix":"none",
        });
        let report = VerifiedRepair {
            task_run_id: "root".into(),
            attempt_id: Some("attempt".into()),
            model_call_id: "call".into(),
            failure_sequence: 5,
            claim_sequence: 6,
            dispatch_sequence: 7,
            model_terminal_sequence: 9,
            settlement_sequence: 10,
            publication_start_sequence: 11,
            publication_completion_sequence: 19,
            build_start_sequence: 20,
            test_start_sequence: 21,
            verification_key: "key".into(),
            publication_sha256: "publication".into(),
            recipe_sha256: "recipe".into(),
            before,
            after,
        };
        let report = report.report("none");
        assert_eq!(
            serde_json::to_vec(&report).unwrap(),
            serde_json::to_vec(&expected).unwrap()
        );
    }

    #[test]
    fn full_recipe_comparison_rejects_runner_change_even_with_same_test_definition() {
        let original = json!({"recipe": {
            "probe": digest(b"probe"), "results": digest(b"results"),
            "oracle": digest(b"oracle"), "compiler": digest(b"compiler"),
            "runner": digest(b"runner"), "publication": digest(b"publication"),
            "calibration": digest(b"calibration")
        }});
        let mut repaired = original.clone();
        assert!(same_full_recipe(&original, &repaired));
        repaired["recipe"]["runner"] = json!(digest(b"different runner"));
        assert_eq!(original["recipe"]["probe"], repaired["recipe"]["probe"]);
        assert_eq!(original["recipe"]["results"], repaired["recipe"]["results"]);
        assert!(!same_full_recipe(&original, &repaired));
        repaired = original.clone();
        repaired["recipe"]
            .as_object_mut()
            .unwrap()
            .remove("compiler");
        assert!(!same_full_recipe(&original, &repaired));
        assert!(!same_full_recipe(&json!({}), &json!({})));
        assert!(!same_full_recipe(
            &json!({"recipe": {}}),
            &json!({"recipe": {}})
        ));
    }

    #[test]
    fn cross_key_approval_matches_only_the_same_build_receipts() {
        let intent = json!({
            "schema":"empty-sum-v1:repair-test:1",
            "project_id":"fixture", "verification_key":"first",
            "build_intent_sha256":digest(b"build"),
            "build_approval_request_id":"verify-first:build:approval",
            "planned_sha256":digest(b"plan"), "started_sha256":digest(b"started"),
            "built_sha256":digest(b"built"), "artifacts":{"checks":{"sha256":digest(b"program")}},
            "executor_sha256":digest(b"executor"), "oracle_sha256":digest(b"oracle"),
            "results_sha256":digest(b"results"), "artifact_policy":"local_build_receipt",
            "task_run_id":"root", "attempt_id":"root:attempt:2",
            "publication_sha256":digest(b"publication"), "build_start_sequence":20,
        });
        let make_record = |key: &str, value: &Value| {
            let session = format!("verify-{key}");
            let hash = digest(&serde_json::to_vec(value).unwrap());
            let now = Utc::now();
            ApprovalRecord {
                request: ApprovalRequest::at(
                    format!("{session}:test:approval"),
                    "fixture",
                    &session,
                    &session,
                    FIXED_TEST_TOOL,
                    format!("empty-sum-recheck-test-v1:{hash}"),
                    "metadata_only",
                    "synthetic",
                    now,
                    now + FIXED_BUILD_TTL,
                )
                .unwrap(),
                status: ApprovalStatus::Pending,
                scope: None,
                resolved_at: None,
            }
        };
        let original = make_record("first", &intent);
        let mut alternate = intent.clone();
        alternate["verification_key"] = json!("second");
        let conflict = make_record("second", &alternate);
        assert_ne!(original.request.capability, conflict.request.capability);
        let mut records =
            std::collections::BTreeMap::from([(original.request.request_id.clone(), original)]);
        assert!(no_cross_key_test_approval(&records, &intent).is_some());
        for status in [
            ApprovalStatus::Pending,
            ApprovalStatus::Approved,
            ApprovalStatus::Rejected,
            ApprovalStatus::Consumed,
            ApprovalStatus::Expired,
        ] {
            let mut row = conflict.clone();
            row.status = status;
            records.insert(row.request.request_id.clone(), row);
            assert!(no_cross_key_test_approval(&records, &intent).is_none());
        }
        records.remove(&conflict.request.request_id);

        // A real second build changes its approval binding and receipt hashes,
        // not just the test verification key.
        alternate["build_approval_request_id"] = json!("verify-second:build:approval");
        alternate["planned_sha256"] = json!(digest(b"other-plan"));
        alternate["started_sha256"] = json!(digest(b"other-started"));
        alternate["built_sha256"] = json!(digest(b"other-built"));
        let other_build = make_record("second", &alternate);
        records.insert(other_build.request.request_id.clone(), other_build);
        assert!(no_cross_key_test_approval(&records, &intent).is_some());
        alternate["build_intent_sha256"] = json!(digest(b"other-build"));
        let other_build = make_record("second", &alternate);
        records.insert(other_build.request.request_id.clone(), other_build);
        assert!(no_cross_key_test_approval(&records, &intent).is_some());

        let now = Utc::now();
        let build = ApprovalRequest::at(
            "verify-third:build:approval",
            "fixture",
            "verify-third",
            "verify-third",
            "build_empty_sum_v1",
            format!("empty-sum-recheck-build-v1:{}", digest(b"other-build")),
            "metadata_only",
            "synthetic",
            now,
            now + FIXED_BUILD_TTL,
        )
        .unwrap();
        records.insert(
            build.request_id.clone(),
            ApprovalRecord {
                request: build,
                status: ApprovalStatus::Pending,
                scope: None,
                resolved_at: None,
            },
        );
        assert!(no_cross_key_test_approval(&records, &intent).is_some());

        // A matching digest alone is not a competing recheck-test request.
        // Use a fresh set so an unrelated build row cannot mask a mistake.
        let mut alternate = intent.clone();
        alternate["verification_key"] = json!("second");
        let matching = make_record("second", &alternate);
        let mut mutations: Vec<ApprovalRecord> = Vec::new();
        let mut wrong_tool = matching.clone();
        wrong_tool.request.tool_id = "build_empty_sum_v1".into();
        mutations.push(wrong_tool);
        let mut wrong_capability = matching.clone();
        wrong_capability.request.capability.push('0');
        mutations.push(wrong_capability);
        let mut malformed_session = matching.clone();
        malformed_session.request.session_id = "verify--second".into();
        mutations.push(malformed_session);
        let mut same_key = matching.clone();
        same_key.request.session_id = "verify-first".into();
        mutations.push(same_key);
        for record in mutations {
            let rows =
                std::collections::BTreeMap::from([(record.request.request_id.clone(), record)]);
            assert!(no_cross_key_test_approval(&rows, &intent).is_some());
        }
        let rows =
            std::collections::BTreeMap::from([(matching.request.request_id.clone(), matching)]);
        assert!(no_cross_key_test_approval(&rows, &intent).is_none());
    }

    #[test]
    fn approved_test_start_must_follow_every_persisted_boundary() {
        let now = Utc::now();
        let mut times = [now; 6];
        times[5] += chrono::Duration::seconds(1);
        let valid = |v: &[DateTime<Utc>; 6]| ordered_test_start(v[0], v[1], v[2], v[3], v[4], v[5]);
        assert!(valid(&times));
        for index in 1..5 {
            let mut reversed = times;
            reversed[index] -= chrono::Duration::milliseconds(1);
            assert!(!valid(&reversed), "boundary {index}");
        }
        times[4] = times[5];
        assert!(!valid(&times));
    }
    #[test]
    fn terminal_prefix_classifies_contiguous_prefixes_and_rejects_gaps() {
        let event = |id: &str, kind: &str, sequence: u64| {
            let mut event = EventEnvelope::new(
                "task_run",
                format!("root:repair:{id}"),
                kind,
                "root",
                "root",
                json!({}),
            )
            .unwrap();
            event.task_run_id = Some("root".into());
            event.sequence_no = Some(sequence);
            event
        };
        let verified = event("verified", "task_run_repair_verified", 22);
        let attempt = event("attempt_finished", "attempt_finished", 23);
        let succeeded = event("task_run_succeeded", "task_run_succeeded", 24);
        assert_eq!(terminal_prefix(&[], "root"), Some("none"));
        assert_eq!(
            terminal_prefix(std::slice::from_ref(&verified), "root"),
            Some("evidence_only")
        );
        assert_eq!(
            terminal_prefix(&[verified.clone(), attempt.clone()], "root"),
            Some("evidence_and_attempt")
        );
        assert_eq!(
            terminal_prefix(
                &[verified.clone(), attempt.clone(), succeeded.clone()],
                "root"
            ),
            Some("closed")
        );
        assert_eq!(
            terminal_prefix(std::slice::from_ref(&attempt), "root"),
            None
        );
        assert_eq!(
            terminal_prefix(&[verified.clone(), succeeded.clone()], "root"),
            None
        );
        let mut gap = attempt.clone();
        gap.sequence_no = Some(24);
        assert_eq!(terminal_prefix(&[verified.clone(), gap], "root"), None);
        let mut duplicate = verified.clone();
        duplicate.sequence_no = Some(23);
        assert_eq!(
            terminal_prefix(&[verified.clone(), duplicate], "root"),
            None
        );
        let mut wrong_type = verified.clone();
        wrong_type.event_type = "other".into();
        assert_eq!(terminal_prefix(&[wrong_type], "root"), None);
    }
}
