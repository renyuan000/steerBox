//! A single fixed-recipe hold. This is not authority to send a request.
use super::{AttemptReason, AttemptStatus, EventEnvelope, LoopBudget, TaskRun, TaskRunStatus};
use crate::model_economics::reservation::CallReservation;
use crate::provider_adapter::ProviderUsage;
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

/// Additional counters and local estimate. Input and output remain in the
/// ordinary token ledger. A settlement never certifies a provider invoice.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepairSettlement {
    pub schema: String,
    pub claim_intent_sha256: String,
    pub dispatch_sequence: u64,
    pub terminal_sequence: u64,
    pub model_outcome: String,
    pub reported_total_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    pub output_artifact_ref: Option<String>,
    pub local_charge_nusd: u64,
    pub usage_uncertain: bool,
    pub cache_estimated: bool,
    pub overrun: bool,
}

fn hex_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

impl TaskRun {
    pub(crate) fn publication_digest(
        &self,
        project: &str,
        settlement_sequence: u64,
        after: &str,
    ) -> Option<String> {
        let claim = self.repair_claim()?;
        let charge = self.repair_dispatch()?;
        let settlement = self.repair_settlement()?;
        let child = self.attempts.get(1)?;
        if self.status != TaskRunStatus::Running
            || self.attempts.len() != 2
            || child.status != AttemptStatus::Running
            || self.current_attempt_id.as_ref()? != &child.attempt_id
            || settlement.model_outcome != "model_call_completed"
            || settlement.usage_uncertain
            || settlement.overrun
            || settlement_sequence <= settlement.terminal_sequence
            || after == ORIGINAL
            || !hex_digest(after.strip_prefix("sha256:")?)
        {
            return None;
        }
        let bytes = serde_json::to_vec(&json!([
            "empty-sum-v1:publication:1",
            project,
            self.task_run_id,
            child.attempt_id,
            self.workspace_ref.as_deref()?,
            claim.intent_sha256,
            claim.model_call_id,
            settlement_sequence,
            charge.review_sha256,
            settlement.output_artifact_ref.as_deref()?,
            TARGET,
            ORIGINAL,
            after,
        ]))
        .ok()?;
        Some(format!("sha256:{:x}", Sha256::digest(bytes)))
    }

    pub(crate) fn repair_publication_start(
        &self,
        project: &str,
        settlement_sequence: u64,
        after: &str,
        sequence: u64,
    ) -> Option<EventEnvelope> {
        if self.repair_publication().is_some() || sequence <= settlement_sequence {
            return None;
        }
        let publication = self.publication_digest(project, settlement_sequence, after)?;
        let root = &self.task_run_id;
        let id = format!("{root}-repair");
        let mut event = EventEnvelope::new(
            "loop_run",
            format!("{id}:started"),
            "loop_started",
            &id,
            &id,
            json!({"status":"running","repair_publication":{
                "schema":"empty-sum-v1:publication-start:1",
                "settlement_sequence":settlement_sequence,
                "approval_request_id":format!("publish-{root}:source:approval"),
                "publication_sha256":publication,"after_sha256":after,
            }}),
        )
        .ok()?;
        event.project_id = Some(project.into());
        event.goal_id = Some(format!("goal-{id}"));
        event.task_id = Some(self.task_id.clone());
        event.task_run_id = Some(root.clone());
        event.attempt_id.clone_from(&self.current_attempt_id);
        event.loop_run_id = Some(id);
        event.sequence_no = Some(sequence);
        Some(event)
    }

