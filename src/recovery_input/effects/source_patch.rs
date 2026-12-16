//! One local publication per run. File change precedes the independent byte check.
use super::*;
use crate::domain::{VerificationResult, VerificationStatus};
use crate::recovery_input::reconcile::same_call_context;
#[cfg(all(test, unix))]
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
        || auth
            .payload
            .get("verification_required")
            .is_some_and(|v| v != "source_readback_v1")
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
    change.is_some_and(|change| valid_readback(state, auth, change, end))
        && status.is_none_or(|s| s == "completed")
        && end.payload["tests_run"] == false
        && end.payload["after_sha256"] == auth.payload["after_sha256"]
}

fn valid_readback(
    state: &RecoveryState,
    auth: &EventEnvelope,
    change: &EventEnvelope,
    end: &EventEnvelope,
) -> bool {
    let Some(value) = end.payload.get("verification_result") else {
        // Legacy publishers recorded neither the requirement nor a structured result.
        return auth.payload.get("verification_required").is_none();
    };
    if !value.is_object() {
        return false;
    }
    let Ok(result) = serde_json::from_value::<VerificationResult>(value.clone()) else {
        return false;
    };
    let task = &state.task_run;
    auth.payload["verification_required"] == result.command_or_evaluator_ref
        && result.verification_id == format!("{}:step-1:source_bytes", state.loop_run.loop_run_id)
        && result.task_id == task.task_id
        && result.task_run_id == task.task_run_id
        && Some(&result.attempt_id) == end.attempt_id.as_ref()
        && Some(&result.attempt_id) == task.current_attempt_id.as_ref()
        && result.check_type == "source_bytes"
        && result.command_or_evaluator_ref == "source_readback_v1"
        && result.status == VerificationStatus::Passed
        && result.artifact_refs.len() == 1
        && auth.payload["after_sha256"] == result.artifact_refs[0]
        && chrono::DateTime::parse_from_rfc3339(&change.occurred_at)
            .is_ok_and(|at| at <= result.started_at)
        && result.started_at <= result.finished_at
        && chrono::DateTime::parse_from_rfc3339(&end.occurred_at)
            .is_ok_and(|at| result.finished_at <= at)
        && !["exit_code", "output_summary", "failure_category"]
            .iter()
            .any(|key| value.get(key).is_some())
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
    let set = match (p.get("source_set_sha256"), p.get("approval_sha256")) {
        (None, None) => None,
        (Some(value), Some(_))
            if value.as_str().is_some_and(|hash| {
                crate::workspace_snapshot::validate_content_hash(hash).is_ok()
                    && !hash.bytes().any(|b| b.is_ascii_uppercase())
            }) && p["verification_required"] == "source_readback_v1" =>
        {
            value.as_str()
        }
        _ => return false,
    };
    // These are raw file digests, not the path-bound hashes in the checkpoints.
    let scoped = set.map(|set| {
        (
            set,
            state.goal.project_id.as_str(),
            state.loop_run.loop_run_id.as_str(),
        )
    });
    let Ok(intent) =
        crate::loop_controller::source_patch::intent_digest(root, path, before, after, scoped)
    else {
        return false;
    };
    if set.is_some() && p["approval_sha256"] != format!("sha256:{intent}") {
        return false;
    }
    let Some(grant) = grant else { return true };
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
        && req.capability == format!("source-edit:{intent}")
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
            Self::with_scoped_second(false)
        }

        fn with_scoped_second(scoped: bool) -> Self {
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
                if key == "second" && scoped {
                    use crate::loop_controller::source_patch::{
                        apply_scoped_once, review_for_approval,
                    };
                    let versions = BTreeMap::from([("src/lib.rs".into(), digest("fn old() {}"))]);
                    let response = json!({
                        "decision":"complete_loop","summary":"change name","action":{
                            "schema_version":1,"action_id":"rename","tool_id":"propose_source_patch",
                            "parameters":{"path":"src/lib.rs","expected":"old","replacement":"new"},
                            "path_scope":{"root":"/workspace","allowed_paths":["src/lib.rs"]},
                            "verification":{"verifier_tool_id":"preview_source","parameters":{"path":"src/lib.rs"}}
                        }
                    }).to_string();
                    let review = review_for_approval(
                        &config.config_path(),
                        key,
                        &root,
                        &versions,
                        response.as_bytes(),
                    )
                    .unwrap();
                    apply_scoped_once(
                        &config.config_path(),
                        key,
                        &root,
                        &versions,
                        review["approval_sha256"].as_str().unwrap(),
                        response.as_bytes(),
                    )
                    .unwrap();
                    continue;
                }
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
    fn scoped_approval_cannot_lose_or_replace_its_reviewed_set() {
        for case in 0..4 {
            let f = Fixture::with_scoped_second(true);
            f.check("second", RecoveryVerdict::AuditReconciliationRequired);
            f.mutate(f.config.events_path(), |rows| {
                let auth = rows
                    .iter_mut()
                    .find(|r| {
                        r["loop_run_id"] == "loop-second"
                            && r["event_type"] == "source_patch_authorized"
                    })
                    .unwrap();
                let payload = auth["payload"].as_object_mut().unwrap();
                assert!(payload.contains_key("approval_sha256"));
                assert!(payload.contains_key("source_set_sha256"));
                match case {
                    0 => {
                        payload.remove("approval_sha256");
                    }
                    1 => {
                        payload.remove("source_set_sha256");
                    }
                    2 => {
                        payload.remove("approval_sha256");
                        payload.remove("source_set_sha256");
                    }
                    _ => {
                        let swapped = format!("sha256:{}", "b".repeat(64));
                        let intent = crate::loop_controller::source_patch::intent_digest(
                            payload["workspace_root_hash"].as_str().unwrap(),
                            payload["path"].as_str().unwrap(),
                            payload["before_sha256"].as_str().unwrap(),
                            payload["after_sha256"].as_str().unwrap(),
                            Some((&swapped, &f.config.project_ref, "loop-second")),
                        )
                        .unwrap();
                        payload.insert("source_set_sha256".into(), json!(swapped));
                        payload.insert("approval_sha256".into(), json!(format!("sha256:{intent}")));
                    }
                }
            });
            f.check("second", RecoveryVerdict::InconsistentState);
            f.check("first", RecoveryVerdict::AuditReconciliationRequired);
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
    fn source_verification_result_must_match_the_run_and_published_bytes() {
        let f = Fixture::new();
        let check = |result: Option<Value>, expected| {
            f.mutate(f.config.events_path(), |rows| {
                let event = rows
                    .iter_mut()
                    .find(|r| {
                        r["loop_run_id"] == "loop-first"
                            && r["event_type"] == "source_bytes_verified"
                    })
                    .unwrap();
                let payload = event["payload"].as_object_mut().unwrap();
                if let Some(result) = result {
                    payload.insert("verification_result".into(), result);
                } else {
                    payload.remove("verification_result");
                }
            });
            f.check("first", expected);
        };
        let before = format!("sha256:{:x}", Sha256::digest(b"fn old() {}"));
        let after = format!("sha256:{:x}", Sha256::digest(b"fn new() {}"));
        let valid = fs::read_to_string(f.config.events_path())
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .find(|r| {
                r["loop_run_id"] == "loop-first" && r["event_type"] == "source_bytes_verified"
            })
            .unwrap()["payload"]["verification_result"]
            .clone();
        check(
            Some(valid.clone()),
            RecoveryVerdict::AuditReconciliationRequired,
        );
        for field in valid.as_object().unwrap().keys() {
            let mut missing = valid.clone();
            missing.as_object_mut().unwrap().remove(field);
            check(Some(missing), RecoveryVerdict::InconsistentState);
        }
        for (field, value) in [
            ("verification_id", json!("loop-second:step-1:source_bytes")),
            ("task_id", json!("task-second")),
            ("task_run_id", json!("task-second")),
            ("attempt_id", json!("loop-second:attempt:1")),
            ("check_type", json!("source_tests")),
            ("command_or_evaluator_ref", json!("source_readback_v2")),
            ("status", json!("failed")),
            ("artifact_refs", json!([before])),
            ("artifact_refs", json!([after, before])),
            ("started_at", json!("invalid")),
            ("finished_at", json!("invalid")),
            ("started_at", json!("2000-01-01T00:00:00Z")),
            ("finished_at", json!("2099-01-01T00:00:00Z")),
            ("exit_code", Value::Null),
            ("unrecognized", json!(true)),
            ("exit_code", json!(0)),
            ("output_summary", json!("ok")),
            ("failure_category", json!("mismatch")),
        ] {
            let mut changed = valid.clone();
            changed[field] = value;
            check(Some(changed), RecoveryVerdict::InconsistentState);
        }
        check(Some(Value::Null), RecoveryVerdict::InconsistentState);
        check(Some(json!([])), RecoveryVerdict::InconsistentState);
        check(
            Some(json!([
                valid["verification_id"],
                valid["task_id"],
                valid["task_run_id"],
                valid["attempt_id"],
                valid["check_type"],
                valid["command_or_evaluator_ref"],
                valid["status"],
                null,
                null,
                valid["artifact_refs"],
                null,
                valid["started_at"],
                valid["finished_at"]
            ])),
            RecoveryVerdict::InconsistentState,
        );
        check(None, RecoveryVerdict::InconsistentState);
        f.mutate(f.config.events_path(), |rows| {
            let auth = rows
                .iter_mut()
                .find(|r| {
                    r["loop_run_id"] == "loop-first" && r["event_type"] == "source_patch_authorized"
                })
                .unwrap();
            auth["payload"]
                .as_object_mut()
                .unwrap()
                .remove("verification_required");
        });
        f.check("first", RecoveryVerdict::AuditReconciliationRequired);
        check(Some(valid), RecoveryVerdict::InconsistentState);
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
