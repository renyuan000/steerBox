use super::*;
use crate::anthropic_adapter::{AnthropicHeaders, AnthropicTransportError};
use crate::approval_contract::{
    record_fixed_disclosure, ApprovalDecision, ApprovalScope, ApprovalStatus,
};
use crate::event_log::EventLog;
use crate::loop_controller::empty_sum::ORIGINAL_BYTES;
use crate::provider_adapter::{TransportError, TransportResponse};
use crate::user_command_inbox::{CommandKind, UserCommand, UserCommandInbox};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

struct Relay<'a> {
    case: &'a str,
    calls: AtomicUsize,
    hash: String,
    config: &'a RuntimeConfig,
}

impl ProviderTransport for &Relay<'_> {
    fn send(
        &self,
        _: &str,
        _: Option<&str>,
        body: &str,
        _: Duration,
        stream: bool,
    ) -> Result<TransportResponse, TransportError> {
        assert_eq!(self.calls.fetch_add(1, Ordering::SeqCst), 0);
        assert_eq!(digest(body.as_bytes()), self.hash);
        assert!(!stream);
        let history = EventLog::read_existing(self.config.events_path()).unwrap();
        assert_eq!(history.last().unwrap().event_type, "model_call_started");
        if self.case == "timeout" {
            return Err(TransportError::Timeout);
        }
        let request: Value = serde_json::from_str(body).unwrap();
        let system = request["messages"][0]["content"].as_str().unwrap();
        let mut proposal: Value = serde_json::from_str(system.split_once('\n').unwrap().1).unwrap();
        let params = &mut proposal["action"]["parameters"];
        params["expected"] = json!("let mut total = i64::from(values[0]);");
        params["replacement"] =
            json!("if values.is_empty() { return 0; }\n    let mut total = i64::from(values[0]);");
        if self.case == "wrong_path" {
            params["path"] = json!("checks.rs");
        }
        let model = if self.case == "wrong_model" {
            "other"
        } else {
            "wire"
        };
        let mut reply = json!({
            "id":"private-response", "model":model,
            "choices":[{"message":{"role":"assistant","content":proposal.to_string()},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":50,"completion_tokens":30},
        });
        if self.case == "unknown" {
            reply.as_object_mut().unwrap().remove("usage");
        } else if self.case == "overrun" {
            reply["usage"]["completion_tokens"] = json!(500);
        }
        Ok(TransportResponse::body(200, reply.to_string()))
    }
}

impl AnthropicTransport for &Relay<'_> {
    fn send(
        &self,
        _: &str,
        _: &AnthropicHeaders,
        _: &str,
        _: Duration,
        _: bool,
    ) -> Result<TransportResponse, AnthropicTransportError> {
        panic!("unexpected protocol switch")
    }
}

