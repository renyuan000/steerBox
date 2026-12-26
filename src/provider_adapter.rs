use crate::adaptive_routing::EffectLevel;
use crate::endpoint_mode::EndpointMode;
use crate::redaction::Redactor;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;
use thiserror::Error;

/// Upper bound applied before a transport is called. The adapter owns this
/// boundary; a concrete HTTP transport may apply a smaller operational limit.
pub const MAX_TIMEOUT_MS: u64 = 300_000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProviderMessage {
    pub role: String,
    pub content: String,
}

impl ProviderMessage {
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".to_owned(),
            content: content.into(),
        }
    }

    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: "system".to_owned(),
            content: content.into(),
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: "assistant".to_owned(),
            content: content.into(),
        }
    }
}

/// Input accepted by a provider adapter. `auth_ref` is intentionally omitted
/// from serialized provider JSON: it is only an opaque lookup reference that a
/// transport may use to resolve credentials outside the runtime contract.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProviderRequest {
    pub model: String,
    pub messages: Vec<ProviderMessage>,
    #[serde(skip)]
    pub auth_ref: Option<String>,
    pub timeout_ms: u64,
    pub stream: bool,
}

/// A validated completion snapshot. The hash covers the exact body sent to the
/// transport, not auth references, headers, or operational timeout settings.
#[derive(Clone)]
pub struct PreparedProviderRequest {
    request: ProviderRequest,
    body: String,
    input_hash: String,
    provider_id: String,
    base_url: String,
    wire_protocol: OpenAiWireProtocol,
    endpoint_mode: EndpointMode,
}

impl PreparedProviderRequest {
    pub fn input_hash(&self) -> &str {
        &self.input_hash
    }
}

impl fmt::Debug for PreparedProviderRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PreparedProviderRequest")
            .field("input_hash", &self.input_hash)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProviderUsage {
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
    /// Reported subset of completion_tokens, never an additional charge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProviderResponse {
    pub request_id: String,
    pub model: String,
    pub text: String,
    pub finish_reason: Option<String>,
    pub usage: Option<ProviderUsage>,
}

impl ProviderResponse {
    pub fn text(
        request_id: impl Into<String>,
        model: impl Into<String>,
        text: impl Into<String>,
    ) -> Self {
        Self {
            request_id: request_id.into(),
            model: model.into(),
            text: text.into(),
            finish_reason: None,
            usage: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, rename_all = "snake_case", tag = "kind")]
pub enum ProviderStreamEvent {
    Delta {
        request_id: String,
        model: String,
        text: String,
    },
    Completed {
        request_id: String,
        model: String,
        finish_reason: String,
    },
}

impl ProviderStreamEvent {
    pub fn delta(
        request_id: impl Into<String>,
        model: impl Into<String>,
        text: impl Into<String>,
    ) -> Self {
        Self::Delta {
            request_id: request_id.into(),
            model: model.into(),
            text: text.into(),
        }
    }

