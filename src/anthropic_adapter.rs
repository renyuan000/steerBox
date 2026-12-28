use crate::model_adapter::{
    DecisionOutputRejection, ModelAdapter, ModelAdapterError, ModelDecision, ModelRequest,
    ModelResponse, ModelResponseWithAction, DECISION_SYSTEM_PROMPT,
};
use crate::model_contracts::ModelActionEnvelope;
use crate::provider_adapter::{
    GenerationRejectionEvidence, ProviderMessage, ProviderRequest, ProviderResponse, ProviderUsage,
    TransportResponse, MAX_TIMEOUT_MS,
};
use crate::provider_model_adapter::{
    ResolvedCallFailure, ResolvedModelAdapter, ResolvedModelResponseWithAction,
};
use crate::redaction::Redactor;
use crate::resolved_prompt::ResolvedPromptPack;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::time::Duration;
use thiserror::Error;

const DEFAULT_TIMEOUT_MS: u64 = 30_000;
const DEFAULT_MAX_TOKENS: u32 = 1_024;
const ANTHROPIC_VERSION: &str = "2023-06-01";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnthropicHeaders {
    /// Opaque lookup reference. The transport resolves it to the x-api-key
    /// header outside this crate; credential material never enters the adapter.
    pub api_key_ref: Option<String>,
    pub anthropic_version: String,
}

impl AnthropicHeaders {
    pub fn auth_header_name(&self) -> &'static str {
        "x-api-key"
    }

    pub fn version_header_name(&self) -> &'static str {
        "anthropic-version"
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnthropicTransportError {
    Timeout,
    Network,
    Credential,
    InvalidEndpoint,
    ResponseTooLarge,
    InvalidResponse,
    UnsafeResponse,
    Redirect,
    UnsupportedStreaming,
    Other,
}

