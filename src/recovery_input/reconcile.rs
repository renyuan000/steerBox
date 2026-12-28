use super::{
    io, validation, RecoveryInputError, RecoveryInputPaths, RecoverySource, RecoveryState,
    RecoveryVerdict, SourceBoundary, SourceContent, AUDIT_CAP, EVENT_CAP, SOURCES,
};
use crate::approval_contract::{ApprovalRecord, ApprovalStatus};
use crate::audit_store::TraceRecord;
use crate::domain::{EventEnvelope, LoopStatus, ToolCallRecord};
use crate::model_contracts::{ModelCallFailureRecord, ModelCallRecord};
use crate::state_store::StateStore;
use crate::user_command_inbox::{CommandKind, CommandStatus, UserCommandEntry};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};

mod interrupt;

pub(super) const RECORD_LIMIT: u32 = 10_000;
pub(super) const LINE_CAP: usize = 1024 * 1024;

pub(super) struct Scan {
    pub(super) sources: Vec<SourceBoundary>,
    pub(super) event_sequence: u64,
    pub(super) verdict: RecoveryVerdict,
}

pub(super) fn decode_events(lines: &[&[u8]]) -> Result<Vec<EventEnvelope>, RecoveryInputError> {
    let mut events = Vec::with_capacity(lines.len());
    let mut ids = HashSet::new();
    for (offset, line) in lines.iter().enumerate() {
        let event: EventEnvelope = validation::decode(line)?;
        if event.schema_version != 1
            || event.sequence_no != Some(offset as u64 + 1)
            || event.event_id.trim().is_empty()
            || !ids.insert(event.event_id.clone())
        {
            return Err(RecoveryInputError::InvalidRecord);
        }
        // Deserialize does not itself enforce the sensitive-payload-key gate.
        EventEnvelope::new(
            "check",
            "check",
            "check",
            "check",
            "check",
            event.payload.clone(),
        )
        .map_err(|_| RecoveryInputError::InvalidRecord)?;
        events.push(event);
    }
    Ok(events)
}

pub(super) fn decode_approvals(
    lines: &[&[u8]],
) -> Result<BTreeMap<String, ApprovalRecord>, RecoveryInputError> {
    let mut grants = BTreeMap::new();
    for (index, line) in lines.iter().enumerate() {
        crate::approval_contract::replay_snapshot(
            &mut grants,
            validation::decode(line)?,
            index + 1,
        )
        .map_err(|_| RecoveryInputError::InvalidRecord)?;
    }
    Ok(grants)
}

pub(super) fn decode_commands(
    lines: &[&[u8]],
) -> Result<(HashMap<String, UserCommandEntry>, bool), RecoveryInputError> {
    let mut inbox: HashMap<String, UserCommandEntry> = HashMap::new();
    let mut consistent = true;
    for line in lines {
        let row: UserCommandEntry = validation::decode(line)?;
        row.command
            .validate()
            .map_err(|_| RecoveryInputError::InvalidRecord)?;
        let status = row.status;
        consistent &= match inbox.get(&row.command.command_id) {
            None => status == CommandStatus::Pending,
            Some(prior) => {
                prior.command == row.command
                    && (status == prior.status
                        || prior.status == CommandStatus::Pending
                        || (prior.status == CommandStatus::Classified
                            && status != CommandStatus::Pending))
            }
        };
        inbox.insert(row.command.command_id.clone(), row);
    }
    Ok((inbox, consistent))
}

