use super::*;
use serde_json::{json, Value};
use std::{cell::Cell, cell::RefCell, rc::Rc, time::Duration};
use steerbox::anthropic_adapter::{AnthropicHeaders, AnthropicTransport, AnthropicTransportError};
use steerbox::domain::LoopStatus;
use steerbox::provider_adapter::{ProviderTransport, TransportError, TransportResponse};
use steerbox::stream_reporter::{ProgressStatus, ProgressSubject};

#[path = "provider_markdown_http_tests.rs"]
mod http_tests;

struct Fixture {
    _directory: tempfile::TempDir,
    config: RuntimeConfig,
    workspace: PathBuf,
    anthropic: bool,
}

impl Fixture {
    fn new(anthropic: bool) -> Self {
        fs::create_dir_all("/temp/steerbox").unwrap();
        let directory = tempfile::Builder::new()
            .prefix("markdown-cli-unit-")
            .tempdir_in("/temp/steerbox")
            .unwrap();
        let workspace = directory.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("README.md"), "before\n").unwrap();
        fs::write(workspace.join("OTHER.md"), "untouched\n").unwrap();
        let config = RuntimeConfig::from_json_str(
            &json!({
                "schema_version":1,
                "project_ref":directory.path().file_name().unwrap().to_str().unwrap(),
                "data_root":directory.path(),
                "model_profiles":[{"model_id":"fixture-model",
                    "provider":if anthropic { "anthropic" } else { "openai-compatible" },
                    "endpoint":"https://synthetic.example.test/v1",
                    "auth_ref":"env:SYNTHETIC_MARKDOWN_CLI_NOT_CONFIGURED",
                    "capabilities":["text"]}]
            })
            .to_string(),
        )
        .unwrap();
        config.write_json(config.config_path()).unwrap();
        fs::create_dir(config.events_path().parent().unwrap()).unwrap();
        Self {
            _directory: directory,
            config,
            workspace,
            anthropic,
        }
    }

    fn args(&self) -> Vec<String> {
        vec![
            self.config.config_path().display().to_string(),
            "project".into(),
            "goal".into(),
            "loop".into(),
            "task".into(),
            "fixture-model".into(),
            "synthetic hidden objective".into(),
            "synthetic hidden observation".into(),
            "--authorize-markdown".into(),
            "once".into(),
            "--workspace".into(),
            self.workspace.display().to_string(),
            "--path".into(),
            "README.md".into(),
        ]
    }

    fn run(&self, transport: SyntheticTransport) -> Result<String, Box<dyn Error>> {
        run_with(
            self.args().into_iter(),
            |prepared, credentials, events, calls| {
                assert!(matches!(credentials, CliCredentialResolver::Unconfigured));
                execute(prepared, events, calls, transport, self.anthropic)
            },
        )
    }

    fn contents(&self, path: &str) -> String {
        fs::read_to_string(self.workspace.join(path)).unwrap()
    }
}

struct SyntheticTransport {
    action: Value,
    sends: Rc<Cell<usize>>,
}

#[test]
fn stdin_queued_cancel_is_applied_before_markdown_model_call() {
    use std::io::Cursor;
    use steerbox::user_command_inbox::{
        CommandKind, CommandStatus, ReadCommandReader, UserCommand, UserCommandInbox,
    };

    struct PanicTransport;
    impl ProviderTransport for PanicTransport {
        fn send(
            &self,
            _: &str,
            _: Option<&str>,
            _: &str,
            _: Duration,
            _: bool,
        ) -> Result<TransportResponse, TransportError> {
            panic!("model call must not be sent after a pre-queued stdin cancel")
        }
    }

    let fixture = Fixture::new(false);
    let cancel = UserCommand::new(
        "markdown-stdin-cancel",
        "operator",
        "project",
        "goal",
        "task",
        "loop",
        CommandKind::Cancel,
        "markdown-stdin-cancel",
        json!({}),
    )
    .unwrap();
    let line = format!("{}\n", serde_json::to_string(&cancel).unwrap());
    let mut args = fixture.args();
    args.extend(["--stdin-commands".into(), "once".into()]);
    assert!(
        parse(args.clone().into_iter(), true)
            .unwrap()
            .stdin_commands
    );
    assert!(parse(args.clone().into_iter(), false).is_err());
    for suffix in [
        vec!["--stdin-commands"],
        vec!["--stdin-commands", "twice"],
        vec!["--stdin-commands", "once", "--stdin-commands", "once"],
    ] {
        let mut bad = fixture.args();
        bad.extend(suffix.into_iter().map(str::to_owned));
        assert!(parse(bad.into_iter(), true).is_err());
    }
    let result = run_with_checked_bridge(
        args.into_iter(),
        |prepared, credentials, events, calls, _, _, _| {
            assert!(matches!(credentials, CliCredentialResolver::Unconfigured));
            prepared.run_with_transport(
                PanicTransport,
                events,
                calls,
                MetadataProgress(StreamReporter::new(Vec::new())),
            )
        },
        move |inbox, fallback, events_path| {
            let reader = ReadCommandReader::new(Cursor::new(line.into_bytes()));
            Ok(crate::provider_stdin::StdinCommandBridge::start(
                reader,
                inbox,
                fallback,
                events_path,
            )
            .unwrap())
        },
    );
    let error = result.unwrap_err();
    assert!(
        error.to_string().contains("cause=cancelled"),
        "unexpected error: {error}"
    );
    assert_eq!(fixture.contents("README.md"), "before\n");
    let inbox = UserCommandInbox::open(fixture.config.commands_path());
    assert_eq!(
        inbox.latest("markdown-stdin-cancel").unwrap().status,
        CommandStatus::Applied
    );
    let events = EventLog::open(fixture.config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    assert!(!events
        .iter()
        .any(|event| event.event_type == "model_call_started"));
}

#[test]
fn running_projection_rechecks_markdown_scope_and_keeps_progress_private() {
    struct Capture(Rc<RefCell<Vec<ProgressEvent>>>);
    impl ProgressSink for Capture {
        fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
            self.0.borrow_mut().push(event);
            Ok(())
        }
    }
    struct Observe {
        state: PathBuf,
        workspace: PathBuf,
        drifted: bool,
        calls: Rc<Cell<usize>>,
    }
    impl ProviderTransport for Observe {
        fn send(
            &self,
            _: &str,
            _: Option<&str>,
            _: &str,
            _: Duration,
            _: bool,
        ) -> Result<TransportResponse, TransportError> {
            self.calls.set(self.calls.get() + 1);
            if self.drifted {
                assert!(fs::symlink_metadata(&self.state)
                    .unwrap()
                    .file_type()
                    .is_symlink());
                assert_eq!(
                    fs::read(self.workspace.join("README.md")).unwrap(),
                    b"before\n"
                );
                Err(TransportError::Timeout)
            } else {
                let state = StateStore::load(&self.state).unwrap();
                assert_eq!(state.loop_run("loop").unwrap().status, LoopStatus::Running);
                assert_eq!(
                    state.task_run("task").unwrap().status,
                    steerbox::domain::TaskRunStatus::Running
                );
                let relay = SyntheticTransport::new(&self.workspace, "after\n");
                Ok(relay.response(false))
            }
        }
    }

    for drift in 0..=2 {
        let fixture = Fixture::new(false);
        let calls = Rc::new(Cell::new(0));
        let captured = Rc::new(RefCell::new(Vec::new()));
        let result = run_with_checked(
            fixture.args().into_iter(),
            |prepared, _, events, store, paths, workspace, event_path| {
                let state = fixture.config.state_path();
                let target = workspace.join("README.md");
                if drift == 1 {
                    std::os::unix::fs::symlink(&target, &state).unwrap();
                }
                let checks = Cell::new(0);
                let progress = crate::provider_cli::ProviderProgress::observation_checked(
                    MetadataProgress(Capture(captured.clone())),
                    Vec::new(),
                    &events,
                    move || {
                        checks.set(checks.get() + 1);
                        if drift == 2 && checks.get() == 2 {
                            std::os::unix::fs::symlink(&target, &state).unwrap();
                        }
                        revalidate(&paths, &workspace, &event_path)
                            .map_err(|_| ProviderRunError::InvalidRequest)
                    },
                );
                prepared.run_with_transport(
                    Observe {
                        state: fixture.config.state_path(),
                        workspace: fixture.workspace.clone(),
                        drifted: drift != 0,
                        calls: calls.clone(),
                    },
                    events,
                    store,
                    progress,
                )
            },
        );
        assert_eq!(calls.get(), 1);
        assert!(captured
            .borrow()
            .iter()
            .any(|event| event.subject == ProgressSubject::Loop
                && event.status == ProgressStatus::Started));
        assert!(captured
            .borrow()
            .iter()
            .all(|event| event.subject_id == "bounded-markdown"
                && event.summary.is_none()
                && event.progress.is_none()));
        if drift == 0 {
            assert!(result.unwrap().contains("scope=markdown"));
            assert_eq!(fixture.contents("README.md"), "after\n");
            let events = EventLog::read_existing(fixture.config.events_path()).unwrap();
            assert_eq!(
                StateStore::load(fixture.config.state_path()).unwrap(),
                StateStore::rebuild(&events).unwrap()
            );
        } else {
            let error = result.unwrap_err().to_string();
            assert!(error.contains("cause=execution"), "{error}");
            assert!(error.contains("projection_failed=true"), "{error}");
            assert_eq!(fixture.contents("README.md"), "before\n");
        }
    }
}

#[test]
fn markdown_path_drift_before_running_projection_cannot_write_valid_action() {
    let fixture = Fixture::new(false);
    let transport = SyntheticTransport::new(&fixture.workspace, "after\n");
    let sends = transport.sends.clone();
    let result = run_with_checked(
        fixture.args().into_iter(),
        |prepared, _, events, calls, paths, workspace, event_path| {
            let target = workspace.join("README.md");
            let state = fixture.config.state_path();
            let checks = Cell::new(0);
            let progress = crate::provider_cli::ProviderProgress::observation_checked(
                MetadataProgress(StreamReporter::new(Vec::new())),
                Vec::new(),
                &events,
                move || {
                    checks.set(checks.get() + 1);
                    if checks.get() == 2 {
                        std::os::unix::fs::symlink(&target, &state).unwrap();
                    }
                    revalidate(&paths, &workspace, &event_path)
                        .map_err(|_| ProviderRunError::InvalidRequest)
                },
            );
            prepared.run_with_transport(transport, events, calls, progress)
        },
    );
    assert_eq!(sends.get(), 1);
    let error = result.unwrap_err().to_string();
    assert!(error.contains("cause=workspace_action"), "{error}");
    assert!(error.contains("projection_failed=true"), "{error}");
    assert_eq!(fixture.contents("README.md"), "before\n");
    let records = ModelCallStore::open(fixture.config.model_calls_path())
        .unwrap()
        .read_all()
        .unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].verification_status, "not_run");
    assert_eq!(records[0].finish_reason, "stop");
    assert_eq!(records[0].input_tokens, Some(3));
    assert_eq!(records[0].output_tokens, Some(2));
    assert_eq!(records[0].error_class.as_deref(), Some("action_execution"));
}

