use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    cell::{Cell, RefCell},
    fs,
    path::Path,
    time::Duration,
};
use steerbox::anthropic_adapter::{AnthropicHeaders, AnthropicTransport, AnthropicTransportError};
use steerbox::domain::{HumanSteeringMode, LoopStatus};
use steerbox::event_log::EventLog;
use steerbox::loop_controller::LoopControllerError;
use steerbox::model_call_store::ModelCallStore;
use steerbox::provider_adapter::{ProviderTransport, TransportError, TransportResponse};
use steerbox::provider_runner::{
    BoundedMarkdownRunConfig, ForegroundProviderRun, ProviderRunError, ProviderRunRequest,
};
use steerbox::reported_token_budget::ReportedTokenBudgetError;
use steerbox::runtime_config::{ConfigError, RuntimeConfig};
use steerbox::stream_reporter::{
    ProgressEvent, ProgressSink, ProgressStatus, ProgressSubject, StreamReporter,
};
use steerbox::tool_call_store::ToolCallRecordStore;

struct AnthropicMarkdownTransport<'a> {
    workspace: &'a Path,
    replacement: &'a str,
}

struct CountingBlockedTransport(Cell<usize>);

impl ProviderTransport for &CountingBlockedTransport {
    fn send(
        &self,
        _: &str,
        _: Option<&str>,
        _: &str,
        _: Duration,
        _: bool,
    ) -> Result<TransportResponse, TransportError> {
        self.0.set(self.0.get() + 1);
        Ok(TransportResponse::body(500, "synthetic blocked response"))
    }
}

impl AnthropicTransport for &CountingBlockedTransport {
    fn send(
        &self,
        _: &str,
        _: &AnthropicHeaders,
        _: &str,
        _: Duration,
        _: bool,
    ) -> Result<TransportResponse, AnthropicTransportError> {
        self.0.set(self.0.get() + 1);
        Ok(TransportResponse::body(500, "synthetic blocked response"))
    }
}

#[test]
fn zero_reported_token_limit_stops_both_markdown_transports_without_edit_or_invocation_records() {
    for provider in ["openai-compatible", "anthropic"] {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let original = b"before\r\n\0unchanged bytes\n";
        fs::write(root.join("README.md"), original).unwrap();
        let mut config = RuntimeConfig::from_json_str(&json!({
            "schema_version":1,"project_ref":"zero-markdown","data_root":"/temp/steerbox/zero-markdown",
            "reported_token_limit":0,
            "model_profiles":[{"model_id":"test-model","provider":provider,
                "endpoint":"https://fixture.example.test/v1","auth_ref":"secret-ref:synthetic","capabilities":["text"]}]
        }).to_string()).unwrap();
        let request = ProviderRunRequest {
            project_id: "project".into(),
            goal_id: "goal".into(),
            loop_run_id: "loop".into(),
            task_run_id: "task".into(),
            model_id: "test-model".into(),
            objective: "Update README.md".into(),
            observation: "synthetic observation".into(),
        };
        let run = BoundedMarkdownRunConfig {
            workspace: root.into(),
            allowed_paths: vec!["README.md".into()],
            checkpoint_path: root.join("checkpoints.jsonl"),
            trace_path: root.join("traces.jsonl"),
            side_effect_path: root.join("effects.jsonl"),
            approved: true,
            human_steering_mode: HumanSteeringMode::HumanSteerableLoop,
        };
        let prepared = ForegroundProviderRun::prepare_markdown(&config, request, run).unwrap();
        config.reported_token_limit = None;
        let transport = CountingBlockedTransport(Cell::new(0));
        let events = EventLog::open(root.join("events.jsonl")).unwrap();
        let calls = ModelCallStore::open(root.join("calls.jsonl")).unwrap();
        let result = if provider == "anthropic" {
            prepared.run_with_anthropic_transport(
                &transport,
                events,
                calls.clone(),
                StreamReporter::new(Vec::new()),
            )
        } else {
            prepared.run_with_transport(
                &transport,
                events,
                calls.clone(),
                StreamReporter::new(Vec::new()),
            )
        };
        assert_eq!(transport.0.get(), 0, "{provider}");
        assert!(
            matches!(
                result,
                Err(ProviderRunError::Controller(
                    LoopControllerError::ReportedTokenBudget(ReportedTokenBudgetError::Exhausted)
                ))
            ),
            "{result:?}"
        );
        assert_eq!(fs::read(root.join("README.md")).unwrap(), original);
        assert!(calls.read_all().unwrap().is_empty());
        assert!(calls.read_failures().unwrap().is_empty());
        assert!(tool_call_records(root).is_empty());
    }
}

#[test]
fn markdown_outcomes_snapshot_frozen_known_usage_or_disabled_budget_for_both_protocols() {
    for provider in ["openai-compatible", "anthropic"] {
        for limit in [None, Some(1)] {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            fs::write(root.join("README.md"), "before\n").unwrap();
            let (model_id, auth_ref) = if provider == "anthropic" {
                ("claude-fixture", "secret-ref:anthropic-markdown")
            } else {
                ("test-model", "secret-ref:markdown-fixture")
            };
            let mut config = RuntimeConfig::from_json_str(&json!({
                "schema_version":1,"project_ref":"usage-markdown","data_root":"/temp/steerbox/usage-markdown",
                "reported_token_limit":limit,
                "model_profiles":[{"model_id":model_id,"provider":provider,
                    "endpoint":"https://fixture.example.test/v1","auth_ref":auth_ref,"capabilities":["text"]}]
            }).to_string()).unwrap();
            let request = ProviderRunRequest {
                project_id: "project".into(),
                goal_id: "goal".into(),
                loop_run_id: "loop".into(),
                task_run_id: "task".into(),
                model_id: model_id.into(),
                objective: "Update README.md".into(),
                observation: "before\n".into(),
            };
            let run = BoundedMarkdownRunConfig {
                workspace: root.into(),
                allowed_paths: vec!["README.md".into()],
                checkpoint_path: root.join("checkpoints.jsonl"),
                trace_path: root.join("traces.jsonl"),
                side_effect_path: root.join("effects.jsonl"),
                approved: true,
                human_steering_mode: HumanSteeringMode::HumanSteerableLoop,
            };
            let prepared = ForegroundProviderRun::prepare_markdown(&config, request, run).unwrap();
            config.reported_token_limit = Some(0);
            let calls = ModelCallStore::open(root.join("calls.jsonl")).unwrap();
            let events = EventLog::open(root.join("events.jsonl")).unwrap();
            let openai = FakeTransport {
                workspace: root,
                replacement: "after\n",
                action_path: "README.md",
                decision: "complete_loop",
                calls: Cell::new(0),
            };
            let anthropic = AnthropicMarkdownTransport {
                workspace: root,
                replacement: "after\n",
            };
            let outcome = if provider == "anthropic" {
                prepared.run_with_anthropic_transport(
                    &anthropic,
                    events,
                    calls.clone(),
                    StreamReporter::new(Vec::new()),
                )
            } else {
                prepared.run_with_transport(
                    &openai,
                    events,
                    calls.clone(),
                    StreamReporter::new(Vec::new()),
                )
            }
            .unwrap();
            assert_eq!(outcome.loop_status, LoopStatus::Completed);
            assert_eq!(fs::read(root.join("README.md")).unwrap(), b"after\n");
            let records = calls.read_all().unwrap();
            assert_eq!(records.len(), 1);
            if let Some(limit) = limit {
                let budget = outcome.reported_token_budget().unwrap();
                let (input, output) = if provider == "anthropic" {
                    (3, 2)
                } else {
                    (0, 2)
                };
                assert_eq!(budget.limit(), limit);
                assert_eq!(budget.known_input_tokens(), input);
                assert_eq!(budget.known_output_tokens(), output);
                assert_eq!(budget.known_total_tokens(), input + output);
                assert_eq!(budget.blocked(), None);
                assert_eq!(budget.records().len(), 1);
                assert_eq!(
                    budget.records()[0].model_call_id(),
                    records[0].model_call_id
                );
            } else {
                assert_eq!(outcome.reported_token_budget(), None);
            }
        }
    }
}

