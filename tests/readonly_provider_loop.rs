#![cfg(unix)]

use serde_json::{json, Value};
use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use steerbox::anthropic_adapter::{AnthropicHeaders, AnthropicTransport, AnthropicTransportError};
use steerbox::domain::{
    AttemptReason, AttemptStatus, BudgetKind, EventEnvelope, LoopStatus, LoopStepStatus, TaskRun,
    TaskRunStatus,
};
use steerbox::event_log::EventLog;
use steerbox::execution_query::ExecutionQuery;
use steerbox::http_transport::{CredentialError, CredentialResolver, ResolvedCredential};
use steerbox::loop_controller::{LoopControllerError, ResolvedModelLoopStopReason};
use steerbox::model_call_store::ModelCallStore;
use steerbox::provider_adapter::{ProviderTransport, TransportError, TransportResponse};
use steerbox::provider_runner::{
    BoundedReadOnlyProviderRun, BoundedReadOnlyRunConfig, ForegroundProviderRun, ProviderRunError,
    ProviderRunRequest,
};
use steerbox::runtime_config::RuntimeConfig;
use steerbox::state_store::StateStore;
use steerbox::stream_reporter::{
    ProgressEvent, ProgressSink, ProgressStatus, ProgressSubject, StreamReporter,
};
use steerbox::tool_call_store::ToolCallRecordStore;

struct Fixture {
    directory: tempfile::TempDir,
    workspace: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(
            workspace.join("README.md"),
            "# Documentation\n[Guide](guide.markdown)\n",
        )
        .unwrap();
        fs::write(workspace.join("guide.markdown"), "# Guide\n").unwrap();
        assert!(Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(&workspace)
            .status()
            .unwrap()
            .success());
        Self {
            directory,
            workspace,
        }
    }

    fn config(&self, provider: &str, tokens: Option<u64>) -> RuntimeConfig {
        RuntimeConfig::from_json_str(&json!({
            "schema_version":1,"project_ref":"readonly-fixture","data_root":"/temp/steerbox/readonly-fixture",
            "reported_token_limit":tokens,
            "model_profiles":[{"model_id":"fixture-model","provider":provider,"endpoint":"https://fixture.example.test/v1",
                "auth_ref":"secret-ref:synthetic-readonly","capabilities":["text"]}]
        }).to_string()).unwrap()
    }

    fn run(&self, iterations: u32) -> BoundedReadOnlyRunConfig {
        BoundedReadOnlyRunConfig {
            workspace: self.workspace.clone(),
            allowed_paths: vec!["README.md".into(), "guide.markdown".into()],
            max_iterations: iterations,
        }
    }

    fn prepared(
        &self,
        provider: &str,
        iterations: u32,
        tokens: Option<u64>,
    ) -> BoundedReadOnlyProviderRun {
        ForegroundProviderRun::prepare_readonly(
            &self.config(provider, tokens),
            request(),
            self.run(iterations),
        )
        .unwrap()
    }

    fn events_path(&self) -> PathBuf {
        self.directory.path().join("events.jsonl")
    }
    fn events(&self) -> EventLog {
        EventLog::open(self.events_path()).unwrap()
    }
    fn calls(&self) -> ModelCallStore {
        ModelCallStore::open(self.directory.path().join("calls.jsonl")).unwrap()
    }
    fn tools(&self) -> Vec<steerbox::domain::ToolCallRecord> {
        ToolCallRecordStore::open(self.directory.path().join("tool-calls.jsonl"))
            .unwrap()
            .read_page(0, 100)
            .unwrap()
    }
    fn assert_unchanged(&self) {
        assert_eq!(
            fs::read(self.workspace.join("README.md")).unwrap(),
            b"# Documentation\n[Guide](guide.markdown)\n"
        );
        assert_eq!(
            fs::read(self.workspace.join("guide.markdown")).unwrap(),
            b"# Guide\n"
        );
    }
    fn assert_failed(&self) {
        assert!(self
            .events()
            .read_all()
            .unwrap()
            .iter()
            .any(|event| event.event_type == "loop_failed"));
    }

    fn assert_projection(&self, status: LoopStatus, steps: &[(&str, LoopStepStatus)]) {
        let events = self.events().read_all().unwrap();
        assert!(!events.is_empty());
        for event in &events {
            assert_eq!(event.project_id.as_deref(), Some("project"));
            assert_eq!(event.goal_id.as_deref(), Some("goal"));
            assert_eq!(event.loop_run_id.as_deref(), Some("loop"));
            assert_eq!(event.task_run_id.as_deref(), Some("task"));
            if matches!(
                event.event_type.as_str(),
                "policy_decision" | "task_run_started"
            ) {
                assert_eq!(event.attempt_id, None);
            } else {
                assert_eq!(event.attempt_id.as_deref(), Some("loop:attempt:1"));
            }
        }

        let state = StateStore::rebuild(&events).unwrap();
        assert_eq!(state.loops().count(), 1);
        assert_eq!(state.steps().count(), steps.len());
        let projected_loop = state.loop_run("loop").unwrap();
        assert_eq!(projected_loop.goal_id, "goal");
        assert_eq!(projected_loop.task_run_id, "task");
        assert_eq!(projected_loop.status, status);
        assert_eq!(
            projected_loop.finished_at.is_some(),
            status != LoopStatus::Running
        );
        assert_eq!(
            projected_loop.current_step_id.as_deref(),
            steps.last().map(|(step_id, _)| *step_id)
        );
        for (index, (step_id, step_status)) in steps.iter().enumerate() {
            let step = state.step("loop", step_id).unwrap();
            assert_eq!(step.loop_run_id, "loop");
            assert_eq!(step.step_id, *step_id);
            assert_eq!(step.step_no as usize, index + 1);
            assert_eq!(step.phase, "model_decision");
            assert_eq!(step.status, *step_status);
            assert!(step.finished_at.is_some());
        }

        let query = ExecutionQuery::from_events(&events).unwrap();
        assert_eq!(query.list().len(), 1);
        let snapshot = query.surface_snapshot("loop").unwrap();
        assert_eq!(snapshot.execution.loop_run_id, "loop");
        assert_eq!(snapshot.execution.project_id.as_deref(), Some("project"));
        assert_eq!(snapshot.execution.goal_id, "goal");
        assert_eq!(snapshot.execution.task_run_id, "task");
        assert_eq!(snapshot.execution.status, status);
        assert_eq!(snapshot.execution.finished_at, projected_loop.finished_at);
        assert_eq!(snapshot.execution.event_count, events.len());
        assert_eq!(snapshot.events.len(), events.len());
        assert_eq!(
            snapshot.captured_through_seq,
            events.last().unwrap().sequence_no
        );
        for (projected, event) in snapshot.events.iter().zip(&events) {
            assert_eq!(projected.loop_run_id, "loop");
            assert_eq!(projected.event_id, event.event_id);
            assert_eq!(projected.event_type, event.event_type);
            assert_eq!(projected.sequence_no, event.sequence_no);
        }

        let calls = self.calls().read_all().unwrap();
        let failures = self.calls().read_failures().unwrap();
        assert_eq!(calls.len() + failures.len(), steps.len());
        for (task_run_id, prompt_pack_id, route_id, model_id) in calls
            .iter()
            .map(|record| {
                (
                    &record.task_run_id,
                    &record.resolved_prompt_pack_id,
                    &record.route_decision_id,
                    &record.model_id,
                )
            })
            .chain(failures.iter().map(|record| {
                (
                    &record.task_run_id,
                    &record.resolved_prompt_pack_id,
                    &record.route_decision_id,
                    &record.model_id,
                )
            }))
        {
            assert_eq!(task_run_id, "task");
            let starts = events
                .iter()
                .filter(|event| {
                    event.event_type == "model_call_started"
                        && event.payload["resolved_prompt_pack_id"].as_str()
                            == Some(prompt_pack_id.as_str())
                })
                .collect::<Vec<_>>();
            assert_eq!(starts.len(), 1);
            assert_eq!(
                starts[0].payload["route_decision_id"].as_str(),
                Some(route_id.as_str())
            );
            assert_eq!(
                starts[0].payload["model_id"].as_str(),
                Some(model_id.as_str())
            );
            assert!(steps
                .iter()
                .any(|(step_id, _)| starts[0].event_id == format!("{step_id}:model_started")));
        }
        for record in calls.iter().filter(|record| record.error_class.is_none()) {
            assert_eq!(
                events
                    .iter()
                    .filter(|event| {
                        event.event_type == "model_call_completed"
                            && event.payload["model_call_id"].as_str()
                                == Some(record.model_call_id.as_str())
                    })
                    .count(),
                1
            );
        }
        for record in self.tools() {
            assert_eq!(record.project_id, "project");
            assert_eq!(record.goal_id, "goal");
            assert_eq!(record.loop_run_id, "loop");
            assert_eq!(record.task_run_id, "task");
            let owner_step = record
                .step_id
                .strip_suffix(":verification")
                .unwrap_or(&record.step_id);
            assert!(state.step("loop", owner_step).is_some());
            let requested = events
                .iter()
                .find(|event| {
                    event.event_type == "tool_call_requested"
                        && event.event_id == format!("{}:tool_requested", record.step_id)
                })
                .unwrap();
            assert_eq!(
                requested.payload["tool_id"].as_str(),
                Some(record.tool_id.as_str())
            );
            assert_eq!(
                record.tool_call_id,
                format!(
                    "loop:tool:{}:{}:{}",
                    requested.sequence_no.unwrap(),
                    record.step_id,
                    record.tool_id
                )
            );
        }
    }
}

fn request() -> ProviderRunRequest {
    ProviderRunRequest {
        project_id: "project".into(),
        goal_id: "goal".into(),
        loop_run_id: "loop".into(),
        task_run_id: "task".into(),
        model_id: "fixture-model".into(),
        objective: "Inspect authorized Markdown links and Git metadata".into(),
        observation: "Caller supplied initial observation".into(),
    }
}

fn action(workspace: &Path) -> Value {
    json!({"decision":"continue_observation","summary":"Inspect and verify","action":{
        "schema_version":1,"action_id":"inspect-1","tool_id":"git_status","parameters":{"scope":"workspace"},
        "path_scope":{"root":workspace,"allowed_paths":["README.md","guide.markdown"]},
        "verification":{"verifier_tool_id":"markdown_link_check","parameters":{"path":"README.md"}}
    }})
}

fn decision(name: &str) -> Value {
    json!({"decision":name,"summary":"Synthetic bounded result"})
}

struct Script {
    responses: Vec<Value>,
    calls: Cell<usize>,
    wires: RefCell<Vec<String>>,
    status: u16,
    hook: Option<Box<dyn Fn()>>,
}

impl Script {
    fn new(responses: Vec<Value>) -> Self {
        Self {
            responses,
            calls: Cell::new(0),
            wires: RefCell::new(Vec::new()),
            status: 200,
            hook: None,
        }
    }
    fn respond(&self, body: &str, anthropic: bool) -> TransportResponse {
        let index = self.calls.get();
        self.calls.set(index + 1);
        self.wires.borrow_mut().push(body.to_owned());
        if index == 0 {
            if let Some(hook) = &self.hook {
                hook();
            }
        }
        if self.status != 200 {
            return TransportResponse::body(self.status, "RAW_SYNTHETIC_UPSTREAM_SECRET");
        }
        let content = self
            .responses
            .get(index)
            .unwrap_or_else(|| self.responses.last().unwrap())
            .to_string();
        let response = if anthropic {
            json!({"id":format!("response-{index}"),"type":"message","role":"assistant","model":"fixture-model",
                "content":[{"type":"text","text":content}],"stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":2}})
        } else {
            json!({"id":format!("response-{index}"),"model":"fixture-model","choices":[{"message":{"role":"assistant","content":content},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}})
        };
        TransportResponse::body(200, response.to_string())
    }
}

impl ProviderTransport for &Script {
    fn send(
        &self,
        _: &str,
        _: Option<&str>,
        body: &str,
        _: Duration,
        streaming: bool,
    ) -> Result<TransportResponse, TransportError> {
        assert!(!streaming);
        Ok(self.respond(body, false))
    }
}
impl AnthropicTransport for &Script {
    fn send(
        &self,
        _: &str,
        _: &AnthropicHeaders,
        body: &str,
        _: Duration,
        streaming: bool,
    ) -> Result<TransportResponse, AnthropicTransportError> {
        assert!(!streaming);
        Ok(self.respond(body, true))
    }
}

fn execute(
    fixture: &Fixture,
    provider: &str,
    script: &Script,
    iterations: u32,
    tokens: Option<u64>,
) -> Result<steerbox::provider_runner::BoundedReadOnlyProviderRunOutcome, ProviderRunError> {
    let prepared = fixture.prepared(provider, iterations, tokens);
    execute_prepared(fixture, provider, script, prepared)
}

fn execute_prepared(
    fixture: &Fixture,
    provider: &str,
    script: &Script,
    prepared: BoundedReadOnlyProviderRun,
) -> Result<steerbox::provider_runner::BoundedReadOnlyProviderRunOutcome, ProviderRunError> {
    if provider == "anthropic" {
        prepared.run_with_anthropic_transport(
            script,
            fixture.events(),
            fixture.calls(),
            StreamReporter::new(Vec::new()),
        )
    } else {
        prepared.run_with_transport(
            script,
            fixture.events(),
            fixture.calls(),
            StreamReporter::new(Vec::new()),
        )
    }
}