#[test]
fn markdown_path_drift_at_write_boundary_blocks_valid_action() {
    struct DriftAtWrite {
        state: PathBuf,
        target: PathBuf,
        drifted: Rc<Cell<bool>>,
    }
    impl ProgressSink for DriftAtWrite {
        fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
            if event.subject == ProgressSubject::Tool && event.status == ProgressStatus::Started {
                fs::remove_file(&self.state)?;
                std::os::unix::fs::symlink(&self.target, &self.state)?;
                self.drifted.set(true);
            }
            Ok(())
        }
    }
    let mut fixture = Fixture::new(false);
    fixture.config.reported_token_limit = Some(100);
    fixture
        .config
        .write_json(fixture.config.config_path())
        .unwrap();
    let transport = SyntheticTransport::new(&fixture.workspace, "after\n");
    let sends = transport.sends.clone();
    let drifted = Rc::new(Cell::new(false));
    let result = run_with_checked(
        fixture.args().into_iter(),
        |prepared, _, events, calls, paths, workspace, event_path| {
            let progress = crate::provider_cli::ProviderProgress::observation_checked(
                MetadataProgress(DriftAtWrite {
                    state: fixture.config.state_path(),
                    target: workspace.join("README.md"),
                    drifted: drifted.clone(),
                }),
                Vec::new(),
                &events,
                move || {
                    revalidate(&paths, &workspace, &event_path)
                        .map_err(|_| ProviderRunError::InvalidRequest)
                },
            );
            prepared.run_with_transport(transport, events, calls, progress)
        },
    );
    assert!(drifted.get());
    assert_eq!(sends.get(), 1);
    let error = result.unwrap_err().to_string();
    assert!(error.contains("cause=workspace_action"), "{error}");
    assert!(error.contains("projection_failed=true"), "{error}");
    assert_eq!(fixture.contents("README.md"), "before\n");
    let records = ModelCallStore::open(fixture.config.model_calls_path())
        .unwrap()
        .read_all()
        .unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].verification_status, "not_run");
    assert_eq!(records[0].finish_reason, "stop");
    assert_eq!(records[0].input_tokens, Some(3));
    assert_eq!(records[0].output_tokens, Some(2));
    assert_eq!(records[0].error_class.as_deref(), Some("action_execution"));
    let events = EventLog::read_existing(fixture.config.events_path()).unwrap();
    assert!(events
        .iter()
        .any(|event| event.event_type == "model_action_failed"));
    assert!(!events
        .iter()
        .any(|event| event.event_type == "file_change_recorded"));
    let by_type = |kind: &str| {
        events
            .iter()
            .filter(|event| event.event_type == kind)
            .collect::<Vec<_>>()
    };
    let started = by_type("model_action_started");
    let charges = by_type("task_run_tool_call_consumed");
    let failed = by_type("model_action_failed");
    let settlements = by_type("task_run_model_settled");
    assert_eq!(started.len(), 1);
    assert_eq!(charges.len(), 1);
    assert_eq!(failed.len(), 2);
    assert_eq!(settlements.len(), 1);
    assert_eq!(
        charges[0].payload,
        json!({"step_id":"step-1", "tool_id":"edit_markdown"})
    );
    assert_eq!(failed[0].payload["phase"], "execute");
    assert_eq!(failed[1].payload["verification_status"], "not_run");
    assert!(started[0].sequence_no < charges[0].sequence_no);
    assert!(charges[0].sequence_no < failed[0].sequence_no);
    assert!(failed[0].sequence_no < failed[1].sequence_no);
    assert!(charges[0].sequence_no < settlements[0].sequence_no);

    let checkpoints =
        steerbox::audit_store::CheckpointStore::open(fixture.config.checkpoints_path())
            .read_all()
            .unwrap();
    assert_eq!(checkpoints.len(), 2);
    assert_eq!(
        checkpoints[0].checkpoint_id,
        "step-1:checkpoint:before-write"
    );
    assert_eq!(
        checkpoints[1].checkpoint_id,
        "step-1:checkpoint:write-failed"
    );
    for checkpoint in &checkpoints {
        assert_eq!(checkpoint.loop_run_id, "loop");
        assert_eq!(checkpoint.step_id.as_deref(), Some("step-1"));
        assert_eq!(checkpoint.files, ["README.md"]);
        assert_eq!(checkpoint.side_effect_refs, ["step-1:side-effect"]);
    }
    assert_eq!(
        checkpoints[0].recoverability,
        "local_workspace_restore_or_escalate"
    );
    assert_eq!(
        checkpoints[1].recoverability,
        "write_failed_local_workspace_restore_or_escalate"
    );
    let before = checkpoints[0]
        .diff_boundary
        .strip_prefix("before=")
        .unwrap()
        .strip_suffix(";after=pending")
        .unwrap();
    assert_eq!(
        checkpoints[1].diff_boundary,
        format!("before={before};after={before}")
    );
    let checkpoint_rows: Vec<Value> = fs::read_to_string(fixture.config.checkpoints_path())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    use sha2::{Digest, Sha256};
    let expected_before = format!("sha256:{:x}", Sha256::digest(b"README.md\0before\n"));
    assert_eq!(before, expected_before);
    let expected_after = format!("sha256:{:x}", Sha256::digest(b"README.md\0after\n"));
    assert_eq!(checkpoint_rows[0]["expected_after_hash"], expected_after);
    assert!(checkpoint_rows[1].get("expected_after_hash").is_none());

    let state = StateStore::rebuild(&events).unwrap();
    let task = state.task_run("task").unwrap();
    assert_eq!(task.status, steerbox::domain::TaskRunStatus::Failed);
    assert_eq!(task.attempts.len(), 1);
    assert_eq!(
        task.attempts[0].status,
        steerbox::domain::AttemptStatus::Failed
    );
    assert_eq!(task.budget.model_calls_used, 1);
    assert_eq!(task.budget.tool_calls_used, 1);
    let token_budget = task.reported_token_budget().unwrap();
    assert_eq!(token_budget.limit(), 100);
    assert_eq!(token_budget.known_input_tokens(), 3);
    assert_eq!(token_budget.known_output_tokens(), 2);
    assert_eq!(token_budget.known_total_tokens(), 5);
    assert_eq!(token_budget.records().len(), 1);
    let usage = &token_budget.records()[0];
    assert_eq!(usage.model_call_id(), records[0].model_call_id);
    assert_eq!(settlements[0].payload, json!(usage));
    let tool_records = steerbox::tool_call_store::ToolCallRecordStore::open(
        fixture
            .config
            .events_path()
            .with_file_name("tool-calls.jsonl"),
    )
    .unwrap()
    .read_page(0, 16)
    .unwrap();
    assert_eq!(tool_records.len(), 2);
    assert_eq!(tool_records[0].tool_id, "edit_markdown");
    assert_eq!(tool_records[0].status, "started");
    assert_eq!(tool_records[1].tool_id, "edit_markdown");
    assert_eq!(tool_records[1].status, "failed");
}

#[test]
fn markdown_path_drift_prevents_feedback_second_send() {
    let fixture = Fixture::new(false);
    let transport = SyntheticTransport::new(&fixture.workspace, "after\n");
    let sends = transport.sends.clone();
    let mut args = fixture.args();
    args.extend(["--authorize-feedback".into(), "once".into()]);
    let result = run_with_checked(
        args.into_iter(),
        |prepared, _, events, calls, paths, workspace, event_path| {
            let target = workspace.join("README.md");
            let state = fixture.config.state_path();
            let checks = Cell::new(0);
            let progress = crate::provider_cli::ProviderProgress::observation_checked(
                MetadataProgress(StreamReporter::new(Vec::new())),
                Vec::new(),
                &events,
                move || {
                    checks.set(checks.get() + 1);
                    if checks.get() == 2 {
                        std::os::unix::fs::symlink(&target, &state).unwrap();
                    }
                    revalidate(&paths, &workspace, &event_path)
                        .map_err(|_| ProviderRunError::InvalidRequest)
                },
            );
            prepared.run_with_transport(transport, events, calls, progress)
        },
    );
    assert_eq!(sends.get(), 1);
    let error = result.unwrap_err().to_string();
    assert!(error.contains("cause=workspace_action"), "{error}");
    assert!(error.contains("projection_failed=true"), "{error}");
    assert_eq!(fixture.contents("README.md"), "before\n");
    assert_eq!(
        ModelCallStore::open(fixture.config.model_calls_path())
            .unwrap()
            .read_all()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn markdown_path_drift_then_recovery_still_blocks_valid_action() {
    struct RestoreBeforeResponse {
        state: PathBuf,
        inner: SyntheticTransport,
    }
    impl ProviderTransport for RestoreBeforeResponse {
        fn send(
            &self,
            _: &str,
            _: Option<&str>,
            _: &str,
            _: Duration,
            _: bool,
        ) -> Result<TransportResponse, TransportError> {
            assert!(fs::symlink_metadata(&self.state)
                .unwrap()
                .file_type()
                .is_symlink());
            fs::remove_file(&self.state).unwrap();
            Ok(self.inner.response(false))
        }
    }
    let fixture = Fixture::new(false);
    let transport = SyntheticTransport::new(&fixture.workspace, "after\n");
    let sends = transport.sends.clone();
    let result = run_with_checked(
        fixture.args().into_iter(),
        |prepared, _, events, calls, paths, workspace, event_path| {
            let state = fixture.config.state_path();
            let state_for_projection = state.clone();
            let target = workspace.join("README.md");
            let checks = Cell::new(0);
            let progress = crate::provider_cli::ProviderProgress::observation_checked(
                MetadataProgress(StreamReporter::new(Vec::new())),
                Vec::new(),
                &events,
                move || {
                    checks.set(checks.get() + 1);
                    if checks.get() == 2 {
                        std::os::unix::fs::symlink(&target, &state_for_projection).unwrap();
                    }
                    revalidate(&paths, &workspace, &event_path)
                        .map_err(|_| ProviderRunError::InvalidRequest)
                },
            );
            prepared.run_with_transport(
                RestoreBeforeResponse {
                    state,
                    inner: transport,
                },
                events,
                calls,
                progress,
            )
        },
    );
    assert_eq!(sends.get(), 1);
    let error = result.unwrap_err().to_string();
    assert!(error.contains("cause=workspace_action"), "{error}");
    assert!(error.contains("projection_failed=true"), "{error}");
    assert_eq!(fixture.contents("README.md"), "before\n");
    let records = ModelCallStore::open(fixture.config.model_calls_path())
        .unwrap()
        .read_all()
        .unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].error_class.as_deref(), Some("action_execution"));
    assert_eq!(records[0].input_tokens, Some(3));
    assert_eq!(records[0].output_tokens, Some(2));
}

