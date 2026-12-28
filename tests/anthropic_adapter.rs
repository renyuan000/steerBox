use serde_json::Value;
use sha2::{Digest, Sha256};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use steerbox::anthropic_adapter::{
    AnthropicAdapter, AnthropicAdapterError, AnthropicHeaders, AnthropicTransport,
    AnthropicTransportError,
};
use steerbox::model_adapter::{
    DecisionOutputRejection, ModelAdapter, ModelAdapterError, ModelDecision, ModelRequest,
};
use steerbox::provider_adapter::{ProviderMessage, ProviderRequest, TransportResponse};

#[derive(Clone)]
struct FakeTransport {
    response: TransportResponse,
    captured: Arc<Mutex<Option<CapturedRequest>>>,
}

#[derive(Debug, Clone)]
struct CapturedRequest {
    endpoint: String,
    headers: AnthropicHeaders,
    body: String,
    timeout: Duration,
    streaming: bool,
}

impl FakeTransport {
    fn response(body: &str) -> Self {
        Self {
            response: TransportResponse::body(200, body),
            captured: Arc::new(Mutex::new(None)),
        }
    }

    fn status(status_code: u16, body: &str) -> Self {
        Self {
            response: TransportResponse::body(status_code, body),
            captured: Arc::new(Mutex::new(None)),
        }
    }
}

impl AnthropicTransport for FakeTransport {
    fn send(
        &self,
        endpoint: &str,
        headers: &AnthropicHeaders,
        request_body: &str,
        timeout: Duration,
        streaming: bool,
    ) -> Result<TransportResponse, AnthropicTransportError> {
        *self.captured.lock().expect("capture lock") = Some(CapturedRequest {
            endpoint: endpoint.to_owned(),
            headers: headers.clone(),
            body: request_body.to_owned(),
            timeout,
            streaming,
        });
        Ok(self.response.clone())
    }
}

fn response_body(text: &str) -> String {
    serde_json::json!({
        "id": "msg_fixture",
        "type": "message",
        "role": "assistant",
        "model": "claude-fixture",
        "content": [{"type": "text", "text": text}],
        "stop_reason": "end_turn",
        "stop_sequence": null,
        "usage": {"input_tokens": 3, "output_tokens": 2}
    })
    .to_string()
}

#[test]
fn messages_wire_rejections_preserve_known_usage_without_private_content() {
    for (reason, content, expected) in [
        (
            "tool_use",
            serde_json::json!([{"type":"tool_use","id":"private-wire-fixture","name":"private-wire-fixture","input":{"secret":"private-wire-fixture"}}]),
            "UnsafeTermination",
        ),
        ("refusal", serde_json::json!([]), "UnsafeTermination"),
        ("pause_turn", serde_json::json!([]), "UnsafeTermination"),
        (
            "private-wire-fixture",
            serde_json::json!([]),
            "UnsafeTermination",
        ),
        (
            "end_turn",
            serde_json::json!([{"type":"tool_use","id":"private-wire-fixture","name":"private-wire-fixture","input":{}}]),
            "UnsafeTermination",
        ),
        ("max_tokens", serde_json::json!([]), "OutputTruncated"),
    ] {
        let mut body: Value = serde_json::from_str(&response_body("fixture")).unwrap();
        body["stop_reason"] = serde_json::json!(reason);
        body["content"] = content;
        let adapter = AnthropicAdapter::new(
            "anthropic",
            "https://fixture.example.test",
            FakeTransport::response(&body.to_string()),
            None,
        );
        let error = adapter.complete(request()).unwrap_err();
        let debug = format!("{error:?}");
        assert!(debug.contains("GenerationRejected"), "{debug}");
        assert!(debug.contains(expected), "{debug}");
        assert!(debug.contains("input_tokens: Some(3)"), "{debug}");
        assert!(debug.contains("output_tokens: Some(2)"), "{debug}");
        let AnthropicAdapterError::GenerationRejected(evidence) = &error else {
            panic!("expected generation rejection");
        };
        assert_eq!(evidence.reported_total_tokens, None);
        assert!(!debug.contains("private-wire-fixture"));
        assert!(!error.to_string().contains("private-wire-fixture"));
    }
}