/// Transport boundary for Anthropic's independent x-api-key protocol.
/// Implementations resolve api_key_ref; this adapter never receives or logs
/// the resulting secret.
pub trait AnthropicTransport {
    fn send(
        &self,
        endpoint: &str,
        headers: &AnthropicHeaders,
        request_body: &str,
        timeout: Duration,
        streaming: bool,
    ) -> Result<TransportResponse, AnthropicTransportError>;
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum AnthropicAdapterError {
    #[error("provider request is invalid: {reason}")]
    InvalidRequest { reason: &'static str },
    #[error("provider authentication failed")]
    Authentication,
    #[error("provider permission denied")]
    Permission,
    #[error("provider rate limit reached")]
    RateLimit,
    #[error("provider request timed out")]
    Timeout,
    #[error("provider transport failed")]
    Transport,
    #[error("provider returned an upstream error")]
    Upstream,
    #[error("provider response could not be parsed")]
    ResponseParse,
    #[error("provider generation rejected: {0:?}")]
    GenerationRejected(GenerationRejectionEvidence),
    #[error("provider streaming response is unsupported")]
    StreamingUnsupported,
}

impl AnthropicAdapterError {
    pub fn class(&self) -> crate::provider_adapter::ProviderErrorClass {
        match self {
            Self::InvalidRequest { .. } => {
                crate::provider_adapter::ProviderErrorClass::InvalidRequest
            }
            Self::Authentication => crate::provider_adapter::ProviderErrorClass::Authentication,
            Self::Permission => crate::provider_adapter::ProviderErrorClass::Permission,
            Self::RateLimit => crate::provider_adapter::ProviderErrorClass::RateLimit,
            Self::Timeout => crate::provider_adapter::ProviderErrorClass::Timeout,
            Self::Transport => crate::provider_adapter::ProviderErrorClass::Transport,
            Self::Upstream => crate::provider_adapter::ProviderErrorClass::Upstream,
            Self::ResponseParse | Self::StreamingUnsupported | Self::GenerationRejected(_) => {
                crate::provider_adapter::ProviderErrorClass::ResponseParse
            }
        }
    }
}

#[derive(Debug)]
pub struct AnthropicAdapter<T: AnthropicTransport> {
    provider_id: String,
    base_url: String,
    transport: T,
    auth_ref: Option<String>,
    model_id: String,
    timeout_ms: u64,
    max_tokens: u32,
    endpoint_mode: crate::endpoint_mode::EndpointMode,
}

impl<T: AnthropicTransport> AnthropicAdapter<T> {
    pub fn new(
        provider_id: impl Into<String>,
        base_url: impl Into<String>,
        transport: T,
        auth_ref: Option<String>,
    ) -> Self {
        Self {
            provider_id: provider_id.into(),
            base_url: base_url.into(),
            transport,
            auth_ref,
            model_id: String::new(),
            timeout_ms: DEFAULT_TIMEOUT_MS,
            max_tokens: DEFAULT_MAX_TOKENS,
            endpoint_mode: crate::endpoint_mode::EndpointMode::BaseUrl,
        }
    }

    pub fn with_endpoint_mode(mut self, mode: crate::endpoint_mode::EndpointMode) -> Self {
        self.endpoint_mode = mode;
        self
    }

    pub fn with_model_id(mut self, model_id: impl Into<String>) -> Self {
        self.model_id = model_id.into();
        self
    }

    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = timeout_ms;
        self
    }

    pub fn with_max_tokens(mut self, max_tokens: u32) -> Self {
        self.max_tokens = max_tokens;
        self
    }

    pub fn provider_id(&self) -> &str {
        &self.provider_id
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn auth_ref(&self) -> Option<&str> {
        self.auth_ref.as_deref()
    }

    pub fn complete(
        &self,
        request: ProviderRequest,
    ) -> Result<ProviderResponse, AnthropicAdapterError> {
        let mut response = Self::parse_message(&self.send_message(request)?)?;
        // Keep the convenience total out of resolved calls and rejection evidence.
        if let Some(usage) = &mut response.usage {
            usage.total_tokens = usage
                .prompt_tokens
                .zip(usage.completion_tokens)
                .and_then(|(input, output)| input.checked_add(output));
        }
        Ok(response)
    }

    /// Preserve reported components without the public completion's convenience sum.
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn complete_with_reported_usage(
        &self,
        request: ProviderRequest,
    ) -> Result<ProviderResponse, (AnthropicAdapterError, Option<Box<ProviderUsage>>)> {
        let body = self.send_message(request).map_err(|error| (error, None))?;
        Self::parse_message(&body).map_err(|error| {
            let usage = parse_failure_usage(&error, &body);
            (error, usage.map(Box::new))
        })
    }

    fn send_message(&self, request: ProviderRequest) -> Result<String, AnthropicAdapterError> {
        let auth_ref = request.auth_ref.clone().or_else(|| self.auth_ref.clone());
        let body = self.prepare_request(&request)?;
        let headers = AnthropicHeaders {
            api_key_ref: auth_ref,
            anthropic_version: ANTHROPIC_VERSION.to_owned(),
        };
        let response = self
            .transport
            .send(
                &self.endpoint(),
                &headers,
                &body,
                Duration::from_millis(self.timeout_ms),
                false,
            )
            .map_err(map_transport_error)?;
        if !(200..300).contains(&response.status_code) {
            return Err(classify_status(response.status_code));
        }
        if response
            .body
            .lines()
            .any(|line| line.trim_start().starts_with("data:"))
        {
            return Err(AnthropicAdapterError::StreamingUnsupported);
        }
        Ok(response.body)
    }

    fn parse_message(body: &str) -> Result<ProviderResponse, AnthropicAdapterError> {
        let parsed = parse_response(body)?;
        let usage = parsed.usage.map(ProviderUsage::from);
        let rejection = |reason| {
            AnthropicAdapterError::GenerationRejected(GenerationRejectionEvidence::from_usage(
                reason,
                usage.as_ref(),
            ))
        };
        if parsed.content.iter().any(|block| {
            !matches!(
                block.kind.as_str(),
                "text" | "thinking" | "redacted_thinking"
            )
        }) || !matches!(
            parsed.stop_reason.as_deref(),
            None | Some("" | "end_turn" | "stop_sequence" | "max_tokens")
        ) {
            return Err(rejection(DecisionOutputRejection::UnsafeTermination));
        }
        let mut text_blocks = parsed.content.iter().filter(|block| block.kind == "text");
        let text = text_blocks.next().and_then(|block| block.text.as_deref());
        if text_blocks.next().is_some() || text.is_none_or(|text| text.trim().is_empty()) {
            return Err(match parsed.stop_reason.as_deref() {
                Some("max_tokens") => rejection(DecisionOutputRejection::OutputTruncated),
                None | Some("") => rejection(DecisionOutputRejection::TerminationUnconfirmed),
                _ => AnthropicAdapterError::ResponseParse,
            });
        }
        let text_block = parsed
            .content
            .iter()
            .find(|block| block.kind == "text")
            .expect("text block checked above");
        if !text_block.other.is_empty() {
            return Err(AnthropicAdapterError::ResponseParse);
        }
        Ok(ProviderResponse {
            request_id: parsed.id,
            model: parsed.model,
            text: text.unwrap().to_owned(),
            finish_reason: parsed.stop_reason,
            usage,
        })
    }

    pub fn input_hash(&self, request: &ProviderRequest) -> Result<String, AnthropicAdapterError> {
        let body = self.prepare_request(request)?;
        Ok(format!("sha256:{:x}", Sha256::digest(body.as_bytes())))
    }

    fn prepare_request(&self, request: &ProviderRequest) -> Result<String, AnthropicAdapterError> {
        if self.provider_id.trim().is_empty() || self.base_url.trim().is_empty() {
            return Err(AnthropicAdapterError::InvalidRequest {
                reason: "provider identity and endpoint must not be empty",
            });
        }
        if request.stream {
            return Err(AnthropicAdapterError::StreamingUnsupported);
        }
        if request.model.trim().is_empty() {
            return Err(AnthropicAdapterError::InvalidRequest {
                reason: "model must not be empty",
            });
        }
        if request.messages.is_empty() {
            return Err(AnthropicAdapterError::InvalidRequest {
                reason: "messages must not be empty",
            });
        }
        if self.timeout_ms == 0 || self.timeout_ms > MAX_TIMEOUT_MS {
            return Err(AnthropicAdapterError::InvalidRequest {
                reason: "timeout_ms is outside the allowed boundary",
            });
        }
        if self.max_tokens == 0 {
            return Err(AnthropicAdapterError::InvalidRequest {
                reason: "max_tokens must be positive",
            });
        }
        validate_auth_ref(self.auth_ref.as_deref())?;
        validate_auth_ref(request.auth_ref.as_deref())?;

        let mut system_parts = Vec::new();
        let mut messages = Vec::new();
        for message in &request.messages {
            match message.role.as_str() {
                "system" | "developer" => {
                    system_parts.push(Redactor::default().redact_text(&message.content).map_err(
                        |_| AnthropicAdapterError::InvalidRequest {
                            reason: "message content redaction failed",
                        },
                    )?)
                }
                "user" | "assistant" => messages.push(AnthropicMessage {
                    role: message.role.clone(),
                    content: vec![AnthropicTextBlock {
                        kind: "text".into(),
                        text: Redactor::default()
                            .redact_text(&message.content)
                            .map_err(|_| AnthropicAdapterError::InvalidRequest {
                                reason: "message content redaction failed",
                            })?,
                    }],
                }),
                _ => {
                    return Err(AnthropicAdapterError::InvalidRequest {
                        reason: "message role is unsupported",
                    })
                }
            }
        }
        if messages.is_empty() {
            return Err(AnthropicAdapterError::InvalidRequest {
                reason: "messages must include a user or assistant message",
            });
        }
        let wire = AnthropicRequest {
            model: request.model.clone(),
            max_tokens: self.max_tokens,
            system: (!system_parts.is_empty()).then(|| system_parts.join("\n")),
            messages,
            stream: false,
        };
        serde_json::to_string(&wire).map_err(|_| AnthropicAdapterError::ResponseParse)
    }

    fn endpoint(&self) -> String {
        if self.endpoint_mode == crate::endpoint_mode::EndpointMode::FullUrl {
            return self.base_url.clone();
        }
        let base = self.base_url.trim_end_matches('/');
        if base.ends_with("/v1") {
            format!("{base}/messages")
        } else {
            format!("{base}/v1/messages")
        }
    }
}

impl<T: AnthropicTransport> ResolvedModelAdapter for AnthropicAdapter<T> {
    fn complete_resolved_with_action(
        &self,
        request: ModelRequest,
        pack: &ResolvedPromptPack,
    ) -> Result<ResolvedModelResponseWithAction, ResolvedCallFailure> {
        if pack.endpoint_protocol() != "anthropic" {
            return Err(ResolvedCallFailure::new(
                ModelAdapterError::ResolvedBindingMismatch {
                    field: "endpoint_protocol",
                },
            ));
        }
        for (actual, expected, field) in [
            (self.provider_id.as_str(), pack.provider_id(), "provider_id"),
            (
                self.endpoint_mode.binding_url(&self.base_url),
                self.endpoint_mode.binding_url(pack.endpoint_base_url()),
                "endpoint_base_url",
            ),
            (request.model_id.as_str(), pack.model_id(), "model_id"),
            (request.objective.as_str(), pack.objective(), "objective"),
            (
                request.observation.as_str(),
                pack.observation(),
                "observation",
            ),
        ] {
            if actual != expected {
                return Err(ResolvedCallFailure::new(
                    ModelAdapterError::ResolvedBindingMismatch { field },
                ));
            }
        }
        let provider_request = ProviderRequest {
            model: pack.model_name().to_owned(),
            messages: pack.messages().to_vec(),
            auth_ref: self.auth_ref.clone(),
            timeout_ms: self.timeout_ms,
            stream: false,
        };
        let input_context_hash = self.input_hash(&provider_request).map_err(|error| {
            ResolvedCallFailure::new(ModelAdapterError::Provider {
                class: error.class(),
            })
        })?;
        let body = self
            .send_message(provider_request)
            .map_err(|error| resolved_failure(error, &input_context_hash, None))?;
        let provider_response = Self::parse_message(&body)
            .map_err(|error| resolved_failure(error, &input_context_hash, Some(&body)))?;
        let rejected = |cause| {
            ResolvedCallFailure::after_response(
                cause,
                &input_context_hash,
                &provider_response,
                pack.model_name(),
            )
        };
        crate::provider_recovery::validate_generation(&provider_response, true)
            .map_err(rejected)?;
        let response = parse_decision_with_action(&provider_response.text).map_err(rejected)?;
        Ok(ResolvedModelResponseWithAction {
            response,
            provider_response,
            input_context_hash,
        })
    }
}

impl<T: AnthropicTransport> ModelAdapter for AnthropicAdapter<T> {
    fn complete(&self, request: ModelRequest) -> Result<ModelResponse, ModelAdapterError> {
        if request.model_id.trim().is_empty() {
            return Err(ModelAdapterError::EmptyModelId);
        }
        if request.objective.trim().is_empty() {
            return Err(ModelAdapterError::EmptyObjective);
        }
        let response = self
            .complete(ProviderRequest {
                model: request.model_id,
                messages: vec![
                    ProviderMessage::system(DECISION_SYSTEM_PROMPT),
                    ProviderMessage::user(
                        serde_json::json!({
                            "objective": request.objective,
                            "observation": request.observation,
                        })
                        .to_string(),
                    ),
                ],
                auth_ref: self.auth_ref.clone(),
                timeout_ms: self.timeout_ms,
                stream: false,
            })
            .map_err(|error| ModelAdapterError::Provider {
                class: error.class(),
            })?;
        parse_decision(&response.text)
    }

    fn complete_with_action(
        &self,
        request: ModelRequest,
    ) -> Result<ModelResponseWithAction, ModelAdapterError> {
        if request.model_id.trim().is_empty() {
            return Err(ModelAdapterError::EmptyModelId);
        }
        if request.objective.trim().is_empty() {
            return Err(ModelAdapterError::EmptyObjective);
        }
        let response = self
            .complete(ProviderRequest {
                model: request.model_id,
                messages: vec![
                    ProviderMessage::system(DECISION_SYSTEM_PROMPT),
                    ProviderMessage::user(
                        serde_json::json!({
                            "objective": request.objective,
                            "observation": request.observation,
                        })
                        .to_string(),
                    ),
                ],
                auth_ref: self.auth_ref.clone(),
                timeout_ms: self.timeout_ms,
                stream: false,
            })
            .map_err(|error| ModelAdapterError::Provider {
                class: error.class(),
            })?;
        parse_decision_with_action(&response.text)
    }
}

#[derive(Debug, Serialize)]
struct AnthropicRequest {
    model: String,
    max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    system: Option<String>,
    messages: Vec<AnthropicMessage>,
    stream: bool,
}

#[derive(Debug, Serialize)]
struct AnthropicMessage {
    role: String,
    content: Vec<AnthropicTextBlock>,
}

#[derive(Debug, Serialize)]
struct AnthropicTextBlock {
    #[serde(rename = "type")]
    kind: String,
    text: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AnthropicResponse {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    role: String,
    model: String,
    content: Vec<AnthropicResponseBlock>,
    stop_reason: Option<String>,
    stop_sequence: Option<String>,
    usage: Option<AnthropicUsage>,
}

#[derive(Debug, Deserialize)]
struct AnthropicResponseBlock {
    #[serde(rename = "type")]
    kind: String,
    text: Option<String>,
    #[serde(flatten)]
    other: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct AnthropicUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    #[serde(default)]
    cache_read_input_tokens: serde_json::Value,
    #[serde(default)]
    cache_creation_input_tokens: serde_json::Value,
}

impl From<AnthropicUsage> for ProviderUsage {
    fn from(usage: AnthropicUsage) -> Self {
        fn cache_component(value: &serde_json::Value) -> Option<u64> {
            if value.is_null() {
                Some(0)
            } else {
                value.as_u64()
            }
        }

        let cache_read_tokens = usage.cache_read_input_tokens.as_u64();
        let cache_write_tokens = usage.cache_creation_input_tokens.as_u64();
        // Messages reports uncached input separately. A malformed component invalidates the sum.
        let prompt_tokens = usage
            .input_tokens
            .and_then(|base| base.checked_add(cache_component(&usage.cache_read_input_tokens)?))
            .and_then(|input| {
                input.checked_add(cache_component(&usage.cache_creation_input_tokens)?)
            });
        Self {
            prompt_tokens,
            completion_tokens: usage.output_tokens,
            total_tokens: None,
            reasoning_tokens: None,
            cache_read_tokens,
            cache_write_tokens,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DecisionEnvelope {
    decision: ModelDecision,
    summary: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DecisionEnvelopeWithAction {
    decision: ModelDecision,
    summary: String,
    #[serde(default)]
    action: Option<ModelActionEnvelope>,
}

fn parse_failure_usage(error: &AnthropicAdapterError, body: &str) -> Option<ProviderUsage> {
    if matches!(error, AnthropicAdapterError::ResponseParse) {
        crate::provider_adapter::failed_response_usage::<AnthropicUsage>(body)
    } else {
        None
    }
}

fn resolved_failure(
    error: AnthropicAdapterError,
    input_hash: &str,
    body: Option<&str>,
) -> ResolvedCallFailure {
    if let AnthropicAdapterError::GenerationRejected(evidence) = error {
        return ResolvedCallFailure::after_wire_rejection(
            input_hash,
            evidence,
            rejection_finish_reason(body),
        );
    }
    let cause = ModelAdapterError::Provider {
        class: error.class(),
    };
    if let Some(usage) = body.and_then(|body| parse_failure_usage(&error, body)) {
        return ResolvedCallFailure::after_parse_error(input_hash, usage);
    }
    ResolvedCallFailure::new(cause)
}

fn rejection_finish_reason(body: Option<&str>) -> Option<&'static str> {
    let value = serde_json::from_str::<serde_json::Value>(body?).ok()?;
    let reason = value
        .get("stop_reason")
        .and_then(serde_json::Value::as_str)?;
    crate::provider_model_adapter::safe_finish_reason(Some(reason))
}

fn parse_response(body: &str) -> Result<AnthropicResponse, AnthropicAdapterError> {
    let response = serde_json::from_str::<AnthropicResponse>(body).map_err(|error| {
        if error.is_eof() {
            AnthropicAdapterError::GenerationRejected(GenerationRejectionEvidence {
                reason: crate::provider_recovery::wire_eof_reason(body),
                input_tokens: None,
                output_tokens: None,
                reported_total_tokens: None,
                reasoning_tokens: None,
                cache_read_tokens: None,
                cache_write_tokens: None,
            })
        } else {
            AnthropicAdapterError::ResponseParse
        }
    })?;
    if response.kind != "message" || response.role != "assistant" {
        return Err(AnthropicAdapterError::ResponseParse);
    }
    let _ = response.stop_sequence.as_deref();
    Ok(response)
}

fn parse_decision(text: &str) -> Result<ModelResponse, ModelAdapterError> {
    let envelope = serde_json::from_str::<DecisionEnvelope>(text).map_err(|error| {
        ModelAdapterError::DecisionOutputRejected {
            reason: match error.classify() {
                serde_json::error::Category::Syntax | serde_json::error::Category::Eof => {
                    DecisionOutputRejection::JsonSyntaxInvalid
                }
                serde_json::error::Category::Data | serde_json::error::Category::Io => {
                    DecisionOutputRejection::EnvelopeInvalid
                }
            },
        }
    })?;
    if envelope.summary.trim().is_empty() {
        return Err(ModelAdapterError::DecisionOutputRejected {
            reason: DecisionOutputRejection::EmptySummary,
        });
    }
    Ok(ModelResponse {
        decision: envelope.decision,
        summary: Redactor::default()
            .redact_text(&envelope.summary)
            .map_err(|_| ModelAdapterError::DecisionOutputRejected {
                reason: DecisionOutputRejection::SummaryRedactionRejected,
            })?,
    })
}

fn parse_decision_with_action(text: &str) -> Result<ModelResponseWithAction, ModelAdapterError> {
    let envelope = serde_json::from_str::<DecisionEnvelopeWithAction>(text).map_err(|error| {
        ModelAdapterError::DecisionOutputRejected {
            reason: match error.classify() {
                serde_json::error::Category::Syntax | serde_json::error::Category::Eof => {
                    DecisionOutputRejection::JsonSyntaxInvalid
                }
                serde_json::error::Category::Data | serde_json::error::Category::Io => {
                    DecisionOutputRejection::EnvelopeInvalid
                }
            },
        }
    })?;
    if envelope.summary.trim().is_empty() {
        return Err(ModelAdapterError::DecisionOutputRejected {
            reason: DecisionOutputRejection::EmptySummary,
        });
    }
    if let Some(action) = &envelope.action {
        action
            .validate()
            .map_err(|_| ModelAdapterError::DecisionOutputRejected {
                reason: DecisionOutputRejection::ActionRejected,
            })?;
    }
    Ok(ModelResponseWithAction {
        decision: envelope.decision,
        summary: Redactor::default()
            .redact_text(&envelope.summary)
            .map_err(|_| ModelAdapterError::DecisionOutputRejected {
                reason: DecisionOutputRejection::SummaryRedactionRejected,
            })?,
        action: envelope.action,
    })
}

fn validate_auth_ref(auth_ref: Option<&str>) -> Result<(), AnthropicAdapterError> {
    let Some(auth_ref) = auth_ref else {
        return Ok(());
    };
    let valid_prefix = ["env:", "keychain:", "secret-ref:"]
        .iter()
        .any(|prefix| auth_ref.starts_with(prefix));
    let value = auth_ref
        .split_once(':')
        .map(|(_, value)| value)
        .unwrap_or_default();
    if !valid_prefix
        || auth_ref.len() > 200
        || auth_ref
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
        || value.is_empty()
        || value.contains('=')
        || value.starts_with("sk-")
    {
        return Err(AnthropicAdapterError::InvalidRequest {
            reason: "auth_ref must be an opaque credential reference",
        });
    }
    Ok(())
}

fn map_transport_error(error: AnthropicTransportError) -> AnthropicAdapterError {
    match error {
        AnthropicTransportError::UnsafeResponse => {
            AnthropicAdapterError::GenerationRejected(GenerationRejectionEvidence {
                reason: DecisionOutputRejection::UnsafeTermination,
                input_tokens: None,
                output_tokens: None,
                reported_total_tokens: None,
                reasoning_tokens: None,
                cache_read_tokens: None,
                cache_write_tokens: None,
            })
        }
        AnthropicTransportError::Timeout => AnthropicAdapterError::Timeout,
        AnthropicTransportError::Credential => AnthropicAdapterError::Authentication,
        AnthropicTransportError::InvalidEndpoint
        | AnthropicTransportError::UnsupportedStreaming => AnthropicAdapterError::InvalidRequest {
            reason: "transport endpoint or mode is invalid",
        },
        AnthropicTransportError::Network => AnthropicAdapterError::Transport,
        AnthropicTransportError::ResponseTooLarge
        | AnthropicTransportError::InvalidResponse
        | AnthropicTransportError::Redirect
        | AnthropicTransportError::Other => AnthropicAdapterError::ResponseParse,
    }
}

fn classify_status(status_code: u16) -> AnthropicAdapterError {
    match status_code {
        401 => AnthropicAdapterError::Authentication,
        403 => AnthropicAdapterError::Permission,
        408 => AnthropicAdapterError::Timeout,
        429 => AnthropicAdapterError::RateLimit,
        400..=499 => AnthropicAdapterError::InvalidRequest {
            reason: "provider rejected the request",
        },
        _ => AnthropicAdapterError::Upstream,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_message_preserves_resolved_usage_without_a_synthetic_total() {
        let hash = format!("sha256:{}", "a".repeat(64));
        let failure = |body| {
            let error = parse_response(body).unwrap_err();
            assert_eq!(error, AnthropicAdapterError::ResponseParse);
            resolved_failure(error, &hash, Some(body))
        };
        let rejected = failure(
            r#"{"id":"m","type":"message","role":"user","model":"m","content":[],
                "usage":{"input_tokens":3,"output_tokens":2,"cache_read_input_tokens":4}}"#,
        );
        assert!(matches!(
            rejected.cause(),
            ModelAdapterError::Provider {
                class: crate::provider_adapter::ProviderErrorClass::ResponseParse
            }
        ));
        let evidence = rejected.evidence().unwrap();
        assert_eq!(evidence.input_context_hash(), hash);
        assert_eq!(evidence.input_tokens(), Some(7));
        assert_eq!(evidence.output_tokens(), Some(2));
        assert_eq!(evidence.cache_read_tokens(), Some(4));
        assert_eq!(evidence.reported_total_tokens(), None);
        assert_eq!(evidence.finish_reason(), None);
        for body in [
            r#"{"usage":{"input_tokens":1},"usage":{"input_tokens":2}}"#,
            r#"{"usage":{"input_tokens":3,"output_tokens":-1}}"#,
            r#"{"usage":{"input_tokens":3,"cache_read_input_tokens":false}}"#,
            r#"{"usage":{"input_tokens":18446744073709551615,"cache_read_input_tokens":1,"output_tokens":2}}"#,
        ] {
            assert!(failure(body).evidence().is_none());
        }
    }
}