impl SyntheticTransport {
    fn new(workspace: &Path, replacement: &str) -> Self {
        Self {
            action: json!({"decision":"complete_loop","summary":"untrusted model summary",
                "action":{"schema_version":1,"action_id":"edit-1","tool_id":"edit_markdown",
                    "parameters":{"path":"README.md","expected":"before\n","replacement":replacement},
                    "path_scope":{"root":workspace,"allowed_paths":["README.md"]},
                    "verification":{"verifier_tool_id":"markdown_link_check","parameters":{"path":"README.md"}}}}),
            sends: Rc::new(Cell::new(0)),
        }
    }

    fn response(&self, anthropic: bool) -> TransportResponse {
        self.sends.set(self.sends.get() + 1);
        let content = self.action.to_string();
        let wire = if anthropic {
            json!({"id":"synthetic-response","type":"message","role":"assistant",
                "model":"fixture-model","content":[{"type":"text","text":content}],
                "stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":2}})
        } else {
            json!({"id":"synthetic-response","model":"fixture-model",
                "choices":[{"message":{"content":content},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}})
        };
        TransportResponse::body(200, wire.to_string())
    }
}

impl ProviderTransport for SyntheticTransport {
    fn send(
        &self,
        endpoint: &str,
        _: Option<&str>,
        body: &str,
        _: Duration,
        streaming: bool,
    ) -> Result<TransportResponse, TransportError> {
        assert_eq!(
            endpoint,
            "https://synthetic.example.test/v1/chat/completions"
        );
        assert!(!streaming);
        assert!(!body.contains("SYNTHETIC_MARKDOWN_CLI_NOT_CONFIGURED"));
        Ok(self.response(false))
    }
}

impl AnthropicTransport for SyntheticTransport {
    fn send(
        &self,
        endpoint: &str,
        _: &AnthropicHeaders,
        body: &str,
        _: Duration,
        streaming: bool,
    ) -> Result<TransportResponse, AnthropicTransportError> {
        assert_eq!(endpoint, "https://synthetic.example.test/v1/messages");
        assert!(!streaming);
        assert!(!body.contains("SYNTHETIC_MARKDOWN_CLI_NOT_CONFIGURED"));
        Ok(self.response(true))
    }
}

fn execute(
    prepared: BoundedMarkdownProviderRun,
    events: EventLog,
    calls: ModelCallStore,
    transport: SyntheticTransport,
    anthropic: bool,
) -> Result<ProviderRunOutcome, ProviderRunError> {
    let sink = MetadataProgress(StreamReporter::new(Vec::new()));
    if anthropic {
        prepared.run_with_anthropic_transport(transport, events, calls, sink)
    } else {
        prepared.run_with_transport(transport, events, calls, sink)
    }
}

mod draft_correction {
    use super::*;
    use steerbox::model_adapter::ModelAdapterError;
    use steerbox::user_command_inbox::{CommandKind, UserCommand, UserCommandInbox};

    #[derive(Clone, Copy)]
    enum Stop {
        Budget,
        Pause,
        Cancel,
        SourceChanged,
    }

    struct AfterRejection {
        stop: Option<Stop>,
        wait_for: Option<ProgressSubject>,
        rejected: bool,
        workspace: PathBuf,
        inbox: UserCommandInbox,
    }

    impl ProgressSink for AfterRejection {
        fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
            if self.stop.is_none() {
                return Ok(());
            }
            if event.subject == ProgressSubject::Step && event.status == ProgressStatus::Failed {
                assert_eq!(event.subject_id, "step-1");
                self.rejected = true;
                if self.wait_for.is_some() {
                    return Ok(());
                }
            } else if !self.rejected
                || event.status != ProgressStatus::Started
                || self.wait_for.as_ref() != Some(&event.subject)
            {
                return Ok(());
            }
            let kind = match self.stop.take() {
                Some(Stop::Pause) => CommandKind::Pause,
                Some(Stop::Cancel) => CommandKind::Cancel,
                Some(Stop::SourceChanged) => {
                    return fs::write(self.workspace.join("README.md"), "external edit\n");
                }
                Some(Stop::Budget) | None => return Ok(()),
            };
            let command = UserCommand::new(
                "stop",
                "actor",
                "project",
                "goal",
                "task",
                "loop",
                kind,
                "stop",
                json!({}),
            )
            .unwrap();
            self.inbox.submit(command).unwrap();
            Ok(())
        }
    }

    fn assert_stopped(stop: Stop) {
        assert_stopped_at(stop, None);
    }

    fn assert_stopped_at(stop: Stop, wait_for: Option<ProgressSubject>) {
        let mut fixture = Fixture::new(false);
        if matches!(stop, Stop::Budget) {
            fixture.config.reported_token_limit = Some(5);
            fixture
                .config
                .write_json(fixture.config.config_path())
                .unwrap();
        }
        let mut args = fixture.args();
        args.extend([
            "--authorize-source-sha256".into(),
            source_sha256(b"before\n"),
            "--authorize-draft-correction".into(),
            "once".into(),
        ]);
        let transport = SyntheticTransport::new(&fixture.workspace, "[broken](missing.md)\n");
        let sends = transport.sends.clone();
        run_with(args.into_iter(), |prepared, credentials, events, calls| {
            assert!(matches!(credentials, CliCredentialResolver::Unconfigured));
            let sink = AfterRejection {
                stop: Some(stop),
                wait_for,
                rejected: false,
                workspace: fixture.workspace.clone(),
                inbox: UserCommandInbox::open(fixture.config.commands_path()),
            };
            let result = prepared.run_with_transport(transport, events, calls.clone(), sink);
            let records = calls.read_all().unwrap();
            assert_eq!(records.len(), 1);
            assert_eq!(records[0].task_run_id, "task");
            assert_eq!(records[0].model_id, "fixture-model");
            assert_eq!(records[0].input_tokens, Some(3));
            assert_eq!(records[0].output_tokens, Some(2));
            if matches!(stop, Stop::Pause | Stop::Cancel) {
                assert!(calls.read_failures().unwrap().is_empty());
            }
            use LoopControllerError::{ModelAdapter, Paused, ReportedTokenBudget};
            use ProviderRunError::{Cancelled, Controller};
            let error = result.as_ref().unwrap_err();
            let expected = match stop {
                Stop::Budget => matches!(error, Controller(ReportedTokenBudget(_))),
                Stop::Pause => matches!(error, Controller(Paused)),
                Stop::Cancel => matches!(error, Cancelled),
                Stop::SourceChanged => matches!(
                    error,
                    Controller(ModelAdapter(ModelAdapterError::ProviderTextUnmappable))
                ),
            };
            assert!(expected, "{error:?}");
            result
        })
        .unwrap_err();
        assert_eq!(sends.get(), 1);
        let events = EventLog::open(fixture.config.events_path())
            .unwrap()
            .read_all()
            .unwrap();
        let mut rejected = events
            .iter()
            .filter(|e| e.event_type == "markdown_draft_rejected");
        let first = rejected.next().unwrap();
        assert_eq!(first.event_id, "step-1:draft_rejected");
        assert_eq!(first.payload["missing_local_links"], 1);
        assert!(rejected.next().is_none());
        if matches!(stop, Stop::Pause | Stop::Cancel) {
            for name in ["step_started", "model_call_started"] {
                assert_eq!(events.iter().filter(|e| e.event_type == name).count(), 1);
            }
            assert!(!events.iter().any(|e| e.event_type == "model_call_failed"));
        }
        assert!(!events
            .iter()
            .any(|e| e.event_type == "workspace_snapshot_captured"));
        assert!(!fixture.config.tool_calls_path().exists());
        assert!(!fixture.config.checkpoints_path().exists());
        assert!(!fixture.config.side_effects_path().exists());
        let (status, contents) = match stop {
            Stop::Budget => (LoopStatus::Failed, "before\n"),
            Stop::Pause => (LoopStatus::Paused, "before\n"),
            Stop::Cancel => (LoopStatus::Cancelled, "before\n"),
            Stop::SourceChanged => (LoopStatus::Failed, "external edit\n"),
        };
        let state = StateStore::load(fixture.config.state_path()).unwrap();
        assert_eq!(state.loop_run("loop").unwrap().status, status);
        assert_eq!(fixture.contents("README.md"), contents);
        assert_eq!(fixture.contents("OTHER.md"), "untouched\n");
    }

    #[test]
    fn exhausted_reported_tokens_prevent_retry() {
        assert_stopped(Stop::Budget);
    }

    #[test]
    fn pause_after_rejection_prevents_retry() {
        assert_stopped(Stop::Pause);
    }

    #[test]
    fn cancel_after_rejection_prevents_retry() {
        assert_stopped(Stop::Cancel);
    }

    #[test]
    fn step_started_pause_prevents_retry() {
        assert_stopped_at(Stop::Pause, Some(ProgressSubject::Step));
    }

    #[test]
    fn step_started_cancel_prevents_retry() {
        assert_stopped_at(Stop::Cancel, Some(ProgressSubject::Step));
    }

    #[test]
    fn model_started_pause_prevents_retry() {
        assert_stopped_at(Stop::Pause, Some(ProgressSubject::Model));
    }

    #[test]
    fn model_started_cancel_prevents_retry() {
        assert_stopped_at(Stop::Cancel, Some(ProgressSubject::Model));
    }

    #[test]
    fn source_changed_after_rejection_prevents_retry() {
        assert_stopped(Stop::SourceChanged);
    }
}

mod feedback {
    use super::*;
    use steerbox::execution_query::{
        provider_markdown_summary, MarkdownFeedbackStatus, MarkdownResultStatus,
    };
    use steerbox::user_command_inbox::{CommandKind, UserCommand, UserCommandInbox};

    struct Exchange {
        first: SyntheticTransport,
        second: Value,
        fail_second: bool,
        requests: RefCell<Vec<Value>>,
    }

    impl Exchange {
        fn new(fixture: &Fixture) -> Self {
            Self {
                first: SyntheticTransport::new(&fixture.workspace, "verified edit\n"),
                second: json!({"decision":"complete_loop","summary":"verified"}),
                fail_second: false,
                requests: RefCell::default(),
            }
        }

