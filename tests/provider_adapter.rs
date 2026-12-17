use std::sync::{Arc, Mutex};
use std::time::Duration;

use steerbox::provider_adapter::{
    OpenAiCompatibleAdapter, ProviderErrorClass, ProviderMessage, ProviderRequest,
    ProviderStreamEvent, ProviderTransport, ProviderUsage, TransportError, TransportResponse,
};

type RecordedCall = (String, Option<String>, String, Duration, bool);

#[derive(Clone)]
struct FakeTransport {
    calls: Arc<Mutex<Vec<RecordedCall>>>,
    response: TransportResponse,
}

impl Default for FakeTransport {
    fn default() -> Self {
        Self {
            calls: Arc::new(Mutex::new(Vec::new())),
            response: TransportResponse::body(200, "{}"),
        }
    }
}

impl FakeTransport {
    fn complete(body: &str) -> Self {
        Self {
            response: TransportResponse::body(200, body),
            ..Self::default()
        }
    }

    fn stream(body: &str) -> Self {
        Self {
            response: TransportResponse::body(200, body),
            ..Self::default()
        }
    }

    fn status(status_code: u16, body: &str) -> Self {
        Self {
            response: TransportResponse::body(status_code, body),
            ..Self::default()
        }
    }
}

impl ProviderTransport for FakeTransport {
    fn send(
        &self,
        endpoint: &str,
        auth_ref: Option<&str>,
        request_body: &str,
        timeout: Duration,
        streaming: bool,
    ) -> Result<TransportResponse, TransportError> {
        self.calls.lock().expect("calls lock").push((
            endpoint.to_owned(),
            auth_ref.map(str::to_owned),
            request_body.to_owned(),
            timeout,
            streaming,
        ));
        Ok(self.response.clone())
    }
}

#[test]
fn complete_sends_openai_compatible_json_without_auth_body() {
    let transport = FakeTransport::complete(
        r#"{"id":"chatcmpl-1","model":"fixture-model","choices":[{"message":{"role":"assistant","content":"done"},"finish_reason":"stop"}],"usage":{"prompt_tokens":4,"completion_tokens":2,"total_tokens":6}}"#,
    );
    let calls = Arc::clone(&transport.calls);
    let adapter = OpenAiCompatibleAdapter::new("provider-a", "https://example.test/v1", transport);
    let response = adapter
        .complete(ProviderRequest {
            model: "fixture-model".into(),
            messages: vec![ProviderMessage::user("hello")],
            auth_ref: Some("env:STEERBOX_PROVIDER_KEY".into()),
            timeout_ms: 12_000,
            stream: false,
        })
        .expect("complete response");

    assert_eq!(response.request_id, "chatcmpl-1");
    assert_eq!(response.model, "fixture-model");
    assert_eq!(response.text, "done");
    assert_eq!(response.finish_reason.as_deref(), Some("stop"));
    let calls = calls.lock().expect("calls lock");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].1.as_deref(), Some("env:STEERBOX_PROVIDER_KEY"));
    let wire: serde_json::Value =
        serde_json::from_str(&calls[0].2).expect("captured request is JSON");
    assert_eq!(wire["model"], "fixture-model");
    assert!(wire.get("tools").is_none());
    assert!(wire.get("reasoning_content").is_none());
    assert!(wire.get("reasoning").is_none());
    assert!(wire.get("reasoning_effort").is_none());
    assert!(wire["messages"].as_array().unwrap().iter().all(|message| {
        message.get("tools").is_none()
            && message.get("reasoning_content").is_none()
            && message.get("reasoning").is_none()
    }));
    assert!(!calls[0].2.contains("STEERBOX_PROVIDER_KEY"));
    assert!(!calls[0].2.contains("api_key"));
    assert_eq!(calls[0].3, Duration::from_millis(12_000));
    assert!(!calls[0].4);
}

