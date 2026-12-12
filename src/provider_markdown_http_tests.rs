//! In-process CLI acceptance with real loopback HTTP, not live-provider or TLS acceptance.
use super::*;
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::mpsc::{self, Sender},
    thread::{self, JoinHandle},
};
use steerbox::audit_store::{CheckpointStore, SideEffectLedger};
use steerbox::http_transport::{
    CredentialError, CredentialResolver, HttpAnthropicTransport, HttpProviderTransport,
    ResolvedCredential,
};
use steerbox::runtime_config::{
    ANTHROPIC_MESSAGES_PROTOCOL, OPENAI_COMPATIBLE_CHAT_PROTOCOL, OPENAI_RESPONSES_PROTOCOL,
};

const PROTOCOLS: [&str; 3] = [
    OPENAI_COMPATIBLE_CHAT_PROTOCOL,
    OPENAI_RESPONSES_PROTOCOL,
    ANTHROPIC_MESSAGES_PROTOCOL,
];
const AUTH: &str = "synthetic-markdown-http-credential";

struct SyntheticCredential;

impl CredentialResolver for SyntheticCredential {
    fn resolve(&self, reference: &str) -> Result<ResolvedCredential, CredentialError> {
        assert_eq!(reference, "env:SYNTHETIC_MARKDOWN_CLI_NOT_CONFIGURED");
        ResolvedCredential::bearer(AUTH)
    }
}

struct LocalServer {
    endpoint: String,
    stop: Sender<()>,
    worker: Option<JoinHandle<Vec<(String, Value)>>>,
}

impl LocalServer {
    fn new(body: String, interrupted: bool) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
        let (stop, stopped) = mpsc::channel();
        let worker = thread::spawn(move || {
            let mut requests = Vec::new();
            loop {
                if stopped.try_recv().is_ok() {
                    break;
                }
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        requests.push(read_request(&mut stream));
                        let declared = body.len() + usize::from(interrupted) * 64;
                        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {declared}\r\nConnection: close\r\n\r\n{body}").unwrap();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("local fixture accept failed: {error}"),
                }
            }
            requests
        });
        Self {
            endpoint,
            stop,
            worker: Some(worker),
        }
    }

    fn finish(mut self) -> Vec<(String, Value)> {
        self.stop.send(()).unwrap();
        self.worker.take().unwrap().join().unwrap()
    }
}

impl Drop for LocalServer {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn read_request(stream: &mut TcpStream) -> (String, Value) {
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut bytes = Vec::new();
    let mut chunk = [0; 4096];
    let header_end = loop {
        let size = stream.read(&mut chunk).unwrap();
        assert!(size > 0, "request header was interrupted");
        bytes.extend_from_slice(&chunk[..size]);
        assert!(bytes.len() <= 32 * 1024);
        if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
            break end + 4;
        }
    };
    let headers = String::from_utf8(bytes[..header_end].to_vec()).unwrap();
    let length = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().unwrap())
        })
        .unwrap();
    assert!(length <= 256 * 1024);
    while bytes.len() < header_end + length {
        let size = stream.read(&mut chunk).unwrap();
        assert!(size > 0, "request body was interrupted");
        bytes.extend_from_slice(&chunk[..size]);
        assert!(bytes.len() <= header_end + length);
    }
    (
        headers,
        serde_json::from_slice(&bytes[header_end..]).unwrap(),
    )
}

fn response(fixture: &Fixture, protocol: &str, replacement: &str, incomplete: bool) -> String {
    let content = SyntheticTransport::new(&fixture.workspace, replacement)
        .action
        .to_string();
    match protocol {
        OPENAI_COMPATIBLE_CHAT_PROTOCOL => json!({
            "id":"local-response","model":"fixture-model",
            "choices":[{"message":{"role":"assistant","content":content},
                "finish_reason":if incomplete {"length"} else {"stop"}}],
            "usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}
        }),
        OPENAI_RESPONSES_PROTOCOL => json!({
            "object":"response","id":"local-response","model":"fixture-model",
            "status":if incomplete {"incomplete"} else {"completed"},
            "incomplete_details":if incomplete {json!({"reason":"max_output_tokens"})} else {Value::Null},
            "output":[{"type":"message","role":"assistant","status":"completed",
                "content":[{"type":"output_text","text":content}]}],
            "usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5}
        }),
        ANTHROPIC_MESSAGES_PROTOCOL => json!({
            "id":"local-response","type":"message","role":"assistant","model":"fixture-model",
            "content":[{"type":"text","text":content}],
            "stop_reason":if incomplete {"max_tokens"} else {"end_turn"},
            "usage":{"input_tokens":3,"output_tokens":2}
        }),
        _ => unreachable!(),
    }.to_string()
}