#[test]
fn messages_wire_eof_is_unconfirmed_but_duplicate_block_type_is_not_recoverable() {
    use steerbox::provider_adapter::GenerationRejectionEvidence;
    let adapter = AnthropicAdapter::new(
        "anthropic",
        "https://fixture.example.test",
        FakeTransport::response("{\"id\":"),
        None,
    );
    assert_eq!(
        adapter.complete(request()).unwrap_err(),
        AnthropicAdapterError::GenerationRejected(GenerationRejectionEvidence {
            reason: DecisionOutputRejection::TerminationUnconfirmed,
            input_tokens: None,
            output_tokens: None,
            reported_total_tokens: None,
            reasoning_tokens: None,
            cache_read_tokens: None,
            cache_write_tokens: None,
        })
    );
    let duplicate = r#"{"id":"fixture","type":"message","role":"assistant","model":"fixture","content":[{"type":"tool_use","type":"text","text":"private-wire-fixture"}],"stop_reason":"end_turn"}"#;
    let adapter = AnthropicAdapter::new(
        "anthropic",
        "https://fixture.example.test",
        FakeTransport::response(duplicate),
        None,
    );
    let error = adapter.complete(request()).unwrap_err();
    assert_eq!(error, AnthropicAdapterError::ResponseParse);
    assert!(!format!("{error:?}").contains("private-wire-fixture"));
}

#[test]
fn full_url_from_config_is_preserved_without_anthropic_suffix() {
    use steerbox::runtime_config::RuntimeConfig;
    let endpoint = "https://fixture.example.test/custom-message-entry/";
    let config = RuntimeConfig::from_json_str(&serde_json::json!({
        "schema_version":1, "project_ref":"anthropic-url", "data_root":"/temp/steerbox/anthropic-url",
        "model_profiles":[{"model_id":"claude-fixture","provider":"anthropic","endpoint":endpoint,
            "endpoint_protocol":"anthropic-messages","endpoint_mode":"full_url","capabilities":["text"]}]
    }).to_string()).unwrap();
    let transport = FakeTransport::response(&response_body("fixture"));
    let captured = transport.captured.clone();
    let adapter = config
        .build_anthropic_adapter("claude-fixture", transport)
        .unwrap();
    adapter
        .complete(ProviderRequest {
            model: "claude-fixture".into(),
            messages: vec![ProviderMessage::user("fixture")],
            auth_ref: None,
            timeout_ms: 1000,
            stream: false,
        })
        .unwrap();
    assert_eq!(
        captured.lock().unwrap().as_ref().unwrap().endpoint,
        endpoint
    );
}

fn request() -> ProviderRequest {
    ProviderRequest {
        model: "claude-fixture".into(),
        messages: vec![
            ProviderMessage::system("system contract"),
            ProviderMessage::user("inspect repository"),
        ],
        auth_ref: Some("env:ANTHROPIC_API_KEY".into()),
        timeout_ms: 10_000,
        stream: false,
    }
}

#[test]
fn request_messages_are_redacted_before_anthropic_transport() {
    let transport = FakeTransport::response(&response_body(
        r#"{"decision":"complete_loop","summary":"done"}"#,
    ));
    let captured = transport.captured.clone();
    let adapter = AnthropicAdapter::new(
        "anthropic",
        "https://fixture.example.test/v1",
        transport,
        Some("keychain:anthropic".into()),
    );
    adapter
        .complete(ProviderRequest {
            model: "claude-fixture".into(),
            messages: vec![
                ProviderMessage::system("system contract"),
                ProviderMessage::user("password=synthetic-anthropic-secret"),
            ],
            auth_ref: Some("keychain:request".into()),
            timeout_ms: 30_000,
            stream: false,
        })
        .expect("fixture response succeeds");
    let captured_request = captured
        .lock()
        .expect("capture lock")
        .clone()
        .expect("captured request");
    let body = captured_request.body;
    assert!(!body.contains("synthetic-anthropic-secret"));
    assert!(body.contains("[REDACTED:PASSWORD]"));
    assert!(body.contains("system contract"));
    assert!(!body.contains("keychain:request"));
}

