use serde_json::{json, Value};
use std::time::Duration;
use steerbox::anthropic_adapter::{
    AnthropicAdapter, AnthropicHeaders, AnthropicTransport, AnthropicTransportError,
};
use steerbox::provider_adapter::{
    OpenAiCompatibleAdapter, OpenAiWireProtocol, ProviderMessage, ProviderRequest,
    ProviderTransport, ProviderUsage, TransportError, TransportResponse,
};

struct Reply(Value);

impl ProviderTransport for Reply {
    fn send(
        &self,
        _: &str,
        _: Option<&str>,
        _: &str,
        _: Duration,
        _: bool,
    ) -> Result<TransportResponse, TransportError> {
        Ok(TransportResponse::body(200, self.0.to_string()))
    }
}

impl AnthropicTransport for Reply {
    fn send(
        &self,
        _: &str,
        _: &AnthropicHeaders,
        _: &str,
        _: Duration,
        _: bool,
    ) -> Result<TransportResponse, AnthropicTransportError> {
        Ok(TransportResponse::body(200, self.0.to_string()))
    }
}

fn request() -> ProviderRequest {
    ProviderRequest {
        model: "fixture".into(),
        messages: vec![ProviderMessage::user("hello")],
        auth_ref: None,
        timeout_ms: 1000,
        stream: false,
    }
}

fn chat(mut usage: Value) -> ProviderUsage {
    usage["prompt_tokens"] = json!(10);
    usage["completion_tokens"] = json!(2);
    usage["total_tokens"] = json!(12);
    let reply = Reply(json!({
        "id":"chat", "model":"fixture", "usage":usage,
        "choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]
    }));
    OpenAiCompatibleAdapter::new("fixture", "https://example.test/v1", reply)
        .complete(request())
        .unwrap()
        .usage
        .unwrap()
}

#[test]
fn reasoning_is_an_optional_subset_of_output_not_an_extra_charge() {
    for (count, expected) in [
        (json!(2), json!(2)),
        (json!(0), json!(0)),
        (json!(3), Value::Null),
        (json!(-1), Value::Null),
        (json!("1"), Value::Null),
        (Value::Null, Value::Null),
    ] {
        let usage = chat(json!({"completion_tokens_details":{"reasoning_tokens":count}}));
        assert_eq!(json!(usage)["reasoning_tokens"], expected);
        assert_eq!(usage.completion_tokens, Some(2));
        assert_eq!(usage.total_tokens, Some(12));
    }
}

#[test]
fn duplicate_reasoning_counts_do_not_poison_the_reply_or_the_output_total() {
    struct Raw(&'static str);
    impl ProviderTransport for Raw {
        fn send(
            &self,
            _: &str,
            _: Option<&str>,
            _: &str,
            _: Duration,
            _: bool,
        ) -> Result<TransportResponse, TransportError> {
            Ok(TransportResponse::body(200, self.0.to_owned()))
        }
    }

    for (protocol, body) in [
        (
            OpenAiWireProtocol::ChatCompletions,
            r#"{"id":"chat","model":"fixture",
                "choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":10,"completion_tokens":2,"total_tokens":12,
                "completion_tokens_details":{"reasoning_tokens":2,"reasoning_tokens":1}}}"#,
        ),
        (
            OpenAiWireProtocol::Responses,
            r#"{"object":"response","id":"resp","model":"fixture","status":"completed",
                "output":[{"type":"message","role":"assistant","status":"completed",
                "content":[{"type":"output_text","text":"ok"}]}],
                "usage":{"input_tokens":10,"output_tokens":2,"total_tokens":12,
                "output_tokens_details":{"reasoning_tokens":2,"reasoning_tokens":1}}}"#,
        ),
    ] {
        let usage = OpenAiCompatibleAdapter::new("fixture", "https://example.test/v1", Raw(body))
            .with_wire_protocol(protocol)
            .complete(request())
            .unwrap()
            .usage
            .unwrap();
        assert_eq!(usage.reasoning_tokens, None);
        assert_eq!(usage.completion_tokens, Some(2));
        assert_eq!(usage.total_tokens, Some(12));
    }
}

#[test]
fn chat_counts_the_same_read_once_and_discards_conflicts() {
    for (details, relay, expected) in [
        (json!({"cached_tokens":4}), Value::Null, Some(4)),
        (Value::Null, json!(3), Some(3)),
        (json!({"cached_tokens":4}), json!(4), Some(4)),
        (json!({"cached_tokens":4}), json!(5), None),
        (json!({"cached_tokens":11}), json!(-1), None),
        (json!({"cached_tokens":"bad"}), json!(2), Some(2)),
    ] {
        let usage = chat(json!({
            "prompt_tokens_details":details, "prompt_cache_hit_tokens":relay
        }));
        assert_eq!(usage.prompt_tokens, Some(10));
        assert_eq!(usage.total_tokens, Some(12));
        assert_eq!(usage.cache_read_tokens, expected);
        assert_eq!(usage.cache_write_tokens, None);
    }
}

