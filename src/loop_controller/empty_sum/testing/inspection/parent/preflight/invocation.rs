//! Trusted host boundary. A recorded start cannot be exchanged for a new request.
use super::*;
use crate::anthropic_adapter::AnthropicTransport;
use crate::approval_contract::ApprovalWindow;
use crate::domain::repair_claim::RepairSettlement;
use crate::http_transport::{CredentialResolver, HttpAnthropicTransport, HttpProviderTransport};
use crate::loop_controller::source_patch;
use crate::provider_adapter::{ProviderErrorClass, ProviderTransport, ProviderUsage};
use crate::recovery_input::proposal::ProposalDestination;
use crate::runtime_config::FrozenRepair;

mod credential;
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
    // The transports borrow this invocation's value, never the host resolver.
    let frozen = std::cell::OnceCell::new();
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
            begin_with_wire(
                build,
                ledger,
                reviewed,
                input.fee,
                input.workspace,
                output,
                |reviewed, fee, protocol| {
                    let credential = credential::Frozen::capture(
                        protocol,
                        reviewed.request.auth_ref.as_deref(),
                        resolver,
                    )?;
                    frozen.set(credential).ok()?;
                    let shared = frozen.get()?;
                    reviewed.config.freeze_repair(
                        &fee.tariff.identity.model_id,
                        reviewed.request.clone(),
                        fee.tariff.max_output_tokens.try_into().ok()?,
                        HttpProviderTransport::new(shared).ok()?,
                        HttpAnthropicTransport::new(shared).ok()?,
                    )
                },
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
    output: ProposalDestination,
    approval: ApprovalRequest,
    window: ApprovalWindow,
    start: EventEnvelope,
}

