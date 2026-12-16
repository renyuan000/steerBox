//! A bounded, non-streaming HTTP transport for OpenAI-compatible providers.
//!
//! This module owns network I/O only. Provider request construction and response
//! schema validation remain in `provider_adapter`; credentials are resolved by an
//! injected resolver and are never serialized or included in transport errors.

use crate::anthropic_adapter::{AnthropicHeaders, AnthropicTransport, AnthropicTransportError};
use crate::provider_adapter::{ProviderTransport, TransportError, TransportResponse};
use reqwest::blocking::{Client, Response};
use reqwest::redirect::Policy;
use std::fmt;
use std::io::Read;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone)]
pub struct ResolvedCredential(String);

impl ResolvedCredential {
    pub fn bearer(token: impl Into<String>) -> Result<Self, CredentialError> {
        let token = token.into();
        if token.trim().is_empty() || token.chars().any(|character| character.is_control()) {
            return Err(CredentialError::Rejected);
        }
        Ok(Self(token))
    }
}

impl fmt::Debug for ResolvedCredential {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ResolvedCredential([REDACTED])")
    }
}

pub trait CredentialResolver: Send + Sync {
    fn resolve(&self, auth_ref: &str) -> Result<ResolvedCredential, CredentialError>;
}

impl<R: CredentialResolver + ?Sized> CredentialResolver for &R {
    fn resolve(&self, auth_ref: &str) -> Result<ResolvedCredential, CredentialError> {
        R::resolve(*self, auth_ref)
    }
}

/// Resolves only opaque environment references of the form `env:NAME`.
///
/// The variable name is validated before lookup and neither the name nor the
/// resolved value is included in errors or debug output. Callers that need a
/// different credential source must provide their own resolver; the CLI's
/// `UnconfiguredCredentialResolver` intentionally remains fail-closed.
#[derive(Debug, Clone, Copy, Default)]
pub struct EnvironmentCredentialResolver;

impl CredentialResolver for EnvironmentCredentialResolver {
    fn resolve(&self, auth_ref: &str) -> Result<ResolvedCredential, CredentialError> {
        let name = auth_ref
            .strip_prefix("env:")
            .filter(|name| is_valid_environment_name(name))
            .ok_or(CredentialError::Rejected)?;
        match std::env::var(name) {
            Ok(value) => ResolvedCredential::bearer(value),
            Err(std::env::VarError::NotPresent) => Err(CredentialError::Missing),
            Err(std::env::VarError::NotUnicode(_)) => Err(CredentialError::Rejected),
        }
    }
}

/// Validate an environment reference without consulting the process environment.
pub fn valid_environment_reference(reference: &str) -> bool {
    reference
        .strip_prefix("env:")
        .is_some_and(is_valid_environment_name)
}

fn is_valid_environment_name(name: &str) -> bool {
    let mut characters = name.chars();
    matches!(characters.next(), Some(character) if character == '_' || character.is_ascii_alphabetic())
        && characters.all(|character| character == '_' || character.is_ascii_alphanumeric())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialError {
    Missing,
    Rejected,
    Unavailable,
}

impl fmt::Display for CredentialError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Missing => "credential missing",
            Self::Rejected => "credential rejected",
            Self::Unavailable => "credential unavailable",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpTransportBuildError {
    Client,
}

impl fmt::Display for HttpTransportBuildError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("HTTP transport client could not be constructed")
    }
}

fn remaining_timeout(timeout: Duration, deadline: Option<Instant>) -> Option<Duration> {
    let remaining = deadline.map_or(timeout, |end| {
        timeout.min(end.saturating_duration_since(Instant::now()))
    });
    (!remaining.is_zero()).then_some(remaining)
}

pub struct HttpProviderTransport<R: CredentialResolver> {
    client: Client,
    resolver: Arc<R>,
    deadline: Option<Instant>,
    max_response_bytes: usize,
    allow_loopback_http: bool,
}

impl<R: CredentialResolver> fmt::Debug for HttpProviderTransport<R> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HttpProviderTransport")
            .field("max_response_bytes", &self.max_response_bytes)
            .field("allow_loopback_http", &self.allow_loopback_http)
            .finish_non_exhaustive()
    }
}

impl<R: CredentialResolver> HttpProviderTransport<R> {
    pub fn new(resolver: R) -> Result<Self, HttpTransportBuildError> {
        let client = Client::builder()
            .redirect(Policy::none())
            .retry(reqwest::retry::never())
            .referer(false)
            .no_proxy()
            .build()
            .map_err(|_| HttpTransportBuildError::Client)?;
        Ok(Self {
            client,
            resolver: Arc::new(resolver),
            deadline: None,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            allow_loopback_http: false,
        })
    }

