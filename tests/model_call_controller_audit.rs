use serde_json::json;
use serde_json::Value;
use std::collections::VecDeque;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use steerbox::anthropic_adapter::{
    AnthropicAdapter, AnthropicHeaders, AnthropicTransport, AnthropicTransportError,
};
use steerbox::domain::{BudgetKind, GoalContract, HumanSteeringMode, LoopBudget};
use steerbox::event_log::EventLog;
use steerbox::loop_controller::{
    LoopControllerError, ModelActionRuntime, ReadOnlyLoopController, ResolvedModelLoopStopReason,
    WorkspaceEditActionRuntime,
};
use steerbox::model_adapter::{
    DecisionOutputRejection, ModelAdapterError, ModelDecision, ModelRequest,
};
use steerbox::model_call_store::ModelCallStore;
use steerbox::model_contracts::RouteDecision;
use steerbox::model_registry::{EndpointProfile, ModelProfile, ModelRegistry, ProviderProfile};
use steerbox::policy_gate::PolicyGate;
use steerbox::prompt_registry::{PromptProfile, PromptRegistry};
use steerbox::provider_adapter::{
    OpenAiCompatibleAdapter, ProviderTransport, TransportError, TransportResponse,
};
use steerbox::provider_model_adapter::ProviderModelAdapter;
use steerbox::resolved_prompt::{
    resolve_prompt, AgentRolePrompt, ModelPromptFragment, ProviderPromptFragment,
    ResolvePromptInput, ResolvedPromptPack, TaskPromptPack, VersionedPromptFragment,
};
use steerbox::stream_reporter::{ProgressEvent, ProgressSink, ProgressStatus, ProgressSubject};
use steerbox::tool_executor::{ReadOnlyToolExecutor, ToolCallOutput, WorkspaceToolExecutor};
use steerbox::tool_registry::ToolRegistry;

const BASE_URL: &str = "https://fixture.example.test/v1";

fn token_budget_request(pack: &ResolvedPromptPack, step_id: &str) -> ModelRequest {
    ModelRequest {
        model_id: pack.model_id().into(),
        goal_id: "goal-model-audit".into(),
        loop_run_id: "loop-model-audit".into(),
        step_id: step_id.into(),
        objective: pack.objective().into(),
        observation: pack.observation().into(),
    }
}

fn token_usage_transport(input: Option<u64>, output: Option<u64>, valid: bool) -> FakeTransport {
    FakeTransport {
        result: Ok(TransportResponse::body(
            200,
            json!({
                "id": "fixture-response", "model": "wire-model",
                "choices": [{"message": {"role": "assistant", "content": if valid {
                    r#"{"decision":"continue_observation","summary":"fixture observed"}"#
                } else { "not decision JSON" }}, "finish_reason": "stop"}],
                "usage": {
                    "prompt_tokens": input, "completion_tokens": output, "total_tokens": 999,
                    "completion_tokens_details": {"reasoning_tokens": 1}
                }
            })
            .to_string(),
        )),
        sends: Arc::new(Mutex::new(Vec::new())),
    }
}

#[test]
fn reported_token_budget_zero_limit_stops_before_count_budgets_and_send() {
    let directory = TestDirectory::new();
    let (pack, route) = resolved_fixture();
    let transport = FakeTransport::valid();
    let sends = transport.sends.clone();
    let adapter = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
        None,
    );
    let mut controller = controller(&directory)
        .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());
    controller.enable_reported_token_budget(0).unwrap();
    assert!(matches!(
        controller.run_resolved_model_step(
            &adapter,
            token_budget_request(&pack, "zero"),
            &pack,
            &route,
            "zero"
        ),
        Err(LoopControllerError::ReportedTokenBudget(_))
    ));
    assert_eq!(controller.budget().steps_used, 0);
    assert_eq!(controller.budget().model_calls_used, 0);
    assert!(sends.lock().unwrap().is_empty());
    assert!(controller
        .task_run()
        .reported_token_budget()
        .unwrap()
        .records()
        .is_empty());
}

#[test]
fn reported_token_budget_settles_before_followup_and_rejects_duplicate_send() {
    for usage in [(Some(2), Some(3)), (None, Some(3)), (Some(0), Some(0))] {
        let directory = TestDirectory::new();
        let (pack, route) = resolved_fixture();
        let transport = token_usage_transport(usage.0, usage.1, true);
        let sends = transport.sends.clone();
        let adapter = ProviderModelAdapter::new(
            OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
            None,
        );
        let mut controller = controller_with_budget(
            &directory,
            vec![".".into()],
            LoopBudget::new(6, 0, 6, 1, 0, 6, 6, 1),
        )
        .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());
        controller.enable_reported_token_budget(5).unwrap();
        controller
            .run_resolved_model_step(
                &adapter,
                token_budget_request(&pack, "first"),
                &pack,
                &route,
                "first",
            )
            .unwrap();
        let before = controller.budget().clone();
        assert!(matches!(
            controller.run_resolved_model_step(
                &adapter,
                token_budget_request(&pack, "first"),
                &pack,
                &route,
                "first"
            ),
            Err(LoopControllerError::ReportedTokenBudget(_))
        ));
        assert_eq!(controller.budget(), &before);
        assert_eq!(sends.lock().unwrap().len(), 1);
        assert!(controller.enable_reported_token_budget(100).is_err());
        let budget = controller.task_run().reported_token_budget().unwrap();
        assert_eq!(budget.records()[0].input_tokens(), usage.0);
        assert_eq!(budget.records()[0].output_tokens(), usage.1);
        let records = ModelCallStore::open(directory.model_calls())
            .unwrap()
            .read_all()
            .unwrap();
        assert_eq!(records.len(), 1);
        let record = &records[0];
        assert_eq!(record.model_call_id, budget.records()[0].model_call_id());
        assert_eq!((record.input_tokens, record.output_tokens), usage);
        assert_eq!(record.reported_total_tokens, Some(999));
        // The fixture reports one reasoning token, invalid for zero output.
        assert_eq!(record.reasoning_tokens, (usage.1 != Some(0)).then_some(1));
        let events = EventLog::open(directory.events())
            .unwrap()
            .read_all()
            .unwrap();
        let quality = events
            .iter()
            .find(|event| event.event_type == "model_quality_assessed")
            .expect("resolved success quality event");
        assert_eq!(quality.payload["status"], "acceptable");
        assert_eq!(quality.payload["signal"], "accepted");
        assert_eq!(
            quality.payload["measurements"],
            json!({
                "model_call_id": record.model_call_id,
                "latency_ms": record.latency_ms.expect("success latency"),
                "input_tokens": usage.0,
                "output_tokens": usage.1,
                "cache_read_tokens": null,
                "cache_write_tokens": null,
                "reported_total_tokens": record.reported_total_tokens,
                "reasoning_tokens": record.reasoning_tokens,
                "no_progress_steps": 1,
                "same_action_repetitions": 1,
                "output_truncated": null
            })
        );
        assert_eq!(
            budget.known_total_tokens(),
            usage.0.unwrap_or(0) + usage.1.unwrap_or(0)
        );
        let next = controller.run_resolved_model_step(
            &adapter,
            token_budget_request(&pack, "next"),
            &pack,
            &route,
            "next",
        );
        if usage == (Some(0), Some(0)) {
            next.unwrap();
            assert_eq!(sends.lock().unwrap().len(), 2);
        } else {
            assert!(matches!(
                next,
                Err(LoopControllerError::ReportedTokenBudget(_))
            ));
            assert_eq!(sends.lock().unwrap().len(), 1);
        }
    }
}

#[test]
fn responses_total_only_persists_success_and_blocks_next_send_on_unknown_usage() {
    use steerbox::provider_adapter::OpenAiWireProtocol;
    use steerbox::reported_token_budget::ReportedTokenBudgetError;

    let directory = TestDirectory::new();
    let (pack, route) = resolved_fixture_for_protocol(
        "logical-model",
        "route-model-audit",
        vec![],
        "openai-responses",
    );
    let transport = FakeTransport {
        result: Ok(TransportResponse::body(
            200,
            json!({
                "object": "response", "id": "fixture-response", "model": "wire-model",
                "status": "completed", "error": null, "incomplete_details": null,
                "output": [{
                    "type": "message", "role": "assistant", "status": "completed",
                    "content": [{
                        "type": "output_text",
                        "text": r#"{"decision":"continue_observation","summary":"fixture observed"}"#
                    }]
                }],
                "usage": {"total_tokens": 17}
            })
            .to_string(),
        )),
        sends: Arc::new(Mutex::new(Vec::new())),
    };
    let sends = transport.sends.clone();
    let adapter = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport)
            .with_wire_protocol(OpenAiWireProtocol::Responses),
        None,
    );
    let mut controller = controller_with_budget(
        &directory,
        vec![".".into()],
        LoopBudget::new(6, 0, 6, 1, 0, 6, 6, 1),
    )
    .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());
    controller.enable_reported_token_budget(100).unwrap();
    controller
        .run_resolved_model_step(
            &adapter,
            token_budget_request(&pack, "first"),
            &pack,
            &route,
            "first",
        )
        .unwrap();
    assert_eq!(sends.lock().unwrap().len(), 1);
    let budget = controller.task_run().reported_token_budget().unwrap();
    assert_eq!(budget.records().len(), 1);
    assert_eq!(budget.records()[0].input_tokens(), None);
    assert_eq!(budget.records()[0].output_tokens(), None);
    assert_eq!(budget.known_total_tokens(), 0);
    assert_eq!(
        budget.blocked(),
        Some(ReportedTokenBudgetError::UnknownUsage)
    );

    let before = controller.budget().clone();
    assert!(matches!(
        controller.run_resolved_model_step(
            &adapter,
            token_budget_request(&pack, "next"),
            &pack,
            &route,
            "next"
        ),
        Err(LoopControllerError::ReportedTokenBudget(
            ReportedTokenBudgetError::UnknownUsage
        ))
    ));
    assert_eq!(controller.budget(), &before);
    assert_eq!(sends.lock().unwrap().len(), 1);
    let store = ModelCallStore::open(directory.model_calls()).unwrap();
    assert!(store.read_failures().unwrap().is_empty());
    let records = store.read_all().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].input_tokens, None);
    assert_eq!(records[0].output_tokens, None);
    assert_eq!(records[0].reported_total_tokens, Some(17));
}

#[test]
fn reported_token_budget_failure_preserves_original_error_and_usage() {
    for usage in [
        (Some(4), Some(3)),
        (Some(0), None),
        (None, Some(2)),
        (None, None),
    ] {
        let directory = TestDirectory::new();
        let (pack, route) = resolved_fixture();
        let transport = token_usage_transport(usage.0, usage.1, false);
        let adapter = ProviderModelAdapter::new(
            OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
            None,
        );
        let mut controller = controller(&directory)
            .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());
        controller.enable_reported_token_budget(20).unwrap();
        assert!(matches!(
            controller.run_resolved_model_step(
                &adapter,
                token_budget_request(&pack, "failure"),
                &pack,
                &route,
                "failure"
            ),
            Err(LoopControllerError::ModelAdapter(_))
        ));
        let budget = controller.task_run().reported_token_budget().unwrap();
        assert_eq!(
            budget.known_total_tokens(),
            usage.0.unwrap_or(0) + usage.1.unwrap_or(0)
        );
        assert_eq!(budget.records()[0].input_tokens(), usage.0);
        assert_eq!(budget.records()[0].output_tokens(), usage.1);
        assert_eq!(
            budget.blocked().is_some(),
            usage.0.is_none() || usage.1.is_none()
        );
    }
}

#[test]
fn reported_token_budget_legacy_api_is_rejected_without_send_or_usage() {
    let directory = TestDirectory::new();
    let transport = FakeTransport::valid();
    let sends = transport.sends.clone();
    let adapter = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
        None,
    );
    let mut controller = controller(&directory);
    controller.enable_reported_token_budget(100).unwrap();
    let before = controller.budget().clone();
    assert!(matches!(
        controller.run_model_step(&adapter, "logical-model", "legacy", "observation"),
        Err(LoopControllerError::ReportedTokenBudget(_))
    ));
    assert_eq!(controller.budget(), &before);
    assert!(sends.lock().unwrap().is_empty());
    assert!(controller
        .task_run()
        .reported_token_budget()
        .unwrap()
        .records()
        .is_empty());
}

#[test]
fn ordinary_adapter_quality_records_only_observed_latency_and_typed_truncation() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use steerbox::model_adapter::{ModelAdapter, ModelResponse};

    struct Adapter {
        calls: Arc<AtomicUsize>,
        failure: Option<DecisionOutputRejection>,
    }
    impl ModelAdapter for Adapter {
        fn complete(&self, _: ModelRequest) -> Result<ModelResponse, ModelAdapterError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            match self.failure {
                Some(reason) => Err(ModelAdapterError::DecisionOutputRejected { reason }),
                None => Ok(ModelResponse {
                    decision: ModelDecision::ContinueObservation,
                    summary: "fixture".into(),
                }),
            }
        }
    }
    for failure in [
        None,
        Some(DecisionOutputRejection::OutputTruncated),
        Some(DecisionOutputRejection::TerminationUnconfirmed),
    ] {
        let directory = TestDirectory::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let adapter = Adapter {
            calls: calls.clone(),
            failure,
        };
        let mut controller = controller(&directory);
        let result =
            controller.run_model_step(&adapter, "logical-model", "ordinary", "observation");
        assert_eq!(result.is_ok(), failure.is_none());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(controller.budget().model_calls_used, 1);
        let events = EventLog::open(directory.events())
            .unwrap()
            .read_all()
            .unwrap();
        let quality: Vec<_> = events
            .iter()
            .filter(|e| e.event_type == "model_quality_assessed")
            .collect();
        assert_eq!(quality.len(), 1);
        let measurement = &quality[0].payload["adapter_measurements"];
        assert!(measurement["latency_ms"].as_u64().is_some());
        assert_eq!(
            measurement["output_truncated"],
            if failure == Some(DecisionOutputRejection::OutputTruncated) {
                json!(true)
            } else {
                Value::Null
            }
        );
        assert_eq!(measurement["no_progress_steps"], 1);
        assert_eq!(measurement["same_action_repetitions"], 1);
        assert_eq!(measurement.as_object().unwrap().len(), 4);
        assert!(quality[0].payload.get("measurements").is_none());
        assert!(!events
            .iter()
            .any(|e| e.event_type == "task_run_model_settled"
                || e.event_type == "model_effect_upgraded"));
    }
}

#[test]
fn ordinary_quality_audit_failure_preserves_adapter_error_and_never_retries() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use steerbox::domain::EventEnvelope;
    use steerbox::event_log::EventLogError;
    use steerbox::model_adapter::{ModelAdapter, ModelResponse};
    struct Fail(Arc<AtomicUsize>);
    impl ModelAdapter for Fail {
        fn complete(&self, _: ModelRequest) -> Result<ModelResponse, ModelAdapterError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(ModelAdapterError::EmptyObjective)
        }
    }
    let directory = TestDirectory::new();
    let mut reserved = EventEnvelope::new(
        "loop_run",
        "ordinary:quality_assessed",
        "fixture_reserved",
        "loop-model-audit",
        "loop-model-audit",
        json!({}),
    )
    .unwrap();
    reserved.loop_run_id = Some("loop-model-audit".into());
    EventLog::open(directory.events())
        .unwrap()
        .append(reserved)
        .unwrap();
    let mut controller = controller(&directory);
    let calls = Arc::new(AtomicUsize::new(0));
    let error = controller
        .run_model_step(
            &Fail(calls.clone()),
            "logical-model",
            "ordinary",
            "observation",
        )
        .unwrap_err();
    let LoopControllerError::QualityAuditFailed {
        original_error,
        audit_error,
    } = error
    else {
        panic!("missing combined error")
    };
    assert!(matches!(
        *original_error,
        LoopControllerError::ModelAdapter(ModelAdapterError::EmptyObjective)
    ));
    assert!(matches!(
        *audit_error,
        LoopControllerError::EventLog(EventLogError::DuplicateId)
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(controller.status(), steerbox::domain::LoopStatus::Failed);
    let events = EventLog::open(directory.events())
        .unwrap()
        .read_all()
        .unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|e| e.event_type == "model_call_started")
            .count(),
        1
    );
    assert!(!events.iter().any(
        |e| e.event_type == "model_quality_assessed" || e.event_type == "model_route_fallback"
    ));
}

#[test]
fn ordinary_quality_audit_failure_preserves_action_and_progress_errors() {
    use steerbox::model_adapter::{ModelAdapter, ModelResponse, ModelResponseWithAction};
    struct ActionAdapter(steerbox::model_contracts::ModelActionEnvelope);
    impl ModelAdapter for ActionAdapter {
        fn complete(&self, _: ModelRequest) -> Result<ModelResponse, ModelAdapterError> {
            unreachable!()
        }
        fn complete_with_action(
            &self,
            _: ModelRequest,
        ) -> Result<ModelResponseWithAction, ModelAdapterError> {
            Ok(ModelResponseWithAction {
                decision: ModelDecision::ContinueObservation,
                summary: "fixture".into(),
                action: Some(self.0.clone()),
            })
        }
    }
    struct FailActionProgress;
    impl ProgressSink for FailActionProgress {
        fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
            if event.subject == ProgressSubject::Action && event.status == ProgressStatus::Completed
            {
                return Err(std::io::Error::other("fixture progress"));
            }
            Ok(())
        }
    }
    for progress_failure in [false, true] {
        let directory = TestDirectory::new();
        let workspace = tempfile::tempdir().unwrap();
        fs::write(workspace.path().join("README.md"), "fixture").unwrap();
        let action = serde_json::from_value(json!({
            "schema_version":1,"action_id":"read","tool_id":"read_file",
            "parameters":{"path":if progress_failure {"README.md"} else {"missing.md"}},
            "path_scope":{"root":workspace.path(),"allowed_paths":["README.md","missing.md"]},
            "verification":{"verifier_tool_id":"markdown_link_check","parameters":{"path":"README.md"}}
        })).unwrap();
        let mut reserved = steerbox::domain::EventEnvelope::new(
            "loop_run",
            "ordinary:quality_assessed",
            "fixture_reserved",
            "loop-model-audit",
            "loop-model-audit",
            json!({}),
        )
        .unwrap();
        reserved.loop_run_id = Some("loop-model-audit".into());
        EventLog::open(directory.events())
            .unwrap()
            .append(reserved)
            .unwrap();
        let mut controller = controller_with_budget(
            &directory,
            vec!["read_file".into(), "markdown_link_check".into()],
            LoopBudget::new(2, 0, 1, 1, 0, 2, 1, 1),
        );
        if progress_failure {
            controller = controller.with_progress_sink(FailActionProgress);
        }
        let registry = ToolRegistry::baseline().unwrap();
        let gate = PolicyGate::new();
        let executor = ReadOnlyToolExecutor;
        let runtime = ModelActionRuntime::new(&registry, &gate, &executor, workspace.path());
        let error = controller
            .run_model_step_with_action(
                &ActionAdapter(action),
                &runtime,
                "logical-model",
                "ordinary",
                "observation",
            )
            .unwrap_err();
        let LoopControllerError::QualityAuditFailed {
            original_error,
            audit_error,
        } = error
        else {
            panic!("missing quality audit failure")
        };
        assert!(matches!(
            *audit_error,
            LoopControllerError::EventLog(steerbox::event_log::EventLogError::DuplicateId)
        ));
        if progress_failure {
            assert!(matches!(
                *original_error,
                LoopControllerError::ProgressReport(_)
            ));
        } else {
            assert!(matches!(
                *original_error,
                LoopControllerError::ToolExecution(_)
            ));
        }
        assert_eq!(controller.status(), steerbox::domain::LoopStatus::Failed);
    }
}

#[test]
fn ordinary_success_terminal_is_not_reversed_by_quality_audit_failure() {
    for decision in [
        ModelDecision::CompleteLoop,
        ModelDecision::ContinueObservation,
    ] {
        let directory = TestDirectory::new();
        let mut reserved = steerbox::domain::EventEnvelope::new(
            "loop_run",
            "ordinary:quality_assessed",
            "fixture_reserved",
            "loop-model-audit",
            "loop-model-audit",
            json!({}),
        )
        .unwrap();
        reserved.loop_run_id = Some("loop-model-audit".into());
        EventLog::open(directory.events())
            .unwrap()
            .append(reserved)
            .unwrap();
        let mut controller = controller(&directory);
        let adapter = steerbox::model_adapter::LocalFixtureModelAdapter::new(decision, "fixture");
        assert!(matches!(
            controller.run_model_step(&adapter, "logical-model", "ordinary", "observation"),
            Err(LoopControllerError::EventLog(
                steerbox::event_log::EventLogError::DuplicateId
            ))
        ));
        assert_eq!(
            controller.status(),
            if decision == ModelDecision::CompleteLoop {
                steerbox::domain::LoopStatus::Completed
            } else {
                steerbox::domain::LoopStatus::Failed
            }
        );
        assert!(controller
            .run_model_step(&adapter, "logical-model", "again", "observation")
            .is_err());
    }
}

#[test]
fn ordinary_fallback_quality_does_not_fabricate_progress_counters() {
    check_ordinary_fallback_quality(None);
}

#[test]
fn ordinary_routed_quality_audit_failure_closes_primary_and_fallback() {
    check_ordinary_fallback_quality(Some(false));
    check_ordinary_fallback_quality(Some(true));
}

fn check_ordinary_fallback_quality(fail_backup: Option<bool>) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use steerbox::model_adapter::{ModelAdapter, ModelAdapterRegistry, ModelResponse};
    use steerbox::model_router::{
        ModelRouteProfile, ModelRouter, PrivacyRequirement, RiskLevel, RouteRequest,
    };
    use steerbox::provider_adapter::ProviderErrorClass;
    struct Adapter {
        calls: Arc<AtomicUsize>,
        fail: bool,
    }
    impl ModelAdapter for Adapter {
        fn complete(&self, _: ModelRequest) -> Result<ModelResponse, ModelAdapterError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.fail {
                Err(ModelAdapterError::Provider {
                    class: ProviderErrorClass::RateLimit,
                })
            } else {
                Ok(ModelResponse {
                    decision: ModelDecision::CompleteLoop,
                    summary: "fixture".into(),
                })
            }
        }
    }
    let directory = TestDirectory::new();
    let mut registry = ModelRegistry::default();
    registry
        .register_provider(ProviderProfile::new("fixture", "Fixture", None).unwrap())
        .unwrap();
    registry
        .register_endpoint(
            EndpointProfile::new("endpoint", "fixture", "local://fixture", "fixture").unwrap(),
        )
        .unwrap();
    let mut profiles = Vec::new();
    let mut adapters = ModelAdapterRegistry::default();
    let primary = Arc::new(AtomicUsize::new(0));
    let backup = Arc::new(AtomicUsize::new(0));
    for (id, rank, calls, fail) in [
        ("primary", 0, primary.clone(), true),
        ("backup", -1, backup.clone(), fail_backup == Some(true)),
    ] {
        registry
            .register_model(
                ModelProfile::new(id, "fixture", "endpoint", id, vec!["text".into()]).unwrap(),
            )
            .unwrap();
        profiles.push(ModelRouteProfile {
            model_id: id.into(),
            supported_task_types: vec!["review".into()],
            supported_agent_roles: vec!["reviewer".into()],
            max_risk_level: RiskLevel::Critical,
            privacy_clearance: PrivacyRequirement::Restricted,
            estimated_cost: if id == "primary" { 0.01 } else { 0.02 },
            estimated_latency_ms: 50,
            quality_score: 80,
            reliability_score: 90,
            preferred_for_high_risk: false,
            fallback_priority: rank,
        });
        adapters
            .register(id, Box::new(Adapter { calls, fail }))
            .unwrap();
    }
    let router = ModelRouter::new(&registry, profiles).unwrap();
    let request = RouteRequest {
        task_id: "task-routing".into(),
        task_type: "review".into(),
        agent_role: "reviewer".into(),
        risk_level: RiskLevel::Low,
        required_capabilities: vec!["text".into()],
        privacy_requirement: PrivacyRequirement::Internal,
        budget_limit: None,
        latency_target_ms: None,
        prompt_profile_id: "inspect".into(),
        prompt_profile_version: "1".into(),
    };
    if let Some(backup) = fail_backup {
        let id = if backup {
            "fallback:fallback:1:quality_assessed"
        } else {
            "fallback:quality_assessed"
        };
        let mut reserved = steerbox::domain::EventEnvelope::new(
            "loop_run",
            id,
            "fixture_reserved",
            "loop-model-audit",
            "loop-model-audit",
            json!({}),
        )
        .unwrap();
        reserved.loop_run_id = Some("loop-model-audit".into());
        EventLog::open(directory.events())
            .unwrap()
            .append(reserved)
            .unwrap();
    }
    let mut controller = controller_with_budget(
        &directory,
        vec![".".into()],
        LoopBudget::new(3, 0, 3, 3, 0, 3, 3, 2),
    );
    let result = controller.run_routed_model_step(
        &router,
        &adapters,
        request.clone(),
        "fallback",
        "observation",
    );
    if let Some(is_backup) = fail_backup {
        let LoopControllerError::QualityAuditFailed {
            original_error,
            audit_error,
        } = result.unwrap_err()
        else {
            panic!("missing quality audit failure")
        };
        assert!(matches!(
            *original_error,
            LoopControllerError::ModelAdapter(ModelAdapterError::Provider {
                class: ProviderErrorClass::RateLimit
            })
        ));
        assert!(matches!(
            *audit_error,
            LoopControllerError::EventLog(steerbox::event_log::EventLogError::DuplicateId)
        ));
        assert_eq!(controller.status(), steerbox::domain::LoopStatus::Failed);
        assert_eq!(
            controller.task_run().status,
            steerbox::domain::TaskRunStatus::Failed
        );
        assert!(controller
            .run_routed_model_step(&router, &adapters, request, "again", "observation")
            .is_err());
        assert_eq!(
            (
                primary.load(Ordering::SeqCst),
                backup.load(Ordering::SeqCst)
            ),
            (1, usize::from(is_backup))
        );
        return;
    }
    result.unwrap();
    assert_eq!(
        (
            primary.load(Ordering::SeqCst),
            backup.load(Ordering::SeqCst)
        ),
        (1, 1)
    );
    let events = EventLog::open(directory.events())
        .unwrap()
        .read_all()
        .unwrap();
    let rows: Vec<_> = events
        .iter()
        .filter(|e| e.event_type == "model_quality_assessed")
        .collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[1].payload["adapter_measurements"]["no_progress_steps"],
        Value::Null
    );
    assert_eq!(
        rows[1].payload["adapter_measurements"]["same_action_repetitions"],
        Value::Null
    );
}

fn mixed_budget_run() -> (TestDirectory, ReadOnlyLoopController) {
    let directory = TestDirectory::new();
    let (pack, route) = resolved_fixture();
    let good = token_usage_transport(Some(2), Some(3), true);
    let bad = token_usage_transport(Some(4), Some(1), false);
    let sends_good = good.sends.clone();
    let sends_bad = bad.sends.clone();
    let good = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, good),
        None,
    );
    let bad = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, bad),
        None,
    );
    let mut controller = controller_with_budget(
        &directory,
        vec![".".into()],
        LoopBudget::new(6, 0, 6, 1, 0, 6, 6, 1),
    )
    .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());
    controller.enable_reported_token_budget(10).unwrap();
    controller
        .run_resolved_model_step(
            &good,
            token_budget_request(&pack, "success"),
            &pack,
            &route,
            "success",
        )
        .unwrap();
    assert!(matches!(
        controller.run_resolved_model_step(
            &bad,
            token_budget_request(&pack, "failed"),
            &pack,
            &route,
            "failed"
        ),
        Err(LoopControllerError::ModelAdapter(_))
    ));
    assert_eq!(
        controller
            .task_run()
            .reported_token_budget()
            .unwrap()
            .known_total_tokens(),
        10
    );
    let store = ModelCallStore::open(directory.model_calls()).unwrap();
    assert_eq!(store.read_all().unwrap()[0].reasoning_tokens, Some(1));
    assert_eq!(store.read_failures().unwrap()[0].reasoning_tokens, Some(1));
    assert_eq!(
        store.read_all().unwrap()[0].reported_total_tokens,
        Some(999)
    );
    assert_eq!(
        store.read_failures().unwrap()[0].reported_total_tokens,
        Some(999)
    );
    let before = controller.budget().clone();
    assert!(matches!(
        controller.run_resolved_model_step(
            &good,
            token_budget_request(&pack, "after"),
            &pack,
            &route,
            "after"
        ),
        Err(LoopControllerError::ReportedTokenBudget(_))
    ));
    assert_eq!(controller.budget(), &before);
    assert_eq!(sends_good.lock().unwrap().len(), 1);
    assert_eq!(sends_bad.lock().unwrap().len(), 1);
    (directory, controller)
}

#[test]
fn reported_token_budget_success_and_failure_share_one_total() {
    mixed_budget_run();
}

mod strict_budget_recovery {
    use super::*;
    use steerbox::recovery_input::{RecoveryInputPaths, RecoverySource, RecoveryVerdict};

    fn assess(edit: impl FnOnce(&mut String, &mut String)) -> RecoveryVerdict {
        let (directory, mut controller) = mixed_budget_run();
        let [success, failure, _, _] = ModelCallStore::storage_paths_for(directory.model_calls());
        let mut good = fs::read_to_string(&success).unwrap();
        let mut bad = fs::read_to_string(&failure).unwrap();
        edit(&mut good, &mut bad);
        // Capture the edited boundary so assess checks meaning, not a changed file hash.
        fs::write(&success, good).unwrap();
        fs::write(&failure, bad).unwrap();
        let paths = RecoveryInputPaths::events_only(directory.events())
            .with_source(RecoverySource::ModelCalls, success)
            .with_source(RecoverySource::ModelFailures, failure);
        let input = controller.capture_recovery_input(&paths).unwrap();
        let result = input.assess(&paths);
        assert!(!result.resume_authorized);
        assert!(!result.complete_recovery_coverage);
        result.verdict
    }

    #[test]
    fn matching_records_still_require_audit() {
        assert_eq!(
            assess(|_, _| {}),
            RecoveryVerdict::AuditReconciliationRequired
        );
    }

    fn check_both(edit: impl Fn(&mut String), expected: RecoveryVerdict) {
        let success = assess(|good, _| edit(good));
        let failure = assess(|_, bad| edit(bad));
        assert_eq!([success, failure], [expected; 2], "[success, failure]");
    }

    #[test]
    fn swapped_components_conflict_even_with_the_same_total() {
        check_both(
            |line| {
                let mut row: Value = serde_json::from_str(line).unwrap();
                let input = row["input_tokens"].take();
                row["input_tokens"] = row["output_tokens"].take();
                row["output_tokens"] = input;
                *line = format!("{row}\n");
            },
            RecoveryVerdict::InconsistentState,
        );
    }

    #[test]
    fn wrong_task_conflicts() {
        check_both(
            |line| {
                let mut row: Value = serde_json::from_str(line).unwrap();
                row["task_run_id"] = json!("other-task");
                *line = format!("{row}\n");
            },
            RecoveryVerdict::InconsistentState,
        );
    }

    #[test]
    fn duplicate_call_in_one_journal_conflicts() {
        check_both(
            |line| line.push_str(&line.clone()),
            RecoveryVerdict::InconsistentState,
        );
    }

    #[test]
    fn duplicate_call_across_journals_conflicts() {
        let verdict = assess(|good, bad| {
            let success: Value = serde_json::from_str(good).unwrap();
            let mut failure: Value = serde_json::from_str(bad).unwrap();
            failure["model_call_id"] = success["model_call_id"].clone();
            *bad = format!("{failure}\n");
        });
        assert_eq!(verdict, RecoveryVerdict::InconsistentState);
    }

    #[test]
    fn missing_row_in_present_journal_is_pending() {
        check_both(String::clear, RecoveryVerdict::PendingAudit);
    }

    fn assess_events(
        edit: impl FnOnce(&mut Vec<steerbox::domain::EventEnvelope>),
    ) -> RecoveryVerdict {
        let (directory, mut controller) = mixed_budget_run();
        let [success, failure, _, _] = ModelCallStore::storage_paths_for(directory.model_calls());
        let paths = RecoveryInputPaths::events_only(directory.events())
            .with_source(RecoverySource::ModelCalls, success)
            .with_source(RecoverySource::ModelFailures, failure);
        let mut events = EventLog::open(directory.events())
            .unwrap()
            .read_all()
            .unwrap();
        edit(&mut events);
        let mut history = Vec::new();
        for (index, event) in events.iter_mut().enumerate() {
            event.sequence_no = Some(index as u64 + 1);
            serde_json::to_writer(&mut history, event).unwrap();
            history.push(b'\n');
        }
        fs::write(directory.events(), history).unwrap();
        let result = controller
            .capture_recovery_input(&paths)
            .unwrap()
            .assess(&paths);
        assert!(!result.resume_authorized);
        assert!(!result.complete_recovery_coverage);
        result.verdict
    }

    #[test]
    fn missing_model_terminal_requires_audit() {
        for kind in ["model_call_completed", "model_call_failed"] {
            assert_eq!(
                assess_events(|events| events.retain(|e| e.event_type != kind)),
                RecoveryVerdict::PendingAudit
            );
        }
    }

    #[test]
    fn terminal_identity_must_agree_with_step_and_journal() {
        for field in [
            "model_id",
            "provider_id",
            "endpoint_id",
            "resolved_prompt_pack_id",
            "event_id",
        ] {
            let verdict = assess_events(|events| {
                let end = events
                    .iter_mut()
                    .find(|e| e.event_type == "model_call_completed")
                    .unwrap();
                if field == "event_id" {
                    end.event_id = "other:model_completed".into();
                } else {
                    end.payload[field] = json!("other");
                }
            });
            assert_eq!(verdict, RecoveryVerdict::InconsistentState, "{field}");
        }
    }

    #[test]
    fn model_terminal_must_match_journal_kind() {
        for (from, to) in [
            ("model_call_completed", "model_call_failed"),
            ("model_call_failed", "model_call_completed"),
            ("model_call_completed", "model_call_draft_rejected"),
        ] {
            let verdict = assess_events(|events| {
                events
                    .iter_mut()
                    .find(|e| e.event_type == from)
                    .unwrap()
                    .event_type = to.into();
            });
            assert_eq!(verdict, RecoveryVerdict::InconsistentState);
        }
    }

    #[test]
    fn model_terminal_must_be_unique_and_follow_start() {
        for duplicate in [true, false] {
            let verdict = assess_events(|events| {
                let end = events
                    .iter()
                    .position(|e| e.event_type == "model_call_completed")
                    .unwrap();
                if duplicate {
                    let mut extra = events[end].clone();
                    extra.event_id.push_str(":duplicate");
                    events.insert(end, extra);
                } else {
                    let start = events
                        .iter()
                        .position(|e| e.event_type == "model_call_started")
                        .unwrap();
                    events.swap(start, end);
                }
            });
            assert_eq!(verdict, RecoveryVerdict::InconsistentState);
        }
    }