fn assert_markdown_developer_contract(content: &str) {
    let developer: serde_json::Value = serde_json::from_str(content).unwrap();
    let schema = &developer["tool_summary"]["action_schema"];
    assert_eq!(schema["schema_version"], 1);
    assert_eq!(schema["tool_id"], "edit_markdown");
    assert_eq!(
        schema["verification"]["verifier_tool_id"],
        "markdown_link_check"
    );
    for field in [
        "/path_scope/root",
        "/parameters/path",
        "/parameters/expected",
        "/parameters/replacement",
        "/verification/parameters/path",
    ] {
        assert!(
            schema
                .pointer(field)
                .and_then(|value| value.as_str())
                .is_some_and(|text| !text.trim().is_empty()),
            "missing action schema description at {field}"
        );
    }
    let paths = schema["path_scope"]["allowed_paths"].as_array().unwrap();
    assert!(!paths.is_empty());
    assert!(paths
        .iter()
        .all(|path| path.as_str().is_some_and(|text| !text.trim().is_empty())));
    // The fixture supplies the original via the user observation only.
    assert!(!developer.to_string().contains(r"before\n"));
}

impl AnthropicTransport for &AnthropicMarkdownTransport<'_> {
    fn send(
        &self,
        _: &str,
        headers: &AnthropicHeaders,
        body: &str,
        _: Duration,
        streaming: bool,
    ) -> Result<TransportResponse, AnthropicTransportError> {
        assert_eq!(
            headers.api_key_ref.as_deref(),
            Some("secret-ref:anthropic-markdown")
        );
        assert!(!streaming);
        assert!(!body.contains("secret-ref:anthropic-markdown"));
        let wire: serde_json::Value = serde_json::from_str(body).unwrap();
        let system = wire["system"].as_str().unwrap();
        let (_, developer) = system
            .rsplit_once('\n')
            .expect("appended developer message");
        assert_markdown_developer_contract(developer);
        let response = json!({
            "id": "anthropic-markdown-call",
            "type": "message",
            "role": "assistant",
            "model": "claude-fixture",
            "content": [{"type":"text","text":json!({
                "decision":"complete_loop",
                "summary":"bounded Anthropic edit",
                "action":{"schema_version":1,"action_id":"anthropic-edit-1","tool_id":"edit_markdown",
                    "parameters":{"path":"README.md","expected":"before\n","replacement":self.replacement},
                    "path_scope":{"root":self.workspace,"allowed_paths":["README.md"]},
                    "verification":{"verifier_tool_id":"markdown_link_check","parameters":{"path":"README.md"}}}
            }).to_string()}],
            "stop_reason":"end_turn",
            "stop_sequence":null,
            "usage":{"input_tokens":3,"output_tokens":2}
        });
        Ok(TransportResponse::body(200, response.to_string()))
    }
}

struct FakeTransport<'a> {
    workspace: &'a Path,
    replacement: &'a str,
    action_path: &'a str,
    decision: &'a str,
    calls: Cell<usize>,
}

struct EffectCaptureTransport<'a> {
    inner: FakeTransport<'a>,
    body: RefCell<String>,
}

impl ProviderTransport for &EffectCaptureTransport<'_> {
    fn send(
        &self,
        endpoint: &str,
        auth_ref: Option<&str>,
        body: &str,
        timeout: Duration,
        streaming: bool,
    ) -> Result<TransportResponse, TransportError> {
        *self.body.borrow_mut() = body.into();
        (&self.inner).send(endpoint, auth_ref, body, timeout, streaming)
    }
}

#[test]
fn configured_effect_binds_markdown_wire_and_exact_audit_hash() {
    run_markdown_effect_fixture(true, false);
    run_markdown_effect_fixture(false, false);
}

#[test]
fn invalid_mutated_markdown_effect_is_rejected_before_runtime_or_transport() {
    run_markdown_effect_fixture(true, true);
}

fn run_markdown_effect_fixture(configured: bool, invalid: bool) {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    fs::write(root.join("README.md"), "before\n").unwrap();
    let mut encoded = json!({
        "schema_version":1,"project_ref":"markdown-fixture","data_root":"/temp/steerbox/markdown-fixture",
        "model_profiles":[{"model_id":"test-model","provider":"openai-compatible",
            "endpoint":"https://fixture.example.test/v1","auth_ref":"secret-ref:markdown-fixture",
            "capabilities":["text"],"effect":{"selected_level":"strong","mapping":{"strong":"high"}}}]
    });
    if !configured {
        encoded["model_profiles"][0]
            .as_object_mut()
            .unwrap()
            .remove("effect");
    }
    let mut config = RuntimeConfig::from_json_str(&encoded.to_string()).unwrap();
    if invalid {
        let mut profile = encoded["model_profiles"][0].clone();
        profile["effect"]["selected_level"] = json!("fast");
        config.model_profiles[0] = serde_json::from_value(profile).unwrap();
    }
    let request = ProviderRunRequest {
        project_id: "project".into(),
        goal_id: "goal".into(),
        loop_run_id: "loop".into(),
        task_run_id: "task".into(),
        model_id: "test-model".into(),
        objective: "Update README.md".into(),
        observation: "before\n".into(),
    };
    let run = BoundedMarkdownRunConfig {
        workspace: root.into(),
        allowed_paths: vec!["README.md".into()],
        checkpoint_path: root.join("checkpoints.jsonl"),
        trace_path: root.join("traces.jsonl"),
        side_effect_path: root.join("effects.jsonl"),
        approved: true,
        human_steering_mode: HumanSteeringMode::HumanSteerableLoop,
    };
    let transport = EffectCaptureTransport {
        inner: FakeTransport {
            workspace: root,
            replacement: "after\n",
            action_path: "README.md",
            decision: "complete_loop",
            calls: Cell::new(0),
        },
        body: RefCell::new(String::new()),
    };
    if invalid {
        let error = ForegroundProviderRun::prepare_markdown(&config, request, run)
            .err()
            .unwrap();
        assert!(matches!(
            error,
            steerbox::provider_runner::ProviderRunError::Config(
                ConfigError::InvalidModelEffect { .. }
            )
        ));
        assert_eq!(transport.inner.calls.get(), 0);
        assert!(transport.body.borrow().is_empty());
        assert_eq!(
            fs::read_to_string(root.join("README.md")).unwrap(),
            "before\n"
        );
        assert_eq!(root.read_dir().unwrap().count(), 1);
        return;
    }
    let calls = ModelCallStore::open(root.join("calls.jsonl")).unwrap();
    let outcome = ForegroundProviderRun::prepare_markdown(&config, request, run)
        .unwrap()
        .run_with_transport(
            &transport,
            EventLog::open(root.join("events.jsonl")).unwrap(),
            calls.clone(),
            StreamReporter::new(Vec::new()),
        )
        .unwrap();
    assert_eq!(outcome.loop_status, LoopStatus::Completed);
    assert_eq!(
        fs::read_to_string(root.join("README.md")).unwrap(),
        "after\n"
    );
    let body = transport.body.borrow();
    let wire: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(wire["model"], "test-model");
    if configured {
        assert_eq!(wire["reasoning_effort"], "high");
    } else {
        assert!(wire.get("reasoning_effort").is_none());
    }
    assert_eq!(
        calls.read_all().unwrap()[0].input_context_hash,
        format!("sha256:{:x}", Sha256::digest(body.as_bytes()))
    );
    assert_eq!(transport.inner.calls.get(), 1);
    assert!(!body.contains("secret-ref:"));
}

