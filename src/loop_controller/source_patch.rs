//! Operator-only source publication. No model, shell, or provider tool registration.
use super::*;
use crate::approval_contract::{ApprovalDecision, ApprovalScope};
use crate::domain::{VerificationResult, VerificationStatus};
use crate::runtime_config::RuntimeConfig;
use crate::tool_executor::source_patch::{
    prepare, prepare_scoped, read_version_set, PreparedPatch, ScopedProposal,
};
use crate::tool_registry::{SideEffectClass, ToolProfile};
use std::collections::BTreeMap;
use std::path::Path;

const TOOL: &str = "edit_source";
const STEP: &str = "step-1";

#[derive(Debug, Error)]
pub enum ApplyError {
    #[error("invalid source patch configuration, workspace or run key")]
    Invalid,
    #[error("source patch or approved version does not match")]
    Mismatch,
    #[error("source patch history unavailable or run key already used")]
    History,
    #[error("source patch stopped: {reason}; {state}; audit_incomplete={audit_incomplete}")]
    Stopped {
        reason: &'static str,
        state: &'static str,
        audit_incomplete: bool,
    },
}

struct Publication<'a> {
    workspace: &'a Path,
    relative: &'a str,
    root: String,
    before: &'a str,
    patch: PreparedPatch,
    scope: Option<VersionSet<'a>>,
}

struct VersionSet<'a> {
    versions: &'a BTreeMap<String, String>,
    digest: String,
    approval: String,
}

struct RecordedVerification {
    result: VerificationResult,
    event_id: String,
    sequence: u64,
}

#[cfg(unix)]
fn workspace_identity(workspace: &Path) -> Result<String, ApplyError> {
    use std::os::unix::fs::MetadataExt;
    if workspace.canonicalize().ok().as_deref() != Some(workspace) {
        return Err(ApplyError::Invalid);
    }
    let meta = workspace.metadata().map_err(|_| ApplyError::Invalid)?;
    Ok(crate::workspace_read::workspace_root_hash(
        workspace,
        meta.dev(),
        meta.ino(),
    ))
}

#[cfg(not(unix))]
fn workspace_identity(_: &Path) -> Result<String, ApplyError> {
    Err(ApplyError::Invalid)
}

fn identity(config: &RuntimeConfig, workspace: &Path) -> Result<String, ApplyError> {
    let runtime = &config.data_root;
    if workspace.starts_with(runtime)
        || runtime.starts_with(workspace)
        || runtime.canonicalize().ok().as_deref() != Some(runtime.as_path())
    {
        return Err(ApplyError::Invalid);
    }
    workspace_identity(workspace)
}

pub(crate) fn intent_digest(
    root: &str,
    path: &str,
    before: &str,
    after: &str,
    set: Option<(&str, &str, &str)>,
) -> Result<String, serde_json::Error> {
    let bytes = match set {
        Some((set, project, run)) => serde_json::to_vec(&(
            "source-set-v1",
            project,
            run,
            root,
            path,
            before,
            after,
            set,
        ))?,
        None => serde_json::to_vec(&(root, path, before, after))?,
    };
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

fn set_digest(versions: &BTreeMap<String, String>) -> Result<String, ApplyError> {
    let encoded = serde_json::to_vec(versions).map_err(|_| ApplyError::Invalid)?;
    Ok(format!("sha256:{:x}", Sha256::digest(encoded)))
}

fn scoped_publication<'a>(
    config: &RuntimeConfig,
    key: &str,
    workspace: &'a Path,
    versions: &'a BTreeMap<String, String>,
    input: impl std::io::Read,
) -> Result<(ScopedProposal, Publication<'a>), ApplyError> {
    let root = identity(config, workspace)?;
    let (proposal, patch) =
        prepare_scoped(workspace, versions, input).map_err(|_| ApplyError::Mismatch)?;
    let (relative, before) = versions
        .get_key_value(&proposal.path)
        .ok_or(ApplyError::Mismatch)?;
    let digest = set_digest(versions)?;
    let run = format!("loop-{key}");
    let hash = intent_digest(
        &root,
        relative,
        before,
        &patch.after_sha256,
        Some((&digest, &config.project_ref, &run)),
    )
    .map_err(|_| ApplyError::Invalid)?;
    if identity(config, workspace)? != root {
        return Err(ApplyError::Mismatch);
    }
    let scope = VersionSet {
        versions,
        digest,
        approval: format!("sha256:{hash}"),
    };
    Ok((
        proposal,
        Publication {
            workspace,
            relative,
            root,
            before,
            patch,
            scope: Some(scope),
        },
    ))
}

