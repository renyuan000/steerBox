//! Structural pairing for fixed-recipe repair evidence.
//!
//! The external claim validator checks supplied metadata only. Product pairs
//! use two independently inspected host runs, never a deserialized claim.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairExpectation {
    pub project_id: String,
    pub task_run_id: String,
    pub workspace_root_hash: String,
    pub test_definition_sha256: String,
    pub test_input_sha256: String,
    pub oracle_sha256: String,
    pub before_source_sha256: String,
    pub after_source_sha256: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TestVerdict {
    Failed,
    Passed,
}

/// Only produced by inspection after checking a completed build and test.
/// The baseline is a post-publication counterfactual, not model feedback.
#[cfg(target_os = "linux")]
#[derive(Serialize)]
pub(super) struct ProductRun {
    pub project_id: String,
    pub publication_task_run_id: String,
    pub workspace_root_hash: String,
    pub source_sha256: String,
    pub test_definition_sha256: String,
    pub test_input_sha256: String,
    pub oracle_sha256: String,
    pub build_intent_sha256: String,
    pub build_receipt_sha256: String,
    pub artifact_sha256: String,
    pub test_intent_sha256: String,
    pub test_receipt_sha256: String,
    pub started_at: chrono::DateTime<chrono::Utc>,
    pub completed_at: chrono::DateTime<chrono::Utc>,
    pub verdict: TestVerdict,
    pub test_exit: i32,
}

#[cfg(target_os = "linux")]
pub(super) fn matches_repair(before: &ProductRun, after: &ProductRun) -> bool {
    !(before.project_id != after.project_id
        || before.publication_task_run_id != after.publication_task_run_id
        || before.workspace_root_hash != after.workspace_root_hash
        || before.test_definition_sha256 != after.test_definition_sha256
        || before.test_input_sha256 != after.test_input_sha256
        || before.oracle_sha256 != after.oracle_sha256
        || before.source_sha256 != super::ORIGINAL
        || before.source_sha256 == after.source_sha256
        || before.build_intent_sha256 == after.build_intent_sha256
        || before.test_intent_sha256 == after.test_intent_sha256
        || before.completed_at > after.started_at
        || (before.verdict, before.test_exit) != (TestVerdict::Failed, 101)
        || (after.verdict, after.test_exit) != (TestVerdict::Passed, 0))
}

