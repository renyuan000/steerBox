use serde_json::json;
use steerbox::domain::{EventEnvelope, LoopStatus};
use steerbox::execution_query::{ExecutionEventSurface, ExecutionQuery, ExecutionSurfaceSnapshot};

mod markdown {
    use super::*;
    use steerbox::audit_store::append_jsonl;
    use steerbox::execution_query::{
        provider_markdown_summary, MarkdownEvidenceCounts, MarkdownResultStatus,
        MarkdownSummaryError, MarkdownVerificationStatus,
    };
    use steerbox::runtime_config::RuntimeConfig;

    fn config(root: &tempfile::TempDir) -> RuntimeConfig {
        RuntimeConfig {
            schema_version: 1,
            project_ref: "project-1".into(),
            data_root: root.path().to_owned(),
            reported_token_limit: None,
            model_profiles: vec![],
        }
    }

    fn history() -> Vec<EventEnvelope> {
        let plan = json!({"plan_id":"plan","plan_revision":1,"goal_revision":1,"stage":"planning"});
        [
            ("loop_started", json!({"status":"running"})),
            ("plan_execution_started", plan),
            ("model_route_decided", json!({"task_type":"bounded_markdown_edit","task_id":"task"})),
            ("policy_decision", json!({"tool_id":"edit_markdown","decision":"require_human_approval"})),
            ("model_action_started", json!({"tool_id":"edit_markdown"})),
            ("policy_decision", json!({"tool_id":"markdown_link_check","decision":"allow"})),
            ("tool_call_requested", json!({"tool_id":"markdown_link_check"})),
            ("tool_call_completed", json!({"tool_id":"markdown_link_check"})),
            ("model_action_verified", json!({"tool_id":"edit_markdown","verifier_tool_id":"markdown_link_check"})),
            ("plan_execution_stage_changed", json!({"plan_id":"plan","plan_revision":1,"goal_revision":1,"from_stage":"planning","to_stage":"executing","object_version":2})),
            ("plan_execution_stage_changed", json!({"plan_id":"plan","plan_revision":1,"goal_revision":1,"from_stage":"executing","to_stage":"verifying","object_version":3})),
            ("plan_execution_completed", json!({"plan_id":"plan","plan_revision":1,"goal_revision":1,"from_stage":"verifying","to_stage":"completed","object_version":4,"verification_sequence":8})),
            ("loop_completed", json!({"status":"completed"})),
        ].into_iter().enumerate().map(|(index,(kind,payload))| {
            let mut row = event(index as u64 + 1, kind, kind, "loop_run", "loop", payload);
            row.task_run_id = Some("task".into());
            row.loop_run_id = Some("loop".into());
            row.goal_id = Some("goal".into());
            if kind == "policy_decision" {
                row.step_id = Some(if index == 3 { "step-1" } else { "step-1:verification" }.into());
            }
            if matches!(
                kind,
                "plan_execution_started"
                    | "plan_execution_stage_changed"
                    | "plan_execution_completed"
            ) {
                row.attempt_id = Some("attempt".into());
            }
            row
        }).collect()
    }

    fn seed(config: &RuntimeConfig, events: &[EventEnvelope]) {
        seed_with_intent(config, events, Some(format!("sha256:{}", "b".repeat(64))));
    }

    fn seed_with_intent(config: &RuntimeConfig, events: &[EventEnvelope], intent: Option<String>) {
        seed_artifact(
            config,
            events,
            intent,
            "/private-path/README.md",
            format!("sha256:{}", "b".repeat(64)),
        );
    }

    fn seed_artifact(
        config: &RuntimeConfig,
        events: &[EventEnvelope],
        intent: Option<String>,
        relative: &str,
        observed: String,
    ) {
        for row in events {
            append_jsonl(config.events_path(), row).unwrap();
        }
        let edit = if events.iter().any(|e| e.event_id == "step-2:action_started") {
            "step-2"
        } else {
            "step-1"
        };
        let verification = format!("{edit}:verification");
        for (tool, step) in [
            ("edit_markdown", edit),
            ("markdown_link_check", verification.as_str()),
        ] {
            let call_id = events
                .iter()
                .find(|e| {
                    e.event_id == format!("{step}:action_started")
                        || e.event_id == format!("{step}:tool_requested")
                })
                .map_or_else(
                    || step.to_owned(),
                    |e| format!("loop:tool:{}:{step}:{tool}", e.sequence_no.unwrap()),
                );
            for status in ["started", "completed"] {
                let row = json!({
                    "project_id":config.project_ref,"goal_id":"goal","loop_run_id":"loop","task_run_id":"task",
                    "tool_call_id":call_id,"step_id":step,"tool_id":tool,"side_effect_class":"local",
                    "status":status,"summary":"private-body","created_at":"time"
                });
                append_jsonl(config.tool_calls_path(), &row).unwrap();
                if status == "completed" || tool == "edit_markdown" {
                    append_jsonl(config.traces_path(), &json!({
                        "trace_id":step,"loop_run_id":"loop","goal_id":"goal","step_id":step,
                        "kind":format!("tool_{status}"),"summary":"private-body","occurred_at":"time"
                    })).unwrap();
                    append_jsonl(config.side_effects_path(), &json!({
                        "side_effect_id":format!("{step}:side-effect"),"loop_run_id":"loop","goal_id":"goal",
                        "tool_id":tool,"class":if tool == "edit_markdown" { "workspacewrite" } else { "none" },
                        "status":status,"summary":"private-body","created_at":"time"
                    })).unwrap();
                }
            }
        }
        let failed = events
            .iter()
            .any(|e| e.event_id == "step-1:verification_failed");
        for (phase, after, recovery) in [
            (
                "before-write",
                "pending".to_owned(),
                "local_workspace_restore_or_escalate",
            ),
            if failed {
                (
                    "verification-failed",
                    observed,
                    "verification_failed_local_workspace_restore_or_escalate",
                )
            } else {
                (
                    "after-write",
                    observed,
                    "verified_local_workspace_restore_or_escalate",
                )
            },
        ] {
            append_jsonl(config.checkpoints_path(), &json!({
                "checkpoint_id":format!("{edit}:checkpoint:{phase}"),"loop_run_id":"loop","goal_id":"goal",
                "step_id":edit,"files":[relative],"created_at":"time",
                "diff_boundary":format!("before=sha256:{};after={after}", "a".repeat(64)),
                "expected_after_hash": if phase == "before-write" { intent.as_ref() } else { None },
                "recoverability":recovery,"side_effect_refs":[format!("{edit}:side-effect")]
            })).unwrap();
        }
    }

    fn call(step: u8, role: &str, tools: u32, verification: &str) -> serde_json::Value {
        json!({
            "model_call_id":format!("call-loop-step-{step}"),"task_id":"task",
            "task_run_id":"task","agent_role":role,"provider_id":"provider",
            "endpoint_id":"endpoint","model_id":"model",
            "route_decision_id":format!("loop:route:step-{step}"),
            "resolved_prompt_pack_id":format!("pack-{step}"),
            "input_context_hash":format!("digest-{step}"),"output_artifact_ref":format!("ref-{step}"),
            "streaming":false,"finish_reason":"stop","tool_call_count":tools,
            "verification_status":verification,"started_at":"time","created_at":"time"
        })
    }

    fn model(step: u8) -> serde_json::Value {
        json!({
            "model_id":"model","provider_id":"provider","endpoint_id":"endpoint",
            "route_decision_id":format!("loop:route:step-{step}"),
            "resolved_prompt_pack_id":format!("pack-{step}"),
            "model_call_id":format!("call-loop-step-{step}"),"decision":"complete_loop"
        })
    }

    fn verification_terminal(step: u8, sequence: u64) -> EventEnvelope {
        let suffix = format!("step-{step}");
        let mut row = event(
            sequence,
            &format!("{suffix}:model_verification_failed"),
            "model_call_verification_failed",
            "loop_run",
            "loop",
            json!({
                "model_call_id":format!("call-loop-{suffix}"),
                "provider_id":"provider",
                "endpoint_id":"endpoint",
                "model_id":"model",
                "route_decision_id":format!("loop:route:{suffix}"),
                "resolved_prompt_pack_id":format!("pack-{step}"),
                "verification_failure_sequence":sequence - 1
            }),
        );
        row.loop_run_id = Some("loop".into());
        row.task_run_id = Some("task".into());
        row.goal_id = Some("goal".into());
        row
    }

    fn feedback_history() -> Vec<EventEnvelope> {
        let rows = [
            ("loop_started", "loop:started", json!({"status":"running"})),
            (
                "markdown_feedback_authorized",
                "step-1:feedback_authorized",
                json!({"feedback_step":"step-2"}),
            ),
            ("model_call_started", "step-1:model_started", model(1)),
            (
                "policy_decision",
                "edit-policy",
                json!({"tool_id":"edit_markdown","decision":"allow"}),
            ),
            (
                "model_action_started",
                "step-1:action_started",
                json!({"tool_id":"edit_markdown","action_id":"edit"}),
            ),
            (
                "file_change_recorded",
                "step-1:file_change_recorded",
                json!({"tool_id":"edit_markdown","action_id":"edit"}),
            ),
            (
                "policy_decision",
                "verify-policy",
                json!({"tool_id":"markdown_link_check","decision":"allow"}),
            ),
            (
                "tool_call_requested",
                "step-1:verification:tool_requested",
                json!({"tool_id":"markdown_link_check"}),
            ),
            (
                "tool_call_completed",
                "step-1:verification:tool_completed",
                json!({"tool_id":"markdown_link_check"}),
            ),
            (
                "model_action_verified",
                "step-1:action_verified",
                json!({"tool_id":"edit_markdown","action_id":"edit","verifier_tool_id":"markdown_link_check","verification_sequence":9}),
            ),
            ("model_call_completed", "step-1:model_completed", model(1)),
            (
                "markdown_feedback_ready",
                "step-1:feedback_ready",
                json!({"verification_sequence":9}),
            ),
            ("model_call_started", "step-2:model_started", model(2)),
            ("model_call_completed", "step-2:model_completed", model(2)),
            (
                "loop_completed",
                "loop:completed",
                json!({"status":"completed"}),
            ),
        ];
        rows.into_iter()
            .enumerate()
            .map(|(i, (kind, id, payload))| {
                let mut row = event(i as u64 + 1, id, kind, "loop_run", "loop", payload);
                if kind == "model_call_completed" {
                    let step = if id == "step-1:model_completed" { 1 } else { 2 };
                    row.payload["input_context_hash"] = json!(format!("digest-{step}"));
                    row.payload["output_artifact_ref"] = json!(format!("ref-{step}"));
                }
                row.loop_run_id = Some("loop".into());
                row.task_run_id = Some("task".into());
                row.goal_id = Some("goal".into());
                row.step_id = match id {
                    "edit-policy" => Some("step-1".into()),
                    "verify-policy" => Some("step-1:verification".into()),
                    _ => None,
                };
                row
            })
            .collect()
    }