#[test]
fn chat_cross_checks_inclusive_prompt_against_relay_misses_without_inferring_hits() {
    for (hit, miss, expected) in [
        (json!(0), json!(10), Some(0)),
        (json!(4), json!(6), Some(4)),
        (json!(10), json!(0), Some(10)),
        (json!(4), json!(7), None),
        (json!(4), json!(5), None),
        (json!(4), json!(u64::MAX), None),
        (json!(4), json!("6"), None),
        (json!(4), json!(-1), None),
        (json!(4), Value::Null, Some(4)),
        (Value::Null, json!(6), None),
    ] {
        let usage = chat(json!({
            "prompt_cache_hit_tokens": hit, "prompt_cache_miss_tokens": miss,
        }));
        assert_eq!(usage.cache_read_tokens, expected, "hit={hit}, miss={miss}");
        assert_eq!(usage.cache_write_tokens, None);
        assert_eq!(usage.prompt_tokens, Some(10));
        assert_eq!(usage.completion_tokens, Some(2));
        assert_eq!(usage.total_tokens, Some(12));
    }
    let contradictory = chat(json!({
        "prompt_tokens_details": {"cached_tokens": 4}, "prompt_cache_miss_tokens": 7
    }));
    assert_eq!(contradictory.cache_read_tokens, None);
}

#[test]
fn missing_cache_fields_round_trip_and_zero_remains_known() {
    let legacy = json!({"prompt_tokens":10,"completion_tokens":2,"total_tokens":12});
    let usage = chat(json!({}));
    assert_eq!(
        serde_json::from_value::<ProviderUsage>(legacy.clone()).unwrap(),
        usage
    );
    assert_eq!(json!(usage), legacy);
    let zero = chat(json!({"prompt_cache_hit_tokens":0}));
    assert_eq!(json!(zero)["cache_read_tokens"], 0);
}

#[test]
fn responses_keeps_inclusive_input_and_ignores_invalid_details() {
    for (cached, expected) in [
        (json!(6), Some(6)),
        (json!(0), Some(0)),
        (json!(11), None),
        (json!("bad"), None),
    ] {
        let reply = Reply(json!({
            "object":"response","id":"resp","model":"fixture","status":"completed",
            "output":[{"type":"message","role":"assistant","status":"completed",
                       "content":[{"type":"output_text","text":"ok"}]}],
            "usage":{"input_tokens":10,"output_tokens":2,"total_tokens":12,
                     "input_tokens_details":{"cached_tokens":cached},
                     "output_tokens_details":{"reasoning_tokens":1}}
        }));
        let usage = OpenAiCompatibleAdapter::new("fixture", "https://example.test/v1", reply)
            .with_wire_protocol(OpenAiWireProtocol::Responses)
            .complete(request())
            .unwrap()
            .usage
            .unwrap();
        assert_eq!(usage.cache_read_tokens, expected);
        assert_eq!(usage.reasoning_tokens, Some(1));
        assert_eq!(usage.cache_write_tokens, None);
        assert_eq!(usage.prompt_tokens, Some(10));
        assert_eq!(usage.total_tokens, Some(12));
    }
}

#[test]
fn responses_accepts_relay_usage_without_a_reported_total() {
    let reply = Reply(json!({
        "object":"response","id":"resp","model":"fixture","status":"completed",
        "output":[{"type":"message","role":"assistant","status":"completed",
                   "content":[{"type":"output_text","text":"ok"}]}],
        "usage":{"input_tokens":10,"output_tokens":2,
                 "input_tokens_details":{"cached_tokens":6}}
    }));
    let usage = OpenAiCompatibleAdapter::new("fixture", "https://example.test/v1", reply)
        .with_wire_protocol(OpenAiWireProtocol::Responses)
        .complete(request())
        .unwrap()
        .usage
        .unwrap();
    assert_eq!(usage.prompt_tokens, Some(10));
    assert_eq!(usage.completion_tokens, Some(2));
    assert_eq!(usage.cache_read_tokens, Some(6));
    assert_eq!(usage.total_tokens, None);
}