    #[test]
    fn audit_failure_after_success_is_pending_not_provider_failure() {
        let verdict = assess_events(|events| {
            let end = events
                .iter_mut()
                .find(|e| e.event_type == "model_call_completed")
                .unwrap();
            end.event_type = "model_call_failed".into();
            end.event_id = "success:audit_failed".into();
            end.payload["audit_failure"] = json!(true);
        });
        assert_eq!(verdict, RecoveryVerdict::PendingAudit);
    }

    fn assess_limits(starts: [u64; 2], limit: u64) -> RecoveryVerdict {
        use std::os::unix::fs::PermissionsExt;
        use steerbox::recovery_input::RecoveryInput;

        let (directory, mut controller) = mixed_budget_run();
        let [success, failure, _, _] = ModelCallStore::storage_paths_for(directory.model_calls());
        let paths = RecoveryInputPaths::events_only(directory.events())
            .with_source(RecoverySource::ModelCalls, success)
            .with_source(RecoverySource::ModelFailures, failure);
        let mut history = Vec::new();
        let mut limits = starts.into_iter();
        for mut event in EventLog::open(directory.events())
            .unwrap()
            .read_all()
            .unwrap()
        {
            if event.event_type == "model_call_started" {
                assert_eq!(event.payload["reported_token_limit"], 10);
                event.payload["reported_token_limit"] = json!(limits.next().unwrap());
            }
            serde_json::to_writer(&mut history, &event).unwrap();
            history.push(b'\n');
        }
        assert!(limits.next().is_none());
        fs::write(directory.events(), history).unwrap();
        let input = controller.capture_recovery_input(&paths).unwrap();
        fs::set_permissions(&directory.path, fs::Permissions::from_mode(0o700)).unwrap();
        let path = directory.path.join("recovery.json");
        input.persist_new(&path, &paths).unwrap();
        let mut saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let budget = &mut saved["state"]["task_run"]["reported_token_budget"];
        assert_eq!(budget["limit"], 10);
        budget["limit"] = json!(limit);
        fs::write(&path, format!("{saved}\n")).unwrap();
        let result = RecoveryInput::load(&path).unwrap().assess(&paths);
        assert!(!result.resume_authorized);
        assert!(!result.complete_recovery_coverage);
        result.verdict
    }

    #[test]
    fn historical_send_after_budget_exhaustion_conflicts() {
        // Each call cost five tokens. Only the final call may overshoot.
        assert_eq!(
            assess_limits([6, 6], 6),
            RecoveryVerdict::AuditReconciliationRequired
        );
        for limit in [4, 5] {
            assert_eq!(
                assess_limits([limit; 2], limit),
                RecoveryVerdict::InconsistentState
            );
        }
    }

    #[test]
    fn historical_start_limit_must_match_snapshot() {
        for starts in [[11, 10], [10, 9]] {
            assert_eq!(
                assess_limits(starts, 10),
                RecoveryVerdict::InconsistentState
            );
        }
    }
}

#[test]
fn reported_token_budget_transport_failure_keeps_unknown_and_original_error() {
    let directory = TestDirectory::new();
    let (pack, route) = resolved_fixture();
    let transport = FakeTransport::failing();
    let sends = transport.sends.clone();
    let adapter = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
        None,
    );
    let mut controller = controller_with_budget(
        &directory,
        vec![".".into()],
        LoopBudget::new(6, 0, 6, 1, 0, 6, 6, 1),
    )
    .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());
    controller.enable_reported_token_budget(100).unwrap();
    assert!(matches!(
        controller.run_resolved_model_step(
            &adapter,
            token_budget_request(&pack, "failed"),
            &pack,
            &route,
            "failed"
        ),
        Err(LoopControllerError::ModelAdapter(_))
    ));
    let record = &controller
        .task_run()
        .reported_token_budget()
        .unwrap()
        .records()[0];
    assert_eq!(record.input_tokens(), None);
    assert_eq!(record.output_tokens(), None);
    assert!(matches!(
        controller.run_resolved_model_step(
            &adapter,
            token_budget_request(&pack, "after"),
            &pack,
            &route,
            "after"
        ),
        Err(LoopControllerError::ReportedTokenBudget(_))
    ));
    assert_eq!(sends.lock().unwrap().len(), 1);
}

#[test]
fn reported_token_budget_task_run_roundtrip_preserves_state_and_old_snapshots_disable() {
    let directory = TestDirectory::new();
    let (pack, route) = resolved_fixture();
    let transport = token_usage_transport(Some(2), Some(3), true);
    let adapter = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
        None,
    );
    let mut controller = controller(&directory)
        .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());
    let old = serde_json::to_value(controller.task_run()).unwrap();
    assert!(old.get("reported_token_budget").is_none());
    let restored: steerbox::domain::TaskRun = serde_json::from_value(old).unwrap();
    assert!(restored.reported_token_budget().is_none());
    controller.enable_reported_token_budget(5).unwrap();
    controller
        .run_resolved_model_step(
            &adapter,
            token_budget_request(&pack, "first"),
            &pack,
            &route,
            "first",
        )
        .unwrap();
    let mut value = serde_json::to_value(controller.task_run()).unwrap();
    let restored: steerbox::domain::TaskRun = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(&restored, controller.task_run());
    value["reported_token_budget"]["known_total_tokens"] = json!(0);
    assert!(serde_json::from_value::<steerbox::domain::TaskRun>(value).is_err());
}

#[test]
fn reported_token_budget_cannot_be_enabled_after_an_unmetered_model_call() {
    let directory = TestDirectory::new();
    let (pack, route) = resolved_fixture();
    let transport = FakeTransport::valid();
    let adapter = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
        None,
    );
    let mut controller = controller(&directory)
        .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());
    controller
        .run_resolved_model_step(
            &adapter,
            token_budget_request(&pack, "first"),
            &pack,
            &route,
            "first",
        )
        .unwrap();
    assert!(controller.enable_reported_token_budget(100).is_err());
    assert!(controller.task_run().reported_token_budget().is_none());
}

#[test]
fn reported_token_budget_fallback_attempt_does_not_clear_unknown_usage() {
    let directory = TestDirectory::new();
    let (primary_pack, primary_route) = resolved_fixture_for(
        "logical-model",
        "route-primary",
        vec!["backup-model".into()],
    );
    let (fallback_pack, fallback_route) =
        resolved_fixture_for("backup-model", "route-backup", vec![]);
    let transport = FakeTransport::failing();
    let sends = transport.sends.clone();
    let mut controller = controller_with_budget(
        &directory,
        vec![".".into()],
        LoopBudget::new(4, 0, 4, 4, 0, 4, 4, 4),
    )
    .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());
    controller.enable_reported_token_budget(100).unwrap();
    let mut resolutions = Vec::new();
    let result =
        controller.run_resolved_routed_model_step(&primary_route, "fallback", |route, model| {
            resolutions.push(model.to_owned());
            let (pack, route) = if model == "logical-model" {
                (primary_pack.clone(), route.clone())
            } else {
                (fallback_pack.clone(), fallback_route.clone())
            };
            Ok(steerbox::loop_controller::ResolvedProviderCandidate {
                request: token_budget_request(&pack, "fallback"),
                pack,
                route,
                adapter: Box::new(ProviderModelAdapter::new(
                    OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport.clone()),
                    None,
                )),
            })
        });
    assert!(matches!(
        result,
        Err(LoopControllerError::ReportedTokenBudget(_))
    ));
    assert_eq!(sends.lock().unwrap().len(), 1);
    assert_eq!(controller.budget().model_calls_used, 1);
    assert_eq!(controller.budget().steps_used, 1);
    assert_eq!(resolutions, ["logical-model"]);
    assert_eq!(controller.task_run().attempts.len(), 1);
    assert_eq!(controller.budget().attempts_used, 1);
    assert_eq!(
        controller
            .task_run()
            .reported_token_budget()
            .unwrap()
            .records()
            .len(),
        1
    );
}

#[test]
fn reported_token_budget_upgrade_attempt_does_not_replenish_known_usage() {
    use steerbox::adaptive_routing::{EffectLevel, QualityObservation};
    let directory = TestDirectory::new();
    let config = effect_upgrade_config(true);
    let transport = token_usage_transport(Some(3), Some(2), true);
    let sends = transport.sends.clone();
    let mut controller = upgrade_controller(&directory, LoopBudget::new(4, 0, 4, 4, 0, 4, 4, 4))
        .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());
    controller.enable_reported_token_budget(5).unwrap();
    let result = controller.run_resolved_upgrade_model_step(
        primary_upgrade_candidate(&config, transport.clone()),
        "step-upgrade",
        |_| QualityObservation {
            low_quality: true,
            ..QualityObservation::default()
        },
        |child_route, level| {
            assert_eq!(level, EffectLevel::Balanced);
            let (pack, route) =
                resolved_fixture_for("wire-model", &child_route.route_decision_id, vec![]);
            Ok(config
                .build_effect_bound_candidate(
                    "wire-model",
                    level,
                    transport,
                    upgrade_request(&pack),
                    pack,
                    route,
                )
                .unwrap())
        },
    );
    assert!(matches!(
        result,
        Err(LoopControllerError::ReportedTokenBudget(_))
    ));
    assert_eq!(sends.lock().unwrap().len(), 1);
    assert_eq!(controller.budget().model_calls_used, 1);
    assert_eq!(controller.budget().steps_used, 1);
    assert_eq!(
        controller
            .task_run()
            .reported_token_budget()
            .unwrap()
            .known_total_tokens(),
        5
    );
}

#[test]
fn reported_token_budget_continuation_stops_after_verified_action_without_refill() {
    let directory = TestDirectory::new();
    let (pack, route) = resolved_fixture();
    let workspace = std::env::current_dir().unwrap();
    let first = json!({"decision":"continue_observation", "summary":"fixture action", "action": {
        "schema_version": 1, "action_id": "token-action", "tool_id": "git_status", "parameters": {"scope":"workspace"},
        "path_scope": {"root":workspace.display().to_string(), "allowed_paths":["README.md"]},
        "verification": {"verifier_tool_id":"markdown_link_check", "parameters":{"path":"README.md"}}
    }}).to_string();
    let mut wire: serde_json::Value = serde_json::from_str(&openai_response(first)).unwrap();
    wire["usage"] = json!({"prompt_tokens":3, "completion_tokens":2});
    let transport = SequenceTransport::new(vec![wire.to_string()]);
    let sends = transport.sends.clone();
    let adapter = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
        None,
    );
    let mut controller = controller_with_budget(
        &directory,
        vec!["git_status".into(), "markdown_link_check".into()],
        LoopBudget::new(4, 4, 4, 1, 0, 4, 4, 1),
    )
    .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());
    controller.enable_reported_token_budget(5).unwrap();
    let registry = ToolRegistry::baseline().unwrap();
    let gate = PolicyGate::new();
    let executor = ReadOnlyToolExecutor;
    let runtime = ModelActionRuntime::new(&registry, &gate, &executor, &workspace);
    let result = controller.run_resolved_model_loop(
        &adapter,
        token_budget_request(&pack, "continuation"),
        &pack,
        &route,
        &runtime,
        3,
    );
    assert!(matches!(
        result,
        Err(LoopControllerError::ReportedTokenBudget(_))
    ));
    assert_eq!(sends.lock().unwrap().len(), 1);
    assert_eq!(controller.budget().steps_used, 1);
    assert_eq!(controller.budget().model_calls_used, 1);
    let records = ModelCallStore::open(directory.model_calls())
        .unwrap()
        .read_all()
        .unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].tool_call_count, 2);
    assert_eq!(records[0].verification_status, "passed");
    assert_eq!(
        controller
            .task_run()
            .reported_token_budget()
            .unwrap()
            .known_total_tokens(),
        5
    );
}

#[test]
fn reported_token_budget_wrapped_snapshot_audit_failure_blocks_later_send() {
    use steerbox::reported_token_budget::ReportedTokenBudgetError;
    let directory = TestDirectory::new();
    let (pack, route) = resolved_fixture();
    fs::write(directory.path.join("README.md"), "# Before\n").unwrap();
    let mut goal = GoalContract::new(
        "goal-model-audit",
        "project-model-audit",
        pack.objective(),
        vec!["README.md".into()],
        vec![],
        vec!["verified".into()],
    );
    goal.allowed_tools = vec!["edit_markdown".into(), "markdown_link_check".into()];
    goal.human_steering_mode = HumanSteeringMode::AutonomousLoop;
    let mut wire: serde_json::Value = serde_json::from_str(&openai_response(json!({
        "decision":"continue_observation", "summary":"bounded edit", "action": {
            "schema_version":1, "action_id":"snapshot-failure-action", "tool_id":"edit_markdown",
            "parameters":{"path":"README.md", "expected":"# Before\n", "replacement":"# After\n"},
            "path_scope":{"root":directory.path.display().to_string(), "allowed_paths":["README.md"]},
            "verification":{"verifier_tool_id":"markdown_link_check", "parameters":{"path":"README.md"}}
        }
    }).to_string())).unwrap();
    wire["usage"] = json!({"prompt_tokens":3, "completion_tokens":2});
    let transport = FakeTransport {
        result: Ok(TransportResponse::body(200, wire.to_string())),
        sends: Arc::new(Mutex::new(vec![])),
    };
    let sends = transport.sends.clone();
    let adapter = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
        None,
    );
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(directory.events()).unwrap(),
        goal,
        "loop-model-audit",
        "task-run-model-audit",
        LoopBudget::new(4, 4, 4, 1, 0, 4, 4, 1),
    )
    .unwrap()
    .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap())
    .with_checkpoint_store(directory.path.join("checkpoints.jsonl"))
    .with_audit_stores(
        directory.path.join("traces.jsonl"),
        directory.path.join("side-effects.jsonl"),
    )
    .with_snapshot_store(directory.path.join("invalid-nested-snapshots"));
    controller.enable_reported_token_budget(100).unwrap();
    let registry = ToolRegistry::baseline().unwrap();
    let gate = PolicyGate::new();
    let workspace_executor = WorkspaceToolExecutor;
    let executor = ReadOnlyToolExecutor;
    let runtime = WorkspaceEditActionRuntime::new(
        &registry,
        &gate,
        &workspace_executor,
        &executor,
        &directory.path,
        false,
    );
    let result = controller.run_resolved_model_step_with_workspace_edit(
        &adapter,
        token_budget_request(&pack, "snapshot-failed"),
        &pack,
        &route,
        &runtime,
        "snapshot-failed",
    );
    assert!(matches!(
        result,
        Err(LoopControllerError::WorkspaceSnapshot(_))
    ));
    let budget = controller.task_run().reported_token_budget().unwrap();
    assert_eq!(budget.known_total_tokens(), 5);
    assert_eq!(
        budget.blocked(),
        Some(ReportedTokenBudgetError::AuditFailure)
    );
    assert!(matches!(
        controller.run_resolved_model_step_with_workspace_edit(
            &adapter,
            token_budget_request(&pack, "after-snapshot-failed"),
            &pack,
            &route,
            &runtime,
            "after-snapshot-failed"
        ),
        Err(LoopControllerError::ReportedTokenBudget(_))
    ));
    assert_eq!(sends.lock().unwrap().len(), 1);
    assert_eq!(
        fs::read_to_string(directory.path.join("README.md")).unwrap(),
        "# Before\n"
    );
}

#[derive(Clone)]
struct RecordingProgressSink(Arc<Mutex<Vec<ProgressEvent>>>);

impl ProgressSink for RecordingProgressSink {
    fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
        self.0.lock().expect("progress capture lock").push(event);
        Ok(())
    }
}

#[derive(Clone)]
struct FakeTransport {
    result: Result<TransportResponse, TransportError>,
    sends: Arc<Mutex<Vec<String>>>,
}

impl FakeTransport {
    fn valid() -> Self {
        Self {
            result: Ok(TransportResponse::body(
                200,
                r#"{"id":"fixture-response","model":"wire-model","choices":[{"message":{"role":"assistant","content":"{\"decision\":\"continue_observation\",\"summary\":\"fixture observed\"}"},"finish_reason":"stop"}]}"#,
            )),
            sends: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn failing() -> Self {
        Self {
            result: Err(TransportError::Network),
            sends: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn with_decision_content(content: String) -> Self {
        Self {
            result: Ok(TransportResponse::body(
                200,
                serde_json::json!({
                    "id": "fixture-response",
                    "model": "wire-model",
                    "choices": [{
                        "message": {"role": "assistant", "content": content},
                        "finish_reason": "stop"
                    }]
                })
                .to_string(),
            )),
            sends: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

impl ProviderTransport for FakeTransport {
    fn send(
        &self,
        _endpoint: &str,
        _auth_ref: Option<&str>,
        request_body: &str,
        _timeout: Duration,
        _streaming: bool,
    ) -> Result<TransportResponse, TransportError> {
        self.sends
            .lock()
            .expect("send capture lock")
            .push(request_body.into());
        self.result.clone()
    }
}

impl AnthropicTransport for FakeTransport {
    fn send(
        &self,
        _endpoint: &str,
        _headers: &AnthropicHeaders,
        request_body: &str,
        _timeout: Duration,
        _streaming: bool,
    ) -> Result<TransportResponse, AnthropicTransportError> {
        self.sends.lock().unwrap().push(request_body.into());
        self.result
            .clone()
            .map_err(|_| AnthropicTransportError::Network)
    }
}

#[derive(Clone)]
struct SequenceTransport {
    responses: Arc<Mutex<VecDeque<String>>>,
    sends: Arc<Mutex<Vec<String>>>,
}

impl SequenceTransport {
    fn new(responses: Vec<String>) -> Self {
        Self {
            responses: Arc::new(Mutex::new(responses.into_iter().collect())),
            sends: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

impl ProviderTransport for SequenceTransport {
    fn send(
        &self,
        _endpoint: &str,
        _auth_ref: Option<&str>,
        request_body: &str,
        _timeout: Duration,
        _streaming: bool,
    ) -> Result<TransportResponse, TransportError> {
        self.sends
            .lock()
            .expect("sequence send capture lock")
            .push(request_body.into());
        self.responses
            .lock()
            .expect("sequence response lock")
            .pop_front()
            .map(|body| TransportResponse::body(200, body))
            .ok_or(TransportError::Network)
    }
}

fn openai_response(content: String) -> String {
    serde_json::json!({
        "id": "fixture-response",
        "model": "wire-model",
        "choices": [{
            "message": {"role": "assistant", "content": content},
            "finish_reason": "stop"
        }]
    })
    .to_string()
}

fn fragment(id: &str, content: &str) -> VersionedPromptFragment {
    VersionedPromptFragment {
        id: id.into(),
        version: 1,
        content: content.into(),
    }
}

fn resolved_fixture() -> (ResolvedPromptPack, RouteDecision) {
    resolved_fixture_for("logical-model", "route-model-audit", vec![])
}

#[test]
fn chat_and_responses_resolved_protocol_mismatches_fail_before_transport() {
    use steerbox::provider_adapter::OpenAiWireProtocol;
    for (wire, protocol) in [
        (OpenAiWireProtocol::Responses, "openai"),
        (OpenAiWireProtocol::ChatCompletions, "openai-responses"),
    ] {
        let (pack, _) =
            resolved_fixture_for_protocol("logical-model", "route-model-audit", vec![], protocol);
        let transport = FakeTransport::valid();
        let sends = transport.sends.clone();
        let adapter = ProviderModelAdapter::new(
            OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport)
                .with_wire_protocol(wire),
            None,
        );
        let error = adapter
            .complete_resolved_with_action(
                token_budget_request(&pack, "step-protocol-mismatch"),
                &pack,
            )
            .err()
            .unwrap();
        assert!(matches!(
            error.cause(),
            ModelAdapterError::ResolvedBindingMismatch {
                field: "endpoint_protocol"
            }
        ));
        assert!(sends.lock().unwrap().is_empty());
    }
}

fn resolved_fixture_for(
    model_id: &str,
    route_decision_id: &str,
    fallback_chain: Vec<String>,
) -> (ResolvedPromptPack, RouteDecision) {
    resolved_fixture_for_protocol(model_id, route_decision_id, fallback_chain, "openai")
}

fn resolved_fixture_for_protocol(
    model_id: &str,
    route_decision_id: &str,
    fallback_chain: Vec<String>,
    protocol: &str,
) -> (ResolvedPromptPack, RouteDecision) {
    resolved_fixture_with_boundary(model_id, route_decision_id, fallback_chain, protocol, "")
}

fn resolved_fixture_with_boundary(
    model_id: &str,
    route_decision_id: &str,
    fallback_chain: Vec<String>,
    protocol: &str,
    boundary: &str,
) -> (ResolvedPromptPack, RouteDecision) {
    let mut models = ModelRegistry::default();
    models
        .register_provider(ProviderProfile::new("fixture-provider", "Fixture", None).unwrap())
        .unwrap();
    models
        .register_endpoint(
            EndpointProfile::new("fixture-endpoint", "fixture-provider", BASE_URL, protocol)
                .unwrap(),
        )
        .unwrap();
    models
        .register_model(
            ModelProfile::new(
                model_id,
                "fixture-provider",
                "fixture-endpoint",
                "wire-model",
                vec![],
            )
            .unwrap(),
        )
        .unwrap();
    let mut prompts = PromptRegistry::default();
    prompts
        .register(PromptProfile::new("inspect", 1, "reviewer", "review", "TASK_BODY").unwrap())
        .unwrap();
    let mut route = RouteDecision {
        route_decision_id: route_decision_id.into(),
        task_id: "task-model-audit".into(),
        task_type: "review".into(),
        agent_role: "reviewer".into(),
        candidate_models: std::iter::once(model_id.to_owned())
            .chain(fallback_chain.iter().cloned())
            .collect(),
        selected_provider: "fixture-provider".into(),
        selected_model: model_id.into(),
        selected_endpoint: "fixture-endpoint".into(),
        selection_reason: "explicit fixture".into(),
        rejected_candidates: vec![],
        cost_estimate: None,
        latency_estimate_ms: None,
        risk_level: "low".into(),
        privacy_requirement: "local".into(),
        fallback_chain,
        prompt_profile_id: "inspect".into(),
        prompt_profile_version: "1".into(),
        approval_required: false,
        created_at: "2026-10-11T00:00:00Z".into(),
    };
    if boundary == "privacy" {
        route.privacy_requirement = "restricted".into();
    }
    if boundary == "risk" {
        route.risk_level = "medium".into();
    }
    if boundary == "task" {
        route.task_id = "another-task".into();
    }
    let pack = resolve_prompt(
        &models,
        &prompts,
        ResolvePromptInput {
            route: &route,
            base: &fragment(
                "base",
                if boundary == "prompt" {
                    "OTHER_BASE"
                } else {
                    "BASE"
                },
            ),
            provider: &ProviderPromptFragment {
                provider_id: "fixture-provider".into(),
                fragment: fragment("provider", "PROVIDER"),
            },
            model: &ModelPromptFragment {
                provider_id: "fixture-provider".into(),
                model_id: model_id.into(),
                fragment: fragment("model", "MODEL"),
            },
            role: &AgentRolePrompt {
                role: "reviewer".into(),
                fragment: fragment("role", "ROLE"),
            },
            task: &TaskPromptPack {
                prompt_id: "inspect".into(),
                version: 1,
                task_type: "review".into(),
            },
            skills: &[],
            policy_summary: &json!({"mode":if boundary == "policy" {"other"} else {"read_only"}}),
            tool_summary: &if boundary == "tool" {
                json!({"tools":["git_status"]})
            } else {
                json!({"tools":[]})
            },
            context_package: &json!({"fixture":boundary != "context"}),
            objective: if boundary == "objective" {
                "another objective"
            } else {
                "inspect the repository"
            },
            observation: if boundary == "observation" {
                "another observation"
            } else {
                "repository observed"
            },
            resolution_reason: "explicit fixture",
            created_at: "2026-10-11T00:00:00Z",
        },
    )
    .expect("resolved fixture builds");
    (pack, route)
}

struct TestDirectory {
    path: PathBuf,
}

impl TestDirectory {
    fn new() -> Self {
        for attempt in 0..128 {
            let path = std::env::temp_dir().join(format!(
                "steerbox-model-call-controller-audit-{}-{attempt}",
                std::process::id()
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Self { path },
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("test fixture directory creation failed: {error}"),
            }
        }
        panic!("could not allocate an isolated test fixture directory");
    }

    fn events(&self) -> PathBuf {
        self.path.join("events.jsonl")
    }

    fn model_calls(&self) -> PathBuf {
        self.path.join("model-calls.jsonl")
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn controller(directory: &TestDirectory) -> ReadOnlyLoopController {
    controller_with_allowed_tools(directory, vec![".".into()])
}

fn controller_with_allowed_tools(
    directory: &TestDirectory,
    allowed_tools: Vec<String>,
) -> ReadOnlyLoopController {
    controller_with_budget(
        directory,
        allowed_tools,
        LoopBudget::new(2, 0, 1, 1, 0, 1, 1, 1),
    )
}

fn effect_upgrade_config(automatic_upgrade: bool) -> steerbox::runtime_config::RuntimeConfig {
    let mut effect = json!({
        "selected_level": "fast",
        "mapping": {"fast": "low", "balanced": "medium", "strong": "high"},
    });
    if automatic_upgrade {
        effect["automatic_upgrade"] = json!(true);
        effect["maximum_level"] = json!("strong");
    }
    steerbox::runtime_config::RuntimeConfig::from_json_str(&json!({
        "schema_version": 1, "project_ref": "upgrade-fixture",
        "data_root": "/temp/steerbox/upgrade-fixture",
        "model_profiles": [{"model_id": "wire-model", "provider": "fixture-provider",
            "endpoint": BASE_URL, "endpoint_protocol": "openai-compatible-chat", "effect": effect}],
    }).to_string()).unwrap()
}

fn upgrade_controller(directory: &TestDirectory, budget: LoopBudget) -> ReadOnlyLoopController {
    upgrade_controller_with_models(directory, budget, vec![])
}

fn upgrade_controller_with_models(
    directory: &TestDirectory,
    budget: LoopBudget,
    allowed_models: Vec<String>,
) -> ReadOnlyLoopController {
    let mut goal = GoalContract::new(
        "goal-model-audit",
        "project-model-audit",
        "inspect the repository",
        vec![".".into()],
        Vec::new(),
        vec!["model_result_recorded".into()],
    );
    goal.allowed_models = allowed_models;
    ReadOnlyLoopController::start_with_task_run(
        EventLog::open(directory.events()).unwrap(),
        goal,
        "loop-model-audit",
        steerbox::domain::TaskRun::new("task-run-model-audit", "task-model-audit", budget).unwrap(),
    )
    .unwrap()
}

fn upgrade_request(pack: &ResolvedPromptPack) -> ModelRequest {
    ModelRequest {
        model_id: pack.model_id().into(),
        goal_id: "goal-model-audit".into(),
        loop_run_id: "loop-model-audit".into(),
        step_id: "step-upgrade".into(),
        objective: pack.objective().into(),
        observation: pack.observation().into(),
    }
}

fn primary_upgrade_candidate(
    config: &steerbox::runtime_config::RuntimeConfig,
    transport: FakeTransport,
) -> steerbox::runtime_config::EffectBoundResolvedCandidate {
    let (pack, route) = resolved_fixture_for("wire-model", "route-upgrade-primary", vec![]);
    config
        .build_effect_bound_candidate(
            "wire-model",
            steerbox::adaptive_routing::EffectLevel::Fast,
            transport,
            upgrade_request(&pack),
            pack,
            route,
        )
        .unwrap()
}

#[test]
fn resolved_effect_upgrade_is_off_by_default_and_accepted_quality_sends_once() {
    use steerbox::adaptive_routing::QualityObservation;
    for opt_in in [false, true] {
        let directory = TestDirectory::new();
        let config = effect_upgrade_config(opt_in);
        let transport = FakeTransport::valid();
        let sends = transport.sends.clone();
        let mut controller =
            upgrade_controller(&directory, LoopBudget::new(4, 0, 4, 4, 0, 4, 4, 4))
                .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());
        let mut evaluations = 0;
        let result = controller.run_resolved_upgrade_model_step(
            primary_upgrade_candidate(&config, transport),
            "step-upgrade",
            |_| {
                evaluations += 1;
                QualityObservation {
                    accepted: true,
                    ..QualityObservation::default()
                }
            },
            |_, _| panic!("opt-out or accepted quality cannot resolve a second candidate"),
        );
        assert!(result.is_ok());
        assert_eq!(evaluations, usize::from(opt_in));
        assert_eq!(sends.lock().unwrap().len(), 1);
        assert_eq!(controller.task_run().attempts.len(), 1);
    }
}

#[test]
fn resolved_effect_upgrade_rejects_non_whitelisted_host_observations() {
    use steerbox::adaptive_routing::QualityObservation;
    let baseline = QualityObservation {
        no_progress: true,
        ..QualityObservation::default()
    };
    for observation in [
        QualityObservation {
            security_boundary: true,
            ..baseline
        },
        QualityObservation {
            provider_timeout: true,
            ..baseline
        },
        QualityObservation {
            provider_unavailable: true,
            ..baseline
        },
        QualityObservation {
            structured_output_valid: Some(false),
            ..baseline
        },
        QualityObservation {
            tool_result_failed: true,
            ..baseline
        },
        QualityObservation {
            verification_failed: true,
            ..baseline
        },
        QualityObservation {
            verification_passed: true,
            ..baseline
        },
        QualityObservation {
            usage_budget_exceeded: true,
            ..baseline
        },
        QualityObservation {
            output_truncated: true,
            ..baseline
        },
        QualityObservation {
            latency_budget_exceeded: true,
            ..baseline
        },
    ] {
        let directory = TestDirectory::new();
        let config = effect_upgrade_config(true);
        let transport = FakeTransport::valid();
        let sends = transport.sends.clone();
        let mut controller =
            upgrade_controller(&directory, LoopBudget::new(4, 0, 4, 4, 0, 4, 4, 4))
                .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());
        let result = controller.run_resolved_upgrade_model_step(
            primary_upgrade_candidate(&config, transport),
            "step-upgrade",
            |_| observation,
            |_, _| panic!("forbidden observation cannot resolve another candidate"),
        );
        assert!(result.is_err());
        assert_eq!(sends.lock().unwrap().len(), 1);
        assert_eq!(controller.task_run().attempts.len(), 1);
        assert_eq!(controller.status(), steerbox::domain::LoopStatus::Failed);
    }
}

fn reserve_audit_id(directory: &TestDirectory, id: &str) {
    let mut event = steerbox::domain::EventEnvelope::new(
        "test",
        id,
        "test_id_reserved",
        "seed",
        "seed",
        json!({}),
    )
    .unwrap();
    event.loop_run_id = Some("loop-model-audit".into());
    EventLog::open(directory.events())
        .unwrap()
        .append(event)
        .unwrap();
}

#[test]
fn refusal_audit_upgrade_close_preserves_only_security_block_and_close_error() {
    use steerbox::adaptive_routing::QualityObservation;
    use steerbox::event_log::EventLogError;

    for security_boundary in [false, true] {
        let directory = TestDirectory::new();
        reserve_audit_id(&directory, "loop-model-audit:failed");
        let transport = FakeTransport::valid();
        let sends = transport.sends.clone();
        let mut controller =
            upgrade_controller(&directory, LoopBudget::new(4, 0, 4, 4, 0, 4, 4, 4))
                .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());
        let error = controller
            .run_resolved_upgrade_model_step(
                primary_upgrade_candidate(&effect_upgrade_config(true), transport),
                "step-upgrade",
                |_| QualityObservation {
                    security_boundary,
                    ..QualityObservation::default()
                },
                |_, _| panic!("blocked observation cannot upgrade"),
            )
            .unwrap_err();
        assert_eq!(sends.lock().unwrap().len(), 1);
        assert_eq!(controller.status(), steerbox::domain::LoopStatus::Failed);
        assert!(!error.to_string().contains("audit_seq"));
        let events = EventLog::open(directory.events())
            .unwrap()
            .read_all()
            .unwrap();
        let stop = events.last().unwrap();
        assert_eq!(stop.event_type, "model_adaptation_stopped");
        let close = if security_boundary {
            let LoopControllerError::StopConditionAuditFailed {
                original_error,
                audit_error,
            } = error
            else {
                panic!("lost security block: {error:?}");
            };
            assert!(matches!(
                *original_error,
                LoopControllerError::UpgradeSecurityBlocked {
                    audit_seq,
                    cause: ModelAdapterError::ResolvedBindingMismatch { field: "upgrade_observation" },
                } if Some(audit_seq) == stop.sequence_no
            ));
            *audit_error
        } else {
            error
        };
        assert!(matches!(
            close,
            LoopControllerError::EventLog(EventLogError::DuplicateId)
        ));
    }
}

#[test]
fn resolved_effect_upgrade_audits_non_upgradeable_quality_without_another_call() {
    use steerbox::adaptive_routing::QualityObservation;
    for (observation, expected_status, expected_signal, expected_reason) in [
        (
            QualityObservation {
                security_boundary: true,
                low_quality: true,
                ..QualityObservation::default()
            },
            "blocked",
            "security_boundary",
            "upgrade_observation_not_authorized",
        ),
        (
            QualityObservation {
                accepted: true,
                verification_passed: true,
                ..QualityObservation::default()
            },
            "failed",
            "insufficient_evidence",
            "upgrade_observation_not_authorized",
        ),
        (
            QualityObservation::default(),
            "failed",
            "insufficient_evidence",
            "quality_status_not_upgradeable",
        ),
    ] {
        let directory = TestDirectory::new();
        let config = effect_upgrade_config(true);
        let transport = FakeTransport::valid();
        let sends = transport.sends.clone();
        let mut controller =
            upgrade_controller(&directory, LoopBudget::new(4, 0, 4, 4, 0, 4, 4, 4))
                .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());

        let result = controller.run_resolved_upgrade_model_step(
            primary_upgrade_candidate(&config, transport),
            "step-upgrade",
            |_| observation,
            |_, _| panic!("non-upgradeable observations cannot resolve an upgrade"),
        );

        assert!(result.is_err());
        assert_eq!(sends.lock().unwrap().len(), 1);
        assert_eq!(controller.status(), steerbox::domain::LoopStatus::Failed);
        let events = EventLog::open(directory.events())
            .unwrap()
            .read_all()
            .unwrap();
        let quality_index = events
            .iter()
            .position(|event| {
                event.event_type == "model_quality_assessed"
                    && event.payload["evidence_kind"] == "host_quality"
            })
            .unwrap();
        let stopped_index = events
            .iter()
            .position(|event| event.event_type == "model_adaptation_stopped")
            .unwrap();
        let failed_index = events
            .iter()
            .position(|event| event.event_type == "loop_failed")
            .unwrap();
        assert!(quality_index < stopped_index && stopped_index < failed_index);
        assert_eq!(events[quality_index].payload["status"], expected_status);
        assert_eq!(events[quality_index].payload["signal"], expected_signal);
        assert!(events[quality_index].payload.get("measurements").is_none());
        assert_eq!(
            events
                .iter()
                .filter(|event| event.event_type == "model_adaptation_stopped")
                .count(),
            1
        );
        assert_eq!(
            events[stopped_index].payload,
            json!({
                "route_decision_id": "route-upgrade-primary",
                "step_id": "step-upgrade",
                "action": "stop",
                "reason": expected_reason,
                "status": expected_status,
                "signal": expected_signal,
            })
        );
    }
}

#[test]
fn resolved_effect_upgrade_does_not_evaluate_parser_provider_or_action_failure() {
    use steerbox::adaptive_routing::QualityObservation;
    for transport in [
        FakeTransport::with_decision_content("fixture-private-not-json".into()),
        FakeTransport::with_decision_content(r#"{"decision":"complete_loop","summary":" "}"#.into()),
        FakeTransport::with_decision_content(json!({"decision":"complete_loop","summary":"fixture",
            "action":{"schema_version":1,"action_id":"action-1","tool_id":"git_status",
            "parameters":{"path":"README.md"},"path_scope":{"root":"/workspace","allowed_paths":["README.md"]},
            "verification":{"verifier_tool_id":"verify","parameters":{"path":"README.md"}}}}).to_string()),
        FakeTransport::failing(),
    ] {
        let directory = TestDirectory::new();
        let config = effect_upgrade_config(true);
        let sends = transport.sends.clone();
        let mut controller = upgrade_controller(&directory,
            LoopBudget::new(4, 0, 4, 4, 0, 4, 4, 4))
            .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());
        let result = controller.run_resolved_upgrade_model_step(
            primary_upgrade_candidate(&config, transport), "step-upgrade",
            |_| -> QualityObservation { panic!("failed/actionful response must not reach evaluator") },
            |_, _| panic!("failed response cannot resolve another candidate"),
        );
        assert!(result.is_err());
        assert_eq!(sends.lock().unwrap().len(), 1);
        assert_eq!(controller.task_run().attempts.len(), 1);
    }
}

#[test]
fn resolved_effect_upgrade_requires_positive_host_acceptance_before_completion() {
    use steerbox::adaptive_routing::QualityObservation;
    use steerbox::domain::LoopStatus;
    for accepted in [false, true] {
        let directory = TestDirectory::new();
        let config = effect_upgrade_config(true);
        let transport = FakeTransport::with_decision_content(
            json!({"decision":"complete_loop","summary":"fixture complete"}).to_string(),
        );
        let sends = transport.sends.clone();
        let mut controller =
            upgrade_controller(&directory, LoopBudget::new(2, 0, 2, 2, 0, 2, 2, 2))
                .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());
        let result = controller.run_resolved_upgrade_model_step(
            primary_upgrade_candidate(&config, transport),
            "step-upgrade",
            |_| QualityObservation {
                accepted,
                ..QualityObservation::default()
            },
            |_, _| panic!("neither acceptance nor missing evidence may upgrade"),
        );
        assert_eq!(result.is_ok(), accepted);
        assert_eq!(
            controller.status(),
            if accepted {
                LoopStatus::Completed
            } else {
                LoopStatus::Failed
            }
        );
        assert_eq!(sends.lock().unwrap().len(), 1);
    }
}

#[test]
fn resolved_effect_upgrade_exhausted_budgets_stop_before_second_resolution() {
    use steerbox::adaptive_routing::QualityObservation;
    for (steps, calls, attempts, expected_budget_kind) in [
        (1, 2, 2, "Steps"),
        (2, 1, 2, "ModelCalls"),
        (2, 2, 1, "Attempts"),
    ] {
        let directory = TestDirectory::new();
        let config = effect_upgrade_config(true);
        let transport = FakeTransport::valid();
        let sends = transport.sends.clone();
        let mut controller = upgrade_controller(
            &directory,
            LoopBudget::new(steps, 0, calls, attempts, 0, 4, 4, 4),
        )
        .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());
        let result = controller.run_resolved_upgrade_model_step(
            primary_upgrade_candidate(&config, transport),
            "step-upgrade",
            |_| QualityObservation {
                low_quality: true,
                ..QualityObservation::default()
            },
            |_, _| panic!("exhausted budget cannot resolve a second candidate"),
        );
        assert!(matches!(
            result,
            Err(LoopControllerError::BudgetExhausted(_))
        ));
        assert_eq!(sends.lock().unwrap().len(), 1);
        assert_eq!(controller.budget().steps_used, 1);
        assert_eq!(controller.budget().model_calls_used, 1);
        assert_eq!(controller.budget().attempts_used, 1);

        let events = EventLog::open(directory.events())
            .unwrap()
            .read_all()
            .unwrap();
        let stopped: Vec<_> = events
            .iter()
            .filter(|event| event.event_type == "model_adaptation_stopped")
            .collect();
        assert_eq!(stopped.len(), 1);
        assert_eq!(
            stopped[0].payload["route_decision_id"],
            "route-upgrade-primary"
        );
        assert_eq!(stopped[0].payload["step_id"], "step-upgrade");
        assert_eq!(stopped[0].payload["action"], "stop");
        assert_eq!(stopped[0].payload["reason"], "budget_exhausted");
        assert_eq!(stopped[0].payload["budget_kind"], expected_budget_kind);
        assert_eq!(stopped[0].payload["signal"], "low_quality");
    }
}

#[test]
fn resolved_effect_upgrade_audits_quality_failure_after_upgrade() {
    use steerbox::adaptive_routing::QualityObservation;
    let directory = TestDirectory::new();
    let config = effect_upgrade_config(true);
    let transport = FakeTransport::valid();
    let sends = transport.sends.clone();
    let mut controller = upgrade_controller(&directory, LoopBudget::new(4, 0, 4, 4, 0, 4, 4, 4))
        .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());
    let mut evaluations = 0;

    let result = controller.run_resolved_upgrade_model_step(
        primary_upgrade_candidate(&config, transport.clone()),
        "step-upgrade",
        |_| {
            evaluations += 1;
            if evaluations == 1 {
                QualityObservation {
                    low_quality: true,
                    ..QualityObservation::default()
                }
            } else {
                QualityObservation::default()
            }
        },
        |child_route, level| {
            let (pack, route) =
                resolved_fixture_for("wire-model", &child_route.route_decision_id, vec![]);
            Ok(config
                .build_effect_bound_candidate(
                    "wire-model",
                    level,
                    transport.clone(),
                    upgrade_request(&pack),
                    pack,
                    route,
                )
                .unwrap())
        },
    );

    assert!(result.is_err());
    assert_eq!(sends.lock().unwrap().len(), 2);
    assert_eq!(controller.task_run().attempts.len(), 2);
    assert_eq!(controller.status(), steerbox::domain::LoopStatus::Failed);
    let events = EventLog::open(directory.events())
        .unwrap()
        .read_all()
        .unwrap();
    let stopped = events
        .iter()
        .find(|event| {
            event.event_type == "model_adaptation_stopped"
                && event.payload["reason"] == "upgrade_exhausted"
        })
        .unwrap();
    assert_eq!(
        stopped.payload,
        json!({
            "route_decision_id": "route-upgrade-primary:upgrade:1",
            "step_id": "step-upgrade:upgrade:1",
            "action": "stop",
            "reason": "upgrade_exhausted",
            "status": "failed",
            "signal": "insufficient_evidence",
        })
    );
}

#[test]
fn resolved_effect_upgrade_enforces_goal_model_allowlist_before_send() {
    let directory = TestDirectory::new();
    let config = effect_upgrade_config(true);
    let transport = FakeTransport::valid();
    let sends = transport.sends.clone();
    let mut controller = upgrade_controller_with_models(
        &directory,
        LoopBudget::new(4, 0, 4, 4, 0, 4, 4, 4),
        vec!["other-allowed-model".into()],
    )
    .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());
    let before = controller.budget().clone();
    assert!(controller
        .run_resolved_upgrade_model_step(
            primary_upgrade_candidate(&config, transport),
            "step-upgrade",
            |_| panic!("disallowed model cannot evaluate"),
            |_, _| panic!("disallowed model cannot resolve")
        )
        .is_err());
    assert!(sends.lock().unwrap().is_empty());
    assert_eq!(controller.budget(), &before);
}

#[test]
fn resolved_effect_upgrade_cannot_upgrade_twice_after_legacy_interleaving() {
    use steerbox::adaptive_routing::QualityObservation;
    let directory = TestDirectory::new();
    let config = effect_upgrade_config(true);
    let transport = FakeTransport::valid();
    let sends = transport.sends.clone();
    let mut controller = upgrade_controller(&directory, LoopBudget::new(6, 0, 6, 6, 0, 6, 6, 6))
        .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());
    let mut evaluations = 0;
    controller
        .run_resolved_upgrade_model_step(
            primary_upgrade_candidate(&config, transport.clone()),
            "step-upgrade",
            |_| {
                evaluations += 1;
                QualityObservation {
                    no_progress: evaluations == 1,
                    accepted: evaluations == 2,
                    ..QualityObservation::default()
                }
            },
            |child_route, level| {
                let (pack, route) =
                    resolved_fixture_for("wire-model", &child_route.route_decision_id, vec![]);
                Ok(config
                    .build_effect_bound_candidate(
                        "wire-model",
                        level,
                        transport.clone(),
                        upgrade_request(&pack),
                        pack,
                        route,
                    )
                    .unwrap())
            },
        )
        .unwrap();
    let (pack, route) = resolved_fixture_for("wire-model", "route-fixed-interleave", vec![]);
    // The ordinary API remains available, but it cannot reset TaskRun lineage.
    let adapter = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport.clone()),
        None,
    );
    controller
        .run_resolved_model_step(
            &adapter,
            upgrade_request(&pack),
            &pack,
            &route,
            "legacy-interleave",
        )
        .unwrap();
    assert_eq!(sends.lock().unwrap().len(), 3);
    assert!(controller
        .run_resolved_upgrade_model_step(
            primary_upgrade_candidate(&config, transport),
            "step-upgrade-again",
            |_| panic!("one upgrade per TaskRun"),
            |_, _| panic!("one upgrade per TaskRun")
        )
        .is_err());
    assert_eq!(sends.lock().unwrap().len(), 3);
    assert_eq!(controller.task_run().attempts.len(), 2);
}

#[test]
fn revised_goal_rejects_old_resolved_request_before_spending_budget() {
    let dir = TestDirectory::new();
    let mut controller = upgrade_controller(&dir, LoopBudget::new(4, 0, 4, 4, 1, 4, 4, 4))
        .with_model_call_store(ModelCallStore::open(dir.model_calls()).unwrap());
    controller
        .begin_plan_execution(steerbox::domain::PlanRevision::initial(
            "plan",
            "goal-model-audit",
            1,
        ))
        .unwrap();
    let (pack, route) = resolved_fixture();
    let request = upgrade_request(&pack);
    assert_eq!(request.objective, "inspect the repository");
    controller
        .revise_plan_objective(1, 1, "inspect only the README")
        .unwrap();
    controller
        .advance_plan_execution(steerbox::domain::PlanExecutionStage::Executing)
        .unwrap();
    let before = controller.budget().clone();
    let transport = FakeTransport::valid();
    let sends = transport.sends.clone();
    let adapter = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
        None,
    );
    assert!(matches!(
        controller.run_resolved_model_step(&adapter, request, &pack, &route, "step-upgrade"),
        Err(LoopControllerError::ModelAdapter(
            ModelAdapterError::ResolvedBindingMismatch { field: "plan_goal" }
        ))
    ));
    assert!(sends.lock().unwrap().is_empty());
    assert_eq!(controller.budget(), &before);
}