    // Both starts must bind to the same publication and running repair attempt.
    fn repair_build_publication(
        &self,
        project: &str,
        key: &str,
        digest: &str,
        sequence: u64,
    ) -> Option<&super::RepairPublication> {
        let root = &self.task_run_id;
        let claim = self.repair_claim()?;
        let publication = self.repair_publication()?;
        let [_, child] = self.attempts.as_slice() else {
            return None;
        };
        let completion = publication.sequence.checked_add(8)?;
        if self.repair_test().is_some()
            || self.status != TaskRunStatus::Running
            || child.status != AttemptStatus::Running
            || child.attempt_no != 2
            || child.task_run_id != *root
            || child.attempt_id != format!("{root}:attempt:2")
            || self.current_attempt_id.as_ref()? != &child.attempt_id
            || project.trim().is_empty()
            || publication.sequence == 0
            || sequence <= completion
            || !hex_digest(publication.publication_sha256.strip_prefix("sha256:")?)
            || !hex_digest(digest.strip_prefix("sha256:")?)
            || !(1..=64).contains(&key.len())
            || key.starts_with('-')
            || !key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            || key == self.task_id
            || key == claim.verification_key
        {
            return None;
        }
        Some(publication)
    }

    /// Replay checks the completed publication in the journal and charges the budget.
    pub(crate) fn repair_build_start(
        &self,
        project: &str,
        key: &str,
        digest: &str,
        sequence: u64,
    ) -> Option<EventEnvelope> {
        if self.repair_build().is_some() {
            return None;
        }
        let publication = self.repair_build_publication(project, key, digest, sequence)?;
        let verification = publication.sequence.checked_add(6)?;
        let completion = publication.sequence.checked_add(8)?;
        let root = &self.task_run_id;
        let mut event = EventEnvelope::new(
            "task_run",
            format!("{root}:repair:build_started"),
            "task_run_repair_build_started",
            root,
            root,
            json!({
                "schema":"empty-sum-v1:repair-build-start:1",
                "build_intent_sha256":digest,
                "publication_sha256":publication.publication_sha256,
                "publication_sequence":publication.sequence,
                "verification_sequence":verification,
                "completion_sequence":completion,
                "verification_key":key,
                "approval_request_id":format!("verify-{key}:build:approval"),
            }),
        )
        .ok()?;
        event.project_id = Some(project.into());
        event.task_id = Some(self.task_id.clone());
        event.task_run_id = Some(root.clone());
        event.attempt_id.clone_from(&self.current_attempt_id);
        event.sequence_no = Some(sequence);
        Some(event)
    }

    /// Only the recorded build can select the test session and approval.
    pub(crate) fn repair_test_start(
        &self,
        project: &str,
        digest: &str,
        sequence: u64,
    ) -> Option<EventEnvelope> {
        let build = self.repair_build()?;
        let key = &build.verification_key;
        let publication = self.repair_build_publication(
            project,
            key,
            &build.build_intent_sha256,
            build.sequence,
        )?;
        let root = &self.task_run_id;
        if !RepairClaim::is_root(root)
            || sequence <= build.sequence
            || !hex_digest(digest.strip_prefix("sha256:")?)
        {
            return None;
        }
        let mut event = EventEnvelope::new(
            "task_run",
            format!("{root}:repair:test_started"),
            "task_run_repair_test_started",
            root,
            root,
            json!({
                "schema":"empty-sum-v1:repair-test-start:1",
                "build_start_sequence":build.sequence,
                "build_intent_sha256":build.build_intent_sha256,
                "test_intent_sha256":digest,
                "publication_sha256":publication.publication_sha256,
                "verification_key":key,
                "approval_request_id":format!("verify-{key}:test:approval"),
            }),
        )
        .ok()?;
        event.project_id = Some(project.into());
        event.task_id = Some(self.task_id.clone());
        event.task_run_id = Some(root.clone());
        event.attempt_id.clone_from(&self.current_attempt_id);
        event.sequence_no = Some(sequence);
        Some(event)
    }

