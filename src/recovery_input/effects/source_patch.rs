//! One local publication per run. File change precedes the independent byte check.
use super::*;
use crate::recovery_input::reconcile::same_call_context;
use sha2::{Digest, Sha256};

pub(super) fn matches_history(
    state: &RecoveryState,
    events: &[EventEnvelope],
    chain: Option<&[&SideEffectRecord]>,
    approvals: Option<&BTreeMap<String, ApprovalRecord>>,
    pending: &mut bool,
) -> bool {
    let run = state.loop_run.loop_run_id.as_str();
    let mut step_start = None;
    let mut step_end = None;
    let mut policy = None;
    let mut authorization = None;
    let mut start = None;
    let mut change = None;
    let mut verified = None;
    for event in events
        .iter()
        .filter(|e| e.loop_run_id.as_deref() == Some(run))
    {
        let source = event.payload["tool_id"] == "edit_source";
        let (slot, id) = match event.event_type.as_str() {
            "step_started" if event.step_id.as_deref() == Some("step-1") => {
                step_start = Some(event);
                continue;
            }
            "step_completed" | "step_failed" if event.step_id.as_deref() == Some("step-1") => {
                step_end = Some(event);
                continue;
            }
            "tool_call_requested"
            | "tool_call_completed"
            | "tool_call_failed"
            | "model_action_failed"
                if source =>
            {
                return false
            }
            "policy_decision" if source => (&mut policy, "step-1:policy"),
            "source_patch_authorized" => (&mut authorization, "step-1:authorized"),
            "source_patch_started" => (&mut start, "step-1:publish"),
            "file_change_recorded" if source => (&mut change, "step-1:file_change_recorded"),
            "source_bytes_verified" => (&mut verified, "step-1:bytes_verified"),
            _ => continue,
        };
        if event.local_event_id() != id || slot.replace(event).is_some() {
            return false;
        }
    }
    let effect = chain.filter(|rows| rows[0].tool_id == "edit_source");
    let request_id = format!("{run}:step-1:edit_source:approval");
    let grant = approvals.and_then(|records| records.get(&request_id));
    let Some(auth) = authorization else {
        *pending |= policy.is_some() || grant.is_some() || effect.is_some();
        return start.is_none() && change.is_none() && verified.is_none();
    };
    let (Some(step), Some(policy)) = (step_start, policy) else {
        return false;
    };
    if step.sequence_no >= policy.sequence_no
        || !same_call_context(step, auth)
        || policy.sequence_no >= auth.sequence_no
        || policy.step_id.as_deref() != Some("step-1")
        || policy.payload["decision"] != "require_human_approval"
        || policy.payload["side_effect_class"] != "workspace_write"
        || auth.attempt_id.is_none()
        || auth.payload["approval_request_id"] != request_id
        || !valid_intent(state, auth, grant)
        || (approvals.is_some() && grant.is_none())
        || step_end.is_some_and(|end| {
            !same_call_context(auth, end)
                || verified.or(change).or(start).unwrap_or(auth).sequence_no >= end.sequence_no
        })
    {
        return false;
    }
    *pending |= step_end.is_none();
    let Some(start) = start else {
        *pending = true;
        return change.is_none() && verified.is_none() && effect.is_none();
    };
    let mut previous = auth;
    for event in [Some(start), change, verified].into_iter().flatten() {
        if event.sequence_no <= previous.sequence_no
            || !same_call_context(auth, event)
            || event.payload["tool_id"] != "edit_source"
            || event.payload["action_id"] != "source-step-1"
            || event.payload["path"] != auth.payload["path"]
            || event.payload["workspace_root_hash"] != auth.payload["workspace_root_hash"]
        {
            return false;
        }
        previous = event;
    }
    if start.payload["side_effect_class"] != "workspace_write" {
        return false;
    }
    let status = effect
        .and_then(|rows| rows.get(1))
        .map(|r| r.status.as_str());
    let Some(end) = verified else {
        *pending = true;
        return change.is_none() || status != Some("failed");
    };
    change.is_some()
        && status.is_none_or(|s| s == "completed")
        && end.payload["tests_run"] == false
        && end.payload["after_sha256"] == auth.payload["after_sha256"]
}

