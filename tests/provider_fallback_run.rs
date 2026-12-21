use serde_json::{json, Value};
use std::{cell::RefCell, collections::HashSet, rc::Rc, time::Duration};
use steerbox::anthropic_adapter::{AnthropicHeaders, AnthropicTransport, AnthropicTransportError};
use steerbox::domain::{
    AttemptReason, AttemptStatus, EventEnvelope, LoopBudget, LoopStatus, TaskRun, TaskRunStatus,
};
use steerbox::event_log::EventLog;
use steerbox::loop_controller::LoopControllerError;
use steerbox::model_adapter::ModelDecision;
use steerbox::model_call_store::ModelCallStore;
use steerbox::model_contracts::{ModelCallFailureRecord, ModelCallRecord};
use steerbox::provider_adapter::{ProviderTransport, TransportError, TransportResponse};
use steerbox::provider_runner::{ForegroundProviderRun, ProviderRunError, ProviderRunRequest};
use steerbox::reported_token_budget::ReportedTokenBudgetError;
use steerbox::runtime_config::RuntimeConfig;
use steerbox::state_store::StateStore;
use steerbox::stream_reporter::StreamReporter;
use steerbox::user_command_inbox::{CommandKind, CommandStatus, UserCommand, UserCommandInbox};

type SendOrder = Rc<RefCell<Vec<&'static str>>>;
const OBSERVATION: &str = "Synthetic observation for all three candidates";

struct OpenAiFixture(SendOrder, Option<(UserCommandInbox, UserCommand)>);

impl ProviderTransport for OpenAiFixture {
    fn send(
        &self,
        endpoint: &str,
        auth_ref: Option<&str>,
        body: &str,
        _: Duration,
        streaming: bool,
    ) -> Result<TransportResponse, TransportError> {
        assert!(!streaming);
        let payload: Value = serde_json::from_str(body).unwrap();
        assert!(body.contains(OBSERVATION));
        match endpoint {
            "https://chat.example.test/v1/chat/completions" => {
                assert_eq!(auth_ref, Some("secret-ref:fixture-chat"));
                assert_eq!(payload["model"], "wire-chat");
                assert_eq!(payload["messages"][0]["role"], "system");
                assert!(payload.get("input").is_none());
                self.0.borrow_mut().push("chat");
                if let Some((inbox, command)) = &self.1 {
                    let entry = inbox.submit(command.clone()).unwrap();
                    assert_eq!(entry.status, CommandStatus::Pending);
                }
            }
            "https://responses.example.test/v1/responses" => {
                assert_eq!(auth_ref, Some("secret-ref:fixture-responses"));
                assert_eq!(payload["model"], "wire-responses");
                assert_eq!(payload["input"][0]["role"], "system");
                assert!(payload.get("messages").is_none());
                self.0.borrow_mut().push("responses");
            }
            other => panic!("unexpected OpenAI-compatible fixture URL {other}"),
        }
        Ok(TransportResponse::body(503, "{}"))
    }
}

struct AnthropicFixture(SendOrder);

impl AnthropicTransport for AnthropicFixture {
    fn send(
        &self,
        endpoint: &str,
        headers: &AnthropicHeaders,
        body: &str,
        _: Duration,
        streaming: bool,
    ) -> Result<TransportResponse, AnthropicTransportError> {
        assert_eq!(endpoint, "https://anthropic.example.test/v1/messages");
        assert_eq!(
            headers.api_key_ref.as_deref(),
            Some("secret-ref:fixture-anthropic")
        );
        assert!(!streaming);
        let payload: Value = serde_json::from_str(body).unwrap();
        assert_eq!(payload["model"], "wire-anthropic");
        assert!(payload.get("system").is_some());
        assert_eq!(payload["messages"][0]["role"], "user");
        assert!(body.contains(OBSERVATION));
        self.0.borrow_mut().push("anthropic");

        let text = json!({"decision": "complete_loop", "summary": "Synthetic completion"});
        Ok(TransportResponse::body(
            200,
            json!({
                "id": "fixture-message", "type": "message", "role": "assistant",
                "model": "wire-anthropic",
                "content": [{"type": "text", "text": text.to_string()}],
                "stop_reason": "end_turn", "usage": {"input_tokens": 3, "output_tokens": 2}
            })
            .to_string(),
        ))
    }
}