    #[cfg(unix)]
    fn parent_remaining(
        change: impl FnOnce(&mut Vec<EventEnvelope>, &mut serde_json::Value),
    ) -> Option<u64> {
        use sha2::{Digest, Sha256};
        use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
        use steerbox::execution_query::diagnose_failed_markdown;

        let root = tempfile::tempdir().unwrap();
        let mut c = config(&root);
        c.reported_token_limit = Some(100);
        let workspace = root.path().canonicalize().unwrap();
        let meta = workspace.metadata().unwrap();
        let mut hash = Sha256::new();
        hash.update(b"steerbox:workspace:v1\0");
        hash.update(meta.dev().to_be_bytes());
        hash.update(meta.ino().to_be_bytes());
        hash.update(workspace.as_os_str().as_bytes());
        let body = b"[missing](missing.md)";
        std::fs::write(workspace.join("README.md"), body).unwrap();
        let mut content = Sha256::new();
        content.update(b"README.md\0");
        content.update(body);
        let expected = format!("sha256:{:x}", content.finalize());

        let mut rows = feedback_history();
        rows.truncate(9);
        rows[1].event_type = "step_started".into();
        rows[1].event_id = "step-1:started".into();
        rows[1].aggregate_type = "loop_step".into();
        rows[1].aggregate_id = "step-1".into();
        rows[1].step_id = Some("step-1".into());
        rows[1].payload = json!({"phase":"model_decision","step_no":1});
        rows[2].payload["reported_token_limit"] = json!(100);
        rows[4].payload["workspace_root_hash"] = json!(format!("sha256:{:x}", hash.finalize()));
        rows[5].payload["path"] = json!("README.md");
        let mut terminal = verification_terminal(1, 13).payload;
        terminal["verification_failure_sequence"] = json!(10);
        for (kind, id, payload) in [
            (
                "model_action_failed",
                "step-1:verification_failed",
                json!({
                    "phase":"verification", "verification_failure":"missing_local_links",
                    "missing_local_links":1, "verification_sequence":9,
                    "action_id":"edit", "tool_id":"edit_markdown"
                }),
            ),
            (
                "workspace_recovery_required",
                "step-1:workspace_recovery_required",
                json!({
                    "relative_path":"README.md", "recovery_action":"restore_required",
                    "side_effect_status":"uncertain", "side_effect_refs":["step-1:side-effect"]
                }),
            ),
            (
                "model_action_failed",
                "step-1:action_failed",
                json!({
                    "action_id":"edit", "verification_status":"failed"
                }),
            ),
            (
                "model_call_verification_failed",
                "step-1:model_verification_failed",
                terminal,
            ),
            ("step_failed", "step-1:step_action_failed", json!({})),
            ("loop_failed", "loop:failed", json!({"status":"failed"})),
        ] {
            let mut row = rows[0].clone();
            row.event_type = kind.into();
            row.event_id = id.into();
            row.payload = payload;
            if kind == "step_failed" {
                row.aggregate_type = "loop_step".into();
                row.aggregate_id = "step-1".into();
                row.step_id = Some("step-1".into());
            }
            rows.push(row);
        }
        for (i, row) in rows.iter_mut().enumerate() {
            row.sequence_no = Some(i as u64 + 1);
            row.attempt_id = Some("attempt".into());
            row.correlation_id = "loop".into();
        }
        let mut ledger = call(1, "software_developer", 2, "failed");
        ledger["error_class"] = json!("verification_failed");
        ledger["input_tokens"] = json!(12);
        ledger["output_tokens"] = json!(3);
        change(&mut rows, &mut ledger);
        seed_artifact(&c, &rows, Some(expected.clone()), "README.md", expected);
        append_jsonl(c.model_calls_path(), &ledger).unwrap();
        let report = diagnose_failed_markdown(&c, "loop", "task", &workspace, "README.md").unwrap();
        assert!(!report.verified);
        assert_eq!(report.missing_local_links, Some(1));
        report.remaining_reported_tokens
    }

    #[cfg(unix)]
    #[test]
    fn repair_parent_accepts_bound_verification_terminal_and_legacy_history() {
        assert_eq!(parent_remaining(|_, _| {}), Some(85));
        assert_eq!(
            parent_remaining(|rows, _| {
                rows.remove(12);
            }),
            Some(85)
        );
    }

