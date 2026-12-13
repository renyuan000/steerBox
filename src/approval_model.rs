//! Project-local reviewer selection. No transport, tool or approval-store access.
use crate::audit_store::{append_jsonl, read_jsonl};
use crate::runtime_config::{ModelProfileConfig, RuntimeConfig};
use std::error::Error;

fn resolve<'a>(
    config: &'a RuntimeConfig,
    id: &str,
) -> Result<&'a ModelProfileConfig, Box<dyn Error>> {
    let mut matching = config
        .model_profiles
        .iter()
        .filter(|profile| profile.model_id == id);
    let profile = matching.next().ok_or("unknown approval model")?;
    if matching.next().is_some() || id.trim().is_empty() || id.chars().any(char::is_control) {
        return Err("invalid or ambiguous approval model".into());
    }
    if !profile
        .capabilities
        .iter()
        .any(|capability| capability == "text")
    {
        return Err("approval model requires text capability".into());
    }
    Ok(profile)
}

/// Read the latest local selection and revalidate it against the current configuration.
pub fn current(config: &RuntimeConfig) -> Result<Option<&ModelProfileConfig>, Box<dyn Error>> {
    let path = config.data_root.join(".steerbox/approval-models.jsonl");
    let history = read_jsonl::<Option<String>>(path)?;
    history
        .last()
        .and_then(Option::as_deref)
        .map(|id| resolve(config, id))
        .transpose()
}

/// Record only a validated local ID. A null record clears the preference.
pub fn select<'a>(
    config: &'a RuntimeConfig,
    id: Option<&str>,
) -> Result<Option<&'a ModelProfileConfig>, Box<dyn Error>> {
    let profile = id.map(|id| resolve(config, id)).transpose()?;
    let path = config.data_root.join(".steerbox/approval-models.jsonl");
    let history = read_jsonl::<Option<String>>(&path)?;
    if history.last().and_then(Option::as_deref) != id {
        append_jsonl(path, &id)?;
    }
    Ok(profile)
}
