//! Match an original test failure to its pre-existing, pinned TaskRun history.
use super::*;
use crate::{domain::EventEnvelope, state_store::StateStore};

mod preflight;
mod recording;
mod reservation;
pub use preflight::{
    build_recheck, close_repair_verification, disclosure_approval, inspect_recheck,
    inspect_repair_proposal, preflight_recheck, preflight_recheck_test, preflight_repair,
    publication_approval, publish_repair, recheck_build_approval, recheck_test_approval,
    request_repair_proposal, start_repair_dispatch, test_recheck, RepairFeeOnce,
    RepairProposalRequest, RepairReview,
};
pub use recording::{begin_reproduction, record_failure};
pub(super) use reservation::inspect_reservation;
pub use reservation::{plan_repair, reserve_repair};

pub(super) fn root_id(build: &BuildIntent) -> Option<String> {
    Some(format!("p13-{}", build.sha256.strip_prefix("sha256:")?))
}

fn initial_budget() -> crate::domain::LoopBudget {
    crate::domain::LoopBudget::new(4, 3, 1, 2, 0, 2, 2, 2)
}

// An older pending or rejected request also predates any later verification key.
pub(super) fn first_request<'a>(
    build: &BuildIntent,
    requests: impl Iterator<Item = &'a ApprovalRequest>,
) -> Option<DateTime<Utc>> {
    let capability = format!("empty-sum-reproduce-build-v1:{}", build.sha256);
    requests
        .filter(|r| r.capability == capability)
        .map(|r| r.created_at)
        .min()
}

fn belongs(e: &EventEnvelope, root: &str, attempt: &str) -> bool {
    e.task_run_id.as_deref() == Some(root)
        || e.attempt_id.as_deref() == Some(attempt)
        || (e.aggregate_type == "task_run" && e.aggregate_id == root)
}

fn references(build: &BuildIntent, diagnostic: &Value) -> Option<[String; 4]> {
    let projection = &diagnostic["projection"];
    let test = projection["test_intent_sha256"].as_str()?;
    let receipt = projection["receipt_sha256"].as_str()?;
    let hash = diagnostic["projection_sha256"].as_str()?;
    Some([
        format!("p13:v1:build:{}", build.sha256),
        format!("p13:v1:test:{test}"),
        format!("p13:v1:receipt:{receipt}"),
        format!("p13:v1:diagnostic:{hash}"),
    ])
}