    #[cfg(unix)]
    #[test]
    fn repair_parent_rejects_conflicting_terminal_and_ledger_identity() {
        for key in [
            "model_call_id",
            "provider_id",
            "endpoint_id",
            "model_id",
            "route_decision_id",
            "resolved_prompt_pack_id",
            "extra",
        ] {
            assert_eq!(
                parent_remaining(|rows, _| rows[12].payload[key] = json!("other")),
                None,
                "{key}"
            );
        }
        for (key, value) in [
            ("tool_call_count", json!(1)),
            ("error_class", json!("other")),
            ("verification_status", json!("not_run")),
        ] {
            assert_eq!(
                parent_remaining(|_, ledger| ledger[key] = value),
                None,
                "{key}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn repair_parent_requires_unique_ordered_terminal_for_explicit_broken_links() {
        for case in 0..18 {
            let remaining = parent_remaining(|rows, _| match case {
                0 => rows[12].payload["verification_failure_sequence"] = json!(9),
                1 => rows[12].payload["verification_failure_sequence"] = json!(12),
                2 => rows[9].payload["missing_local_links"] = json!(0),
                3 => rows[9].payload["verification_failure"] = json!("invalid_link_evidence"),
                4 => rows[12].task_run_id = Some("foreign".into()),
                5 => rows[12].attempt_id = Some("foreign".into()),
                6 => rows[12].event_id = "step-2:model_verification_failed".into(),
                7 => rows[12].event_type = "other".into(),
                8 => rows[12].sequence_no = Some(12),
                9 => rows.swap(11, 12),
                10 => rows.swap(12, 13),
                11 => {
                    rows.remove(11);
                }
                12 => {
                    rows.remove(13);
                }
                13 => {
                    let mut duplicate = rows[12].clone();
                    duplicate.sequence_no = Some(16);
                    duplicate.loop_run_id = Some("foreign".into());
                    rows.push(duplicate);
                }
                14 => rows[12].correlation_id = "foreign".into(),
                15 => rows[1].attempt_id = Some("foreign".into()),
                16 => rows[12].step_id = Some("step-2".into()),
                17 => {
                    let mut other = rows[0].clone();
                    other.loop_run_id = Some("another-loop".into());
                    other.sequence_no = rows[12].sequence_no;
                    rows.push(other);
                }
                _ => unreachable!(),
            });
            assert_eq!(remaining, None, "case {case}");
        }
    }

    fn correction_history() -> Vec<EventEnvelope> {
        let base = feedback_history();
        let mut rows = vec![base[0].clone()];
        let mut push = |kind: &str, id: &str, payload| {
            let mut row = event(rows.len() as u64 + 1, id, kind, "loop_run", "loop", payload);
            row.loop_run_id = Some("loop".into());
            row.task_run_id = Some("task".into());
            row.goal_id = Some("goal".into());
            if matches!(kind, "step_started" | "step_failed") {
                row.step_id = Some("step-1".into());
            }
            rows.push(row);
        };
        push(
            "markdown_draft_correction_authorized",
            "step-1:draft_correction_authorized",
            json!({"correction_step":"step-2"}),
        );
        push(
            "step_started",
            "step-1:started",
            json!({"step_no":1,"phase":"model"}),
        );
        push("model_call_started", "step-1:model_started", model(1));
        push(
            "markdown_draft_rejected",
            "step-1:draft_rejected",
            json!({"missing_local_links":2}),
        );
        push(
            "step_failed",
            "step-1:action_failed",
            json!({"draft_rejection_sequence":5,"model_call_id":"call-loop-step-1"}),
        );
        push("model_call_started", "step-2:model_started", model(2));
        // Reuse the edit and verifier events, now bound to the second proposal.
        for original in &base[3..10] {
            let mut row = original.clone();
            row.event_id = row.event_id.replacen("step-1:", "step-2:", 1);
            if let Some(step) = &row.step_id {
                row.step_id = Some(step.replacen("step-1", "step-2", 1));
            }
            if row.event_type == "model_action_verified" {
                row.payload["verification_sequence"] = json!(13);
            }
            rows.push(row);
        }
        rows.extend_from_slice(&base[13..]);
        for (index, row) in rows.iter_mut().enumerate() {
            row.sequence_no = Some(index as u64 + 1);
        }
        rows
    }

    fn correction_status(
        rows: &[EventEnvelope],
        mutate: impl FnOnce(&mut Vec<serde_json::Value>),
        failures: &[serde_json::Value],
    ) -> MarkdownResultStatus {
        correction_summary(rows, mutate, failures).status
    }

    fn correction_summary(
        rows: &[EventEnvelope],
        mutate: impl FnOnce(&mut Vec<serde_json::Value>),
        failures: &[serde_json::Value],
    ) -> steerbox::execution_query::ProviderMarkdownSummary {
        let root = tempfile::tempdir().unwrap();
        let c = config(&root);
        seed(&c, rows);
        let mut calls = vec![
            call(1, "software_developer", 0, "not_run"),
            call(2, "software_developer", 2, "passed"),
        ];
        calls[0]["error_class"] = json!("markdown_draft_rejected");
        mutate(&mut calls);
        for record in calls {
            append_jsonl(c.model_calls_path(), &record).unwrap();
        }
        for failure in failures {
            append_jsonl(
                c.model_calls_path().with_extension("failures.jsonl"),
                failure,
            )
            .unwrap();
        }
        let result = provider_markdown_summary(&c, "loop", "task")
            .unwrap()
            .unwrap();
        if result.status == MarkdownResultStatus::Success {
            let check = rows
                .iter()
                .find(|e| e.event_id == "step-2:verification:tool_completed")
                .unwrap();
            assert_eq!(result.verification_sequence, check.sequence_no);
            let has_terminal = rows.iter().any(|e| {
                e.loop_run_id.as_deref() == Some("loop")
                    && e.event_type == "model_call_draft_rejected"
            });
            assert_eq!(
                result.verification_sequence,
                Some(if has_terminal { 14 } else { 13 })
            );
            assert_eq!(result.refs.model_rows, [1, 2]);
        }
        result
    }

    fn correction_with_terminal() -> Vec<EventEnvelope> {
        let mut rows = correction_history();
        let mut terminal = rows[3].clone();
        terminal.event_type = "model_call_draft_rejected".into();
        terminal.event_id = "step-1:model_draft_rejected".into();
        terminal.payload["draft_rejection_sequence"] = json!(5);
        rows.insert(5, terminal);
        for row in &mut rows {
            if row.event_type != "policy_decision" {
                row.attempt_id = Some("parent".into());
            }
        }
        for row in &mut rows[1..=6] {
            row.correlation_id = "loop".into();
            if matches!(row.event_type.as_str(), "step_started" | "step_failed") {
                row.aggregate_type = "loop_step".into();
                row.aggregate_id = "step-1".into();
            }
        }
        for (i, row) in rows.iter_mut().enumerate() {
            row.sequence_no = Some(i as u64 + 1);
            if row.event_type == "model_action_verified" {
                row.payload["verification_sequence"] = json!(14);
            }
        }
        rows
    }

    #[test]
    fn verified_artifact_requires_explicit_matching_edit_evidence() {
        let report = |events: &[EventEnvelope]| {
            let root = tempfile::tempdir().unwrap();
            let c = config(&root);
            let hash = format!("sha256:{}", "b".repeat(64));
            seed_artifact(&c, events, Some(hash.clone()), "README.md", hash);
            let mut draft = call(1, "software_developer", 0, "not_run");
            draft["error_class"] = json!("markdown_draft_rejected");
            append_jsonl(c.model_calls_path(), &draft).unwrap();
            append_jsonl(
                c.model_calls_path(),
                &call(2, "software_developer", 2, "passed"),
            )
            .unwrap();
            let summary = provider_markdown_summary(&c, "loop", "task")
                .unwrap()
                .unwrap();
            serde_json::to_value(summary).unwrap()
        };
        let mut rows = correction_with_terminal();
        let legacy = report(&rows);
        assert_eq!(legacy["status"], "success");
        assert!(legacy.get("verified_artifact").is_none());
        let change = rows
            .iter()
            .position(|e| e.event_type == "file_change_recorded")
            .unwrap();
        rows[change].payload["path"] = json!("README.md");
        let result = report(&rows);
        assert_eq!(result["status"], "success");
        assert_eq!(
            result["verified_artifact"],
            json!({
                "verification_sequence":14, "outcome_sequence":15,
                "tool_started_row":3, "tool_completed_row":4, "artifact_checkpoint_row":2
            })
        );
        assert!(!result.to_string().contains("README.md"));
        for kind in [
            "tool_call_requested",
            "tool_call_completed",
            "model_action_verified",
        ] {
            let mut mixed = rows.clone();
            mixed
                .iter_mut()
                .find(|e| e.event_type == kind)
                .unwrap()
                .attempt_id = Some("other".into());
            assert!(report(&mixed).get("verified_artifact").is_none(), "{kind}");
        }
        rows[change].payload["path"] = json!("other.md");
        assert!(report(&rows).get("verified_artifact").is_none());
    }

    #[test]
    fn verified_artifact_requires_explicit_call_and_matching_terminal_attempt() {
        let report = |events: &[EventEnvelope]| {
            let root = tempfile::tempdir().unwrap();
            let c = config(&root);
            let hash = format!("sha256:{}", "b".repeat(64));
            seed_artifact(&c, events, Some(hash.clone()), "README.md", hash);
            let edit = call(1, "software_developer", 2, "passed");
            append_jsonl(c.model_calls_path(), &edit).unwrap();
            let result = provider_markdown_summary(&c, "loop", "task")
                .unwrap()
                .unwrap();
            assert_eq!(result.status, MarkdownResultStatus::Success);
            result.verified_artifact
        };
        let mut rows = feedback_history();
        rows.drain(11..14);
        rows.remove(1);
        for row in &mut rows {
            row.attempt_id = Some("edit".into());
            if row.event_type == "file_change_recorded" {
                row.payload["path"] = json!("README.md");
            }
        }
        assert!(report(&rows).is_some());
        let mut mixed = rows.clone();
        mixed
            .iter_mut()
            .find(|e| e.event_type == "model_call_completed")
            .unwrap()
            .attempt_id = Some("other".into());
        assert!(report(&mixed).is_none());
        rows.iter_mut()
            .find(|e| e.event_type == "model_call_started")
            .unwrap()
            .payload
            .as_object_mut()
            .unwrap()
            .remove("model_call_id");
        assert!(report(&rows).is_none());
    }

    #[test]
    fn correction_evidence_legacy_attempt_is_absent_or_consistent() {
        let mut rows = correction_history();
        let status = |events: &[EventEnvelope]| correction_status(events, |_| {}, &[]);
        assert_eq!(status(&rows), MarkdownResultStatus::Success);
        for i in [1, 3, 4, 5] {
            let mut mixed = rows.clone();
            mixed[i].attempt_id = Some("foreign".into());
            assert_eq!(status(&mixed), MarkdownResultStatus::Partial);
        }
        for row in &mut rows {
            if row.event_type != "policy_decision" {
                row.attempt_id = Some("parent".into());
            }
        }
        assert_eq!(status(&rows), MarkdownResultStatus::Success);
        for i in [1, 3, 4, 5] {
            let mut mixed = rows.clone();
            mixed[i].attempt_id = None;
            assert_eq!(status(&mixed), MarkdownResultStatus::Partial);
        }
        for row in &mut rows {
            if row.event_type != "policy_decision" {
                row.attempt_id = Some("  ".into());
            }
        }
        assert_eq!(status(&rows), MarkdownResultStatus::Partial);
    }

    #[test]
    fn correction_evidence_checks_shared_budget_without_switching_models() {
        let mut rows = correction_with_terminal();
        let status = |events: &[EventEnvelope], input: Option<u64>, output: Option<u64>| {
            correction_status(
                events,
                |calls| {
                    calls[0]["input_tokens"] = json!(input);
                    calls[0]["output_tokens"] = json!(output);
                },
                &[],
            )
        };
        for i in [3, 7] {
            assert_eq!(rows[i].event_type, "model_call_started");
            rows[i].payload["reported_token_limit"] = json!(10);
        }
        assert_eq!(
            status(&rows, Some(6), Some(3)),
            MarkdownResultStatus::Success
        );
        for (input, output) in [
            (Some(7), Some(3)),
            (Some(8), Some(3)),
            (Some(u64::MAX), Some(1)),
            (None, Some(3)),
            (Some(6), None),
        ] {
            assert_eq!(status(&rows, input, output), MarkdownResultStatus::Partial);
        }
        for i in [3, 7] {
            for wrong in [json!(11), json!(null), json!("10")] {
                let mut changed = rows.clone();
                changed[i].payload["reported_token_limit"] = wrong;
                assert_eq!(
                    status(&changed, Some(6), Some(3)),
                    MarkdownResultStatus::Partial
                );
            }
        }
    }

    #[test]
    fn correction_evidence_binds_second_call_and_edit_to_attempt() {
        let rows = correction_with_terminal();
        assert_eq!(
            correction_status(&rows, |_| {}, &[]),
            MarkdownResultStatus::Success
        );
        for i in [0, 2, 7, 9, 10, 12, 13, 14, 15, 16] {
            for id in [None, Some("foreign".to_owned())] {
                let mut changed = rows.clone();
                changed[i].attempt_id = id;
                assert_eq!(
                    correction_status(&changed, |_| {}, &[]),
                    MarkdownResultStatus::Partial,
                    "{}",
                    rows[i].event_type
                );
            }
        }
    }

    #[test]
    fn correction_evidence_rejects_conflicting_change_path() {
        let mut rows = correction_with_terminal();
        assert_eq!(rows[10].event_type, "file_change_recorded");
        rows[10].payload["path"] = json!("/private-path/README.md");
        assert_eq!(
            correction_status(&rows, |_| {}, &[]),
            MarkdownResultStatus::Success
        );
        rows[10].payload["path"] = json!("other.md");
        assert_eq!(
            correction_status(&rows, |_| {}, &[]),
            MarkdownResultStatus::Partial
        );
    }

    #[test]
    fn draft_terminal_requires_production_context_across_the_chain() {
        let rows = correction_with_terminal();
        let partial = |events: &[EventEnvelope]| {
            assert_eq!(
                correction_status(events, |_| {}, &[]),
                MarkdownResultStatus::Partial
            );
        };
        for attempt in [None, Some("   ".to_owned())] {
            let mut wrong = rows.clone();
            for e in &mut wrong[1..=6] {
                e.attempt_id = attempt.clone();
            }
            partial(&wrong);
        }
        let mut wrong = rows.clone();
        for e in &mut wrong[1..=6] {
            e.correlation_id = "foreign".into();
        }
        partial(&wrong);
        for index in [1, 3, 4, 5, 6] {
            for change in [
                |e: &mut EventEnvelope| e.attempt_id = None,
                |e: &mut EventEnvelope| e.correlation_id = "foreign".into(),
                |e: &mut EventEnvelope| e.aggregate_type = "other".into(),
                |e: &mut EventEnvelope| e.aggregate_id = "other".into(),
                |e: &mut EventEnvelope| e.step_id = Some("step-2".into()),
            ] {
                let mut wrong = rows.clone();
                change(&mut wrong[index]);
                if index == 6 && wrong[index].step_id.as_deref() == Some("step-2") {
                    let root = tempfile::tempdir().unwrap();
                    let c = config(&root);
                    seed(&c, &wrong);
                    assert!(matches!(
                        provider_markdown_summary(&c, "loop", "task"),
                        Err(MarkdownSummaryError::InconsistentHistory)
                    ));
                } else {
                    partial(&wrong);
                }
            }
        }
    }

    #[test]
    fn draft_correction_binds_optional_terminal_to_original_proposal() {
        let mut rows = correction_with_terminal();
        let status = |events: &[EventEnvelope]| correction_status(events, |_| {}, &[]);
        assert_eq!(status(&correction_history()), MarkdownResultStatus::Success);
        assert_eq!(status(&rows), MarkdownResultStatus::Success);
        for field in [
            "model_call_id",
            "route_decision_id",
            "resolved_prompt_pack_id",
            "provider_id",
            "endpoint_id",
            "model_id",
        ] {
            let mut wrong = rows.clone();
            wrong[5].payload[field] = json!("other");
            assert_eq!(status(&wrong), MarkdownResultStatus::Partial, "{field}");
        }
        for change in [
            |e: &mut EventEnvelope| e.loop_run_id = Some("other".into()),
            |e: &mut EventEnvelope| e.task_run_id = Some("other".into()),
            |e: &mut EventEnvelope| e.goal_id = Some("other".into()),
            |e: &mut EventEnvelope| e.project_id = Some("other".into()),
            |e: &mut EventEnvelope| e.attempt_id = Some("child".into()),
            |e: &mut EventEnvelope| e.step_id = Some("step-2".into()),
            |e: &mut EventEnvelope| e.event_id = "step-2:model_draft_rejected".into(),
            |e: &mut EventEnvelope| e.payload["draft_rejection_sequence"] = json!(4),
            |e: &mut EventEnvelope| e.payload["audit_failure"] = json!(true),
        ] {
            let mut wrong = rows.clone();
            change(&mut wrong[5]);
            assert_eq!(status(&wrong), MarkdownResultStatus::Partial);
        }
        let mut late = rows.clone();
        late.swap(5, 6);
        late[5].sequence_no = Some(6);
        late[6].sequence_no = Some(7);
        assert_eq!(status(&late), MarkdownResultStatus::Partial);

        let mut other = rows[5].clone();
        other.loop_run_id = Some("other".into());
        other.correlation_id = "other".into();
        other.aggregate_id = "other".into();
        other.task_run_id = Some("other".into());
        other.sequence_no = Some(100);
        rows.push(other);
        assert_eq!(status(&rows), MarkdownResultStatus::Partial);
        let other = rows.last_mut().unwrap();
        other.payload["model_call_id"] = json!("call-other-step-1");
        other.payload["route_decision_id"] = json!("other:route:step-1");
        assert_eq!(status(&rows), MarkdownResultStatus::Success);
        rows.last_mut().unwrap().sequence_no = Some(6);
        assert_eq!(status(&rows), MarkdownResultStatus::Partial);
    }

    #[test]
    fn draft_correction_isolates_proven_other_loop_in_same_task() {
        let base = correction_with_terminal();
        for mut rows in [correction_history(), base.clone()] {
            for index in [3, 4, 5] {
                let mut other = base[index].clone();
                other.loop_run_id = Some("other".into());
                other.correlation_id = "other".into();
                other.aggregate_id = "other".into();
                other.sequence_no = Some(100 + index as u64);
                if index != 4 {
                    other.payload["model_call_id"] = json!("call-other-step-1");
                    other.payload["route_decision_id"] = json!("other:route:step-1");
                }
                if index == 5 {
                    other.payload["draft_rejection_sequence"] = json!(104);
                }
                rows.push(other);
            }
            let mut other = call(1, "software_developer", 0, "not_run");
            other["model_call_id"] = json!("call-other-step-1");
            other["route_decision_id"] = json!("other:route:step-1");
            other["error_class"] = json!("markdown_draft_rejected");
            let status = |events: &[EventEnvelope]| {
                correction_status(events, |calls| calls.push(other.clone()), &[])
            };
            assert_eq!(status(&rows), MarkdownResultStatus::Success);
            for field in ["model_call_id", "route_decision_id"] {
                let mut collision = rows.clone();
                collision.last_mut().unwrap().payload[field] = model(1)[field].clone();
                assert_eq!(status(&collision), MarkdownResultStatus::Partial);
            }
            rows.remove(rows.len() - 3);
            assert_eq!(status(&rows), MarkdownResultStatus::Partial);
        }
    }

    #[test]
    fn draft_correction_checks_authorized_route_when_present() {
        let mut rows = correction_history();
        let index = rows
            .iter()
            .position(|e| e.event_type == "markdown_draft_correction_authorized")
            .unwrap();
        let route = json!({
            "route_decision_id":"loop:route:step-2", "provider_id":"provider",
            "endpoint_id":"endpoint", "model_id":"model"
        });
        rows[index].payload["correction_route"] = route.clone();
        let mut legacy = rows.clone();
        legacy[index].payload["switched_model"] = json!(false);
        assert_eq!(
            correction_status(&legacy, |_| {}, &[]),
            MarkdownResultStatus::Success
        );
        legacy[index].payload["alternate_authorized"] = json!(true);
        assert_ne!(
            correction_status(&legacy, |_| {}, &[]),
            MarkdownResultStatus::Success
        );
        legacy[index].payload["alternate_authorized"] = json!(false);
        assert_ne!(
            correction_status(&legacy, |_| {}, &[]),
            MarkdownResultStatus::Success
        );
        assert_eq!(
            correction_status(&rows, |_| {}, &[]),
            MarkdownResultStatus::Success
        );
        for key in route.as_object().unwrap().keys() {
            let mut changed = rows.clone();
            changed[index].payload["correction_route"][key] = json!("other");
            assert_ne!(
                correction_status(&changed, |_| {}, &[]),
                MarkdownResultStatus::Success,
                "{key}"
            );
        }
        rows[index].payload["correction_route"] = json!(null);
        assert_ne!(
            correction_status(&rows, |_| {}, &[]),
            MarkdownResultStatus::Success
        );
    }

    #[test]
    fn draft_correction_rejects_cross_task_success_identity_collisions() {
        let rows = correction_history();
        let mut other = call(2, "software_developer", 2, "passed");
        other["task_id"] = json!("other");
        other["task_run_id"] = json!("other");
        other["model_call_id"] = json!("call-other-step-2");
        other["route_decision_id"] = json!("other:route:step-2");
        other["resolved_prompt_pack_id"] = json!("other-pack");
        let status = |record| correction_status(&rows, |calls| calls.push(record), &[]);
        assert_eq!(status(other.clone()), MarkdownResultStatus::Success);
        let mut accepted = Vec::new();
        for step in [1, 2] {
            for field in ["model_call_id", "route_decision_id"] {
                let mut duplicate = other.clone();
                duplicate[field] = model(step)[field].clone();
                if status(duplicate) == MarkdownResultStatus::Success {
                    accepted.push((step, field));
                }
            }
        }
        assert!(accepted.is_empty(), "accepted collisions: {accepted:?}");
    }

    #[test]
    fn draft_correction_missing_verifier_cannot_pass() {
        let mut rows = correction_history();
        assert_eq!(
            correction_summary(&rows, |_| {}, &[]).verification_status,
            MarkdownVerificationStatus::Passed
        );
        let removed = rows.remove(12);
        assert_eq!(removed.event_id, "step-2:verification:tool_completed");
        let result = correction_summary(&rows, |_| {}, &[]);
        assert_ne!(result.status, MarkdownResultStatus::Success);
        assert_ne!(
            result.verification_status,
            MarkdownVerificationStatus::Passed
        );
        assert_eq!(result.verification_sequence, None);
    }

    #[test]
    fn draft_correction_rejects_out_of_order_history() {
        for (first, second) in [
            ("step-1:draft_correction_authorized", "step-1:model_started"),
            ("step-1:model_started", "step-1:draft_rejected"),
            ("step-1:draft_rejected", "step-1:action_failed"),
            ("step-1:action_failed", "step-2:model_started"),
            ("step-2:action_verified", "step-2:model_completed"),
            ("step-2:model_completed", "loop:completed"),
        ] {
            let mut rows = correction_history();
            let index = |id: &str| rows.iter().position(|row| row.event_id == id).unwrap();
            let (a, b) = (index(first), index(second));
            assert!(a < b);
            rows.swap(a, b);
            // Keep the log monotonic and the rejection reference valid.
            rows[a].sequence_no = Some(a as u64 + 1);
            rows[b].sequence_no = Some(b as u64 + 1);
            let rejected = rows
                .iter()
                .find(|e| e.event_type == "markdown_draft_rejected")
                .unwrap()
                .sequence_no
                .unwrap();
            let failed = rows
                .iter_mut()
                .find(|e| e.event_type == "step_failed")
                .unwrap();
            failed.payload["draft_rejection_sequence"] = json!(rejected);
            assert_ne!(
                correction_status(&rows, |_| {}, &[]),
                MarkdownResultStatus::Success,
                "{second} before {first}"
            );
        }
    }

    #[test]
    fn draft_correction_requires_authorization_and_bound_rejection() {
        let rows = correction_history();
        let status = |events: &[EventEnvelope]| correction_status(events, |_| {}, &[]);
        assert_eq!(status(&rows), MarkdownResultStatus::Success);
        let mut missing = rows.clone();
        missing.remove(1);
        assert_ne!(status(&missing), MarkdownResultStatus::Success);
        let mut wrong = rows.clone();
        wrong[5].payload["draft_rejection_sequence"] = json!(4);
        assert_ne!(status(&wrong), MarkdownResultStatus::Success);
        let mut extra = rows[9].clone();
        assert_eq!(extra.event_type, "file_change_recorded");
        extra.event_id = "step-2:extra_write".into();
        extra.sequence_no = Some(17);
        let mut duplicate = rows;
        duplicate.push(extra);
        assert_ne!(status(&duplicate), MarkdownResultStatus::Success);
    }

    #[test]
    fn draft_correction_rejects_conflicting_completion() {
        let mut accepted = Vec::new();
        for field in ["input_context_hash", "output_artifact_ref"] {
            let mut rows = correction_history();
            assert_eq!(rows[14].event_id, "step-2:model_completed");
            rows[14].payload[field] = json!("conflicting");
            if correction_status(&rows, |_| {}, &[]) == MarkdownResultStatus::Success {
                accepted.push(field);
            }
        }
        assert!(accepted.is_empty(), "accepted conflicts: {accepted:?}");
    }

    #[test]
    fn success_paths_reject_a_mixed_verification_failure_terminal() {
        let mut ordinary = feedback_history();
        ordinary.drain(11..14);
        ordinary.remove(1);
        assert_eq!(query(&ordinary, &[]).status, MarkdownResultStatus::Success);
        let mut terminal = verification_terminal(1, 16);
        terminal.payload["model_id"] = json!("conflicting-model");
        ordinary.push(terminal);
        assert_ne!(query(&ordinary, &[]).status, MarkdownResultStatus::Success);

        let mut feedback = feedback_history();
        let observer = call(2, "observer", 0, "not_run");
        assert_eq!(
            query(&feedback, &[&observer]).status,
            MarkdownResultStatus::Success
        );
        let mut terminal = verification_terminal(1, 16);
        terminal.payload["route_decision_id"] = json!("conflicting-route");
        feedback.push(terminal);
        assert_ne!(
            query(&feedback, &[&observer]).status,
            MarkdownResultStatus::Success
        );

        let mut correction = correction_history();
        assert_eq!(
            correction_status(&correction, |_| {}, &[]),
            MarkdownResultStatus::Success
        );
        let next = correction.last().unwrap().sequence_no.unwrap() + 1;
        let mut terminal = verification_terminal(2, next);
        terminal.payload["resolved_prompt_pack_id"] = json!("conflicting-pack");
        correction.push(terminal);
        assert_ne!(
            correction_status(&correction, |_| {}, &[]),
            MarkdownResultStatus::Success
        );
    }

    #[test]
    fn draft_correction_requires_developer_for_both_calls() {
        for index in [0, 1] {
            let status = correction_status(
                &correction_history(),
                |calls| calls[index]["agent_role"] = json!("observer"),
                &[],
            );
            assert_ne!(status, MarkdownResultStatus::Success, "call {index}");
        }
    }

    #[test]
    fn draft_correction_rejects_cross_task_failure_identity_collisions() {
        let rows = correction_history();
        let unrelated = json!({
            "schema_version":1,"task_id":"other","task_run_id":"other",
            "agent_role":"software_developer","model_id":"model","provider_id":"provider",
            "endpoint_id":"endpoint","model_call_id":"call-other","route_decision_id":"other-route",
            "resolved_prompt_pack_id":"other-pack","started_at":"time","ended_at":"time",
            "failure_stage":"transport","failure_class":"timeout"
        });
        let status = |failures: &[serde_json::Value]| correction_status(&rows, |_| {}, failures);
        assert_eq!(
            status(std::slice::from_ref(&unrelated)),
            MarkdownResultStatus::Success
        );
        let mut accepted = Vec::new();
        for step in [1, 2] {
            for field in ["model_call_id", "route_decision_id"] {
                let mut collision = unrelated.clone();
                collision[field] = model(step)[field].clone();
                let duplicates = [collision.clone(), collision];
                for count in 1..=2 {
                    if status(&duplicates[..count]) == MarkdownResultStatus::Success {
                        accepted.push((step, field, count));
                    }
                }
            }
        }
        assert!(
            accepted.is_empty(),
            "accepted (step, field, rows): {accepted:?}"
        );
    }

    fn query(
        rows: &[EventEnvelope],
        replies: &[&serde_json::Value],
    ) -> steerbox::execution_query::ProviderMarkdownSummary {
        let edit = call(1, "software_developer", 2, "passed");
        let root = tempfile::tempdir().unwrap();
        let c = config(&root);
        seed(&c, rows);
        append_jsonl(c.model_calls_path(), &edit).unwrap();
        for reply in replies {
            append_jsonl(c.model_calls_path(), reply).unwrap();
        }
        provider_markdown_summary(&c, "loop", "task")
            .unwrap()
            .unwrap()
    }

    #[test]
    #[cfg(unix)]
    fn verify_markdown_cli_requires_success_and_intact_content_and_links() {
        use sha2::{Digest, Sha256};
        use std::{collections::BTreeMap, fs, path::PathBuf, process::Command};

        const FILE: &str = "private-artifact.md";
        const LINK: &str = "private-target.md";
        const BODY: &str = "# private-heading\r\n[private-link](private-target.md)\r\n";
        fs::create_dir_all("/temp/steerbox").unwrap();
        for complete in [true, false] {
            let root = tempfile::Builder::new()
                .prefix("artifact-cli-")
                .tempdir_in("/temp/steerbox")
                .unwrap();
            let mut c = config(&root);
            c.project_ref = root.path().file_name().unwrap().to_str().unwrap().into();
            c.write_json(c.config_path()).unwrap();
            let workspace = root.path().join("private-workspace");
            fs::create_dir(&workspace).unwrap();
            fs::write(workspace.join(FILE), BODY).unwrap();
            fs::write(workspace.join(LINK), "private-destination").unwrap();
            let mut events = feedback_history();
            assert_eq!(events[5].event_type, "file_change_recorded");
            events[5].payload["path"] = json!(FILE);
            for event in &mut events {
                event.project_id = Some(c.project_ref.clone());
            }
            if !complete {
                events.pop();
            }
            let digest = Sha256::digest(format!("{FILE}\0{BODY}").as_bytes());
            let hash = format!("sha256:{digest:x}");
            seed_artifact(&c, &events, Some(hash.clone()), FILE, hash);
            append_jsonl(
                c.model_calls_path(),
                &call(1, "software_developer", 2, "passed"),
            )
            .unwrap();
            append_jsonl(c.model_calls_path(), &call(2, "observer", 0, "not_run")).unwrap();
            let summary = provider_markdown_summary(&c, "loop", "task")
                .unwrap()
                .unwrap();
            assert_eq!(summary.status == MarkdownResultStatus::Success, complete);

            let snapshot = || {
                let mut files = BTreeMap::<PathBuf, _>::new();
                let mut dirs = vec![root.path().to_owned()];
                while let Some(dir) = dirs.pop() {
                    for entry in fs::read_dir(dir).unwrap() {
                        let entry = entry.unwrap();
                        let path = entry.path();
                        let data = if entry.file_type().unwrap().is_dir() {
                            dirs.push(path.clone());
                            None
                        } else {
                            assert!(entry.file_type().unwrap().is_file());
                            Some(fs::read(&path).unwrap())
                        };
                        files.insert(path, (entry.metadata().unwrap().modified().unwrap(), data));
                    }
                }
                files
            };
            let check = |expected: bool, status: &str| {
                let before = snapshot();
                let output = Command::new(env!("CARGO_BIN_EXE_steerbox"))
                    .env_clear()
                    .current_dir(root.path())
                    .args(["execution", "verify-markdown"])
                    .arg(c.config_path())
                    .args(["loop", "task"])
                    .arg(&workspace)
                    .arg(FILE)
                    .output()
                    .unwrap();
                assert!(snapshot() == before, "verification modified the fixture");
                for stream in [&output.stdout, &output.stderr] {
                    let text = std::str::from_utf8(stream).unwrap();
                    for marker in ["private-", "/temp/steerbox", &c.project_ref, "config.json"] {
                        assert!(!text.contains(marker), "verification leaked fixture data");
                    }
                }
                let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
                assert_eq!(report["verified"].as_bool(), Some(expected));
                assert_eq!(report["artifact_status"], status);
                assert_eq!(output.status.code(), Some(if expected { 0 } else { 2 }));
                assert!(output.stderr.is_empty(), "unexpected verification stderr");
                report
            };
            if complete {
                let intact = check(true, "matches_checkpoint");
                assert_eq!(intact["missing_local_links"], 0);
                fs::write(workspace.join(FILE), "# private-tampered\r\n").unwrap();
                let changed = check(false, "content_changed");
                assert_eq!(changed["content_hash_matches"], false);
                fs::write(workspace.join(FILE), BODY).unwrap();
                fs::remove_file(workspace.join(LINK)).unwrap();
                let broken = check(false, "links_failed");
                assert_eq!(broken["content_hash_matches"], true);
                assert_eq!(broken["missing_local_links"], 1);
            } else {
                check(false, "insufficient_evidence");
            }
        }
    }

    #[test]
    fn feedback_rejects_duplicate_edit_identity_and_orphan_calls() {
        let mut events = feedback_history();
        let observer = call(2, "observer", 0, "not_run");
        let mut duplicate = call(1, "software_developer", 2, "passed");
        duplicate["agent_role"] = json!("observer");
        let third = call(3, "observer", 0, "not_run");
        for extra in [&duplicate, &third] {
            assert_eq!(
                query(&events, &[&observer, extra]).status,
                MarkdownResultStatus::Partial
            );
        }
        events.drain(11..14);
        events.remove(1);
        assert_eq!(query(&events, &[]).status, MarkdownResultStatus::Success);
        assert_eq!(
            query(&events, &[&third]).status,
            MarkdownResultStatus::Partial
        );
    }

    #[test]
    fn feedback_rejects_extra_write_and_completion_events() {
        let observer = call(2, "observer", 0, "not_run");
        for (index, id) in [
            (4, "step-2:action_started"),
            (5, "step-2:file_change_recorded"),
            (13, "step-3:model_completed"),
        ] {
            let mut rows = feedback_history();
            let mut extra = rows[index].clone();
            extra.event_id = id.into();
            extra.sequence_no = Some(16);
            rows.push(extra);
            assert_eq!(
                query(&rows, &[&observer]).status,
                MarkdownResultStatus::Partial,
                "{id}"
            );
        }
    }

    #[test]
    fn feedback_duplicate_loop_completion_is_inconsistent_history() {
        let mut rows = feedback_history();
        let mut extra = rows.last().unwrap().clone();
        extra.event_id = "loop:second_completion".into();
        extra.sequence_no = Some(16);
        rows.push(extra);
        let root = tempfile::tempdir().unwrap();
        let c = config(&root);
        seed(&c, &rows);
        append_jsonl(
            c.model_calls_path(),
            &call(1, "software_developer", 2, "passed"),
        )
        .unwrap();
        append_jsonl(c.model_calls_path(), &call(2, "observer", 0, "not_run")).unwrap();
        assert_eq!(
            provider_markdown_summary(&c, "loop", "task"),
            Err(MarkdownSummaryError::InconsistentHistory)
        );
    }

    #[test]
    fn feedback_accepts_implicit_steps_but_rejects_conflicting_explicit_steps() {
        let mut rows = feedback_history();
        let observer = call(2, "observer", 0, "not_run");
        assert_eq!(
            query(&rows, &[&observer]).status,
            MarkdownResultStatus::Success
        );
        let mut mismatches = Vec::new();
        for (index, step, wrong) in [
            (2, "step-1", "step-2"),
            (10, "step-1", "step-2"),
            (12, "step-2", "step-1"),
            (13, "step-2", "step-1"),
        ] {
            assert!(rows[index].step_id.is_none());
            rows[index].step_id = Some(wrong.into());
            let status = query(&rows, &[&observer]).status;
            if status != MarkdownResultStatus::Partial {
                mismatches.push((rows[index].event_id.clone(), status));
            }
            rows[index].step_id = Some(step.into());
        }
        assert_eq!(
            query(&rows, &[&observer]).status,
            MarkdownResultStatus::Success
        );
        assert!(mismatches.is_empty(), "{mismatches:?}");
    }

    #[test]
    fn feedback_completion_must_match_each_calls_hash_and_artifact() {
        let observer = call(2, "observer", 0, "not_run");
        for (index, other) in [(10, 13), (13, 10)] {
            for field in ["input_context_hash", "output_artifact_ref"] {
                let mut rows = feedback_history();
                rows[index].payload[field] = rows[other].payload[field].clone();
                assert_eq!(
                    query(&rows, &[&observer]).status,
                    MarkdownResultStatus::Partial,
                    "{index} {field}"
                );
            }
        }
    }

    #[test]
    fn feedback_missing_edit_completion_preserves_local_verification() {
        let mut rows = feedback_history();
        assert_eq!(rows.remove(10).event_id, "step-1:model_completed");
        let result = query(&rows, &[&call(2, "observer", 0, "not_run")]);
        assert_eq!(result.status, MarkdownResultStatus::Partial);
        assert_eq!(
            result.verification_status,
            MarkdownVerificationStatus::Passed
        );
        assert_eq!(result.verification_sequence, Some(9));
    }

    #[test]
    fn feedback_ignores_unrelated_task_failure() {
        let root = tempfile::tempdir().unwrap();
        let c = config(&root);
        seed(&c, &feedback_history());
        append_jsonl(
            c.model_calls_path(),
            &call(1, "software_developer", 2, "passed"),
        )
        .unwrap();
        append_jsonl(c.model_calls_path(), &call(2, "observer", 0, "not_run")).unwrap();
        let failure = json!({
            "schema_version":1,"task_id":"other","task_run_id":"other",
            "agent_role":"observer","model_id":"model","provider_id":"provider","endpoint_id":"endpoint",
            "model_call_id":"call-other-step-2","route_decision_id":"other:route:step-2",
            "resolved_prompt_pack_id":"other-pack","started_at":"time","ended_at":"time",
            "failure_stage":"transport","failure_class":"timeout"
        });
        append_jsonl(
            c.model_calls_path().with_extension("failures.jsonl"),
            &failure,
        )
        .unwrap();
        let result = provider_markdown_summary(&c, "loop", "task")
            .unwrap()
            .unwrap();
        assert_eq!(result.status, MarkdownResultStatus::Success);
        assert_eq!(result.verification_sequence, Some(9));
    }

    #[test]
    fn markdown_feedback_history_requires_ordered_bound_calls_and_preserves_edit() {
        let events = feedback_history();
        let edit = call(1, "software_developer", 2, "passed");
        let observer = call(2, "observer", 0, "not_run");
        let result = query(&events, &[&observer]);
        assert_eq!(result.status, MarkdownResultStatus::Success);
        assert_eq!(result.evidence.route, 2);
        assert_eq!(result.verification_sequence, Some(9));
        for step in [1, 2, 3] {
            let root = tempfile::tempdir().unwrap();
            let c = config(&root);
            seed(&c, &events);
            append_jsonl(c.model_calls_path(), &edit).unwrap();
            append_jsonl(c.model_calls_path(), &observer).unwrap();
            let mut failure = model(step);
            failure["schema_version"] = json!(1);
            failure["task_id"] = json!("task");
            failure["task_run_id"] = json!("task");
            failure["agent_role"] = json!(if step == 1 {
                "software_developer"
            } else {
                "observer"
            });
            failure["started_at"] = json!("time");
            failure["ended_at"] = json!("time");
            failure["failure_stage"] = json!("transport");
            failure["failure_class"] = json!("timeout");
            failure.as_object_mut().unwrap().remove("decision");
            append_jsonl(
                c.model_calls_path().with_extension("failures.jsonl"),
                &failure,
            )
            .unwrap();
            let result = provider_markdown_summary(&c, "loop", "task")
                .unwrap()
                .unwrap();
            assert_eq!(result.status, MarkdownResultStatus::Partial, "step {step}");
            assert_eq!(result.verification_sequence, Some(9));
        }
        let mut legacy = events.clone();
        legacy.drain(11..14);
        legacy.remove(1);
        legacy[8]
            .payload
            .as_object_mut()
            .unwrap()
            .remove("verification_sequence");
        assert_eq!(query(&legacy, &[]).status, MarkdownResultStatus::Success);
        let mut misplaced = events[1].clone();
        misplaced.task_run_id = Some("other".into());
        let mut wrong_task = legacy.clone();
        wrong_task.insert(1, misplaced);
        assert_eq!(
            query(&wrong_task, &[]).status,
            MarkdownResultStatus::Partial
        );
        assert_eq!(
            query(&legacy, &[&observer]).status,
            MarkdownResultStatus::Partial
        );
        for replies in [vec![], vec![&observer, &observer]] {
            assert_eq!(
                query(&events, &replies).status,
                MarkdownResultStatus::Partial
            );
        }
        for (field, value) in [
            ("task_run_id", json!("other")),
            ("agent_role", json!("software_developer")),
            ("model_call_id", json!("other")),
            ("route_decision_id", json!("other")),
            ("resolved_prompt_pack_id", json!("pack-1")),
            ("model_id", json!("other")),
            ("provider_id", json!("other")),
            ("endpoint_id", json!("other")),
            ("tool_call_count", json!(1)),
            ("verification_status", json!("passed")),
            ("error_class", json!("failed")),
        ] {
            let mut bad = observer.clone();
            bad[field] = value;
            assert_eq!(
                query(&events, &[&bad]).status,
                MarkdownResultStatus::Partial,
                "{field}"
            );
        }
        for case in 0..11 {
            let mut rows = events.clone();
            match case {
                0 => {
                    rows.remove(1);
                }
                1 => {
                    rows.remove(11);
                }
                2 => rows[11].payload["verification_sequence"] = json!(8),
                3 => rows[12].task_run_id = Some("other".into()),
                4 => rows[13].payload["decision"] = json!("request_human"),
                5 => rows[13].sequence_no = Some(16),
                6 => rows.push(rows[11].clone()),
                7 => rows[9].payload["verification_sequence"] = json!(null),
                8 => rows[1].payload["feedback_step"] = json!("step-3"),
                9 => {
                    rows[9]
                        .payload
                        .as_object_mut()
                        .unwrap()
                        .remove("verification_sequence");
                }
                _ => rows.push(rows[13].clone()),
            }
            let result = query(&rows, &[&observer]);
            assert_eq!(result.status, MarkdownResultStatus::Partial, "case {case}");
            if matches!(case, 7 | 9) {
                assert_eq!(result.verification_sequence, None);
                assert_eq!(
                    result.verification_status,
                    MarkdownVerificationStatus::Unconfirmed
                );
            }
        }
        for (kind, status) in [
            ("loop_failed", MarkdownResultStatus::Failed),
            ("loop_cancelled", MarkdownResultStatus::Cancelled),
        ] {
            let mut rows = events[..13].to_vec();
            rows[12].event_type = kind.into();
            rows[12].event_id = format!("loop:{kind}");
            let result = query(&rows, &[]);
            assert_eq!(result.status, status);
            assert_eq!(
                result.verification_status,
                MarkdownVerificationStatus::Passed
            );
            assert_eq!(result.verification_sequence, Some(9));
        }
    }

    #[test]
    fn cancelled_markdown_does_not_hide_unresolved_effects() {
        for (kind, statuses, uncertain) in [
            ("loop_cancelled", &["uncertain", "completed"][..], true),
            ("loop_cancelled", &[" SIDE_EFFECT_UNCERTAIN "][..], true),
            ("loop_cancelled", &["unknown"][..], true),
            ("loop_cancelled", &["started"][..], true),
            ("loop_cancelled", &["planned"][..], true),
            ("workspace_recovery_required", &[][..], true),
            ("side_effect_uncertain", &[][..], true),
            ("loop_cancelled", &[][..], false),
        ] {
            let root = tempfile::tempdir().unwrap();
            let c = config(&root);
            let mut rows = history();
            rows[4].event_id = "step-1:action_started".into();
            let terminal = rows.last_mut().unwrap();
            terminal.event_type = "loop_cancelled".into();
            terminal.payload = json!({"command_id":"cancel"});
            if kind != "loop_cancelled" {
                rows[11].event_type = kind.into();
                rows[11].payload = json!({"side_effect_status":"uncertain"});
            }
            seed(&c, &rows);
            let effect = |run: &str, goal: &str, status: &str| {
                append_jsonl(
                    c.side_effects_path(),
                    &json!({
                        "side_effect_id":"step-2:side-effect","loop_run_id":run,"goal_id":goal,
                        "tool_id":"edit_markdown","class":"workspacewrite","status":status,
                        "summary":"private-body","created_at":"time"
                    }),
                )
                .unwrap();
            };
            effect("other", "goal", "uncertain");
            effect("loop", "other", "uncertain");
            for status in statuses {
                effect("loop", "goal", status);
            }
            let summary = provider_markdown_summary(&c, "loop", "task")
                .unwrap()
                .unwrap();
            assert_eq!(summary.loop_status, LoopStatus::Cancelled);
            let output = serde_json::to_value(&summary).unwrap();
            assert!(!output.to_string().contains("private-body"));
            if uncertain {
                assert_eq!(
                    summary.status,
                    MarkdownResultStatus::Partial,
                    "{kind} {statuses:?}"
                );
                assert_eq!(output["side_effect_state"], "side_effect_uncertain");
            } else {
                assert_eq!(summary.status, MarkdownResultStatus::Cancelled);
                assert!(output.get("side_effect_state").is_none());
            }
        }
    }

    #[test]
    fn cancelled_markdown_verification_failure_is_not_a_second_write_terminal() {
        for recovery in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let c = config(&root);
            let mut rows = feedback_history();
            rows[9].event_type = "model_action_failed".into();
            rows[9].event_id = "step-1:verification_failed".into();
            rows[9].payload = json!({"tool_id":"edit_markdown","phase":"verification"});
            if recovery {
                rows[10].event_type = "workspace_recovery_required".into();
                rows[10].payload = json!({"side_effect_status":"uncertain"});
            }
            rows.truncate(if recovery { 12 } else { 11 });
            let terminal = rows.last_mut().unwrap();
            terminal.event_type = "loop_cancelled".into();
            terminal.event_id = "cancel:cancelled".into();
            terminal.payload = json!({"command_id":"cancel"});
            seed(&c, &rows);
            append_jsonl(
                c.side_effects_path(),
                &json!({
                    "side_effect_id":"step-1:side-effect","loop_run_id":"loop","goal_id":"goal",
                    "tool_id":"edit_markdown","class":"workspacewrite","status":"verification_failed",
                    "summary":"","created_at":"time"
                }),
            )
            .unwrap();
            let result = provider_markdown_summary(&c, "loop", "task")
                .unwrap()
                .unwrap();
            assert_eq!(result.loop_status, LoopStatus::Cancelled);
            assert_eq!(
                result.verification_status,
                MarkdownVerificationStatus::Failed
            );
            assert!(result.verified_artifact.is_none());
            if recovery {
                assert_eq!(result.status, MarkdownResultStatus::Partial);
                assert_eq!(result.side_effect_state, Some("side_effect_uncertain"));
            } else {
                assert_eq!(result.status, MarkdownResultStatus::Cancelled);
                assert_eq!(result.side_effect_state, None);
            }
        }
    }

    #[test]
    fn cancelled_markdown_checks_write_classes_and_ordered_receipts() {
        let edit = "edit_markdown";
        let restore = "restore_workspace_snapshot";
        let write = "workspace_write";
        let mut mismatches = Vec::new();
        for (tool, class, statuses, uncertain) in [
            (edit, "workspace_read", "started completed", true),
            (edit, "local", "started completed", true),
            (edit, write, "started failed", false),
            (edit, write, "completed", true),
            (edit, write, "blocked", true),
            (edit, write, "started completed completed", true),
            (edit, write, "started completed failed", true),
            (edit, write, "started verification_failed", true),
            (
                edit,
                write,
                "started completed verification_failed verification_failed",
                true,
            ),
            (edit, write, "started blocked", true),
            (edit, write, "planned started completed", true),
            (restore, write, "planned", true),
            (restore, write, "planned started", true),
            (restore, write, "planned started completed", false),
            (restore, write, "planned started blocked", false),
            (restore, write, "planned started completed completed", true),
            (restore, write, "planned started failed blocked", true),
            (restore, "none", "planned started completed", true),
            ("edit_source", write, "started completed completed", true),
            ("markdown_link_check", "none", "planned", true),
            ("markdown_link_check", "none", "completed completed", false),
        ] {
            let root = tempfile::tempdir().unwrap();
            let c = config(&root);
            let mut rows = history();
            rows[4].event_id = "step-1:action_started".into();
            rows.truncate(if tool == edit { 6 } else { 5 });
            let terminal = rows.last_mut().unwrap();
            terminal.event_type = "loop_cancelled".into();
            terminal.event_id = "cancel:cancelled".into();
            terminal.payload = json!({"command_id":"cancel"});
            for row in rows {
                append_jsonl(c.events_path(), &row).unwrap();
            }
            let id = if tool == restore {
                "snap:restore"
            } else {
                "step-1:side-effect"
            };
            for status in statuses.split_whitespace() {
                append_jsonl(
                    c.side_effects_path(),
                    &json!({
                        "side_effect_id":id,"loop_run_id":"loop","goal_id":"goal",
                        "tool_id":tool,"class":class,"status":status,"summary":"","created_at":"time"
                    }),
                )
                .unwrap();
            }
            let result = provider_markdown_summary(&c, "loop", "task")
                .unwrap()
                .unwrap();
            let expected = if uncertain {
                MarkdownResultStatus::Partial
            } else {
                MarkdownResultStatus::Cancelled
            };
            if result.status != expected
                || result.side_effect_state != uncertain.then_some("side_effect_uncertain")
            {
                mismatches.push((tool, class, statuses, result.status, expected));
            }
        }
        assert!(mismatches.is_empty(), "{mismatches:?}");
    }

    #[test]
    fn cancelled_markdown_requires_an_effect_receipt_only_after_edit_starts() {
        for (started, step, expected) in [
            (false, None, MarkdownResultStatus::Cancelled),
            (true, None, MarkdownResultStatus::Partial),
            (true, Some("other"), MarkdownResultStatus::Partial),
            (true, Some("step-1"), MarkdownResultStatus::Cancelled),
        ] {
            let root = tempfile::tempdir().unwrap();
            let c = config(&root);
            let mut rows = history();
            rows[4].event_id = "step-1:action_started".into();
            rows.truncate(if started { 6 } else { 5 });
            let terminal = rows.last_mut().unwrap();
            terminal.event_type = "loop_cancelled".into();
            terminal.event_id = "cancel:cancelled".into();
            terminal.payload = json!({"command_id":"cancel"});
            for row in rows {
                append_jsonl(c.events_path(), &row).unwrap();
            }
            if let Some(step) = step {
                for status in ["started", "completed"] {
                    append_jsonl(
                        c.side_effects_path(),
                        &json!({
                            "side_effect_id":format!("{step}:side-effect"),
                            "loop_run_id":"loop","goal_id":"goal","tool_id":"edit_markdown",
                            "class":"workspacewrite","status":status,"summary":"","created_at":"time"
                        }),
                    )
                    .unwrap();
                }
            }
            let summary = provider_markdown_summary(&c, "loop", "task")
                .unwrap()
                .unwrap();
            assert_eq!(summary.status, expected, "started={started} step={step:?}");
        }
    }

    #[test]
    fn conflicting_or_absent_write_intent_cannot_certify_success() {
        for intent in [Some(format!("sha256:{}", "c".repeat(64))), None] {
            let root = tempfile::tempdir().unwrap();
            let c = config(&root);
            seed_with_intent(&c, &history(), intent);
            let summary = provider_markdown_summary(&c, "loop", "task")
                .unwrap()
                .unwrap();
            assert_eq!(summary.status, MarkdownResultStatus::Partial);
        }
    }

    #[test]
    fn markdown_refs_preserve_scoped_sequences_and_unfiltered_record_positions() {
        let root = tempfile::tempdir().unwrap();
        let c = config(&root);
        let mut events = history();
        for (index, row) in events.iter_mut().enumerate() {
            row.sequence_no = Some(20 + 2 * index as u64);
        }
        events[11].payload["verification_sequence"] = json!(34);
        let mut other = events[0].clone();
        other.loop_run_id = Some("private-other-loop".into());
        other.task_run_id = Some("private-other-task".into());
        other.sequence_no = Some(1);
        append_jsonl(c.events_path(), &other).unwrap();
        let mut foreign = events[3].clone();
        foreign.sequence_no = Some(27);
        foreign.task_run_id = Some("private-other-task".into());
        events.insert(4, foreign);
        seed(&c, &events);

        // Prefix lengths differ per store. The blank lines are not records.
        for (path, prefix) in [
            (c.tool_calls_path(), 1),
            (c.traces_path(), 2),
            (c.checkpoints_path(), 3),
            (c.side_effects_path(), 4),
        ] {
            let original = std::fs::read_to_string(&path).unwrap();
            let mut rows = original.lines();
            let first = rows.next().unwrap();
            let mut other: serde_json::Value = serde_json::from_str(first).unwrap();
            other["loop_run_id"] = json!("private-other-loop");
            let mut data = format!("{other}\n").repeat(prefix);
            data.push_str(&format!("\n{first}\n \t\n{other}\n"));
            for row in rows {
                data.push_str(row);
                data.push('\n');
            }
            std::fs::write(path, data).unwrap();
        }
        let result = provider_markdown_summary(&c, "loop", "task")
            .unwrap()
            .unwrap();
        assert_eq!(result.status, MarkdownResultStatus::Success);
        assert_eq!(result.verification_sequence, Some(34));
        let refs: &steerbox::execution_query::MarkdownEvidenceRefs = &result.refs;
        assert_eq!(
            refs.event_sequences,
            [20, 22, 24, 26, 28, 30, 32, 34, 36, 38, 40, 42, 44]
        );
        assert_eq!(refs.tool_rows, [2, 4, 5, 6]);
        assert_eq!(refs.trace_rows, [3, 5, 6]);
        assert_eq!(refs.checkpoint_rows, [4, 6]);
        assert_eq!(refs.side_effect_rows, [5, 7, 8]);
        assert!(refs.model_rows.is_empty());
        assert!(refs.failure_rows.is_empty());
        let encoded = serde_json::to_string(&result).unwrap();
        assert!(!encoded.contains("private"));
        assert!(!encoded.contains("README.md"));
    }

    #[test]
    fn markdown_refs_failed_run_filters_both_model_logs_by_task_run_id() {
        let root = tempfile::tempdir().unwrap();
        let c = config(&root);
        let mut events = history();
        events[12].event_type = "loop_failed".into();
        for row in events[..5].iter().chain(&events[12..]) {
            append_jsonl(c.events_path(), row).unwrap();
        }
        let failure = json!({
            "schema_version":1,"task_id":"task","task_run_id":"task",
            "agent_role":"observer","model_id":"private-model","provider_id":"provider",
            "endpoint_id":"private-endpoint","model_call_id":"private-failure",
            "route_decision_id":"private-route","resolved_prompt_pack_id":"private-pack",
            "started_at":"time","ended_at":"time","failure_stage":"transport","failure_class":"timeout"
        });
        for (path, mut row, prefix) in [
            (
                c.model_calls_path(),
                call(1, "software_developer", 2, "passed"),
                2,
            ),
            (
                c.model_calls_path().with_extension("failures.jsonl"),
                failure,
                1,
            ),
        ] {
            let mut other = row.clone();
            other["task_run_id"] = json!("private-other-task");
            row["task_id"] = json!("private-task-definition");
            let mut data = format!("{other}\n").repeat(prefix);
            data.push_str(&format!(" \n{row}\n{other}\n\n"));
            row["model_call_id"] = json!("private-last-call");
            data.push_str(&format!("{row}\n"));
            std::fs::write(path, data).unwrap();
        }
        let result = provider_markdown_summary(&c, "loop", "task")
            .unwrap()
            .unwrap();
        assert_eq!(result.status, MarkdownResultStatus::Failed);
        assert_eq!(result.refs.event_sequences, [1, 2, 3, 4, 5, 13]);
        assert_eq!(result.refs.model_rows, [3, 5]);
        assert_eq!(result.refs.failure_rows, [2, 4]);
        assert!(result.refs.tool_rows.is_empty());
        assert!(result.refs.trace_rows.is_empty());
        assert!(result.refs.checkpoint_rows.is_empty());
        assert!(result.refs.side_effect_rows.is_empty());
        assert!(!serde_json::to_string(&result).unwrap().contains("private"));
    }

    #[test]
    fn reads_only_scoped_metadata_and_does_not_create_or_change_files() {
        let root = tempfile::tempdir().unwrap();
        let c = config(&root);
        assert_eq!(provider_markdown_summary(&c, "loop", "task").unwrap(), None);
        assert!(!root.path().join(".steerbox").exists());
        seed(&c, &history());
        let snapshot = || {
            std::fs::read_dir(root.path().join(".steerbox"))
                .unwrap()
                .map(|entry| {
                    let path = entry.unwrap().path();
                    (path.clone(), std::fs::read(path).unwrap())
                })
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        let before = snapshot();
        let result = provider_markdown_summary(&c, "loop", "task")
            .unwrap()
            .unwrap();
        assert_eq!(result.status, MarkdownResultStatus::Success);
        assert_eq!(
            result.verification_status,
            MarkdownVerificationStatus::Passed
        );
        assert_eq!(result.verification_sequence, Some(8));
        assert_eq!(
            result.evidence,
            MarkdownEvidenceCounts {
                policy: 2,
                route: 1,
                tools: 4,
                trace: 3,
                checkpoint: 2,
                effects: 3
            }
        );
        let encoded = serde_json::to_string(&result).unwrap();
        assert!(!encoded.contains("private"));
        assert!(!encoded.contains("README"));
        assert_eq!(
            provider_markdown_summary(&c, "loop", "other").unwrap(),
            None
        );
        assert_eq!(
            provider_markdown_summary(&c, "other", "task").unwrap(),
            None
        );
        assert_eq!(snapshot(), before);
    }

    #[test]
    fn missing_stores_and_wrong_verification_references_never_complete_a_result() {
        for index in 0..5 {
            let root = tempfile::tempdir().unwrap();
            let c = config(&root);
            let mut events = history();
            match index {
                0 => events[7].task_run_id = Some("other".into()),
                1 => events[7].loop_run_id = Some("other".into()),
                2 => events[11].payload["verification_sequence"] = json!(7),
                3 => {
                    events.remove(11);
                }
                _ => {}
            }
            if index == 4 {
                for row in events {
                    append_jsonl(c.events_path(), &row).unwrap();
                }
            } else {
                seed(&c, &events);
            }
            let result = provider_markdown_summary(&c, "loop", "task")
                .unwrap()
                .unwrap();
            assert_eq!(result.status, MarkdownResultStatus::Partial);
            if index == 4 {
                assert_eq!(result.evidence.tools, 0);
            } else {
                assert_eq!(result.verification_sequence, None);
            }
        }
    }

    #[test]
    fn incomplete_failed_and_unreadable_histories_are_distinct() {
        let root = tempfile::tempdir().unwrap();
        let c = config(&root);
        let mut events = history();
        seed(&c, &events[..5]);
        let result = provider_markdown_summary(&c, "loop", "task")
            .unwrap()
            .unwrap();
        assert_eq!(result.status, MarkdownResultStatus::Partial);
        assert_eq!(result.loop_status, LoopStatus::Running);
        events[12].event_type = "loop_failed".into();
        append_jsonl(c.events_path(), &events[12]).unwrap();
        let result = provider_markdown_summary(&c, "loop", "task")
            .unwrap()
            .unwrap();
        assert_eq!(result.status, MarkdownResultStatus::Failed);
        append_jsonl(c.traces_path(), &json!("private-body")).unwrap();
        let error = provider_markdown_summary(&c, "loop", "task").unwrap_err();
        assert_eq!(error, MarkdownSummaryError::UnreadableEvidence);
        assert!(!error.to_string().contains("private"));
    }

    #[test]
    fn invalid_plan_history_is_inconsistent_and_never_reported_successful() {
        for mutate in [
            (|rows: &mut Vec<EventEnvelope>| {
                rows[11].payload["from_stage"] = json!("planning");
                rows[11].payload["object_version"] = json!(2);
            }) as fn(&mut Vec<EventEnvelope>),
            |rows| {
                rows.remove(10);
            },
        ] {
            let root = tempfile::tempdir().unwrap();
            let c = config(&root);
            let mut rows = history();
            mutate(&mut rows);
            seed(&c, &rows);
            assert_eq!(
                provider_markdown_summary(&c, "loop", "task").unwrap_err(),
                MarkdownSummaryError::InconsistentHistory
            );
        }
    }
}

fn event(
    sequence_no: u64,
    event_id: &str,
    event_type: &str,
    aggregate_type: &str,
    aggregate_id: &str,
    payload: serde_json::Value,
) -> EventEnvelope {
    let mut event = EventEnvelope::new(
        aggregate_type,
        event_id,
        event_type,
        aggregate_id,
        "correlation-query",
        payload,
    )
    .expect("fixture event is safe");
    event.sequence_no = Some(sequence_no);
    event.project_id = Some("project-1".into());
    event
}

#[test]
fn projects_detached_execution_surface_without_event_payloads() {
    let events = vec![
        event(
            1,
            "loop-started",
            "loop_started",
            "loop_run",
            "loop-1",
            json!({
                "status": "running",
                "goal_id": "goal-1",
                "task_run_id": "task-run-1"
            }),
        ),
        event(
            2,
            "step-started",
            "step_started",
            "loop_step",
            "step-1",
            json!({"loop_run_id": "loop-1", "step_no": 1, "phase": "observe"}),
        ),
        event(
            3,
            "model-started",
            "model_call_started",
            "model_call",
            "model-call-1",
            json!({"loop_run_id": "loop-1", "step_id": "step-1"}),
        ),
        event(
            4,
            "model-completed",
            "model_call_completed",
            "model_call",
            "model-call-1",
            json!({"loop_run_id": "loop-1", "step_id": "step-1"}),
        ),
        event(
            5,
            "step-completed",
            "step_completed",
            "loop_step",
            "step-1",
            json!({"loop_run_id": "loop-1", "summary": "observation complete"}),
        ),
        event(
            6,
            "loop-completed",
            "loop_completed",
            "loop_run",
            "loop-1",
            json!({"status": "completed"}),
        ),
    ];

    let query = ExecutionQuery::from_events(&events).expect("query projection builds");
    let record = query.record("loop-1").expect("execution exists");
    assert_eq!(record.loop_run_id, "loop-1");
    assert_eq!(record.project_id.as_deref(), Some("project-1"));
    assert_eq!(record.goal_id, "goal-1");
    assert_eq!(record.task_run_id, "task-run-1");
    assert_eq!(record.status, LoopStatus::Completed);
    assert_eq!(record.event_count, 6);
    assert_eq!(record.captured_through_sequence, Some(6));

    let snapshot = query.surface_snapshot("loop-1").expect("snapshot exists");
    assert_eq!(snapshot.events.len(), 6);
    assert_eq!(snapshot.captured_through_seq, Some(6));
    assert!(snapshot
        .events
        .iter()
        .all(|event| event.surface == ExecutionEventSurface::Current));
    assert!(!serde_json::to_string(&snapshot)
        .unwrap()
        .contains("observation complete"));
}

#[test]
fn list_returns_one_record_per_started_execution_and_ignores_unbound_events() {
    let events = vec![
        event(
            1,
            "loop-started-1",
            "loop_started",
            "loop_run",
            "loop-1",
            json!({"goal_id": "goal-1", "task_run_id": "task-run-1"}),
        ),
        event(
            2,
            "unbound",
            "diagnostic",
            "diagnostic",
            "diagnostic-1",
            json!({"message": "not a runtime execution"}),
        ),
        event(
            3,
            "loop-started-2",
            "loop_started",
            "loop_run",
            "loop-2",
            json!({"goal_id": "goal-2", "task_run_id": "task-run-2"}),
        ),
    ];

    let query = ExecutionQuery::from_events(&events).expect("query projection builds");
    let records = query.list();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].loop_run_id, "loop-1");
    assert_eq!(records[1].loop_run_id, "loop-2");
    assert!(query.surface_snapshot("missing").is_none());
}