pub(super) fn scan(
    paths: &RecoveryInputPaths,
    state: &RecoveryState,
) -> Result<Scan, RecoveryInputError> {
    paths.validate()?;
    let mut result = Scan {
        sources: Vec::with_capacity(SOURCES.len()),
        event_sequence: 0,
        verdict: RecoveryVerdict::InputsMatchOnly,
    };
    // A publication start fences another write but proves no write outcome.
    let mut pending = state.task_run.repair_publication().is_some();
    let mut audit_records = false;
    let mut missing = false;
    let mut consistent = true;
    let mut history = Vec::new();
    let mut effects = None;
    let mut checkpoints = None;
    let mut calls = HashMap::new();
    let mut commands = None;
    let mut approvals = None;
    let (_, count) = paths.schema();
    for (index, kind) in SOURCES.into_iter().take(count).enumerate() {
        let content = if let Some(path) = &paths.paths[index] {
            let cap = if kind == RecoverySource::Events {
                EVENT_CAP
            } else {
                AUDIT_CAP
            };
            if let Some(bytes) = io::read_source(path, cap)? {
                let lines = lines(&bytes)?;
                match kind {
                    RecoverySource::Events => {
                        let events = decode_events(&lines)?;
                        for event in &events {
                            if belongs_to_loop(event, &state.loop_run.loop_run_id)
                                && (!run_identity_matches(
                                    event,
                                    &state.loop_run.loop_run_id,
                                    &state.goal.project_id,
                                    &state.goal.goal_id,
                                    &state.task_run.task_run_id,
                                ) || !attempt_matches(event, state))
                            {
                                consistent = false;
                            }
                        }
                        result.event_sequence = events.len() as u64;
                        consistent &= projected_state_matches(&events, state);
                        history = events;
                    }
                    RecoverySource::ModelCalls => {
                        for line in &lines {
                            let record: ModelCallRecord = validation::decode(line)?;
                            record
                                .validate()
                                .map_err(|_| RecoveryInputError::InvalidRecord)?;
                            if consistent
                                && state.task_run.repair_publication().is_some()
                                && record.task_run_id == state.task_run.task_run_id
                            {
                                consistent &= publication_record_matches(state, &history, &record);
                            }
                            let terminal = if record.error_class.as_deref()
                                == Some("markdown_draft_rejected")
                            {
                                consistent &= record.verification_status == "not_run"
                                    && record.tool_call_count == 0;
                                "model_call_draft_rejected"
                            } else {
                                "model_call_completed"
                            };
                            consistent &= calls
                                .insert(
                                    record.model_call_id,
                                    Usage {
                                        terminal,
                                        failed_verification: record.verification_status == "failed"
                                            && record.error_class.as_deref()
                                                == Some("verification_failed"),
                                        two_tools: record.tool_call_count == 2,
                                        provider: record.provider_id,
                                        endpoint: record.endpoint_id,
                                        task: record.task_run_id,
                                        model: record.model_id,
                                        route: record.route_decision_id,
                                        pack: record.resolved_prompt_pack_id,
                                        input: record.input_tokens,
                                        output: record.output_tokens,
                                    },
                                )
                                .is_none();
                        }
                        audit_records |= !lines.is_empty();
                    }
                    RecoverySource::ModelFailures => {
                        for line in &lines {
                            let record: ModelCallFailureRecord = validation::decode(line)?;
                            record
                                .validate()
                                .map_err(|_| RecoveryInputError::InvalidRecord)?;
                            consistent &= calls
                                .insert(
                                    record.model_call_id,
                                    Usage {
                                        terminal: "model_call_failed",
                                        failed_verification: false,
                                        two_tools: false,
                                        provider: record.provider_id,
                                        endpoint: record.endpoint_id,
                                        task: record.task_run_id,
                                        model: record.model_id,
                                        route: record.route_decision_id,
                                        pack: record.resolved_prompt_pack_id,
                                        input: record.input_tokens,
                                        output: record.output_tokens,
                                    },
                                )
                                .is_none();
                        }
                        audit_records |= !lines.is_empty();
                    }
                    RecoverySource::ToolCalls => {
                        consistent &= reconcile_tools(&lines, state, &history, &mut pending)?;
                        audit_records |= !lines.is_empty();
                    }
                    RecoverySource::SideEffects => {
                        effects = Some(
                            lines
                                .iter()
                                .map(|line| validation::decode(line))
                                .collect::<Result<Vec<_>, _>>()?,
                        );
                        audit_records |= !lines.is_empty();
                    }
                    RecoverySource::Traces => {
                        for line in &lines {
                            let _: TraceRecord = validation::decode(line)?;
                        }
                        audit_records |= !lines.is_empty();
                    }
                    RecoverySource::Checkpoints => {
                        checkpoints = Some(
                            lines
                                .iter()
                                .map(|line| validation::decode(line))
                                .collect::<Result<Vec<_>, _>>()?,
                        );
                        audit_records |= !lines.is_empty();
                    }
                    RecoverySource::Commands => {
                        let (inbox, valid) = decode_commands(&lines)?;
                        consistent &= valid;
                        commands = Some(inbox);
                    }
                    RecoverySource::Approvals => {
                        approvals = Some(decode_approvals(&lines)?);
                        audit_records |= !lines.is_empty();
                    }
                }
                SourceContent::Present {
                    bytes: bytes.len() as u64,
                    sha256: format!("{:x}", Sha256::digest(&bytes)),
                    records: lines.len() as u32,
                }
            } else {
                if kind == RecoverySource::Events {
                    return Err(RecoveryInputError::UnsafeOrUnavailable);
                }
                missing = true;
                SourceContent::Missing
            }
        } else {
            SourceContent::Unconfigured
        };
        result.sources.push(SourceBoundary { kind, content });
    }
    consistent &= reconcile_budget(state, &history, &calls, &mut pending);
    consistent &= reconcile_commands(&history, state, commands, approvals.as_ref(), &mut pending);
    consistent &= super::effects::reconcile(
        state,
        &history,
        effects.as_deref(),
        checkpoints.as_deref(),
        approvals.as_ref(),
        &mut pending,
    );
    consistent &= plan_revision_budget_matches(state);
    result.verdict = if !consistent {
        RecoveryVerdict::InconsistentState
    } else if missing {
        RecoveryVerdict::SourcesUnavailable
    } else if pending {
        RecoveryVerdict::PendingAudit
    } else if audit_records {
        RecoveryVerdict::AuditReconciliationRequired
    } else {
        RecoveryVerdict::InputsMatchOnly
    };
    Ok(result)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Takeover {
    Never,
    Active,
    Cancelled,
}

const REJECTION_UNAVAILABLE: &str = "action rejection target unavailable";

fn reconcile_commands(
    events: &[EventEnvelope],
    state: &RecoveryState,
    mut inbox: Option<HashMap<String, UserCommandEntry>>,
    approvals: Option<&BTreeMap<String, ApprovalRecord>>,
    pending: &mut bool,
) -> bool {
    let loop_id = state.loop_run.loop_run_id.as_str();
    let mut status = None;
    let mut version = 0;
    let mut takeover = Takeover::Never;
    // The controller finishes a command's receipt before applying the next command.
    let mut open = None;
    let mut settled = HashSet::new();
    let mut rejected = HashSet::new();
    let mut interrupt = interrupt::Chain::default();
    for event in events {
        if event.aggregate_id != loop_id && !belongs_to_loop(event, loop_id) {
            continue;
        }
        // A takeover holds even after its interrupt chain has settled.
        if takeover == Takeover::Active
            && (event.event_type == "loop_resumed"
                || (event.event_type == "interrupt_requested"
                    && event.payload["kind"] == "takeover"))
        {
            return false;
        }
        if !interrupt.observe(event, state, inbox.as_ref(), status, version, &settled) {
            return false;
        }
        // Only lifecycle changes advance LoopRun.object_version, not steps or receipts.
        let prior_status = status;
        let prior_version = version;
        if lifecycle_event(event) {
            status = match event.event_type.as_str() {
                "loop_started" | "loop_resumed" => Some(LoopStatus::Running),
                "loop_paused" => Some(LoopStatus::Paused),
                "human_takeover_requested" => {
                    takeover = Takeover::Active;
                    Some(LoopStatus::Paused)
                }
                "loop_cancelled" => {
                    if takeover == Takeover::Active {
                        takeover = Takeover::Cancelled;
                    }
                    Some(LoopStatus::Cancelled)
                }
                "loop_completed" => Some(LoopStatus::Completed),
                "loop_failed" => Some(LoopStatus::Failed),
                _ => return false,
            };
            version += 1;
        }
        let (transition, suffix) = match event.event_type.as_str() {
            "loop_paused" => (Some(CommandKind::Pause), ":paused"),
            "loop_resumed" => (Some(CommandKind::Resume), ":resumed"),
            "loop_cancelled" => (Some(CommandKind::Cancel), ":cancelled"),
            "human_takeover_requested" => (Some(CommandKind::Takeover), ":takeover"),
            "action_rejected" => {
                let Some(key) = event.payload["approval_request_id"].as_str() else {
                    return false;
                };
                if !rejected.insert(key) {
                    return false;
                }
                if let Some(grants) = approvals {
                    let Some(grant) = grants.get(key) else {
                        return false;
                    };
                    if grant.status != ApprovalStatus::Rejected
                        || !grant
                            .resolved_at
                            .is_some_and(|at| grant.request.allows_action_rejection_at(at))
                        || grant.request.project_id != state.goal.project_id
                        || grant.request.session_id != loop_id
                        || grant.request.task_run_id != state.task_run.task_run_id
                    {
                        return false;
                    }
                } else {
                    *pending = true;
                }
                (Some(CommandKind::RejectAction), ":action_rejected")
            }
            "user_command_applied" => (None, ":applied"),
            "user_command_rejected" if event.local_event_id().ends_with(":conflict") => {
                (None, ":conflict")
            }
            "user_command_rejected" => (None, ":rejected"),
            _ => continue,
        };
        if event.aggregate_type != "loop_run"
            || event.aggregate_id != loop_id
            || event.loop_run_id.as_deref() != Some(loop_id)
            || prior_status.is_none()
        {
            return false;
        }
        let Some(id) = event.payload["command_id"].as_str() else {
            return false;
        };
        if id.trim().is_empty()
            || event.local_event_id().strip_suffix(suffix) != Some(id)
            || settled.contains(id)
        {
            return false;
        }
        if let Some(kind) = transition {
            if let Some(rows) = &inbox {
                let Some(row) = rows.get(id) else {
                    return false;
                };
                if !command_target_matches(row, state)
                    || row.command.command_kind != kind
                    || row
                        .command
                        .expected_object_version
                        .is_some_and(|v| v != prior_version)
                    || !matches!(
                        row.status,
                        CommandStatus::Pending | CommandStatus::Classified | CommandStatus::Applied
                    )
                {
                    return false;
                }
            }
            if open.replace((id, kind, event)).is_some() {
                return false;
            }
            continue;
        }
        settled.insert(id);
        if let Some(rows) = &mut inbox {
            let Some(row) = rows.remove(id) else {
                return false;
            };
            if !receipt_matches(
                &row,
                event,
                suffix,
                state,
                prior_status,
                prior_version,
                takeover,
            ) {
                return false;
            }
        } else if event.event_type == "user_command_rejected" {
            match event.payload["reason"].as_str() {
                Some("manual takeover active")
                    if takeover != Takeover::Active || suffix != ":rejected" =>
                {
                    return false;
                }
                Some(REJECTION_UNAVAILABLE)
                    if suffix != ":rejected"
                        || !prior_status
                            .is_some_and(|s| CommandKind::RejectAction.transition_allowed(s)) =>
                {
                    return false;
                }
                _ => {}
            }
        }
        // A rejection has no state transition. An applied receipt must follow one.
        if event.event_type == "user_command_rejected" {
            if open.is_some() {
                return false;
            }
        } else {
            let Some((command, kind, start)) = open.take() else {
                return false;
            };
            if command != id
                || event.payload["command_kind"] != serde_json::json!(kind)
                || !same_call_context(start, event)
            {
                return false;
            }
        }
    }
    *pending |= open.is_some() || interrupt.pending();
    if let Some(rows) = inbox {
        *pending |= rows.values().any(|row| {
            row.command.project_id == state.goal.project_id && row.command.loop_run_id == loop_id
        });
    }
    version == state.loop_run.object_version
}

fn command_target_matches(row: &UserCommandEntry, state: &RecoveryState) -> bool {
    row.command.project_id == state.goal.project_id
        && row.command.loop_run_id == state.loop_run.loop_run_id
        && row.command.goal_id == state.goal.goal_id
        && row.command.task_run_id == state.task_run.task_run_id
}

fn receipt_matches(
    row: &UserCommandEntry,
    event: &EventEnvelope,
    suffix: &str,
    state: &RecoveryState,
    status: Option<LoopStatus>,
    version: u64,
    takeover: Takeover,
) -> bool {
    let command = &row.command;
    if command.project_id != state.goal.project_id
        || command.loop_run_id != state.loop_run.loop_run_id
    {
        return false;
    }
    let target = command_target_matches(row, state);
    match row.status {
        CommandStatus::Applied => {
            suffix == ":applied"
                && target
                && event.payload["actor_ref"].as_str() == Some(command.actor_ref.as_str())
        }
        CommandStatus::Conflict => {
            suffix == ":conflict"
                && target
                && event.payload["reason"] == "version conflict"
                && command.expected_object_version.is_some_and(|expected| {
                    event.payload["expected_object_version"].as_u64() == Some(expected)
                        && event.payload["object_version"]
                            .as_u64()
                            .is_some_and(|actual| actual == version && actual != expected)
                })
        }
        CommandStatus::Rejected => {
            const UNSUPPORTED: &str = "command kind is not implemented at this safe boundary";
            let reason = if !target {
                "runtime target mismatch"
            } else if command
                .expected_object_version
                .is_some_and(|v| v != version)
            {
                return false;
            } else if takeover == Takeover::Active
                && matches!(
                    command.command_kind,
                    CommandKind::Resume | CommandKind::Takeover
                )
            {
                "manual takeover active"
            } else if command.command_kind == CommandKind::Takeover
                && takeover == Takeover::Never
                && event.payload["reason"] == UNSUPPORTED
            {
                // Older controllers rejected Takeover even on terminal loops.
                UNSUPPORTED
            } else if status.is_some_and(|s| !command.command_kind.transition_allowed(s)) {
                "invalid loop transition"
            } else if command.command_kind == CommandKind::RejectAction {
                REJECTION_UNAVAILABLE
            } else if matches!(
                command.command_kind,
                CommandKind::Pause
                    | CommandKind::Resume
                    | CommandKind::Cancel
                    | CommandKind::Takeover
            ) {
                return false;
            } else {
                UNSUPPORTED
            };
            suffix == ":rejected" && event.payload["reason"] == reason
        }
        _ => false,
    }
}

fn reconcile_tools(
    lines: &[&[u8]],
    state: &RecoveryState,
    history: &[EventEnvelope],
    pending: &mut bool,
) -> Result<bool, RecoveryInputError> {
    let mut open = HashMap::new();
    let mut seen = HashSet::new();
    let mut local = HashMap::new();
    let mut consistent = true;
    for line in lines {
        let row: ToolCallRecord = validation::decode(line)?;
        if row.tool_call_id.trim().is_empty()
            || row.step_id.trim().is_empty()
            || row.tool_id.trim().is_empty()
        {
            return Err(RecoveryInputError::InvalidRecord);
        }
        if row.loop_run_id == state.loop_run.loop_run_id {
            consistent &= row.task_run_id == state.task_run.task_run_id
                && row.goal_id == state.goal.goal_id
                && row.project_id == state.goal.project_id;
            local.insert(row.tool_call_id.clone(), row.clone());
        }
        match row.status.as_str() {
            "started" => {
                consistent &= seen.insert(row.tool_call_id.clone());
                open.insert(row.tool_call_id.clone(), row);
            }
            "completed" | "failed" | "blocked" => {
                consistent &= open.remove(&row.tool_call_id).is_some_and(|start| {
                    start.tool_id == row.tool_id
                        && start.step_id == row.step_id
                        && start.loop_run_id == row.loop_run_id
                        && start.task_run_id == row.task_run_id
                        && start.goal_id == row.goal_id
                        && start.project_id == row.project_id
                        && start.side_effect_class == row.side_effect_class
                });
            }
            _ => *pending = true,
        }
    }
    *pending |= !open.is_empty();
    let run = state.loop_run.loop_run_id.as_str();
    Ok(consistent
        && match_tool_events(
            history.iter().filter(|e| belongs_to_loop(e, run)),
            run,
            local,
            pending,
        ))
}

pub(super) fn match_tool_events<'a>(
    history: impl Iterator<Item = &'a EventEnvelope>,
    run: &str,
    mut rows: HashMap<String, ToolCallRecord>,
    pending: &mut bool,
) -> bool {
    let mut active: HashMap<_, (String, &EventEnvelope)> = HashMap::new();
    for event in history {
        // A read-only model action wraps its own tool request. The edit itself
        // is recorded at mutation start, before its separate verifier runs.
        let (suffix, outcome) = match event.event_type.as_str() {
            "tool_call_requested" => (":tool_requested", None),
            "tool_call_completed" => (":tool_completed", Some("completed")),
            "tool_call_failed" => (":tool_failed", Some("failed")),
            "model_action_started" if event.payload["tool_id"] == "edit_markdown" => {
                (":action_started", None)
            }
            "source_patch_started" => (":publish", None),
            // Source publication is one tool call including the read-back. Its
            // intermediate change and authorization are checked in effects.
            "file_change_recorded" if event.payload["tool_id"] == "edit_source" => continue,
            "source_bytes_verified" => (":bytes_verified", Some("completed")),
            "file_change_recorded" => (":file_change_recorded", Some("completed")),
            "model_action_failed" if event.payload["phase"] == "execute" => {
                (":action_failed", Some("failed"))
            }
            _ => continue,
        };
        let Some(seq) = event.sequence_no else {
            return false;
        };
        let Some(tool) = event.payload["tool_id"].as_str() else {
            return false;
        };
        let local = event.local_event_id();
        let prefix = format!("invocation:{seq}:");
        let Some(step) = local
            .strip_prefix(&prefix)
            .unwrap_or(local)
            .strip_suffix(suffix)
        else {
            return false;
        };
        let key = (step, tool);
        if let Some(status) = outcome {
            let Some((id, start)) = active.remove(&key) else {
                return false;
            };
            if !same_call_context(start, event)
                || event
                    .payload
                    .get("tool_call_id")
                    .is_some_and(|v| v.as_str() != Some(&id))
                || start.payload.get("action_id") != event.payload.get("action_id")
            {
                return false;
            }
            if let Some(row) = rows.remove(&id) {
                if row.status != "started" && row.status != status {
                    return false;
                }
            } else {
                *pending = true;
            }
        } else {
            let Ok(id) = crate::loop_controller::tool_call_identity(run, seq, step, tool) else {
                return false;
            };
            use crate::tool_registry::SideEffectClass;
            let class = if event.event_type == "model_action_started" {
                SideEffectClass::WorkspaceWrite
            } else if let Some(label) = event.payload["side_effect_class"].as_str() {
                SideEffectClass::from_audit_label(label)
            } else {
                return false;
            };
            if class == SideEffectClass::Unknown
                || rows.get(&id).is_some_and(|r| {
                    r.step_id != step
                        || r.tool_id != tool
                        || event.project_id.as_deref() != Some(r.project_id.as_str())
                        || event.goal_id.as_deref() != Some(r.goal_id.as_str())
                        || event.task_run_id.as_deref() != Some(r.task_run_id.as_str())
                        || event.loop_run_id.as_deref() != Some(r.loop_run_id.as_str())
                        || SideEffectClass::from_audit_label(&r.side_effect_class) != class
                })
                || active.insert(key, (id, event)).is_some()
            {
                return false;
            }
        }
    }
    for (id, _) in active.into_values() {
        rows.remove(&id);
        *pending = true;
    }
    rows.is_empty()
}