fn valid_intent(
    state: &RecoveryState,
    auth: &EventEnvelope,
    grant: Option<&ApprovalRecord>,
) -> bool {
    let p = &auth.payload;
    let (Some(root), Some(path), Some(before), Some(after)) = (
        p["workspace_root_hash"].as_str(),
        p["path"].as_str(),
        p["before_sha256"].as_str(),
        p["after_sha256"].as_str(),
    ) else {
        return false;
    };
    if !state.goal.is_within_scope(path)
        || before == after
        || [root, before, after].iter().any(|s| {
            crate::workspace_snapshot::validate_content_hash(s).is_err()
                || s.bytes().any(|b| b.is_ascii_uppercase())
        })
    {
        return false;
    }
    let Some(grant) = grant else { return true };
    // These are raw file digests, not the path-bound hashes in the checkpoints.
    let Ok(intent) = serde_json::to_vec(&(root, path, before, after)) else {
        return false;
    };
    let req = &grant.request;
    req.project_id == state.goal.project_id
        && req.session_id == state.loop_run.loop_run_id
        && req.task_run_id == state.task_run.task_run_id
        && req.tool_id == "edit_source"
        && req.data_class == "metadata_only"
        && grant.status == ApprovalStatus::Consumed
        && grant.scope == Some(ApprovalScope::Once)
        && grant
            .resolved_at
            .is_some_and(|at| req.created_at <= at && at < req.expires_at)
        && req.capability == format!("source-edit:{:x}", Sha256::digest(intent))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::domain::{
        AttemptReason, AttemptStatus, GoalContract, LoopBudget, LoopRun, NoProgressTracker,
        TaskRun, TaskRunStatus,
    };
    use crate::loop_controller::source_patch::apply_once;
    use crate::recovery_input::{
        RecoveryInput, RecoveryInputPaths, RecoverySource, RecoveryVerdict,
    };
    use crate::runtime_config::RuntimeConfig;
    use serde_json::{json, Value};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    struct Fixture {
        _project: tempfile::TempDir,
        config: RuntimeConfig,
        paths: RecoveryInputPaths,
    }

    impl Fixture {
        fn new() -> Self {
            fs::create_dir_all("/temp/steerbox").unwrap();
            let project = tempfile::Builder::new()
                .prefix("recover-source-")
                .tempdir_in("/temp/steerbox")
                .unwrap();
            let name = project.path().file_name().unwrap().to_str().unwrap();
            let config = RuntimeConfig::default_for_project(name).unwrap();
            config.write_json(config.config_path()).unwrap();
            let workspace = tempfile::tempdir().unwrap();
            let root = workspace.path().canonicalize().unwrap();
            fs::create_dir(root.join("src")).unwrap();
            let digest = |s: &str| format!("sha256:{:x}", Sha256::digest(s.as_bytes()));
            // Both runs deliberately share the local IDs, path and approved version.
            for key in ["first", "second"] {
                let target = root.join("src/lib.rs");
                fs::write(&target, "fn old() {}").unwrap();
                fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
                apply_once(
                    &config.config_path(),
                    key,
                    &root,
                    "src/lib.rs",
                    &digest("fn old() {}"),
                    &digest("fn new() {}"),
                    br#"{"expected":"old","replacement":"new"}"#.as_slice(),
                )
                .unwrap();
            }
            let paths = RecoveryInputPaths::events_only(config.events_path())
                .with_source(RecoverySource::ToolCalls, config.tool_calls_path())
                .with_source(RecoverySource::SideEffects, config.side_effects_path())
                .with_source(RecoverySource::Checkpoints, config.checkpoints_path())
                .with_source(RecoverySource::Approvals, config.approvals_path());
            Self {
                _project: project,
                config,
                paths,
            }
        }

        #[track_caller]
        fn check(&self, key: &str, expected: RecoveryVerdict) {
            // apply_once returns only public metadata. Mirror its completed local state;
            // all persisted evidence, including approval consumption, is from the run.
            let goal = GoalContract::new(
                format!("goal-{key}"),
                &self.config.project_ref,
                "verify source",
                vec!["src/lib.rs".into()],
                vec![],
                vec!["source_bytes_verified".into()],
            );
            let id = format!("loop-{key}");
            let task = format!("task-{key}");
            let mut loop_run = LoopRun::new(&id, &goal.goal_id, &task);
            loop_run.complete();
            let mut task_run =
                TaskRun::new(&task, &task, LoopBudget::new(1, 1, 0, 1, 0, 1, 1, 1)).unwrap();
            let attempt = format!("{id}:attempt:1");
            task_run
                .start_attempt(&attempt, AttemptReason::Initial, None)
                .unwrap();
            task_run.budget.consume_step().unwrap();
            task_run.budget.consume_tool_call().unwrap();
            task_run
                .finish_attempt(
                    &attempt,
                    AttemptStatus::Succeeded,
                    "bytes_verified_tests_not_run",
                    vec![],
                    vec![],
                )
                .unwrap();
            task_run.status = TaskRunStatus::Succeeded;
            task_run.finished_at = loop_run.finished_at.clone();
            let state = RecoveryState {
                goal,
                loop_run,
                task_run,
                next_step_no: 2,
                no_progress: NoProgressTracker::new(1, 1),
                strategy: None,
                strategy_revision: 0,
            };
            let input = RecoveryInput::capture(state, &self.paths).unwrap();
            let result = input.assess(&self.paths);
            assert!(!result.resume_authorized);
            assert!(!result.complete_recovery_coverage);
            assert_eq!(result.verdict, expected);
        }

        fn mutate(&self, path: PathBuf, edit: impl FnOnce(&mut Vec<Value>)) {
            let mut rows: Vec<Value> = fs::read_to_string(&path)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            edit(&mut rows);
            let mut bytes = Vec::new();
            for (index, row) in rows.iter_mut().enumerate() {
                if path == self.config.events_path() {
                    row["sequence_no"] = json!(index + 1);
                }
                serde_json::to_writer(&mut bytes, row).unwrap();
                bytes.push(b'\n');
            }
            fs::write(path, bytes).unwrap();
        }
    }

    #[test]
    fn completed_source_runs_reconcile_independently_without_resume() {
        let f = Fixture::new();
        for key in ["first", "second"] {
            f.check(key, RecoveryVerdict::AuditReconciliationRequired);
        }
        f.mutate(f.config.events_path(), |rows| {
            rows.retain(|r| {
                r["loop_run_id"] != "loop-second" || r["event_type"] != "source_bytes_verified"
            });
        });
        f.check("second", RecoveryVerdict::PendingAudit);
        f.check("first", RecoveryVerdict::AuditReconciliationRequired);
    }

    #[test]
    fn source_ledger_terminals_must_be_present_and_unique() {
        for ledger in [
            RuntimeConfig::tool_calls_path,
            RuntimeConfig::side_effects_path,
            RuntimeConfig::checkpoints_path,
        ] {
            let f = Fixture::new();
            let path = ledger(&f.config);
            f.mutate(path.clone(), |rows| rows.push(rows.last().unwrap().clone()));
            f.check("second", RecoveryVerdict::InconsistentState);
            f.mutate(path, |rows| rows.truncate(rows.len() - 2));
            f.check("second", RecoveryVerdict::PendingAudit);
        }
    }

    #[test]
    fn source_rejects_duplicate_or_misbound_evidence() {
        for case in 0..8 {
            let f = Fixture::new();
            f.mutate(f.config.events_path(), |rows| {
                let index = |kind: &str| {
                    rows.iter()
                        .position(|r| r["loop_run_id"] == "loop-first" && r["event_type"] == kind)
                        .unwrap()
                };
                let verified = index("source_bytes_verified");
                let changed = index("file_change_recorded");
                let auth = index("source_patch_authorized");
                let completed = index("step_completed");
                match case {
                    0 => {
                        let mut duplicate = rows[verified].clone();
                        duplicate["event_id"] = json!("@loop:loop-first:step-1:bytes_verified");
                        rows.insert(verified + 1, duplicate);
                    }
                    1 => rows.swap(verified, changed),
                    2 => rows[changed]["payload"]["path"] = json!("src/other.rs"),
                    3 => rows[verified]["payload"]["tests_run"] = json!(true),
                    4 => rows[verified]["payload"]["action_id"] = json!("other"),
                    5 => {
                        // Even coordinated edits cannot replace the consumed capability.
                        for i in [auth, verified] {
                            rows[i]["payload"]["after_sha256"] =
                                json!(format!("sha256:{}", "a".repeat(64)));
                        }
                    }
                    6 => {
                        rows[verified]["event_id"] = json!("step-1:tool_completed");
                        rows[verified]["event_type"] = json!("tool_call_completed");
                    }
                    7 => rows.swap(verified, completed),
                    _ => unreachable!(),
                }
            });
            f.check("first", RecoveryVerdict::InconsistentState);
        }
    }
}