fn begin_with_wire<P: ProviderTransport, A: AnthropicTransport>(
    build: &BuildIntent,
    ledger: &PinnedApprovalLedger<'_>,
    reviewed: Reviewed<'_>,
    fee: RepairFeeOnce,
    workspace: &Path,
    output: ProposalDestination,
    prepare: impl FnOnce(&Reviewed<'_>, &RepairFeeOnce, &str) -> Option<FrozenRepair<P, A>>,
) -> Option<Pending<P, A>> {
    let config = reviewed.config;
    let report = &reviewed.report;
    let root = root_id(build)?;
    let intent = disclosure::bound_request(build, ledger, report, &fee.review_sha256)?;
    // Reconstructing an intent creates fresh timestamps. Only the stored
    // operator grant determines the actual deadline for entering transport.
    let grant = crate::approval_contract::live_fixed_disclosure(ledger.records, &intent).ok()?;
    let window = ApprovalWindow::from_live(grant)?;
    let approval = grant.request.clone();
    let workspace_ref = source_patch::identity(config, workspace).ok()?;
    let protocol = report["protocol"].as_str()?.to_owned();
    let audit_ids = [
        "model_started",
        "model_completed",
        "model_failed",
        "model_settled",
    ]
    .map(|suffix| format!("{root}:repair:{suffix}"));
    if !ledger.can_append_original_events(4)
        || ledger
            .events
            .iter()
            .any(|event| audit_ids.contains(&event.event_id))
        || !journal::ready(config)
    {
        return None;
    }
    output.revalidate().ok()?;
    // Reject stale fees and invalid history before consulting the host resolver.
    // commit_start replays again so the durable charge uses a fresh timestamp.
    dispatch::charge(build, ledger.events, report, &fee)?;
    let allowed =
        || control::clear(config, &root, &approval.request_id) && window.contains(Utc::now());
    if !allowed() {
        return None;
    }
    let wire = prepare(&reviewed, &fee, &protocol)?;
    output.revalidate().ok()?;
    if wire.input_hash() != report["input_hash"].as_str()? || !allowed() {
        return None;
    }
    let charge = dispatch::commit_start(build, ledger, report, fee)?;
    let state = StateStore::replay(ledger.events.iter().chain([&charge])).ok()?;
    let start = state.task_run(&root)?.repair_call_event(
        &build.project_id,
        "model_call_started",
        charge.sequence_no?.checked_add(1)?,
    )?;
    if !dispatch::event_in_window(window, &start) || !allowed() {
        return None;
    }
    ledger.append_after_charge(&charge, &start)?;
    Some(Pending {
        config: config.clone(),
        workspace_ref,
        wire,
        wire_model: reviewed.request.model,
        protocol,
        output,
        approval,
        window,
        start,
    })
}

impl<P: ProviderTransport, A: AnthropicTransport> Pending<P, A> {
    fn execute(self, workspace: &Path) -> Option<Value> {
        self.execute_at(workspace, Utc::now)
    }

    fn execute_at(self, workspace: &Path, now: impl FnOnce() -> DateTime<Utc>) -> Option<Value> {
        let root = &self.start.aggregate_id;
        let store = ModelCallStore::open(self.config.model_calls_path()).ok()?;
        let clear = || control::clear(&self.config, root, &self.approval.request_id);
        self.output.revalidate().ok()?;
        if !dispatch::event_in_window(self.window, &self.start)
            || !clear()
            || !dispatch::after_recorded_start(self.window, &self.start.recorded_at, now())
        {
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
        let (kind, usage, artifact) = match &response {
            Ok(reply) => (
                "model_call_completed",
                reply.usage.as_ref(),
                Some(digest(reply.text.as_bytes())),
            ),
            Err((_, usage)) => ("model_call_failed", usage.as_ref(), None),
        };
        let (settlement_sequence, price) = finish(
            &self.config,
            &self.workspace_ref,
            &self.start,
            kind,
            usage,
            artifact.as_deref(),
        )?;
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
                proposal = artifact;
            }
        }
        Some(json!({
            "schema":"empty-sum-v1:repair-response:1", "review_required":true,
            "model_outcome":price.model_outcome, "start_sequence":self.start.sequence_no,
            "terminal_sequence":price.terminal_sequence, "settlement_sequence":settlement_sequence,
            "proposal_sha256":proposal,
            "source_published":false, "actual_cost":"unknown",
            "local_charge_nusd":price.local_charge_nusd,"usage_uncertain":price.usage_uncertain,
            "cache_estimated":price.cache_estimated,"overrun":price.overrun,
        }))
    }
}

fn finish(
    config: &RuntimeConfig,
    workspace_ref: &str,
    start: &EventEnvelope,
    kind: &str,
    usage: Option<&ProviderUsage>,
    output_artifact_ref: Option<&str>,
) -> Option<(u64, RepairSettlement)> {
    let (_lock, pinned, history) = source_patch::original_history(config, workspace_ref, TARGET)?;
    let index = usize::try_from(start.sequence_no?).ok()?.checked_sub(1)?;
    if history.get(index)? != start {
        return None;
    }
    let project = start.project_id.as_deref()?;
    let sequence = (history.len() as u64).checked_add(1)?;
    let state = StateStore::rebuild(&history).ok()?;
    let run = state.task_run(&start.aggregate_id)?;
    let end = run.repair_call_event(project, kind, sequence)?;
    let next = sequence.checked_add(1)?;
    let pending = match run.repair_settlement_event(&end, usage, output_artifact_ref, next) {
        Some(settled) => vec![end, settled],
        // Preserve the terminal on arithmetic overflow, with no debit or proposal.
        None if run.repair_claim()?.reservation.settle(usage).is_none() => vec![end],
        None => return None,
    };
    let replay = StateStore::replay(history.iter().chain(&pending)).ok()?;
    source_patch::append_original_events(
        &config.events_path(),
        &pinned,
        &history,
        project,
        &pending,
    )?;
    let price = replay.task_run(&start.aggregate_id)?.repair_settlement()?;
    Some((next, price.clone()))
}