        fn run(&self, fixture: &Fixture, cancel: bool) -> Result<String, Box<dyn Error>> {
            let mut args = fixture.args();
            args.extend(["--authorize-feedback".into(), "once".into()]);
            run_with(args.into_iter(), |prepared, credentials, events, calls| {
                assert!(matches!(credentials, CliCredentialResolver::Unconfigured));
                let sink = CancelAfterEdit(
                    cancel.then(|| UserCommandInbox::open(fixture.config.commands_path())),
                );
                let result = prepared.run_with_transport(self, events, calls, sink);
                if fixture.config.reported_token_limit == Some(5) {
                    assert!(
                        matches!(
                            &result,
                            Err(ProviderRunError::Controller(
                                LoopControllerError::ReportedTokenBudget(_)
                            ))
                        ),
                        "{result:?}"
                    );
                }
                result
            })
        }
    }

    impl ProviderTransport for &Exchange {
        fn send(
            &self,
            endpoint: &str,
            _: Option<&str>,
            body: &str,
            _: Duration,
            streaming: bool,
        ) -> Result<TransportResponse, TransportError> {
            assert_eq!(
                endpoint,
                "https://synthetic.example.test/v1/chat/completions"
            );
            assert!(!streaming);
            let request: Value = serde_json::from_str(body).unwrap();
            assert_eq!(request["model"], "fixture-model");
            let mut requests = self.requests.borrow_mut();
            requests.push(request);
            match requests.len() {
                1 => Ok(self.first.response(false)),
                2 if self.fail_second => Ok(TransportResponse::body(500, "synthetic failure")),
                2 => Ok(SyntheticTransport {
                    action: self.second.clone(),
                    sends: Rc::default(),
                }
                .response(false)),
                _ => panic!("unexpected retry or third model call"),
            }
        }
    }

    struct StopBeforeFeedback {
        inbox: UserCommandInbox,
        subject: ProgressSubject,
        kind: CommandKind,
        starts: usize,
    }

    impl ProgressSink for StopBeforeFeedback {
        fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
            if event.subject == self.subject && event.status == ProgressStatus::Started {
                self.starts += 1;
                if self.starts == 2 {
                    let command = UserCommand::new(
                        "stop",
                        "actor",
                        "project",
                        "goal",
                        "task",
                        "loop",
                        self.kind,
                        "stop",
                        json!({}),
                    )
                    .unwrap();
                    self.inbox.submit(command).unwrap();
                }
            }
            Ok(())
        }
    }

    #[test]
    fn feedback_pause_and_cancel_before_send_leave_no_phantom_call() {
        for subject in [ProgressSubject::Step, ProgressSubject::Model] {
            for (kind, expected) in [
                (CommandKind::Pause, LoopStatus::Paused),
                (CommandKind::Cancel, LoopStatus::Cancelled),
            ] {
                let fixture = Fixture::new(false);
                let exchange = Exchange::new(&fixture);
                let mut args = fixture.args();
                args.extend(["--authorize-feedback".into(), "once".into()]);
                run_with(args.into_iter(), |prepared, _, events, calls| {
                    let sink = StopBeforeFeedback {
                        inbox: UserCommandInbox::open(fixture.config.commands_path()),
                        subject,
                        kind,
                        starts: 0,
                    };
                    let result =
                        prepared.run_with_transport(&exchange, events, calls.clone(), sink);
                    assert_eq!(
                        exchange.requests.borrow().len(),
                        1,
                        "{subject:?} {expected:?}"
                    );
                    assert_eq!(calls.read_all().unwrap().len(), 1);
                    assert!(calls.read_failures().unwrap().is_empty());
                    assert!(matches!(
                        (&expected, &result),
                        (
                            LoopStatus::Paused,
                            Err(ProviderRunError::Controller(LoopControllerError::Paused))
                        ) | (LoopStatus::Cancelled, Err(ProviderRunError::Cancelled))
                    ));
                    result
                })
                .unwrap_err();
                assert_edit(&fixture, "verified edit\n", expected);
                let events = EventLog::open(fixture.config.events_path())
                    .unwrap()
                    .read_all()
                    .unwrap();
                for name in ["step_started", "model_call_started", "model_call_completed"] {
                    assert_eq!(events.iter().filter(|e| e.event_type == name).count(), 1);
                }
                assert!(!events.iter().any(|e| e.event_type == "model_call_failed"));
            }
        }
    }

    #[test]
    fn feedback_upstream_failure_survives_failed_progress_report() {
        use steerbox::model_adapter::ModelAdapterError;
        use steerbox::provider_adapter::ProviderErrorClass;

        struct FailReport(ProgressSubject);
        impl ProgressSink for FailReport {
            fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
                if event.subject == self.0 && event.status == ProgressStatus::Failed {
                    return Err(std::io::Error::other("private progress detail"));
                }
                Ok(())
            }
        }

        for subject in [ProgressSubject::Model, ProgressSubject::Step] {
            let fixture = Fixture::new(false);
            let mut exchange = Exchange::new(&fixture);
            exchange.fail_second = true;
            let mut args = fixture.args();
            args.extend(["--authorize-feedback".into(), "once".into()]);
            let cli_error = run_with(args.into_iter(), |prepared, _, events, calls| {
                let result = prepared.run_with_transport(
                    &exchange,
                    events,
                    calls.clone(),
                    FailReport(subject),
                );
                let error = result.as_ref().unwrap_err();
                let ProviderRunError::Controller(LoopControllerError::ModelCallAndProgressFailed {
                    original_error,
                    progress_error,
                }) = error
                else {
                    panic!("expected model and progress errors");
                };
                assert!(matches!(
                    original_error.as_ref(),
                    ModelAdapterError::Provider {
                        class: ProviderErrorClass::Upstream
                    }
                ));
                assert!(matches!(
                    progress_error.as_ref(),
                    LoopControllerError::ProgressReport(detail) if detail == "private progress detail"
                ));
                assert_eq!(
                    error.to_string(),
                    "model call failed and failure progress reporting failed"
                );
                assert_eq!(calls.read_failures().unwrap().len(), 1);
                result
            })
            .unwrap_err();
            assert_eq!(cli_error.to_string(), EXECUTION_FAILED);
            assert_eq!(exchange.requests.borrow().len(), 2);
            assert_edit(&fixture, "verified edit\n", LoopStatus::Failed);
        }
    }

    struct CancelAfterEdit(Option<UserCommandInbox>);

    impl ProgressSink for CancelAfterEdit {
        fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
            if event.subject == ProgressSubject::Model && event.status == ProgressStatus::Completed
            {
                if let Some(inbox) = self.0.take() {
                    let command = UserCommand::new(
                        "cancel",
                        "actor",
                        "project",
                        "goal",
                        "task",
                        "loop",
                        CommandKind::Cancel,
                        "cancel",
                        json!({}),
                    )
                    .unwrap();
                    inbox.submit(command).unwrap();
                }
            }
            Ok(())
        }
    }

    fn assert_edit(fixture: &Fixture, expected: &str, status: LoopStatus) {
        assert_eq!(fixture.contents("README.md"), expected);
        assert_eq!(fixture.contents("OTHER.md"), "untouched\n");
        let state = StateStore::load(fixture.config.state_path()).unwrap();
        assert_eq!(state.loop_run("loop").unwrap().status, status);
        let events = EventLog::open(fixture.config.events_path())
            .unwrap()
            .read_all()
            .unwrap();
        let count = |kind: &str| events.iter().filter(|e| e.event_type == kind).count();
        assert_eq!(count("model_action_started"), 1);
        assert_eq!(
            count("loop_completed"),
            usize::from(status == LoopStatus::Completed)
        );
    }

    #[test]
    fn feedback_requires_separate_once_and_write_grants() {
        let fixture = Fixture::new(false);
        let mut args = fixture.args();
        args.extend(["--authorize-feedback".into(), "once".into()]);
        assert!(parse(args.clone().into_iter(), true).is_ok());
        let mut duplicate = args.clone();
        duplicate.extend(["--authorize-feedback".into(), "once".into()]);
        assert!(parse(duplicate.into_iter(), true).is_err());
        let mut invalid = args.clone();
        *invalid.last_mut().unwrap() = "always".into();
        assert!(parse(invalid.into_iter(), true).is_err());
        let pos = args
            .iter()
            .position(|v| v == "--authorize-markdown")
            .unwrap();
        args.drain(pos..pos + 2);
        assert!(parse(args.clone().into_iter(), true).is_err());
        assert!(parse(args.into_iter(), false).is_err());
    }

    #[test]
    fn feedback_sends_only_verification_metadata_and_projects_success() {
        let fixture = Fixture::new(false);
        let exchange = Exchange::new(&fixture);
        exchange.run(&fixture, false).unwrap();
        let requests = exchange.requests.borrow();
        assert_eq!(requests.len(), 2);
        let body = requests[1].to_string();
        for marker in [
            "synthetic hidden objective",
            "synthetic hidden observation",
            fixture.workspace.to_str().unwrap(),
            "README.md",
            "verified edit",
            "untrusted model summary",
        ] {
            assert!(
                !body.contains(marker),
                "unexpected feedback input: {marker}"
            );
        }
        let mut users = requests[1]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "user");
        let user: Value =
            serde_json::from_str(users.next().unwrap()["content"].as_str().unwrap()).unwrap();
        assert!(users.next().is_none());
        let observation: Value =
            serde_json::from_str(user["observation"].as_str().unwrap()).unwrap();
        assert_eq!(
            observation,
            json!({
                "write_status":"written", "verification_status":"passed",
                "content_hash_matches":true, "missing_local_links":0
            })
        );
        assert_edit(&fixture, "verified edit\n", LoopStatus::Completed);
        let calls = ModelCallStore::open(fixture.config.model_calls_path())
            .unwrap()
            .read_all()
            .unwrap();
        assert_eq!(calls.len(), 2);
        assert_ne!(calls[0].model_call_id, calls[1].model_call_id);
        assert!(calls
            .iter()
            .all(|call| call.model_id == "fixture-model" && call.task_run_id == "task"));
        let summary = provider_markdown_summary(&fixture.config, "loop", "task")
            .unwrap()
            .unwrap();
        assert_eq!(summary.status, MarkdownResultStatus::Success);
        assert_eq!(
            summary.feedback_status,
            Some(MarkdownFeedbackStatus::Completed)
        );
        assert!(summary.verification_sequence.is_some());
    }

    #[test]
    fn feedback_reports_unchanged_when_the_edit_is_a_noop() {
        let fixture = Fixture::new(false);
        let mut exchange = Exchange::new(&fixture);
        exchange.first.action["action"]["parameters"]["replacement"] = json!("before\n");
        exchange.run(&fixture, false).unwrap();
        let requests = exchange.requests.borrow();
        assert_eq!(requests.len(), 2);
        let user: Value =
            serde_json::from_str(requests[1]["messages"][2]["content"].as_str().unwrap()).unwrap();
        let observation: Value =
            serde_json::from_str(user["observation"].as_str().unwrap()).unwrap();
        assert_eq!(observation["write_status"], "unchanged");
        assert_edit(&fixture, "before\n", LoopStatus::Completed);
    }

    #[test]
    fn feedback_rejects_another_edit_or_nonterminal_decision() {
        for decision in ["complete_loop", "request_human", "continue_observation"] {
            let fixture = Fixture::new(false);
            let mut exchange = Exchange::new(&fixture);
            if decision == "complete_loop" {
                exchange.second = exchange.first.action.clone();
                let action = &mut exchange.second["action"];
                action["action_id"] = json!("edit-2");
                action["parameters"]["expected"] = json!("verified edit\n");
                action["parameters"]["replacement"] = json!("unauthorized edit\n");
            } else {
                exchange.second["decision"] = json!(decision);
            }
            exchange.run(&fixture, false).unwrap_err();
            assert_eq!(exchange.requests.borrow().len(), 2);
            assert_edit(&fixture, "verified edit\n", LoopStatus::Failed);
            let report = provider_markdown_summary(&fixture.config, "loop", "task")
                .unwrap()
                .unwrap();
            assert_eq!(report.feedback_status, Some(MarkdownFeedbackStatus::Failed));
            assert!(report.verification_sequence.is_some());
        }
    }

    #[test]
    fn feedback_stops_at_reported_token_limit() {
        let mut fixture = Fixture::new(false);
        // The first reply reports three input and two output tokens.
        fixture.config.reported_token_limit = Some(5);
        fixture
            .config
            .write_json(fixture.config.config_path())
            .unwrap();
        let exchange = Exchange::new(&fixture);
        exchange.run(&fixture, false).unwrap_err();
        assert_eq!(exchange.requests.borrow().len(), 1);
        assert_edit(&fixture, "verified edit\n", LoopStatus::Failed);
    }

    #[test]
    fn feedback_skips_summary_after_rejected_first_action() {
        let fixture = Fixture::new(false);
        let mut exchange = Exchange::new(&fixture);
        exchange.first.action["action"]["parameters"]["path"] = json!("OTHER.md");
        exchange.run(&fixture, false).unwrap_err();
        assert_eq!(exchange.requests.borrow().len(), 1);
        assert_eq!(fixture.contents("README.md"), "before\n");
        assert_eq!(fixture.contents("OTHER.md"), "untouched\n");
        assert!(!fixture.config.checkpoints_path().exists());
        assert!(!fixture.config.side_effects_path().exists());
    }

    #[test]
    fn feedback_skips_summary_after_failed_verification() {
        let fixture = Fixture::new(false);
        let mut exchange = Exchange::new(&fixture);
        let broken = "[missing](missing.md)\n";
        exchange.first.action["action"]["parameters"]["replacement"] = json!(broken);
        exchange.run(&fixture, false).unwrap_err();
        assert_eq!(exchange.requests.borrow().len(), 1);
        assert_edit(&fixture, broken, LoopStatus::Failed);
    }

    #[test]
    fn feedback_cancel_after_verified_edit_prevents_second_send() {
        let fixture = Fixture::new(false);
        let exchange = Exchange::new(&fixture);
        exchange.run(&fixture, true).unwrap_err();
        assert_eq!(exchange.requests.borrow().len(), 1);
        assert_edit(&fixture, "verified edit\n", LoopStatus::Cancelled);
        let report = provider_markdown_summary(&fixture.config, "loop", "task")
            .unwrap()
            .unwrap();
        assert_eq!(
            report.feedback_status,
            Some(MarkdownFeedbackStatus::Skipped)
        );
    }
}