fn openai_usage(protocol: OpenAiWireProtocol, input: u64, total: Option<u64>) -> ProviderUsage {
    let mut body = match protocol {
        OpenAiWireProtocol::ChatCompletions => json!({
            "id":"chat","model":"fixture",
            "choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":input,"completion_tokens":2,
                     "prompt_tokens_details":{"cached_tokens":6}}
        }),
        OpenAiWireProtocol::Responses => json!({
            "object":"response","id":"resp","model":"fixture","status":"completed",
            "output":[{"type":"message","role":"assistant","status":"completed",
                       "content":[{"type":"output_text","text":"ok"}]}],
            "usage":{"input_tokens":input,"output_tokens":2,
                     "input_tokens_details":{"cached_tokens":6}}
        }),
    };
    if let Some(total) = total {
        body["usage"]["total_tokens"] = json!(total);
    }
    let response = OpenAiCompatibleAdapter::new("fixture", "https://example.test/v1", Reply(body))
        .with_wire_protocol(protocol)
        .complete(request())
        .unwrap();
    assert_eq!(response.text, "ok");
    response.usage.unwrap()
}

fn assert_conflict(protocol: OpenAiWireProtocol, input: u64, total: u64) {
    let usage = openai_usage(protocol, input, Some(total));
    assert!(usage.has_token_conflict());
    assert_eq!(
        usage,
        ProviderUsage {
            prompt_tokens: Some(input),
            completion_tokens: Some(2),
            cache_read_tokens: Some(6),
            reasoning_tokens: None,
            cache_write_tokens: None,
            total_tokens: Some(total),
        },
        "{protocol:?} input={input} total={total}"
    );
}

#[test]
fn chat_reports_conflict_without_losing_counters() {
    for total in [11, 13] {
        assert_conflict(OpenAiWireProtocol::ChatCompletions, 10, total);
    }
}

#[test]
fn responses_reports_conflict_without_losing_counters() {
    for total in [11, 13] {
        assert_conflict(OpenAiWireProtocol::Responses, 10, total);
    }
}

#[test]
fn chat_marks_overflow() {
    assert_conflict(OpenAiWireProtocol::ChatCompletions, u64::MAX, 1);
}

#[test]
fn responses_marks_overflow() {
    assert_conflict(OpenAiWireProtocol::Responses, u64::MAX, 1);
}

#[test]
fn openai_keeps_components_without_a_reported_total() {
    for protocol in [
        OpenAiWireProtocol::ChatCompletions,
        OpenAiWireProtocol::Responses,
    ] {
        let usage = openai_usage(protocol, 10, None);
        assert!(!usage.has_token_conflict());
        assert_eq!(
            usage,
            ProviderUsage {
                prompt_tokens: Some(10),
                completion_tokens: Some(2),
                cache_read_tokens: Some(6),
                reasoning_tokens: None,
                cache_write_tokens: None,
                total_tokens: None,
            },
            "{protocol:?}"
        );
    }
}

fn messages(usage: Value) -> ProviderUsage {
    let reply = Reply(json!({
        "type":"message","id":"msg","model":"fixture","role":"assistant",
        "content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":usage
    }));
    AnthropicAdapter::new("fixture", "https://example.test/v1", reply, None)
        .complete(request())
        .unwrap()
        .usage
        .unwrap()
}

#[test]
fn messages_adds_aggregate_cache_counts_once() {
    let usage = messages(json!({
        "input_tokens":3,"output_tokens":2,"cache_read_input_tokens":4,
        "cache_creation_input_tokens":5,"cache_creation":{"ephemeral_5m_input_tokens":5}
    }));
    assert_eq!(usage.cache_read_tokens, Some(4));
    assert_eq!(usage.cache_write_tokens, Some(5));
    assert_eq!(usage.prompt_tokens, Some(12));
    assert_eq!(usage.total_tokens, Some(14));
    let partial = messages(json!({
        "input_tokens":3,"cache_read_input_tokens":0,"cache_creation_input_tokens":[5]
    }));
    assert_eq!(partial.cache_read_tokens, Some(0));
    assert_eq!(partial.cache_write_tokens, None);
    assert_eq!(partial.prompt_tokens, None);
    assert_eq!(partial.total_tokens, None);
}

#[test]
fn messages_counts_cache_creation_once_without_assuming_a_read_miss() {
    for read in [None, Some(Value::Null)] {
        let mut counters = json!({
            "input_tokens":3,"output_tokens":2,"cache_creation_input_tokens":5
        });
        if let Some(read) = read {
            counters["cache_read_input_tokens"] = read;
        }
        let usage = messages(counters);
        assert_eq!(usage.prompt_tokens, Some(8));
        assert_eq!(usage.total_tokens, Some(10));
        assert_eq!(usage.cache_write_tokens, Some(5));
        assert_eq!(usage.cache_read_tokens, None);
    }
}

