#![cfg(unix)]

use serde_json::json;
use std::{
    cell::Cell,
    fs,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};
use steerbox::domain::LoopStatus;
use steerbox::event_log::EventLog;
use steerbox::model_call_store::ModelCallStore;
use steerbox::provider_adapter::{ProviderTransport, TransportError, TransportResponse};
use steerbox::provider_runner::{
    BoundedReadOnlyRunConfig, ForegroundProviderRun, ProviderRunError, ProviderRunRequest,
};
use steerbox::runtime_config::RuntimeConfig;
use steerbox::state_store::StateStore;
use steerbox::stream_reporter::StreamReporter;
use steerbox::user_command_inbox::{CommandKind, CommandStatus, UserCommand, UserCommandInbox};

struct BlockingChat {
    sends: Cell<usize>,
    sent: mpsc::Sender<()>,
    release: mpsc::Receiver<()>,
    reply: String,
}

impl ProviderTransport for &BlockingChat {
    fn send(
        &self,
        _: &str,
        _: Option<&str>,
        _: &str,
        _: Duration,
        _: bool,
    ) -> Result<TransportResponse, TransportError> {
        self.sends.set(self.sends.get() + 1);
        assert_eq!(self.sends.get(), 1, "unexpected provider resend");
        self.sent.send(()).unwrap();
        self.release
            .recv_timeout(Duration::from_secs(10))
            .expect("cancel client did not release the mock response");
        Ok(TransportResponse::body(200, self.reply.clone()))
    }
}

#[test]
fn inflight_cancel_is_classified_before_reply_then_applied_without_resend() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    fs::write(workspace.join("README.md"), "# Fixture\n").unwrap();
    let config = RuntimeConfig::from_json_str(
        &json!({
            "schema_version":1, "project_ref":"project", "data_root":"/temp/steerbox/project",
            "model_profiles":[{"model_id":"fixture-model","provider":"openai-compatible",
                "endpoint":"https://fixture.example.test/v1","capabilities":["text"],
                "auth_ref":"secret-ref:synthetic-readonly"}]
        })
        .to_string(),
    )
    .unwrap();
    let run = ForegroundProviderRun::prepare_readonly(
        &config,
        ProviderRunRequest {
            project_id: "project".into(),
            goal_id: "goal".into(),
            loop_run_id: "loop".into(),
            task_run_id: "task".into(),
            model_id: "fixture-model".into(),
            objective: "Inspect authorized Markdown links".into(),
            observation: "Synthetic observation".into(),
        },
        BoundedReadOnlyRunConfig {
            workspace: workspace.clone(),
            allowed_paths: vec!["README.md".into()],
            max_iterations: 2,
        },
    )
    .unwrap();
    let action = json!({"decision":"continue_observation","summary":"Inspect","action":{
        "schema_version":1,"action_id":"inspect","tool_id":"git_status",
        "parameters":{"scope":"workspace"},
        "path_scope":{"root":workspace,"allowed_paths":["README.md"]},
        "verification":{"verifier_tool_id":"markdown_link_check","parameters":{"path":"README.md"}}
    }});
    let (sent, started) = mpsc::channel();
    let (release, blocked) = mpsc::channel();
    let transport = BlockingChat {
        sends: Cell::new(0),
        sent,
        release: blocked,
        reply: json!({"id":"response-1","model":"fixture-model",
            "choices":[{"message":{"role":"assistant","content":action.to_string()},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}})
        .to_string(),
    };
    let events = dir.path().join("events.jsonl");
    let calls = ModelCallStore::open(dir.path().join("calls.jsonl")).unwrap();
    let inbox = UserCommandInbox::open(dir.path().join("commands.jsonl"));
    let client = inbox.clone();
    let (result, in_flight) = thread::scope(|scope| {
        let observer = scope.spawn(move || {
            started.recv_timeout(Duration::from_secs(10)).unwrap();
            let cancel = UserCommand::new(
                "stop",
                "operator",
                "project",
                "goal",
                "task",
                "loop",
                CommandKind::Cancel,
                "stop",
                json!({}),
            )
            .unwrap();
            assert_eq!(
                client.submit(cancel).unwrap().status,
                CommandStatus::Pending
            );
            let deadline = Instant::now() + Duration::from_secs(3);
            let status = loop {
                let status = client.latest("stop").unwrap().status;
                if status != CommandStatus::Pending || Instant::now() >= deadline {
                    break status;
                }
                thread::sleep(Duration::from_millis(10));
            };
            // Also unblock on timeout so the runner can settle the call before we fail.
            release.send(()).unwrap();
            status
        });
        let result = run.run_with_transport(
            &transport,
            EventLog::open(&events).unwrap(),
            calls.clone(),
            StreamReporter::new(Vec::new()),
        );
        (result, observer.join().unwrap())
    });

    assert_eq!(transport.sends.get(), 1);
    assert!(
        matches!(result, Err(ProviderRunError::Cancelled)),
        "{result:?}"
    );
    assert_eq!(inbox.latest("stop").unwrap().status, CommandStatus::Applied);
    let events = EventLog::open(events).unwrap().read_all().unwrap();
    let state = StateStore::rebuild(&events).unwrap();
    assert_eq!(
        state.loop_run("loop").unwrap().status,
        LoopStatus::Cancelled
    );
    let count = |kind: &str| events.iter().filter(|e| e.event_type == kind).count();
    assert_eq!(count("model_call_started"), 1);
    assert_eq!(count("loop_cancelled"), 1);
    assert_eq!(count("user_command_applied"), 1);
    assert_eq!(count("loop_failed") + count("loop_completed"), 0);
    assert_eq!(count("tool_call_requested"), 0);
    let records = calls.read_all().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].input_tokens, Some(3));
    assert_eq!(records[0].output_tokens, Some(2));
    assert_eq!(
        in_flight,
        CommandStatus::Classified,
        "cancel was not acknowledged while the provider response was blocked"
    );
    let history: Vec<_> = inbox
        .read_all()
        .unwrap()
        .into_iter()
        .map(|e| e.status)
        .collect();
    assert_eq!(
        history,
        [
            CommandStatus::Pending,
            CommandStatus::Classified,
            CommandStatus::Applied
        ]
    );
}
