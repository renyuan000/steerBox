use super::*;
use crate::anthropic_adapter::{AnthropicAdapterError, AnthropicHeaders, AnthropicTransportError};
use crate::provider_adapter::{
    GenerationRejectionEvidence, PreparedProviderRequest, ProviderAdapterError, ProviderErrorClass,
    ProviderRequest, ProviderResponse, ProviderUsage, TransportError, TransportResponse,
};
use std::time::Duration;

struct NoTransport;

impl ProviderTransport for NoTransport {
    fn send(
        &self,
        _: &str,
        _: Option<&str>,
        _: &str,
        _: Duration,
        _: bool,
    ) -> Result<TransportResponse, TransportError> {
        Err(TransportError::Other)
    }
}

impl AnthropicTransport for NoTransport {
    fn send(
        &self,
        _: &str,
        _: &AnthropicHeaders,
        _: &str,
        _: Duration,
        _: bool,
    ) -> Result<TransportResponse, AnthropicTransportError> {
        Err(AnthropicTransportError::Other)
    }
}

/// Own the selected adapter and its request. This does not grant dispatch permission.
pub(crate) struct FrozenRepair<P: ProviderTransport, A: AnthropicTransport>(FrozenRequest<P, A>);

enum FrozenRequest<P: ProviderTransport, A: AnthropicTransport> {
    OpenAi(OpenAiCompatibleAdapter<P>, PreparedProviderRequest),
    Messages {
        adapter: AnthropicAdapter<A>,
        request: ProviderRequest,
        input_hash: String,
    },
}

impl<P: ProviderTransport, A: AnthropicTransport> FrozenRepair<P, A> {
    pub(crate) fn input_hash(&self) -> &str {
        match &self.0 {
            FrozenRequest::OpenAi(_, prepared) => prepared.input_hash(),
            FrozenRequest::Messages { input_hash, .. } => input_hash,
        }
    }

    pub(crate) fn send_once(
        self,
    ) -> Result<ProviderResponse, (ProviderErrorClass, Option<ProviderUsage>)> {
        let (response, messages) = match self.0 {
            FrozenRequest::OpenAi(adapter, prepared) => {
                let response = adapter.complete_prepared(&prepared).map_err(|error| {
                    let class = error.class();
                    let usage = match error {
                        ProviderAdapterError::ResponseParseWithUsage(usage) => Some(*usage),
                        ProviderAdapterError::GenerationRejected(e) => rejection_usage(e),
                        _ => None,
                    };
                    (class, usage)
                })?;
                (response, false)
            }
            FrozenRequest::Messages {
                adapter, request, ..
            } => {
                let response =
                    adapter
                        .complete_with_reported_usage(request)
                        .map_err(|(error, usage)| {
                            let class = error.class();
                            let usage = match error {
                                AnthropicAdapterError::GenerationRejected(e) => rejection_usage(e),
                                _ => usage.map(|usage| *usage),
                            };
                            (class, usage)
                        })?;
                (response, true)
            }
        };
        if response.text.trim().is_empty()
            || crate::provider_recovery::validate_generation(&response, messages).is_err()
        {
            return Err((ProviderErrorClass::ResponseParse, response.usage));
        }
        Ok(response)
    }
}

fn rejection_usage(e: GenerationRejectionEvidence) -> Option<ProviderUsage> {
    if e.input_tokens.is_none()
        && e.output_tokens.is_none()
        && e.reported_total_tokens.is_none()
        && e.reasoning_tokens.is_none()
        && e.cache_read_tokens.is_none()
        && e.cache_write_tokens.is_none()
    {
        return None;
    }
    Some(ProviderUsage {
        prompt_tokens: e.input_tokens,
        completion_tokens: e.output_tokens,
        total_tokens: e.reported_total_tokens,
        reasoning_tokens: e.reasoning_tokens,
        cache_read_tokens: e.cache_read_tokens,
        cache_write_tokens: e.cache_write_tokens,
    })
}

impl RuntimeConfig {
    /// Hash the exact non-streaming wire body without resolving credentials or sending.
    pub(crate) fn preview_input_hash(
        &self,
        model_id: &str,
        request: ProviderRequest,
        max_output_tokens: u32,
    ) -> Option<String> {
        self.freeze_repair(
            model_id,
            request,
            max_output_tokens,
            NoTransport,
            NoTransport,
        )
        .map(|frozen| frozen.input_hash().to_owned())
    }