fn replay_task(
    events: &[EventEnvelope],
    status: TaskRunStatus,
    models: usize,
    tools: usize,
    limit: Option<u64>,
) -> TaskRun {
    let mut ids = HashSet::new();
    for event in events {
        assert!(ids.insert(&event.event_id), "duplicate {}", event.event_id);
    }
    let kinds: Vec<_> = events.iter().map(|e| e.event_type.as_str()).collect();
    assert_eq!(
        kinds[..3],
        ["task_run_started", "attempt_started", "loop_started"]
    );
    assert_eq!(events[0].attempt_id, None);
    let count = |kind: &str| kinds.iter().filter(|&&k| k == kind).count();
    assert_eq!(count("attempt_started"), 1);
    assert_eq!(count("task_run_model_step_consumed"), models);
    assert_eq!(count("model_call_started"), models);
    assert_eq!(count("task_run_tool_call_consumed"), tools);
    assert_eq!(count("tool_call_requested"), tools);
    assert_eq!(count("task_run_model_settled"), limit.map_or(0, |_| models));

    let state = StateStore::rebuild(events).unwrap();
    assert_eq!(state.task_runs().count(), 1);
    let task = state.task_run("task").unwrap();
    assert_eq!(task.status, status);
    assert_eq!(task.budget.attempts_used, 1);
    assert_eq!(task.budget.steps_used as usize, models);
    assert_eq!(task.budget.model_calls_used as usize, models);
    assert_eq!(task.budget.tool_calls_used as usize, tools);
    assert_eq!(task.reported_token_budget().map(|b| b.limit()), limit);
    if let Some(tokens) = task.reported_token_budget() {
        assert_eq!(tokens.records().len(), models);
        assert_eq!(tokens.known_total_tokens(), 5 * models as u64);
    }
    let [attempt] = task.attempts.as_slice() else {
        panic!("expected one attempt for the entire readonly loop");
    };
    assert_eq!(task.current_attempt_id.as_ref(), Some(&attempt.attempt_id));
    assert_eq!(attempt.reason, AttemptReason::Initial);
    assert_eq!(attempt.parent_attempt_id, None);
    let (expected, terminal) = match status {
        TaskRunStatus::Succeeded => (AttemptStatus::Succeeded, Some("task_run_succeeded")),
        TaskRunStatus::Failed => (AttemptStatus::Failed, Some("task_run_failed")),
        TaskRunStatus::Cancelled => (AttemptStatus::Cancelled, Some("task_run_cancelled")),
        TaskRunStatus::Running => (AttemptStatus::Running, None),
        _ => panic!("unexpected readonly task status: {status:?}"),
    };
    assert_eq!(attempt.status, expected);
    assert_eq!(count("attempt_finished"), usize::from(terminal.is_some()));
    assert_eq!(task.finished_at.is_some(), terminal.is_some());
    assert_eq!(attempt.finished_at.is_some(), terminal.is_some());
    if let Some(kind) = terminal {
        let finish = kinds.iter().position(|&k| k == "attempt_finished").unwrap();
        assert_eq!(kinds[finish + 1], kind);
        assert_eq!(task.evidence_refs, attempt.evidence_refs);
    }
    for event in events.iter().filter(|e| {
        matches!(
            e.event_type.as_str(),
            "model_call_started" | "model_call_completed" | "model_call_failed" | "loop_failed"
        )
    }) {
        assert!(
            attempt.evidence_refs.contains(&event.event_id),
            "missing {}",
            event.event_id
        );
    }
    task.clone()
}

#[test]
fn interrupted_readonly_accounting_never_dispatches_past_the_durable_prefix() {
    use steerbox::event_log::EventLogError;

    // Locate the boundaries on an ordinary run, then fail the corresponding
    // append after sync by exhausting the log's sequence numbers.
    let run = |fixture: &Fixture, fail_receipt: bool| {
        let mut script = Script::new(vec![action(&fixture.workspace), decision("complete_loop")]);
        if fail_receipt {
            let path = fixture.directory.path().join("calls.jsonl");
            script.hook = Some(Box::new(move || fs::create_dir(&path).unwrap()));
        }
        let result = execute(fixture, "openai-compatible", &script, 2, Some(100));
        (result, script.calls.get())
    };
    let baseline = Fixture::new();
    run(&baseline, false).0.unwrap();
    let history = baseline.events().read_all().unwrap();
    for (kind, index, sent, charged, requested, settled) in [
        ("task_run_model_step_consumed", 0, 0, 0, 0, 0),
        ("task_run_tool_call_consumed", 0, 1, 1, 0, 0),
        ("task_run_tool_call_consumed", 1, 1, 2, 1, 0),
        ("task_run_model_settled", 0, 1, 2, 2, 1),
        ("task_run_evidence", 0, 1, 2, 2, 1),
        ("task_run_model_step_consumed", 1, 1, 2, 2, 1),
    ] {
        let offset = history
            .iter()
            .filter(|event| event.event_type == kind)
            .nth(index)
            .unwrap()
            .sequence_no
            .unwrap();
        let fixture = Fixture::new();
        let reader = fixture.events();
        let mut prior =
            EventEnvelope::new("fixture", "prior", "fixture", "prior", "prior", json!({})).unwrap();
        prior.sequence_no = Some(u64::MAX - offset);
        fs::write(
            fixture.events_path(),
            format!("{}\n", serde_json::to_string(&prior).unwrap()),
        )
        .unwrap();
        let (result, sends) = run(&fixture, false);
        assert!(
            matches!(
                result,
                Err(ProviderRunError::Controller(LoopControllerError::EventLog(
                    EventLogError::SequenceOverflow
                )))
            ),
            "{kind} {index}: {result:?}"
        );
        assert_eq!(sends, sent);
        assert_eq!(fixture.calls().read_all().unwrap().len(), sent);
        assert!(fixture.calls().read_failures().unwrap().is_empty());
        let events = reader.read_all().unwrap();
        assert_eq!(events.last().unwrap().event_type, kind);
        assert_eq!(events.last().unwrap().sequence_no, Some(u64::MAX));
        assert_eq!(
            events
                .iter()
                .filter(|e| e.event_type == "tool_call_requested")
                .count(),
            requested
        );
        assert_eq!(fixture.tools().len(), requested * 2);
        let state = StateStore::rebuild(&events[1..]).unwrap();
        let task = state.task_run("task").unwrap();
        assert_eq!(task.status, TaskRunStatus::Running);
        assert_eq!(task.attempts[0].status, AttemptStatus::Running);
        assert_eq!(task.budget.tool_calls_used, charged);
        let models = if kind == "task_run_model_step_consumed" {
            index + 1
        } else {
            1
        };
        assert_eq!(task.budget.model_calls_used as usize, models);
        assert_eq!(
            task.reported_token_budget().unwrap().records().len(),
            settled
        );
        fixture.assert_unchanged();
        if kind == "task_run_tool_call_consumed" {
            let dual = Fixture::new();
            let reader = dual.events();
            fs::write(
                dual.events_path(),
                format!("{}\n", serde_json::to_string(&prior).unwrap()),
            )
            .unwrap();
            let (result, sends) = run(&dual, true);
            let Err(ProviderRunError::Controller(LoopControllerError::ObservationAndCloseFailed {
                original_error,
                close_error,
            })) = result
            else {
                panic!("expected both charge and receipt failures, got {result:?}");
            };
            assert!(matches!(
                *original_error,
                LoopControllerError::EventLog(EventLogError::SequenceOverflow)
            ));
            assert!(matches!(
                *close_error,
                LoopControllerError::ModelCallStore(_)
            ));
            assert_eq!(sends, 1);
            assert_eq!(dual.tools().len(), requested * 2);
            let events = reader.read_all().unwrap();
            assert_eq!(events.last().unwrap().event_type, kind);
            assert_eq!(events.last().unwrap().sequence_no, Some(u64::MAX));
            let state = StateStore::rebuild(&events[1..]).unwrap();
            assert_eq!(
                state.task_run("task").unwrap().status,
                TaskRunStatus::Running
            );
            dual.assert_unchanged();
        }
    }
}

#[test]
fn readonly_pause_after_checkpoint_preserves_stop_evidence_without_recharging() {
    use steerbox::user_command_inbox::{CommandKind, CommandStatus, UserCommand, UserCommandInbox};

    struct PauseNext(UserCommandInbox);
    impl ProgressSink for PauseNext {
        fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
            if event.subject == ProgressSubject::Step
                && event.status == ProgressStatus::Started
                && event.subject_id == "step-1:loop:2"
            {
                let pause = UserCommand::new(
                    "pause",
                    "operator",
                    "project",
                    "goal",
                    "task",
                    "loop",
                    CommandKind::Pause,
                    "correlation",
                    json!({}),
                )
                .unwrap();
                self.0.submit(pause).unwrap();
            }
            Ok(())
        }
    }

    let fixture = Fixture::new();
    let inbox = UserCommandInbox::open(fixture.directory.path().join("commands.jsonl"));
    let script = Script::new(vec![action(&fixture.workspace), decision("complete_loop")]);
    let result = fixture
        .prepared("openai-compatible", 2, Some(100))
        .run_with_transport(
            &script,
            fixture.events(),
            fixture.calls(),
            PauseNext(inbox.clone()),
        );
    assert!(
        matches!(
            result,
            Err(ProviderRunError::Controller(LoopControllerError::Paused))
        ),
        "{result:?}"
    );
    assert_eq!(
        inbox.latest("pause").unwrap().status,
        CommandStatus::Applied
    );
    assert_eq!(script.calls.get(), 1);
    let events = fixture.events().read_all().unwrap();
    let state = StateStore::rebuild(&events).unwrap();
    assert_eq!(state.loop_run("loop").unwrap().status, LoopStatus::Paused);
    let task = replay_task(&events, TaskRunStatus::Running, 1, 2, Some(100));
    let stop = events
        .iter()
        .rev()
        .find(|e| e.event_type == "loop_stop_condition")
        .unwrap();
    assert!(task.attempts[0].evidence_refs.contains(&stop.event_id));
    fixture.assert_unchanged();
}

#[test]
fn queued_cancel_prevents_provider_calls_and_preserves_cancelled_projection() {
    use steerbox::user_command_inbox::{CommandKind, CommandStatus, UserCommand, UserCommandInbox};
    for provider in ["openai-compatible", "anthropic"] {
        let fixture = Fixture::new();
        let inbox = UserCommandInbox::open(fixture.directory.path().join("commands.jsonl"));
        let command = UserCommand::new(
            "cancel",
            "operator",
            "project",
            "goal",
            "task",
            "loop",
            CommandKind::Cancel,
            "correlation",
            json!({}),
        )
        .unwrap();
        let mut stale = command.clone();
        stale.command_id = "stale".into();
        stale.expected_object_version = Some(99);
        inbox.submit(stale).unwrap();
        inbox.submit(command).unwrap();
        let script = Script::new(vec![decision("complete_loop")]);
        assert!(matches!(
            execute(&fixture, provider, &script, 2, None),
            Err(ProviderRunError::Cancelled)
        ));
        assert_eq!(
            inbox.latest("stale").unwrap().status,
            CommandStatus::Conflict
        );
        assert_eq!(script.calls.get(), 0);
        assert_eq!(
            inbox.latest("cancel").unwrap().status,
            CommandStatus::Applied
        );
        fixture.assert_projection(LoopStatus::Cancelled, &[]);
        let events = fixture.events().read_all().unwrap();
        replay_task(&events, TaskRunStatus::Cancelled, 0, 0, None);
        assert!(events.iter().all(|event| {
            !matches!(event.event_type.as_str(), "loop_failed" | "loop_completed")
        }));
        fixture.assert_unchanged();
    }
}

#[test]
fn cancellation_during_transport_stops_before_next_tool_or_model_call() {
    use steerbox::user_command_inbox::{CommandKind, CommandStatus, UserCommand, UserCommandInbox};
    for provider in ["openai-compatible", "anthropic"] {
        let fixture = Fixture::new();
        let inbox = UserCommandInbox::open(fixture.directory.path().join("commands.jsonl"));
        let producer = inbox.clone();
        let mut script = Script::new(vec![action(&fixture.workspace), decision("complete_loop")]);
        script.hook = Some(Box::new(move || {
            let cancel = UserCommand::new(
                "stop",
                "operator",
                "project",
                "goal",
                "task",
                "loop",
                CommandKind::Cancel,
                "correlation",
                json!({}),
            )
            .unwrap();
            producer.submit(cancel).unwrap();
        }));
        assert!(matches!(
            execute(&fixture, provider, &script, 2, None),
            Err(ProviderRunError::Cancelled)
        ));
        assert_eq!(script.calls.get(), 1);
        assert_eq!(inbox.latest("stop").unwrap().status, CommandStatus::Applied);
        assert!(fixture.tools().is_empty());
        assert_eq!(fixture.calls().read_all().unwrap()[0].tool_call_count, 0);
        fixture.assert_projection(LoopStatus::Cancelled, &[("step-1", LoopStepStatus::Failed)]);
        let events = fixture.events().read_all().unwrap();
        replay_task(&events, TaskRunStatus::Cancelled, 1, 0, None);
        fixture.assert_unchanged();
    }
}

#[test]
fn cancellation_after_action_charges_only_the_first_tool() {
    use steerbox::user_command_inbox::{CommandKind, CommandStatus, UserCommand, UserCommandInbox};
    struct CancelAfterAction(UserCommandInbox);
    impl ProgressSink for CancelAfterAction {
        fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
            if event.subject == ProgressSubject::Tool && event.status == ProgressStatus::Completed {
                let cancel = UserCommand::new(
                    "cancel",
                    "operator",
                    "project",
                    "goal",
                    "task",
                    "loop",
                    CommandKind::Cancel,
                    "correlation",
                    json!({}),
                )
                .unwrap();
                self.0.submit(cancel).unwrap();
            }
            Ok(())
        }
    }
    let fixture = Fixture::new();
    let inbox = UserCommandInbox::open(fixture.directory.path().join("commands.jsonl"));
    let script = Script::new(vec![action(&fixture.workspace)]);
    let result = fixture
        .prepared("openai-compatible", 2, Some(100))
        .run_with_transport(
            &script,
            fixture.events(),
            fixture.calls(),
            CancelAfterAction(inbox.clone()),
        );
    assert!(
        matches!(result, Err(ProviderRunError::Cancelled)),
        "{result:?}"
    );
    assert_eq!(
        inbox.latest("cancel").unwrap().status,
        CommandStatus::Applied
    );
    assert_eq!(script.calls.get(), 1);
    assert_eq!(fixture.tools().len(), 2);
    let events = fixture.events().read_all().unwrap();
    replay_task(&events, TaskRunStatus::Cancelled, 1, 1, Some(100));
    assert_eq!(fixture.calls().read_all().unwrap()[0].tool_call_count, 1);
    fixture.assert_unchanged();
}

#[test]
fn readonly_provider_loop_exposes_caller_owned_configuration() {
    let directory = tempfile::tempdir().unwrap();
    let run = BoundedReadOnlyRunConfig {
        workspace: directory.path().into(),
        allowed_paths: vec!["README.md".into()],
        max_iterations: 2,
    };
    assert_eq!(run.max_iterations, 2);
    let _: Option<BoundedReadOnlyProviderRun> = None;
    let _ = ForegroundProviderRun::prepare_readonly;
}

