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

mod joint;

struct Relay<'a> {
    case: &'a str,
    calls: AtomicUsize,
    hash: String,
    config: &'a RuntimeConfig,
}

fn pause(config: &RuntimeConfig, root: &str) {
    let stop = UserCommand::new(
        "stop",
        "operator",
        "project",
        "goal",
        root,
        "other",
        CommandKind::Pause,
        "stop",
        json!({}),
    )
    .unwrap();
    UserCommandInbox::open(config.commands_path())
        .submit(stop)
        .unwrap();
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
        if self.case == "pause_in_flight" {
            pause(self.config, &history.last().unwrap().aggregate_id);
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
        } else if self.case == "empty_usage" {
            reply["usage"] = json!({});
        } else if self.case == "ok" {
            reply["usage"]["total_tokens"] = json!(80);
            reply["usage"]["prompt_tokens_details"] = json!({"cached_tokens":20});
            reply["usage"]["completion_tokens_details"] = json!({"reasoning_tokens":7});
        } else if self.case == "overrun" {
            reply["usage"]["completion_tokens"] = json!(500);
        } else if self.case == "overflow" {
            reply["usage"]["completion_tokens"] = json!(u64::MAX / 4 + 1);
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
    workspace: &tempfile::TempDir,
) {
    fs::create_dir(workspace.path().join("src")).unwrap();
    fs::write(workspace.path().join(TARGET), ORIGINAL_BYTES).unwrap();
    fs::write(
        workspace.path().join("src/lib.rs"),
        include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/docs/fixtures/empty-sum-v1/src/lib.rs"
        )),
    )
    .unwrap();
    let checks = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/docs/fixtures/empty-sum-v1/checks.rs"
    ));
    fs::write(workspace.path().join("checks.rs"), checks).unwrap();
    for case in [
        "timeout",
        "wrong_model",
        "wrong_path",
        "unknown",
        "empty_usage",
        "overrun",
        "overflow",
        "cache_read_write",
        "pause",
        "pause_in_flight",
        "expired",
        "clock_rollback",
        "clock_rollback_after_resolution",
        "start_occurred_expired",
        "start_recorded_expired",
        "bad_journal",
        "credential_missing",
        "fee_mismatch",
        "model_started",
        "model_completed",
        "model_failed",
        "model_settled",
        // Only the last case publishes to this synthetic workspace.
        "ok",
    ] {
        let runtime = tempfile::tempdir().unwrap();
        let directory = tempfile::tempdir().unwrap();
        fs::set_permissions(directory.path(), Permissions::from_mode(0o700)).unwrap();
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
        let preparations = AtomicUsize::new(0);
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
                                local_limit_nusd: if case == "fee_mismatch" {
                                    0
                                } else {
                                    hold.claim.reserved_nusd
                                },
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
                            begin_with_wire(
                                build,
                                &ledger,
                                review(),
                                fee,
                                workspace.path(),
                                output,
                                |_, _, _| {
                                    preparations.fetch_add(1, Ordering::SeqCst);
                                    (case != "credential_missing").then_some(wire)
                                },
                            )
                        })
                        .unwrap()
                },
            )
        };
        if case == "bad_journal" {
            fs::write(config.model_calls_path(), b"\n").unwrap();
        }
        if collision || matches!(case, "bad_journal" | "credential_missing" | "fee_mismatch") {
            let before = fs::read(config.events_path()).unwrap();
            let grants = fs::read(config.approvals_path()).unwrap();
            assert!(launch().is_none());
            assert_eq!(
                preparations.load(Ordering::SeqCst),
                usize::from(case == "credential_missing"),
                "{case}"
            );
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
            pause(&config, &root);
        } else if case == "expired" {
            pending.window.expires = Utc::now();
        } else if case == "start_occurred_expired" {
            pending.start.occurred_at = pending.window.expires.to_rfc3339();
        } else if case == "start_recorded_expired" {
            pending.start.recorded_at = pending.window.expires.to_rfc3339();
        }
        if case == "cache_read_write" {
            // Chat reports no cache writes. Exercise the writer with both measured subsets.
            check_cache_debit(&config, &workspace_ref, &pending.start, &store);
            assert_eq!(relay.calls.load(Ordering::SeqCst), 0);
            assert!(launch().is_none());
            continue;
        }
        let before_resolution = pending.window.resolved - chrono::Duration::nanoseconds(1);
        let result = if case == "clock_rollback" {
            pending.execute_at(workspace.path(), || before_resolution)
        } else if case == "clock_rollback_after_resolution" {
            let start = pending.start.recorded_at.parse::<DateTime<Utc>>().unwrap();
            pending.window.created = start - chrono::Duration::seconds(3);
            pending.window.resolved = start - chrono::Duration::seconds(2);
            let now = start - chrono::Duration::seconds(1);
            assert!(pending.window.contains(now));
            pending.execute_at(workspace.path(), || now)
        } else {
            pending.execute(workspace.path())
        };
        let stopped = matches!(
            case,
            "pause"
                | "expired"
                | "clock_rollback"
                | "clock_rollback_after_resolution"
                | "start_occurred_expired"
                | "start_recorded_expired"
        );
        assert_eq!(relay.calls.load(Ordering::SeqCst), usize::from(!stopped));
        assert!(launch().is_none());
        let events = EventLog::read_existing(config.events_path()).unwrap();
        let state = StateStore::rebuild(&events).unwrap();
        let run = state.task_run(&root).unwrap();
        assert_eq!(run.budget.model_calls_used, 1);
        let tokens = run.reported_token_budget().unwrap();
        assert_eq!(
            fs::read(workspace.path().join(TARGET)).unwrap(),
            ORIGINAL_BYTES
        );
        let file = directory.path().join("proposal.json");
        assert_eq!(file.exists(), case == "ok", "{case}");
        if stopped {
            assert!(result.is_none());
            assert_eq!(events.len(), 8);
            assert_eq!(events[7].event_type, "model_call_started");
            assert!(run.repair_settlement().is_none());
            assert!(tokens.records().is_empty());
            assert!(store.read_all().unwrap().is_empty());
            assert!(store.read_failures().unwrap().is_empty());
            continue;
        }
        let failed = matches!(case, "timeout" | "wrong_model");
        let kind = if failed {
            "model_call_failed"
        } else {
            "model_call_completed"
        };
        assert_eq!(events[8].event_type, kind, "{case}");
        assert_eq!(store.read_failures().unwrap().len(), usize::from(failed));
        let receipts = store.read_all().unwrap();
        assert_eq!(receipts.len(), usize::from(!failed));
        if case == "overflow" {
            assert!(result.is_none());
            assert_eq!(receipts[0].output_tokens, Some(u64::MAX / 4 + 1));
            assert_eq!(events.len(), 9);
            assert!(run.repair_settlement().is_none());
            assert!(tokens.records().is_empty());
            continue;
        }
        assert_eq!(events.len(), 10, "{case}");
        let row = &events[9];
        assert_eq!(row.event_id, format!("{root}:repair:model_settled"));
        assert_eq!(row.event_type, "task_run_model_settled");
        assert_eq!(row.sequence_no, Some(10));
        assert_eq!(row.payload["model_call_id"], hold.claim.model_call_id);
        let debit = &row.payload["repair_settlement"];
        assert_eq!(debit, &json!(run.repair_settlement().unwrap()));
        assert_eq!(debit["schema"], "empty-sum-v1:repair-settlement:1");
        assert_eq!(debit["claim_intent_sha256"], hold.claim.intent_sha256);
        assert_eq!(debit["dispatch_sequence"], 7);
        assert_eq!(debit["terminal_sequence"], 9);
        assert_eq!(debit["model_outcome"], kind);
        assert_eq!(
            debit.get("output_artifact_ref"),
            Some(&json!(receipts.first().map(|r| &r.output_artifact_ref)))
        );
        assert_eq!(tokens.records().len(), 1);
        let unknown = matches!(case, "unknown" | "empty_usage" | "timeout");
        assert_eq!(tokens.blocked().is_some(), unknown);
        assert_eq!(debit["usage_uncertain"], unknown);
        assert_eq!(debit["cache_estimated"], !unknown);
        assert_eq!(debit["overrun"], case == "overrun");
        if unknown {
            for field in ["input_tokens", "output_tokens"] {
                assert_eq!(row.payload.get(field), Some(&Value::Null));
            }
            assert_eq!(debit["local_charge_nusd"], hold.claim.reserved_nusd);
        } else {
            let output: u64 = if case == "overrun" { 500 } else { 30 };
            assert_eq!(row.payload["input_tokens"], 50);
            assert_eq!(row.payload["output_tokens"], output);
            assert_eq!(tokens.known_total_tokens(), 50 + output);
            assert_eq!(debit["local_charge_nusd"], 50 * 3 + output * 4);
        }
        for (field, value) in [
            ("reported_total_tokens", 80),
            ("reasoning_tokens", 7),
            ("cache_read_tokens", 20),
        ] {
            let expected = json!((case == "ok").then_some(value));
            assert_eq!(debit.get(field), Some(&expected));
        }
        assert_eq!(debit.get("cache_write_tokens"), Some(&Value::Null));
        let result = result.unwrap();
        assert!(!result.to_string().contains("private-response"));
        assert_eq!(result["source_published"], false);
        assert_eq!(result["actual_cost"], "unknown");
        assert_eq!(result["start_sequence"], 8);
        assert_eq!(result["terminal_sequence"], 9);
        assert_eq!(result["settlement_sequence"], 10);
        if case != "ok" {
            assert_eq!(result.get("proposal_sha256"), Some(&Value::Null));
        }
        for field in [
            "model_outcome",
            "local_charge_nusd",
            "usage_uncertain",
            "cache_estimated",
            "overrun",
        ] {
            assert_eq!(result[field], debit[field], "{case}: {field}");
        }
        match case {
            "ok" => {
                let bytes = fs::read(&file).unwrap();
                let artifact = digest(&bytes);
                assert_eq!(result["proposal_sha256"], artifact);
                assert_eq!(receipts[0].output_artifact_ref, artifact);
                let checked = |expected: &str, publication: Option<&str>, decision| {
                    source_patch::with_original_inputs(
                        &config,
                        workspace.path(),
                        &workspace_ref,
                        TARGET,
                        false,
                        || Some(()),
                        |ledger, ()| {
                            let evidence = super::super::review::compare(
                                build,
                                &ledger,
                                &config,
                                &report,
                                expected,
                                workspace.path(),
                                directory.path(),
                            )?;
                            let Some(expected_publication) = publication else {
                                return Some(evidence);
                            };
                            super::super::publication::record(
                                build,
                                &ledger,
                                &evidence,
                                expected_publication,
                                decision,
                            )
                        },
                    )
                };
                let inspect = |expected: &str| checked(expected, None, None);
                let evidence = inspect(hash).unwrap();
                // The same bytes at a different workspace identity cannot
                // inherit the original task's approval or publication digest.
                let other = tempfile::tempdir().unwrap();
                fs::create_dir(other.path().join("src")).unwrap();
                fs::write(other.path().join(TARGET), ORIGINAL_BYTES).unwrap();
                let other_ref = source_patch::identity(&config, other.path()).unwrap();
                assert_ne!(other_ref, workspace_ref);
                source_patch::with_original_inputs(
                    &config,
                    other.path(),
                    &other_ref,
                    TARGET,
                    false,
                    || Some(()),
                    |ledger, ()| {
                        assert!(super::super::review::compare(
                            build,
                            &ledger,
                            &config,
                            &report,
                            hash,
                            other.path(),
                            directory.path(),
                        )
                        .is_none());
                        Some(())
                    },
                )
                .unwrap();
                assert_eq!(evidence["proposal_sha256"], artifact);
                assert_eq!(evidence["publication_authorized"], false);
                assert_eq!(evidence["before_sha256"], ORIGINAL);
                assert_ne!(evidence["after_sha256"], ORIGINAL);
                assert_eq!(evidence["settlement_sequence"], 10);
                assert!(!evidence.to_string().contains("values"));
                assert!(inspect(&digest(b"other")).is_none());
                let publication = digest(
                    &serde_json::to_vec(&json!([
                        "empty-sum-v1:publication:1",
                        build.project_id,
                        root,
                        format!("{root}:attempt:2"),
                        workspace_ref,
                        hold.claim.intent_sha256,
                        hold.claim.model_call_id,
                        10,
                        hash,
                        artifact,
                        TARGET,
                        ORIGINAL,
                        evidence["after_sha256"],
                    ]))
                    .unwrap(),
                );
                assert_eq!(evidence["publication_sha256"], publication);
                let publish = |expected: &str| {
                    source_patch::with_original_inputs(
                        &config,
                        workspace.path(),
                        &workspace_ref,
                        TARGET,
                        false,
                        || Some(()),
                        |ledger, ()| {
                            let reviewed = super::super::review::compare(
                                build,
                                &ledger,
                                &config,
                                &report,
                                hash,
                                workspace.path(),
                                directory.path(),
                            )?;
                            super::super::publication::publish(
                                &config,
                                build,
                                &ledger,
                                &reviewed,
                                expected,
                                workspace.path(),
                                directory.path(),
                            )
                        },
                    )
                };
                let record = |expected: &str, decision| checked(hash, Some(expected), decision);
                let approvals = || fs::read_to_string(config.approvals_path()).unwrap();
                let before = approvals();
                let event_bytes = fs::read(config.events_path()).unwrap();
                let once = || Some(ApprovalDecision::Approve(ApprovalScope::Once));
                assert!(record(hash, None).is_none());
                assert!(record(&publication, once()).is_none());
                assert!(record(&publication, Some(ApprovalDecision::Reject)).is_none());
                assert_eq!(approvals(), before);

                let pending = record(&publication, None).unwrap();
                assert_eq!(pending["status"], "pending");
                assert_eq!(pending.get("scope"), Some(&Value::Null));
                let requested = approvals();
                assert!(requested.starts_with(&before));
                assert_eq!(requested.lines().count(), before.lines().count() + 1);
                assert_eq!(record(&publication, None).unwrap(), pending);
                assert!(publish(&publication).is_none());
                assert!(record(&artifact, once()).is_none());
                assert_eq!(approvals(), requested);

                let approved = record(&publication, once()).unwrap();
                assert_eq!(approved["status"], "approved");
                assert_eq!(approved["scope"], "once");
                let request_id = format!("publish-{root}:source:approval");
                let saved =
                    crate::approval_contract::ApprovalStore::inspect(config.approvals_path())
                        .unwrap()
                        .into_iter()
                        .find(|entry| entry.request.request_id == request_id)
                        .unwrap();
                assert_eq!(saved.status, ApprovalStatus::Approved);
                assert_eq!(saved.scope, Some(ApprovalScope::Once));
                assert_eq!(
                    saved.request.expires_at - saved.request.created_at,
                    chrono::Duration::minutes(15)
                );
                for row in [&pending, &approved] {
                    assert_eq!(row["approval_request_id"], request_id);
                    assert_eq!(row["publication_sha256"], publication);
                    assert_eq!(row["source_published"], false);
                    assert_eq!(row["tests_run"], false);
                    assert_eq!(row["expires_at"], json!(saved.request.expires_at));
                }
                let decided = approvals();
                assert!(decided.starts_with(&requested));
                assert_eq!(decided.lines().count(), requested.lines().count() + 1);
                assert_eq!(record(&publication, once()).unwrap(), approved);
                assert_eq!(record(&publication, None).unwrap(), approved);
                assert!(record(&publication, Some(ApprovalDecision::Reject)).is_none());
                assert_eq!(approvals(), decided);
                assert_eq!(inspect(hash).unwrap(), evidence);
                assert_eq!(relay.calls.load(Ordering::SeqCst), 1);
                assert_eq!(fs::read(config.events_path()).unwrap(), event_bytes);
                assert_eq!(
                    fs::read(workspace.path().join(TARGET)).unwrap(),
                    ORIGINAL_BYTES
                );
                assert_eq!(fs::read(&file).unwrap(), bytes);
                assert_eq!(
                    EventLog::read_existing(config.events_path()).unwrap(),
                    events
                );
                fs::write(&file, b"{}").unwrap();
                assert!(inspect(hash).is_none());
                assert!(publish(&publication).is_none());
                fs::write(&file, bytes).unwrap();
                let good_journal = fs::read(config.model_calls_path()).unwrap();
                let mut changed = receipts[0].clone();
                changed.cache_read_tokens = Some(1);
                let mut journal = serde_json::to_vec(&changed).unwrap();
                journal.push(b'\n');
                fs::write(config.model_calls_path(), journal).unwrap();
                assert!(inspect(hash).is_none());
                assert!(publish(&publication).is_none());
                fs::write(config.model_calls_path(), &good_journal).unwrap();
                assert!(publish(&artifact).is_none());
                fs::write(workspace.path().join("checks.rs"), b"changed").unwrap();
                assert!(publish(&publication).is_none());
                fs::write(workspace.path().join("checks.rs"), checks).unwrap();
                let mut other = saved.clone();
                other.request.request_id = format!("{root}-repair:step-1:edit_source:approval");
                other.request.session_id = "another".into();
                other.request.task_run_id = "another".into();
                other.request.tool_id = "edit_source".into();
                other.request.capability = "other".into();
                other.status = ApprovalStatus::Pending;
                other.resolved_at = None;
                other.scope = None;
                let occupied = format!("{decided}{}\n", serde_json::to_string(&other).unwrap());
                fs::write(config.approvals_path(), &occupied).unwrap();
                assert!(inspect(hash).is_some());
                assert!(publish(&publication).is_none(), "foreign approval ID");
                assert_eq!(approvals(), occupied);
                fs::write(config.approvals_path(), &decided).unwrap();
                let collision = json!({
                    "tool_call_id":format!("{root}-repair:tool:15:step-1:edit_source"),
                    "loop_run_id":"another","task_run_id":"another","project_id":"project",
                    "goal_id":"other","tool_id":"edit_source","step_id":"step-1",
                    "side_effect_class":"workspace_write","status":"started","summary":"fixture",
                    "created_at":Utc::now().to_rfc3339(),
                });
                let tools =
                    crate::tool_call_store::ToolCallRecordStore::open(config.tool_calls_path())
                        .unwrap();
                tools
                    .append(&serde_json::from_value(collision).unwrap())
                    .unwrap();
                assert_eq!(tools.read_page(0, 2).unwrap().len(), 1);
                assert!(publish(&publication).is_none(), "foreign tool call ID");
                fs::write(config.tool_calls_path(), b"").unwrap();
                assert_eq!(approvals(), decided);
                assert_eq!(fs::read(config.events_path()).unwrap(), event_bytes);
                assert_eq!(
                    fs::read(workspace.path().join(TARGET)).unwrap(),
                    ORIGINAL_BYTES
                );

                let written = publish(&publication).expect("approved publication");
                assert_eq!(written["bytes_verified"], true);
                assert_eq!(written["tests_run"], false);
                assert_eq!(written["state_projection"], "updated");
                assert_eq!(written["attempt_id"], format!("{root}:attempt:2"));
                assert_eq!(written["task_run_id"], root);
                assert_eq!(written["publication_sha256"], publication);
                let actual = fs::read(workspace.path().join(TARGET)).unwrap();
                assert_eq!(digest(&actual), evidence["after_sha256"]);
                let consumed = approvals();
                assert_eq!(consumed.lines().count(), decided.lines().count() + 1);
                let after = EventLog::read_existing(config.events_path()).unwrap();
                assert_eq!(&after[..10], &events);
                assert_eq!(after[10].event_type, "loop_started");
                crate::recovery_input::check_repair_start(&config, &after, &root);
                for kind in [
                    "source_patch_authorized",
                    "source_patch_started",
                    "file_change_recorded",
                    "source_bytes_verified",
                ] {
                    let event = after.iter().find(|e| e.event_type == kind).unwrap();
                    assert_eq!(
                        event.payload["source_binding"], "settled_repair_v1",
                        "{kind}"
                    );
                    assert_eq!(event.payload["publication_sha256"], publication);
                    assert!(event.payload.get("proposal_source").is_none());
                }
                assert_eq!(after.last().unwrap().event_type, "loop_completed");
                let authorized = after
                    .iter()
                    .find(|e| e.event_type == "source_patch_authorized")
                    .unwrap();
                assert_eq!(authorized.payload["approval_request_id"], request_id);
                assert_eq!(authorized.payload["publication_sha256"], publication);
                assert_eq!(
                    after
                        .iter()
                        .filter(|e| e.event_type == "source_bytes_verified")
                        .count(),
                    1
                );
                let state = StateStore::load(config.state_path()).unwrap();
                let run = state.task_run(&root).unwrap();
                assert_eq!(run.status, crate::domain::TaskRunStatus::Running);
                assert_eq!(run.repair_publication().unwrap().sequence, 11);
                assert!(publish(&publication).is_none());
                let review_build =
                    |expected: &str, action: Option<(&str, &str, Option<ApprovalDecision>)>| {
                        let config_path = config.config_path();
                        let input = RepairReview {
                            config: &config_path,
                            task: &run.task_id,
                            workspace: workspace.path(),
                            key: &hold.claim.verification_key,
                            expected_build: &build.sha256,
                            expected_review: hash,
                            directory: directory.path(),
                        };
                        source_patch::with_existing_inputs(
                            &config,
                            workspace.path(),
                            &workspace_ref,
                            |ledger| {
                                let candidate = super::super::recheck::candidate(
                                    &config, build, ledger, &report, &input, expected, None,
                                )?;
                                let intent = candidate.intent;
                                if let Some((key, digest, decision)) = action {
                                    super::super::recheck::record(
                                        &config, ledger, &intent, &input, key, digest, decision,
                                    )
                                } else {
                                    Some(super::super::recheck::summary(&intent))
                                }
                            },
                        )
                    };
                let recheck = |expected: &str| review_build(expected, None);
                let preflight = recheck(&publication).expect("same-attempt repair build review");
                source_patch::with_existing_inputs(
                    &config,
                    workspace.path(),
                    &workspace_ref,
                    |ledger| {
                        check_publication_history(&config.project_ref, run, ledger);
                        Some(())
                    },
                )
                .unwrap();
                let intent = &preflight["build_intent"];
                assert_eq!(
                    preflight["build_intent_sha256"],
                    digest(&serde_json::to_vec(intent).unwrap())
                );
                assert_ne!(preflight["build_intent_sha256"], build.sha256);
                assert_eq!(intent["attempt_id"], written["attempt_id"]);
                assert_eq!(intent["task_run_id"], root);
                assert_eq!(
                    intent["verification_event_id"],
                    written["verification_event_id"]
                );
                assert_eq!(intent["completion_sequence"], 19);
                assert_eq!(intent["proposal_sha256"], artifact);
                assert_eq!(intent["publication_sha256"], publication);
                assert_eq!(intent["after_sha256"], digest(&actual));
                assert_eq!(intent["original_build_sha256"], build.sha256);
                for field in [
                    "build_run",
                    "tests_run",
                    "build_authorized",
                    "tests_authorized",
                ] {
                    assert_eq!(preflight[field], false);
                }
                assert!(recheck(&artifact).is_none());
                fs::write(config.approvals_path(), &decided).unwrap();
                assert!(recheck(&publication).is_none());
                fs::write(config.approvals_path(), &consumed).unwrap();
                fs::write(workspace.path().join(TARGET), ORIGINAL_BYTES).unwrap();
                assert!(recheck(&publication).is_none());
                fs::write(workspace.path().join(TARGET), &actual).unwrap();
                let proposal_bytes = fs::read(&file).unwrap();
                fs::write(&file, b"{}").unwrap();
                assert!(recheck(&publication).is_none());
                fs::write(&file, proposal_bytes).unwrap();
                assert_eq!(recheck(&publication).unwrap(), preflight);
                assert_eq!(fs::read(workspace.path().join(TARGET)).unwrap(), actual);
                assert_eq!(approvals(), consumed);
                let build_hash = preflight["build_intent_sha256"].as_str().unwrap();
                let request = |key: &str, expected: &str, decision| {
                    review_build(&publication, Some((key, expected, decision)))
                };
                let key = "after-repair";
                assert!(request(&run.task_id, build_hash, None).is_none());
                assert!(request(&hold.claim.verification_key, build_hash, None).is_none());
                assert!(request(key, &publication, None).is_none());
                assert!(request(key, build_hash, once()).is_none());
                assert_eq!(approvals(), consumed);
                let pending = request(key, build_hash, None).unwrap();
                assert_eq!(pending["status"], "pending");
                assert_eq!(
                    pending["approval_request_id"],
                    "verify-after-repair:build:approval"
                );
                let requested = approvals();
                assert_eq!(requested.lines().count(), consumed.lines().count() + 1);
                assert_eq!(request(key, build_hash, None).unwrap(), pending);
                assert!(request("other-check", build_hash, None).is_none());
                assert!(request(
                    key,
                    build_hash,
                    Some(ApprovalDecision::Approve(ApprovalScope::Session))
                )
                .is_none());
                assert_eq!(approvals(), requested);
                fs::write(workspace.path().join("checks.rs"), b"changed").unwrap();
                assert!(request(key, build_hash, once()).is_none());
                fs::write(workspace.path().join("checks.rs"), checks).unwrap();
                assert_eq!(approvals(), requested);
                let approved = request(key, build_hash, once()).unwrap();
                assert_eq!(approved["status"], "approved");
                assert_eq!(approved["scope"], "once");
                assert_eq!(approved["expires_at"], pending["expires_at"]);
                assert_eq!(approved["build_run"], false);
                assert_eq!(approved["tests_authorized"], false);
                let decided = approvals();
                assert_eq!(decided.lines().count(), requested.lines().count() + 1);
                assert_eq!(request(key, build_hash, once()).unwrap(), approved);
                assert!(request(key, build_hash, Some(ApprovalDecision::Reject)).is_none());
                assert!(request("other-check", build_hash, None).is_none());
                assert_eq!(approvals(), decided);
                assert_eq!(recheck(&publication).unwrap(), preflight);
                let input = RepairReview {
                    config: &config.config_path(),
                    task: &run.task_id,
                    workspace: workspace.path(),
                    key: &hold.claim.verification_key,
                    expected_build: &build.sha256,
                    expected_review: hash,
                    directory: directory.path(),
                };
                let trial = |key: &str, digest: &str| {
                    source_patch::with_existing_inputs(
                        &config,
                        workspace.path(),
                        &workspace_ref,
                        |ledger| {
                            let candidate = super::super::recheck::candidate(
                                &config,
                                build,
                                ledger,
                                &report,
                                &input,
                                &publication,
                                None,
                            )?;
                            super::super::recheck::prepare_start(
                                &config, ledger, &candidate, &input, key, digest,
                            )
                        },
                    )
                };
                assert!(trial("other-check", build_hash).is_none());
                assert!(trial(key, &publication).is_none());
                let (start, deadline) = trial(key, build_hash).expect("trial build start");
                assert_eq!(approved["expires_at"], json!(deadline.expires));
                check_build_start(&after, start, &root, key, build_hash);
                // Fork real synthetic histories and inject reversal and expiry samples.
                if crate::loop_controller::empty_sum::compiler::tools_match() {
                    for (after_consumption, expired_sample) in
                        [(false, false), (true, false), (false, true), (true, true)]
                    {
                        let fork = tempfile::tempdir().unwrap();
                        let mut staged = config.clone();
                        staged.data_root = fork.path().into();
                        let store = staged.data_root.join(".steerbox");
                        fs::create_dir(&store).unwrap();
                        for (from, to) in [
                            (config.events_path(), staged.events_path()),
                            (config.approvals_path(), staged.approvals_path()),
                            (config.model_calls_path(), staged.model_calls_path()),
                            (config.state_path(), staged.state_path()),
                        ] {
                            fs::copy(from, to).unwrap();
                        }
                        fs::write(store.join("approvals.jsonl.lock"), b"").unwrap();
                        source_patch::with_existing_inputs(&staged, workspace.path(), &workspace_ref, |ledger| {
                            let candidate = super::super::recheck::candidate(
                                &staged, build, ledger, &report, &input, &publication, None,
                            )?;
                            let (start, window) = super::super::recheck::prepare_start(
                                &staged, ledger, &candidate, &input, key, build_hash,
                            )?;
                            let recorded = start.recorded_at.parse::<DateTime<Utc>>().ok()?;
                            let calls = std::cell::Cell::new(0);
                            let clock = || {
                                let n = calls.get();
                                calls.set(n + 1);
                                if (!after_consumption && n == 0) || (after_consumption && n == 1) {
                                    if expired_sample {
                                        window.expires + chrono::Duration::nanoseconds(1)
                                    } else {
                                        recorded - chrono::Duration::nanoseconds(1)
                                    }
                                } else {
                                    // A later sample would appear valid again; rejection must precede it.
                                    recorded
                                }
                            };
                            let result = crate::loop_controller::empty_sum::runner::stage_build_with_clock(
                                candidate.intent, ledger, candidate.sources, key, build_hash,
                                Some(crate::loop_controller::empty_sum::runner::RepairGuard {
                                    start: &start, clear: &|| true,
                                }), clock,
                            );
                            assert!(result.is_none());
                            assert_eq!(calls.get(), if after_consumption { 2 } else { 1 });
                            Some(())
                        }).expect("clock rollback fixture");
                        let events = EventLog::read_existing(staged.events_path()).unwrap();
                        assert_eq!(events.len(), 20);
                        let approval = crate::approval_contract::ApprovalStore::inspect(
                            staged.approvals_path(),
                        )
                        .unwrap();
                        assert_eq!(
                            approval
                                .iter()
                                .find(|r| r.request.request_id
                                    == "verify-after-repair:build:approval")
                                .unwrap()
                                .status,
                            if after_consumption {
                                ApprovalStatus::Consumed
                            } else {
                                ApprovalStatus::Approved
                            }
                        );
                        let dir = store.join(format!(
                            "build-{}",
                            build_hash.strip_prefix("sha256:").unwrap()
                        ));
                        assert_eq!(dir.join("planned.json").is_file(), after_consumption);
                        assert!(!dir.join("started.json").exists());
                        assert!(!dir.join("built.json").exists());
                        source_patch::with_existing_inputs(
                            &staged,
                            workspace.path(),
                            &workspace_ref,
                            |ledger| {
                                assert!(super::super::recheck::candidate(
                                    &staged,
                                    build,
                                    ledger,
                                    &report,
                                    &input,
                                    &publication,
                                    None,
                                )
                                .is_none());
                                Some(())
                            },
                        )
                        .expect("reopen rollback prefix");
                        assert_eq!(
                            EventLog::read_existing(staged.events_path()).unwrap(),
                            events
                        );
                        eprintln!("repair build clock sample after_consumption={after_consumption} expired={expired_sample} rejected");
                    }
                }
                // Fork only synthetic inputs. Stop at durable staging without
                // invoking the compiler or executing any candidate program.
                // Separate forks for interruption before build consumption,
                // before test consumption, and after both grants are consumed.
                for (before_consumption, pause_test) in
                    [(true, false), (false, true), (false, false)]
                {
                    let fork = tempfile::tempdir().unwrap();
                    let mut staged = config.clone();
                    staged.data_root = fork.path().into();
                    let store = staged.data_root.join(".steerbox");
                    fs::create_dir(&store).unwrap();
                    for (from, to) in [
                        (config.events_path(), staged.events_path()),
                        (config.approvals_path(), staged.approvals_path()),
                        (config.model_calls_path(), staged.model_calls_path()),
                        (config.state_path(), staged.state_path()),
                    ] {
                        fs::copy(from, to).unwrap();
                    }
                    fs::write(store.join("approvals.jsonl.lock"), b"").unwrap();
                    let stage = |clear: &dyn Fn() -> bool| {
                        source_patch::with_existing_inputs(
                            &staged,
                            workspace.path(),
                            &workspace_ref,
                            |ledger| {
                                let candidate = super::super::recheck::candidate(
                                    &staged,
                                    build,
                                    ledger,
                                    &report,
                                    &input,
                                    &publication,
                                    None,
                                )
                                .expect("rebuild candidate from synthetic fork");
                                let (start, window) = super::super::recheck::prepare_start(
                                    &staged, ledger, &candidate, &input, key, build_hash,
                                )
                                .unwrap();
                                use crate::loop_controller::empty_sum::runner::{
                                    stage_build, RepairGuard,
                                };
                                stage_build(
                                    candidate.intent,
                                    ledger,
                                    candidate.sources,
                                    key,
                                    build_hash,
                                    Some(RepairGuard {
                                        start: &start,
                                        clear,
                                    }),
                                )
                                .map(|ticket| (ticket, window))
                            },
                        )
                    };
                    let pinned_tools = crate::loop_controller::empty_sum::compiler::tools_match();
                    assert!(stage(&|| false).is_none());
                    assert_eq!(
                        EventLog::read_existing(staged.events_path()).unwrap(),
                        after
                    );
                    assert_eq!(
                        fs::read_to_string(staged.approvals_path()).unwrap(),
                        decided
                    );
                    let first = std::cell::Cell::new(true);
                    let ticket = stage(&|| first.replace(false) || !before_consumption);
                    assert_eq!(ticket.is_some(), pinned_tools && !before_consumption);
                    let journal = EventLog::read_existing(staged.events_path()).unwrap();
                    if pinned_tools {
                        assert_eq!(journal.len(), 20);
                        if let Some((ticket, window)) = ticket {
                            let vetoed = std::cell::Cell::new(false);
                            let started = ticket.started_at().unwrap().to_owned();
                            let at = started.parse::<DateTime<Utc>>().unwrap();
                            let mut window = window;
                            window.created = at - chrono::Duration::seconds(3);
                            window.resolved = at - chrono::Duration::seconds(2);
                            let sample = at - chrono::Duration::seconds(1);
                            assert!(window.contains(sample));
                            assert!(crate::loop_controller::empty_sum::runner::run_staged(
                                ticket,
                                || {
                                    vetoed.set(true);
                                    super::super::dispatch::after_recorded_start(
                                        window, &started, sample,
                                    )
                                }
                            )
                            .is_none());
                            assert!(vetoed.get());
                        }
                        crate::recovery_input::cold_start::check_build_projection(
                            &staged, &journal,
                        );
                        crate::recovery_rebuild::check_build_rebuild(&staged);
                        crate::recovery_input::cold_start::check_build_projection(
                            &staged, &journal,
                        );
                        let dir = store.join(format!(
                            "build-{}",
                            build_hash.strip_prefix("sha256:").unwrap()
                        ));
                        assert_eq!(fs::read(dir.join("totals.rs")).unwrap(), actual);
                        assert!(dir.join("planned.json").is_file());
                        assert_eq!(dir.join("started.json").is_file(), !before_consumption);
                        assert!(!dir.join("built.json").exists());
                        eprintln!("repair build stopped before compiler, before_consumption={before_consumption}, rebuilt from sequence 20");
                        let reviewed = source_patch::with_existing_inputs(
                            &staged,
                            workspace.path(),
                            &workspace_ref,
                            |ledger| {
                                assert_eq!(
                                    ledger.records["verify-after-repair:build:approval"].status,
                                    if before_consumption {
                                        ApprovalStatus::Approved
                                    } else {
                                        ApprovalStatus::Consumed
                                    }
                                );
                                assert!(super::super::recheck::candidate(
                                    &staged,
                                    build,
                                    ledger,
                                    &report,
                                    &input,
                                    &publication,
                                    None,
                                )
                                .is_none());
                                let candidate = super::super::recheck::candidate(
                                    &staged,
                                    build,
                                    ledger,
                                    &report,
                                    &input,
                                    &publication,
                                    Some((key, build_hash)),
                                )
                                .expect("the validated start remains available for inspection");
                                for selected in [("wrong-key", build_hash), (key, ORIGINAL)] {
                                    assert!(super::super::recheck::candidate(
                                        &staged,
                                        build,
                                        ledger,
                                        &report,
                                        &input,
                                        &publication,
                                        Some(selected)
                                    )
                                    .is_none());
                                }
                                check_build_tail(&config.project_ref, &root, ledger);
                                assert!(super::super::recheck::test_review(&candidate, ledger)
                                    .is_none());
                                Some(
                                    (!before_consumption)
                                        .then(|| check_test_preflight(&dir, &candidate, ledger)),
                                )
                            },
                        )
                        .unwrap();
                        if let Some(test_hash) = reviewed {
                            let candidate_for = |ledger: &PinnedApprovalLedger<'_>| {
                                super::super::recheck::candidate(
                                    &staged,
                                    build,
                                    ledger,
                                    &report,
                                    &input,
                                    &publication,
                                    Some((key, build_hash)),
                                )
                            };
                            let decide = |hash: &str, decision| {
                                source_patch::with_existing_inputs(
                                    &staged,
                                    workspace.path(),
                                    &workspace_ref,
                                    |ledger| {
                                        let candidate = candidate_for(ledger)?;
                                        super::super::recheck::record_test(
                                            &staged, ledger, &candidate, hash, decision,
                                        )
                                    },
                                )
                            };
                            let approvals = || fs::read(staged.approvals_path()).unwrap();
                            let before = approvals();
                            assert!(decide(build_hash, None).is_none());
                            assert!(decide(&test_hash, once()).is_none());
                            assert_eq!(approvals(), before);
                            let pending = decide(&test_hash, None).unwrap();
                            assert_eq!(pending["status"], "pending");
                            assert_eq!(pending["tests_run"], false);
                            assert_eq!(
                                pending["approval_request_id"],
                                "verify-after-repair:test:approval"
                            );
                            let requested = approvals();
                            assert!(requested.starts_with(&before));
                            assert_eq!(decide(&test_hash, None).unwrap(), pending);
                            assert!(decide(
                                &test_hash,
                                Some(ApprovalDecision::Approve(ApprovalScope::Task))
                            )
                            .is_none());
                            let artifact = dir.join("probe/program");
                            let original = fs::read(&artifact).unwrap();
                            fs::write(&artifact, b"altered").unwrap();
                            assert!(decide(&test_hash, once()).is_none());
                            fs::write(artifact, original).unwrap();
                            assert_eq!(approvals(), requested);
                            let granted = decide(&test_hash, once()).unwrap();
                            assert_eq!(granted["status"], "approved");
                            assert_eq!(granted["scope"], "once");
                            assert_eq!(granted["expires_at"], pending["expires_at"]);
                            let approved = approvals();
                            assert_eq!(decide(&test_hash, once()).unwrap(), granted);
                            assert_eq!(approvals(), approved);
                            assert!(decide(&test_hash, Some(ApprovalDecision::Reject)).is_none());
                            if pause_test {
                                let test_dir = dir.join("test");
                                let checks = std::cell::Cell::new(0);
                                let prior = EventLog::read_existing(staged.events_path()).unwrap();
                                assert_eq!(prior.len(), 21);
                                source_patch::with_existing_inputs(
                                    &staged,
                                    workspace.path(),
                                    &workspace_ref,
                                    |ledger| {
                                        let candidate = candidate_for(ledger)?;
                                        let staged_test = super::super::recheck::stage_test_with(
                                            ledger,
                                            &candidate,
                                            &test_hash,
                                            || {
                                                checks.set(checks.get() + 1);
                                                checks.get() < 3
                                            },
                                        );
                                        assert!(staged_test.is_none());
                                        assert_eq!(checks.get(), 3);
                                        Some(())
                                    },
                                )
                                .expect("reached test veto before approval consumption");
                                assert_eq!(approvals(), approved);
                                let plan: Value = serde_json::from_slice(
                                    &fs::read(test_dir.join("planned.json")).unwrap(),
                                )
                                .unwrap();
                                assert_eq!(plan["status"], "planned");
                                assert_eq!(plan["test_intent_sha256"], test_hash);
                                assert_eq!(
                                    plan["approval_request_id"],
                                    granted["approval_request_id"]
                                );
                                for role in ["checks", "probe"] {
                                    let path = test_dir.join(role).join("program");
                                    assert_eq!(
                                        digest(&fs::read(path).unwrap()),
                                        plan["test_intent"]["artifacts"][role]["sha256"]
                                    );
                                }
                                for name in ["started.json", "tested.json", "uncertain.json"] {
                                    assert!(!test_dir.join(name).try_exists().unwrap());
                                }
                                check_test_start(&staged, &root, &test_hash);
                                let journal = fs::read(staged.events_path()).unwrap();
                                // Reopen the locked inputs. The event alone must block
                                // a new candidate before checking any staged test files.
                                source_patch::with_existing_inputs(
                                    &staged,
                                    workspace.path(),
                                    &workspace_ref,
                                    |ledger| {
                                        assert_eq!(ledger.events.len(), 22);
                                        assert_eq!(&ledger.events[..21], prior.as_slice());
                                        let grant =
                                            &ledger.records["verify-after-repair:test:approval"];
                                        assert_eq!(grant.status, ApprovalStatus::Approved);
                                        assert_eq!(grant.scope, Some(ApprovalScope::Once));
                                        assert!(candidate_for(ledger).is_none());
                                        Some(())
                                    },
                                )
                                .expect("reopen interrupted test history");
                                assert_eq!(fs::read(staged.events_path()).unwrap(), journal);
                                assert_eq!(approvals(), approved);
                                continue;
                            }
                            // Fork the synthetic request to check pause and idempotent rejection.
                            fs::write(staged.approvals_path(), requested).unwrap();
                            pause(&staged, &root);
                            assert!(decide(&test_hash, once()).is_none());
                            let reject = || decide(&test_hash, Some(ApprovalDecision::Reject));
                            let rejected = reject().unwrap();
                            let denied = approvals();
                            assert_eq!(rejected["status"], "rejected");
                            assert_eq!(reject().unwrap(), rejected);
                            assert!(decide(&test_hash, None).is_none());
                            assert_eq!(approvals(), denied);
                            assert!(!dir.join("test").exists());
                            assert_eq!(
                                EventLog::read_existing(staged.events_path()).unwrap().len(),
                                21
                            );
                            // Return to the approved synthetic branch. No program is launched.
                            fs::write(staged.approvals_path(), &approved).unwrap();
                            let launch = |expected: &str| {
                                source_patch::with_existing_inputs(
                                    &staged,
                                    workspace.path(),
                                    &workspace_ref,
                                    |ledger| {
                                        let candidate = candidate_for(ledger)?;
                                        super::super::recheck::stage_test(
                                            &staged, ledger, &candidate, expected,
                                        )
                                    },
                                )
                            };
                            assert!(launch(&test_hash).is_none());
                            fs::rename(staged.commands_path(), store.join("paused-branch.jsonl"))
                                .unwrap();
                            assert!(launch(build_hash).is_none());
                            assert_eq!(approvals(), approved);
                            let (exec, window) =
                                launch(&test_hash).expect("stage the approved test");
                            let called = std::cell::Cell::new(false);
                            let started = exec.evidence["started_at"].as_str().unwrap().to_owned();
                            let at = started.parse::<DateTime<Utc>>().unwrap();
                            let mut window = window;
                            window.created = at - chrono::Duration::seconds(3);
                            window.resolved = at - chrono::Duration::seconds(2);
                            let sample = at - chrono::Duration::seconds(1);
                            assert!(window.contains(sample));
                            assert!(finish_checked(exec, Mode::Published, || {
                                called.set(true);
                                super::super::dispatch::after_recorded_start(
                                    window, &started, sample,
                                )
                            })
                            .is_none());
                            assert!(called.get());
                            assert!(dir.join("test/started.json").is_file());
                            assert!(!dir.join("test/tested.json").exists());
                            let consumed = approvals();
                            assert!(
                                consumed.starts_with(&approved) && consumed.len() > approved.len()
                            );
                            assert!(launch(&test_hash).is_none());
                            assert_eq!(approvals(), consumed);
                            check_test_start(&staged, &root, &test_hash);
                        }
                    } else {
                        assert_eq!(journal, after);
                        assert_eq!(
                            fs::read_to_string(staged.approvals_path()).unwrap(),
                            decided
                        );
                    }
                }
                assert_eq!(approvals(), decided);
                // Fork the synthetic pending ledger to exercise the veto and
                // rejection path independently from the approved decision.
                fs::write(config.approvals_path(), &requested).unwrap();
                pause(&config, "verify-after-repair");
                assert!(trial(key, build_hash).is_none());
                assert!(request(key, build_hash, once()).is_none());
                assert_eq!(approvals(), requested);
                let reject = || Some(ApprovalDecision::Reject);
                let rejected = request(key, build_hash, reject()).unwrap();
                assert_eq!(rejected["status"], "rejected");
                let denied = approvals();
                assert_eq!(request(key, build_hash, reject()).unwrap(), rejected);
                assert!(request("other-check", build_hash, None).is_none());
                assert_eq!(approvals(), denied);
                assert_eq!(fs::read(config.model_calls_path()).unwrap(), good_journal);
                assert_eq!(
                    EventLog::read_existing(config.events_path()).unwrap(),
                    after
                );
                assert_eq!(relay.calls.load(Ordering::SeqCst), 1);
                assert_eq!(result["local_charge_nusd"], 270);
            }
            "unknown" | "timeout" => assert_eq!(result["local_charge_nusd"], 1600),
            "overrun" => assert_eq!(result["local_charge_nusd"], 2150),
            _ => {}
        }
    }
}