/// Return the private proposal plus a digest for separate operator approval.
pub fn review_for_approval(
    config_path: &Path,
    key: &str,
    workspace: &Path,
    versions: &BTreeMap<String, String>,
    input: impl std::io::Read,
) -> Result<serde_json::Value, ApplyError> {
    let config = load_config(config_path, key)?;
    let (proposal, publication) = scoped_publication(&config, key, workspace, versions, input)?;
    let mut result = serde_json::to_value(proposal).map_err(|_| ApplyError::Invalid)?;
    result["approval_sha256"] = json!(publication.scope.ok_or(ApplyError::Invalid)?.approval);
    Ok(result)
}

pub fn apply_scoped_once(
    config_path: &Path,
    key: &str,
    workspace: &Path,
    versions: &BTreeMap<String, String>,
    approved: &str,
    input: impl std::io::Read,
) -> Result<serde_json::Value, ApplyError> {
    let config = load_config(config_path, key)?;
    let (_, publication) = scoped_publication(&config, key, workspace, versions, input)?;
    if !publication
        .scope
        .as_ref()
        .is_some_and(|s| s.approval == approved)
    {
        return Err(ApplyError::Mismatch);
    }
    publish_once(config, key, publication)
}

pub(super) fn valid_key(key: &str) -> bool {
    (1..=64).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn load_config(config_path: &Path, key: &str) -> Result<RuntimeConfig, ApplyError> {
    if !valid_key(key) {
        return Err(ApplyError::Invalid);
    }
    RuntimeConfig::load(config_path).map_err(|_| ApplyError::Invalid)
}

/// Recheck a completed publication against current bytes. No store is created
/// and no verification event is appended to the finished attempt.
pub fn verify_source(
    config_path: &Path,
    key: &str,
    workspace: &Path,
    versions: Option<&BTreeMap<String, String>>,
) -> Option<serde_json::Value> {
    let verified = verified_source_publication(
        config_path,
        key,
        workspace,
        versions,
        |_| Some(()),
        |publication, _, ()| Some(publication),
    )?;
    Some(
        json!({"status":"verified","bytes_verified":true,"tests_run":false,
        "loop_run_id":verified.loop_run_id,"task_run_id":verified.task_run_id,
        "verification_event_id":verified.verification_event_id,"verification_sequence":verified.verification_sequence,
        "after_sha256":verified.after_sha256,"attempt_id":verified.attempt_id}),
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VerifiedSourcePublication {
    pub(crate) project_id: String,
    pub(crate) loop_run_id: String,
    pub(crate) task_run_id: String,
    pub(crate) attempt_id: String,
    pub(crate) verification_event_id: String,
    pub(crate) verification_sequence: u64,
    pub(crate) workspace_root_hash: String,
    pub(crate) path: String,
    pub(crate) before_sha256: String,
    pub(crate) after_sha256: String,
    pub(crate) source_set_sha256: Option<String>,
}

pub(super) struct PinnedApprovalLedger<'a> {
    pub(super) runtime: &'a Path,
    pub(super) parent: &'a crate::audit_store::AuditParent,
    pub(super) metadata: &'a std::fs::Metadata,
    pub(super) raw_lines: usize,
    pub(super) records: &'a BTreeMap<String, crate::approval_contract::ApprovalRecord>,
}

/// Bind history to the observed bytes, then finish under the same store locks.
pub(super) fn verified_source_publication<T, I>(
    config_path: &Path,
    key: &str,
    workspace: &Path,
    versions: Option<&BTreeMap<String, String>>,
    check_inputs: impl FnOnce(&VerifiedSourcePublication) -> Option<I>,
    finish: impl FnOnce(VerifiedSourcePublication, PinnedApprovalLedger<'_>, I) -> Option<T>,
) -> Option<T> {
    use crate::audit_store::AuditParent;
    use crate::tool_executor::source_patch::{valid_target, validate_proposal_scope};
    use crate::workspace_read::{
        read_single_link_regular_bounded, MAX_WORKSPACE_VERIFICATION_BYTES,
    };

    if !valid_key(key) {
        return None;
    }
    let bytes =
        read_single_link_regular_bounded(config_path, MAX_WORKSPACE_VERIFICATION_BYTES).ok()?;
    let config = RuntimeConfig::from_json_str(std::str::from_utf8(&bytes).ok()?).ok()?;
    let root = identity(&config, workspace).ok()?;
    let open = |path: &Path| AuditParent::open(path, false).ok()??.open_read().ok()?;
    let mut events = open(&config.events_path())?;
    events.try_lock().ok()?;
    let event_meta = events.metadata().ok()?;
    // ApprovalStore serializes writes on the sibling lock, not on the ledger.
    // Open the existing lock read-only: missing evidence must never initialize a store.
    let mut lock_name = config.approvals_path().into_os_string();
    lock_name.push(".lock");
    let lock_path = Path::new(&lock_name);
    let lock = open(lock_path)?;
    lock.try_lock().ok()?;
    let lock_meta = lock.metadata().ok()?;
    let approval_parent = AuditParent::open(&config.approvals_path(), false).ok()??;
    let mut approvals = approval_parent.open_read().ok()??;
    let approval_meta = approvals.metadata().ok()?;
    let history =
        crate::recovery_input::verified_publication(&config, key, &mut events, &mut approvals)?;
    let auth = history.authorized;
    let verified = history.verified;
    let path = auth.payload["path"].as_str()?;
    let after = auth.payload["after_sha256"].as_str()?;
    if auth.payload["workspace_root_hash"] != root || !valid_target(workspace, path) {
        return None;
    }
    let source_set_sha256 = match (auth.payload.get("source_set_sha256"), versions) {
        (None, None) => None,
        (Some(hash), Some(set)) => {
            validate_proposal_scope(workspace, set).ok()?;
            if hash != &set_digest(set).ok()? || auth.payload["before_sha256"] != *set.get(path)? {
                return None;
            }
            Some(hash.as_str()?.to_owned())
        }
        _ => return None,
    };
    let changed = |path: &Path, before: &std::fs::Metadata| {
        Some(crate::recovery_inspector::metadata_changed(
            before,
            &open(path)?.metadata().ok()?,
        ))
    };
    let publication = VerifiedSourcePublication {
        project_id: verified.project_id?,
        loop_run_id: verified.loop_run_id?,
        task_run_id: verified.task_run_id?,
        attempt_id: verified.attempt_id?,
        verification_event_id: verified.event_id,
        verification_sequence: verified.sequence_no?,
        workspace_root_hash: root,
        path: path.to_owned(),
        before_sha256: auth.payload["before_sha256"].as_str()?.to_owned(),
        after_sha256: after.to_owned(),
        source_set_sha256,
    };
    // Keep both store locks until any recipe-specific inputs are also checked.
    let root = &publication.workspace_root_hash;
    if !crate::workspace_read::verify_published_files(workspace, path, after, versions, root) {
        return None;
    }
    let inputs = check_inputs(&publication)?;
    if identity(&config, workspace).ok()? != *root
        || changed(&config.events_path(), &event_meta)?
        || changed(&config.approvals_path(), &approval_meta)?
        || changed(lock_path, &lock_meta)?
    {
        return None;
    }
    finish(
        publication,
        PinnedApprovalLedger {
            runtime: &config.data_root,
            parent: &approval_parent,
            metadata: &approval_meta,
            raw_lines: history.raw_lines,
            records: &history.approvals,
        },
        inputs,
    )
}

/// Both trusted digests must come from the operator, outside the patch document.
pub fn apply_once(
    config_path: &Path,
    key: &str,
    workspace: &Path,
    relative: &str,
    before: &str,
    approved_after: &str,
    input: impl std::io::Read,
) -> Result<serde_json::Value, ApplyError> {
    if !crate::redaction::redact_text(relative).is_ok_and(|clean| clean == relative) {
        return Err(ApplyError::Invalid);
    }
    let config = load_config(config_path, key)?;
    let root = identity(&config, workspace)?;
    let patch = prepare(workspace, relative, before, input).map_err(|_| ApplyError::Mismatch)?;
    if patch.after_sha256 != approved_after || identity(&config, workspace)? != root {
        return Err(ApplyError::Mismatch);
    }
    let publication = Publication {
        workspace,
        relative,
        root,
        before,
        patch,
        scope: None,
    };
    publish_once(config, key, publication)
}

fn publish_once(
    config: RuntimeConfig,
    key: &str,
    publication: Publication<'_>,
) -> Result<serde_json::Value, ApplyError> {
    let relative = publication.relative;
    let workspace = publication.workspace;
    let loop_id = format!("loop-{key}");
    let task_id = format!("task-{key}");
    let mut events = EventLog::open(config.events_path()).map_err(|_| ApplyError::History)?;
    let _writer = events.try_run_writer().map_err(|_| ApplyError::History)?;
    if identity(&config, workspace)? != publication.root {
        return Err(ApplyError::Invalid);
    }
    let tools =
        check_history(&config, &events, &loop_id, &task_id).map_err(|_| ApplyError::History)?;
    let mut goal = GoalContract::new(
        format!("goal-{key}"),
        config.project_ref.clone(),
        "publish one approved source patch and verify bytes",
        vec![relative.into()],
        vec![".steerbox".into()],
        vec!["source_bytes_verified".into()],
    );
    goal.allowed_tools = vec![TOOL.into()];
    goal.risk_level = RiskLevel::High;
    goal.rollback_or_compensation_plan = "manual_reconciliation".into();
    let mut controller = ReadOnlyLoopController::start(
        events,
        goal,
        &loop_id,
        &task_id,
        LoopBudget::new(1, 1, 0, 1, 0, 1, 1, 1),
    )
    .map_err(|_| ApplyError::History)?
    .with_command_inbox(UserCommandInbox::open(config.commands_path()))
    .with_tool_call_store(tools)
    .with_audit_stores(config.traces_path(), config.side_effects_path());
    controller.bind_workspace_root(publication.root.clone());
    let mut started = false;
    let mut audit_incomplete = false;
    let verified = publication
        .execute(
            &config,
            &mut controller,
            &mut started,
            &mut audit_incomplete,
        )
        .map_err(|error| {
            let state = if started {
                "check workspace and history before any further write"
            } else {
                "not published"
            };
            audit_incomplete |= matches!(
                error,
                LoopControllerError::EventLog(_)
                    | LoopControllerError::EventEnvelope(_)
                    | LoopControllerError::ToolCallStore(_)
                    | LoopControllerError::AuditStore(_)
                    | LoopControllerError::ApprovalContract(_)
                    | LoopControllerError::PolicyGate(_)
                    | LoopControllerError::UserCommandInbox(_)
            );
            audit_incomplete |= controller.close_failed_run(state).is_err();
            ApplyError::Stopped {
                reason: error.stop_audit_summary(),
                state,
                audit_incomplete,
            }
        })?;
    let mut result = json!({"status":"applied","written":true,"bytes_verified":true,"tests_run":false,
        "verification_result":verified.result,
        "verification_event_id":verified.event_id,"verification_sequence":verified.sequence,
        "before_sha256":publication.before,"after_sha256":publication.patch.after_sha256,
        "loop_run_id":loop_id,"task_run_id":task_id});
    if let Some(scope) = publication.scope {
        result["approval_sha256"] = json!(scope.approval);
    }
    Ok(result)
}

fn rejected() -> LoopControllerError {
    LoopControllerError::WorkspaceToolExecution("source publication rejected".into())
}

// A valid final JSON object without a newline is readable but unsafe to append to.
fn check_append_boundaries(config: &RuntimeConfig) -> std::io::Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    for path in [
        config.approvals_path(),
        config.checkpoints_path(),
        config.commands_path(),
        config.tool_calls_path(),
        config.side_effects_path(),
        config.traces_path(),
    ] {
        let Some(parent) = crate::audit_store::AuditParent::open(&path, false)? else {
            continue;
        };
        let Some(mut file) = parent.open_read()? else {
            continue;
        };
        if file.metadata()?.len() > 0 {
            file.seek(SeekFrom::End(-1))?;
            let mut byte = [0];
            file.read_exact(&mut byte)?;
            if byte[0] != b'\n' {
                return Err(std::io::ErrorKind::InvalidData.into());
            }
        }
    }
    Ok(())
}

fn check_history(
    config: &RuntimeConfig,
    events: &EventLog,
    id: &str,
    task: &str,
) -> Result<ToolCallRecordStore, LoopControllerError> {
    check_append_boundaries(config).map_err(|_| rejected())?;
    crate::provider_runner::check_repair_reservations(events.path(), id, task)
        .map_err(|_| rejected())?;
    if events.contains_run_identity(id, task)?
        || ModelCallStore::open(config.model_calls_path())?
            .contains_run_identity(task, &format!("call-{id}-step-1"))?
        || CheckpointStore::open(config.checkpoints_path())
            .latest_for(id, None)?
            .is_some()
        || SideEffectLedger::open(config.side_effects_path())
            .read_all()?
            .iter()
            .any(|r| r.loop_run_id == id)
        || TraceStore::open(config.traces_path())
            .read_all()?
            .iter()
            .any(|r| r.loop_run_id.as_deref() == Some(id))
        || ApprovalStore::inspect(config.approvals_path())?
            .iter()
            .any(|r| r.request.session_id == id || r.request.task_run_id == task)
    {
        return Err(rejected());
    }
    let tools = ToolCallRecordStore::open(config.tool_calls_path())?;
    if tools.contains_run_identity(id, task)? {
        return Err(rejected());
    }
    Ok(tools)
}

impl Publication<'_> {
    fn execute(
        &self,
        config: &RuntimeConfig,
        c: &mut ReadOnlyLoopController,
        started: &mut bool,
        audit_incomplete: &mut bool,
    ) -> Result<RecordedVerification, LoopControllerError> {
        c.prepare_action()?;
        let mut registry = ToolRegistry::new();
        registry
            .register(ToolProfile {
                tool_id: TOOL.into(),
                name: "Apply source patch".into(),
                description: "Publish one approved candidate and verify its bytes".into(),
                input_schema: json!({"type":"object","required":["expected","replacement"]}),
                output_schema: json!({"type":"object","required":["written","bytes_verified"]}),
                side_effect_class: SideEffectClass::WorkspaceWrite,
                risk_level: RiskLevel::High,
                allowed_in_modes: vec![crate::domain::HumanSteeringMode::HumanSteerableLoop],
                recipe_ref: Some("source-patch-workspace".into()),
                version: 1,
            })
            .map_err(|_| rejected())?;
        c.budget
            .consume_step()
            .map_err(LoopControllerError::BudgetExhausted)?;
        c.sync_task_run_budget();
        let mut step = LoopStep::new(STEP, &c.loop_run.loop_run_id, c.next_step_no, "act");
        c.next_step_no += 1;
        append_step_event(
            &mut c.event_log,
            &c.goal,
            &c.loop_run,
            &step,
            "step_started",
            "step-1:started",
            json!({"phase":"act","step_no":step.step_no}),
            c.task_run.current_attempt_id.clone(),
        )?;
        let verification = self
            .publish(config, c, &registry, started, audit_incomplete)
            .inspect_err(|_| {
                step.fail("source publication failed");
                *audit_incomplete |= append_step_event(
                    &mut c.event_log,
                    &c.goal,
                    &c.loop_run,
                    &step,
                    "step_failed",
                    "step-1:failed",
                    json!({"summary": step.summary}),
                    c.task_run.current_attempt_id.clone(),
                )
                .is_err();
            })?;
        let summary = "source bytes verified; tests not run";
        c.record_attempt_verification("bytes_verified_tests_not_run");
        step.complete(summary);
        // Completion append may fail after writing. Never append a conflicting terminal.
        append_step_event(
            &mut c.event_log,
            &c.goal,
            &c.loop_run,
            &step,
            "step_completed",
            "step-1:completed",
            json!({"summary":summary}),
            c.task_run.current_attempt_id.clone(),
        )?;
        c.complete()?;
        Ok(verification)
    }

    fn publish(
        &self,
        config: &RuntimeConfig,
        c: &mut ReadOnlyLoopController,
        registry: &ToolRegistry,
        started: &mut bool,
        audit_incomplete: &mut bool,
    ) -> Result<RecordedVerification, LoopControllerError> {
        self.authorize(config, c, registry)?;
        let before = workspace_content_hash(self.relative, self.patch.source.as_bytes());
        let after = workspace_content_hash(self.relative, self.patch.candidate.as_bytes());
        let checkpoints = CheckpointStore::open(config.checkpoints_path());
        let mut boundary = CheckpointMetadata {
            checkpoint_id: "step-1:checkpoint:before-write".into(),
            goal_id: c.goal.goal_id.clone(),
            loop_run_id: c.loop_run.loop_run_id.clone(),
            step_id: Some(STEP.into()),
            files: vec![self.relative.into()],
            diff_boundary: format!("before={before};after=pending"),
            recoverability: WORKSPACE_WRITE_UNCERTAIN.into(),
            side_effect_refs: vec!["step-1:side-effect".into()],
            created_at: chrono::Utc::now().to_rfc3339(),
        };
        checkpoints.append_write_intent(boundary.clone(), after.clone())?;
        c.budget
            .consume_tool_call()
            .map_err(LoopControllerError::BudgetExhausted)?;
        c.sync_task_run_budget();
        let sequence = c.append_model_event(
            "source_patch_started",
            "step-1:publish",
            json!({"tool_id":TOOL,"workspace_root_hash":self.root,"action_id":"source-step-1",
                "path":self.relative,"side_effect_class":"workspace_write"}),
        )?;
        let call = tool_call_identity(&c.loop_run.loop_run_id, sequence, STEP, TOOL)?;
        c.record_tool_call_record(
            registry,
            TOOL,
            STEP,
            &call,
            "started",
            "source publication started",
        )?;
        c.record_tool_audit(
            registry,
            TOOL,
            STEP,
            "started",
            "source publication started",
        )?;
        let result = (|| {
            c.prepare_action()?;
            if let Some(scope) = &self.scope {
                read_version_set(self.workspace, scope.versions, self.relative)
                    .map_err(|_| rejected())?;
            }
            if identity(config, self.workspace).ok().as_ref() != Some(&self.root) {
                return Err(rejected());
            }
            *started = true;
            crate::workspace_edit::publish_source(
                self.workspace,
                &c.goal,
                self.relative,
                &self.patch.source,
                &self.patch.candidate,
            )
            .map_err(|_| rejected())?;
            c.append_model_event(
                "file_change_recorded",
                "step-1:file_change_recorded",
                json!({"tool_id":TOOL, "path":self.relative, "recipe_ref":"source-patch-workspace",
                    "action_id":"source-step-1","workspace_root_hash":self.root}),
            )?;
            // Reopen with the same FD, link, size and digest rules as preparation.
            let started_at = chrono::Utc::now();
            let actual = crate::tool_executor::read_authorized_source(
                &self.workspace.join(self.relative),
                &self.patch.after_sha256,
            )?;
            if let Some(scope) = &self.scope {
                for (path, digest) in scope
                    .versions
                    .iter()
                    .filter(|(path, _)| *path != self.relative)
                {
                    crate::tool_executor::read_authorized_source(
                        &self.workspace.join(path),
                        digest,
                    )?;
                }
            }
            if actual != self.patch.candidate
                || identity(config, self.workspace).ok().as_ref() != Some(&self.root)
            {
                return Err(rejected());
            }
            let finished_at = chrono::Utc::now();
            if finished_at < started_at {
                return Err(rejected());
            }
            let verification = VerificationResult {
                verification_id: format!("{}:{STEP}:source_bytes", c.loop_run.loop_run_id),
                task_id: c.task_run.task_id.clone(),
                task_run_id: c.task_run.task_run_id.clone(),
                attempt_id: c.current_attempt_id().ok_or_else(rejected)?.into(),
                check_type: "source_bytes".into(),
                command_or_evaluator_ref: "source_readback_v1".into(),
                status: VerificationStatus::Passed,
                exit_code: None,
                output_summary: None,
                artifact_refs: vec![self.patch.after_sha256.clone()],
                failure_category: None,
                started_at,
                finished_at,
            };
            boundary.checkpoint_id = "step-1:checkpoint:after-write".into();
            boundary.diff_boundary = format!("before={before};after={after}");
            boundary.recoverability = "verified_local_workspace_restore_or_escalate".into();
            boundary.created_at = chrono::Utc::now().to_rfc3339();
            checkpoints.append(&boundary)?;
            let (event_id, sequence) = c.append_model_event_with_id(
                "source_bytes_verified",
                "step-1:bytes_verified",
                json!({"tool_id":TOOL,"after_sha256":self.patch.after_sha256,"tests_run":false,
                    "verification_result":verification,
                    "action_id":"source-step-1","path":self.relative,"workspace_root_hash":self.root}),
            )?;
            Ok(RecordedVerification {
                result: verification,
                event_id,
                sequence,
            })
        })();
        let verification = result.inspect_err(|_| {
            if *started {
                *audit_incomplete |= c
                    .append_workspace_recovery_required(
                        STEP,
                        self.relative,
                        &boundary.side_effect_refs,
                        crate::audit_store::RecoveryAction::ManualIntervention,
                    )
                    .is_err();
            }
            *audit_incomplete |= c
                .record_tool_audit(
                    registry,
                    TOOL,
                    STEP,
                    if *started { "uncertain" } else { "failed" },
                    "source publication interrupted",
                )
                .is_err();
            *audit_incomplete |= c
                .record_tool_call_record(
                    registry,
                    TOOL,
                    STEP,
                    &call,
                    "failed",
                    "source publication interrupted",
                )
                .is_err();
        })?;
        let summary = "source bytes verified; tests not run";
        c.record_tool_audit(registry, TOOL, STEP, "completed", summary)?;
        c.record_tool_call_record(registry, TOOL, STEP, &call, "completed", summary)?;
        Ok(verification)
    }

    fn authorize(
        &self,
        config: &RuntimeConfig,
        c: &mut ReadOnlyLoopController,
        registry: &ToolRegistry,
    ) -> Result<(), LoopControllerError> {
        let id = &c.loop_run.loop_run_id;
        let request = PolicyRequest {
            policy_event_id: c.event_log.invocation_id(id, "step-1:policy")?,
            tool_id: TOOL.into(),
            project_id: c.goal.project_id.clone(),
            goal_id: c.goal.goal_id.clone(),
            task_run_id: c.loop_run.task_run_id.clone(),
            loop_run_id: id.clone(),
            step_id: STEP.into(),
            correlation_id: id.clone(),
            human_steering_mode: c.goal.human_steering_mode,
        };
        let gate = PolicyGate::new();
        let decision = gate.evaluate(registry, &c.goal, &request);
        gate.record_decision(&mut c.event_log, &request, &decision)?;
        if decision.decision != PolicyDecision::RequireHumanApproval {
            return Err(rejected());
        }
        let intent = intent_digest(
            &self.root,
            self.relative,
            self.before,
            &self.patch.after_sha256,
            self.scope
                .as_ref()
                .map(|s| (s.digest.as_str(), c.goal.project_id.as_str(), id.as_str())),
        )
        .map_err(|_| rejected())?;
        let now = chrono::Utc::now();
        let approval = ApprovalRequest::at(
            format!("{id}:{STEP}:{TOOL}:approval"),
            request.project_id,
            id.clone(),
            request.task_run_id,
            TOOL,
            format!("source-edit:{intent}"),
            "metadata_only",
            "local operator approved one version-bound source edit",
            now,
            now + chrono::Duration::minutes(15),
        )?;
        let approvals = ApprovalStore::open(config.approvals_path());
        if approvals.submit(approval.clone())?.status != ApprovalStatus::Pending {
            return Err(rejected());
        }
        approvals.resolve(
            &approval.request_id,
            ApprovalDecision::Approve(ApprovalScope::Once),
        )?;
        if !approvals.consume(&approval)? {
            return Err(rejected());
        }
        let mut authorized = json!({"approval_request_id":approval.request_id,"workspace_root_hash":self.root,
            "verification_required":"source_readback_v1",
            "path":self.relative,"before_sha256":self.before,"after_sha256":self.patch.after_sha256});
        if let Some(scope) = &self.scope {
            authorized["source_set_sha256"] = json!(scope.digest);
            authorized["approval_sha256"] = json!(scope.approval);
        }
        c.append_model_event("source_patch_authorized", "step-1:authorized", authorized)?;
        Ok(())
    }
}