pub(in super::super::super) fn check_invocation(
    build: &BuildIntent,
    history: &[EventEnvelope],
    hold: &reservation::VerifiedReservation,
    diagnostic: &Value,
) {
    for case in [
        "ok",
        "timeout",
        "wrong_model",
        "wrong_path",
        "unknown",
        "overrun",
        "pause",
        "expired",
        "model_started",
        "model_completed",
        "model_failed",
    ] {
        let runtime = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let directory = tempfile::tempdir().unwrap();
        fs::set_permissions(directory.path(), Permissions::from_mode(0o700)).unwrap();
        fs::create_dir(workspace.path().join("src")).unwrap();
        fs::write(workspace.path().join(TARGET), ORIGINAL_BYTES).unwrap();
        let mut config = RuntimeConfig::default_for_project("project").unwrap();
        config.reported_token_limit = Some(500);
        config.model_profiles.push(
            serde_json::from_value(json!({
                "model_id":"fixture","wire_model":"wire","provider":"relay",
                "endpoint":"https://relay.invalid/v1","capabilities":["text"],
                "auth_ref":"env:PREVIEW_SENTINEL"
            }))
            .unwrap(),
        );
        let source = std::str::from_utf8(ORIGINAL_BYTES).unwrap();
        // Wire preparation validates the canonical configured root without IO.
        // Redirect only the synthetic journals into the private temp directory.
        let profile = config.clone();
        config.data_root = runtime.path().into();
        let review = || Reviewed {
            config: &config,
            ..reviewed_request(&profile, hold, source, diagnostic).unwrap()
        };
        let report = review().report;
        let hash = report["review_sha256"].as_str().unwrap();
        let relay = Relay {
            case,
            calls: AtomicUsize::new(0),
            config: &config,
            hash: report["input_hash"].as_str().unwrap().into(),
        };
        let root = root_id(build).unwrap();
        let workspace_ref = source_patch::identity(&config, workspace.path()).unwrap();
        let mut log = EventLog::open(config.events_path()).unwrap();
        for row in history {
            log.append(row.clone()).unwrap();
        }
        let collision = case.starts_with("model_");
        if collision {
            let other = EventEnvelope::new(
                "loop_run",
                format!("{root}:repair:{case}"),
                "probe",
                "other",
                "other",
                json!({}),
            )
            .unwrap();
            log.append(other).unwrap();
        }
        drop(log);
        let mut expires = None;
        for decision in [None, Some(ApprovalDecision::Approve(ApprovalScope::Once))] {
            source_patch::with_original_inputs(
                &config,
                workspace.path(),
                &workspace_ref,
                TARGET,
                decision.is_none(),
                || Some(()),
                |ledger, ()| {
                    let request = disclosure::bound_request(build, &ledger, &report, hash)?;
                    let record = record_fixed_disclosure(
                        ledger.parent,
                        ledger.metadata,
                        ledger.raw_lines,
                        ledger.records,
                        request,
                        decision,
                    )
                    .unwrap();
                    expires = Some(record.request.expires_at);
                    Some(())
                },
            )
            .unwrap();
        }
        let store = ModelCallStore::open(config.model_calls_path()).unwrap();
        let launch = || {
            source_patch::with_original_inputs(
                &config,
                workspace.path(),
                &workspace_ref,
                TARGET,
                false,
                || Some(()),
                |ledger, ()| {
                    store
                        .with_unused_run_identity(&root, &hold.claim.model_call_id, || {
                            let fee = RepairFeeOnce {
                                review_sha256: hash.into(),
                                model_call_id: hold.claim.model_call_id.clone(),
                                tariff: hold.claim.reservation.clone(),
                                local_limit_nusd: hold.claim.reserved_nusd,
                                accept_unverified_input: true,
                            };
                            let wire = profile.freeze_repair(
                                "fixture",
                                review().request,
                                100,
                                &relay,
                                &relay,
                            )?;
                            let output = ProposalDestination::prepare(
                                directory.path(),
                                workspace.path(),
                                runtime.path(),
                            )
                            .ok()?;
                            begin(
                                build,
                                &ledger,
                                review(),
                                fee,
                                workspace.path(),
                                output,
                                wire,
                            )
                        })
                        .unwrap()
                },
            )
        };
        if collision {
            let before = fs::read(config.events_path()).unwrap();
            let grants = fs::read(config.approvals_path()).unwrap();
            assert!(launch().is_none());
            assert_eq!(relay.calls.load(Ordering::SeqCst), 0);
            assert_eq!(fs::read(config.events_path()).unwrap(), before);
            assert_eq!(fs::read(config.approvals_path()).unwrap(), grants);
            continue;
        }
        let mut pending = launch().unwrap();
        assert_eq!(Some(pending.approval.expires_at), expires);
        assert!(launch().is_none());
        source_patch::with_original_inputs(
            &config,
            workspace.path(),
            &workspace_ref,
            TARGET,
            false,
            || Some(()),
            |ledger, ()| {
                assert_eq!(
                    ledger.records[&pending.approval.request_id].status,
                    ApprovalStatus::Consumed
                );
                Some(())
            },
        )
        .unwrap();
        if case == "pause" {
            let stop = UserCommand::new(
                "stop",
                "operator",
                "project",
                "goal",
                &root,
                "other",
                CommandKind::Pause,
                "stop",
                json!({}),
            )
            .unwrap();
            UserCommandInbox::open(config.commands_path())
                .submit(stop)
                .unwrap();
        } else if case == "expired" {
            pending.approval.expires_at = Utc::now();
        }
        let result = pending.execute(workspace.path());
        let stopped = matches!(case, "pause" | "expired");
        assert_eq!(relay.calls.load(Ordering::SeqCst), usize::from(!stopped));
        assert!(launch().is_none());
        let events = EventLog::read_existing(config.events_path()).unwrap();
        StateStore::rebuild(&events).unwrap();
        assert_eq!(events.len(), if stopped { 8 } else { 9 }, "{case}");
        assert_eq!(
            fs::read(workspace.path().join(TARGET)).unwrap(),
            ORIGINAL_BYTES
        );
        let file = directory.path().join("proposal.json");
        assert_eq!(file.exists(), case == "ok", "{case}");
        if stopped {
            assert!(result.is_none());
            continue;
        }
        let result = result.unwrap();
        assert!(!result.to_string().contains("private-response"));
        assert_eq!(result["source_published"], false);
        assert_eq!(result["actual_cost"], "unknown");
        let failed = matches!(case, "timeout" | "wrong_model");
        assert_eq!(store.read_failures().unwrap().len(), usize::from(failed));
        let receipts = store.read_all().unwrap();
        assert_eq!(receipts.len(), usize::from(!failed));
        match case {
            "ok" => {
                let artifact = digest(&fs::read(file).unwrap());
                assert_eq!(result["proposal_sha256"], artifact);
                assert_eq!(receipts[0].output_artifact_ref, artifact);
                assert_eq!(result["local_charge_nusd"], 270);
            }
            "unknown" | "timeout" => assert_eq!(result["local_charge_nusd"], 1600),
            "overrun" => assert_eq!(result["local_charge_nusd"], 2150),
            _ => {}
        }
    }
}