struct Usage {
    terminal: &'static str,
    failed_verification: bool,
    two_tools: bool,
    provider: String,
    endpoint: String,
    task: String,
    model: String,
    route: String,
    pack: String,
    input: Option<u64>,
    output: Option<u64>,
}

pub(super) fn same_call_context(a: &EventEnvelope, b: &EventEnvelope) -> bool {
    a.loop_run_id == b.loop_run_id
        && a.task_run_id == b.task_run_id
        && a.attempt_id == b.attempt_id
        && a.goal_id == b.goal_id
        && a.project_id == b.project_id
}

const VERIFICATION_FAILED: &str = "model_call_verification_failed";

// Check the persisted order, not just the two sequence pointers supplied by
// the failure and terminal. A repair can reuse the parent's local step ID.
fn verified_link_failure(
    history: &[EventEnvelope],
    start: &EventEnvelope,
    end: &EventEnvelope,
    step: &str,
    pending: &mut bool,
) -> Option<()> {
    let run = start
        .loop_run_id
        .as_deref()
        .filter(|s| !s.trim().is_empty())?;
    let mut chain = history.iter().filter_map(|event| {
        if !belongs_to_loop(event, run) {
            return None;
        }
        let suffix = event.local_event_id().strip_prefix(step)?;
        matches!(
            suffix,
            ":model_started"
                | ":action_started"
                | ":file_change_recorded"
                | ":verification:tool_completed"
                | ":verification_failed"
                | ":workspace_recovery_required"
                | ":action_failed"
                | ":model_verification_failed"
                | ":step_action_failed"
        )
        .then_some((event, suffix))
    });
    let mut next = |kind: &str, suffix: &str| {
        let (event, actual) = chain.next()?;
        (actual == suffix
            && event.event_type == kind
            && same_call_context(start, event)
            && event.aggregate_type == "loop_run"
            && event.aggregate_id == run
            && event.correlation_id == run
            && event.step_id.as_deref().is_none_or(|id| id == step))
        .then_some(event)
    };
    let begun = next("model_call_started", ":model_started")?;
    let action = next("model_action_started", ":action_started")?;
    let change = next("file_change_recorded", ":file_change_recorded")?;
    let tool = next("tool_call_completed", ":verification:tool_completed")?;
    let failure = next("model_action_failed", ":verification_failed")?;
    let recovery = next(
        "workspace_recovery_required",
        ":workspace_recovery_required",
    )?;
    let generic = next("model_action_failed", ":action_failed")?;
    let terminal = next(VERIFICATION_FAILED, ":model_verification_failed")?;
    // A crash between the terminal and step_failed must not fake step closure.
    let step_end = if let Some((last, suffix)) = chain.next() {
        if suffix != ":step_action_failed"
            || last.event_type != "step_failed"
            || !same_call_context(start, last)
            || last.step_id.as_deref() != Some(step)
            || last.aggregate_type != "loop_step"
            || last.aggregate_id != step
            || last.correlation_id != run
            || chain.next().is_some()
        {
            return None;
        }
        last.sequence_no
    } else {
        *pending = true;
        None
    };
    if history.iter().any(|e| {
        matches!(
            e.event_type.as_str(),
            "loop_failed" | "loop_completed" | "loop_cancelled"
        ) && belongs_to_loop(e, run)
            && (step_end.is_none() || e.sequence_no <= step_end)
    }) {
        return None;
    }
    let action_id = action.payload["action_id"]
        .as_str()
        .filter(|s| !s.trim().is_empty())?;
    let path = change.payload["path"]
        .as_str()
        .filter(|s| !s.trim().is_empty())?;
    let mut refs = vec![format!("{step}:side-effect")];
    if !recovery.payload["snapshot_id"].is_null() {
        let snapshot = recovery.payload["snapshot_id"]
            .as_str()
            .filter(|id| !id.trim().is_empty())?;
        refs.push(format!("snapshot:{snapshot}"));
    }
    (begun.sequence_no == start.sequence_no
        && terminal.sequence_no == end.sequence_no
        && start
            .attempt_id
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        && [action, change, failure].iter().all(|e| {
            e.payload["tool_id"] == "edit_markdown" && e.payload["action_id"] == action_id
        })
        && tool.payload["tool_id"] == "markdown_link_check"
        && failure.payload["phase"] == "verification"
        && failure.payload["verification_failure"] == "missing_local_links"
        && failure.payload["missing_local_links"].as_u64()? > 0
        && failure.payload["verification_sequence"].as_u64()? == tool.sequence_no?
        && recovery.payload["relative_path"] == path
        && recovery.payload["side_effect_refs"] == serde_json::json!(refs)
        && recovery.payload["recovery_action"] == "restore_required"
        && recovery.payload["side_effect_status"] == "uncertain"
        && generic.payload["action_id"] == action_id
        && generic.payload["verification_status"] == "failed"
        && end.payload["verification_failure_sequence"].as_u64()? == failure.sequence_no?
        && end.payload.as_object()?.len() == 7
        && [
            "model_call_id",
            "model_id",
            "route_decision_id",
            "resolved_prompt_pack_id",
        ]
        .iter()
        .all(|key| end.payload[*key] == start.payload[*key])
        && ["provider_id", "endpoint_id"].iter().all(|key| {
            end.payload[*key]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty())
                && start
                    .payload
                    .get(*key)
                    .is_none_or(|v| *v == end.payload[*key])
        }))
    .then_some(())
}

