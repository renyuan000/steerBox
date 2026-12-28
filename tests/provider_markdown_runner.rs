use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    cell::{Cell, RefCell},
    fs,
    path::Path,
    time::Duration,
};
use steerbox::anthropic_adapter::{AnthropicHeaders, AnthropicTransport, AnthropicTransportError};
use steerbox::domain::{
    AttemptReason, AttemptStatus, HumanSteeringMode, LoopStatus, TaskRunStatus,
};
use steerbox::event_log::EventLog;
use steerbox::loop_controller::LoopControllerError;
use steerbox::model_call_store::ModelCallStore;
use steerbox::model_contracts::ModelCallRecord;
use steerbox::provider_adapter::{ProviderTransport, TransportError, TransportResponse};
use steerbox::provider_runner::{
    BoundedMarkdownRunConfig, ForegroundProviderRun, ProviderRunError, ProviderRunRequest,
};
use steerbox::reported_token_budget::ReportedTokenBudgetError;
use steerbox::runtime_config::{ConfigError, RuntimeConfig};
use steerbox::state_store::StateStore;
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
            let state = replay_markdown(root, &records, limit, false);
            assert_eq!(
                state.task_run("task").unwrap().reported_token_budget(),
                outcome.reported_token_budget()
            );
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
        None,
        StreamReporter::new(Vec::new()),
    )
}

