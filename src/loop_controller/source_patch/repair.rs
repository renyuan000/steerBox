//! Publish one settled candidate under the original event and approval locks.
use super::*;
use crate::approval_contract::{
    consume_fixed_publication, disclosure_fits, live_fixed_publication, ApprovalRecord,
};
use crate::domain::repair_claim::{ORIGINAL, TARGET};
use crate::recovery_input::proposal::review_final_proposal;
use crate::workspace_read::read_verified_published_files;
use chrono::Utc;
use serde_json::Value;

pub(super) struct Binding<'a> {
    ledger: &'a PinnedApprovalLedger<'a>,
    grant: &'a ApprovalRecord,
    publication: &'a str,
    reserved_call: &'a str,
    clear: &'a dyn Fn() -> bool,
    inputs_match: &'a dyn Fn() -> bool,
}

impl Binding<'_> {
    pub(super) fn matches_call(&self, call: &str) -> bool {
        call == self.reserved_call
    }

    pub(super) fn attach(&self, payload: &mut Value) {
        payload["source_binding"] = json!("settled_repair_v1");
        payload["publication_sha256"] = json!(self.publication);
    }

    pub(super) fn check(&self, stage: PublicationStage) -> Result<(), LoopControllerError> {
        if matches!(
            stage,
            PublicationStage::Startup
                | PublicationStage::PendingApproval
                | PublicationStage::BeforeWrite
        ) && !(self.inputs_match)()
        {
            return Err(rejected());
        }
        self.live().then_some(()).ok_or_else(rejected)
    }

    pub(super) fn live(&self) -> bool {
        if !(self.clear)() {
            return false;
        }
        let now = Utc::now();
        self.grant.resolved_at.is_some_and(|at| at <= now) && now < self.grant.request.expires_at
    }

    pub(super) fn authorize(
        &self,
        c: &mut ReadOnlyLoopController,
        patch: &Publication<'_>,
    ) -> Result<(), LoopControllerError> {
        let ledger = self.ledger;
        let consumed = consume_fixed_publication(
            ledger.parent,
            ledger.metadata,
            ledger.raw_lines,
            ledger.records,
            &self.grant.request,
        )?;
        let mut expected = self.grant.clone();
        expected.status = ApprovalStatus::Consumed;
        if consumed != expected || Utc::now() >= self.grant.request.expires_at {
            return Err(rejected());
        }
        let mut authorized = json!({
            "approval_request_id":self.grant.request.request_id,
            "workspace_root_hash":patch.root, "verification_required":"source_readback_v1",
            "path":TARGET, "before_sha256":ORIGINAL, "after_sha256":patch.patch.after_sha256,
        });
        self.attach(&mut authorized);
        c.append_model_event("source_patch_authorized", "step-1:authorized", authorized)?;
        Ok(())
    }
}