fn terminal_matches(
    start: &EventEnvelope,
    end: &EventEnvelope,
    history: &[EventEnvelope],
    row: Option<&Usage>,
    pending: &mut bool,
) -> bool {
    let Some(step) = start
        .local_event_id()
        .strip_suffix(":model_started")
        .filter(|s| !s.trim().is_empty())
    else {
        return false;
    };
    let suffix = match end.event_type.as_str() {
        VERIFICATION_FAILED => {
            if verified_link_failure(history, start, end, step, pending).is_none() {
                return false;
            }
            ":model_verification_failed"
        }
        "model_call_completed" => {
            if row.is_some_and(|r| r.failed_verification)
                && history.iter().any(|e| {
                    e.event_type == "model_action_failed"
                        && e.local_event_id().strip_suffix(":verification_failed") == Some(step)
                        && same_call_context(start, e)
                        && e.payload["verification_failure"] == "missing_local_links"
                })
            {
                return false;
            }
            ":model_completed"
        }
        "model_call_failed" if end.payload["audit_failure"] == true => ":audit_failed",
        "model_call_failed" => ":model_failed",
        "model_call_draft_rejected" => {
            let Some(seq) = end.payload["draft_rejection_sequence"].as_u64() else {
                return false;
            };
            // scan has already verified contiguous one-based sequence numbers.
            if Some(seq) <= start.sequence_no || Some(seq) >= end.sequence_no {
                return false;
            }
            let rejection = &history[seq as usize - 1];
            if rejection.event_type != "markdown_draft_rejected"
                || rejection.local_event_id().strip_suffix(":draft_rejected") != Some(step)
                || !same_call_context(rejection, end)
                || !matches!(rejection.payload["missing_local_links"].as_u64(), Some(1..))
            {
                return false;
            }
            ":model_draft_rejected"
        }
        _ => return false,
    };
    if end.local_event_id().strip_suffix(suffix) != Some(step)
        || !same_call_context(start, end)
        || [start, end]
            .iter()
            .any(|e| e.step_id.as_deref().is_some_and(|id| id != step))
    {
        return false;
    }
    let Some(row) = row else {
        return true;
    };
    for (key, value) in [
        ("model_id", &row.model),
        ("provider_id", &row.provider),
        ("endpoint_id", &row.endpoint),
        ("resolved_prompt_pack_id", &row.pack),
    ] {
        if end
            .payload
            .get(key)
            .map_or(end.event_type != "model_call_failed", |v| {
                v.as_str() != Some(value.as_str())
            })
        {
            return false;
        }
    }
    true
}