#[test]
fn resolved_effect_upgrade_rejects_controller_identity_before_send_and_budget() {
    use steerbox::adaptive_routing::EffectLevel;
    for boundary in ["task", "goal", "loop", "objective"] {
        let directory = TestDirectory::new();
        let config = effect_upgrade_config(true);
        let transport = FakeTransport::valid();
        let sends = transport.sends.clone();
        let (pack, route) = resolved_fixture_with_boundary(
            "wire-model",
            "route-primary",
            vec![],
            "openai",
            boundary,
        );
        let mut request = upgrade_request(&pack);
        if boundary == "goal" {
            request.goal_id = "other-goal".into();
        }
        if boundary == "loop" {
            request.loop_run_id = "other-loop".into();
        }
        let candidate = config
            .build_effect_bound_candidate(
                "wire-model",
                EffectLevel::Fast,
                transport,
                request,
                pack,
                route,
            )
            .unwrap();
        let mut controller =
            upgrade_controller(&directory, LoopBudget::new(4, 0, 4, 4, 0, 4, 4, 4))
                .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());
        let before = controller.budget().clone();
        assert!(controller
            .run_resolved_upgrade_model_step(
                candidate,
                "step-upgrade",
                |_| panic!("identity rejected before response"),
                |_, _| panic!("identity rejected before resolution")
            )
            .is_err());
        assert!(sends.lock().unwrap().is_empty(), "boundary: {boundary}");
        assert_eq!(controller.budget(), &before);
        assert!(controller.task_run().attempts[0]
            .route_decision_id
            .is_none());
    }
}

#[test]
fn resolved_effect_upgrade_rejects_each_child_boundary_before_second_send() {
    use steerbox::adaptive_routing::{EffectLevel, QualityObservation};
    for boundary in [
        "auth",
        "maximum",
        "mapping",
        "level",
        "privacy",
        "risk",
        "task",
        "prompt",
        "policy",
        "tool",
        "context",
        "objective",
        "observation",
    ] {
        let directory = TestDirectory::new();
        let config = effect_upgrade_config(true);
        let transport = FakeTransport::valid();
        let sends = transport.sends.clone();
        let mut child_config = config.clone();
        if boundary == "auth" {
            child_config.model_profiles[0].auth_ref = Some("env:SYNTHETIC_OTHER_REF".into());
        }
        if boundary == "maximum" {
            child_config.model_profiles[0]
                .effect
                .as_mut()
                .unwrap()
                .maximum_level = Some(EffectLevel::Balanced);
        }
        if boundary == "mapping" {
            use steerbox::provider_adapter::ReasoningEffort;
            let effect = child_config.model_profiles[0].effect.as_mut().unwrap();
            effect
                .mapping
                .insert(EffectLevel::Balanced, ReasoningEffort::High);
            effect
                .mapping
                .insert(EffectLevel::Strong, ReasoningEffort::XHigh);
        }
        let primary = primary_upgrade_candidate(&config, transport.clone());
        let mut controller =
            upgrade_controller(&directory, LoopBudget::new(4, 0, 4, 4, 0, 4, 4, 4))
                .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());
        let result = controller.run_resolved_upgrade_model_step(
            primary,
            "step-upgrade",
            |_| QualityObservation {
                low_quality: true,
                ..QualityObservation::default()
            },
            |child_route, level| {
                let (pack, route) = resolved_fixture_with_boundary(
                    "wire-model",
                    &child_route.route_decision_id,
                    vec![],
                    "openai",
                    boundary,
                );
                Ok(child_config
                    .build_effect_bound_candidate(
                        "wire-model",
                        if boundary == "level" {
                            EffectLevel::Fast
                        } else {
                            level
                        },
                        transport,
                        upgrade_request(&pack),
                        pack,
                        route,
                    )
                    .unwrap())
            },
        );
        assert!(result.is_err(), "boundary: {boundary}");
        assert_eq!(sends.lock().unwrap().len(), 1, "boundary: {boundary}");
        assert_eq!(controller.task_run().attempts.len(), 1);
        assert_eq!(controller.status(), steerbox::domain::LoopStatus::Failed);
    }
}

#[test]
fn resolved_effect_upgrade_preserves_strategy_approval_and_terminal_rejections() {
    use steerbox::domain::{LoopStatus, RiskLevel};
    use steerbox::task_features::{BlastRadius, ProfessionalDomain, TaskFeatures};
    for state in ["approval", "completed", "paused", "cancelled"] {
        let directory = TestDirectory::new();
        let config = effect_upgrade_config(true);
        let transport = FakeTransport::valid();
        let sends = transport.sends.clone();
        let budget = LoopBudget::new(4, 0, 4, 4, 0, 4, 4, 4);
        let mut controller = upgrade_controller(&directory, budget.clone())
            .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());
        let expected = match state {
            "approval" => {
                controller
                    .select_strategy(
                        TaskFeatures {
                            estimated_steps: 1,
                            uncertainty_level: 0.0,
                            interdependency_count: 0,
                            risk_level: RiskLevel::Low,
                            reversible: false,
                            blast_radius: BlastRadius::Local,
                            domain: ProfessionalDomain::SoftwareDevelopment,
                            requires_human_approval: false,
                            max_budget_multiplier: 4.0,
                        },
                        &budget,
                    )
                    .unwrap();
                LoopStatus::Running
            }
            "completed" => {
                controller.complete().unwrap();
                LoopStatus::Completed
            }
            _ => {
                use steerbox::user_command_inbox::{CommandKind, UserCommand, UserCommandInbox};
                let inbox = UserCommandInbox::open(directory.path.join("upgrade-commands.jsonl"));
                inbox
                    .submit(
                        UserCommand::new(
                            "state-command",
                            "fixture-user",
                            "project-model-audit",
                            "goal-model-audit",
                            "task-run-model-audit",
                            "loop-model-audit",
                            if state == "paused" {
                                CommandKind::Pause
                            } else {
                                CommandKind::Cancel
                            },
                            "fixture-correlation",
                            json!({}),
                        )
                        .unwrap(),
                    )
                    .unwrap();
                controller = controller.with_command_inbox(inbox);
                // The next invocation processes this safe-boundary command.
                if state == "paused" {
                    LoopStatus::Paused
                } else {
                    LoopStatus::Cancelled
                }
            }
        };
        let result = controller.run_resolved_upgrade_model_step(
            primary_upgrade_candidate(&config, transport),
            "step-upgrade",
            |_| panic!("blocked state cannot evaluate"),
            |_, _| panic!("blocked state cannot resolve"),
        );
        assert!(result.is_err(), "state: {state}");
        assert_eq!(controller.status(), expected, "state: {state}");
        assert!(sends.lock().unwrap().is_empty());
        let events = EventLog::open(directory.events())
            .unwrap()
            .read_all()
            .unwrap();
        assert!(!events.iter().any(|event| event.event_type == "loop_failed"));
    }
}

#[test]
fn resolved_effect_upgrade_request_human_never_evaluates_or_upgrades() {
    let directory = TestDirectory::new();
    let config = effect_upgrade_config(true);
    let transport = FakeTransport::with_decision_content(
        json!({"decision":"request_human","summary":"host review needed"}).to_string(),
    );
    let sends = transport.sends.clone();
    let mut controller = upgrade_controller(&directory, LoopBudget::new(4, 0, 4, 4, 0, 4, 4, 4))
        .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());
    assert_eq!(
        controller
            .run_resolved_upgrade_model_step(
                primary_upgrade_candidate(&config, transport),
                "step-upgrade",
                |_| panic!("request-human is not host quality"),
                |_, _| panic!("request-human cannot upgrade")
            )
            .unwrap(),
        ModelDecision::RequestHuman
    );
    assert_eq!(sends.lock().unwrap().len(), 1);
    assert_eq!(controller.task_run().attempts.len(), 1);
}

#[test]
fn resolved_effect_upgrade_child_request_human_stops_without_quality_or_completion() {
    use steerbox::adaptive_routing::{EffectLevel, QualityObservation};
    let directory = TestDirectory::new();
    let config = effect_upgrade_config(true);
    let transport = SequenceTransport::new(vec![
        openai_response(
            json!({"decision":"complete_loop","summary":"fixture incomplete"}).to_string(),
        ),
        openai_response(
            json!({"decision":"request_human","summary":"host review needed"}).to_string(),
        ),
    ]);
    let sends = transport.sends.clone();
    let (pack, route) = resolved_fixture_for("wire-model", "route-primary", vec![]);
    let primary = config
        .build_effect_bound_candidate(
            "wire-model",
            EffectLevel::Fast,
            transport.clone(),
            upgrade_request(&pack),
            pack,
            route,
        )
        .unwrap();
    let mut controller = upgrade_controller(&directory, LoopBudget::new(4, 0, 4, 4, 0, 4, 4, 4))
        .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());
    let mut evaluations = 0;
    let mut resolutions = 0;
    let result = controller
        .run_resolved_upgrade_model_step(
            primary,
            "step-upgrade",
            |response| {
                evaluations += 1;
                assert_eq!(response.summary, "fixture incomplete");
                QualityObservation {
                    low_quality: true,
                    ..QualityObservation::default()
                }
            },
            |child_route, level| {
                resolutions += 1;
                assert_eq!(level, EffectLevel::Balanced);
                let (pack, route) =
                    resolved_fixture_for("wire-model", &child_route.route_decision_id, vec![]);
                Ok(config
                    .build_effect_bound_candidate(
                        "wire-model",
                        level,
                        transport,
                        upgrade_request(&pack),
                        pack,
                        route,
                    )
                    .unwrap())
            },
        )
        .unwrap();
    assert_eq!(result, ModelDecision::RequestHuman);
    assert_eq!(sends.lock().unwrap().len(), 2);
    assert_eq!(evaluations, 1);
    assert_eq!(resolutions, 1);
    assert_eq!(controller.task_run().attempts.len(), 2);
    assert_ne!(controller.status(), steerbox::domain::LoopStatus::Completed);
    let events = EventLog::open(directory.events())
        .unwrap()
        .read_all()
        .unwrap();
    assert!(!events
        .iter()
        .any(|event| event.event_type == "loop_completed"));
}

#[test]
fn resolved_effect_upgrade_failure_closes_before_followup_send() {
    use steerbox::adaptive_routing::QualityObservation;
    struct FailCompleted;
    impl ProgressSink for FailCompleted {
        fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
            if event.subject == ProgressSubject::Model && event.status == ProgressStatus::Completed
            {
                return Err(std::io::Error::other("synthetic progress failure"));
            }
            Ok(())
        }
    }
    for audit_failure in [false, true] {
        let directory = TestDirectory::new();
        let config = effect_upgrade_config(true);
        let transport = FakeTransport::valid();
        let sends = transport.sends.clone();
        let mut controller =
            upgrade_controller(&directory, LoopBudget::new(4, 0, 4, 4, 0, 4, 4, 4))
                .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());
        if audit_failure {
            fs::create_dir(directory.model_calls()).unwrap();
        } else {
            controller = controller.with_progress_sink(FailCompleted);
        }
        assert!(controller
            .run_resolved_upgrade_model_step(
                primary_upgrade_candidate(&config, transport.clone()),
                "step-upgrade",
                |_| QualityObservation {
                    accepted: true,
                    ..QualityObservation::default()
                },
                |_, _| panic!("audit/progress failure cannot upgrade")
            )
            .is_err());
        assert_eq!(controller.status(), steerbox::domain::LoopStatus::Failed);
        let sent = sends.lock().unwrap().len();
        assert!(controller
            .run_resolved_upgrade_model_step(
                primary_upgrade_candidate(&config, transport),
                "step-after-failure",
                |_| panic!("failed controller cannot evaluate"),
                |_, _| panic!("failed controller cannot resolve")
            )
            .is_err());
        assert_eq!(sends.lock().unwrap().len(), sent);
    }
}

#[test]
fn resolved_effect_upgrade_route_and_host_audit_failures_close_before_retry() {
    use steerbox::adaptive_routing::QualityObservation;
    fn block_log(directory: &TestDirectory) {
        fs::rename(
            directory.events(),
            directory.path.join("saved-events.jsonl"),
        )
        .unwrap();
        fs::create_dir(directory.events()).unwrap();
    }
    for stage in ["primary_route", "child_route", "host_quality"] {
        let directory = TestDirectory::new();
        let config = effect_upgrade_config(true);
        let transport = FakeTransport::valid();
        let sends = transport.sends.clone();
        let mut controller =
            upgrade_controller(&directory, LoopBudget::new(4, 0, 4, 4, 0, 4, 4, 4))
                .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());
        if stage == "primary_route" {
            block_log(&directory);
        }
        assert!(controller
            .run_resolved_upgrade_model_step(
                primary_upgrade_candidate(&config, transport.clone()),
                "step-upgrade",
                |_| {
                    if stage == "host_quality" {
                        block_log(&directory);
                    }
                    QualityObservation {
                        no_progress: true,
                        ..QualityObservation::default()
                    }
                },
                |child_route, level| {
                    let (pack, route) =
                        resolved_fixture_for("wire-model", &child_route.route_decision_id, vec![]);
                    let child = config
                        .build_effect_bound_candidate(
                            "wire-model",
                            level,
                            transport.clone(),
                            upgrade_request(&pack),
                            pack,
                            route,
                        )
                        .unwrap();
                    block_log(&directory);
                    Ok(child)
                }
            )
            .is_err());
        assert_eq!(controller.status(), steerbox::domain::LoopStatus::Failed);
        let sent = sends.lock().unwrap().len();
        assert_eq!(sent, usize::from(stage != "primary_route"));
        assert!(controller
            .run_resolved_upgrade_model_step(
                primary_upgrade_candidate(&config, transport),
                "retry-blocked",
                |_| panic!("closed state cannot evaluate"),
                |_, _| panic!("closed state cannot resolve")
            )
            .is_err());
        assert_eq!(sends.lock().unwrap().len(), sent);
    }
}

#[test]
fn resolved_effect_upgrade_factory_rejects_profile_and_skipped_target() {
    use steerbox::adaptive_routing::EffectLevel;
    for boundary in ["provider", "endpoint", "model", "protocol", "skip"] {
        let mut config = effect_upgrade_config(true);
        if boundary == "provider" {
            config.model_profiles[0].provider = "other-provider".into();
        }
        if boundary == "endpoint" {
            config.model_profiles[0].endpoint = "https://other.example.test/v1".into();
        }
        if boundary == "model" {
            config.model_profiles[0].model_id = "other-model".into();
        }
        let transport = FakeTransport::valid();
        let sends = transport.sends.clone();
        let (pack, route) = resolved_fixture_for_protocol(
            "wire-model",
            "route-primary",
            vec![],
            if boundary == "protocol" {
                "anthropic-messages"
            } else {
                "openai"
            },
        );
        assert!(
            config
                .build_effect_bound_candidate(
                    "wire-model",
                    if boundary == "skip" {
                        EffectLevel::Strong
                    } else {
                        EffectLevel::Fast
                    },
                    transport,
                    upgrade_request(&pack),
                    pack,
                    route
                )
                .is_err(),
            "boundary: {boundary}"
        );
        assert!(sends.lock().unwrap().is_empty());
    }
}

#[test]
fn resolved_effect_upgrade_child_requires_acceptance_and_never_attempts_a_third_call() {
    use steerbox::adaptive_routing::{EffectLevel, QualityObservation};
    for child_quality in [
        "accepted",
        "low_quality",
        "no_progress",
        "empty",
        "provider_failure",
    ] {
        let directory = TestDirectory::new();
        let config = effect_upgrade_config(true);
        let transport = SequenceTransport::new(if child_quality == "provider_failure" {
            vec![openai_response(
                json!({"decision":"complete_loop","summary":"first"}).to_string(),
            )]
        } else {
            vec![
                openai_response(json!({"decision":"complete_loop","summary":"first"}).to_string()),
                openai_response(json!({"decision":"complete_loop","summary":"second"}).to_string()),
            ]
        });
        let sends = transport.sends.clone();
        let (pack, route) = resolved_fixture_for("wire-model", "route-primary", vec![]);
        let primary = config
            .build_effect_bound_candidate(
                "wire-model",
                EffectLevel::Fast,
                transport.clone(),
                upgrade_request(&pack),
                pack,
                route,
            )
            .unwrap();
        let mut controller =
            upgrade_controller(&directory, LoopBudget::new(4, 0, 4, 4, 0, 4, 4, 4))
                .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());
        let mut evaluations = 0;
        let result = controller.run_resolved_upgrade_model_step(
            primary,
            "step-upgrade",
            |_| {
                evaluations += 1;
                if evaluations == 1 || child_quality == "low_quality" {
                    QualityObservation {
                        low_quality: true,
                        ..QualityObservation::default()
                    }
                } else if child_quality == "no_progress" {
                    QualityObservation {
                        no_progress: true,
                        ..QualityObservation::default()
                    }
                } else {
                    QualityObservation {
                        accepted: child_quality == "accepted",
                        ..QualityObservation::default()
                    }
                }
            },
            |child_route, level| {
                let (pack, route) =
                    resolved_fixture_for("wire-model", &child_route.route_decision_id, vec![]);
                Ok(config
                    .build_effect_bound_candidate(
                        "wire-model",
                        level,
                        transport,
                        upgrade_request(&pack),
                        pack,
                        route,
                    )
                    .unwrap())
            },
        );
        assert_eq!(
            result.is_ok(),
            child_quality == "accepted",
            "quality: {child_quality}"
        );
        assert_eq!(
            evaluations,
            if child_quality == "provider_failure" {
                1
            } else {
                2
            }
        );
        assert_eq!(sends.lock().unwrap().len(), 2);
        assert_eq!(controller.task_run().attempts.len(), 2);
        assert_eq!(
            controller.status(),
            if child_quality == "accepted" {
                steerbox::domain::LoopStatus::Completed
            } else {
                steerbox::domain::LoopStatus::Failed
            }
        );
    }
}

#[test]
fn resolved_effect_upgrade_changes_wire_and_preserves_attempt_lineage_and_budget() {
    use steerbox::adaptive_routing::{EffectLevel, QualityObservation};
    let directory = TestDirectory::new();
    let config = effect_upgrade_config(true);
    let (pack, route) = resolved_fixture_for("wire-model", "route-upgrade-primary", vec![]);
    let transport = SequenceTransport::new(vec![
        openai_response(r#"{"decision":"complete_loop","summary":"fixture incomplete"}"#.into()),
        openai_response(r#"{"decision":"complete_loop","summary":"fixture done"}"#.into()),
    ]);
    let sends = transport.sends.clone();
    let primary = config
        .build_effect_bound_candidate(
            "wire-model",
            EffectLevel::Fast,
            transport.clone(),
            upgrade_request(&pack),
            pack,
            route,
        )
        .unwrap();
    let mut controller = upgrade_controller(&directory, LoopBudget::new(2, 0, 2, 2, 0, 2, 2, 2))
        .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());
    let mut evaluations = 0;
    let result = controller
        .run_resolved_upgrade_model_step(
            primary,
            "step-upgrade",
            |response| {
                evaluations += 1;
                if evaluations == 1 {
                    assert_eq!(response.summary, "fixture incomplete");
                    QualityObservation {
                        no_progress: true,
                        ..QualityObservation::default()
                    }
                } else {
                    assert_eq!(response.summary, "fixture done");
                    QualityObservation {
                        accepted: true,
                        ..QualityObservation::default()
                    }
                }
            },
            |child_route, level| {
                assert_eq!(level, EffectLevel::Balanced);
                let (pack, route) =
                    resolved_fixture_for("wire-model", &child_route.route_decision_id, vec![]);
                Ok(config
                    .build_effect_bound_candidate(
                        "wire-model",
                        level,
                        transport,
                        upgrade_request(&pack),
                        pack,
                        route,
                    )
                    .unwrap())
            },
        )
        .unwrap();
    assert_eq!(result, ModelDecision::CompleteLoop);
    assert_eq!(evaluations, 2);
    let bodies = sends.lock().unwrap();
    assert_eq!(bodies.len(), 2);
    assert_eq!(
        serde_json::from_str::<Value>(&bodies[0]).unwrap()["reasoning_effort"],
        "low"
    );
    assert_eq!(
        serde_json::from_str::<Value>(&bodies[1]).unwrap()["reasoning_effort"],
        "medium"
    );
    let attempts = &controller.task_run().attempts;
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[1].reason, steerbox::domain::AttemptReason::Upgrade);
    assert_eq!(
        attempts[1].parent_attempt_id.as_deref(),
        Some(attempts[0].attempt_id.as_str())
    );
    assert!(attempts[0].finished_at.is_some());
    assert!(!attempts[0].evidence_refs.is_empty());
    assert!(attempts[0]
        .evidence_refs
        .iter()
        .all(|reference| attempts[1].evidence_refs.contains(reference)));
    assert_eq!(controller.budget().steps_used, 2);
    assert_eq!(controller.budget().model_calls_used, 2);
    assert_eq!(controller.budget().attempts_used, 2);
    let records = ModelCallStore::open(directory.model_calls())
        .unwrap()
        .read_all()
        .unwrap();
    assert_eq!(records.len(), 2);
    assert_ne!(records[0].route_decision_id, records[1].route_decision_id);
    assert_ne!(
        records[0].resolved_prompt_pack_id,
        records[1].resolved_prompt_pack_id
    );
    assert_ne!(records[0].input_context_hash, records[1].input_context_hash);
    let events = EventLog::open(directory.events())
        .unwrap()
        .read_all()
        .unwrap();
    let routes: Vec<_> = events
        .iter()
        .filter(|event| event.event_type == "model_route_decided")
        .collect();
    assert_eq!(routes.len(), 2);
    for (index, attempt) in attempts.iter().enumerate() {
        assert_eq!(
            attempt.route_decision_id.as_ref(),
            Some(&records[index].route_decision_id)
        );
        assert_eq!(
            attempt.resolved_prompt_pack_id.as_ref(),
            Some(&records[index].resolved_prompt_pack_id)
        );
        assert_eq!(
            routes[index].payload["route_decision_id"],
            records[index].route_decision_id
        );
        assert_eq!(
            routes[index].attempt_id.as_deref(),
            Some(attempt.attempt_id.as_str())
        );
        assert!(attempt
            .evidence_refs
            .iter()
            .all(|reference| events.iter().any(|event| event.event_id == *reference)));
    }
    let query = steerbox::execution_query::ExecutionQuery::from_events(&events).unwrap();
    let page = query
        .events_page("loop-model-audit", 0, events.len())
        .unwrap();
    for event in page.events.iter().filter(|event| {
        matches!(
            event.event_type.as_str(),
            "model_quality_assessed" | "model_effect_upgraded"
        )
    }) {
        assert_eq!(
            event.surface,
            steerbox::execution_query::ExecutionEventSurface::Current
        );
    }
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type == "model_quality_assessed"
                && event.payload["evidence_kind"] == "host_quality")
            .count(),
        2
    );
}

#[test]
fn resolved_handoff_uses_derived_pack_and_redacts_tool_results() {
    let directory = TestDirectory::new();
    let workspace = tempfile::tempdir().expect("workspace creates");
    let (pack, route) = resolved_fixture();
    let original_pack_id = pack.metadata().prompt_pack_id.clone();
    let transport = FakeTransport::valid();
    let sends = transport.sends.clone();
    let adapter = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
        None,
    );
    let mut controller = controller_with_allowed_tools(
        &directory,
        vec!["git_status".into(), "markdown_link_check".into()],
    )
    .with_model_call_store(
        ModelCallStore::open(directory.model_calls()).expect("model call store opens"),
    );
    let registry = ToolRegistry::baseline().expect("baseline tools register");
    let gate = PolicyGate::new();
    let executor = ReadOnlyToolExecutor;
    let runtime = ModelActionRuntime::new(&registry, &gate, &executor, workspace.path());
    let action_output = ToolCallOutput {
        summary: "action completed".into(),
        result: json!({
            "api_key": "synthetic-action-secret",
            "safe": "action metadata"
        }),
    };
    let verification_output = ToolCallOutput {
        summary: "verification completed".into(),
        result: json!({
            "password": "synthetic-verification-secret",
            "safe": "verification metadata"
        }),
    };

    controller
        .run_resolved_model_step_with_tool_results(
            &adapter,
            ModelRequest {
                model_id: pack.model_id().into(),
                goal_id: "goal-model-audit".into(),
                loop_run_id: "loop-model-audit".into(),
                step_id: "step-before-handoff".into(),
                objective: pack.objective().into(),
                observation: pack.observation().into(),
            },
            &pack,
            &route,
            &runtime,
            "action-1",
            "git_status",
            &action_output,
            &verification_output,
            "step-after-handoff",
        )
        .expect("resolved handoff step succeeds");

    assert_eq!(pack.metadata().prompt_pack_id, original_pack_id);
    let request_body = sends
        .lock()
        .expect("send capture lock")
        .first()
        .cloned()
        .expect("one provider request");
    assert!(request_body.contains("action metadata"));
    assert!(request_body.contains("verification metadata"));
    for secret in [
        "synthetic-action-secret",
        "synthetic-action-token",
        "synthetic-verification-secret",
        "synthetic-verification-password",
    ] {
        assert!(!request_body.contains(secret), "secret leaked: {secret}");
    }
}