pub(in crate::loop_controller) fn publish_reviewed(
    config: &RuntimeConfig,
    ledger: &PinnedApprovalLedger<'_>,
    workspace: &Path,
    directory: &Path,
    request: &ApprovalRequest,
    evidence: &Value,
    clear: &dyn Fn() -> bool,
) -> Option<Value> {
    let grant = live_fixed_publication(ledger.records, request).ok()?;
    let root = request.session_id.strip_prefix("publish-")?;
    let id = format!("{root}-repair");
    let state = StateStore::rebuild(ledger.events).ok()?;
    let run = state.task_run(root)?;
    let workspace_ref = run.workspace_ref.as_deref()?;
    let artifact = run.repair_settlement()?.output_artifact_ref.as_deref()?;
    let versions = BTreeMap::from([(TARGET.to_owned(), ORIGINAL.to_owned())]);
    let patch =
        review_final_proposal(directory, workspace, &config.data_root, artifact, |bytes| {
            Some(prepare_scoped(workspace, &versions, bytes).ok()?.1)
        })?;
    let sequence = ledger.events.len() as u64 + 1;
    let start = run.repair_publication_start(
        &config.project_ref,
        evidence["settlement_sequence"].as_u64()?,
        &patch.after_sha256,
        sequence,
    )?;
    let publication = start.payload["repair_publication"]["publication_sha256"].as_str()?;
    let mut consumed = grant.clone();
    consumed.status = ApprovalStatus::Consumed;
    if request.project_id != config.project_ref
        || request.request_id
            != start.payload["repair_publication"]["approval_request_id"].as_str()?
        || request.capability != format!("empty-sum-repair-publication-v1:{publication}")
        || evidence["publication_sha256"] != publication
        || evidence["proposal_sha256"] != artifact
        || evidence["after_sha256"] != patch.after_sha256
        || start.occurred_at.parse::<chrono::DateTime<Utc>>().ok()? < grant.resolved_at?
        || !disclosure_fits(ledger.metadata.len(), ledger.raw_lines, &consumed).ok()?
        || ledger.events.iter().any(|e| e.event_id == start.event_id)
    {
        return None;
    }
    StateStore::replay(ledger.events.iter().chain([&start])).ok()?;
    let fixed = super::super::empty_sum::fixed_inputs();
    let inputs_match = || {
        identity(config, workspace).ok().as_deref() == Some(workspace_ref)
            && read_verified_published_files(
                workspace,
                TARGET,
                ORIGINAL,
                Some(&fixed),
                workspace_ref,
            )
            .is_some()
            && review_final_proposal(directory, workspace, &config.data_root, artifact, |_| {
                Some(())
            })
            .is_some()
    };
    // Under the event lock: loop start, step start, policy, authorization,
    // then source_patch_started. This path never drains unrelated commands.
    let call = tool_call_identity(&id, sequence.checked_add(4)?, STEP, TOOL).ok()?;
    let binding = Binding {
        reserved_call: &call,
        ledger,
        grant,
        publication,
        clear,
        inputs_match: &inputs_match,
    };
    let edit = Publication {
        workspace,
        relative: TARGET,
        root: workspace_ref.into(),
        before: ORIGINAL,
        patch,
        scope: None,
        proposal_source: None,
        in_task: None,
        repair: Some(binding),
    };
    check_append_boundaries(config).ok()?;
    let tools = unused_tool_history(config, &id, root, Some(&call)).ok()?;
    let mut events = EventLog::open_for_append(ledger.event_path).ok()?;
    edit.check_capacity(config, &events, &id, PublicationStage::Startup)
        .ok()?;
    let writable = ledger.parent.open_existing_append().ok()?;
    if crate::recovery_inspector::metadata_changed(ledger.metadata, &writable.metadata().ok()?)
        || events.read_all().ok()? != ledger.events
    {
        return None;
    }
    edit.repair
        .as_ref()?
        .check(PublicationStage::Startup)
        .ok()?;
    let mut bytes = serde_json::to_vec(&start).ok()?;
    bytes.push(b'\n');
    persist_pinned_evidence(ledger.event_path, ledger.event_metadata, Some(&bytes))?.ok()?;
    events = EventLog::open_for_append(ledger.event_path).ok()?;
    events.attach_writer(ledger.event_writer).ok()?;
    let mut goal = GoalContract::new(
        format!("goal-{id}"),
        config.project_ref.clone(),
        "publish one approved source patch and verify bytes",
        vec![TARGET.into()],
        vec![".steerbox".into()],
        vec!["source_bytes_verified".into()],
    );
    goal.allowed_tools = vec![TOOL.into()];
    goal.risk_level = RiskLevel::High;
    goal.rollback_or_compensation_plan = "manual_reconciliation".into();
    let active = LoopRun::new(id.clone(), goal.goal_id.clone(), root);
    // execute_step spends the pre-start budget in memory. Replay charges
    // the identical slots at the fence, even on an interrupted prefix.
    let mut c = ReadOnlyLoopController::from_started_loop(events, goal, active, run.clone())
        .with_tool_call_store(tools)
        .with_audit_stores(config.traces_path(), config.side_effects_path());
    c.bind_workspace_root(edit.root.clone());
    let verified = edit
        .execute_step(config, &mut c, &mut false, &mut false)
        .ok()?;
    edit.prepare_action(config, &mut c, PublicationStage::Completing)
        .ok()?;
    read_verified_published_files(
        workspace,
        TARGET,
        &edit.patch.after_sha256,
        Some(&fixed),
        workspace_ref,
    )?;
    // The parent attempt remains running until independent build and tests.
    c.loop_run.complete();
    append_loop_event(
        &mut c.event_log,
        &c.goal,
        &c.loop_run,
        "loop_completed",
        &format!("{id}:completed"),
        json!({"status":"completed"}),
        run.current_attempt_id.clone(),
    )
    .ok()?;
    let history = c.event_log.read_all().ok()?;
    let projected = StateStore::rebuild(&history).ok()?;
    if !history.starts_with(ledger.events)
        || history.get(ledger.events.len())? != &start
        || projected.task_run(root)?.budget != c.budget
    {
        return None;
    }
    let saved = projected.persist(config.state_path()).is_ok();
    Some(json!({
        "schema":"empty-sum-v1:publication-result:1", "status":"applied",
        "source_published":true, "bytes_verified":true, "tests_run":false,
        "verification_event_id":verified.event_id, "verification_sequence":verified.sequence,
        "publication_sha256":publication, "proposal_sha256":artifact, "source_path":TARGET,
        "source_binding":"settled_repair_v1",
        "before_sha256":ORIGINAL, "after_sha256":edit.patch.after_sha256,
        "loop_run_id":id, "task_run_id":root, "attempt_id":run.current_attempt_id,
        "state_projection":if saved {"updated"} else {"failed_or_uncertain"},
    }))
}