fn routed_fixture() -> (RuntimeConfig, ProviderRunRequest) {
    let profiles: Vec<_> = [
        ("anthropic", "anthropic-messages"),
        ("chat", "openai-compatible-chat"),
        ("responses", "openai-responses"),
    ]
    .into_iter()
    .map(|(id, protocol)| {
        json!({
            "model_id": id, "provider": format!("relay-{id}"),
            "wire_model": format!("wire-{id}"),
            "endpoint_protocol": protocol, "endpoint": format!("https://{id}.example.test/v1"),
            "auth_ref": format!("secret-ref:fixture-{id}"), "capabilities": ["text"]
        })
    })
    .collect();
    let config = RuntimeConfig::from_json_str(
        &json!({
            "schema_version": 1, "project_ref": "fallback-fixture",
            "data_root": "/temp/steerbox/fallback-fixture", "model_profiles": profiles
        })
        .to_string(),
    )
    .unwrap();
    let request = ProviderRunRequest {
        project_id: "fallback-fixture".into(),
        goal_id: "fixture-goal".into(),
        loop_run_id: "fixture-loop".into(),
        task_run_id: "fixture-task".into(),
        model_id: "chat".into(),
        objective: "Inspect the supplied synthetic observation".into(),
        observation: OBSERVATION.into(),
    };
    (config, request)
}

fn shared_budget(n: u32, used: u32) -> LoopBudget {
    let mut budget = LoopBudget::new(n, 0, n, n, 0, n, n, n);
    budget.steps_used = used;
    budget.model_calls_used = used;
    budget.attempts_used = used;
    budget
}