#[test]
fn resolved_handoff_rejects_oversized_tool_result_before_provider_call() {
    let directory = TestDirectory::new();
    let workspace = tempfile::tempdir().expect("workspace creates");
    let (pack, route) = resolved_fixture();
    let transport = FakeTransport::valid();
    let sends = transport.sends.clone();
    let adapter = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
        None,
    );
    let mut controller = controller_with_allowed_tools(
        &directory,
        vec!["git_status".into(), "markdown_link_check".into()],
    )
    .with_model_call_store(
        ModelCallStore::open(directory.model_calls()).expect("model call store opens"),
    );
    let registry = ToolRegistry::baseline().expect("baseline tools register");
    let gate = PolicyGate::new();
    let executor = ReadOnlyToolExecutor;
    let runtime = ModelActionRuntime::new(&registry, &gate, &executor, workspace.path());
    let action_output = ToolCallOutput {
        summary: "x".repeat(steerbox::redaction::DEFAULT_MAX_INPUT_BYTES + 1),
        result: json!({"safe": "action"}),
    };
    let verification_output = ToolCallOutput {
        summary: "verification".into(),
        result: json!({"safe": "verification"}),
    };

    assert!(matches!(
        controller.run_resolved_model_step_with_tool_results(
            &adapter,
            ModelRequest {
                model_id: pack.model_id().into(),
                goal_id: "goal-model-audit".into(),
                loop_run_id: "loop-model-audit".into(),
                step_id: "step-before-handoff-limit".into(),
                objective: pack.objective().into(),
                observation: pack.observation().into(),
            },
            &pack,
            &route,
            &runtime,
            "action-oversized",
            "git_status",
            &action_output,
            &verification_output,
            "step-after-handoff-limit",
        ),
        Err(LoopControllerError::ModelToolContextRedaction(_))
    ));
    assert!(sends.lock().expect("send capture lock").is_empty());
}

#[test]
fn resolved_model_loop_runs_only_after_verified_action_and_stops_on_completion() {
    let directory = TestDirectory::new();
    let (pack, route) = resolved_fixture();
    let workspace = std::env::current_dir().expect("workspace exists");
    let action = json!({
        "schema_version": 1,
        "action_id": "action-resolved-loop",
        "tool_id": "git_status",
        "parameters": {"scope": "workspace"},
        "path_scope": {
            "root": workspace.display().to_string(),
            "allowed_paths": ["README.md"]
        },
        "verification": {
            "verifier_tool_id": "markdown_link_check",
            "parameters": {"path": "README.md"}
        }
    });
    let first = json!({
        "decision": "continue_observation",
        "summary": "fixture action observed",
        "action": action
    })
    .to_string();
    let second = json!({
        "decision": "complete_loop",
        "summary": "fixture loop completed"
    })
    .to_string();
    let transport = SequenceTransport::new(vec![openai_response(first), openai_response(second)]);
    let sends = transport.sends.clone();
    let adapter = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
        None,
    );
    let mut controller = controller_with_budget(
        &directory,
        vec!["git_status".into(), "markdown_link_check".into()],
        LoopBudget::new(3, 4, 3, 1, 0, 3, 2, 1),
    )
    .with_model_call_store(
        ModelCallStore::open(directory.model_calls()).expect("model call store opens"),
    );
    let registry = ToolRegistry::baseline().expect("baseline tools register");
    let gate = PolicyGate::new();
    let executor = ReadOnlyToolExecutor;
    let runtime = ModelActionRuntime::new(&registry, &gate, &executor, &workspace);

    let outcome = controller
        .run_resolved_model_loop(
            &adapter,
            ModelRequest {
                model_id: pack.model_id().into(),
                goal_id: "goal-model-audit".into(),
                loop_run_id: "loop-model-audit".into(),
                step_id: "step-resolved-loop".into(),
                objective: pack.objective().into(),
                observation: pack.observation().into(),
            },
            &pack,
            &route,
            &runtime,
            3,
        )
        .expect("bounded resolved loop succeeds");

    assert_eq!(
        outcome.decision,
        steerbox::model_adapter::ModelDecision::CompleteLoop
    );
    assert_eq!(
        outcome.stop_reason,
        ResolvedModelLoopStopReason::CompleteLoop
    );
    assert_eq!(outcome.iterations, 2);
    assert_eq!(sends.lock().expect("sequence send capture lock").len(), 2);
    assert_eq!(
        controller.task_run().attempts[0].verification_status,
        "passed"
    );
    let records = ModelCallStore::open(directory.model_calls())
        .expect("model call store reopens")
        .read_all()
        .expect("model call records read");
    assert_eq!(records.len(), 2);
    assert_ne!(
        records[0].resolved_prompt_pack_id,
        records[1].resolved_prompt_pack_id
    );
    let events = EventLog::open(directory.events())
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    let stopped = events
        .iter()
        .find(|event| event.event_type == "resolved_loop_stopped")
        .expect("resolved loop stop event exists");
    assert_eq!(stopped.payload["reason"], "complete_loop");
    assert!(!events
        .iter()
        .any(|event| event.event_type == "human_intervention_required"));
}

#[test]
fn hash_verifier_mismatch_stops_before_second_send_and_records_failed_quality() {
    check_rejected_hash_verification(&format!("sha256:{}", "0".repeat(64)), true);
}

#[test]
fn malformed_hash_stops_before_verifier_execution_without_a_failed_check() {
    check_rejected_hash_verification("not-a-hash", false);
}

fn check_rejected_hash_verification(expected_hash: &str, verifier_ran: bool) {
    let directory = TestDirectory::new();
    let workspace = tempfile::tempdir().unwrap();
    fs::write(workspace.path().join("sample.txt"), "fixture contents").unwrap();
    let (pack, route) = resolved_fixture();
    let first = json!({
        "decision": "continue_observation", "summary": "inspect file",
        "action": {
            "schema_version": 1, "action_id": "inspect-sample",
            "tool_id": "read_file", "parameters": {"path":"sample.txt"},
            "path_scope": {"root":workspace.path(), "allowed_paths":["sample.txt"]},
            "verification": {
                "verifier_tool_id": "file_write_verification",
                "parameters": {"path":"sample.txt", "expected_sha256":expected_hash}
            }
        }
    });
    let transport = SequenceTransport::new(vec![
        openai_response(first.to_string()),
        openai_response(json!({"decision":"complete_loop", "summary":"done"}).to_string()),
    ]);
    let sends = transport.sends.clone();
    let adapter = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
        None,
    );
    let mut controller = controller_with_budget(
        &directory,
        vec!["read_file".into(), "file_write_verification".into()],
        LoopBudget::new(3, 4, 3, 1, 0, 3, 2, 1),
    )
    .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());
    let registry = ToolRegistry::baseline().unwrap();
    let gate = PolicyGate::new();
    let runtime =
        ModelActionRuntime::new(&registry, &gate, &ReadOnlyToolExecutor, workspace.path());
    let result = controller.run_resolved_model_loop(
        &adapter,
        token_budget_request(&pack, "step-hash"),
        &pack,
        &route,
        &runtime,
        3,
    );
    assert_eq!(sends.lock().unwrap().len(), 1);
    let (tools, status, error, signal) = if verifier_ran {
        assert!(matches!(
            result,
            Err(LoopControllerError::ReadOnlyVerificationFailed)
        ));
        (2, "failed", "verification_failed", "verification_failed")
    } else {
        assert!(matches!(result, Err(LoopControllerError::ToolExecution(_))));
        (1, "not_run", "tool_execution", "tool_result_failed")
    };
    let records = ModelCallStore::open(directory.model_calls())
        .unwrap()
        .read_all()
        .unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].tool_call_count, tools);
    assert_eq!(records[0].verification_status, status);
    assert_eq!(records[0].error_class.as_deref(), Some(error));
    let events = EventLog::open(directory.events())
        .unwrap()
        .read_all()
        .unwrap();
    assert!(events
        .iter()
        .any(|event| event.event_type == "model_quality_assessed"
            && event.payload["signal"] == signal));
    assert!(!events
        .iter()
        .any(|event| event.event_type == "model_action_verified"));
}

#[test]
fn resolved_model_loop_reports_request_human_stop_without_spinning() {
    let directory = TestDirectory::new();
    let workspace = std::env::current_dir().expect("workspace exists");
    let (pack, route) = resolved_fixture();
    let transport = FakeTransport::with_decision_content(
        json!({"decision":"request_human","summary":"fixture needs review"}).to_string(),
    );
    let sends = transport.sends.clone();
    let adapter = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
        None,
    );
    let mut controller = controller_with_allowed_tools(
        &directory,
        vec!["git_status".into(), "markdown_link_check".into()],
    )
    .with_model_call_store(
        ModelCallStore::open(directory.model_calls()).expect("model call store opens"),
    );
    let registry = ToolRegistry::baseline().expect("baseline tools register");
    let gate = PolicyGate::new();
    let executor = ReadOnlyToolExecutor;
    let runtime = ModelActionRuntime::new(&registry, &gate, &executor, &workspace);
    let outcome = controller
        .run_resolved_model_loop(
            &adapter,
            ModelRequest {
                model_id: pack.model_id().into(),
                goal_id: "goal-model-audit".into(),
                loop_run_id: "loop-model-audit".into(),
                step_id: "step-request-human".into(),
                objective: pack.objective().into(),
                observation: pack.observation().into(),
            },
            &pack,
            &route,
            &runtime,
            3,
        )
        .expect("request human is a normal bounded stop");

    assert_eq!(
        outcome.stop_reason,
        ResolvedModelLoopStopReason::RequestHuman
    );
    assert_eq!(controller.status(), steerbox::domain::LoopStatus::Running);
    assert_eq!(sends.lock().expect("send capture lock").len(), 1);
    let events = EventLog::open(directory.events())
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    let unique = |kind: &str| {
        let mut matching = events.iter().filter(|event| event.event_type == kind);
        let event = matching.next().unwrap_or_else(|| panic!("missing {kind}"));
        assert!(matching.next().is_none(), "duplicate {kind}");
        event
    };
    let call = unique("model_call_completed");
    let human = unique("human_intervention_required");
    let step = unique("step_completed");
    assert!(call.sequence_no < human.sequence_no);
    assert!(human.sequence_no < step.sequence_no);
    let task = controller.task_run();
    let attempt = task.current_attempt_id.as_ref().expect("active attempt");
    for event in [call, human, step] {
        assert_eq!(event.loop_run_id.as_deref(), Some("loop-model-audit"));
        assert_eq!(event.task_run_id.as_ref(), Some(&task.task_run_id));
        assert_eq!(event.attempt_id.as_ref(), Some(attempt));
    }
    let call_id = call.payload["model_call_id"]
        .as_str()
        .expect("completed model call has an id");
    assert!(!call_id.is_empty());
    assert_eq!(step.payload["model_call_id"], call_id);
    assert_eq!(
        human.payload,
        json!({"reason":"model_requested_human","model_call_id":call_id})
    );
    let stops: Vec<_> = events
        .iter()
        .filter(|event| event.event_type == "loop_stop_condition")
        .collect();
    assert_eq!(stops.len(), 1);
    assert_eq!(stops[0].payload["condition"], "human_required");
    assert!(step.sequence_no < stops[0].sequence_no);
    let stopped = events.last().unwrap();
    assert_eq!(stopped.event_type, "resolved_loop_stopped");
    assert_eq!(stopped.payload["reason"], "request_human");
    assert!(stops[0].sequence_no < stopped.sequence_no);
}

#[test]
fn resolved_request_human_notification_overflow_preserves_usage_and_blocks_resend() {
    use steerbox::event_log::EventLogError;
    use steerbox::reported_token_budget::ReportedTokenBudgetError;

    let (pack, route) = resolved_fixture();
    let registry = ToolRegistry::baseline().unwrap();
    let gate = PolicyGate::new();
    let workspace = std::env::current_dir().unwrap();
    let runtime = ModelActionRuntime::new(&registry, &gate, &ReadOnlyToolExecutor, &workspace);
    let run = |offset: Option<u64>| {
        let directory = TestDirectory::new();
        if let Some(offset) = offset {
            let mut seed = steerbox::domain::EventEnvelope::new(
                "fixture",
                "seed",
                "fixture_seed",
                "seed",
                "seed",
                json!({}),
            )
            .unwrap();
            seed.sequence_no = Some(u64::MAX - offset);
            fs::write(directory.events(), format!("{}\n", json!(seed))).unwrap();
        }
        let mut controller = controller_with_allowed_tools(&directory, vec!["git_status".into()])
            .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());
        controller.enable_reported_token_budget(100).unwrap();
        // Reopening after MAX would itself fail while computing the next sequence.
        let reader = EventLog::open(directory.events()).unwrap();
        let mut transport = FakeTransport::with_decision_content(
            json!({"decision":"request_human","summary":"fixture needs review"}).to_string(),
        );
        let response = transport.result.as_mut().unwrap();
        let mut body: Value = serde_json::from_str(&response.body).unwrap();
        body["usage"] = json!({"prompt_tokens":3,"completion_tokens":2,"total_tokens":5});
        response.body = body.to_string();
        let sends = transport.sends.clone();
        let adapter = ProviderModelAdapter::new(
            OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
            None,
        );
        let result = controller.run_resolved_model_loop(
            &adapter,
            token_budget_request(&pack, "step-request-human"),
            &pack,
            &route,
            &runtime,
            3,
        );
        assert_eq!(sends.lock().unwrap().len(), 1);
        let events = reader.read_all().unwrap();
        let human = events
            .iter()
            .find(|event| event.event_type == "human_intervention_required")
            .expect("notification was persisted even if append reported overflow");
        if offset.is_none() {
            assert_eq!(
                result.unwrap().stop_reason,
                ResolvedModelLoopStopReason::RequestHuman
            );
            return human.sequence_no.unwrap();
        }

        assert!(matches!(
            result,
            Err(LoopControllerError::EventLog(
                EventLogError::SequenceOverflow
            ))
        ));
        assert_eq!(human.sequence_no, Some(u64::MAX));
        assert_eq!(events.last().unwrap().sequence_no, human.sequence_no);
        assert_eq!(controller.status(), steerbox::domain::LoopStatus::Running);
        assert!(!events.iter().any(|event| {
            event.event_type.starts_with("tool_call_")
                || matches!(
                    event.event_type.as_str(),
                    "step_completed"
                        | "loop_completed"
                        | "loop_stop_condition"
                        | "resolved_loop_stopped"
                )
        }));
        let calls = ModelCallStore::open(directory.model_calls()).unwrap();
        let records = calls.read_all().unwrap();
        assert_eq!(records.len(), 1);
        assert!(calls.read_failures().unwrap().is_empty());
        assert_eq!(human.payload["model_call_id"], records[0].model_call_id);
        let budget = controller.task_run().reported_token_budget().unwrap();
        assert_eq!(budget.records().len(), 1);
        assert_eq!(
            budget.records()[0].model_call_id(),
            records[0].model_call_id
        );
        assert_eq!(budget.known_total_tokens(), 5);
        assert!(matches!(
            controller.run_resolved_model_step(
                &adapter,
                token_budget_request(&pack, "next"),
                &pack,
                &route,
                "next"
            ),
            Err(LoopControllerError::ReportedTokenBudget(
                ReportedTokenBudgetError::AuditFailure
            ))
        ));
        assert_eq!(sends.lock().unwrap().len(), 1);
        human.sequence_no.unwrap()
    };
    let notification_offset = run(None);
    run(Some(notification_offset));
}

#[test]
fn resolved_model_loop_reports_no_action_stop_without_spinning() {
    let directory = TestDirectory::new();
    let workspace = std::env::current_dir().expect("workspace exists");
    let (pack, route) = resolved_fixture();
    let progress = Arc::new(Mutex::new(Vec::new()));
    let transport = FakeTransport::with_decision_content(
        json!({"decision":"continue_observation","summary":"fixture awaits evidence"}).to_string(),
    );
    let sends = transport.sends.clone();
    let adapter = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
        None,
    );
    let mut controller = controller_with_allowed_tools(
        &directory,
        vec!["git_status".into(), "markdown_link_check".into()],
    )
    .with_progress_sink(RecordingProgressSink(progress.clone()))
    .with_model_call_store(
        ModelCallStore::open(directory.model_calls()).expect("model call store opens"),
    );
    let registry = ToolRegistry::baseline().expect("baseline tools register");
    let gate = PolicyGate::new();
    let executor = ReadOnlyToolExecutor;
    let runtime = ModelActionRuntime::new(&registry, &gate, &executor, &workspace);
    let outcome = controller
        .run_resolved_model_loop(
            &adapter,
            ModelRequest {
                model_id: pack.model_id().into(),
                goal_id: "goal-model-audit".into(),
                loop_run_id: "loop-model-audit".into(),
                step_id: "step-no-action".into(),
                objective: pack.objective().into(),
                observation: pack.observation().into(),
            },
            &pack,
            &route,
            &runtime,
            3,
        )
        .expect("no action is a normal bounded stop");

    assert_eq!(
        outcome.stop_reason,
        ResolvedModelLoopStopReason::ContinueObservationWithoutAction
    );
    assert_eq!(controller.status(), steerbox::domain::LoopStatus::Running);
    assert_eq!(sends.lock().expect("send capture lock").len(), 1);
    let events = EventLog::open(directory.events())
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    assert!(!events
        .iter()
        .any(|event| event.event_type == "human_intervention_required"));
    assert!(events.iter().any(|event| {
        event.event_type == "resolved_loop_stopped"
            && event.payload["reason"] == "continue_observation_without_action"
    }));
    let progress_events = progress.lock().expect("progress capture lock");
    assert!(progress_events.iter().any(|event| {
        event.subject == ProgressSubject::Loop
            && event.subject_id == "loop-model-audit"
            && event.status == ProgressStatus::Progress
            && event.summary.as_deref() == Some("bounded resolved loop stopped: no verified action")
    }));
}

#[test]
fn resolved_model_loop_records_budget_stop_before_returning_error() {
    let directory = TestDirectory::new();
    let (pack, route) = resolved_fixture();
    let workspace = std::env::current_dir().expect("workspace exists");
    let action = json!({
        "schema_version": 1,
        "action_id": "action-budget-stop",
        "tool_id": "git_status",
        "parameters": {"scope": "workspace"},
        "path_scope": {
            "root": workspace.display().to_string(),
            "allowed_paths": ["README.md"]
        },
        "verification": {
            "verifier_tool_id": "markdown_link_check",
            "parameters": {"path": "README.md"}
        }
    });
    let transport = SequenceTransport::new(vec![openai_response(
        json!({
            "decision": "continue_observation",
            "summary": "fixture action observed",
            "action": action
        })
        .to_string(),
    )]);
    let sends = transport.sends.clone();
    let adapter = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
        None,
    );
    let mut controller = controller_with_budget(
        &directory,
        vec!["git_status".into(), "markdown_link_check".into()],
        LoopBudget::new(2, 4, 2, 1, 0, 3, 2, 1),
    )
    .with_model_call_store(
        ModelCallStore::open(directory.model_calls()).expect("model call store opens"),
    );
    let registry = ToolRegistry::baseline().expect("baseline tools register");
    let gate = PolicyGate::new();
    let executor = ReadOnlyToolExecutor;
    let runtime = ModelActionRuntime::new(&registry, &gate, &executor, &workspace);
    assert!(matches!(
        controller.run_resolved_model_loop(
            &adapter,
            ModelRequest {
                model_id: pack.model_id().into(),
                goal_id: "goal-model-audit".into(),
                loop_run_id: "loop-model-audit".into(),
                step_id: "step-budget-stop".into(),
                objective: pack.objective().into(),
                observation: pack.observation().into(),
            },
            &pack,
            &route,
            &runtime,
            1,
        ),
        Err(LoopControllerError::BudgetExhausted(BudgetKind::Steps))
    ));
    assert_eq!(sends.lock().expect("send capture lock").len(), 1);
    let events = EventLog::open(directory.events())
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    assert!(events.iter().any(|event| {
        event.event_type == "resolved_loop_stopped"
            && event.payload["reason"] == "budget_exhausted"
            && event.payload["iterations"] == 1
    }));
    let stopped = events
        .iter()
        .find(|event| event.event_type == "resolved_loop_stopped")
        .expect("budget stop event exists");
    assert_eq!(stopped.payload["last_step_id"], "step-budget-stop");
    let calls = ModelCallStore::open(directory.model_calls())
        .expect("model call store reopens")
        .read_all()
        .expect("model calls read");
    assert_eq!(calls.len(), 1);
    assert_eq!(
        stopped.payload["last_prompt_pack_id"],
        calls[0].resolved_prompt_pack_id
    );
    assert!(events.iter().any(|event| {
        event.event_type == "loop_stop_condition"
            && event.payload["condition"] == "budget_exhausted"
            && event.payload["budget_kind"] == "Steps"
    }));
}

#[test]
fn resolved_handoff_rejects_unsafe_identifier_before_provider_call() {
    let directory = TestDirectory::new();
    let workspace = tempfile::tempdir().expect("workspace creates");
    let (pack, route) = resolved_fixture();
    let transport = FakeTransport::valid();
    let sends = transport.sends.clone();
    let adapter = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
        None,
    );
    let mut controller = controller_with_allowed_tools(
        &directory,
        vec!["git_status".into(), "markdown_link_check".into()],
    )
    .with_model_call_store(
        ModelCallStore::open(directory.model_calls()).expect("model call store opens"),
    );
    let registry = ToolRegistry::baseline().expect("baseline tools register");
    let gate = PolicyGate::new();
    let executor = ReadOnlyToolExecutor;
    let runtime = ModelActionRuntime::new(&registry, &gate, &executor, workspace.path());
    let output = ToolCallOutput {
        summary: "safe".into(),
        result: json!({"safe": true}),
    };
    assert!(matches!(
        controller.run_resolved_model_step_with_tool_results(
            &adapter,
            ModelRequest {
                model_id: pack.model_id().into(),
                goal_id: "goal-model-audit".into(),
                loop_run_id: "loop-model-audit".into(),
                step_id: "step-unsafe-id".into(),
                objective: pack.objective().into(),
                observation: pack.observation().into(),
            },
            &pack,
            &route,
            &runtime,
            "token=synthetic-secret",
            "git_status",
            &output,
            &output,
            "step-unsafe-id-next",
        ),
        Err(LoopControllerError::ModelToolContextIdentifierInvalid { .. })
    ));
    assert!(sends.lock().expect("send capture lock").is_empty());
}

#[test]
fn resolved_model_loop_rejects_request_lineage_before_provider_call() {
    let directory = TestDirectory::new();
    let workspace = std::env::current_dir().expect("workspace exists");
    let (pack, route) = resolved_fixture();
    let transport = FakeTransport::valid();
    let sends = transport.sends.clone();
    let adapter = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
        None,
    );
    let mut controller = controller_with_allowed_tools(
        &directory,
        vec!["git_status".into(), "markdown_link_check".into()],
    )
    .with_model_call_store(
        ModelCallStore::open(directory.model_calls()).expect("model call store opens"),
    );
    let registry = ToolRegistry::baseline().expect("baseline tools register");
    let gate = PolicyGate::new();
    let executor = ReadOnlyToolExecutor;
    let runtime = ModelActionRuntime::new(&registry, &gate, &executor, &workspace);

    let error = controller
        .run_resolved_model_loop(
            &adapter,
            ModelRequest {
                model_id: pack.model_id().into(),
                goal_id: "wrong-goal".into(),
                loop_run_id: "loop-model-audit".into(),
                step_id: "step-lineage-mismatch".into(),
                objective: pack.objective().into(),
                observation: pack.observation().into(),
            },
            &pack,
            &route,
            &runtime,
            1,
        )
        .expect_err("lineage mismatch must fail before provider call");

    assert!(matches!(
        error,
        LoopControllerError::ModelAdapter(
            steerbox::model_adapter::ModelAdapterError::ResolvedBindingMismatch {
                field: "goal_id"
            }
        )
    ));
    assert!(sends.lock().expect("send capture lock").is_empty());
}

#[test]
fn resolved_model_loop_zero_iterations_fails_closed_before_provider_call() {
    let directory = TestDirectory::new();
    let workspace = std::env::current_dir().expect("workspace exists");
    let (pack, route) = resolved_fixture();
    let transport = FakeTransport::valid();
    let sends = transport.sends.clone();
    let adapter = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
        None,
    );
    let mut controller = controller_with_allowed_tools(
        &directory,
        vec!["git_status".into(), "markdown_link_check".into()],
    )
    .with_model_call_store(
        ModelCallStore::open(directory.model_calls()).expect("model call store opens"),
    );
    let registry = ToolRegistry::baseline().expect("baseline tools register");
    let gate = PolicyGate::new();
    let executor = ReadOnlyToolExecutor;
    let runtime = ModelActionRuntime::new(&registry, &gate, &executor, &workspace);

    assert!(matches!(
        controller.run_resolved_model_loop(
            &adapter,
            ModelRequest {
                model_id: pack.model_id().into(),
                goal_id: "goal-model-audit".into(),
                loop_run_id: "loop-model-audit".into(),
                step_id: "step-zero-iterations".into(),
                objective: pack.objective().into(),
                observation: pack.observation().into(),
            },
            &pack,
            &route,
            &runtime,
            0,
        ),
        Err(LoopControllerError::BudgetExhausted(BudgetKind::Steps))
    ));
    assert!(sends.lock().expect("send capture lock").is_empty());
    let events = EventLog::open(directory.events())
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    let stopped = events
        .iter()
        .find(|event| event.event_type == "resolved_loop_stopped")
        .expect("zero-iteration stop event exists");
    assert_eq!(stopped.payload["reason"], "budget_exhausted");
    assert_eq!(stopped.payload["iterations"], 0);
    assert_eq!(stopped.payload["last_step_id"], "step-zero-iterations");
    assert!(events.iter().any(|event| {
        event.event_type == "loop_stop_condition"
            && event.payload["condition"] == "budget_exhausted"
            && event.payload["budget_kind"] == "Steps"
    }));
}

#[test]
fn stop_audit_failure_display_reports_safe_stop_and_audit_categories() {
    let cases = [
        (LoopControllerError::Paused, "loop is paused"),
        (LoopControllerError::Terminal, "loop is already terminal"),
        (
            LoopControllerError::StrategyApprovalRequired {
                strategy_event_id: "fixture-strategy-id\nforged diagnostic".into(),
            },
            "execution strategy requires human approval",
        ),
        (
            LoopControllerError::BudgetExhausted(BudgetKind::ModelCalls),
            "loop budget exhausted: ModelCalls",
        ),
    ];

    for (original_error, stop_summary) in cases {
        let error = LoopControllerError::StopConditionAuditFailed {
            original_error: Box::new(original_error),
            audit_error: Box::new(
                steerbox::event_log::EventLogError::Io(std::io::Error::other(
                    "fixture audit detail\r\n\x1b[31mforged diagnostic",
                ))
                .into(),
            ),
        };
        assert_eq!(
            error.to_string(),
            format!("loop stop audit failed: stop={stop_summary}; audit=loop event log failed")
        );
    }
}

#[test]
fn stop_audit_failure_display_keeps_nested_payloads_out_of_provider_errors() {
    let nested = LoopControllerError::StopConditionAuditFailed {
        original_error: Box::new(LoopControllerError::WorkspaceToolExecution(
            "fixture tool output\nforged diagnostic".into(),
        )),
        audit_error: Box::new(
            steerbox::domain::EventEnvelopeError::SensitivePayload {
                field: "fixture field\r\n\x1b[31mforged diagnostic".into(),
            }
            .into(),
        ),
    };
    assert_eq!(
        nested.to_string(),
        "loop stop audit failed: stop=loop controller error; audit=loop event rejected"
    );

    let error = LoopControllerError::StopConditionAuditFailed {
        original_error: Box::new(LoopControllerError::Paused),
        audit_error: Box::new(nested),
    };
    let expected = "loop stop audit failed: stop=loop is paused; audit=loop stop audit failed";
    assert_eq!(error.to_string(), expected);
    assert_eq!(
        steerbox::provider_runner::ProviderRunError::from(error).to_string(),
        expected
    );
}

#[test]
fn zero_iteration_stop_audit_failure_keeps_original_budget_diagnostic() {
    let directory = TestDirectory::new();
    let (pack, route) = resolved_fixture();
    let workspace = std::env::current_dir().unwrap();
    let transport = FakeTransport::valid();
    let sends = transport.sends.clone();
    let adapter = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
        None,
    );
    let mut controller = controller_with_allowed_tools(&directory, vec![]);
    let mut audit_probe = EventLog::open(directory.events()).unwrap();
    // EventLog stores a path, not a persistent writer; append reopens that path.
    // Verify the failure on an already-open EventLog before checking controller behavior.
    fs::rename(
        directory.events(),
        directory.path.join("saved-events.jsonl"),
    )
    .unwrap();
    fs::create_dir(directory.events()).unwrap();
    let probe_event = steerbox::domain::EventEnvelope::new(
        "fixture",
        "probe",
        "fixture_probe",
        "probe",
        "probe",
        json!({}),
    )
    .unwrap();
    assert!(matches!(
        audit_probe.append(probe_event),
        Err(steerbox::event_log::EventLogError::Io(_))
    ));
    let registry = ToolRegistry::baseline().unwrap();
    let gate = PolicyGate::new();
    let executor = ReadOnlyToolExecutor;
    let runtime = ModelActionRuntime::new(&registry, &gate, &executor, &workspace);
    let error = controller
        .run_resolved_model_loop(
            &adapter,
            token_budget_request(&pack, "zero-stop-audit-fault"),
            &pack,
            &route,
            &runtime,
            0,
        )
        .expect_err("verified EventLog fault must reject the stop audit");
    assert!(sends.lock().unwrap().is_empty());
    match error {
        LoopControllerError::StopConditionAuditFailed {
            original_error,
            audit_error,
        } => {
            assert!(matches!(
                *original_error,
                LoopControllerError::BudgetExhausted(BudgetKind::Steps)
            ));
            assert!(matches!(*audit_error, LoopControllerError::EventLog(_)));
        }
        other => panic!("both typed errors must be retained: {other:?}"),
    }
}

#[test]
fn paused_stop_audit_failure_keeps_original_pause_diagnostic() {
    use steerbox::user_command_inbox::{CommandKind, UserCommand, UserCommandInbox};

    let directory = TestDirectory::new();
    let inbox = UserCommandInbox::open(directory.path.join("commands.jsonl"));
    inbox
        .submit(
            UserCommand::new(
                "pause-stop-audit-fault",
                "fixture-user",
                "project-model-audit",
                "goal-model-audit",
                "task-run-model-audit",
                "loop-model-audit",
                CommandKind::Pause,
                "fixture-correlation",
                json!({}),
            )
            .unwrap(),
        )
        .unwrap();
    let mut controller = controller_with_allowed_tools(&directory, vec![])
        .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap())
        .with_command_inbox(inbox);
    assert!(matches!(
        controller.run_observation("apply-pause", "unused"),
        Err(LoopControllerError::Paused)
    ));

    fs::rename(
        directory.events(),
        directory.path.join("saved-events.jsonl"),
    )
    .unwrap();
    fs::create_dir(directory.events()).unwrap();

    let (pack, route) = resolved_fixture();
    let transport = FakeTransport::valid();
    let sends = transport.sends.clone();
    let adapter = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
        None,
    );
    let registry = ToolRegistry::baseline().unwrap();
    let gate = PolicyGate::new();
    let executor = ReadOnlyToolExecutor;
    let workspace = std::env::current_dir().unwrap();
    let runtime = ModelActionRuntime::new(&registry, &gate, &executor, &workspace);
    let error = controller
        .run_resolved_model_loop(
            &adapter,
            token_budget_request(&pack, "paused-stop-audit-fault"),
            &pack,
            &route,
            &runtime,
            1,
        )
        .unwrap_err();
    assert!(matches!(
        error,
        LoopControllerError::StopConditionAuditFailed { original_error, audit_error }
            if matches!(*original_error, LoopControllerError::Paused)
                && matches!(*audit_error, LoopControllerError::EventLog(steerbox::event_log::EventLogError::Io(_)))
    ));
    assert!(sends.lock().unwrap().is_empty());
    assert_eq!(controller.status(), steerbox::domain::LoopStatus::Paused);
}

#[test]
fn resolved_model_loop_reports_safe_stop_progress_without_model_content() {
    let directory = TestDirectory::new();
    let workspace = std::env::current_dir().expect("workspace exists");
    let (pack, route) = resolved_fixture();
    let transport = FakeTransport::with_decision_content(
        json!({"decision":"request_human","summary":"do not expose this"}).to_string(),
    );
    let adapter = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
        None,
    );
    let progress = Arc::new(Mutex::new(Vec::new()));
    let mut controller = controller_with_allowed_tools(
        &directory,
        vec!["git_status".into(), "markdown_link_check".into()],
    )
    .with_progress_sink(RecordingProgressSink(progress.clone()))
    .with_model_call_store(
        ModelCallStore::open(directory.model_calls()).expect("model call store opens"),
    );
    let registry = ToolRegistry::baseline().expect("baseline tools register");
    let gate = PolicyGate::new();
    let executor = ReadOnlyToolExecutor;
    let runtime = ModelActionRuntime::new(&registry, &gate, &executor, &workspace);

    controller
        .run_resolved_model_loop(
            &adapter,
            ModelRequest {
                model_id: pack.model_id().into(),
                goal_id: "goal-model-audit".into(),
                loop_run_id: "loop-model-audit".into(),
                step_id: "step-progress-stop".into(),
                objective: pack.objective().into(),
                observation: pack.observation().into(),
            },
            &pack,
            &route,
            &runtime,
            1,
        )
        .expect("request-human stop is a successful bounded invocation");

    let events = progress.lock().expect("progress capture lock").clone();
    let stop = events
        .iter()
        .find(|event| {
            event.subject == ProgressSubject::Loop
                && event.subject_id == "loop-model-audit"
                && event.status == ProgressStatus::Progress
        })
        .expect("safe stop progress is observable");
    assert_eq!(
        stop.summary.as_deref(),
        Some("bounded resolved loop stopped: request human")
    );
    assert!(!stop
        .summary
        .as_deref()
        .unwrap_or_default()
        .contains("do not expose this"));
}