#[test]
fn interleaved_executions_preserve_binding_precedence_and_snapshot_order() {
    let start = |seq, id: &str, run: &str| {
        event(
            seq,
            id,
            "loop_started",
            "loop_run",
            run,
            json!({"goal_id":format!("goal-{run}"), "task_run_id":format!("task-{run}")}),
        )
    };
    let mut a = start(2, "start-a", "a");
    a.project_id = None;
    let mut top = event(
        30,
        "top-a",
        "diagnostic",
        "loop_run",
        "b",
        json!({"loop_run_id":"b"}),
    );
    top.loop_run_id = Some("a".into());
    top.project_id = Some("project-a".into());
    let mut payload = event(
        40,
        "payload-b",
        "diagnostic",
        "loop_run",
        "a",
        json!({"loop_run_id":"b"}),
    );
    payload.project_id = Some("later-project".into());
    let mut orphan = event(99, "orphan", "diagnostic", "loop_run", "a", json!({}));
    orphan.loop_run_id = Some("never-started".into());
    let events = [
        start(1, "start-b", "b"),
        a,
        top,
        payload,
        orphan,
        event(5, "tail-a", "diagnostic", "loop_run", "a", json!({})),
        event(6, "tail-b", "diagnostic", "loop_run", "b", json!({})),
    ];
    let query = ExecutionQuery::from_events(&events).unwrap();
    let records = query.list();
    assert_eq!(records.len(), 2);
    for (index, run, project, maximum, ids) in [
        (0, "a", "project-a", 30, ["start-a", "top-a", "tail-a"]),
        (1, "b", "project-1", 40, ["start-b", "payload-b", "tail-b"]),
    ] {
        let record = &records[index];
        assert_eq!(record.loop_run_id, run);
        assert_eq!(record.project_id.as_deref(), Some(project));
        assert_eq!(record.goal_id, format!("goal-{run}"));
        assert_eq!(record.task_run_id, format!("task-{run}"));
        assert_eq!(record.event_count, ids.len());
        assert_eq!(record.captured_through_sequence, Some(maximum));
        assert_eq!(query.record(run).as_ref(), Some(record));
        let show = query.surface_snapshot(run).unwrap();
        assert_eq!(&show.execution, record);
        assert_eq!(show.captured_through_seq, Some(maximum));
        assert_eq!(show.events.len(), ids.len());
        for (row, id) in show.events.iter().zip(ids) {
            assert_eq!(row.loop_run_id, run);
            assert_eq!(row.event_id, id);
        }
        for (offset, limit, range, more) in [
            (0, 2, 0..2, true),
            (1, 1, 1..2, true),
            (1, usize::MAX, 1..3, false),
            (2, 0, 2..2, false),
            (3, 1, 3..3, false),
            (usize::MAX, usize::MAX, 3..3, false),
        ] {
            let page = query.events_page(run, offset, limit).unwrap();
            assert_eq!(page.loop_run_id, run);
            assert_eq!((page.offset, page.limit), (offset, limit));
            assert_eq!(page.total, ids.len());
            assert_eq!(page.has_more, more);
            assert_eq!(page.events, show.events[range]);
        }
    }
    assert!(query.record("never-started").is_none());
    assert!(query.surface_snapshot("never-started").is_none());
    assert!(query.events_page("never-started", 0, 1).is_none());
}

