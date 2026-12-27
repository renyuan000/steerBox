//! Proposed terminal evidence structure. Local validation does not authenticate
//! events, approvals, receipts, artifacts, or authorize a task transition.
use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::repair_claim::{RepairClaim, ORIGINAL};

pub(crate) const SCHEMA: &str = "empty-sum-v1:repair-terminal-evidence:1";
pub(crate) const VERIFIED_STATUS: &str = "empty-sum-v1:repair-verified:1";

pub(crate) fn evidence_ref(root: &str, sequence: u64) -> String {
    format!("p13:v1:repair-terminal-evidence:{root}:{sequence}")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepairTerminalRun {
    pub source_sha256: String,
    pub build_intent_sha256: String,
    pub build_receipt_sha256: String,
    pub artifact_sha256: String,
    pub test_intent_sha256: String,
    pub test_receipt_sha256: String,
    pub verdict: String,
    pub test_exit: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepairTerminalEvidence {
    pub schema: String,
    pub failure_sequence: u64,
    pub claim_sequence: u64,
    pub dispatch_sequence: u64,
    pub model_terminal_sequence: u64,
    pub settlement_sequence: u64,
    pub model_call_id: String,
    pub publication_start_sequence: u64,
    pub publication_completion_sequence: u64,
    pub publication_sha256: String,
    pub build_start_sequence: u64,
    pub test_start_sequence: u64,
    pub publication_approval_id: String,
    pub build_approval_id: String,
    pub test_approval_id: String,
    pub workspace_ref: String,
    pub candidate_sha256: String,
    pub recipe_sha256: String,
    pub test_definition_sha256: String,
    pub test_input_sha256: String,
    pub oracle_sha256: String,
    pub before: RepairTerminalRun,
    pub after: RepairTerminalRun,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepairVerified {
    pub sequence: u64,
    pub evidence: RepairTerminalEvidence,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("invalid proposed repair terminal evidence")]
pub struct InvalidRepairTerminalEvidence;

impl RepairTerminalEvidence {
    /// Checks only payload-local invariants and its proposed event sequence.
    /// The caller must separately authenticate all history and external evidence.
    pub fn validate_local(&self, event_sequence: u64) -> Result<(), InvalidRepairTerminalEvidence> {
        let invalid = InvalidRepairTerminalEvidence;
        let root = RepairClaim::call_root(&self.model_call_id).ok_or(invalid)?;
        let key = self
            .build_approval_id
            .strip_prefix("verify-")
            .and_then(|v| v.strip_suffix(":build:approval"))
            .ok_or(invalid)?;
        if !(1..=64).contains(&key.len())
            || key.starts_with('-')
            || !key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            || self.test_approval_id != format!("verify-{key}:test:approval")
            || self.publication_approval_id != format!("publish-{root}:source:approval")
        {
            return Err(invalid);
        }
        let sequences = [
            self.failure_sequence,
            self.claim_sequence,
            self.dispatch_sequence,
            self.model_terminal_sequence,
            self.settlement_sequence,
            self.publication_start_sequence,
            self.publication_completion_sequence,
            self.build_start_sequence,
            self.test_start_sequence,
            event_sequence,
        ];
        if self.schema != SCHEMA
            || sequences[0] == 0
            || !sequences.windows(2).all(|v| v[0] < v[1])
            || self.publication_start_sequence.checked_add(8)
                != Some(self.publication_completion_sequence)
        {
            return Err(invalid);
        }
        let before = &self.before;
        let after = &self.after;
        let pairs = [
            (&before.source_sha256, &after.source_sha256),
            (&before.build_intent_sha256, &after.build_intent_sha256),
            (&before.build_receipt_sha256, &after.build_receipt_sha256),
            (&before.artifact_sha256, &after.artifact_sha256),
            (&before.test_intent_sha256, &after.test_intent_sha256),
            (&before.test_receipt_sha256, &after.test_receipt_sha256),
        ];
        let valid_hash = |v: &str| {
            crate::workspace_snapshot::validate_content_hash(v).is_ok()
                && !v.bytes().any(|b| b.is_ascii_uppercase())
        };
        if !pairs
            .iter()
            .all(|(a, b)| a != b && valid_hash(a) && valid_hash(b))
            || ![
                &self.publication_sha256,
                &self.workspace_ref,
                &self.candidate_sha256,
                &self.recipe_sha256,
                &self.test_definition_sha256,
                &self.test_input_sha256,
                &self.oracle_sha256,
            ]
            .into_iter()
            .all(|value| valid_hash(value))
            || before.source_sha256 != ORIGINAL
            || after.source_sha256 != self.candidate_sha256
            || before.verdict != "failed"
            || before.test_exit != 101
            || after.verdict != "passed"
            || after.test_exit != 0
        {
            return Err(invalid);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn hash(c: char) -> String {
        format!("sha256:{}", c.to_string().repeat(64))
    }
    fn fixture() -> Value {
        let root = format!("p13-{}", "a".repeat(64));
        let run = |source: String, n: char, verdict: &str, exit: i32| {
            json!({
                "source_sha256":source, "build_intent_sha256":hash(n),
                "build_receipt_sha256":hash(n), "artifact_sha256":hash(n),
                "test_intent_sha256":hash(n), "test_receipt_sha256":hash(n),
                "verdict":verdict, "test_exit":exit
            })
        };
        json!({"schema":SCHEMA, "failure_sequence":5, "claim_sequence":6,
            "dispatch_sequence":7, "model_terminal_sequence":9, "settlement_sequence":10,
            "model_call_id":format!("call-{root}-repair-step-1"),
            "publication_start_sequence":11, "publication_completion_sequence":19,
            "publication_sha256":hash('b'), "build_start_sequence":20, "test_start_sequence":21,
            "publication_approval_id":format!("publish-{root}:source:approval"),
            "build_approval_id":"verify-next:build:approval", "test_approval_id":"verify-next:test:approval",
            "workspace_ref":hash('c'), "candidate_sha256":hash('d'), "recipe_sha256":hash('e'),
            "test_definition_sha256":hash('f'), "test_input_sha256":hash('a'), "oracle_sha256":hash('b'),
            "before":run(ORIGINAL.into(),'a',"failed",101), "after":run(hash('d'),'b',"passed",0)})
    }
    fn valid(v: Value) -> bool {
        serde_json::from_value::<RepairTerminalEvidence>(v)
            .is_ok_and(|e| e.validate_local(22).is_ok())
    }

    #[test]
    fn local_structure_and_bindings_reject_invalid_evidence() {
        let good = fixture();
        assert!(valid(good.clone()));
        for field in [
            "schema",
            "failure_sequence",
            "claim_sequence",
            "dispatch_sequence",
            "model_terminal_sequence",
            "settlement_sequence",
            "model_call_id",
            "publication_start_sequence",
            "publication_completion_sequence",
            "publication_sha256",
            "build_start_sequence",
            "test_start_sequence",
            "publication_approval_id",
            "build_approval_id",
            "test_approval_id",
            "workspace_ref",
            "candidate_sha256",
            "recipe_sha256",
            "test_definition_sha256",
            "test_input_sha256",
            "oracle_sha256",
            "before",
            "after",
        ] {
            let mut missing = good.clone();
            missing.as_object_mut().unwrap().remove(field);
            assert!(!valid(missing), "missing {field}");
            let mut null = good.clone();
            null[field] = Value::Null;
            assert!(!valid(null), "null {field}");
        }
        let mut extra = good.clone();
        extra["extra"] = json!(true);
        assert!(!valid(extra));
        let mut extra = good.clone();
        extra["before"]["extra"] = json!(true);
        assert!(!valid(extra));
        for field in [
            "source_sha256",
            "build_intent_sha256",
            "build_receipt_sha256",
            "artifact_sha256",
            "test_intent_sha256",
            "test_receipt_sha256",
            "verdict",
            "test_exit",
        ] {
            let mut missing = good.clone();
            missing["before"].as_object_mut().unwrap().remove(field);
            assert!(!valid(missing));
        }
        for field in [
            "publication_sha256",
            "workspace_ref",
            "candidate_sha256",
            "recipe_sha256",
            "test_definition_sha256",
            "test_input_sha256",
            "oracle_sha256",
        ] {
            let mut bad = good.clone();
            bad[field] = json!("sha256:ABC");
            assert!(!valid(bad));
        }
        for field in [
            "source_sha256",
            "build_intent_sha256",
            "build_receipt_sha256",
            "artifact_sha256",
            "test_intent_sha256",
            "test_receipt_sha256",
        ] {
            let mut equal = good.clone();
            equal["after"][field] = equal["before"][field].clone();
            assert!(!valid(equal));
            let mut bad = good.clone();
            bad["after"][field] = json!("bad");
            assert!(!valid(bad));
        }
        for (field, value) in [
            ("failure_sequence", 0),
            ("claim_sequence", 5),
            ("dispatch_sequence", 6),
            ("model_terminal_sequence", 7),
            ("settlement_sequence", 9),
            ("publication_start_sequence", 10),
            ("publication_completion_sequence", 11),
            ("build_start_sequence", 19),
            ("test_start_sequence", 20),
        ] {
            let mut bad = good.clone();
            bad[field] = json!(value);
            assert!(!valid(bad), "{field}");
        }
        assert!(
            serde_json::from_value::<RepairTerminalEvidence>(good.clone())
                .unwrap()
                .validate_local(21)
                .is_err()
        );
        let mut bad_block = good.clone();
        bad_block["publication_completion_sequence"] = json!(18);
        assert!(!valid(bad_block));
        for (field, value) in [
            ("schema", "bad"),
            ("model_call_id", "bad"),
            ("publication_approval_id", "bad"),
            ("build_approval_id", "verify--bad:build:approval"),
            ("test_approval_id", "verify-other:test:approval"),
        ] {
            let mut bad = good.clone();
            bad[field] = json!(value);
            assert!(!valid(bad));
        }
        for (side, field, value) in [
            ("before", "verdict", json!("passed")),
            ("before", "test_exit", json!(0)),
            ("after", "verdict", json!("failed")),
            ("after", "test_exit", json!(101)),
        ] {
            let mut bad = good.clone();
            bad[side][field] = value;
            assert!(!valid(bad));
        }
        let mut bad = good.clone();
        bad["candidate_sha256"] = json!(hash('a'));
        assert!(!valid(bad));
        let mut bad = good;
        bad["before"]["source_sha256"] = json!(hash('b'));
        assert!(!valid(bad));
    }
}
