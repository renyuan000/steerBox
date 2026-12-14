//! Local profile metadata only. Loading validates references without resolving them.
use std::collections::BTreeSet;
use std::error::Error;
use std::io::{self, Write};
use steerbox::redaction::redact_text;
use steerbox::runtime_config::RuntimeConfig;

pub(super) fn profiles(args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    write_profiles(args, io::stdout().lock())
}

pub(super) fn token_limit(mut args: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    let invalid = "expected config token-limit <config.json> [--expect <unset|N> --set <N>]";
    let path = args.next().ok_or(invalid)?;
    let parse = |value: &str| {
        if !value.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid);
        }
        value.parse::<u64>().map_err(|_| invalid)
    };
    let limit = match args.next().as_deref() {
        None => RuntimeConfig::project_token_limit(path.as_ref())?,
        Some("--expect") => {
            let expected = match args.next().as_deref() {
                Some("unset") => None,
                Some(value) => Some(parse(value)?),
                None => return Err(invalid.into()),
            };
            if args.next().as_deref() != Some("--set") {
                return Err(invalid.into());
            }
            let limit = parse(&args.next().ok_or(invalid)?)?;
            if args.next().is_some() {
                return Err(invalid.into());
            }
            RuntimeConfig::set_project_token_limit(path.as_ref(), expected, limit)?;
            Some(limit)
        }
        _ => return Err(invalid.into()),
    };
    println!(
        "reported_token_limit={}",
        limit.map_or_else(|| "unset".into(), |n| n.to_string())
    );
    Ok(())
}

// Match the bounded action ID alphabet. Only model names also support
// slash-separated namespaces, as documented in PROVIDER_PROTOCOL_MATRIX.
pub(super) fn safe_id(value: &str, model: bool) -> bool {
    if value.len() > 128 || (!model && value.contains('/')) {
        return false;
    }
    value.split('/').all(|part| {
        let lower = part.to_ascii_lowercase();
        !matches!(part, "" | "." | "..")
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'))
            && !lower.split(':').any(|s| {
                matches!(s, "" | "env" | "keychain" | "secret-ref" | "http" | "https")
                    || ["sk-", "pk-", "rk-"].iter().any(|p| s.starts_with(p))
            })
            && redact_text(part).is_ok_and(|clean| clean == part)
    })
}

pub(super) fn private_fields(config: &RuntimeConfig) -> BTreeSet<&str> {
    let mut private = BTreeSet::new();
    for profile in &config.model_profiles {
        private.insert(profile.endpoint.as_str());
        if let Some(reference) = profile.auth_ref.as_deref() {
            private.insert(reference);
        }
    }
    private
}

pub(super) fn write_profiles(
    mut args: impl Iterator<Item = String>,
    mut output: impl Write,
) -> Result<(), Box<dyn Error>> {
    let usage = "expected exactly one config path";
    let path = args.next().ok_or(usage)?;
    if path.trim().is_empty() || args.next().is_some() {
        return Err(usage.into());
    }
    let config = RuntimeConfig::load(path).map_err(|_| "cannot load or validate configuration")?;
    // A label can also duplicate a different profile's private field.
    let private = private_fields(&config);

    let mut rows = Vec::new();
    for profile in &config.model_profiles {
        let wire = profile.wire_model_name();
        let labels = [
            (profile.model_id.as_str(), true),
            (wire, true),
            (profile.provider.as_str(), false),
            (profile.endpoint_protocol.as_str(), false),
        ];
        if labels
            .into_iter()
            .chain(profile.capabilities.iter().map(|s| (s.as_str(), false)))
            .any(|(s, model)| private.contains(s) || !safe_id(s, model))
        {
            return Err("unsafe profile metadata".into());
        }
        rows.push(serde_json::json!({
            "model_id": profile.model_id,
            "wire_model": wire,
            "protocol": profile.endpoint_protocol,
            "provider": profile.provider,
            "credential_ref_configured": profile.auth_ref.is_some(),
            "capabilities": profile.capabilities,
        }));
    }
    serde_json::to_writer(&mut output, &rows).map_err(|_| "cannot write profile metadata")?;
    writeln!(output).map_err(|_| "cannot write profile metadata")?;
    Ok(())
}
