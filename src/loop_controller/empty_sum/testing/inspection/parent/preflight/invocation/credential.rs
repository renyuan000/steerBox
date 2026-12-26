//! One reviewed reference, shared by the two transports for this invocation only.
use crate::http_transport::{CredentialError, CredentialResolver, ResolvedCredential};
use crate::runtime_config::{
    ANTHROPIC_MESSAGES_PROTOCOL, OPENAI_COMPATIBLE_CHAT_PROTOCOL, OPENAI_RESPONSES_PROTOCOL,
};
use std::sync::Mutex;

pub(super) struct Frozen {
    value: Mutex<Option<(String, ResolvedCredential)>>,
}

impl Frozen {
    pub(super) fn capture(
        protocol: &str,
        auth_ref: Option<&str>,
        resolver: &impl CredentialResolver,
    ) -> Option<Self> {
        let value = match (protocol, auth_ref) {
            (OPENAI_COMPATIBLE_CHAT_PROTOCOL | OPENAI_RESPONSES_PROTOCOL, None) => None,
            (
                OPENAI_COMPATIBLE_CHAT_PROTOCOL
                | OPENAI_RESPONSES_PROTOCOL
                | ANTHROPIC_MESSAGES_PROTOCOL,
                Some(name),
            ) if !name.trim().is_empty() => Some((name.to_owned(), resolver.resolve(name).ok()?)),
            _ => return None,
        };
        Some(Self {
            value: Mutex::new(value),
        })
    }
}

impl CredentialResolver for Frozen {
    fn resolve(&self, auth_ref: &str) -> Result<ResolvedCredential, CredentialError> {
        let mut value = self
            .value
            .lock()
            .map_err(|_| CredentialError::Unavailable)?;
        if value.as_ref().is_none_or(|(name, _)| name != auth_ref) {
            return Err(CredentialError::Rejected);
        }
        value
            .take()
            .map(|(_, resolved)| resolved)
            .ok_or(CredentialError::Missing)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const NAME: &str = "env:REPAIR_FIXTURE";

    #[derive(Default)]
    struct Synthetic {
        calls: AtomicUsize,
        failure: Option<CredentialError>,
    }

    impl CredentialResolver for Synthetic {
        fn resolve(&self, name: &str) -> Result<ResolvedCredential, CredentialError> {
            assert_eq!(name, NAME);
            self.calls.fetch_add(1, Ordering::SeqCst);
            if let Some(error) = self.failure {
                return Err(error);
            }
            ResolvedCredential::bearer("synthetic-only")
        }
    }

    #[test]
    fn only_the_reviewed_reference_can_take_the_shared_value_once() {
        for protocol in [
            OPENAI_COMPATIBLE_CHAT_PROTOCOL,
            OPENAI_RESPONSES_PROTOCOL,
            ANTHROPIC_MESSAGES_PROTOCOL,
        ] {
            let host = Synthetic::default();
            let frozen = Frozen::capture(protocol, Some(NAME), &host).unwrap();
            assert_eq!(host.calls.load(Ordering::SeqCst), 1);
            let first = &frozen;
            let second = &frozen;
            assert!(first.resolve("env:OTHER").is_err());
            let credential = second.resolve(NAME).unwrap();
            assert_eq!(format!("{credential:?}"), "ResolvedCredential([REDACTED])");
            assert!(first.resolve(NAME).is_err());
            assert!(second.resolve(NAME).is_err());
            assert_eq!(host.calls.load(Ordering::SeqCst), 1);
        }
    }

    #[test]
    fn anonymous_openai_never_consults_the_host_and_messages_requires_a_reference() {
        let host = Synthetic::default();
        for protocol in [OPENAI_COMPATIBLE_CHAT_PROTOCOL, OPENAI_RESPONSES_PROTOCOL] {
            let frozen = Frozen::capture(protocol, None, &host).unwrap();
            assert!(frozen.resolve(NAME).is_err());
        }
        assert!(Frozen::capture(ANTHROPIC_MESSAGES_PROTOCOL, None, &host).is_none());
        assert!(Frozen::capture(OPENAI_RESPONSES_PROTOCOL, Some(""), &host).is_none());
        assert!(Frozen::capture("unknown", Some(NAME), &host).is_none());
        assert_eq!(host.calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn failed_capture_never_retries_or_falls_back_to_anonymous() {
        for error in [
            CredentialError::Missing,
            CredentialError::Rejected,
            CredentialError::Unavailable,
        ] {
            let host = Synthetic {
                failure: Some(error),
                ..Synthetic::default()
            };
            assert!(Frozen::capture(OPENAI_COMPATIBLE_CHAT_PROTOCOL, Some(NAME), &host).is_none());
            assert_eq!(host.calls.load(Ordering::SeqCst), 1);
        }
    }
}
