use super::{check_identity, invalid_field, StateStoreError};
use crate::domain::repair_claim::{RepairClaim, RepairSettlement};
use crate::domain::repair_terminal::{self, RepairTerminalEvidence, RepairVerified};
use crate::domain::{
    AttemptReason, AttemptStatus, EventEnvelope, LoopBudget, RepairDispatch, TaskRun, TaskRunStatus,
};
use crate::reported_token_budget::{
    ReportedTokenBudget, ReportedTokenBudgetError, ReportedTokenUsage,
};
use serde::Deserialize;
use std::collections::{btree_map::Entry, BTreeMap, BTreeSet};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunStarted {
    budget: LoopBudget,
    reported_token_limit: Option<u64>,
    worker_id: Option<String>,
    workspace_ref: Option<String>,
    repair: Option<RepairStarted>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RepairStarted {
    parent_loop_run_id: String,
    parent_task_run_id: String,
    usage: ReportedTokenUsage,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelStep<'a> {
    model_call_id: &'a str,
}

fn repair_dispatch(
    run: &TaskRun,
    held: &EventEnvelope,
    event: &EventEnvelope,
) -> Option<RepairDispatch> {
    let claim = run.repair_claim()?;
    let root = &run.task_run_id;
    let sequence = event.sequence_no?;
    let occurred = utc(&event.occurred_at)?;
    if event.event_id != format!("{root}:repair-dispatch:1")
        || event.loop_run_id.is_some()
        || sequence <= held.sequence_no?
        || occurred < utc(&held.recorded_at)?
        || occurred > utc(&event.recorded_at)?
    {
        return None;
    }
    let diagnostic = run
        .attempts
        .first()?
        .evidence_refs
        .get(3)?
        .strip_prefix("p13:v1:diagnostic:")?;
    let wire = &event.payload["repair_dispatch"]["preview"];
    let profile = wire["profile_sha256"].as_str()?;
    let input = wire["input_hash"].as_str()?;
    let protocol = wire["protocol"].as_str()?;
    let preview = claim.review(held.sequence_no?, diagnostic, profile, input, protocol)?;
    let expected = serde_json::json!({
        "model_call_id":claim.model_call_id,
        "repair_dispatch":{
            "schema":"empty-sum-v1:repair-dispatch:1",
            "approval_request_id":format!("disclose-{root}:model:approval"),
            "preview":preview,
        },
    });
    if event.payload != expected {
        return None;
    }
    Some(RepairDispatch {
        sequence,
        review_sha256: preview["review_sha256"].as_str()?.into(),
        profile_sha256: profile.into(),
        input_hash: input.into(),
        protocol: protocol.into(),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelSettled<'a> {
    model_call_id: &'a str,
    // Explicit null means unknown usage; a missing field is malformed.
    #[serde(deserialize_with = "Option::deserialize")]
    input_tokens: Option<u64>,
    #[serde(deserialize_with = "Option::deserialize")]
    output_tokens: Option<u64>,
}

fn repair_usage<'a>(
    run: &TaskRun,
    event: &'a EventEnvelope,
    terminal: &EventEnvelope,
) -> Option<(ModelSettled<'a>, RepairSettlement)> {
    let row = &event.payload;
    let settlement = RepairSettlement::deserialize(row.get("repair_settlement")?).ok()?;
    let usage = crate::provider_adapter::ProviderUsage {
        prompt_tokens: row["input_tokens"].as_u64(),
        completion_tokens: row["output_tokens"].as_u64(),
        total_tokens: settlement.reported_total_tokens,
        reasoning_tokens: settlement.reasoning_tokens,
        cache_read_tokens: settlement.cache_read_tokens,
        cache_write_tokens: settlement.cache_write_tokens,
    };
    let mut expected = run.repair_settlement_event(
        terminal,
        Some(&usage),
        settlement.output_artifact_ref.as_deref(),
        event.sequence_no?,
    )?;
    let at = utc(&event.occurred_at)?;
    if at < utc(&terminal.recorded_at)? || at > utc(&event.recorded_at)? {
        return None;
    }
    expected.occurred_at.clone_from(&event.occurred_at);
    expected.recorded_at.clone_from(&event.recorded_at);
    // Equality checks required nulls, the frozen price and the closed envelope.
    if expected != *event {
        return None;
    }
    Some((
        ModelSettled {
            model_call_id: row["model_call_id"].as_str()?,
            input_tokens: usage.prompt_tokens,
            output_tokens: usage.completion_tokens,
        },
        settlement,
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolCallConsumed<'a> {
    step_id: &'a str,
    tool_id: &'a str,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunEvidence {
    evidence_refs: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GoalRevisionCreated {
    schema_version: u32,
    goal_revision: u64,
    parent_goal_revision: u64,
    goal_object_version: u64,
    plan_id: String,
    plan_revision: u64,
    parent_plan_revision: u64,
    plan_object_version: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PlanInvalidated {
    schema_version: u32,
    invalidated_goal_revision: u64,
    plan_id: String,
    invalidated_plan_revision: u64,
    replacement_goal_revision: u64,
    replacement_plan_revision: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AttemptStarted {
    reason: AttemptReason,
    parent_attempt_id: Option<String>,
    route_decision_id: Option<String>,
    resolved_prompt_pack_id: Option<String>,
    repair_claim: Option<RepairClaim>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AttemptFinished {
    status: AttemptStatus,
    verification_status: String,
    artifact_refs: Vec<String>,
    evidence_refs: Vec<String>,
}

#[derive(Default)]
pub(super) struct Replay<'a> {
    origins: BTreeMap<&'a str, &'a EventEnvelope>,
    // LoopRun -> first task lifecycle event bound to it. A TaskRun may own
    // multiple sequential loops; see check_loops for the lineage checks.
    loop_bindings: BTreeMap<&'a str, &'a EventEnvelope>,
    repair_history: BTreeMap<&'a str, Vec<&'a EventEnvelope>>,
    claimed_runs: BTreeMap<&'a str, &'a EventEnvelope>,
    repair_calls: BTreeMap<&'a str, &'a EventEnvelope>,
    repair_settlements: BTreeMap<&'a str, &'a EventEnvelope>,
    // Publication holds the journal lock for nine consecutive events. An
    // interrupted prefix is replayable but cannot support a build start.
    publication_progress: Vec<&'a EventEnvelope>,
    // The validated publication end anchors the build, then the build start
    // anchors the test even when unrelated tasks advance the journal.
    verification_predecessors: BTreeMap<&'a str, &'a EventEnvelope>,
    // Keep these even after settlement. Only an actual claim makes the alias exclusive.
    ordinary_repair_aliases: BTreeSet<&'a str>,
    // Run -> pending call -> owning attempt. Settled IDs are guarded by check_send.
    pending_calls: BTreeMap<&'a str, BTreeMap<&'a str, &'a str>>,
    // A tool step is charged once for the lifetime of its task run.
    tool_call_steps: BTreeMap<&'a str, BTreeSet<&'a str>>,
    goal_revisions: BTreeMap<&'a str, u64>,
    plan_revisions: BTreeMap<&'a str, u64>,
    goal_object_versions: BTreeMap<&'a str, u64>,
    plan_object_versions: BTreeMap<&'a str, u64>,
    plan_ids: BTreeMap<&'a str, String>,
    plan_revision_events: BTreeMap<&'a str, &'a EventEnvelope>,
    goal_revision_events: BTreeMap<&'a str, &'a EventEnvelope>,
    invalidated_plan_revisions: BTreeMap<&'a str, BTreeSet<u64>>,
    seen: BTreeSet<&'a str>,
    last_sequence: Option<u64>,
}

pub(crate) fn is_lifecycle_event(event: &EventEnvelope) -> bool {
    // Legacy BoardProjection events close a task's attempt without lineage data.
    match event.event_type.as_str() {
        "attempt_finished" => event.aggregate_type != "task",
        "task_run_started"
        | "task_run_heartbeat"
        | "task_run_step_consumed"
        | "task_run_tool_call_consumed"
        | "task_run_verification_failure_consumed"
        | "task_run_verification_failures_reset"
        | "task_run_model_step_consumed"
        | "task_run_model_settled"
        | "task_run_repair_build_started"
        | "task_run_repair_test_started"
        | "task_run_repair_verified"
        | "task_run_audit_blocked"
        | "task_run_evidence"
        | "task_run_cancelled"
        | "goal_revision_created"
        | "plan_invalidated"
        | "attempt_started"
        | "task_run_succeeded"
        | "task_run_failed"
        | "task_run_waiting" => true,
        _ => false,
    }
}

fn requires_repair_claim(history: &[&EventEnvelope], run: &TaskRun) -> bool {
    // The pending child may add a loop binding. Classify only its parent.
    let [origin, prior @ .., _child] = history else {
        return false;
    };
    let Some(parent) = run.attempts.first() else {
        return false;
    };
    if parent.attempt_id != format!("{}:attempt:1", run.task_run_id) {
        return false;
    }
    if parent
        .evidence_refs
        .iter()
        .any(|r| r.starts_with("p13:v1:"))
    {
        return true;
    }
    // A truncated reproduction may have lost the evidence row entirely.
    origin.loop_run_id.is_none()
        && prior.iter().all(|e| e.loop_run_id.is_none())
        && parent.verification_status == "functional_test_failed"
        && parent.route_decision_id.is_none()
        && parent.resolved_prompt_pack_id.is_none()
        && run.reported_token_budget().is_some()
        && run
            .workspace_ref
            .as_deref()
            .is_some_and(|s| s.starts_with("sha256:"))
        && origin.payload["budget"] == serde_json::json!(LoopBudget::new(4, 3, 1, 2, 0, 2, 2, 2))
        && prior
            .iter()
            .any(|e| e.event_type == "task_run_verification_failure_consumed")
}

impl<'a> Replay<'a> {
    fn repair_call(
        &mut self,
        runs: &BTreeMap<String, TaskRun>,
        event: &'a EventEnvelope,
    ) -> Option<()> {
        let id = event.task_run_id.as_deref()?;
        let prior = self.repair_calls.get(id)?;
        let kind = event.event_type.as_str();
        let sequence = event.sequence_no?;
        let at = utc(&event.occurred_at)?;
        if !matches!(
            (prior.event_type.as_str(), kind),
            ("task_run_model_step_consumed", "model_call_started")
                | (
                    "model_call_started",
                    "model_call_completed" | "model_call_failed"
                )
        ) || prior.correlation_id != event.correlation_id
            || sequence <= self.last_sequence?
            || at < utc(&prior.recorded_at)?
            || at > utc(&event.recorded_at)?
            || !self.seen.insert(&event.event_id)
        {
            return None;
        }
        let mut expected =
            runs.get(id)?
                .repair_call_event(prior.project_id.as_deref()?, kind, sequence)?;
        expected.occurred_at.clone_from(&event.occurred_at);
        expected.recorded_at.clone_from(&event.recorded_at);
        if expected != *event {
            return None;
        }
        self.last_sequence = Some(sequence);
        self.repair_calls.insert(id, event);
        Some(())
    }

    fn repair_publication(
        &mut self,
        runs: &mut BTreeMap<String, TaskRun>,
        event: &'a EventEnvelope,
    ) -> Option<()> {
        let id = event.task_run_id.as_deref()?;
        // Use the last validated lifecycle event for this root. Other tasks
        // may have advanced the journal since its settlement.
        let settlement = self.repair_history.get(id)?.last()?;
        let sequence = event.sequence_no?;
        let at = utc(&event.occurred_at)?;
        if event.event_type != "loop_started"
            || settlement.event_type != "task_run_model_settled"
            || self.has_loop_for_task(id)
            || sequence <= self.last_sequence?
            || at < utc(&settlement.recorded_at)?
            || at > utc(&event.recorded_at)?
        {
            return None;
        }
        let run = runs.get_mut(id)?;
        let payload = &event.payload["repair_publication"];
        let after = payload["after_sha256"].as_str()?;
        let mut expected = run.repair_publication_start(
            settlement.project_id.as_deref()?,
            settlement.sequence_no?,
            after,
            sequence,
        )?;
        expected.occurred_at.clone_from(&event.occurred_at);
        expected.recorded_at.clone_from(&event.recorded_at);
        if expected != *event || !self.seen.insert(&event.event_id) {
            return None;
        }

        let mut next = run.budget.clone();
        next.consume_step().ok()?;
        next.consume_tool_call().ok()?;
        run.repair_publication = Some(crate::domain::RepairPublication {
            sequence,
            publication_sha256: payload["publication_sha256"].as_str()?.into(),
            after_sha256: after.into(),
        });
        run.budget = next;
        run.heartbeat_at = Some(event.occurred_at.clone());
        run.object_version += 1;
        let loop_id = event.loop_run_id.as_deref()?;
        if self.loop_bindings.contains_key(loop_id) {
            return None;
        }
        self.loop_bindings.insert(loop_id, event);
        self.publication_progress.clear();
        self.publication_progress.reserve_exact(9);
        self.publication_progress.push(event);
        self.last_sequence = Some(sequence);
        Some(())
    }

    fn observe_publication(&mut self, runs: &BTreeMap<String, TaskRun>, event: &'a EventEnvelope) {
        if self.publication_progress.is_empty() {
            return;
        }
        // Include every intervening event, even one owned by another task.
        self.publication_progress.push(event);
        let Some(&block) = self.publication_progress.first_chunk::<9>() else {
            return;
        };
        self.publication_progress.clear();
        let (Some(id), Some(project)) = (
            block[0].task_run_id.as_deref(),
            block[0].project_id.as_deref(),
        ) else {
            return;
        };
        let Some(task) = runs.get(id) else {
            return;
        };
        if let Some((_, end)) =
            crate::recovery_input::verified_repair_publication_block(project, task, block)
        {
            self.verification_predecessors.insert(id, end);
        }
    }

    fn repair_verification_start(
        &mut self,
        runs: &mut BTreeMap<String, TaskRun>,
        event: &'a EventEnvelope,
    ) -> Option<()> {
        let id = event.task_run_id.as_deref()?;
        let run = runs.get_mut(id)?;
        let prior = self.verification_predecessors.get(id)?;
        let sequence = event.sequence_no?;
        let at = utc(&event.occurred_at)?;
        if sequence <= self.last_sequence?
            || sequence <= prior.sequence_no?
            || at < utc(&prior.recorded_at)?
            || at > utc(&event.recorded_at)?
        {
            return None;
        }
        let project = prior.project_id.as_deref()?;
        let mut expected = match (prior.event_type.as_str(), event.event_type.as_str()) {
            ("loop_completed", "task_run_repair_build_started") => run.repair_build_start(
                project,
                event.payload["verification_key"].as_str()?,
                event.payload["build_intent_sha256"].as_str()?,
                sequence,
            )?,
            ("task_run_repair_build_started", "task_run_repair_test_started") => {
                let digest = event.payload["test_intent_sha256"].as_str()?;
                run.repair_test_start(project, digest, sequence)?
            }
            _ => return None,
        };
        expected.occurred_at.clone_from(&event.occurred_at);
        expected.recorded_at.clone_from(&event.recorded_at);
        if expected != *event || !self.seen.insert(&event.event_id) {
            return None;
        }
        let mut next = run.budget.clone();
        next.consume_step().ok()?;
        next.consume_tool_call().ok()?;
        if event.event_type == "task_run_repair_build_started" {
            run.repair_build = Some(crate::domain::RepairBuildStart {
                sequence,
                build_intent_sha256: event.payload["build_intent_sha256"].as_str()?.into(),
                verification_key: event.payload["verification_key"].as_str()?.into(),
            });
        } else {
            run.repair_test = Some(crate::domain::RepairTestStart {
                sequence,
                test_intent_sha256: event.payload["test_intent_sha256"].as_str()?.into(),
            });
        }
        self.verification_predecessors.insert(id, event);
        run.budget = next;
        run.heartbeat_at = Some(event.occurred_at.clone());
        run.object_version += 1;
        self.last_sequence = Some(sequence);
        Some(())
    }

    fn repair_verified_event(
        &self,
        run: &TaskRun,
        event: &'a EventEnvelope,
        project: &str,
    ) -> Option<RepairVerified> {
        let root = run.task_run_id.as_str();
        let child = format!("{root}:attempt:2");
        let sequence = event.sequence_no?;
        let occurred = utc(&event.occurred_at)?;
        let recorded = utc(&event.recorded_at)?;
        let evidence = RepairTerminalEvidence::deserialize(&event.payload).ok()?;
        evidence.validate_local(sequence).ok()?;
        if event.event_id != format!("{root}:repair:verified")
            || event.correlation_id != root
            || event.attempt_id.as_deref() != Some(child.as_str())
            || event.loop_run_id.is_some()
            || event.step_id.is_some()
            || run.status != TaskRunStatus::Running
            || run.finished_at.is_some()
            || run.repair_verified.is_some()
            || run.attempts.len() != 2
            || run.current_attempt_id.as_deref() != Some(child.as_str())
            || run.attempts.last()?.status != AttemptStatus::Running
            || occurred > recorded
        {
            return None;
        }
        let predecessor = self.verification_predecessors.get(root)?;
        let test = run.repair_test()?;
        if predecessor.event_type != "task_run_repair_test_started"
            || predecessor.sequence_no? != test.sequence
            || utc(&predecessor.recorded_at)? > occurred
        {
            return None;
        }
        let claim = run.repair_claim()?;
        let dispatch = run.repair_dispatch()?;
        let settlement = run.repair_settlement()?;
        let publication = run.repair_publication()?;
        let build = run.repair_build()?;
        if claim.model_call_id != evidence.model_call_id
            || claim.failure_sequence != evidence.failure_sequence
            || evidence.claim_sequence
                != self.claimed_runs.get(root).and_then(|event| {
                    (event.event_id == format!("{root}:repair-claim:1")
                        && event.attempt_id.as_deref() == Some(child.as_str()))
                    .then_some(event.sequence_no?)
                })?
            || evidence.dispatch_sequence != dispatch.sequence
            || evidence.model_terminal_sequence != settlement.terminal_sequence
            || evidence.settlement_sequence
                != self
                    .repair_settlements
                    .get(root)
                    .filter(|event| {
                        event.event_type == "task_run_model_settled"
                            && event.payload["model_call_id"].as_str()
                                == Some(claim.model_call_id.as_str())
                    })
                    .and_then(|event| event.sequence_no)?
            || settlement.claim_intent_sha256 != claim.intent_sha256
            || settlement.dispatch_sequence != dispatch.sequence
            || settlement.model_outcome != "model_call_completed"
            || settlement.usage_uncertain
            || settlement.overrun
            || settlement.output_artifact_ref.is_none()
            || self
                .pending_calls
                .get(root)
                .is_some_and(|calls| !calls.is_empty())
            || run
                .reported_token_budget
                .as_ref()
                .is_none_or(|tokens| !reported_tokens_settled(tokens))
        {
            return None;
        }
        let terminal = self.repair_calls.get(root)?;
        if terminal.sequence_no? != settlement.terminal_sequence
            || terminal.event_type != settlement.model_outcome
        {
            return None;
        }
        if publication.sequence != evidence.publication_start_sequence
            || publication.sequence.checked_add(8) != Some(evidence.publication_completion_sequence)
            || publication.publication_sha256 != evidence.publication_sha256
            || publication.after_sha256 != evidence.candidate_sha256
            || evidence.publication_approval_id != format!("publish-{root}:source:approval")
            || run.publication_digest(
                project,
                evidence.settlement_sequence,
                &evidence.candidate_sha256,
            )? != publication.publication_sha256
            || run.workspace_ref.as_deref() != Some(evidence.workspace_ref.as_str())
            || build.sequence != evidence.build_start_sequence
            || test.sequence != evidence.test_start_sequence
            || build.build_intent_sha256 != evidence.after.build_intent_sha256
            || test.test_intent_sha256 != evidence.after.test_intent_sha256
            || evidence.build_approval_id
                != format!("verify-{}:build:approval", build.verification_key)
            || evidence.test_approval_id
                != format!("verify-{}:test:approval", build.verification_key)
        {
            return None;
        }
        let parent = run.attempts.first()?;
        if parent.evidence_refs.len() != 4
            || evidence.before.build_intent_sha256
                != parent.evidence_refs[0].strip_prefix("p13:v1:build:")?
            || evidence.before.test_intent_sha256
                != parent.evidence_refs[1].strip_prefix("p13:v1:test:")?
            || evidence.before.test_receipt_sha256
                != parent.evidence_refs[2].strip_prefix("p13:v1:receipt:")?
        {
            return None;
        }
        Some(RepairVerified { sequence, evidence })
    }

    fn has_loop_for_task(&self, task: &str) -> bool {
        self.loop_bindings
            .values()
            .any(|event| event.task_run_id.as_deref() == Some(task))
    }

    pub(super) fn check_loops(
        &self,
        loops: &BTreeMap<String, super::LoopState>,
    ) -> Result<(), StateStoreError> {
        // A different task cannot occupy the reserved loop, even before the claim.
        let check_reserved = |id: &str, task: &str| {
            if let Some(claim) = id
                .strip_suffix("-repair")
                .and_then(|root| self.claimed_runs.get(root))
            {
                return check_identity(claim, "task_run_id", &claim.aggregate_id, task);
            }
            Ok(())
        };
        let loop_error = |task: &str, reason: &str| {
            let event = self.origins.get(task).copied().or_else(|| {
                self.loop_bindings
                    .values()
                    .copied()
                    .find(|event| event.task_run_id.as_deref() == Some(task))
            });
            match event {
                Some(event) => invalid_field(event, "loop_run_id", reason),
                None => StateStoreError::InvalidField {
                    event_id: String::new(),
                    field: "loop_run_id".into(),
                    reason: reason.into(),
                },
            }
        };
        // A loop ID must bind to exactly one TaskRun. The binding may come from
        // a task lifecycle event or from the validated P13 publication start.
        for (loop_id, event) in &self.loop_bindings {
            let task = event.task_run_id.as_deref().expect("explicit binding");
            check_reserved(loop_id, task)?;
            if let Some(actual) = loops.get(*loop_id) {
                check_identity(event, "task_run_id", &actual.task_run_id, task)?;
            }
        }
        // Collect every loop associated with each TaskRun from explicit task
        // lifecycle bindings and from actual loop starts.
        let mut task_loops: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        for (loop_id, event) in &self.loop_bindings {
            if let Some(task) = event.task_run_id.as_deref() {
                task_loops.entry(task).or_default().insert(*loop_id);
            }
        }
        for actual in loops.values() {
            let task = actual.task_run_id.as_str();
            check_reserved(&actual.loop_run_id, task)?;
            if let Some(binding) = self.loop_bindings.get(actual.loop_run_id.as_str()) {
                check_identity(binding, "task_run_id", &actual.task_run_id, task)?;
            }
            if let Some(origin) = self.origins.get(task).copied() {
                if let (Some(origin_project), Some(loop_project)) =
                    (origin.project_id.as_deref(), actual.project_id.as_deref())
                {
                    if origin_project != loop_project {
                        return Err(invalid_field(
                            origin,
                            "project_id",
                            "loop project differs from task run",
                        ));
                    }
                }
                if let (Some(origin_portfolio), Some(loop_portfolio)) = (
                    origin.portfolio_id.as_deref(),
                    actual.portfolio_id.as_deref(),
                ) {
                    if origin_portfolio != loop_portfolio {
                        return Err(invalid_field(
                            origin,
                            "portfolio_id",
                            "loop portfolio differs from task run",
                        ));
                    }
                }
                // P13's dedicated repair publication loop has its own
                // contractually fixed goal ID; all ordinary loops must match
                // the TaskRun origin goal.
                let p13_reserved_goal = self.claimed_runs.get(task).is_some_and(|_| {
                    actual.loop_run_id == format!("{task}-repair")
                        && actual.goal_id == format!("goal-{}", actual.loop_run_id)
                });
                if let Some(origin_goal) = origin.goal_id.as_deref() {
                    if actual.goal_id != origin_goal && !p13_reserved_goal {
                        return Err(invalid_field(
                            origin,
                            "goal_id",
                            "loop goal differs from task run",
                        ));
                    }
                }
            }
            task_loops
                .entry(task)
                .or_default()
                .insert(actual.loop_run_id.as_str());
        }
        for (task, loop_ids) in task_loops {
            if let Some(claim) = self.claimed_runs.get(task) {
                let reserved = format!("{task}-repair");
                let started = self.loop_bindings.get(reserved.as_str());
                if loop_ids.len() != 1
                    || !loop_ids.contains(reserved.as_str())
                    || !started.is_some_and(|event| event.event_type == "loop_started")
                {
                    return Err(invalid_field(
                        claim,
                        "repair_claim",
                        "unexpected loop binding",
                    ));
                }
            }
            if loop_ids.len() > 1 {
                // Sequential loops are supported. Multiple loop bindings without
                // matching loop starts (legacy conflict) or more than one active
                // loop are rejected. Active-loop concurrency is also rejected at
                // start time; this check keeps rebuilt history fail-closed.
                let mut active = 0;
                for loop_id in &loop_ids {
                    let Some(actual) = loops.get(*loop_id) else {
                        return Err(loop_error(task, "conflicting loop binding"));
                    };
                    if matches!(
                        actual.status,
                        super::LoopStatus::Running | super::LoopStatus::Paused
                    ) {
                        active += 1;
                    }
                }
                if active > 1 {
                    return Err(loop_error(task, "multiple active loops for task run"));
                }
            }
        }
        Ok(())
    }

    pub(super) fn apply(
        &mut self,
        runs: &mut BTreeMap<String, TaskRun>,
        event: &'a EventEnvelope,
    ) -> Result<(), StateStoreError> {
        let kind = event.event_type.as_str();
        self.observe_publication(runs, event);
        let terminal_schema = event
            .payload
            .get("schema")
            .and_then(serde_json::Value::as_str);
        if (terminal_schema == Some(repair_terminal::SCHEMA) && kind != "task_run_repair_verified")
            || (kind == "task_run_repair_verified"
                && terminal_schema != Some(repair_terminal::SCHEMA))
        {
            return Err(invalid_field(
                event,
                "repair_verified",
                "repair terminal evidence schema does not match the event",
            ));
        }
        if kind == "task_run_repair_build_started"
            || event.payload["schema"] == "empty-sum-v1:repair-build-start:1"
        {
            return self
                .repair_verification_start(runs, event)
                .ok_or_else(|| invalid_field(event, "repair_build", "invalid repair build start"));
        }
        if kind == "task_run_repair_test_started"
            || event.payload["schema"] == "empty-sum-v1:repair-test-start:1"
        {
            return self
                .repair_verification_start(runs, event)
                .ok_or_else(|| invalid_field(event, "repair_test", "invalid repair test start"));
        }
        // Publication owns no model traffic. Remember earlier ordinary calls
        // too, so switching task and call IDs cannot hide a loop collision.
        if matches!(
            kind,
            "model_call_started"
                | "model_call_completed"
                | "model_call_failed"
                | "model_call_draft_rejected"
                | "model_call_verification_failed"
        ) {
            for id in [
                event.loop_run_id.as_deref(),
                (event.aggregate_type == "loop_run").then_some(event.aggregate_id.as_str()),
            ]
            .into_iter()
            .flatten()
            {
                if let Some(root) = id
                    .strip_suffix("-repair")
                    .filter(|id| RepairClaim::is_root(id))
                {
                    if self.claimed_runs.contains_key(root) {
                        return Err(invalid_field(
                            event,
                            "loop_run_id",
                            "model call on repair publication loop",
                        ));
                    }
                    self.ordinary_repair_aliases.insert(root);
                }
            }
        }
        if event.payload.get("repair_publication").is_some()
            || (kind == "loop_started"
                && event
                    .task_run_id
                    .as_deref()
                    .is_some_and(|id| self.claimed_runs.contains_key(id)))
        {
            return self.repair_publication(runs, event).ok_or_else(|| {
                invalid_field(
                    event,
                    "repair_publication",
                    "invalid repair publication start",
                )
            });
        }
        if event.payload.get("schema").and_then(|v| v.as_str())
            == Some("empty-sum-v1:repair-call:1")
            || (matches!(
                kind,
                "model_call_started" | "model_call_completed" | "model_call_failed"
            ) && event
                .task_run_id
                .as_deref()
                .is_some_and(|id| self.claimed_runs.contains_key(id)))
        {
            return self
                .repair_call(runs, event)
                .ok_or_else(|| invalid_field(event, "repair_call", "invalid repair invocation"));
        }
        if event.event_type == "goal_revised_and_plan_replaced"
            && event.aggregate_type == "loop_run"
            && !event.event_id.trim().is_empty()
            && !event.aggregate_id.trim().is_empty()
            && event.loop_run_id.as_deref() == Some(event.aggregate_id.as_str())
            && [
                event.task_run_id.as_deref(),
                event.loop_run_id.as_deref(),
                event.attempt_id.as_deref(),
            ]
            .into_iter()
            .all(|value| value.is_some_and(|id| !id.trim().is_empty()))
        {
            self.plan_revision_events
                .insert(event.event_id.as_str(), event);
        }
        if !is_lifecycle_event(event) {
            return Ok(());
        }
        let invalid = |reason| invalid_field(event, "task_run", reason);
        if event.aggregate_type != "task_run" || event.schema_version != 1 {
            return Err(invalid("unsupported aggregate or schema"));
        }
        if event.event_id.trim().is_empty() || !self.seen.insert(&event.event_id) {
            return Err(invalid("missing or repeated lifecycle event ID"));
        }
        if let Some(sequence) = event.sequence_no {
            if sequence <= self.last_sequence.unwrap_or(0) {
                return Err(invalid("out-of-order lifecycle event"));
            }
            self.last_sequence = Some(sequence);
        }
        let Some(occurred) = utc(&event.occurred_at) else {
            return Err(invalid("expected UTC occurred_at"));
        };
        let task = required_id(event, "task_id", event.task_id.as_deref())?;
        let id = required_id(event, "task_run_id", event.task_run_id.as_deref())?;
        check_identity(event, "aggregate_id", id, &event.aggregate_id)?;
        if RepairClaim::is_root(id) {
            self.repair_history.entry(id).or_default().push(event);
        }
        // Older v1 events may omit the loop; each explicit loop binding must
        // name one TaskRun. A TaskRun may appear under multiple loops only when
        // those loops are validated as sequential in check_loops.
        if let Some(binding) = event.loop_run_id.as_deref() {
            match self.loop_bindings.entry(binding) {
                Entry::Occupied(entry) => {
                    if entry.get().task_run_id.as_deref() != Some(id) {
                        return Err(invalid("conflicting loop binding"));
                    }
                }
                Entry::Vacant(entry) => {
                    entry.insert(event);
                }
            }
        }
        if kind == "task_run_started" {
            if event.attempt_id.is_some() || runs.contains_key(id) {
                return Err(invalid("duplicate run start or unexpected attempt"));
            }
            if !event.payload.is_object() || !event.payload["budget"].is_object() {
                return Err(invalid("expected start and budget objects"));
            }
            let start = RunStarted::deserialize(&event.payload)
                .map_err(|_| invalid("invalid start payload"))?;
            if event.payload.get("reported_token_limit").is_some()
                && start.reported_token_limit.is_none()
            {
                return Err(invalid("expected unsigned reported token limit"));
            }
            if event
                .payload
                .get("repair")
                .is_some_and(|repair| !repair.is_object() || !repair["usage"].is_object())
            {
                return Err(invalid("expected repair and usage objects"));
            }
            // LoopBudget is permissive in older records; this event has a closed schema.
            if serde_json::to_value(&start.budget).as_ref().ok() != event.payload.get("budget") {
                return Err(invalid("invalid budget fields"));
            }
            if start.budget.attempts_used != 0
                || blank(&start.worker_id)
                || blank(&start.workspace_ref)
            {
                return Err(invalid("invalid initial attempt count or binding"));
            }
            let mut run = TaskRun::new(id, task, start.budget)
                .map_err(|_| invalid("invalid run identity"))?;
            run.started_at = event.occurred_at.clone();
            run.reported_token_budget = start.reported_token_limit.map(ReportedTokenBudget::new);
            run.worker_id = start.worker_id;
            run.workspace_ref = start.workspace_ref;
            if let Some(repair) = start.repair {
                inherit_repair_usage(&mut run, event, repair)?;
            }
            runs.insert(id.to_owned(), run);
            self.origins.insert(id, event);
            return Ok(());
        }
        let origin = self
            .origins
            .get(id)
            .ok_or_else(|| invalid("run not started"))?;
        if origin.project_id != event.project_id
            || origin.goal_id != event.goal_id
            || origin.portfolio_id != event.portfolio_id
        {
            return Err(invalid("scope differs from run start"));
        }
        let run = runs.get_mut(id).ok_or_else(|| invalid("run not started"))?;
        check_identity(event, "task_id", &run.task_id, task)?;
        if run.status != TaskRunStatus::Running {
            return Err(invalid("run already closed"));
        }
        if run.repair_claim.is_some() {
            let repair_terminal = matches!(kind, "attempt_finished" | "task_run_succeeded")
                && run.repair_verified.is_some();
            if kind == "task_run_model_step_consumed" && run.repair_dispatch.is_none() {
                let held = self
                    .claimed_runs
                    .get(id)
                    .ok_or_else(|| invalid("missing repair claim"))?;
                run.repair_dispatch = Some(
                    repair_dispatch(run, held, event)
                        .ok_or_else(|| invalid("invalid repair dispatch"))?,
                );
                self.repair_calls.insert(id, event);
            } else if kind != "task_run_model_settled"
                && kind != "task_run_repair_verified"
                && !repair_terminal
            {
                return Err(invalid("repair reservation requires reconciliation"));
            }
        }
        if kind == "task_run_repair_verified" {
            let project = event
                .project_id
                .as_deref()
                .ok_or_else(|| invalid("missing repair project"))?;
            let projection = self
                .repair_verified_event(run, event, project)
                .ok_or_else(|| invalid("invalid repair terminal evidence"))?;
            run.repair_verified = Some(projection);
            run.object_version += 1;
            self.verification_predecessors.insert(id, event);
            return Ok(());
        }
        let attempt = required_id(event, "attempt_id", event.attempt_id.as_deref())?;
        let payload = event
            .payload
            .as_object()
            .ok_or_else(|| invalid("expected lifecycle object"))?;
        if kind == "attempt_started" {
            if payload.get("repair_claim").is_some_and(|v| !v.is_object()) {
                return Err(invalid("expected repair claim object"));
            }
            let start = AttemptStarted::deserialize(&event.payload)
                .map_err(|_| invalid_field(event, "attempt", "invalid attempt start"))?;
            if start.repair_claim.is_none()
                && self
                    .repair_history
                    .get(id)
                    .is_some_and(|history| requires_repair_claim(history, run))
            {
                return Err(invalid("missing repair reservation"));
            }
            if let Some(claim) = &start.repair_claim {
                let history = self
                    .repair_history
                    .get(id)
                    .ok_or_else(|| invalid("missing repair history"))?;
                let [origin, initial, failure, evidence, parent, _] = history.as_slice() else {
                    return Err(invalid("unexpected repair history length"));
                };
                if origin.event_type != "task_run_started"
                    || initial.event_type != "attempt_started"
                    || failure.event_type != "task_run_verification_failure_consumed"
                    || evidence.event_type != "task_run_evidence"
                    || parent.event_type != "attempt_finished"
                    || evidence.payload["evidence_refs"] != parent.payload["evidence_refs"]
                    || history.iter().any(|row| row.sequence_no.is_none())
                {
                    return Err(invalid("incomplete repair parent evidence"));
                }
                let sequence = parent
                    .sequence_no
                    .ok_or_else(|| invalid("unsequenced repair parent finish"))?;
                let ordered = utc(&parent.occurred_at)
                    .zip(utc(&parent.recorded_at))
                    .is_some_and(|(at, recorded)| at <= recorded && recorded <= occurred)
                    && utc(&event.recorded_at).is_some_and(|t| occurred <= t);
                if parent.attempt_id != start.parent_attempt_id
                    || parent.attempt_id != run.current_attempt_id
                    || !ordered
                    || self.has_loop_for_task(id)
                    || self.ordinary_repair_aliases.contains(id)
                    || self
                        .pending_calls
                        .get(id)
                        .is_some_and(|calls| !calls.is_empty())
                    || !claim.matches(run, event, sequence)
                {
                    return Err(invalid("invalid repair reservation"));
                }
            }
            start_attempt(run, event, attempt, start)?;
            if run.repair_claim.is_some() {
                self.claimed_runs.insert(id, event);
            }
            return Ok(());
        }
        if run.current_attempt_id.as_deref() != Some(attempt) {
            return Err(invalid("not the current attempt"));
        }
        let repair = run.repair_claim.is_some();
        let repair_sequence = run
            .repair_verified
            .as_ref()
            .map(|projection| projection.sequence);
        let current = run
            .attempts
            .last_mut()
            .ok_or_else(|| invalid("no attempt"))?;
        if kind == "attempt_finished" {
            let finish = AttemptFinished::deserialize(&event.payload)
                .map_err(|_| invalid("invalid attempt result"))?;
            if repair {
                let projection_sequence =
                    repair_sequence.ok_or_else(|| invalid("repair evidence missing"))?;
                let child = format!("{id}:attempt:2");
                let mut expected_refs = current.evidence_refs.clone();
                expected_refs.push(repair_terminal::evidence_ref(id, projection_sequence));
                let predecessor = self
                    .verification_predecessors
                    .get(id)
                    .ok_or_else(|| invalid("repair evidence predecessor missing"))?;
                let event_sequence = event
                    .sequence_no
                    .ok_or_else(|| invalid("unsequenced repair attempt finish"))?;
                if event.event_id != format!("{id}:repair:attempt_finished")
                    || event.correlation_id != id
                    || event.loop_run_id.is_some()
                    || event.step_id.is_some()
                    || current.attempt_id != child
                    || finish.status != AttemptStatus::Succeeded
                    || finish.verification_status != repair_terminal::VERIFIED_STATUS
                    || finish.evidence_refs != expected_refs
                    || event_sequence <= projection_sequence
                    || predecessor.event_id != format!("{id}:repair:verified")
                    || predecessor.event_type != "task_run_repair_verified"
                    || predecessor.sequence_no != Some(projection_sequence)
                    || utc(&predecessor.recorded_at)
                        .zip(utc(&event.recorded_at))
                        .is_none_or(|(previous, recorded)| {
                            occurred < previous || occurred > recorded
                        })
                    || run
                        .reported_token_budget
                        .as_ref()
                        .is_none_or(|tokens| !reported_tokens_settled(tokens))
                    || self
                        .pending_calls
                        .get(id)
                        .is_some_and(|calls| !calls.is_empty())
                {
                    return Err(invalid("invalid repair attempt finish"));
                }
            }
            if !finish.evidence_refs.starts_with(&current.evidence_refs) {
                return Err(invalid("attempt finish changed prior evidence"));
            }
            if finish.status == AttemptStatus::Succeeded
                && run.reported_token_budget.is_some()
                && self
                    .pending_calls
                    .get(id)
                    .is_some_and(|calls| !calls.is_empty())
            {
                return Err(invalid("successful attempt has unsettled model calls"));
            }
            if finish.verification_status.trim().is_empty()
                || finish
                    .artifact_refs
                    .iter()
                    .chain(&finish.evidence_refs)
                    .any(|value| value.trim().is_empty())
            {
                return Err(invalid("empty verification status or reference"));
            }
            run.finish_attempt(
                attempt,
                finish.status,
                finish.verification_status,
                finish.artifact_refs,
                finish.evidence_refs,
            )
            .map_err(|_| invalid("invalid attempt finish"))?;
            run.attempts
                .last_mut()
                .expect("current attempt")
                .finished_at = Some(event.occurred_at.clone());
            if repair {
                self.verification_predecessors.insert(id, event);
            }
            return Ok(());
        }
        if kind == "task_run_succeeded" && repair {
            let projection_sequence =
                repair_sequence.ok_or_else(|| invalid("repair evidence missing"))?;
            let child = format!("{id}:attempt:2");
            let expected_ref = repair_terminal::evidence_ref(id, projection_sequence);
            let predecessor = self
                .verification_predecessors
                .get(id)
                .ok_or_else(|| invalid("repair attempt finish predecessor missing"))?;
            let predecessor_sequence = predecessor
                .sequence_no
                .ok_or_else(|| invalid("unsequenced repair predecessor"))?;
            let event_sequence = event
                .sequence_no
                .ok_or_else(|| invalid("unsequenced repair success"))?;
            if event.event_id != format!("{id}:repair:task_run_succeeded")
                || event.correlation_id != id
                || event.loop_run_id.is_some()
                || event.step_id.is_some()
                || current.status != AttemptStatus::Succeeded
                || current.attempt_id != child
                || current.verification_status != repair_terminal::VERIFIED_STATUS
                || current.evidence_refs.last().map(String::as_str) != Some(expected_ref.as_str())
                || predecessor.event_type != "attempt_finished"
                || predecessor.event_id != format!("{id}:repair:attempt_finished")
                || predecessor.attempt_id.as_deref() != Some(child.as_str())
                || predecessor_sequence >= event_sequence
                || utc(&predecessor.recorded_at)
                    .zip(utc(&event.recorded_at))
                    .is_none_or(|(previous, recorded)| occurred < previous || occurred > recorded)
                || run
                    .reported_token_budget
                    .as_ref()
                    .is_none_or(|tokens| !reported_tokens_settled(tokens))
                || self
                    .pending_calls
                    .get(id)
                    .is_some_and(|calls| !calls.is_empty())
            {
                return Err(invalid("invalid repair task success"));
            }
        }
        match (kind, current.status) {
            ("task_run_model_step_consumed", AttemptStatus::Running) => {
                let step = if run.repair_dispatch.is_some() {
                    // The entire closed repair payload was checked against the hold above.
                    ModelStep {
                        model_call_id: event.payload["model_call_id"]
                            .as_str()
                            .ok_or_else(|| invalid("missing repair call"))?,
                    }
                } else {
                    let ordinary = ModelStep::deserialize(&event.payload)
                        .map_err(|_| invalid("invalid model step payload"))?;
                    if let Some(root) = RepairClaim::call_root(ordinary.model_call_id) {
                        if self.claimed_runs.contains_key(root) {
                            return Err(invalid("model call conflicts with repair reservation"));
                        }
                        self.ordinary_repair_aliases.insert(root);
                    }
                    ordinary
                };
                if step.model_call_id.trim().is_empty()
                    || current.route_decision_id.is_none()
                    || current.resolved_prompt_pack_id.is_none()
                {
                    return Err(invalid("missing model call ID or attempt binding"));
                }
                if let Some(tokens) = &run.reported_token_budget {
                    tokens
                        .check_send(step.model_call_id)
                        .map_err(|_| invalid("reported token budget rejects send"))?;
                }
                let calls = self.pending_calls.entry(id).or_default();
                if calls.contains_key(step.model_call_id) {
                    return Err(invalid("duplicate model step"));
                }
                let mut next = run.budget.clone();
                next.consume_step()
                    .map_err(|_| invalid("step budget exhausted"))?;
                next.consume_model_call()
                    .map_err(|_| invalid("model call budget exhausted"))?;
                calls.insert(step.model_call_id, attempt);
                run.budget = next;
                run.heartbeat_at = Some(event.occurred_at.clone());
            }
            ("task_run_model_settled", AttemptStatus::Running) => {
                let usage = if run.repair_claim.is_some() {
                    let terminal = self
                        .repair_calls
                        .get(id)
                        .ok_or_else(|| invalid("missing repair model terminal"))?;
                    let (usage, settlement) = repair_usage(run, event, terminal)
                        .ok_or_else(|| invalid("invalid repair model settlement"))?;
                    run.repair_settlement = Some(settlement);
                    usage
                } else {
                    ModelSettled::deserialize(&event.payload)
                        .map_err(|_| invalid("invalid model settlement payload"))?
                };
                let tokens = run
                    .reported_token_budget
                    .as_mut()
                    .ok_or_else(|| invalid("reported token budget disabled"))?;
                let calls = self
                    .pending_calls
                    .get_mut(id)
                    .ok_or_else(|| invalid("no model steps for this run"))?;
                if calls.get(usage.model_call_id) != Some(&attempt) {
                    return Err(invalid("no pending model step for this attempt"));
                }
                match tokens.settle(usage.model_call_id, usage.input_tokens, usage.output_tokens) {
                    // Both errors record the usage and block future sends.
                    Ok(())
                    | Err(ReportedTokenBudgetError::UnknownUsage)
                    | Err(ReportedTokenBudgetError::Overflow) => {}
                    Err(_) => return Err(invalid("invalid model settlement")),
                }
                calls.remove(usage.model_call_id);
                if run.repair_claim.is_some() {
                    self.repair_settlements.insert(id, event);
                }
            }
            ("task_run_evidence", AttemptStatus::Running) => {
                let RunEvidence { evidence_refs } = RunEvidence::deserialize(&event.payload)
                    .map_err(|_| invalid("invalid evidence payload"))?;
                let mut seen = BTreeSet::new();
                if evidence_refs.is_empty()
                    || !evidence_refs.starts_with(&current.evidence_refs)
                    || evidence_refs
                        .iter()
                        .any(|value| value.trim().is_empty() || !seen.insert(value))
                {
                    return Err(invalid("invalid attempt evidence or changed prefix"));
                }
                current.evidence_refs = evidence_refs;
            }
            ("task_run_tool_call_consumed", AttemptStatus::Running) => {
                let tool = ToolCallConsumed::deserialize(&event.payload)
                    .map_err(|_| invalid("invalid tool call payload"))?;
                if tool.step_id.trim().is_empty() || tool.tool_id.trim().is_empty() {
                    return Err(invalid("empty tool step or ID"));
                }
                let steps = self.tool_call_steps.entry(id).or_default();
                if steps.contains(tool.step_id) {
                    return Err(invalid("duplicate tool call step"));
                }
                run.budget
                    .consume_tool_call()
                    .map_err(|_| invalid("tool call budget exhausted"))?;
                steps.insert(tool.step_id);
                run.heartbeat_at = Some(event.occurred_at.clone());
            }
            ("goal_revision_created", AttemptStatus::Running) => {
                let created = GoalRevisionCreated::deserialize(&event.payload)
                    .map_err(|_| invalid("invalid goal revision payload"))?;
                if created.schema_version != 1
                    || created.plan_id.trim().is_empty()
                    || created.goal_revision < 2
                    || created.plan_revision < 2
                    || created.goal_object_version == 0
                    || created.plan_object_version == 0
                    || created.parent_goal_revision.checked_add(1) != Some(created.goal_revision)
                    || created.parent_plan_revision.checked_add(1) != Some(created.plan_revision)
                {
                    return Err(invalid("invalid goal revision payload"));
                }
                let Some(loop_run_id) = event
                    .loop_run_id
                    .as_deref()
                    .filter(|value| !value.trim().is_empty())
                else {
                    return Err(invalid("missing goal revision loop"));
                };
                if event.redaction_class != "metadata_only" {
                    return Err(invalid("goal revision must be metadata_only"));
                }
                let causation_id = event
                    .causation_id
                    .as_deref()
                    .filter(|value| !value.trim().is_empty())
                    .ok_or_else(|| invalid("missing goal revision causation"))?;
                let internal = self
                    .plan_revision_events
                    .get(causation_id)
                    .copied()
                    .ok_or_else(|| invalid("missing goal revision plan event"))?;
                let sequence = event
                    .sequence_no
                    .ok_or_else(|| invalid("unsequenced goal revision"))?;
                let internal_sequence = internal
                    .sequence_no
                    .ok_or_else(|| invalid("unsequenced plan revision event"))?;
                if internal_sequence >= sequence
                    || internal.event_type != "goal_revised_and_plan_replaced"
                    || internal.aggregate_type != "loop_run"
                    || internal.schema_version != 1
                    || internal.aggregate_id != loop_run_id
                    || internal.task_run_id.as_deref() != event.task_run_id.as_deref()
                    || internal.loop_run_id.as_deref() != Some(loop_run_id)
                    || internal.attempt_id.is_none()
                    || internal.attempt_id != event.attempt_id
                {
                    return Err(invalid("invalid goal revision plan event"));
                }
                let internal_payload = internal
                    .payload
                    .as_object()
                    .ok_or_else(|| invalid("invalid plan revision payload"))?;
                let payload_matches = internal_payload
                    .get("goal_revision")
                    .and_then(serde_json::Value::as_u64)
                    == Some(created.goal_revision)
                    && internal_payload
                        .get("parent_goal_revision")
                        .and_then(serde_json::Value::as_u64)
                        == Some(created.parent_goal_revision)
                    && internal_payload
                        .get("goal_object_version")
                        .and_then(serde_json::Value::as_u64)
                        == Some(created.goal_object_version)
                    && internal_payload
                        .get("plan_id")
                        .and_then(serde_json::Value::as_str)
                        == Some(created.plan_id.as_str())
                    && internal_payload
                        .get("plan_revision")
                        .and_then(serde_json::Value::as_u64)
                        == Some(created.plan_revision)
                    && internal_payload
                        .get("parent_plan_revision")
                        .and_then(serde_json::Value::as_u64)
                        == Some(created.parent_plan_revision)
                    && internal_payload
                        .get("object_version")
                        .and_then(serde_json::Value::as_u64)
                        == Some(created.plan_object_version);
                if !payload_matches {
                    return Err(invalid("goal revision plan payload mismatch"));
                }
                match self.goal_revisions.get(id).copied() {
                    None if created.parent_goal_revision != 1 => {
                        return Err(invalid("invalid goal revision lineage"));
                    }
                    Some(previous) if created.parent_goal_revision != previous => {
                        return Err(invalid("invalid goal revision lineage"));
                    }
                    _ => {}
                }
                let expected_plan_parent = self.plan_revisions.get(id).copied().unwrap_or(1);
                if created.parent_plan_revision != expected_plan_parent {
                    return Err(invalid("invalid plan revision lineage"));
                }
                if self
                    .plan_ids
                    .get(id)
                    .is_some_and(|previous| previous != &created.plan_id)
                {
                    return Err(invalid("invalid plan revision lineage"));
                }
                match (
                    self.goal_object_versions.get(id).copied(),
                    self.plan_object_versions.get(id).copied(),
                ) {
                    (None, None)
                        if created.goal_object_version > 1 && created.plan_object_version > 1 => {}
                    (Some(previous_goal), Some(previous_plan))
                        if created.goal_object_version > previous_goal
                            && created.plan_object_version > previous_plan => {}
                    _ => return Err(invalid("non-increasing goal revision object version")),
                }
                let mut next = run.budget.clone();
                next.consume_goal_revision()
                    .map_err(|_| invalid("goal revision budget exhausted"))?;
                run.budget = next;
                run.heartbeat_at = Some(event.occurred_at.clone());
                self.goal_revisions.insert(id, created.goal_revision);
                self.plan_revisions.insert(id, created.plan_revision);
                self.goal_object_versions
                    .insert(id, created.goal_object_version);
                self.plan_object_versions
                    .insert(id, created.plan_object_version);
                self.plan_ids.insert(id, created.plan_id);
                self.goal_revision_events.insert(id, event);
            }
            ("plan_invalidated", AttemptStatus::Running) => {
                let invalidated = PlanInvalidated::deserialize(&event.payload)
                    .map_err(|_| invalid("invalid plan invalidation payload"))?;
                if invalidated.schema_version != 1
                    || invalidated.plan_id.trim().is_empty()
                    || invalidated.invalidated_goal_revision == 0
                    || invalidated.invalidated_plan_revision == 0
                    || invalidated.replacement_goal_revision < 2
                    || invalidated.replacement_plan_revision < 2
                    || invalidated.invalidated_goal_revision.checked_add(1)
                        != Some(invalidated.replacement_goal_revision)
                    || invalidated.invalidated_plan_revision.checked_add(1)
                        != Some(invalidated.replacement_plan_revision)
                {
                    return Err(invalid("invalid plan invalidation payload"));
                }
                let Some(loop_run_id) = event
                    .loop_run_id
                    .as_deref()
                    .filter(|value| !value.trim().is_empty())
                else {
                    return Err(invalid("missing plan invalidation loop"));
                };
                if event.redaction_class != "metadata_only" {
                    return Err(invalid("plan invalidation must be metadata_only"));
                }
                let causation_id = event
                    .causation_id
                    .as_deref()
                    .filter(|value| !value.trim().is_empty())
                    .ok_or_else(|| invalid("missing plan invalidation causation"))?;
                let internal = self
                    .plan_revision_events
                    .get(causation_id)
                    .copied()
                    .ok_or_else(|| invalid("missing plan invalidation plan event"))?;
                let sequence = event
                    .sequence_no
                    .ok_or_else(|| invalid("unsequenced plan invalidation"))?;
                let internal_sequence = internal
                    .sequence_no
                    .ok_or_else(|| invalid("unsequenced plan revision event"))?;
                if internal_sequence >= sequence
                    || internal.event_type != "goal_revised_and_plan_replaced"
                    || internal.aggregate_type != "loop_run"
                    || internal.schema_version != 1
                    || internal.aggregate_id != loop_run_id
                    || internal.task_run_id.as_deref() != event.task_run_id.as_deref()
                    || internal.loop_run_id.as_deref() != Some(loop_run_id)
                    || internal.attempt_id.is_none()
                    || internal.attempt_id != event.attempt_id
                {
                    return Err(invalid("invalid plan invalidation plan event"));
                }
                let internal_payload = internal
                    .payload
                    .as_object()
                    .ok_or_else(|| invalid("invalid plan revision payload"))?;
                let payload_matches = internal_payload
                    .get("goal_revision")
                    .and_then(serde_json::Value::as_u64)
                    == Some(invalidated.replacement_goal_revision)
                    && internal_payload
                        .get("parent_goal_revision")
                        .and_then(serde_json::Value::as_u64)
                        == Some(invalidated.invalidated_goal_revision)
                    && internal_payload
                        .get("plan_id")
                        .and_then(serde_json::Value::as_str)
                        == Some(invalidated.plan_id.as_str())
                    && internal_payload
                        .get("plan_revision")
                        .and_then(serde_json::Value::as_u64)
                        == Some(invalidated.replacement_plan_revision)
                    && internal_payload
                        .get("parent_plan_revision")
                        .and_then(serde_json::Value::as_u64)
                        == Some(invalidated.invalidated_plan_revision);
                if !payload_matches {
                    return Err(invalid("plan invalidation plan payload mismatch"));
                }
                let goal_event = self
                    .goal_revision_events
                    .get(id)
                    .copied()
                    .ok_or_else(|| invalid("missing source goal revision"))?;
                let source = GoalRevisionCreated::deserialize(&goal_event.payload)
                    .map_err(|_| invalid("invalid source goal revision"))?;
                let goal_sequence = goal_event
                    .sequence_no
                    .ok_or_else(|| invalid("unsequenced source goal revision"))?;
                if sequence <= goal_sequence
                    || event.causation_id != goal_event.causation_id
                    || event.correlation_id.as_str() != loop_run_id
                    || event.correlation_id != goal_event.correlation_id
                    || event.occurred_at != goal_event.occurred_at
                    || event.loop_run_id != goal_event.loop_run_id
                    || event.task_run_id != goal_event.task_run_id
                    || event.task_id != goal_event.task_id
                    || event.project_id != goal_event.project_id
                    || event.goal_id != goal_event.goal_id
                    || event.attempt_id != goal_event.attempt_id
                    || invalidated.invalidated_goal_revision != source.parent_goal_revision
                    || invalidated.invalidated_plan_revision != source.parent_plan_revision
                    || invalidated.replacement_goal_revision != source.goal_revision
                    || invalidated.replacement_plan_revision != source.plan_revision
                    || invalidated.plan_id != source.plan_id
                {
                    return Err(invalid(
                        "plan invalidation does not match source goal revision",
                    ));
                }
                if self
                    .invalidated_plan_revisions
                    .get(id)
                    .is_some_and(|seen| seen.contains(&invalidated.invalidated_plan_revision))
                {
                    return Err(invalid("duplicate plan invalidation"));
                }
                self.invalidated_plan_revisions
                    .entry(id)
                    .or_default()
                    .insert(invalidated.invalidated_plan_revision);
            }
            _ if !payload.is_empty() => return Err(invalid("expected empty lifecycle payload")),
            ("task_run_verification_failure_consumed", AttemptStatus::Running) => {
                run.budget
                    .consume_verification_failure()
                    .map_err(|_| invalid("verification failure budget exhausted"))?;
                run.heartbeat_at = Some(event.occurred_at.clone());
            }
            ("task_run_verification_failures_reset", AttemptStatus::Running) => {
                if run.budget.consecutive_verification_failures == 0 {
                    return Err(invalid("no verification failures to reset"));
                }
                run.budget.record_verification_passed();
                run.heartbeat_at = Some(event.occurred_at.clone());
            }
            ("task_run_audit_blocked", AttemptStatus::Running) => {
                run.reported_token_budget
                    .as_mut()
                    .ok_or_else(|| invalid("reported token budget disabled"))?
                    .block_audit_failure();
            }
            ("task_run_heartbeat" | "task_run_step_consumed", AttemptStatus::Running) => {
                if kind == "task_run_step_consumed" {
                    run.budget
                        .consume_step()
                        .map_err(|_| invalid("step budget exhausted"))?;
                }
                run.heartbeat_at = Some(event.occurred_at.clone());
            }
            _ => {
                run.status = match (kind, current.status) {
                    ("task_run_succeeded", AttemptStatus::Succeeded) => TaskRunStatus::Succeeded,
                    ("task_run_failed", AttemptStatus::Failed) => TaskRunStatus::Failed,
                    ("task_run_waiting", AttemptStatus::WaitingHuman) => {
                        TaskRunStatus::WaitingHuman
                    }
                    ("task_run_cancelled", AttemptStatus::Cancelled) => TaskRunStatus::Cancelled,
                    _ => return Err(invalid("run event conflicts with current attempt status")),
                };
                run.verification_status
                    .clone_from(&current.verification_status);
                run.artifact_refs.clone_from(&current.artifact_refs);
                run.evidence_refs.clone_from(&current.evidence_refs);
                if run.status != TaskRunStatus::WaitingHuman {
                    run.finished_at = Some(event.occurred_at.clone());
                }
            }
        }
        run.object_version += 1;
        Ok(())
    }
}

pub(crate) fn reported_tokens_settled(tokens: &ReportedTokenBudget) -> bool {
    tokens.blocked().is_none() && tokens.known_total_tokens() <= tokens.limit()
}

fn utc(value: &str) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .filter(|time| time.offset().local_minus_utc() == 0)
}

fn start_attempt(
    run: &mut TaskRun,
    event: &EventEnvelope,
    id: &str,
    start: AttemptStarted,
) -> Result<(), StateStoreError> {
    let invalid = |reason| invalid_field(event, "attempt", reason);
    if blank(&start.route_decision_id)
        || blank(&start.resolved_prompt_pack_id)
        || run
            .attempts
            .last()
            .is_some_and(|last| !last.status.is_terminal())
    {
        return Err(invalid("invalid binding or concurrent attempt"));
    }
    run.start_attempt(id, start.reason, start.parent_attempt_id)
        .map_err(|_| invalid("invalid lineage or exhausted attempt budget"))?;
    // Reuse domain transitions but retain the recorded time, never the replay clock.
    let attempt = run.attempts.last_mut().expect("new attempt");
    attempt.started_at = event.occurred_at.clone();
    attempt.route_decision_id = start.route_decision_id;
    attempt.resolved_prompt_pack_id = start.resolved_prompt_pack_id;
    run.repair_claim = start.repair_claim;
    Ok(())
}

fn blank(value: &Option<String>) -> bool {
    value.as_ref().is_some_and(|value| value.trim().is_empty())
}

fn inherit_repair_usage(
    run: &mut TaskRun,
    event: &EventEnvelope,
    repair: RepairStarted,
) -> Result<(), StateStoreError> {
    let invalid = |reason| invalid_field(event, "repair", reason);
    let child_loop = required_id(event, "loop_run_id", event.loop_run_id.as_deref())?;
    let usage = repair.usage;
    if repair.parent_loop_run_id.trim().is_empty()
        || repair.parent_task_run_id.trim().is_empty()
        || child_loop == repair.parent_loop_run_id
        || run.task_run_id == repair.parent_task_run_id
        || usage.model_call_id() != format!("call-{}-step-1", repair.parent_loop_run_id)
    {
        return Err(invalid("invalid repair identity"));
    }
    let budget = &run.budget;
    if budget.steps_used != 0
        || budget.tool_calls_used != 0
        || budget.model_calls_used != 0
        || budget.goal_revisions_used != 0
        || budget.no_progress_steps_used != 0
        || budget.same_action_repetitions_used != 0
        || budget.consecutive_verification_failures != 0
    {
        return Err(invalid("repair cannot inherit local budget consumption"));
    }
    // The parent is a settled ledger prefix, never a pending call in this run.
    let tokens = run
        .reported_token_budget
        .as_mut()
        .ok_or_else(|| invalid("repair requires a reported token limit"))?;
    tokens
        .settle(
            usage.model_call_id(),
            usage.input_tokens(),
            usage.output_tokens(),
        )
        .map_err(|_| invalid("invalid repair usage"))?;
    if tokens.known_total_tokens() >= tokens.limit() {
        return Err(invalid("repair has no remaining tokens"));
    }
    Ok(())
}

fn required_id<'a>(
    event: &EventEnvelope,
    field: &str,
    value: Option<&'a str>,
) -> Result<&'a str, StateStoreError> {
    value
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| invalid_field(event, field, "missing envelope identity"))
}

#[cfg(test)]
mod closure_tests {
    use super::*;

    #[test]
    fn closure_token_budget_allows_exact_limit_and_rejects_overrun() {
        for (limit, expected) in [(10, true), (9, false)] {
            let mut tokens = ReportedTokenBudget::new(limit);
            tokens.check_send("call-1").unwrap();
            tokens.settle("call-1", Some(4), Some(6)).unwrap();
            assert_eq!(reported_tokens_settled(&tokens), expected);
        }
        let mut unknown = ReportedTokenBudget::new(10);
        unknown.check_send("call-1").unwrap();
        assert!(unknown.settle("call-1", Some(4), None).is_err());
        assert!(!reported_tokens_settled(&unknown));
    }
}