// A repair inherits one failed edit, not an arbitrary run with the same spend.
// This checks the event chain, not the current file or permission to retry.
fn repair_parent_call<'a>(
    history: &'a [EventEnvelope],
    claim: &EventEnvelope,
    run: &str,
    task: &str,
) -> Option<&'a EventEnvelope> {
    let mut evidence = history.iter().filter(|e| {
        belongs_to_loop(e, run)
            && (matches!(
                e.event_type.as_str(),
                "loop_started"
                    | "model_call_started"
                    | "model_action_started"
                    | "file_change_recorded"
                    | "tool_call_completed"
                    | "workspace_recovery_required"
                    | "loop_failed"
                    | "model_call_completed"
                    | "model_call_failed"
                    | "model_call_draft_rejected"
                    | "markdown_draft_correction_authorized"
                    | "markdown_feedback_authorized"
            ) || (e.event_type == "model_action_failed"
                && e.payload["phase"] == "verification"))
    });
    let mut next = |kind: &str, id: &str| {
        evidence
            .next()
            .filter(|e| e.event_type == kind && e.local_event_id() == id)
    };
    let start = next("loop_started", &format!("{run}:started"))?;
    let call = next("model_call_started", "step-1:model_started")?;
    let write = next("model_action_started", "step-1:action_started")?;
    let change = next("file_change_recorded", "step-1:file_change_recorded")?;
    let check = next("tool_call_completed", "step-1:verification:tool_completed")?;
    let failed = next("model_action_failed", "step-1:verification_failed")?;
    let recovery = next(
        "workspace_recovery_required",
        "step-1:workspace_recovery_required",
    )?;
    let end = next("loop_failed", &format!("{run}:failed"))?;
    (evidence.next().is_none()
        && end.sequence_no < claim.sequence_no
        && start.loop_run_id.as_deref() == Some(run)
        && start.task_run_id.as_deref() == Some(task)
        && start.project_id == claim.project_id
        && start.goal_id == claim.goal_id
        && start
            .attempt_id
            .as_deref()
            .is_some_and(|id| !id.trim().is_empty())
        && [call, write, change, check, failed, recovery, end]
            .iter()
            .all(|e| same_call_context(start, e) && loop_identity_matches(e, run))
        && call.payload["model_call_id"] == format!("call-{run}-step-1")
        && call.payload["route_decision_id"] == format!("{run}:route:step-1")
        && check.payload["tool_id"] == "markdown_link_check"
        && failed.payload["verification_sequence"].as_u64() == check.sequence_no
        && write.payload["action_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty())
        && [write, change, failed].iter().all(|e| {
            e.payload["tool_id"] == "edit_markdown"
                && e.payload["action_id"] == write.payload["action_id"]
        })
        && change.payload["path"]
            .as_str()
            .is_some_and(|path| !path.is_empty())
        && recovery.payload["relative_path"] == change.payload["path"]
        && recovery.payload["recovery_action"] == "restore_required"
        && recovery.payload["side_effect_status"] == "uncertain")
        .then_some(call)
}