    pub(crate) fn freeze_repair<P: ProviderTransport, A: AnthropicTransport>(
        &self,
        model_id: &str,
        request: ProviderRequest,
        max_output_tokens: u32,
        openai: P,
        anthropic: A,
    ) -> Option<FrozenRepair<P, A>> {
        self.validate().ok()?;
        let profile = self
            .model_profiles
            .iter()
            .find(|p| p.model_id == model_id)?;
        if request.stream
            || !profile.capabilities.iter().any(|c| c == "text")
            || request.model != profile.wire_model_name()
            || request.auth_ref != profile.auth_ref
        {
            return None;
        }
        let frozen = match profile.endpoint_protocol.as_str() {
            OPENAI_COMPATIBLE_CHAT_PROTOCOL | OPENAI_RESPONSES_PROTOCOL => {
                let mut adapter = profile
                    .build_openai_provider(openai)
                    .ok()?
                    .with_max_output_tokens(max_output_tokens)
                    .ok()?;
                adapter.require_single_assistant_reply();
                let prepared = adapter.prepare_complete(request).ok()?;
                FrozenRequest::OpenAi(adapter, prepared)
            }
            ANTHROPIC_MESSAGES_PROTOCOL => {
                let adapter = self
                    .build_anthropic_adapter(model_id, anthropic)
                    .ok()?
                    .with_timeout_ms(request.timeout_ms)
                    .with_max_tokens(max_output_tokens);
                let input_hash = adapter.input_hash(&request).ok()?;
                FrozenRequest::Messages {
                    adapter,
                    request,
                    input_hash,
                }
            }
            _ => return None,
        };
        Some(FrozenRepair(frozen))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider_adapter::ProviderMessage;
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use std::sync::OnceLock;

    fn fixture(protocol: &str) -> (RuntimeConfig, ProviderRequest) {
        let mut profile = json!({
            "model_id":"local", "wire_model":"wire", "provider":"fixture",
            "endpoint":"https://fixture.invalid/inference", "endpoint_mode":"full_url",
            "endpoint_protocol":protocol, "capabilities":["text"], "auth_ref":"env:FIXTURE"
        });
        if protocol != ANTHROPIC_MESSAGES_PROTOCOL {
            profile["effect"] = json!({
                "selected_level":"balanced", "mapping":{"balanced":"medium","strong":"high"}
            });
        }
        let mut config = RuntimeConfig::default_for_project("preview").unwrap();
        config
            .model_profiles
            .push(serde_json::from_value(profile).unwrap());
        let request = ProviderRequest {
            model: "wire".into(),
            messages: vec![
                ProviderMessage::system("rules"),
                ProviderMessage::user("task"),
            ],
            auth_ref: Some("env:FIXTURE".into()),
            timeout_ms: 1000,
            stream: false,
        };
        (config, request)
    }

    #[test]
    fn exact_wire_hash_includes_protocol_effect_and_output_ceiling() {
        for (protocol, body) in [
            (
                OPENAI_COMPATIBLE_CHAT_PROTOCOL,
                r#"{"model":"wire","messages":[{"role":"system","content":"rules"},{"role":"user","content":"task"}],"stream":false,"reasoning_effort":"medium","max_completion_tokens":17}"#,
            ),
            (
                OPENAI_RESPONSES_PROTOCOL,
                r#"{"input":[{"content":[{"text":"rules","type":"input_text"}],"role":"system"},{"content":[{"text":"task","type":"input_text"}],"role":"user"}],"max_output_tokens":17,"model":"wire","reasoning":{"effort":"medium"},"store":false,"stream":false}"#,
            ),
            (
                ANTHROPIC_MESSAGES_PROTOCOL,
                r#"{"model":"wire","max_tokens":17,"system":"rules","messages":[{"role":"user","content":[{"type":"text","text":"task"}]}],"stream":false}"#,
            ),
        ] {
            let (config, request) = fixture(protocol);
            let expected = format!("sha256:{:x}", Sha256::digest(body.as_bytes()));
            assert_eq!(
                config.preview_input_hash("local", request, 17),
                Some(expected),
                "{protocol}"
            );
        }
    }

    #[test]
    fn rejects_unbound_or_invalid_previews() {
        for protocol in [
            OPENAI_COMPATIBLE_CHAT_PROTOCOL,
            OPENAI_RESPONSES_PROTOCOL,
            ANTHROPIC_MESSAGES_PROTOCOL,
        ] {
            let (mut config, request) = fixture(protocol);
            assert!(config
                .preview_input_hash("wire", request.clone(), 17)
                .is_none());
            assert!(config
                .preview_input_hash("local", request.clone(), 0)
                .is_none());
            let changes: &[fn(&mut ProviderRequest)] = &[
                |r| r.stream = true,
                |r| r.auth_ref = None,
                |r| r.auth_ref = Some("env:OTHER".into()),
                |r| r.model = "local".into(),
                |r| r.timeout_ms = 0,
            ];
            for change in changes {
                let mut invalid = request.clone();
                change(&mut invalid);
                assert!(config.preview_input_hash("local", invalid, 17).is_none());
            }
            config.model_profiles[0].capabilities.clear();
            assert!(config.preview_input_hash("local", request, 17).is_none());
        }
    }

    #[test]
    fn rejects_automatic_upgrade_and_duplicate_profiles() {
        let (mut config, request) = fixture(OPENAI_COMPATIBLE_CHAT_PROTOCOL);
        let effect = config.model_profiles[0].effect.as_mut().unwrap();
        effect.automatic_upgrade = true;
        effect.maximum_level = Some(EffectLevel::Strong);
        config.validate().unwrap();
        let transport = Synthetic::new(OPENAI_COMPATIBLE_CHAT_PROTOCOL, None);
        assert!(config
            .freeze_repair("local", request.clone(), 17, &transport, &transport)
            .is_none());
        assert!(transport.hash.get().is_none());
        assert!(config.preview_input_hash("local", request, 17).is_none());

        let (mut config, request) = fixture(ANTHROPIC_MESSAGES_PROTOCOL);
        config.model_profiles.push(config.model_profiles[0].clone());
        assert!(config.preview_input_hash("local", request, 17).is_none());
    }

    const PROTOCOLS: [&str; 3] = [
        OPENAI_COMPATIBLE_CHAT_PROTOCOL,
        OPENAI_RESPONSES_PROTOCOL,
        ANTHROPIC_MESSAGES_PROTOCOL,
    ];

    struct Synthetic<'a> {
        protocol: &'a str,
        reply: Option<String>,
        hash: OnceLock<String>,
    }

