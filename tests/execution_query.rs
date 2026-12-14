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
            ("plan_execution_completed", json!({"plan_id":"plan","plan_revision":1,"goal_revision":1,"to_stage":"completed","verification_sequence":8})),
            ("loop_completed", json!({"status":"completed"})),
        ].into_iter().enumerate().map(|(index,(kind,payload))| {
            let mut row = event(index as u64 + 1, kind, kind, "loop_run", "loop", payload);
            row.task_run_id = Some("task".into());
            row.loop_run_id = Some("loop".into());
            row.goal_id = Some("goal".into());
            if kind == "policy_decision" {
                row.step_id = Some(if index == 3 { "step-1" } else { "step-1:verification" }.into());
            }
            row
        }).collect()
    }

    fn seed(config: &RuntimeConfig, events: &[EventEnvelope]) {
        seed_with_intent(config, events, Some(format!("sha256:{}", "b".repeat(64))));
    }

    fn seed_with_intent(config: &RuntimeConfig, events: &[EventEnvelope], intent: Option<String>) {
        for row in events {
            append_jsonl(config.events_path(), row).unwrap();
        }
        for (tool, step) in [
            ("edit_markdown", "step-1"),
            ("markdown_link_check", "step-1:verification"),
        ] {
            for status in ["started", "completed"] {
                let row = json!({
                    "project_id":"project-1","goal_id":"goal","loop_run_id":"loop","task_run_id":"task",
                    "tool_call_id":step,"step_id":step,"tool_id":tool,"side_effect_class":"local",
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
                        "tool_id":tool,"class":"local","status":status,"summary":"private-body","created_at":"time"
                    })).unwrap();
                }
            }
        }
        for (phase, after, recovery) in [
            (
                "before-write",
                "pending".to_owned(),
                "local_workspace_restore_or_escalate",
            ),
            (
                "after-write",
                format!("sha256:{}", "b".repeat(64)),
                "verified_local_workspace_restore_or_escalate",
            ),
        ] {
            append_jsonl(config.checkpoints_path(), &json!({
                "checkpoint_id":format!("step-1:checkpoint:{phase}"),"loop_run_id":"loop","goal_id":"goal",
                "step_id":"step-1","files":["/private-path/README.md"],"created_at":"time",
                "diff_boundary":format!("before=sha256:{};after={after}", "a".repeat(64)),
                "expected_after_hash": if phase == "before-write" { intent.as_ref() } else { None },
                "recoverability":recovery,"side_effect_refs":["step-1:side-effect"]
            })).unwrap();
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
                2 => events[9].payload["verification_sequence"] = json!(7),
                3 => {
                    events.remove(9);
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
        events[10].event_type = "loop_failed".into();
        append_jsonl(c.events_path(), &events[10]).unwrap();
        let result = provider_markdown_summary(&c, "loop", "task")
            .unwrap()
            .unwrap();
        assert_eq!(result.status, MarkdownResultStatus::Failed);
        append_jsonl(c.traces_path(), &json!("private-body")).unwrap();
        let error = provider_markdown_summary(&c, "loop", "task").unwrap_err();
        assert_eq!(error, MarkdownSummaryError::UnreadableEvidence);
        assert!(!error.to_string().contains("private"));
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