    pub(crate) fn with_deadline(mut self, deadline: Instant) -> Self {
        self.deadline = Some(deadline);
        self
    }

    pub fn with_max_response_bytes(mut self, max_response_bytes: usize) -> Self {
        self.max_response_bytes = max_response_bytes.max(1);
        self
    }

    /// Enable plain HTTP only for explicitly controlled loopback test servers.
    /// This must never be used for a production provider endpoint.
    pub fn allow_loopback_http_for_tests(mut self) -> Self {
        self.allow_loopback_http = true;
        self
    }

    fn validate_endpoint(&self, endpoint: &str) -> Result<reqwest::Url, TransportError> {
        let url = reqwest::Url::parse(endpoint).map_err(|_| TransportError::InvalidEndpoint)?;
        if url.username() != "" || url.password().is_some() || url.fragment().is_some() {
            return Err(TransportError::InvalidEndpoint);
        }
        match url.scheme() {
            "https" => Ok(url),
            "http" if self.allow_loopback_http && is_loopback_host(url.host_str()) => Ok(url),
            _ => Err(TransportError::InvalidEndpoint),
        }
    }

    fn read_bounded_body(&self, response: Response) -> Result<String, TransportError> {
        if response
            .content_length()
            .is_some_and(|length| length > self.max_response_bytes as u64)
        {
            return Err(TransportError::ResponseTooLarge);
        }
        let mut bytes = Vec::with_capacity(self.max_response_bytes.min(64 * 1024));
        let mut limited = response.take(self.max_response_bytes as u64 + 1);
        limited.read_to_end(&mut bytes).map_err(|error| {
            if interrupted_body_has_stop_signal(&bytes) {
                return TransportError::UnsafeResponse;
            }
            if is_body_timeout(&error) {
                TransportError::Timeout
            } else {
                TransportError::Network
            }
        })?;
        if bytes.len() > self.max_response_bytes {
            return Err(TransportError::ResponseTooLarge);
        }
        String::from_utf8(bytes).map_err(|_| TransportError::InvalidResponse)
    }
}

impl<R: CredentialResolver> ProviderTransport for HttpProviderTransport<R> {
    fn send(
        &self,
        endpoint: &str,
        auth_ref: Option<&str>,
        request_body: &str,
        timeout: Duration,
        streaming: bool,
    ) -> Result<TransportResponse, TransportError> {
        if streaming {
            return Err(TransportError::UnsupportedStreaming);
        }
        if timeout.is_zero() {
            return Err(TransportError::Timeout);
        }
        let endpoint = self.validate_endpoint(endpoint)?;
        let mut request = self
            .client
            .post(endpoint)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::ACCEPT, "application/json")
            .body(request_body.to_owned());
        if let Some(auth_ref) = auth_ref {
            remaining_timeout(timeout, self.deadline).ok_or(TransportError::Timeout)?;
            let credential = self
                .resolver
                .resolve(auth_ref)
                .map_err(|_| TransportError::Credential)?;
            request = request.header(
                reqwest::header::AUTHORIZATION,
                format!("Bearer {}", credential.0),
            );
        }
        let timeout = remaining_timeout(timeout, self.deadline).ok_or(TransportError::Timeout)?;
        let response = request.timeout(timeout).send().map_err(|error| {
            if error.is_timeout() {
                TransportError::Timeout
            } else {
                TransportError::Network
            }
        })?;
        let status_code = response.status().as_u16();
        if (300..400).contains(&status_code) {
            return Err(TransportError::Redirect);
        }
        // A broken error page must not overwrite known authentication, policy,
        // rate-limit or upstream status with a retryable body-read failure.
        if !(200..300).contains(&status_code) {
            return Ok(TransportResponse::body(status_code, String::new()));
        }
        let body = self.read_bounded_body(response)?;
        Ok(TransportResponse::body(status_code, body))
    }
}

/// A bounded, non-streaming HTTP transport for Anthropic's x-api-key protocol.
/// Credential lookup remains injected and the resolved secret never enters a
/// public error, debug, or audit value.
pub struct HttpAnthropicTransport<R: CredentialResolver> {
    client: Client,
    resolver: Arc<R>,
    deadline: Option<Instant>,
    max_response_bytes: usize,
    allow_loopback_http: bool,
}