#[test]
fn history_keeps_pre_start_metadata_and_only_typed_quality_notices() {
    let mut before = event(
        9,
        "before",
        "diagnostic",
        "loop_run",
        "a",
        json!({"reported_model_differs":true}),
    );
    before.project_id = Some("first".into());
    let mut start = event(
        1,
        "start",
        "loop_started",
        "loop_run",
        "a",
        json!({"goal_id":"goal","task_run_id":"task"}),
    );
    start.sequence_no = None;
    start.project_id = None;
    let empty = ExecutionQuery::from_events(std::slice::from_ref(&start))
        .unwrap()
        .surface_snapshot("a")
        .unwrap();
    assert_eq!(empty.execution.project_id, None);
    assert_eq!(empty.execution.captured_through_sequence, None);
    assert_eq!(empty.captured_through_seq, None);

    let mut events = vec![before, start];
    for (id, value) in [
        ("typed", json!(true)),
        ("false", json!(false)),
        ("string", json!("true")),
    ] {
        events.push(event(
            events.len() as u64,
            id,
            "model_quality_assessed",
            "loop_run",
            "a",
            json!({"reported_model_differs":value}),
        ));
    }
    let query = ExecutionQuery::from_events(&events).unwrap();
    let snapshot = query.surface_snapshot("a").unwrap();
    assert_eq!(snapshot.execution.project_id.as_deref(), Some("first"));
    assert_eq!(snapshot.captured_through_seq, Some(9));
    assert_eq!(snapshot.events[0].event_id, "before");
    assert_eq!(snapshot.events[1].sequence_no, None);
    assert_eq!(
        snapshot
            .events
            .iter()
            .map(|row| row.reported_model_differs)
            .collect::<Vec<_>>(),
        [None, None, Some(true), None, None]
    );
    assert_eq!(
        query.events_page("a", 0, 5).unwrap().events,
        snapshot.events
    );
}