fn replay_fallback(
    events: &[EventEnvelope],
    n: u32,
    sends: usize,
    status: LoopStatus,
    limit: Option<u64>,
) -> TaskRun {
    let mut ids = HashSet::new();
    for event in events {
        assert!(ids.insert(&event.event_id), "duplicate {}", event.event_id);
    }
    let kinds: Vec<_> = events.iter().map(|e| e.event_type.as_str()).collect();
    assert_eq!(
        kinds[..3],
        ["task_run_started", "attempt_started", "loop_started"]
    );
    let count = |kind: &str| kinds.iter().filter(|&&k| k == kind).count();
    assert_eq!(count("attempt_started"), sends);
    assert_eq!(count("model_route_fallback"), sends - 1);
    assert_eq!(count("task_run_model_step_consumed"), sends);
    assert_eq!(count("step_started"), sends);
    assert_eq!(count("model_call_started"), sends);
    assert_eq!(count("task_run_model_settled"), limit.map_or(0, |_| sends));

    let state = StateStore::rebuild(events).unwrap();
    assert_eq!(state.loop_run("fixture-loop").unwrap().status, status);
    assert_eq!(state.task_runs().count(), 1);
    let run = state.task_run("fixture-task").unwrap();
    assert_eq!(run.budget, shared_budget(n, sends.try_into().unwrap()));
    assert_eq!(run.reported_token_budget().map(|b| b.limit()), limit);
    assert_eq!(run.attempts.len(), sends);
    assert_eq!(run.attempts[0].reason, AttemptReason::Initial);
    assert_eq!(run.attempts[0].parent_attempt_id, None);
    let current = run.attempts.last().unwrap();
    assert_eq!(run.current_attempt_id.as_ref(), Some(&current.attempt_id));
    let (task, attempt, terminal) = match status {
        LoopStatus::Completed => (
            TaskRunStatus::Succeeded,
            AttemptStatus::Succeeded,
            Some("task_run_succeeded"),
        ),
        LoopStatus::Failed => (
            TaskRunStatus::Failed,
            AttemptStatus::Failed,
            Some("task_run_failed"),
        ),
        LoopStatus::Cancelled => (
            TaskRunStatus::Cancelled,
            AttemptStatus::Cancelled,
            Some("task_run_cancelled"),
        ),
        LoopStatus::Paused => (TaskRunStatus::Running, AttemptStatus::Running, None),
        LoopStatus::Running => panic!("expected a stop boundary"),
    };
    assert_eq!(run.status, task);
    assert_eq!(current.status, attempt);
    let boundary = match status {
        LoopStatus::Completed => "loop_completed",
        LoopStatus::Failed => "loop_failed",
        LoopStatus::Cancelled => "loop_cancelled",
        LoopStatus::Paused => "loop_paused",
        LoopStatus::Running => unreachable!(),
    };
    assert_eq!(count(boundary), 1);
    let stop = kinds.iter().position(|&kind| kind == boundary).unwrap();
    assert_eq!(events[stop].attempt_id.as_ref(), Some(&current.attempt_id));
    if status == LoopStatus::Failed {
        assert!(current.evidence_refs.contains(&events[stop].event_id));
    }
    assert_eq!(
        count("task_run_succeeded") + count("task_run_failed") + count("task_run_cancelled"),
        usize::from(terminal.is_some())
    );
    assert_eq!(
        count("attempt_finished"),
        sends - usize::from(terminal.is_none())
    );
    if let Some(kind) = terminal {
        assert!(stop < kinds.len() - 2);
        assert_eq!(kinds[kinds.len() - 2..], ["attempt_finished", kind]);
        assert_eq!(run.evidence_refs, current.evidence_refs);
    } else {
        assert!(run.finished_at.is_none());
        assert!(current.finished_at.is_none());
    }

    for (index, pair) in run.attempts.windows(2).enumerate() {
        let (parent, child) = (&pair[0], &pair[1]);
        assert_eq!(parent.status, AttemptStatus::Failed);
        assert_eq!(parent.verification_status, "model_retryable_failure");
        assert_eq!(child.reason, AttemptReason::Fallback);
        assert_eq!(child.parent_attempt_id.as_ref(), Some(&parent.attempt_id));
        let finish = events
            .iter()
            .position(|e| {
                e.event_type == "attempt_finished"
                    && e.attempt_id.as_ref() == Some(&parent.attempt_id)
            })
            .unwrap();
        let prefix = StateStore::rebuild(&events[..=finish]).unwrap();
        let pending = prefix.task_run("fixture-task").unwrap();
        assert_eq!(pending.status, TaskRunStatus::Running);
        assert_eq!(pending.attempts, run.attempts[..=index]);
        assert_eq!(pending.budget, shared_budget(n, parent.attempt_no));
        assert!(events[finish + 1..].iter().any(|e| {
            e.event_type == "attempt_started" && e.attempt_id.as_ref() == Some(&child.attempt_id)
        }));
    }
    run.clone()
}