// Check the evidence lost when reducing a success record to Usage. The common
// budget pass still checks both token counts, route, identity and terminal.
fn publication_record_matches(
    state: &RecoveryState,
    history: &[EventEnvelope],
    record: &ModelCallRecord,
) -> bool {
    let run = &state.task_run;
    let Some(settled) = run.repair_settlement() else {
        return false;
    };
    let Some(start) = history.iter().find(|e| {
        e.event_type == "model_call_started" && e.task_run_id.as_ref() == Some(&run.task_run_id)
    }) else {
        return false;
    };
    let Some(end) = history
        .iter()
        .find(|e| e.sequence_no == Some(settled.terminal_sequence))
    else {
        return false;
    };
    crate::model_call_store::repair::check_response(&state.goal.project_id, run, start, end, record)
        .is_some()
}

// Each plan revision consumes one goal revision budget entry. Records without
// plan metadata remain compatible; this check does not depend on StateStore
// having a TaskRun projection.
fn plan_revision_budget_matches(state: &RecoveryState) -> bool {
    let Some(plan) = &state.plan else {
        return true;
    };
    let budget = &state.task_run.budget;
    let used = budget.goal_revisions_used;
    used <= budget.max_goal_revisions
        && plan.goal_revision.checked_sub(1) == Some(u64::from(used))
        && plan.plan_revision.checked_sub(1) == Some(u64::from(used))
}

fn reconcile_budget(
    state: &RecoveryState,
    history: &[EventEnvelope],
    calls: &HashMap<String, Usage>,
    pending: &mut bool,
) -> bool {
    let task = state.task_run.task_run_id.as_str();
    let run = state.loop_run.loop_run_id.as_str();
    let budget = state.task_run.reported_token_budget();
    // Replay checks the exact loop-free repair envelopes. Include the reserved
    // ID in both passes so a second owner also trips duplicate detection.
    let publication_call = state
        .task_run
        .repair_publication()
        .and_then(|_| state.task_run.repair_claim())
        .map(|claim| claim.model_call_id.as_str());
    let local_call = |e: &EventEnvelope| {
        belongs_to_loop(e, run)
            || publication_call.is_some_and(|id| e.payload["model_call_id"] == id)
    };
    let mut claims = history
        .iter()
        .filter(|e| e.event_type == "markdown_repair_claimed" && belongs_to_loop(e, run));
    let parent = if let Some(claim) = claims.next() {
        let Some(limit) = budget.map(|b| b.limit()) else {
            return false;
        };
        let (Some(id), Some(owner), Some(tokens)) = (
            claim.payload["parent_loop_run_id"].as_str(),
            claim.payload["parent_task_run_id"].as_str(),
            claim.payload["inherited_tokens"].as_u64(),
        ) else {
            return false;
        };
        if claims.next().is_some()
            || tokens >= limit
            || history.iter().any(|e| {
                e.event_type == "markdown_repair_claimed"
                    && e.sequence_no != claim.sequence_no
                    && (belongs_to_loop(e, id)
                        || e.payload["parent_loop_run_id"] == id
                        || e.payload["parent_task_run_id"] == owner)
            })
            || id == run
            || owner == task
            || id.trim().is_empty()
            || owner.trim().is_empty()
            || claim.payload["limit"].as_u64() != Some(limit)
            || claim.local_event_id() != "step-1:repair_claimed"
            || repair_parent_call(history, claim, id, owner).is_none()
        {
            return false;
        }
        Some((id, owner, tokens, claim.sequence_no))
    } else {
        None
    };
    let mut terminals = HashMap::new();
    let mut foreign_terminals = HashSet::new();
    for end in history.iter().filter(|e| {
        matches!(
            e.event_type.as_str(),
            "model_call_completed"
                | "model_call_failed"
                | "model_call_draft_rejected"
                | VERIFICATION_FAILED
        )
    }) {
        let parent_end = parent.filter(|p| belongs_to_loop(end, p.0));
        if !local_call(end) && parent_end.is_none() {
            if let Some(id) = end.payload["model_call_id"].as_str() {
                foreign_terminals.insert(id);
            }
            continue;
        }
        let Some(raw) = end.payload.get("model_call_id") else {
            if end.event_type == VERIFICATION_FAILED {
                return false;
            }
            continue;
        };
        let Some(id) = raw.as_str().filter(|s| !s.trim().is_empty()) else {
            return false;
        };
        if parent_end.is_some_and(|p| end.sequence_no >= p.3) || terminals.insert(id, end).is_some()
        {
            return false;
        }
    }
    let mut starts = HashSet::new();
    let mut unrelated = HashSet::new();
    let mut settlements = budget.into_iter().flat_map(|b| b.records());
    let mut inherited = 0u64;
    let mut parent_seen = false;
    let mut parent_missing = false;
    let mut spent = Some(0u64);
    for event in history
        .iter()
        .filter(|e| e.event_type == "model_call_started")
    {
        let local = local_call(event);
        let owner = if local {
            if parent.is_some_and(|p| event.sequence_no <= p.3) {
                return false;
            }
            task
        } else if let Some((id, owner, _, seq)) = parent.filter(|p| belongs_to_loop(event, p.0)) {
            if event.sequence_no >= seq
                || event.loop_run_id.as_deref() != Some(id)
                || event.project_id.as_ref() != Some(&state.goal.project_id)
                || event.payload["reported_token_limit"]
                    .as_u64()
                    .is_none_or(|limit| budget.is_none_or(|b| b.limit() > limit))
            {
                return false;
            }
            parent_seen = true;
            owner
        } else {
            if let (Some(other), Some(id)) = (
                event.loop_run_id.as_deref(),
                event.payload["model_call_id"].as_str(),
            ) {
                if !other.trim().is_empty()
                    && calls.get(id).is_some_and(|row| {
                        event.task_run_id.as_ref() == Some(&row.task)
                            && event.payload["route_decision_id"] == row.route
                            && event.payload["model_id"] == row.model
                            && event.payload["resolved_prompt_pack_id"] == row.pack
                    })
                    && !unrelated.insert(id)
                {
                    return false;
                }
            }
            continue;
        };
        let payload = &event.payload;
        let Some(id) = payload["model_call_id"].as_str() else {
            if budget.is_some() {
                *pending = true;
            }
            continue;
        };
        if !starts.insert(id)
            || foreign_terminals.contains(id)
            || event.task_run_id.as_deref() != Some(owner)
            || (local && payload["reported_token_limit"].as_u64() != budget.map(|b| b.limit()))
        {
            return false;
        }
        let settlement = settlements.next();
        if budget.is_some() && settlement.is_none_or(|s| s.model_call_id() != id) {
            return false;
        }
        // A final call may overshoot. A subsequent send must still have headroom.
        if let (Some(limit), Some(usage)) = (budget.map(|b| b.limit()), settlement) {
            if spent.is_none_or(|n| n >= limit) {
                return false;
            }
            spent = spent.and_then(|n| {
                n.checked_add(usage.input_tokens()?)?
                    .checked_add(usage.output_tokens()?)
            });
        }
        if let Some(end) = terminals.remove(id) {
            if end.sequence_no <= event.sequence_no
                || !terminal_matches(event, end, history, calls.get(id), pending)
                || end.payload["route_decision_id"] != payload["route_decision_id"]
                || end
                    .payload
                    .get("audit_failure")
                    .is_some_and(|v| !v.is_boolean())
            {
                return false;
            }
            if end.payload["audit_failure"] == true {
                if end.event_type != "model_call_failed" || !end.event_id.ends_with(":audit_failed")
                {
                    return false;
                }
                *pending = true;
            } else if calls
                .get(id)
                .is_some_and(|row| match end.event_type.as_str() {
                    VERIFICATION_FAILED => !row.failed_verification || !row.two_tools,
                    _ => row.terminal != end.event_type,
                })
            {
                return false;
            }
        } else {
            *pending = true;
        }
        let Some(row) = calls.get(id) else {
            parent_missing |= !local;
            *pending = true;
            continue;
        };
        if row.task != owner
            || payload["model_id"] != row.model
            || payload["route_decision_id"] != row.route
            || payload["resolved_prompt_pack_id"] != row.pack
            || settlement
                .is_some_and(|s| s.input_tokens() != row.input || s.output_tokens() != row.output)
        {
            return false;
        }
        if !local {
            if !row.failed_verification {
                return false;
            }
            let Some(sum) = row
                .input
                .zip(row.output)
                .and_then(|(i, o)| i.checked_add(o))
                .and_then(|n| inherited.checked_add(n))
            else {
                return false;
            };
            inherited = sum;
        }
    }
    if parent.is_some_and(|p| !parent_seen || (!parent_missing && inherited != p.2)) {
        return false;
    }
    terminals.is_empty()
        && starts.is_disjoint(&unrelated)
        && settlements.next().is_none()
        && calls.iter().all(|(id, row)| {
            (row.task != task && parent.is_none_or(|p| row.task != p.1))
                || starts.contains(id.as_str())
                || (publication_call.is_none() && unrelated.contains(id.as_str()))
        })
}