#[test]
fn oversized_anthropic_message_fails_before_transport() {
    let transport = FakeTransport::response(&response_body("unused"));
    let captured = transport.captured.clone();
    let adapter = AnthropicAdapter::new(
        "anthropic",
        "https://fixture.example.test/v1",
        transport,
        Some("keychain:anthropic".into()),
    );
    let error = adapter
        .complete(ProviderRequest {
            model: "claude-fixture".into(),
            messages: vec![ProviderMessage::user(
                "x".repeat(steerbox::redaction::DEFAULT_MAX_INPUT_BYTES + 1),
            )],
            auth_ref: None,
            timeout_ms: 30_000,
            stream: false,
        })
        .expect_err("oversized message must fail closed");
    assert!(matches!(
        error,
        AnthropicAdapterError::InvalidRequest { .. }
    ));
    assert!(captured.lock().expect("capture lock").is_none());
}

#[test]
fn zero_max_tokens_rejects_hash_and_completion_before_transport() {
    let transport = FakeTransport::response(&response_body("unused"));
    let captured = transport.captured.clone();
    let adapter = AnthropicAdapter::new(
        "anthropic",
        "https://fixture.example.test/v1",
        transport,
        None,
    )
    .with_max_tokens(0);
    let request = request();
    assert!(matches!(
        adapter.input_hash(&request),
        Err(AnthropicAdapterError::InvalidRequest { .. })
    ));
    assert!(matches!(
        adapter.complete(request),
        Err(AnthropicAdapterError::InvalidRequest { .. })
    ));
    assert!(captured.lock().expect("capture lock").is_none());
}

#[test]
fn max_tokens_changes_input_hash_and_matches_sent_bytes() {
    let mut response: Value = serde_json::from_str(&response_body("ok")).unwrap();
    response["usage"]["output_tokens"] = 1.into();
    let [one, larger] = [1, 512].map(|limit| {
        let transport = FakeTransport::response(&response.to_string());
        let captured = transport.captured.clone();
        let adapter = AnthropicAdapter::new(
            "anthropic",
            "https://fixture.example.test/v1",
            transport,
            None,
        )
        .with_max_tokens(limit);
        let request = request();
        let hash = adapter.input_hash(&request).unwrap();
        assert!(captured.lock().expect("capture lock").is_none());
        adapter.complete(request).unwrap();
        let sent = captured.lock().expect("capture lock").take().unwrap();
        let body: Value = serde_json::from_str(&sent.body).unwrap();
        assert_eq!(body["max_tokens"], limit);
        assert_eq!(
            hash,
            format!("sha256:{:x}", Sha256::digest(sent.body.as_bytes()))
        );
        hash
    });
    assert_ne!(one, larger);
}