#[test]
fn query_preserves_log_only_event_surface_for_events_without_loop_binding() {
    let events = vec![
        event(
            1,
            "loop-started",
            "loop_started",
            "loop_run",
            "loop-1",
            json!({"goal_id": "goal-1", "task_run_id": "task-run-1"}),
        ),
        event(
            2,
            "log-only",
            "diagnostic",
            "loop_run",
            "loop-1",
            json!({"message": "runtime note"}),
        ),
    ];

    let query = ExecutionQuery::from_events(&events).expect("query projection builds");
    let snapshot: ExecutionSurfaceSnapshot =
        query.surface_snapshot("loop-1").expect("snapshot exists");
    assert_eq!(snapshot.events.len(), 2);
    assert_eq!(snapshot.events[1].surface, ExecutionEventSurface::LogOnly);
}

#[test]
fn does_not_attach_an_unbound_other_aggregate_with_a_colliding_id() {
    let events = vec![
        event(
            1,
            "loop-started",
            "loop_started",
            "loop_run",
            "loop-1",
            json!({"goal_id": "goal-1", "task_run_id": "task-run-1"}),
        ),
        event(
            2,
            "task-collision",
            "task_updated",
            "task",
            "loop-1",
            json!({"message": "same identifier, different aggregate"}),
        ),
    ];

    let query = ExecutionQuery::from_events(&events).expect("query projection builds");
    let snapshot = query.surface_snapshot("loop-1").expect("snapshot exists");
    assert_eq!(snapshot.events.len(), 1);
}