fn controller_with_budget(
    directory: &TestDirectory,
    allowed_tools: Vec<String>,
    budget: LoopBudget,
) -> ReadOnlyLoopController {
    let goal = GoalContract::new(
        "goal-model-audit",
        "project-model-audit",
        "inspect the repository",
        allowed_tools,
        Vec::new(),
        vec!["model_result_recorded".into()],
    );
    ReadOnlyLoopController::start(
        EventLog::open(directory.events()).expect("event log opens"),
        goal,
        "loop-model-audit",
        "task-run-model-audit",
        budget,
    )
    .expect("controller starts")
}

fn repeat_controller(directory: &TestDirectory) -> ReadOnlyLoopController {
    let goal = GoalContract::new(
        "goal-model-audit",
        "project-model-audit",
        "inspect the repository",
        vec![".".into()],
        Vec::new(),
        vec!["model_result_recorded".into()],
    );
    ReadOnlyLoopController::start(
        EventLog::open(directory.events()).expect("event log opens"),
        goal,
        "loop-model-audit-repeat",
        "task-run-model-audit-repeat",
        LoopBudget::new(2, 0, 2, 1, 0, 1, 2, 1),
    )
    .expect("controller starts")
}

fn seed_repair_claim(directory: &TestDirectory, root: &str, repair_claim: Value) {
    let mut claim = steerbox::domain::EventEnvelope::new(
        "task_run",
        format!("{root}:repair-claim:1"),
        "attempt_started",
        root,
        root,
        json!({"repair_claim":repair_claim}),
    )
    .unwrap();
    claim.project_id = Some("project-model-audit".into());
    claim.task_run_id = Some(root.into());
    claim.attempt_id = Some(format!("{root}:attempt:2"));
    EventLog::open(directory.events())
        .unwrap()
        .append(claim)
        .unwrap();
}

#[test]
fn orphan_repair_dispatch_blocks_ordinary_start_before_logging() {
    use steerbox::domain::TaskRun;

    let directory = TestDirectory::new();
    let log = EventLog::open(directory.events()).unwrap();
    let before = fs::read(directory.events()).unwrap();
    let ordinary = TaskRun::new(
        "task-run-model-audit",
        "task-model-audit",
        LoopBudget::new(2, 0, 1, 1, 0, 1, 1, 1),
    )
    .unwrap();
    let mut snapshot = serde_json::to_value(&ordinary).unwrap();
    snapshot["repair_dispatch"] = json!({
        "sequence": 7,
        "review_sha256": format!("sha256:{}", "a".repeat(64)),
        "profile_sha256": format!("sha256:{}", "b".repeat(64)),
        "input_hash": format!("sha256:{}", "c".repeat(64)),
        "protocol": "openai-compatible-chat",
    });
    let orphan: TaskRun = serde_json::from_value(snapshot).unwrap();
    assert!(orphan.repair_claim().is_none());
    assert!(orphan.repair_dispatch().is_some());
    let goal = GoalContract::new(
        "goal-model-audit",
        "project-model-audit",
        "inspect the repository",
        vec![".".into()],
        Vec::new(),
        vec!["model_result_recorded".into()],
    );
    let start = |log, run| {
        ReadOnlyLoopController::start_with_task_run(log, goal.clone(), "loop-model-audit", run)
    };
    assert!(matches!(
        start(log, orphan),
        Err(LoopControllerError::RunIdentityConflict)
    ));
    assert_eq!(fs::read(directory.events()).unwrap(), before);
    start(EventLog::open(directory.events()).unwrap(), ordinary).unwrap();
}

#[test]
fn repair_claim_without_call_id_blocks_observation_before_start_history() {
    let directory = TestDirectory::new();
    let root = format!("p13-{}", "a".repeat(64));
    seed_repair_claim(&directory, &root, json!({}));
    let before = fs::read(directory.events()).unwrap();
    let progress = Arc::new(Mutex::new(Vec::new()));
    let result = ReadOnlyLoopController::run_recorded_observation(
        EventLog::open(directory.events()).unwrap(),
        GoalContract::new(
            "goal-model-audit",
            "project-model-audit",
            "inspect the repository",
            vec![".".into()],
            Vec::new(),
            vec!["observation_recorded".into()],
        ),
        format!("{root}-repair"),
        "other-task".into(),
        "step-1".into(),
        "fixture observation".into(),
        RecordingProgressSink(progress.clone()),
    );
    assert!(matches!(
        result,
        Err(LoopControllerError::RunIdentityConflict)
    ));
    assert!(progress.lock().unwrap().is_empty());
    assert_eq!(fs::read(directory.events()).unwrap(), before);
}

#[test]
fn repair_claim_blocks_other_task_using_root_as_loop_before_start_history() {
    let directory = TestDirectory::new();
    let root = format!("p13-{}", "a".repeat(64));
    seed_repair_claim(
        &directory,
        &root,
        json!({"model_call_id":format!("call-{root}-repair-step-1")}),
    );
    let before = fs::read(directory.events()).unwrap();
    let result = ReadOnlyLoopController::start(
        EventLog::open(directory.events()).unwrap(),
        GoalContract::new(
            "goal-model-audit",
            "project-model-audit",
            "inspect the repository",
            vec![".".into()],
            Vec::new(),
            vec!["model_result_recorded".into()],
        ),
        &root,
        "other-task",
        LoopBudget::new(2, 0, 1, 1, 0, 1, 1, 1),
    );
    assert!(matches!(
        result,
        Err(LoopControllerError::RunIdentityConflict)
    ));
    assert_eq!(fs::read(directory.events()).unwrap(), before);
}

#[test]
fn repair_claim_blocks_reserved_loop_and_aliased_model_step_before_send() {
    let directory = TestDirectory::new();
    let root = format!("p13-{}", "a".repeat(64));
    seed_repair_claim(
        &directory,
        &root,
        json!({"model_call_id":format!("call-{root}-repair-step-1")}),
    );

    let (pack, route) = resolved_fixture();
    let transport = FakeTransport::valid();
    let sends = transport.sends.clone();
    let adapter = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
        None,
    );
    let store = ModelCallStore::open(directory.model_calls()).unwrap();
    let [success, failure, _, _] = store.storage_paths();
    let assert_unchanged = |before: &[u8]| {
        assert!(sends.lock().unwrap().is_empty());
        assert_eq!(fs::read(directory.events()).unwrap(), before);
        assert!(!success.try_exists().unwrap());
        assert!(!failure.try_exists().unwrap());
    };
    let start = |loop_id: &str| {
        ReadOnlyLoopController::start(
            EventLog::open(directory.events()).unwrap(),
            GoalContract::new(
                "goal-model-audit",
                "project-model-audit",
                pack.objective(),
                vec![".".into()],
                Vec::new(),
                vec!["model_result_recorded".into()],
            ),
            loop_id,
            &route.task_id,
            LoopBudget::new(2, 0, 1, 1, 0, 1, 1, 1),
        )
    };
    let before = fs::read(directory.events()).unwrap();
    assert!(matches!(
        start(&format!("{root}-repair")),
        Err(LoopControllerError::RunIdentityConflict)
    ));
    assert_unchanged(&before);

    // Only the combined loop and step IDs collide with the reserved call here.
    let alias = format!("{root}-repair-step");
    let mut controller = start(&alias).unwrap().with_model_call_store(store);
    let before = fs::read(directory.events()).unwrap();
    let budget = controller.budget().clone();
    let step = "1";
    let mut request = token_budget_request(&pack, step);
    request.loop_run_id = alias;
    assert!(matches!(
        controller.run_resolved_model_step(&adapter, request, &pack, &route, step),
        Err(LoopControllerError::RunIdentityConflict)
    ));
    assert_eq!(controller.budget(), &budget);
    assert_unchanged(&before);
}

#[test]
fn successful_model_step_persists_complete_audit_identity_and_actual_output_reference() {
    let directory = TestDirectory::new();
    let (pack, route) = resolved_fixture();
    let transport = FakeTransport::valid();
    let mut controller = controller(&directory).with_model_call_store(
        ModelCallStore::open(directory.model_calls()).expect("model call store opens"),
    );
    let adapter = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
        None,
    );
    controller
        .run_resolved_model_step(
            &adapter,
            ModelRequest {
                model_id: pack.model_id().into(),
                goal_id: "goal-model-audit".into(),
                loop_run_id: "loop-model-audit".into(),
                step_id: "step-audit-success".into(),
                objective: pack.objective().into(),
                observation: pack.observation().into(),
            },
            &pack,
            &route,
            "step-audit-success",
        )
        .expect("model step succeeds");

    let events = EventLog::open(directory.events())
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    let completed = events
        .iter()
        .find(|event| event.event_type == "model_call_completed")
        .expect("completed model event exists");
    let quality = events
        .iter()
        .find(|event| event.event_type == "model_quality_assessed")
        .expect("quality assessment event exists");
    assert_eq!(quality.payload["status"], json!("acceptable"));
    assert_eq!(quality.payload["signal"], json!("accepted"));
    assert!(!quality.payload.to_string().contains("fixture response"));
    for field in [
        "model_call_id",
        "provider_id",
        "endpoint_id",
        "model_id",
        "route_decision_id",
        "resolved_prompt_pack_id",
        "input_context_hash",
        "output_artifact_ref",
    ] {
        assert!(
            completed.payload.get(field).is_some(),
            "completed audit event must contain {field}"
        );
    }

    let records = ModelCallStore::open(directory.model_calls())
        .expect("model call store opens")
        .read_all()
        .expect("model call records read");
    assert_eq!(records.len(), 1, "successful model calls must be persisted");
    let record = &records[0];
    assert!(record.latency_ms.is_some());
    assert_eq!(record.model_id, "logical-model");
    assert_eq!(record.task_run_id, "task-run-model-audit");
    assert!(record.model_call_id.starts_with("call-"));
    assert!(!record.provider_id.trim().is_empty());
    assert!(!record.endpoint_id.trim().is_empty());
    assert!(!record.route_decision_id.trim().is_empty());
    assert!(!record.resolved_prompt_pack_id.trim().is_empty());
    assert!(record.input_context_hash.starts_with("sha256:"));
    assert!(record.output_artifact_ref.starts_with("trace://"));
    assert_eq!(record.verification_status, "not_run");
}

#[test]
fn provider_failure_persists_only_failure_contract_and_keeps_success_log_empty() {
    let directory = TestDirectory::new();
    let (pack, route) = resolved_fixture();
    let mut controller = controller(&directory).with_model_call_store(
        ModelCallStore::open(directory.model_calls()).expect("model call store opens"),
    );
    let adapter = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, FakeTransport::failing()),
        None,
    );

    let error = controller
        .run_resolved_model_step(
            &adapter,
            ModelRequest {
                model_id: pack.model_id().into(),
                goal_id: "goal-model-audit".into(),
                loop_run_id: "loop-model-audit".into(),
                step_id: "step-audit-provider-failure".into(),
                objective: pack.objective().into(),
                observation: pack.observation().into(),
            },
            &pack,
            &route,
            "step-audit-provider-failure",
        )
        .expect_err("provider failure must fail the model step");
    assert!(matches!(error, LoopControllerError::ModelAdapter(_)));

    let store = ModelCallStore::open(directory.model_calls()).expect("model call store reopens");
    assert!(store.read_all().expect("success records read").is_empty());
    let failures = store.read_failures().expect("failure records read");
    assert_eq!(failures.len(), 1);
    let failure = &failures[0];
    assert_eq!(failure.failure_stage, "provider_invocation");
    assert_eq!(failure.failure_class, "transport");
    assert!(failure.input_context_hash.is_none());
    assert!(failure.output_artifact_ref.is_none());
    assert!(failure.finish_reason.is_none());
    assert!(failure.input_tokens.is_none());
    assert!(failure.output_tokens.is_none());
    assert!(failure.estimated_cost.is_none());
    let events = EventLog::open(directory.events())
        .unwrap()
        .read_all()
        .unwrap();
    assert_first_failure_measurements(&events, failure, None);

    let failure_json = fs::read_to_string(directory.model_calls().with_extension("failures.jsonl"))
        .expect("failure JSONL reads");
    assert!(!failure_json.contains("network"));
    assert!(!failure_json.contains("error"));
}

fn assert_first_failure_measurements(
    events: &[steerbox::domain::EventEnvelope],
    failure: &steerbox::model_contracts::ModelCallFailureRecord,
    output_truncated: Option<bool>,
) {
    let quality = events
        .iter()
        .find(|event| event.event_type == "model_quality_assessed")
        .expect("resolved failure quality event");
    assert_eq!(quality.payload["evidence_kind"], "provider_failure");
    let (status, signal) = match failure.failure_class.as_str() {
        "transport" => ("retryable", "provider_unavailable"),
        _ => ("failed", "insufficient_evidence"),
    };
    assert_eq!(quality.payload["status"], status);
    assert_eq!(quality.payload["signal"], signal);
    let measurements = &quality.payload["measurements"];
    let latency_ms = measurements["latency_ms"]
        .as_u64()
        .expect("failure latency");
    assert_eq!(
        measurements,
        &json!({
            "model_call_id": failure.model_call_id,
            "latency_ms": latency_ms,
            "input_tokens": failure.input_tokens,
            "output_tokens": failure.output_tokens,
            "cache_read_tokens": failure.cache_read_tokens,
            "cache_write_tokens": failure.cache_write_tokens,
            "reported_total_tokens": failure.reported_total_tokens,
            "reasoning_tokens": failure.reasoning_tokens,
            "no_progress_steps": 1,
            "same_action_repetitions": 1,
            "output_truncated": output_truncated
        })
    );
}

fn assert_resolved_chat_parse_failure_usage(choices: Value) {
    let directory = TestDirectory::new();
    let (pack, route) = resolved_fixture();
    let transport = FakeTransport {
        result: Ok(TransportResponse::body(
            200,
            json!({
                "id": "fixture-response", "model": "wire-model",
                "choices": choices,
                "usage": {
                    "prompt_tokens": 11, "completion_tokens": 3, "total_tokens": 17,
                    "prompt_tokens_details": {"cached_tokens": 5}
                }
            })
            .to_string(),
        )),
        sends: Arc::new(Mutex::new(Vec::new())),
    };
    let sends = transport.sends.clone();
    let adapter = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
        None,
    );
    let mut controller = controller(&directory)
        .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());
    let error = controller
        .run_resolved_model_step(
            &adapter,
            token_budget_request(&pack, "parse-failure"),
            &pack,
            &route,
            "parse-failure",
        )
        .expect_err("malformed Chat response must fail the step");
    assert!(matches!(
        error,
        LoopControllerError::ModelAdapter(ModelAdapterError::Provider {
            class: steerbox::provider_adapter::ProviderErrorClass::ResponseParse
        })
    ));
    assert_eq!(sends.lock().unwrap().len(), 1);
    assert_eq!(controller.budget().tool_calls_used, 0);
    let events = EventLog::open(directory.events())
        .unwrap()
        .read_all()
        .unwrap();
    assert!(events
        .iter()
        .all(|e| e.event_type != "model_action_started"));

    let store = ModelCallStore::open(directory.model_calls()).unwrap();
    assert!(store.read_all().unwrap().is_empty());
    let failures = store.read_failures().unwrap();
    assert_eq!(failures.len(), 1);
    let failure = &failures[0];
    assert_eq!(failure.failure_stage, "provider_invocation");
    assert_eq!(failure.failure_class, "response_parse");
    // The reported total deliberately differs from the sum of the components.
    assert_eq!(
        (
            failure.input_tokens,
            failure.output_tokens,
            failure.reported_total_tokens,
            failure.cache_read_tokens,
            failure.cache_write_tokens,
        ),
        (Some(11), Some(3), Some(17), Some(5), None)
    );
    assert_first_failure_measurements(&events, failure, None);
}

#[test]
fn resolved_chat_parse_failure_preserves_usage_with_empty_choices() {
    assert_resolved_chat_parse_failure_usage(json!([]));
}

#[test]
fn resolved_chat_parse_failure_preserves_usage_without_message_content() {
    assert_resolved_chat_parse_failure_usage(json!([
        {"message": {"role": "assistant"}, "finish_reason": "stop"}
    ]));
}

#[test]
fn parsed_wire_failure_keeps_exact_input_hash_and_known_usage() {
    use sha2::{Digest, Sha256};

    let directory = TestDirectory::new();
    let (pack, route) = resolved_fixture();
    let transport = FakeTransport {
        result: Ok(TransportResponse::body(200, json!({
            "id": "fixture-response-body-id",
            "model": "fixture-response-body-model",
            "choices": [{"message": {"content": "fixture-response-body-not-json"}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 17, "completion_tokens": 0, "total_tokens": 17},
        }).to_string())),
        sends: Arc::new(Mutex::new(Vec::new())),
    };
    let sends = Arc::clone(&transport.sends);
    let adapter = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
        None,
    );
    let mut controller = controller(&directory)
        .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());
    let result = controller.run_resolved_model_step(
        &adapter,
        ModelRequest {
            model_id: pack.model_id().into(),
            goal_id: "goal-model-audit".into(),
            loop_run_id: "loop-model-audit".into(),
            step_id: "step-wire-failure".into(),
            objective: pack.objective().into(),
            observation: pack.observation().into(),
        },
        &pack,
        &route,
        "step-wire-failure",
    );
    assert!(result.is_err());
    let bodies = sends.lock().unwrap();
    assert_eq!(bodies.len(), 1);
    let exact_hash = format!("sha256:{:x}", Sha256::digest(bodies[0].as_bytes()));
    let store = ModelCallStore::open(directory.model_calls()).unwrap();
    let failures = store.read_failures().unwrap();
    assert_eq!(failures.len(), 1);
    assert_eq!(
        failures[0].input_context_hash.as_deref(),
        Some(exact_hash.as_str())
    );
    assert_eq!(failures[0].input_tokens, Some(17));
    assert_eq!(failures[0].output_tokens, Some(0));
    assert_eq!(failures[0].finish_reason.as_deref(), Some("stop"));
    assert!(failures[0].estimated_cost.is_none());
    assert!(failures[0].output_artifact_ref.is_none());
    assert!(store.read_all().unwrap().is_empty());
    assert_eq!(controller.budget().model_calls_used, 1);
    assert_eq!(controller.budget().steps_used, 1);
    let events = EventLog::open(directory.events())
        .unwrap()
        .read_all()
        .unwrap();
    assert!(!format!("{result:?}").contains("fixture-response-body"));
    assert!(!serde_json::to_string(&failures)
        .unwrap()
        .contains("fixture-response-body"));
    assert!(!serde_json::to_string(&events)
        .unwrap()
        .contains("fixture-response-body"));
}

#[test]
fn anthropic_cache_counts_persist_on_success_and_failure_without_double_counting() {
    let directory = TestDirectory::new();
    let (pack, route) =
        resolved_fixture_for_protocol("logical-model", "route-fixture", vec![], "anthropic");
    let mut controller = controller_with_budget(
        &directory,
        vec![".".into()],
        LoopBudget::new(6, 0, 6, 1, 0, 6, 6, 1),
    )
    .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());
    controller.enable_reported_token_budget(22).unwrap();
    for (step, content, read, write) in [
        (
            "success",
            r#"{"decision":"continue_observation","summary":"fixture observed"}"#,
            2,
            3,
        ),
        ("failed", "invalid decision", 5, 0),
    ] {
        let transport = FakeTransport {
            result: Ok(TransportResponse::body(
                200,
                json!({
                    "type": "message", "role": "assistant", "id": "fixture-response",
                    "model": "wire-model", "stop_reason": "end_turn",
                    "content": [{"type": "text", "text": content}],
                    "usage": {
                        "input_tokens": 4, "output_tokens": 2,
                        "cache_read_input_tokens": read, "cache_creation_input_tokens": write
                    }
                })
                .to_string(),
            )),
            sends: Arc::new(Mutex::new(Vec::new())),
        };
        let adapter = AnthropicAdapter::new("fixture-provider", BASE_URL, transport, None);
        let result = controller.run_resolved_model_step(
            &adapter,
            token_budget_request(&pack, step),
            &pack,
            &route,
            step,
        );
        if step == "success" {
            result.unwrap();
        } else {
            assert!(matches!(result, Err(LoopControllerError::ModelAdapter(_))));
        }
    }
    let store = ModelCallStore::open(directory.model_calls()).unwrap();
    let successes = store.read_all().unwrap();
    let failures = store.read_failures().unwrap();
    assert_eq!(successes.len(), 1);
    assert_eq!(failures.len(), 1);
    assert_eq!(successes[0].input_tokens, Some(9));
    assert_eq!(successes[0].cache_read_tokens, Some(2));
    assert_eq!(successes[0].cache_write_tokens, Some(3));
    assert_eq!(failures[0].input_tokens, Some(9));
    assert_eq!(failures[0].cache_read_tokens, Some(5));
    assert_eq!(failures[0].cache_write_tokens, Some(0));
    let events = EventLog::open(directory.events())
        .unwrap()
        .read_all()
        .unwrap();
    let mut measurements = events
        .iter()
        .filter(|event| event.event_type == "model_quality_assessed")
        .map(|event| &event.payload["measurements"]);
    let first = measurements.next().expect("success measurements");
    assert_eq!(first["model_call_id"], successes[0].model_call_id);
    assert_eq!(first["cache_read_tokens"], 2);
    assert_eq!(first["cache_write_tokens"], 3);
    let second = measurements.next().expect("failure measurements");
    assert_eq!(second["model_call_id"], failures[0].model_call_id);
    assert_eq!(second["cache_read_tokens"], 5);
    assert_eq!(second["cache_write_tokens"], 0);
    assert_eq!(second["no_progress_steps"], 2);
    assert_eq!(second["same_action_repetitions"], 2);
    assert!(measurements.next().is_none());
    let budget = controller.task_run().reported_token_budget().unwrap();
    assert_eq!(budget.known_total_tokens(), 22);
}

#[test]
fn anthropic_parse_failure_preserves_partial_usage_and_filters_finish_before_audit() {
    use sha2::{Digest, Sha256};

    let private_finish =
        "https://fixture-private.invalid/finish\n\u{1b}[31mfixture-synthetic-secret-marker";
    for (finish, reason, truncated) in [
        (
            "max_tokens",
            DecisionOutputRejection::OutputTruncated,
            Some(true),
        ),
        (
            private_finish,
            DecisionOutputRejection::UnsafeTermination,
            None,
        ),
    ] {
        let directory = TestDirectory::new();
        let (pack, route) =
            resolved_fixture_for_protocol("logical-model", "route-fixture", vec![], "anthropic");
        let transport = FakeTransport {
            result: Ok(TransportResponse::body(
                200,
                json!({
                    "type": "message", "role": "assistant",
                    "id": "fixture-response-private-id", "model": "fixture-response-private-model",
                    "content": [{"type": "text", "text": "fixture-response-private-body"}],
                    "stop_reason": finish, "usage": {"input_tokens": 0},
                })
                .to_string(),
            )),
            sends: Arc::new(Mutex::new(Vec::new())),
        };
        let sends = Arc::clone(&transport.sends);
        let adapter = AnthropicAdapter::new("fixture-provider", BASE_URL, transport, None);
        let mut controller = controller(&directory)
            .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());
        let result = controller.run_resolved_model_step(
            &adapter,
            ModelRequest {
                model_id: pack.model_id().into(),
                goal_id: "goal-model-audit".into(),
                loop_run_id: "loop-model-audit".into(),
                step_id: "step-anthropic-failure".into(),
                objective: pack.objective().into(),
                observation: pack.observation().into(),
            },
            &pack,
            &route,
            "step-anthropic-failure",
        );
        assert!(matches!(
            result,
            Err(LoopControllerError::ModelAdapter(
                ModelAdapterError::DecisionOutputRejected { reason: actual }
            )) if actual == reason
        ));
        let bodies = sends.lock().unwrap();
        assert_eq!(bodies.len(), 1);
        assert_eq!(controller.budget().model_calls_used, 1);
        assert_eq!(controller.budget().steps_used, 1);
        let failures = ModelCallStore::open(directory.model_calls())
            .unwrap()
            .read_failures()
            .unwrap();
        assert_eq!(failures.len(), 1);
        assert_eq!(
            failures[0].input_context_hash,
            Some(format!("sha256:{:x}", Sha256::digest(bodies[0].as_bytes())))
        );
        assert_eq!(failures[0].input_tokens, Some(0));
        assert_eq!(failures[0].output_tokens, None);
        let expected_finish = if finish == "max_tokens" {
            Some("max_tokens")
        } else {
            Some("other")
        };
        assert_eq!(failures[0].finish_reason.as_deref(), expected_finish);
        let events = EventLog::open(directory.events())
            .unwrap()
            .read_all()
            .unwrap();
        assert_first_failure_measurements(&events, &failures[0], truncated);
        let error = result.as_ref().unwrap_err();
        for diagnostic in [
            format!("{error}\n{error:?}"),
            serde_json::to_string(&failures).unwrap(),
            serde_json::to_string(&events).unwrap(),
        ] {
            for marker in [
                "fixture-response-private",
                "https://fixture-private.invalid",
                "fixture-synthetic-secret-marker",
            ] {
                assert!(!diagnostic.contains(marker));
            }
        }
    }
}

#[test]
fn parsed_wire_failure_audit_write_error_cannot_trigger_a_second_call() {
    use steerbox::reported_token_budget::ReportedTokenBudgetError;

    let directory = TestDirectory::new();
    let (pack, route) = resolved_fixture_for(
        "logical-model",
        "route-fixture",
        vec!["backup-model".into()],
    );
    let store = ModelCallStore::open(directory.model_calls()).unwrap();
    fs::create_dir(directory.model_calls().with_extension("failures.jsonl")).unwrap();
    // Known usage leaves the audit failure as the only token-budget blocker.
    let transport = token_usage_transport(Some(4), Some(3), false);
    let sends = Arc::clone(&transport.sends);
    let mut controller = controller_with_budget(
        &directory,
        vec![".".into()],
        LoopBudget::new(2, 0, 2, 2, 0, 2, 2, 2),
    )
    .with_model_call_store(store);
    controller.enable_reported_token_budget(100).unwrap();
    let result = controller.run_resolved_routed_model_step(
        &route,
        "step-audit-failure",
        |candidate_route, model_id| {
            assert_eq!(model_id, "logical-model");
            Ok(steerbox::loop_controller::ResolvedProviderCandidate {
                adapter: Box::new(ProviderModelAdapter::new(
                    OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport.clone()),
                    None,
                )),
                request: ModelRequest {
                    model_id: pack.model_id().into(),
                    goal_id: "goal-model-audit".into(),
                    loop_run_id: "loop-model-audit".into(),
                    step_id: "step-audit-failure".into(),
                    objective: pack.objective().into(),
                    observation: pack.observation().into(),
                },
                pack: pack.clone(),
                route: candidate_route.clone(),
            })
        },
    );
    let Err(LoopControllerError::StopConditionAuditFailed {
        original_error,
        audit_error,
    }) = result
    else {
        panic!("expected decision rejection and audit error, got {result:?}");
    };
    assert!(matches!(
        *original_error,
        LoopControllerError::ModelAdapter(ModelAdapterError::DecisionOutputRejected {
            reason: DecisionOutputRejection::JsonSyntaxInvalid
        })
    ));
    assert!(matches!(
        *audit_error,
        LoopControllerError::ModelCallStore(_)
    ));
    let budget = controller.task_run().reported_token_budget().unwrap();
    assert_eq!(budget.known_total_tokens(), 7);
    assert_eq!(budget.records().len(), 1);
    assert_eq!(
        budget.check_send("after-audit-failure"),
        Err(ReportedTokenBudgetError::AuditFailure)
    );
    assert_eq!(sends.lock().unwrap().len(), 1);
    assert_eq!(controller.task_run().attempts.len(), 1);
    assert_eq!(controller.budget().model_calls_used, 1);
    assert_eq!(controller.budget().steps_used, 1);
    let events = EventLog::open(directory.events())
        .unwrap()
        .read_all()
        .unwrap();
    assert!(events
        .iter()
        .any(|event| event.event_type == "model_call_failed"
            && event.payload["audit_failure"] == true));
    assert!(!events
        .iter()
        .any(|event| event.event_type == "model_route_fallback"
            || event.event_type == "model_call_completed"));
}

#[test]
fn provider_failure_audit_write_failure_is_fail_closed() {
    use steerbox::provider_adapter::ProviderErrorClass;
    use steerbox::reported_token_budget::ReportedTokenBudgetError;

    let directory = TestDirectory::new();
    let (pack, route) = resolved_fixture();
    let model_call_path = directory.model_calls();
    fs::create_dir(model_call_path.with_extension("failures.jsonl"))
        .expect("failure log directory fixture creates");
    let mut controller = controller_with_budget(
        &directory,
        vec![".".into()],
        LoopBudget::new(2, 0, 2, 1, 0, 2, 2, 2),
    )
    .with_model_call_store(ModelCallStore::open(&model_call_path).expect("model call store opens"));
    controller.enable_reported_token_budget(100).unwrap();
    let transport = FakeTransport::failing();
    let sends = Arc::clone(&transport.sends);
    let adapter = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
        None,
    );

    let error = controller
        .run_resolved_model_step(
            &adapter,
            ModelRequest {
                model_id: pack.model_id().into(),
                goal_id: "goal-model-audit".into(),
                loop_run_id: "loop-model-audit".into(),
                step_id: "step-audit-provider-failure-store-error".into(),
                objective: pack.objective().into(),
                observation: pack.observation().into(),
            },
            &pack,
            &route,
            "step-audit-provider-failure-store-error",
        )
        .expect_err("failure audit write error must fail closed");
    let LoopControllerError::StopConditionAuditFailed {
        original_error,
        audit_error,
    } = error
    else {
        panic!("expected transport and audit errors, got {error:?}");
    };
    assert!(matches!(
        *original_error,
        LoopControllerError::ModelAdapter(ModelAdapterError::Provider {
            class: ProviderErrorClass::Transport
        })
    ));
    assert!(matches!(
        *audit_error,
        LoopControllerError::ModelCallStore(_)
    ));
    // The earlier unknown-usage block must survive the subsequent audit failure.
    assert!(matches!(
        controller.run_resolved_model_step(
            &adapter,
            token_budget_request(&pack, "after-provider-audit-failure"),
            &pack,
            &route,
            "after-provider-audit-failure",
        ),
        Err(LoopControllerError::ReportedTokenBudget(
            ReportedTokenBudgetError::UnknownUsage
        ))
    ));
    assert_eq!(sends.lock().unwrap().len(), 1);
    assert_eq!(controller.budget().model_calls_used, 1);
    assert_eq!(controller.budget().steps_used, 1);

    let events = EventLog::open(directory.events())
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    assert!(events.iter().any(|event| {
        event.event_type == "model_call_failed" && event.payload["audit_failure"] == true
    }));
    assert!(!events
        .iter()
        .any(|event| event.event_type == "model_call_completed"));
}

#[test]
fn legacy_repeat_keeps_consumed_budget_without_plaintext_observation() {
    use steerbox::model_adapter::{LocalFixtureModelAdapter, ModelDecision};
    use steerbox::recovery_input::RecoveryInputPaths;

    let directory = TestDirectory::new();
    let budget = LoopBudget::new(2, 0, 2, 1, 0, 3, 2, 1);
    let mut controller = controller_with_budget(&directory, vec![".".into()], budget);
    let adapter = LocalFixtureModelAdapter::new(ModelDecision::ContinueObservation, "continue");
    let observation = "ordinary fixture observation";
    controller
        .run_model_step(&adapter, "logical-model", "step-1", observation)
        .unwrap();
    assert!(matches!(
        controller.run_model_step(&adapter, "logical-model", "step-2", observation),
        Err(LoopControllerError::BudgetExhausted(
            BudgetKind::SameActionRepetitions
        ))
    ));
    let paths = RecoveryInputPaths::events_only(directory.events());
    let input = controller.capture_recovery_input(&paths).unwrap();
    let tracker = input.state().no_progress();
    assert_eq!(tracker.same_action_repetitions, 2);
    let fingerprint = tracker.last_action_fingerprint.as_deref().unwrap();
    assert!(fingerprint.starts_with("sha256:"));
    assert!(!fingerprint.contains(observation));
    assert_eq!(input.state().task_run().budget.steps_used, 2);
    assert_eq!(input.state().task_run().budget.model_calls_used, 2);
}

#[test]
fn resolved_repeat_preserves_budget_without_plaintext_observation_in_recovery() {
    use steerbox::recovery_input::RecoveryInputPaths;

    let directory = TestDirectory::new();
    let paths = RecoveryInputPaths::events_only(directory.events());
    let (pack, route) = resolved_fixture();
    let transport = FakeTransport::valid();
    let sends = transport.sends.clone();
    let adapter = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
        None,
    );
    let budget = LoopBudget::new(2, 0, 2, 1, 0, 3, 2, 1);
    let mut controller = controller_with_budget(&directory, vec![".".into()], budget)
        .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());

    for (step, count) in [("step-1", 1), ("step-2", 2)] {
        let request = token_budget_request(&pack, step);
        let result = controller.run_resolved_model_step(&adapter, request, &pack, &route, step);
        if count == 1 {
            result.unwrap();
        } else {
            assert!(matches!(
                result,
                Err(LoopControllerError::BudgetExhausted(
                    BudgetKind::SameActionRepetitions
                ))
            ));
        }
        let input = controller.capture_recovery_input(&paths).unwrap();
        let state = input.state();
        let tracker = state.no_progress();
        assert_eq!(tracker.no_progress_steps, count);
        assert_eq!(tracker.same_action_repetitions, count);
        let fingerprint = tracker.last_action_fingerprint.as_deref().unwrap();
        assert!(!fingerprint.is_empty());
        assert!(!fingerprint.contains(pack.observation()));
        assert_eq!(state.task_run().budget.steps_used, 1);
        assert_eq!(state.task_run().budget.model_calls_used, 1);
    }
    assert_eq!(sends.lock().unwrap().len(), 1);
}

#[test]
fn resolved_model_repeat_is_rejected_before_second_provider_call() {
    let directory = TestDirectory::new();
    let (pack, route) = resolved_fixture();
    let transport = FakeTransport::valid();
    let sends = transport.sends.clone();
    let mut controller = repeat_controller(&directory).with_model_call_store(
        ModelCallStore::open(directory.model_calls()).expect("model call store opens"),
    );
    let adapter = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
        None,
    );
    let request = |step_id: &str| ModelRequest {
        model_id: pack.model_id().into(),
        goal_id: "goal-model-audit".into(),
        loop_run_id: "loop-model-audit-repeat".into(),
        step_id: step_id.into(),
        objective: pack.objective().into(),
        observation: pack.observation().into(),
    };

    controller
        .run_resolved_model_step(
            &adapter,
            request("step-repeat-1"),
            &pack,
            &route,
            "step-repeat-1",
        )
        .expect("first resolved call succeeds");
    let error = controller
        .run_resolved_model_step(
            &adapter,
            request("step-repeat-2"),
            &pack,
            &route,
            "step-repeat-2",
        )
        .expect_err("repeated resolved observation must stop before provider call");

    assert!(matches!(
        error,
        LoopControllerError::BudgetExhausted(BudgetKind::NoProgressSteps)
            | LoopControllerError::BudgetExhausted(BudgetKind::SameActionRepetitions)
    ));
    assert_eq!(
        sends.lock().expect("send capture lock").len(),
        1,
        "no-progress rejection must not repeat the provider side effect"
    );
}