fn prepare_fixture(protocol: &str) -> Fixture {
    let mut fixture = Fixture::new(protocol == ANTHROPIC_MESSAGES_PROTOCOL);
    let workspace = fixture.workspace.with_file_name("开发 workspace");
    fs::rename(&fixture.workspace, &workspace).unwrap();
    fixture.workspace = workspace;
    fixture.config.model_profiles[0].endpoint_protocol = protocol.into();
    fixture
}

fn run_http(
    fixture: &mut Fixture,
    protocol: &str,
    endpoint: &str,
) -> Result<String, Box<dyn Error>> {
    fixture.config.model_profiles[0].endpoint = endpoint.into();
    fixture
        .config
        .write_json(fixture.config.config_path())
        .unwrap();
    // Only this existing private CLI test seam opts into plain loopback HTTP.
    // Production run_with_resolver continues to require HTTPS and real caller credentials.
    run_with(
        fixture.args().into_iter(),
        |prepared, credentials, events, calls| {
            assert!(matches!(credentials, CliCredentialResolver::Unconfigured));
            let sink = MetadataProgress(StreamReporter::new(Vec::new()));
            if protocol == ANTHROPIC_MESSAGES_PROTOCOL {
                prepared.run_with_anthropic_transport(
                    HttpAnthropicTransport::new(SyntheticCredential)
                        .unwrap()
                        .allow_loopback_http_for_tests(),
                    events,
                    calls,
                    sink,
                )
            } else {
                prepared.run_with_transport(
                    HttpProviderTransport::new(SyntheticCredential)
                        .unwrap()
                        .allow_loopback_http_for_tests(),
                    events,
                    calls,
                    sink,
                )
            }
        },
    )
}

fn assert_request(requests: &[(String, Value)], protocol: &str) {
    assert_eq!(requests.len(), 1, "mutation must never retry");
    let (headers, body) = &requests[0];
    let suffix = match protocol {
        OPENAI_RESPONSES_PROTOCOL => "responses",
        ANTHROPIC_MESSAGES_PROTOCOL => "messages",
        _ => "chat/completions",
    };
    assert!(headers.starts_with(&format!("POST /v1/{suffix} HTTP/1.1\r\n")));
    let headers = headers.to_ascii_lowercase();
    if protocol == ANTHROPIC_MESSAGES_PROTOCOL {
        assert!(headers.contains(&format!("x-api-key: {AUTH}\r\n")));
        assert!(headers.contains("anthropic-version:"));
        assert!(!headers.contains("authorization:"));
    } else {
        assert!(headers.contains(&format!("authorization: bearer {AUTH}\r\n")));
        assert!(!headers.contains("x-api-key:"));
    }
    assert_eq!(body["model"], "fixture-model");
    assert_eq!(body["stream"], false);
    let body = body.to_string();
    assert!(!body.contains(AUTH));
    assert!(!body.contains("SYNTHETIC_MARKDOWN_CLI_NOT_CONFIGURED"));
}

fn assert_state(fixture: &Fixture, status: LoopStatus, completed: bool) {
    let state = StateStore::load(fixture.config.state_path()).unwrap();
    assert_eq!(state.loop_run("loop").unwrap().status, status);
    let events = EventLog::open(fixture.config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    assert_eq!(
        events
            .iter()
            .any(|event| event.event_type == "loop_completed"),
        completed
    );
    for path in [
        fixture.config.events_path(),
        fixture.config.model_calls_path(),
        ModelCallStore::storage_paths_for(fixture.config.model_calls_path())[1].clone(),
        fixture.config.tool_calls_path(),
        fixture.config.checkpoints_path(),
        fixture.config.traces_path(),
        fixture.config.side_effects_path(),
        fixture.config.state_path(),
    ] {
        if path.is_file() {
            assert!(!fs::read_to_string(path).unwrap().contains(AUTH));
        }
    }
}

#[test]
fn real_http_markdown_three_protocols_edit_verify_project_and_reject_replay() {
    for protocol in PROTOCOLS {
        let mut fixture = prepare_fixture(protocol);
        let server = LocalServer::new(response(&fixture, protocol, "after\n", false), false);
        assert_eq!(
            run_http(&mut fixture, protocol, &server.endpoint).unwrap(),
            "decision=CompleteLoop loop_status=Completed scope=markdown"
        );
        assert_eq!(fixture.contents("README.md"), "after\n");
        assert_eq!(fixture.contents("OTHER.md"), "untouched\n");
        assert_state(&fixture, LoopStatus::Completed, true);
        let calls = ModelCallStore::open(fixture.config.model_calls_path()).unwrap();
        let records = calls.read_all().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].verification_status, "passed");
        assert_eq!(records[0].task_run_id, "task");
        assert_eq!(records[0].model_id, "fixture-model");
        assert!(calls.read_failures().unwrap().is_empty());
        let checkpoints = CheckpointStore::open(fixture.config.checkpoints_path())
            .read_all()
            .unwrap();
        assert!(!checkpoints.is_empty());
        assert!(checkpoints
            .iter()
            .any(|record| record.checkpoint_id.ends_with(":before-write")));
        let effects = SideEffectLedger::open(fixture.config.side_effects_path())
            .read_all()
            .unwrap();
        assert!(effects
            .iter()
            .any(|effect| effect.tool_id == "edit_markdown"));
        for checkpoint in checkpoints {
            assert_eq!(checkpoint.goal_id, "goal");
            assert_eq!(checkpoint.loop_run_id, "loop");
            assert_eq!(checkpoint.files, ["README.md"]);
            assert!(checkpoint.side_effect_refs.iter().any(|reference| {
                effects
                    .iter()
                    .any(|effect| effect.side_effect_id == *reference)
            }));
        }
        for effect in effects {
            assert_eq!(effect.goal_id, "goal");
            assert_eq!(effect.loop_run_id, "loop");
        }
        let history = fs::read(fixture.config.events_path()).unwrap();
        assert_eq!(
            run_http(&mut fixture, protocol, &server.endpoint)
                .unwrap_err()
                .to_string(),
            EXECUTION_FAILED
        );
        assert_eq!(fs::read(fixture.config.events_path()).unwrap(), history);
        assert_eq!(fixture.contents("README.md"), "after\n");
        assert_request(&server.finish(), protocol);
    }
}