impl ProviderTransport for &FakeTransport<'_> {
    fn send(
        &self,
        _: &str,
        auth_ref: Option<&str>,
        body: &str,
        _: Duration,
        streaming: bool,
    ) -> Result<TransportResponse, TransportError> {
        self.calls.set(self.calls.get() + 1);
        assert_eq!(auth_ref, Some("secret-ref:markdown-fixture"));
        assert!(!streaming);
        assert!(!body.contains("secret-ref:markdown-fixture"));
        let wire: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(wire["messages"][0]["role"], "system");
        assert_eq!(wire["messages"][1]["role"], "developer");
        assert_eq!(wire["messages"][2]["role"], "user");
        assert_markdown_developer_contract(wire["messages"][1]["content"].as_str().unwrap());
        let mut envelope = json!({
            "id":"fixture-markdown-call", "model":"test-model",
            "choices":[{"message":{"content":json!({
                "decision":self.decision, "summary":"bounded edit proposed",
                "action":{"schema_version":1,"action_id":"edit-1","tool_id":"edit_markdown",
                    "parameters":{"path":self.action_path,"expected":"before\n","replacement":self.replacement},
                    "path_scope":{"root":self.workspace,"allowed_paths":[self.action_path]},
                    "verification":{"verifier_tool_id":"markdown_link_check","parameters":{"path":self.action_path}}}
            }).to_string()},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":0,"completion_tokens":2}
        });
        if self.action_path.is_empty() {
            envelope["choices"][0]["message"]["content"] = json!({
                "decision": self.decision,
                "summary": "no action returned",
            })
            .to_string()
            .into();
        }
        Ok(TransportResponse::body(200, envelope.to_string()))
    }
}

fn run(
    root: &Path,
    replacement: &str,
    approved: bool,
) -> (
    Result<
        steerbox::provider_runner::ProviderRunOutcome,
        steerbox::provider_runner::ProviderRunError,
    >,
    ModelCallStore,
) {
    run_with_path(root, replacement, approved, "README.md")
}

fn run_with_path(
    root: &Path,
    replacement: &str,
    approved: bool,
    action_path: &str,
) -> (
    Result<
        steerbox::provider_runner::ProviderRunOutcome,
        steerbox::provider_runner::ProviderRunError,
    >,
    ModelCallStore,
) {
    run_with_decision(root, replacement, approved, action_path, "complete_loop")
}

fn run_with_decision(
    root: &Path,
    replacement: &str,
    approved: bool,
    action_path: &str,
    decision: &str,
) -> (
    Result<
        steerbox::provider_runner::ProviderRunOutcome,
        steerbox::provider_runner::ProviderRunError,
    >,
    ModelCallStore,
) {
    run_with_progress(
        root,
        replacement,
        approved,
        action_path,
        decision,
        StreamReporter::new(Vec::new()),
    )
}

fn run_with_progress(
    root: &Path,
    replacement: &str,
    approved: bool,
    action_path: &str,
    decision: &str,
    progress: impl ProgressSink + 'static,
) -> (
    Result<steerbox::provider_runner::ProviderRunOutcome, ProviderRunError>,
    ModelCallStore,
) {
    fs::write(root.join("README.md"), "before\n").unwrap();
    let config = RuntimeConfig::from_json_str(&json!({
        "schema_version":1,"project_ref":"markdown-fixture","data_root":"/temp/steerbox/markdown-fixture",
        "model_profiles":[{"model_id":"test-model","provider":"openai-compatible",
            "endpoint":"https://fixture.example.test/v1","auth_ref":"secret-ref:markdown-fixture","capabilities":["text"]}]
    }).to_string()).unwrap();
    let request = ProviderRunRequest {
        project_id: "project".into(),
        goal_id: "goal".into(),
        loop_run_id: "loop".into(),
        task_run_id: "task".into(),
        model_id: "test-model".into(),
        objective: "Update README.md".into(),
        observation: "before\n".into(),
    };
    let run = BoundedMarkdownRunConfig {
        workspace: root.into(),
        allowed_paths: vec!["README.md".into()],
        checkpoint_path: root.join("checkpoints.jsonl"),
        trace_path: root.join("traces.jsonl"),
        side_effect_path: root.join("effects.jsonl"),
        approved,
        human_steering_mode: HumanSteeringMode::HumanSteerableLoop,
    };
    let transport = EffectCaptureTransport {
        inner: FakeTransport {
            workspace: root,
            replacement,
            action_path,
            decision,
            calls: Cell::new(0),
        },
        body: RefCell::new(String::new()),
    };
    let calls = ModelCallStore::open(root.join("calls.jsonl")).unwrap();
    let result = ForegroundProviderRun::prepare_markdown(&config, request, run)
        .unwrap()
        .run_with_transport(
            &transport,
            EventLog::open(root.join("events.jsonl")).unwrap(),
            calls.clone(),
            progress,
        );
    assert_eq!(transport.inner.calls.get(), 1);
    for failure in calls.read_failures().unwrap() {
        assert_eq!(
            failure.input_context_hash,
            Some(format!(
                "sha256:{:x}",
                Sha256::digest(transport.body.borrow().as_bytes())
            ))
        );
        assert_eq!(failure.input_tokens, Some(0));
        assert_eq!(failure.output_tokens, Some(2));
        assert_eq!(failure.finish_reason.as_deref(), Some("stop"));
        assert_eq!(failure.output_artifact_ref, None);
        assert_eq!(failure.estimated_cost, None);
    }
    (result, calls)
}

mod markdown_source {
    use super::*;

    const SOURCE: &str = "# summary-echo-731\r\naction-echo-492\r\n";
    const CHANGED: &str = "concurrent edit\r\n";
    const REPLACEMENT: &str = "# updated\r\n";

    #[derive(Clone, Copy, PartialEq)]
    enum Scenario {
        Success,
        WrongDigest,
        BeforeSend,
        DuringSend,
        PartialExpected,
    }

    struct SourceTransport<'a> {
        root: &'a Path,
        scenario: Scenario,
        sends: Cell<usize>,
    }

    impl ProviderTransport for &SourceTransport<'_> {
        fn send(
            &self,
            _: &str,
            _: Option<&str>,
            body: &str,
            _: Duration,
            _: bool,
        ) -> Result<TransportResponse, TransportError> {
            self.sends.set(self.sends.get() + 1);
            let wire: serde_json::Value = serde_json::from_str(body).unwrap();
            let user = &wire["messages"][2];
            assert_eq!(user["role"], "user");
            let prompt: serde_json::Value =
                serde_json::from_str(user["content"].as_str().unwrap()).unwrap();
            assert_eq!(
                prompt["context_package"]["markdown_source"],
                json!({"path":"README.md","content":SOURCE})
            );
            if self.scenario == Scenario::DuringSend {
                fs::write(self.root.join("README.md"), CHANGED).unwrap();
            }
            // A matching substring could otherwise be applied as a normal exact edit.
            let expected = if self.scenario == Scenario::PartialExpected {
                "action-echo-492"
            } else {
                SOURCE
            };
            let reply = json!({
                "decision":"complete_loop","summary":"summary-echo-731",
                "action":{"schema_version":1,"action_id":"action-echo-492","tool_id":"edit_markdown",
                    "parameters":{"path":"README.md","expected":expected,"replacement":REPLACEMENT},
                    "path_scope":{"root":self.root,"allowed_paths":["README.md"]},
                    "verification":{"verifier_tool_id":"markdown_link_check","parameters":{"path":"README.md"}}}
            });
            let envelope = json!({
                "id":"fixture-source","model":"test-model",
                "choices":[{"message":{"content":reply.to_string()},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":1,"completion_tokens":2}
            });
            Ok(TransportResponse::body(200, envelope.to_string()))
        }
    }

    pub(super) fn inputs(
        root: &Path,
    ) -> (RuntimeConfig, ProviderRunRequest, BoundedMarkdownRunConfig) {
        let config = RuntimeConfig::from_json_str(&json!({
            "schema_version":1,"project_ref":"source-test","data_root":"/temp/steerbox/source-test",
            "model_profiles":[{"model_id":"test-model","provider":"openai-compatible",
                "endpoint":"https://fixture.example.test/v1","auth_ref":"secret-ref:synthetic","capabilities":["text"]}]
        }).to_string()).unwrap();
        let request = ProviderRunRequest {
            project_id: "project".into(),
            goal_id: "goal".into(),
            loop_run_id: "loop".into(),
            task_run_id: "task".into(),
            model_id: "test-model".into(),
            objective: "Update README.md".into(),
            observation: "synthetic observation".into(),
        };
        let run = BoundedMarkdownRunConfig {
            workspace: root.into(),
            allowed_paths: vec!["README.md".into()],
            checkpoint_path: root.join("checkpoints.jsonl"),
            trace_path: root.join("traces.jsonl"),
            side_effect_path: root.join("effects.jsonl"),
            approved: true,
            human_steering_mode: HumanSteeringMode::HumanSteerableLoop,
        };
        (config, request, run)
    }

    #[test]
    fn draft_correction_rejects_step_two_as_loop_id_only_when_selected() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        fs::write(root.join("README.md"), SOURCE).unwrap();
        let digest = format!("{:x}", Sha256::digest(SOURCE.as_bytes()));
        let (mut config, mut request, run) = inputs(root);
        config.reported_token_limit = Some(100);
        let mut alternate = config.model_profiles[0].clone();
        alternate.model_id = "alternate-model".into();
        config.model_profiles.push(alternate);

        for loop_id in ["step-3", "step-2"] {
            request.loop_run_id = loop_id.into();
            let prepare = || {
                ForegroundProviderRun::prepare_markdown_with_source(
                    &config,
                    request.clone(),
                    run.clone(),
                    &digest,
                )
                .unwrap()
            };
            let same = prepare().with_draft_correction_once(&config);
            let switched = prepare().with_draft_correction_model(&config, "alternate-model");
            let mut preview = run.clone();
            preview.approved = false;
            let check = ForegroundProviderRun::prepare_markdown(&config, request.clone(), preview)
                .unwrap()
                .check_draft_model(&config, "alternate-model");

            if loop_id == "step-2" {
                assert!(matches!(same, Err(ProviderRunError::InvalidRequest)));
                assert!(matches!(switched, Err(ProviderRunError::InvalidRequest)));
                assert!(matches!(check, Err(ProviderRunError::InvalidRequest)));
            } else {
                same.unwrap();
                switched.unwrap();
                check.unwrap();
            }
        }
    }

    fn exercise(scenario: Scenario) {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let target = root.join("README.md");
        fs::write(&target, SOURCE).unwrap();
        let (config, request, run) = inputs(root);
        let bytes = fs::read(&target).unwrap();
        let digest = if scenario == Scenario::WrongDigest {
            format!(
                "{:x}",
                Sha256::digest(b"# summary-echo-731\naction-echo-492\n")
            )
        } else {
            format!("{:x}", Sha256::digest(&bytes))
        };
        let prepared =
            ForegroundProviderRun::prepare_markdown_with_source(&config, request, run, &digest);
        if scenario == Scenario::WrongDigest {
            assert!(matches!(prepared, Err(ProviderRunError::InvalidRequest)));
            assert_eq!(fs::read(&target).unwrap(), bytes);
            return;
        }
        let prepared = prepared.unwrap();
        if scenario == Scenario::BeforeSend {
            fs::write(&target, CHANGED).unwrap();
        }
        let transport = SourceTransport {
            root,
            scenario,
            sends: Cell::new(0),
        };
        let calls = ModelCallStore::open(root.join("calls.jsonl")).unwrap();
        let result = prepared.run_with_transport(
            &transport,
            EventLog::open(root.join("events.jsonl")).unwrap(),
            calls.clone(),
            StreamReporter::new(Vec::new()),
        );
        assert_eq!(
            transport.sends.get(),
            usize::from(scenario != Scenario::BeforeSend)
        );
        let events = fs::read_to_string(root.join("events.jsonl")).unwrap();
        if scenario == Scenario::Success {
            assert_eq!(result.unwrap().loop_status, LoopStatus::Completed);
            assert_eq!(fs::read(&target).unwrap(), REPLACEMENT.as_bytes());
            assert!(events.contains("model_action_verified"));
            assert_eq!(calls.read_all().unwrap()[0].verification_status, "passed");
        } else {
            assert!(result.is_err());
            let retained = if scenario == Scenario::PartialExpected {
                SOURCE
            } else {
                CHANGED
            };
            assert_eq!(fs::read(&target).unwrap(), retained.as_bytes());
            assert!(tool_call_records(root).is_empty());
            assert!(calls.read_all().unwrap().is_empty());
            assert!(!events.contains("model_action_verified"));
            assert!(!events.contains("loop_completed"));
        }
        for entry in fs::read_dir(root).unwrap() {
            let path = entry.unwrap().path();
            if path != target && path.is_file() {
                let audit = fs::read_to_string(&path).unwrap();
                for marker in ["summary-echo-731", "action-echo-492"] {
                    assert!(!audit.contains(marker), "source echo in {path:?}");
                }
            }
        }
    }

    #[test]
    fn exact_source_reaches_model_without_audit_echo() {
        exercise(Scenario::Success);
    }

    #[test]
    fn normalized_digest_cannot_authorize_raw_bytes() {
        exercise(Scenario::WrongDigest);
    }

    #[test]
    fn change_after_prepare_blocks_send() {
        exercise(Scenario::BeforeSend);
    }

    #[test]
    fn change_during_response_blocks_edit() {
        exercise(Scenario::DuringSend);
    }

    #[test]
    fn partial_expected_blocks_edit() {
        exercise(Scenario::PartialExpected);
    }
}