#[test]
fn both_protocols_execute_verified_action_then_complete_with_shared_audit() {
    for (provider, limit) in [
        ("openai-compatible", Some(100)),
        ("anthropic", Some(100)),
        ("openai-compatible", None),
        ("anthropic", None),
    ] {
        let fixture = Fixture::new();
        let script = Script::new(vec![action(&fixture.workspace), decision("complete_loop")]);
        let outcome = execute(&fixture, provider, &script, 2, limit).unwrap();
        assert_eq!(outcome.loop_status, LoopStatus::Completed);
        assert_eq!(outcome.outcome.iterations, 2);
        assert_eq!(outcome.budget().tool_calls_used, 2);
        assert_eq!(outcome.budget().model_calls_used, 2);
        assert_eq!(outcome.budget().steps_used, 2);
        assert_eq!(outcome.budget().attempts_used, 1);
        assert_eq!(outcome.budget().max_tool_calls, 4);
        assert_eq!(
            outcome.outcome.stop_reason,
            ResolvedModelLoopStopReason::CompleteLoop
        );
        let events = fixture.events().read_all().unwrap();
        assert!(events
            .iter()
            .any(|event| event.event_type == "loop_stop_condition"
                && event.payload["condition"] == "completed"));
        let task = replay_task(&events, TaskRunStatus::Succeeded, 2, 2, limit);
        assert_eq!(&task.budget, outcome.budget());
        assert_eq!(
            task.reported_token_budget(),
            outcome.reported_token_budget()
        );
        assert_eq!(task.verification_status, "passed");
        let attempt = &task.attempts[0];
        assert_eq!(attempt.verification_status, "passed");
        assert_eq!(script.calls.get(), 2);
        let calls = fixture.calls().read_all().unwrap();
        assert_eq!(calls.len(), 2);
        assert_ne!(calls[0].model_call_id, calls[1].model_call_id);
        assert_ne!(
            calls[0].resolved_prompt_pack_id,
            calls[1].resolved_prompt_pack_id
        );
        assert_eq!(calls[0].tool_call_count, 2);
        assert_eq!(calls[1].tool_call_count, 0);
        assert_eq!(calls[0].verification_status, "passed");
        assert_eq!(
            attempt.route_decision_id.as_ref(),
            Some(&calls[0].route_decision_id)
        );
        assert_eq!(
            attempt.resolved_prompt_pack_id.as_ref(),
            Some(&calls[0].resolved_prompt_pack_id)
        );
        let indices = |kind: &str| {
            events
                .iter()
                .enumerate()
                .filter_map(|(i, e)| (e.event_type == kind).then_some(i))
                .collect::<Vec<_>>()
        };
        let charges = indices("task_run_model_step_consumed");
        let steps = indices("step_started");
        let starts = indices("model_call_started");
        let completions = indices("model_call_completed");
        assert_eq!(steps.len(), 2);
        assert_eq!(completions.len(), 2);
        for (i, call) in calls.iter().enumerate() {
            assert!(charges[i] < steps[i] && steps[i] < starts[i] && starts[i] < completions[i]);
            for index in [charges[i], starts[i], completions[i]] {
                assert_eq!(events[index].payload["model_call_id"], call.model_call_id);
            }
        }
        let tool_charges = indices("task_run_tool_call_consumed");
        let requests = indices("tool_call_requested");
        for (i, (step, tool)) in [
            ("step-1", "git_status"),
            ("step-1:verification", "markdown_link_check"),
        ]
        .into_iter()
        .enumerate()
        {
            let charge = &events[tool_charges[i]];
            let request = &events[requests[i]];
            assert_eq!(charge.payload, json!({"step_id": step, "tool_id": tool}));
            assert_eq!(request.payload["step_id"], step);
            assert_eq!(request.payload["tool_id"], tool);
            assert!(tool_charges[i] < requests[i]);
        }
        assert!(starts[0] < tool_charges[0] && requests[0] < tool_charges[1]);
        assert!(requests[1] < completions[0] && completions[0] < charges[1]);

        let prefix = replay_task(&events[..charges[1]], TaskRunStatus::Running, 1, 2, limit);
        assert_eq!(prefix.current_attempt_id, task.current_attempt_id);
        if limit.is_some() {
            let budget = outcome.reported_token_budget().unwrap();
            assert_eq!(budget.records().len(), 2);
            assert_eq!(budget.known_total_tokens(), 10);
            assert_eq!(
                prefix.reported_token_budget().unwrap().records(),
                &budget.records()[..1]
            );
            let settlements = indices("task_run_model_settled");
            for (i, usage) in budget.records().iter().enumerate() {
                assert_eq!(usage.model_call_id(), calls[i].model_call_id);
                assert_eq!(usage.input_tokens(), Some(3));
                assert_eq!(usage.output_tokens(), Some(2));
                assert_eq!(events[settlements[i]].payload, json!(usage));
                assert!(completions[i] < settlements[i]);
            }
            assert!(settlements[0] < charges[1]);
            assert!(settlements[1] < indices("attempt_finished")[0]);
        }
        assert!(indices("loop_completed")[0] < indices("attempt_finished")[0]);
        let tools = fixture.tools();
        assert_eq!(
            tools
                .iter()
                .filter(|record| record.status == "completed")
                .count(),
            2
        );
        assert_ne!(tools[0].tool_call_id, tools.last().unwrap().tool_call_id);
        let wires = script.wires.borrow();
        assert_eq!(calls[0].agent_role, "readonly_inspector");
        assert!(wires[0].contains("action_schema"));
        assert!(wires[0].contains("For request_human omit action"));
        assert!(wires[0].contains("max_iterations"));
        assert!(!wires[0].contains("secret-ref:"));
        assert!(!wires[0].contains("fixture.example.test"));
        assert!(wires[1].contains("verification_output"));
        assert_ne!(wires[0], wires[1]);
        fixture.assert_projection(
            LoopStatus::Completed,
            &[
                ("step-1", LoopStepStatus::Completed),
                ("step-1:loop:2", LoopStepStatus::Completed),
            ],
        );
        fixture.assert_unchanged();
    }
}

const SUM_TARGET: &str = "src/totals.rs";
const SUM_SOURCE: &str = "pub fn sum(values: &[i32]) -> i64 {\n    i64::from(values[0])\n}\n";
const SUM_UNSELECTED_PATH: &str = "src/units.rs";
const SUM_UNSELECTED_SOURCE: &str = "pub const UNSELECTED_SCALE: i32 = 7;\n";
const SUM_EXCLUDED_SOURCE: &str = "pub const EXCLUDED_MARKER: i32 = 42;\n";

fn source_digest(text: &str) -> String {
    use sha2::{Digest, Sha256};
    format!("sha256:{:x}", Sha256::digest(text.as_bytes()))
}

fn workspace_root(path: &Path) -> String {
    use sha2::{Digest, Sha256};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    let canonical = fs::canonicalize(path).unwrap();
    let meta = fs::metadata(&canonical).unwrap();
    let mut hasher = Sha256::new();
    hasher.update(b"steerbox:workspace:v1\0");
    hasher.update(meta.dev().to_be_bytes());
    hasher.update(meta.ino().to_be_bytes());
    hasher.update(canonical.as_os_str().as_bytes());
    format!("sha256:{:x}", hasher.finalize())
}

fn prepare_sum_source_readonly(
    fixture: &Fixture,
    provider: &str,
    iterations: u32,
) -> (BoundedReadOnlyProviderRun, Script) {
    prepare_sum_source(fixture, provider, iterations, false)
}

fn prepare_sum_source(
    fixture: &Fixture,
    provider: &str,
    iterations: u32,
    proposal: bool,
) -> (BoundedReadOnlyProviderRun, Script) {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir(fixture.workspace.join("src")).unwrap();
    fs::write(
        fixture.workspace.join(SUM_UNSELECTED_PATH),
        SUM_UNSELECTED_SOURCE,
    )
    .unwrap();
    fs::write(fixture.workspace.join(SUM_TARGET), SUM_SOURCE).unwrap();
    for name in [SUM_TARGET, SUM_UNSELECTED_PATH] {
        fs::set_permissions(
            fixture.workspace.join(name),
            fs::Permissions::from_mode(0o600),
        )
        .unwrap();
    }
    fs::write(
        fixture.workspace.join("src/excluded.rs"),
        SUM_EXCLUDED_SOURCE,
    )
    .unwrap();
    let version = source_digest(SUM_SOURCE);
    let mut run = fixture.run(iterations);
    run.allowed_paths = vec![SUM_UNSELECTED_PATH.into(), SUM_TARGET.into()];
    let mut task = request();
    task.objective = "Inspect the sum function for empty input".into();
    let prepare = if proposal {
        ForegroundProviderRun::prepare_source_proposal
    } else {
        ForegroundProviderRun::prepare_source_readonly
    };
    let prepared = prepare(
        &fixture.config(provider, Some(100)),
        task,
        run,
        provider,
        vec![source_digest(SUM_UNSELECTED_SOURCE), version.clone()],
    )
    .unwrap();
    let read = source_read(fixture, SUM_TARGET, &version);
    (prepared, Script::new(vec![read, decision("complete_loop")]))
}

fn source_read(fixture: &Fixture, path: &str, version: &str) -> Value {
    json!({
        "decision":"continue_observation", "summary":"Inspect sum", "action":{
            "schema_version":1, "action_id":"inspect-sum", "tool_id":"read_file",
            "parameters":{"path":path},
            "path_scope":{"root":fixture.workspace, "allowed_paths":[path]},
            "verification":{"verifier_tool_id":"file_write_verification",
                "parameters":{"path":path, "expected_sha256":version}}
        }
    })
}

fn source_search(fixture: &Fixture, path: &str, query: &str, version: &str) -> Value {
    json!({
        "decision":"continue_observation", "summary":"Locate the authorized source text", "action":{
            "schema_version":1, "action_id":"search-sum", "tool_id":"rg_fixed",
            "parameters":{"path":path, "query":query, "expected_sha256":version},
            "path_scope":{"root":fixture.workspace, "allowed_paths":[path]},
            "verification":{"verifier_tool_id":"file_write_verification",
                "parameters":{"path":path, "expected_sha256":version}}
        }
    })
}

fn provider_user_payload(wire: &str) -> Value {
    let body: Value = serde_json::from_str(wire).unwrap();
    let content = &body["messages"].as_array().unwrap().last().unwrap()["content"];
    let text = content
        .as_str()
        .or_else(|| content[0]["text"].as_str())
        .unwrap();
    serde_json::from_str(text).unwrap()
}

fn assert_sum_source_files_unchanged(fixture: &Fixture) {
    fixture.assert_unchanged();
    for (path, source) in [
        (SUM_TARGET, SUM_SOURCE),
        (SUM_UNSELECTED_PATH, SUM_UNSELECTED_SOURCE),
        ("src/excluded.rs", SUM_EXCLUDED_SOURCE),
    ] {
        assert_eq!(
            fs::read(fixture.workspace.join(path)).unwrap(),
            source.as_bytes(),
            "source task changed {path}"
        );
    }
}

fn assert_source_markers_absent(fixture: &Fixture, script: &Script, markers: &[&str]) {
    for (index, wire) in script.wires.borrow().iter().enumerate() {
        for marker in markers {
            assert!(
                !wire.contains(marker),
                "unselected source marker {marker} reached provider request {index}"
            );
        }
    }
    for entry in fs::read_dir(fixture.directory.path()).unwrap() {
        let path = entry.unwrap().path();
        if path
            .extension()
            .is_some_and(|extension| extension == "jsonl")
        {
            let log = fs::read_to_string(&path).unwrap();
            for marker in markers {
                assert!(
                    !log.contains(marker),
                    "unselected source marker {marker} reached durable log {}",
                    path.display()
                );
            }
        }
    }
}

#[test]
fn source_readonly_sends_only_the_selected_version_after_verified_read() {
    let version = source_digest(SUM_SOURCE);
    for provider in ["openai-compatible", "anthropic"] {
        let fixture = Fixture::new();
        let (prepared, script) = prepare_sum_source_readonly(&fixture, provider, 2);
        let outcome = execute_prepared(&fixture, provider, &script, prepared).unwrap();
        assert_eq!(outcome.loop_status, LoopStatus::Completed);
        assert_eq!(outcome.source_proposal_decision(), None);
        assert_eq!(outcome.budget().tool_calls_used, 2);
        let calls = fixture.calls().read_all().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].verification_status, "passed");

        let wires = script.wires.borrow();
        assert_eq!(wires.len(), 2);
        for wire in wires.iter() {
            assert!(!wire.contains("UNSELECTED_SCALE"));
            assert!(!wire.contains("excluded.rs"));
            assert!(!wire.contains("EXCLUDED_MARKER"));
            assert!(!wire.contains(&source_digest(SUM_EXCLUDED_SOURCE)));
        }
        let user = |wire: &str| {
            let body: Value = serde_json::from_str(wire).unwrap();
            let content = &body["messages"].as_array().unwrap().last().unwrap()["content"];
            let text = content
                .as_str()
                .or_else(|| content[0]["text"].as_str())
                .unwrap();
            serde_json::from_str::<Value>(text).unwrap()
        };
        assert!(!wires[0].contains("values[0]"));
        assert_eq!(
            user(&wires[0])["context_package"]["source_files"],
            json!([
                {"path":SUM_UNSELECTED_PATH, "expected_sha256":source_digest(SUM_UNSELECTED_SOURCE)},
                {"path":SUM_TARGET, "expected_sha256":version}
            ])
        );
        let followup = user(&wires[1]);
        let observation: Value =
            serde_json::from_str(followup["observation"].as_str().unwrap()).unwrap();
        assert_eq!(observation["tool_id"], "read_file");
        assert_eq!(
            observation["action_output"]["result"],
            json!({"tool_id":"read_file", "path":SUM_TARGET, "content":SUM_SOURCE, "executed":true})
        );
        let verified = &observation["verification_output"]["result"];
        assert_eq!(verified["path"], SUM_TARGET);
        assert_eq!(verified["expected_sha256"], version);
        assert_eq!(verified["actual_sha256"], version);
        assert_eq!(verified["verified"], true);
        assert_eq!(
            fs::read(fixture.workspace.join(SUM_TARGET)).unwrap(),
            SUM_SOURCE.as_bytes()
        );
    }
}

#[test]
fn source_readonly_verifier_rejects_a_hard_link_present_only_during_verification() {
    assert_transient_source_change_rejected(true);
}

#[test]
fn source_readonly_verifier_rejects_changed_bytes_even_when_restored_before_next_send() {
    assert_transient_source_change_rejected(false);
}