#[test]
fn builds_anthropic_envelope_with_independent_auth_header_reference() {
    let transport = FakeTransport::response(&response_body(
        r#"{"decision":"complete_loop","summary":"done"}"#,
    ));
    let captured = transport.captured.clone();
    let adapter = AnthropicAdapter::new(
        "anthropic",
        "https://fixture.example.test/v1",
        transport,
        Some("env:CONFIGURED_KEY".into()),
    )
    .with_max_tokens(777)
    .with_timeout_ms(8_000);

    let response = adapter.complete(request()).expect("completion succeeds");
    assert_eq!(response.request_id, "msg_fixture");
    assert_eq!(response.model, "claude-fixture");
    assert_eq!(response.finish_reason.as_deref(), Some("end_turn"));
    assert_eq!(response.usage.unwrap().total_tokens, Some(5));

    let captured = captured.lock().expect("capture lock").clone().unwrap();
    assert_eq!(
        captured.endpoint,
        "https://fixture.example.test/v1/messages"
    );
    assert_eq!(captured.headers.auth_header_name(), "x-api-key");
    assert_eq!(captured.headers.version_header_name(), "anthropic-version");
    assert_eq!(
        captured.headers.api_key_ref.as_deref(),
        Some("env:ANTHROPIC_API_KEY")
    );
    assert_eq!(captured.headers.anthropic_version, "2023-06-01");
    assert_eq!(captured.timeout, Duration::from_millis(8_000));
    assert!(!captured.streaming);
    assert!(!captured.body.contains("Authorization"));
    assert!(!captured.body.contains("ANTHROPIC_API_KEY"));

    let body: Value = serde_json::from_str(&captured.body).expect("valid request JSON");
    assert_eq!(body["model"], "claude-fixture");
    assert_eq!(body["max_tokens"], 777);
    assert_eq!(body["stream"], false);
    assert_eq!(body["system"], "system contract");
    assert_eq!(body["messages"][0]["role"], "user");
    assert_eq!(body["messages"][0]["content"][0]["type"], "text");
    assert_eq!(
        body["messages"][0]["content"][0]["text"],
        "inspect repository"
    );
}

#[test]
fn maps_developer_prompt_into_redacted_anthropic_system_field() {
    let transport = FakeTransport::response(&response_body(
        r#"{"decision":"complete_loop","summary":"done"}"#,
    ));
    let captured = transport.captured.clone();
    let adapter = AnthropicAdapter::new(
        "anthropic",
        "https://fixture.example.test/v1",
        transport,
        Some("keychain:anthropic".into()),
    );

    adapter
        .complete(ProviderRequest {
            model: "claude-fixture".into(),
            messages: vec![
                ProviderMessage::system("system contract"),
                ProviderMessage {
                    role: "developer".into(),
                    content: "developer password=synthetic-developer-secret".into(),
                },
                ProviderMessage::user("inspect repository"),
            ],
            auth_ref: None,
            timeout_ms: 30_000,
            stream: false,
        })
        .expect("fixture response succeeds");

    let captured_request = captured
        .lock()
        .expect("capture lock")
        .clone()
        .expect("captured request");
    let body: Value = serde_json::from_str(&captured_request.body).expect("valid request JSON");
    assert_eq!(
        body["system"],
        "system contract\ndeveloper password=[REDACTED:PASSWORD]"
    );
    assert!(!captured_request.body.contains("synthetic-developer-secret"));
    assert_eq!(body["messages"][0]["role"], "user");
}

#[test]
fn model_adapter_parses_only_the_decision_envelope() {
    let adapter = AnthropicAdapter::new(
        "anthropic",
        "http://localhost:4318",
        FakeTransport::response(&response_body(
            r#"{"decision":"request_human","summary":"manual review"}"#,
        )),
        Some("secret-ref:anthropic".into()),
    );
    let response = ModelAdapter::complete(
        &adapter,
        ModelRequest {
            model_id: "claude-fixture".into(),
            goal_id: "goal-1".into(),
            loop_run_id: "loop-1".into(),
            step_id: "step-1".into(),
            objective: "inspect repository".into(),
            observation: "read-only evidence".into(),
        },
    )
    .expect("model adapter succeeds");
    assert_eq!(response.decision, ModelDecision::RequestHuman);
    assert_eq!(response.summary, "manual review");
}

