//! Local review of one request. No send capability or permission leaves this module.
use super::*;
use crate::loop_controller::empty_sum::{ORIGINAL, TARGET};
use crate::model_call_store::ModelCallStore;
use crate::provider_adapter::ProviderRequest;
use crate::runtime_config::RuntimeConfig;

mod disclosure;
mod messages;
pub use disclosure::disclosure_approval;

pub fn preflight_repair(
    config: &Path,
    task: &str,
    workspace: &Path,
    key: &str,
    expected_build: &str,
    expected_claim: &str,
) -> Option<Value> {
    with_preview(
        config,
        task,
        workspace,
        key,
        expected_build,
        Some(expected_claim),
        |_, _, report| Some(report),
    )
}

fn with_preview(
    config: &Path,
    task: &str,
    workspace: &Path,
    key: &str,
    expected_build: &str,
    expected_claim: Option<&str>,
    finish: impl FnOnce(&BuildIntent, &PinnedApprovalLedger<'_>, Value) -> Option<Value>,
) -> Option<Value> {
    reservation::with_repair_inputs(
        config,
        task,
        workspace,
        key,
        expected_build,
        |config, build, ledger, verified, source| {
            let diagnostic = verified.test_diagnostic?;
            let (hold, _) = reservation::verified_reservation(
                build,
                ledger.events,
                key,
                &diagnostic,
                first_request(build, ledger.records.values().map(|r| &r.request))?,
                verified.completed_at?,
            )?;
            if expected_claim.is_some_and(|expected| hold.claim.intent_sha256 != expected) {
                return None;
            }
            ModelCallStore::open(config.model_calls_path())
                .ok()?
                .with_unused_run_identity(&root_id(build)?, &hold.claim.model_call_id, || {
                    let report = preview(config, &hold, source, &diagnostic)?;
                    finish(build, ledger, report)
                })
                .ok()?
        },
    )
}

pub(super) fn preview(
    config: &RuntimeConfig,
    hold: &reservation::VerifiedReservation,
    source: &str,
    diagnostic: &Value,
) -> Option<Value> {
    let claim = &hold.claim;
    let quote = &claim.reservation;
    let identity = &quote.identity;
    let profile = config
        .model_profiles
        .iter()
        .find(|p| p.model_id == identity.model_id)?;
    let url = reqwest::Url::parse(&profile.endpoint).ok()?;
    if profile.provider != identity.provider_id
        || identity.endpoint_id != format!("foreground:{}", profile.model_id)
        || url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || (profile.endpoint_mode.is_base_url() && url.query().is_some())
        || config.reported_token_limit != Some(hold.token_limit)
        || quote.reserved_nusd(hold.token_limit)? != claim.reserved_nusd
    {
        return None;
    }
    let request = ProviderRequest {
        model: profile.wire_model_name().into(),
        messages: messages::messages(source, &diagnostic["projection"])?,
        auth_ref: profile.auth_ref.clone(),
        timeout_ms: 30_000,
        stream: false,
    };
    let input_hash = config.preview_input_hash(
        &profile.model_id,
        request,
        u32::try_from(quote.max_output_tokens).ok()?,
    )?;
    // The body alone cannot distinguish relays, endpoint modes or local aliases.
    let mut report = json!({
        "schema":"empty-sum-v1:repair-preflight:1",
        "status":"review_required", "send_authorized":false, "disclosure_authorized":false,
        "input_bound_verified":false,
        "claim_intent_sha256":claim.intent_sha256, "claim_sequence":hold.sequence,
        "diagnostic_sha256":diagnostic["projection_sha256"].as_str()?,
        "source_path":TARGET, "source_sha256":ORIGINAL,
        "profile_sha256":digest(&serde_json::to_vec(profile).ok()?),
        "protocol":profile.endpoint_protocol, "input_hash":input_hash,
        "max_input_tokens":quote.max_input_tokens, "max_output_tokens":quote.max_output_tokens,
        "reserved_nusd":claim.reserved_nusd,
    });
    report["review_sha256"] = json!(digest(&serde_json::to_vec(&report).ok()?));
    Some(report)
}