// The caller constructs the projection from the verified receipt, never from CLI input.
pub(super) fn inspect(
    build: &BuildIntent,
    events: &[EventEnvelope],
    diagnostic: &Value,
    requested: DateTime<Utc>,
    completed: DateTime<Utc>,
) -> Option<Value> {
    let root = root_id(build)?;
    let attempt = format!("{root}:attempt:1");
    let mut history = events.iter().filter(|e| belongs(e, &root, &attempt));
    let mut last = None;
    let mut sequence = 0;
    let refs = references(build, diagnostic)?;
    for (index, kind) in [
        "task_run_started",
        "attempt_started",
        "task_run_verification_failure_consumed",
        "task_run_evidence",
        "attempt_finished",
    ]
    .iter()
    .enumerate()
    {
        let e = history.next()?;
        let time = e.occurred_at.parse::<DateTime<Utc>>().ok()?;
        let recorded = e.recorded_at.parse::<DateTime<Utc>>().ok()?;
        if e.event_type != *kind
            || e.task_run_id.as_ref() != Some(&root)
            || e.project_id.as_ref() != Some(&build.project_id)
            || e.attempt_id.as_ref() != (index != 0).then_some(&attempt)
            || e.loop_run_id.is_some()
            || e.sequence_no? <= sequence
            || last.is_some_and(|previous| time < previous)
            || recorded < time
            || (index < 2 && recorded > requested)
            || (index >= 2 && time < completed)
            || (index == 0 && e.payload.get("repair").is_some())
            || (index == 0 && e.payload["budget"] != json!(initial_budget()))
            || (index == 3 && e.payload["evidence_refs"] != json!(refs))
        {
            return None;
        }
        last = Some(recorded);
        sequence = e.sequence_no?;
    }
    if history.next().is_some() || last? > Utc::now() || requested > completed {
        return None;
    }
    let state = StateStore::rebuild(events).ok()?;
    let run = state.task_run(&root)?;
    if state.loops().any(|current| current.task_run_id == root) {
        return None;
    }
    let parent = super::super::lineage::failed_parent(run, &refs)?;
    if run.task_id != build.metadata["reproduction_key"].as_str()?
        || run.workspace_ref.as_deref()? != build.metadata["workspace_root_hash"].as_str()?
        || run.budget.model_calls_used != 0
        || run.budget.tool_calls_used != 0
        || run.budget.consecutive_verification_failures != 1
        || parent.route_decision_id.is_some()
        || parent.resolved_prompt_pack_id.is_some()
        || !parent.artifact_refs.is_empty()
    {
        return None;
    }
    Some(json!({
        "schema":"empty-sum-v1:failed-parent:1", "task_run_id":root,
        "attempt_id":attempt, "failure_sequence":sequence, "repair_authorized":false,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{domain::LoopBudget, event_log::EventLog};

    #[test]
    fn reopened_history_requires_the_exact_preexisting_parent_and_failure() {
        let workspace = tempfile::tempdir().unwrap();
        let meta = workspace.path().metadata().unwrap();
        let workspace_ref =
            crate::workspace_read::workspace_root_hash(workspace.path(), meta.dev(), meta.ino());
        let build = BuildIntent {
            metadata: json!({"reproduction_key":"original", "workspace_root_hash":workspace_ref}),
            sha256: digest(b"build"),
            project_id: "project".into(),
            artifact_policy: ArtifactPolicy::LocalBuildReceipt,
            mode: Mode::Reproduce,
        };
        let test = digest(b"test");
        let mut prior = build_request(&build, "first", &build.sha256).unwrap();
        let current = build_request(&build, "second", &build.sha256).unwrap();
        prior.created_at = "2026-01-01T00:00:00Z".parse().unwrap();
        let mut unrelated = prior.clone();
        unrelated.capability = "unrelated".into();
        assert_eq!(
            first_request(&build, [&current, &prior].into_iter()),
            Some(prior.created_at)
        );
        assert_eq!(
            first_request(&build, [&unrelated, &current].into_iter()),
            Some(current.created_at)
        );
        let receipt = digest(b"receipt");
        let diagnostic = reproduction_diagnostic(
            &build,
            &test,
            &receipt,
            Some("functional_test_failed"),
            Some(101),
        )
        .unwrap();
        let root = format!("p13-{}", &build.sha256[7..]);
        let attempt = format!("{root}:attempt:1");
        let refs = [
            format!("p13:v1:build:{}", build.sha256),
            format!("p13:v1:test:{test}"),
            format!("p13:v1:receipt:{receipt}"),
            format!(
                "p13:v1:diagnostic:{}",
                diagnostic["projection_sha256"].as_str().unwrap()
            ),
        ];
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.jsonl");
        let mut log = EventLog::open(&path).unwrap();
        for (i, (kind, payload)) in [
            (
                "task_run_started",
                json!({
                    "budget":LoopBudget::new(4, 3, 1, 2, 0, 2, 2, 2),
                    "reported_token_limit":500, "workspace_ref":workspace_ref,
                }),
            ),
            ("attempt_started", json!({"reason":"initial"})),
            ("task_run_verification_failure_consumed", json!({})),
            ("task_run_evidence", json!({"evidence_refs":refs})),
            (
                "attempt_finished",
                json!({
                    "status":"failed", "verification_status":"functional_test_failed",
                    "artifact_refs":[], "evidence_refs":refs,
                }),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let mut event =
                EventEnvelope::new("task_run", kind, kind, &root, "corr", payload).unwrap();
            event.occurred_at = format!("2026-01-01T00:0{i}:00Z");
            event.recorded_at.clone_from(&event.occurred_at);
            event.project_id = Some(build.project_id.clone());
            event.task_id = Some("original".into());
            event.task_run_id = Some(root.clone());
            event.attempt_id = (i != 0).then(|| attempt.clone());
            log.append(event).unwrap();
        }
        drop(log);
        let bytes = fs::read(&path).unwrap();
        let events =
            crate::recovery_input::read_memory_events(&mut fs::File::open(&path).unwrap()).unwrap();
        let check = |events: &[EventEnvelope]| {
            inspect(
                &build,
                events,
                &diagnostic,
                "2026-01-01T00:01:10Z".parse().unwrap(),
                "2026-01-01T00:01:50Z".parse().unwrap(),
            )
        };
        assert_eq!(
            check(&events).unwrap(),
            json!({
                "schema":"empty-sum-v1:failed-parent:1", "task_run_id":root,
                "attempt_id":attempt, "failure_sequence":5, "repair_authorized":false,
            })
        );
        for n in 0..events.len() {
            assert!(check(&events[..n]).is_none());
        }
        let finish = |history: &[EventEnvelope]| {
            recording::failure_batch(
                &build,
                history,
                &diagnostic,
                "2026-01-01T00:01:10Z".parse().unwrap(),
                "2026-01-01T00:01:50Z".parse().unwrap(),
            )
        };
        let (pending, report) = finish(&events[..2]).unwrap();
        assert_eq!(Some(report), check(&events));
        let mut combined = events[..2].to_vec();
        combined.extend(pending);
        assert_eq!(check(&combined), check(&events));
        for n in [0, 1, 3, 4, 5] {
            assert!(finish(&combined[..n]).is_none());
        }
        let mut active = events.clone();
        let mut started = EventEnvelope::new(
            "loop_run",
            "loop-start",
            "loop_started",
            "loop",
            "loop",
            json!({"goal_id":"goal", "task_run_id":root, "loop_run_id":"loop"}),
        )
        .unwrap();
        started.sequence_no = Some(6);
        active.push(started);
        assert_eq!(
            StateStore::rebuild(&active)
                .unwrap()
                .loop_run("loop")
                .unwrap()
                .task_run_id,
            root
        );
        let mut used = events.clone();
        used[0].payload["budget"]["tool_calls_used"] = json!(1);
        assert_eq!(
            [check(&active).is_some(), check(&used).is_some()],
            [false, false]
        );
        for i in 0..4 {
            let mut changed = events.clone();
            for e in &mut changed[3..] {
                e.payload["evidence_refs"][i] = json!("wrong");
            }
            assert!(check(&changed).is_none());
        }
        let changes: &[fn(&mut Vec<EventEnvelope>)] = &[
            |rows| rows[0].payload["workspace_ref"] = json!("other"),
            |rows| rows[0].payload["reported_token_limit"] = json!(0),
            |rows| rows[0].payload["budget"]["max_attempts"] = json!(1),
            |rows| rows[1].recorded_at = "2026-01-01T00:01:11Z".into(),
            |rows| rows[2].occurred_at = "2026-01-01T00:01:49Z".into(),
            |rows| {
                rows[3].payload["evidence_refs"]
                    .as_array_mut()
                    .unwrap()
                    .truncate(3);
            },
            |rows| rows[4].payload["verification_status"] = json!("passed"),
            |rows| rows[4].sequence_no = Some(3),
            |rows| {
                rows.iter_mut()
                    .for_each(|e| e.project_id = Some("other".into()))
            },
            |rows| {
                rows.iter_mut()
                    .for_each(|e| e.task_id = Some("other".into()))
            },
            |rows| {
                let mut child = rows[1].clone();
                child.event_id = "retry".into();
                child.sequence_no = Some(6);
                child.payload = json!({"reason":"retry", "parent_attempt_id":child.attempt_id});
                child.attempt_id = Some("child".into());
                rows.push(child);
            },
        ];
        for change in changes {
            let mut changed = events.clone();
            change(&mut changed);
            assert!(check(&changed).is_none());
        }
        assert_eq!(fs::read(path).unwrap(), bytes);
        check_repair_reservation(&build, &events, &diagnostic, &workspace);
    }

    fn check_request_preview(hold: &reservation::VerifiedReservation, diagnostic: &Value) -> Value {
        use crate::{loop_controller::empty_sum::ORIGINAL_BYTES, runtime_config::RuntimeConfig};
        let source = std::str::from_utf8(ORIGINAL_BYTES).unwrap();
        let mut config = RuntimeConfig::default_for_project("project").unwrap();
        config.reported_token_limit = Some(500);
        config.model_profiles.push(
            serde_json::from_value(json!({
                "model_id":"fixture","wire_model":"wire-sentinel","provider":"relay",
                "endpoint":"https://private.example.test/v1","capabilities":["text"],
                "auth_ref":"env:PREVIEW_SENTINEL"
            }))
            .unwrap(),
        );
        let preview = |config: &RuntimeConfig| preflight::preview(config, hold, source, diagnostic);
        let first = preview(&config).unwrap();
        let mut fields = first.clone();
        let review = fields
            .as_object_mut()
            .unwrap()
            .remove("review_sha256")
            .unwrap();
        assert_eq!(review, digest(&serde_json::to_vec(&fields).unwrap()));
        let quoted =
            reservation::finish_plan(first.clone(), None, || panic!("quote wrote")).unwrap();
        assert_eq!(quoted["status"], "quoted");
        assert_eq!(quoted["preview"], first);
        let expected = review.as_str();
        assert!(reservation::finish_plan(first.clone(), expected, || None).is_none());
        let reserved = reservation::finish_plan(first.clone(), expected, || Some(())).unwrap();
        assert_eq!(reserved["status"], "reserved");
        assert_eq!(reserved["preview"], first);
        assert_eq!(first["reserved_nusd"], 1600);
        assert_eq!(first["max_output_tokens"], 100);
        assert_eq!(first["claim_intent_sha256"], hold.claim.intent_sha256);
        assert_eq!(first["diagnostic_sha256"], diagnostic["projection_sha256"]);
        for field in [
            "disclosure_authorized",
            "send_authorized",
            "input_bound_verified",
        ] {
            assert_eq!(first[field], false);
        }
        for private in [
            "private.example",
            "PREVIEW_SENTINEL",
            "wire-sentinel",
            "pub fn sum",
            "checks.rs",
        ] {
            assert!(!first.to_string().contains(private));
        }
        assert_eq!(preview(&config).unwrap(), first);
        assert!(preflight::preview(&config, hold, "other", diagnostic).is_none());
        let mut drift = config.clone();
        drift.reported_token_limit = Some(501);
        assert!(preview(&drift).is_none());
        drift = config.clone();
        drift.model_profiles[0].provider = "other".into();
        assert!(preview(&drift).is_none());
        drift = config.clone();
        drift.model_profiles[0].model_id = "other".into();
        assert!(preview(&drift).is_none());
        drift = config.clone();
        drift.model_profiles[0].endpoint = "http://plain.example.test".into();
        assert!(preview(&drift).is_none());
        drift.model_profiles[0].endpoint = "https://other.example.test".into();
        let other = preview(&drift).unwrap();
        assert_eq!(first["input_hash"], other["input_hash"]);
        assert_ne!(first["review_sha256"], other["review_sha256"]);
        assert!(
            reservation::finish_plan(other, expected, || panic!("stale approval wrote")).is_none()
        );
        drift = config.clone();
        drift.model_profiles[0].wire_model = Some("wire-other".into());
        let changed = preview(&drift).unwrap();
        assert_ne!(first["input_hash"], changed["input_hash"]);
        assert_ne!(first["review_sha256"], changed["review_sha256"]);
        for protocol in ["openai-responses", "anthropic-messages"] {
            config.model_profiles[0].endpoint_protocol = protocol.into();
            let next = preview(&config).unwrap();
            assert_eq!(next["protocol"], protocol);
            assert_ne!(first["input_hash"], next["input_hash"]);
            assert_ne!(first["review_sha256"], next["review_sha256"]);
        }
        for protocol in [
            "openai-compatible-chat",
            "openai-responses",
            "anthropic-messages",
        ] {
            use crate::endpoint_mode::EndpointMode;
            let mut query = config.clone();
            query.model_profiles[0].endpoint_protocol = protocol.into();
            let mut anonymous = query.clone();
            anonymous.model_profiles[0].auth_ref = None;
            assert_eq!(
                preview(&anonymous).is_some(),
                protocol != "anthropic-messages",
                "{protocol} without auth_ref"
            );

            query.model_profiles[0].endpoint = "https://relay.example.test/run?region=cn".into();
            assert!(preview(&query).is_none());
            query.model_profiles[0].endpoint_mode = EndpointMode::FullUrl;
            assert!(preview(&query).is_some());
        }
        first
    }

    fn check_pending_dispatch(
        build: &BuildIntent,
        history: &[EventEnvelope],
        preview: Value,
    ) -> Vec<EventEnvelope> {
        use crate::domain::repair_claim::RepairClaim;
        use preflight::{dispatch, RepairFeeOnce};

        let mut charge = history.last().unwrap().clone();
        let root = charge.aggregate_id.clone();
        charge.event_id = format!("{root}:repair-dispatch:1");
        charge.event_type = "task_run_model_step_consumed".into();
        charge.sequence_no = Some(7);
        charge.occurred_at.clone_from(&charge.recorded_at);
        charge.payload = json!({
            "model_call_id":charge.payload["repair_claim"]["model_call_id"],
            "repair_dispatch":{
                "schema":"empty-sum-v1:repair-dispatch:1",
                "approval_request_id":format!("disclose-{root}:model:approval"),
                "preview":preview,
            },
        });
        let claim: RepairClaim =
            serde_json::from_value(history[5].payload["repair_claim"].clone()).unwrap();
        let make_fee = || RepairFeeOnce {
            review_sha256: preview["review_sha256"].as_str().unwrap().to_owned(),
            model_call_id: claim.model_call_id.clone(),
            tariff: claim.reservation.clone(),
            local_limit_nusd: claim.reserved_nusd,
            accept_unverified_input: true,
        };
        let fee = make_fee();
        preflight::dispatch::check_locked_start(build, history, &preview, make_fee);
        let generated = dispatch::charge(build, history, &preview, &fee).unwrap();
        assert_eq!(generated.payload, charge.payload);
        assert_eq!(generated.event_id, charge.event_id);
        assert_eq!(generated.event_type, charge.event_type);
        assert_eq!(generated.schema_version, charge.schema_version);
        assert_eq!(generated.sequence_no, charge.sequence_no);
        assert_eq!(generated.aggregate_type, charge.aggregate_type);
        assert_eq!(generated.aggregate_id, charge.aggregate_id);
        assert_eq!(generated.correlation_id, charge.correlation_id);
        assert_eq!(generated.portfolio_id, charge.portfolio_id);
        assert_eq!(generated.project_id, charge.project_id);
        assert_eq!(generated.goal_id, charge.goal_id);
        assert_eq!(generated.task_id, charge.task_id);
        assert_eq!(generated.task_run_id, charge.task_run_id);
        assert_eq!(generated.attempt_id, charge.attempt_id);
        assert_eq!(generated.loop_run_id, charge.loop_run_id);

        let fee_changes: &[fn(&mut RepairFeeOnce)] = &[
            |f| f.review_sha256 = digest(b"other review"),
            |f| f.model_call_id = format!("call-p13-{}-repair-step-1", "a".repeat(64)),
            |f| f.local_limit_nusd -= 1,
            |f| f.accept_unverified_input = false,
            // The maximum input rate and total reservation stay unchanged.
            |f| f.tariff.cache_read_nusd_per_token += 1,
        ];
        for (i, change) in fee_changes.iter().enumerate() {
            let mut bad = make_fee();
            change(&mut bad);
            assert!(
                dispatch::charge(build, history, &preview, &bad).is_none(),
                "accepted fee change {i}"
            );
        }
        let mut interleaved = history.to_vec();
        let mut other =
            EventEnvelope::new("loop_run", "other", "probe", "other", "corr", json!({})).unwrap();
        other.sequence_no = Some(7);
        interleaved.push(other);
        let shifted = dispatch::charge(build, &interleaved, &preview, &fee).unwrap();
        assert_eq!(shifted.sequence_no, Some(8));
        assert_eq!(shifted.event_id, charge.event_id);
        assert_eq!(shifted.payload, charge.payload);
        interleaved.push(shifted);
        StateStore::rebuild(&interleaved).unwrap();

        let mut rows = history.to_vec();
        rows.push(charge.clone());
        assert!(dispatch::charge(build, &rows, &preview, &fee).is_none());
        let state = StateStore::rebuild(&rows).unwrap();
        let run = state.task_run(&root).unwrap();
        assert_eq!(run.budget.model_calls_used, 1);
        assert_eq!(run.budget.steps_used, 1);
        assert_eq!(
            run.repair_dispatch().unwrap().review_sha256,
            preview["review_sha256"]
        );
        assert!(run.reported_token_budget().unwrap().records().is_empty());
        let make = |kind, sequence| {
            run.repair_call_event(&build.project_id, kind, sequence)
                .unwrap()
        };
        let start = make("model_call_started", 8);
        let replay = |tail: &[EventEnvelope]| StateStore::replay(rows.iter().chain(tail));
        replay(std::slice::from_ref(&start)).unwrap();
        let mut wrong_charge = rows.clone();
        wrong_charge[6].correlation_id.push('x');
        assert!(StateStore::replay(wrong_charge.iter().chain([&start])).is_err());
        assert!(replay(&[start.clone(), make("model_call_started", 9)]).is_err());
        for terminal in ["model_call_failed", "model_call_completed"] {
            let end = make(terminal, 9);
            assert!(replay(std::slice::from_ref(&end)).is_err());
            replay(&[start.clone(), end.clone()]).unwrap();
            assert!(replay(&[start.clone(), end.clone(), make(terminal, 10)]).is_err());
            let artifact = (terminal == "model_call_completed").then(|| digest(b"reply"));
            let settlement = run
                .repair_settlement_event(&end, None, artifact.as_deref(), 10)
                .unwrap();
            assert!(replay(&[start.clone(), settlement.clone()]).is_err());
            let settled = replay(&[start.clone(), end.clone(), settlement.clone()]).unwrap();
            let recovered = settled.task_run(&root).unwrap();
            let debit = recovered.repair_settlement().unwrap();
            assert!(debit.usage_uncertain);
            assert_eq!(debit.local_charge_nusd, claim.reserved_nusd);
            assert_eq!(
                recovered.reported_token_budget().unwrap().records().len(),
                1
            );
            assert!(recovered
                .reported_token_budget()
                .unwrap()
                .blocked()
                .is_some());
            let mut duplicate = settlement.clone();
            duplicate.sequence_no = Some(11);
            duplicate.event_id.push('x');
            assert!(replay(&[start.clone(), end.clone(), settlement.clone(), duplicate]).is_err());
            let invalid_debits: &[fn(&mut EventEnvelope)] = &[
                |e| e.payload["repair_settlement"]["local_charge_nusd"] = json!(0),
                |e| e.payload["repair_settlement"]["usage_uncertain"] = json!(false),
                |e| e.payload["repair_settlement"]["terminal_sequence"] = json!(8),
                |e| e.payload["repair_settlement"]["schema"] = json!("unknown"),
                |e| e.payload["repair_settlement"]["extra"] = Value::Null,
                |e| {
                    e.payload["repair_settlement"]
                        .as_object_mut()
                        .unwrap()
                        .remove("reasoning_tokens");
                },
                |e| {
                    e.payload.as_object_mut().unwrap().remove("input_tokens");
                },
                |e| {
                    e.payload
                        .as_object_mut()
                        .unwrap()
                        .remove("repair_settlement");
                },
                |e| e.attempt_id = None,
                |e| e.occurred_at = "2000-01-01T00:00:00Z".into(),
            ];
            for change in invalid_debits {
                let mut bad = settlement.clone();
                change(&mut bad);
                assert!(replay(&[start.clone(), end.clone(), bad]).is_err());
            }
            let mutations: &[fn(&mut EventEnvelope)] = &[
                |e| e.sequence_no = Some(8),
                |e| e.attempt_id = None,
                |e| e.correlation_id.push('x'),
                |e| e.payload["input_hash"] = json!(digest(b"different body")),
                |e| e.payload["dispatch_sequence"] = json!(6),
                |e| e.payload["provider_id"] = json!("other"),
                |e| e.payload["extra"] = Value::Null,
                |e| e.payload["schema"] = Value::Null,
                |e| e.occurred_at = "2000-01-01T00:00:00Z".into(),
            ];
            for change in mutations {
                let mut bad = end.clone();
                change(&mut bad);
                assert!(replay(&[start.clone(), bad]).is_err());
            }
        }
        let changes: &[fn(&mut EventEnvelope)] = &[
            |e| e.sequence_no = None,
            |e| e.event_id.push('x'),
            |e| e.loop_run_id = Some("unexpected".into()),
            |e| e.attempt_id = Some(format!("{}:attempt:1", e.aggregate_id)),
            |e| e.occurred_at = "2000-01-01T00:00:00Z".into(),
            |e| e.recorded_at = "2000-01-01T00:00:00Z".into(),
            |e| e.payload["model_call_id"] = json!("other"),
            |e| {
                e.payload.as_object_mut().unwrap().remove("repair_dispatch");
            },
            |e| e.payload["repair_dispatch"]["approval_request_id"] = json!("other"),
            |e| e.payload["repair_dispatch"]["schema"] = json!("unknown"),
            |e| e.payload["repair_dispatch"]["preview"]["send_authorized"] = json!(true),
            |e| e.payload["repair_dispatch"]["preview"]["claim_sequence"] = json!(5),
            |e| e.payload["repair_dispatch"]["preview"]["input_hash"] = json!(digest(b"other")),
            |e| e.payload["repair_dispatch"]["preview"]["extra"] = Value::Null,
        ];
        for (i, change) in changes.iter().enumerate() {
            let mut bad = rows.clone();
            change(&mut bad[6]);
            assert!(StateStore::rebuild(&bad).is_err(), "accepted change {i}");
        }
        let mut repeated = rows.clone();
        charge.sequence_no = Some(8);
        charge.event_id.push('x');
        repeated.push(charge.clone());
        assert!(StateStore::rebuild(&repeated).is_err());
        charge.event_type = "task_run_model_settled".into();
        charge.payload = json!({"model_call_id":charge.payload["model_call_id"],
                                "input_tokens":1, "output_tokens":1});
        repeated[7] = charge;
        assert!(StateStore::rebuild(&repeated).is_err());
        rows
    }

    fn check_repair_reservation(
        build: &BuildIntent,
        history: &[EventEnvelope],
        diagnostic: &Value,
        workspace: &tempfile::TempDir,
    ) {
        use crate::model_economics::{reservation::CallReservation, ModelIdentity};
        let quote = CallReservation {
            identity: ModelIdentity {
                provider_id: "relay".into(),
                endpoint_id: "foreground:fixture".into(),
                model_id: "fixture".into(),
            },
            price_revision: "quote-1".into(),
            max_input_tokens: 400,
            max_output_tokens: 100,
            input_nusd_per_token: 2,
            output_nusd_per_token: 4,
            cache_read_nusd_per_token: 1,
            cache_write_nusd_per_token: 3,
            max_cost_nusd: 1600,
        };
        let prepare = |events: &[EventEnvelope], limit, quote: &CallReservation| {
            reservation::prepare(build, events, "second", 5, limit, quote)
        };
        let (event, claim) = prepare(history, 500, &quote).unwrap();
        assert_eq!(claim.reserved_nusd, 1600);
        let reserved_loop = format!("{}-repair", root_id(build).unwrap());
        let mut other = EventEnvelope::new(
            "loop_run",
            "unrelated",
            "probe",
            &reserved_loop,
            "corr",
            json!({}),
        )
        .unwrap();
        other.sequence_no = Some(6);
        let mut busy = history.to_vec();
        busy.push(other);
        assert!(
            prepare(&busy, 500, &quote).is_none(),
            "existing loop must win"
        );
        busy[5].aggregate_id = "unrelated".into();
        busy[5].loop_run_id = Some(reserved_loop.clone());
        assert!(prepare(&busy, 500, &quote).is_none());
        busy[5].loop_run_id = None;
        assert!(prepare(&busy, 500, &quote).is_some());
        busy[5].event_type = "model_call_started".into();
        busy[5].loop_run_id = Some(root_id(build).unwrap());
        busy[5].payload = json!({"step_id":"repair-step-1"});
        assert!(prepare(&busy, 500, &quote).is_none());
        busy[5].payload = json!({"step_id":"repair-step-2"});
        assert!(prepare(&busy, 500, &quote).is_some());
        let dir = tempfile::tempdir().unwrap();
        let mut log = EventLog::open(dir.path().join("events.jsonl")).unwrap();
        let stale = EventLog::open(log.path()).unwrap();
        for row in history.iter().chain([&event]) {
            log.append(row.clone()).unwrap();
        }
        assert!(log
            .contains_run_identity(&reserved_loop, "other-task")
            .unwrap());
        assert!(!log
            .contains_run_identity("unrelated", "other-task")
            .unwrap());
        assert!(prepare(history, 501, &quote).is_none());
        let mut over = quote.clone();
        over.max_cost_nusd -= 1;
        assert!(prepare(history, 500, &over).is_none());
        over.max_cost_nusd = 2000;
        over.max_input_tokens += 1;
        assert!(prepare(history, 500, &over).is_none());
        let mut rows = history.to_vec();
        rows.push(event.clone());
        let root = root_id(build).unwrap();
        let read = |rows: &[EventEnvelope], key: &str, projection: &Value| {
            inspect_reservation(
                build,
                rows,
                key,
                projection,
                "2026-01-01T00:01:10Z".parse().unwrap(),
                "2026-01-01T00:01:50Z".parse().unwrap(),
            )
        };
        let expected = json!({
            "schema":"empty-sum-v1:reservation-inspection:1", "status":"reserved",
            "failed_parent":{
                "schema":"empty-sum-v1:failed-parent:1", "task_run_id":root,
                "attempt_id":format!("{root}:attempt:1"), "failure_sequence":5,
                "repair_authorized":false,
            },
            "attempt_id":format!("{root}:attempt:2"), "claim_sequence":6,
            "reserved_nusd":1600, "review_required":true, "repair_authorized":false,
        });
        let original = fs::read(log.path()).unwrap();
        let reopened = EventLog::read_existing(log.path()).unwrap();
        assert_eq!(read(&reopened, "second", diagnostic).unwrap(), expected);
        let (verified, _) = reservation::verified_reservation(
            build,
            &reopened,
            "second",
            diagnostic,
            "2026-01-01T00:01:10Z".parse().unwrap(),
            "2026-01-01T00:01:50Z".parse().unwrap(),
        )
        .unwrap();
        let preview = check_request_preview(&verified, diagnostic);
        preflight::invocation::check_invocation(build, &reopened, &verified, diagnostic, workspace);
        let pending = check_pending_dispatch(build, &reopened, preview);
        assert!(read(&pending, "second", diagnostic).is_none());
        assert_eq!(fs::read(log.path()).unwrap(), original);
        assert!(read(history, "second", diagnostic).is_none());
        assert!(read(&rows, "first", diagnostic).is_none());
        let mut mismatch = diagnostic.clone();
        mismatch["projection"]["receipt_sha256"] = json!(digest(b"other"));
        assert!(read(&rows, "second", &mismatch).is_none());
        let mut extra = busy.pop().unwrap();
        extra.sequence_no = Some(7);
        extra.loop_run_id = Some("unrelated".into());
        let mut extended = rows.clone();
        extended.push(extra);
        assert_eq!(read(&extended, "second", diagnostic).unwrap(), expected);
        let mut unrelated = extended[6].clone();
        unrelated.task_id = history[0].task_id.clone();
        unrelated.task_run_id = Some("other-run".into());
        unrelated.payload = json!({"step_id":"step-1"});
        unrelated.event_id = "interleaved".into();
        unrelated.sequence_no = Some(3);
        let mut interleaved = history.to_vec();
        interleaved.insert(2, unrelated.clone());
        for (i, row) in interleaved.iter_mut().enumerate().skip(3) {
            row.sequence_no = Some(i as u64 + 1);
        }
        unrelated.event_id = "before-hold".into();
        unrelated.sequence_no = Some(7);
        interleaved.push(unrelated);
        let (hold, _) =
            reservation::prepare(build, &interleaved, "second", 6, 500, &quote).unwrap();
        interleaved.push(hold);
        let mut shifted = expected.clone();
        shifted["failed_parent"]["failure_sequence"] = json!(6);
        shifted["claim_sequence"] = json!(8);
        assert_eq!(read(&interleaved, "second", diagnostic).unwrap(), shifted);
        extended[6].loop_run_id = Some(reserved_loop.clone());
        assert!(read(&extended, "second", diagnostic).is_none());
        extended[6].loop_run_id = Some(root.clone());
        extended[6].payload = json!({"step_id":"repair-step-1"});
        assert!(read(&extended, "second", diagnostic).is_none());
        extended[6].loop_run_id = None;
        extended[6].payload["model_call_id"] = json!(claim.model_call_id);
        assert!(read(&extended, "second", diagnostic).is_none());
        extended[6].payload = json!({});
        extended[6].task_run_id = Some(root.clone());
        assert!(read(&extended, "second", diagnostic).is_none());
        extended[6].task_run_id = None;
        extended[6].attempt_id = event.attempt_id.clone();
        assert!(read(&extended, "second", diagnostic).is_none());
        let rebuilt = StateStore::rebuild(&rows).unwrap();
        let run = rebuilt.task_run(&root).unwrap();
        assert_eq!(run.repair_claim(), Some(&claim));
        assert_eq!(run.budget.attempts_used, 2);
        assert_eq!(run.budget.model_calls_used, 0);
        assert_eq!(run.attempts[1].parent_attempt_id, history[4].attempt_id);
        let goal = crate::domain::GoalContract::new(
            "goal",
            "project",
            "inspect",
            vec![".".into()],
            vec![],
            vec!["done".into()],
        );
        let path = log.path().to_owned();
        let before = fs::read(&path).unwrap();
        let result = crate::loop_controller::ReadOnlyLoopController::start(
            stale,
            goal.clone(),
            &reserved_loop,
            "other-task",
            initial_budget(),
        );
        assert!(matches!(
            result,
            Err(crate::loop_controller::LoopControllerError::RunIdentityConflict)
        ));
        assert_eq!(fs::read(&path).unwrap(), before);
        let fresh = crate::loop_controller::ReadOnlyLoopController::start(
            EventLog::open(&path).unwrap(),
            goal.clone(),
            "ordinary",
            &root,
            initial_budget(),
        );
        assert!(matches!(
            fresh,
            Err(crate::loop_controller::LoopControllerError::RunIdentityConflict)
        ));
        assert_eq!(fs::read(&path).unwrap(), before);
        let parent_alias = crate::loop_controller::ReadOnlyLoopController::start(
            EventLog::open(&path).unwrap(),
            goal.clone(),
            &root,
            "other-task",
            initial_budget(),
        );
        assert!(matches!(
            parent_alias,
            Err(crate::loop_controller::LoopControllerError::RunIdentityConflict)
        ));
        assert_eq!(fs::read(&path).unwrap(), before);
        let reopened = EventLog::read_existing(&path).unwrap();
        assert_eq!(read(&reopened, "second", diagnostic).unwrap(), expected);
        let result = crate::loop_controller::ReadOnlyLoopController::start_with_task_run(
            log,
            goal,
            "ordinary",
            run.clone(),
        );
        assert!(matches!(
            result,
            Err(crate::loop_controller::LoopControllerError::RunIdentityConflict)
        ));
        assert_eq!(fs::read(path).unwrap(), before);
        assert!(prepare(&rows, 500, &quote).is_none());
        let changes: &[fn(&mut [EventEnvelope])] = &[
            |r| r[4].sequence_no = None,
            |r| r[5].occurred_at = r[0].occurred_at.clone(),
            |r| r[5].payload["repair_claim"]["failure_sequence"] = json!(4),
            |r| r[5].payload["repair_claim"]["reserved_nusd"] = json!(1),
            |r| r[5].payload["repair_claim"]["model_call_id"] = json!("other"),
            |r| r[5].payload["repair_claim"]["verification_key"] = json!("other"),
            |r| r[5].payload["repair_claim"]["reservation"]["price_revision"] = json!("v2"),
            |r| r[5].payload["route_decision_id"] = json!("other"),
            |r| r[5].payload["repair_claim"] = Value::Null,
            |r| {
                r[5].payload.as_object_mut().unwrap().remove("repair_claim");
            },
            |r| r[5].loop_run_id = Some("loop".into()),
            |r| r[0].payload["reported_token_limit"] = json!(501),
            |r| {
                r[5].event_id = "retry".into();
                r[5].payload["resolved_prompt_pack_id"] = json!("ordinary");
                r[5].payload.as_object_mut().unwrap().remove("repair_claim");
            },
            |r| {
                r[3].payload["evidence_refs"].as_array_mut().unwrap().pop();
            },
        ];
        let mut accepted = Vec::new();
        for (index, change) in changes.iter().enumerate() {
            let mut invalid = rows.clone();
            change(&mut invalid);
            assert!(
                read(&invalid, "second", diagnostic).is_none(),
                "change {index}"
            );
            if StateStore::rebuild(&invalid).is_ok() {
                accepted.push(index);
            }
        }
        assert!(accepted.is_empty(), "accepted changes: {accepted:?}");
        let mut heartbeat = event;
        heartbeat.sequence_no = Some(7);
        heartbeat.event_id = "next".into();
        heartbeat.event_type = "task_run_heartbeat".into();
        heartbeat.payload = json!({});
        rows.push(heartbeat);
        assert!(StateStore::rebuild(&rows).is_err());
    }
}