pub(super) fn lines(bytes: &[u8]) -> Result<Vec<&[u8]>, RecoveryInputError> {
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    if !bytes.ends_with(b"\n") || std::str::from_utf8(bytes).is_err() {
        return Err(RecoveryInputError::InvalidRecord);
    }
    let mut lines = Vec::new();
    for line in bytes[..bytes.len() - 1].split(|byte| *byte == b'\n') {
        if line.is_empty() || line.len() >= LINE_CAP || lines.len() >= RECORD_LIMIT as usize {
            return Err(RecoveryInputError::LimitReached);
        }
        lines.push(line);
    }
    Ok(lines)
}

pub(super) fn belongs_to_loop(event: &EventEnvelope, loop_id: &str) -> bool {
    event.loop_run_id.as_deref() == Some(loop_id)
        || event
            .payload
            .get("loop_run_id")
            .and_then(serde_json::Value::as_str)
            == Some(loop_id)
        || (lifecycle_event(event) && event.aggregate_id == loop_id)
}

fn lifecycle_event(event: &EventEnvelope) -> bool {
    matches!(
        event.event_type.as_str(),
        "loop_started"
            | "loop_completed"
            | "loop_failed"
            | "loop_paused"
            | "human_takeover_requested"
            | "loop_resumed"
            | "loop_cancelled"
    )
}

fn loop_identity_matches(event: &EventEnvelope, expected: &str) -> bool {
    event.loop_run_id.as_deref().is_none_or(|id| id == expected)
        && event
            .payload
            .get("loop_run_id")
            .filter(|value| !value.is_null())
            .is_none_or(|value| value.as_str() == Some(expected))
        && (!lifecycle_event(event) || event.aggregate_id == expected)
}

pub(super) fn run_identity_matches(
    event: &EventEnvelope,
    run: &str,
    project: &str,
    goal: &str,
    task_run: &str,
) -> bool {
    loop_identity_matches(event, run)
        && identity_matches(event, "goal_id", event.goal_id.as_deref(), goal)
        && identity_matches(event, "task_run_id", event.task_run_id.as_deref(), task_run)
        && identity_matches(event, "project_id", event.project_id.as_deref(), project)
}

fn identity_matches(
    event: &EventEnvelope,
    key: &str,
    envelope: Option<&str>,
    expected: &str,
) -> bool {
    let payload = event.payload.get(key).filter(|value| !value.is_null());
    (envelope.is_some() || payload.is_some())
        && envelope.is_none_or(|value| value == expected)
        && payload.is_none_or(|value| value.as_str() == Some(expected))
}

fn attempt_matches(event: &EventEnvelope, state: &RecoveryState) -> bool {
    let payload = event
        .payload
        .get("attempt_id")
        .filter(|value| !value.is_null());
    let known = |id: &str| {
        state
            .task_run
            .attempts
            .iter()
            .any(|attempt| attempt.attempt_id == id)
    };
    event.attempt_id.as_deref().is_none_or(known)
        && payload.is_none_or(|value| value.as_str().is_some_and(known))
        && match (event.attempt_id.as_deref(), payload) {
            (Some(envelope), Some(value)) => value.as_str() == Some(envelope),
            _ => true,
        }
}

// The child can replay its own ledger without its parent. A recovery assessment
// also has the full history and must reconcile the origin of that prefix.
fn repair_projection_matches(
    events: &[EventEnvelope],
    projected: &StateStore,
    state: &RecoveryState,
) -> bool {
    let run = &state.loop_run.loop_run_id;
    let Some(start) = events.iter().find(|e| {
        e.event_type == "task_run_started"
            && e.task_run_id.as_ref() == Some(&state.task_run.task_run_id)
    }) else {
        return false;
    };
    let claim = events
        .iter()
        .find(|e| e.event_type == "markdown_repair_claimed" && belongs_to_loop(e, run));
    let Some(repair) = start.payload.get("repair") else {
        return claim.is_none();
    };
    let (Some(claim), Some(owner), Some(ledger)) = (
        claim,
        repair["parent_task_run_id"].as_str(),
        state.task_run.reported_token_budget(),
    ) else {
        return false;
    };
    if start.sequence_no >= claim.sequence_no
        || claim.payload["parent_task_run_id"] != owner
        || claim.payload["parent_loop_run_id"] != repair["parent_loop_run_id"]
        || claim.attempt_id != state.task_run.current_attempt_id
    {
        return false;
    }
    // Legacy parents have no TaskRun. Their call and failure evidence is still
    // required independently by reconcile_budget.
    projected.task_run(owner).is_none_or(|parent| {
        parent.status == crate::domain::TaskRunStatus::Failed
            && parent.verification_status == "failed"
            && parent.reported_token_budget().is_some_and(|tokens| {
                tokens.blocked().is_none()
                    && tokens.limit() >= ledger.limit()
                    && tokens.records().len() == 1
                    && tokens.records().first() == ledger.records().first()
            })
            && events.iter().any(|e| {
                e.event_type == "task_run_failed"
                    && e.task_run_id.as_deref() == Some(owner)
                    && e.loop_run_id.as_deref() == repair["parent_loop_run_id"].as_str()
                    && e.sequence_no < start.sequence_no
            })
    })
}

