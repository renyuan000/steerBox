use serde_json::json;
use std::{cell::Cell, fs, path::PathBuf, rc::Rc, time::Duration};
use steerbox::anthropic_adapter::{AnthropicHeaders, AnthropicTransport, AnthropicTransportError};
use steerbox::domain::{EventEnvelope, HumanSteeringMode};
use steerbox::event_log::EventLog;
use steerbox::http_transport::{
    CredentialError, CredentialResolver, HttpAnthropicTransport, ResolvedCredential,
};
use steerbox::model_call_store::ModelCallStore;
use steerbox::model_contracts::{ModelCallFailureRecord, ModelCallRecord};
use steerbox::provider_adapter::{ProviderTransport, TransportError, TransportResponse};
use steerbox::provider_runner::{
    BoundedMarkdownRunConfig, ForegroundProviderRun, ProviderRunError, ProviderRunOutcome,
    ProviderRunRequest,
};
#[cfg(unix)]
use steerbox::provider_runner::{BoundedReadOnlyProviderRunOutcome, BoundedReadOnlyRunConfig};
use steerbox::runtime_config::RuntimeConfig;
use steerbox::stream_reporter::StreamReporter;

struct CountingTransport {
    workspace: PathBuf,
    sends: Rc<Cell<usize>>,
    markdown: bool,
}