fn check_test_start(config: &RuntimeConfig, root: &str, hash: &str) {
    let events = EventLog::read_existing(config.events_path()).unwrap();
    assert_eq!(events.len(), 22);
    let (start, prefix) = events.split_last().unwrap();
    assert_eq!(start.event_type, "task_run_repair_test_started");
    let state = StateStore::rebuild(&events).unwrap();
    let run = state.task_run(root).unwrap();
    let test = run.repair_test().unwrap();
    assert_eq!(test.sequence, 22);
    assert_eq!(test.test_intent_sha256, hash);
    assert_eq!(run.repair_build().unwrap().sequence, 20);
    let approvals = crate::approval_contract::ApprovalStore::inspect(config.approvals_path())
        .unwrap()
        .into_iter()
        .map(|row| (row.request.request_id.clone(), row))
        .collect();
    let valid =
        |history: &[EventEnvelope], build: Option<&EventEnvelope>, test: Option<&EventEnvelope>| {
            crate::recovery_input::verified_repair_publication(
                &config.project_ref,
                run,
                history,
                &approvals,
                build,
                test,
            )
            .is_some()
        };
    // Sequence 21 belongs to a different task. Select the two exact journal rows.
    let build = &events[19];
    assert!(valid(&events, Some(build), Some(start)));
    assert!(!valid(&events, Some(build), None));
    assert!(!valid(&events, None, Some(start)));
    assert!(!valid(&events, Some(start), Some(build)));
    assert!(!valid(&events, Some(build), Some(&events[20])));
    assert!(!valid(&events, Some(build), Some(&start.clone())));
    let mut extended = events.clone();
    let mut later =
        EventEnvelope::new("loop_run", "later", "probe", "other", "other", json!({})).unwrap();
    later.sequence_no = Some(23);
    extended.push(later);
    let accepts_tail = |rows: &[EventEnvelope]| valid(rows, Some(&rows[19]), Some(&rows[21]));
    assert!(accepts_tail(&extended));
    extended[22].task_run_id = Some(root.into());
    assert!(!accepts_tail(&extended));
    assert_eq!(run.budget.steps_used, 4);
    assert_eq!(run.budget.tool_calls_used, 3);
    assert_eq!(run.budget.model_calls_used, 1);
    assert_eq!(run.attempts.len(), 2);
    assert_eq!(run.status, crate::domain::TaskRunStatus::Running);
    crate::recovery_input::cold_start::check_build_projection(config, &events);
    let mut duplicate = start.clone();
    duplicate.sequence_no = Some(23);
    assert!(StateStore::replay(events.iter().chain([&duplicate])).is_err());
    for field in [
        "schema",
        "build_start_sequence",
        "approval_request_id",
        "verification_key",
        "test_intent_sha256",
        "build_intent_sha256",
        "publication_sha256",
        "extra",
    ] {
        let mut changed = start.clone();
        changed.payload[field] = json!("invalid");
        assert!(
            StateStore::replay(prefix.iter().chain([&changed])).is_err(),
            "{field}"
        );
    }
    let mut early = start.clone();
    early.occurred_at.clone_from(&events[0].occurred_at);
    assert!(StateStore::replay(prefix.iter().chain([&early])).is_err());
    let mut wrong = start.clone();
    wrong.event_type = "unrelated".into();
    assert!(StateStore::replay(prefix.iter().chain([&wrong])).is_err());
    assert!(StateStore::replay(events[..19].iter().chain([start])).is_err());
}