fn assert_transient_source_change_rejected(hard_link: bool) {
    use std::rc::Rc;

    struct ChangeDuringVerification {
        target: PathBuf,
        alias: Option<PathBuf>,
        starts: usize,
        terminal: Rc<Cell<Option<ProgressStatus>>>,
    }

    impl ProgressSink for ChangeDuringVerification {
        fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
            if event.subject != ProgressSubject::Tool {
                return Ok(());
            }
            match event.status {
                ProgressStatus::Started => {
                    self.starts += 1;
                    if self.starts == 2 {
                        assert!(event.subject_id.ends_with(":file_write_verification"));
                        if let Some(alias) = &self.alias {
                            fs::hard_link(&self.target, alias)?;
                        } else {
                            fs::write(&self.target, "fn temporary() {}")?;
                        }
                    }
                }
                ProgressStatus::Completed | ProgressStatus::Failed if self.starts == 2 => {
                    // Restore the scope before any outer source recheck can reject it.
                    if let Some(alias) = &self.alias {
                        fs::remove_file(alias)?;
                    } else {
                        fs::write(&self.target, SUM_SOURCE)?;
                    }
                    self.terminal.set(Some(event.status));
                }
                _ => {}
            }
            Ok(())
        }
    }

    let fixture = Fixture::new();
    let (prepared, script) = prepare_sum_source_readonly(&fixture, "openai-compatible", 2);
    let terminal = Rc::new(Cell::new(None));
    let result = prepared.run_with_transport(
        &script,
        fixture.events(),
        fixture.calls(),
        ChangeDuringVerification {
            target: fixture.workspace.join(SUM_TARGET),
            alias: hard_link.then(|| fixture.directory.path().join("temporary-alias.rs")),
            starts: 0,
            terminal: terminal.clone(),
        },
    );
    assert_eq!(terminal.get(), Some(ProgressStatus::Failed));
    assert!(result.is_err());
    assert_eq!(script.calls.get(), 1);
    assert!(!script.wires.borrow()[0].contains("values[0]"));
    let calls = fixture.calls().read_all().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        (calls[0].input_tokens, calls[0].output_tokens),
        (Some(3), Some(2))
    );
    assert_eq!(calls[0].tool_call_count, 2);
    assert_eq!(calls[0].verification_status, "failed");
    assert_eq!(calls[0].error_class.as_deref(), Some("verification_failed"));

    let tools = fixture.tools();
    let [read_start, read, verify_start, failed] = tools.as_slice() else {
        panic!("expected exactly two tool calls with start and terminal records");
    };
    assert_eq!(read_start.status, "started");
    assert_eq!(read_start.tool_call_id, read.tool_call_id);
    assert_eq!(read.tool_id, "read_file");
    assert_eq!(read.status, "completed");
    assert_eq!(verify_start.status, "started");
    assert_eq!(verify_start.tool_call_id, failed.tool_call_id);
    assert_eq!(failed.tool_id, "file_write_verification");
    assert_eq!(failed.status, "failed");
    let events = fixture.events().read_all().unwrap();
    assert!(events
        .iter()
        .any(|event| event.event_type == "tool_call_failed"
            && event.payload["tool_call_id"] == failed.tool_call_id));
    assert!(!events
        .iter()
        .any(|event| event.event_type == "model_action_verified"));
    fixture.assert_projection(LoopStatus::Failed, &[("step-1", LoopStepStatus::Failed)]);
    assert_private_sum_run(&fixture, &format!("{result:?}"), 1);
}

fn sum_proposal(path: &str) -> Value {
    let (expected, replacement) = match path {
        SUM_TARGET => (
            "i64::from(values[0])",
            "values.iter().copied().map(i64::from).sum()",
        ),
        SUM_UNSELECTED_PATH => ("UNSELECTED_SCALE: i32 = 7", "UNSELECTED_SCALE: i32 = 8"),
        _ => unreachable!(),
    };
    json!({
        "decision":"complete_loop", "summary":"private-sum-proposal", "action":{
            "schema_version":1, "action_id":"fix-sum", "tool_id":"propose_source_patch",
            "parameters":{"path":path, "expected":expected, "replacement":replacement},
            "path_scope":{"root":"/workspace", "allowed_paths":[path]},
            "verification":{"verifier_tool_id":"preview_source","parameters":{"path":path}}
        }
    })
}

fn assert_private_sum_run(fixture: &Fixture, debug: &str, reads: usize) {
    for (path, source) in [
        (SUM_TARGET, SUM_SOURCE),
        (SUM_UNSELECTED_PATH, SUM_UNSELECTED_SOURCE),
        ("src/excluded.rs", SUM_EXCLUDED_SOURCE),
    ] {
        assert_eq!(
            fs::read(fixture.workspace.join(path)).unwrap(),
            source.as_bytes()
        );
    }
    fixture.assert_unchanged();
    assert_private_sum_audit(fixture, debug, reads);
}

fn assert_private_sum_audit(fixture: &Fixture, debug: &str, reads: usize) {
    let events = fixture.events().read_all().unwrap();
    let tools: Vec<_> = events
        .iter()
        .filter(|event| event.event_type == "tool_call_requested")
        .map(|event| event.payload["tool_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        tools,
        ["read_file", "file_write_verification"].repeat(reads)
    );

    let check = |text: &str| {
        for marker in [
            "private-sum-proposal",
            "pub fn sum",
            "values[0]",
            "values.iter().copied()",
            "UNSELECTED_SCALE",
            "EXCLUDED_MARKER",
        ] {
            assert!(!text.contains(marker), "private proposal or source leaked");
        }
    };
    check(debug);
    for entry in fs::read_dir(fixture.directory.path()).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|ext| ext == "jsonl") {
            check(&fs::read_to_string(path).unwrap());
        }
    }
}

#[test]
fn source_proposal_prepare_enforces_iteration_scope_size_and_provider_limits() {
    let fixture = Fixture::new();
    let provider = "openai-compatible";
    let config = fixture.config(provider, Some(100));
    fs::create_dir(fixture.workspace.join("src")).unwrap();
    let paths: Vec<_> = (0..9).map(|i| format!("src/part{i}.rs")).collect();
    for path in &paths {
        fs::write(fixture.workspace.join(path), SUM_SOURCE).unwrap();
    }
    let prepare = |iterations, files: &[String], share: &str| {
        let mut run = fixture.run(iterations);
        run.allowed_paths = files.to_vec();
        let hashes = files
            .iter()
            .map(|path| source_digest(&fs::read_to_string(fixture.workspace.join(path)).unwrap()))
            .collect();
        ForegroundProviderRun::prepare_source_proposal(&config, request(), run, share, hashes)
    };
    let allowed = &paths[..8];
    assert!(prepare(2, allowed, provider).is_ok());
    fs::write(fixture.workspace.join("outside.rs"), SUM_SOURCE).unwrap();
    let mut outside = allowed.to_vec();
    outside[7] = "outside.rs".into();
    for (case, result) in [
        ("one iteration", prepare(1, allowed, provider)),
        ("nine files", prepare(2, &paths, provider)),
        ("outside src", prepare(2, &outside, provider)),
        ("no authorization", prepare(2, allowed, "")),
        ("different provider", prepare(2, allowed, "anthropic")),
    ] {
        assert!(
            matches!(result, Err(ProviderRunError::InvalidRequest)),
            "{case}"
        );
    }

    // Keep each file small and recompute its digest after changing the total.
    let block = "//x\n".repeat(1024);
    for path in allowed {
        fs::write(fixture.workspace.join(path), &block).unwrap();
    }
    assert!(prepare(2, allowed, provider).is_ok());
    fs::write(fixture.workspace.join(&allowed[7]), block + "\n").unwrap();
    assert!(matches!(
        prepare(2, allowed, provider),
        Err(ProviderRunError::InvalidRequest)
    ));
    assert!(!fixture.events_path().exists());
}

#[test]
fn source_proposal_request_human_stops_once_with_or_without_verified_read() {
    for provider in ["openai-compatible", "anthropic"] {
        for reads in [0, 1] {
            let fixture = Fixture::new();
            let (prepared, mut script) = prepare_sum_source(&fixture, provider, 3, true);
            script.responses.truncate(reads);
            script.responses.push(decision("request_human"));
            let outcome = execute_prepared(&fixture, provider, &script, prepared).unwrap();
            assert_eq!(outcome.source_proposal_decision(), None);
            assert_eq!(outcome.loop_status, LoopStatus::Running);
            assert_eq!(
                outcome.outcome.stop_reason,
                ResolvedModelLoopStopReason::RequestHuman
            );
            let count = reads + 1;
            assert_eq!(script.calls.get(), count);
            assert_eq!(outcome.budget().model_calls_used, count as u32);
            assert_eq!(outcome.budget().tool_calls_used, (2 * reads) as u32);
            let budget = outcome.reported_token_budget().unwrap();
            assert_eq!(budget.records().len(), count);
            assert_eq!(budget.known_total_tokens(), 5 * count as u64);

            let calls = fixture.calls().read_all().unwrap();
            assert_eq!(calls.len(), count);
            assert!(fixture.calls().read_failures().unwrap().is_empty());
            for call in &calls {
                assert!(call.error_class.is_none());
                assert_eq!((call.input_tokens, call.output_tokens), (Some(3), Some(2)));
            }
            if reads == 1 {
                assert_eq!(calls[0].verification_status, "passed");
            }
            let events = fixture.events().read_all().unwrap();
            let mut notices = events
                .iter()
                .filter(|event| event.event_type == "human_intervention_required");
            let notice = notices.next().expect("missing handoff");
            assert!(notices.next().is_none());
            assert_eq!(notice.payload["model_call_id"], calls[reads].model_call_id);
            let steps = [
                ("step-1", LoopStepStatus::Completed),
                ("step-1:loop:2", LoopStepStatus::Completed),
            ];
            fixture.assert_projection(LoopStatus::Running, &steps[..count]);
            assert_private_sum_run(&fixture, &format!("{outcome:?}"), reads);
        }
    }
}

#[test]
fn source_proposal_rejects_request_human_with_proposal_action() {
    for provider in ["openai-compatible", "anthropic"] {
        let fixture = Fixture::new();
        let (prepared, mut script) = prepare_sum_source(&fixture, provider, 3, true);
        script.responses[1] = sum_proposal(SUM_TARGET);
        script.responses[1]["decision"] = json!("request_human");
        let result = execute_prepared(&fixture, provider, &script, prepared);
        assert!(result.is_err());
        assert_eq!(script.calls.get(), 2);
        let calls = fixture.calls().read_all().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].verification_status, "passed");
        assert_eq!(
            (calls[0].input_tokens, calls[0].output_tokens),
            (Some(3), Some(2))
        );
        let failures = fixture.calls().read_failures().unwrap();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].input_tokens, Some(3));
        assert_eq!(failures[0].output_tokens, Some(2));
        let events = fixture.events().read_all().unwrap();
        assert!(!events.iter().any(|event| matches!(
            event.event_type.as_str(),
            "human_intervention_required" | "loop_completed"
        )));
        fixture.assert_projection(
            LoopStatus::Failed,
            &[
                ("step-1", LoopStepStatus::Completed),
                ("step-1:loop:2", LoopStepStatus::Failed),
            ],
        );
        assert_private_sum_run(&fixture, &format!("{result:?}"), 1);
    }
}

#[test]
fn source_proposal_returns_only_the_private_decision_after_verified_read_on_both_protocols() {
    for provider in ["openai-compatible", "anthropic"] {
        let fixture = Fixture::new();
        let (prepared, mut script) = prepare_sum_source(&fixture, provider, 3, true);
        script.responses[1] = sum_proposal(SUM_TARGET);
        let raw = script.responses[1].to_string();
        let outcome = execute_prepared(&fixture, provider, &script, prepared).unwrap();
        assert_eq!(outcome.loop_status, LoopStatus::Completed);
        assert_eq!(outcome.source_proposal_decision(), Some(raw.as_str()));
        assert_eq!(outcome.budget().model_calls_used, 2);
        assert_eq!(outcome.budget().tool_calls_used, 2);
        let completed = StateStore::rebuild(&fixture.events().read_all().unwrap()).unwrap();
        let completed_task = completed.task_run("task").unwrap();
        assert_eq!(completed_task.status, TaskRunStatus::Succeeded);
        assert_eq!(completed_task.attempts[0].status, AttemptStatus::Succeeded);
        let budget = outcome.reported_token_budget().unwrap();
        assert_eq!(budget.known_total_tokens(), 10);
        assert_eq!(script.calls.get(), 2);
        let wires = script.wires.borrow();
        assert!(!wires[0].contains("values[0]"));
        assert!(wires[1].contains("values[0]"));
        assert!(wires.iter().all(|wire| !wire.contains("UNSELECTED_SCALE")));
        assert!(wires.iter().all(|wire| !wire.contains("EXCLUDED_MARKER")));
        let calls = fixture.calls().read_all().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].verification_status, "passed");
        assert_eq!((calls[0].tool_call_count, calls[1].tool_call_count), (2, 0));
        fixture.assert_projection(
            LoopStatus::Completed,
            &[
                ("step-1", LoopStepStatus::Completed),
                ("step-1:loop:2", LoopStepStatus::Completed),
            ],
        );
        assert_private_sum_run(&fixture, &format!("{outcome:?}"), 1);
    }
}

#[test]
fn source_proposal_task_handoff_leaves_root_running_with_waiting_human_attempt() {
    for provider in ["openai-compatible", "anthropic"] {
        let fixture = Fixture::new();
        let (prepared, mut script) = prepare_sum_source(&fixture, provider, 3, true);
        script.responses[1] = sum_proposal(SUM_TARGET);
        let raw = script.responses[1].to_string();
        let prepared = prepared.with_task_handoff().unwrap();
        let outcome = execute_prepared(&fixture, provider, &script, prepared).unwrap();
        assert_eq!(outcome.loop_status, LoopStatus::Completed, "{provider}");
        assert_eq!(
            outcome.source_proposal_decision(),
            Some(raw.as_str()),
            "{provider}"
        );
        assert_eq!(outcome.budget().model_calls_used, 2, "{provider}");
        assert_eq!(outcome.budget().tool_calls_used, 2, "{provider}");
        assert_eq!(outcome.budget().max_attempts, 3, "{provider}");
        assert_eq!(outcome.budget().max_model_calls, 4, "{provider}");
        assert_eq!(outcome.budget().max_steps, 5, "{provider}");
        assert_eq!(outcome.budget().max_tool_calls, 7, "{provider}");
        let events = fixture.events().read_all().unwrap();
        assert!(events
            .iter()
            .any(|event| event.event_type == "loop_completed"));
        assert!(!events
            .iter()
            .any(|event| event.event_type == "task_run_succeeded"));
        assert!(!events
            .iter()
            .any(|event| event.event_type == "task_run_waiting"));
        let position = |kind: &str| {
            events
                .iter()
                .position(|event| event.event_type == kind)
                .unwrap()
        };
        assert_eq!(
            events
                .iter()
                .filter(|event| event.event_type == "attempt_finished")
                .count(),
            1
        );
        assert!(position("loop_completed") < position("attempt_finished"));
        for (index, event) in events.iter().enumerate() {
            if event.event_type == "task_run_model_settled" {
                assert!(index < position("attempt_finished"));
            }
        }
        let state = StateStore::rebuild(&events).unwrap();
        let run = state.task_run("task").unwrap();
        assert_eq!(run.status, TaskRunStatus::Running);
        assert_eq!(run.finished_at, None);
        assert_eq!(run.current_attempt_id.as_deref(), Some("loop:attempt:1"));
        assert_eq!(run.attempts.len(), 1);
        let attempt = run.attempt("loop:attempt:1").unwrap();
        assert_eq!(attempt.status, AttemptStatus::WaitingHuman);
        assert_eq!(attempt.verification_status, "not_run");
        assert!(attempt.finished_at.is_some());
        let workspace_ref = run.workspace_ref.as_deref().expect("workspace ref");
        assert_eq!(workspace_ref, workspace_root(&fixture.workspace));
        assert_eq!(
            state.loop_run("loop").unwrap().status,
            LoopStatus::Completed
        );
        let query = ExecutionQuery::from_events(&events).unwrap();
        assert_eq!(query.list().len(), 1);
        let snapshot = query.surface_snapshot("loop").unwrap();
        assert_eq!(snapshot.execution.status, LoopStatus::Completed);
        assert_eq!(snapshot.execution.task_run_id, "task");
    }
}