impl<R: CredentialResolver> fmt::Debug for HttpAnthropicTransport<R> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HttpAnthropicTransport")
            .field("max_response_bytes", &self.max_response_bytes)
            .field("allow_loopback_http", &self.allow_loopback_http)
            .finish_non_exhaustive()
    }
}

impl<R: CredentialResolver> HttpAnthropicTransport<R> {
    pub fn new(resolver: R) -> Result<Self, HttpTransportBuildError> {
        let client = Client::builder()
            .redirect(Policy::none())
            .retry(reqwest::retry::never())
            .referer(false)
            .no_proxy()
            .build()
            .map_err(|_| HttpTransportBuildError::Client)?;
        Ok(Self {
            client,
            resolver: Arc::new(resolver),
            deadline: None,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            allow_loopback_http: false,
        })
    }

    pub(crate) fn with_deadline(mut self, deadline: Instant) -> Self {
        self.deadline = Some(deadline);
        self
    }

    pub fn with_max_response_bytes(mut self, max_response_bytes: usize) -> Self {
        self.max_response_bytes = max_response_bytes.max(1);
        self
    }

    pub fn allow_loopback_http_for_tests(mut self) -> Self {
        self.allow_loopback_http = true;
        self
    }

    fn validate_endpoint(&self, endpoint: &str) -> Result<reqwest::Url, AnthropicTransportError> {
        let url =
            reqwest::Url::parse(endpoint).map_err(|_| AnthropicTransportError::InvalidEndpoint)?;
        if url.username() != "" || url.password().is_some() || url.fragment().is_some() {
            return Err(AnthropicTransportError::InvalidEndpoint);
        }
        match url.scheme() {
            "https" => Ok(url),
            "http" if self.allow_loopback_http && is_loopback_host(url.host_str()) => Ok(url),
            _ => Err(AnthropicTransportError::InvalidEndpoint),
        }
    }

    fn read_bounded_body(&self, response: Response) -> Result<String, AnthropicTransportError> {
        if response
            .content_length()
            .is_some_and(|length| length > self.max_response_bytes as u64)
        {
            return Err(AnthropicTransportError::ResponseTooLarge);
        }
        let mut bytes = Vec::with_capacity(self.max_response_bytes.min(64 * 1024));
        let mut limited = response.take(self.max_response_bytes as u64 + 1);
        limited.read_to_end(&mut bytes).map_err(|error| {
            if interrupted_body_has_stop_signal(&bytes) {
                return AnthropicTransportError::UnsafeResponse;
            }
            if is_body_timeout(&error) {
                AnthropicTransportError::Timeout
            } else {
                AnthropicTransportError::Network
            }
        })?;
        if bytes.len() > self.max_response_bytes {
            return Err(AnthropicTransportError::ResponseTooLarge);
        }
        String::from_utf8(bytes).map_err(|_| AnthropicTransportError::InvalidResponse)
    }
}

impl<R: CredentialResolver> AnthropicTransport for HttpAnthropicTransport<R> {
    fn send(
        &self,
        endpoint: &str,
        headers: &AnthropicHeaders,
        request_body: &str,
        timeout: Duration,
        streaming: bool,
    ) -> Result<TransportResponse, AnthropicTransportError> {
        if streaming {
            return Err(AnthropicTransportError::UnsupportedStreaming);
        }
        if timeout.is_zero() {
            return Err(AnthropicTransportError::Timeout);
        }
        let endpoint = self.validate_endpoint(endpoint)?;
        remaining_timeout(timeout, self.deadline).ok_or(AnthropicTransportError::Timeout)?;
        let credential = headers
            .api_key_ref
            .as_deref()
            .ok_or(AnthropicTransportError::Credential)
            .and_then(|auth_ref| {
                self.resolver
                    .resolve(auth_ref)
                    .map_err(|_| AnthropicTransportError::Credential)
            })?;
        let request = self
            .client
            .post(endpoint)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::ACCEPT, "application/json")
            .header(
                reqwest::header::HeaderName::from_static("x-api-key"),
                credential.0,
            )
            .header(
                reqwest::header::HeaderName::from_static("anthropic-version"),
                headers.anthropic_version.as_str(),
            )
            .body(request_body.to_owned());
        let timeout =
            remaining_timeout(timeout, self.deadline).ok_or(AnthropicTransportError::Timeout)?;
        let response = request.timeout(timeout).send().map_err(|error| {
            if error.is_timeout() {
                AnthropicTransportError::Timeout
            } else {
                AnthropicTransportError::Network
            }
        })?;
        let status_code = response.status().as_u16();
        if (300..400).contains(&status_code) {
            return Err(AnthropicTransportError::Redirect);
        }
        if !(200..300).contains(&status_code) {
            return Ok(TransportResponse::body(status_code, String::new()));
        }
        let body = self.read_bounded_body(response)?;
        Ok(TransportResponse::body(status_code, body))
    }
}