mod markdown_append {
    use super::*;
    use serde_json::Value;
    use steerbox::execution_query::{ExecutionEventSurface, ExecutionQuery};

    const HUMAN_EVENT: &str = "human_intervention_required";

    const ORIGINAL: &str = "# private-731\r\ntail-492";
    const CHANGED: &str = "# private-731\r\ntail-493";
    const LIMIT: usize = 16 * 1024;

    struct AppendTransport<'a> {
        target: &'a Path,
        reply: Value,
        drift: bool,
        sends: Cell<usize>,
    }

    impl ProviderTransport for &AppendTransport<'_> {
        fn send(
            &self,
            _: &str,
            _: Option<&str>,
            body: &str,
            _: Duration,
            _: bool,
        ) -> Result<TransportResponse, TransportError> {
            self.sends.set(self.sends.get() + 1);
            assert!(!body.contains("private-731") && !body.contains("tail-492"));
            if self.drift {
                fs::write(self.target, CHANGED).unwrap();
            }
            let envelope = json!({
                "id":"fixture-append","model":"test-model",
                "choices":[{"message":{"content":self.reply.to_string()},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":1,"completion_tokens":2}
            });
            Ok(TransportResponse::body(200, envelope.to_string()))
        }
    }

    enum Expected<'a> {
        Verified(&'a str),
        BrokenLink(&'a str),
        BeforeSend,
        DuringSend,
        BeforeWrite,
        HumanRequired,
        Rejected,
    }
    use Expected::*;

    struct DriftOnToolStart(Option<std::path::PathBuf>);

    impl ProgressSink for DriftOnToolStart {
        fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
            if event.subject == ProgressSubject::Tool && event.status == ProgressStatus::Started {
                if let Some(path) = self.0.take() {
                    fs::write(path, CHANGED)?;
                }
            }
            Ok(())
        }
    }

    #[track_caller]
    fn exercise(source: &str, append: &str, expected: Expected<'_>, edit: impl FnOnce(&mut Value)) {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let target = root.join("README.md");
        fs::write(&target, source).unwrap();
        fs::write(root.join("other.md"), "untouched").unwrap();
        let (config, request, run) = markdown_source::inputs(root);
        let prepared =
            ForegroundProviderRun::prepare_markdown_append(&config, request, run).unwrap();
        let mut reply = json!({
            "decision":"complete_loop","summary":"append",
            "action":{"schema_version":1,"action_id":"append-1","tool_id":"edit_markdown",
                "parameters":{"path":"README.md","append":append},
                "path_scope":{"root":root,"allowed_paths":["README.md"]},
                "verification":{"verifier_tool_id":"markdown_link_check","parameters":{"path":"README.md"}}}
        });
        edit(&mut reply);
        if matches!(expected, BeforeSend) {
            fs::write(&target, CHANGED).unwrap();
        }
        let transport = AppendTransport {
            target: &target,
            reply,
            drift: matches!(expected, DuringSend),
            sends: Cell::new(0),
        };
        let calls = ModelCallStore::open(root.join("calls.jsonl")).unwrap();
        let result = prepared.run_with_transport(
            &transport,
            EventLog::open(root.join("events.jsonl")).unwrap(),
            calls.clone(),
            DriftOnToolStart(matches!(expected, BeforeWrite).then(|| target.clone())),
        );
        let expected_sends = usize::from(!matches!(expected, BeforeSend));
        assert_eq!(transport.sends.get(), expected_sends);
        assert_eq!(fs::read(root.join("other.md")).unwrap(), b"untouched");
        let history = root.join("events.jsonl");
        let log = EventLog::open(&history).unwrap();
        let events = log.read_all().unwrap();
        let mut interventions = events
            .iter()
            .filter(|event| event.event_type == HUMAN_EVENT);
        if !matches!(expected, HumanRequired) {
            assert!(interventions.next().is_none());
        }
        let failed_calls: Vec<_> = events
            .iter()
            .filter(|e| e.event_type == "model_call_verification_failed")
            .collect();
        assert_eq!(
            failed_calls.len(),
            usize::from(matches!(expected, BrokenLink(_)))
        );
        let retained = match expected {
            Verified(content) | BrokenLink(content) => {
                let records = calls.read_all().unwrap();
                assert_eq!(records.len(), 1);
                let tools = tool_call_records(root);
                assert_eq!(tools.len(), 4);
                assert_eq!(tools[1].tool_id, "edit_markdown");
                assert_eq!(tools[3].tool_id, "markdown_link_check");
                if matches!(expected, Verified(_)) {
                    assert_eq!(result.unwrap().loop_status, LoopStatus::Completed);
                    assert_eq!(records[0].verification_status, "passed");
                } else {
                    assert!(result.is_err());
                    assert_eq!(records[0].verification_status, "failed");
                    assert_eq!(records[0].tool_call_count, 2);
                    let terminal = failed_calls[0];
                    let failure = events
                        .iter()
                        .find(|e| {
                            e.event_type == "model_action_failed"
                                && e.payload["verification_failure"] == "missing_local_links"
                        })
                        .unwrap();
                    assert_eq!(terminal.payload["model_call_id"], records[0].model_call_id);
                    assert_eq!(
                        terminal.payload["verification_failure_sequence"],
                        failure.sequence_no.unwrap()
                    );
                    let snapshot = ExecutionQuery::from_event_log(&log)
                        .unwrap()
                        .surface_snapshot("loop")
                        .unwrap();
                    assert!(snapshot
                        .events
                        .iter()
                        .any(|e| e.event_id == terminal.event_id
                            && e.surface == ExecutionEventSurface::Current));
                }
                content
            }
            BeforeWrite => {
                assert!(result.is_err());
                assert!(!tool_call_records(root).is_empty());
                CHANGED
            }
            HumanRequired => {
                assert!(matches!(
                    result,
                    Err(ProviderRunError::IncompleteMarkdownRun)
                ));
                assert!(tool_call_records(root).is_empty());
                assert!(calls.read_failures().unwrap().is_empty());
                let records = calls.read_all().unwrap();
                assert_eq!(records.len(), 1);
                assert_eq!(records[0].verification_status, "not_run");
                assert_eq!(records[0].output_tokens, Some(2));
                let call_id = records[0].model_call_id.as_str();
                let completed = events
                    .iter()
                    .find(|event| event.event_type == "model_call_completed")
                    .unwrap();
                assert_eq!(completed.payload["decision"], "request_human");
                assert_eq!(completed.payload["model_call_id"], call_id);
                let step = events
                    .iter()
                    .find(|event| event.event_type == "step_completed")
                    .unwrap();
                assert_eq!(step.step_id.as_deref(), Some("step-1"));
                assert_eq!(step.payload["model_call_id"], call_id);
                let human = interventions
                    .next()
                    .expect("missing human intervention event");
                assert!(interventions.next().is_none());
                assert_eq!(human.project_id.as_deref(), Some("project"));
                assert_eq!(human.goal_id.as_deref(), Some("goal"));
                assert_eq!(human.loop_run_id.as_deref(), Some("loop"));
                assert_eq!(human.task_run_id.as_deref(), Some("task"));
                assert!(human.attempt_id.is_some());
                assert_eq!(human.attempt_id, completed.attempt_id);
                assert_eq!(human.attempt_id, step.attempt_id);
                assert_eq!(
                    human.payload,
                    json!({"reason":"model_requested_human", "model_call_id":call_id})
                );
                let sequence = human.sequence_no.unwrap();
                assert!(completed.sequence_no.unwrap() < sequence);
                assert!(sequence < step.sequence_no.unwrap());

                let snapshot = ExecutionQuery::from_event_log(&log)
                    .unwrap()
                    .surface_snapshot("loop")
                    .unwrap();
                let visible: Vec<_> = snapshot
                    .events
                    .iter()
                    .filter(|e| {
                        matches!(
                            e.event_type.as_str(),
                            "model_call_completed" | HUMAN_EVENT | "step_completed"
                        )
                    })
                    .collect();
                assert_eq!(
                    visible
                        .iter()
                        .map(|e| e.event_type.as_str())
                        .collect::<Vec<_>>(),
                    ["model_call_completed", HUMAN_EVENT, "step_completed"]
                );
                assert_eq!(visible[0].event_id, completed.event_id);
                assert_eq!(visible[2].event_id, step.event_id);
                let public = visible[1];
                assert_eq!(public.surface, ExecutionEventSurface::Current);
                assert_eq!(public.loop_run_id, "loop");
                assert_eq!(public.event_id, human.event_id);
                assert_eq!(public.sequence_no, Some(sequence));
                assert!(serde_json::to_value(public)
                    .unwrap()
                    .get("payload")
                    .is_none());
                assert!(!serde_json::to_string(&snapshot)
                    .unwrap()
                    .contains("private-reason"));
                assert!(events.iter().any(|event| event.event_type == "loop_failed"));
                assert!(!events
                    .iter()
                    .any(|event| event.event_type == "loop_completed"));
                assert!(!fs::read_to_string(history)
                    .unwrap()
                    .contains("private-reason"));
                source
            }
            BeforeSend | DuringSend | Rejected => {
                assert!(result.is_err());
                assert!(tool_call_records(root).is_empty());
                if matches!(expected, Rejected) {
                    source
                } else {
                    CHANGED
                }
            }
        };
        assert_eq!(fs::read(&target).unwrap(), retained.as_bytes());
    }

    #[test]
    fn frozen_version_blocks_drift_before_during_and_after_send() {
        exercise(ORIGINAL, "next", BeforeSend, |_| {});
        exercise(ORIGINAL, "next", DuringSend, |_| {});
        exercise(ORIGINAL, "next", BeforeWrite, |_| {});
    }

    #[test]
    fn preserves_prefix_and_only_inserts_a_missing_lf() {
        for (source, append, suffix) in [
            (ORIGINAL, "  next \r\n", "\n  next \r\n"),
            (ORIGINAL, "\nnext", "\nnext"),
            (ORIGINAL, "\r\nnext", "\r\nnext"),
            ("tail-492\r\n", "next", "next"),
            ("tail-492\n", "\nnext", "\nnext"),
            ("", "next", "next"),
        ] {
            let content = format!("{source}{suffix}");
            exercise(source, append, Verified(&content), |_| {});
        }
        let full = "abc ".repeat(LIMIT / 4);
        exercise(&full, &full, Verified(&format!("{full}\n{full}")), |_| {});
    }

    #[test]
    fn broken_link_fails_after_one_write_without_retry() {
        let expected = BrokenLink("tail-492\n[x](missing.md)");
        exercise("tail-492", "[x](missing.md)", expected, |_| {});
        exercise(
            "[old](missing.md)",
            "valid",
            BrokenLink("[old](missing.md)\nvalid"),
            |_| {},
        );
    }

    #[track_caller]
    fn reject(edit: impl FnOnce(&mut Value)) {
        exercise(ORIGINAL, "next", Rejected, edit);
    }

    #[test]
    fn rejects_blank_oversize_replacement_and_extra_parameters() {
        for parameters in [
            json!({"path":"README.md","append":""}),
            json!({"path":"README.md","append":"a\0b"}),
            json!({"path":"README.md","append":42}),
            json!({"path":"README.md","append":" \t\r\n"}),
            json!({"path":"README.md","append":format!("{}\u{e9}", "x".repeat(LIMIT - 1))}),
            json!({"path":"README.md","expected":ORIGINAL,"replacement":"overwrite"}),
            json!({"path":"README.md","append":"next","expected":ORIGINAL,"replacement":"overwrite"}),
            json!({"path":"README.md","append":"next","extra":true}),
        ] {
            reject(|r| r["action"]["parameters"] = parameters);
        }
    }

    #[test]
    fn rejects_scope_path_verifier_and_decision_changes() {
        for path in ["other.md", "../README.md", "./README.md"] {
            reject(|r| r["action"]["parameters"]["path"] = json!(path));
        }
        for second in ["other.md", "README.md"] {
            reject(|r| r["action"]["path_scope"]["allowed_paths"] = json!(["README.md", second]));
        }
        reject(|r| r["action"]["verification"]["parameters"]["path"] = json!("other.md"));
        reject(|r| r["action"]["verification"]["verifier_tool_id"] = json!("edit_markdown"));
        reject(|r| r["decision"] = json!("continue_observation"));
        reject(|r| r["decision"] = json!("request_human"));
    }

    #[test]
    fn human_request_is_a_valid_model_decision_but_not_a_completed_edit() {
        exercise(ORIGINAL, "next", HumanRequired, |r| {
            *r = json!({"decision":"request_human","summary":"private-reason"});
        });
    }

    #[test]
    fn append_cannot_enable_source_or_second_call_grants() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        fs::write(root.join("README.md"), ORIGINAL).unwrap();
        let (config, request, mut run) = markdown_source::inputs(root);
        let prepare = || {
            ForegroundProviderRun::prepare_markdown_append(&config, request.clone(), run.clone())
                .unwrap()
        };
        assert!(prepare().with_feedback_once(&config).is_err());
        assert!(prepare().with_snapshot_once().is_err());
        assert!(prepare().with_draft_correction_once(&config).is_err());
        assert!(prepare()
            .with_repair_once(&config, "prior", "parent")
            .is_err());
        run.approved = false;
        assert!(ForegroundProviderRun::prepare_markdown_append(&config, request, run).is_err());
    }

    #[test]
    fn preparation_requires_one_path_and_bounded_source() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        fs::write(root.join("other.md"), "other").unwrap();
        for (paths, size) in [
            (vec![], 1),
            (vec!["README.md", "other.md"], 1),
            (vec!["README.md"], LIMIT + 1),
        ] {
            fs::write(root.join("README.md"), "x".repeat(size)).unwrap();
            let (config, request, mut run) = markdown_source::inputs(root);
            run.allowed_paths = paths.into_iter().map(Into::into).collect();
            assert!(ForegroundProviderRun::prepare_markdown_append(&config, request, run).is_err());
        }
    }
}

