//! A trusted operator's one-call decision. Never infer consent from a file or
//! a saved disclosure approval. The command does not authenticate its caller.
use serde_json::Value;
use std::path::Path;
use steerbox::http_transport::EnvironmentCredentialResolver;
use steerbox::loop_controller::empty_sum::{
    request_repair_proposal, RepairFeeOnce, RepairProposalRequest,
};
use steerbox::model_economics::reservation::CallReservation;

pub(super) fn request(args: &[String]) -> Result<Value, &'static str> {
    let input = parse(args).ok_or("invalid fixed repair request arguments")?;
    request_repair_proposal(input, &EnvironmentCredentialResolver)
        .ok_or("fixed repair request unconfirmed, inspect journals before any further action")
}

pub(super) fn sha256_hex(value: &str) -> Option<&str> {
    let hex = value.strip_prefix("sha256:")?;
    (hex.len() == 64
        && hex
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()))
    .then_some(hex)
}

pub(super) fn delivered(report: &Value) -> bool {
    report["model_outcome"] == "model_call_completed"
        && report["proposal_sha256"]
            .as_str()
            .and_then(sha256_hex)
            .is_some()
        && report["usage_uncertain"] == false
        && report["overrun"] == false
}

fn parse(args: &[String]) -> Option<RepairProposalRequest<'_>> {
    let [config, task, workspace, key, build, flags @ ..] = args else {
        return None;
    };
    let mut values = flags.iter().map(String::as_str);
    let mut option = |expected: &str| {
        (values.next()? == expected).then_some(())?;
        values.next()
    };
    let directory = option("--proposal-dir")?;
    let source = option("--credential-source")?;
    let review = option("--authorize-fee-once")?;
    let call = option("--model-call-id")?;
    let json = option("--confirmed-tariff-json")?;
    let limit = option("--local-limit-nusd")?;
    if option("--accept-unverified-input")? != "once"
        || option("--accept-actual-invoice")? != "once"
        || values.next().is_some()
        || source != "env"
        || [config.as_str(), task, workspace, key, directory]
            .iter()
            .any(|s| s.is_empty() || s.trim() != *s || s.starts_with('-'))
        || !Path::new(workspace).is_absolute()
        || !Path::new(directory).is_absolute()
        || sha256_hex(review).is_none()
        || call != format!("call-p13-{}-repair-step-1", sha256_hex(build)?)
        || !limit.bytes().all(|b| b.is_ascii_digit())
        || json.len() > 4096
    {
        return None;
    }
    let local_limit_nusd = limit.parse::<u64>().ok()?;
    // Decode directly to reject duplicate fields, then exclude serde's
    // positional array representation of structs at both object levels.
    let tariff: CallReservation = serde_json::from_str(json).ok()?;
    if !serde_json::from_str::<Value>(json).ok()?["identity"].is_object()
        || tariff.reserved_nusd(u64::MAX)? > local_limit_nusd
    {
        return None;
    }
    Some(RepairProposalRequest {
        config: config.as_ref(),
        task,
        workspace: workspace.as_ref(),
        key,
        expected_build: build,
        directory: directory.as_ref(),
        fee: RepairFeeOnce {
            review_sha256: review.into(),
            model_call_id: call.into(),
            tariff,
            local_limit_nusd,
            accept_unverified_input: true,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn settlement_alone_does_not_mean_a_private_proposal_was_delivered() {
        let report = json!({
            "model_outcome":"model_call_completed", "proposal_sha256":format!("sha256:{}", "a".repeat(64)),
            "usage_uncertain":false, "overrun":false,
        });
        assert!(delivered(&report));
        for (field, value) in [
            ("proposal_sha256", Value::Null),
            ("model_outcome", json!("model_call_failed")),
            ("usage_uncertain", json!(true)),
            ("overrun", json!(true)),
        ] {
            let mut incomplete = report.clone();
            incomplete[field] = value;
            assert!(!delivered(&incomplete));
        }
    }
}