#[test]
fn source_proposal_allows_digest_bound_fixed_search_then_same_file_read_on_both_protocols() {
    let version = source_digest(SUM_SOURCE);
    let query = "i64::from(values[0])";
    for provider in ["openai-compatible", "anthropic"] {
        let fixture = Fixture::new();
        let (prepared, mut script) = prepare_sum_source(&fixture, provider, 3, true);
        script.responses = vec![
            source_search(&fixture, SUM_TARGET, query, &version),
            source_read(&fixture, SUM_TARGET, &version),
            sum_proposal(SUM_TARGET),
        ];
        let raw_proposal = script.responses[2].to_string();

        let outcome = execute_prepared(&fixture, provider, &script, prepared).unwrap();

        assert_eq!(outcome.loop_status, LoopStatus::Completed, "{provider}");
        assert_eq!(
            outcome.source_proposal_decision(),
            Some(raw_proposal.as_str()),
            "{provider}"
        );
        assert_eq!(outcome.budget().model_calls_used, 3, "{provider}");
        assert_eq!(outcome.budget().tool_calls_used, 4, "{provider}");
        assert_eq!(script.calls.get(), 3, "{provider}");

        let calls = fixture.calls().read_all().unwrap();
        assert_eq!(calls.len(), 3, "{provider}");
        assert_eq!(
            calls
                .iter()
                .map(|call| call.tool_call_count)
                .collect::<Vec<_>>(),
            [2, 2, 0],
            "{provider}"
        );
        let requested_tools = fixture
            .events()
            .read_all()
            .unwrap()
            .into_iter()
            .filter(|event| event.event_type == "tool_call_requested")
            .map(|event| event.payload["tool_id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(
            requested_tools,
            [
                "rg_fixed",
                "file_write_verification",
                "read_file",
                "file_write_verification"
            ],
            "{provider}"
        );

        let wires = script.wires.borrow();
        assert_eq!(wires.len(), 3, "{provider}");
        assert!(!wires[0].contains("pub fn sum(values:"), "{provider}");
        assert!(!wires[1].contains("pub fn sum(values:"), "{provider}");
        assert!(wires[2].contains("pub fn sum(values:"), "{provider}");
        assert!(wires.iter().all(|wire| !wire.contains("UNSELECTED_SCALE")));
        let after_search = provider_user_payload(&wires[1]);
        let search_observation: Value =
            serde_json::from_str(after_search["observation"].as_str().unwrap()).unwrap();
        assert_eq!(search_observation["tool_id"], "rg_fixed", "{provider}");
        assert_eq!(
            search_observation["action_output"]["result"]["path"], SUM_TARGET,
            "{provider}"
        );
        assert_eq!(
            search_observation["action_output"]["result"]["matches"],
            json!([{"line":2, "text":"    i64::from(values[0])", "line_truncated":false}]),
            "{provider}"
        );
        assert_eq!(
            search_observation["verification_output"]["result"]["verified"], true,
            "{provider}"
        );
        assert_eq!(
            search_observation["verification_output"]["result"]["path"], SUM_TARGET,
            "{provider}"
        );
        assert_eq!(
            search_observation["verification_output"]["result"]["expected_sha256"], version,
            "{provider}"
        );

        let after_read = provider_user_payload(&wires[2]);
        let read_observation: Value =
            serde_json::from_str(after_read["observation"].as_str().unwrap()).unwrap();
        assert_eq!(read_observation["tool_id"], "read_file", "{provider}");
        assert_eq!(
            read_observation["action_output"]["result"]["path"], SUM_TARGET,
            "{provider}"
        );
        assert_eq!(
            read_observation["action_output"]["result"]["content"], SUM_SOURCE,
            "{provider}"
        );
        drop(wires);

        assert_source_markers_absent(&fixture, &script, &["EXCLUDED_MARKER", "UNSELECTED_SCALE"]);
        assert_sum_source_files_unchanged(&fixture);
    }
}

#[test]
fn source_proposal_fixed_search_rejects_unapproved_scope_digest_and_invalid_queries() {
    let version = source_digest(SUM_SOURCE);
    for provider in ["openai-compatible", "anthropic"] {
        for case in [
            "unapproved path",
            "scope includes another authorized path",
            "search digest is not authorized",
            "verification digest mismatch",
            "empty query",
            "control-character query",
            "non-string query",
            "overlong query",
            "extra search parameter",
        ] {
            let fixture = Fixture::new();
            let (prepared, mut script) = prepare_sum_source(&fixture, provider, 3, true);
            let mut search = match case {
                "unapproved path" => source_search(
                    &fixture,
                    "src/excluded.rs",
                    "pub const",
                    &source_digest(SUM_EXCLUDED_SOURCE),
                ),
                _ => source_search(&fixture, SUM_TARGET, "i64::from(values[0])", &version),
            };
            match case {
                "scope includes another authorized path" => {
                    search["action"]["path_scope"]["allowed_paths"] =
                        json!([SUM_TARGET, SUM_UNSELECTED_PATH]);
                }
                "search digest is not authorized" => {
                    let wrong = source_digest("different source bytes\n");
                    search["action"]["parameters"]["expected_sha256"] = json!(wrong);
                    search["action"]["verification"]["parameters"]["expected_sha256"] =
                        json!(wrong);
                }
                "verification digest mismatch" => {
                    search["action"]["verification"]["parameters"]["expected_sha256"] =
                        json!(source_digest("different source bytes\n"));
                }
                "empty query" => search["action"]["parameters"]["query"] = json!(""),
                "control-character query" => {
                    search["action"]["parameters"]["query"] = json!("line\nbreak");
                }
                "non-string query" => search["action"]["parameters"]["query"] = json!(7),
                "overlong query" => {
                    search["action"]["parameters"]["query"] = json!("x".repeat(257));
                }
                "extra search parameter" => {
                    search["action"]["parameters"]["regex"] = json!(true);
                }
                "unapproved path" => {}
                _ => unreachable!(),
            }
            script.responses = vec![search, decision("complete_loop")];

            let result = execute_prepared(&fixture, provider, &script, prepared);

            assert!(result.is_err(), "{provider}: {case}");
            assert_eq!(script.calls.get(), 1, "{provider}: {case}");
            assert!(fixture.tools().is_empty(), "{provider}: {case}");
            assert!(
                fixture.calls().read_all().unwrap().is_empty(),
                "{provider}: {case}"
            );
            assert_eq!(
                fixture.calls().read_failures().unwrap().len(),
                1,
                "{provider}: {case}"
            );
            fixture.assert_failed();
            assert_source_markers_absent(&fixture, &script, &["EXCLUDED_MARKER"]);
            assert_sum_source_files_unchanged(&fixture);
        }
    }
}

#[test]
fn source_proposal_requires_the_immediate_next_turn_to_read_the_searched_file() {
    let version = source_digest(SUM_SOURCE);
    for provider in ["openai-compatible", "anthropic"] {
        for case in ["proposal without read", "read a different file"] {
            let fixture = Fixture::new();
            let (prepared, mut script) = prepare_sum_source(&fixture, provider, 3, true);
            let search = source_search(&fixture, SUM_TARGET, "i64::from(values[0])", &version);
            script.responses = if case == "proposal without read" {
                vec![search, sum_proposal(SUM_TARGET)]
            } else {
                vec![
                    search,
                    source_read(
                        &fixture,
                        SUM_UNSELECTED_PATH,
                        &source_digest(SUM_UNSELECTED_SOURCE),
                    ),
                    sum_proposal(SUM_TARGET),
                ]
            };

            let result = execute_prepared(&fixture, provider, &script, prepared);

            let expected_calls = if case == "proposal without read" {
                2
            } else {
                3
            };
            assert!(result.is_err(), "{provider}: {case}");
            assert_eq!(script.calls.get(), expected_calls, "{provider}: {case}");
            assert!(
                fixture
                    .events()
                    .read_all()
                    .unwrap()
                    .iter()
                    .any(|event| event.event_type == "loop_failed"),
                "{provider}: {case}"
            );
            assert!(
                !fixture
                    .events()
                    .read_all()
                    .unwrap()
                    .iter()
                    .any(|event| event.event_type == "loop_completed"),
                "{provider}: {case}"
            );
            assert_source_markers_absent(&fixture, &script, &["EXCLUDED_MARKER"]);
            assert_sum_source_files_unchanged(&fixture);
        }
    }
}

#[test]
fn source_proposal_rejects_unbound_decisions_and_preserves_billed_usage() {
    for provider in ["openai-compatible", "anthropic"] {
        for (case, reads) in [
            ("no read", 0),
            ("different file", 1),
            ("earlier read", 2),
            ("readonly mode", 1),
            ("completion only", 1),
            ("physical root", 1),
        ] {
            let fixture = Fixture::new();
            let (prepared, mut script) =
                prepare_sum_source(&fixture, provider, 4, case != "readonly mode");
            script.responses.truncate(reads.min(1));
            if reads == 2 {
                script.responses.push(source_read(
                    &fixture,
                    SUM_UNSELECTED_PATH,
                    &source_digest(SUM_UNSELECTED_SOURCE),
                ));
            }
            let mut proposal = match case {
                "different file" => sum_proposal(SUM_UNSELECTED_PATH),
                "completion only" => decision("complete_loop"),
                _ => sum_proposal(SUM_TARGET),
            };
            if case == "physical root" {
                proposal["action"]["path_scope"]["root"] = json!(fixture.workspace);
            }
            script.responses.push(proposal);
            let result = execute_prepared(&fixture, provider, &script, prepared);
            assert!(result.is_err(), "{provider}: {case}");
            assert_eq!(script.calls.get(), reads + 1, "{provider}: {case}");
            let calls = fixture.calls().read_all().unwrap();
            assert_eq!(calls.len(), reads, "{provider}: {case}");
            for call in calls {
                assert_eq!(call.verification_status, "passed");
                assert_eq!((call.input_tokens, call.output_tokens), (Some(3), Some(2)));
            }
            let failures = fixture.calls().read_failures().unwrap();
            assert_eq!(failures.len(), 1, "{provider}: {case}");
            assert_eq!(failures[0].input_tokens, Some(3));
            assert_eq!(failures[0].output_tokens, Some(2));
            fixture.assert_failed();
            assert!(!fixture
                .events()
                .read_all()
                .unwrap()
                .iter()
                .any(|event| event.event_type == "loop_completed"));
            assert_private_sum_run(&fixture, &format!("{result:?}"), reads);
        }
    }
}

fn assert_stale_proposal_withheld_after_completion(path: &str) {
    const CHANGED: &[u8] = b"// changed after loop_completed\n";
    struct ChangeAfterCompletion(PathBuf);

    impl ProgressSink for ChangeAfterCompletion {
        fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
            if event.subject == ProgressSubject::Loop && event.status == ProgressStatus::Completed {
                fs::write(&self.0, CHANGED).unwrap();
            }
            Ok(())
        }
    }

    for provider in ["openai-compatible", "anthropic"] {
        let fixture = Fixture::new();
        let (prepared, mut script) = prepare_sum_source(&fixture, provider, 3, true);
        script.responses[1] = sum_proposal(SUM_TARGET);
        let sink = ChangeAfterCompletion(fixture.workspace.join(path));
        let result = if provider == "anthropic" {
            prepared.run_with_anthropic_transport(&script, fixture.events(), fixture.calls(), sink)
        } else {
            prepared.run_with_transport(&script, fixture.events(), fixture.calls(), sink)
        };
        assert_eq!(fs::read(fixture.workspace.join(path)).unwrap(), CHANGED);
        assert_eq!(script.calls.get(), 2);
        let calls = fixture.calls().read_all().unwrap();
        assert_eq!(calls.len(), 2);
        assert!(fixture.calls().read_failures().unwrap().is_empty());
        assert_eq!(calls[0].verification_status, "passed");
        assert_eq!((calls[0].tool_call_count, calls[1].tool_call_count), (2, 0));
        for call in calls {
            assert!(call.error_class.is_none());
            assert_eq!((call.input_tokens, call.output_tokens), (Some(3), Some(2)));
        }

        // The controller already committed completion before notifying the sink.
        let events = fixture.events().read_all().unwrap();
        let terminals: Vec<_> = events
            .iter()
            .map(|event| event.event_type.as_str())
            .filter(|kind| matches!(*kind, "loop_completed" | "loop_failed" | "loop_cancelled"))
            .collect();
        assert_eq!(terminals, ["loop_completed"]);
        fixture.assert_projection(
            LoopStatus::Completed,
            &[
                ("step-1", LoopStepStatus::Completed),
                ("step-1:loop:2", LoopStepStatus::Completed),
            ],
        );
        assert_private_sum_audit(&fixture, &format!("{result:?}"), 1);
        if let Ok(outcome) = &result {
            assert!(outcome.source_proposal_decision().is_none());
            panic!("{provider}: stale scope accepted for {path}");
        }
    }
}

#[test]
fn private_staging_failure_keeps_usage_and_changed_pending_blocks_completion() {
    use std::os::unix::fs::PermissionsExt;
    use steerbox::recovery_input::proposal::ProposalDestination;

    struct Interfere(PathBuf, bool);
    impl ProgressSink for Interfere {
        fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
            if event.subject == ProgressSubject::Model
                && event.status == ProgressStatus::Completed
                && (!self.1 || self.0.exists())
            {
                fs::write(&self.0, b"other").unwrap();
            }
            Ok(())
        }
    }

    for after_stage in [false, true] {
        let fixture = Fixture::new();
        let (prepared, mut script) = prepare_sum_source(&fixture, "openai-compatible", 2, true);
        script.responses[1] = sum_proposal(SUM_TARGET);
        let out = tempfile::tempdir().unwrap();
        fs::set_permissions(out.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let pending = out.path().join(".proposal.pending");
        let destination =
            ProposalDestination::prepare(out.path(), &fixture.workspace, fixture.directory.path())
                .unwrap();
        let result = prepared
            .with_proposal_destination(Arc::new(destination))
            .unwrap()
            .run_with_transport(
                &script,
                fixture.events(),
                fixture.calls(),
                Interfere(pending.clone(), after_stage),
            );
        assert!(result.is_err());
        assert_eq!(script.calls.get(), 2);
        assert_eq!(fs::read(pending).unwrap(), b"other");
        assert!(!out.path().join("proposal.json").exists());
        let calls = fixture.calls().read_all().unwrap();
        let failures = fixture.calls().read_failures().unwrap();
        assert_eq!(calls.len() + failures.len(), 2);
        if after_stage {
            assert_eq!(calls.len(), 2);
            assert_eq!(calls[1].reported_total_tokens, Some(5));
        } else {
            assert_eq!(failures.len(), 1);
            let failure = &failures[0];
            assert_eq!(failure.failure_stage, "local_delivery");
            assert_eq!(failure.failure_class, "proposal_staging_failed");
            assert_eq!(
                (failure.input_tokens, failure.output_tokens),
                (Some(3), Some(2))
            );
            assert_eq!(failure.reported_total_tokens, Some(5));
        }
        let events = fixture.events().read_all().unwrap();
        assert!(!events.iter().any(|e| e.event_type == "loop_completed"));
        assert_eq!(
            events
                .iter()
                .filter(|e| e.event_type == "loop_failed")
                .count(),
            1
        );
        assert_private_sum_run(&fixture, &format!("{result:?}"), 1);
    }
}

