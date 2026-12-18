//! Offline credential availability only; never constructs a provider transport.
use std::error::Error;
use std::fmt;
use std::io::{self, Write};
use steerbox::http_transport::{
    valid_environment_reference, CredentialError, CredentialResolver, EnvironmentCredentialResolver,
};
use steerbox::runtime_config::RuntimeConfig;

const OUTPUT_FAILED: &str = "credential check output failed";
const INVALID: &str = "invalid check-credential arguments";

/// A non-ready result has already been written and flushed to stdout.
#[derive(Debug)]
pub(crate) struct CredentialCheckFailed;

impl fmt::Display for CredentialCheckFailed {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("offline credential check failed")
    }
}

impl Error for CredentialCheckFailed {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Availability {
    Ready,
    NoReference,
    Missing,
    Rejected,
    Unavailable,
}

impl Availability {
    fn json(self, explain: bool) -> &'static str {
        match self {
            Self::Ready => r#"{"credential":"ready","network_used":false}"#,
            Self::NoReference if explain => {
                r#"{"credential":"missing","network_used":false,"reason":"reference_missing"}"#
            }
            Self::Missing if explain => {
                r#"{"credential":"missing","network_used":false,"reason":"environment_missing"}"#
            }
            Self::NoReference | Self::Missing => r#"{"credential":"missing","network_used":false}"#,
            Self::Rejected => r#"{"credential":"rejected","network_used":false}"#,
            Self::Unavailable => r#"{"credential":"unavailable","network_used":false}"#,
        }
    }
}

#[cfg(test)]
mod availability_tests {
    use super::Availability;

    #[test]
    fn explain_only_adds_fixed_missing_reason_codes() {
        assert_eq!(
            Availability::NoReference.json(true),
            r#"{"credential":"missing","network_used":false,"reason":"reference_missing"}"#
        );
        assert_eq!(
            Availability::Missing.json(true),
            r#"{"credential":"missing","network_used":false,"reason":"environment_missing"}"#
        );
        assert_eq!(
            Availability::NoReference.json(false),
            r#"{"credential":"missing","network_used":false}"#
        );
        assert_eq!(
            Availability::Ready.json(true),
            r#"{"credential":"ready","network_used":false}"#
        );
    }
}

fn check(
    config: &RuntimeConfig,
    model_id: &str,
    resolver: &impl CredentialResolver,
) -> Availability {
    // Match the foreground runner's exact local ID lookup, without wire-model fallback.
    let mut profiles = config
        .model_profiles
        .iter()
        .filter(|p| p.model_id == model_id);
    let Some(profile) = profiles.next() else {
        return Availability::Unavailable;
    };
    if profiles.next().is_some() {
        return Availability::Unavailable;
    }
    let Some(reference) = profile.auth_ref.as_deref() else {
        return Availability::NoReference;
    };
    if !valid_environment_reference(reference) {
        return Availability::Rejected;
    }
    match resolver.resolve(reference) {
        Ok(_) => Availability::Ready,
        Err(CredentialError::Missing) => Availability::Missing,
        Err(CredentialError::Rejected) => Availability::Rejected,
        Err(CredentialError::Unavailable) => Availability::Unavailable,
    }
}

fn report(
    state: Availability,
    explain: bool,
    output: &mut impl Write,
) -> Result<(), Box<dyn Error>> {
    writeln!(output, "{}", state.json(explain)).map_err(|_| OUTPUT_FAILED)?;
    output.flush().map_err(|_| OUTPUT_FAILED)?;
    if state != Availability::Ready {
        return Err(Box::new(CredentialCheckFailed));
    }
    Ok(())
}