impl CountingTransport {
    fn response(&self, anthropic: bool) -> TransportResponse {
        self.sends.set(self.sends.get() + 1);
        let mut decision = json!({"decision":"complete_loop","summary":"synthetic result"});
        if self.markdown {
            decision["action"] = json!({
                "schema_version":1,"action_id":"edit-1","tool_id":"edit_markdown",
                "parameters":{"path":"README.md","expected":"before\n","replacement":"after\n"},
                "path_scope":{"root":self.workspace,"allowed_paths":["README.md"]},
                "verification":{"verifier_tool_id":"markdown_link_check","parameters":{"path":"README.md"}}
            });
        }
        let response = if anthropic {
            json!({"id":"synthetic-message","type":"message","role":"assistant","model":"test-model",
                "content":[{"type":"text","text":decision.to_string()}],"stop_reason":"end_turn",
                "usage":{"input_tokens":2,"output_tokens":1}})
        } else {
            json!({"id":"synthetic-response","model":"test-model",
                "choices":[{"message":{"content":decision.to_string()},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":2,"completion_tokens":1}})
        };
        TransportResponse::body(200, response.to_string())
    }
}

impl ProviderTransport for CountingTransport {
    fn send(
        &self,
        _: &str,
        _: Option<&str>,
        _: &str,
        _: Duration,
        _: bool,
    ) -> Result<TransportResponse, TransportError> {
        Ok(self.response(false))
    }
}

impl AnthropicTransport for CountingTransport {
    fn send(
        &self,
        _: &str,
        _: &AnthropicHeaders,
        _: &str,
        _: Duration,
        _: bool,
    ) -> Result<TransportResponse, AnthropicTransportError> {
        Ok(self.response(true))
    }
}

struct Fixture {
    directory: tempfile::TempDir,
    sends: Rc<Cell<usize>>,
    limit: Cell<Option<u64>>,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("README.md"), "before\n").unwrap();
        EventLog::open(directory.path().join("events.jsonl")).unwrap();
        Self {
            directory,
            sends: Rc::new(Cell::new(0)),
            limit: Cell::new(None),
        }
    }

    fn transport(&self, markdown: bool) -> CountingTransport {
        CountingTransport {
            workspace: self.directory.path().to_owned(),
            sends: Rc::clone(&self.sends),
            markdown,
        }
    }

    fn run(
        &self,
        provider: &str,
        markdown: bool,
        loop_id: &str,
        task_id: &str,
    ) -> Result<ProviderRunOutcome, ProviderRunError> {
        self.run_with_events(provider, markdown, loop_id, task_id, None)
    }

    fn inputs(
        &self,
        provider: &str,
        loop_id: &str,
        task_id: &str,
    ) -> (RuntimeConfig, ProviderRunRequest) {
        let config = RuntimeConfig::from_json_str(&json!({
            "schema_version":1,"project_ref":"identity-fixture","data_root":"/temp/steerbox/identity-fixture",
            "reported_token_limit":self.limit.get(),
            "model_profiles":[{"model_id":"test-model","provider":provider,
                "endpoint":"https://synthetic.example.test/v1","auth_ref":"secret-ref:synthetic","capabilities":["text"]}]
        }).to_string()).unwrap();
        let request = ProviderRunRequest {
            project_id: "project".into(),
            goal_id: "goal".into(),
            loop_run_id: loop_id.into(),
            task_run_id: task_id.into(),
            model_id: "test-model".into(),
            objective: "Review or edit synthetic Markdown".into(),
            observation: "synthetic observation".into(),
        };
        (config, request)
    }

    fn run_recovering(
        &self,
        provider: &str,
        loop_id: &str,
        task_id: &str,
    ) -> Result<ProviderRunOutcome, ProviderRunError> {
        let (config, request) = self.inputs(provider, loop_id, task_id);
        let prepared = ForegroundProviderRun::prepare_recovering(&config, request, 30_000)?;
        let root = self.directory.path();
        let events = EventLog::open(root.join("events.jsonl")).unwrap();
        let calls = ModelCallStore::open(root.join("calls.jsonl")).unwrap();
        let transport = self.transport(false);
        let sink = StreamReporter::new(Vec::new());
        if provider == "anthropic" {
            prepared.run_anthropic_with_transport(transport, events, calls, sink)
        } else {
            prepared.run_with_transport(transport, events, calls, sink)
        }
    }

    fn run_routed(
        &self,
        provider: &str,
        loop_id: &str,
        fallback_count: usize,
    ) -> Result<ProviderRunOutcome, ProviderRunError> {
        let (mut config, request) = self.inputs(provider, loop_id, "task-1");
        // Available profiles are not necessarily selected fallback candidates.
        let models = ["backup-1".to_owned(), "backup-2".to_owned()];
        for model in &models {
            let mut profile = config.model_profiles[0].clone();
            profile.model_id = model.clone();
            config.model_profiles.push(profile);
        }
        let prepared = ForegroundProviderRun::prepare_routed(
            &config,
            request,
            models[..fallback_count].to_vec(),
            30_000,
        )?;
        let root = self.directory.path();
        prepared.run_with_transports(
            self.transport(false),
            self.transport(false),
            EventLog::open(root.join("events.jsonl")).unwrap(),
            ModelCallStore::open(root.join("calls.jsonl")).unwrap(),
            StreamReporter::new(Vec::new()),
        )
    }

    #[cfg(unix)]
    fn run_readonly(
        &self,
        provider: &str,
        loop_id: &str,
        max_iterations: u32,
    ) -> Result<BoundedReadOnlyProviderRunOutcome, ProviderRunError> {
        let (config, request) = self.inputs(provider, loop_id, "task-1");
        let workspace = tempfile::tempdir().unwrap();
        let readme = workspace.path().join("README.md");
        fs::write(&readme, "synthetic Markdown\n").unwrap();
        let run = BoundedReadOnlyRunConfig {
            workspace: workspace.path().to_owned(),
            allowed_paths: vec!["README.md".into()],
            max_iterations,
        };
        let prepared = ForegroundProviderRun::prepare_readonly(&config, request, run)?;
        let root = self.directory.path();
        let events = EventLog::open(root.join("events.jsonl")).unwrap();
        let calls = ModelCallStore::open(root.join("calls.jsonl")).unwrap();
        let transport = self.transport(false);
        let sink = StreamReporter::new(Vec::new());
        let result = if provider == "anthropic" {
            prepared.run_with_anthropic_transport(transport, events, calls, sink)
        } else {
            prepared.run_with_transport(transport, events, calls, sink)
        };
        assert_eq!(fs::read(readme).unwrap(), b"synthetic Markdown\n");
        result
    }

    fn run_with_events(
        &self,
        provider: &str,
        markdown: bool,
        loop_id: &str,
        task_id: &str,
        events: Option<EventLog>,
    ) -> Result<ProviderRunOutcome, ProviderRunError> {
        let root = self.directory.path();
        let (config, request) = self.inputs(provider, loop_id, task_id);
        let events = events.unwrap_or_else(|| EventLog::open(root.join("events.jsonl")).unwrap());
        let calls = ModelCallStore::open(root.join("calls.jsonl")).unwrap();
        let transport = self.transport(markdown);
        let sink = StreamReporter::new(Vec::new());
        if markdown {
            let run = BoundedMarkdownRunConfig {
                workspace: root.into(),
                allowed_paths: vec!["README.md".into()],
                checkpoint_path: root.join("checkpoints.jsonl"),
                trace_path: root.join("traces.jsonl"),
                side_effect_path: root.join("effects.jsonl"),
                approved: true,
                human_steering_mode: HumanSteeringMode::HumanSteerableLoop,
            };
            let prepared = ForegroundProviderRun::prepare_markdown(&config, request, run)?;
            if provider == "anthropic" {
                prepared.run_with_anthropic_transport(transport, events, calls, sink)
            } else {
                prepared.run_with_transport(transport, events, calls, sink)
            }
        } else {
            let prepared = ForegroundProviderRun::prepare(&config, request).unwrap();
            if provider == "anthropic" {
                prepared.run_anthropic_with_transport(transport, events, calls, sink)
            } else {
                prepared.run_with_transport(transport, events, calls, sink)
            }
        }
    }

    fn snapshot(&self) -> Vec<Option<Vec<u8>>> {
        [
            "events.jsonl",
            "calls.jsonl",
            "calls.failures.jsonl",
            "tool-calls.jsonl",
            "checkpoints.jsonl",
            "traces.jsonl",
            "effects.jsonl",
            "README.md",
        ]
        .iter()
        .map(|name| fs::read(self.directory.path().join(name)).ok())
        .collect()
    }
}

fn seed_event(fixture: &Fixture, kind: &str, loop_id: Option<&str>, task_id: Option<&str>) {
    let mut event = EventEnvelope::new(
        kind,
        "synthetic-event",
        "loop_started",
        "identity",
        "synthetic",
        json!({"status":"running"}),
    )
    .unwrap();
    event.loop_run_id = loop_id.map(Into::into);
    event.task_run_id = task_id.map(Into::into);
    EventLog::open(fixture.directory.path().join("events.jsonl"))
        .unwrap()
        .append(event)
        .unwrap();
}

fn seed_audit(fixture: &Fixture, failure: bool, call_id: &str, task_id: &str) {
    let store = ModelCallStore::open(fixture.directory.path().join("calls.jsonl")).unwrap();
    let mut record = json!({
        "model_call_id":call_id,"task_id":"task","task_run_id":task_id,"agent_role":"observer",
        "provider_id":"synthetic","endpoint_id":"endpoint","model_id":"test-model",
        "route_decision_id":"route","resolved_prompt_pack_id":"prompt",
        "started_at":"2026-11-02T00:00:00Z","input_context_hash":"sha256:synthetic",
        "output_artifact_ref":format!("trace://{call_id}/output"),"input_tokens":2,"output_tokens":1,"estimated_cost":null,
        "finish_reason":"stop"
    });
    if failure {
        record["schema_version"] = json!(1);
        record["ended_at"] = json!("2026-11-02T00:00:01Z");
        record["failure_stage"] = json!("provider_request");
        record["failure_class"] = json!("timeout");
        store
            .append_failure(&serde_json::from_value::<ModelCallFailureRecord>(record).unwrap())
            .unwrap();
    } else {
        record["latency_ms"] = json!(1);
        record["streaming"] = json!(false);
        record["tool_call_count"] = json!(0);
        record["verification_status"] = json!("not_run");
        record["error_class"] = json!(null);
        record["completed_at"] = json!("2026-11-02T00:00:01Z");
        record["created_at"] = json!("2026-11-02T00:00:01Z");
        store
            .append(&serde_json::from_value::<ModelCallRecord>(record).unwrap())
            .unwrap();
    }
}

#[test]
fn existing_loop_or_task_references_reject_all_four_runners_without_mutation() {
    for provider in ["openai-compatible", "anthropic"] {
        for markdown in [false, true] {
            for history in 0..9 {
                let fixture = Fixture::new();
                match history {
                    0 => seed_event(&fixture, "loop_run", Some("loop-1"), Some("different-task")),
                    1 => seed_event(&fixture, "loop_run", Some("different-loop"), Some("task-1")),
                    2 => seed_event(&fixture, "loop_run", Some("loop-1"), Some("task-1")),
                    3 | 4 => {
                        let kind = if history == 3 { "loop_run" } else { "task_run" };
                        let identity = if history == 3 { "loop-1" } else { "task-1" };
                        let event = EventEnvelope::new(
                            kind,
                            "synthetic-event",
                            "unknown_future_event",
                            identity,
                            "synthetic",
                            json!({}),
                        )
                        .unwrap();
                        EventLog::open(fixture.directory.path().join("events.jsonl"))
                            .unwrap()
                            .append(event)
                            .unwrap();
                    }
                    5 => seed_audit(&fixture, false, "unrelated-call", "task-1"),
                    6 => seed_audit(&fixture, false, "call-loop-1-step-1", "different-task"),
                    7 => seed_audit(&fixture, true, "unrelated-call", "task-1"),
                    8 => seed_audit(&fixture, true, "call-loop-1-step-1", "different-task"),
                    _ => unreachable!(),
                }
                let snapshot = fixture.snapshot();
                let result = fixture.run(provider, markdown, "loop-1", "task-1");
                assert_eq!(
                    fixture.sends.get(),
                    0,
                    "{provider}, markdown={markdown}, history={history}: {result:?}"
                );
                assert!(matches!(
                    result,
                    Err(ProviderRunError::DuplicateRunIdentity)
                ));
                assert_eq!(fixture.snapshot(), snapshot);
            }
        }
    }
}

#[test]
fn recover_once_rejects_another_tasks_second_call_id_before_start_or_send() {
    for provider in ["openai-compatible", "anthropic"] {
        for failure in [false, true] {
            let fixture = Fixture::new();
            seed_audit(&fixture, failure, "call-loop-1-step-2", "different-task");
            let before = fixture.snapshot();
            let result = fixture.run_recovering(provider, "loop-1", "task-1");
            assert!(
                matches!(result, Err(ProviderRunError::DuplicateRunIdentity)),
                "{provider}, failure={failure}: {result:?}"
            );
            assert_eq!(fixture.sends.get(), 0);
            assert_eq!(fixture.snapshot(), before);

            // A single observation never claims the second call ID.
            fixture.run(provider, false, "loop-1", "task-1").unwrap();
            assert_eq!(fixture.sends.get(), 1);
        }
    }
}

#[test]
fn only_recover_once_rejects_step_two_as_loop_id_before_start_or_send() {
    for provider in ["openai-compatible", "anthropic"] {
        let fixture = Fixture::new();
        let before = fixture.snapshot();
        let result = fixture.run_recovering(provider, "step-2", "task-1");
        assert!(
            matches!(result, Err(ProviderRunError::InvalidRequest)),
            "{provider}: {result:?}"
        );
        assert_eq!(fixture.sends.get(), 0);
        assert_eq!(fixture.snapshot(), before);

        fixture.run(provider, false, "step-2", "task-1").unwrap();
        assert_eq!(fixture.sends.get(), 1);
    }
}

#[test]
fn markdown_rejects_step_one_before_start_but_allows_unused_step_two() {
    for provider in ["openai-compatible", "anthropic"] {
        let fixture = Fixture::new();
        let before = fixture.snapshot();
        let result = fixture.run(provider, true, "step-1", "task-1");
        assert!(
            matches!(result, Err(ProviderRunError::InvalidRequest)),
            "{result:?}"
        );
        assert_eq!(fixture.sends.get(), 0);
        assert_eq!(fixture.snapshot(), before);
        fixture.run(provider, true, "step-2", "task-1").unwrap();
        assert_eq!(fixture.sends.get(), 1);
    }
}

#[test]
fn markdown_interrupted_charge_stops_before_the_next_side_effect() {
    use steerbox::domain::TaskRunStatus;
    use steerbox::event_log::EventLogError;
    use steerbox::loop_controller::LoopControllerError;
    use steerbox::state_store::StateStore;

    let baseline = Fixture::new();
    baseline.limit.set(Some(20));
    baseline
        .run("openai-compatible", true, "loop", "task")
        .unwrap();
    let ordinary = EventLog::read_existing(baseline.directory.path().join("events.jsonl")).unwrap();
    for (kind, index, sends, changed, tools) in [
        ("task_run_model_step_consumed", 0, 0, false, 0),
        ("task_run_tool_call_consumed", 0, 1, false, 1),
        ("task_run_tool_call_consumed", 1, 1, true, 2),
        ("task_run_model_settled", 0, 1, true, 2),
        ("attempt_finished", 0, 1, true, 2),
    ] {
        let offset = ordinary
            .iter()
            .filter(|e| e.event_type == kind)
            .nth(index)
            .unwrap_or_else(|| panic!("missing {kind} {index}"))
            .sequence_no
            .unwrap();
        let fixture = Fixture::new();
        fixture.limit.set(Some(20));
        let root = fixture.directory.path();
        let path = root.join("events.jsonl");
        let reader = EventLog::open(&path).unwrap();
        let mut prior =
            EventEnvelope::new("fixture", "prior", "fixture", "prior", "prior", json!({})).unwrap();
        prior.sequence_no = Some(u64::MAX - offset);
        fs::write(
            &path,
            format!("{}\n", serde_json::to_string(&prior).unwrap()),
        )
        .unwrap();
        let result = fixture.run("openai-compatible", true, "loop", "task");
        assert!(
            matches!(
                result,
                Err(ProviderRunError::Controller(LoopControllerError::EventLog(
                    EventLogError::SequenceOverflow
                )))
            ),
            "{kind} {index}: {result:?}"
        );
        assert_eq!(fixture.sends.get(), sends);
        assert_eq!(
            fs::read_to_string(root.join("README.md")).unwrap(),
            if changed { "after\n" } else { "before\n" }
        );
        let history = reader.read_all().unwrap();
        assert_eq!(history.last().unwrap().event_type, kind);
        assert_eq!(history.last().unwrap().sequence_no, Some(u64::MAX));
        let state = StateStore::rebuild(&history[1..]).unwrap();
        let task = state.task_run("task").unwrap();
        assert_eq!(task.status, TaskRunStatus::Running);
        assert_eq!(task.budget.tool_calls_used, tools);
        let calls = ModelCallStore::open(root.join("calls.jsonl"))
            .unwrap()
            .read_all()
            .unwrap();
        assert_eq!(calls.len(), sends);
        if let Some(call) = calls.first() {
            assert_eq!(call.tool_call_count, tools);
        }
        if kind == "task_run_tool_call_consumed" {
            assert!(!history
                .iter()
                .any(|e| e.event_type == "tool_call_requested"));
            assert_eq!(
                history
                    .iter()
                    .any(|e| e.event_type == "file_change_recorded"),
                changed
            );
            assert_eq!(
                fs::read_to_string(root.join("checkpoints.jsonl"))
                    .unwrap()
                    .lines()
                    .count(),
                1
            );
        }
    }
}

#[test]
fn markdown_feedback_rejects_step_two_before_first_send_or_edit() {
    let fixture = Fixture::new();
    let before = fixture.snapshot();
    let root = fixture.directory.path();
    let (config, request) = fixture.inputs("openai-compatible", "step-2", "task-1");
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
    let result = prepared.with_feedback_once(&config).and_then(|runner| {
        runner.run_with_transport(
            fixture.transport(true),
            EventLog::open(root.join("events.jsonl")).unwrap(),
            ModelCallStore::open(root.join("calls.jsonl")).unwrap(),
            StreamReporter::new(Vec::new()),
        )
    });
    assert_eq!(fixture.sends.get(), 0, "{result:?}");
    assert_eq!(fixture.snapshot(), before);
    assert!(
        matches!(result, Err(ProviderRunError::InvalidRequest)),
        "{result:?}"
    );
}

#[test]
fn fallback_rejects_another_tasks_selected_call_ids_before_start_or_send() {
    for provider in ["openai-compatible", "anthropic"] {
        for failure in [false, true] {
            for (count, occupied) in [(0, 1), (0, 2), (1, 1), (1, 2), (2, 1), (2, 2), (2, 3)] {
                let fixture = Fixture::new();
                let call_id = format!("call-loop-1-step-1:fallback:{occupied}");
                seed_audit(&fixture, failure, &call_id, "different-task");
                let before = fixture.snapshot();
                let result = if count == 0 {
                    fixture.run(provider, false, "loop-1", "task-1")
                } else {
                    fixture.run_routed(provider, "loop-1", count)
                };
                let case = format!("{provider}, failure={failure}, fallbacks={count}, {call_id}");
                if occupied <= count {
                    assert!(
                        matches!(result, Err(ProviderRunError::DuplicateRunIdentity)),
                        "{case}: {result:?}"
                    );
                    assert_eq!(fixture.sends.get(), 0, "{case}");
                    assert_eq!(fixture.snapshot(), before, "{case}");
                } else {
                    assert!(result.is_ok(), "{case}: {result:?}");
                    assert_eq!(fixture.sends.get(), 1, "{case}");
                }
            }
        }
    }
}

#[test]
fn fallback_rejects_only_selected_step_ids_as_loop_ids_before_start_or_send() {
    for provider in ["openai-compatible", "anthropic"] {
        for (index, loop_id) in [
            (0, "step-1"),
            (1, "step-1:fallback:1"),
            (2, "step-1:fallback:2"),
            (3, "step-1:fallback:3"),
        ] {
            for count in 1..=2 {
                let fixture = Fixture::new();
                let before = fixture.snapshot();
                let result = fixture.run_routed(provider, loop_id, count);
                let case = format!("{provider}, fallbacks={count}, loop_id={loop_id}");
                if index <= count {
                    assert!(
                        matches!(result, Err(ProviderRunError::InvalidRequest)),
                        "{case}: {result:?}"
                    );
                    assert_eq!(fixture.sends.get(), 0, "{case}");
                    assert_eq!(fixture.snapshot(), before, "{case}");
                } else {
                    assert!(result.is_ok(), "{case}: {result:?}");
                    assert_eq!(fixture.sends.get(), 1, "{case}");
                }
            }
            if index > 0 {
                let fixture = Fixture::new();
                fixture.run(provider, false, loop_id, "task-1").unwrap();
                assert_eq!(fixture.sends.get(), 1);
            }
        }
    }
}

// The transport completes on the first call. Later selected IDs must still
// be checked before that call, even when the loop never reaches those steps.
#[cfg(unix)]
const READONLY_STEPS: &[(u32, &str, bool)] = &[
    (1, "step-1", true),
    (1, "step-1:loop:2", false),
    (2, "step-1:loop:2", true),
    (16, "step-1:loop:2", true),
    (15, "step-1:loop:16", false),
    (16, "step-1:loop:16", true),
    (16, "step-1:loop:17", false),
    (16, "step-2", false),
];

#[cfg(unix)]
#[test]
fn readonly_rejects_another_tasks_selected_call_ids_before_start_or_send() {
    for provider in ["openai-compatible", "anthropic"] {
        for failure in [false, true] {
            for &(limit, step, selected) in READONLY_STEPS {
                let fixture = Fixture::new();
                let call_id = format!("call-loop-1-{step}");
                seed_audit(&fixture, failure, &call_id, "different-task");
                let before = fixture.snapshot();
                let result = fixture.run_readonly(provider, "loop-1", limit);
                let case = format!("{provider}, failure={failure}, limit={limit}, {call_id}");
                if selected {
                    assert!(
                        matches!(result, Err(ProviderRunError::DuplicateRunIdentity)),
                        "{case}: {result:?}"
                    );
                    assert_eq!(fixture.sends.get(), 0, "{case}");
                    assert_eq!(fixture.snapshot(), before, "{case}");
                } else {
                    assert!(result.is_ok(), "{case}: {result:?}");
                    assert_eq!(fixture.sends.get(), 1, "{case}");
                }
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn readonly_rejects_only_selected_step_ids_as_loop_ids_before_start_or_send() {
    for provider in ["openai-compatible", "anthropic"] {
        for &(limit, loop_id, selected) in READONLY_STEPS {
            let fixture = Fixture::new();
            let before = fixture.snapshot();
            let result = fixture.run_readonly(provider, loop_id, limit);
            let case = format!("{provider}, limit={limit}, loop_id={loop_id}");
            if selected {
                assert!(
                    matches!(result, Err(ProviderRunError::InvalidRequest)),
                    "{case}: {result:?}"
                );
                assert_eq!(fixture.sends.get(), 0, "{case}");
                assert_eq!(fixture.snapshot(), before, "{case}");
            } else {
                assert!(result.is_ok(), "{case}: {result:?}");
                assert_eq!(fixture.sends.get(), 1, "{case}");
            }
        }
    }
}

#[test]
fn different_identities_and_non_identity_aggregate_names_do_not_block_a_fresh_run() {
    for provider in ["openai-compatible", "anthropic"] {
        for markdown in [false, true] {
            let fixture = Fixture::new();
            seed_event(&fixture, "loop_run", Some("old-loop"), Some("old-task"));
            let event = EventEnvelope::new(
                "goal",
                "goal-event",
                "unknown_future_event",
                "loop-1",
                "synthetic",
                json!({}),
            )
            .unwrap();
            EventLog::open(fixture.directory.path().join("events.jsonl"))
                .unwrap()
                .append(event)
                .unwrap();
            seed_audit(&fixture, false, "call-loop-1-step-10", "old-task");
            seed_audit(&fixture, true, "call-old-loop-step-1", "old-task");
            fixture.run(provider, markdown, "loop-1", "task-1").unwrap();
            assert_eq!(fixture.sends.get(), 1);
        }
    }
}

#[test]
fn valid_audit_json_without_final_newline_rejects_single_and_recovery_before_start_or_send() {
    for provider in ["openai-compatible", "anthropic"] {
        for name in ["calls.jsonl", "calls.failures.jsonl"] {
            for recovering in [false, true] {
                let fixture = Fixture::new();
                seed_audit(
                    &fixture,
                    name == "calls.failures.jsonl",
                    "call-old-loop-step-1",
                    "old-task",
                );
                let path = fixture.directory.path().join(name);
                let line = fs::read_to_string(&path).unwrap();
                let record = line.strip_suffix('\n').unwrap();
                assert!(!record.ends_with('\n'));
                let parsed: serde_json::Value = serde_json::from_str(record).unwrap();
                assert_eq!(parsed["task_run_id"], "old-task");
                fs::write(&path, record).unwrap();

                let before = fixture.snapshot();
                let result = if recovering {
                    fixture.run_recovering(provider, "loop-1", "task-1")
                } else {
                    fixture.run(provider, false, "loop-1", "task-1")
                };
                assert_eq!(
                    fixture.sends.get(),
                    0,
                    "{provider}, {name}, recovering={recovering}: {result:?}"
                );
                assert!(
                    matches!(result, Err(ProviderRunError::RunHistoryUnavailable)),
                    "{provider}, {name}, recovering={recovering}: {result:?}"
                );
                assert_eq!(fixture.snapshot(), before);
            }
        }
    }
}

#[test]
fn corrupt_or_unreadable_history_fails_closed_without_reflecting_bad_lines() {
    const MARKER: &str = "UNTRUSTED_HISTORY_MARKER";
    for provider in ["openai-compatible", "anthropic"] {
        for markdown in [false, true] {
            for name in ["events.jsonl", "calls.jsonl", "calls.failures.jsonl"] {
                let fixture = Fixture::new();
                if name == "events.jsonl" {
                    seed_event(&fixture, "loop_run", Some("old-loop"), Some("old-task"));
                } else {
                    seed_audit(
                        &fixture,
                        name == "calls.failures.jsonl",
                        "old-call",
                        "old-task",
                    );
                }
                let events = EventLog::open(fixture.directory.path().join("events.jsonl")).unwrap();
                let prefix = fs::read_to_string(fixture.directory.path().join(name)).unwrap();
                fs::write(
                    fixture.directory.path().join(name),
                    format!("{prefix}{{\"schema_version\":\"{MARKER}\"}}\n"),
                )
                .unwrap();
                let snapshot = fixture.snapshot();
                let result =
                    fixture.run_with_events(provider, markdown, "loop-1", "task-1", Some(events));
                assert_eq!(
                    fixture.sends.get(),
                    0,
                    "{provider}, {markdown}, {name}: {result:?}"
                );
                let error = result.unwrap_err();
                assert!(matches!(error, ProviderRunError::RunHistoryUnavailable));
                assert_eq!(
                    error.to_string(),
                    "provider run history could not be checked safely"
                );
                assert!(std::error::Error::source(&error).is_none());
                assert!(!error.to_string().contains(MARKER));
                assert!(!format!("{error:?}").contains(MARKER));
                assert_eq!(fixture.snapshot(), snapshot);
            }
        }
    }
}

struct CountingResolver(std::sync::Arc<std::sync::atomic::AtomicUsize>);

impl CredentialResolver for CountingResolver {
    fn resolve(&self, _: &str) -> Result<ResolvedCredential, CredentialError> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(CredentialError::Unavailable)
    }
}

#[test]
fn duplicate_history_is_rejected_before_either_http_credential_resolver() {
    for provider in ["openai-compatible", "anthropic"] {
        let fixture = Fixture::new();
        seed_event(&fixture, "loop_run", Some("loop-1"), None);
        let root = fixture.directory.path();
        let config = RuntimeConfig::from_json_str(&json!({
            "schema_version":1,"project_ref":"resolver-fixture","data_root":"/temp/steerbox/resolver-fixture",
            "model_profiles":[{"model_id":"test-model","provider":provider,"endpoint":"https://synthetic.example.test/v1",
                "auth_ref":"secret-ref:synthetic","capabilities":["text"]}]
        }).to_string()).unwrap();
        let request = ProviderRunRequest {
            project_id: "project".into(),
            goal_id: "goal".into(),
            loop_run_id: "loop-1".into(),
            task_run_id: "task-1".into(),
            model_id: "test-model".into(),
            objective: "Review fixture".into(),
            observation: "synthetic".into(),
        };
        let prepared = ForegroundProviderRun::prepare(&config, request).unwrap();
        let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let resolver = CountingResolver(count.clone());
        let events = EventLog::open(root.join("events.jsonl")).unwrap();
        let calls = ModelCallStore::open(root.join("calls.jsonl")).unwrap();
        let snapshot = fixture.snapshot();
        let result = if provider == "anthropic" {
            prepared.run_anthropic_with_transport(
                HttpAnthropicTransport::new(resolver).unwrap(),
                events,
                calls,
                StreamReporter::new(Vec::new()),
            )
        } else {
            prepared.run_with_resolver(resolver, events, calls, StreamReporter::new(Vec::new()))
        };
        assert_eq!(
            count.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "{provider}: {result:?}"
        );
        assert!(matches!(
            result,
            Err(ProviderRunError::DuplicateRunIdentity)
        ));
        assert_eq!(fixture.snapshot(), snapshot);
    }
}

#[test]
fn repeated_identity_is_rejected_before_send_and_without_business_log_changes_in_all_runners() {
    for provider in ["openai-compatible", "anthropic"] {
        for markdown in [false, true] {
            let fixture = Fixture::new();
            fixture.run(provider, markdown, "loop-1", "task-1").unwrap();
            assert_eq!(fixture.sends.get(), 1);
            let snapshot = fixture.snapshot();
            let result = fixture.run(provider, markdown, "loop-1", "task-1");
            assert_eq!(
                fixture.sends.get(),
                1,
                "{provider}, markdown={markdown}: {result:?}"
            );
            let error = result.unwrap_err();
            assert!(matches!(error, ProviderRunError::DuplicateRunIdentity));
            assert!(std::error::Error::source(&error).is_none());
            assert_eq!(fixture.snapshot(), snapshot);
        }
    }
}

#[test]
fn invalid_model_contracts_and_unreadable_audit_paths_fail_closed() {
    for provider in ["openai-compatible", "anthropic"] {
        for failure in [false, true] {
            for markdown in [false, true] {
                let fixture = Fixture::new();
                seed_audit(&fixture, failure, "unrelated-call", "old-task");
                let name = if failure {
                    "calls.failures.jsonl"
                } else {
                    "calls.jsonl"
                };
                let path = fixture.directory.path().join(name);
                let prefix = fs::read_to_string(&path).unwrap();
                let mut record: serde_json::Value = serde_json::from_str(&prefix).unwrap();
                record["task_run_id"] = json!("");
                fs::write(path, format!("{prefix}{record}\n")).unwrap();
                let snapshot = fixture.snapshot();
                let result = fixture.run(provider, markdown, "loop-1", "task-1");
                assert!(
                    matches!(result, Err(ProviderRunError::RunHistoryUnavailable)),
                    "{result:?}"
                );
                assert_eq!(fixture.sends.get(), 0);
                assert_eq!(fixture.snapshot(), snapshot);
            }
        }
        for name in [
            "calls.jsonl",
            "calls.failures.jsonl",
            "calls.jsonl.lock",
            "calls.failures.jsonl.lock",
        ] {
            let fixture = Fixture::new();
            fs::create_dir(fixture.directory.path().join(name)).unwrap();
            let snapshot = fixture.snapshot();
            let result = fixture.run(provider, false, "loop-1", "task-1");
            assert!(
                matches!(result, Err(ProviderRunError::RunHistoryUnavailable)),
                "{result:?}"
            );
            assert_eq!(fixture.sends.get(), 0);
            assert_eq!(fixture.snapshot(), snapshot);
            assert!(fixture.directory.path().join(name).is_dir());
        }
    }
}

#[test]
fn ordinary_runs_respect_repair_identity_claims_without_event_history() {
    use sha2::{Digest, Sha256};

    for provider in ["openai-compatible", "anthropic"] {
        for (kind, reserved, free_loop, free_task) in [
            ("loop", "loop-1", "loop-2", "task-1"),
            ("task", "task-1", "loop-1", "task-2"),
        ] {
            let fixture = Fixture::new();
            let root = fixture.directory.path();
            let key = Sha256::digest(reserved.as_bytes());
            let claim = root.join(format!("markdown-repair-{kind}-{key:x}.claim"));
            let contents = format!("{:x}\n", Sha256::digest(b"loop-1"));
            fs::write(&claim, &contents).unwrap();
            let before = fixture.snapshot();

            let result = fixture.run(provider, false, "loop-1", "task-1");
            assert!(
                matches!(result, Err(ProviderRunError::DuplicateRunIdentity)),
                "{provider} {kind}: {result:?}"
            );
            assert_eq!(fixture.sends.get(), 0);
            assert_eq!(fixture.snapshot(), before);
            assert!(EventLog::open(root.join("events.jsonl"))
                .unwrap()
                .read_all()
                .unwrap()
                .is_empty());

            fixture.run(provider, false, free_loop, free_task).unwrap();
            assert_eq!(fixture.sends.get(), 1);
            assert_eq!(fs::read_to_string(claim).unwrap(), contents);
        }
    }
}

#[test]
fn identity_guard_precedes_disabled_zero_and_positive_token_budget() {
    for limit in [None, Some(0), Some(10)] {
        let fixture = Fixture::new();
        fixture.limit.set(limit);
        seed_event(&fixture, "loop_run", Some("loop-1"), None);
        let snapshot = fixture.snapshot();
        let result = fixture.run("openai-compatible", false, "loop-1", "task-1");
        assert!(
            matches!(result, Err(ProviderRunError::DuplicateRunIdentity)),
            "{result:?}"
        );
        assert_eq!(fixture.sends.get(), 0);
        assert_eq!(fixture.snapshot(), snapshot);
    }
}

#[test]
fn ordinary_provider_writer_busy_prevents_send_until_release() {
    for provider in ["openai-compatible", "anthropic"] {
        let fixture = Fixture::new();
        let mut log = EventLog::open(fixture.directory.path().join("events.jsonl")).unwrap();
        let guard = log.try_run_writer().unwrap();
        let before = fixture.snapshot();
        let error = fixture.run(provider, false, "loop", "task").unwrap_err();
        assert!(error.to_string().contains("busy"), "{provider}: {error}");
        assert_eq!(fixture.sends.get(), 0);
        assert_eq!(fixture.snapshot(), before);

        drop(guard);
        drop(log);
        fixture.run(provider, false, "loop", "task").unwrap();
        assert_eq!(fixture.sends.get(), 1);
    }
}

#[test]
fn ordinary_provider_writer_refreshes_stale_event_sequence_after_release() {
    for provider in ["openai-compatible", "anthropic"] {
        let fixture = Fixture::new();
        let path = fixture.directory.path().join("events.jsonl");
        let stale = EventLog::open(&path).unwrap();
        let mut log = EventLog::open(&path).unwrap();
        let guard = log.try_run_writer().unwrap();
        let prior = EventEnvelope::new(
            "loop_run",
            "prior:started",
            "loop_started",
            "prior",
            "prior",
            json!({"status":"running"}),
        )
        .unwrap();
        assert_eq!(log.append(prior).unwrap(), 1);
        drop(guard);
        drop(log);
        fixture
            .run_with_events(provider, false, "loop", "task", Some(stale))
            .unwrap();
        assert_eq!(fixture.sends.get(), 1);
        let rows = EventLog::open(&path).unwrap().read_all().unwrap();
        assert_eq!(rows[0].event_id, "prior:started");
        assert_eq!(rows[1].event_type, "task_run_started");
        assert_eq!(rows[2].event_type, "attempt_started");
        assert_eq!(rows[3].event_type, "loop_started");
        for row in &rows[1..=3] {
            assert_eq!(row.loop_run_id.as_deref(), Some("loop"));
            assert_eq!(row.task_run_id.as_deref(), Some("task"));
        }
        for (index, row) in rows.iter().enumerate() {
            assert_eq!(row.sequence_no, Some(index as u64 + 1), "{provider}");
        }
    }
}

#[test]
fn distinct_foreground_runs_share_history_and_rebuild_loop_scoped_steps() {
    for provider in ["openai-compatible", "anthropic"] {
        let fixture = Fixture::new();
        fixture.run(provider, false, "loop-1", "task-1").unwrap();
        fixture.run(provider, false, "loop-2", "task-2").unwrap();
        assert_eq!(fixture.sends.get(), 2);
        let events = EventLog::open(fixture.directory.path().join("events.jsonl"))
            .unwrap()
            .read_all()
            .unwrap();
        let mut ids = std::collections::HashSet::new();
        let duplicates: Vec<_> = events
            .iter()
            .filter(|e| !ids.insert(&e.event_id))
            .map(|e| &e.event_id)
            .collect();
        assert!(duplicates.is_empty(), "{duplicates:?}");
        let state = steerbox::state_store::StateStore::rebuild(&events).unwrap();
        assert_eq!(state.steps().count(), 2);
        let query = steerbox::execution_query::ExecutionQuery::from_events(&events).unwrap();
        assert_eq!(query.list().len(), 2);
        for (loop_id, task_id) in [("loop-1", "task-1"), ("loop-2", "task-2")] {
            let task = state.task_run(task_id).unwrap();
            assert_eq!(task.budget.model_calls_used, 1);
            let refs = &task.attempts[0].evidence_refs;
            let own: Vec<_> = events
                .iter()
                .filter(|e| {
                    e.loop_run_id.as_deref() == Some(loop_id)
                        && matches!(
                            e.event_type.as_str(),
                            "model_call_started"
                                | "model_quality_assessed"
                                | "model_call_completed"
                        )
                })
                .map(|e| e.event_id.clone())
                .collect();
            assert_eq!(own.len(), 3);
            assert_eq!(refs, &own);
            let step = state.step(loop_id, "step-1").unwrap();
            assert_eq!(step.loop_run_id, loop_id);
            assert_eq!(step.status, steerbox::domain::LoopStepStatus::Completed);
            let snapshot = query.surface_snapshot(loop_id).unwrap();
            assert_eq!(snapshot.execution.loop_run_id, loop_id);
            assert_eq!(snapshot.execution.task_run_id, task_id);
            assert_eq!(
                snapshot.execution.status,
                steerbox::domain::LoopStatus::Completed
            );
            assert!(snapshot
                .events
                .iter()
                .all(|event| event.loop_run_id == loop_id));
            let page = query.events_page(loop_id, 0, 2).unwrap();
            assert_eq!(page.loop_run_id, loop_id);
            assert_eq!(page.total, snapshot.events.len());
            assert_eq!(page.events, snapshot.events[..2]);
        }
    }
}