fn assert_call_history(
    events: &[EventEnvelope],
    run: &TaskRun,
    failures: &[ModelCallFailureRecord],
    successes: &[ModelCallRecord],
) {
    assert_eq!(failures.len() + successes.len(), run.attempts.len());
    let mut calls = HashSet::new();
    let mut routes = HashSet::new();
    let mut packs = HashSet::new();
    let mut history = events.iter().filter(|e| {
        matches!(
            e.event_type.as_str(),
            "attempt_started"
                | "model_route_fallback"
                | "task_run_model_step_consumed"
                | "step_started"
                | "model_call_started"
                | "model_call_failed"
                | "model_call_completed"
                | "task_run_model_settled"
                | "attempt_finished"
        )
    });
    for (i, attempt) in run.attempts.iter().enumerate() {
        let (id, model, route, pack, result) = if let Some(r) = failures.get(i) {
            assert_eq!(r.task_run_id, run.task_run_id);
            assert_eq!(r.failure_stage, "provider_invocation");
            assert_eq!(r.failure_class, "upstream");
            (
                &r.model_call_id,
                &r.model_id,
                &r.route_decision_id,
                &r.resolved_prompt_pack_id,
                "model_call_failed",
            )
        } else {
            let r = &successes[i - failures.len()];
            assert_eq!(r.task_run_id, run.task_run_id);
            (
                &r.model_call_id,
                &r.model_id,
                &r.route_decision_id,
                &r.resolved_prompt_pack_id,
                "model_call_completed",
            )
        };
        assert!(calls.insert(id));
        assert!(routes.insert(route));
        assert!(packs.insert(pack));
        assert_eq!(attempt.route_decision_id.as_ref(), Some(route));
        assert_eq!(attempt.resolved_prompt_pack_id.as_ref(), Some(pack));
        let mut next = |kind: &str| {
            let event = history.next().expect("missing attempt event");
            assert_eq!(event.event_type, kind);
            assert_eq!(event.task_run_id.as_ref(), Some(&run.task_run_id));
            assert_eq!(event.attempt_id.as_ref(), Some(&attempt.attempt_id));
            event
        };
        let start = next("attempt_started");
        assert_eq!(start.payload["route_decision_id"], route.as_str());
        assert_eq!(start.payload["resolved_prompt_pack_id"], pack.as_str());
        if i > 0 {
            let previous = &failures[i - 1];
            let hop = next("model_route_fallback");
            assert_eq!(hop.payload["attempt_no"], attempt.attempt_no);
            assert_eq!(
                hop.payload["parent_attempt_id"],
                run.attempts[i - 1].attempt_id
            );
            assert_eq!(
                hop.payload["from_route_decision_id"],
                previous.route_decision_id
            );
            assert_eq!(hop.payload["to_route_decision_id"], route.as_str());
            assert_eq!(hop.payload["from_model"], previous.model_id);
            assert_eq!(hop.payload["to_model"], model.as_str());
            assert_eq!(hop.payload["error_class"], previous.failure_class);
        }
        let charge = next("task_run_model_step_consumed");
        assert_eq!(charge.payload["model_call_id"], id.as_str());
        next("step_started");
        let call = next("model_call_started");
        assert_eq!(call.payload["model_call_id"], id.as_str());
        assert_eq!(call.payload["model_id"], model.as_str());
        assert_eq!(call.payload["route_decision_id"], route.as_str());
        assert_eq!(call.payload["resolved_prompt_pack_id"], pack.as_str());
        let outcome = next(result);
        assert_eq!(outcome.payload["model_call_id"], id.as_str());
        assert_eq!(outcome.payload["route_decision_id"], route.as_str());
        for owner in &run.attempts {
            assert_eq!(
                owner.evidence_refs.contains(&outcome.event_id),
                owner.attempt_id == attempt.attempt_id
            );
        }
        if run.reported_token_budget().is_some() {
            let settlement = next("task_run_model_settled");
            assert_eq!(settlement.payload["model_call_id"], id.as_str());
        }
        if attempt.status.is_terminal() {
            next("attempt_finished");
        }
    }
    assert!(history.next().is_none());
}

#[test]
fn routed_foreground_falls_back_from_chat_to_responses_to_anthropic() {
    let directory = tempfile::tempdir().unwrap();
    let (config, request) = routed_fixture();
    let event_path = directory.path().join("events.jsonl");
    let events = EventLog::open(&event_path).unwrap();
    let calls = ModelCallStore::open(directory.path().join("model-calls.jsonl")).unwrap();
    let order = SendOrder::default();
    let outcome = ForegroundProviderRun::prepare_routed(
        &config,
        request,
        vec!["responses".into(), "anthropic".into()],
        120_000u64,
    )
    .unwrap()
    .run_with_transports(
        OpenAiFixture(order.clone(), None),
        AnthropicFixture(order.clone()),
        events,
        calls.clone(),
        StreamReporter::new(Vec::new()),
    )
    .unwrap();

    assert_eq!(*order.borrow(), ["chat", "responses", "anthropic"]);
    assert_eq!(outcome.decision, ModelDecision::CompleteLoop);
    assert_eq!(outcome.loop_status, LoopStatus::Completed);
    let failures = calls.read_failures().unwrap();
    let successes = calls.read_all().unwrap();
    assert_eq!(failures.len(), 2);
    assert_eq!(failures[0].model_id, "chat");
    assert_eq!(failures[1].model_id, "responses");
    assert_eq!(successes.len(), 1);
    assert_eq!(successes[0].model_id, "anthropic");
    assert_eq!(successes[0].provider_id, "relay-anthropic");
    assert_eq!(successes[0].input_tokens, Some(3));
    assert_eq!(successes[0].output_tokens, Some(2));

    let events = EventLog::open(&event_path).unwrap().read_all().unwrap();
    let run = replay_fallback(&events, 3, 3, LoopStatus::Completed, None);
    assert_eq!(run.verification_status, "not_run");
    assert_call_history(&events, &run, &failures, &successes);
    let hops: Vec<_> = events
        .iter()
        .filter(|event| event.event_type == "model_route_fallback")
        .collect();
    assert_eq!(hops.len(), 2);
    assert_eq!(hops[0].payload["from_model"], "chat");
    assert_eq!(hops[0].payload["to_model"], "responses");
    assert_eq!(hops[1].payload["from_model"], "responses");
    assert_eq!(hops[1].payload["to_model"], "anthropic");
    assert!(hops
        .iter()
        .all(|event| event.task_run_id.as_deref() == Some("fixture-task")));
    assert!(hops[0].attempt_id.is_some());
    assert_eq!(
        hops[1].payload["parent_attempt_id"].as_str(),
        hops[0].attempt_id.as_deref()
    );
    assert!(events
        .iter()
        .any(|event| event.event_type == "loop_completed"));
}

