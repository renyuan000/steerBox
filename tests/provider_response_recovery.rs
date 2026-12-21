use serde_json::json;
use std::cell::RefCell;
use std::collections::{HashSet, VecDeque};
use std::rc::Rc;
use std::time::Duration;
use steerbox::domain::{
    AttemptReason, AttemptStatus, EventEnvelope, LoopBudget, LoopStatus, TaskRun, TaskRunStatus,
};
use steerbox::event_log::EventLog;
use steerbox::loop_controller::LoopControllerError;
use steerbox::model_adapter::ModelDecision;
use steerbox::model_call_store::ModelCallStore;
use steerbox::provider_adapter::{ProviderTransport, TransportError, TransportResponse};
use steerbox::provider_runner::{ForegroundProviderRun, ProviderRunRequest};
use steerbox::reported_token_budget::ReportedTokenBudgetError;
use steerbox::runtime_config::RuntimeConfig;
use steerbox::state_store::StateStore;
use steerbox::stream_reporter::StreamReporter;
use steerbox::user_command_inbox::{CommandKind, CommandStatus, UserCommand, UserCommandInbox};

struct Reply(String);

impl steerbox::anthropic_adapter::AnthropicTransport for Sequence {
    fn send(
        &self,
        endpoint: &str,
        _: &steerbox::anthropic_adapter::AnthropicHeaders,
        body: &str,
        timeout: Duration,
        streaming: bool,
    ) -> Result<TransportResponse, steerbox::anthropic_adapter::AnthropicTransportError> {
        ProviderTransport::send(self, endpoint, None, body, timeout, streaming).map_err(|error| {
            match error {
                TransportError::Timeout => {
                    steerbox::anthropic_adapter::AnthropicTransportError::Timeout
                }
                TransportError::ResponseTooLarge => {
                    steerbox::anthropic_adapter::AnthropicTransportError::ResponseTooLarge
                }
                TransportError::InvalidResponse => {
                    steerbox::anthropic_adapter::AnthropicTransportError::InvalidResponse
                }
                TransportError::Redirect => {
                    steerbox::anthropic_adapter::AnthropicTransportError::Redirect
                }
                TransportError::Other => {
                    steerbox::anthropic_adapter::AnthropicTransportError::Other
                }
                TransportError::UnsafeResponse => {
                    steerbox::anthropic_adapter::AnthropicTransportError::UnsafeResponse
                }
                _ => steerbox::anthropic_adapter::AnthropicTransportError::Network,
            }
        })
    }
}

impl ProviderTransport for Reply {
    fn send(
        &self,
        _: &str,
        _: Option<&str>,
        _: &str,
        _: Duration,
        _: bool,
    ) -> Result<TransportResponse, TransportError> {
        Ok(TransportResponse::body(200, self.0.clone()))
    }
}

fn config() -> RuntimeConfig {
    RuntimeConfig::from_json_str(&json!({"schema_version":1,"project_ref":"recovery-fixture",
        "data_root":"/temp/steerbox/recovery-fixture","model_profiles":[{
        "model_id":"fixture-model","provider":"relay","endpoint":"https://example.test/v1",
        "endpoint_protocol":"openai-compatible-chat","auth_ref":"env:SYNTHETIC","capabilities":["text"]}]}).to_string()).unwrap()
}

fn request() -> ProviderRunRequest {
    ProviderRunRequest {
        project_id: "project".into(),
        goal_id: "goal".into(),
        loop_run_id: "loop".into(),
        task_run_id: "task".into(),
        model_id: "fixture-model".into(),
        objective: "Review observation only".into(),
        observation: "synthetic observation".into(),
    }
}