#[test]
fn model_call_completed_and_step_completed_are_not_claimed_after_adapter_failure() {
    let directory = TestDirectory::new();
    let (pack, route) = resolved_fixture();
    let transport = FakeTransport::failing();
    let mut controller = controller(&directory).with_model_call_store(
        ModelCallStore::open(directory.model_calls()).expect("model call store opens"),
    );
    let adapter = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
        None,
    );
    assert!(controller
        .run_resolved_model_step(
            &adapter,
            ModelRequest {
                model_id: pack.model_id().into(),
                goal_id: "goal-model-audit".into(),
                loop_run_id: "loop-model-audit".into(),
                step_id: "step-audit-failure".into(),
                objective: pack.objective().into(),
                observation: pack.observation().into(),
            },
            &pack,
            &route,
            "step-audit-failure",
        )
        .is_err());

    let events = EventLog::open(directory.events())
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    assert!(!events
        .iter()
        .any(|event| event.event_type == "model_call_completed"));
    assert!(!events.iter().any(|event| {
        event.event_type == "step_completed"
            && event.step_id.as_deref() == Some("step-audit-failure")
    }));
    let quality = events
        .iter()
        .find(|event| event.event_type == "model_quality_assessed")
        .expect("provider failure quality event exists");
    assert_eq!(quality.payload["status"], json!("retryable"));
    assert_eq!(quality.payload["signal"], json!("provider_unavailable"));
    assert!(!events.iter().any(|event| {
        event.event_type == "model_call_failed"
            && event
                .payload
                .get("output_artifact_ref")
                .is_some_and(Value::is_string)
    }));
    assert!(ModelCallStore::open(directory.model_calls())
        .expect("model call store opens")
        .read_all()
        .expect("model call records read")
        .is_empty());
}

#[test]
fn model_call_audit_write_failure_is_fail_closed_before_completion_events() {
    let directory = TestDirectory::new();
    let (pack, route) = resolved_fixture();
    let transport = FakeTransport::valid();
    let model_call_path = directory.model_calls();
    fs::create_dir(&model_call_path).expect("directory-backed audit failure fixture creates");
    let mut controller = controller(&directory).with_model_call_store(
        ModelCallStore::open(&model_call_path).expect("directory-backed store opens"),
    );
    let adapter = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
        None,
    );

    assert!(controller
        .run_resolved_model_step(
            &adapter,
            ModelRequest {
                model_id: pack.model_id().into(),
                goal_id: "goal-model-audit".into(),
                loop_run_id: "loop-model-audit".into(),
                step_id: "step-audit-store-failure".into(),
                objective: pack.objective().into(),
                observation: pack.observation().into(),
            },
            &pack,
            &route,
            "step-audit-store-failure",
        )
        .is_err());

    let events = EventLog::open(directory.events())
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    assert!(!events
        .iter()
        .any(|event| event.event_type == "model_call_completed"));
    assert!(!events.iter().any(|event| {
        event.event_type == "step_completed"
            && event.step_id.as_deref() == Some("step-audit-store-failure")
    }));
    assert!(events.iter().any(|event| {
        event.event_type == "model_call_failed" && event.payload["audit_failure"] == true
    }));
}

#[test]
fn completed_audit_input_hash_must_be_the_actual_resolved_wire_hash() {
    let directory = TestDirectory::new();
    let (pack, route) = resolved_fixture();
    let transport = FakeTransport::valid();
    let mut controller = controller(&directory).with_model_call_store(
        ModelCallStore::open(directory.model_calls()).expect("model call store opens"),
    );
    let adapter = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
        None,
    );
    controller
        .run_resolved_model_step(
            &adapter,
            ModelRequest {
                model_id: pack.model_id().into(),
                goal_id: "goal-model-audit".into(),
                loop_run_id: "loop-model-audit".into(),
                step_id: "step-audit-hash".into(),
                objective: pack.objective().into(),
                observation: pack.observation().into(),
            },
            &pack,
            &route,
            "step-audit-hash",
        )
        .expect("model step succeeds");

    let events = EventLog::open(directory.events())
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    let completed = events
        .iter()
        .find(|event| event.event_type == "model_call_completed")
        .expect("completed model event exists");
    let hash = completed
        .payload
        .get("input_context_hash")
        .and_then(Value::as_str)
        .expect("completed event must contain the actual wire hash");
    assert!(hash.starts_with("sha256:"));
    assert_ne!(hash, "sha256:fixture");
}

mod resolved_action_interruption {
    use super::*;
    use steerbox::domain::LoopStatus;
    use steerbox::user_command_inbox::{CommandKind, UserCommand, UserCommandInbox};

    struct Interrupt {
        inbox: UserCommandInbox,
        kind: CommandKind,
        pause_error: Option<&'static str>,
    }

    impl ProgressSink for Interrupt {
        fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
            assert_ne!(event.subject, ProgressSubject::Tool);
            if event.subject == ProgressSubject::Loop && event.status == ProgressStatus::Paused {
                if let Some(message) = self.pause_error {
                    return Err(std::io::Error::other(message));
                }
            }
            if event.subject == ProgressSubject::Action && event.status == ProgressStatus::Started {
                let command = UserCommand::new(
                    "interrupt-action",
                    "fixture-user",
                    "project-model-audit",
                    "goal-model-audit",
                    "task-run-model-audit",
                    "loop-model-audit",
                    self.kind,
                    "fixture-correlation",
                    json!({}),
                )
                .unwrap();
                self.inbox.submit(command).unwrap();
            }
            Ok(())
        }
    }

    fn check(kind: CommandKind, pause_error: Option<&'static str>) {
        let directory = TestDirectory::new();
        let workspace = tempfile::tempdir().unwrap();
        fs::write(workspace.path().join("README.md"), "fixture").unwrap();
        let (pack, route) = resolved_fixture();
        let content = json!({
            "decision": "continue_observation", "summary": "fixture action",
            "action": {
                "schema_version": 1, "action_id": "read", "tool_id": "read_file",
                "parameters": {"path": "README.md"},
                "path_scope": {"root": workspace.path(), "allowed_paths": ["README.md"]},
                "verification": {
                    "verifier_tool_id": "markdown_link_check", "parameters": {"path": "README.md"}
                }
            }
        });
        let transport = FakeTransport::with_decision_content(content.to_string());
        let sends = transport.sends.clone();
        let adapter = ProviderModelAdapter::new(
            OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
            None,
        );
        let inbox = UserCommandInbox::open(directory.path.join("commands.jsonl"));
        let mut controller = controller_with_budget(
            &directory,
            vec!["read_file".into(), "markdown_link_check".into()],
            LoopBudget::new(2, 0, 1, 1, 0, 2, 1, 1),
        )
        .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap())
        .with_command_inbox(inbox.clone())
        .with_progress_sink(Interrupt {
            inbox,
            kind,
            pause_error,
        });
        let registry = ToolRegistry::baseline().unwrap();
        let gate = PolicyGate::new();
        let runtime =
            ModelActionRuntime::new(&registry, &gate, &ReadOnlyToolExecutor, workspace.path());
        let error = controller
            .run_resolved_model_step_with_action(
                &adapter,
                token_budget_request(&pack, "step-interrupted"),
                &pack,
                &route,
                &runtime,
                "step-interrupted",
            )
            .unwrap_err();
        match kind {
            CommandKind::Pause => {
                if let Some(expected) = pause_error {
                    assert!(
                        matches!(&error, LoopControllerError::ProgressReport(msg) if msg == expected),
                        "{error:?}"
                    );
                } else {
                    assert!(matches!(error, LoopControllerError::Paused), "{error:?}");
                }
                assert_eq!(controller.status(), LoopStatus::Paused);
            }
            CommandKind::Cancel => {
                assert!(matches!(error, LoopControllerError::Terminal), "{error:?}");
                assert_eq!(controller.status(), LoopStatus::Cancelled);
            }
            _ => unreachable!(),
        }
        assert_eq!(sends.lock().unwrap().len(), 1);
        assert_eq!(controller.budget().tool_calls_used, 0);
        let events = EventLog::read_existing(directory.events()).unwrap();
        let count = |name: &str| events.iter().filter(|e| e.event_type == name).count();
        assert_eq!(count("model_action_started"), 1);
        assert_eq!(count("user_command_applied"), 1);
        assert_eq!(count("model_action_verified"), 0);
        assert!(!events
            .iter()
            .any(|e| e.event_type.starts_with("tool_call_")));
        let store = ModelCallStore::open(directory.model_calls()).unwrap();
        assert!(store.read_failures().unwrap().is_empty());
        let records = store.read_all().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].verification_status, "not_run");
        assert_eq!(records[0].tool_call_count, 0);
    }

    #[test]
    fn pause_before_first_tool() {
        check(CommandKind::Pause, None);
    }

    #[test]
    fn pause_progress_failure_before_first_tool_preserves_error_and_zero_count() {
        check(CommandKind::Pause, Some("synthetic loop pause failure"));
    }

    #[test]
    fn cancel_before_first_tool() {
        check(CommandKind::Cancel, None);
    }

    #[test]
    fn pause_after_first_tool_before_verifier() {
        struct PauseAfterRead(UserCommandInbox);

        impl ProgressSink for PauseAfterRead {
            fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
                if event.subject == ProgressSubject::Tool {
                    assert_eq!(event.subject_id, "step-read:read_file");
                    if event.status == ProgressStatus::Completed {
                        let pause = UserCommand::new(
                            "pause-after-read",
                            "fixture-user",
                            "project-model-audit",
                            "goal-model-audit",
                            "task-run-model-audit",
                            "loop-model-audit",
                            CommandKind::Pause,
                            "fixture-correlation",
                            json!({}),
                        )
                        .unwrap();
                        self.0.submit(pause).unwrap();
                    }
                }
                Ok(())
            }
        }

        let directory = TestDirectory::new();
        let workspace = tempfile::tempdir().unwrap();
        fs::write(workspace.path().join("README.md"), "fixture").unwrap();
        let (pack, route) = resolved_fixture();
        let content = json!({
            "decision": "continue_observation", "summary": "fixture action",
            "action": {
                "schema_version": 1, "action_id": "read", "tool_id": "read_file",
                "parameters": {"path": "README.md"},
                "path_scope": {"root": workspace.path(), "allowed_paths": ["README.md"]},
                "verification": {
                    "verifier_tool_id": "markdown_link_check", "parameters": {"path": "README.md"}
                }
            }
        });
        let transport = FakeTransport::with_decision_content(content.to_string());
        let sends = transport.sends.clone();
        let adapter = ProviderModelAdapter::new(
            OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
            None,
        );
        let inbox = UserCommandInbox::open(directory.path.join("commands.jsonl"));
        let mut controller = controller_with_budget(
            &directory,
            vec!["read_file".into(), "markdown_link_check".into()],
            LoopBudget::new(2, 0, 1, 1, 0, 2, 1, 1),
        )
        .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap())
        .with_command_inbox(inbox.clone())
        .with_progress_sink(PauseAfterRead(inbox));
        let registry = ToolRegistry::baseline().unwrap();
        let gate = PolicyGate::new();
        let runtime =
            ModelActionRuntime::new(&registry, &gate, &ReadOnlyToolExecutor, workspace.path());
        let error = controller
            .run_resolved_model_step_with_action(
                &adapter,
                token_budget_request(&pack, "step-read"),
                &pack,
                &route,
                &runtime,
                "step-read",
            )
            .unwrap_err();
        assert!(matches!(error, LoopControllerError::Paused), "{error:?}");
        assert_eq!(controller.status(), LoopStatus::Paused);
        assert_eq!(sends.lock().unwrap().len(), 1);
        let events = EventLog::read_existing(directory.events()).unwrap();
        let mut sequence = Vec::new();
        for event in &events {
            let kind = event.event_type.as_str();
            assert_ne!(kind, "model_action_verified");
            if kind.starts_with("tool_call_") {
                assert_eq!(event.payload["tool_id"], "read_file");
                sequence.push(kind);
            } else if kind == "user_command_applied" {
                sequence.push(kind);
            }
        }
        assert_eq!(
            sequence,
            [
                "tool_call_requested",
                "tool_call_completed",
                "user_command_applied"
            ]
        );
        let store = ModelCallStore::open(directory.model_calls()).unwrap();
        assert!(store.read_failures().unwrap().is_empty());
        let records = store.read_all().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].verification_status, "not_run");
        assert_eq!(records[0].tool_call_count, 1);
    }
}

#[test]
fn resolved_action_executes_verification_and_persists_final_audit_fields() {
    let directory = TestDirectory::new();
    let (pack, route) = resolved_fixture();
    let workspace = std::env::current_dir().expect("workspace exists");
    let action = json!({
        "schema_version": 1,
        "action_id": "action-resolved-audit",
        "tool_id": "git_status",
        "parameters": {"scope": "workspace"},
        "path_scope": {
            "root": workspace.display().to_string(),
            "allowed_paths": ["README.md"]
        },
        "verification": {
            "verifier_tool_id": "markdown_link_check",
            "parameters": {"path": "README.md"}
        }
    });
    let content = json!({
        "decision": "continue_observation",
        "summary": "fixture action observed",
        "action": action
    })
    .to_string();
    let transport = FakeTransport::with_decision_content(content);
    let mut controller = controller_with_allowed_tools(
        &directory,
        vec!["git_status".into(), "markdown_link_check".into()],
    )
    .with_model_call_store(
        ModelCallStore::open(directory.model_calls()).expect("model call store opens"),
    );
    let adapter = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
        None,
    );
    let registry = ToolRegistry::baseline().expect("baseline tools register");
    let gate = PolicyGate::new();
    let executor = ReadOnlyToolExecutor;
    let runtime = ModelActionRuntime::new(&registry, &gate, &executor, &workspace);

    controller
        .run_resolved_model_step_with_action(
            &adapter,
            ModelRequest {
                model_id: pack.model_id().into(),
                goal_id: "goal-model-audit".into(),
                loop_run_id: "loop-model-audit".into(),
                step_id: "step-resolved-action".into(),
                objective: pack.objective().into(),
                observation: pack.observation().into(),
            },
            &pack,
            &route,
            &runtime,
            "step-resolved-action",
        )
        .expect("resolved action step succeeds");

    let record = ModelCallStore::open(directory.model_calls())
        .expect("model call store reopens")
        .read_all()
        .expect("model call records read")
        .pop()
        .expect("resolved action record exists");
    assert_eq!(record.tool_call_count, 2);
    assert_eq!(record.verification_status, "passed");
    assert_eq!(record.error_class, None);

    let events = EventLog::open(directory.events())
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    assert!(events
        .iter()
        .any(|event| event.event_type == "model_action_verified"));
    assert!(events
        .iter()
        .any(|event| event.event_type == "model_call_completed"));
    let event_index = |event_type: &str| {
        events
            .iter()
            .position(|event| event.event_type == event_type)
            .expect("event exists for ordering assertion")
    };
    assert!(event_index("model_action_started") < event_index("model_action_verified"));
    let quality = &events[event_index("model_quality_assessed")];
    assert_eq!(quality.payload["status"], "verified");
    assert_eq!(quality.payload["signal"], "verification_passed");
    assert_eq!(
        quality.payload["evidence_kind"],
        "tool_or_verification_result"
    );
    assert!(event_index("model_action_verified") < event_index("model_call_completed"));
    assert!(event_index("model_call_completed") < event_index("step_completed"));
    assert!(!events.iter().any(|event| {
        event.event_type == "step_failed"
            && event.step_id.as_deref() == Some("step-resolved-action")
    }));
}

#[test]
fn resolved_action_verification_failure_is_recorded_before_step_failure() {
    let directory = TestDirectory::new();
    let (pack, route) = resolved_fixture();
    let workspace = std::env::current_dir().expect("workspace exists");
    let content = json!({
        "decision": "continue_observation",
        "summary": "fixture verification failure",
        "action": {
            "schema_version": 1,
            "action_id": "action-resolved-verification-failure",
            "tool_id": "git_status",
            "parameters": {"scope": "workspace"},
            "path_scope": {
                "root": workspace.display().to_string(),
                "allowed_paths": ["README.md", "missing-verification.md"]
            },
            "verification": {
                "verifier_tool_id": "markdown_link_check",
                "parameters": {"path": "missing-verification.md"}
            }
        }
    })
    .to_string();
    let mut controller = controller_with_allowed_tools(
        &directory,
        vec!["git_status".into(), "markdown_link_check".into()],
    )
    .with_model_call_store(
        ModelCallStore::open(directory.model_calls()).expect("model call store opens"),
    );
    let adapter = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new(
            "fixture-provider",
            BASE_URL,
            FakeTransport::with_decision_content(content),
        ),
        None,
    );
    let registry = ToolRegistry::baseline().expect("baseline tools register");
    let gate = PolicyGate::new();
    let executor = ReadOnlyToolExecutor;
    let runtime = ModelActionRuntime::new(&registry, &gate, &executor, &workspace);

    assert!(controller
        .run_resolved_model_step_with_action(
            &adapter,
            ModelRequest {
                model_id: pack.model_id().into(),
                goal_id: "goal-model-audit".into(),
                loop_run_id: "loop-model-audit".into(),
                step_id: "step-resolved-verification-failure".into(),
                objective: pack.objective().into(),
                observation: pack.observation().into(),
            },
            &pack,
            &route,
            &runtime,
            "step-resolved-verification-failure",
        )
        .is_err());

    let record = ModelCallStore::open(directory.model_calls())
        .expect("model call store reopens")
        .read_all()
        .expect("model call records read")
        .pop()
        .expect("failed action record exists");
    assert_eq!(record.tool_call_count, 2);
    assert_eq!(record.verification_status, "failed");
    assert_eq!(record.error_class.as_deref(), Some("verification_failed"));

    let events = EventLog::open(directory.events())
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    assert!(events
        .iter()
        .any(|event| event.event_type == "model_action_failed"));
    let quality = events
        .iter()
        .find(|event| event.event_type == "model_quality_assessed")
        .expect("verification quality event exists");
    assert_eq!(quality.payload["status"], json!("needs_upgrade"));
    assert_eq!(quality.payload["signal"], json!("verification_failed"));
    // A read-only verifier I/O error is not a conclusive post-write link failure.
    assert!(!events
        .iter()
        .any(|event| event.event_type == "model_call_verification_failed"));
    controller.complete().unwrap();
    assert_eq!(
        controller.task_run().attempts[0].verification_status,
        "failed"
    );
    assert!(!events
        .iter()
        .any(|event| event.event_type == "model_call_completed"));
    assert!(!events.iter().any(|event| {
        event.event_type == "step_completed"
            && event.step_id.as_deref() == Some("step-resolved-verification-failure")
    }));
}

#[test]
fn resolved_action_audit_write_failure_keeps_evidence_without_claiming_completion() {
    let directory = TestDirectory::new();
    let (pack, route) = resolved_fixture();
    let workspace = std::env::current_dir().expect("workspace exists");
    let content = json!({
        "decision": "continue_observation",
        "summary": "fixture action audit failure",
        "action": {
            "schema_version": 1,
            "action_id": "action-resolved-audit-failure",
            "tool_id": "git_status",
            "parameters": {"scope": "workspace"},
            "path_scope": {
                "root": workspace.display().to_string(),
                "allowed_paths": ["README.md"]
            },
            "verification": {
                "verifier_tool_id": "markdown_link_check",
                "parameters": {"path": "README.md"}
            }
        }
    })
    .to_string();
    let model_call_path = directory.model_calls();
    fs::create_dir(&model_call_path).expect("directory-backed audit failure fixture creates");
    let mut controller = controller_with_allowed_tools(
        &directory,
        vec!["git_status".into(), "markdown_link_check".into()],
    )
    .with_model_call_store(
        ModelCallStore::open(&model_call_path).expect("directory-backed store opens"),
    );
    let adapter = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new(
            "fixture-provider",
            BASE_URL,
            FakeTransport::with_decision_content(content),
        ),
        None,
    );
    let registry = ToolRegistry::baseline().expect("baseline tools register");
    let gate = PolicyGate::new();
    let executor = ReadOnlyToolExecutor;
    let runtime = ModelActionRuntime::new(&registry, &gate, &executor, &workspace);

    assert!(controller
        .run_resolved_model_step_with_action(
            &adapter,
            ModelRequest {
                model_id: pack.model_id().into(),
                goal_id: "goal-model-audit".into(),
                loop_run_id: "loop-model-audit".into(),
                step_id: "step-resolved-audit-failure".into(),
                objective: pack.objective().into(),
                observation: pack.observation().into(),
            },
            &pack,
            &route,
            &runtime,
            "step-resolved-audit-failure",
        )
        .is_err());

    let events = EventLog::open(directory.events())
        .expect("event log reopens")
        .read_all()
        .expect("events read");
    assert!(events
        .iter()
        .any(|event| event.event_type == "model_action_verified"));
    assert!(events.iter().any(|event| {
        event.event_type == "model_call_failed" && event.payload["audit_failure"] == true
    }));
    assert!(!events
        .iter()
        .any(|event| event.event_type == "model_call_completed"));
    assert!(!events.iter().any(|event| {
        event.event_type == "step_completed"
            && event.step_id.as_deref() == Some("step-resolved-audit-failure")
    }));
}

#[test]
fn resolved_markdown_rejection_preserves_each_audit_failure_without_reference() {
    use steerbox::event_log::EventLogError;

    let rejected = json!({
        "decision": "continue_observation", "summary": "fixture edit",
        "action": {
            "schema_version": 1, "action_id": "action-1", "tool_id": "edit_markdown",
            "parameters": {"shell": "fixture-response-body"},
            "path_scope": {"root": "/workspace", "allowed_paths": ["README.md"]},
            "verification": {"verifier_tool_id": "markdown_link_check", "parameters": {"path": "README.md"}}
        }
    })
    .to_string();
    let expected = ["model_call_failed", "model_quality_assessed", "step_failed"];
    for (reserved, completed, edit, content) in [
        (None, 3, true, rejected.as_str()),
        (Some("step-1:model_failed"), 0, true, rejected.as_str()),
        (Some("step-1:quality_assessed"), 1, true, rejected.as_str()),
        (Some("step-1:failed"), 2, true, rejected.as_str()),
        (Some("step-1:failed"), 2, false, rejected.as_str()),
        (Some("step-1:failed"), 2, true, "not decision JSON"),
    ] {
        let directory = TestDirectory::new();
        let mut log = EventLog::open(directory.events()).unwrap();
        if let Some(id) = reserved {
            let mut seed = steerbox::domain::EventEnvelope::new(
                "test",
                id,
                "test_id_reserved",
                "seed",
                "seed",
                json!({}),
            )
            .unwrap();
            seed.loop_run_id = Some("loop-model-audit".into());
            log.append(seed).unwrap();
        }
        let (pack, route) = resolved_fixture();
        let store = ModelCallStore::open(directory.model_calls()).unwrap();
        let mut controller = controller(&directory).with_model_call_store(store.clone());
        let transport = FakeTransport::with_decision_content(content.into());
        let sends = transport.sends.clone();
        let adapter = ProviderModelAdapter::new(
            OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
            None,
        );
        let request = token_budget_request(&pack, "step-1");
        let error = if edit {
            let registry = ToolRegistry::baseline().unwrap();
            let gate = PolicyGate::new();
            let runtime = WorkspaceEditActionRuntime::new(
                &registry,
                &gate,
                &WorkspaceToolExecutor,
                &ReadOnlyToolExecutor,
                &directory.path,
                false,
            );
            controller.run_resolved_model_step_with_workspace_edit(
                &adapter, request, &pack, &route, &runtime, "step-1",
            )
        } else {
            controller.run_resolved_model_step(&adapter, request, &pack, &route, "step-1")
        }
        .unwrap_err();
        assert_eq!(sends.lock().unwrap().len(), 1);
        assert_eq!(controller.budget().model_calls_used, 1);
        assert!(store.read_all().unwrap().is_empty());
        assert_eq!(store.read_failures().unwrap().len(), 1);
        let events = log.read_all().unwrap();
        let start = events
            .iter()
            .position(|e| e.event_type == "model_call_started")
            .unwrap();
        let tail = &events[start + 1..];
        assert_eq!(
            tail.iter()
                .map(|e| e.event_type.as_str())
                .collect::<Vec<_>>(),
            &expected[..completed],
            "{reserved:?}"
        );
        if reserved.is_none() {
            let LoopControllerError::MarkdownActionRejected { audit_seq, cause } = error else {
                panic!("missing rejection reference: {error:?}");
            };
            assert_eq!(Some(audit_seq), tail[0].sequence_no);
            assert_eq!(
                cause,
                ModelAdapterError::DecisionOutputRejected {
                    reason: DecisionOutputRejection::ActionRejected
                }
            );
            continue;
        }
        assert!(!error.to_string().contains("audit_seq"));
        let audit = if edit && content == rejected {
            let LoopControllerError::StopConditionAuditFailed {
                original_error,
                audit_error,
            } = error
            else {
                panic!("lost Markdown rejection at {reserved:?}: {error:?}");
            };
            assert!(matches!(
                *original_error,
                LoopControllerError::ModelAdapter(ModelAdapterError::DecisionOutputRejected {
                    reason: DecisionOutputRejection::ActionRejected
                })
            ));
            *audit_error
        } else {
            error
        };
        assert!(matches!(
            audit,
            LoopControllerError::EventLog(EventLogError::DuplicateId)
        ));
    }
}

fn resolved_workspace_edit(
    directory: &TestDirectory,
    max_tool_calls: u32,
    checkpoint: bool,
    ledger: bool,
    permit_edit: bool,
    expected: &str,
) -> (
    ReadOnlyLoopController,
    Result<steerbox::model_adapter::ModelDecision, LoopControllerError>,
) {
    resolved_workspace_edit_with_budget(
        directory,
        LoopBudget::new(2, max_tool_calls, 1, 1, 0, 2, 2, 1),
        checkpoint,
        ledger,
        permit_edit.then_some(HumanSteeringMode::AutonomousLoop),
        expected,
        "# After\n",
    )
}

fn resolved_workspace_edit_with_budget(
    directory: &TestDirectory,
    budget: LoopBudget,
    checkpoint: bool,
    ledger: bool,
    edit_mode: Option<HumanSteeringMode>,
    expected: &str,
    replacement: &str,
) -> (
    ReadOnlyLoopController,
    Result<ModelDecision, LoopControllerError>,
) {
    let (pack, route) = resolved_fixture();
    fs::write(directory.path.join("README.md"), "# Before\n").unwrap();
    let mut goal = GoalContract::new(
        "goal-model-audit",
        "project-model-audit",
        pack.objective(),
        vec!["README.md".into()],
        Vec::new(),
        vec!["verified".into()],
    );
    goal.allowed_tools = vec!["markdown_link_check".into()];
    if edit_mode.is_some() {
        goal.allowed_tools.push("edit_markdown".into());
    }
    goal.human_steering_mode = edit_mode.unwrap_or(HumanSteeringMode::AutonomousLoop);
    let calls = ModelCallStore::open(directory.model_calls()).unwrap();
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(directory.events()).unwrap(),
        goal,
        "loop-model-audit",
        "task-run-model-audit",
        budget,
    )
    .unwrap()
    .with_model_call_store(calls);
    if checkpoint {
        controller = controller.with_checkpoint_store(directory.path.join("checkpoints.jsonl"));
    }
    if ledger {
        controller = controller.with_audit_stores(
            directory.path.join("traces.jsonl"),
            directory.path.join("side-effects.jsonl"),
        );
    }
    let transport = FakeTransport::with_decision_content(
        json!({
            "decision": "continue_observation",
            "summary": "bounded fixture edit",
            "action": {
                "schema_version": 1,
                "action_id": "workspace-audit-action",
                "tool_id": "edit_markdown",
                "parameters": {
                    "path": "README.md",
                    "expected": expected,
                    "replacement": replacement
                },
                "path_scope": {
                    "root": directory.path.display().to_string(),
                    "allowed_paths": ["README.md"]
                },
                "verification": {
                    "verifier_tool_id": "markdown_link_check",
                    "parameters": {"path": "README.md"}
                }
            }
        })
        .to_string(),
    );
    let adapter = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
        None,
    );
    let registry = ToolRegistry::baseline().unwrap();
    let gate = PolicyGate::new();
    let workspace_executor = WorkspaceToolExecutor;
    let read_only_executor = ReadOnlyToolExecutor;
    let runtime = WorkspaceEditActionRuntime::new(
        &registry,
        &gate,
        &workspace_executor,
        &read_only_executor,
        &directory.path,
        false,
    );
    let result = controller.run_resolved_model_step_with_workspace_edit(
        &adapter,
        ModelRequest {
            model_id: pack.model_id().into(),
            goal_id: "goal-model-audit".into(),
            loop_run_id: "loop-model-audit".into(),
            step_id: "workspace-audit-step".into(),
            objective: pack.objective().into(),
            observation: pack.observation().into(),
        },
        &pack,
        &route,
        &runtime,
        "workspace-audit-step",
    );
    (controller, result)
}

fn assert_workspace_audit(directory: &TestDirectory, tool_count: u32, verification_status: &str) {
    let records = ModelCallStore::open(directory.model_calls())
        .unwrap()
        .read_all()
        .unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].tool_call_count, tool_count);
    assert_eq!(records[0].verification_status, verification_status);
}

#[test]
fn resolved_workspace_missing_checkpoint_records_no_tool_attempt() {
    let directory = TestDirectory::new();
    let (_, result) = resolved_workspace_edit(&directory, 2, false, true, true, "# Before\n");
    assert!(result.is_err());
    assert_eq!(
        fs::read_to_string(directory.path.join("README.md")).unwrap(),
        "# Before\n"
    );
    assert_workspace_audit(&directory, 0, "not_run");
}

#[test]
fn resolved_workspace_missing_ledger_records_no_tool_attempt() {
    let directory = TestDirectory::new();
    let (_, result) = resolved_workspace_edit(&directory, 2, true, false, true, "# Before\n");
    assert!(result.is_err());
    assert_eq!(
        fs::read_to_string(directory.path.join("README.md")).unwrap(),
        "# Before\n"
    );
    assert_workspace_audit(&directory, 0, "not_run");
}

#[test]
fn refusal_audit_policy_denial_survives_receipt_quality_and_step_failures() {
    use steerbox::event_log::EventLogError;
    use steerbox::policy_gate::PolicyDecision;

    for (permit, fault) in [
        (true, "quality_assessed"),
        (false, "quality_assessed"),
        (false, "step_action_failed"),
        (false, "receipt"),
    ] {
        let directory = TestDirectory::new();
        if fault == "receipt" {
            fs::create_dir(directory.model_calls()).unwrap();
        } else {
            reserve_audit_id(&directory, &format!("workspace-audit-step:{fault}"));
        }
        // Missing checkpoint is an ordinary action failure when policy allows the edit.
        let (_, result) = resolved_workspace_edit(&directory, 2, false, true, permit, "# Before\n");
        let error = result.unwrap_err();
        assert!(!error.to_string().contains("audit_seq"));
        assert_eq!(
            fs::read(directory.path.join("README.md")).unwrap(),
            b"# Before\n"
        );
        let events = EventLog::open(directory.events())
            .unwrap()
            .read_all()
            .unwrap();
        let policy = events
            .iter()
            .find(|e| e.event_type == "policy_decision")
            .unwrap();
        let audit = if permit {
            assert_eq!(policy.payload["decision"], "allow");
            error
        } else {
            assert_eq!(policy.payload["decision"], "block");
            let LoopControllerError::StopConditionAuditFailed {
                original_error,
                audit_error,
            } = error
            else {
                panic!("lost policy denial at {fault}: {error:?}");
            };
            assert!(matches!(
                *original_error,
                LoopControllerError::PolicyDenied {
                    decision: PolicyDecision::Block,
                    reason,
                    audit_seq: Some(seq),
                } if reason == "workspace edit was denied by policy" && Some(seq) == policy.sequence_no
            ));
            *audit_error
        };
        if fault == "receipt" {
            assert!(matches!(audit, LoopControllerError::ModelCallStore(_)));
        } else {
            assert!(matches!(
                audit,
                LoopControllerError::EventLog(EventLogError::DuplicateId)
            ));
        }
    }
}

#[test]
fn resolved_workspace_policy_denial_records_no_tool_attempt() {
    let directory = TestDirectory::new();
    let (_, result) = resolved_workspace_edit(&directory, 2, true, true, false, "# Before\n");
    assert!(matches!(
        result,
        Err(LoopControllerError::PolicyDenied { .. })
    ));
    assert_eq!(
        fs::read_to_string(directory.path.join("README.md")).unwrap(),
        "# Before\n"
    );
    assert_workspace_audit(&directory, 0, "not_run");
}

#[test]
fn resolved_workspace_expected_mismatch_records_only_edit_attempt() {
    let directory = TestDirectory::new();
    let (_, result) =
        resolved_workspace_edit(&directory, 2, true, true, true, "not current content");
    assert!(result.is_err());
    assert_eq!(
        fs::read_to_string(directory.path.join("README.md")).unwrap(),
        "# Before\n"
    );
    assert_workspace_audit(&directory, 1, "not_run");
}

#[test]
fn resolved_workspace_success_consumes_both_tool_calls() {
    let directory = TestDirectory::new();
    let (controller, result) =
        resolved_workspace_edit(&directory, 2, true, true, true, "# Before\n");
    result.unwrap();
    assert_eq!(
        fs::read_to_string(directory.path.join("README.md")).unwrap(),
        "# After\n"
    );
    assert_eq!(controller.budget().tool_calls_used, 2);
    assert_workspace_audit(&directory, 2, "passed");
}

#[test]
fn resolved_workspace_zero_failure_allowance_blocks_before_send() {
    let directory = TestDirectory::new();
    let (controller, result) = resolved_workspace_edit_with_budget(
        &directory,
        LoopBudget::new(3, 4, 3, 1, 0, 3, 3, 0),
        true,
        true,
        Some(HumanSteeringMode::AutonomousLoop),
        "# Before\n",
        "# After\n",
    );
    assert!(matches!(
        result,
        Err(LoopControllerError::BudgetExhausted(
            BudgetKind::VerificationFailures
        ))
    ));
    assert_eq!(controller.budget().model_calls_used, 0);
    assert_eq!(controller.budget().tool_calls_used, 0);
    assert_eq!(
        fs::read_to_string(directory.path.join("README.md")).unwrap(),
        "# Before\n"
    );
}