fn tool_call_records(root: &Path) -> Vec<steerbox::domain::ToolCallRecord> {
    ToolCallRecordStore::open(root.join("tool-calls.jsonl"))
        .unwrap()
        .read_page(0, 16)
        .unwrap()
}

#[test]
fn markdown_provider_runs_policy_checkpoint_edit_verification_and_metadata_audit() {
    let directory = tempfile::tempdir().unwrap();
    let (result, calls) = run(directory.path(), "after\n", true);
    assert_eq!(result.unwrap().loop_status, LoopStatus::Completed);
    assert_eq!(
        fs::read_to_string(directory.path().join("README.md")).unwrap(),
        "after\n"
    );
    let records = calls.read_all().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].verification_status, "passed");
    assert!(records[0].input_context_hash.starts_with("sha256:"));
    let audit = format!(
        "{} {} {}",
        fs::read_to_string(directory.path().join("events.jsonl")).unwrap(),
        fs::read_to_string(directory.path().join("checkpoints.jsonl")).unwrap(),
        fs::read_to_string(directory.path().join("effects.jsonl")).unwrap()
    );
    assert!(audit.contains("model_action_verified"));
    assert!(audit.contains("before-write"));
    assert!(!audit.contains("secret-ref:markdown-fixture"));
    assert!(!audit.contains("after\\n"));

    let tool_calls = tool_call_records(directory.path());
    assert_eq!(tool_calls.len(), 4);
    assert_eq!(tool_calls[0].tool_id, "edit_markdown");
    assert_eq!(tool_calls[0].status, "started");
    assert_eq!(tool_calls[1].tool_id, "edit_markdown");
    assert_eq!(tool_calls[1].status, "completed");
    assert_eq!(tool_calls[2].tool_id, "markdown_link_check");
    assert_eq!(tool_calls[2].status, "started");
    assert_eq!(tool_calls[3].tool_id, "markdown_link_check");
    assert_eq!(tool_calls[3].status, "completed");
    assert_eq!(tool_calls[0].tool_call_id, tool_calls[1].tool_call_id);
    assert_eq!(tool_calls[2].tool_call_id, tool_calls[3].tool_call_id);
    assert_ne!(tool_calls[0].tool_call_id, tool_calls[2].tool_call_id);
    let tool_metadata = serde_json::to_string(&tool_calls).unwrap();
    assert!(!tool_metadata.contains("secret-ref:markdown-fixture"));
    assert!(!tool_metadata.contains("after\\n"));
}