    impl<'a> Synthetic<'a> {
        fn new(protocol: &'a str, reply: Option<String>) -> Self {
            Self {
                protocol,
                reply,
                hash: OnceLock::new(),
            }
        }

        fn respond(
            &self,
            endpoint: &str,
            body: &str,
            timeout: Duration,
            streaming: bool,
        ) -> Option<TransportResponse> {
            assert_eq!(endpoint, "https://fixture.invalid/inference");
            assert_eq!(timeout, Duration::from_millis(1000));
            assert!(!streaming);
            self.hash
                .set(format!("sha256:{:x}", Sha256::digest(body.as_bytes())))
                .expect("unexpected retry");
            self.reply.as_ref().map(|s| TransportResponse::body(200, s))
        }
    }

    impl ProviderTransport for &Synthetic<'_> {
        fn send(
            &self,
            endpoint: &str,
            auth: Option<&str>,
            body: &str,
            timeout: Duration,
            streaming: bool,
        ) -> Result<TransportResponse, TransportError> {
            assert_ne!(self.protocol, ANTHROPIC_MESSAGES_PROTOCOL);
            assert_eq!(auth, Some("env:FIXTURE"));
            self.respond(endpoint, body, timeout, streaming)
                .ok_or(TransportError::Timeout)
        }
    }

    impl AnthropicTransport for &Synthetic<'_> {
        fn send(
            &self,
            endpoint: &str,
            headers: &AnthropicHeaders,
            body: &str,
            timeout: Duration,
            streaming: bool,
        ) -> Result<TransportResponse, AnthropicTransportError> {
            assert_eq!(self.protocol, ANTHROPIC_MESSAGES_PROTOCOL);
            assert_eq!(headers.api_key_ref.as_deref(), Some("env:FIXTURE"));
            self.respond(endpoint, body, timeout, streaming)
                .ok_or(AnthropicTransportError::Timeout)
        }
    }

    fn send(
        protocol: &str,
        reply: Option<String>,
    ) -> Result<ProviderResponse, (ProviderErrorClass, Option<ProviderUsage>)> {
        let (mut config, request) = fixture(protocol);
        let preview = config
            .preview_input_hash("local", request.clone(), 17)
            .unwrap();
        let transport = Synthetic::new(protocol, reply);
        let frozen = config
            .freeze_repair("local", request, 17, &transport, &transport)
            .unwrap();
        assert_eq!(frozen.input_hash(), preview);
        assert!(transport.hash.get().is_none());
        config.model_profiles.clear();
        let result = frozen.send_once();
        assert_eq!(transport.hash.get(), Some(&preview));
        result
    }

    fn reply(protocol: &str) -> serde_json::Value {
        match protocol {
            OPENAI_COMPATIBLE_CHAT_PROTOCOL => json!({
                "id":"r","model":"wire",
                "choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":7,"completion_tokens":2,"total_tokens":9,
                    "prompt_tokens_details":{"cached_tokens":3},
                    "completion_tokens_details":{"reasoning_tokens":1}}
            }),
            OPENAI_RESPONSES_PROTOCOL => json!({
                "id":"r","model":"wire","object":"response","status":"completed",
                "output":[{"type":"message","role":"assistant","status":"completed",
                    "content":[{"type":"output_text","text":"ok"}]}],
                "usage":{"input_tokens":7,"output_tokens":2,"total_tokens":9,
                    "input_tokens_details":{"cached_tokens":3},
                    "output_tokens_details":{"reasoning_tokens":1}}
            }),
            ANTHROPIC_MESSAGES_PROTOCOL => json!({
                "id":"r","model":"wire","type":"message","role":"assistant",
                "content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn",
                "usage":{"input_tokens":2,"output_tokens":2,
                    "cache_read_input_tokens":3,"cache_creation_input_tokens":2}
            }),
            _ => unreachable!(),
        }
    }

    fn expected_usage(protocol: &str) -> ProviderUsage {
        let messages = protocol == ANTHROPIC_MESSAGES_PROTOCOL;
        ProviderUsage {
            prompt_tokens: Some(7),
            completion_tokens: Some(2),
            total_tokens: (!messages).then_some(9),
            reasoning_tokens: (!messages).then_some(1),
            cache_read_tokens: Some(3),
            cache_write_tokens: messages.then_some(2),
        }
    }

    #[test]
    fn frozen_repair_sends_only_the_reviewed_body_once() {
        for protocol in PROTOCOLS {
            let response = send(protocol, Some(reply(protocol).to_string())).unwrap();
            assert_eq!(response.text, "ok");
            assert_eq!(response.usage, Some(expected_usage(protocol)));
            assert_eq!(
                send(protocol, None),
                Err((ProviderErrorClass::Timeout, None))
            );
        }
    }

    #[test]
    fn frozen_repair_preserves_the_reported_model() {
        for protocol in PROTOCOLS {
            let mut body = reply(protocol);
            body["model"] = json!("returned-snapshot");
            let response = send(protocol, Some(body.to_string())).unwrap();
            assert_eq!(response.model, "returned-snapshot");
            assert_eq!(response.usage, Some(expected_usage(protocol)));
        }
    }

    #[test]
    fn malformed_messages_reject_ambiguous_and_overflowing_usage() {
        for body in [
            r#"{"usage":{"input_tokens":1,"input_tokens":2,"output_tokens":3}}"#,
            r#"{"usage":{"input_tokens":3,"cache_creation_input_tokens":false}}"#,
            r#"{"usage":{"input_tokens":18446744073709551615,"cache_read_input_tokens":1}}"#,
            r#"{"usage":{"input_tokens":18446744073709551615,"output_tokens":1}}"#,
        ] {
            assert_eq!(
                send(ANTHROPIC_MESSAGES_PROTOCOL, Some(body.into())),
                Err((ProviderErrorClass::ResponseParse, None))
            );
        }
    }

    #[test]
    fn frozen_repair_rejects_multiple_replies_and_preserves_usage() {
        for (protocol, field) in [
            (OPENAI_COMPATIBLE_CHAT_PROTOCOL, "choices"),
            (OPENAI_RESPONSES_PROTOCOL, "output"),
            (ANTHROPIC_MESSAGES_PROTOCOL, "content"),
        ] {
            let mut body = reply(protocol);
            let items = body[field].as_array_mut().unwrap();
            items.push(items[0].clone());
            assert_rejected_with_usage(protocol, &body);
        }
    }

    fn assert_rejected_with_usage(protocol: &str, body: &serde_json::Value) {
        assert_eq!(
            send(protocol, Some(body.to_string())),
            Err((
                ProviderErrorClass::ResponseParse,
                Some(expected_usage(protocol))
            )),
            "{protocol}"
        );
    }

    #[test]
    fn frozen_repair_preserves_rejected_and_truncated_usage_without_retry() {
        for protocol in PROTOCOLS {
            let mut body = reply(protocol);
            match protocol {
                OPENAI_COMPATIBLE_CHAT_PROTOCOL => {
                    body["choices"][0]["finish_reason"] = json!("length");
                    assert_rejected_with_usage(protocol, &body);
                    body["choices"][0]["finish_reason"] = json!("tool_calls");
                }
                OPENAI_RESPONSES_PROTOCOL => {
                    body["status"] = json!("incomplete");
                    body["incomplete_details"] = json!({"reason":"max_output_tokens"});
                }
                ANTHROPIC_MESSAGES_PROTOCOL => {
                    body["stop_reason"] = json!("max_tokens");
                    assert_rejected_with_usage(protocol, &body);
                    body["stop_reason"] = json!("tool_use");
                }
                _ => unreachable!(),
            }
            assert_rejected_with_usage(protocol, &body);
        }
    }

    #[test]
    fn frozen_repair_never_invents_usage_on_ambiguous_or_absent_counts() {
        for protocol in PROTOCOLS {
            for body in [
                r#"{"usage":{"input_tokens":3},"usage":{"input_tokens":4}}"#,
                "{}",
            ] {
                assert_eq!(
                    send(protocol, Some(body.into())),
                    Err((ProviderErrorClass::ResponseParse, None))
                );
            }
        }
    }
}