fn projected_state_matches(events: &[EventEnvelope], state: &RecoveryState) -> bool {
    let Ok(projected) = StateStore::rebuild(events) else {
        return false;
    };
    let Some(loop_state) = projected.loop_run(&state.loop_run.loop_run_id) else {
        return false;
    };
    let projected_plan = match crate::plan_revision_projection::project_plan_revision(
        events,
        &crate::plan_revision_projection::PlanRevisionScope {
            project_id: &state.goal.project_id,
            goal_id: &state.goal.goal_id,
            loop_run_id: &state.loop_run.loop_run_id,
            task_run_id: &state.task_run.task_run_id,
        },
    ) {
        Ok(plan) => plan,
        Err(_) => return false,
    };
    let plan_matches = match (projected_plan, &state.plan) {
        (None, None) => true,
        (Some(view), Some(plan)) => {
            view.plan_id == plan.plan_id
                && view.plan_revision == plan.plan_revision
                && view.goal_revision == plan.goal_revision
                && view.stage == plan.stage
                && view.object_version == plan.object_version
        }
        _ => false,
    };
    if !plan_matches {
        return false;
    }
    // Legacy histories lack run facts. Once present, an incomplete or divergent
    // lineage must not be reported as matching a more advanced private snapshot.
    if let Some(run) = projected.task_run(&state.task_run.task_run_id) {
        // The publication Loop and its goal first appear after settlement.
        let publication = run.repair_publication().is_some();
        let origin_goal = (!publication).then_some(&state.goal.goal_id);
        if run != &state.task_run
            || !repair_projection_matches(events, &projected, state)
            || events.iter().any(|event| {
                event.event_type == "task_run_started"
                    && event.task_run_id.as_ref() == Some(&run.task_run_id)
                    && (event.project_id.as_ref() != Some(&state.goal.project_id)
                        || event.goal_id.as_ref() != origin_goal
                        || (publication && event.loop_run_id.is_some()))
            })
        {
            return false;
        }
    } else if state.task_run.repair_publication().is_some() {
        return false;
    }
    // Loop timestamps are event times, not the independently created domain times.
    if loop_state.goal_id != state.goal.goal_id
        || loop_state.task_run_id != state.task_run.task_run_id
        || loop_state.status != state.loop_run.status
    {
        return false;
    }
    let mut last = 0;
    for event in events.iter().filter(|event| {
        event.event_type == "step_started" && belongs_to_loop(event, &state.loop_run.loop_run_id)
    }) {
        let Some(number) = event
            .payload
            .get("step_no")
            .and_then(serde_json::Value::as_u64)
            .and_then(|number| u32::try_from(number).ok())
        else {
            return false;
        };
        if number <= last {
            return false;
        }
        last = number;
    }
    last.checked_add(1) == Some(state.next_step_no)
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn check_repair_start(
    config: &crate::runtime_config::RuntimeConfig,
    events: &[EventEnvelope],
    root: &str,
) {
    use super::RecoveryInput;
    use crate::domain::{GoalContract, LoopRun, NoProgressTracker};
    use crate::event_log::EventLog;

    // Keep the caller's journals intact, even if its scenario continues past the start.
    let prefix = &events[..11];
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("events.jsonl");
    let mut log = EventLog::open(&path).unwrap();
    for event in prefix {
        assert_eq!(Some(log.append(event.clone()).unwrap()), event.sequence_no);
    }
    drop(log);
    let projected = StateStore::rebuild(prefix).unwrap();
    let task_run = projected.task_run(root).unwrap().clone();
    assert_eq!(task_run.repair_publication().unwrap().sequence, 11);
    assert_eq!(task_run.budget.steps_used, 2);
    assert_eq!(task_run.budget.tool_calls_used, 1);
    assert_eq!(task_run.budget.model_calls_used, 1);
    let id = format!("{root}-repair");
    let goal = format!("goal-{id}");
    let state = RecoveryState {
        goal: GoalContract::new(
            &goal,
            &config.project_ref,
            "fixture",
            vec![crate::domain::repair_claim::TARGET.into()],
            vec![],
            vec![],
        ),
        loop_run: LoopRun::new(id, goal, root),
        task_run,
        next_step_no: 1,
        no_progress: NoProgressTracker::new(2, 2),
        strategy: None,
        strategy_revision: 0,
        plan: None,
    };
    let check = |state: &RecoveryState, paths: &RecoveryInputPaths, expected| {
        let input = RecoveryInput::capture(state.clone(), paths).unwrap();
        let result = input.assess(paths);
        assert_eq!(result.verdict, expected);
        assert!(!result.resume_authorized && !result.complete_recovery_coverage);
    };
    let events_only = RecoveryInputPaths::events_only(path);
    check(&state, &events_only, RecoveryVerdict::PendingAudit);
    let paths = events_only.with_source(RecoverySource::ModelCalls, config.model_calls_path());
    check(&state, &paths, RecoveryVerdict::PendingAudit);
    let mut stale = state.clone();
    stale.task_run.budget.tool_calls_used = 0;
    check(&stale, &paths, RecoveryVerdict::InconsistentState);

    let bytes = std::fs::read(config.model_calls_path()).unwrap();
    let mut record: ModelCallRecord = serde_json::from_slice(&bytes).unwrap();
    record.cache_read_tokens = Some(record.cache_read_tokens.unwrap_or_default() + 1);
    let altered = temp.path().join("altered.jsonl");
    let mut bytes = serde_json::to_vec(&record).unwrap();
    bytes.push(b'\n');
    std::fs::write(&altered, bytes).unwrap();
    let paths = paths.with_source(RecoverySource::ModelCalls, altered);
    check(&state, &paths, RecoveryVerdict::InconsistentState);

    let mut written = state;
    written.next_step_no = 2;
    written.loop_run.complete();
    let paths = RecoveryInputPaths::events_only(config.events_path())
        .with_source(RecoverySource::ModelCalls, config.model_calls_path())
        .with_source(RecoverySource::ToolCalls, config.tool_calls_path())
        .with_source(RecoverySource::SideEffects, config.side_effects_path())
        .with_source(RecoverySource::Checkpoints, config.checkpoints_path())
        .with_source(RecoverySource::Traces, config.traces_path())
        .with_source(RecoverySource::Approvals, config.approvals_path());
    check(&written, &paths, RecoveryVerdict::PendingAudit);
    for kind in [
        "source_patch_authorized",
        "source_patch_started",
        "file_change_recorded",
        "source_bytes_verified",
    ] {
        let mut altered = events.to_vec();
        let event = altered.iter_mut().find(|e| e.event_type == kind).unwrap();
        event.payload["publication_sha256"] =
            serde_json::json!(crate::domain::repair_claim::ORIGINAL);
        let path = temp.path().join(format!("{kind}.jsonl"));
        let mut log = EventLog::open(&path).unwrap();
        for event in altered {
            log.append(event).unwrap();
        }
        let mismatch = RecoveryInputPaths::events_only(path)
            .with_source(RecoverySource::Approvals, config.approvals_path());
        check(&written, &mismatch, RecoveryVerdict::InconsistentState);
    }
}
