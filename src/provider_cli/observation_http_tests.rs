//! In-process single-observation CLI acceptance over real loopback HTTP.
use super::{
    CliCredentialResolver, EventLog, ModelCallStore, Prepared, ProviderProgress, RuntimeConfig,
    StateStore, StreamReporter,
};
use serde_json::{json, Value};
use std::{
    fs,
    io::{ErrorKind, Read, Write},
    net::{TcpListener, TcpStream},
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
    time::{Duration, Instant},
};
use steerbox::{
    domain::{AttemptStatus, LoopStatus, LoopStepStatus, TaskRunStatus},
    execution_query::{ExecutionEventSurface, ExecutionQuery},
    http_transport::{
        CredentialError, CredentialResolver, HttpAnthropicTransport, HttpProviderTransport,
        ResolvedCredential,
    },
    runtime_config::{
        ANTHROPIC_MESSAGES_PROTOCOL, OPENAI_COMPATIBLE_CHAT_PROTOCOL, OPENAI_RESPONSES_PROTOCOL,
    },
};

const AUTH: &str = "synthetic-observation-only";
const AUTH_REF: &str = "secret-ref:synthetic-observation";
const WIRE_MODEL: &str = "synthetic/observer";

struct SyntheticResolver;

impl CredentialResolver for SyntheticResolver {
    fn resolve(&self, reference: &str) -> Result<ResolvedCredential, CredentialError> {
        assert_eq!(reference, AUTH_REF);
        ResolvedCredential::bearer(AUTH)
    }
}

fn reply(protocol: &str) -> String {
    let text = json!({"decision":"complete_loop","summary":"Synthetic result"}).to_string();
    match protocol {
        OPENAI_COMPATIBLE_CHAT_PROTOCOL => json!({
            "id":"r","model":WIRE_MODEL,"choices":[{"finish_reason":"stop",
                "message":{"role":"assistant","content":text}}],
            "usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}
        }),
        OPENAI_RESPONSES_PROTOCOL => json!({
            "object":"response","id":"r","model":WIRE_MODEL,"status":"completed",
            "output":[{"type":"message","role":"assistant","status":"completed",
                "content":[{"type":"output_text","text":text}]}],
            "usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5}
        }),
        ANTHROPIC_MESSAGES_PROTOCOL => json!({
            "id":"r","type":"message","role":"assistant","model":WIRE_MODEL,
            "content":[{"type":"text","text":text}],"stop_reason":"end_turn",
            "usage":{"input_tokens":3,"output_tokens":2}
        }),
        _ => unreachable!(),
    }
    .to_string()
}