fn chat(reason: Option<&str>, content: &str) -> String {
    json!({"id":"reply-id","model":"fixture-model","choices":[{"message":{"content":content},
        "finish_reason":reason}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}).to_string()
}

#[test]
fn valid_json_cannot_override_truncated_or_unconfirmed_generation() {
    for reason in [
        Some("length"),
        None,
        Some("content_filter"),
        Some("unknown-terminal"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let calls = ModelCallStore::open(dir.path().join("calls.jsonl")).unwrap();
        let event_path = dir.path().join("events.jsonl");
        let result = ForegroundProviderRun::prepare(&config(), request())
            .unwrap()
            .run_with_transport(
                Reply(chat(
                    reason,
                    r#"{"decision":"complete_loop","summary":"synthetic complete"}"#,
                )),
                EventLog::open(&event_path).unwrap(),
                calls.clone(),
                StreamReporter::new(Vec::new()),
            );
        assert!(
            result.is_err(),
            "unconfirmed generation must not succeed: {reason:?}"
        );
        assert!(calls.read_all().unwrap().is_empty());
        assert_eq!(calls.read_failures().unwrap().len(), 1);
        assert!(!EventLog::open(&event_path)
            .unwrap()
            .read_all()
            .unwrap()
            .iter()
            .any(|event| event.event_type == "loop_completed"));
    }
}

#[derive(Clone)]
struct Sequence {
    replies: Rc<RefCell<VecDeque<Result<TransportResponse, TransportError>>>>,
    requests: Rc<RefCell<Vec<String>>>,
    on_first_response: Option<Rc<dyn Fn()>>,
}

impl ProviderTransport for Sequence {
    fn send(
        &self,
        _: &str,
        _: Option<&str>,
        body: &str,
        timeout: Duration,
        streaming: bool,
    ) -> Result<TransportResponse, TransportError> {
        assert!(!streaming);
        assert!(timeout <= Duration::from_secs(30));
        self.requests.borrow_mut().push(body.into());
        if self.requests.borrow().len() == 1 {
            if let Some(hook) = &self.on_first_response {
                hook();
            }
        }
        self.replies
            .borrow_mut()
            .pop_front()
            .expect("no hidden extra calls")
    }
}

fn sequence(replies: Vec<Result<TransportResponse, TransportError>>) -> Sequence {
    Sequence {
        replies: Rc::new(RefCell::new(replies.into())),
        requests: Rc::new(RefCell::new(Vec::new())),
        on_first_response: None,
    }
}

fn answer(decision: &str) -> Result<TransportResponse, TransportError> {
    Ok(TransportResponse::body(
        200,
        chat(
            Some("stop"),
            &json!({"decision":decision,"summary":"fixture answer"}).to_string(),
        ),
    ))
}

fn replay_recovery(
    events: &[EventEnvelope],
    status: LoopStatus,
    sends: usize,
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
    let count = |name: &str| kinds.iter().filter(|&&k| k == name).count();
    assert_eq!(count("task_run_model_step_consumed"), sends);
    assert_eq!(count("model_call_started"), sends);
    let settlements = if limit.is_some() { sends } else { 0 };
    assert_eq!(count("task_run_model_settled"), settlements);
    let state = StateStore::rebuild(events).unwrap();
    assert_eq!(state.loop_run("loop").unwrap().status, status);
    assert_eq!(state.task_runs().count(), 1);
    let run = state.task_run("task").unwrap();
    let mut expected = LoopBudget::new(2, 0, 2, 2, 0, 1, 1, 1);
    expected.steps_used = u32::try_from(sends).unwrap();
    expected.model_calls_used = expected.steps_used;
    expected.attempts_used = expected.steps_used.max(1);
    assert_eq!(run.budget, expected);
    assert_eq!(run.attempts.len(), sends.max(1));
    assert_eq!(run.reported_token_budget().map(|b| b.limit()), limit);
    if let Some(tokens) = run.reported_token_budget() {
        assert_eq!(tokens.records().len(), sends);
    }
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
        LoopStatus::Paused | LoopStatus::Running => {
            (TaskRunStatus::Running, AttemptStatus::Running, None)
        }
    };
    assert_eq!(run.status, task);
    assert_eq!(current.status, attempt);
    assert_eq!(
        count("task_run_succeeded") + count("task_run_failed") + count("task_run_cancelled"),
        usize::from(terminal.is_some())
    );
    if let Some(kind) = terminal {
        assert_eq!(kinds[kinds.len() - 2..], ["attempt_finished", kind]);
        assert_eq!(run.evidence_refs, current.evidence_refs);
    } else {
        assert!(run.finished_at.is_none());
        assert!(current.finished_at.is_none());
    }
    for event in events.iter().filter(|e| {
        matches!(
            e.event_type.as_str(),
            "model_call_failed" | "model_call_completed" | "loop_failed"
        )
    }) {
        let owner = run.attempt(event.attempt_id.as_deref().unwrap()).unwrap();
        assert!(owner.evidence_refs.contains(&event.event_id));
    }
    run.clone()
}

fn assert_retry_history(
    events: &[EventEnvelope],
    calls: &ModelCallStore,
    status: LoopStatus,
    limit: Option<u64>,
) -> TaskRun {
    let run = replay_recovery(events, status, 2, limit);
    let parent = &run.attempts[0];
    let child = &run.attempts[1];
    assert_eq!(parent.reason, AttemptReason::Initial);
    assert_eq!(parent.status, AttemptStatus::Failed);
    assert_eq!(parent.verification_status, "provider_recovery");
    assert_eq!(child.reason, AttemptReason::Retry);
    assert_eq!(child.parent_attempt_id.as_ref(), Some(&parent.attempt_id));
    assert_ne!(parent.route_decision_id, child.route_decision_id);
    assert_ne!(
        parent.resolved_prompt_pack_id,
        child.resolved_prompt_pack_id
    );

    let first_finish = events
        .iter()
        .position(|e| e.event_type == "attempt_finished")
        .unwrap();
    let prefix = StateStore::rebuild(&events[..=first_finish]).unwrap();
    let pending = prefix.task_run("task").unwrap();
    assert_eq!(pending.status, TaskRunStatus::Running);
    assert_eq!(pending.attempts.as_slice(), std::slice::from_ref(parent));
    assert_eq!(pending.budget.steps_used, 1);
    assert_eq!(pending.budget.model_calls_used, 1);
    assert_eq!(pending.budget.attempts_used, 1);
    assert_eq!(
        pending.reported_token_budget().map(|b| b.records().len()),
        limit.map(|_| 1)
    );

    let failures = calls.read_failures().unwrap();
    let successes = calls.read_all().unwrap();
    let first = &failures[0];
    let second = match (failures.as_slice(), successes.as_slice()) {
        ([_], [r]) => (
            &r.model_call_id,
            &r.route_decision_id,
            &r.resolved_prompt_pack_id,
        ),
        ([_, r], []) => (
            &r.model_call_id,
            &r.route_decision_id,
            &r.resolved_prompt_pack_id,
        ),
        _ => panic!("expected one failure followed by exactly one retry"),
    };
    let records = [
        (
            &first.model_call_id,
            &first.route_decision_id,
            &first.resolved_prompt_pack_id,
        ),
        second,
    ];
    assert_ne!(records[0].0, records[1].0);
    for (i, (id, route, pack)) in records.into_iter().enumerate() {
        let attempt = &run.attempts[i];
        assert_eq!(attempt.route_decision_id.as_ref(), Some(route));
        assert_eq!(attempt.resolved_prompt_pack_id.as_ref(), Some(pack));
        let mut expected = vec![
            "attempt_started",
            "task_run_model_step_consumed",
            "step_started",
            "model_call_started",
        ];
        let result = if i < failures.len() {
            "model_call_failed"
        } else {
            "model_call_completed"
        };
        expected.push(result);
        if let Some(tokens) = run.reported_token_budget() {
            expected.push("task_run_model_settled");
            assert_eq!(tokens.records()[i].model_call_id(), id.as_str());
        }
        expected.push("attempt_finished");
        let mut actual = Vec::new();
        for (index, event) in events.iter().enumerate() {
            if event.attempt_id.as_ref() != Some(&attempt.attempt_id) {
                continue;
            }
            let kind = event.event_type.as_str();
            if expected.contains(&kind) {
                assert_eq!(index > first_finish, i == 1);
                actual.push(kind);
            }
            if matches!(kind, "attempt_started" | "model_call_started") {
                assert_eq!(event.payload["route_decision_id"], route.as_str());
                assert_eq!(event.payload["resolved_prompt_pack_id"], pack.as_str());
            }
            if matches!(
                kind,
                "task_run_model_step_consumed" | "model_call_started" | "task_run_model_settled"
            ) || kind == result
            {
                assert_eq!(event.payload["model_call_id"], id.as_str());
            }
        }
        assert_eq!(actual, expected);
    }
    run
}

#[test]
fn queued_cancel_prevents_observation_recovery_send() {
    assert_queued_command(CommandKind::Cancel, "cancel", LoopStatus::Cancelled);
}

#[test]
fn queued_pause_prevents_observation_recovery_send() {
    assert_queued_command(CommandKind::Pause, "pause", LoopStatus::Paused);
}

fn assert_queued_command(kind: CommandKind, id: &'static str, expected: LoopStatus) {
    use steerbox::execution_query::ExecutionQuery;
    use steerbox::provider_runner::ProviderRunError;

    for protocol in [
        "openai-compatible-chat",
        "openai-responses",
        "anthropic-messages",
    ] {
        for (recover, prestart) in [(false, true), (true, true), (true, false)] {
            if !recover && kind == CommandKind::Pause {
                continue;
            }
            let dir = tempfile::tempdir().unwrap();
            let events = dir.path().join("events.jsonl");
            let inbox = UserCommandInbox::open(dir.path().join("commands.jsonl"));
            let submit = {
                let inbox = inbox.clone();
                move || {
                    let command = UserCommand::new(
                        id,
                        "fixture-user",
                        "project",
                        "goal",
                        "task",
                        "loop",
                        kind,
                        id,
                        json!({}),
                    )
                    .unwrap();
                    inbox.submit(command).unwrap();
                }
            };
            let mut transport = sequence(vec![Ok(TransportResponse::body(503, ""))]);
            if prestart {
                submit();
            } else {
                transport.on_first_response = Some(Rc::new(submit));
            }
            let mut cfg = config();
            cfg.model_profiles[0].endpoint_protocol = protocol.into();
            let log = EventLog::open(&events).unwrap();
            let calls = ModelCallStore::open(dir.path().join("calls.jsonl")).unwrap();
            let sink = StreamReporter::new(Vec::new());
            let result = if recover {
                let prepared =
                    ForegroundProviderRun::prepare_recovering(&cfg, request(), 30_000).unwrap();
                if protocol == "anthropic-messages" {
                    prepared.run_anthropic_with_transport(transport.clone(), log, calls, sink)
                } else {
                    prepared.run_with_transport(transport.clone(), log, calls, sink)
                }
            } else {
                let prepared = ForegroundProviderRun::prepare(&cfg, request()).unwrap();
                if protocol == "anthropic-messages" {
                    prepared.run_anthropic_with_transport(transport.clone(), log, calls, sink)
                } else {
                    prepared.run_with_transport(transport.clone(), log, calls, sink)
                }
            };
            match kind {
                CommandKind::Cancel => assert!(matches!(result, Err(ProviderRunError::Cancelled))),
                CommandKind::Pause => assert!(matches!(
                    result,
                    Err(ProviderRunError::Controller(LoopControllerError::Paused))
                )),
                _ => unreachable!(),
            }
            assert_eq!(transport.requests.borrow().len(), usize::from(!prestart));
            assert_eq!(inbox.latest(id).unwrap().status, CommandStatus::Applied);
            let events = EventLog::open(&events).unwrap();
            let query = ExecutionQuery::from_event_log(&events).unwrap();
            assert_eq!(query.record("loop").unwrap().status, expected);
            let history = events.read_all().unwrap();
            assert!(!history.iter().any(|event| {
                matches!(
                    event.event_type.as_str(),
                    "model_recovery_planned" | "loop_failed" | "loop_completed"
                )
            }));
            if recover {
                let sends = usize::from(!prestart);
                replay_recovery(&history, expected, sends, None);
                assert_eq!(
                    history
                        .iter()
                        .filter(|e| e.event_type == "model_call_failed")
                        .count(),
                    sends
                );
                let applied: Vec<_> = history
                    .iter()
                    .filter(|e| e.event_type == "user_command_applied")
                    .collect();
                assert_eq!(applied.len(), 1);
                assert_eq!(applied[0].payload["command_id"], id);
            }
        }
    }
}

#[test]
fn transient_observation_recovers_with_separate_audited_calls_and_child_attempt() {
    let dir = tempfile::tempdir().unwrap();
    let calls = ModelCallStore::open(dir.path().join("calls.jsonl")).unwrap();
    let events_path = dir.path().join("events.jsonl");
    let transport = sequence(vec![Err(TransportError::Timeout), answer("complete_loop")]);
    let outcome = ForegroundProviderRun::prepare_recovering(&config(), request(), 30_000)
        .unwrap()
        .run_with_transport(
            transport.clone(),
            EventLog::open(&events_path).unwrap(),
            calls.clone(),
            StreamReporter::new(Vec::new()),
        )
        .unwrap();
    assert_eq!(outcome.decision, ModelDecision::CompleteLoop);
    assert_eq!(outcome.loop_status, LoopStatus::Completed);
    assert_eq!(transport.requests.borrow().len(), 2);
    assert_eq!(calls.read_all().unwrap().len(), 1);
    assert_eq!(calls.read_failures().unwrap().len(), 1);
    let events = EventLog::open(events_path).unwrap().read_all().unwrap();
    let repair = events
        .iter()
        .find(|event| event.event_type == "model_recovery_planned")
        .unwrap();
    assert!(repair.attempt_id.is_some());
    assert_eq!(repair.payload["gap"], "transient_provider");
    let completed = events
        .iter()
        .find(|event| event.event_type == "loop_completed")
        .unwrap();
    let failed = events
        .iter()
        .find(|event| event.event_type == "model_call_failed")
        .unwrap();
    let recovered = events
        .iter()
        .find(|event| event.event_type == "model_call_completed")
        .unwrap();
    for event in [failed, repair, recovered, completed] {
        assert_eq!(event.task_run_id.as_deref(), Some("task"));
    }
    assert_ne!(completed.attempt_id, failed.attempt_id);
    assert_eq!(
        repair.payload["parent_attempt_id"],
        failed.attempt_id.as_deref().unwrap()
    );
    assert_eq!(repair.payload["attempt_no"], 2);
    assert_eq!(recovered.attempt_id, repair.attempt_id);
    assert_eq!(completed.attempt_id, repair.attempt_id);
    let run = assert_retry_history(&events, &calls, LoopStatus::Completed, None);
    assert_eq!(run.verification_status, "not_run");
    assert_eq!(repair.attempt_id, run.current_attempt_id);
}

#[test]
fn schema_repair_sends_only_fixed_gap_and_original_observation() {
    let dir = tempfile::tempdir().unwrap();
    let calls = ModelCallStore::open(dir.path().join("calls.jsonl")).unwrap();
    let transport = sequence(vec![
        Ok(TransportResponse::body(
            200,
            chat(Some("stop"), "private-broken-output"),
        )),
        answer("complete_loop"),
    ]);
    ForegroundProviderRun::prepare_recovering(&config(), request(), 30_000)
        .unwrap()
        .run_with_transport(
            transport.clone(),
            EventLog::open(dir.path().join("events.jsonl")).unwrap(),
            calls.clone(),
            StreamReporter::new(Vec::new()),
        )
        .unwrap();
    let requests = transport.requests.borrow();
    assert_eq!(requests.len(), 2);
    assert!(!requests[0].contains("recovery_gap"));
    assert!(requests[1].contains("decision_schema"));
    assert!(requests[1].contains("synthetic observation"));
    assert!(!requests[1].contains("private-broken-output"));
    let failure = calls.read_failures().unwrap();
    assert_eq!(failure[0].input_tokens, Some(3));
    assert_eq!(failure[0].output_tokens, Some(2));
}

#[test]
fn repeated_outage_stops_after_two_calls_without_false_completion() {
    let dir = tempfile::tempdir().unwrap();
    let transport = sequence(vec![
        Err(TransportError::Network),
        Err(TransportError::Network),
    ]);
    let events_path = dir.path().join("events.jsonl");
    let calls = ModelCallStore::open(dir.path().join("calls.jsonl")).unwrap();
    assert!(
        ForegroundProviderRun::prepare_recovering(&config(), request(), 30_000)
            .unwrap()
            .run_with_transport(
                transport.clone(),
                EventLog::open(&events_path).unwrap(),
                calls.clone(),
                StreamReporter::new(Vec::new())
            )
            .is_err()
    );
    assert_eq!(transport.requests.borrow().len(), 2);
    assert_eq!(calls.read_failures().unwrap().len(), 2);
    assert!(calls.read_all().unwrap().is_empty());
    let events = EventLog::open(events_path).unwrap().read_all().unwrap();
    assert!(events.iter().any(|event| event.event_type == "loop_failed"));
    assert!(!events
        .iter()
        .any(|event| event.event_type == "loop_completed"));
    let run = assert_retry_history(&events, &calls, LoopStatus::Failed, None);
    assert_eq!(run.verification_status, "model_step_failed");
    assert!(run.attempts[0]
        .evidence_refs
        .iter()
        .all(|id| !run.attempts[1].evidence_refs.contains(id)));
}

#[test]
fn valid_stop_decisions_never_trigger_recovery_or_get_rewritten() {
    for (decision, expected_status) in [
        ("complete_loop", LoopStatus::Completed),
        ("request_human", LoopStatus::Running),
        ("continue_observation", LoopStatus::Running),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let transport = sequence(vec![answer(decision)]);
        let outcome = ForegroundProviderRun::prepare_recovering(&config(), request(), 30_000)
            .unwrap()
            .run_with_transport(
                transport.clone(),
                EventLog::open(dir.path().join("events.jsonl")).unwrap(),
                ModelCallStore::open(dir.path().join("calls.jsonl")).unwrap(),
                StreamReporter::new(Vec::new()),
            )
            .unwrap();
        assert_eq!(transport.requests.borrow().len(), 1);
        assert_eq!(outcome.loop_status, expected_status);
        assert_eq!(serde_json::to_value(outcome.decision).unwrap(), decision);
        let events = EventLog::open(dir.path().join("events.jsonl"))
            .unwrap()
            .read_all()
            .unwrap();
        let run = replay_recovery(&events, expected_status, 1, None);
        assert_eq!(run.verification_status, "not_run");
        assert!(!events
            .iter()
            .any(|event| event.event_type == "model_recovery_planned"));
    }
}

#[test]
fn permission_refusal_and_unknown_termination_never_retry() {
    for reply in [TransportResponse::body(401,"private-credential-error"),
        TransportResponse::body(200,chat(Some("content_filter"),r#"{"decision":"complete_loop","summary":"fixture"}"#)),
        TransportResponse::body(200,json!({"id":"r","model":"fixture-model","choices":[{"message":{"content":null},"finish_reason":"content_filter"}]}).to_string()),
        TransportResponse::body(200,json!({"id":"r","model":"fixture-model","choices":[{"message":{"content":null},"finish_reason":"tool_calls"}]}).to_string()),
        TransportResponse::body(200,chat(Some("unknown-terminal"),r#"{"decision":"complete_loop","summary":"fixture"}"#)),
        TransportResponse::body(200,json!({"id":"reply","model":"fixture-model","choices":[{"finish_reason":"stop","message":{"refusal":"private-refusal","content":null}}]}).to_string())] {
        let dir = tempfile::tempdir().unwrap();
        let transport = sequence(vec![Ok(reply)]);
        let error = ForegroundProviderRun::prepare_recovering(&config(),request(),30_000).unwrap()
            .run_with_transport(transport.clone(),EventLog::open(dir.path().join("events.jsonl")).unwrap(),ModelCallStore::open(dir.path().join("calls.jsonl")).unwrap(),StreamReporter::new(Vec::new())).unwrap_err();
        assert_eq!(transport.requests.borrow().len(),1);
        assert!(!error.to_string().contains("private-"));
    }
}

#[test]
fn definitive_transport_failures_never_authorize_a_second_request() {
    for protocol in [
        "openai-compatible-chat",
        "openai-responses",
        "anthropic-messages",
    ] {
        for failure in [
            TransportError::ResponseTooLarge,
            TransportError::InvalidResponse,
            TransportError::Redirect,
            TransportError::Other,
            TransportError::UnsafeResponse,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut cfg = config();
            cfg.model_profiles[0].endpoint_protocol = protocol.into();
            let transport = sequence(vec![
                Err(failure.clone()),
                Ok(TransportResponse::body(200, complete_wire(protocol, false))),
            ]);
            let calls = ModelCallStore::open(dir.path().join("calls.jsonl")).unwrap();
            let events_path = dir.path().join("events.jsonl");
            let prepared =
                ForegroundProviderRun::prepare_recovering(&cfg, request(), 30_000).unwrap();
            let events = EventLog::open(&events_path).unwrap();
            let result = if protocol == "anthropic-messages" {
                prepared.run_anthropic_with_transport(
                    transport.clone(),
                    events,
                    calls.clone(),
                    StreamReporter::new(Vec::new()),
                )
            } else {
                prepared.run_with_transport(
                    transport.clone(),
                    events,
                    calls.clone(),
                    StreamReporter::new(Vec::new()),
                )
            };
            assert_eq!(
                transport.requests.borrow().len(),
                1,
                "{protocol}: {failure:?}"
            );
            assert!(result.is_err());
            assert!(calls.read_all().unwrap().is_empty());
            assert_eq!(calls.read_failures().unwrap().len(), 1);
            assert!(!EventLog::open(events_path)
                .unwrap()
                .read_all()
                .unwrap()
                .iter()
                .any(|event| matches!(
                    event.event_type.as_str(),
                    "model_recovery_planned" | "loop_completed"
                )));
        }
    }
}

#[test]
fn strict_usage_budget_stops_recovery_without_resetting_known_or_unknown_costs() {
    for (limit, reply, expected_sends, stop) in [
        (
            0,
            Err(TransportError::Timeout),
            0,
            ReportedTokenBudgetError::Exhausted,
        ),
        (
            100,
            Err(TransportError::Timeout),
            1,
            ReportedTokenBudgetError::UnknownUsage,
        ),
        (
            5,
            Ok(TransportResponse::body(
                200,
                chat(Some("stop"), "broken decision"),
            )),
            1,
            ReportedTokenBudgetError::Exhausted,
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config();
        cfg.reported_token_limit = Some(limit);
        let transport = sequence(vec![reply]);
        let events_path = dir.path().join("events.jsonl");
        let calls = ModelCallStore::open(dir.path().join("calls.jsonl")).unwrap();
        assert!(
            ForegroundProviderRun::prepare_recovering(&cfg, request(), 30_000)
                .unwrap()
                .run_with_transport(
                    transport.clone(),
                    EventLog::open(&events_path).unwrap(),
                    calls.clone(),
                    StreamReporter::new(Vec::new())
                )
                .is_err()
        );
        assert_eq!(transport.requests.borrow().len(), expected_sends);
        assert_eq!(calls.read_failures().unwrap().len(), expected_sends);
        assert!(calls.read_all().unwrap().is_empty());
        let events = EventLog::open(events_path).unwrap().read_all().unwrap();
        assert!(!events
            .iter()
            .any(|e| e.event_type == "model_recovery_planned" || e.event_type == "loop_completed"));
        let run = replay_recovery(&events, LoopStatus::Failed, expected_sends, Some(limit));
        let budget = run.reported_token_budget().unwrap();
        let unknown = stop == ReportedTokenBudgetError::UnknownUsage;
        assert_eq!(
            budget.blocked(),
            unknown.then_some(ReportedTokenBudgetError::UnknownUsage)
        );
        assert_eq!(budget.check_send("another-call"), Err(stop));
        if expected_sends == 1 {
            let usage = &budget.records()[0];
            let failures = calls.read_failures().unwrap();
            assert_eq!(usage.model_call_id(), failures[0].model_call_id);
            assert_eq!(usage.input_tokens(), (!unknown).then_some(3));
            assert_eq!(usage.output_tokens(), (!unknown).then_some(2));
        }
    }
}

#[test]
fn output_limit_recovers_once_even_without_text_and_accounts_for_both_calls() {
    for content in [
        json!(null),
        json!("{\"decision\":\"complete_loop\",\"summary\":\"fixture\"}"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config();
        cfg.reported_token_limit = Some(10);
        let body = json!({"id":"r","model":"fixture-model","choices":[{"message":{"content":content},"finish_reason":"length"}],"usage":{"prompt_tokens":3,"completion_tokens":2}});
        let transport = sequence(vec![
            Ok(TransportResponse::body(200, body.to_string())),
            answer("complete_loop"),
        ]);
        let calls = ModelCallStore::open(dir.path().join("calls.jsonl")).unwrap();
        let outcome = ForegroundProviderRun::prepare_recovering(&cfg, request(), 30_000)
            .unwrap()
            .run_with_transport(
                transport.clone(),
                EventLog::open(dir.path().join("events.jsonl")).unwrap(),
                calls.clone(),
                StreamReporter::new(Vec::new()),
            )
            .unwrap();
        assert_eq!(transport.requests.borrow().len(), 2);
        let budget = outcome.reported_token_budget().unwrap();
        assert_eq!(budget.limit(), 10);
        assert_eq!(budget.known_input_tokens(), 6);
        assert_eq!(budget.known_output_tokens(), 4);
        assert_eq!(budget.known_total_tokens(), 10);
        assert_eq!(budget.records().len(), 2);
        let failures = calls.read_failures().unwrap();
        let successes = calls.read_all().unwrap();
        assert_eq!(failures.len(), 1);
        assert_eq!(successes.len(), 1);
        assert_eq!(failures[0].task_run_id, "task");
        assert_eq!(successes[0].task_run_id, failures[0].task_run_id);
        assert_ne!(failures[0].model_call_id, successes[0].model_call_id);
        assert_eq!(
            budget.records()[0].model_call_id(),
            failures[0].model_call_id
        );
        assert_eq!(
            budget.records()[1].model_call_id(),
            successes[0].model_call_id
        );
        for record in budget.records() {
            assert_eq!(record.input_tokens(), Some(3));
            assert_eq!(record.output_tokens(), Some(2));
        }
        assert_eq!(
            budget.check_send("third-call"),
            Err(ReportedTokenBudgetError::Exhausted)
        );
        let events = EventLog::open(dir.path().join("events.jsonl"))
            .unwrap()
            .read_all()
            .unwrap();
        let run = assert_retry_history(&events, &calls, LoopStatus::Completed, Some(10));
        assert_eq!(run.reported_token_budget(), Some(budget));
    }
}

#[test]
fn interrupted_retry_boundary_preserves_each_prefix_without_a_resend() {
    use steerbox::event_log::EventLogError;
    use steerbox::provider_runner::ProviderRunError;

    // The append at sequence MAX persists the event, then reports overflow.
    // Leave the original read handle open to inspect this unappendable prefix.
    for (offset, last, version) in [
        (10, "task_run_model_settled", 4),
        (11, "task_run_evidence", 5),
        (12, "attempt_finished", 6),
        (13, "attempt_started", 7),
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
        let calls = ModelCallStore::open(dir.path().join("calls.jsonl")).unwrap();
        let mut cfg = config();
        cfg.reported_token_limit = Some(10);
        let transport = sequence(vec![Ok(TransportResponse::body(
            200,
            chat(Some("stop"), "broken decision"),
        ))]);
        let error = ForegroundProviderRun::prepare_recovering(&cfg, request(), 30_000)
            .unwrap()
            .run_with_transport(
                transport.clone(),
                EventLog::open(&path).unwrap(),
                calls.clone(),
                StreamReporter::new(Vec::new()),
            )
            .unwrap_err();
        let ProviderRunError::Controller(error) = error else {
            panic!("expected controller failure for {last}");
        };
        let audit = if offset <= 11 {
            let LoopControllerError::ObservationAndCloseFailed {
                original_error,
                close_error,
            } = error
            else {
                panic!("expected both errors at {last}");
            };
            assert!(matches!(
                *original_error,
                LoopControllerError::ModelAdapter(_)
            ));
            *close_error
        } else {
            error
        };
        assert!(matches!(
            audit,
            LoopControllerError::EventLog(EventLogError::SequenceOverflow)
        ));
        assert_eq!(transport.requests.borrow().len(), 1);
        assert_eq!(calls.read_failures().unwrap().len(), 1);
        assert!(calls.read_all().unwrap().is_empty());
        let events = reader.read_all().unwrap();
        assert_eq!(events.last().unwrap().event_type, last);
        assert_eq!(events.last().unwrap().sequence_no, Some(u64::MAX));
        let state = StateStore::rebuild(&events[1..]).unwrap();
        let task = state.task_run("task").unwrap();
        assert_eq!(task.object_version, version);
        assert_eq!(task.status, TaskRunStatus::Running);
        assert_eq!(task.attempts.len(), if offset == 13 { 2 } else { 1 });
        assert_eq!(task.attempts[0].status.is_terminal(), offset >= 12);
        assert_eq!(task.budget.model_calls_used, 1);
        assert_eq!(
            task.reported_token_budget().unwrap().known_total_tokens(),
            5
        );
    }
}

#[test]
fn wire_eof_recovers_but_unknown_wire_shapes_do_not() {
    for (body, recover) in [
        (r#"{"id":"unfinished""#, true),
        ("not-json", false),
        ("{}", false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let transport = sequence(vec![
            Ok(TransportResponse::body(200, body)),
            answer("complete_loop"),
        ]);
        let result = ForegroundProviderRun::prepare_recovering(&config(), request(), 30_000)
            .unwrap()
            .run_with_transport(
                transport.clone(),
                EventLog::open(dir.path().join("events.jsonl")).unwrap(),
                ModelCallStore::open(dir.path().join("calls.jsonl")).unwrap(),
                StreamReporter::new(Vec::new()),
            );
        assert_eq!(result.is_ok(), recover);
        assert_eq!(
            transport.requests.borrow().len(),
            if recover { 2 } else { 1 }
        );
    }
}

#[test]
fn explicit_nontext_stop_signals_keep_safe_usage_and_never_retry() {
    for message in [
        json!({"content":null,"refusal":"private-refusal"}),
        json!({"content":null,"tool_calls":[{"arguments":"private-tool"}]}),
        json!({"content":"{\"decision\":\"complete_loop\",\"summary\":\"fixture\"}","function_call":{"arguments":"private-tool"}}),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let body = json!({"id":"r","model":"fixture-model","choices":[{"message":message,"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2}});
        let transport = sequence(vec![Ok(TransportResponse::body(200, body.to_string()))]);
        let calls = ModelCallStore::open(dir.path().join("calls.jsonl")).unwrap();
        let error = ForegroundProviderRun::prepare_recovering(&config(), request(), 30_000)
            .unwrap()
            .run_with_transport(
                transport.clone(),
                EventLog::open(dir.path().join("events.jsonl")).unwrap(),
                calls.clone(),
                StreamReporter::new(Vec::new()),
            )
            .unwrap_err();
        assert_eq!(transport.requests.borrow().len(), 1);
        let failures = calls.read_failures().unwrap();
        assert_eq!(failures[0].input_tokens, Some(3));
        assert_eq!(failures[0].output_tokens, Some(2));
        assert!(!format!("{error:?} {failures:?}").contains("private-"));
    }
}

#[test]
fn empty_tool_list_is_not_mistaken_for_a_tool_request() {
    let dir = tempfile::tempdir().unwrap();
    let body = json!({"id":"r","model":"fixture-model","choices":[{"message":{"content":"{\"decision\":\"complete_loop\",\"summary\":\"fixture\"}","tool_calls":[]},"finish_reason":"stop"}]});
    let transport = sequence(vec![Ok(TransportResponse::body(200, body.to_string()))]);
    let result = ForegroundProviderRun::prepare_recovering(&config(), request(), 30_000)
        .unwrap()
        .run_with_transport(
            transport.clone(),
            EventLog::open(dir.path().join("events.jsonl")).unwrap(),
            ModelCallStore::open(dir.path().join("calls.jsonl")).unwrap(),
            StreamReporter::new(Vec::new()),
        )
        .unwrap();
    assert_eq!(result.loop_status, LoopStatus::Completed);
    assert_eq!(transport.requests.borrow().len(), 1);
}

#[test]
fn observation_recovery_never_executes_proposed_actions() {
    let dir = tempfile::tempdir().unwrap();
    let action = json!({"decision":"continue_observation","summary":"fixture", "action":{
        "schema_version":1,"action_id":"action-1","tool_id":"git_status","parameters":{"scope":"workspace"},
        "path_scope":{"root":"/workspace","allowed_paths":["README.md"]},
        "verification":{"verifier_tool_id":"markdown_link_check","parameters":{"path":"README.md"}}}});
    let transport = sequence(vec![Ok(TransportResponse::body(
        200,
        chat(Some("stop"), &action.to_string()),
    ))]);
    let events_path = dir.path().join("events.jsonl");
    assert!(
        ForegroundProviderRun::prepare_recovering(&config(), request(), 30_000)
            .unwrap()
            .run_with_transport(
                transport.clone(),
                EventLog::open(&events_path).unwrap(),
                ModelCallStore::open(dir.path().join("calls.jsonl")).unwrap(),
                StreamReporter::new(Vec::new())
            )
            .is_err()
    );
    assert_eq!(transport.requests.borrow().len(), 1);
    let events = EventLog::open(events_path).unwrap().read_all().unwrap();
    assert!(!events.iter().any(|e| matches!(
        e.event_type.as_str(),
        "tool_call_started" | "loop_completed" | "model_recovery_planned"
    )));
}

#[test]
fn transient_failure_cannot_sleep_past_total_deadline() {
    let dir = tempfile::tempdir().unwrap();
    let transport = sequence(vec![Err(TransportError::Timeout)]);
    let events_path = dir.path().join("events.jsonl");
    let result = ForegroundProviderRun::prepare_recovering(&config(), request(), 100)
        .unwrap()
        .run_with_transport(
            transport.clone(),
            EventLog::open(&events_path).unwrap(),
            ModelCallStore::open(dir.path().join("calls.jsonl")).unwrap(),
            StreamReporter::new(Vec::new()),
        );
    assert!(matches!(
        result,
        Err(steerbox::provider_runner::ProviderRunError::RecoveryDeadlineExceeded)
    ));
    assert!(transport.requests.borrow().len() <= 1);
    assert!(!EventLog::open(events_path)
        .unwrap()
        .read_all()
        .unwrap()
        .iter()
        .any(|e| e.event_type == "loop_completed"));
}

struct RejectModelProgress;

impl steerbox::stream_reporter::ProgressSink for RejectModelProgress {
    fn report(&mut self, event: steerbox::stream_reporter::ProgressEvent) -> std::io::Result<()> {
        if event.subject == steerbox::stream_reporter::ProgressSubject::Model {
            return Err(std::io::Error::other("synthetic progress unavailable"));
        }
        Ok(())
    }
}

#[test]
fn progress_failure_stops_before_network_and_never_starts_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let transport = sequence(Vec::new());
    let events_path = dir.path().join("events.jsonl");
    let result = ForegroundProviderRun::prepare_recovering(&config(), request(), 30_000)
        .unwrap()
        .run_with_transport(
            transport.clone(),
            EventLog::open(&events_path).unwrap(),
            ModelCallStore::open(dir.path().join("calls.jsonl")).unwrap(),
            RejectModelProgress,
        );
    assert!(matches!(
        result,
        Err(steerbox::provider_runner::ProviderRunError::Controller(
            steerbox::loop_controller::LoopControllerError::ProgressReport(_)
        ))
    ));
    assert!(transport.requests.borrow().is_empty());
    assert!(!EventLog::open(events_path)
        .unwrap()
        .read_all()
        .unwrap()
        .iter()
        .any(|e| e.event_type == "model_recovery_planned"));
}

struct BreakFailureAudit {
    failure_path: std::path::PathBuf,
    requests: Rc<RefCell<usize>>,
}

impl ProviderTransport for BreakFailureAudit {
    fn send(
        &self,
        _: &str,
        _: Option<&str>,
        _: &str,
        _: Duration,
        _: bool,
    ) -> Result<TransportResponse, TransportError> {
        *self.requests.borrow_mut() += 1;
        // Only a fresh per-test tempdir is touched. A directory cannot accept JSONL.
        std::fs::create_dir(&self.failure_path).unwrap();
        Err(TransportError::Timeout)
    }
}

#[test]
fn failed_failure_audit_prevents_a_second_provider_call() {
    let dir = tempfile::tempdir().unwrap();
    let requests = Rc::new(RefCell::new(0));
    let calls_path = dir.path().join("calls.jsonl");
    let calls = ModelCallStore::open(&calls_path).unwrap();
    let transport = BreakFailureAudit {
        failure_path: calls_path.with_extension("failures.jsonl"),
        requests: requests.clone(),
    };
    let events_path = dir.path().join("events.jsonl");
    assert!(
        ForegroundProviderRun::prepare_recovering(&config(), request(), 30_000)
            .unwrap()
            .run_with_transport(
                transport,
                EventLog::open(&events_path).unwrap(),
                calls,
                StreamReporter::new(Vec::new())
            )
            .is_err()
    );
    assert_eq!(*requests.borrow(), 1);
    assert!(!EventLog::open(events_path)
        .unwrap()
        .read_all()
        .unwrap()
        .iter()
        .any(|e| matches!(
            e.event_type.as_str(),
            "model_recovery_planned" | "loop_completed"
        )));
}

#[test]
fn malformed_action_envelopes_never_authorize_a_repair_call_for_any_protocol() {
    for protocol in [
        "openai-compatible-chat",
        "openai-responses",
        "anthropic-messages",
    ] {
        for (summary, action) in [
            ("fixture", json!({})),
            ("fixture", json!("private-malformed-action")),
            ("fixture", json!({"unknown":"private-malformed-action"})),
            (
                " ",
                json!({"schema_version":999,"action_id":"action-1","tool_id":"git_status","parameters":{"scope":"workspace"},"path_scope":{"root":"/workspace","allowed_paths":["README.md"]},"verification":{"verifier_tool_id":"markdown_link_check","parameters":{"path":"README.md"}}}),
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut cfg = config();
            cfg.model_profiles[0].endpoint_protocol = protocol.into();
            let decision =
                json!({"decision":"continue_observation","summary":summary,"action":action})
                    .to_string();
            let body = match protocol {
                "anthropic-messages" => json!({"id":"r","type":"message","role":"assistant","model":"fixture-model","content":[{"type":"text","text":decision}],"stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":2}}).to_string(),
                "openai-responses" => json!({"object":"response","id":"r","model":"fixture-model","status":"completed","output":[{"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":decision}]}],"usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5}}).to_string(),
                _ => chat(Some("stop"), &decision),
            };
            let transport = sequence(vec![
                Ok(TransportResponse::body(200, body.clone())),
                Ok(TransportResponse::body(200, body)),
            ]);
            let calls = ModelCallStore::open(dir.path().join("calls.jsonl")).unwrap();
            let prepared =
                ForegroundProviderRun::prepare_recovering(&cfg, request(), 30_000).unwrap();
            let events = EventLog::open(dir.path().join("events.jsonl")).unwrap();
            let result = if protocol == "anthropic-messages" {
                prepared.run_anthropic_with_transport(
                    transport.clone(),
                    events,
                    calls.clone(),
                    StreamReporter::new(Vec::new()),
                )
            } else {
                prepared.run_with_transport(
                    transport.clone(),
                    events,
                    calls.clone(),
                    StreamReporter::new(Vec::new()),
                )
            };
            assert!(result.is_err());
            assert_eq!(
                transport.requests.borrow().len(),
                1,
                "{protocol} must not retry action errors"
            );
            let failures = calls.read_failures().unwrap();
            assert_eq!(failures.len(), 1);
            assert_eq!(failures[0].input_tokens, Some(3));
            assert!(!format!("{result:?} {failures:?}").contains("private-malformed-action"));
        }
    }
}

fn complete_wire(protocol: &str, truncated: bool) -> String {
    let decision = json!({"decision":"complete_loop","summary":"fixture answer"}).to_string();
    match protocol {
        "anthropic-messages" => json!({"id":"r","type":"message","role":"assistant","model":"fixture-model",
            "content":[{"type":"text","text":decision}],"stop_reason":if truncated {"max_tokens"} else {"end_turn"},
            "usage":{"input_tokens":3,"output_tokens":2}}).to_string(),
        "openai-responses" => json!({"object":"response","id":"r","model":"fixture-model",
            "status":if truncated {"incomplete"} else {"completed"},
            "incomplete_details":if truncated {json!({"reason":"max_output_tokens"})} else {json!(null)},
            "output":[{"type":"message","role":"assistant","status":if truncated {"incomplete"} else {"completed"},
                "content":[{"type":"output_text","text":decision}]}],
            "usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5}}).to_string(),
        _ => chat(Some(if truncated { "length" } else { "stop" }), &decision),
    }
}

#[test]
fn explicit_stop_signals_before_wire_eof_never_authorize_recovery() {
    let fixtures = [
        (
            "openai-compatible-chat",
            r#"{"id":"r","model":"fixture-model","choices":[{"message":{"refusal":"private-refusal","content":null},"finish_reason":"stop"}],"usage":"#,
        ),
        (
            "openai-compatible-chat",
            r#"{"id":"r","model":"fixture-model","choices":[{"message":{"content":"filtered"},"finish_reason":"content_filter"}],"usage":"#,
        ),
        (
            "openai-compatible-chat",
            r#"{"id":"r","model":"fixture-model","choices":[{"message":{"tool_calls":[{"id":"private-tool"}]},"finish_reason":"tool_calls"}],"usage":"#,
        ),
        (
            "openai-responses",
            r#"{"object":"response","id":"r","model":"fixture-model","status":"incomplete","incomplete_details":{"reason":"content_filter"},"output":[],"usage":"#,
        ),
        (
            "openai-responses",
            r#"{"object":"response","id":"r","model":"fixture-model","status":"completed","output":[{"type":"message","content":[{"type":"refusal","refusal":"private-refusal"}]}],"usage":"#,
        ),
        (
            "anthropic-messages",
            r#"{"id":"r","type":"message","role":"assistant","model":"fixture-model","stop_reason":"refusal","content":[],"usage":"#,
        ),
        (
            "anthropic-messages",
            r#"{"id":"r","type":"message","role":"assistant","model":"fixture-model","content":[{"type":"tool_use","id":"private-tool"}],"usage":"#,
        ),
    ];
    for (protocol, wire) in fixtures {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config();
        cfg.model_profiles[0].endpoint_protocol = protocol.into();
        let transport = sequence(vec![
            Ok(TransportResponse::body(200, wire)),
            Ok(TransportResponse::body(200, complete_wire(protocol, false))),
        ]);
        let calls = ModelCallStore::open(dir.path().join("calls.jsonl")).unwrap();
        let events_path = dir.path().join("events.jsonl");
        let prepared = ForegroundProviderRun::prepare_recovering(&cfg, request(), 30_000).unwrap();
        let result = if protocol == "anthropic-messages" {
            prepared.run_anthropic_with_transport(
                transport.clone(),
                EventLog::open(&events_path).unwrap(),
                calls.clone(),
                StreamReporter::new(Vec::new()),
            )
        } else {
            prepared.run_with_transport(
                transport.clone(),
                EventLog::open(&events_path).unwrap(),
                calls.clone(),
                StreamReporter::new(Vec::new()),
            )
        };
        assert_eq!(
            transport.requests.borrow().len(),
            1,
            "stop signal outranks EOF: {protocol}"
        );
        assert!(result.is_err());
        assert!(calls.read_all().unwrap().is_empty());
        assert_eq!(calls.read_failures().unwrap().len(), 1);
        let events = EventLog::open(events_path).unwrap().read_all().unwrap();
        assert!(!events.iter().any(|event| matches!(
            event.event_type.as_str(),
            "loop_completed" | "model_recovery_planned"
        )));
        assert!(!format!("{result:?} {events:?}").contains("private-refusal"));
        assert!(!format!("{result:?} {events:?}").contains("private-tool"));
    }
}

#[test]
fn all_three_protocols_recover_transient_eof_and_output_limit_with_one_shared_audit() {
    for protocol in [
        "openai-compatible-chat",
        "openai-responses",
        "anthropic-messages",
    ] {
        for failure in [
            Err(TransportError::Timeout),
            Ok(TransportResponse::body(200, "{")),
            Ok(TransportResponse::body(200, complete_wire(protocol, true))),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let mut cfg = config();
            cfg.model_profiles[0].endpoint_protocol = protocol.into();
            let transport = sequence(vec![
                failure,
                Ok(TransportResponse::body(200, complete_wire(protocol, false))),
            ]);
            let calls = ModelCallStore::open(dir.path().join("calls.jsonl")).unwrap();
            let events_path = dir.path().join("events.jsonl");
            let events = EventLog::open(&events_path).unwrap();
            let prepared =
                ForegroundProviderRun::prepare_recovering(&cfg, request(), 30_000).unwrap();
            let outcome = if protocol == "anthropic-messages" {
                prepared.run_anthropic_with_transport(
                    transport.clone(),
                    events,
                    calls.clone(),
                    StreamReporter::new(Vec::new()),
                )
            } else {
                prepared.run_with_transport(
                    transport.clone(),
                    events,
                    calls.clone(),
                    StreamReporter::new(Vec::new()),
                )
            }
            .unwrap();
            assert_eq!(outcome.loop_status, LoopStatus::Completed);
            assert_eq!(transport.requests.borrow().len(), 2);
            assert_eq!(calls.read_all().unwrap().len(), 1);
            assert_eq!(calls.read_failures().unwrap().len(), 1);
            let history = EventLog::open(events_path).unwrap().read_all().unwrap();
            assert_eq!(
                history
                    .iter()
                    .filter(|e| e.event_type == "model_recovery_planned")
                    .count(),
                1
            );
            assert_retry_history(&history, &calls, LoopStatus::Completed, None);
        }
    }
}