#[test]
fn markdown_summary_checks_explicit_verification_reference_and_legacy_history() {
    use steerbox::execution_query::{provider_markdown_summary, MarkdownResultStatus};

    let fixture = Fixture::new(false);
    fixture
        .run(SyntheticTransport::new(&fixture.workspace, "after\n"))
        .unwrap();
    let summary = || {
        provider_markdown_summary(&fixture.config, "loop", "task")
            .unwrap()
            .unwrap()
    };
    let path = fixture.config.events_path();
    let mut events = EventLog::open(&path).unwrap().read_all().unwrap();
    let sequence = events
        .iter()
        .find(|event| event.event_type == "tool_call_completed")
        .unwrap()
        .sequence_no
        .unwrap();
    let index = events
        .iter()
        .position(|event| event.event_type == "model_action_verified")
        .unwrap();
    assert_eq!(events[index].payload["verification_sequence"], sequence);
    assert_eq!(summary().status, MarkdownResultStatus::Success);
    for reference in [Some(json!(sequence + 1)), Some(Value::Null), None] {
        let payload = events[index].payload.as_object_mut().unwrap();
        if let Some(value) = &reference {
            payload.insert("verification_sequence".into(), value.clone());
        } else {
            payload.remove("verification_sequence");
        }
        let mut history = Vec::new();
        for event in &events {
            serde_json::to_writer(&mut history, event).unwrap();
            history.push(b'\n');
        }
        fs::write(&path, history).unwrap();
        let report = summary();
        if reference.is_some() {
            assert_eq!(report.status, MarkdownResultStatus::Partial);
            assert_eq!(report.verification_sequence, None);
        } else {
            assert_eq!(report.status, MarkdownResultStatus::Success);
            assert_eq!(report.verification_sequence, Some(sequence));
        }
    }
}

#[test]
fn markdown_cli_both_protocols_edit_once_verify_and_project_correlated_state() {
    for anthropic in [false, true] {
        let fixture = Fixture::new(anthropic);
        let transport = SyntheticTransport::new(&fixture.workspace, "after\n");
        let sends = transport.sends.clone();
        let summary = fixture.run(transport).unwrap();
        assert_eq!(
            summary,
            "decision=CompleteLoop loop_status=Completed scope=markdown"
        );
        assert_eq!(sends.get(), 1);
        assert_eq!(fixture.contents("README.md"), "after\n");
        assert_eq!(fixture.contents("OTHER.md"), "untouched\n");
        let state = StateStore::load(fixture.config.state_path()).unwrap();
        let run = state.loop_run("loop").unwrap();
        assert_eq!(run.status, LoopStatus::Completed);
        assert_eq!(run.task_run_id, "task");
        assert_eq!(run.goal_id, "goal");
        let events = EventLog::open(fixture.config.events_path())
            .unwrap()
            .read_all()
            .unwrap();
        assert!(events
            .iter()
            .any(|event| event.event_type == "loop_completed"));
        for event in &events {
            assert_eq!(event.project_id.as_deref(), Some("project"));
            assert_eq!(event.goal_id.as_deref(), Some("goal"));
            assert_eq!(event.loop_run_id.as_deref(), Some("loop"));
            assert_eq!(event.task_run_id.as_deref(), Some("task"));
        }
        let calls = ModelCallStore::open(fixture.config.model_calls_path())
            .unwrap()
            .read_all()
            .unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].verification_status, "passed");
        assert_eq!(calls[0].task_run_id, "task");
        assert!(fixture.config.checkpoints_path().is_file());
        assert!(fixture.config.side_effects_path().is_file());
    }
}

#[test]
fn markdown_cli_tail_verification_failure_does_not_complete_or_rollback() {
    for anthropic in [false, true] {
        let fixture = Fixture::new(anthropic);
        let replacement = format!("{}\n[missing](missing.md)\n", "x".repeat(17 * 1024));
        let transport = SyntheticTransport::new(&fixture.workspace, &replacement);
        let sends = transport.sends.clone();
        assert_eq!(
            fixture.run(transport).unwrap_err().to_string(),
            EXECUTION_FAILED
        );
        assert_eq!(sends.get(), 1);
        assert_eq!(fixture.contents("README.md"), replacement);
        let state = StateStore::load(fixture.config.state_path()).unwrap();
        assert_eq!(state.loop_run("loop").unwrap().status, LoopStatus::Failed);
        let events = EventLog::open(fixture.config.events_path())
            .unwrap()
            .read_all()
            .unwrap();
        assert!(!events
            .iter()
            .any(|event| event.event_type == "loop_completed"));
        let calls = ModelCallStore::open(fixture.config.model_calls_path())
            .unwrap()
            .read_all()
            .unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].verification_status, "failed");
    }
}

#[test]
fn markdown_cli_reused_identity_never_sends_a_second_model_request() {
    for anthropic in [false, true] {
        let fixture = Fixture::new(anthropic);
        fixture
            .run(SyntheticTransport::new(&fixture.workspace, "after\n"))
            .unwrap();
        let history = fs::read(fixture.config.events_path()).unwrap();
        let transport = SyntheticTransport::new(&fixture.workspace, "not permitted\n");
        let sends = transport.sends.clone();
        assert_eq!(
            fixture.run(transport).unwrap_err().to_string(),
            EXECUTION_FAILED
        );
        assert_eq!(sends.get(), 0);
        assert_eq!(fixture.contents("README.md"), "after\n");
        assert_eq!(fs::read(fixture.config.events_path()).unwrap(), history);
    }
}

#[test]
fn markdown_cli_corrupt_event_or_model_history_never_sends() {
    for anthropic in [false, true] {
        for model_history in [false, true] {
            let fixture = Fixture::new(anthropic);
            let path = if model_history {
                fixture.config.model_calls_path()
            } else {
                fixture.config.events_path()
            };
            fs::write(&path, "untrusted-invalid-history\n").unwrap();
            let transport = SyntheticTransport::new(&fixture.workspace, "after\n");
            let sends = transport.sends.clone();
            assert_eq!(
                fixture.run(transport).unwrap_err().to_string(),
                EXECUTION_FAILED
            );
            assert_eq!(sends.get(), 0);
            assert_eq!(fixture.contents("README.md"), "before\n");
            assert_eq!(
                fs::read_to_string(path).unwrap(),
                "untrusted-invalid-history\n"
            );
        }
    }
}