fn run_with_progress(
    root: &Path,
    replacement: &str,
    approved: bool,
    action_path: &str,
    decision: &str,
    limit: Option<u64>,
    progress: impl ProgressSink + 'static,
) -> (
    Result<steerbox::provider_runner::ProviderRunOutcome, ProviderRunError>,
    ModelCallStore,
) {
    fs::write(root.join("README.md"), "before\n").unwrap();
    let config = RuntimeConfig::from_json_str(&json!({
        "schema_version":1,"project_ref":"markdown-fixture","data_root":"/temp/steerbox/markdown-fixture",
        "reported_token_limit":limit,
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
    use steerbox::domain::EventEnvelope;
    use steerbox::model_adapter::{DecisionOutputRejection, ModelAdapterError};
    use steerbox::provider_runner::ProviderRunOutcome;
    use steerbox::user_command_inbox::{CommandKind, CommandStatus, UserCommand, UserCommandInbox};

    const SOURCE: &str = "# summary-echo-731\r\naction-echo-492\r\n";
    const CHANGED: &str = "concurrent edit\r\n";
    const REPLACEMENT: &str = "# updated\r\n";

    #[derive(Clone, Copy, PartialEq)]
    enum Scenario {
        Success,
        BrokenLink,
        CorrectedDraft,
        Feedback,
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
            if self.sends.get() == 1 {
                let system = wire["messages"][0]["content"].as_str().unwrap();
                assert!(system.contains("include one action only when returning complete_loop"));
                assert!(system.contains("omit action and return request_human"));
            }
            let user = &wire["messages"][2];
            assert_eq!(user["role"], "user");
            let prompt: serde_json::Value =
                serde_json::from_str(user["content"].as_str().unwrap()).unwrap();
            if self.scenario == Scenario::Feedback && self.sends.get() == 2 {
                let report: serde_json::Value =
                    serde_json::from_str(prompt["observation"].as_str().unwrap()).unwrap();
                assert_eq!(report["verification_status"], "passed");
                assert_eq!(report["write_status"], "written");
                let reply = json!({"decision":"complete_loop","summary":"verified"});
                let envelope = json!({
                    "id":"fixture-feedback","model":"test-model",
                    "choices":[{"message":{"content":reply.to_string()},"finish_reason":"stop"}],
                    "usage":{"prompt_tokens":4,"completion_tokens":5}
                });
                return Ok(TransportResponse::body(200, envelope.to_string()));
            }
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
            let replacement = if self.scenario == Scenario::BrokenLink
                || (self.scenario == Scenario::CorrectedDraft && self.sends.get() == 1)
            {
                "[missing](missing.md)\n"
            } else {
                REPLACEMENT
            };
            let reply = json!({
                "decision":"complete_loop","summary":"summary-echo-731",
                "action":{"schema_version":1,"action_id":"action-echo-492","tool_id":"edit_markdown",
                    "parameters":{"path":"README.md","expected":expected,"replacement":replacement},
                    "path_scope":{"root":self.root,"allowed_paths":["README.md"]},
                    "verification":{"verifier_tool_id":"markdown_link_check","parameters":{"path":"README.md"}}}
            });
            let envelope = json!({
                "id":"fixture-source","model":wire["model"],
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

    fn assert_expected_rejection(error: &ProviderRunError, events: &[EventEnvelope]) {
        let ProviderRunError::Controller(LoopControllerError::MarkdownActionRejected {
            audit_seq,
            cause:
                ModelAdapterError::DecisionOutputRejected {
                    reason: DecisionOutputRejection::ActionRejected,
                },
        }) = error
        else {
            panic!("expected an audited Markdown action rejection: {error:?}");
        };
        let mut failures = events
            .iter()
            .filter(|e| e.event_type == "model_call_failed");
        let failed = failures.next().unwrap();
        assert!(failures.next().is_none());
        assert_eq!(failed.sequence_no, Some(*audit_seq));
        assert_eq!(failed.payload["model_call_id"], "call-loop-step-1");
        assert_eq!(
            error.to_string(),
            format!("Markdown action rejected; audit_seq={audit_seq}")
        );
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
            let error = result.unwrap_err();
            let retained = if scenario == Scenario::PartialExpected {
                let history = EventLog::read_existing(root.join("events.jsonl")).unwrap();
                assert_expected_rejection(&error, &history);
                SOURCE
            } else {
                assert!(!error.to_string().contains("audit_seq="));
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

    struct CommandOnProgress {
        inbox: UserCommandInbox,
        kind: CommandKind,
        when: fn(&ProgressEvent) -> bool,
    }

    impl ProgressSink for CommandOnProgress {
        fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
            if (self.when)(&event) {
                let command = UserCommand::new(
                    "interrupt",
                    "operator",
                    "project",
                    "goal",
                    "task",
                    "loop",
                    self.kind,
                    "correlation",
                    json!({}),
                )
                .unwrap();
                self.inbox.submit(command).unwrap();
            }
            Ok(())
        }
    }

    const RECORDED_LIMIT: Option<u64> = Some(100);

    mod action_progress {
        use super::*;
        use std::rc::Rc;
        use ProgressStatus::{Cancelled, Completed, Failed, Paused, Started};
        use ProgressSubject::{Action, Tool};

        struct Capture {
            root: std::path::PathBuf,
            updates: Rc<RefCell<Vec<(ProgressSubject, ProgressStatus)>>>,
            interrupt: Option<CommandOnProgress>,
        }

        impl ProgressSink for Capture {
            fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
                if event.subject == Action {
                    assert_eq!(event.subject_id, "action-1");
                    assert_eq!(event.summary, None);
                    // Inspect the durable prefix at delivery, not the final history.
                    let events = EventLog::read_existing(self.root.join("events.jsonl")).unwrap();
                    let seen = |kind: &str| events.iter().any(|e| e.event_type == kind);
                    assert!(seen("model_action_started"));
                    assert_eq!(seen("model_action_verified"), event.status == Completed);
                    if event.status == Started {
                        assert!(!seen("task_run_tool_call_consumed"));
                        assert!(tool_call_records(&self.root).is_empty());
                    }
                }
                if matches!(event.subject, Action | Tool) {
                    self.updates
                        .borrow_mut()
                        .push((event.subject, event.status));
                }
                if let Some(interrupt) = &mut self.interrupt {
                    interrupt.report(event)?;
                }
                Ok(())
            }
        }

        fn check(end: Option<ProgressStatus>, tools: u32) {
            let command = match end {
                Some(Cancelled) => Some(CommandKind::Cancel),
                Some(Paused) => Some(CommandKind::Pause),
                _ => None,
            };
            check_with_command(end, tools, command);
        }

        fn check_with_command(
            end: Option<ProgressStatus>,
            tools: u32,
            command: Option<CommandKind>,
        ) {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            let updates = Rc::new(RefCell::new(Vec::new()));
            let interrupt = command.map(|kind| CommandOnProgress {
                inbox: UserCommandInbox::open(root.join("commands.jsonl")),
                kind,
                when: if tools == 0 {
                    |e| e.subject == Action && e.status == Started
                } else {
                    |e| {
                        e.subject == Tool
                            && e.subject_id == "step-1:workspace_write"
                            && e.status == Completed
                    }
                },
            });
            let replacement = if end == Some(Failed) {
                "[missing](missing.md)\n"
            } else {
                "private replacement\n"
            };
            let (result, calls) = run_with_progress(
                root,
                replacement,
                end.is_some(),
                "README.md",
                "complete_loop",
                RECORDED_LIMIT,
                Capture {
                    root: root.to_owned(),
                    updates: updates.clone(),
                    interrupt,
                },
            );
            let records = calls.read_all().unwrap();
            assert_eq!(records.len(), 1);
            assert!(calls.read_failures().unwrap().is_empty());
            let events = EventLog::read_existing(root.join("events.jsonl")).unwrap();
            let count = |kind: &str| events.iter().filter(|e| e.event_type == kind).count();
            assert_eq!(count("model_action_started"), usize::from(end.is_some()));
            assert_eq!(
                count("model_action_verified"),
                usize::from(end == Some(Completed))
            );
            assert_eq!(count("task_run_tool_call_consumed"), tools as usize);
            if command == Some(CommandKind::Takeover) {
                let receipt = UserCommandInbox::open(root.join("commands.jsonl"))
                    .latest("interrupt")
                    .unwrap();
                assert_eq!(receipt.command.command_kind, CommandKind::Takeover);
                assert_eq!(receipt.status, CommandStatus::Applied);
                // Applying the request pauses automation; it does not grant control.
                let chain = events
                    .iter()
                    .filter(|e| {
                        e.payload["command_id"] == "interrupt" || e.event_type.contains("takeover")
                    })
                    .collect::<Vec<_>>();
                assert_eq!(
                    chain
                        .iter()
                        .map(|e| e.event_type.as_str())
                        .collect::<Vec<_>>(),
                    [
                        "interrupt_requested",
                        "human_takeover_requested",
                        "interrupt_applied",
                        "user_command_applied"
                    ]
                );
                assert_eq!(
                    chain[1].payload,
                    json!({"command_id": "interrupt", "interrupt_id": "interrupt:interrupt"})
                );
                for (event, status) in [(chain[0], "requested"), (chain[2], "applied")] {
                    assert_eq!(event.payload["command_id"], "interrupt");
                    assert_eq!(event.payload["interrupt_id"], "interrupt:interrupt");
                    assert_eq!(event.payload["kind"], "takeover");
                    assert_eq!(event.payload["status"], status);
                    assert_eq!(event.payload["safe_boundary"], "next_boundary");
                    assert_eq!(event.payload["side_effect_state"], "none");
                }
                assert_eq!(chain[3].payload["command_kind"], "takeover");
                assert_eq!(count("loop_paused"), 0);
                assert_eq!(count("file_change_recorded"), 0);
                assert_eq!(count("task_run_model_settled"), 1);
            }
            assert_eq!(records[0].tool_call_count, tools);
            assert_eq!(tool_call_records(root).len(), 2 * tools as usize);
            assert_eq!(
                fs::read_to_string(root.join("README.md")).unwrap(),
                if tools == 0 { "before\n" } else { replacement }
            );

            let mut expected = Vec::new();
            if let Some(status) = end {
                expected.push((Action, Started));
                for _ in 0..tools {
                    expected.extend([(Tool, Started), (Tool, Completed)]);
                }
                expected.push((Action, status));
            }
            match end {
                Some(Completed | Failed) => {
                    let broken = end == Some(Failed);
                    if broken {
                        assert!(matches!(
                            result,
                            Err(ProviderRunError::Controller(
                                LoopControllerError::WorkspaceToolExecution(_)
                            ))
                        ));
                    } else {
                        assert_eq!(result.unwrap().loop_status, LoopStatus::Completed);
                    }
                    replay_markdown(root, &records, RECORDED_LIMIT, broken);
                }
                Some(Cancelled | Paused) | None => {
                    let state = StateStore::rebuild(&events).unwrap();
                    let task = state.task_run("task").unwrap();
                    let (status, task_status, attempt_status) = match end {
                        Some(Cancelled) => {
                            assert!(matches!(result, Err(ProviderRunError::Cancelled)));
                            if tools == 1 {
                                assert_eq!(count("interrupt_applied"), 1);
                                let applied = events
                                    .iter()
                                    .find(|e| e.event_type == "interrupt_applied")
                                    .unwrap();
                                assert_eq!(applied.payload["side_effect_state"], "known");
                            }
                            (
                                LoopStatus::Cancelled,
                                TaskRunStatus::Cancelled,
                                AttemptStatus::Cancelled,
                            )
                        }
                        Some(Paused) => {
                            assert!(matches!(
                                result,
                                Err(ProviderRunError::Controller(LoopControllerError::Paused))
                            ));
                            (
                                LoopStatus::Paused,
                                TaskRunStatus::Running,
                                AttemptStatus::Running,
                            )
                        }
                        None => {
                            assert!(matches!(
                                result,
                                Err(ProviderRunError::Controller(
                                    LoopControllerError::PolicyDenied { .. }
                                ))
                            ));
                            (
                                LoopStatus::Failed,
                                TaskRunStatus::Failed,
                                AttemptStatus::Failed,
                            )
                        }
                        _ => unreachable!(),
                    };
                    assert_eq!(state.loop_run("loop").unwrap().status, status);
                    assert_eq!(task.status, task_status);
                    assert_eq!(task.attempts.len(), 1);
                    assert_eq!(task.attempts[0].status, attempt_status);
                    assert_eq!(count("user_command_applied"), usize::from(end.is_some()));
                    assert_eq!(count("tool_call_requested"), 0);
                    assert_eq!(task.budget.steps_used, 1);
                    assert_eq!(task.budget.model_calls_used, 1);
                    assert_eq!(task.budget.tool_calls_used, tools);
                    assert_eq!(task.budget.consecutive_verification_failures, 0);
                    assert_eq!(records[0].verification_status, "not_run");
                    let tokens = task.reported_token_budget().unwrap();
                    assert_eq!(tokens.records().len(), 1);
                    assert_eq!(
                        tokens.records()[0].model_call_id(),
                        records[0].model_call_id
                    );
                    assert_eq!(tokens.known_total_tokens(), 2);
                    assert_eq!(tokens.blocked(), None);
                }
                _ => unreachable!(),
            }
            assert_eq!(*updates.borrow(), expected);
        }

        #[test]
        fn completed_only_after_verification() {
            check(Some(Completed), 2);
        }

        #[test]
        fn broken_link_fails_after_both_tools_complete() {
            check(Some(Failed), 2);
        }

        #[test]
        fn policy_denial_never_starts_an_action() {
            check(None, 0);
        }

        #[test]
        fn cancellation_on_action_start_prevents_the_first_tool() {
            check(Some(Cancelled), 0);
        }

        #[test]
        fn pause_on_action_start_prevents_the_first_tool() {
            check(Some(Paused), 0);
        }

        #[test]
        fn takeover_on_action_start_pauses_before_write_and_settles_model_usage() {
            check_with_command(Some(Paused), 0, Some(CommandKind::Takeover));
        }

        #[test]
        fn cancelled_after_write_before_verification() {
            check(Some(Cancelled), 1);
        }

        #[test]
        fn paused_after_write_before_verification() {
            check(Some(Paused), 1);
        }

        #[test]
        fn concurrent_edit_waits_for_human_on_pause_or_cancel() {
            check_concurrent_edit(false, &[CommandKind::Pause, CommandKind::Cancel]);
        }

        #[test]
        fn concurrent_edit_waits_for_human_on_takeover() {
            check_concurrent_edit(false, &[CommandKind::Takeover]);
        }

        #[test]
        fn concurrent_edit_settles_once_when_first_interrupt_request_id_conflicts() {
            check_concurrent_edit(true, &[CommandKind::Pause, CommandKind::Cancel]);
        }

        fn check_concurrent_edit(request_conflict: bool, commands: &[CommandKind]) {
            struct ConcurrentEdit {
                target: std::path::PathBuf,
                interrupt: CommandOnProgress,
            }

            impl ProgressSink for ConcurrentEdit {
                fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
                    if (self.interrupt.when)(&event) {
                        // Change the target after the checkpoint but before the editor runs.
                        assert_eq!(fs::read_to_string(&self.target)?, "before\n");
                        fs::write(&self.target, CHANGED)?;
                    }
                    self.interrupt.report(event)
                }
            }

            for &kind in commands {
                let directory = tempfile::tempdir().unwrap();
                let root = directory.path();
                if request_conflict {
                    // Occupy both ID choices without claiming the incoming run identity.
                    let mut log = EventLog::open(root.join("events.jsonl")).unwrap();
                    for id in [
                        "interrupt:interrupt_requested",
                        "@loop:loop:interrupt:interrupt_requested",
                    ] {
                        let mut prior = EventEnvelope::new(
                            "fixture",
                            id,
                            "fixture",
                            "prior",
                            "prior",
                            json!({}),
                        )
                        .unwrap();
                        prior.loop_run_id = Some("prior-loop".into());
                        log.append(prior).unwrap();
                    }
                }
                let inbox = UserCommandInbox::open(root.join("commands.jsonl"));
                let progress = ConcurrentEdit {
                    target: root.join("README.md"),
                    interrupt: CommandOnProgress {
                        inbox: inbox.clone(),
                        kind,
                        when: |e| {
                            e.subject == Tool
                                && e.subject_id == "step-1:workspace_write"
                                && e.status == Started
                        },
                    },
                };
                let (result, calls) = run_with_progress(
                    root,
                    "after\n",
                    true,
                    "README.md",
                    "complete_loop",
                    RECORDED_LIMIT,
                    progress,
                );
                let error = result.unwrap_err();
                let ProviderRunError::MarkdownRunAndCloseFailed {
                    original_error,
                    close_error,
                } = error
                else {
                    panic!("expected write and interrupt errors for {kind:?}: {error:?}");
                };
                assert!(matches!(
                    *original_error,
                    ProviderRunError::Controller(LoopControllerError::WorkspaceToolExecution(
                        ref message
                    )) if message.contains("expected file content did not match")
                ));
                let events = EventLog::read_existing(root.join("events.jsonl")).unwrap();
                let mut interrupts = events.iter().filter(|e| {
                    matches!(
                        e.event_type.as_str(),
                        "interrupt_requested" | "side_effect_uncertain"
                    )
                });
                let status = inbox.latest("interrupt").unwrap().status;
                if request_conflict {
                    assert!(matches!(
                        *close_error,
                        LoopControllerError::EventLog(
                            steerbox::event_log::EventLogError::DuplicateId
                        )
                    ));
                    assert_eq!(status, CommandStatus::Pending);
                    assert!(interrupts.next().is_none());
                } else {
                    assert!(matches!(
                        *close_error,
                        LoopControllerError::InterruptWaitingHuman
                    ));
                    assert_eq!(status, CommandStatus::WaitingHuman);
                    assert!(!events.iter().any(|e| e.event_type.contains("takeover")));
                    let request = interrupts.next().unwrap();
                    let waiting = interrupts.next().unwrap();
                    assert!(interrupts.next().is_none());
                    assert_eq!(request.event_type, "interrupt_requested");
                    assert_eq!(waiting.event_type, "side_effect_uncertain");
                    assert_eq!(request.payload["status"], "requested");
                    assert_eq!(waiting.payload["status"], "waiting_human");
                    for event in [request, waiting] {
                        assert_eq!(event.payload["command_id"], "interrupt");
                        assert_eq!(event.payload["kind"], json!(kind));
                        assert_eq!(event.payload["safe_boundary"], "human_required");
                        assert_eq!(event.payload["side_effect_state"], "side_effect_uncertain");
                    }
                }
                let state = StateStore::rebuild(&events).unwrap();
                assert_eq!(state.loop_run("loop").unwrap().status, LoopStatus::Running);
                let task = state.task_run("task").unwrap();
                assert_eq!(task.status, TaskRunStatus::Running);
                assert_eq!(task.attempts.len(), 1);
                assert_eq!(task.attempts[0].status, AttemptStatus::Running);
                assert_eq!(task.budget.model_calls_used, 1);
                assert_eq!(task.budget.tool_calls_used, 1);
                let records = calls.read_all().unwrap();
                assert_eq!(records.len(), 1);
                let settlements = events
                    .iter()
                    .filter(|e| e.event_type == "task_run_model_settled")
                    .collect::<Vec<_>>();
                assert_eq!(settlements.len(), 1, "{kind:?}");
                let tokens = task.reported_token_budget().unwrap();
                assert_eq!(tokens.records().len(), 1);
                assert_eq!(tokens.known_total_tokens(), 2);
                let usage = &tokens.records()[0];
                assert_eq!(usage.model_call_id(), records[0].model_call_id);
                assert_eq!(usage.input_tokens(), records[0].input_tokens);
                assert_eq!(usage.output_tokens(), records[0].output_tokens);
                assert_eq!(settlements[0].payload, json!(usage));
                assert!(!events.iter().any(|e| matches!(
                    e.event_type.as_str(),
                    "loop_cancelled" | "loop_paused" | "interrupt_applied" | "user_command_applied"
                )));
                assert_eq!(fs::read_to_string(root.join("README.md")).unwrap(), CHANGED);
                let tools = tool_call_records(root);
                assert_eq!(tools.len(), 2);
                assert_eq!(tools[0].tool_id, "edit_markdown");
                assert_eq!(tools[0].status, "started");
                assert_eq!(tools[1].status, "failed");
                assert_eq!(tools[0].tool_call_id, tools[1].tool_call_id);
            }
        }

        #[test]
        fn completed_flush_failure_preserves_passed_verification() {
            struct FailFlush;
            impl std::io::Write for FailFlush {
                fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                    Ok(bytes.len())
                }

                fn flush(&mut self) -> std::io::Result<()> {
                    Err(std::io::Error::other("private action flush failure"))
                }
            }

            struct FailCompleted(Capture);
            impl ProgressSink for FailCompleted {
                fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
                    self.0.report(event.clone())?;
                    if event.subject == Action && event.status == Completed {
                        return StreamReporter::new(FailFlush).report(event);
                    }
                    Ok(())
                }
            }

            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            let updates = Rc::new(RefCell::new(Vec::new()));
            let (result, calls) = run_with_progress(
                root,
                "after\n",
                true,
                "README.md",
                "complete_loop",
                RECORDED_LIMIT,
                FailCompleted(Capture {
                    root: root.to_owned(),
                    updates: updates.clone(),
                    interrupt: None,
                }),
            );
            assert!(matches!(
                result,
                Err(ProviderRunError::Controller(LoopControllerError::ProgressReport(message)))
                    if message == "private action flush failure"
            ));
            assert_eq!(
                *updates.borrow(),
                [
                    (Action, Started),
                    (Tool, Started),
                    (Tool, Completed),
                    (Tool, Started),
                    (Tool, Completed),
                    (Action, Completed),
                ]
            );
            assert_eq!(
                fs::read_to_string(root.join("README.md")).unwrap(),
                "after\n"
            );
            let records = calls.read_all().unwrap();
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].verification_status, "passed");
            assert_eq!(records[0].tool_call_count, 2);
            assert!(calls.read_failures().unwrap().is_empty());
            let events = EventLog::read_existing(root.join("events.jsonl")).unwrap();
            let count = |kind: &str| events.iter().filter(|e| e.event_type == kind).count();
            assert_eq!(count("model_action_verified"), 1);
            assert_eq!(count("model_action_failed"), 0);
            assert_eq!(count("task_run_verification_failure_consumed"), 0);
            assert_eq!(count("task_run_model_settled"), 1);
            assert_eq!(count("task_run_audit_blocked"), 1);
            assert_eq!(count("step_failed"), 1);
            assert_eq!(count("step_completed"), 0);
            assert_eq!(count("loop_completed"), 0);
            assert!(!serde_json::to_string(&events)
                .unwrap()
                .contains("private action flush failure"));
            let state = StateStore::rebuild(&events).unwrap();
            assert_eq!(state.loop_run("loop").unwrap().status, LoopStatus::Failed);
            let task = state.task_run("task").unwrap();
            assert_eq!(task.status, TaskRunStatus::Failed);
            assert_eq!(task.verification_status, "passed");
            assert_eq!(task.attempts.len(), 1);
            assert_eq!(task.attempts[0].status, AttemptStatus::Failed);
            assert_eq!(task.attempts[0].verification_status, "passed");
            assert_eq!(task.budget.model_calls_used, 1);
            assert_eq!(task.budget.tool_calls_used, 2);
            assert_eq!(task.budget.consecutive_verification_failures, 0);
            let tokens = task.reported_token_budget().unwrap();
            assert_eq!(tokens.records().len(), 1);
            assert_eq!(tokens.known_total_tokens(), 2);
            assert_eq!(
                tokens.blocked(),
                Some(ReportedTokenBudgetError::AuditFailure)
            );
        }
    }

    fn run_draft_switch(
        root: &Path,
        sink: impl ProgressSink + 'static,
    ) -> (Result<ProviderRunOutcome, ProviderRunError>, usize) {
        fs::write(root.join("README.md"), SOURCE).unwrap();
        let (mut config, request, run) = inputs(root);
        config.reported_token_limit = RECORDED_LIMIT;
        let mut alternate = config.model_profiles[0].clone();
        alternate.model_id = "draft-alternate".into();
        config.model_profiles.push(alternate);
        let digest = format!("{:x}", Sha256::digest(SOURCE.as_bytes()));
        let transport = SourceTransport {
            root,
            scenario: Scenario::CorrectedDraft,
            sends: Cell::new(0),
        };
        let unused = CountingBlockedTransport(Cell::new(0));
        let calls = ModelCallStore::open(root.join("calls.jsonl")).unwrap();
        let result =
            ForegroundProviderRun::prepare_markdown_with_source(&config, request, run, &digest)
                .unwrap()
                .with_draft_correction_model(&config, "draft-alternate")
                .unwrap()
                .run_with_draft_transports(
                    &transport,
                    &unused,
                    EventLog::open(root.join("events.jsonl")).unwrap(),
                    calls.clone(),
                    sink,
                );
        assert_eq!(unused.0.get(), 0);
        assert_eq!(calls.read_all().unwrap().len(), transport.sends.get());
        (result, transport.sends.get())
    }

    #[test]
    fn draft_switch_stop_before_child_send_does_not_resettle_parent() {
        for kind in [CommandKind::Pause, CommandKind::Cancel] {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            let sink = CommandOnProgress {
                inbox: UserCommandInbox::open(root.join("commands.jsonl")),
                kind,
                when: |e| {
                    e.subject == ProgressSubject::Step
                        && e.subject_id == "step-2"
                        && e.status == ProgressStatus::Started
                },
            };
            let (result, sends) = run_draft_switch(root, sink);
            let cancelled = kind == CommandKind::Cancel;
            if cancelled {
                assert!(matches!(result, Err(ProviderRunError::Cancelled)));
            } else {
                assert!(matches!(
                    result,
                    Err(ProviderRunError::Controller(LoopControllerError::Paused))
                ));
            }
            assert_eq!(sends, 1);
            assert_eq!(fs::read(root.join("README.md")).unwrap(), SOURCE.as_bytes());
            let events = EventLog::read_existing(root.join("events.jsonl")).unwrap();
            let state = StateStore::rebuild(&events).unwrap();
            let task = state.task_run("task").unwrap();
            let [parent, child] = task.attempts.as_slice() else {
                panic!("expected draft switch");
            };
            assert_eq!(parent.status, AttemptStatus::Failed);
            assert_eq!(
                child.status,
                if cancelled {
                    AttemptStatus::Cancelled
                } else {
                    AttemptStatus::Running
                }
            );
            assert_eq!(task.budget.model_calls_used, 1);
            assert_eq!(task.budget.tool_calls_used, 0);
            assert_eq!(task.budget.consecutive_verification_failures, 1);
            let tokens = task.reported_token_budget().unwrap();
            assert_eq!(tokens.known_total_tokens(), 3);
            assert_eq!(tokens.records().len(), 1);
            let switched = events
                .iter()
                .find(|e| e.event_type == "markdown_draft_attempt_switched")
                .unwrap();
            assert!(child.evidence_refs.contains(&switched.event_id));
        }
    }

    #[test]
    fn draft_switch_interrupted_history_never_dispatches_the_next_action() {
        use steerbox::event_log::EventLogError;
        let baseline = tempfile::tempdir().unwrap();
        let (result, sends) = run_draft_switch(baseline.path(), StreamReporter::new(Vec::new()));
        result.unwrap();
        assert_eq!(sends, 2);
        let history = EventLog::read_existing(baseline.path().join("events.jsonl")).unwrap();
        for (kind, nth, sends, attempts) in [
            ("task_run_verification_failure_consumed", 0, 1, 1),
            ("task_run_model_settled", 0, 1, 1),
            ("task_run_evidence", 0, 1, 1),
            ("attempt_finished", 0, 1, 1),
            ("attempt_started", 1, 1, 2),
            ("task_run_model_step_consumed", 1, 1, 2),
            ("task_run_tool_call_consumed", 0, 2, 2),
            ("task_run_verification_failures_reset", 0, 2, 2),
        ] {
            let offset = history
                .iter()
                .filter(|e| e.event_type == kind)
                .nth(nth)
                .unwrap()
                .sequence_no
                .unwrap();
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            let path = root.join("events.jsonl");
            let reader = EventLog::open(&path).unwrap();
            let mut prior =
                EventEnvelope::new("fixture", "prior", "fixture", "prior", "prior", json!({}))
                    .unwrap();
            prior.sequence_no = Some(u64::MAX - offset);
            fs::write(
                &path,
                format!("{}\n", serde_json::to_string(&prior).unwrap()),
            )
            .unwrap();
            let (result, actual) = run_draft_switch(root, StreamReporter::new(Vec::new()));
            let ProviderRunError::Controller(error) = result.unwrap_err() else {
                panic!("unexpected close at {kind}");
            };
            let error = if kind == "task_run_verification_failure_consumed" {
                let LoopControllerError::ObservationAndCloseFailed {
                    original_error,
                    close_error,
                } = error
                else {
                    panic!("lost rejection: {error:?}");
                };
                assert!(matches!(
                    *original_error,
                    LoopControllerError::MarkdownDraftRejected { .. }
                ));
                let receipts = ModelCallStore::open(root.join("calls.jsonl"))
                    .unwrap()
                    .read_all()
                    .unwrap();
                assert_eq!(receipts.len(), 1);
                assert_eq!(
                    receipts[0].error_class.as_deref(),
                    Some("markdown_draft_rejected")
                );
                assert_eq!(receipts[0].verification_status, "not_run");
                assert_eq!(receipts[0].tool_call_count, 0);
                *close_error
            } else {
                error
            };
            assert!(
                matches!(
                    error,
                    LoopControllerError::EventLog(EventLogError::SequenceOverflow)
                ),
                "{kind}: {error:?}"
            );
            assert_eq!(actual, sends, "{kind}");
            let written = kind == "task_run_verification_failures_reset";
            assert_eq!(
                fs::read_to_string(root.join("README.md")).unwrap(),
                if written { REPLACEMENT } else { SOURCE }
            );
            let events = reader.read_all().unwrap();
            assert_eq!(events.last().unwrap().event_type, kind);
            assert_eq!(events.last().unwrap().sequence_no, Some(u64::MAX));
            let state = StateStore::rebuild(&events[1..]).unwrap();
            let task = state.task_run("task").unwrap();
            assert_eq!(task.status, TaskRunStatus::Running);
            assert_eq!(task.attempts.len(), attempts);
            assert_eq!(
                task.budget.consecutive_verification_failures,
                u32::from(!written)
            );
        }
    }

    fn run_recorded_source(
        root: &Path,
        scenario: Scenario,
        progress: impl ProgressSink + 'static,
    ) -> (
        Result<ProviderRunOutcome, ProviderRunError>,
        ModelCallStore,
        usize,
    ) {
        fs::write(root.join("README.md"), SOURCE).unwrap();
        let (mut config, request, run) = inputs(root);
        config.reported_token_limit = RECORDED_LIMIT;
        let digest = format!("{:x}", Sha256::digest(SOURCE.as_bytes()));
        let mut prepared =
            ForegroundProviderRun::prepare_markdown_with_source(&config, request, run, &digest)
                .unwrap();
        if scenario == Scenario::Feedback {
            prepared = prepared.with_feedback_once(&config).unwrap();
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
            progress,
        );
        (result, calls, transport.sends.get())
    }

    fn run_interrupted(
        root: &Path,
        scenario: Scenario,
        kind: CommandKind,
        when: fn(&ProgressEvent) -> bool,
    ) -> (ProviderRunError, ModelCallStore, Vec<EventEnvelope>) {
        let inbox = UserCommandInbox::open(root.join("commands.jsonl"));
        let progress = CommandOnProgress {
            inbox: inbox.clone(),
            kind,
            when,
        };
        let (result, calls, sends) = run_recorded_source(root, scenario, progress);
        let error = result.unwrap_err();
        assert_eq!(sends, 1);
        assert_eq!(
            inbox.latest("interrupt").unwrap().status,
            CommandStatus::Applied
        );
        let events = EventLog::open(root.join("events.jsonl"))
            .unwrap()
            .read_all()
            .unwrap();
        for kind in [
            "task_run_model_step_consumed",
            "model_call_started",
            "user_command_applied",
            "task_run_model_settled",
        ] {
            assert_eq!(
                events.iter().filter(|e| e.event_type == kind).count(),
                1,
                "{kind}"
            );
        }
        (error, calls, events)
    }

    #[test]
    fn pause_preempts_markdown_failure_close() {
        assert_failure_close(CommandKind::Pause);
    }

    #[test]
    fn cancel_preempts_markdown_failure_close() {
        assert_failure_close(CommandKind::Cancel);
    }

    fn assert_failure_close(kind: CommandKind) {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let (error, calls, events) = run_interrupted(root, Scenario::PartialExpected, kind, |e| {
            e.subject == ProgressSubject::Model && e.status == ProgressStatus::Failed
        });
        let ProviderRunError::MarkdownRunAndCloseFailed {
            original_error,
            close_error,
        } = error
        else {
            panic!("expected both the model and close errors: {error:?}");
        };
        assert_expected_rejection(&original_error, &events);
        assert!(matches!(
            (kind, *close_error),
            (CommandKind::Pause, LoopControllerError::Paused)
                | (CommandKind::Cancel, LoopControllerError::Terminal)
        ));
        assert_eq!(fs::read(root.join("README.md")).unwrap(), SOURCE.as_bytes());
        assert!(tool_call_records(root).is_empty());
        assert!(calls.read_all().unwrap().is_empty());
        let failures = calls.read_failures().unwrap();
        assert_eq!(failures.len(), 1);
        let count = |kind: &str| events.iter().filter(|e| e.event_type == kind).count();
        assert_eq!(count("loop_failed") + count("task_run_failed"), 0);
        let state = StateStore::rebuild(&events).unwrap();
        let task = state.task_run("task").unwrap();
        let [attempt] = task.attempts.as_slice() else {
            panic!("unexpected attempt count");
        };
        let cancelled = kind == CommandKind::Cancel;
        let status = state.loop_run("loop").unwrap().status;
        let expected = if cancelled {
            LoopStatus::Cancelled
        } else {
            LoopStatus::Paused
        };
        assert_eq!(status, expected);
        assert_eq!(task.budget.steps_used, 1);
        assert_eq!(task.budget.model_calls_used, 1);
        assert_eq!(task.budget.tool_calls_used, 0);
        let tokens = task.reported_token_budget().unwrap();
        let [usage] = tokens.records() else {
            panic!("expected one failed model settlement");
        };
        assert_eq!(tokens.blocked(), None);
        assert_eq!(tokens.known_total_tokens(), 3);
        assert_eq!(usage.model_call_id(), failures[0].model_call_id);
        assert_eq!(usage.input_tokens(), failures[0].input_tokens);
        assert_eq!(usage.output_tokens(), failures[0].output_tokens);
        for event in events.iter().filter(|e| {
            matches!(
                e.event_type.as_str(),
                "model_call_started" | "model_call_failed"
            )
        }) {
            assert!(attempt.evidence_refs.contains(&event.event_id));
        }
        assert_eq!(count("attempt_finished"), usize::from(cancelled));
        assert_eq!(count("task_run_cancelled"), usize::from(cancelled));
        if cancelled {
            assert_eq!(task.status, TaskRunStatus::Cancelled);
            assert_eq!(attempt.status, AttemptStatus::Cancelled);
            assert_eq!(task.evidence_refs, attempt.evidence_refs);
        } else {
            assert_eq!(task.status, TaskRunStatus::Running);
            assert_eq!(attempt.status, AttemptStatus::Running);
        }
    }

    #[test]
    fn cancel_before_markdown_feedback_preserves_passed_verification() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let (error, calls, events) =
            run_interrupted(root, Scenario::Feedback, CommandKind::Cancel, |e| {
                e.subject == ProgressSubject::Step
                    && e.subject_id == "step-2"
                    && e.status == ProgressStatus::Started
            });
        assert!(matches!(error, ProviderRunError::Cancelled));
        assert_eq!(
            fs::read(root.join("README.md")).unwrap(),
            REPLACEMENT.as_bytes()
        );
        assert!(calls.read_failures().unwrap().is_empty());
        let records = calls.read_all().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].verification_status, "passed");
        let state = StateStore::rebuild(&events).unwrap();
        assert_eq!(
            state.loop_run("loop").unwrap().status,
            LoopStatus::Cancelled
        );
        let task = state.task_run("task").unwrap();
        let [attempt] = task.attempts.as_slice() else {
            panic!("expected only the verified write attempt");
        };
        assert_eq!(task.status, TaskRunStatus::Cancelled);
        assert_eq!(attempt.status, AttemptStatus::Cancelled);
        assert_eq!(task.verification_status, "passed");
        assert_eq!(attempt.verification_status, "passed");
        assert_eq!(task.budget.steps_used, 1);
        assert_eq!(task.budget.model_calls_used, 1);
        assert_eq!(task.budget.tool_calls_used, 2);
        let tokens = task.reported_token_budget().unwrap();
        assert_eq!(tokens.records().len(), 1);
        assert_eq!(
            tokens.records()[0].model_call_id(),
            records[0].model_call_id
        );
        assert_eq!(tokens.known_total_tokens(), 3);
        assert_eq!(tokens.blocked(), None);
        assert_eq!(task.evidence_refs, attempt.evidence_refs);
        for kind in [
            "model_action_verified",
            "model_call_completed",
            "markdown_feedback_ready",
        ] {
            let event = events.iter().find(|e| e.event_type == kind).unwrap();
            assert!(attempt.evidence_refs.contains(&event.event_id), "{kind}");
        }
    }

    #[test]
    fn broken_link_settles_the_written_edit_before_failing_the_task() {
        exercise_recorded_write(Scenario::BrokenLink);
    }

    #[test]
    fn feedback_replays_both_model_calls_in_the_verified_write_attempt() {
        exercise_recorded_write(Scenario::Feedback);
    }

    fn exercise_recorded_write(scenario: Scenario) {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let target = root.join("README.md");
        let feedback = scenario == Scenario::Feedback;
        let (result, calls, sends) =
            run_recorded_source(root, scenario, StreamReporter::new(Vec::new()));
        let records = calls.read_all().unwrap();
        assert_eq!(sends, if feedback { 2 } else { 1 });
        assert_eq!(records.len(), sends);
        assert!(calls.read_failures().unwrap().is_empty());
        let state = replay_markdown(root, &records, RECORDED_LIMIT, !feedback);
        let tokens = state
            .task_run("task")
            .unwrap()
            .reported_token_budget()
            .unwrap();
        if feedback {
            let outcome = result.unwrap();
            assert_eq!(outcome.loop_status, LoopStatus::Completed);
            assert_eq!(outcome.reported_token_budget(), Some(tokens));
            assert_eq!(tokens.known_total_tokens(), 12);
            assert_eq!(fs::read(&target).unwrap(), REPLACEMENT.as_bytes());
        } else {
            assert!(matches!(
                result,
                Err(ProviderRunError::Controller(
                    LoopControllerError::WorkspaceToolExecution(_)
                ))
            ));
            assert_eq!(tokens.known_total_tokens(), 3);
            assert_eq!(fs::read(&target).unwrap(), b"[missing](missing.md)\n");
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

    fn fallback_inputs(
        root: &Path,
        primary_model: &str,
        profiles: serde_json::Value,
        limit: Option<u64>,
    ) -> (RuntimeConfig, ProviderRunRequest, BoundedMarkdownRunConfig) {
        let config = RuntimeConfig::from_json_str(
            &json!({
                "schema_version":1,"project_ref":"fallback-markdown",
                "data_root":"/temp/steerbox/fallback-markdown",
                "reported_token_limit":limit,
                "model_profiles":profiles
            })
            .to_string(),
        )
        .unwrap();
        let request = ProviderRunRequest {
            project_id: "project".into(),
            goal_id: "goal".into(),
            loop_run_id: "loop".into(),
            task_run_id: "task".into(),
            model_id: primary_model.into(),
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

    struct FailingTransport {
        calls: Cell<usize>,
        status: u16,
        auth_ref: &'static str,
        command: Option<(UserCommandInbox, CommandKind)>,
    }

    impl FailingTransport {
        fn new(status: u16, auth_ref: &'static str) -> Self {
            Self {
                calls: Cell::new(0),
                status,
                auth_ref,
                command: None,
            }
        }

        fn with_cancel(mut self, root: &Path) -> Self {
            self.command = Some((
                UserCommandInbox::open(root.join("commands.jsonl")),
                CommandKind::Cancel,
            ));
            self
        }

        fn with_pause(mut self, root: &Path) -> Self {
            self.command = Some((
                UserCommandInbox::open(root.join("commands.jsonl")),
                CommandKind::Pause,
            ));
            self
        }

        fn record(&self) {
            self.calls.set(self.calls.get() + 1);
            if let Some((inbox, kind)) = &self.command {
                let id = match kind {
                    CommandKind::Cancel => "cancel-fallback",
                    CommandKind::Pause => "pause-fallback",
                    _ => unreachable!("fallback test command"),
                };
                let command = UserCommand::new(
                    id,
                    "operator",
                    "project",
                    "goal",
                    "task",
                    "loop",
                    *kind,
                    "correlation",
                    json!({}),
                )
                .unwrap();
                inbox.submit(command).unwrap();
            }
        }
    }

    impl ProviderTransport for &FailingTransport {
        fn send(
            &self,
            _: &str,
            auth_ref: Option<&str>,
            _: &str,
            _: Duration,
            streaming: bool,
        ) -> Result<TransportResponse, TransportError> {
            assert!(!streaming);
            assert_eq!(auth_ref, Some(self.auth_ref));
            self.record();
            Ok(TransportResponse::body(self.status, "{}"))
        }
    }

    impl AnthropicTransport for &FailingTransport {
        fn send(
            &self,
            _: &str,
            headers: &AnthropicHeaders,
            _: &str,
            _: Duration,
            streaming: bool,
        ) -> Result<TransportResponse, AnthropicTransportError> {
            assert!(!streaming);
            assert_eq!(headers.api_key_ref.as_deref(), Some(self.auth_ref));
            self.record();
            Ok(TransportResponse::body(self.status, "{}"))
        }
    }

    fn markdown_action(
        workspace: &Path,
        path: &str,
        expected: &str,
        replacement: &str,
    ) -> serde_json::Value {
        json!({
            "decision":"complete_loop","summary":"bounded fallback edit",
            "action":{"schema_version":1,"action_id":"fallback-edit-1","tool_id":"edit_markdown",
                "parameters":{"path":path,"expected":expected,"replacement":replacement},
                "path_scope":{"root":workspace,"allowed_paths":[path]},
                "verification":{"verifier_tool_id":"markdown_link_check","parameters":{"path":path}}}
        })
    }

    struct ChatEditTransport<'a> {
        calls: Cell<usize>,
        auth_ref: &'static str,
        model_id: &'static str,
        workspace: &'a Path,
        path: &'static str,
        replacement: &'static str,
    }

    impl ProviderTransport for &ChatEditTransport<'_> {
        fn send(
            &self,
            _: &str,
            auth_ref: Option<&str>,
            body: &str,
            _: Duration,
            streaming: bool,
        ) -> Result<TransportResponse, TransportError> {
            self.calls.set(self.calls.get() + 1);
            assert!(!streaming);
            assert_eq!(auth_ref, Some(self.auth_ref));
            let wire: serde_json::Value = serde_json::from_str(body).unwrap();
            assert_eq!(wire["model"], self.model_id);
            let reply = markdown_action(self.workspace, self.path, SOURCE, self.replacement);
            Ok(TransportResponse::body(
                200,
                json!({
                    "id":"chat-fallback-primary","model":self.model_id,
                    "choices":[{"message":{"content":reply.to_string()},"finish_reason":"stop"}],
                    "usage":{"prompt_tokens":1,"completion_tokens":2}
                })
                .to_string(),
            ))
        }
    }

    struct AnthropicEditTransport<'a> {
        calls: Cell<usize>,
        auth_ref: &'static str,
        model_id: &'static str,
        workspace: &'a Path,
        replacement: &'static str,
    }

    impl AnthropicTransport for &AnthropicEditTransport<'_> {
        fn send(
            &self,
            _: &str,
            headers: &AnthropicHeaders,
            body: &str,
            _: Duration,
            streaming: bool,
        ) -> Result<TransportResponse, AnthropicTransportError> {
            self.calls.set(self.calls.get() + 1);
            assert!(!streaming);
            assert_eq!(headers.api_key_ref.as_deref(), Some(self.auth_ref));
            let wire: serde_json::Value = serde_json::from_str(body).unwrap();
            assert_eq!(wire["model"], self.model_id);
            let reply = markdown_action(self.workspace, "README.md", SOURCE, self.replacement);
            Ok(TransportResponse::body(
                200,
                json!({
                    "id":"anthropic-fallback","type":"message","role":"assistant",
                    "model":self.model_id,
                    "content":[{"type":"text","text":reply.to_string()}],
                    "stop_reason":"end_turn",
                    "usage":{"input_tokens":3,"output_tokens":2}
                })
                .to_string(),
            ))
        }
    }

    struct ResponsesEditTransport<'a> {
        calls: Cell<usize>,
        auth_ref: &'static str,
        model_id: &'static str,
        workspace: &'a Path,
        replacement: &'static str,
    }

    impl ProviderTransport for &ResponsesEditTransport<'_> {
        fn send(
            &self,
            _: &str,
            auth_ref: Option<&str>,
            body: &str,
            _: Duration,
            streaming: bool,
        ) -> Result<TransportResponse, TransportError> {
            self.calls.set(self.calls.get() + 1);
            assert!(!streaming);
            assert_eq!(auth_ref, Some(self.auth_ref));
            let wire: serde_json::Value = serde_json::from_str(body).unwrap();
            assert_eq!(wire["model"], self.model_id);
            assert!(wire["input"].is_array());
            let reply = markdown_action(self.workspace, "README.md", SOURCE, self.replacement);
            Ok(TransportResponse::body(
                200,
                json!({
                    "object":"response","id":"responses-fallback","model":self.model_id,
                    "status":"completed",
                    "output":[{"type":"message","role":"assistant","status":"completed",
                        "content":[{"type":"output_text","text":reply.to_string()}]}],
                    "usage":{"input_tokens":3,"output_tokens":2}
                })
                .to_string(),
            ))
        }
    }

    struct CapturingProviderTransport<'a, T> {
        inner: T,
        bodies: &'a RefCell<Vec<String>>,
    }

    impl<T: ProviderTransport> ProviderTransport for CapturingProviderTransport<'_, T> {
        fn send(
            &self,
            endpoint: &str,
            auth_ref: Option<&str>,
            body: &str,
            timeout: Duration,
            streaming: bool,
        ) -> Result<TransportResponse, TransportError> {
            let result = self
                .inner
                .send(endpoint, auth_ref, body, timeout, streaming);
            self.bodies.borrow_mut().push(body.to_owned());
            result
        }
    }

    struct CapturingAnthropicTransport<'a, T> {
        inner: T,
        bodies: &'a RefCell<Vec<String>>,
    }

    impl<T: AnthropicTransport> AnthropicTransport for CapturingAnthropicTransport<'_, T> {
        fn send(
            &self,
            endpoint: &str,
            headers: &AnthropicHeaders,
            body: &str,
            timeout: Duration,
            streaming: bool,
        ) -> Result<TransportResponse, AnthropicTransportError> {
            let result = self.inner.send(endpoint, headers, body, timeout, streaming);
            self.bodies.borrow_mut().push(body.to_owned());
            result
        }
    }

    struct ChatDecisionTransport<'a> {
        calls: Cell<usize>,
        auth_ref: &'static str,
        model_id: &'static str,
        content: &'a str,
    }

    impl ProviderTransport for &ChatDecisionTransport<'_> {
        fn send(
            &self,
            _: &str,
            auth_ref: Option<&str>,
            body: &str,
            _: Duration,
            streaming: bool,
        ) -> Result<TransportResponse, TransportError> {
            self.calls.set(self.calls.get() + 1);
            assert!(!streaming);
            assert_eq!(auth_ref, Some(self.auth_ref));
            let wire: serde_json::Value = serde_json::from_str(body).unwrap();
            assert_eq!(wire["model"], self.model_id);
            Ok(TransportResponse::body(
                200,
                json!({
                    "id":"chat-fallback-decision","model":self.model_id,
                    "choices":[{"message":{"content":self.content},"finish_reason":"stop"}],
                    "usage":{"prompt_tokens":1,"completion_tokens":2}
                })
                .to_string(),
            ))
        }
    }

    struct AnthropicActionTransport<'a> {
        calls: Cell<usize>,
        auth_ref: &'static str,
        model_id: &'static str,
        content: &'a str,
    }

    impl AnthropicTransport for &AnthropicActionTransport<'_> {
        fn send(
            &self,
            _: &str,
            headers: &AnthropicHeaders,
            body: &str,
            _: Duration,
            streaming: bool,
        ) -> Result<TransportResponse, AnthropicTransportError> {
            self.calls.set(self.calls.get() + 1);
            assert!(!streaming);
            assert_eq!(headers.api_key_ref.as_deref(), Some(self.auth_ref));
            let wire: serde_json::Value = serde_json::from_str(body).unwrap();
            assert_eq!(wire["model"], self.model_id);
            Ok(TransportResponse::body(
                200,
                json!({
                    "id":"anthropic-fallback-action","type":"message","role":"assistant",
                    "model":self.model_id,
                    "content":[{"type":"text","text":self.content}],
                    "stop_reason":"end_turn",
                    "usage":{"input_tokens":3,"output_tokens":2}
                })
                .to_string(),
            ))
        }
    }

    fn fallback_profiles(
        primary: (&str, &str, &str, &str),
        fallback: (&str, &str, &str, &str),
    ) -> serde_json::Value {
        let profile = |(model, provider, protocol, auth): (&str, &str, &str, &str)| {
            json!({
                "model_id":model,"provider":provider,"endpoint_protocol":protocol,
                "endpoint":format!("https://{provider}.example.test/v1"),
                "auth_ref":auth,"capabilities":["text"]
            })
        };
        json!([profile(primary), profile(fallback)])
    }

    #[test]
    fn fallback_builder_rejects_feedback_correction_and_repair_in_both_orders() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        fs::write(root.join("README.md"), SOURCE).unwrap();
        let profiles = fallback_profiles(
            (
                "primary-chat",
                "relay-chat",
                "openai-compatible-chat",
                "secret-ref:primary-chat",
            ),
            (
                "fallback-anthropic",
                "relay-anthropic",
                "anthropic-messages",
                "secret-ref:fallback-anthropic",
            ),
        );
        let (config, request, run) = fallback_inputs(root, "primary-chat", profiles, None);
        let digest = format!("{:x}", Sha256::digest(SOURCE.as_bytes()));
        let prepare = || {
            ForegroundProviderRun::prepare_markdown_with_source(
                &config,
                request.clone(),
                run.clone(),
                &digest,
            )
            .unwrap()
        };
        let prepared = || {
            prepare()
                .with_fallback_model_once(&config, "fallback-anthropic")
                .unwrap()
        };
        assert!(prepared().with_feedback_once(&config).is_err());
        assert!(prepare()
            .with_feedback_once(&config)
            .unwrap()
            .with_fallback_model_once(&config, "fallback-anthropic")
            .is_err());
        assert!(prepared().with_draft_correction_once(&config).is_err());
        assert!(prepare()
            .with_draft_correction_once(&config)
            .unwrap()
            .with_fallback_model_once(&config, "fallback-anthropic")
            .is_err());
        assert!(prepared()
            .with_draft_correction_model(&config, "fallback-anthropic")
            .is_err());
        assert!(prepared()
            .with_repair_once(&config, "parent-loop", "parent-task")
            .is_err());
        assert!(prepare()
            .with_repair_once(&config, "parent-loop", "parent-task")
            .unwrap()
            .with_fallback_model_once(&config, "fallback-anthropic")
            .is_err());
    }

    #[test]
    fn fallback_chat_provider_failure_writes_once_in_same_task_run() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        fs::write(root.join("README.md"), SOURCE).unwrap();
        let (config, request, run) = fallback_inputs(
            root,
            "primary-chat",
            fallback_profiles(
                (
                    "primary-chat",
                    "relay-chat",
                    "openai-compatible-chat",
                    "secret-ref:primary-chat",
                ),
                (
                    "fallback-anthropic",
                    "relay-anthropic",
                    "anthropic-messages",
                    "secret-ref:fallback-anthropic",
                ),
            ),
            None,
        );
        let digest = format!("{:x}", Sha256::digest(SOURCE.as_bytes()));
        let primary = FailingTransport::new(503, "secret-ref:primary-chat");
        let fallback = AnthropicEditTransport {
            calls: Cell::new(0),
            auth_ref: "secret-ref:fallback-anthropic",
            model_id: "fallback-anthropic",
            workspace: root,
            replacement: REPLACEMENT,
        };
        let calls = ModelCallStore::open(root.join("calls.jsonl")).unwrap();
        let bodies = RefCell::new(Vec::new());
        let outcome =
            ForegroundProviderRun::prepare_markdown_with_source(&config, request, run, &digest)
                .unwrap()
                .with_fallback_model_once(&config, "fallback-anthropic")
                .unwrap()
                .run_with_fallback_transports(
                    &primary,
                    CapturingAnthropicTransport {
                        inner: &fallback,
                        bodies: &bodies,
                    },
                    EventLog::open(root.join("events.jsonl")).unwrap(),
                    calls.clone(),
                    StreamReporter::new(Vec::new()),
                )
                .unwrap();
        assert_eq!(outcome.loop_status, LoopStatus::Completed);
        assert_eq!(primary.calls.get(), 1);
        assert_eq!(fallback.calls.get(), 1);
        assert_eq!(
            fs::read(root.join("README.md")).unwrap(),
            REPLACEMENT.as_bytes()
        );
        assert!(bodies
            .borrow()
            .iter()
            .any(|body| body.contains("summary-echo-731")));
        assert_eq!(calls.read_all().unwrap().len(), 1);
        let failures = calls.read_failures().unwrap();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].model_id, "primary-chat");
        let events = EventLog::read_existing(root.join("events.jsonl")).unwrap();
        let fallback_events: Vec<_> = events
            .iter()
            .filter(|event| event.event_type == "model_route_fallback")
            .collect();
        assert_eq!(fallback_events.len(), 1);
        assert_eq!(fallback_events[0].payload["from_model"], "primary-chat");
        assert_eq!(fallback_events[0].payload["to_model"], "fallback-anthropic");
        let state = StateStore::rebuild(&events).unwrap();
        let task = state.task_run("task").unwrap();
        assert_eq!(task.status, TaskRunStatus::Succeeded);
        let [parent, child] = task.attempts.as_slice() else {
            panic!("expected primary and fallback attempts");
        };
        assert_eq!(parent.status, AttemptStatus::Failed);
        assert_eq!(child.reason, AttemptReason::Fallback);
        assert_eq!(
            child.parent_attempt_id.as_deref(),
            Some(parent.attempt_id.as_str())
        );
        assert_eq!(child.status, AttemptStatus::Succeeded);
        assert_eq!(child.verification_status, "passed");
        assert_eq!(task.budget.steps_used, 2);
        assert_eq!(task.budget.model_calls_used, 2);
        assert_eq!(task.budget.attempts_used, 2);
        assert_eq!(task.budget.tool_calls_used, 2);
    }

    #[test]
    fn fallback_messages_provider_failure_uses_responses_once() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        fs::write(root.join("README.md"), SOURCE).unwrap();
        let (config, request, run) = fallback_inputs(
            root,
            "primary-anthropic",
            fallback_profiles(
                (
                    "primary-anthropic",
                    "relay-anthropic",
                    "anthropic-messages",
                    "secret-ref:primary-anthropic",
                ),
                (
                    "fallback-responses",
                    "relay-responses",
                    "openai-responses",
                    "secret-ref:fallback-responses",
                ),
            ),
            None,
        );
        let digest = format!("{:x}", Sha256::digest(SOURCE.as_bytes()));
        let primary = FailingTransport::new(503, "secret-ref:primary-anthropic");
        let fallback = ResponsesEditTransport {
            calls: Cell::new(0),
            auth_ref: "secret-ref:fallback-responses",
            model_id: "fallback-responses",
            workspace: root,
            replacement: REPLACEMENT,
        };
        let calls = ModelCallStore::open(root.join("calls.jsonl")).unwrap();
        let bodies = RefCell::new(Vec::new());
        let outcome =
            ForegroundProviderRun::prepare_markdown_with_source(&config, request, run, &digest)
                .unwrap()
                .with_fallback_model_once(&config, "fallback-responses")
                .unwrap()
                .run_with_fallback_transports(
                    CapturingProviderTransport {
                        inner: &fallback,
                        bodies: &bodies,
                    },
                    &primary,
                    EventLog::open(root.join("events.jsonl")).unwrap(),
                    calls.clone(),
                    StreamReporter::new(Vec::new()),
                )
                .unwrap();
        assert_eq!(outcome.loop_status, LoopStatus::Completed);
        assert_eq!(primary.calls.get(), 1);
        assert_eq!(fallback.calls.get(), 1);
        assert_eq!(
            fs::read(root.join("README.md")).unwrap(),
            REPLACEMENT.as_bytes()
        );
        assert!(bodies
            .borrow()
            .iter()
            .any(|body| body.contains("summary-echo-731")));
        assert_eq!(calls.read_all().unwrap().len(), 1);
        assert_eq!(calls.read_failures().unwrap().len(), 1);
    }

    fn run_primary_failure_without_fallback(
        root: &Path,
        primary_status: u16,
        primary_is_chat: bool,
        limit: Option<u64>,
        command: Option<CommandKind>,
    ) -> (Result<ProviderRunOutcome, ProviderRunError>, usize, usize) {
        fs::write(root.join("README.md"), SOURCE).unwrap();
        let (profiles, primary_model, primary_ref, fallback_model, fallback_ref) =
            if primary_is_chat {
                (
                    fallback_profiles(
                        (
                            "primary-chat",
                            "relay-chat",
                            "openai-compatible-chat",
                            "secret-ref:primary-chat",
                        ),
                        (
                            "fallback-anthropic",
                            "relay-anthropic",
                            "anthropic-messages",
                            "secret-ref:fallback-anthropic",
                        ),
                    ),
                    "primary-chat",
                    "secret-ref:primary-chat",
                    "fallback-anthropic",
                    "secret-ref:fallback-anthropic",
                )
            } else {
                (
                    fallback_profiles(
                        (
                            "primary-anthropic",
                            "relay-anthropic",
                            "anthropic-messages",
                            "secret-ref:primary-anthropic",
                        ),
                        (
                            "fallback-responses",
                            "relay-responses",
                            "openai-responses",
                            "secret-ref:fallback-responses",
                        ),
                    ),
                    "primary-anthropic",
                    "secret-ref:primary-anthropic",
                    "fallback-responses",
                    "secret-ref:fallback-responses",
                )
            };
        let (config, request, run) = fallback_inputs(root, primary_model, profiles, limit);
        let digest = format!("{:x}", Sha256::digest(SOURCE.as_bytes()));
        let mut primary = FailingTransport::new(primary_status, primary_ref);
        if let Some(kind) = command {
            primary = match kind {
                CommandKind::Cancel => primary.with_cancel(root),
                CommandKind::Pause => primary.with_pause(root),
                _ => unreachable!("fallback test command"),
            };
        }
        let anthropic_fallback = AnthropicEditTransport {
            calls: Cell::new(0),
            auth_ref: fallback_ref,
            model_id: fallback_model,
            workspace: root,
            replacement: REPLACEMENT,
        };
        let responses_fallback = ResponsesEditTransport {
            calls: Cell::new(0),
            auth_ref: fallback_ref,
            model_id: fallback_model,
            workspace: root,
            replacement: REPLACEMENT,
        };
        let calls = ModelCallStore::open(root.join("calls.jsonl")).unwrap();
        let prepared =
            ForegroundProviderRun::prepare_markdown_with_source(&config, request, run, &digest)
                .unwrap()
                .with_fallback_model_once(&config, fallback_model)
                .unwrap();
        let result = if primary_is_chat {
            prepared.run_with_fallback_transports(
                &primary,
                &anthropic_fallback,
                EventLog::open(root.join("events.jsonl")).unwrap(),
                calls.clone(),
                StreamReporter::new(Vec::new()),
            )
        } else {
            prepared.run_with_fallback_transports(
                &responses_fallback,
                &primary,
                EventLog::open(root.join("events.jsonl")).unwrap(),
                calls.clone(),
                StreamReporter::new(Vec::new()),
            )
        };
        let fallback_sends = if primary_is_chat {
            anthropic_fallback.calls.get()
        } else {
            responses_fallback.calls.get()
        };
        (result, primary.calls.get(), fallback_sends)
    }

    #[test]
    fn non_retryable_provider_failure_never_starts_fallback() {
        let directory = tempfile::tempdir().unwrap();
        let (result, primary, fallback) =
            run_primary_failure_without_fallback(directory.path(), 401, true, None, None);
        assert!(result.is_err());
        assert_eq!(primary, 1);
        assert_eq!(fallback, 0);
        assert_eq!(
            fs::read(directory.path().join("README.md")).unwrap(),
            SOURCE.as_bytes()
        );
        let events = EventLog::read_existing(directory.path().join("events.jsonl")).unwrap();
        assert!(!events
            .iter()
            .any(|event| event.event_type == "model_route_fallback"));
        let state = StateStore::rebuild(&events).unwrap();
        assert_eq!(state.task_run("task").unwrap().attempts.len(), 1);
    }

    #[test]
    fn parsed_action_rejection_never_starts_fallback() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        fs::write(root.join("README.md"), SOURCE).unwrap();
        let config = RuntimeConfig::from_json_str(
            &json!({
                "schema_version":1,"project_ref":"fallback-markdown",
                "data_root":"/temp/steerbox/fallback-markdown",
                "model_profiles":fallback_profiles(
                    ("primary-chat","relay-chat","openai-compatible-chat","secret-ref:primary-chat"),
                    ("fallback-anthropic","relay-anthropic","anthropic-messages","secret-ref:fallback-anthropic"))
            }).to_string()).unwrap();
        let request = ProviderRunRequest {
            project_id: "project".into(),
            goal_id: "goal".into(),
            loop_run_id: "loop".into(),
            task_run_id: "task".into(),
            model_id: "primary-chat".into(),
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
        let digest = format!("{:x}", Sha256::digest(SOURCE.as_bytes()));
        let primary = ChatEditTransport {
            calls: Cell::new(0),
            auth_ref: "secret-ref:primary-chat",
            model_id: "primary-chat",
            workspace: root,
            path: "OTHER.md",
            replacement: "after\n",
        };
        let fallback = AnthropicEditTransport {
            calls: Cell::new(0),
            auth_ref: "secret-ref:fallback-anthropic",
            model_id: "fallback-anthropic",
            workspace: root,
            replacement: REPLACEMENT,
        };
        let calls = ModelCallStore::open(root.join("calls.jsonl")).unwrap();
        let result =
            ForegroundProviderRun::prepare_markdown_with_source(&config, request, run, &digest)
                .unwrap()
                .with_fallback_model_once(&config, "fallback-anthropic")
                .unwrap()
                .run_with_fallback_transports(
                    &primary,
                    &fallback,
                    EventLog::open(root.join("events.jsonl")).unwrap(),
                    calls.clone(),
                    StreamReporter::new(Vec::new()),
                );
        assert!(result.is_err());
        assert_eq!(primary.calls.get(), 1);
        assert_eq!(fallback.calls.get(), 0);
        assert_eq!(fs::read(root.join("README.md")).unwrap(), SOURCE.as_bytes());
    }

    #[test]
    fn pending_cancel_before_fallback_prevents_second_send() {
        let directory = tempfile::tempdir().unwrap();
        let (result, primary, fallback) = run_primary_failure_without_fallback(
            directory.path(),
            503,
            true,
            None,
            Some(CommandKind::Cancel),
        );
        assert!(result.is_err());
        assert_eq!(primary, 1);
        assert_eq!(fallback, 0);
        assert_eq!(
            fs::read(directory.path().join("README.md")).unwrap(),
            SOURCE.as_bytes()
        );
        let events = EventLog::read_existing(directory.path().join("events.jsonl")).unwrap();
        assert!(!events
            .iter()
            .any(|event| event.event_type == "model_route_fallback"));
        assert!(events
            .iter()
            .any(|event| event.event_type == "loop_cancelled"));
    }

    #[test]
    fn reported_token_gate_before_fallback_prevents_second_send() {
        let directory = tempfile::tempdir().unwrap();
        let (result, primary, fallback) =
            run_primary_failure_without_fallback(directory.path(), 503, true, Some(100), None);
        assert!(result.is_err());
        assert_eq!(primary, 1);
        assert_eq!(fallback, 0);
        assert_eq!(
            fs::read(directory.path().join("README.md")).unwrap(),
            SOURCE.as_bytes()
        );
        let events = EventLog::read_existing(directory.path().join("events.jsonl")).unwrap();
        assert!(!events
            .iter()
            .any(|event| event.event_type == "model_route_fallback"));
    }

    #[test]
    fn fallback_failure_stops_after_two_sends_and_preserves_workspace() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        fs::write(root.join("README.md"), SOURCE).unwrap();
        let (config, request, run) = fallback_inputs(
            root,
            "primary-chat",
            fallback_profiles(
                (
                    "primary-chat",
                    "relay-chat",
                    "openai-compatible-chat",
                    "secret-ref:primary-chat",
                ),
                (
                    "fallback-anthropic",
                    "relay-anthropic",
                    "anthropic-messages",
                    "secret-ref:fallback-anthropic",
                ),
            ),
            None,
        );
        let digest = format!("{:x}", Sha256::digest(SOURCE.as_bytes()));
        let primary = FailingTransport::new(503, "secret-ref:primary-chat");
        let fallback = FailingTransport::new(503, "secret-ref:fallback-anthropic");
        let calls = ModelCallStore::open(root.join("calls.jsonl")).unwrap();
        let result =
            ForegroundProviderRun::prepare_markdown_with_source(&config, request, run, &digest)
                .unwrap()
                .with_fallback_model_once(&config, "fallback-anthropic")
                .unwrap()
                .run_with_fallback_transports(
                    &primary,
                    &fallback,
                    EventLog::open(root.join("events.jsonl")).unwrap(),
                    calls.clone(),
                    StreamReporter::new(Vec::new()),
                );
        assert!(result.is_err());
        assert_eq!(primary.calls.get(), 1);
        assert_eq!(fallback.calls.get(), 1);
        assert_eq!(fs::read(root.join("README.md")).unwrap(), SOURCE.as_bytes());
        let events = EventLog::read_existing(root.join("events.jsonl")).unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|event| event.event_type == "model_route_fallback")
                .count(),
            1
        );
        let state = StateStore::rebuild(&events).unwrap();
        let task = state.task_run("task").unwrap();
        assert_eq!(task.status, TaskRunStatus::Failed);
        assert_eq!(task.attempts.len(), 2);
        assert_eq!(task.attempts[1].reason, AttemptReason::Fallback);
        assert_eq!(task.attempts[1].status, AttemptStatus::Failed);
        assert_eq!(calls.read_failures().unwrap().len(), 2);
    }

    #[test]
    fn post_write_verification_failure_never_falls_back() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        fs::write(root.join("README.md"), SOURCE).unwrap();
        let (config, request, run) = fallback_inputs(
            root,
            "primary-chat",
            fallback_profiles(
                (
                    "primary-chat",
                    "relay-chat",
                    "openai-compatible-chat",
                    "secret-ref:primary-chat",
                ),
                (
                    "fallback-anthropic",
                    "relay-anthropic",
                    "anthropic-messages",
                    "secret-ref:fallback-anthropic",
                ),
            ),
            None,
        );
        let digest = format!("{:x}", Sha256::digest(SOURCE.as_bytes()));
        let replacement = "# updated\n[broken](missing.md)\n";
        let primary = ChatEditTransport {
            calls: Cell::new(0),
            auth_ref: "secret-ref:primary-chat",
            model_id: "primary-chat",
            workspace: root,
            path: "README.md",
            replacement,
        };
        let fallback = AnthropicEditTransport {
            calls: Cell::new(0),
            auth_ref: "secret-ref:fallback-anthropic",
            model_id: "fallback-anthropic",
            workspace: root,
            replacement: REPLACEMENT,
        };
        let calls = ModelCallStore::open(root.join("calls.jsonl")).unwrap();
        let result =
            ForegroundProviderRun::prepare_markdown_with_source(&config, request, run, &digest)
                .unwrap()
                .with_fallback_model_once(&config, "fallback-anthropic")
                .unwrap()
                .run_with_fallback_transports(
                    &primary,
                    &fallback,
                    EventLog::open(root.join("events.jsonl")).unwrap(),
                    calls,
                    StreamReporter::new(Vec::new()),
                );
        assert!(result.is_err());
        assert_eq!(primary.calls.get(), 1);
        assert_eq!(fallback.calls.get(), 0);
        assert_eq!(
            fs::read_to_string(root.join("README.md")).unwrap(),
            replacement
        );
        let events = EventLog::read_existing(root.join("events.jsonl")).unwrap();
        assert!(!events
            .iter()
            .any(|event| event.event_type == "model_route_fallback"));
    }

    #[test]
    fn request_human_decision_rejection_never_falls_back() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        fs::write(root.join("README.md"), SOURCE).unwrap();
        let (config, request, run) = fallback_inputs(
            root,
            "primary-chat",
            fallback_profiles(
                (
                    "primary-chat",
                    "relay-chat",
                    "openai-compatible-chat",
                    "secret-ref:primary-chat",
                ),
                (
                    "fallback-anthropic",
                    "relay-anthropic",
                    "anthropic-messages",
                    "secret-ref:fallback-anthropic",
                ),
            ),
            None,
        );
        let digest = format!("{:x}", Sha256::digest(SOURCE.as_bytes()));
        let content = json!({
            "decision":"request_human",
            "summary":"the primary model requested human input"
        })
        .to_string();
        let primary = ChatDecisionTransport {
            calls: Cell::new(0),
            auth_ref: "secret-ref:primary-chat",
            model_id: "primary-chat",
            content: &content,
        };
        let fallback = AnthropicEditTransport {
            calls: Cell::new(0),
            auth_ref: "secret-ref:fallback-anthropic",
            model_id: "fallback-anthropic",
            workspace: root,
            replacement: REPLACEMENT,
        };
        let result =
            ForegroundProviderRun::prepare_markdown_with_source(&config, request, run, &digest)
                .unwrap()
                .with_fallback_model_once(&config, "fallback-anthropic")
                .unwrap()
                .run_with_fallback_transports(
                    &primary,
                    &fallback,
                    EventLog::open(root.join("events.jsonl")).unwrap(),
                    ModelCallStore::open(root.join("calls.jsonl")).unwrap(),
                    StreamReporter::new(Vec::new()),
                );
        assert!(result.is_err());
        assert_eq!(primary.calls.get(), 1);
        assert_eq!(fallback.calls.get(), 0);
        assert_eq!(fs::read(root.join("README.md")).unwrap(), SOURCE.as_bytes());
        let events = EventLog::read_existing(root.join("events.jsonl")).unwrap();
        assert!(!events
            .iter()
            .any(|event| event.event_type == "model_route_fallback"));
    }

    #[test]
    fn pending_pause_before_fallback_prevents_second_send() {
        let directory = tempfile::tempdir().unwrap();
        let (result, primary, fallback) = run_primary_failure_without_fallback(
            directory.path(),
            503,
            true,
            None,
            Some(CommandKind::Pause),
        );
        assert!(result.is_err());
        assert_eq!(primary, 1);
        assert_eq!(fallback, 0);
        assert_eq!(
            fs::read(directory.path().join("README.md")).unwrap(),
            SOURCE.as_bytes()
        );
        let events = EventLog::read_existing(directory.path().join("events.jsonl")).unwrap();
        assert!(!events
            .iter()
            .any(|event| event.event_type == "model_route_fallback"));
        assert_eq!(
            events
                .iter()
                .filter(|event| event.event_type == "loop_paused")
                .count(),
            1
        );
    }

    #[test]
    fn append_mode_fallback_writes_the_authorized_append_once() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        fs::write(root.join("README.md"), SOURCE).unwrap();
        let (config, request, run) = fallback_inputs(
            root,
            "primary-chat",
            fallback_profiles(
                (
                    "primary-chat",
                    "relay-chat",
                    "openai-compatible-chat",
                    "secret-ref:primary-chat",
                ),
                (
                    "fallback-anthropic",
                    "relay-anthropic",
                    "anthropic-messages",
                    "secret-ref:fallback-anthropic",
                ),
            ),
            None,
        );
        let append = "# appended\n";
        let content = json!({
            "decision":"complete_loop","summary":"append fallback",
            "action":{"schema_version":1,"action_id":"fallback-append-1","tool_id":"edit_markdown",
                "parameters":{"path":"README.md","append":append},
                "path_scope":{"root":root,"allowed_paths":["README.md"]},
                "verification":{"verifier_tool_id":"markdown_link_check","parameters":{"path":"README.md"}}}
        })
        .to_string();
        let primary = FailingTransport::new(503, "secret-ref:primary-chat");
        let fallback = AnthropicActionTransport {
            calls: Cell::new(0),
            auth_ref: "secret-ref:fallback-anthropic",
            model_id: "fallback-anthropic",
            content: &content,
        };
        let outcome = ForegroundProviderRun::prepare_markdown_append(&config, request, run)
            .unwrap()
            .with_fallback_model_once(&config, "fallback-anthropic")
            .unwrap()
            .run_with_fallback_transports(
                &primary,
                &fallback,
                EventLog::open(root.join("events.jsonl")).unwrap(),
                ModelCallStore::open(root.join("calls.jsonl")).unwrap(),
                StreamReporter::new(Vec::new()),
            )
            .unwrap();
        assert_eq!(outcome.loop_status, LoopStatus::Completed);
        assert_eq!(primary.calls.get(), 1);
        assert_eq!(fallback.calls.get(), 1);
        assert_eq!(
            fs::read_to_string(root.join("README.md")).unwrap(),
            format!("{SOURCE}{append}")
        );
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
            let wire: serde_json::Value = serde_json::from_str(body).unwrap();
            let system = wire["messages"][0]["content"].as_str().unwrap();
            assert!(system.contains("include one action only when returning complete_loop"));
            assert!(system.contains("omit action and return request_human"));
            let developer: serde_json::Value =
                serde_json::from_str(wire["messages"][1]["content"].as_str().unwrap()).unwrap();
            let schema = &developer["tool_summary"]["action_schema"];
            let root = self.target.parent().unwrap();
            assert_eq!(schema["path_scope"]["root"], json!(root));
            assert_eq!(schema["path_scope"]["allowed_paths"], json!(["README.md"]));
            assert_eq!(schema["parameters"]["path"], json!("README.md"));
            assert_eq!(
                schema["verification"]["parameters"]["path"],
                json!("README.md")
            );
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