#[test]
fn model_adapter_action_entry_point_preserves_valid_action_and_rejects_unsafe_shapes() {
    let valid = r#"{"decision":"continue_observation","summary":"inspect","action":{"schema_version":1,"action_id":"action-1","tool_id":"git_status","parameters":{"path":"README.md"},"path_scope":{"root":"/workspace","allowed_paths":["README.md"]},"verification":{"verifier_tool_id":"markdown_link_check","parameters":{"path":"README.md"}}}}"#;
    let adapter = AnthropicAdapter::new(
        "anthropic",
        "http://localhost:4318",
        FakeTransport::response(&response_body(valid)),
        None,
    );
    let request = ModelRequest {
        model_id: "claude-fixture".into(),
        goal_id: "goal-1".into(),
        loop_run_id: "loop-1".into(),
        step_id: "step-1".into(),
        objective: "inspect repository".into(),
        observation: "read-only evidence".into(),
    };
    let response = adapter
        .complete_with_action(request.clone())
        .expect("valid structured action response");
    assert_eq!(response.decision, ModelDecision::ContinueObservation);
    assert_eq!(response.summary, "inspect");
    assert_eq!(
        response.action.expect("action retained").tool_id,
        "git_status"
    );

    let unsafe_cases = [
        r#"{"decision":"continue_observation","summary":"bad","action":{"schema_version":1,"action_id":"action-1","tool_id":"git_status","parameters":{"command":"git status"},"path_scope":{"root":"/workspace","allowed_paths":["README.md"]},"verification":{"verifier_tool_id":"markdown_link_check","parameters":{"path":"README.md"}}}}"#,
        r#"{"decision":"continue_observation","summary":"bad","action":{"schema_version":1,"action_id":"action-1","tool_id":"git_status","parameters":{"path":"README.md"},"path_scope":{"root":"/workspace","allowed_paths":["README.md"]}}}"#,
        r#"{"decision":"continue_observation","summary":"bad","action":{"schema_version":1,"action_id":"action-1","tool_id":"git_status","parameters":{"path":"README.md"},"path_scope":{"root":"/workspace","allowed_paths":["README.md"]},"verification":{"verifier_tool_id":"markdown_link_check","parameters":{"path":"README.md"}},"unexpected":true}}"#,
    ];
    let reasons = [
        DecisionOutputRejection::ActionRejected,
        DecisionOutputRejection::EnvelopeInvalid,
        DecisionOutputRejection::EnvelopeInvalid,
    ];
    assert_eq!(unsafe_cases.len(), reasons.len());
    for (content, reason) in unsafe_cases.into_iter().zip(reasons) {
        let adapter = AnthropicAdapter::new(
            "anthropic",
            "http://localhost:4318",
            FakeTransport::response(&response_body(content)),
            None,
        );
        assert_eq!(
            adapter.complete_with_action(request.clone()),
            Err(ModelAdapterError::DecisionOutputRejected { reason })
        );
    }
}

#[test]
fn anthropic_model_summary_is_redacted_before_returning_to_controller() {
    let content = r#"{"decision":"continue_observation","summary":"ready password=synthetic-anthropic-password"}"#;
    let adapter = AnthropicAdapter::new(
        "anthropic",
        "http://localhost:4318",
        FakeTransport::response(&response_body(content)),
        None,
    );
    let request = ModelRequest {
        model_id: "claude-fixture".into(),
        goal_id: "goal-1".into(),
        loop_run_id: "loop-1".into(),
        step_id: "step-1".into(),
        objective: "inspect repository".into(),
        observation: "read-only evidence".into(),
    };
    let response = adapter
        .complete_with_action(request.clone())
        .expect("valid decision envelope");
    assert!(response.summary.starts_with("ready "));
    assert!(!response.summary.contains("synthetic-anthropic-password"));
    assert!(response.summary.contains("[REDACTED:"));

    let legacy = ModelAdapter::complete(&adapter, request).expect("legacy decision envelope");
    assert_eq!(legacy.summary, response.summary);
}

