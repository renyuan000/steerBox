//! Trusted host boundary. A recorded start cannot be exchanged for a new request.
use super::*;
use crate::anthropic_adapter::AnthropicTransport;
use crate::http_transport::{CredentialResolver, HttpAnthropicTransport, HttpProviderTransport};
use crate::loop_controller::source_patch;
use crate::model_economics::reservation::CallReservation;
use crate::provider_adapter::{ProviderErrorClass, ProviderTransport};
use crate::recovery_input::proposal::ProposalDestination;
use crate::runtime_config::FrozenRepair;

#[cfg(test)]
mod tests;
#[cfg(test)]
pub(in super::super) use tests::check_invocation;

/// Supply a fresh fee decision and a private, operator-selected output directory.
pub struct RepairProposalRequest<'a> {
    pub config: &'a Path,
    pub task: &'a str,
    pub workspace: &'a Path,
    pub key: &'a str,
    pub expected_build: &'a str,
    pub directory: &'a Path,
    pub fee: RepairFeeOnce,
}

/// One potentially billable call. None can also mean an interrupted write or
/// uncertain delivery. Inspect the journals in that case. Never retry.
pub fn request_repair_proposal(
    input: RepairProposalRequest<'_>,
    resolver: &impl CredentialResolver,
) -> Option<Value> {
    let pending = with_preview(
        input.config,
        input.task,
        input.workspace,
        input.key,
        input.expected_build,
        None,
        |build, ledger, reviewed| {
            let output = ProposalDestination::prepare(
                input.directory,
                input.workspace,
                &reviewed.config.data_root,
            )
            .ok()?;
            let wire = reviewed.config.freeze_repair(
                &input.fee.tariff.identity.model_id,
                reviewed.request.clone(),
                input.fee.tariff.max_output_tokens.try_into().ok()?,
                HttpProviderTransport::new(resolver).ok()?,
                HttpAnthropicTransport::new(resolver).ok()?,
            )?;
            begin(
                build,
                ledger,
                reviewed,
                input.fee,
                input.workspace,
                output,
                wire,
            )
        },
    )?;
    // No event, approval or model journal lock crosses the provider boundary.
    pending.execute(input.workspace)
}

struct Pending<P: ProviderTransport, A: AnthropicTransport> {
    config: RuntimeConfig,
    workspace_ref: String,
    wire: FrozenRepair<P, A>,
    wire_model: String,
    protocol: String,
    tariff: CallReservation,
    output: ProposalDestination,
    approval: ApprovalRequest,
    start: EventEnvelope,
}

fn begin<P: ProviderTransport, A: AnthropicTransport>(
    build: &BuildIntent,
    ledger: &PinnedApprovalLedger<'_>,
    reviewed: Reviewed<'_>,
    fee: RepairFeeOnce,
    workspace: &Path,
    output: ProposalDestination,
    wire: FrozenRepair<P, A>,
) -> Option<Pending<P, A>> {
    let Reviewed {
        config,
        report,
        request,
    } = reviewed;
    let root = root_id(build)?;
    let intent = disclosure::bound_request(build, ledger, &report, &fee.review_sha256)?;
    // Reconstructing an intent creates fresh timestamps. Only the stored
    // operator grant determines the actual deadline for entering transport.
    let approval = crate::approval_contract::live_fixed_disclosure(ledger.records, &intent)
        .ok()?
        .request
        .clone();
    let workspace_ref = source_patch::identity(config, workspace).ok()?;
    let protocol = report["protocol"].as_str()?.to_owned();
    let tariff = fee.tariff.clone();
    let audit_ids = ["model_started", "model_completed", "model_failed"]
        .map(|suffix| format!("{root}:repair:{suffix}"));
    if wire.input_hash() != report["input_hash"].as_str()?
        || !ledger.can_append_original_events(3)
        || ledger
            .events
            .iter()
            .any(|event| audit_ids.contains(&event.event_id))
        || !control::clear(config, &root, &approval.request_id)
    {
        return None;
    }
    output.revalidate().ok()?;
    let charge = dispatch::commit_start(build, ledger, &report, fee)?;
    let state = StateStore::replay(ledger.events.iter().chain([&charge])).ok()?;
    let start = state.task_run(&root)?.repair_call_event(
        &build.project_id,
        "model_call_started",
        charge.sequence_no?.checked_add(1)?,
    )?;
    if Utc::now() >= approval.expires_at || !control::clear(config, &root, &approval.request_id) {
        return None;
    }
    ledger.append_after_charge(&charge, &start)?;
    Some(Pending {
        config: config.clone(),
        workspace_ref,
        wire,
        wire_model: request.model,
        protocol,
        tariff,
        output,
        approval,
        start,
    })
}