#[test]
fn real_http_incomplete_markdown_action_never_mutates_or_retries() {
    for protocol in PROTOCOLS {
        let mut fixture = prepare_fixture(protocol);
        let server = LocalServer::new(
            response(
                &fixture,
                protocol,
                "not authorized by incomplete result\n",
                true,
            ),
            false,
        );
        assert_eq!(
            run_http(&mut fixture, protocol, &server.endpoint)
                .unwrap_err()
                .to_string(),
            EXECUTION_FAILED
        );
        assert_eq!(fixture.contents("README.md"), "before\n");
        assert!(!fixture.config.checkpoints_path().exists());
        assert!(!fixture.config.side_effects_path().exists());
        let calls = ModelCallStore::open(fixture.config.model_calls_path()).unwrap();
        assert!(calls.read_all().unwrap().is_empty());
        assert_eq!(calls.read_failures().unwrap().len(), 1);
        assert_state(&fixture, LoopStatus::Failed, false);
        assert_request(&server.finish(), protocol);
    }
}

#[test]
fn real_http_interrupted_markdown_body_never_mutates_or_retries() {
    for protocol in PROTOCOLS {
        let mut fixture = prepare_fixture(protocol);
        // Even a valid decision body is unconfirmed if HTTP framing was interrupted.
        let server = LocalServer::new(
            response(&fixture, protocol, "must not be applied\n", false),
            true,
        );
        assert_eq!(
            run_http(&mut fixture, protocol, &server.endpoint)
                .unwrap_err()
                .to_string(),
            EXECUTION_FAILED
        );
        assert_eq!(fixture.contents("README.md"), "before\n");
        assert!(!fixture.config.checkpoints_path().exists());
        assert!(!fixture.config.side_effects_path().exists());
        let calls = ModelCallStore::open(fixture.config.model_calls_path()).unwrap();
        assert!(calls.read_all().unwrap().is_empty());
        assert_eq!(calls.read_failures().unwrap().len(), 1);
        assert_state(&fixture, LoopStatus::Failed, false);
        assert_request(&server.finish(), protocol);
    }
}

#[test]
fn real_http_failed_markdown_verification_preserves_edit_without_retry_or_false_success() {
    for protocol in PROTOCOLS {
        let mut fixture = prepare_fixture(protocol);
        let replacement = "after\n[missing](missing.md)\n";
        let server = LocalServer::new(response(&fixture, protocol, replacement, false), false);
        assert_eq!(
            run_http(&mut fixture, protocol, &server.endpoint)
                .unwrap_err()
                .to_string(),
            EXECUTION_FAILED
        );
        assert_eq!(fixture.contents("README.md"), replacement);
        assert_eq!(fixture.contents("OTHER.md"), "untouched\n");
        let calls = ModelCallStore::open(fixture.config.model_calls_path())
            .unwrap()
            .read_all()
            .unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].verification_status, "failed");
        assert!(fixture.config.checkpoints_path().is_file());
        assert!(fixture.config.side_effects_path().is_file());
        assert_state(&fixture, LoopStatus::Failed, false);
        assert_request(&server.finish(), protocol);
    }
}