#[test]
fn anthropic_markdown_provider_runs_through_protocol_specific_adapter() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(directory.path().join("README.md"), "before\n").unwrap();
    let config = RuntimeConfig::from_json_str(&json!({
        "schema_version":1,
        "project_ref":"anthropic-markdown-fixture",
        "data_root":"/temp/steerbox/anthropic-markdown-fixture",
        "model_profiles":[{"model_id":"claude-fixture","provider":"anthropic",
            "endpoint":"https://api.anthropic.example","auth_ref":"secret-ref:anthropic-markdown","capabilities":["text"]}]
    }).to_string()).unwrap();
    let request = ProviderRunRequest {
        project_id: "project".into(),
        goal_id: "goal".into(),
        loop_run_id: "loop".into(),
        task_run_id: "task".into(),
        model_id: "claude-fixture".into(),
        objective: "Update README.md".into(),
        observation: "before\n".into(),
    };
    let run = BoundedMarkdownRunConfig {
        workspace: directory.path().into(),
        allowed_paths: vec!["README.md".into()],
        checkpoint_path: directory.path().join("checkpoints.jsonl"),
        trace_path: directory.path().join("traces.jsonl"),
        side_effect_path: directory.path().join("effects.jsonl"),
        approved: true,
        human_steering_mode: HumanSteeringMode::HumanSteerableLoop,
    };
    let transport = AnthropicMarkdownTransport {
        workspace: directory.path(),
        replacement: "after\n",
    };
    let result = ForegroundProviderRun::prepare_markdown(&config, request, run)
        .unwrap()
        .run_with_anthropic_transport(
            &transport,
            EventLog::open(directory.path().join("events.jsonl")).unwrap(),
            ModelCallStore::open(directory.path().join("calls.jsonl")).unwrap(),
            StreamReporter::new(Vec::new()),
        )
        .unwrap();
    assert_eq!(result.loop_status, LoopStatus::Completed);
    assert_eq!(
        fs::read_to_string(directory.path().join("README.md")).unwrap(),
        "after\n"
    );
}