#[test]
fn decision_output_rejections_are_typed_and_metadata_only_for_both_entry_points() {
    let request = ModelRequest {
        model_id: "claude-fixture".into(),
        goal_id: "goal-1".into(),
        loop_run_id: "loop-1".into(),
        step_id: "step-1".into(),
        objective: "inspect repository".into(),
        observation: "read-only evidence".into(),
    };
    for (content, reason) in [
        (
            "fixture-response-body-not-json".to_owned(),
            DecisionOutputRejection::JsonSyntaxInvalid,
        ),
        (
            r#"{"decision":"complete_loop","summary":"fixture-response-body""#.to_owned(),
            DecisionOutputRejection::JsonSyntaxInvalid,
        ),
        (
            r#"{"decision":"fixture-response-body","summary":"done"}"#.to_owned(),
            DecisionOutputRejection::EnvelopeInvalid,
        ),
        (
            r#"{"decision":"complete_loop","summary":"done","unexpected":"fixture-response-body"}"#.to_owned(),
            DecisionOutputRejection::EnvelopeInvalid,
        ),
        (
            r#"{"decision":"complete_loop","summary":" "}"#.to_owned(),
            DecisionOutputRejection::EmptySummary,
        ),
        (
            serde_json::json!({
                "decision": "complete_loop",
                "summary": format!("fixture-response-body{}", "x".repeat(steerbox::redaction::DEFAULT_MAX_INPUT_BYTES)),
            })
            .to_string(),
            DecisionOutputRejection::SummaryRedactionRejected,
        ),
    ] {
        let adapter = AnthropicAdapter::new(
            "anthropic",
            "https://fixture.example.test",
            FakeTransport::response(&response_body(&content)),
            None,
        );
        for error in [
            ModelAdapter::complete(&adapter, request.clone())
                .expect_err("legacy parser must reject invalid output"),
            adapter
                .complete_with_action(request.clone())
                .expect_err("action parser must reject invalid output"),
        ] {
            assert_eq!(error, ModelAdapterError::DecisionOutputRejected { reason });
            assert!(!format!("{error}\n{error:?}").contains("fixture-response-body"));
        }
    }
}

#[test]
fn actionful_rejections_preserve_first_failure_and_hide_unsafe_verification_content() {
    let request = ModelRequest {
        model_id: "claude-fixture".into(),
        goal_id: "goal-1".into(),
        loop_run_id: "loop-1".into(),
        step_id: "step-1".into(),
        objective: "inspect repository".into(),
        observation: "read-only evidence".into(),
    };
    for (decision, summary, verification_parameters, reason) in [
        (
            "complete_loop",
            " ",
            serde_json::json!({"shell": "fixture-unsafe-verification-body"}),
            DecisionOutputRejection::EmptySummary,
        ),
        (
            "fixture-unknown-decision",
            "fixture-unsafe-summary-body",
            serde_json::json!({"shell": "fixture-unsafe-verification-body"}),
            DecisionOutputRejection::EnvelopeInvalid,
        ),
        (
            "complete_loop",
            "fixture-unsafe-summary-body",
            serde_json::json!({"shell": "fixture-unsafe-verification-body"}),
            DecisionOutputRejection::ActionRejected,
        ),
        (
            "complete_loop",
            "fixture-unsafe-summary-body",
            serde_json::json!({"path": "../fixture-unsafe-verification-body"}),
            DecisionOutputRejection::ActionRejected,
        ),
        (
            "complete_loop",
            "fixture-unsafe-summary-body",
            serde_json::json!({"token": "fixture-unsafe-verification-body"}),
            DecisionOutputRejection::ActionRejected,
        ),
    ] {
        let content = serde_json::json!({
            "decision": decision,
            "summary": summary,
            "action": {
                "schema_version": 1,
                "action_id": "action-1",
                "tool_id": "git_status",
                "parameters": {"path": "README.md"},
                "path_scope": {"root": "/workspace", "allowed_paths": ["README.md"]},
                "verification": {
                    "verifier_tool_id": "markdown_link_check",
                    "parameters": verification_parameters,
                },
            },
        })
        .to_string();
        let adapter = AnthropicAdapter::new(
            "anthropic",
            "https://fixture.example.test",
            FakeTransport::response(&response_body(&content)),
            None,
        );
        let error = adapter
            .complete_with_action(request.clone())
            .expect_err("unsafe actionful output must fail closed");
        assert_eq!(error, ModelAdapterError::DecisionOutputRejected { reason });
        let diagnostic = format!("{error}\n{error:?}");
        for raw_content in [
            "fixture-unknown-decision",
            "fixture-unsafe-summary-body",
            "fixture-unsafe-verification-body",
        ] {
            assert!(!diagnostic.contains(raw_content));
        }
    }
}