#[test]
fn pages_metadata_only_events_from_the_detached_snapshot() {
    let events = vec![
        event(
            1,
            "loop-started",
            "loop_started",
            "loop_run",
            "loop-1",
            json!({"goal_id": "goal-1", "task_run_id": "task-run-1"}),
        ),
        event(
            2,
            "step-started",
            "step_started",
            "loop_step",
            "step-1",
            json!({"loop_run_id": "loop-1", "step_no": 1, "phase": "observe"}),
        ),
        event(
            3,
            "model-started",
            "model_call_started",
            "model_call",
            "model-call-1",
            json!({"loop_run_id": "loop-1", "step_id": "step-1"}),
        ),
        event(
            4,
            "model-completed",
            "model_call_completed",
            "model_call",
            "model-call-1",
            json!({"loop_run_id": "loop-1", "step_id": "step-1"}),
        ),
        event(
            5,
            "step-completed",
            "step_completed",
            "loop_step",
            "step-1",
            json!({"loop_run_id": "loop-1", "summary": "safe summary"}),
        ),
        event(
            6,
            "loop-completed",
            "loop_completed",
            "loop_run",
            "loop-1",
            json!({"status": "completed"}),
        ),
    ];

    let query = ExecutionQuery::from_events(&events).expect("query projection builds");
    let page = query
        .events_page("loop-1", 1, 2)
        .expect("execution page exists");
    assert_eq!(page.loop_run_id, "loop-1");
    assert_eq!(page.offset, 1);
    assert_eq!(page.limit, 2);
    assert_eq!(page.total, 6);
    assert!(page.has_more);
    assert_eq!(page.events.len(), 2);
    assert_eq!(page.events[0].event_id, "step-started");
    assert_eq!(page.events[1].event_id, "model-started");
    assert!(!serde_json::to_string(&page)
        .unwrap()
        .contains("safe summary"));

    let final_page = query
        .events_page("loop-1", 5, 2)
        .expect("execution page exists");
    assert_eq!(final_page.events.len(), 1);
    assert!(!final_page.has_more);
    assert!(query.events_page("missing", 0, 10).is_none());
}