#[test]
fn markdown_cli_rejects_outside_scope_wrong_verifier_and_nonterminal_actions() {
    for anthropic in [false, true] {
        for violation in 0..4 {
            let fixture = Fixture::new(anthropic);
            let mut transport = SyntheticTransport::new(&fixture.workspace, "after\n");
            match violation {
                0 => {
                    transport.action["action"]["parameters"]["path"] = json!("OTHER.md");
                    transport.action["action"]["path_scope"]["allowed_paths"] = json!(["OTHER.md"]);
                    transport.action["action"]["verification"]["parameters"]["path"] =
                        json!("OTHER.md");
                }
                1 => {
                    transport.action["action"]["verification"]["parameters"]["path"] =
                        json!("OTHER.md")
                }
                2 => transport.action["decision"] = json!("continue_observation"),
                _ => {
                    transport.action.as_object_mut().unwrap().remove("action");
                }
            }
            let sends = transport.sends.clone();
            let message = fixture.run(transport).unwrap_err().to_string();
            if violation <= 1 {
                let log = EventLog::open(fixture.config.events_path()).unwrap();
                let snapshot = steerbox::execution_query::ExecutionQuery::from_event_log(&log)
                    .unwrap()
                    .surface_snapshot("loop")
                    .unwrap();
                let mut failed = snapshot
                    .events
                    .iter()
                    .filter(|e| e.event_type == "model_call_failed");
                let seq = failed.next().unwrap().sequence_no.unwrap();
                assert!(failed.next().is_none());
                assert_eq!(
                    message,
                    format!("Markdown action rejected; audit_seq={seq}")
                );
                assert!(!fixture.config.tool_calls_path().exists());
                assert!(!fixture.config.checkpoints_path().exists());
            } else {
                assert_eq!(message, EXECUTION_FAILED);
            }
            assert_eq!(sends.get(), 1);
            assert_eq!(fixture.contents("README.md"), "before\n");
            assert_eq!(fixture.contents("OTHER.md"), "untouched\n");
        }
    }
}

#[test]
fn markdown_rejection_reference_requires_exact_event_and_successful_projection() {
    for case in [
        "wrong_sequence",
        "wrong_error",
        "wrong_call",
        "wrong_attempt",
        "wrong_step",
        "wrong_aggregate",
        "wrong_start_step",
        "missing_quality",
        "missing_loop_failure",
        "unsealed_receipt",
        "missing_receipt",
        "projection",
    ] {
        let fixture = Fixture::new(false);
        let mut transport = SyntheticTransport::new(&fixture.workspace, "private draft");
        transport.action["action"]["verification"]["parameters"]["path"] = json!("OTHER.md");
        let sends = transport.sends.clone();
        let error = run_with(fixture.args().into_iter(), |prepared, _, events, calls| {
            let mut error = execute(prepared, events, calls, transport, false).unwrap_err();
            let ProviderRunError::Controller(LoopControllerError::MarkdownActionRejected {
                audit_seq,
                cause,
            }) = &mut error
            else {
                panic!("expected an audited refusal")
            };
            match case {
                "wrong_sequence" => *audit_seq -= 1,
                "wrong_error" => *cause = steerbox::model_adapter::ModelAdapterError::EmptyModelId,
                "wrong_call"
                | "wrong_attempt"
                | "wrong_step"
                | "wrong_aggregate"
                | "wrong_start_step"
                | "missing_quality"
                | "missing_loop_failure" => {
                    let path = fixture.config.events_path();
                    let mut history = EventLog::read_existing(&path).unwrap();
                    let entry = &mut history[*audit_seq as usize - 1];
                    assert_eq!(entry.event_type, "model_call_failed");
                    match case {
                        "wrong_call" => entry.payload["model_call_id"] = json!("call-loop-step-2"),
                        "wrong_attempt" => entry.attempt_id = Some("loop:attempt:retry:1".into()),
                        "wrong_step" => entry.step_id = Some("step-2".into()),
                        "wrong_aggregate" => entry.aggregate_id = "foreign-loop".into(),
                        "missing_quality" | "missing_loop_failure" => {
                            let kind = if case == "missing_quality" {
                                "model_quality_assessed"
                            } else {
                                "loop_failed"
                            };
                            let event = history.iter_mut().find(|e| e.event_type == kind).unwrap();
                            event.event_type = "unrelated_event".into();
                        }
                        _ => {
                            let start = history
                                .iter_mut()
                                .find(|e| e.event_type == "model_call_started")
                                .unwrap();
                            start.step_id = Some("step-2".into());
                        }
                    }
                    let mut bytes = Vec::new();
                    for event in history {
                        serde_json::to_writer(&mut bytes, &event).unwrap();
                        bytes.push(b'\n');
                    }
                    fs::write(path, bytes).unwrap();
                }
                "unsealed_receipt" => {
                    let paths =
                        ModelCallStore::storage_paths_for(fixture.config.model_calls_path());
                    let mut bytes = fs::read(&paths[1]).unwrap();
                    assert_eq!(bytes.pop(), Some(b'\n'));
                    fs::write(&paths[1], bytes).unwrap();
                }
                "missing_receipt" => {
                    let paths =
                        ModelCallStore::storage_paths_for(fixture.config.model_calls_path());
                    fs::rename(&paths[1], paths[1].with_extension("saved")).unwrap();
                }
                _ => fs::create_dir(fixture.config.state_path()).unwrap(),
            }
            Err(error)
        })
        .unwrap_err();
        let message = error.to_string();
        if case == "projection" {
            assert_eq!(message, format!("{EXECUTION_FAILED}; cause=markdown_action_rejected close_failed=false projection_failed=true"));
        } else {
            assert_eq!(message, EXECUTION_FAILED, "{case}");
        }
        assert_eq!(sends.get(), 1);
        assert_eq!(fixture.contents("README.md"), "before\n");
    }
}

#[test]
fn markdown_cli_request_human_with_or_without_action_never_mutates_or_completes() {
    for anthropic in [false, true] {
        for include_action in [false, true] {
            let fixture = Fixture::new(anthropic);
            let mut transport = SyntheticTransport::new(&fixture.workspace, "after\n");
            transport.action["decision"] = json!("request_human");
            if !include_action {
                transport.action.as_object_mut().unwrap().remove("action");
            }
            let sends = transport.sends.clone();
            assert_eq!(
                fixture.run(transport).unwrap_err().to_string(),
                EXECUTION_FAILED
            );
            assert_eq!(sends.get(), 1);
            assert_eq!(fixture.contents("README.md"), "before\n");
            assert_eq!(fixture.contents("OTHER.md"), "untouched\n");
            assert!(!fixture.config.checkpoints_path().exists());
            assert!(!fixture.config.side_effects_path().exists());
            assert!(!fixture.config.tool_calls_path().exists());
            let state = StateStore::load(fixture.config.state_path()).unwrap();
            assert_eq!(state.loop_run("loop").unwrap().status, LoopStatus::Failed);
            let events = EventLog::open(fixture.config.events_path())
                .unwrap()
                .read_all()
                .unwrap();
            assert!(!events
                .iter()
                .any(|event| event.event_type == "loop_completed"));
            let calls = ModelCallStore::open(fixture.config.model_calls_path()).unwrap();
            assert!(calls.read_all().unwrap().is_empty());
            assert_eq!(calls.read_failures().unwrap().len(), 1);
        }
    }
}

#[test]
fn markdown_cli_real_verification_and_projection_failures_preserve_edit_and_execution_error() {
    for anthropic in [false, true] {
        let fixture = Fixture::new(anthropic);
        let replacement = "[missing](missing.md)\n";
        let transport = SyntheticTransport::new(&fixture.workspace, replacement);
        let sends = transport.sends.clone();
        let error = run_with(fixture.args().into_iter(), |prepared, _, events, calls| {
            let result = execute(prepared, events, calls, transport, anthropic);
            assert!(result.is_err());
            assert_eq!(fixture.contents("README.md"), replacement);
            fs::create_dir(fixture.config.state_path()).unwrap();
            result
        })
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("{EXECUTION_FAILED}; cause=workspace_action close_failed=false projection_failed=true")
        );
        assert_eq!(sends.get(), 1);
        assert_eq!(fixture.contents("README.md"), replacement);
        assert!(fixture.config.state_path().is_dir());
        assert_eq!(
            fs::read_dir(fixture.config.state_path()).unwrap().count(),
            0
        );
        let calls = ModelCallStore::open(fixture.config.model_calls_path())
            .unwrap()
            .read_all()
            .unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].verification_status, "failed");
        let events = EventLog::open(fixture.config.events_path())
            .unwrap()
            .read_all()
            .unwrap();
        assert!(events.iter().any(|event| event.event_type == "loop_failed"));
        assert!(!events
            .iter()
            .any(|event| event.event_type == "loop_completed"));
    }
}

#[test]
fn markdown_cli_post_execution_path_replacement_blocks_projection_without_rollback() {
    use std::os::unix::fs::symlink;

    for anthropic in [false, true] {
        for replace_runtime in [false, true] {
            let fixture = Fixture::new(anthropic);
            let runtime = fixture.config.events_path().parent().unwrap().to_path_buf();
            let moved = fixture._directory.path().join("moved-original");
            let decoy = fixture._directory.path().join("replacement-runtime");
            let transport = SyntheticTransport::new(&fixture.workspace, "after\n");
            let sends = transport.sends.clone();
            let error = run_with(fixture.args().into_iter(), |prepared, _, events, calls| {
                let result = execute(prepared, events, calls, transport, anthropic);
                assert!(result.is_ok());
                assert_eq!(fixture.contents("README.md"), "after\n");
                assert!(!fixture.config.state_path().exists());
                if replace_runtime {
                    fs::rename(&runtime, &moved).unwrap();
                    fs::create_dir(&decoy).unwrap();
                    fs::write(decoy.join("state.json"), "untrusted sentinel\n").unwrap();
                    symlink(&decoy, &runtime).unwrap();
                } else {
                    fs::rename(&fixture.workspace, &moved).unwrap();
                    fs::create_dir(&fixture.workspace).unwrap();
                    fs::write(
                        fixture.workspace.join("README.md"),
                        "replacement workspace\n",
                    )
                    .unwrap();
                }
                result
            })
            .unwrap_err();
            assert_eq!(error.to_string(), PROJECTION_FAILED);
            assert_eq!(sends.get(), 1);
            if replace_runtime {
                assert_eq!(fixture.contents("README.md"), "after\n");
                assert_eq!(
                    fs::read_to_string(decoy.join("state.json")).unwrap(),
                    "untrusted sentinel\n"
                );
                assert_eq!(fs::read_dir(&decoy).unwrap().count(), 1);
                assert!(!moved
                    .join(fixture.config.state_path().file_name().unwrap())
                    .exists());
            } else {
                assert_eq!(
                    fs::read_to_string(moved.join("README.md")).unwrap(),
                    "after\n"
                );
                assert_eq!(fixture.contents("README.md"), "replacement workspace\n");
                assert!(!fixture.config.state_path().exists());
            }
        }
    }
}