#[test]
fn killed_at_completion_keeps_private_proposal_without_claiming_delivery() {
    use std::os::unix::{fs::MetadataExt, fs::PermissionsExt, process::ExitStatusExt};
    use std::rc::Rc;
    use steerbox::recovery_input::proposal::ProposalDestination;

    const CHILD: &str = "STEERBOX_PROPOSAL_KILL_CHILD";
    struct KillAtCompletion {
        subject: ProgressSubject,
        remaining: usize,
        script: Rc<Script>,
    }
    impl ProgressSink for KillAtCompletion {
        fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
            if event.subject == self.subject && event.status == ProgressStatus::Completed {
                self.remaining -= 1;
                if self.remaining == 0 {
                    assert_eq!(self.script.calls.get(), 2);
                    // SAFETY: terminate only this isolated test process.
                    unsafe { libc::raise(libc::SIGKILL) };
                }
            }
            Ok(())
        }
    }

    if let Ok(point) = std::env::var(CHILD) {
        let (subject, remaining) = match point.as_str() {
            "model" => (ProgressSubject::Model, 2),
            "step" => (ProgressSubject::Step, 2),
            "loop" => (ProgressSubject::Loop, 1),
            _ => panic!("unexpected completion point"),
        };
        let root = std::env::current_dir().unwrap();
        let mut fixture = Fixture::new();
        let workspace = root.join("workspace");
        fs::rename(&fixture.workspace, &workspace).unwrap();
        fixture.workspace = workspace;
        let (prepared, mut script) = prepare_sum_source(&fixture, "openai-compatible", 2, true);
        script.responses[1] = sum_proposal(SUM_TARGET);
        let script = Rc::new(script);
        let data = PathBuf::from(std::env::var_os("STEERBOX_PROPOSAL_KILL_DATA").unwrap());
        let destination =
            ProposalDestination::prepare(&root.join("out"), &fixture.workspace, &data)
                .unwrap()
                .with_authorization_reference(&source_digest("synthetic-scope"));
        let _ = prepared
            .with_proposal_destination(Arc::new(destination))
            .unwrap()
            .run_with_transport(
                script.as_ref(),
                EventLog::open(data.join("events.jsonl")).unwrap(),
                ModelCallStore::open(data.join("calls.jsonl")).unwrap(),
                KillAtCompletion {
                    subject,
                    remaining,
                    script: Rc::clone(&script),
                },
            );
        panic!("expected termination in completion notification");
    }

    for (point, last_event, completed_steps, completed_loops) in [
        ("model", "model_call_completed", 1, 0),
        ("step", "step_completed", 2, 0),
        ("loop", "loop_completed", 2, 1),
    ] {
        let root = tempfile::tempdir().unwrap();
        let out = root.path().join("out");
        let fixture = Fixture {
            directory: tempfile::tempdir_in(root.path()).unwrap(),
            workspace: root.path().join("workspace"),
        };
        let data = fixture.directory.path();
        fs::create_dir(&out).unwrap();
        fs::set_permissions(&out, fs::Permissions::from_mode(0o700)).unwrap();
        let child = Command::new(std::env::current_exe().unwrap())
            .current_dir(root.path())
            .env_clear()
            .env(CHILD, point)
            .env("STEERBOX_PROPOSAL_KILL_DATA", data)
            .env("TMPDIR", root.path())
            .args([
                "--exact",
                "killed_at_completion_keeps_private_proposal_without_claiming_delivery",
            ])
            .output()
            .unwrap();
        assert_eq!(
            child.status.signal(),
            Some(libc::SIGKILL),
            "{point}: {child:?}"
        );

        let events = fixture.events().read_all().unwrap();
        assert_eq!(events.last().unwrap().event_type, last_event, "{point}");
        let count = |kind: &str| events.iter().filter(|e| e.event_type == kind).count();
        assert_eq!(count("model_call_started"), 2);
        assert_eq!(count("model_call_completed"), 2);
        assert_eq!(count("step_completed"), completed_steps);
        assert_eq!(count("loop_completed"), completed_loops);
        // Even the loop callback precedes the runner's final stop audit.
        assert_eq!(count("resolved_loop_stopped"), 0);
        assert_eq!(count("loop_stop_condition"), 0);
        let state = StateStore::rebuild(&events).unwrap();
        let step = state.step("loop", "step-1:loop:2").unwrap();
        assert_eq!(
            state.step("loop", "step-1").unwrap().status,
            LoopStepStatus::Completed
        );
        assert_eq!(
            step.status,
            if completed_steps == 2 {
                LoopStepStatus::Completed
            } else {
                LoopStepStatus::Running
            }
        );
        assert_eq!(
            state.loop_run("loop").unwrap().status,
            if completed_loops == 1 {
                LoopStatus::Completed
            } else {
                LoopStatus::Running
            }
        );

        let store = fixture.calls();
        let calls = store.read_all().unwrap();
        assert_eq!(calls.len(), 2);
        assert!(store.read_failures().unwrap().is_empty());
        assert_ne!(calls[0].model_call_id, calls[1].model_call_id);
        assert_eq!((calls[0].tool_call_count, calls[1].tool_call_count), (2, 0));
        let completed = events
            .iter()
            .filter(|e| e.event_type == "model_call_completed");
        for (call, event) in calls.iter().zip(completed) {
            assert_eq!(event.payload["model_call_id"], call.model_call_id);
            assert!(call.error_class.is_none());
            assert_eq!((call.input_tokens, call.output_tokens), (Some(3), Some(2)));
            assert_eq!(call.reported_total_tokens, Some(5));
        }

        assert_private_sum_run(&fixture, "", 1);
        assert_eq!(count("source_patch_authorized"), 0);
        assert_eq!(count("file_change_recorded"), 0);
        assert_eq!(count("policy_decision"), 2);
        for policy in events.iter().filter(|e| e.event_type == "policy_decision") {
            assert_eq!(policy.payload["side_effect_class"], "none");
        }
        let pending = out.join(".proposal.pending");
        let meta = fs::symlink_metadata(&pending).unwrap();
        assert!(meta.is_file());
        assert_eq!(meta.mode() & 0o7777, 0o600);
        assert_eq!(meta.nlink(), 1);
        assert_eq!(
            fs::read(&pending).unwrap(),
            sum_proposal(SUM_TARGET).to_string().as_bytes()
        );
        assert!(ProposalDestination::prepare(&out, &fixture.workspace, data).is_err());
        assert!(!out.join("proposal.json").exists(), "{point}");

        let original_log = fs::read(fixture.events_path()).unwrap();
        let compare = |task: &str, scope: Option<&str>, exit| {
            let mut command = Command::new(env!("CARGO_BIN_EXE_steerbox"));
            command
                .env_clear()
                .args(["recovery", "compare-proposal"])
                .arg(fixture.events_path())
                .args(["loop", task])
                .arg(&out);
            if let Some(scope) = scope {
                command.arg(source_digest(scope));
            }
            let output = command.output().unwrap();
            assert_eq!(output.status.code(), Some(exit), "{output:?}");
            if exit == 1 {
                assert!(output.stdout.is_empty());
                return Value::Null;
            }
            assert!(output.stderr.is_empty());
            let report: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(report["delivery_confirmed"], false);
            assert_eq!(report["resume_authorized"], false);
            assert_eq!(report["review_required"], exit == 2);
            assert_eq!(report["loop_completed"], completed_loops == 1);
            assert_private_sum_audit(&fixture, &report.to_string(), 1);
            report
        };
        let report = compare("task", Some("synthetic-scope"), 2);
        assert_eq!(report["state"], "pending_only");
        assert_eq!(report["content_match"], true);
        assert_eq!(report["scope_match"], true);
        assert!(!String::from_utf8_lossy(&original_log).contains(&source_digest("synthetic-scope")));
        assert!(!out.join("proposal.json").exists());
        compare("other-task", None, 1);
        if point == "loop" {
            let target = out.join("proposal.json");
            fs::hard_link(&pending, &target).unwrap();
            let report = compare("task", None, 2);
            assert_eq!(report["state"], "dual_name");
            assert_eq!(report["content_match"], true);
            assert!(report["scope_match"].is_null());
            assert_eq!(target.metadata().unwrap().nlink(), 2);
            fs::remove_file(&pending).unwrap();
            assert_eq!(
                compare("task", Some("synthetic-scope"), 0)["state"],
                "final_only"
            );
            assert_eq!(compare("task", Some("other"), 2)["scope_match"], false);
            for mismatch in ["model_call_id", "attempt_id", "missing_receipt"] {
                let mut changed = events.clone();
                let last = changed
                    .iter_mut()
                    .find(|e| e.payload.get("staged_proposal").is_some())
                    .unwrap();
                match mismatch {
                    "model_call_id" => {
                        last.payload["model_call_id"] = json!(calls[0].model_call_id)
                    }
                    "attempt_id" => last.attempt_id = Some("different-attempt".into()),
                    _ => {
                        last.payload
                            .as_object_mut()
                            .unwrap()
                            .remove("staged_proposal");
                    }
                }
                let altered_log = root.path().join("altered.jsonl");
                let mut encoded = Vec::new();
                for event in changed {
                    serde_json::to_writer(&mut encoded, &event).unwrap();
                    encoded.push(b'\n');
                }
                fs::write(&altered_log, encoded).unwrap();
                let comparison = steerbox::recovery_input::proposal::compare_proposal(
                    &altered_log,
                    "loop",
                    "task",
                    &out,
                    None,
                );
                if mismatch == "missing_receipt" {
                    let (report, review) = comparison.unwrap();
                    assert!(review && report["content_match"].is_null());
                } else {
                    assert!(comparison.is_err(), "{mismatch}");
                }
            }
            fs::write(&target, b"{}").unwrap();
            assert_eq!(compare("task", None, 2)["content_match"], false);
            assert_eq!(fs::read(target).unwrap(), b"{}");
        }
        assert_eq!(fs::read(fixture.events_path()).unwrap(), original_log);
    }
}

#[test]
fn source_proposal_rejects_selected_change_after_loop_completed() {
    assert_stale_proposal_withheld_after_completion(SUM_TARGET);
}

#[test]
fn source_proposal_rejects_unselected_change_after_loop_completed() {
    assert_stale_proposal_withheld_after_completion(SUM_UNSELECTED_PATH);
}

fn assert_final_source_change_rejected(path: &str, subject: ProgressSubject) {
    use steerbox::model_adapter::ModelAdapterError;

    const CHANGED_SOURCE: &[u8] = b"// changed during final completion\n";

    struct ChangeOnFinalCompletion {
        path: PathBuf,
        subject: ProgressSubject,
        completed: usize,
    }

    impl ProgressSink for ChangeOnFinalCompletion {
        fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
            if event.subject == self.subject && event.status == ProgressStatus::Completed {
                self.completed += 1;
                if self.completed == 2 {
                    fs::write(&self.path, CHANGED_SOURCE).unwrap();
                }
            }
            Ok(())
        }
    }

    let fixture = Fixture::new();
    let (prepared, script) = prepare_sum_source_readonly(&fixture, "openai-compatible", 3);
    let path = fixture.workspace.join(path);
    let result = prepared.run_with_transport(
        &script,
        fixture.events(),
        fixture.calls(),
        ChangeOnFinalCompletion {
            path: path.clone(),
            subject,
            completed: 0,
        },
    );
    assert_eq!(fs::read(&path).unwrap(), CHANGED_SOURCE);
    assert_eq!(script.calls.get(), 2);
    assert!(
        matches!(
            result,
            Err(ProviderRunError::Controller(
                LoopControllerError::ModelAdapter(ModelAdapterError::ResolvedBindingMismatch {
                    field: "source_files"
                })
            ))
        ),
        "{result:?}"
    );

    let events = fixture.events().read_all().unwrap();
    let terminals: Vec<_> = events
        .iter()
        .map(|event| event.event_type.as_str())
        .filter(|kind| matches!(*kind, "loop_failed" | "loop_completed" | "loop_cancelled"))
        .collect();
    assert_eq!(terminals, ["loop_failed"]);
    fixture.assert_projection(
        LoopStatus::Failed,
        &[
            ("step-1", LoopStepStatus::Completed),
            ("step-1:loop:2", LoopStepStatus::Completed),
        ],
    );

    let calls = fixture.calls().read_all().unwrap();
    assert_eq!(calls.len(), 2);
    assert_ne!(calls[0].model_call_id, calls[1].model_call_id);
    for call in calls {
        assert!(call.error_class.is_none());
        assert_eq!((call.input_tokens, call.output_tokens), (Some(3), Some(2)));
    }
}

#[test]
fn source_readonly_rejects_unselected_source_changed_during_final_model_completion() {
    assert_final_source_change_rejected(SUM_UNSELECTED_PATH, ProgressSubject::Model);
}

#[test]
fn source_readonly_rejects_selected_source_changed_during_final_model_completion() {
    assert_final_source_change_rejected(SUM_TARGET, ProgressSubject::Model);
}

#[test]
fn source_readonly_rejects_selected_source_changed_during_final_step_completion() {
    assert_final_source_change_rejected(SUM_TARGET, ProgressSubject::Step);
}

#[test]
fn bounded_resolved_loop_audits_budget_stop_without_an_extra_model_call() {
    for provider in ["openai-compatible", "anthropic"] {
        let fixture = Fixture::new();
        let script = Script::new(vec![action(&fixture.workspace)]);

        let result = execute(&fixture, provider, &script, 1, None);

        assert!(matches!(
            result,
            Err(ProviderRunError::Controller(
                LoopControllerError::BudgetExhausted(_)
            ))
        ));
        assert_eq!(script.calls.get(), 1);

        let events = fixture.events().read_all().unwrap();
        let stop_events = events
            .iter()
            .filter(|event| event.event_type == "loop_stop_condition")
            .collect::<Vec<_>>();
        assert_eq!(stop_events.len(), 1);
        assert_eq!(stop_events[0].payload["condition"], "budget_exhausted");
        assert_eq!(stop_events[0].payload["budget_kind"], "Steps");
        replay_task(&events, TaskRunStatus::Failed, 1, 2, None);
    }
}