fn check_build_tail(project: &str, root: &str, ledger: &PinnedApprovalLedger<'_>) {
    let state = StateStore::rebuild(ledger.events).unwrap();
    let run = state.task_run(root).unwrap();
    let valid = |events: &[EventEnvelope], start: &EventEnvelope| {
        crate::recovery_input::verified_repair_publication(
            project,
            run,
            events,
            ledger.records,
            Some(start),
            None,
        )
        .is_some()
    };
    let mut events = ledger.events.to_vec();
    assert!(valid(&events, &events[19]));
    assert!(!valid(&events, &ledger.events[19]));
    assert!(!valid(&events, &events[20]));
    events[20].task_run_id = Some(root.into());
    assert!(!valid(&events, &events[19]));
    events[20] = ledger.events[20].clone();
    events[20].event_type = "source_patch_started".into();
    events[20].payload = json!({"workspace_root_hash":run.workspace_ref,"path":TARGET});
    assert!(!valid(&events, &events[19]));
}

// Unit-test only. These inert bytes and synthetic receipt exercise the
// reader; they are never launched or treated as actual compilation evidence.
fn check_test_preflight(
    dir: &Path,
    candidate: &super::super::recheck::Candidate,
    ledger: &PinnedApprovalLedger<'_>,
) -> String {
    let review = || super::super::recheck::test_review(candidate, ledger);
    let metadata = &candidate.intent.metadata;
    assert_eq!(metadata["artifact_policy"], "local_build_receipt");
    let mut receipt: Value =
        serde_json::from_slice(&fs::read(dir.join("started.json")).unwrap()).unwrap();
    for role in ["checks", "probe"] {
        let relative = format!("{role}/program");
        let bytes = format!("inert unit fixture for {role}");
        let path = dir.join(&relative);
        fs::write(&path, bytes.as_bytes()).unwrap();
        fs::set_permissions(path, Permissions::from_mode(0o700)).unwrap();
        receipt["artifacts"][role] = json!({
            "path":relative, "bytes":bytes.len(), "sha256":digest(bytes.as_bytes()),
        });
    }
    receipt["completed_at"] = json!(Utc::now());
    receipt["status"] = json!("built");
    let built = dir.join("built.json");
    let bytes = serde_json::to_vec(&receipt).unwrap();
    crate::recovery_input::persist_build_file(&built, &bytes).unwrap();
    assert_eq!(
        crate::recovery_input::read_build_file(&built).unwrap(),
        bytes
    );
    let review_result = review().expect("read back the synthetic build");
    assert_eq!(review_result["status"], "ready_for_test_approval");
    assert_eq!(review_result["tests_run"], false);
    let intent = &review_result["test_intent"];
    assert_eq!(intent["schema"], "empty-sum-v1:repair-test:1");
    for field in ["task_run_id", "attempt_id", "publication_sha256"] {
        assert_eq!(intent[field], metadata[field]);
    }
    assert_eq!(intent["build_start_sequence"], 20);
    assert_eq!(intent["built_sha256"], digest(&bytes));
    check_test_decisions(
        &candidate.intent,
        review_result["test_intent_sha256"].as_str().unwrap(),
    );
    assert_eq!(intent["build_intent_sha256"], candidate.intent.sha256);
    assert_eq!(
        review_result["test_intent_sha256"],
        digest(&serde_json::to_vec(intent).unwrap())
    );
    assert_eq!(review().unwrap(), review_result);
    assert!(!dir.join("test").exists());
    assert_eq!(fs::read(&built).unwrap(), bytes);
    let mut reordered = receipt;
    reordered["planned_at"] = json!(ledger.events[0].recorded_at);
    fs::write(&built, serde_json::to_vec(&reordered).unwrap()).unwrap();
    assert!(review().is_none());
    fs::write(&built, &bytes).unwrap();
    for role in ["checks", "probe"] {
        let artifact = dir.join(role).join("program");
        let original = fs::read(&artifact).unwrap();
        fs::write(&artifact, b"altered").unwrap();
        assert!(review().is_none());
        fs::write(&artifact, original).unwrap();
    }
    assert_eq!(review().unwrap(), review_result);
    fs::create_dir(dir.join("test")).unwrap();
    assert!(review().is_none());
    fs::remove_dir(dir.join("test")).unwrap();
    review_result["test_intent_sha256"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn check_test_decisions(build: &BuildIntent, hash: &str) {
    use crate::approval_contract::ApprovalRecord;
    let key = "after-repair";
    let request = build_request(build, key, &build.sha256).unwrap();
    let test = test_request(build, key, hash).unwrap();
    assert_eq!(test.capability, format!("empty-sum-recheck-test-v1:{hash}"));
    let now = test.created_at;
    let earlier = now - FIXED_BUILD_TTL - FIXED_BUILD_TTL;
    let accepts = |row: &ApprovalRecord| {
        let records =
            std::collections::BTreeMap::from([(row.request.request_id.clone(), row.clone())]);
        super::super::recheck::check_test_requests(
            &records, &request, &test, earlier, earlier, false,
        )
        .is_some()
    };
    let pending = ApprovalRecord {
        request: test.clone(),
        status: ApprovalStatus::Pending,
        scope: None,
        resolved_at: None,
    };
    assert!(accepts(&pending));
    let mut row = pending.clone();
    row.status = ApprovalStatus::Approved;
    row.resolved_at = Some(now);
    row.scope = Some(ApprovalScope::Once);
    assert!(accepts(&row));
    row.scope = Some(ApprovalScope::Session);
    assert!(!accepts(&row));
    row.scope = Some(ApprovalScope::Once);
    row.resolved_at = Some(now + FIXED_BUILD_TTL);
    assert!(!accepts(&row));
    for status in [
        ApprovalStatus::Expired,
        ApprovalStatus::Consumed,
        ApprovalStatus::Rejected,
    ] {
        let mut row = pending.clone();
        row.status = status;
        assert!(!accepts(&row));
    }
    for delta in [-FIXED_BUILD_TTL, FIXED_BUILD_TTL] {
        let mut row = pending.clone();
        row.request.created_at += delta;
        row.request.expires_at += delta;
        assert!(!accepts(&row));
    }
    let mut other = pending;
    other.request = test_request(build, "another", hash).unwrap();
    assert!(!accepts(&other));
    other.request = build_request(build, "another", &build.sha256).unwrap();
    assert!(!accepts(&other));
    other.request = test_request(build, "another", ORIGINAL).unwrap();
    assert!(accepts(&other));
}

fn check_build_start(
    history: &[EventEnvelope],
    start: EventEnvelope,
    root: &str,
    key: &str,
    digest: &str,
) {
    let mut events = history.to_vec();
    events.push(start.clone());
    let state = StateStore::rebuild(&events).unwrap();
    let run = state.task_run(root).unwrap();
    let build = run.repair_build().unwrap();
    assert_eq!(build.sequence, 20);
    assert_eq!(build.verification_key, key);
    assert_eq!(build.build_intent_sha256, digest);
    assert_eq!(run.attempts.len(), 2);
    assert_eq!(run.budget.steps_used, 3);
    assert_eq!(run.budget.tool_calls_used, 2);
    assert_eq!(run.budget.model_calls_used, 1);
    assert_eq!(run.status, crate::domain::TaskRunStatus::Running);
    assert_eq!(run.repair_publication().unwrap().sequence, 11);
    assert!(run.repair_settlement().is_some());
    let mut duplicate = start.clone();
    duplicate.sequence_no = Some(21);
    assert!(StateStore::replay(events.iter().chain([&duplicate])).is_err());
    let mut unrelated = EventEnvelope::new(
        "loop_run",
        "future",
        "future_event",
        "other",
        "other",
        json!({"schema":"unrelated:future:1"}),
    )
    .unwrap();
    unrelated.sequence_no = Some(20);
    assert!(StateStore::replay(history.iter().chain([&unrelated])).is_ok());
    unrelated.payload["schema"] = start.payload["schema"].clone();
    assert!(StateStore::replay(history.iter().chain([&unrelated])).is_err());
    for index in 11..19 {
        let mut changed = events.clone();
        changed[index].event_type = "unrelated".into();
        assert!(
            StateStore::rebuild(&changed).is_err(),
            "publication index {index}"
        );
    }
    for (index, field) in [
        (12, "risk_level"),
        (13, "path"),
        (14, "tool_id"),
        (16, "verification_result"),
    ] {
        let mut changed = events.clone();
        changed[index].payload[field] = Value::Null;
        assert!(
            StateStore::rebuild(&changed).is_err(),
            "publication {field}"
        );
    }
    for field in [
        "approval_request_id",
        "verification_key",
        "completion_sequence",
        "publication_sha256",
        "build_intent_sha256",
        "extra",
    ] {
        let mut changed = start.clone();
        changed.payload[field] = json!("invalid");
        assert!(
            StateStore::replay(history.iter().chain([&changed])).is_err(),
            "{field}"
        );
    }
    let mut early = start;
    early.occurred_at.clone_from(&history[0].occurred_at);
    assert!(StateStore::replay(history.iter().chain([&early])).is_err());
}

fn check_publication_history(
    project: &str,
    run: &crate::domain::TaskRun,
    ledger: &PinnedApprovalLedger<'_>,
) {
    let valid = |events: &[EventEnvelope]| {
        crate::recovery_input::verified_repair_publication(
            project,
            run,
            events,
            ledger.records,
            None,
            None,
        )
        .is_some()
    };
    let events = ledger.events;
    assert!(valid(events));
    for end in 10..19 {
        assert!(!valid(&events[..end]), "truncation at {end}");
    }
    for index in 10..19 {
        let mut changed = events.to_vec();
        changed[index].task_run_id = Some("another".into());
        assert!(!valid(&changed), "owner at {index}");
    }
    let mut changed = events.to_vec();
    changed[12].payload["decision"] = json!("allow");
    assert!(!valid(&changed));
    let mut changed = events.to_vec();
    changed[13].payload["publication_sha256"] = json!(ORIGINAL);
    assert!(!valid(&changed));
    let mut changed = events.to_vec();
    changed[16].occurred_at = events[5].occurred_at.clone();
    assert!(!valid(&changed));
    let mut later =
        EventEnvelope::new("loop_run", "later", "probe", "other", "other", json!({})).unwrap();
    later.sequence_no = Some(20);
    let mut extended = events.to_vec();
    extended.push(later);
    assert!(valid(&extended));
    extended[19].task_run_id = Some(run.task_run_id.clone());
    assert!(!valid(&extended));
    extended[19].task_run_id = None;
    extended[19].event_type = "source_patch_started".into();
    extended[19].payload = json!({"workspace_root_hash":run.workspace_ref, "path":TARGET});
    assert!(!valid(&extended));

    // Another repair can stop after its initial event, before the separate
    // repair claim. Its inherited model call is already a competing owner.
    let root = &run.task_run_id;
    let child = |parent: &str, parent_loop: &str| {
        let mut event = EventEnvelope::new(
            "task_run", "another-start", "task_run_started", "other-run", "other",
            json!({
                "budget": crate::domain::LoopBudget::new(1,2,1,1,0,1,1,1),
                "reported_token_limit": 10,
                "repair": {
                    "parent_task_run_id":parent,"parent_loop_run_id":parent_loop,
                    "usage":{"model_call_id":format!("call-{parent_loop}-step-1"),"input_tokens":3,"output_tokens":2}
                }
            })
        ).unwrap();
        event.project_id = Some(project.into());
        event.task_id = Some("other-task".into());
        event.task_run_id = Some("other-run".into());
        event.loop_run_id = Some("other-loop".into());
        event.goal_id = Some("other-goal".into());
        event.sequence_no = Some(20);
        event
    };
    extended[19] = child("prior", "parent");
    StateStore::rebuild(&extended).unwrap();
    assert!(valid(&extended));
    extended[19] = child(root, &format!("{root}-repair"));
    StateStore::rebuild(&extended).unwrap();
    assert!(!valid(&extended), "inherited publication identity");
    let conflict = |event: &EventEnvelope| {
        reservation::conflicts(
            event,
            run.current_attempt_id.as_deref().unwrap(),
            &format!("{root}-repair"),
            &run.repair_claim().unwrap().model_call_id,
        )
    };
    assert!(conflict(&extended[19]));
    assert!(!conflict(&child("prior", "parent")));
}

fn check_cache_debit(
    config: &RuntimeConfig,
    workspace_ref: &str,
    start: &EventEnvelope,
    store: &ModelCallStore,
) {
    let usage = ProviderUsage {
        prompt_tokens: Some(50),
        completion_tokens: Some(30),
        total_tokens: Some(80),
        reasoning_tokens: Some(7),
        cache_read_tokens: Some(20),
        cache_write_tokens: Some(10),
    };
    let failure = Err((ProviderErrorClass::ResponseParse, Some(usage.clone())));
    outcome::record(store, start, &failure).unwrap();
    let complete = || {
        finish(
            config,
            workspace_ref,
            start,
            "model_call_failed",
            Some(&usage),
            None,
        )
    };
    let (sequence, debit) = complete().unwrap();
    assert_eq!(sequence, 10);
    assert_eq!(debit.terminal_sequence, 9);
    assert_eq!(debit.model_outcome, "model_call_failed");
    assert!(debit.output_artifact_ref.is_none());
    assert_eq!(debit.local_charge_nusd, 20 * 2 + 20 + 10 * 3 + 30 * 4);
    assert!(!debit.cache_estimated && !debit.usage_uncertain && !debit.overrun);
    let failures = store.read_failures().unwrap();
    assert_eq!(failures.len(), 1);
    let record = &failures[0];
    assert_eq!(record.cache_read_tokens, Some(20));
    assert_eq!(record.cache_write_tokens, Some(10));
    assert_eq!(debit.cache_read_tokens, record.cache_read_tokens);
    assert_eq!(debit.cache_write_tokens, record.cache_write_tokens);
    assert_eq!(debit.reasoning_tokens, Some(7));
    assert_eq!(debit.reported_total_tokens, Some(80));
    let events = EventLog::read_existing(config.events_path()).unwrap();
    assert_eq!(events.len(), 10);
    let state = StateStore::rebuild(&events).unwrap();
    let run = state.task_run(&start.aggregate_id).unwrap();
    assert_eq!(run.repair_settlement(), Some(&debit));
    let tokens = run.reported_token_budget().unwrap();
    assert_eq!(tokens.known_total_tokens(), 80);
    let before = fs::read(config.events_path()).unwrap();
    assert!(complete().is_none());
    assert_eq!(fs::read(config.events_path()).unwrap(), before);
}
