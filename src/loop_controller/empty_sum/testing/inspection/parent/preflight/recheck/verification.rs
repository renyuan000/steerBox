//! Read-only reconciliation of the original and repaired test evidence.
use super::*;
use crate::loop_controller::empty_sum::repair_pair::matches_repair;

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
    failure_sequence: u64,
    test_start_sequence: u64,
    publication_sha256: String,
    before: ProductRun,
    after: ProductRun,
}

impl VerifiedRepair {
    fn report(self) -> Value {
        json!({
            "schema":"empty-sum-v1:repair-verification:1",
            "status":"repair_verified", "baseline_kind":"pre_publication_failure",
            "task_run_id":self.task_run_id,
            "attempt_id":self.attempt_id,
            "failure_sequence":self.failure_sequence,
            "test_start_sequence":self.test_start_sequence,
            "publication_sha256":self.publication_sha256,
            "before":self.before, "after":self.after, "task_closed":false,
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
    finish: impl FnOnce(&PinnedApprovalLedger<'_>, VerifiedRepair) -> Option<T>,
) -> Option<T> {
    with_history(
        &input,
        publication,
        Selection::Inspect { key, build, test },
        |_, ledger, candidate, before, original| {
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
            let verified = VerifiedRepair {
                task_run_id: candidate.run.task_run_id.clone(),
                attempt_id: candidate.run.current_attempt_id.clone(),
                failure_sequence: candidate.run.repair_claim()?.failure_sequence,
                test_start_sequence: start.sequence,
                publication_sha256: publication.to_owned(),
                before,
                after,
            };
            finish(ledger, verified)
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
    with_verified_repair(input, publication, key, build, test, |_, verified| {
        Some(verified.report())
    })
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
        });
        let report = VerifiedRepair {
            task_run_id: "root".into(),
            attempt_id: Some("attempt".into()),
            failure_sequence: 5,
            test_start_sequence: 21,
            publication_sha256: "publication".into(),
            before,
            after,
        }
        .report();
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
}