#[test]
fn primary_timeout_is_retryable_before_the_authorized_fallback() {
    struct Timeout(SendOrder);

    impl ProviderTransport for Timeout {
        fn send(
            &self,
            endpoint: &str,
            _: Option<&str>,
            body: &str,
            _: Duration,
            _: bool,
        ) -> Result<TransportResponse, TransportError> {
            assert_eq!(endpoint, "https://chat.example.test/v1/chat/completions");
            let payload: Value = serde_json::from_str(body).unwrap();
            assert_eq!(payload["model"], "wire-chat");
            self.0.borrow_mut().push("chat");
            Err(TransportError::Timeout)
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let (config, request) = routed_fixture();
    let path = directory.path().join("events.jsonl");
    let calls = ModelCallStore::open(directory.path().join("model-calls.jsonl")).unwrap();
    let order = SendOrder::default();
    let outcome =
        ForegroundProviderRun::prepare_routed(&config, request, vec!["anthropic".into()], 120_000)
            .unwrap()
            .run_with_transports(
                Timeout(order.clone()),
                AnthropicFixture(order.clone()),
                EventLog::open(&path).unwrap(),
                calls.clone(),
                StreamReporter::new(Vec::new()),
            )
            .unwrap();
    assert_eq!(*order.borrow(), ["chat", "anthropic"]);
    assert_eq!(outcome.loop_status, LoopStatus::Completed);
    let events = EventLog::open(path).unwrap().read_all().unwrap();
    let run = replay_fallback(&events, 2, 2, LoopStatus::Completed, None);
    let failures = calls.read_failures().unwrap();
    let successes = calls.read_all().unwrap();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].failure_class, "timeout");
    assert_eq!(successes.len(), 1);
    assert_eq!(successes[0].model_id, "anthropic");

    let mut assessments = events
        .iter()
        .filter(|e| e.event_type == "model_quality_assessed");
    let parent = assessments.next().unwrap();
    assert_eq!(
        parent.attempt_id.as_ref(),
        Some(&run.attempts[0].attempt_id)
    );
    assert_eq!(
        parent.payload["route_decision_id"],
        failures[0].route_decision_id
    );
    assert_eq!(
        parent.payload["measurements"]["model_call_id"],
        failures[0].model_call_id
    );
    assert_eq!(parent.payload["evidence_kind"], "provider_failure");
    assert_eq!(parent.payload["status"], "retryable");
    assert_eq!(parent.payload["signal"], "provider_timeout");
    let hop = events
        .iter()
        .find(|e| e.event_type == "model_route_fallback")
        .unwrap();
    assert!(parent.sequence_no.unwrap() < hop.sequence_no.unwrap());
    assert_eq!(hop.payload["error_class"], "timeout");
    assert_eq!(
        hop.payload["to_route_decision_id"],
        successes[0].route_decision_id
    );
    let child = assessments.next().unwrap();
    assert_eq!(child.attempt_id.as_ref(), Some(&run.attempts[1].attempt_id));
    assert_eq!(child.payload["status"], "acceptable");
    assert_eq!(child.payload["signal"], "accepted");
    assert!(assessments.next().is_none());
}