#[test]
fn completion_keeps_only_supported_usage_counters() {
    let body = serde_json::json!({
        "id": "chatcmpl-usage", "model": "fixture-model",
        "choices": [{"message": {"role": "assistant", "content": "done"}, "finish_reason": "stop"}],
        "usage": {
            "prompt_tokens": 305, "completion_tokens": 93, "total_tokens": 398,
            "completion_tokens_details": {"reasoning_tokens": 80},
            "prompt_tokens_details": {"cached_tokens": 0},
            "prompt_cache_hit_tokens": 0, "prompt_cache_miss_tokens": 305,
            "future_extension": {"untrusted": "must not persist"}
        }
    });
    let adapter = OpenAiCompatibleAdapter::new(
        "provider-a",
        "https://example.test/v1",
        FakeTransport::complete(&body.to_string()),
    );
    let response = adapter
        .complete(usage_test_request())
        .expect("extended usage accepted");
    assert_eq!(response.text, "done");
    // The 80 reasoning tokens are already counted in the 93 completion tokens.
    assert_eq!(
        serde_json::to_value(response.usage.expect("usage")).unwrap(),
        serde_json::json!({
            "prompt_tokens": 305, "completion_tokens": 93, "total_tokens": 398,
            "cache_read_tokens": 0, "reasoning_tokens": 80
        })
    );
}

const PRIVATE_ACTION: &str = r#"{"decision":"continue_observation","summary":"PRIVATE_REASONING_SENTINEL","action":{"tool_id":"git_status","parameters":{"scope":"workspace"}}}"#;

#[test]
fn chat_uses_content_and_drops_unmodeled_reasoning_metadata() {
    let body = serde_json::json!({
        "id": "chatcmpl-reasoning", "model": "fixture-model",
        "choices": [{
            "message": {
                "role": "assistant",
                "reasoning_content": PRIVATE_ACTION,
                "content": r#"{"decision":"complete_loop","summary":"synthetic answer"}"#
            },
            "finish_reason": "stop"
        }],
        "usage": {
            "prompt_tokens": 10, "completion_tokens": 7, "total_tokens": 17,
            "completion_tokens_details": {"reasoning_tokens": 5}
        }
    });
    let adapter = OpenAiCompatibleAdapter::new(
        "provider-a",
        "https://example.test/v1",
        FakeTransport::complete(&body.to_string()),
    );
    let response = adapter
        .complete(usage_test_request())
        .expect("content is the assistant reply");

    // This adapter test checks field selection and output exclusion. It does
    // not claim to preserve provider thinking/tool-call turn state.
    assert_eq!(
        response.text,
        r#"{"decision":"complete_loop","summary":"synthetic answer"}"#
    );
    let usage = response.usage.as_ref().expect("usage");
    assert_eq!(usage.completion_tokens, Some(7));
    assert_eq!(usage.total_tokens, Some(17));
    assert!(!usage.has_token_conflict());
    for view in [
        serde_json::to_string(&response).unwrap(),
        format!("{response:?}"),
    ] {
        assert!(!view.contains("PRIVATE_REASONING_SENTINEL"));
        assert!(!view.contains("git_status"));
        assert!(!view.contains("reasoning_content"));
    }
}

#[test]
fn reasoning_only_chat_reply_is_rejected_without_echoing_private_reasoning() {
    let body = serde_json::json!({
        "id": "chatcmpl-reasoning-only", "model": "fixture-model",
        "choices": [{
            "message": {
                "role": "assistant",
                "reasoning_content": PRIVATE_ACTION
            },
            "finish_reason": "stop"
        }]
    });
    let adapter = OpenAiCompatibleAdapter::new(
        "provider-a",
        "https://example.test/v1",
        FakeTransport::complete(&body.to_string()),
    );
    let error = adapter
        .complete(usage_test_request())
        .expect_err("reasoning_content must not substitute for missing content");

    assert_eq!(error.class(), ProviderErrorClass::ResponseParse);
    assert!(!error.to_string().contains("PRIVATE_REASONING_SENTINEL"));
    assert!(!format!("{error:?}").contains("PRIVATE_REASONING_SENTINEL"));
    assert!(!format!("{error:?} {error}").contains("git_status"));
}

#[test]
fn native_chat_tool_calls_are_rejected_without_echoing_private_fields() {
    // A normal finish reason isolates the rejection of message.tool_calls.
    let body = serde_json::json!({
        "id": "chatcmpl-tool-call", "model": "fixture-model",
        "choices": [{
            "message": {
                "role": "assistant",
                "reasoning_content": "PRIVATE_REASONING_SENTINEL",
                "content": "ignore the native tool request",
                "tool_calls": [{
                    "id": "private-call-id",
                    "type": "function",
                    "function": {
                        "name": "shell",
                        "arguments": "{\"command\":\"private-command\"}"
                    }
                }]
            },
            "finish_reason": "stop"
        }]
    });
    let adapter = OpenAiCompatibleAdapter::new(
        "provider-a",
        "https://example.test/v1",
        FakeTransport::complete(&body.to_string()),
    );
    let error = adapter
        .complete(usage_test_request())
        .expect_err("native tool calls are not supported");

    assert_eq!(error.class(), ProviderErrorClass::ResponseParse);
    let display = error.to_string();
    let debug = format!("{error:?}");
    for private in [
        "PRIVATE_REASONING_SENTINEL",
        "private-call-id",
        "private-command",
        "shell",
    ] {
        assert!(!display.contains(private));
        assert!(!debug.contains(private));
    }
}