impl<P: ProviderTransport, A: AnthropicTransport> Pending<P, A> {
    fn execute(self, workspace: &Path) -> Option<Value> {
        let root = &self.start.aggregate_id;
        let store = ModelCallStore::open(self.config.model_calls_path()).ok()?;
        let clear = || control::clear(&self.config, root, &self.approval.request_id);
        self.output.revalidate().ok()?;
        if !clear() || Utc::now() >= self.approval.expires_at {
            return None;
        }
        let response = self.wire.send_once().and_then(|reply| {
            if reply.model == self.wire_model {
                Ok(reply)
            } else {
                Err((ProviderErrorClass::ResponseParse, reply.usage))
            }
        });
        outcome::record(&store, &self.start, &response)?;
        let kind = if response.is_ok() {
            "model_call_completed"
        } else {
            "model_call_failed"
        };
        let terminal = finish(&self.config, &self.workspace_ref, &self.start, kind)?;
        let usage = match &response {
            Ok(reply) => reply.usage.as_ref(),
            Err((_, usage)) => usage.as_ref(),
        };
        let price = self.tariff.settle(usage)?;
        let mut proposal = None;
        if let Ok(reply) = response {
            if !price.usage_uncertain
                && !price.overrun
                && clear()
                && crate::tool_executor::source_patch::review_provider_response(
                    workspace,
                    TARGET,
                    ORIGINAL,
                    &self.protocol,
                    &reply,
                )
                .is_ok()
                && clear()
            {
                self.output.stage(&reply.text).ok()?;
                self.output.verify_staged(&reply.text).ok()?;
                if !clear() {
                    return None;
                }
                self.output.publish(&reply.text).ok()?;
                proposal = Some(digest(reply.text.as_bytes()));
            }
        }
        Some(json!({
            "schema":"empty-sum-v1:repair-response:1", "review_required":true,
            "model_outcome":kind, "start_sequence":self.start.sequence_no,
            "terminal_sequence":terminal, "proposal_sha256":proposal,
            "source_published":false, "actual_cost":"unknown",
            "local_charge_nusd":price.charged_nusd,"usage_uncertain":price.usage_uncertain,
            "cache_estimated":price.cache_estimated,"overrun":price.overrun,
        }))
    }
}

fn finish(
    config: &RuntimeConfig,
    workspace_ref: &str,
    start: &EventEnvelope,
    kind: &str,
) -> Option<u64> {
    let (_lock, pinned, history) = source_patch::original_history(config, workspace_ref, TARGET)?;
    let index = usize::try_from(start.sequence_no?).ok()?.checked_sub(1)?;
    if history.get(index)? != start {
        return None;
    }
    let project = start.project_id.as_deref()?;
    let sequence = (history.len() as u64).checked_add(1)?;
    let state = StateStore::rebuild(&history).ok()?;
    let end = state
        .task_run(&start.aggregate_id)?
        .repair_call_event(project, kind, sequence)?;
    StateStore::replay(history.iter().chain([&end])).ok()?;
    source_patch::append_original_events(
        &config.events_path(),
        &pinned,
        &history,
        project,
        &[end],
    )?;
    Some(sequence)
}