#[test]
fn interrupted_fallback_keeps_the_durable_prefix_without_sending_the_child() {
    use steerbox::event_log::EventLogError;

    // Sequence overflow is reported after append. Interrupt either hop, including
    // the interval in which a child exists but has not consumed a model call.
    for (offset, last, version) in [
        (10, "task_run_evidence", 4),
        (11, "attempt_finished", 5),
        (12, "attempt_started", 6),
        (13, "model_route_fallback", 6),
        (20, "task_run_evidence", 8),
        (21, "attempt_finished", 9),
        (22, "attempt_started", 10),
        (23, "model_route_fallback", 10),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.jsonl");
        let reader = EventLog::open(&path).unwrap();
        let mut prior =
            EventEnvelope::new("fixture", "prior", "fixture", "prior", "prior", json!({})).unwrap();
        prior.sequence_no = Some(u64::MAX - offset);
        std::fs::write(
            &path,
            format!("{}\n", serde_json::to_string(&prior).unwrap()),
        )
        .unwrap();
        let (config, request) = routed_fixture();
        let calls = ModelCallStore::open(dir.path().join("model-calls.jsonl")).unwrap();
        let order = SendOrder::default();
        let result = ForegroundProviderRun::prepare_routed(
            &config,
            request,
            vec!["responses".into(), "anthropic".into()],
            30_000,
        )
        .unwrap()
        .run_with_transports(
            OpenAiFixture(order.clone(), None),
            AnthropicFixture(order.clone()),
            EventLog::open(&path).unwrap(),
            calls.clone(),
            StreamReporter::new(Vec::new()),
        );
        let Err(ProviderRunError::Controller(error)) = result else {
            panic!("expected controller error at {offset}");
        };
        let audit = match (last, error) {
            (
                "task_run_evidence",
                LoopControllerError::ObservationAndCloseFailed {
                    original_error,
                    close_error,
                },
            ) => {
                assert!(matches!(
                    *original_error,
                    LoopControllerError::ModelAdapter(_)
                ));
                *close_error
            }
            (
                "model_route_fallback",
                LoopControllerError::StopConditionAuditFailed { audit_error, .. },
            ) => *audit_error,
            ("attempt_finished" | "attempt_started", error) => error,
            (_, error) => panic!("unexpected error at {offset}: {error}"),
        };
        assert!(matches!(
            audit,
            LoopControllerError::EventLog(EventLogError::SequenceOverflow)
        ));
        let sent = if offset < 20 { 1 } else { 2 };
        assert_eq!(*order.borrow(), ["chat", "responses"][..sent]);
        assert_eq!(calls.read_failures().unwrap().len(), sent);
        assert!(calls.read_all().unwrap().is_empty());
        let events = reader.read_all().unwrap();
        assert_eq!(events.last().unwrap().event_type, last);
        assert_eq!(events.last().unwrap().sequence_no, Some(u64::MAX));
        let state = StateStore::rebuild(&events[1..]).unwrap();
        let task = state.task_run("fixture-task").unwrap();
        assert_eq!(task.status, TaskRunStatus::Running);
        assert_eq!(task.object_version, version);
        assert_eq!(task.budget.model_calls_used as usize, sent);
        let started = matches!(last, "attempt_started" | "model_route_fallback");
        assert_eq!(task.attempts.len(), sent + usize::from(started));
        assert_eq!(
            task.attempts[sent - 1].status.is_terminal(),
            last != "task_run_evidence"
        );
    }
}

#[test]
fn exhausted_chat_and_responses_share_a_two_candidate_budget() {
    let directory = tempfile::tempdir().unwrap();
    let (config, request) = routed_fixture();
    let event_path = directory.path().join("events.jsonl");
    let calls = ModelCallStore::open(directory.path().join("model-calls.jsonl")).unwrap();
    let order = SendOrder::default();
    let result =
        ForegroundProviderRun::prepare_routed(&config, request, vec!["responses".into()], 120_000)
            .unwrap()
            .run_with_transports(
                OpenAiFixture(order.clone(), None),
                AnthropicFixture(order.clone()),
                EventLog::open(&event_path).unwrap(),
                calls.clone(),
                StreamReporter::new(Vec::new()),
            );

    assert!(result.is_err());
    assert_eq!(*order.borrow(), ["chat", "responses"]);
    assert!(calls.read_all().unwrap().is_empty());
    let failures = calls.read_failures().unwrap();
    assert_eq!(failures.len(), 2);
    assert_eq!(failures[0].model_id, "chat");
    assert_eq!(failures[1].model_id, "responses");
    let events = EventLog::open(&event_path).unwrap().read_all().unwrap();
    let run = replay_fallback(&events, 2, 2, LoopStatus::Failed, None);
    assert_eq!(run.verification_status, "model_step_failed");
    assert_call_history(&events, &run, &failures, &[]);
}

