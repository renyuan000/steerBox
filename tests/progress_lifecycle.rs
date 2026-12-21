use std::cell::RefCell;
use std::io::{self, Write};
use std::rc::Rc;

use steerbox::provider_adapter::ProviderStreamEvent;
use steerbox::stream_reporter::{
    report_provider_stream, ProgressEvent, ProgressSink, ProgressStatus, ProgressSubject,
    ProviderStreamLifecycle, StreamReporter,
};

#[derive(Default)]
struct Buffer {
    pending: Vec<u8>,
    frames: Vec<Vec<u8>>,
}

#[derive(Clone, Default)]
struct Probe(Rc<RefCell<Buffer>>);

impl Write for Probe {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.borrow_mut().pending.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut buffer = self.0.borrow_mut();
        let frame = std::mem::take(&mut buffer.pending);
        buffer.frames.push(frame);
        Ok(())
    }
}

impl Probe {
    fn expect(&self, lines: &[&str]) {
        let mut buffer = self.0.borrow_mut();
        assert!(buffer.pending.is_empty(), "unflushed output");
        assert_eq!(buffer.frames.len(), lines.len(), "wrong flush count");
        for (frame, line) in buffer.frames.drain(..).zip(lines) {
            assert_eq!(String::from_utf8(frame).unwrap(), format!("{line}\n"));
        }
    }
}

#[test]
fn every_visible_subject_and_status_flushes_exactly_one_complete_line() {
    use ProgressStatus::*;
    use ProgressSubject::*;
    let probe = Probe::default();
    let mut reporter = StreamReporter::new(probe.clone());
    for (subject, label) in [
        (Loop, "loop"),
        (Step, "step"),
        (Model, "model"),
        (Tool, "tool"),
        (Action, "action"),
    ] {
        for (status, state) in [
            (Started, "started"),
            (Progress, "progress"),
            (Paused, "paused"),
            (Resumed, "resumed"),
            (Completed, "completed"),
            (Failed, "failed"),
            (Cancelled, "cancelled"),
        ] {
            reporter
                .report(ProgressEvent {
                    subject,
                    subject_id: format!("{label}-1"),
                    status,
                    summary: None,
                    progress: Some((1, 2)),
                })
                .unwrap();
            probe.expect(&[&format!("{label} {label}-1 {state} [1/2]")]);
        }
    }
    reporter.set_enabled(false);
    reporter.started(Action, "action-1", None, None).unwrap();
    probe.expect(&[]);
    reporter.set_enabled(true);
    let error = reporter
        .report(ProgressEvent {
            subject: Action,
            subject_id: "action-1".into(),
            status: Progress,
            summary: None,
            progress: Some((3, 2)),
        })
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    probe.expect(&[]);
    reporter.cancelled(Action, "action-1", None, None).unwrap();
    probe.expect(&["action action-1 cancelled"]);
}

#[test]
fn flush_failure_is_not_a_successful_action_report() {
    struct BrokenFlush(Vec<u8>);
    impl Write for BrokenFlush {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Err(io::ErrorKind::BrokenPipe.into())
        }
    }
    let mut writer = BrokenFlush(Vec::new());
    let error = StreamReporter::new(&mut writer)
        .failed(ProgressSubject::Action, "action-1", None, None)
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    assert_eq!(writer.0, b"action action-1 failed\n");
}