pub(crate) fn run(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let config_path = args.next().ok_or(INVALID)?;
    let model_id = args.next().ok_or(INVALID)?;
    let explain = match args.next().as_deref() {
        None => false,
        Some("--explain") => true,
        _ => return Err(INVALID.into()),
    };
    if args.next().is_some()
        || config_path.is_empty()
        || model_id.trim().is_empty()
        || model_id == "--explain"
    {
        return Err(INVALID.into());
    }
    let state = match RuntimeConfig::load_bounded(config_path) {
        Ok(config) => check(&config, &model_id, &EnvironmentCredentialResolver),
        Err(_) => Availability::Unavailable,
    };
    report(state, explain, &mut io::stdout().lock())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use steerbox::http_transport::ResolvedCredential;

    struct SyntheticResolver {
        error: Option<CredentialError>,
        calls: AtomicUsize,
    }

    impl CredentialResolver for SyntheticResolver {
        fn resolve(&self, reference: &str) -> Result<ResolvedCredential, CredentialError> {
            assert_eq!(reference, "env:STEERBOX_SYNTHETIC_CREDENTIAL");
            self.calls.fetch_add(1, Ordering::Relaxed);
            match self.error {
                Some(error) => Err(error),
                None => ResolvedCredential::bearer("synthetic-only"),
            }
        }
    }

    fn fixture() -> RuntimeConfig {
        RuntimeConfig::from_json_str(
            r#"{"schema_version":1,"project_ref":"credential-check-test",
            "data_root":"/temp/steerbox/credential-check-test",
            "model_profiles":[{"model_id":"synthetic-model","provider":"openai-compatible",
            "endpoint":"https://synthetic.invalid/v1",
            "auth_ref":"env:STEERBOX_SYNTHETIC_CREDENTIAL","capabilities":["text"]}]}"#,
        )
        .unwrap()
    }

    #[test]
    fn preserves_safe_resolver_categories_and_only_ready_succeeds() {
        for (error, expected) in [
            (None, "ready"),
            (Some(CredentialError::Missing), "missing"),
            (Some(CredentialError::Rejected), "rejected"),
            (Some(CredentialError::Unavailable), "unavailable"),
        ] {
            let resolver = SyntheticResolver {
                error,
                calls: AtomicUsize::new(0),
            };
            let state = check(&fixture(), "synthetic-model", &resolver);
            assert_eq!(resolver.calls.load(Ordering::Relaxed), 1);
            let mut output = Vec::new();
            let result = report(state, false, &mut output);
            assert_eq!(result.is_ok(), expected == "ready");
            if let Err(error) = result {
                assert!(error.is::<CredentialCheckFailed>());
                assert_eq!(error.to_string(), "offline credential check failed");
            }
            let line = format!("{{\"credential\":\"{expected}\",\"network_used\":false}}\n");
            assert_eq!(output, line.as_bytes());
        }
    }

    #[test]
    fn missing_or_unsupported_reference_and_unknown_model_never_resolve() {
        let resolver = SyntheticResolver {
            error: None,
            calls: AtomicUsize::new(0),
        };
        let mut config = fixture();
        config.model_profiles[0].wire_model = Some("wire-only".into());
        assert_eq!(
            check(&config, "wire-only", &resolver),
            Availability::Unavailable
        );
        let lookup = |config: &RuntimeConfig| check(config, "synthetic-model", &resolver);
        config.model_profiles[0].auth_ref = None;
        assert_eq!(lookup(&config), Availability::NoReference);
        config.model_profiles[0].auth_ref = Some("vault:synthetic".into());
        assert_eq!(lookup(&config), Availability::Rejected);
        config.model_profiles[0].auth_ref = Some("env:INVALID-NAME".into());
        assert_eq!(lookup(&config), Availability::Rejected);
        assert_eq!(resolver.calls.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn invalid_arguments_and_failed_output_are_not_reported_findings() {
        let error = run(std::iter::empty()).unwrap_err();
        assert!(!error.is::<CredentialCheckFailed>());
        assert_eq!(error.to_string(), INVALID);
        for args in [
            vec![
                "config".into(),
                "model".into(),
                "--explain".into(),
                "--explain".into(),
            ],
            vec!["config".into(), "model".into(), "--unknown".into()],
            vec![
                "config".into(),
                "model".into(),
                "--explain".into(),
                "private".into(),
            ],
        ] {
            let error = run(args.into_iter()).unwrap_err();
            assert_eq!(error.to_string(), INVALID);
        }

        let mut full: &mut [u8] = &mut [];
        let error = report(Availability::Missing, true, &mut full).unwrap_err();
        assert!(!error.is::<CredentialCheckFailed>());
        assert_eq!(error.to_string(), OUTPUT_FAILED);
    }
}