    pub(crate) fn repair_settlement_event(
        &self,
        terminal: &EventEnvelope,
        usage: Option<&ProviderUsage>,
        output_artifact_ref: Option<&str>,
        sequence: u64,
    ) -> Option<EventEnvelope> {
        let claim = self.repair_claim()?;
        let root = &self.task_run_id;
        if self.repair_settlement.is_some()
            || terminal.task_run_id.as_ref()? != root
            || terminal.sequence_no? >= sequence
        {
            return None;
        }
        match (terminal.event_type.as_str(), output_artifact_ref) {
            ("model_call_completed", Some(hash))
                if hash.strip_prefix("sha256:").is_some_and(hex_digest) => {}
            ("model_call_failed", None) => {}
            _ => return None,
        }
        // A response with no reported counters has the same wire evidence
        // as an absent usage object. Both must replay to the same debit.
        let usage = usage.filter(|u| {
            u.prompt_tokens.is_some()
                || u.completion_tokens.is_some()
                || u.total_tokens.is_some()
                || u.reasoning_tokens.is_some()
                || u.cache_read_tokens.is_some()
                || u.cache_write_tokens.is_some()
        });
        let price = claim.reservation.settle(usage)?;
        let settlement = RepairSettlement {
            schema: "empty-sum-v1:repair-settlement:1".into(),
            claim_intent_sha256: claim.intent_sha256.clone(),
            dispatch_sequence: self.repair_dispatch()?.sequence,
            terminal_sequence: terminal.sequence_no?,
            model_outcome: terminal.event_type.clone(),
            reported_total_tokens: usage.and_then(|u| u.total_tokens),
            reasoning_tokens: usage.and_then(|u| u.reasoning_tokens),
            cache_read_tokens: usage.and_then(|u| u.cache_read_tokens),
            cache_write_tokens: usage.and_then(|u| u.cache_write_tokens),
            output_artifact_ref: output_artifact_ref.map(str::to_owned),
            local_charge_nusd: price.charged_nusd,
            usage_uncertain: price.usage_uncertain,
            cache_estimated: price.cache_estimated,
            overrun: price.overrun,
        };
        let mut event = EventEnvelope::new(
            "task_run",
            format!("{root}:repair:model_settled"),
            "task_run_model_settled",
            root,
            root,
            json!({
                "model_call_id":claim.model_call_id,
                "input_tokens":usage.and_then(|u| u.prompt_tokens),
                "output_tokens":usage.and_then(|u| u.completion_tokens),
                "repair_settlement":settlement,
            }),
        )
        .ok()?;
        event.project_id.clone_from(&terminal.project_id);
        event.task_id = Some(self.task_id.clone());
        event.task_run_id = Some(root.clone());
        event.attempt_id = Some(self.attempts.get(1)?.attempt_id.clone());
        event.sequence_no = Some(sequence);
        Some(event)
    }

    /// Only the bound dispatch may create a loop-free model audit envelope.
    pub(crate) fn repair_call_event(
        &self,
        project: &str,
        kind: &str,
        sequence: u64,
    ) -> Option<EventEnvelope> {
        let suffix = match kind {
            "model_call_started" => "model_started",
            "model_call_completed" => "model_completed",
            "model_call_failed" => "model_failed",
            _ => return None,
        };
        let claim = self.repair_claim()?;
        let charge = self.repair_dispatch()?;
        let identity = &claim.reservation.identity;
        let root = &self.task_run_id;
        let attempt = self.attempts.get(1)?;
        let mut event = EventEnvelope::new(
            "task_run", format!("{root}:repair:{suffix}"), kind, root, root,
            json!({
                "schema":"empty-sum-v1:repair-call:1",
                "dispatch_sequence":charge.sequence,"review_sha256":charge.review_sha256,
                "input_hash":charge.input_hash, "reported_token_limit":self.reported_token_budget()?.limit(),
                "model_call_id":claim.model_call_id, "provider_id":identity.provider_id,
                "endpoint_id":identity.endpoint_id,"model_id":identity.model_id,
                "route_decision_id":attempt.route_decision_id.as_ref()?,
                "resolved_prompt_pack_id":attempt.resolved_prompt_pack_id.as_ref()?,
            }),
        ).ok()?;
        event.project_id = Some(project.into());
        event.task_id = Some(self.task_id.clone());
        event.task_run_id = Some(root.clone());
        event.attempt_id = Some(attempt.attempt_id.clone());
        event.sequence_no = Some(sequence);
        Some(event)
    }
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