#[test]
fn markdown_verification_and_close_failure_preserve_both_errors_without_retry() {
    struct FailLoopClose;
    impl ProgressSink for FailLoopClose {
        fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
            if event.subject == ProgressSubject::Loop && event.status == ProgressStatus::Failed {
                return Err(std::io::Error::other("synthetic private close detail"));
            }
            Ok(())
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let replacement = "[missing](missing.md)\n";
    let (result, calls) = run_with_progress(
        root,
        replacement,
        true,
        "README.md",
        "complete_loop",
        FailLoopClose,
    );
    let error = result.unwrap_err();
    assert_eq!(
        error.to_string(),
        "bounded Markdown run failed and terminal close failed"
    );
    let ProviderRunError::MarkdownRunAndCloseFailed {
        original_error,
        close_error,
    } = error
    else {
        panic!("expected both the verification and close errors");
    };
    assert!(matches!(
        *original_error,
        ProviderRunError::Controller(LoopControllerError::WorkspaceToolExecution(_))
    ));
    assert!(matches!(
        *close_error,
        LoopControllerError::ProgressReport(message) if message == "synthetic private close detail"
    ));
    assert_eq!(
        fs::read_to_string(root.join("README.md")).unwrap(),
        replacement
    );
    let records = calls.read_all().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].verification_status, "failed");
    let events = fs::read_to_string(root.join("events.jsonl")).unwrap();
    assert_eq!(events.matches("\"event_type\":\"loop_failed\"").count(), 1);
    assert!(!events.contains("\"event_type\":\"loop_completed\""));
}

#[test]
fn failed_markdown_link_check_does_not_claim_completion_or_automatic_rollback() {
    let directory = tempfile::tempdir().unwrap();
    let replacement = "[missing](missing.md)\n";
    let (result, calls) = run(directory.path(), replacement, true);
    assert!(matches!(
        result,
        Err(ProviderRunError::Controller(
            LoopControllerError::WorkspaceToolExecution(_)
        ))
    ));
    assert_eq!(
        fs::read_to_string(directory.path().join("README.md")).unwrap(),
        replacement
    );
    let records = calls.read_all().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].verification_status, "failed");
    let events = fs::read_to_string(directory.path().join("events.jsonl")).unwrap();
    assert!(!events.contains("\"event_type\":\"loop_completed\""));
    assert!(events.contains("model_action_failed"));
    assert!(events.contains("loop_failed"));

    let tool_calls = tool_call_records(directory.path());
    assert_eq!(tool_calls.len(), 4);
    assert_eq!(tool_calls[0].tool_id, "edit_markdown");
    assert_eq!(tool_calls[0].status, "started");
    assert_eq!(tool_calls[1].tool_id, "edit_markdown");
    assert_eq!(tool_calls[1].status, "completed");
    assert_eq!(tool_calls[2].tool_id, "markdown_link_check");
    assert_eq!(tool_calls[2].status, "started");
    assert_eq!(tool_calls[3].tool_id, "markdown_link_check");
    // The verifier tool completed successfully; its result reported missing
    // links, so the parent workspace action is marked failed separately.
    assert_eq!(tool_calls[3].status, "completed");
    assert_eq!(tool_calls[0].tool_call_id, tool_calls[1].tool_call_id);
    assert_ne!(tool_calls[0].tool_call_id, tool_calls[2].tool_call_id);
}

#[test]
fn unapproved_markdown_edit_is_denied_without_changing_workspace() {
    let directory = tempfile::tempdir().unwrap();
    let (result, _) = run(directory.path(), "after\n", false);
    assert!(result.is_err());
    assert_eq!(
        fs::read_to_string(directory.path().join("README.md")).unwrap(),
        "before\n"
    );
}

#[test]
fn tail_link_failure_is_not_reported_as_verified_or_rolled_back() {
    let directory = tempfile::tempdir().unwrap();
    let replacement = format!("{}\n[missing](missing.md)\n", "x".repeat(16 * 1024));
    let (result, calls) = run(directory.path(), &replacement, true);
    assert!(result.is_err());
    assert_eq!(
        fs::read_to_string(directory.path().join("README.md")).unwrap(),
        replacement
    );
    assert_eq!(calls.read_all().unwrap()[0].verification_status, "failed");
    let events = fs::read_to_string(directory.path().join("events.jsonl")).unwrap();
    assert!(!events.contains("\"event_type\":\"model_action_verified\""));
    assert!(!events.contains("\"event_type\":\"loop_completed\""));
    assert!(events.contains("loop_failed"));
    let effects = fs::read_to_string(directory.path().join("effects.jsonl")).unwrap();
    assert!(effects.contains("verification_failed"));
}

#[test]
fn model_scope_does_not_grant_access_to_another_markdown_file() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(directory.path().join("OTHER.md"), "before\n").unwrap();
    let (result, calls) = run_with_path(directory.path(), "after\n", true, "OTHER.md");
    assert!(result.is_err());
    assert_eq!(
        fs::read_to_string(directory.path().join("OTHER.md")).unwrap(),
        "before\n"
    );
    assert_eq!(calls.read_failures().unwrap().len(), 1);
    assert!(calls.read_all().unwrap().is_empty());
    assert!(tool_call_records(directory.path()).is_empty());
}

#[test]
fn one_shot_markdown_runner_closes_continue_decision_as_failed() {
    let directory = tempfile::tempdir().unwrap();
    let (result, calls) = run_with_decision(
        directory.path(),
        "after\n",
        true,
        "README.md",
        "continue_observation",
    );
    assert!(result.is_err());
    assert_eq!(
        fs::read_to_string(directory.path().join("README.md")).unwrap(),
        "before\n"
    );
    let events = fs::read_to_string(directory.path().join("events.jsonl")).unwrap();
    assert!(events.contains("loop_failed"));
    assert!(!events.contains("\"event_type\":\"loop_completed\""));
    assert_eq!(calls.read_failures().unwrap().len(), 1);
    assert!(tool_call_records(directory.path()).is_empty());
}

#[test]
fn no_action_response_is_rejected_without_workspace_mutation() {
    let directory = tempfile::tempdir().unwrap();
    let (result, calls) = run_with_decision(directory.path(), "after\n", true, "", "complete_loop");
    assert!(result.is_err());
    assert_eq!(
        fs::read_to_string(directory.path().join("README.md")).unwrap(),
        "before\n"
    );
    assert_eq!(calls.read_failures().unwrap().len(), 1);
    assert!(tool_call_records(directory.path()).is_empty());
}