#[test]
fn resolved_workspace_interrupted_after_verification_terminal_keeps_step_pending() {
    use steerbox::recovery_input::{RecoveryInputPaths, RecoverySource, RecoveryVerdict};

    let directory = TestDirectory::new();
    let (mut controller, result) = resolved_workspace_edit_with_budget(
        &directory,
        LoopBudget::new(3, 4, 3, 1, 0, 3, 3, 2),
        true,
        true,
        Some(HumanSteeringMode::AutonomousLoop),
        "# Before\n",
        "[broken](missing.md)\n",
    );
    assert!(matches!(
        result,
        Err(LoopControllerError::WorkspaceToolExecution(_))
    ));
    let paths = RecoveryInputPaths::events_only(directory.events())
        .with_source(RecoverySource::ModelCalls, directory.model_calls());
    let mut assess = || {
        let result = controller
            .capture_recovery_input(&paths)
            .unwrap()
            .assess(&paths);
        assert!(!result.resume_authorized);
        assert!(!result.complete_recovery_coverage);
        result.verdict
    };
    assert_eq!(assess(), RecoveryVerdict::AuditReconciliationRequired);

    // Keep the exact persisted prefix up to and including the model terminal.
    let history = fs::read_to_string(directory.events()).unwrap();
    let mut rows = history.split_inclusive('\n');
    let step = rows.next_back().unwrap();
    let terminal = rows.next_back().unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(step).unwrap()["event_type"],
        "step_failed"
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(terminal).unwrap()["event_type"],
        "model_call_verification_failed"
    );
    fs::write(directory.events(), history.strip_suffix(step).unwrap()).unwrap();
    assert_eq!(assess(), RecoveryVerdict::PendingAudit);
    assert_workspace_audit(&directory, 2, "failed");

    // A missing step terminal must not hide conflicting usage evidence.
    let mut record = ModelCallStore::open(directory.model_calls())
        .unwrap()
        .read_all()
        .unwrap()
        .pop()
        .unwrap();
    record.tool_call_count = 1;
    let mut bytes = serde_json::to_vec(&record).unwrap();
    bytes.push(b'\n');
    fs::write(directory.model_calls(), bytes).unwrap();
    assert_eq!(assess(), RecoveryVerdict::InconsistentState);
}

#[test]
fn resolved_workspace_broken_links_exhaust_verification_budget_before_next_send() {
    let directory = TestDirectory::new();
    let mut budget = LoopBudget::new(3, 4, 3, 1, 0, 3, 3, 2);
    budget.consume_verification_failure().unwrap();
    let (mut controller, result) = resolved_workspace_edit_with_budget(
        &directory,
        budget,
        true,
        true,
        Some(HumanSteeringMode::AutonomousLoop),
        "# Before\n",
        "[one](missing-one.md) [two](missing-two.md)\n",
    );
    assert!(matches!(
        result,
        Err(LoopControllerError::WorkspaceToolExecution(_))
    ));
    assert_workspace_audit(&directory, 2, "failed");
    let before = controller.task_run().budget.clone();
    assert_eq!(before.consecutive_verification_failures, 2);
    assert_eq!(before.max_consecutive_verification_failures, 2);
    assert_eq!(before.model_calls_used, 1);
    assert_eq!(controller.budget(), &before);

    let (pack, route) = resolved_fixture();
    let transport = FakeTransport::valid();
    let sends = transport.sends.clone();
    let adapter = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
        None,
    );
    let result = controller.run_resolved_model_step(
        &adapter,
        token_budget_request(&pack, "after-broken-links"),
        &pack,
        &route,
        "after-broken-links",
    );
    assert!(matches!(
        result,
        Err(LoopControllerError::BudgetExhausted(
            BudgetKind::VerificationFailures
        ))
    ));
    assert!(sends.lock().unwrap().is_empty());
    assert_eq!(controller.budget(), &before);
    assert_eq!(controller.task_run().budget, before);
    assert_workspace_audit(&directory, 2, "failed");
}

#[test]
fn resolved_workspace_pass_clears_previous_verification_failures() {
    let directory = TestDirectory::new();
    let mut budget = LoopBudget::new(3, 4, 3, 1, 0, 3, 3, 2);
    budget.consume_verification_failure().unwrap();
    let (controller, result) = resolved_workspace_edit_with_budget(
        &directory,
        budget,
        true,
        true,
        Some(HumanSteeringMode::AutonomousLoop),
        "# Before\n",
        "# After\n",
    );
    result.unwrap();
    assert_workspace_audit(&directory, 2, "passed");
    assert_eq!(&controller.task_run().budget, controller.budget());
    assert_eq!(controller.budget().consecutive_verification_failures, 0);
}

#[test]
fn resolved_workspace_approval_denial_preserves_previous_verification_failures() {
    let directory = TestDirectory::new();
    let mut budget = LoopBudget::new(3, 4, 3, 1, 0, 3, 3, 2);
    budget.consume_verification_failure().unwrap();
    let (controller, result) = resolved_workspace_edit_with_budget(
        &directory,
        budget,
        true,
        true,
        Some(HumanSteeringMode::HumanSteerableLoop),
        "# Before\n",
        "# After\n",
    );
    assert!(matches!(
        result,
        Err(LoopControllerError::PolicyDenied {
            decision: steerbox::policy_gate::PolicyDecision::RequireHumanApproval,
            ..
        })
    ));
    assert_workspace_audit(&directory, 0, "not_run");
    assert_eq!(&controller.task_run().budget, controller.budget());
    assert_eq!(controller.budget().consecutive_verification_failures, 1);
}

#[test]
fn resolved_workspace_insufficient_tool_budget_prevents_mutation() {
    for max_tool_calls in [0, 1] {
        let directory = TestDirectory::new();
        let (_, result) =
            resolved_workspace_edit(&directory, max_tool_calls, true, true, true, "# Before\n");
        assert!(matches!(
            result,
            Err(LoopControllerError::BudgetExhausted(BudgetKind::ToolCalls))
        ));
        assert_eq!(
            fs::read_to_string(directory.path.join("README.md")).unwrap(),
            "# Before\n",
            "budget {max_tool_calls} must reject before mutation"
        );
        assert_workspace_audit(&directory, 0, "not_run");
    }
}

#[test]
fn goal_model_allowlist_rejects_ordinary_resolved_before_send_and_budget() {
    let directory = TestDirectory::new();
    let (pack, route) = resolved_fixture();
    let transport = FakeTransport::valid();
    let sends = transport.sends.clone();
    let adapter = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
        None,
    );
    let store = ModelCallStore::open(directory.model_calls()).unwrap();
    let mut controller = upgrade_controller_with_models(
        &directory,
        LoopBudget::new(4, 0, 4, 4, 0, 4, 4, 4),
        vec!["other-allowed-model".into()],
    )
    .with_model_call_store(store.clone());
    let before = controller.budget().clone();
    let result = controller.run_resolved_model_step(
        &adapter,
        token_budget_request(&pack, "disallowed-resolved"),
        &pack,
        &route,
        "disallowed-resolved",
    );
    assert!(
        sends.lock().unwrap().is_empty(),
        "disallowed model was sent"
    );
    assert!(matches!(
        result,
        Err(LoopControllerError::ModelRouter(
            steerbox::model_router::ModelRouterError::NoCompatibleModels { .. }
        ))
    ));
    assert_eq!(controller.budget(), &before);
    assert!(store.read_all().unwrap().is_empty());
    assert!(store.read_failures().unwrap().is_empty());
    let events = EventLog::open(directory.events())
        .unwrap()
        .read_all()
        .unwrap();
    for forbidden in ["step_started", "model_call_started", "loop_completed"] {
        assert!(events.iter().all(|event| event.event_type != forbidden));
    }
}

#[test]
fn goal_model_allowlist_rejects_mismatched_request_and_route_before_budget() {
    for allowed_model in ["logical-model", "request-model"] {
        let directory = TestDirectory::new();
        let (pack, route) = resolved_fixture();
        let transport = FakeTransport::valid();
        let sends = transport.sends.clone();
        let adapter = ProviderModelAdapter::new(
            OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
            None,
        );
        let store = ModelCallStore::open(directory.model_calls()).unwrap();
        let mut controller = upgrade_controller_with_models(
            &directory,
            LoopBudget::new(4, 0, 4, 4, 0, 4, 4, 4),
            vec![allowed_model.into()],
        )
        .with_model_call_store(store.clone());
        let before = controller.budget().clone();
        let mut request = token_budget_request(&pack, "mismatched-model");
        request.model_id = "request-model".into();
        let result = controller.run_resolved_model_step(
            &adapter,
            request,
            &pack,
            &route,
            "mismatched-model",
        );
        assert!(matches!(
            result,
            Err(LoopControllerError::ModelRouter(
                steerbox::model_router::ModelRouterError::NoCompatibleModels { .. }
            ))
        ));
        assert!(sends.lock().unwrap().is_empty());
        assert_eq!(controller.budget(), &before);
        assert!(store.read_all().unwrap().is_empty());
        assert!(store.read_failures().unwrap().is_empty());
        let events = EventLog::open(directory.events())
            .unwrap()
            .read_all()
            .unwrap();
        for forbidden in ["step_started", "model_call_started", "loop_completed"] {
            assert!(events.iter().all(|event| event.event_type != forbidden));
        }
    }
}

fn allowlist_resolved_candidate(
    pack: ResolvedPromptPack,
    route: RouteDecision,
    transport: FakeTransport,
) -> steerbox::loop_controller::ResolvedProviderCandidate {
    steerbox::loop_controller::ResolvedProviderCandidate {
        adapter: Box::new(ProviderModelAdapter::new(
            OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
            None,
        )),
        request: token_budget_request(&pack, "allowlist-step"),
        pack,
        route,
    }
}

#[test]
fn goal_model_allowlist_rejects_routed_primary_before_resolver() {
    let directory = TestDirectory::new();
    let (pack, route) = resolved_fixture();
    let transport = FakeTransport::valid();
    let sends = transport.sends.clone();
    let mut controller = upgrade_controller_with_models(
        &directory,
        LoopBudget::new(4, 0, 4, 4, 0, 4, 4, 4),
        vec!["other-allowed-model".into()],
    )
    .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());
    let before = controller.budget().clone();
    let attempts_before = controller.task_run().attempts.clone();
    let mut resolutions = 0;
    let result =
        controller.run_resolved_routed_model_step(&route, "disallowed-routed", |route, _| {
            resolutions += 1;
            Ok(allowlist_resolved_candidate(
                pack.clone(),
                route.clone(),
                transport.clone(),
            ))
        });
    assert_eq!(resolutions, 0, "disallowed primary reached resolver");
    assert!(sends.lock().unwrap().is_empty());
    assert!(matches!(
        result,
        Err(LoopControllerError::ModelRouter(
            steerbox::model_router::ModelRouterError::NoCompatibleModels { .. }
        ))
    ));
    assert_eq!(controller.budget(), &before);
    assert_eq!(controller.task_run().attempts, attempts_before);
    let events = EventLog::open(directory.events())
        .unwrap()
        .read_all()
        .unwrap();
    for forbidden in ["step_started", "model_call_started", "loop_completed"] {
        assert!(events.iter().all(|event| event.event_type != forbidden));
    }
}

#[test]
fn goal_model_allowlist_rejects_fallback_before_resolver_and_child_attempt() {
    for max_attempts in [1, 4] {
        let directory = TestDirectory::new();
        let (primary_pack, primary_route) = resolved_fixture_for(
            "logical-model",
            "route-primary",
            vec!["backup-model".into()],
        );
        let (fallback_pack, fallback_route) =
            resolved_fixture_for("backup-model", "route-backup", vec![]);
        let primary_transport = FakeTransport::failing();
        let primary_sends = primary_transport.sends.clone();
        let backup_transport = FakeTransport::valid();
        let backup_sends = backup_transport.sends.clone();
        let store = ModelCallStore::open(directory.model_calls()).unwrap();
        let mut controller = upgrade_controller_with_models(
            &directory,
            LoopBudget::new(4, 0, 4, max_attempts, 0, 4, 4, 4),
            vec!["logical-model".into()],
        )
        .with_model_call_store(store.clone());
        let mut resolved_models = Vec::new();
        let result = controller.run_resolved_routed_model_step(
            &primary_route,
            "allowlist-fallback",
            |route, model| {
                resolved_models.push(model.to_owned());
                Ok(if model == "logical-model" {
                    allowlist_resolved_candidate(
                        primary_pack.clone(),
                        route.clone(),
                        primary_transport.clone(),
                    )
                } else {
                    allowlist_resolved_candidate(
                        fallback_pack.clone(),
                        fallback_route.clone(),
                        backup_transport.clone(),
                    )
                })
            },
        );
        assert_eq!(
            resolved_models,
            vec!["logical-model"],
            "disallowed fallback reached resolver"
        );
        assert_eq!(primary_sends.lock().unwrap().len(), 1);
        assert!(backup_sends.lock().unwrap().is_empty());
        assert!(matches!(
            result,
            Err(LoopControllerError::ModelAdapter(
                ModelAdapterError::Provider {
                    class: steerbox::provider_adapter::ProviderErrorClass::Transport,
                }
            ))
        ));
        assert_eq!(controller.status(), steerbox::domain::LoopStatus::Failed);
        assert_eq!(controller.budget().steps_used, 1);
        assert_eq!(controller.budget().model_calls_used, 1);
        assert_eq!(controller.budget().attempts_used, 1);
        assert_eq!(controller.task_run().attempts.len(), 1);
        assert_eq!(
            controller.task_run().status,
            steerbox::domain::TaskRunStatus::Failed
        );
        assert_eq!(
            controller.task_run().attempts[0].status,
            steerbox::domain::AttemptStatus::Failed
        );
        assert!(store.read_all().unwrap().is_empty());
        assert_eq!(store.read_failures().unwrap().len(), 1);
        let events = EventLog::open(directory.events())
            .unwrap()
            .read_all()
            .unwrap();
        assert!(events.iter().any(|event| event.event_type == "loop_failed"));
        for forbidden in ["model_route_fallback", "loop_completed"] {
            assert!(events.iter().all(|event| event.event_type != forbidden));
        }
    }
}

#[test]
fn goal_model_allowlist_failed_close_audit_prevents_resend_after_log_repair() {
    struct BlockCloseAudit {
        events: PathBuf,
        saved_events: PathBuf,
    }
    impl ProgressSink for BlockCloseAudit {
        fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
            if event.subject == ProgressSubject::Step && event.status == ProgressStatus::Failed {
                fs::rename(&self.events, &self.saved_events)?;
                fs::create_dir(&self.events)?;
            }
            Ok(())
        }
    }

    let directory = TestDirectory::new();
    let (pack, route) = resolved_fixture_for(
        "logical-model",
        "route-primary",
        vec!["backup-model".into()],
    );
    let primary_transport = FakeTransport::failing();
    let primary_sends = primary_transport.sends.clone();
    let retry_transport = FakeTransport::valid();
    let retry_sends = retry_transport.sends.clone();
    let saved_events = directory.path.join("saved-events.jsonl");
    let mut controller = upgrade_controller_with_models(
        &directory,
        LoopBudget::new(4, 0, 4, 4, 0, 4, 4, 4),
        vec!["logical-model".into()],
    )
    .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap())
    .with_progress_sink(BlockCloseAudit {
        events: directory.events(),
        saved_events: saved_events.clone(),
    });
    let mut resolved_models = Vec::new();
    let result =
        controller.run_resolved_routed_model_step(&route, "audit-close", |route, model| {
            resolved_models.push(model.to_owned());
            if model != "logical-model" {
                return Err(LoopControllerError::ModelAdapterNotFound(model.into()));
            }
            Ok(allowlist_resolved_candidate(
                pack.clone(),
                route.clone(),
                primary_transport.clone(),
            ))
        });
    let Err(LoopControllerError::StopConditionAuditFailed {
        original_error,
        audit_error,
    }) = result
    else {
        panic!("expected transport and close audit errors, got {result:?}");
    };
    assert!(matches!(
        *original_error,
        LoopControllerError::ModelAdapter(ModelAdapterError::Provider {
            class: steerbox::provider_adapter::ProviderErrorClass::Transport
        })
    ));
    assert!(matches!(*audit_error, LoopControllerError::EventLog(_)));
    assert_eq!(resolved_models, vec!["logical-model"]);
    assert_eq!(primary_sends.lock().unwrap().len(), 1);
    assert_eq!(controller.status(), steerbox::domain::LoopStatus::Failed);
    assert_eq!(
        controller.task_run().status,
        steerbox::domain::TaskRunStatus::Failed
    );
    assert_eq!(controller.task_run().attempts.len(), 1);
    assert_eq!(
        controller.task_run().attempts[0].status,
        steerbox::domain::AttemptStatus::Failed
    );
    fs::rename(directory.events(), directory.path.join("blocked-events")).unwrap();
    fs::rename(saved_events, directory.events()).unwrap();
    let before = controller.budget().clone();
    let adapter = ProviderModelAdapter::new(
        OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, retry_transport),
        None,
    );
    assert!(controller
        .run_resolved_model_step(
            &adapter,
            token_budget_request(&pack, "after-audit-repair"),
            &pack,
            &route,
            "after-audit-repair",
        )
        .is_err());
    assert!(retry_sends.lock().unwrap().is_empty());
    assert_eq!(controller.budget(), &before);
    let events = EventLog::open(directory.events())
        .unwrap()
        .read_all()
        .unwrap();
    for forbidden in ["model_route_fallback", "loop_completed"] {
        assert!(events.iter().all(|event| event.event_type != forbidden));
    }
}

#[test]
fn goal_model_allowlist_allows_explicit_and_empty_lists_on_ordinary_and_routed_calls() {
    for allowed_models in [vec![], vec!["logical-model".into(), "backup-model".into()]] {
        for routed in [false, true] {
            let directory = TestDirectory::new();
            let (pack, route) = resolved_fixture_for(
                "logical-model",
                "route-primary",
                vec!["backup-model".into()],
            );
            let (backup_pack, backup_route) =
                resolved_fixture_for("backup-model", "route-backup", vec![]);
            let transport = FakeTransport::valid();
            let sends = transport.sends.clone();
            let mut controller = upgrade_controller_with_models(
                &directory,
                LoopBudget::new(4, 0, 4, 4, 0, 4, 4, 4),
                allowed_models.clone(),
            )
            .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());
            let mut resolved_models = Vec::new();
            let result = if routed {
                controller.run_resolved_routed_model_step(
                    &route,
                    "allowed-routed",
                    |route, model| {
                        resolved_models.push(model.to_owned());
                        Ok(if model == "logical-model" {
                            allowlist_resolved_candidate(
                                pack.clone(),
                                route.clone(),
                                FakeTransport::failing(),
                            )
                        } else {
                            allowlist_resolved_candidate(
                                backup_pack.clone(),
                                backup_route.clone(),
                                transport.clone(),
                            )
                        })
                    },
                )
            } else {
                let adapter = ProviderModelAdapter::new(
                    OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
                    None,
                );
                controller.run_resolved_model_step(
                    &adapter,
                    token_budget_request(&pack, "allowed-resolved"),
                    &pack,
                    &route,
                    "allowed-resolved",
                )
            };
            assert_eq!(result.unwrap(), ModelDecision::ContinueObservation);
            assert_eq!(sends.lock().unwrap().len(), 1);
            assert_eq!(
                controller.budget().model_calls_used,
                if routed { 2 } else { 1 }
            );
            assert_eq!(
                controller.task_run().attempts.len(),
                if routed { 2 } else { 1 }
            );
            if routed {
                assert_eq!(resolved_models, vec!["logical-model", "backup-model"]);
            }
        }
    }
}

#[test]
fn resolved_routed_retryable_failure_creates_child_and_keeps_failure_jsonl() {
    let directory = TestDirectory::new();
    let (primary_pack, primary_route) = resolved_fixture_for(
        "logical-model",
        "route-primary",
        vec!["backup-model".into()],
    );
    let (fallback_pack, fallback_route) =
        resolved_fixture_for("backup-model", "route-backup", vec![]);
    let primary_transport = FakeTransport::failing();
    let primary_sends = primary_transport.sends.clone();
    let fallback_transport = FakeTransport::with_decision_content(
        r#"{"decision":"complete_loop","summary":"fallback done"}"#.into(),
    );
    let fallback_sends = fallback_transport.sends.clone();
    let mut controller = controller_with_budget(
        &directory,
        vec![".".into()],
        LoopBudget::new(4, 0, 2, 2, 0, 2, 2, 2),
    )
    .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());
    let budget_before = controller.budget().clone();
    let mut resolved_models = Vec::new();

    let result = controller.run_resolved_routed_model_step(
        &primary_route,
        "step-resolved-fallback",
        |route, model_id| {
            resolved_models.push(model_id.to_owned());
            let (pack, candidate_route, transport) = if model_id == "logical-model" {
                (
                    primary_pack.clone(),
                    route.clone(),
                    primary_transport.clone(),
                )
            } else {
                (
                    fallback_pack.clone(),
                    fallback_route.clone(),
                    fallback_transport.clone(),
                )
            };
            Ok(steerbox::loop_controller::ResolvedProviderCandidate {
                adapter: Box::new(ProviderModelAdapter::new(
                    OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
                    None,
                )),
                request: ModelRequest {
                    model_id: pack.model_id().into(),
                    goal_id: "goal-model-audit".into(),
                    loop_run_id: "loop-model-audit".into(),
                    step_id: "step-resolved-fallback".into(),
                    objective: pack.objective().into(),
                    observation: pack.observation().into(),
                },
                pack,
                route: candidate_route,
            })
        },
    );

    assert_eq!(result.unwrap(), ModelDecision::CompleteLoop);
    assert_eq!(resolved_models, vec!["logical-model", "backup-model"]);
    assert_eq!(primary_sends.lock().unwrap().len(), 1);
    assert_eq!(fallback_sends.lock().unwrap().len(), 1);
    assert_eq!(controller.status(), steerbox::domain::LoopStatus::Completed);
    assert_eq!(
        controller.task_run().status,
        steerbox::domain::TaskRunStatus::Succeeded
    );
    assert_eq!(controller.budget().steps_used, budget_before.steps_used + 2);
    assert_eq!(
        controller.budget().model_calls_used,
        budget_before.model_calls_used + 2
    );
    assert_eq!(
        controller.budget().attempts_used,
        budget_before.attempts_used + 1
    );
    assert_eq!(&controller.task_run().budget, controller.budget());
    assert_eq!(controller.task_run().attempts.len(), 2);
    assert_eq!(
        controller.task_run().attempts[0].status,
        steerbox::domain::AttemptStatus::Failed
    );
    assert_eq!(
        controller.task_run().attempts[1].reason,
        steerbox::domain::AttemptReason::Fallback
    );
    assert_eq!(
        controller.task_run().attempts[1].status,
        steerbox::domain::AttemptStatus::Succeeded
    );
    assert_eq!(
        controller.task_run().attempts[1]
            .parent_attempt_id
            .as_deref(),
        Some(controller.task_run().attempts[0].attempt_id.as_str())
    );

    let store = ModelCallStore::open(directory.model_calls()).unwrap();
    assert_eq!(store.read_all().unwrap().len(), 1);
    let failures = store.read_failures().unwrap();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].model_id, "logical-model");
    assert_eq!(failures[0].failure_class, "transport");

    let events = EventLog::open(directory.events())
        .unwrap()
        .read_all()
        .unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type == "model_route_fallback")
            .count(),
        1
    );
    let failure_event = events
        .iter()
        .find(|event| event.event_type == "model_call_failed")
        .unwrap();
    assert!(controller.task_run().attempts[0]
        .evidence_refs
        .contains(&failure_event.event_id));
    assert!(events.iter().all(|event| event.event_type != "loop_failed"));
    let fallback = events
        .iter()
        .find(|event| event.event_type == "model_route_fallback")
        .expect("fallback event is recorded");
    assert_eq!(
        fallback.payload["parent_attempt_id"],
        controller.task_run().attempts[0].attempt_id
    );
    assert_eq!(fallback.payload["from_route_decision_id"], "route-primary");
    assert_eq!(fallback.payload["to_route_decision_id"], "route-backup");
    assert_eq!(fallback.payload["error_class"], "transport");
    assert!(events
        .iter()
        .all(|event| !event.payload.to_string().contains("auth")));
}

#[test]
fn resolved_routed_fallback_preserves_task_before_child_attempt() {
    for boundary in [
        "objective",
        "observation",
        "policy",
        "context",
        "prompt",
        "tool",
        "risk",
        "privacy",
        "duplicate",
    ] {
        let dir = TestDirectory::new();
        let (primary, route) =
            resolved_fixture_for("logical-model", "r1", vec!["backup-model".into()]);
        let (backup, next) = resolved_fixture_with_boundary(
            "backup-model",
            if boundary == "duplicate" { "r1" } else { "r2" },
            vec![],
            "openai",
            boundary,
        );
        let transport = FakeTransport::failing();
        let mut controller = controller_with_budget(
            &dir,
            vec![".".into()],
            LoopBudget::new(2, 0, 2, 2, 0, 2, 2, 2),
        )
        .with_model_call_store(ModelCallStore::open(dir.model_calls()).unwrap());
        let result = controller.run_resolved_routed_model_step(&route, "bound", |_, model| {
            let (pack, selected) = if model == "logical-model" {
                (&primary, &route)
            } else {
                (&backup, &next)
            };
            Ok(allowlist_resolved_candidate(
                pack.clone(),
                selected.clone(),
                transport.clone(),
            ))
        });
        assert!(
            matches!(
                result,
                Err(LoopControllerError::ModelAdapter(
                    ModelAdapterError::ResolvedBindingMismatch {
                        field: "fallback_boundary"
                    }
                ))
            ),
            "{boundary}: {result:?}"
        );
        assert_eq!(transport.sends.lock().unwrap().len(), 1);
        assert_eq!(controller.task_run().attempts.len(), 1);
    }
}

#[test]
fn resolved_routed_rejects_primary_route_mismatch_before_send() {
    let directory = TestDirectory::new();
    let (pack, candidate_route) = resolved_fixture_for("logical-model", "primary", vec![]);
    let mut entry = candidate_route.clone();
    entry.approval_required = true;
    let transport = FakeTransport::valid();
    let store = ModelCallStore::open(directory.model_calls()).unwrap();
    let mut controller = controller(&directory).with_model_call_store(store.clone());
    let before = controller.budget().clone();

    let result = controller.run_resolved_routed_model_step(&entry, "primary", |_, model| {
        assert_eq!(model, "logical-model");
        let mut candidate =
            allowlist_resolved_candidate(pack.clone(), candidate_route.clone(), transport.clone());
        candidate.request.step_id = "primary".into();
        Ok(candidate)
    });

    assert!(
        matches!(
            result,
            Err(LoopControllerError::ModelAdapter(
                ModelAdapterError::ResolvedBindingMismatch { field: "route" }
            ))
        ),
        "{result:?}"
    );
    assert!(transport.sends.lock().unwrap().is_empty());
    assert_eq!(controller.budget(), &before);
    assert_eq!(controller.task_run().attempts.len(), 1);
    assert_eq!(controller.status(), steerbox::domain::LoopStatus::Failed);
    assert!(store.read_all().unwrap().is_empty());
    assert!(store.read_failures().unwrap().is_empty());
}

#[test]
fn resolved_routed_rejects_second_hop_reusing_first_fallback_route_id() {
    let directory = TestDirectory::new();
    let (primary, entry) = resolved_fixture_for(
        "logical-model",
        "primary",
        vec!["backup-model".into(), "last-model".into()],
    );
    let (backup, first) = resolved_fixture_for("backup-model", "fallback-1", vec![]);
    let (last, duplicate) = resolved_fixture_for("last-model", "fallback-1", vec![]);
    let failed = FakeTransport::failing();
    let rejected = FakeTransport::valid();
    let store = ModelCallStore::open(directory.model_calls()).unwrap();
    let mut controller = controller_with_budget(
        &directory,
        vec![".".into()],
        LoopBudget::new(3, 0, 3, 3, 0, 3, 3, 3),
    )
    .with_model_call_store(store.clone());
    let before = controller.budget().clone();
    let mut resolved = Vec::new();
    let result = controller.run_resolved_routed_model_step(&entry, "reuse", |_, model| {
        resolved.push(model.to_owned());
        let (pack, route, transport, step) = match model {
            "logical-model" => (&primary, &entry, &failed, "reuse"),
            "backup-model" => (&backup, &first, &failed, "reuse:fallback:1"),
            "last-model" => (&last, &duplicate, &rejected, "reuse:fallback:2"),
            _ => panic!("unexpected model: {model}"),
        };
        let mut candidate =
            allowlist_resolved_candidate(pack.clone(), route.clone(), transport.clone());
        candidate.request.step_id = step.into();
        Ok(candidate)
    });

    assert!(
        matches!(
            result,
            Err(LoopControllerError::ModelAdapter(
                ModelAdapterError::ResolvedBindingMismatch {
                    field: "fallback_boundary"
                }
            ))
        ),
        "{result:?}"
    );
    assert_eq!(resolved, ["logical-model", "backup-model", "last-model"]);
    assert_eq!(failed.sends.lock().unwrap().len(), 2);
    assert!(rejected.sends.lock().unwrap().is_empty());
    let run = controller.task_run();
    assert_eq!(controller.status(), steerbox::domain::LoopStatus::Failed);
    assert_eq!(run.status, steerbox::domain::TaskRunStatus::Failed);
    assert_eq!(run.attempts.len(), 2);
    assert_eq!(
        run.attempts[1].status,
        steerbox::domain::AttemptStatus::Failed
    );
    assert_eq!(run.budget.steps_used, before.steps_used + 2);
    assert_eq!(run.budget.model_calls_used, before.model_calls_used + 2);
    assert_eq!(run.budget.attempts_used, before.attempts_used + 1);
    assert_eq!(&run.budget, controller.budget());
    assert!(store.read_all().unwrap().is_empty());
    let failures = store.read_failures().unwrap();
    assert_eq!(failures.len(), 2);
    assert_eq!(failures[0].model_id, "logical-model");
    assert_eq!(failures[1].model_id, "backup-model");
    assert_eq!(failures[1].route_decision_id, "fallback-1");
}

#[test]
fn resolved_routed_consecutive_fallbacks_keep_unique_attempts_in_one_loop() {
    use steerbox::domain::{AttemptReason, AttemptStatus, LoopStatus, TaskRunStatus};

    let directory = TestDirectory::new();
    let mut controller = controller_with_budget(
        &directory,
        vec![".".into()],
        LoopBudget::new(4, 0, 4, 3, 0, 4, 4, 4),
    )
    .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());
    let initial_id = controller.task_run().attempts[0].attempt_id.clone();
    let run_step = |controller: &mut ReadOnlyLoopController, step: &str, backup: FakeTransport| {
        let (pack, route) = resolved_fixture_for(
            "logical-model",
            &format!("{step}-primary"),
            vec!["backup-model".into()],
        );
        let (child_pack, child_route) =
            resolved_fixture_for("backup-model", "shared-backup", vec![]);
        let primary = FakeTransport::failing();
        let decision = controller
            .run_resolved_routed_model_step(&route, step, |_, model| {
                let (pack, route, transport, id) = match model {
                    "logical-model" => (&pack, &route, &primary, step.to_owned()),
                    "backup-model" => (
                        &child_pack,
                        &child_route,
                        &backup,
                        format!("{step}:fallback:1"),
                    ),
                    _ => panic!("unexpected model: {model}"),
                };
                let mut candidate =
                    allowlist_resolved_candidate(pack.clone(), route.clone(), transport.clone());
                candidate.request.step_id = id;
                Ok(candidate)
            })
            .unwrap();
        assert_eq!(primary.sends.lock().unwrap().len(), 1);
        assert_eq!(backup.sends.lock().unwrap().len(), 1);
        decision
    };

    assert_eq!(
        run_step(&mut controller, "first", FakeTransport::valid()),
        ModelDecision::ContinueObservation
    );
    let run = controller.task_run();
    assert_eq!(controller.status(), LoopStatus::Running);
    assert_eq!(run.status, TaskRunStatus::Running);
    assert_eq!(run.attempts.len(), 2);
    assert_eq!(run.attempts[0].status, AttemptStatus::Failed);
    assert_eq!(run.attempts[1].status, AttemptStatus::Running);
    let first_id = run.attempts[1].attempt_id.clone();
    assert_ne!(first_id, initial_id);
    assert_eq!(run.current_attempt_id.as_ref(), Some(&first_id));
    assert_eq!(
        run.attempts[1].parent_attempt_id.as_ref(),
        Some(&initial_id)
    );

    let complete = FakeTransport::with_decision_content(
        r#"{"decision":"complete_loop","summary":"second fallback done"}"#.into(),
    );
    assert_eq!(
        run_step(&mut controller, "second", complete),
        ModelDecision::CompleteLoop
    );
    let run = controller.task_run();
    assert_eq!(controller.status(), LoopStatus::Completed);
    assert_eq!(run.status, TaskRunStatus::Succeeded);
    let [root, first, second] = run.attempts.as_slice() else {
        panic!("expected the initial attempt and two fallback attempts");
    };
    assert_eq!(root.attempt_id, initial_id);
    assert_eq!(root.parent_attempt_id, None);
    assert_eq!(first.attempt_id, first_id);
    assert_ne!(second.attempt_id, initial_id);
    assert_ne!(second.attempt_id, first_id);
    assert_eq!(run.current_attempt_id.as_ref(), Some(&second.attempt_id));
    assert_eq!(first.reason, AttemptReason::Fallback);
    assert_eq!(second.reason, AttemptReason::Fallback);
    assert_eq!(first.parent_attempt_id.as_ref(), Some(&initial_id));
    assert_eq!(second.parent_attempt_id.as_ref(), Some(&first_id));
    assert_eq!(root.status, AttemptStatus::Failed);
    assert_eq!(first.status, AttemptStatus::Failed);
    assert_eq!(second.status, AttemptStatus::Succeeded);
    let switches: Vec<_> = EventLog::open(directory.events())
        .unwrap()
        .read_all()
        .unwrap()
        .into_iter()
        .filter(|event| event.event_type == "model_route_fallback")
        .collect();
    assert_eq!(switches.len(), 2);
    assert_ne!(switches[0].event_id, switches[1].event_id);
    assert!(first.evidence_refs.contains(&switches[0].event_id));
    assert!(second.evidence_refs.contains(&switches[1].event_id));
}

#[test]
fn resolved_routed_two_hops_succeed_after_two_transport_failures() {
    assert_resolved_routed_two_hops(true);
}

#[test]
fn resolved_routed_two_hops_exhaust_chain_after_three_transport_failures() {
    assert_resolved_routed_two_hops(false);
}