#[test]
fn markdown_cli_projection_refusal_after_success_is_not_reported_as_success() {
    let fixture = Fixture::new(false);
    let error = run_with(fixture.args().into_iter(), |prepared, _, events, calls| {
        let result = execute(
            prepared,
            events,
            calls,
            SyntheticTransport::new(&fixture.workspace, "after\n"),
            false,
        );
        assert!(result.is_ok());
        fs::create_dir(fixture.config.state_path()).unwrap();
        result
    })
    .unwrap_err();
    assert_eq!(error.to_string(), PROJECTION_FAILED);
    assert_eq!(fixture.contents("README.md"), "after\n");
    assert!(fixture.config.state_path().is_dir());
    assert_eq!(
        fs::read_dir(fixture.config.state_path()).unwrap().count(),
        0
    );
}

#[test]
fn markdown_cli_preserves_execution_classification_when_projection_also_fails() {
    let fixture = Fixture::new(false);
    let error = run_with(fixture.args().into_iter(), |_, _, _, _| {
        fs::create_dir(fixture.config.state_path()).unwrap();
        Err(ProviderRunError::TransportBuild)
    })
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        format!(
            "{EXECUTION_FAILED}; cause=transport_build close_failed=false projection_failed=true"
        )
    );
    assert!(fixture.config.state_path().is_dir());
    assert_eq!(fixture.contents("README.md"), "before\n");
}

#[test]
fn markdown_cli_reports_cancel_and_compound_errors_without_inner_text() {
    use steerbox::model_adapter::{DecisionOutputRejection, ModelAdapterError};
    let rejection = LoopControllerError::ModelAdapter(ModelAdapterError::DecisionOutputRejected {
        reason: DecisionOutputRejection::ActionRejected,
    });
    let error = ProviderRunError::Controller(LoopControllerError::StopConditionAuditFailed {
        original_error: Box::new(rejection),
        audit_error: Box::new(LoopControllerError::ProgressReport("private audit".into())),
    });
    assert_eq!(
        execution_failure(&error, false),
        format!("{EXECUTION_FAILED}; cause=markdown_action_rejected secondary=audit close_failed=false projection_failed=false")
    );
    assert_eq!(
        execution_failure(&ProviderRunError::IncompleteMarkdownRun, false),
        format!("{EXECUTION_FAILED}; cause=incomplete_decision close_failed=false projection_failed=false")
    );
    assert_eq!(
        execution_failure(&ProviderRunError::Cancelled, false),
        format!("{EXECUTION_FAILED}; cause=cancelled close_failed=false projection_failed=false")
    );
    let error = ProviderRunError::MarkdownRunAndCloseFailed {
        original_error: Box::new(ProviderRunError::Controller(
            LoopControllerError::WorkspaceToolExecution("private original".into()),
        )),
        close_error: Box::new(LoopControllerError::WorkspaceSnapshot(
            "private close".into(),
        )),
    };
    assert_eq!(
        execution_failure(&error, true),
        format!(
            "{EXECUTION_FAILED}; cause=workspace_action close_failed=true projection_failed=true"
        )
    );
}

#[test]
fn markdown_cli_append_requires_exclusive_one_shot_authorization() {
    let fixture = Fixture::new(false);
    let mut args = fixture.args();
    args.extend(["--append-only".into(), "once".into()]);
    let digest = source_sha256(b"before\n");
    for extra in [
        ["--append-only", "once"],
        ["--path", "OTHER.md"],
        ["--authorize-source-sha256", &digest],
        ["--authorize-feedback", "once"],
        ["--authorize-draft-correction", "once"],
        ["--authorize-snapshot", "once"],
        ["--authorize-repair", "once"],
    ] {
        let mut invalid = args.clone();
        invalid.extend(extra.map(String::from));
        assert!(parse(invalid.into_iter(), true).is_err(), "{extra:?}");
    }
    args.drain(8..10);
    assert!(parse(args.clone().into_iter(), true).is_err());
    assert!(parse(args.into_iter(), false).is_err());
    let mut only_append = SyntheticTransport::new(&fixture.workspace, "");
    only_append.action["action"]["parameters"] = json!({"path":"README.md","append":"next"});
    let sends = only_append.sends.clone();
    assert!(fixture.run(only_append).is_err());
    assert_eq!(sends.get(), 1);
    assert_eq!(fixture.contents("README.md"), "before\n");
}

#[test]
fn markdown_cli_append_stops_before_transport_on_cancel_or_zero_budget() {
    use steerbox::user_command_inbox::{CommandKind, UserCommand, UserCommandInbox};
    for cancel in [true, false] {
        let mut fixture = Fixture::new(false);
        if cancel {
            let command = UserCommand::new(
                "stop",
                "actor",
                "project",
                "goal",
                "task",
                "loop",
                CommandKind::Cancel,
                "stop",
                json!({}),
            )
            .unwrap();
            UserCommandInbox::open(fixture.config.commands_path())
                .submit(command)
                .unwrap();
        } else {
            fixture.config.reported_token_limit = Some(0);
            fixture
                .config
                .write_json(fixture.config.config_path())
                .unwrap();
        }
        let mut args = fixture.args();
        args.extend(["--append-only".into(), "once".into()]);
        let transport = SyntheticTransport::new(&fixture.workspace, "");
        let sends = transport.sends.clone();
        let mut invoked = false;
        run_with(args.into_iter(), |prepared, _, events, calls| {
            invoked = true;
            let result = execute(prepared, events, calls.clone(), transport, false);
            assert!(matches!(
                (cancel, &result),
                (true, Err(ProviderRunError::Cancelled))
                    | (
                        false,
                        Err(ProviderRunError::Controller(
                            LoopControllerError::ReportedTokenBudget(_)
                        ))
                    )
            ));
            assert!(calls.read_all().unwrap().is_empty());
            assert!(calls.read_failures().unwrap().is_empty());
            result
        })
        .unwrap_err();
        assert!(invoked);
        assert_eq!(sends.get(), 0);
        assert_eq!(fixture.contents("README.md"), "before\n");
    }
}

#[test]
fn markdown_cli_draft_correction_requires_explicit_compatible_grants() {
    let digest = "a".repeat(64);
    let parse_flags = |flags: &[&str], executing| {
        let args = [
            "config.json",
            "project",
            "goal",
            "loop",
            "task",
            "model",
            "objective",
            "observation",
            "--workspace",
            "/tmp/synthetic",
            "--path",
            "README.md",
        ]
        .into_iter()
        .chain(flags.iter().copied())
        .map(String::from);
        parse(args, executing)
    };
    let write = ["--authorize-markdown", "once"];
    let source = ["--authorize-source-sha256", digest.as_str()];
    let correction = ["--authorize-draft-correction", "once"];
    let feedback = ["--authorize-feedback", "once"];
    for flags in [[write, source, correction], [correction, source, write]] {
        let parsed = parse_flags(&flags.concat(), true).unwrap();
        assert!(parsed.draft_correction);
        assert!(!parsed.feedback);
        assert_eq!(parsed.source_digest.as_deref(), Some(digest.as_str()));
    }
    let ordinary = parse_flags(&[write, source].concat(), true).unwrap();
    assert!(!ordinary.draft_correction);
    let summary = parse_flags(&[write, source, feedback].concat(), true).unwrap();
    assert!(summary.feedback && !summary.draft_correction);
    for flags in [
        [write, correction].concat(),
        [source, correction].concat(),
        [write, source, correction, correction].concat(),
        [write, source, correction, feedback].concat(),
        [write, source, feedback, correction].concat(),
        [write, source, [correction[0], "always"]].concat(),
        [write, source, correction, ["--path", "OTHER.md"]].concat(),
    ] {
        assert!(parse_flags(&flags, true).is_err(), "{flags:?}");
    }
    assert!(parse_flags(&correction, false).is_err());
}

#[test]
fn markdown_cli_source_requires_one_path_and_explicit_write_authorization() {
    let fixture = Fixture::new(false);
    let flag = "--authorize-source-sha256";
    let digest = source_sha256(b"before\n");
    let mut args = fixture.args();
    args.extend([flag.into(), digest.clone()]);
    let mut without_write = fixture.args();
    without_write.drain(8..10);
    preflight(without_write.clone().into_iter()).unwrap();
    without_write.extend([flag.into(), digest.clone()]);
    assert_eq!(
        preflight(without_write.clone().into_iter())
            .unwrap_err()
            .to_string(),
        INVALID
    );
    assert_source_rejected(&fixture, without_write);
    for extra in [["--path", "OTHER.md"], [flag, &digest]] {
        let mut invalid = args.clone();
        invalid.extend(extra.map(String::from));
        assert_source_rejected(&fixture, invalid);
    }
    for invalid in [
        String::new(),
        "a".repeat(63),
        "a".repeat(65),
        digest.to_ascii_uppercase(),
        "g".repeat(64),
        format!("sha256:{digest}"),
    ] {
        let mut args = fixture.args();
        args.extend([flag.into(), invalid]);
        assert!(parse(args.clone().into_iter(), true).is_err());
        assert_source_rejected(&fixture, args);
    }
}

fn source_sha256(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}

fn assert_source_rejected(fixture: &Fixture, args: Vec<String>) {
    let target = fixture.workspace.join("README.md");
    let before = fs::read(&target).unwrap();
    let error = run_with(args.into_iter(), |_, _, _, _| {
        panic!("rejected source reached execution")
    })
    .unwrap_err();
    assert!(!error.to_string().contains("synthetic-private-marker"));
    assert_eq!(fs::read(target).unwrap(), before);
    assert_eq!(fixture.contents("OTHER.md"), "untouched\n");
    assert!(!fixture.config.events_path().exists());
    assert!(!fixture.config.model_calls_path().exists());
    assert!(!fixture.config.state_path().exists());
}

#[test]
fn markdown_cli_source_rejects_changed_sensitive_invalid_and_oversized_bytes() {
    let fixture = Fixture::new(false);
    let target = fixture.workspace.join("README.md");
    let mut stale = fixture.args();
    stale.extend([
        "--authorize-source-sha256".into(),
        source_sha256(b"before\n"),
    ]);
    fs::write(&target, b"before\r\n").unwrap();
    assert_source_rejected(&fixture, stale);

    for bytes in [
        b"password=synthetic-private-marker\n".to_vec(),
        b"invalid \xff\n".to_vec(),
        vec![b'x'; 16 * 1024 + 1],
    ] {
        fs::write(&target, &bytes).unwrap();
        let mut args = fixture.args();
        args.extend(["--authorize-source-sha256".into(), source_sha256(&bytes)]);
        assert_source_rejected(&fixture, args);
    }
}