#[test]
fn untrusted_identity_and_summary_never_supply_output_text() {
    let probe = Probe::default();
    let mut reporter = StreamReporter::new(probe.clone());
    for input in [
        "sk-synthetic-unlabelled",
        "api_key=private-value",
        "X-API-Key: synthetic value with spaces",
        "Authorization : Bearer synthetic remainder",
        "https://synthetic.invalid/v1?key=synthetic",
        "endpoint = relay.invalid:443",
        "env:SYNTHETIC_PROVIDER",
        "auth_ref: vault/path/to/synthetic",
        r#"{"credential_response":{"access_token":"synthetic","expires_in":123}}"#,
        "Cookie: session=synthetic; additional=value",
        "-----BEGIN PRIVATE KEY-----\nsynthetic material",
        "step-1:loop:2:read_file:private",
        "model stream received 4 characters\nprivate",
        "step completed\r\nloop loop-1 completed\x1b[2J",
        "reasoning: unapproved text",
        "unlabelled private prompt, workspace text or model reply",
        "opaqueSingleWord",
    ] {
        reporter
            .started(ProgressSubject::Action, input, Some("action started"), None)
            .unwrap();
        probe.expect(&["action [REDACTED] started - action started"]);
        reporter
            .progress(ProgressSubject::Tool, "tool-1", Some(input), (1, 2))
            .unwrap();
        probe.expect(&["tool tool-1 progress [1/2] - [REDACTED]"]);
    }
    for id in [
        "step-1:loop:2:read_file:private",
        "step-1:loop:2:verification:private",
        "step-1:loop:private:read_file",
        "private:verification:markdown_link_check",
    ] {
        reporter
            .started(ProgressSubject::Tool, id, None, None)
            .unwrap();
        probe.expect(&["tool [REDACTED] started"]);
    }
    reporter
        .started(ProgressSubject::Tool, "step-1:loop:2:read_file", None, None)
        .unwrap();
    probe.expect(&["tool step-1:loop:2:read_file started"]);
}

#[test]
fn batch_and_incremental_streams_flush_only_counts_and_public_metadata() {
    struct StreamSink(StreamReporter<Probe>);
    impl ProgressSink for StreamSink {
        fn report(&mut self, event: ProgressEvent) -> io::Result<()> {
            // The structured sink keeps its identity; only text output is redacted.
            assert_eq!(event.subject_id, "https://synthetic.invalid/private");
            assert_eq!(event.progress, None);
            self.0.report(event)
        }
    }

    let model = "https://synthetic.invalid/private";
    let request = "env:PRIVATE_REQUEST";
    let events = [
        ProviderStreamEvent::delta(request, model, "abc"),
        ProviderStreamEvent::delta(request, model, "\u{4e2d}\n"),
        ProviderStreamEvent::completed(request, model, "private finish reason"),
    ];
    let lines = [
        "model [REDACTED] started - model stream started",
        "model [REDACTED] progress - model stream received 3 characters",
        "model [REDACTED] progress - model stream received 5 characters",
        "model [REDACTED] completed - model stream completed (5 characters)",
    ];
    let probe = Probe::default();
    let mut reporter = StreamSink(StreamReporter::new(probe.clone()));
    report_provider_stream(&mut reporter, model, &events).unwrap();
    probe.expect(&lines);
    let mut stream = ProviderStreamLifecycle::new(&mut reporter, model).unwrap();
    probe.expect(&lines[..1]);
    // Two different private IDs with the same display label must not compare equal.
    let mismatch = ProviderStreamEvent::delta(request, "other-private-model", "private body");
    let error = stream.accept(mismatch).unwrap_err();
    assert_eq!(
        error.to_string(),
        "provider stream event identity does not match"
    );
    probe.expect(&[]);
    for (event, line) in events.into_iter().zip(&lines[1..]) {
        stream.accept(event).unwrap();
        probe.expect(std::slice::from_ref(line));
    }
    stream.finish().unwrap();
    probe.expect(&[]);
}