fn assert_resolved_routed_two_hops(last_succeeds: bool) {
    use steerbox::domain::{AttemptReason, AttemptStatus, LoopStatus, TaskRunStatus};

    let directory = TestDirectory::new();
    let models = ["logical-model", "backup-model", "last-model"];
    let routes = ["route-primary", "route-backup", "route-last"];
    let steps = ["two-hop", "two-hop:fallback:1", "two-hop:fallback:2"];
    let fixtures = [
        resolved_fixture_for(
            models[0],
            routes[0],
            vec![models[1].into(), models[2].into()],
        ),
        resolved_fixture_for(models[1], routes[1], vec![]),
        resolved_fixture_for(models[2], routes[2], vec![]),
    ];
    let transports = [
        FakeTransport::failing(),
        FakeTransport::failing(),
        if last_succeeds {
            FakeTransport::with_decision_content(
                r#"{"decision":"complete_loop","summary":"last model done"}"#.into(),
            )
        } else {
            FakeTransport::failing()
        },
    ];
    let mut controller = controller_with_budget(
        &directory,
        vec![".".into()],
        LoopBudget::new(3, 0, 3, 3, 0, 3, 3, 3),
    )
    .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());
    let before = controller.budget().clone();
    let mut resolved = 0usize;
    let result =
        controller.run_resolved_routed_model_step(&fixtures[0].1, steps[0], |from, model| {
            let i = resolved;
            assert_eq!(model, models[i]);
            assert_eq!(from.route_decision_id, routes[i.saturating_sub(1)]);
            resolved += 1;
            let (pack, route) = &fixtures[i];
            let mut candidate =
                allowlist_resolved_candidate(pack.clone(), route.clone(), transports[i].clone());
            candidate.request.step_id = steps[i].into();
            Ok(candidate)
        });

    let run = controller.task_run();
    if last_succeeds {
        assert_eq!(result.unwrap(), ModelDecision::CompleteLoop);
        assert_eq!(controller.status(), LoopStatus::Completed);
        assert_eq!(run.status, TaskRunStatus::Succeeded);
    } else {
        assert!(matches!(
            result,
            Err(LoopControllerError::ModelAdapter(
                ModelAdapterError::Provider {
                    class: steerbox::provider_adapter::ProviderErrorClass::Transport,
                }
            ))
        ));
        assert_eq!(controller.status(), LoopStatus::Failed);
        assert_eq!(run.status, TaskRunStatus::Failed);
    }
    assert_eq!(resolved, 3);
    assert_eq!(controller.budget().steps_used, before.steps_used + 3);
    assert_eq!(
        controller.budget().model_calls_used,
        before.model_calls_used + 3
    );
    assert_eq!(controller.budget().attempts_used, before.attempts_used + 2);
    assert_eq!(&run.budget, controller.budget());
    assert_eq!(run.attempts.len(), 3);
    assert_eq!(run.attempts[0].reason, AttemptReason::Initial);
    assert_eq!(run.attempts[0].parent_attempt_id, None);

    let store = ModelCallStore::open(directory.model_calls()).unwrap();
    let failures = store.read_failures().unwrap();
    let successes = store.read_all().unwrap();
    assert_eq!(successes.len(), usize::from(last_succeeds));
    assert_eq!(failures.len(), 3 - successes.len());
    let events = EventLog::open(directory.events())
        .unwrap()
        .read_all()
        .unwrap();
    let by_type = |kind: &str| {
        events
            .iter()
            .filter(|e| e.event_type == kind)
            .collect::<Vec<_>>()
    };
    let hops = by_type("model_route_fallback");
    let started = by_type("model_call_started");
    let failed = by_type("model_call_failed");
    let completed = by_type("model_call_completed");
    let stopped = by_type("model_adaptation_stopped");
    assert_eq!(hops.len(), 2);
    assert_eq!(started.len(), 3);
    assert_eq!(failed.len(), failures.len());
    assert_eq!(completed.len(), successes.len());
    assert_eq!(by_type("loop_failed").len(), usize::from(!last_succeeds));
    assert_eq!(stopped.len(), usize::from(!last_succeeds));
    if !last_succeeds {
        assert_eq!(stopped[0].payload["reason"], "fallback_chain_exhausted");
        assert_eq!(stopped[0].payload["route_decision_id"], routes[0]);
    }

    for (i, attempt) in run.attempts.iter().enumerate() {
        assert_eq!(transports[i].sends.lock().unwrap().len(), 1);
        assert_eq!(attempt.attempt_no, (i + 1) as u32);
        assert_eq!(attempt.route_decision_id.as_deref(), Some(routes[i]));
        let pack_id = &fixtures[i].0.metadata().prompt_pack_id;
        assert_eq!(started[i].attempt_id.as_ref(), Some(&attempt.attempt_id));
        assert_eq!(started[i].payload["model_id"], models[i]);
        assert_eq!(started[i].payload["route_decision_id"], routes[i]);
        assert_eq!(started[i].payload["resolved_prompt_pack_id"], *pack_id);
        if i > 0 {
            let parent = &run.attempts[i - 1].attempt_id;
            assert_eq!(attempt.reason, AttemptReason::Fallback);
            assert_eq!(attempt.parent_attempt_id.as_ref(), Some(parent));
            let hop = hops[i - 1];
            assert_eq!(hop.attempt_id.as_ref(), Some(&attempt.attempt_id));
            assert_eq!(hop.payload["parent_attempt_id"], *parent);
            assert_eq!(hop.payload["attempt_no"], attempt.attempt_no);
            assert_eq!(hop.payload["from_route_decision_id"], routes[i - 1]);
            assert_eq!(hop.payload["to_route_decision_id"], routes[i]);
            assert_eq!(hop.payload["from_model"], models[i - 1]);
            assert_eq!(hop.payload["to_model"], models[i]);
            assert_eq!(hop.payload["attempted_models"], json!(&models[..i]));
            assert_eq!(hop.payload["error_class"], "transport");
        }

        let call_id = format!("call-loop-model-audit-{}", steps[i]);
        assert_eq!(started[i].payload["model_call_id"], call_id);
        let event = if i < failures.len() {
            assert_eq!(attempt.status, AttemptStatus::Failed);
            let record = &failures[i];
            assert_eq!(record.failure_class, "transport");
            assert_eq!(record.model_call_id, call_id);
            assert_eq!(failed[i].payload["model_call_id"], record.model_call_id);
            assert_eq!(record.model_id, models[i]);
            assert_eq!(record.route_decision_id, routes[i]);
            assert_eq!(&record.resolved_prompt_pack_id, pack_id);
            assert!(attempt.evidence_refs.contains(&failed[i].event_id));
            failed[i]
        } else {
            assert_eq!(attempt.status, AttemptStatus::Succeeded);
            let record = &successes[0];
            assert_eq!(record.model_call_id, call_id);
            assert_eq!(record.model_id, models[i]);
            assert_eq!(record.route_decision_id, routes[i]);
            assert_eq!(&record.resolved_prompt_pack_id, pack_id);
            assert_eq!(completed[0].payload["model_call_id"], call_id);
            completed[0]
        };
        assert_eq!(event.attempt_id.as_ref(), Some(&attempt.attempt_id));
        assert_eq!(event.payload["route_decision_id"], routes[i]);
    }
}

#[test]
fn resolved_routed_step_budget_exhaustion_blocks_fallback_resolution_and_attempt() {
    assert_resolved_routed_budget_blocks_fallback(1, 2, BudgetKind::Steps);
}

#[test]
fn resolved_routed_model_call_budget_exhaustion_blocks_fallback_resolution_and_attempt() {
    assert_resolved_routed_budget_blocks_fallback(2, 1, BudgetKind::ModelCalls);
}

fn assert_resolved_routed_budget_blocks_fallback(
    max_steps: u32,
    max_model_calls: u32,
    exhausted: BudgetKind,
) {
    let directory = TestDirectory::new();
    let (primary_pack, primary_route) = resolved_fixture_for(
        "logical-model",
        "route-primary",
        vec!["backup-model".into()],
    );
    let (fallback_pack, fallback_route) =
        resolved_fixture_for("backup-model", "route-backup", vec![]);
    let transport = FakeTransport::failing();
    let sends = transport.sends.clone();
    let store = ModelCallStore::open(directory.model_calls()).unwrap();
    let mut controller = controller_with_budget(
        &directory,
        vec![".".into()],
        LoopBudget::new(max_steps, 0, max_model_calls, 2, 0, 2, 2, 2),
    )
    .with_model_call_store(store.clone());
    let mut resolved_models = Vec::new();

    let result = controller.run_resolved_routed_model_step(
        &primary_route,
        "step-fallback-budget",
        |route, model| {
            resolved_models.push(model.to_owned());
            let (pack, route) = if model == "logical-model" {
                (primary_pack.clone(), route.clone())
            } else {
                (fallback_pack.clone(), fallback_route.clone())
            };
            Ok(steerbox::loop_controller::ResolvedProviderCandidate {
                request: token_budget_request(&pack, "step-fallback-budget"),
                pack,
                route,
                adapter: Box::new(ProviderModelAdapter::new(
                    OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport.clone()),
                    None,
                )),
            })
        },
    );

    assert!(
        matches!(result, Err(LoopControllerError::BudgetExhausted(kind)) if kind == exhausted),
        "expected {exhausted:?} exhaustion, got {result:?}"
    );
    assert_eq!(sends.lock().unwrap().len(), 1);
    assert_eq!(controller.budget().steps_used, 1);
    assert_eq!(controller.budget().model_calls_used, 1);
    assert_eq!(&controller.task_run().budget, controller.budget());
    let failures = store.read_failures().unwrap();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].model_id, "logical-model");
    assert_eq!(
        (
            resolved_models,
            controller.task_run().attempts.len(),
            controller.budget().attempts_used,
        ),
        (vec!["logical-model".to_owned()], 1, 1),
        "budget exhaustion must stop before resolving or creating a fallback attempt"
    );
}

#[test]
fn resolved_routed_retryable_failure_without_fallback_is_audited() {
    let directory = TestDirectory::new();
    let (pack, route) = resolved_fixture_for("logical-model", "route-no-fallback", vec![]);
    let transport = FakeTransport::failing();
    let sends = transport.sends.clone();
    let mut controller = controller_with_budget(
        &directory,
        vec![".".into()],
        LoopBudget::new(4, 0, 2, 2, 0, 2, 2, 2),
    )
    .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());

    let result = controller.run_resolved_routed_model_step(
        &route,
        "step-no-fallback",
        |candidate_route, model_id| {
            assert_eq!(model_id, "logical-model");
            Ok(allowlist_resolved_candidate(
                pack.clone(),
                candidate_route.clone(),
                transport.clone(),
            ))
        },
    );

    assert!(matches!(
        result,
        Err(LoopControllerError::ModelAdapter(
            ModelAdapterError::Provider {
                class: steerbox::provider_adapter::ProviderErrorClass::Transport,
            }
        ))
    ));
    assert_eq!(sends.lock().unwrap().len(), 1);
    assert_eq!(controller.status(), steerbox::domain::LoopStatus::Failed);
    let events = EventLog::open(directory.events())
        .unwrap()
        .read_all()
        .unwrap();
    let stopped = events
        .iter()
        .find(|event| event.event_type == "model_adaptation_stopped")
        .expect("exhausted fallback chain records a stop event");
    assert_eq!(
        stopped.payload,
        json!({
            "route_decision_id": "route-no-fallback",
            "step_id": "step-no-fallback",
            "action": "stop",
            "reason": "fallback_chain_exhausted",
            "status": "retryable",
            "signal": "provider_unavailable",
        })
    );
}

#[test]
fn resolved_routed_decision_rejection_keeps_failure_audit_without_fallback_or_upgrade() {
    for (content, reason) in [
        (
            "fixture-response-body-not-json",
            DecisionOutputRejection::JsonSyntaxInvalid,
        ),
        (
            r#"{"decision":"complete_loop","summary":"fixture-response-body","action":{"schema_version":1,"action_id":"action-1","tool_id":"git_status","parameters":{"shell":"fixture-response-body"},"path_scope":{"root":"/workspace","allowed_paths":["README.md"]},"verification":{"verifier_tool_id":"verify","parameters":{"path":"README.md"}}}}"#,
            DecisionOutputRejection::ActionRejected,
        ),
    ] {
        let directory = TestDirectory::new();
        let (pack, route) = resolved_fixture_for(
            "logical-model",
            "route-primary",
            vec!["backup-model".into()],
        );
        let transport = FakeTransport::with_decision_content(content.into());
        let sends = Arc::clone(&transport.sends);
        let mut controller = controller_with_budget(
            &directory,
            vec![".".into()],
            LoopBudget::new(4, 0, 2, 2, 0, 2, 2, 2),
        )
        .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());
        let mut resolutions = 0;
        let result = controller.run_resolved_routed_model_step(
            &route,
            "step-decision-rejection",
            |candidate_route, model_id| {
                resolutions += 1;
                assert_eq!(model_id, "logical-model");
                Ok(steerbox::loop_controller::ResolvedProviderCandidate {
                    adapter: Box::new(ProviderModelAdapter::new(
                        OpenAiCompatibleAdapter::new(
                            "fixture-provider",
                            BASE_URL,
                            transport.clone(),
                        ),
                        None,
                    )),
                    request: ModelRequest {
                        model_id: pack.model_id().into(),
                        goal_id: "goal-model-audit".into(),
                        loop_run_id: "loop-model-audit".into(),
                        step_id: "step-decision-rejection".into(),
                        objective: pack.objective().into(),
                        observation: pack.observation().into(),
                    },
                    pack: pack.clone(),
                    route: candidate_route.clone(),
                })
            },
        );
        assert!(matches!(
            result,
            Err(LoopControllerError::ModelAdapter(
                ModelAdapterError::DecisionOutputRejected { reason: actual }
            )) if actual == reason
        ));
        assert_eq!(resolutions, 1);
        assert_eq!(sends.lock().unwrap().len(), 1);
        assert_eq!(controller.task_run().attempts.len(), 1);
        let store = ModelCallStore::open(directory.model_calls()).unwrap();
        assert!(store.read_all().unwrap().is_empty());
        let failures = store.read_failures().unwrap();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].failure_stage, "provider_response");
        assert_eq!(failures[0].failure_class, "response_unmappable");
        let events = EventLog::open(directory.events())
            .unwrap()
            .read_all()
            .unwrap();
        let quality = events
            .iter()
            .find(|event| event.event_type == "model_quality_assessed")
            .expect("failure quality assessment exists");
        assert_eq!(quality.payload["status"], "failed");
        assert_eq!(quality.payload["signal"], "insufficient_evidence");
        assert!(!events
            .iter()
            .any(|event| event.event_type == "model_route_fallback"));
        assert!(!serde_json::to_string(&failures)
            .unwrap()
            .contains("fixture-response-body"));
        assert!(!serde_json::to_string(&events)
            .unwrap()
            .contains("fixture-response-body"));
    }
}

#[test]
fn resolved_routed_primary_resolver_failure_closes_without_send() {
    assert_resolved_routed_candidate_failure(false, false, false);
}

#[test]
fn resolved_routed_primary_binding_failure_closes_without_send() {
    assert_resolved_routed_candidate_failure(false, true, false);
}

#[test]
fn resolved_routed_fallback_resolver_failure_closes_without_child_attempt() {
    assert_resolved_routed_candidate_failure(true, false, false);
}

#[test]
fn resolved_routed_binding_failure_does_not_create_child_attempt() {
    assert_resolved_routed_candidate_failure(true, true, false);
}

#[test]
fn resolved_routed_candidate_close_audit_failure_blocks_resend_after_repair() {
    for fallback in [false, true] {
        for binding in [false, true] {
            assert_resolved_routed_candidate_failure(fallback, binding, true);
        }
    }
}

fn assert_resolved_routed_candidate_failure(fallback: bool, binding: bool, fail_close_audit: bool) {
    let directory = TestDirectory::new();
    let (primary_pack, primary_route) = resolved_fixture_for(
        "logical-model",
        "route-primary",
        vec!["backup-model".into(), "third-model".into()],
    );
    let (fallback_pack, fallback_route) =
        resolved_fixture_for("backup-model", "route-backup", vec![]);
    let primary_transport = FakeTransport::failing();
    let primary_sends = primary_transport.sends.clone();
    let fallback_transport = FakeTransport::valid();
    let fallback_sends = fallback_transport.sends.clone();
    let store = ModelCallStore::open(directory.model_calls()).unwrap();
    let mut controller = controller_with_budget(
        &directory,
        vec![".".into()],
        LoopBudget::new(4, 0, 4, 4, 0, 4, 4, 4),
    )
    .with_model_call_store(store.clone());
    let budget_before = controller.budget().clone();
    let initial_attempt = controller.task_run().attempts[0].clone();
    let saved_events = directory.path.join("saved-events.jsonl");
    let mut resolved_models = Vec::new();
    let mut events_before_close = Vec::new();
    let mut failures_before_close = Vec::new();
    let rejected_model = if fallback {
        "backup-model"
    } else {
        "logical-model"
    };

    let result = controller.run_resolved_routed_model_step(
        &primary_route,
        "step-resolved-binding-failure",
        |route, model_id| {
            resolved_models.push(model_id.to_owned());
            assert_ne!(
                model_id, "third-model",
                "must not skip a rejected candidate"
            );
            if model_id == rejected_model {
                events_before_close = EventLog::open(directory.events())
                    .unwrap()
                    .read_all()
                    .unwrap();
                failures_before_close = store.read_failures().unwrap();
                if fail_close_audit {
                    fs::rename(directory.events(), &saved_events).unwrap();
                    fs::create_dir(directory.events()).unwrap();
                }
                if !binding {
                    return Err(LoopControllerError::ModelAdapterNotFound(model_id.into()));
                }
            }
            let pack = if model_id == "logical-model" {
                primary_pack.clone()
            } else {
                fallback_pack.clone()
            };
            let mut candidate_route = if model_id == "logical-model" {
                route.clone()
            } else {
                fallback_route.clone()
            };
            if binding && fallback && model_id == rejected_model {
                candidate_route.selected_model = "wrong-model".into();
            }
            Ok(steerbox::loop_controller::ResolvedProviderCandidate {
                adapter: Box::new(ProviderModelAdapter::new(
                    OpenAiCompatibleAdapter::new(
                        "fixture-provider",
                        BASE_URL,
                        if model_id == "logical-model" {
                            primary_transport.clone()
                        } else {
                            fallback_transport.clone()
                        },
                    ),
                    None,
                )),
                request: ModelRequest {
                    model_id: if binding && !fallback {
                        "wrong-model".into()
                    } else {
                        pack.model_id().into()
                    },
                    goal_id: "goal-model-audit".into(),
                    loop_run_id: "loop-model-audit".into(),
                    step_id: "step-resolved-binding-failure".into(),
                    objective: pack.objective().into(),
                    observation: pack.observation().into(),
                },
                pack,
                route: candidate_route,
            })
        },
    );

    let error = result.expect_err("candidate rejection must fail the routed run");
    if fail_close_audit {
        match error {
            LoopControllerError::EventLog(steerbox::event_log::EventLogError::Io(error)) => {
                assert_eq!(error.kind(), std::io::ErrorKind::IsADirectory);
            }
            other => panic!("closure audit error must take precedence: {other:?}"),
        }
    } else if binding && fallback {
        assert!(
            matches!(
                error,
                LoopControllerError::ModelContract(
                    steerbox::model_contracts::ModelContractError::InvalidField {
                        field: "selected_model",
                        reason: "must be present in candidate_models",
                    }
                )
            ),
            "original candidate contract error must be retained: {error:?}"
        );
    } else if binding {
        assert!(
            matches!(
                error,
                LoopControllerError::ModelAdapter(ModelAdapterError::ResolvedBindingMismatch {
                    field: "request_model_id"
                })
            ),
            "original binding field must be retained: {error:?}"
        );
    } else {
        assert!(
            matches!(&error, LoopControllerError::ModelAdapterNotFound(model)
            if model == rejected_model),
            "original resolver model must be retained: {error:?}"
        );
    }
    assert_eq!(
        resolved_models,
        if fallback {
            vec!["logical-model", "backup-model"]
        } else {
            vec!["logical-model"]
        }
    );
    assert_eq!(primary_sends.lock().unwrap().len(), usize::from(fallback));
    assert!(fallback_sends.lock().unwrap().is_empty());
    let mut expected_budget = budget_before;
    expected_budget.steps_used += u32::from(fallback);
    expected_budget.model_calls_used += u32::from(fallback);
    assert_eq!(controller.budget(), &expected_budget);
    assert_eq!(controller.task_run().budget, expected_budget);
    assert_eq!(controller.status(), steerbox::domain::LoopStatus::Failed);
    assert_eq!(
        controller.task_run().status,
        steerbox::domain::TaskRunStatus::Failed
    );
    assert!(controller.task_run().finished_at.is_some());
    assert_eq!(controller.task_run().attempts.len(), 1);
    let attempt = &controller.task_run().attempts[0];
    assert_eq!(attempt.attempt_id, initial_attempt.attempt_id);
    assert_eq!(attempt.parent_attempt_id, initial_attempt.parent_attempt_id);
    assert_eq!(attempt.reason, initial_attempt.reason);
    assert_eq!(attempt.status, steerbox::domain::AttemptStatus::Failed);
    assert_eq!(attempt.artifact_refs, initial_attempt.artifact_refs);
    for evidence in &initial_attempt.evidence_refs {
        assert!(attempt.evidence_refs.contains(evidence));
    }
    assert!(store.read_all().unwrap().is_empty());
    assert_eq!(store.read_failures().unwrap(), failures_before_close);
    assert_eq!(failures_before_close.len(), usize::from(fallback));
    if fallback {
        let failure = &failures_before_close[0];
        assert_eq!(failure.model_id, "logical-model");
        assert_eq!(failure.route_decision_id, "route-primary");
        assert_eq!(failure.failure_stage, "provider_invocation");
        assert_eq!(failure.failure_class, "transport");
        let failure_event = events_before_close
            .iter()
            .find(|event| event.event_type == "model_call_failed")
            .unwrap();
        assert!(attempt.evidence_refs.contains(&failure_event.event_id));
    }

    if fail_close_audit {
        fs::rename(directory.events(), directory.path.join("blocked-events")).unwrap();
        fs::rename(saved_events, directory.events()).unwrap();
        let retry_transport = FakeTransport::valid();
        let retry_sends = retry_transport.sends.clone();
        let adapter = ProviderModelAdapter::new(
            OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, retry_transport),
            None,
        );
        assert!(matches!(
            controller.run_resolved_model_step(
                &adapter,
                token_budget_request(&primary_pack, "after-audit-repair"),
                &primary_pack,
                &primary_route,
                "after-audit-repair",
            ),
            Err(LoopControllerError::Terminal)
        ));
        assert!(retry_sends.lock().unwrap().is_empty());
        assert_eq!(controller.budget(), &expected_budget);
        assert_eq!(controller.task_run().attempts.len(), 1);
        assert_eq!(store.read_failures().unwrap(), failures_before_close);
        assert!(store.read_all().unwrap().is_empty());
    }
    let events = EventLog::open(directory.events())
        .unwrap()
        .read_all()
        .unwrap();
    assert_eq!(
        serde_json::to_value(&events[..events_before_close.len()]).unwrap(),
        serde_json::to_value(&events_before_close).unwrap(),
    );
    assert_eq!(
        events.len(),
        events_before_close.len() + usize::from(!fail_close_audit)
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type == "loop_failed")
            .count(),
        usize::from(!fail_close_audit)
    );
    for forbidden in [
        "model_route_fallback",
        "loop_completed",
        "model_call_completed",
    ] {
        assert!(events.iter().all(|event| event.event_type != forbidden));
    }
}

#[test]
fn resolved_routed_action_is_not_retried_or_executed_without_action_runtime() {
    let directory = TestDirectory::new();
    let workspace = directory.path.join("workspace");
    fs::create_dir(&workspace).unwrap();
    let file = workspace.join("README.md");
    fs::write(&file, "# Before\n").unwrap();
    let before = fs::read_to_string(&file).unwrap();
    let (primary_pack, primary_route) = resolved_fixture_for(
        "logical-model",
        "route-action-primary",
        vec!["backup-model".into()],
    );
    let (fallback_pack, fallback_route) =
        resolved_fixture_for("backup-model", "route-action-backup", vec![]);
    let action = json!({
        "schema_version": 1,
        "action_id": "action-routed-no-runtime",
        "tool_id": "edit_markdown",
        "parameters": {
            "path": "README.md",
            "expected": "# Before\n",
            "replacement": "# After\n"
        },
        "path_scope": {
            "root": workspace.display().to_string(),
            "allowed_paths": ["README.md"]
        },
        "verification": {
            "verifier_tool_id": "markdown_link_check",
            "parameters": {"path": "README.md"}
        }
    });
    let action_content = json!({
        "decision": "continue_observation",
        "summary": "action requires an explicit runtime",
        "action": action
    })
    .to_string();
    let mut controller = controller_with_budget(
        &directory,
        vec![".".into()],
        LoopBudget::new(4, 4, 2, 2, 0, 2, 2, 2),
    )
    .with_model_call_store(ModelCallStore::open(directory.model_calls()).unwrap());

    let result = controller.run_resolved_routed_model_step(
        &primary_route,
        "step-routed-action-no-runtime",
        |route, model_id| {
            let (pack, candidate_route, transport) = if model_id == "logical-model" {
                (
                    primary_pack.clone(),
                    route.clone(),
                    FakeTransport::with_decision_content(action_content.clone()),
                )
            } else {
                (
                    fallback_pack.clone(),
                    fallback_route.clone(),
                    FakeTransport::valid(),
                )
            };
            Ok(steerbox::loop_controller::ResolvedProviderCandidate {
                adapter: Box::new(ProviderModelAdapter::new(
                    OpenAiCompatibleAdapter::new("fixture-provider", BASE_URL, transport),
                    None,
                )),
                request: ModelRequest {
                    model_id: pack.model_id().into(),
                    goal_id: "goal-model-audit".into(),
                    loop_run_id: "loop-model-audit".into(),
                    step_id: "step-routed-action-no-runtime".into(),
                    objective: pack.objective().into(),
                    observation: pack.observation().into(),
                },
                pack,
                route: candidate_route,
            })
        },
    );

    assert!(result.is_err(), "action without runtime must fail closed");
    assert_eq!(fs::read_to_string(&file).unwrap(), before);
    assert_eq!(controller.task_run().attempts.len(), 1);
    assert!(controller.task_run().attempts[0].status.is_terminal());

    let records = ModelCallStore::open(directory.model_calls())
        .unwrap()
        .read_all()
        .unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].tool_call_count, 0);
    assert_eq!(records[0].verification_status, "not_run");
    assert_eq!(records[0].error_class.as_deref(), Some("model_adapter"));

    let events = EventLog::open(directory.events())
        .unwrap()
        .read_all()
        .unwrap();
    assert!(events
        .iter()
        .all(|event| event.event_type != "model_route_fallback"));
    assert!(events
        .iter()
        .all(|event| event.event_type != "model_action_started"));
    assert!(events
        .iter()
        .all(|event| event.event_type != "model_action_verified"));
}

mod routed_stage_audit {
    use super::*;
    use steerbox::domain::{AttemptLineageError, AttemptStatus, LoopStatus, TaskRunStatus};
    use steerbox::provider_adapter::ProviderErrorClass;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Branch {
        ChainExhausted,
        AttemptBudget,
        StepBudget,
        FallbackSelected,
        NonRetryableClose,
    }

    #[derive(Clone)]
    struct BlockStageAudit {
        events: PathBuf,
        saved_events: PathBuf,
    }

    impl BlockStageAudit {
        fn block(&self) -> std::io::Result<()> {
            fs::rename(&self.events, &self.saved_events)?;
            fs::create_dir(&self.events)
        }

        fn restore(&self) {
            fs::remove_dir(&self.events).unwrap();
            fs::rename(&self.saved_events, &self.events).unwrap();
        }
    }

    impl ProgressSink for BlockStageAudit {
        fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
            if event.subject == ProgressSubject::Step && event.status == ProgressStatus::Failed {
                self.block()?;
            }
            Ok(())
        }
    }

    #[test]
    fn exhausted_chain_preserves_provider_and_audit_errors() {
        assert_stage_failure(Branch::ChainExhausted);
    }

    #[test]
    fn attempt_budget_stop_preserves_budget_and_audit_errors() {
        assert_stage_failure(Branch::AttemptBudget);
    }

    #[test]
    fn step_budget_stop_preserves_budget_and_audit_errors() {
        assert_stage_failure(Branch::StepBudget);
    }

    #[test]
    fn fallback_selection_closes_child_and_preserves_provider_and_audit_errors() {
        assert_stage_failure(Branch::FallbackSelected);
    }

    #[test]
    fn upgrade_close_preserves_provider_and_failure_store_diagnostics() {
        let directory = TestDirectory::new();
        let store = ModelCallStore::open(directory.model_calls()).unwrap();
        fs::create_dir(directory.model_calls().with_extension("failures.jsonl")).unwrap();
        let mut controller =
            upgrade_controller(&directory, LoopBudget::new(2, 0, 2, 2, 0, 2, 2, 2))
                .with_model_call_store(store)
                .with_progress_sink(BlockStageAudit {
                    events: directory.events(),
                    saved_events: directory.path.join("upgrade-before-close.jsonl"),
                });
        let transport = FakeTransport::failing();
        let sends = transport.sends.clone();
        let error = controller
            .run_resolved_upgrade_model_step(
                primary_upgrade_candidate(&effect_upgrade_config(true), transport),
                "step-upgrade",
                |_| panic!("failed response cannot be evaluated"),
                |_, _| panic!("failed audit cannot upgrade"),
            )
            .unwrap_err();
        let LoopControllerError::StopConditionAuditFailed {
            original_error,
            audit_error,
        } = error
        else {
            panic!("missing upgrade close context: {error:?}");
        };
        assert!(matches!(*audit_error, LoopControllerError::EventLog(_)));
        let LoopControllerError::StopConditionAuditFailed {
            original_error,
            audit_error,
        } = *original_error
        else {
            panic!("missing failure store context");
        };
        assert!(matches!(
            *audit_error,
            LoopControllerError::ModelCallStore(_)
        ));
        assert!(matches!(
            *original_error,
            LoopControllerError::ModelAdapter(ModelAdapterError::Provider {
                class: ProviderErrorClass::Transport
            })
        ));
        assert_eq!(controller.status(), LoopStatus::Failed);
        assert_eq!(controller.task_run().status, TaskRunStatus::Failed);
        assert_eq!(controller.task_run().attempts.len(), 1);
        assert_eq!(sends.lock().unwrap().len(), 1);
    }

    #[test]
    fn non_retryable_decision_rejection_preserves_original_and_close_audit_errors() {
        assert_stage_failure(Branch::NonRetryableClose);
    }

    fn assert_stage_failure(branch: Branch) {
        let directory = TestDirectory::new();
        let blocker = BlockStageAudit {
            events: directory.events(),
            saved_events: directory.path.join("routed-stage-events.jsonl"),
        };
        let chain = if branch == Branch::ChainExhausted {
            vec![]
        } else {
            vec!["backup-model".into()]
        };
        let (primary_pack, route) = resolved_fixture_for("logical-model", "route-primary", chain);
        let (backup_pack, backup_route) =
            resolved_fixture_for("backup-model", "route-backup", vec![]);
        let primary = if branch == Branch::NonRetryableClose {
            FakeTransport::with_decision_content("fixture-private-body-not-json".into())
        } else {
            FakeTransport::failing()
        };
        let backup = FakeTransport::valid();
        let steps = if branch == Branch::StepBudget { 1 } else { 2 };
        let attempts = if branch == Branch::AttemptBudget {
            1
        } else {
            2
        };
        let store = ModelCallStore::open(directory.model_calls()).unwrap();
        let mut controller = controller_with_budget(
            &directory,
            vec![".".into()],
            LoopBudget::new(steps, 0, 2, attempts, 0, 2, 2, 2),
        )
        .with_model_call_store(store.clone());
        if branch != Branch::FallbackSelected {
            controller = controller.with_progress_sink(blocker.clone());
        }

        let mut resolved_models = Vec::new();
        let error = controller
            .run_resolved_routed_model_step(&route, "stage-audit", |from, model| {
                resolved_models.push(model.to_owned());
                match model {
                    "logical-model" => Ok(allowlist_resolved_candidate(
                        primary_pack.clone(),
                        from.clone(),
                        primary.clone(),
                    )),
                    "backup-model" => {
                        assert_eq!(branch, Branch::FallbackSelected);
                        blocker.block().unwrap();
                        Ok(allowlist_resolved_candidate(
                            backup_pack.clone(),
                            backup_route.clone(),
                            backup.clone(),
                        ))
                    }
                    other => panic!("unexpected candidate {other}"),
                }
            })
            .expect_err("stage audit failure must stop the routed run");
        let LoopControllerError::StopConditionAuditFailed {
            original_error,
            audit_error,
        } = error
        else {
            panic!("{branch:?}: expected both errors, got {error:?}");
        };
        assert!(matches!(*audit_error, LoopControllerError::EventLog(_)));
        assert!(
            matches!(
                (branch, original_error.as_ref()),
                (
                    Branch::ChainExhausted | Branch::FallbackSelected,
                    LoopControllerError::ModelAdapter(ModelAdapterError::Provider {
                        class: ProviderErrorClass::Transport
                    })
                ) | (
                    Branch::AttemptBudget,
                    LoopControllerError::TaskRun(AttemptLineageError::AttemptBudgetExhausted)
                ) | (
                    Branch::StepBudget,
                    LoopControllerError::BudgetExhausted(BudgetKind::Steps)
                ) | (
                    Branch::NonRetryableClose,
                    LoopControllerError::ModelAdapter(ModelAdapterError::DecisionOutputRejected {
                        reason: DecisionOutputRejection::JsonSyntaxInvalid
                    })
                )
            ),
            "{branch:?}: unexpected original error {original_error:?}"
        );

        let has_child = branch == Branch::FallbackSelected;
        let expected_models = if has_child {
            vec!["logical-model", "backup-model"]
        } else {
            vec!["logical-model"]
        };
        assert_eq!(resolved_models, expected_models);
        assert_eq!(primary.sends.lock().unwrap().len(), 1);
        assert!(backup.sends.lock().unwrap().is_empty());
        assert_eq!(controller.status(), LoopStatus::Failed);
        let task = controller.task_run();
        assert_eq!(task.status, TaskRunStatus::Failed);
        assert!(task.finished_at.is_some());
        assert_eq!(task.attempts.len(), 1 + usize::from(has_child));
        for attempt in &task.attempts {
            assert_eq!(attempt.status, AttemptStatus::Failed);
        }
        if has_child {
            let child = &task.attempts[1];
            assert_eq!(
                child.parent_attempt_id.as_ref(),
                Some(&task.attempts[0].attempt_id)
            );
            assert_eq!(child.route_decision_id.as_deref(), Some("route-backup"));
            assert!(child.evidence_refs.is_empty());
        }
        let budget = controller.budget().clone();
        assert_eq!(&task.budget, &budget);
        assert_eq!(budget.steps_used, 1);
        assert_eq!(budget.model_calls_used, 1);
        assert_eq!(budget.attempts_used, 1 + u32::from(has_child));

        blocker.restore();
        assert!(matches!(
            controller.run_resolved_routed_model_step(&route, "after-stage-audit", |from, _| {
                Ok(allowlist_resolved_candidate(
                    primary_pack.clone(),
                    from.clone(),
                    backup.clone(),
                ))
            }),
            Err(LoopControllerError::Terminal)
        ));
        assert!(backup.sends.lock().unwrap().is_empty());
        assert_eq!(controller.budget(), &budget);
        assert_eq!(
            controller.task_run().attempts.len(),
            1 + usize::from(has_child)
        );
        assert!(store.read_all().unwrap().is_empty());
        let failures = store.read_failures().unwrap();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].model_id, "logical-model");
        if branch == Branch::NonRetryableClose {
            assert_eq!(failures[0].failure_stage, "provider_response");
            assert_eq!(failures[0].failure_class, "response_unmappable");
        } else {
            assert_eq!(failures[0].failure_class, "transport");
        }
        let events = EventLog::open(directory.events())
            .unwrap()
            .read_all()
            .unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|event| event.event_type == "step_failed")
                .count(),
            1
        );
        assert!(!events.iter().any(|event| matches!(
            event.event_type.as_str(),
            "model_adaptation_stopped"
                | "loop_budget_exhausted"
                | "model_route_fallback"
                | "loop_failed"
        )));
    }
}