fn replay_markdown(
    root: &Path,
    calls: &[ModelCallRecord],
    limit: Option<u64>,
    broken: bool,
) -> StateStore {
    let events = EventLog::open(root.join("events.jsonl"))
        .unwrap()
        .read_all()
        .unwrap();
    let mut ids = std::collections::HashSet::new();
    for event in &events {
        assert!(ids.insert(&event.event_id), "duplicate {}", event.event_id);
    }
    let indices = |kind: &str| {
        events
            .iter()
            .enumerate()
            .filter_map(|(i, e)| (e.event_type == kind).then_some(i))
            .collect::<Vec<_>>()
    };
    let one = |kind: &str| {
        let found = indices(kind);
        assert_eq!(found.len(), 1, "expected one {kind}");
        found[0]
    };
    assert_eq!(one("task_run_started"), 0);
    assert_eq!(events[0].attempt_id, None);
    assert_eq!(one("attempt_started"), 1);
    assert_eq!(one("loop_started"), 2);
    let state = StateStore::rebuild(&events).unwrap();
    assert_eq!(state.task_runs().count(), 1);
    let task = state.task_run("task").unwrap();
    let [attempt] = task.attempts.as_slice() else {
        panic!("expected one Markdown attempt");
    };
    assert_eq!(attempt.reason, AttemptReason::Initial);
    assert_eq!(attempt.parent_attempt_id, None);
    assert_eq!(task.current_attempt_id.as_ref(), Some(&attempt.attempt_id));
    assert_eq!(task.budget.attempts_used, 1);
    assert_eq!(task.budget.steps_used as usize, calls.len());
    assert_eq!(task.budget.model_calls_used as usize, calls.len());
    assert_eq!(task.budget.tool_calls_used, 2);
    assert_eq!(
        task.budget.consecutive_verification_failures,
        u32::from(broken)
    );
    assert_eq!(task.evidence_refs, attempt.evidence_refs);
    assert_eq!(
        attempt.route_decision_id.as_ref(),
        Some(&calls[0].route_decision_id)
    );
    assert_eq!(
        attempt.resolved_prompt_pack_id.as_ref(),
        Some(&calls[0].resolved_prompt_pack_id)
    );
    let evidence = |i: usize| {
        let event = &events[i];
        assert_eq!(event.attempt_id.as_ref(), Some(&attempt.attempt_id));
        assert!(
            attempt.evidence_refs.contains(&event.event_id),
            "missing {}",
            event.event_id
        );
    };

    let tools = indices("task_run_tool_call_consumed");
    assert_eq!(tools.len(), 2);
    let write = one("model_action_started");
    let change = one("file_change_recorded");
    let request = one("tool_call_requested");
    let verified = one("tool_call_completed");
    assert_eq!(events[write].payload["tool_id"], "edit_markdown");
    assert_eq!(
        events[tools[0]].payload,
        json!({"step_id":"step-1","tool_id":"edit_markdown"})
    );
    assert_eq!(
        events[tools[1]].payload,
        json!({"step_id":"step-1:verification","tool_id":"markdown_link_check"})
    );
    for field in ["step_id", "tool_id"] {
        assert_eq!(
            events[request].payload[field],
            events[tools[1]].payload[field]
        );
    }
    // The write intent precedes dispatch; only the verifier has a tool request.
    assert!(write < tools[0] && tools[0] < change);
    assert!(change < tools[1] && tools[1] < request && request < verified);
    evidence(change);
    assert_eq!(calls[0].tool_call_count, 2);
    let failures = indices("task_run_verification_failure_consumed");
    assert_eq!(failures.len(), usize::from(broken));
    let finish = one("attempt_finished");
    let loop_run = state.loop_run("loop").unwrap();
    let verification = if broken {
        assert_eq!(loop_run.status, LoopStatus::Failed);
        assert_eq!(task.status, TaskRunStatus::Failed);
        assert_eq!(attempt.status, AttemptStatus::Failed);
        assert_eq!(one("task_run_failed"), finish + 1);
        let recovery = one("workspace_recovery_required");
        let failed = one("loop_failed");
        let rejection = events
            .iter()
            .find(|e| {
                e.event_type == "model_action_failed"
                    && e.payload["verification_failure"] == "missing_local_links"
            })
            .unwrap();
        let terminal = one("model_call_verification_failed");
        assert_eq!(
            events[terminal].payload["verification_failure_sequence"],
            rejection.sequence_no.unwrap()
        );
        assert_eq!(events[failures[0]].payload, json!({}));
        assert!(verified < recovery && recovery < failures[0] && failures[0] < terminal);
        assert!(terminal < failed && failed < finish);
        evidence(recovery);
        evidence(failed);
        "failed"
    } else {
        assert_eq!(loop_run.status, LoopStatus::Completed);
        assert_eq!(task.status, TaskRunStatus::Succeeded);
        assert_eq!(attempt.status, AttemptStatus::Succeeded);
        assert_eq!(one("task_run_succeeded"), finish + 1);
        assert!(one("loop_completed") < finish);
        evidence(one("model_action_verified"));
        "passed"
    };
    assert_eq!(calls[0].verification_status, verification);
    assert_eq!(task.verification_status, verification);
    assert_eq!(attempt.verification_status, verification);

    let charges = indices("task_run_model_step_consumed");
    let steps = indices("step_started");
    let starts = indices("model_call_started");
    let ends = indices(if broken {
        "model_call_verification_failed"
    } else {
        "model_call_completed"
    });
    for rows in [&charges, &steps, &starts, &ends] {
        assert_eq!(rows.len(), calls.len());
    }
    assert!(starts[0] < write && verified < ends[0]);
    let settlements = indices("task_run_model_settled");
    assert_eq!(settlements.len(), limit.map_or(0, |_| calls.len()));
    let budget = task.reported_token_budget();
    assert_eq!(budget.map(|b| b.limit()), limit);
    if let Some(tokens) = budget {
        assert_eq!(tokens.records().len(), calls.len());
        assert_eq!(tokens.blocked(), None);
    }
    for (i, call) in calls.iter().enumerate() {
        assert!(charges[i] < steps[i] && steps[i] < starts[i] && starts[i] < ends[i]);
        assert!(ends[i] < finish);
        assert_eq!(
            events[charges[i]].payload["model_call_id"],
            call.model_call_id
        );
        for index in [starts[i], ends[i]] {
            evidence(index);
            let payload = &events[index].payload;
            assert_eq!(payload["model_call_id"], call.model_call_id);
            assert_eq!(payload["route_decision_id"], call.route_decision_id);
            assert_eq!(
                payload["resolved_prompt_pack_id"],
                call.resolved_prompt_pack_id
            );
        }
        if let Some(tokens) = budget {
            let usage = &tokens.records()[i];
            assert_eq!(usage.model_call_id(), call.model_call_id);
            assert_eq!(usage.input_tokens(), call.input_tokens);
            assert_eq!(usage.output_tokens(), call.output_tokens);
            assert_eq!(events[settlements[i]].payload, json!(usage));
            assert!(ends[i] < settlements[i] && settlements[i] < finish);
        }
    }
    if calls.len() == 2 {
        let ready = one("markdown_feedback_ready");
        evidence(ready);
        assert!(ends[0] < ready && ready < charges[1]);
        assert_eq!(calls[1].tool_call_count, 0);
        assert_ne!(calls[0].model_call_id, calls[1].model_call_id);
        let prefix = StateStore::rebuild(&events[..charges[1]]).unwrap();
        let first = prefix.task_run("task").unwrap();
        assert_eq!(first.status, TaskRunStatus::Running);
        assert_eq!(first.current_attempt_id, task.current_attempt_id);
        assert_eq!(first.budget.model_calls_used, 1);
        assert_eq!(first.budget.tool_calls_used, 2);
        assert!(first.attempts[0]
            .evidence_refs
            .contains(&events[ends[0]].event_id));
        if let Some(tokens) = budget {
            assert_eq!(
                first.reported_token_budget().unwrap().records(),
                &tokens.records()[..1]
            );
        }
    }
    state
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
    assert_markdown_close_failure(ProgressSubject::Loop, None);
}

