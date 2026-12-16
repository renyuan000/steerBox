use serde_json::{json, Value};
use std::{cell::RefCell, rc::Rc, time::Duration};
use steerbox::anthropic_adapter::{AnthropicHeaders, AnthropicTransport, AnthropicTransportError};
use steerbox::domain::LoopStatus;
use steerbox::event_log::EventLog;
use steerbox::loop_controller::LoopControllerError;
use steerbox::model_adapter::ModelDecision;
use steerbox::model_call_store::ModelCallStore;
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
                if let Some((inbox, cancel)) = &self.1 {
                    let entry = inbox.submit(cancel.clone()).unwrap();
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
fn queued_cancel_blocks_cross_protocol_fallback() {
    std::fs::create_dir_all("/temp/steerbox").unwrap();
    let directory = tempfile::Builder::new()
        .prefix("fallback-cancel-")
        .tempdir_in("/temp/steerbox")
        .unwrap();
    let project = directory.path().file_name().unwrap().to_str().unwrap();
    let (mut config, mut request) = routed_fixture();
    config.project_ref = project.into();
    config.data_root = directory.path().to_owned();
    config.write_json(config.config_path()).unwrap();
    request.project_id = project.into();
    let cancel = UserCommand::new(
        "cancel",
        "fixture-user",
        project,
        &request.goal_id,
        &request.task_run_id,
        &request.loop_run_id,
        CommandKind::Cancel,
        "cancel",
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
        OpenAiFixture(order.clone(), Some((inbox, cancel))),
        AnthropicFixture(order.clone()),
        EventLog::open(config.events_path()).unwrap(),
        ModelCallStore::open(config.model_calls_path()).unwrap(),
        StreamReporter::new(Vec::new()),
    );

    assert_eq!(*order.borrow(), ["chat"]);
    assert!(
        matches!(result, Err(ProviderRunError::Cancelled)),
        "{result:?}"
    );
    let inbox = UserCommandInbox::open(config.commands_path());
    assert_eq!(
        inbox.latest("cancel").unwrap().status,
        CommandStatus::Applied
    );
    let events = EventLog::open(config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    let count = |kind: &str| events.iter().filter(|e| e.event_type == kind).count();
    assert_eq!(count("user_command_applied"), 1);
    assert_eq!(count("loop_cancelled"), 1);
    assert_eq!(count("loop_completed"), 0);
    assert_eq!(count("loop_failed"), 0);
    assert_eq!(count("model_call_started"), 1);
    assert_eq!(count("model_call_failed"), 1);
    assert_eq!(count("model_call_completed"), 0);
    let state = StateStore::rebuild(&events).unwrap();
    assert_eq!(
        state.loop_run("fixture-loop").unwrap().status,
        LoopStatus::Cancelled
    );

    let calls = ModelCallStore::open(config.model_calls_path()).unwrap();
    assert!(calls.read_all().unwrap().is_empty());
    let failures = calls.read_failures().unwrap();
    assert_eq!(failures.len(), 1);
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
    let state = StateStore::rebuild(&events).unwrap();
    assert_eq!(
        state.loop_run("fixture-loop").unwrap().status,
        LoopStatus::Failed
    );
}