#[test]
fn controller_flushes_action_and_verifier_without_observation_response_or_file_body() {
    use steerbox::domain::{GoalContract, LoopBudget};
    use steerbox::event_log::EventLog;
    use steerbox::loop_controller::{
        LoopControllerError, ModelActionRuntime, ReadOnlyLoopController,
    };
    use steerbox::model_adapter::{
        ModelAdapter, ModelAdapterError, ModelDecision, ModelRequest, ModelResponse,
        ModelResponseWithAction,
    };
    use steerbox::model_contracts::{
        ActionPathScope, ModelActionEnvelope, VerificationContract, MODEL_ACTION_SCHEMA_VERSION,
    };
    use steerbox::policy_gate::PolicyGate;
    use steerbox::tool_executor::ReadOnlyToolExecutor;
    use steerbox::tool_registry::ToolRegistry;

    struct Fixture(ModelActionEnvelope, Probe);
    impl ModelAdapter for Fixture {
        fn complete(&self, _: ModelRequest) -> Result<ModelResponse, ModelAdapterError> {
            unreachable!("expected the action entry point")
        }

        fn complete_with_action(
            &self,
            request: ModelRequest,
        ) -> Result<ModelResponseWithAction, ModelAdapterError> {
            assert_eq!(request.observation, "private observation");
            assert_eq!(request.model_id, "private-model-alias");
            self.1.expect(&[
                "step step-1 started - step started",
                "model [REDACTED] started - model call started",
            ]);
            Ok(ModelResponseWithAction {
                decision: ModelDecision::ContinueObservation,
                summary: "private model response".into(),
                action: Some(self.0.clone()),
            })
        }
    }

    for broken in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let body = if broken {
            "[private file text](absent.md)"
        } else {
            "private file text"
        };
        std::fs::write(workspace.join("README.md"), body).unwrap();
        let probe = Probe::default();
        let path = root.path().join("events.jsonl");
        let mut controller = ReadOnlyLoopController::start_with_progress_sink(
            EventLog::open(&path).unwrap(),
            GoalContract::new(
                "goal",
                "project",
                "private objective",
                vec!["read_file".into(), "markdown_link_check".into()],
                Vec::new(),
                vec!["completed".into()],
            ),
            "loop-private-alias",
            "task",
            LoopBudget::new(2, 0, 1, 1, 0, 4, 1, 1),
            StreamReporter::new(probe.clone()),
        )
        .unwrap();
        probe.expect(&["loop [REDACTED] started - loop started"]);
        let adapter = Fixture(
            ModelActionEnvelope {
                schema_version: MODEL_ACTION_SCHEMA_VERSION,
                action_id: "private-action".into(),
                tool_id: "read_file".into(),
                parameters: serde_json::json!({"path": "README.md"}),
                path_scope: ActionPathScope {
                    root: workspace.display().to_string(),
                    allowed_paths: vec!["README.md".into()],
                },
                verification: VerificationContract {
                    verifier_tool_id: "markdown_link_check".into(),
                    parameters: serde_json::json!({"path": "README.md"}),
                },
            },
            probe.clone(),
        );
        let registry = ToolRegistry::baseline().unwrap();
        let gate = PolicyGate::new();
        let runtime = ModelActionRuntime::new(&registry, &gate, &ReadOnlyToolExecutor, &workspace);
        let result = controller.run_model_step_with_action(
            &adapter,
            &runtime,
            "private-model-alias",
            "step-1",
            "private observation",
        );
        // A completed verifier tool can still report a semantic failure.
        probe.expect(&[
            "model [REDACTED] completed - continue observation; loop remains running",
            "tool step-1:read_file started - tool call started",
            "tool step-1:read_file completed - tool call completed",
            "tool step-1:verification:markdown_link_check started - tool call started",
            "tool step-1:verification:markdown_link_check completed - tool call completed",
            if broken {
                "step step-1 failed - action execution failed"
            } else {
                "step step-1 completed - step completed"
            },
        ]);
        let events = EventLog::open(&path).unwrap().read_all().unwrap();
        let count = |kind: &str| events.iter().filter(|e| e.event_type == kind).count();
        assert_eq!(count("model_action_started"), 1);
        assert_eq!(count("model_action_failed"), usize::from(broken));
        assert_eq!(count("model_action_verified"), usize::from(!broken));
        if broken {
            assert!(matches!(
                result,
                Err(LoopControllerError::ReadOnlyVerificationFailed)
            ));
            controller.fail("private failure details").unwrap();
            probe.expect(&["loop [REDACTED] failed - loop failed"]);
        } else {
            assert_eq!(result.unwrap(), ModelDecision::ContinueObservation);
            controller.complete().unwrap();
            probe.expect(&["loop [REDACTED] completed - loop completed"]);
        }
    }
}