    pub fn completed(
        request_id: impl Into<String>,
        model: impl Into<String>,
        finish_reason: impl Into<String>,
    ) -> Self {
        Self::Completed {
            request_id: request_id.into(),
            model: model.into(),
            finish_reason: finish_reason.into(),
        }
    }
}

/// The only boundary an adapter needs from an HTTP or local transport.
/// Implementations own credential lookup and network I/O; this crate does not
/// read, print, or persist credential material.
pub trait ProviderTransport {
    fn send(
        &self,
        endpoint: &str,
        auth_ref: Option<&str>,
        request_body: &str,
        timeout: Duration,
        streaming: bool,
    ) -> Result<TransportResponse, TransportError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransportResponse {
    pub status_code: u16,
    pub body: String,
}

impl TransportResponse {
    pub fn body(status_code: u16, body: impl Into<String>) -> Self {
        Self {
            status_code,
            body: body.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportError {
    Timeout,
    Network,
    Credential,
    ResponseTooLarge,
    InvalidEndpoint,
    InvalidResponse,
    UnsafeResponse,
    Redirect,
    UnsupportedStreaming,
    Other,
}

impl TransportError {
    pub fn timeout(_message: impl AsRef<str>) -> Self {
        Self::Timeout
    }

    pub fn network(_message: impl AsRef<str>) -> Self {
        Self::Network
    }

    pub fn other(_message: impl AsRef<str>) -> Self {
        Self::Other
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderErrorClass {
    InvalidRequest,
    Authentication,
    Permission,
    RateLimit,
    Timeout,
    Transport,
    Upstream,
    ResponseParse,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ProviderAdapterError {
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
    #[error("provider response could not be parsed")]
    ResponseParseWithUsage(Box<ProviderUsage>),
    #[error("provider stream ended without confirmed completion")]
    IncompleteStream,
    #[error("provider generation rejected: {0:?}")]
    GenerationRejected(GenerationRejectionEvidence),
}

/// Safe metadata only: never includes provider prose or tool arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenerationRejectionEvidence {
    pub reason: crate::model_adapter::DecisionOutputRejection,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub reported_total_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
}

impl GenerationRejectionEvidence {
    pub(crate) fn from_usage(
        reason: crate::model_adapter::DecisionOutputRejection,
        usage: Option<&ProviderUsage>,
    ) -> Self {
        Self {
            reason,
            input_tokens: usage.and_then(|usage| usage.prompt_tokens),
            output_tokens: usage.and_then(|usage| usage.completion_tokens),
            reported_total_tokens: usage.and_then(|usage| usage.total_tokens),
            reasoning_tokens: usage.and_then(|usage| usage.reasoning_tokens),
            cache_read_tokens: usage.and_then(|usage| usage.cache_read_tokens),
            cache_write_tokens: usage.and_then(|usage| usage.cache_write_tokens),
        }
    }
}

impl ProviderAdapterError {
    pub fn class(&self) -> ProviderErrorClass {
        match self {
            Self::InvalidRequest { .. } => ProviderErrorClass::InvalidRequest,
            Self::Authentication => ProviderErrorClass::Authentication,
            Self::Permission => ProviderErrorClass::Permission,
            Self::RateLimit => ProviderErrorClass::RateLimit,
            Self::Timeout => ProviderErrorClass::Timeout,
            Self::Transport => ProviderErrorClass::Transport,
            Self::Upstream => ProviderErrorClass::Upstream,
            Self::ResponseParse
            | Self::ResponseParseWithUsage(_)
            | Self::IncompleteStream
            | Self::GenerationRejected(_) => ProviderErrorClass::ResponseParse,
        }
    }
}

/// Native wire values, not a claim that any particular model supports them.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningEffort {
    Low,
    Medium,
    High,
    #[serde(rename = "xhigh")]
    XHigh,
}

/// Trusted host declaration for one exact wire model name. No implicit mapping
/// or model-name inference is performed; sparse declarations are permitted.
#[derive(Debug, Clone)]
pub struct ModelEffectPolicy {
    model_name: String,
    mapping: BTreeMap<EffectLevel, ReasoningEffort>,
}

impl ModelEffectPolicy {
    pub fn new(
        model_name: impl Into<String>,
        mapping: BTreeMap<EffectLevel, ReasoningEffort>,
    ) -> Result<Self, ProviderAdapterError> {
        let model_name = model_name.into();
        if model_name.trim().is_empty() || mapping.is_empty() {
            return Err(ProviderAdapterError::InvalidRequest {
                reason: "effect policy needs a model and declared levels",
            });
        }
        let mut previous = None;
        for effort in mapping.values() {
            if previous.is_some_and(|previous| previous >= *effort) {
                return Err(ProviderAdapterError::InvalidRequest {
                    reason: "declared effect levels must increase native effort",
                });
            }
            previous = Some(*effort);
        }
        Ok(Self {
            model_name,
            mapping,
        })
    }

    fn resolve(&self, level: EffectLevel) -> Result<ReasoningEffort, ProviderAdapterError> {
        self.mapping
            .get(&level)
            .copied()
            .ok_or(ProviderAdapterError::InvalidRequest {
                reason: "effect level is not declared for this model",
            })
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum OpenAiWireProtocol {
    #[default]
    ChatCompletions,
    Responses,
}

#[derive(Debug)]
pub struct OpenAiCompatibleAdapter<T: ProviderTransport> {
    single_assistant_reply: bool,
    max_output_tokens: Option<u32>,
    provider_id: String,
    base_url: String,
    transport: T,
    effect_policy: Option<(ModelEffectPolicy, EffectLevel)>,
    wire_protocol: OpenAiWireProtocol,
    endpoint_mode: EndpointMode,
}

impl<T: ProviderTransport> OpenAiCompatibleAdapter<T> {
    pub(crate) fn require_single_assistant_reply(&mut self) {
        self.single_assistant_reply = true;
    }

    pub fn new(provider_id: impl Into<String>, base_url: impl Into<String>, transport: T) -> Self {
        Self {
            single_assistant_reply: false,
            max_output_tokens: None,
            provider_id: provider_id.into(),
            base_url: base_url.into(),
            transport,
            effect_policy: None,
            wire_protocol: OpenAiWireProtocol::ChatCompletions,
            endpoint_mode: EndpointMode::BaseUrl,
        }
    }

    pub fn with_wire_protocol(mut self, protocol: OpenAiWireProtocol) -> Self {
        self.wire_protocol = protocol;
        self
    }

    pub fn wire_protocol(&self) -> OpenAiWireProtocol {
        self.wire_protocol
    }

    /// Include the host's output ceiling in the wire body and its frozen digest.
    /// A relay can still report usage above the requested limit.
    pub fn with_max_output_tokens(mut self, limit: u32) -> Result<Self, ProviderAdapterError> {
        if limit == 0 {
            return Err(ProviderAdapterError::InvalidRequest {
                reason: "output token limit must be positive",
            });
        }
        self.max_output_tokens = Some(limit);
        Ok(self)
    }

    pub(crate) fn bound_endpoint<'a>(&self, endpoint: &'a str) -> &'a str {
        self.endpoint_mode.binding_url(endpoint)
    }

    pub fn with_endpoint_mode(mut self, mode: EndpointMode) -> Self {
        self.endpoint_mode = mode;
        self
    }

    /// Select a host-governed effect for subsequent requests. This does not
    /// grant model access to policy mutation or change endpoint/credentials.
    pub fn with_effect_policy(
        mut self,
        policy: ModelEffectPolicy,
        selected_level: EffectLevel,
    ) -> Result<Self, ProviderAdapterError> {
        policy.resolve(selected_level)?;
        self.effect_policy = Some((policy, selected_level));
        Ok(self)
    }

    pub fn provider_id(&self) -> &str {
        &self.provider_id
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn prepare_complete(
        &self,
        request: ProviderRequest,
    ) -> Result<PreparedProviderRequest, ProviderAdapterError> {
        if self.provider_id.trim().is_empty() || self.base_url.trim().is_empty() {
            return Err(ProviderAdapterError::InvalidRequest {
                reason: "provider identity and endpoint must not be empty",
            });
        }
        if request.stream {
            return Err(ProviderAdapterError::InvalidRequest {
                reason: "complete request must set stream=false",
            });
        }
        let body = self.prepare_request(&request, false)?;
        let input_hash = format!("sha256:{:x}", Sha256::digest(body.as_bytes()));
        Ok(PreparedProviderRequest {
            request,
            body,
            input_hash,
            provider_id: self.provider_id.clone(),
            base_url: self.bound_endpoint(&self.base_url).to_owned(),
            wire_protocol: self.wire_protocol,
            endpoint_mode: self.endpoint_mode,
        })
    }

    pub fn complete_prepared(
        &self,
        prepared: &PreparedProviderRequest,
    ) -> Result<ProviderResponse, ProviderAdapterError> {
        // Resolved calls use the prepared path for failure accounting.
        self.complete_prepared_inner(prepared, true)
    }

    fn complete_prepared_inner(
        &self,
        prepared: &PreparedProviderRequest,
        retain_parse_usage: bool,
    ) -> Result<ProviderResponse, ProviderAdapterError> {
        if prepared.provider_id != self.provider_id
            || prepared.base_url != self.bound_endpoint(&self.base_url)
            || prepared.wire_protocol != self.wire_protocol
            || prepared.endpoint_mode != self.endpoint_mode
        {
            return Err(ProviderAdapterError::InvalidRequest {
                reason: "prepared request belongs to a different provider, endpoint or protocol",
            });
        }
        // A frozen request must not bypass the receiving adapter's current
        // model/effort policy even if its provider and endpoint still match.
        if self.prepare_request(&prepared.request, false)? != prepared.body {
            return Err(ProviderAdapterError::InvalidRequest {
                reason: "prepared request differs from the current generation policy",
            });
        }
        let response = self.send(&prepared.request, &prepared.body, false)?;
        match self.wire_protocol {
            OpenAiWireProtocol::ChatCompletions => parse_completion_response(
                &response.body,
                self.single_assistant_reply,
                retain_parse_usage,
            ),
            OpenAiWireProtocol::Responses => {
                crate::responses_wire::parse(&response.body, retain_parse_usage)
            }
        }
    }

    pub fn complete(
        &self,
        request: ProviderRequest,
    ) -> Result<ProviderResponse, ProviderAdapterError> {
        let prepared = self.prepare_complete(request)?;
        self.complete_prepared_inner(&prepared, false)
    }

    pub fn stream(
        &self,
        request: ProviderRequest,
    ) -> Result<Vec<ProviderStreamEvent>, ProviderAdapterError> {
        if self.wire_protocol == OpenAiWireProtocol::Responses {
            return Err(ProviderAdapterError::InvalidRequest {
                reason: "Responses streaming is not supported by this bounded adapter",
            });
        }
        if !request.stream {
            return Err(ProviderAdapterError::InvalidRequest {
                reason: "stream request must set stream=true",
            });
        }
        let body = self.prepare_request(&request, true)?;
        let response = self.send(&request, &body, true)?;
        parse_stream_response(&response.body)
    }

    fn prepare_request(
        &self,
        request: &ProviderRequest,
        stream: bool,
    ) -> Result<String, ProviderAdapterError> {
        validate_request(request)?;
        let reasoning_effort = match &self.effect_policy {
            None => None,
            Some((policy, level)) => {
                if policy.model_name != request.model {
                    return Err(ProviderAdapterError::InvalidRequest {
                        reason: "effect policy belongs to a different model",
                    });
                }
                Some(policy.resolve(*level)?)
            }
        };
        let messages = request
            .messages
            .iter()
            .map(|message| {
                Ok(ProviderMessage {
                    role: message.role.clone(),
                    content: Redactor::default()
                        .redact_text(&message.content)
                        .map_err(|_| ProviderAdapterError::InvalidRequest {
                            reason: "message content redaction failed",
                        })?,
                })
            })
            .collect::<Result<Vec<_>, ProviderAdapterError>>()?;
        if self.wire_protocol == OpenAiWireProtocol::Responses {
            return crate::responses_wire::encode(
                &messages,
                &request.model,
                reasoning_effort,
                self.max_output_tokens,
            );
        }
        let wire_request = WireRequest {
            model: &request.model,
            messages: &messages,
            stream,
            reasoning_effort,
            max_completion_tokens: self.max_output_tokens,
        };
        serde_json::to_string(&wire_request).map_err(|_| ProviderAdapterError::ResponseParse)
    }

    fn send(
        &self,
        request: &ProviderRequest,
        body: &str,
        streaming: bool,
    ) -> Result<TransportResponse, ProviderAdapterError> {
        let suffix = match self.wire_protocol {
            OpenAiWireProtocol::ChatCompletions => "/chat/completions",
            OpenAiWireProtocol::Responses => "/responses",
        };
        let endpoint = self.endpoint_mode.resolve(&self.base_url, suffix);
        let response = self
            .transport
            .send(
                &endpoint,
                request.auth_ref.as_deref(),
                body,
                Duration::from_millis(request.timeout_ms),
                streaming,
            )
            .map_err(|error| match error {
                TransportError::Timeout => ProviderAdapterError::Timeout,
                TransportError::Credential => ProviderAdapterError::Authentication,
                TransportError::InvalidEndpoint | TransportError::UnsupportedStreaming => {
                    ProviderAdapterError::InvalidRequest {
                        reason: "transport endpoint or mode is invalid",
                    }
                }
                TransportError::Network => ProviderAdapterError::Transport,
                TransportError::UnsafeResponse => {
                    ProviderAdapterError::GenerationRejected(GenerationRejectionEvidence {
                        reason: crate::model_adapter::DecisionOutputRejection::UnsafeTermination,
                        input_tokens: None,
                        output_tokens: None,
                        reported_total_tokens: None,
                        reasoning_tokens: None,
                        cache_read_tokens: None,
                        cache_write_tokens: None,
                    })
                }
                TransportError::ResponseTooLarge
                | TransportError::InvalidResponse
                | TransportError::Redirect
                | TransportError::Other => ProviderAdapterError::ResponseParse,
            })?;
        if !(200..300).contains(&response.status_code) {
            return Err(match response.status_code {
                401 => ProviderAdapterError::Authentication,
                403 => ProviderAdapterError::Permission,
                408 => ProviderAdapterError::Timeout,
                429 => ProviderAdapterError::RateLimit,
                400..=499 => ProviderAdapterError::InvalidRequest {
                    reason: "provider rejected the request",
                },
                _ => ProviderAdapterError::Upstream,
            });
        }
        Ok(response)
    }
}

#[derive(Debug, Serialize)]
struct WireRequest<'a> {
    model: &'a str,
    messages: &'a [ProviderMessage],
    stream: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<ReasoningEffort>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_completion_tokens: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct WireCompletionResponse {
    id: String,
    model: String,
    choices: Vec<WireChoice>,
    usage: Option<WireUsage>,
}

// Decode cache extensions separately so malformed metadata cannot reject a reply.
#[derive(Debug, Deserialize)]
struct WireUsage {
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
    total_tokens: Option<u64>,
    prompt_tokens_details: Option<serde_json::Value>,
    completion_tokens_details: Option<ReasoningDetails>,
    prompt_cache_hit_tokens: Option<serde_json::Value>,
    prompt_cache_miss_tokens: Option<serde_json::Value>,
}

// Decode before conversion to Value, which would silently collapse duplicate counts.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(crate) enum ReasoningDetails {
    Count { reasoning_tokens: u64 },
    Invalid(serde::de::IgnoredAny),
}

impl ReasoningDetails {
    pub(crate) fn subset(self, output: Option<u64>) -> Option<u64> {
        match self {
            Self::Count { reasoning_tokens } if reasoning_tokens <= output? => {
                Some(reasoning_tokens)
            }
            _ => None,
        }
    }
}

impl ProviderUsage {
    /// Detect contradictory counters without dropping evidence used by the budget.
    pub fn has_token_conflict(&self) -> bool {
        match (self.prompt_tokens, self.completion_tokens) {
            (Some(input), Some(output)) => input
                .checked_add(output)
                .is_none_or(|sum| self.total_tokens.is_some_and(|total| sum != total)),
            (Some(value), None) | (None, Some(value)) => {
                self.total_tokens.is_some_and(|total| value > total)
            }
            (None, None) => false,
        }
    }
}

impl From<WireUsage> for ProviderUsage {
    fn from(usage: WireUsage) -> Self {
        let within_prompt = |count: &u64| usage.prompt_tokens.is_none_or(|total| *count <= total);
        let cached = usage
            .prompt_tokens_details
            .as_ref()
            .and_then(|details| details.get("cached_tokens"))
            .and_then(serde_json::Value::as_u64)
            .filter(within_prompt);
        let relay_hit = usage
            .prompt_cache_hit_tokens
            .as_ref()
            .and_then(serde_json::Value::as_u64)
            .filter(within_prompt);
        let cache_read_tokens = match (cached, relay_hit) {
            (Some(standard), Some(relay)) if standard != relay => None,
            (standard, relay) => standard.or(relay),
        }
        .filter(|hit| {
            // A miss is uncached input, never a cache write or a second charge.
            let Some(miss) = usage.prompt_cache_miss_tokens.as_ref() else {
                return true;
            };
            miss.as_u64()
                .and_then(|miss| hit.checked_add(miss))
                .is_some_and(|sum| usage.prompt_tokens.is_none_or(|input| sum == input))
        });
        Self {
            prompt_tokens: usage.prompt_tokens,
            completion_tokens: usage.completion_tokens,
            total_tokens: usage.total_tokens,
            reasoning_tokens: usage
                .completion_tokens_details
                .and_then(|details| details.subset(usage.completion_tokens)),
            cache_read_tokens,
            cache_write_tokens: None,
        }
    }
}

#[derive(Debug, Deserialize)]
struct WireChoice {
    message: Option<WireMessage>,
    delta: Option<WireMessage>,
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct WireMessage {
    role: Option<serde_json::Value>,
    content: Option<String>,
    refusal: Option<serde_json::Value>,
    tool_calls: Option<serde_json::Value>,
    function_call: Option<serde_json::Value>,
}

fn validate_request(request: &ProviderRequest) -> Result<(), ProviderAdapterError> {
    if request.model.trim().is_empty() {
        return Err(ProviderAdapterError::InvalidRequest {
            reason: "model must not be empty",
        });
    }
    if request.messages.is_empty() {
        return Err(ProviderAdapterError::InvalidRequest {
            reason: "messages must not be empty",
        });
    }
    if request.timeout_ms == 0 || request.timeout_ms > MAX_TIMEOUT_MS {
        return Err(ProviderAdapterError::InvalidRequest {
            reason: "timeout_ms is outside the allowed boundary",
        });
    }
    if let Some(auth_ref) = request.auth_ref.as_deref() {
        validate_auth_ref(auth_ref)?;
    }
    Ok(())
}

fn validate_auth_ref(auth_ref: &str) -> Result<(), ProviderAdapterError> {
    let valid_prefix = ["env:", "keychain:", "secret-ref:"]
        .iter()
        .any(|prefix| auth_ref.starts_with(prefix));
    if !valid_prefix
        || auth_ref.len() > 200
        || auth_ref
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
    {
        return Err(ProviderAdapterError::InvalidRequest {
            reason: "auth_ref must be an opaque credential reference",
        });
    }
    let value = auth_ref
        .split_once(':')
        .map(|(_, value)| value)
        .unwrap_or_default();
    if value.is_empty() || value.contains('=') || value.starts_with("sk-") {
        return Err(ProviderAdapterError::InvalidRequest {
            reason: "auth_ref must not contain credential material",
        });
    }
    Ok(())
}

// Only recover accounting metadata. A plain Value parse would collapse duplicate keys.
pub(crate) fn failed_response_usage<T>(body: &str) -> Option<ProviderUsage>
where
    T: serde::de::DeserializeOwned + Into<ProviderUsage>,
{
    // The envelope rejects a second usage field; the strict visitor rejects
    // duplicates anywhere inside it. Broken unrelated fields are never actions.
    #[derive(Deserialize)]
    struct Accounting {
        usage: crate::recovery_input::UniqueJson,
    }
    if !body.trim_start().starts_with('{') {
        return None;
    }
    let counts = serde_json::from_str::<Accounting>(body).ok()?.usage.0;
    let fields = counts.as_object()?;
    if fields.iter().any(|(name, value)| {
        if name == "total_tokens" && value.is_null() {
            return false;
        }
        matches!(
            name.as_str(),
            "prompt_tokens"
                | "completion_tokens"
                | "total_tokens"
                | "input_tokens"
                | "output_tokens"
                | "cache_read_input_tokens"
                | "cache_creation_input_tokens"
        ) && !value.is_u64()
    }) {
        return None;
    }
    let reported_input =
        fields.contains_key("input_tokens") || fields.contains_key("prompt_tokens");
    let usage: ProviderUsage = serde_json::from_value::<T>(counts).ok()?.into();
    if (reported_input && usage.prompt_tokens.is_none())
        || usage.has_token_conflict()
        || (usage.prompt_tokens.is_none()
            && usage.completion_tokens.is_none()
            && usage.total_tokens.is_none())
    {
        return None;
    }
    Some(usage)
}

fn parse_completion_response(
    body: &str,
    single_assistant_reply: bool,
    retain_parse_usage: bool,
) -> Result<ProviderResponse, ProviderAdapterError> {
    let response = serde_json::from_str::<WireCompletionResponse>(body).map_err(|error| {
        if error.is_eof() {
            ProviderAdapterError::GenerationRejected(GenerationRejectionEvidence {
                reason: crate::provider_recovery::wire_eof_reason(body),
                input_tokens: None,
                output_tokens: None,
                reported_total_tokens: None,
                reasoning_tokens: None,
                cache_read_tokens: None,
                cache_write_tokens: None,
            })
        } else if retain_parse_usage {
            match failed_response_usage::<WireUsage>(body) {
                Some(usage) => ProviderAdapterError::ResponseParseWithUsage(Box::new(usage)),
                None => ProviderAdapterError::ResponseParse,
            }
        } else {
            ProviderAdapterError::ResponseParse
        }
    })?;
    let usage = response.usage.map(ProviderUsage::from);
    let parse_error = || match &usage {
        Some(value) => ProviderAdapterError::ResponseParseWithUsage(Box::new(value.clone())),
        None => ProviderAdapterError::ResponseParse,
    };
    let choice = response.choices.first().ok_or_else(parse_error)?;
    if single_assistant_reply
        && (response.choices.len() != 1
            || choice.delta.is_some()
            || choice
                .message
                .as_ref()
                .and_then(|message| message.role.as_ref())
                .and_then(serde_json::Value::as_str)
                != Some("assistant"))
    {
        return Err(parse_error());
    }
    let rejection = |reason| {
        ProviderAdapterError::GenerationRejected(GenerationRejectionEvidence::from_usage(
            reason,
            usage.as_ref(),
        ))
    };
    if choice.message.as_ref().is_some_and(|message| {
        message.refusal.is_some()
            || message
                .tool_calls
                .as_ref()
                .is_some_and(|calls| !calls.as_array().is_some_and(Vec::is_empty))
            || message.function_call.is_some()
    }) || choice
        .finish_reason
        .as_deref()
        .is_some_and(|reason| !matches!(reason, "stop" | "length" | ""))
    {
        return Err(rejection(
            crate::model_adapter::DecisionOutputRejection::UnsafeTermination,
        ));
    }
    if choice.finish_reason.as_deref() == Some("length")
        && choice
            .message
            .as_ref()
            .and_then(|message| message.content.as_deref())
            .is_none_or(|text| text.trim().is_empty())
    {
        return Err(rejection(
            crate::model_adapter::DecisionOutputRejection::OutputTruncated,
        ));
    }
    let text = choice
        .message
        .as_ref()
        .and_then(|message| message.content.as_deref())
        .ok_or_else(parse_error)?;
    Ok(ProviderResponse {
        request_id: response.id,
        model: response.model,
        text: text.to_owned(),
        finish_reason: choice.finish_reason.clone(),
        usage,
    })
}

fn parse_stream_response(body: &str) -> Result<Vec<ProviderStreamEvent>, ProviderAdapterError> {
    let mut events = Vec::new();
    let mut identity: Option<(String, String)> = None;
    let mut finished = false;
    let mut done = false;
    let mut has_text = false;
    let mut event_data = String::new();
    let bytes = body.as_bytes();
    let mut offset = 0;
    {
        let mut process_event = |data: &str| -> Result<(), ProviderAdapterError> {
            if done {
                return Err(ProviderAdapterError::ResponseParse);
            }
            if data == "[DONE]" {
                done = true;
                return Ok(());
            }
            let chunk = serde_json::from_str::<WireCompletionResponse>(data)
                .map_err(|_| ProviderAdapterError::ResponseParse)?;
            if chunk.id.trim().is_empty() || chunk.model.trim().is_empty() {
                return Err(ProviderAdapterError::ResponseParse);
            }
            match &identity {
                Some((id, model)) if id != &chunk.id || model != &chunk.model => {
                    return Err(ProviderAdapterError::ResponseParse);
                }
                None => identity = Some((chunk.id.clone(), chunk.model.clone())),
                _ => {}
            }
            // OpenAI may send a usage-only tail after the terminal choice. It is
            // metadata, not new model output or evidence of turn completion.
            if chunk.choices.is_empty() && chunk.usage.is_some() && finished {
                return Ok(());
            }
            if finished || chunk.choices.len() != 1 {
                return Err(ProviderAdapterError::ResponseParse);
            }
            let choice = chunk
                .choices
                .first()
                .ok_or(ProviderAdapterError::ResponseParse)?;
            // A relay can mix message fields into a delta stream. Check both
            // before accepting any text, including on nonterminal chunks.
            let unsafe_output = choice.delta.iter().chain(&choice.message).any(|message| {
                message.refusal.is_some()
                    || message.function_call.is_some()
                    || message
                        .tool_calls
                        .as_ref()
                        .is_some_and(|calls| !calls.as_array().is_some_and(Vec::is_empty))
            });
            if unsafe_output
                || choice
                    .finish_reason
                    .as_deref()
                    .is_some_and(|reason| !matches!(reason, "stop" | "length"))
            {
                return Err(ProviderAdapterError::GenerationRejected(
                    GenerationRejectionEvidence::from_usage(
                        crate::model_adapter::DecisionOutputRejection::UnsafeTermination,
                        None,
                    ),
                ));
            }
            if let Some(text) = choice
                .delta
                .as_ref()
                .and_then(|message| message.content.as_deref())
            {
                if !text.is_empty() {
                    has_text |= !text.trim().is_empty();
                    events.push(ProviderStreamEvent::delta(&chunk.id, &chunk.model, text));
                }
            }
            if let Some(reason) = choice.finish_reason.as_deref() {
                finished = true;
                events.push(ProviderStreamEvent::completed(
                    &chunk.id,
                    &chunk.model,
                    reason,
                ));
            }
            Ok(())
        };

        while offset < bytes.len() {
            let start = offset;
            while offset < bytes.len() && !matches!(bytes[offset], b'\r' | b'\n') {
                offset += 1;
            }
            let line = &body[start..offset];
            if offset < bytes.len() {
                let line_ending = bytes[offset];
                offset += 1;
                if line_ending == b'\r' && bytes.get(offset) == Some(&b'\n') {
                    offset += 1;
                }
            }

            if line.is_empty() {
                if !event_data.is_empty() {
                    event_data.pop(); // Remove the LF appended after the final data field.
                    process_event(&event_data)?;
                    event_data.clear();
                }
                continue;
            }
            if line.starts_with(':') {
                continue;
            }
            let (field, value) = line.split_once(':').unwrap_or((line, ""));
            if field == "data" {
                let value = value.strip_prefix(' ').unwrap_or(value);
                event_data.push_str(value);
                event_data.push('\n');
            }
            // `event`, `id`, `retry`, and unknown SSE fields are metadata and do
            // not alter provider JSON or count as model progress.
        }
    }
    if !event_data.is_empty() {
        // SSE dispatch requires a blank-line frame terminator. Do not accept
        // a complete-looking JSON object at EOF as a dispatched event.
        return Err(ProviderAdapterError::IncompleteStream);
    }
    // Return no partial events when EOF arrives before both terminal markers.
    // The caller must not execute a decision derived from an unconfirmed turn.
    if !done || !finished {
        return Err(ProviderAdapterError::IncompleteStream);
    }
    if !has_text {
        return Err(ProviderAdapterError::ResponseParse);
    }
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_replies_keep_components_without_a_reported_total() {
        let expected = ProviderAdapterError::ResponseParseWithUsage(Box::new(ProviderUsage {
            prompt_tokens: Some(10),
            completion_tokens: Some(2),
            total_tokens: None,
            reasoning_tokens: Some(1),
            cache_read_tokens: Some(4),
            cache_write_tokens: None,
        }));
        for total in ["", r#""total_tokens":null,"#] {
            let chat = format!(
                r#"{{"choices":"private-body","usage":{{{total}
                    "prompt_tokens":10,"completion_tokens":2,
                    "prompt_tokens_details":{{"cached_tokens":4}},
                    "completion_tokens_details":{{"reasoning_tokens":1}}}}}}"#
            );
            let responses = format!(
                r#"{{"output":"private-body","usage":{{{total}
                    "input_tokens":10,"output_tokens":2,
                    "input_tokens_details":{{"cached_tokens":4}},
                    "output_tokens_details":{{"reasoning_tokens":1}}}}}}"#
            );
            for error in [
                parse_completion_response(&chat, true, true).unwrap_err(),
                crate::responses_wire::parse(&responses, true).unwrap_err(),
            ] {
                assert_eq!(error, expected);
                assert!(!format!("{error:?} {error}").contains("private-body"));
            }
        }
    }

    #[test]
    fn malformed_chat_reply_retains_only_unambiguous_usage() {
        let body = r#"{"choices":false,"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#;
        let parse = |body| parse_completion_response(body, true, true).unwrap_err();
        let ProviderAdapterError::ResponseParseWithUsage(usage) = parse(body) else {
            panic!("missing failure usage");
        };
        assert_eq!(usage.prompt_tokens, Some(3));
        assert_eq!(usage.completion_tokens, Some(2));
        assert_eq!(usage.total_tokens, Some(5));
        let duplicate_model = r#"{"model":"a","model":"b","usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#;
        assert_eq!(
            parse(duplicate_model),
            ProviderAdapterError::ResponseParseWithUsage(usage)
        );
        assert_eq!(
            parse_completion_response(body, false, false).unwrap_err(),
            ProviderAdapterError::ResponseParse
        );
        for invalid in [
            r#"{"usage":{"prompt_tokens":1},"usage":{"prompt_tokens":2}}"#,
            r#"{"usage":{"prompt_tokens":1,"prompt_tokens":2}}"#,
            r#"{"usage":{"prompt_tokens":3,"details":{"x":1,"x":2}}}"#,
            r#"[{"prompt_tokens":3}]"#,
            r#"{"usage":{"prompt_tokens":"3","completion_tokens":2}}"#,
            r#"{"usage":{"prompt_tokens":3,"total_tokens":"3"}}"#,
            r#"{"usage":{"total_tokens":null}}"#,
            r#"{"usage":{"prompt_tokens":null,"completion_tokens":2,"total_tokens":null}}"#,
            r#"{"usage":{"prompt_tokens":3,"completion_tokens":null,"total_tokens":null}}"#,
            r#"{"usage":{"prompt_tokens":3,"total_tokens":null,"total_tokens":3}}"#,
            r#"{"usage":{"prompt_tokens":18446744073709551615,"completion_tokens":1,"total_tokens":null}}"#,
            r#"{"usage":{"prompt_tokens":3,"total_tokens":2}}"#,
            r#"{"usage":{"prompt_tokens":3}} trailing"#,
        ] {
            assert_eq!(parse(invalid), ProviderAdapterError::ResponseParse);
        }
        assert!(matches!(
            parse(r#"{"usage":{"prompt_tokens":3},"choices":["#),
            ProviderAdapterError::GenerationRejected(GenerationRejectionEvidence {
                input_tokens: None,
                ..
            })
        ));
    }
}