#[test]
fn messages_accepts_reasoning_blocks_around_one_decision_text_block() {
    let decision = r#"{"decision":"complete_loop","summary":"done"}"#;
    let body = serde_json::json!({
        "id": "msg_reasoning",
        "type": "message",
        "role": "assistant",
        "model": "claude-fixture",
        "content": [
            {"type": "thinking", "thinking": "private reasoning", "signature": "signed"},
            {"type": "text", "text": decision},
            {"type": "redacted_thinking", "data": "opaque"}
        ],
        "stop_reason": "end_turn",
        "stop_sequence": null,
        "usage": {"input_tokens": 7, "output_tokens": 5}
    })
    .to_string();
    let adapter = AnthropicAdapter::new(
        "anthropic",
        "https://fixture.example.test",
        FakeTransport::response(&body),
        None,
    );
    let model_request = ModelRequest {
        model_id: "claude-fixture".into(),
        goal_id: "goal-1".into(),
        loop_run_id: "loop-1".into(),
        step_id: "step-1".into(),
        objective: "inspect repository".into(),
        observation: "read-only evidence".into(),
    };
    let response = ModelAdapter::complete_with_action(&adapter, model_request)
        .expect("reasoning blocks are non-executable");
    assert_eq!(response.decision, ModelDecision::CompleteLoop);
    assert_eq!(response.summary, "done");
    assert!(!format!("{response:?}").contains("private reasoning"));

    let mut duplicate = serde_json::from_str::<Value>(&body).unwrap();
    duplicate["content"] = serde_json::json!([
        {"type": "text", "text": decision},
        {"type": "text", "text": decision}
    ]);
    let duplicate = AnthropicAdapter::new(
        "anthropic",
        "https://fixture.example.test",
        FakeTransport::response(&duplicate.to_string()),
        None,
    );
    assert_eq!(
        duplicate.complete(request()).unwrap_err(),
        AnthropicAdapterError::ResponseParse
    );

    let mut unknown = serde_json::from_str::<Value>(&body).unwrap();
    unknown["content"] = serde_json::json!([
        {"type": "thinking", "thinking": "private reasoning", "signature": "signed"},
        {"type": "text", "text": decision},
        {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "opaque"}}
    ]);
    let unknown = AnthropicAdapter::new(
        "anthropic",
        "https://fixture.example.test",
        FakeTransport::response(&unknown.to_string()),
        None,
    );
    assert!(matches!(
        unknown.complete(request()).unwrap_err(),
        AnthropicAdapterError::GenerationRejected(_)
    ));

    let mut no_text = serde_json::from_str::<Value>(&body).unwrap();
    no_text["content"] = serde_json::json!([
        {"type": "thinking", "thinking": "private reasoning", "signature": "signed"}
    ]);
    let no_text = AnthropicAdapter::new(
        "anthropic",
        "https://fixture.example.test",
        FakeTransport::response(&no_text.to_string()),
        None,
    );
    assert_eq!(
        no_text.complete(request()).unwrap_err(),
        AnthropicAdapterError::ResponseParse
    );

    let mut blank_text = serde_json::from_str::<Value>(&body).unwrap();
    blank_text["content"] = serde_json::json!([
        {"type": "thinking", "thinking": "private reasoning", "signature": "signed"},
        {"type": "text", "text": "   "}
    ]);
    let blank_text = AnthropicAdapter::new(
        "anthropic",
        "https://fixture.example.test",
        FakeTransport::response(&blank_text.to_string()),
        None,
    );
    assert_eq!(
        blank_text.complete(request()).unwrap_err(),
        AnthropicAdapterError::ResponseParse
    );
}