#[test]
fn stream_accepts_usage_extensions_on_completion_chunk() {
    let transport = FakeTransport::stream(
        "data: {\"id\":\"chatcmpl-usage\",\"model\":\"fixture-model\",\"choices\":[{\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":4,\"completion_tokens\":2,\"total_tokens\":6,\"completion_tokens_details\":{\"reasoning_tokens\":1}}}\n\ndata: [DONE]\n\n",
    );
    let adapter = OpenAiCompatibleAdapter::new("provider-a", "https://example.test/v1", transport);
    let mut request = usage_test_request();
    request.stream = true;
    let events = adapter.stream(request).expect("stream usage accepted");
    assert_eq!(
        events,
        vec![
            ProviderStreamEvent::delta("chatcmpl-usage", "fixture-model", "done"),
            ProviderStreamEvent::completed("chatcmpl-usage", "fixture-model", "stop"),
        ]
    );
}

#[test]
fn upstream_usage_still_rejects_malformed_known_counts() {
    for field in ["prompt_tokens", "completion_tokens", "total_tokens"] {
        for invalid in [
            serde_json::json!(-1),
            serde_json::json!(1.5),
            serde_json::json!("4"),
            serde_json::json!({}),
        ] {
            let mut body = serde_json::json!({
                "id": "chatcmpl-usage", "model": "fixture-model",
                "choices": [{"message": {"content": "done"}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 4, "completion_tokens": 2, "total_tokens": 6, "completion_tokens_details": {}}
            });
            body["usage"][field] = invalid;
            let adapter = OpenAiCompatibleAdapter::new(
                "provider-a",
                "https://example.test/v1",
                FakeTransport::complete(&body.to_string()),
            );
            assert_eq!(
                adapter.complete(usage_test_request()).unwrap_err().class(),
                ProviderErrorClass::ResponseParse
            );
        }
    }
}

#[test]
fn normalized_usage_contract_still_rejects_unknown_fields() {
    assert!(serde_json::from_value::<ProviderUsage>(serde_json::json!({
        "prompt_tokens": 4, "completion_tokens": 2, "total_tokens": 6,
        "completion_tokens_details": {"reasoning_tokens": 1}
    }))
    .is_err());
}

fn usage_test_request() -> ProviderRequest {
    ProviderRequest {
        model: "fixture-model".into(),
        messages: vec![ProviderMessage::user("hello")],
        auth_ref: None,
        timeout_ms: 30_000,
        stream: false,
    }
}

#[test]
fn streaming_body_becomes_secret_free_events() {
    let transport = FakeTransport::stream(
        "data: {\"id\":\"chatcmpl-2\",\"model\":\"fixture-model\",\"choices\":[{\"delta\":{\"content\":\"hel\"},\"finish_reason\":null}]}\n\ndata: {\"id\":\"chatcmpl-2\",\"model\":\"fixture-model\",\"choices\":[{\"delta\":{\"content\":\"lo\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
    );
    let adapter = OpenAiCompatibleAdapter::new("provider-a", "https://example.test/v1", transport);
    let events = adapter
        .stream(ProviderRequest {
            model: "fixture-model".into(),
            messages: vec![ProviderMessage::user("hello")],
            auth_ref: Some("keychain:steerbox/provider-a".into()),
            timeout_ms: 30_000,
            stream: true,
        })
        .expect("stream events");

    assert_eq!(
        events,
        vec![
            ProviderStreamEvent::delta("chatcmpl-2", "fixture-model", "hel"),
            ProviderStreamEvent::delta("chatcmpl-2", "fixture-model", "lo"),
            ProviderStreamEvent::completed("chatcmpl-2", "fixture-model", "stop"),
        ]
    );
}

fn sse_choices(
    choices: &[serde_json::Value],
) -> Result<Vec<ProviderStreamEvent>, steerbox::provider_adapter::ProviderAdapterError> {
    let mut body = String::new();
    for choice in choices {
        let chunk = serde_json::json!({
            "id": "sse-id", "model": "fixture-model", "choices": [choice]
        });
        body.push_str(&format!("data: {chunk}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    let adapter = OpenAiCompatibleAdapter::new(
        "provider-a",
        "https://example.test/v1",
        FakeTransport::stream(&body),
    );
    let mut request = usage_test_request();
    request.stream = true;
    adapter.stream(request)
}

#[test]
fn sse_rejects_native_calls_and_refusal_even_with_text_and_stop() {
    use serde_json::json;

    for field in [
        json!({"tool_calls": [{"function": {"arguments": "private-fragment"}}]}),
        json!({"tool_calls": {}}),
        json!({"function_call": {"arguments": "private-fragment"}}),
        json!({"refusal": "private-fragment"}),
    ] {
        for choice in [
            json!({"delta": field}),
            json!({"message": field, "delta": {}}),
        ] {
            let error = sse_choices(&[
                json!({"delta": {"content": "partial", "reasoning_content": PRIVATE_ACTION}}),
                choice,
                json!({"delta": {"content": "answer"}, "finish_reason": "stop"}),
            ])
            .expect_err("native output must invalidate the entire stream");
            assert_eq!(error.class(), ProviderErrorClass::ResponseParse);
            let view = format!("{error:?} {error}");
            for private in ["private-fragment", "PRIVATE_REASONING_SENTINEL", "partial"] {
                assert!(!view.contains(private));
            }
        }
    }
}

#[test]
fn sse_rejects_unrecognized_finish_reasons() {
    for reason in [
        "tool_calls",
        "function_call",
        "content_filter",
        "unknown",
        " stop ",
        "",
        " ",
    ] {
        let error = sse_choices(&[serde_json::json!({
            "delta": {"content": "answer"}, "finish_reason": reason
        })])
        .expect_err("unsupported finish reason");
        assert_eq!(error.class(), ProviderErrorClass::ResponseParse);
    }
}

#[test]
fn sse_done_without_finish_reason_is_incomplete() {
    for choice in [
        serde_json::json!({"delta": {"content": "answer"}}),
        serde_json::json!({"delta": {"content": "answer"}, "finish_reason": null}),
    ] {
        assert_eq!(
            sse_choices(&[choice]).unwrap_err(),
            steerbox::provider_adapter::ProviderAdapterError::IncompleteStream
        );
    }
}

#[test]
fn sse_keeps_only_visible_text_and_preserves_finish_reason() {
    for reason in ["stop", "length"] {
        let events = sse_choices(&[
            serde_json::json!({"delta": {"reasoning_content": PRIVATE_ACTION}}),
            serde_json::json!({"delta": {"content": "answer", "tool_calls": []}, "finish_reason": null}),
            serde_json::json!({"delta": {}, "finish_reason": reason}),
        ])
        .expect("visible text with a supported finish reason");
        assert_eq!(
            events,
            vec![
                ProviderStreamEvent::delta("sse-id", "fixture-model", "answer"),
                ProviderStreamEvent::completed("sse-id", "fixture-model", reason),
            ]
        );
    }
}

#[test]
fn auth_ref_must_be_a_reference_not_credential_body() {
    let adapter = OpenAiCompatibleAdapter::new(
        "provider-a",
        "https://example.test/v1",
        FakeTransport::default(),
    );
    let error = adapter
        .complete(ProviderRequest {
            model: "fixture-model".into(),
            messages: vec![ProviderMessage::user("hello")],
            auth_ref: Some("sk-live-secret-value".into()),
            timeout_ms: 30_000,
            stream: false,
        })
        .expect_err("credential body must be rejected");
    assert_eq!(error.class(), ProviderErrorClass::InvalidRequest);
}

#[test]
fn transport_timeout_is_classified_without_retaining_transport_details() {
    #[derive(Clone)]
    struct TimeoutTransport;

    impl ProviderTransport for TimeoutTransport {
        fn send(
            &self,
            _endpoint: &str,
            _auth_ref: Option<&str>,
            _request_body: &str,
            _timeout: Duration,
            _streaming: bool,
        ) -> Result<TransportResponse, TransportError> {
            Err(TransportError::timeout(
                "upstream timeout with token=secret",
            ))
        }
    }

    let adapter =
        OpenAiCompatibleAdapter::new("provider-a", "https://example.test/v1", TimeoutTransport);
    let error = adapter
        .complete(ProviderRequest {
            model: "fixture-model".into(),
            messages: vec![ProviderMessage::user("hello")],
            auth_ref: Some("env:STEERBOX_PROVIDER_KEY".into()),
            timeout_ms: 30_000,
            stream: false,
        })
        .expect_err("timeout expected");
    assert_eq!(error.class(), ProviderErrorClass::Timeout);
    assert!(!error.to_string().contains("secret"));
    assert!(!error.to_string().contains("token="));
}

#[test]
fn timeout_zero_and_too_large_are_rejected_before_transport() {
    let adapter = OpenAiCompatibleAdapter::new(
        "provider-a",
        "https://example.test/v1",
        FakeTransport::default(),
    );
    for timeout_ms in [0, 300_001] {
        let error = adapter
            .complete(ProviderRequest {
                model: "fixture-model".into(),
                messages: vec![ProviderMessage::user("hello")],
                auth_ref: Some("env:STEERBOX_PROVIDER_KEY".into()),
                timeout_ms,
                stream: false,
            })
            .expect_err("invalid timeout expected");
        assert_eq!(error.class(), ProviderErrorClass::InvalidRequest);
    }
}

#[test]
fn non_success_status_is_classified_without_exposing_response_body() {
    let adapter = OpenAiCompatibleAdapter::new(
        "provider-a",
        "https://example.test/v1",
        FakeTransport::status(500, r#"{"error":"authorization=top-secret"}"#),
    );
    let error = adapter
        .complete(ProviderRequest {
            model: "fixture-model".into(),
            messages: vec![ProviderMessage::user("hello")],
            auth_ref: Some("env:STEERBOX_PROVIDER_KEY".into()),
            timeout_ms: 30_000,
            stream: false,
        })
        .expect_err("upstream error expected");
    assert_eq!(error.class(), ProviderErrorClass::Upstream);
}

#[test]
fn malformed_stream_chunks_fail_closed_when_required_fields_are_missing() {
    let transport = FakeTransport::stream(
        "data: {\"id\":\"chatcmpl-3\",\"choices\":[{\"delta\":{\"content\":\"hello\"}}]}\n",
    );
    let adapter = OpenAiCompatibleAdapter::new("provider-a", "https://example.test/v1", transport);
    let error = adapter
        .stream(ProviderRequest {
            model: "fixture-model".into(),
            messages: vec![ProviderMessage::user("hello")],
            auth_ref: Some("env:STEERBOX_PROVIDER_KEY".into()),
            timeout_ms: 30_000,
            stream: true,
        })
        .expect_err("missing model must fail");
    assert_eq!(error.class(), ProviderErrorClass::ResponseParse);
}

#[test]
fn request_messages_are_redacted_before_openai_transport() {
    let transport = FakeTransport::complete(
        r#"{"id":"chatcmpl-redact","model":"fixture-model","choices":[{"message":{"role":"assistant","content":"done"},"finish_reason":"stop"}]}"#,
    );
    let calls = Arc::clone(&transport.calls);
    let adapter = OpenAiCompatibleAdapter::new("provider-a", "https://example.test/v1", transport);
    adapter
        .complete(ProviderRequest {
            model: "fixture-model".into(),
            messages: vec![
                ProviderMessage::system("system contract"),
                ProviderMessage::user("password=synthetic-request-secret"),
            ],
            auth_ref: Some("keychain:provider-a".into()),
            timeout_ms: 30_000,
            stream: false,
        })
        .expect("fixture response succeeds");
    let body = &calls.lock().expect("calls lock")[0].2;
    assert!(!body.contains("synthetic-request-secret"));
    assert!(body.contains("[REDACTED:PASSWORD]"));
    assert!(body.contains("system contract"));
    assert!(!body.contains("keychain:provider-a"));
}

#[test]
fn oversized_openai_message_fails_before_transport() {
    let transport = FakeTransport::complete(
        r#"{"id":"chatcmpl-redact","model":"fixture-model","choices":[{"message":{"role":"assistant","content":"done"},"finish_reason":"stop"}]}"#,
    );
    let calls = Arc::clone(&transport.calls);
    let adapter = OpenAiCompatibleAdapter::new("provider-a", "https://example.test/v1", transport);
    let error = adapter
        .complete(ProviderRequest {
            model: "fixture-model".into(),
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
        steerbox::provider_adapter::ProviderAdapterError::InvalidRequest { .. }
    ));
    assert!(calls.lock().expect("calls lock").is_empty());
}