fn check_request(stream: &mut TcpStream, protocol: &str, deadline: Instant) {
    let mut bytes = Vec::new();
    let mut chunk = [0; 4096];
    let mut read = |bytes: &mut Vec<u8>| {
        stream
            .set_read_timeout(Some(deadline.saturating_duration_since(Instant::now())))
            .unwrap();
        let n = stream.read(&mut chunk).unwrap();
        assert_ne!(n, 0, "incomplete observation request");
        bytes.extend_from_slice(&chunk[..n]);
    };
    let end = loop {
        read(&mut bytes);
        assert!(bytes.len() <= 32 * 1024);
        if let Some(i) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
    };
    let headers = std::str::from_utf8(&bytes[..end]).unwrap();
    let suffix = match protocol {
        OPENAI_COMPATIBLE_CHAT_PROTOCOL => "chat/completions",
        OPENAI_RESPONSES_PROTOCOL => "responses",
        ANTHROPIC_MESSAGES_PROTOCOL => "messages",
        _ => unreachable!(),
    };
    assert!(headers.starts_with(&format!("POST /v1/{suffix} HTTP/1.1\r\n")));
    let headers = headers.to_ascii_lowercase();
    if protocol == ANTHROPIC_MESSAGES_PROTOCOL {
        assert!(headers.contains(&format!("\r\nx-api-key: {AUTH}\r\n")));
        assert!(headers.contains("\r\nanthropic-version:"));
        assert!(!headers.contains("\r\nauthorization:"));
    } else {
        assert!(headers.contains(&format!("\r\nauthorization: bearer {AUTH}\r\n")));
        assert!(!headers.contains("\r\nx-api-key:"));
    }
    let length: usize = headers
        .lines()
        .find_map(|h| h.strip_prefix("content-length:"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(length <= 256 * 1024);
    while bytes.len() < end + length {
        read(&mut bytes);
    }
    assert_eq!(bytes.len(), end + length);
    let raw = std::str::from_utf8(&bytes[end..]).unwrap();
    assert!(!raw.contains(AUTH) && !raw.contains(AUTH_REF));
    assert!(raw.contains("Synthetic observation"));
    let body: Value = serde_json::from_str(raw).unwrap();
    assert_eq!(body["model"], WIRE_MODEL);
    assert_eq!(body["stream"], false);
}

fn serve(listener: TcpListener, protocol: &str, config: &RuntimeConfig, stop: Receiver<()>) {
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut served = false;
    loop {
        assert!(Instant::now() < deadline, "observation server deadline");
        // Check for queued retries even after the CLI has returned.
        let finished = !matches!(stop.try_recv(), Err(TryRecvError::Empty));
        match listener.accept() {
            Ok((mut stream, _)) => {
                assert!(!served, "unexpected second observation request");
                check_request(&mut stream, protocol, deadline);
                let running = StateStore::load(config.state_path()).unwrap();
                assert_eq!(
                    running.loop_run("loop").unwrap().status,
                    LoopStatus::Running
                );
                assert_eq!(
                    running.task_run("task").unwrap().status,
                    TaskRunStatus::Running
                );
                let body = reply(protocol);
                stream
                    .set_write_timeout(Some(deadline.saturating_duration_since(Instant::now())))
                    .unwrap();
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                served = true;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                if finished {
                    break;
                }
                thread::sleep(Duration::from_millis(2));
            }
            Err(e) => panic!("observation accept failed: {e}"),
        }
    }
    assert!(served, "missing observation request");
}

fn check_history(config: &RuntimeConfig, protocol: &str) {
    let log = EventLog::open(config.events_path()).unwrap();
    let events = log.read_all().unwrap();
    let kinds: Vec<_> = events.iter().map(|e| e.event_type.as_str()).collect();
    assert_eq!(
        kinds,
        [
            "task_run_started",
            "attempt_started",
            "loop_started",
            "task_run_model_step_consumed",
            "step_started",
            "model_call_started",
            "model_quality_assessed",
            "model_call_completed",
            "step_completed",
            "loop_completed",
            "task_run_model_settled",
            "attempt_finished",
            "task_run_succeeded",
        ]
    );
    let state = StateStore::load(config.state_path()).unwrap();
    assert_eq!(state, StateStore::rebuild(&events).unwrap());
    assert_eq!(
        state.loop_run("loop").unwrap().status,
        LoopStatus::Completed
    );
    assert_eq!(
        state.step("loop", "step-1").unwrap().status,
        LoopStepStatus::Completed
    );
    let task = state.task_run("task").unwrap();
    assert_eq!(task.status, TaskRunStatus::Succeeded);
    assert_eq!(task.attempts.len(), 1);
    assert_eq!(task.attempts[0].status, AttemptStatus::Succeeded);
    assert_eq!(task.budget.attempts_used, 1);
    assert_eq!(task.budget.steps_used, 1);
    assert_eq!(task.budget.model_calls_used, 1);

    let calls = ModelCallStore::open(config.model_calls_path()).unwrap();
    assert!(calls.read_failures().unwrap().is_empty());
    let records = calls.read_all().unwrap();
    assert_eq!(records.len(), 1);
    let call = &records[0];
    assert_eq!(call.task_run_id, "task");
    assert_eq!(call.model_id, "fixture-model");
    assert_eq!((call.input_tokens, call.output_tokens), (Some(3), Some(2)));
    assert_eq!(
        call.reported_total_tokens,
        (protocol != ANTHROPIC_MESSAGES_PROTOCOL).then_some(5)
    );
    for event in &events {
        if matches!(
            event.event_type.as_str(),
            "task_run_model_step_consumed"
                | "model_call_started"
                | "model_call_completed"
                | "task_run_model_settled"
        ) {
            assert_eq!(event.payload["model_call_id"], call.model_call_id.as_str());
        }
    }
    let usage = task.reported_token_budget().unwrap();
    assert_eq!(usage.limit(), 10);
    assert_eq!(usage.records().len(), 1);
    assert_eq!(
        usage.records()[0].model_call_id(),
        call.model_call_id.as_str()
    );
    assert_eq!(usage.known_input_tokens(), 3);
    assert_eq!(usage.known_output_tokens(), 2);
    assert_eq!(usage.known_total_tokens(), 5);
    assert_eq!(usage.blocked(), None);

    let query = ExecutionQuery::from_event_log(&log).unwrap();
    let snapshot = query.surface_snapshot("loop").unwrap();
    assert_eq!(query.list(), std::slice::from_ref(&snapshot.execution));
    assert_eq!(snapshot.execution.task_run_id, "task");
    assert_eq!(snapshot.execution.status, LoopStatus::Completed);
    assert_eq!(snapshot.execution.event_count, events.len());
    assert_eq!(snapshot.captured_through_seq, Some(events.len() as u64));
    assert_eq!(snapshot.events.len(), events.len());
    for (i, (row, event)) in snapshot.events.iter().zip(&events).enumerate() {
        assert_eq!(row.event_id, event.event_id);
        assert_eq!(row.event_type, event.event_type);
        assert_eq!(row.sequence_no, Some(i as u64 + 1));
        assert_eq!(
            row.surface == ExecutionEventSurface::LogOnly,
            event.aggregate_type == "task_run"
        );
    }
    for (index, expected) in snapshot.events.chunks(5).enumerate() {
        let page = query.events_page("loop", index * 5, 5).unwrap();
        assert_eq!(page.total, events.len());
        assert_eq!(page.has_more, (index + 1) * 5 < events.len());
        assert_eq!(page.events, expected);
    }
}

fn observe(protocol: &str) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
    fs::create_dir_all("/temp/steerbox").unwrap();
    let dir = tempfile::Builder::new()
        .prefix("observation-http-")
        .tempdir_in("/temp/steerbox")
        .unwrap();
    let config = RuntimeConfig::from_json_str(&json!({
        "schema_version":1,"project_ref":dir.path().file_name().unwrap().to_str().unwrap(),
        "data_root":dir.path(),"reported_token_limit":10,
        "model_profiles":[{"model_id":"fixture-model","wire_model":WIRE_MODEL,"provider":"relay",
            "endpoint_protocol":protocol,"endpoint":endpoint,"auth_ref":AUTH_REF,"capabilities":["text"]}]
    }).to_string()).unwrap();
    config.write_json(config.config_path()).unwrap();
    fs::create_dir(config.events_path().parent().unwrap()).unwrap();
    let args = [
        config.config_path().display().to_string(),
        "project".into(),
        "goal".into(),
        "loop".into(),
        "task".into(),
        "fixture-model".into(),
        "Inspect".into(),
        "Synthetic observation".into(),
    ];
    let output = thread::scope(|scope| {
        let (stop, stopped) = mpsc::channel();
        let server = scope.spawn(|| serve(listener, protocol, &config, stopped));
        let result = super::run_with(args.into_iter(), |prepared, credentials, events, calls| {
            assert!(matches!(credentials, CliCredentialResolver::Unconfigured));
            let Prepared::Single(run) = prepared else {
                panic!("expected single observation");
            };
            let sink =
                ProviderProgress::observation(StreamReporter::new(Vec::new()), Vec::new(), &events);
            if protocol == ANTHROPIC_MESSAGES_PROTOCOL {
                let http = HttpAnthropicTransport::new(SyntheticResolver)
                    .unwrap()
                    .allow_loopback_http_for_tests();
                run.run_anthropic_with_transport(http, events, calls, sink)
            } else {
                let http = HttpProviderTransport::new(SyntheticResolver)
                    .unwrap()
                    .allow_loopback_http_for_tests();
                run.run_with_transport(http, events, calls, sink)
            }
        });
        drop(stop);
        server.join().unwrap();
        result.unwrap()
    });
    assert_eq!(output, "decision=CompleteLoop loop_status=Completed");
    check_history(&config, protocol);
}

#[test]
fn chat_single_observation_over_loopback() {
    observe(OPENAI_COMPATIBLE_CHAT_PROTOCOL);
}

#[test]
fn responses_single_observation_over_loopback() {
    observe(OPENAI_RESPONSES_PROTOCOL);
}

#[test]
fn messages_single_observation_over_loopback() {
    observe(ANTHROPIC_MESSAGES_PROTOCOL);
}