#[test]
fn markdown_verification_and_close_failure_blocks_token_audit_after_one_settlement() {
    assert_markdown_close_failure(ProgressSubject::Loop, Some(100));
}

#[test]
fn markdown_verification_model_progress_failure_preserves_both_errors() {
    assert_markdown_close_failure(ProgressSubject::Model, Some(100));
}

#[test]
fn markdown_verification_step_progress_failure_preserves_both_errors() {
    assert_markdown_close_failure(ProgressSubject::Step, Some(100));
}

fn verification_close_error(error: ProviderRunError) -> LoopControllerError {
    let ProviderRunError::Controller(LoopControllerError::ObservationAndCloseFailed {
        original_error,
        close_error,
    }) = error
    else {
        panic!("expected verification and close errors, got {error:?}");
    };
    assert!(matches!(
        *original_error,
        LoopControllerError::WorkspaceToolExecution(_)
    ));
    *close_error
}

fn assert_markdown_close_failure(subject: ProgressSubject, limit: Option<u64>) {
    struct FailProgress(ProgressSubject);
    impl ProgressSink for FailProgress {
        fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
            if event.subject == self.0 && event.status == ProgressStatus::Failed {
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
        limit,
        FailProgress(subject),
    );
    let error = result.unwrap_err();
    let close_error = if subject == ProgressSubject::Loop {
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
        *close_error
    } else {
        verification_close_error(error)
    };
    assert!(matches!(
        close_error,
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
    assert!(calls.read_failures().unwrap().is_empty());
    assert_eq!(records[0].input_tokens, Some(0));
    assert_eq!(records[0].output_tokens, Some(2));
    let events = EventLog::open(root.join("events.jsonl"))
        .unwrap()
        .read_all()
        .unwrap();
    let state = StateStore::rebuild(&events).unwrap();
    let task = state.task_run("task").unwrap();
    let [attempt] = task.attempts.as_slice() else {
        panic!("expected one failed attempt");
    };
    assert_eq!(task.status, TaskRunStatus::Failed);
    assert_eq!(attempt.status, AttemptStatus::Failed);
    assert_eq!(task.budget.model_calls_used, 1);
    assert_eq!(task.budget.consecutive_verification_failures, 1);
    let count = |kind: &str| events.iter().filter(|e| e.event_type == kind).count();
    let enabled = usize::from(limit.is_some());
    assert_eq!(count("task_run_model_settled"), enabled);
    assert_eq!(count("task_run_audit_blocked"), enabled);
    let budget = task.reported_token_budget();
    assert_eq!(budget.map(|tokens| tokens.limit()), limit);
    if let Some(tokens) = budget {
        let [usage] = tokens.records() else {
            panic!("expected one settlement despite the failed progress report");
        };
        assert_eq!(usage.model_call_id(), records[0].model_call_id);
        assert_eq!(usage.input_tokens(), records[0].input_tokens);
        assert_eq!(usage.output_tokens(), records[0].output_tokens);
        assert_eq!(tokens.known_total_tokens(), 2);
        assert_eq!(
            tokens.blocked(),
            Some(ReportedTokenBudgetError::AuditFailure)
        );
    }
}

#[test]
fn markdown_verification_charge_overflow_preserves_both_errors_and_stops_appending() {
    use steerbox::domain::EventEnvelope;
    use steerbox::event_log::EventLogError;

    let broken = |root: &Path| {
        run_with_progress(
            root,
            "[missing](missing.md)\n",
            true,
            "README.md",
            "complete_loop",
            Some(100),
            StreamReporter::new(Vec::new()),
        )
    };
    let baseline = tempfile::tempdir().unwrap();
    assert!(matches!(
        broken(baseline.path()).0,
        Err(ProviderRunError::Controller(
            LoopControllerError::WorkspaceToolExecution(_)
        ))
    ));
    let history = EventLog::read_existing(baseline.path().join("events.jsonl")).unwrap();
    let charge = "task_run_verification_failure_consumed";
    let offset = history
        .iter()
        .find(|e| e.event_type == charge)
        .unwrap()
        .sequence_no
        .unwrap();

    // Sequence MAX is durable before append reports overflow. Open the reader first.
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("events.jsonl");
    let reader = EventLog::open(&path).unwrap();
    let mut prior =
        EventEnvelope::new("fixture", "prior", "fixture", "prior", "prior", json!({})).unwrap();
    prior.sequence_no = Some(u64::MAX - offset);
    fs::write(
        &path,
        format!("{}\n", serde_json::to_string(&prior).unwrap()),
    )
    .unwrap();
    let (result, calls) = broken(directory.path());
    assert!(matches!(
        verification_close_error(result.unwrap_err()),
        LoopControllerError::EventLog(EventLogError::SequenceOverflow)
    ));
    assert_eq!(calls.read_all().unwrap().len(), 1);
    let events = reader.read_all().unwrap();
    assert_eq!(events.last().unwrap().sequence_no, Some(u64::MAX));
    assert_eq!(events.last().unwrap().event_type, charge);
    assert!(events
        .iter()
        .any(|e| e.event_type == "workspace_recovery_required"));
    let state = StateStore::rebuild(&events[1..]).unwrap();
    let task = state.task_run("task").unwrap();
    assert_eq!(task.budget.consecutive_verification_failures, 1);
    assert_eq!(task.status, TaskRunStatus::Running);
    assert_eq!(task.attempts[0].status, AttemptStatus::Running);
    assert!(task.reported_token_budget().unwrap().records().is_empty());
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
    replay_markdown(directory.path(), &records, None, true);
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