#[test]
fn queued_cancel_blocks_cross_protocol_fallback() {
    assert_queued_command(CommandKind::Cancel, "cancel", LoopStatus::Cancelled);
}

#[test]
fn queued_pause_blocks_cross_protocol_fallback() {
    assert_queued_command(CommandKind::Pause, "pause", LoopStatus::Paused);
}

fn assert_queued_command(kind: CommandKind, id: &str, status: LoopStatus) {
    std::fs::create_dir_all("/temp/steerbox").unwrap();
    let directory = tempfile::Builder::new()
        .prefix("fallback-command-")
        .tempdir_in("/temp/steerbox")
        .unwrap();
    let project = directory.path().file_name().unwrap().to_str().unwrap();
    let (mut config, mut request) = routed_fixture();
    config.project_ref = project.into();
    config.data_root = directory.path().to_owned();
    config.write_json(config.config_path()).unwrap();
    request.project_id = project.into();
    let command = UserCommand::new(
        id,
        "fixture-user",
        project,
        &request.goal_id,
        &request.task_run_id,
        &request.loop_run_id,
        kind,
        id,
        json!({}),
    )
    .unwrap();
    let inbox = UserCommandInbox::open(config.commands_path());
    let order = SendOrder::default();
    let result = ForegroundProviderRun::prepare_routed(
        &config,
        request,
        vec!["responses".into(), "anthropic".into()],
        120_000,
    )
    .unwrap()
    .run_with_transports(
        OpenAiFixture(order.clone(), Some((inbox, command))),
        AnthropicFixture(order.clone()),
        EventLog::open(config.events_path()).unwrap(),
        ModelCallStore::open(config.model_calls_path()).unwrap(),
        StreamReporter::new(Vec::new()),
    );

    assert_eq!(*order.borrow(), ["chat"]);
    match kind {
        CommandKind::Cancel => assert!(
            matches!(result, Err(ProviderRunError::Cancelled)),
            "{result:?}"
        ),
        CommandKind::Pause => assert!(
            matches!(
                result,
                Err(ProviderRunError::Controller(LoopControllerError::Paused))
            ),
            "{result:?}"
        ),
        _ => unreachable!(),
    }
    let inbox = UserCommandInbox::open(config.commands_path());
    assert_eq!(inbox.latest(id).unwrap().status, CommandStatus::Applied);
    let events = EventLog::open(config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    let count = |kind: &str| events.iter().filter(|e| e.event_type == kind).count();
    assert_eq!(count("user_command_applied"), 1);
    assert_eq!(
        count("loop_cancelled"),
        usize::from(kind == CommandKind::Cancel)
    );
    assert_eq!(
        count("loop_paused"),
        usize::from(kind == CommandKind::Pause)
    );
    assert_eq!(count("loop_completed"), 0);
    assert_eq!(count("loop_failed"), 0);
    assert_eq!(count("model_call_started"), 1);
    assert_eq!(count("model_call_failed"), 1);
    assert_eq!(count("model_call_completed"), 0);
    let run = replay_fallback(&events, 3, 1, status, None);

    let calls = ModelCallStore::open(config.model_calls_path()).unwrap();
    assert!(calls.read_all().unwrap().is_empty());
    let failures = calls.read_failures().unwrap();
    assert_eq!(failures.len(), 1);
    assert_call_history(&events, &run, &failures, &[]);
    let failure = &failures[0];
    assert_eq!(failure.task_run_id, "fixture-task");
    assert_eq!(failure.model_id, "chat");
    assert_eq!(failure.provider_id, "relay-chat");
    assert_eq!(failure.failure_stage, "provider_invocation");
    assert_eq!(failure.failure_class, "upstream");
    assert_eq!((failure.input_tokens, failure.output_tokens), (None, None));
    let failed = events
        .iter()
        .find(|e| e.event_type == "model_call_failed")
        .unwrap();
    assert_eq!(failed.payload["model_call_id"], failure.model_call_id);

    if kind == CommandKind::Pause {
        return;
    }
    // The 503 has no usage. Reconcile the failed call against a separate synthetic charge.
    let bill = json!({
        "schema_version": 1, "bill_line_id": "fixture-charge",
        "task_run_id": "fixture-task", "model_call_id": failure.model_call_id,
        "identity": {"provider_id": "relay-chat", "model_id": "chat", "endpoint_id": failure.endpoint_id},
        "amount_usd_nanos": 37
    });
    let path = directory.path().join("bills.jsonl");
    std::fs::write(&path, format!("{bill}\n")).unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_steerbox"))
        .env_clear()
        .args(["model-call", "usage"])
        .arg(config.config_path())
        .args(["--by-task", "--reconcile", "--bills"])
        .arg(path)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let rows: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["task_run_id"], "fixture-task");
    assert_eq!(rows[0]["usage"]["failed_calls"], 1);
    assert_eq!(rows[0]["billing"]["billed_calls"], 1);
    assert_eq!(rows[0]["billing"]["complete_usd_nanos"], 37);
}