#[cfg(target_os = "linux")]
pub(super) fn product_pair(before: ProductRun, after: ProductRun) -> Option<serde_json::Value> {
    if !matches_repair(&before, &after) {
        return None;
    }
    Some(serde_json::json!({
        "schema": "empty-sum-v1:repair-pair:1",
        "status": "repair_verified",
        "baseline_kind": "post_publication_counterfactual",
        "publication_task_run_id": after.publication_task_run_id,
        "before": before,
        "after": after,
    }))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TestEvidence {
    pub project_id: String,
    pub task_run_id: String,
    pub workspace_root_hash: String,
    pub source_sha256: String,
    pub test_definition_sha256: String,
    pub test_input_sha256: String,
    pub oracle_sha256: String,
    pub exit_code: i32,
    pub verdict: TestVerdict,
    pub receipt_sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ExternalTestEvidence {
    pub test: TestEvidence,
    pub evidence_ref: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct HostTestEvidence {
    pub test: TestEvidence,
    pub evidence_ref: String,
    pub build_intent_sha256: String,
    pub build_receipt_sha256: String,
    pub artifact_sha256: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BuildStatus {
    Passed,
    Failed,
    Uncertain,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BuildEvidence {
    pub project_id: String,
    pub task_run_id: String,
    pub workspace_root_hash: String,
    pub source_sha256: String,
    pub status: BuildStatus,
    pub intent_sha256: String,
    pub receipt_sha256: String,
    pub artifact_sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RepairPairEvidence {
    pub schema_version: u32,
    pub before: ExternalTestEvidence,
    pub after_build: BuildEvidence,
    pub after_test: HostTestEvidence,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PairError {
    #[error("repair pair schema version is unsupported")]
    SchemaVersion,
    #[error("repair pair identity or test definition does not match expectation")]
    ScopeMismatch,
    #[error("repair pair source revisions are not distinct valid digests")]
    SourceMismatch,
    #[error("repair pair does not contain a failing before result and passing after result")]
    ResultMismatch,
    #[error("repair pair build and independent test receipts do not match")]
    ReceiptMismatch,
}

fn valid_digest(value: &str) -> bool {
    value.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

fn valid_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 192
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
}

impl RepairPairEvidence {
    /// Validate metadata bindings only; callers supply expectations independently
    /// and must authenticate each source before constructing this claim.
    pub fn validate_claim(&self, expected: &PairExpectation) -> Result<(), PairError> {
        if self.schema_version != 1 {
            return Err(PairError::SchemaVersion);
        }
        if !valid_identifier(&expected.project_id) || !valid_identifier(&expected.task_run_id) {
            return Err(PairError::ScopeMismatch);
        }
        for digest in [
            &expected.workspace_root_hash,
            &expected.test_definition_sha256,
            &expected.test_input_sha256,
            &expected.oracle_sha256,
            &expected.before_source_sha256,
            &expected.after_source_sha256,
        ] {
            if !valid_digest(digest) {
                return Err(PairError::SourceMismatch);
            }
        }
        for result in [&self.before.test, &self.after_test.test] {
            if result.project_id != expected.project_id
                || result.task_run_id != expected.task_run_id
                || result.workspace_root_hash != expected.workspace_root_hash
                || result.test_definition_sha256 != expected.test_definition_sha256
                || result.test_input_sha256 != expected.test_input_sha256
                || result.oracle_sha256 != expected.oracle_sha256
            {
                return Err(PairError::ScopeMismatch);
            }
            if !valid_digest(&result.source_sha256) || !valid_digest(&result.receipt_sha256) {
                return Err(PairError::SourceMismatch);
            }
        }
        if self.before.evidence_ref.trim().is_empty()
            || !valid_digest(&self.before.evidence_ref)
            || self.after_test.evidence_ref.trim().is_empty()
            || !valid_digest(&self.after_test.evidence_ref)
        {
            return Err(PairError::SourceMismatch);
        }
        if self.before.test.source_sha256 != expected.before_source_sha256
            || self.after_test.test.source_sha256 != expected.after_source_sha256
            || expected.before_source_sha256 == expected.after_source_sha256
        {
            return Err(PairError::SourceMismatch);
        }
        let build = &self.after_build;
        if build.project_id != expected.project_id
            || build.task_run_id != expected.task_run_id
            || build.workspace_root_hash != expected.workspace_root_hash
        {
            return Err(PairError::ScopeMismatch);
        }
        if !valid_digest(&build.source_sha256)
            || !valid_digest(&build.intent_sha256)
            || !valid_digest(&build.receipt_sha256)
            || !valid_digest(&build.artifact_sha256)
            || !valid_digest(&self.after_test.build_intent_sha256)
            || !valid_digest(&self.after_test.build_receipt_sha256)
            || !valid_digest(&self.after_test.artifact_sha256)
            || build.status != BuildStatus::Passed
            || build.source_sha256 != self.after_test.test.source_sha256
            || self.after_test.build_intent_sha256 != build.intent_sha256
            || self.after_test.build_receipt_sha256 != build.receipt_sha256
            || self.after_test.artifact_sha256 != build.artifact_sha256
            || self.before.test.source_sha256 == self.after_test.test.source_sha256
        {
            return Err(PairError::ReceiptMismatch);
        }
        if self.before.test.verdict != TestVerdict::Failed
            || self.before.test.exit_code != 101
            || self.after_test.test.verdict != TestVerdict::Passed
            || self.after_test.test.exit_code != 0
        {
            return Err(PairError::ResultMismatch);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    fn inspected_product(after: bool) -> ProductRun {
        let at = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        ProductRun {
            project_id: "project".into(),
            publication_task_run_id: "root".into(),
            workspace_root_hash: digest('a'),
            source_sha256: if after {
                digest('b')
            } else {
                super::super::ORIGINAL.into()
            },
            test_definition_sha256: digest('c'),
            test_input_sha256: digest('d'),
            oracle_sha256: digest('e'),
            build_intent_sha256: digest(if after { '1' } else { '2' }),
            build_receipt_sha256: digest('3'),
            artifact_sha256: digest('4'),
            test_intent_sha256: digest(if after { '5' } else { '6' }),
            test_receipt_sha256: digest('7'),
            started_at: at,
            completed_at: at,
            verdict: if after {
                TestVerdict::Passed
            } else {
                TestVerdict::Failed
            },
            test_exit: if after { 0 } else { 101 },
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn inspected_pair_reuses_scope_lineage_order_and_verdict_checks() {
        let before = inspected_product(false);
        let after = inspected_product(true);
        assert!(matches_repair(&before, &after));
        assert_eq!(
            product_pair(before, after).unwrap()["baseline_kind"],
            "post_publication_counterfactual"
        );

        let mutations: &[fn(&mut ProductRun)] = &[
            |p| p.project_id = "other".into(),
            |p| p.publication_task_run_id = "other".into(),
            |p| p.workspace_root_hash = digest('f'),
            |p| p.test_definition_sha256 = digest('f'),
            |p| p.test_input_sha256 = digest('f'),
            |p| p.oracle_sha256 = digest('f'),
            |p| p.source_sha256 = super::super::ORIGINAL.into(),
            |p| p.build_intent_sha256 = digest('2'),
            |p| p.test_intent_sha256 = digest('6'),
            |p| p.started_at -= chrono::Duration::seconds(1),
            |p| p.verdict = TestVerdict::Failed,
            |p| p.test_exit = 101,
        ];
        for mutate in mutations {
            let before = inspected_product(false);
            let mut after = inspected_product(true);
            mutate(&mut after);
            assert!(!matches_repair(&before, &after));
            assert!(product_pair(before, after).is_none());
        }
        let mut before = inspected_product(false);
        before.test_exit = 0;
        assert!(!matches_repair(&before, &inspected_product(true)));
        before.test_exit = 101;
        before.source_sha256 = digest('f');
        assert!(!matches_repair(&before, &inspected_product(true)));
    }

    fn digest(byte: char) -> String {
        format!("sha256:{}", byte.to_string().repeat(64))
    }

    fn pair() -> RepairPairEvidence {
        RepairPairEvidence {
            schema_version: 1,
            before: ExternalTestEvidence {
                test: TestEvidence {
                    project_id: "project-1".into(),
                    task_run_id: "task-run-1".into(),
                    workspace_root_hash: digest('a'),
                    source_sha256: digest('e'),
                    test_definition_sha256: digest('b'),
                    test_input_sha256: digest('c'),
                    oracle_sha256: digest('d'),
                    exit_code: 101,
                    verdict: TestVerdict::Failed,
                    receipt_sha256: digest('1'),
                },
                evidence_ref: digest('2'),
            },
            after_build: BuildEvidence {
                project_id: "project-1".into(),
                task_run_id: "task-run-1".into(),
                workspace_root_hash: digest('a'),
                source_sha256: digest('f'),
                status: BuildStatus::Passed,
                intent_sha256: digest('3'),
                receipt_sha256: digest('4'),
                artifact_sha256: digest('5'),
            },
            after_test: HostTestEvidence {
                test: TestEvidence {
                    project_id: "project-1".into(),
                    task_run_id: "task-run-1".into(),
                    workspace_root_hash: digest('a'),
                    source_sha256: digest('f'),
                    test_definition_sha256: digest('b'),
                    test_input_sha256: digest('c'),
                    oracle_sha256: digest('d'),
                    exit_code: 0,
                    verdict: TestVerdict::Passed,
                    receipt_sha256: digest('6'),
                },
                evidence_ref: digest('7'),
                build_intent_sha256: digest('3'),
                build_receipt_sha256: digest('4'),
                artifact_sha256: digest('5'),
            },
        }
    }

    fn expectation() -> PairExpectation {
        PairExpectation {
            project_id: "project-1".into(),
            task_run_id: "task-run-1".into(),
            workspace_root_hash: digest('a'),
            test_definition_sha256: digest('b'),
            test_input_sha256: digest('c'),
            oracle_sha256: digest('d'),
            before_source_sha256: digest('e'),
            after_source_sha256: digest('f'),
        }
    }

    #[test]
    fn accepts_only_a_bound_failed_to_passed_claim() {
        assert_eq!(pair().validate_claim(&expectation()), Ok(()));
    }

    #[test]
    fn rejects_scope_or_test_definition_drift() {
        let mut evidence = pair();
        evidence.after_test.test.project_id = "other-project".into();
        assert_eq!(
            evidence.validate_claim(&expectation()),
            Err(PairError::ScopeMismatch)
        );

        let mut evidence = pair();
        evidence.after_test.test.oracle_sha256 = digest('8');
        assert_eq!(
            evidence.validate_claim(&expectation()),
            Err(PairError::ScopeMismatch)
        );
    }

    #[test]
    fn rejects_failed_build_and_stale_build_receipt_binding() {
        let mut evidence = pair();
        evidence.after_build.status = BuildStatus::Failed;
        assert_eq!(
            evidence.validate_claim(&expectation()),
            Err(PairError::ReceiptMismatch)
        );

        let mut evidence = pair();
        evidence.after_test.build_receipt_sha256 = digest('9');
        assert_eq!(
            evidence.validate_claim(&expectation()),
            Err(PairError::ReceiptMismatch)
        );

        let mut evidence = pair();
        evidence.after_test.artifact_sha256 = digest('9');
        assert_eq!(
            evidence.validate_claim(&expectation()),
            Err(PairError::ReceiptMismatch)
        );
    }

    #[test]
    fn rejects_model_asserted_success_without_a_passing_test() {
        let mut evidence = pair();
        evidence.after_test.test.exit_code = 101;
        assert_eq!(
            evidence.validate_claim(&expectation()),
            Err(PairError::ResultMismatch)
        );

        let mut evidence = pair();
        evidence.before.test.verdict = TestVerdict::Passed;
        assert_eq!(
            evidence.validate_claim(&expectation()),
            Err(PairError::ResultMismatch)
        );
    }

    #[test]
    fn rejects_wrong_failure_category_and_external_host_artifacts() {
        for exit_code in [1, 42, 124, 127, 137, 255] {
            let mut evidence = pair();
            evidence.before.test.exit_code = exit_code;
            assert_eq!(
                evidence.validate_claim(&expectation()),
                Err(PairError::ResultMismatch)
            );
        }

        for field in [
            "build_intent_sha256",
            "build_receipt_sha256",
            "artifact_sha256",
        ] {
            let mut forged = serde_json::to_value(pair()).unwrap();
            forged["before"][field] = serde_json::Value::Null;
            assert!(serde_json::from_value::<RepairPairEvidence>(forged).is_err());
        }
    }

    #[test]
    fn rejects_joint_claim_rewrite_against_caller_expectation() {
        let mut evidence = pair();
        evidence.before.test.project_id = "other-project".into();
        evidence.after_build.project_id = "other-project".into();
        evidence.after_test.test.project_id = "other-project".into();

        assert_eq!(
            evidence.validate_claim(&expectation()),
            Err(PairError::ScopeMismatch)
        );
    }
}