#[test]
fn explicit_human_and_no_action_stops_do_not_spin_or_pretend_complete() {
    for provider in ["openai-compatible", "anthropic"] {
        for (name, reason) in [
            ("request_human", ResolvedModelLoopStopReason::RequestHuman),
            (
                "continue_observation",
                ResolvedModelLoopStopReason::ContinueObservationWithoutAction,
            ),
        ] {
            let fixture = Fixture::new();
            let script = Script::new(vec![decision(name)]);
            let outcome = execute(&fixture, provider, &script, 3, None).unwrap();
            assert_eq!(outcome.outcome.stop_reason, reason);
            assert_eq!(outcome.outcome.iterations, 1);
            assert_eq!(outcome.loop_status, LoopStatus::Running);
            assert_eq!(script.calls.get(), 1);
            assert!(fixture.tools().is_empty());
            let events = fixture.events().read_all().unwrap();
            let task = replay_task(&events, TaskRunStatus::Running, 1, 0, None);
            assert_eq!(&task.budget, outcome.budget());
            assert_eq!(
                task.reported_token_budget(),
                outcome.reported_token_budget()
            );
            fixture.assert_projection(
                LoopStatus::Running,
                &[("step-1", LoopStepStatus::Completed)],
            );
            fixture.assert_unchanged();
        }
    }
}

#[test]
fn invalid_action_and_verifier_matrix_preserves_response_evidence_without_tools() {
    for provider in ["openai-compatible", "anthropic"] {
        for case in 0..18 {
            let fixture = Fixture::new();
            let mut response = action(&fixture.workspace);
            match case {
                0 => response["action"]["tool_id"] = json!("read_file"),
                1 => response["action"]["tool_id"] = json!("git_diff"),
                2 => response["action"]["tool_id"] = json!("edit_markdown"),
                3 => response["action"]["tool_id"] = json!("bash"),
                4 => response["action"]["verification"]["verifier_tool_id"] = json!("read_file"),
                5 => response["action"]["verification"]["verifier_tool_id"] = json!("git_diff"),
                6 => response["action"]["path_scope"]["root"] = json!("/tmp"),
                7 => {
                    response["action"]["path_scope"]["allowed_paths"] =
                        json!(["README.md", "other.md"])
                }
                8 => response["action"]["parameters"] = json!({"scope":"workspace","extra":true}),
                9 => response["action"]["parameters"] = json!({"scope":"subtree"}),
                10 => {
                    response["action"]["verification"]["parameters"] =
                        json!({"path":"README.md","extra":true})
                }
                11 => response["action"]["verification"]["parameters"] = json!({"path":"other.md"}),
                12 => response["action"]["path_scope"]["allowed_paths"] = json!(["guide.markdown"]),
                13 => {
                    response["action"]["verification"] = json!({"verifier_tool_id":"git_status","parameters":{"scope":"workspace","path":"README.md"}})
                }
                14 => {
                    response["action"]["verification"]["parameters"] =
                        json!({"path":"../README.md"})
                }
                15 => response["action"]["tool_id"] = json!("rg_search"),
                16 => {
                    response["action"]["tool_id"] = json!("markdown_link_check");
                    response["action"]["parameters"] = json!({"path":"other.md"});
                }
                17 => response["decision"] = json!("request_human"),
                _ => unreachable!(),
            }
            let script = Script::new(vec![response, decision("complete_loop")]);
            assert!(
                execute(&fixture, provider, &script, 3, Some(100)).is_err(),
                "{provider} case {case}"
            );
            assert_eq!(script.calls.get(), 1, "{provider} case {case}");
            assert!(fixture.tools().is_empty());
            let failures = fixture.calls().read_failures().unwrap();
            assert_eq!(failures.len(), 1);
            assert_eq!(failures[0].input_tokens, Some(3));
            assert_eq!(failures[0].output_tokens, Some(2));
            fixture.assert_failed();
            fixture.assert_projection(LoopStatus::Failed, &[("step-1", LoopStepStatus::Failed)]);
            fixture.assert_unchanged();
        }
    }
}

#[test]
fn invalid_caller_authority_is_rejected_during_prepare() {
    for case in 0..15 {
        let fixture = Fixture::new();
        let mut run = fixture.run(2);
        match case {
            0 => run.workspace = "/".into(),
            1 => run.workspace = "relative".into(),
            2 => run.workspace = fixture.workspace.join("../workspace"),
            3 => run.allowed_paths.clear(),
            4 => run.allowed_paths.push("README.md".into()),
            5 => run.allowed_paths = vec!["../README.md".into()],
            6 => run.allowed_paths = vec!["missing.md".into()],
            7 => {
                fs::write(fixture.workspace.join("secret.txt"), "not authorized").unwrap();
                run.allowed_paths = vec!["secret.txt".into()];
            }
            8 => {
                run.allowed_paths = vec![fixture
                    .workspace
                    .join("README.md")
                    .to_string_lossy()
                    .into_owned()]
            }
            9 => run.max_iterations = 0,
            10 => run.max_iterations = 17,
            11 => run.allowed_paths = vec!["./README.md".into()],
            12 => {
                fs::write(fixture.workspace.join("bad\\path.md"), "not authorized").unwrap();
                run.allowed_paths = vec!["bad\\path.md".into()];
            }
            13 => {
                fs::write(fixture.workspace.join("bad\npath.md"), "not authorized").unwrap();
                run.allowed_paths = vec!["bad\npath.md".into()];
            }
            14 => {
                fs::create_dir(fixture.workspace.join("directory.md")).unwrap();
                run.allowed_paths = vec!["directory.md".into()];
            }
            _ => unreachable!(),
        }
        assert!(
            matches!(
                ForegroundProviderRun::prepare_readonly(
                    &fixture.config("openai-compatible", None),
                    request(),
                    run
                ),
                Err(ProviderRunError::InvalidRequest)
            ),
            "case {case}"
        );
    }
}

#[test]
fn zero_and_cumulative_reported_tokens_iteration_ceiling_and_repeat_guard_are_task_local() {
    for provider in ["openai-compatible", "anthropic"] {
        for (iterations, tokens, expected_sends, expected_tools) in [
            (3, Some(0), 0, 0),
            (3, Some(5), 1, 2),
            (1, None, 1, 2),
            (4, None, 2, 4),
        ] {
            let fixture = Fixture::new();
            let script = Script::new(vec![action(&fixture.workspace)]);
            let result = execute(&fixture, provider, &script, iterations, tokens);
            assert!(result.is_err(), "{provider} {iterations} {tokens:?}");
            assert_eq!(script.calls.get(), expected_sends);
            assert_eq!(
                fixture
                    .tools()
                    .iter()
                    .filter(|record| record.status == "completed")
                    .count(),
                expected_tools
            );
            assert_eq!(fixture.calls().read_all().unwrap().len(), expected_sends);
            fixture.assert_failed();
            let events = fixture.events().read_all().unwrap();
            replay_task(
                &events,
                TaskRunStatus::Failed,
                expected_sends,
                expected_tools,
                tokens,
            );
            fixture.assert_unchanged();
        }
    }
}

#[test]
fn verifier_semantic_failure_stops_before_second_send_and_records_failed_verification() {
    for provider in ["openai-compatible", "anthropic"] {
        for missing_links in [true, false] {
            let fixture = Fixture::new();
            let mut response = action(&fixture.workspace);
            if missing_links {
                fs::write(
                    fixture.workspace.join("README.md"),
                    "[Missing](absent.md)\n",
                )
                .unwrap();
            } else {
                fs::rename(
                    fixture.workspace.join(".git"),
                    fixture.directory.path().join("saved-git"),
                )
                .unwrap();
                response["action"]["tool_id"] = json!("markdown_link_check");
                response["action"]["parameters"] = json!({"path":"guide.markdown"});
                response["action"]["verification"] =
                    json!({"verifier_tool_id":"git_status","parameters":{"scope":"workspace"}});
            }
            let script = Script::new(vec![response, decision("complete_loop")]);
            let result = execute(&fixture, provider, &script, 2, None);
            assert!(
                result.is_err(),
                "{provider} missing={missing_links}: {result:?}"
            );
            assert_eq!(script.calls.get(), 1);
            let calls = fixture.calls().read_all().unwrap();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].verification_status, "failed");
            assert_eq!(calls[0].tool_call_count, 2);
            assert!(!fixture
                .events()
                .read_all()
                .unwrap()
                .iter()
                .any(|event| event.event_type == "model_action_verified"));
            fixture.assert_failed();
            let events = fixture.events().read_all().unwrap();
            replay_task(&events, TaskRunStatus::Failed, 1, 2, None);
            fixture.assert_projection(LoopStatus::Failed, &[("step-1", LoopStepStatus::Failed)]);
        }
    }
}

struct StopFailure;
impl ProgressSink for StopFailure {
    fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
        if event.subject == ProgressSubject::Loop
            && event.status == ProgressStatus::Progress
            && event
                .summary
                .as_deref()
                .is_some_and(|summary| summary.starts_with("bounded resolved loop stopped:"))
        {
            return Err(std::io::Error::other("synthetic stop sink failure"));
        }
        Ok(())
    }
}

#[test]
fn stop_progress_failure_propagates_and_closes_human_and_no_action_runs() {
    for name in ["request_human", "continue_observation"] {
        let fixture = Fixture::new();
        let script = Script::new(vec![decision(name)]);
        let result = fixture
            .prepared("openai-compatible", 3, None)
            .run_with_transport(&script, fixture.events(), fixture.calls(), StopFailure);
        assert!(
            matches!(
                result,
                Err(ProviderRunError::Controller(
                    LoopControllerError::ProgressReport(_)
                ))
            ),
            "{result:?}"
        );
        assert_eq!(script.calls.get(), 1);
        fixture.assert_failed();
    }
}

struct UnavailableResolver(Arc<AtomicUsize>);
impl CredentialResolver for UnavailableResolver {
    fn resolve(&self, _: &str) -> Result<ResolvedCredential, CredentialError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(CredentialError::Unavailable)
    }
}

#[test]
fn http_dispatch_checks_zero_tokens_history_and_paths_before_credential_resolution() {
    for provider in ["openai-compatible", "anthropic"] {
        for case in 0..5 {
            let fixture = Fixture::new();
            let resolutions = Arc::new(AtomicUsize::new(0));
            let limit = if case == 0 { Some(0) } else { None };
            if case == 1 {
                let script = Script::new(vec![decision("complete_loop")]);
                execute(&fixture, provider, &script, 2, None).unwrap();
            }
            let prepared = fixture.prepared(provider, 2, limit);
            let events = fixture.events();
            let calls = if case == 2 {
                ModelCallStore::open(fixture.workspace.join("forbidden-runtime.jsonl")).unwrap()
            } else {
                fixture.calls()
            };
            if case == 3 {
                fs::write(
                    fixture.directory.path().join("calls.jsonl"),
                    "not valid model history\n",
                )
                .unwrap();
            }
            let result = prepared.run_with_resolver(
                UnavailableResolver(resolutions.clone()),
                events,
                calls,
                StreamReporter::new(Vec::new()),
            );
            assert!(result.is_err(), "{provider} case {case}");
            assert_eq!(
                resolutions.load(Ordering::SeqCst),
                usize::from(case == 4),
                "{provider} case {case}"
            );
            fixture.assert_unchanged();
        }
    }
}

#[test]
fn wrong_protocol_and_duplicate_identity_reject_injected_transport_without_send() {
    for provider in ["openai-compatible", "anthropic"] {
        let fixture = Fixture::new();
        let script = Script::new(vec![decision("complete_loop")]);
        let prepared = fixture.prepared(provider, 2, None);
        let wrong_protocol = if provider == "anthropic" {
            prepared.run_with_transport(
                &script,
                fixture.events(),
                fixture.calls(),
                StreamReporter::new(Vec::new()),
            )
        } else {
            prepared.run_with_anthropic_transport(
                &script,
                fixture.events(),
                fixture.calls(),
                StreamReporter::new(Vec::new()),
            )
        };
        assert!(matches!(
            wrong_protocol,
            Err(ProviderRunError::UnsupportedProtocol)
        ));
        assert_eq!(script.calls.get(), 0);
        execute(&fixture, provider, &script, 2, None).unwrap();
        let before = fs::read(fixture.events_path()).unwrap();
        let duplicate = execute(&fixture, provider, &script, 2, None);
        assert!(matches!(
            duplicate,
            Err(ProviderRunError::DuplicateRunIdentity)
        ));
        assert_eq!(script.calls.get(), 1);
        assert_eq!(fs::read(fixture.events_path()).unwrap(), before);
    }
}

#[test]
fn all_runtime_stores_and_locks_reject_workspace_placement_and_aliases() {
    for case in 0..8 {
        let fixture = Fixture::new();
        let prepared = fixture.prepared("openai-compatible", 2, None);
        let script = Script::new(vec![decision("complete_loop")]);
        let mut events_path = fixture.events_path();
        let mut calls_path = fixture.directory.path().join("calls.jsonl");
        match case {
            0 => events_path = fixture.workspace.join("runtime.jsonl"),
            1 => calls_path = fixture.workspace.join("calls.jsonl"),
            2 => calls_path = events_path.clone(),
            3 => calls_path = fixture.directory.path().join("tool-calls.jsonl"),
            4 => calls_path = fixture.directory.path().join("tool-calls.jsonl.lock"),
            5 => events_path = fixture.directory.path().join("calls.failures.jsonl"),
            6 => events_path = fixture.directory.path().join("calls.jsonl.lock"),
            7 => events_path = fixture.directory.path().join("calls.failures.jsonl.lock"),
            _ => unreachable!(),
        }
        let events = EventLog::open(&events_path).unwrap();
        let calls = ModelCallStore::open(&calls_path).unwrap();
        let before = fs::read(&events_path).unwrap();
        let result =
            prepared.run_with_transport(&script, events, calls, StreamReporter::new(Vec::new()));
        assert!(
            matches!(result, Err(ProviderRunError::InvalidRequest)),
            "case {case}: {result:?}"
        );
        assert_eq!(script.calls.get(), 0);
        assert_eq!(fs::read(events_path).unwrap(), before);
        fixture.assert_unchanged();
    }
}