#[test]
fn rejects_streaming_and_malformed_or_empty_content() {
    let mut streaming = request();
    streaming.stream = true;
    let adapter = AnthropicAdapter::new(
        "anthropic",
        "https://fixture.example.test",
        FakeTransport::response(&response_body("unused")),
        None,
    );
    assert_eq!(
        adapter.complete(streaming).unwrap_err(),
        AnthropicAdapterError::StreamingUnsupported
    );

    let malformed = AnthropicAdapter::new(
        "anthropic",
        "https://fixture.example.test",
        FakeTransport::response("not-json"),
        None,
    );
    assert_eq!(
        malformed.complete(request()).unwrap_err(),
        AnthropicAdapterError::ResponseParse
    );

    let empty = AnthropicAdapter::new(
        "anthropic",
        "https://fixture.example.test",
        FakeTransport::response(&response_body("   ")),
        None,
    );
    assert_eq!(
        empty.complete(request()).unwrap_err(),
        AnthropicAdapterError::ResponseParse
    );

    let streaming_body = AnthropicAdapter::new(
        "anthropic",
        "https://fixture.example.test",
        FakeTransport::response("data: {\"type\":\"message_start\"}"),
        None,
    );
    assert_eq!(
        streaming_body.complete(request()).unwrap_err(),
        AnthropicAdapterError::StreamingUnsupported
    );
}

#[test]
fn classifies_statuses_without_exposing_upstream_body_or_credentials() {
    let secret_body = "provider-secret-body-and-api-key=do-not-return";
    for (status, expected) in [
        (
            400,
            AnthropicAdapterError::InvalidRequest {
                reason: "provider rejected the request",
            },
        ),
        (401, AnthropicAdapterError::Authentication),
        (403, AnthropicAdapterError::Permission),
        (408, AnthropicAdapterError::Timeout),
        (429, AnthropicAdapterError::RateLimit),
        (500, AnthropicAdapterError::Upstream),
    ] {
        let adapter = AnthropicAdapter::new(
            "anthropic",
            "https://fixture.example.test",
            FakeTransport::status(status, secret_body),
            Some("env:ANTHROPIC_API_KEY".into()),
        );
        let error = adapter.complete(request()).unwrap_err();
        assert_eq!(error, expected);
        assert!(!error.to_string().contains("provider-secret"));
        assert!(!error.to_string().contains("ANTHROPIC_API_KEY"));
    }
}

#[test]
fn rejects_auth_material_and_keeps_transport_errors_generic() {
    let invalid = AnthropicAdapter::new(
        "anthropic",
        "https://fixture.example.test",
        FakeTransport::response(&response_body("unused")),
        Some("env:sk-real-secret".into()),
    );
    let error = invalid.complete(request()).unwrap_err();
    assert!(matches!(
        error,
        AnthropicAdapterError::InvalidRequest { .. }
    ));
    assert!(!error.to_string().contains("sk-real-secret"));

    struct ErrorTransport;
    impl AnthropicTransport for ErrorTransport {
        fn send(
            &self,
            _: &str,
            _: &AnthropicHeaders,
            _: &str,
            _: Duration,
            _: bool,
        ) -> Result<TransportResponse, AnthropicTransportError> {
            Err(AnthropicTransportError::Credential)
        }
    }

    let adapter = AnthropicAdapter::new(
        "anthropic",
        "https://fixture.example.test",
        ErrorTransport,
        Some("secret-ref:anthropic".into()),
    );
    assert_eq!(
        adapter.complete(request()).unwrap_err(),
        AnthropicAdapterError::Authentication
    );
}