#[test]
fn strict_reported_token_limit_blocks_both_fallbacks_after_unknown_primary_usage() {
    let directory = tempfile::tempdir().unwrap();
    let (mut config, request) = routed_fixture();
    config.reported_token_limit = Some(1000);
    let event_path = directory.path().join("events.jsonl");
    let calls = ModelCallStore::open(directory.path().join("model-calls.jsonl")).unwrap();
    let order = SendOrder::default();
    let result = ForegroundProviderRun::prepare_routed(
        &config,
        request,
        vec!["responses".into(), "anthropic".into()],
        120_000,
    )
    .unwrap()
    .run_with_transports(
        OpenAiFixture(order.clone(), None),
        AnthropicFixture(order.clone()),
        EventLog::open(&event_path).unwrap(),
        calls.clone(),
        StreamReporter::new(Vec::new()),
    );

    assert_eq!(*order.borrow(), ["chat"]);
    assert!(matches!(
        result,
        Err(ProviderRunError::Controller(
            LoopControllerError::ReportedTokenBudget(ReportedTokenBudgetError::UnknownUsage)
        ))
    ));
    assert!(calls.read_all().unwrap().is_empty());
    let failures = calls.read_failures().unwrap();
    assert_eq!(failures.len(), 1);
    let failure = &failures[0];
    assert_eq!(failure.model_id, "chat");
    assert_eq!(failure.provider_id, "relay-chat");
    assert_eq!(failure.failure_stage, "provider_invocation");
    assert_eq!(failure.failure_class, "upstream");
    assert_eq!(failure.input_tokens, None);
    assert_eq!(failure.output_tokens, None);

    let events = EventLog::open(&event_path).unwrap().read_all().unwrap();
    let count = |kind: &str| events.iter().filter(|e| e.event_type == kind).count();
    assert_eq!(count("model_call_started"), 1);
    assert_eq!(count("model_call_failed"), 1);
    assert_eq!(count("model_route_fallback"), 0);
    assert_eq!(count("loop_completed"), 0);
    assert_eq!(count("loop_failed"), 1);
    let run = replay_fallback(&events, 3, 1, LoopStatus::Failed, Some(1000));
    assert_call_history(&events, &run, &failures, &[]);
    let budget = run.reported_token_budget().unwrap();
    assert_eq!(budget.records().len(), 1);
    let usage = &budget.records()[0];
    assert_eq!(usage.model_call_id(), failure.model_call_id);
    assert_eq!(usage.input_tokens(), failure.input_tokens);
    assert_eq!(usage.output_tokens(), failure.output_tokens);
    assert_eq!(
        budget.blocked(),
        Some(ReportedTokenBudgetError::UnknownUsage)
    );
    assert_eq!(
        budget.check_send("another-call"),
        Err(ReportedTokenBudgetError::UnknownUsage)
    );
}