#[test]
fn markdown_cli_source_accepts_raw_digest_at_limit_without_credentials() {
    let fixture = Fixture::new(false);
    let target = fixture.workspace.join("README.md");
    let mut bytes = vec![b'x'; 16 * 1024 - 2];
    bytes.extend_from_slice(b"\r\n");
    fs::write(&target, &bytes).unwrap();
    let mut args = fixture.args();
    args.extend(["--authorize-source-sha256".into(), source_sha256(&bytes)]);
    let reached = Cell::new(false);
    run_with(args.into_iter(), |_, credentials, _, _| {
        assert!(matches!(credentials, CliCredentialResolver::Unconfigured));
        reached.set(true);
        Err(ProviderRunError::TransportBuild)
    })
    .unwrap_err();
    assert!(reached.get());
    assert_eq!(fs::read(target).unwrap(), bytes);
    assert_eq!(fixture.contents("OTHER.md"), "untouched\n");
}

#[test]
fn markdown_cli_selects_credentials_without_resolving_environment() {
    let fixture = Fixture::new(false);
    let defaults = parse(fixture.args().into_iter(), true).unwrap();
    assert!(matches!(
        defaults.credentials,
        CliCredentialResolver::Unconfigured
    ));
    let mut args = fixture.args();
    args.extend(["--credential-source".into(), "env".into()]);
    let parsed = parse(args.clone().into_iter(), true).unwrap();
    assert!(matches!(
        parsed.credentials,
        CliCredentialResolver::Environment
    ));
    let visited = Cell::new(false);
    let error = run_with(args.into_iter(), |_, credentials, _, _| {
        assert!(matches!(credentials, CliCredentialResolver::Environment));
        visited.set(true);
        Err(ProviderRunError::TransportBuild)
    })
    .unwrap_err();
    assert!(visited.get());
    assert_eq!(error.to_string(), EXECUTION_FAILED);
}

#[test]
fn markdown_cli_parser_accepts_interleaved_flags_and_rejects_scope_escalation() {
    let fixture = Fixture::new(false);
    let mut positional = fixture.args();
    positional.truncate(8);
    let workspace = fixture.workspace.to_str().unwrap();
    let mut valid = positional.clone();
    valid.extend(
        [
            "--path",
            "README.md",
            "--credential-source",
            "env",
            "--authorize-markdown",
            "once",
            "--path",
            "OTHER.md",
            "--workspace",
            workspace,
        ]
        .map(String::from),
    );
    let parsed = parse(valid.into_iter(), true).unwrap();
    assert_eq!(parsed.paths, ["README.md", "OTHER.md"]);
    assert_eq!(parsed.workspace, fixture.workspace);
    assert!(matches!(
        parsed.credentials,
        CliCredentialResolver::Environment
    ));
    for suffix in [
        vec!["--credential-source", "env"],
        vec!["--authorize-markdown", "once"],
        vec!["--approved", "true"],
        vec!["--mode", "AutonomousLoop"],
        vec!["--max-iterations", "2"],
        vec!["--path", "README.md"],
        vec!["--workspace", workspace],
        vec!["--credential-source", "file"],
        vec!["--path", "../README.md"],
        vec!["--path", "/README.md"],
        vec!["--path", "a\\b.md"],
        vec!["--path", "a\nb.md"],
        vec!["--path", "a//b.md"],
        vec!["--path", "a.txt"],
        vec!["--path"],
    ] {
        let mut args = fixture.args();
        if suffix == ["--credential-source", "env"] {
            args.extend(["--credential-source".into(), "env".into()]);
        }
        args.extend(suffix.into_iter().map(String::from));
        assert!(parse(args.into_iter(), true).is_err());
    }
    for suffix in [vec![], vec!["--authorize-markdown", "always"]] {
        let mut args = positional.clone();
        args.extend(["--workspace", workspace, "--path", "README.md"].map(String::from));
        args.extend(suffix.into_iter().map(String::from));
        assert!(parse(args.into_iter(), true).is_err());
    }
    assert!(parse(fixture.args().into_iter(), false).is_err());
    let mut preflight = positional;
    preflight.extend(
        [
            "--workspace",
            workspace,
            "--path",
            "README.md",
            "--credential-source",
            "env",
        ]
        .map(String::from),
    );
    assert!(parse(preflight.into_iter(), false).is_err());
}

#[derive(Clone)]
struct RecordingSink(Rc<RefCell<Vec<ProgressEvent>>>);

impl ProgressSink for RecordingSink {
    fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
        self.0.borrow_mut().push(event);
        Ok(())
    }
}

#[test]
fn markdown_cli_metadata_progress_discards_untrusted_identity_summary_and_counts() {
    let captured = Rc::new(RefCell::new(Vec::new()));
    let mut sink = MetadataProgress(RecordingSink(captured.clone()));
    sink.report(ProgressEvent {
        subject: ProgressSubject::Model,
        subject_id: "malicious-id\nendpoint-and-secret-marker".into(),
        status: ProgressStatus::Failed,
        summary: Some("malicious tool payload and model response".into()),
        progress: Some((123, 456)),
    })
    .unwrap();
    let events = captured.borrow();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].subject, ProgressSubject::Model);
    assert_eq!(events[0].status, ProgressStatus::Failed);
    assert_eq!(events[0].subject_id, "bounded-markdown");
    assert_eq!(events[0].summary, None);
    assert_eq!(events[0].progress, None);
}

#[test]
fn fallback_preflight_validates_model_binding_without_creating_runtime_files() {
    let fixture = Fixture::new(false);
    let mut config: Value =
        serde_json::from_str(&fs::read_to_string(fixture.config.config_path()).unwrap()).unwrap();
    config["model_profiles"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "model_id":"fallback-model",
            "provider":"openai-compatible",
            "endpoint":"https://synthetic.example.test/v1",
            "auth_ref":"env:SYNTHETIC_MARKDOWN_CLI_NOT_CONFIGURED",
            "capabilities":["text"]
        }));
    let config = RuntimeConfig::from_json_str(&config.to_string()).unwrap();
    config.write_json(config.config_path()).unwrap();
    let before = fs::read(fixture.workspace.join("README.md")).unwrap();
    let mut args = fixture.args();
    let position = args
        .iter()
        .position(|arg| arg == "--authorize-markdown")
        .unwrap();
    args.drain(position..position + 2);
    args.extend(["--fallback-model".into(), "fallback-model".into()]);
    let result = preflight(args.into_iter()).unwrap();
    assert!(result.contains("fallback_model=checked"), "{result}");
    assert_eq!(
        fs::read(fixture.workspace.join("README.md")).unwrap(),
        before
    );
    assert_eq!(fixture.contents("OTHER.md"), "untouched\n");
    for path in [
        config.events_path(),
        config.model_calls_path(),
        config.state_path(),
        config.commands_path(),
    ] {
        assert!(!path.exists(), "preflight created {path:?}");
    }
    let mut invalid = fixture.args();
    let position = invalid
        .iter()
        .position(|arg| arg == "--authorize-markdown")
        .unwrap();
    invalid.drain(position..position + 2);
    invalid.extend(["--fallback-model".into(), "fixture-model".into()]);
    assert!(preflight(invalid.into_iter()).is_err());
    assert!(!config.events_path().exists());
}

struct CliFailingTransport {
    status: u16,
    sends: Cell<usize>,
}

impl ProviderTransport for &CliFailingTransport {
    fn send(
        &self,
        _: &str,
        auth_ref: Option<&str>,
        _: &str,
        _: Duration,
        streaming: bool,
    ) -> Result<TransportResponse, TransportError> {
        self.sends.set(self.sends.get() + 1);
        assert!(!streaming);
        assert!(auth_ref.is_some());
        Ok(TransportResponse::body(self.status, "{}"))
    }
}

struct CliAnthropicActionTransport<'a> {
    content: &'a str,
    sends: Cell<usize>,
}

impl AnthropicTransport for &CliAnthropicActionTransport<'_> {
    fn send(
        &self,
        _: &str,
        headers: &AnthropicHeaders,
        _: &str,
        _: Duration,
        streaming: bool,
    ) -> Result<TransportResponse, AnthropicTransportError> {
        self.sends.set(self.sends.get() + 1);
        assert!(!streaming);
        assert!(headers.api_key_ref.is_some());
        Ok(TransportResponse::body(
            200,
            json!({
                "id":"cli-fallback","type":"message","role":"assistant",
                "model":"fallback-model",
                "content":[{"type":"text","text":self.content}],
                "stop_reason":"end_turn",
                "usage":{"input_tokens":3,"output_tokens":2}
            })
            .to_string(),
        ))
    }
}

#[test]
fn cli_fallback_flag_reaches_the_runtime_fallback_path() {
    let fixture = Fixture::new(false);
    let mut config: Value =
        serde_json::from_str(&fs::read_to_string(fixture.config.config_path()).unwrap()).unwrap();
    config["model_profiles"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "model_id":"fallback-model",
            "provider":"relay-anthropic",
            "endpoint_protocol":"anthropic-messages",
            "endpoint":"https://anthropic.example.test/v1",
            "auth_ref":"env:SYNTHETIC_MARKDOWN_CLI_FALLBACK",
            "capabilities":["text"]
        }));
    let config = RuntimeConfig::from_json_str(&config.to_string()).unwrap();
    config.write_json(config.config_path()).unwrap();
    let content = json!({
        "decision":"complete_loop","summary":"fallback edit",
        "action":{"schema_version":1,"action_id":"fallback-cli-edit","tool_id":"edit_markdown",
            "parameters":{"path":"README.md","expected":"before\n","replacement":"after\n"},
            "path_scope":{"root":fixture.workspace,"allowed_paths":["README.md"]},
            "verification":{"verifier_tool_id":"markdown_link_check","parameters":{"path":"README.md"}}}
    })
    .to_string();
    let mut args = fixture.args();
    args.extend(["--fallback-model".into(), "fallback-model".into()]);
    let primary = CliFailingTransport {
        status: 503,
        sends: Cell::new(0),
    };
    let fallback = CliAnthropicActionTransport {
        content: &content,
        sends: Cell::new(0),
    };
    let output = run_with(args.into_iter(), |prepared, _, events, calls| {
        prepared.run_with_fallback_transports(
            &primary,
            &fallback,
            events,
            calls,
            StreamReporter::new(Vec::new()),
        )
    })
    .unwrap();
    assert!(output.contains("loop_status=Completed"), "{output}");
    assert_eq!(
        fixture.contents("README.md"),
        "after
"
    );
    assert_eq!(primary.sends.get(), 1);
    assert_eq!(fallback.sends.get(), 1);
    let calls = ModelCallStore::open(fixture.config.model_calls_path()).unwrap();
    assert_eq!(calls.read_all().unwrap().len(), 1);
    assert_eq!(calls.read_failures().unwrap().len(), 1);
}
