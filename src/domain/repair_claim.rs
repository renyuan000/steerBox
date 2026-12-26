//! A single fixed-recipe hold. This is not authority to send a request.
use super::{AttemptReason, AttemptStatus, EventEnvelope, LoopBudget, TaskRun, TaskRunStatus};
use crate::model_economics::reservation::CallReservation;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};

pub(crate) const TARGET: &str = "src/totals.rs";
pub(crate) const ORIGINAL: &str =
    "sha256:b4e2df7be1472b3ae67c4c13c781df7d861cd77de9e363a22715222f84f40ed5";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepairClaim {
    pub schema: String,
    pub failure_sequence: u64,
    pub verification_key: String,
    pub model_call_id: String,
    pub reservation: CallReservation,
    pub reserved_nusd: u64,
    pub intent_sha256: String,
}

fn hex_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

impl RepairClaim {
    pub(crate) fn is_root(id: &str) -> bool {
        id.strip_prefix("p13-").is_some_and(hex_digest)
    }

    pub(crate) fn call_root(id: &str) -> Option<&str> {
        id.strip_prefix("call-")?
            .strip_suffix("-repair-step-1")
            .filter(|root| Self::is_root(root))
    }

    pub(crate) fn derive(
        run: &TaskRun,
        project: &str,
        failure_sequence: u64,
        key: &str,
        reservation: &CallReservation,
    ) -> Option<Self> {
        let [parent] = run.attempts.as_slice() else {
            return None;
        };
        let root = &run.task_run_id;
        let build = root.strip_prefix("p13-")?;
        let mut expected = LoopBudget::new(4, 3, 1, 2, 0, 2, 2, 2);
        expected.start_attempt().ok()?;
        expected.consume_verification_failure().ok()?;
        let tokens = run.reported_token_budget()?;
        if run.repair_claim().is_some()
            || project.trim().is_empty()
            || !hex_digest(build)
            || !hex_digest(run.workspace_ref.as_deref()?.strip_prefix("sha256:")?)
            || run.status != TaskRunStatus::Running
            || run.finished_at.is_some()
            || run.budget != expected
            || tokens.blocked().is_some()
            || !tokens.records().is_empty()
            || failure_sequence < 5
            || !(1..=64).contains(&key.len())
            || !key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            || key == run.task_id
            || parent.attempt_id != format!("{root}:attempt:1")
            || run.current_attempt_id.as_ref() != Some(&parent.attempt_id)
            || parent.reason != AttemptReason::Initial
            || parent.status != AttemptStatus::Failed
            || parent.finished_at.is_none()
            || parent.verification_status != "functional_test_failed"
            || parent.route_decision_id.is_some()
            || parent.resolved_prompt_pack_id.is_some()
            || !parent.artifact_refs.is_empty()
            || parent.evidence_refs.len() != 4
            || parent.evidence_refs[0] != format!("p13:v1:build:sha256:{build}")
        {
            return None;
        }
        for (reference, role) in
            parent.evidence_refs[1..]
                .iter()
                .zip(["test", "receipt", "diagnostic"])
        {
            if !hex_digest(reference.strip_prefix(&format!("p13:v1:{role}:sha256:"))?) {
                return None;
            }
        }
        let reserved_nusd = reservation.reserved_nusd(tokens.limit())?;
        let model_call_id = format!("call-{root}-repair-step-1");
        let schema = "empty-sum-v1:repair-claim:1";
        let bytes = serde_json::to_vec(&json!({
            "schema":schema, "project_id":project, "task_id":run.task_id,
            "task_run_id":root, "workspace_ref":run.workspace_ref,
            "parent_attempt_id":parent.attempt_id, "attempt_id":format!("{root}:attempt:2"),
            "failure_sequence":failure_sequence, "evidence_refs":parent.evidence_refs,
            "verification_key":key, "model_call_id":model_call_id,
            "reported_token_limit":tokens.limit(), "reservation":reservation,
            "reserved_nusd":reserved_nusd,
        }))
        .ok()?;
        Some(Self {
            schema: schema.into(),
            failure_sequence,
            verification_key: key.into(),
            model_call_id,
            reservation: reservation.clone(),
            reserved_nusd,
            intent_sha256: format!("sha256:{:x}", Sha256::digest(bytes)),
        })
    }

    /// Reconstruct the v1 preflight from a verified claim without loading a profile.
    pub(crate) fn review(
        &self,
        claim_sequence: u64,
        diagnostic_sha256: &str,
        profile_sha256: &str,
        input_hash: &str,
        protocol: &str,
    ) -> Option<serde_json::Value> {
        let quote = &self.reservation;
        let identity = &quote.identity;
        if ![diagnostic_sha256, profile_sha256, input_hash]
            .iter()
            .all(|hash| hash.strip_prefix("sha256:").is_some_and(hex_digest))
            || !matches!(
                protocol,
                "openai-compatible-chat" | "openai-responses" | "anthropic-messages"
            )
            || identity.endpoint_id != format!("foreground:{}", identity.model_id)
            || u32::try_from(quote.max_output_tokens).ok()? == 0
        {
            return None;
        }

        // Hash the original v1 fields before adding the review digest itself.
        let mut report = json!({
            "schema":"empty-sum-v1:repair-preflight:1",
            "status":"review_required", "send_authorized":false, "disclosure_authorized":false,
            "input_bound_verified":false,
            "claim_intent_sha256":self.intent_sha256, "claim_sequence":claim_sequence,
            "diagnostic_sha256":diagnostic_sha256,
            "source_path":TARGET, "source_sha256":ORIGINAL,
            "profile_sha256":profile_sha256,
            "protocol":protocol, "input_hash":input_hash,
            "max_input_tokens":quote.max_input_tokens, "max_output_tokens":quote.max_output_tokens,
            "reserved_nusd":self.reserved_nusd,
        });
        let bytes = serde_json::to_vec(&report).ok()?;
        report["review_sha256"] = json!(format!("sha256:{:x}", Sha256::digest(bytes)));
        Some(report)
    }

    pub(crate) fn payload(&self, root: &str) -> serde_json::Value {
        json!({
            "reason":"retry", "parent_attempt_id":format!("{root}:attempt:1"),
            "route_decision_id":format!("route:{}", self.intent_sha256),
            "resolved_prompt_pack_id":format!("empty-sum-v1:repair:{}", self.intent_sha256),
            "repair_claim":self,
        })
    }

    pub(crate) fn matches(&self, run: &TaskRun, event: &EventEnvelope, sequence: u64) -> bool {
        let root = &run.task_run_id;
        event.attempt_id.as_deref() == Some(&format!("{root}:attempt:2"))
            && event.event_id == format!("{root}:repair-claim:1")
            && event.sequence_no.is_some_and(|n| n > sequence)
            && event.payload == self.payload(root)
            && event
                .project_id
                .as_deref()
                .and_then(|project| {
                    Self::derive(
                        run,
                        project,
                        sequence,
                        &self.verification_key,
                        &self.reservation,
                    )
                })
                .as_ref()
                == Some(self)
    }
}
