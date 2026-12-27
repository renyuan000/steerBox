//! Reconstruct one reviewed request. A preview alone never grants permission.
use super::*;
use crate::domain::repair_claim::{ORIGINAL, TARGET};
use crate::model_call_store::ModelCallStore;
use crate::provider_adapter::ProviderRequest;
use crate::runtime_config::{RuntimeConfig, ANTHROPIC_MESSAGES_PROTOCOL};

mod control;
mod disclosure;
pub(super) mod dispatch;
pub(super) mod invocation;
mod journal;
mod messages;
mod outcome;
mod publication;
mod recheck;
mod review;
pub use disclosure::disclosure_approval;
pub use dispatch::{start_repair_dispatch, RepairFeeOnce};
pub use invocation::{request_repair_proposal, RepairProposalRequest};
pub use publication::{publication_approval, publish_repair};
pub use recheck::{
    build_recheck, close_repair_verification, inspect_recheck, preflight_recheck,
    preflight_recheck_test, recheck_build_approval, recheck_test_approval, test_recheck,
};
pub use review::{inspect_repair_proposal, RepairReview};

struct Reviewed<'a> {
    config: &'a RuntimeConfig,
    report: Value,
    request: ProviderRequest,
}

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
        |_, _, reviewed| Some(reviewed.report),
    )
}

fn with_preview<T>(
    config: &Path,
    task: &str,
    workspace: &Path,
    key: &str,
    expected_build: &str,
    expected_claim: Option<&str>,
    finish: impl FnOnce(&BuildIntent, &PinnedApprovalLedger<'_>, Reviewed<'_>) -> Option<T>,
) -> Option<T> {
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
                    let reviewed = reviewed_request(config, &hold, source, &diagnostic)?;
                    finish(build, ledger, reviewed)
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
    Some(reviewed_request(config, hold, source, diagnostic)?.report)
}

fn reviewed_request<'a>(
    config: &'a RuntimeConfig,
    hold: &reservation::VerifiedReservation,
    source: &str,
    diagnostic: &Value,
) -> Option<Reviewed<'a>> {
    let claim = &hold.claim;
    let quote = &claim.reservation;
    let identity = &quote.identity;
    let profile = config
        .model_profiles
        .iter()
        .find(|p| p.model_id == identity.model_id)?;
    let url = reqwest::Url::parse(&profile.endpoint).ok()?;
    if profile.provider != identity.provider_id
        || (profile.endpoint_protocol == ANTHROPIC_MESSAGES_PROTOCOL && profile.auth_ref.is_none())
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
        request.clone(),
        u32::try_from(quote.max_output_tokens).ok()?,
    )?;
    // The body alone cannot distinguish relays, endpoint modes or local aliases.
    let report = claim.review(
        hold.sequence,
        diagnostic["projection_sha256"].as_str()?,
        &digest(&serde_json::to_vec(profile).ok()?),
        &input_hash,
        &profile.endpoint_protocol,
    )?;
    Some(Reviewed {
        config,
        report,
        request,
    })
}