#[test]
fn rejected_chat_drops_conflicting_cache_sample_and_preserves_token_evidence() {
    use steerbox::provider_adapter::ProviderAdapterError;

    let reply = Reply(json!({
        "id":"chat","model":"fixture",
        "choices":[{"message":{"role":"assistant","content":""},"finish_reason":"tool_calls"}],
        "usage":{"prompt_tokens":10,"completion_tokens":2,"total_tokens":12,
                 "prompt_cache_hit_tokens":4,"prompt_cache_miss_tokens":7}
    }));
    let error = OpenAiCompatibleAdapter::new("fixture", "https://example.test/v1", reply)
        .complete(request())
        .unwrap_err();
    let ProviderAdapterError::GenerationRejected(evidence) = error else {
        panic!("expected generation rejection");
    };
    assert_eq!(evidence.input_tokens, Some(10));
    assert_eq!(evidence.output_tokens, Some(2));
    assert_eq!(evidence.reported_total_tokens, Some(12));
    assert_eq!(evidence.cache_read_tokens, None);
    assert_eq!(evidence.cache_write_tokens, None);
}

#[test]
fn rejected_openai_replies_keep_inclusive_input_and_cache_reads() {
    use steerbox::provider_adapter::ProviderAdapterError;

    for (protocol, body, read) in [
        (
            OpenAiWireProtocol::ChatCompletions,
            json!({
                "id":"chat","model":"fixture",
                "choices":[{"message":{"role":"assistant","content":""},"finish_reason":"tool_calls"}],
                "usage":{"prompt_tokens":10,"completion_tokens":2,"total_tokens":12,
                         "prompt_cache_hit_tokens":0}
            }),
            0,
        ),
        (
            OpenAiWireProtocol::Responses,
            json!({
                "object":"response","id":"resp","model":"fixture","status":"incomplete",
                "incomplete_details":{"reason":"max_output_tokens"},"output":[],
                "usage":{"input_tokens":10,"output_tokens":2,
                         "input_tokens_details":{"cached_tokens":6}}
            }),
            6,
        ),
    ] {
        let error = OpenAiCompatibleAdapter::new("fixture", "https://example.test/v1", Reply(body))
            .with_wire_protocol(protocol)
            .complete(request())
            .unwrap_err();
        let ProviderAdapterError::GenerationRejected(evidence) = error else {
            panic!("expected generation rejection");
        };
        assert_eq!(evidence.input_tokens, Some(10));
        assert_eq!(evidence.output_tokens, Some(2));
        assert_eq!(evidence.cache_read_tokens, Some(read));
        assert_eq!(evidence.cache_write_tokens, None);
    }
}

#[test]
fn rejected_messages_keep_both_cache_counts_and_inclusive_input() {
    use steerbox::anthropic_adapter::AnthropicAdapterError;

    let reply = Reply(json!({
        "type":"message","id":"msg","model":"fixture","role":"assistant",
        "content":[],"stop_reason":"max_tokens",
        "usage":{"input_tokens":3,"output_tokens":2,"cache_read_input_tokens":4,
                 "cache_creation_input_tokens":5}
    }));
    let error = AnthropicAdapter::new("fixture", "https://example.test/v1", reply, None)
        .complete(request())
        .unwrap_err();
    let AnthropicAdapterError::GenerationRejected(evidence) = error else {
        panic!("expected generation rejection");
    };
    assert_eq!(evidence.input_tokens, Some(12));
    assert_eq!(evidence.output_tokens, Some(2));
    assert_eq!(evidence.cache_read_tokens, Some(4));
    assert_eq!(evidence.cache_write_tokens, Some(5));
}

#[test]
fn messages_preserves_unknown_or_overflowing_input() {
    for base in [Value::Null, json!(u64::MAX)] {
        let usage = messages(json!({
            "input_tokens":base,"cache_creation_input_tokens":1,"output_tokens":2
        }));
        assert_eq!(usage.prompt_tokens, None);
        assert_eq!(usage.total_tokens, None);
        assert_eq!(usage.cache_write_tokens, Some(1));
        assert_eq!(usage.completion_tokens, Some(2));
    }
}

#[test]
fn messages_keeps_valid_output_when_a_cache_component_is_malformed() {
    let usage = messages(json!({
        "input_tokens":3,"output_tokens":2,"cache_read_input_tokens":"4",
        "cache_creation_input_tokens":5
    }));
    assert_eq!(usage.prompt_tokens, None);
    assert_eq!(usage.total_tokens, None);
    assert_eq!(usage.completion_tokens, Some(2));
    assert_eq!(usage.cache_read_tokens, None);
    assert_eq!(usage.cache_write_tokens, Some(5));
}
