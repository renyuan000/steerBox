use super::*;
use crate::anthropic_adapter::{AnthropicHeaders, AnthropicTransportError};
use crate::provider_adapter::{ProviderRequest, TransportError, TransportResponse};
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

impl RuntimeConfig {
    /// Hash the exact non-streaming wire body without resolving credentials or sending.
    pub(crate) fn preview_input_hash(
        &self,
        model_id: &str,
        request: ProviderRequest,
        max_output_tokens: u32,
    ) -> Option<String> {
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
        match profile.endpoint_protocol.as_str() {
            OPENAI_COMPATIBLE_CHAT_PROTOCOL | OPENAI_RESPONSES_PROTOCOL => {
                let prepared = profile
                    .build_openai_provider(NoTransport)
                    .ok()?
                    .with_max_output_tokens(max_output_tokens)
                    .ok()?
                    .prepare_complete(request)
                    .ok()?;
                Some(prepared.input_hash().to_owned())
            }
            ANTHROPIC_MESSAGES_PROTOCOL => self
                .build_anthropic_adapter(model_id, NoTransport)
                .ok()?
                .with_timeout_ms(request.timeout_ms)
                .with_max_tokens(max_output_tokens)
                .input_hash(&request)
                .ok(),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider_adapter::ProviderMessage;
    use serde_json::json;
    use sha2::{Digest, Sha256};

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
        assert!(config.preview_input_hash("local", request, 17).is_none());

        let (mut config, request) = fixture(ANTHROPIC_MESSAGES_PROTOCOL);
        config.model_profiles.push(config.model_profiles[0].clone());
        assert!(config.preview_input_hash("local", request, 17).is_none());
    }
}