#[cfg(unix)]
#[test]
fn runtime_symlinks_hardlinks_directories_and_authorized_file_aliases_fail_preflight() {
    use std::os::unix::fs::symlink;
    for alias in [
        "events.jsonl",
        "calls.jsonl",
        "calls.failures.jsonl",
        "calls.jsonl.lock",
        "calls.failures.jsonl.lock",
        "tool-calls.jsonl",
        "tool-calls.jsonl.lock",
    ] {
        for mode in ["symlink", "hardlink"] {
            let fixture = Fixture::new();
            let prepared = fixture.prepared("openai-compatible", 2, None);
            let events = fixture.events();
            let calls = fixture.calls();
            let path = fixture.directory.path().join(alias);
            if path.exists() {
                fs::rename(&path, fixture.directory.path().join("saved-events.jsonl")).unwrap();
            }
            let target = fixture.workspace.join("README.md");
            if mode == "symlink" {
                symlink(&target, &path).unwrap();
            } else {
                fs::hard_link(&target, &path).unwrap();
            }
            let script = Script::new(vec![decision("complete_loop")]);
            let result = prepared.run_with_transport(
                &script,
                events,
                calls,
                StreamReporter::new(Vec::new()),
            );
            assert!(
                matches!(result, Err(ProviderRunError::InvalidRequest)),
                "{alias} {mode}: {result:?}"
            );
            assert_eq!(script.calls.get(), 0);
            fixture.assert_unchanged();
        }
    }
    for alias in [
        "calls.jsonl",
        "calls.failures.jsonl",
        "calls.jsonl.lock",
        "calls.failures.jsonl.lock",
        "tool-calls.jsonl",
        "tool-calls.jsonl.lock",
    ] {
        let fixture = Fixture::new();
        let prepared = fixture.prepared("openai-compatible", 2, None);
        fs::create_dir(fixture.directory.path().join(alias)).unwrap();
        let script = Script::new(vec![decision("complete_loop")]);
        let result = prepared.run_with_transport(
            &script,
            fixture.events(),
            fixture.calls(),
            StreamReporter::new(Vec::new()),
        );
        assert!(
            matches!(result, Err(ProviderRunError::InvalidRequest)),
            "directory {alias}: {result:?}"
        );
        assert_eq!(script.calls.get(), 0);
    }
}

#[cfg(unix)]
#[test]
fn symlink_hardlink_and_replaced_workspace_authority_are_rechecked_before_send_and_after_response()
{
    use std::os::unix::fs::symlink;
    for case in 0..6 {
        let fixture = Fixture::new();
        let prepared = fixture.prepared("openai-compatible", 2, None);
        let mut run = fixture.run(2);
        match case {
            0 => {
                symlink(
                    &fixture.workspace,
                    fixture.directory.path().join("workspace-alias"),
                )
                .unwrap();
                run.workspace = fixture.directory.path().join("workspace-alias");
            }
            1 => {
                symlink(
                    fixture.workspace.join("README.md"),
                    fixture.workspace.join("alias.md"),
                )
                .unwrap();
                run.allowed_paths.push("alias.md".into());
            }
            2 => {
                fs::hard_link(
                    fixture.workspace.join("README.md"),
                    fixture.directory.path().join("alias.md"),
                )
                .unwrap();
            }
            3 => {
                fs::rename(
                    &fixture.workspace,
                    fixture.directory.path().join("old-workspace"),
                )
                .unwrap();
                fs::create_dir(&fixture.workspace).unwrap();
                fs::write(fixture.workspace.join("README.md"), "replacement").unwrap();
                fs::write(fixture.workspace.join("guide.markdown"), "replacement").unwrap();
            }
            4 => {
                fs::rename(
                    fixture.workspace.join("README.md"),
                    fixture.directory.path().join("saved-readme.md"),
                )
                .unwrap();
                symlink(
                    fixture.directory.path().join("saved-readme.md"),
                    fixture.workspace.join("README.md"),
                )
                .unwrap();
            }
            5 => {
                fs::rename(
                    fixture.workspace.join("README.md"),
                    fixture.directory.path().join("saved-readme.md"),
                )
                .unwrap();
                fs::create_dir(fixture.workspace.join("README.md")).unwrap();
            }
            _ => unreachable!(),
        }
        if case < 3 {
            assert!(
                matches!(
                    ForegroundProviderRun::prepare_readonly(
                        &fixture.config("openai-compatible", None),
                        request(),
                        run
                    ),
                    Err(ProviderRunError::InvalidRequest)
                ),
                "prepare case {case}"
            );
        }
        if case >= 2 {
            let script = Script::new(vec![decision("complete_loop")]);
            assert!(
                matches!(
                    prepared.run_with_transport(
                        &script,
                        fixture.events(),
                        fixture.calls(),
                        StreamReporter::new(Vec::new())
                    ),
                    Err(ProviderRunError::InvalidRequest)
                ),
                "run case {case}"
            );
            assert_eq!(script.calls.get(), 0);
        }
    }
    for inside_workspace in [false, true] {
        let fixture = Fixture::new();
        let workspace = fixture.workspace.clone();
        let saved = fixture.directory.path().join("saved-readme.md");
        let target = if inside_workspace {
            fixture.workspace.join("unauthorized.md")
        } else {
            saved.clone()
        };
        if inside_workspace {
            fs::write(&target, "unauthorized synthetic document body").unwrap();
        }
        let mut script = Script::new(vec![action(&fixture.workspace)]);
        script.hook = Some(Box::new(move || {
            fs::rename(workspace.join("README.md"), &saved).unwrap();
            symlink(&target, workspace.join("README.md")).unwrap();
        }));
        assert!(execute(&fixture, "openai-compatible", &script, 2, None).is_err());
        assert_eq!(script.calls.get(), 1);
        assert!(fixture.tools().is_empty());
        let failures = fixture.calls().read_failures().unwrap();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].input_tokens, Some(3));
        assert_eq!(failures[0].output_tokens, Some(2));
        fixture.assert_failed();
    }
}

#[test]
fn provider_parse_and_audit_failures_close_active_runs_without_raw_upstream_material() {
    for provider in ["openai-compatible", "anthropic"] {
        for case in 0..3 {
            let fixture = Fixture::new();
            let mut script = Script::new(vec![json!("RAW_SYNTHETIC_UPSTREAM_SECRET")]);
            if case == 0 {
                script.status = 503;
            }
            if case == 2 {
                let path = fixture.directory.path().join("calls.jsonl");
                script.responses = vec![decision("complete_loop")];
                script.hook = Some(Box::new(move || {
                    fs::create_dir(&path).unwrap();
                }));
            }
            let result = execute(&fixture, provider, &script, 2, None);
            if case == 2 {
                assert!(
                    matches!(
                        result,
                        Err(ProviderRunError::Controller(
                            LoopControllerError::ModelCallStore(_)
                        ))
                    ),
                    "{result:?}"
                );
            } else {
                assert!(
                    matches!(
                        result,
                        Err(ProviderRunError::Controller(
                            LoopControllerError::ModelAdapter(_)
                        ))
                    ),
                    "{result:?}"
                );
            }
            assert_eq!(script.calls.get(), 1);
            assert!(fixture.tools().is_empty());
            let events = fs::read_to_string(fixture.events_path()).unwrap();
            assert!(!events.contains("RAW_SYNTHETIC_UPSTREAM_SECRET"));
            fixture.assert_failed();
            let history = fixture.events().read_all().unwrap();
            replay_task(&history, TaskRunStatus::Failed, 1, 0, None);
            fixture.assert_unchanged();
        }
    }
}

struct SelectedProgressFailure {
    subject: ProgressSubject,
    status: ProgressStatus,
}
impl ProgressSink for SelectedProgressFailure {
    fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
        if event.subject == self.subject && event.status == self.status {
            return Err(std::io::Error::other("synthetic lifecycle sink failure"));
        }
        Ok(())
    }
}

#[test]
fn human_handoff_survives_failed_model_completion_progress() {
    let fixture = Fixture::new();
    let script = Script::new(vec![decision("request_human")]);
    let result = fixture
        .prepared("openai-compatible", 2, Some(100))
        .run_with_transport(
            &script,
            fixture.events(),
            fixture.calls(),
            SelectedProgressFailure {
                subject: ProgressSubject::Model,
                status: ProgressStatus::Completed,
            },
        );
    assert!(matches!(
        result,
        Err(ProviderRunError::Controller(
            LoopControllerError::ProgressReport(_)
        ))
    ));
    let events = fixture.events().read_all().unwrap();
    let mut notices = events
        .iter()
        .filter(|e| e.event_type == "human_intervention_required");
    let notice = notices.next().expect("handoff persisted before progress");
    assert!(notices.next().is_none());
    let calls = fixture.calls().read_all().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(notice.payload["model_call_id"], calls[0].model_call_id);
    assert_eq!(script.calls.get(), 1);
    assert!(fixture.tools().is_empty());
    fixture.assert_failed();
    fixture.assert_unchanged();
}

#[test]
fn postconstruction_progress_failure_closes_running_state_but_does_not_overwrite_completed() {
    for (subject, status, expected_sends, terminal_completed) in [
        (ProgressSubject::Model, ProgressStatus::Started, 0, false),
        (ProgressSubject::Tool, ProgressStatus::Completed, 1, false),
        (ProgressSubject::Loop, ProgressStatus::Completed, 1, true),
    ] {
        let fixture = Fixture::new();
        let response = if subject == ProgressSubject::Tool {
            action(&fixture.workspace)
        } else {
            decision("complete_loop")
        };
        let script = Script::new(vec![response]);
        let result = fixture
            .prepared("openai-compatible", 2, None)
            .run_with_transport(
                &script,
                fixture.events(),
                fixture.calls(),
                SelectedProgressFailure { subject, status },
            );
        assert!(
            matches!(
                result,
                Err(ProviderRunError::Controller(
                    LoopControllerError::ProgressReport(_)
                ))
            ),
            "{result:?}"
        );
        assert_eq!(script.calls.get(), expected_sends);
        let events = fixture.events().read_all().unwrap();
        assert_eq!(
            events
                .iter()
                .any(|event| event.event_type == "loop_completed"),
            terminal_completed
        );
        assert_eq!(
            events.iter().any(|event| event.event_type == "loop_failed"),
            !terminal_completed
        );
        fixture.assert_unchanged();
    }
}

#[test]
fn terminal_audit_failure_takes_precedence_over_original_provider_error() {
    let fixture = Fixture::new();
    let path = fixture.events_path();
    let saved = fixture.directory.path().join("saved-events.jsonl");
    let mut script = Script::new(vec![decision("complete_loop")]);
    script.status = 503;
    script.hook = Some(Box::new(move || {
        fs::rename(&path, &saved).unwrap();
        fs::create_dir(&path).unwrap();
    }));
    let result = execute(&fixture, "openai-compatible", &script, 2, None);
    assert!(
        matches!(
            result,
            Err(ProviderRunError::Controller(LoopControllerError::EventLog(
                _
            )))
        ),
        "{result:?}"
    );
    assert_eq!(script.calls.get(), 1);
    fixture.assert_unchanged();
}

struct BlockEventAppendAfterCompletedStep {
    path: PathBuf,
    saved: PathBuf,
}

impl ProgressSink for BlockEventAppendAfterCompletedStep {
    fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
        if event.subject == ProgressSubject::Step && event.status == ProgressStatus::Completed {
            fs::rename(&self.path, &self.saved)?;
            fs::create_dir(&self.path)?;
        }
        Ok(())
    }
}

#[test]
fn terminal_close_failure_preserves_original_stop_and_first_audit_errors() {
    let fixture = Fixture::new();
    let script = Script::new(vec![action(&fixture.workspace)]);
    let saved = fixture.directory.path().join("saved-events.jsonl");
    let error = fixture
        .prepared("openai-compatible", 1, None)
        .run_with_transport(
            &script,
            fixture.events(),
            fixture.calls(),
            BlockEventAppendAfterCompletedStep {
                path: fixture.events_path(),
                saved: saved.clone(),
            },
        )
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "loop stop audit failed: stop=loop budget exhausted: Steps; audit=loop event log failed; terminal close failed"
    );
    let ProviderRunError::StopAuditAndCloseFailed {
        stop_error,
        close_error,
    } = error
    else {
        panic!("expected both audit failures, got {error:?}");
    };
    assert!(matches!(*close_error, LoopControllerError::EventLog(_)));
    let LoopControllerError::StopConditionAuditFailed {
        original_error,
        audit_error,
    } = *stop_error
    else {
        panic!("expected the original stop and audit failure, got {stop_error:?}");
    };
    assert!(matches!(
        *original_error,
        LoopControllerError::BudgetExhausted(BudgetKind::Steps)
    ));
    assert!(matches!(*audit_error, LoopControllerError::EventLog(_)));
    assert_eq!(script.calls.get(), 1);
    assert!(saved.is_file());
    fixture.assert_unchanged();
}

#[test]
fn frozen_token_configuration_and_redacted_followup_survive_both_protocols() {
    for provider in ["openai-compatible", "anthropic"] {
        let fixture = Fixture::new();
        fs::write(
            fixture.workspace.join("password=SYNTHETIC_TEST_VALUE.txt"),
            "never read this body",
        )
        .unwrap();
        let mut config = fixture.config(provider, Some(100));
        let prepared =
            ForegroundProviderRun::prepare_readonly(&config, request(), fixture.run(2)).unwrap();
        config.reported_token_limit = Some(0);
        let script = Script::new(vec![action(&fixture.workspace), decision("complete_loop")]);
        let result = if provider == "anthropic" {
            prepared.run_with_anthropic_transport(
                &script,
                fixture.events(),
                fixture.calls(),
                StreamReporter::new(Vec::new()),
            )
        } else {
            prepared.run_with_transport(
                &script,
                fixture.events(),
                fixture.calls(),
                StreamReporter::new(Vec::new()),
            )
        }
        .unwrap();
        assert_eq!(result.reported_token_budget().unwrap().limit(), 100);
        assert_eq!(result.reported_token_budget().unwrap().records().len(), 2);
        let wires = script.wires.borrow();
        assert!(!wires[1].contains("SYNTHETIC_TEST_VALUE"));
        assert!(!wires[1].contains("never read this body"));
        assert!(wires[1].contains("REDACTED"));
        fixture.assert_unchanged();
    }
}

#[cfg(unix)]
#[test]
fn non_utf8_workspace_is_rejected_without_json_serialization_panic() {
    use std::os::unix::ffi::OsStringExt;
    let fixture = Fixture::new();
    let invalid = fixture
        .directory
        .path()
        .join(std::ffi::OsString::from_vec(b"workspace-\xff".to_vec()));
    fs::rename(&fixture.workspace, &invalid).unwrap();
    let mut run = fixture.run(2);
    run.workspace = invalid;
    let result = ForegroundProviderRun::prepare_readonly(
        &fixture.config("openai-compatible", None),
        request(),
        run,
    );
    assert!(matches!(result, Err(ProviderRunError::InvalidRequest)));
}

#[test]
fn allowed_scope_count_has_the_same_boundary_as_model_action_contracts() {
    let fixture = Fixture::new();
    let mut run = fixture.run(16);
    run.allowed_paths.clear();
    for index in 0..257 {
        let path = format!("document-{index}.md");
        fs::write(fixture.workspace.join(&path), "# Bounded document\n").unwrap();
        run.allowed_paths.push(path);
    }
    assert!(matches!(
        ForegroundProviderRun::prepare_readonly(
            &fixture.config("openai-compatible", None),
            request(),
            run.clone()
        ),
        Err(ProviderRunError::InvalidRequest)
    ));
    run.allowed_paths.pop();
    assert!(ForegroundProviderRun::prepare_readonly(
        &fixture.config("openai-compatible", None),
        request(),
        run
    )
    .is_ok());
}