// Only inspect an interrupted body; never return the bytes in a transport error.
// A split UTF-8 tail must not erase an earlier, fully received stop signal.
fn interrupted_body_has_stop_signal(bytes: &[u8]) -> bool {
    let prefix = match std::str::from_utf8(bytes) {
        Ok(body) => body,
        Err(error) => std::str::from_utf8(&bytes[..error.valid_up_to()])
            .expect("valid_up_to defines a valid UTF-8 prefix"),
    };
    crate::provider_recovery::wire_eof_reason(prefix)
        == crate::model_adapter::DecisionOutputRejection::UnsafeTermination
}

// reqwest's blocking Read wraps body errors as io::ErrorKind::Other. Preserve
// its timeout classification without exposing the inner error/URL to callers.
fn is_body_timeout(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::TimedOut
        || error
            .get_ref()
            .and_then(|source| source.downcast_ref::<reqwest::Error>())
            .is_some_and(reqwest::Error::is_timeout)
}

fn is_loopback_host(host: Option<&str>) -> bool {
    matches!(host, Some("localhost" | "127.0.0.1" | "[::1]" | "::1"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct SlowResolver(Arc<AtomicUsize>);

    impl CredentialResolver for SlowResolver {
        fn resolve(&self, _: &str) -> Result<ResolvedCredential, CredentialError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(120));
            ResolvedCredential::bearer("synthetic")
        }
    }

    #[test]
    fn deadline_only_shortens_the_request_timeout() {
        let timeout = Duration::from_secs(10);
        assert_eq!(remaining_timeout(timeout, None), Some(timeout));
        let later = Instant::now() + Duration::from_secs(30);
        assert_eq!(remaining_timeout(timeout, Some(later)), Some(timeout));
        let sooner = Instant::now() + Duration::from_secs(2);
        let capped = remaining_timeout(timeout, Some(sooner)).unwrap();
        assert!(capped <= Duration::from_secs(2));
    }

    #[test]
    fn deadline_blocks_both_transports_before_and_after_resolution() {
        for expired in [true, false] {
            for messages in [false, true] {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                listener.set_nonblocking(true).unwrap();
                let url = format!("http://{}/", listener.local_addr().unwrap());
                let calls = Arc::new(AtomicUsize::new(0));
                let resolver = SlowResolver(calls.clone());
                let timeout = Duration::from_secs(1);
                let deadline =
                    || Instant::now() + Duration::from_millis(if expired { 0 } else { 100 });
                if messages {
                    let headers = AnthropicHeaders {
                        api_key_ref: Some("secret-ref:fixture".into()),
                        anthropic_version: "2023-06-01".into(),
                    };
                    let result = HttpAnthropicTransport::new(resolver)
                        .unwrap()
                        .allow_loopback_http_for_tests()
                        .with_deadline(deadline())
                        .send(&url, &headers, "{}", timeout, false);
                    assert!(matches!(result, Err(AnthropicTransportError::Timeout)));
                } else {
                    let result = HttpProviderTransport::new(resolver)
                        .unwrap()
                        .allow_loopback_http_for_tests()
                        .with_deadline(deadline())
                        .send(&url, Some("secret-ref:fixture"), "{}", timeout, false);
                    assert!(matches!(result, Err(TransportError::Timeout)));
                }
                assert_eq!(calls.load(Ordering::SeqCst), usize::from(!expired));
                assert_eq!(
                    listener.accept().unwrap_err().kind(),
                    std::io::ErrorKind::WouldBlock
                );
            }
        }
    }

    #[test]
    fn split_utf8_tail_preserves_earlier_stop_evidence_but_not_prose() {
        let mut refused = br#"{"choices":[{"message":{"refusal":"no","content":""#.to_vec();
        refused.extend_from_slice(&[0xe4, 0xb8]);
        assert!(interrupted_body_has_stop_signal(&refused));
        let mut prose = br#"{"choices":[{"message":{"content":"refusal content_filter "#.to_vec();
        prose.extend_from_slice(&[0xe4, 0xb8]);
        assert!(!interrupted_body_has_stop_signal(&prose));
        assert!(!interrupted_body_has_stop_signal(&[0xff]));
    }
}