#[test]
fn audit_store_collisions_are_rejected_before_provider_invocation() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    fs::write(root.join("README.md"), "before\n").unwrap();
    let config = RuntimeConfig::from_json_str(&json!({
        "schema_version":1,"project_ref":"markdown-fixture","data_root":"/temp/steerbox/markdown-fixture",
        "model_profiles":[{"model_id":"test-model","provider":"openai-compatible",
            "endpoint":"https://fixture.example.test/v1","auth_ref":"secret-ref:markdown-fixture","capabilities":["text"]}]
    }).to_string()).unwrap();
    for collision in ["checkpoints.jsonl", "README.md", "events.jsonl"] {
        let run = BoundedMarkdownRunConfig {
            workspace: root.into(),
            allowed_paths: vec!["README.md".into()],
            checkpoint_path: root.join("checkpoints.jsonl"),
            trace_path: root.join(collision),
            side_effect_path: root.join("effects.jsonl"),
            approved: true,
            human_steering_mode: HumanSteeringMode::HumanSteerableLoop,
        };
        let request = ProviderRunRequest {
            project_id: "project".into(),
            goal_id: "goal".into(),
            loop_run_id: "loop".into(),
            task_run_id: "task".into(),
            model_id: "test-model".into(),
            objective: "Update README.md".into(),
            observation: "before\n".into(),
        };
        let transport = FakeTransport {
            workspace: root,
            replacement: "after\n",
            action_path: "README.md",
            decision: "complete_loop",
            calls: Cell::new(0),
        };
        let result =
            ForegroundProviderRun::prepare_markdown(&config, request, run).and_then(|prepared| {
                prepared.run_with_transport(
                    &transport,
                    EventLog::open(root.join("events.jsonl")).unwrap(),
                    ModelCallStore::open(root.join("calls.jsonl")).unwrap(),
                    StreamReporter::new(Vec::new()),
                )
            });
        assert!(result.is_err());
        assert_eq!(transport.calls.get(), 0);
    }
}

#[test]
fn model_call_store_cannot_alias_workspace_target() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    fs::write(root.join("README.md"), "before\n").unwrap();
    let config = RuntimeConfig::from_json_str(&json!({
        "schema_version":1,"project_ref":"markdown-fixture","data_root":"/temp/steerbox/markdown-fixture",
        "model_profiles":[{"model_id":"test-model","provider":"openai-compatible",
            "endpoint":"https://fixture.example.test/v1","auth_ref":"secret-ref:markdown-fixture","capabilities":["text"]}]
    }).to_string()).unwrap();
    let request = ProviderRunRequest {
        project_id: "project".into(),
        goal_id: "goal".into(),
        loop_run_id: "loop".into(),
        task_run_id: "task".into(),
        model_id: "test-model".into(),
        objective: "Update README.md".into(),
        observation: "before\n".into(),
    };
    let run = BoundedMarkdownRunConfig {
        workspace: root.into(),
        allowed_paths: vec!["README.md".into()],
        checkpoint_path: root.join("checkpoints.jsonl"),
        trace_path: root.join("traces.jsonl"),
        side_effect_path: root.join("effects.jsonl"),
        approved: true,
        human_steering_mode: HumanSteeringMode::HumanSteerableLoop,
    };
    let transport = FakeTransport {
        workspace: root,
        replacement: "after\n",
        action_path: "README.md",
        decision: "complete_loop",
        calls: Cell::new(0),
    };
    let model_calls = ModelCallStore::open(root.join("README.md")).unwrap();
    let result = ForegroundProviderRun::prepare_markdown(&config, request, run)
        .unwrap()
        .run_with_transport(
            &transport,
            EventLog::open(root.join("events.jsonl")).unwrap(),
            model_calls,
            StreamReporter::new(Vec::new()),
        );
    assert!(result.is_err());
    assert_eq!(transport.calls.get(), 0);
    assert_eq!(
        fs::read_to_string(root.join("README.md")).unwrap(),
        "before\n"
    );
}

#[cfg(unix)]
#[test]
fn symlinked_audit_store_is_rejected_before_provider_invocation() {
    use std::os::unix::fs::symlink;

    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    fs::write(root.join("README.md"), "before\n").unwrap();
    symlink(root.join("README.md"), root.join("traces.jsonl")).unwrap();
    let config = RuntimeConfig::from_json_str(&json!({
        "schema_version":1,"project_ref":"markdown-fixture","data_root":"/temp/steerbox/markdown-fixture",
        "model_profiles":[{"model_id":"test-model","provider":"openai-compatible",
            "endpoint":"https://fixture.example.test/v1","auth_ref":"secret-ref:markdown-fixture","capabilities":["text"]}]
    }).to_string()).unwrap();
    let request = ProviderRunRequest {
        project_id: "project".into(),
        goal_id: "goal".into(),
        loop_run_id: "loop".into(),
        task_run_id: "task".into(),
        model_id: "test-model".into(),
        objective: "Update README.md".into(),
        observation: "before\n".into(),
    };
    let run = BoundedMarkdownRunConfig {
        workspace: root.into(),
        allowed_paths: vec!["README.md".into()],
        checkpoint_path: root.join("checkpoints.jsonl"),
        trace_path: root.join("traces.jsonl"),
        side_effect_path: root.join("effects.jsonl"),
        approved: true,
        human_steering_mode: HumanSteeringMode::HumanSteerableLoop,
    };
    let transport = FakeTransport {
        workspace: root,
        replacement: "after\n",
        action_path: "README.md",
        decision: "complete_loop",
        calls: Cell::new(0),
    };
    let result = ForegroundProviderRun::prepare_markdown(&config, request, run)
        .unwrap()
        .run_with_transport(
            &transport,
            EventLog::open(root.join("events.jsonl")).unwrap(),
            ModelCallStore::open(root.join("calls.jsonl")).unwrap(),
            StreamReporter::new(Vec::new()),
        );
    assert!(result.is_err());
    assert_eq!(transport.calls.get(), 0);
    assert_eq!(
        fs::read_to_string(root.join("README.md")).unwrap(),
        "before\n"
    );
}

#[cfg(unix)]
#[test]
fn hardlinked_audit_store_is_rejected_before_provider_invocation() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    fs::write(root.join("README.md"), "before\n").unwrap();
    fs::hard_link(root.join("README.md"), root.join("traces.jsonl")).unwrap();
    let config = RuntimeConfig::from_json_str(&json!({
        "schema_version":1,"project_ref":"markdown-fixture","data_root":"/temp/steerbox/markdown-fixture",
        "model_profiles":[{"model_id":"test-model","provider":"openai-compatible",
            "endpoint":"https://fixture.example.test/v1","auth_ref":"secret-ref:markdown-fixture","capabilities":["text"]}]
    }).to_string()).unwrap();
    let request = ProviderRunRequest {
        project_id: "project".into(),
        goal_id: "goal".into(),
        loop_run_id: "loop".into(),
        task_run_id: "task".into(),
        model_id: "test-model".into(),
        objective: "Update README.md".into(),
        observation: "before\n".into(),
    };
    let run = BoundedMarkdownRunConfig {
        workspace: root.into(),
        allowed_paths: vec!["README.md".into()],
        checkpoint_path: root.join("checkpoints.jsonl"),
        trace_path: root.join("traces.jsonl"),
        side_effect_path: root.join("effects.jsonl"),
        approved: true,
        human_steering_mode: HumanSteeringMode::HumanSteerableLoop,
    };
    let transport = FakeTransport {
        workspace: root,
        replacement: "after\n",
        action_path: "README.md",
        decision: "complete_loop",
        calls: Cell::new(0),
    };
    let result =
        ForegroundProviderRun::prepare_markdown(&config, request, run).and_then(|prepared| {
            prepared.run_with_transport(
                &transport,
                EventLog::open(root.join("events.jsonl")).unwrap(),
                ModelCallStore::open(root.join("calls.jsonl")).unwrap(),
                StreamReporter::new(Vec::new()),
            )
        });
    assert!(result.is_err());
    assert_eq!(transport.calls.get(), 0);
    assert_eq!(
        fs::read_to_string(root.join("README.md")).unwrap(),
        "before\n"
    );
}
