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
use steerbox::user_command_inbox::{CommandKind, UserCommand, UserCommandInbox};

const PROTOCOLS: [&str; 3] = [
    OPENAI_COMPATIBLE_CHAT_PROTOCOL,
    OPENAI_RESPONSES_PROTOCOL,
    ANTHROPIC_MESSAGES_PROTOCOL,
];
const AUTH: &str = "synthetic-markdown-http-credential";
const LOCAL_MODEL_ID: &str = "fixture-relay-markdown";
const WIRE_MODEL: &str = "synthetic-relay/markdown-editor";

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
    count: Sender<Sender<usize>>,
    worker: Option<JoinHandle<Vec<(String, Value)>>>,
}

impl LocalServer {
    fn new(body: String, interrupted: bool) -> Self {
        Self::scripted(vec![body], interrupted)
    }

    fn scripted(bodies: Vec<String>, interrupted: bool) -> Self {
        Self::scripted_with_check(bodies, interrupted, || {})
    }

    fn scripted_with_check(
        bodies: Vec<String>,
        interrupted: bool,
        before_response: impl Fn() + Send + 'static,
    ) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
        let (stop, stopped) = mpsc::channel();
        let (count, queries) = mpsc::channel::<Sender<usize>>();
        let worker = thread::spawn(move || {
            let mut requests = Vec::new();
            let mut pending = None;
            loop {
                if stopped.try_recv().is_ok() {
                    break;
                }
                if pending.is_none() {
                    pending = queries.try_recv().ok();
                }
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        requests.push(read_request(&mut stream));
                        before_response();
                        let body = &bodies[requests.len() - 1];
                        let declared = body.len() + usize::from(interrupted) * 64;
                        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {declared}\r\nConnection: close\r\n\r\n{body}").unwrap();
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        // Answer only after draining connections queued before the query.
                        if let Some(reply) = pending.take() {
                            reply.send(requests.len()).unwrap();
                        }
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
            count,
            worker: Some(worker),
        }
    }

    fn request_count(&self) -> usize {
        let (reply, result) = mpsc::channel();
        self.count.send(reply).unwrap();
        result.recv_timeout(Duration::from_secs(5)).unwrap()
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
    let body = &bytes[header_end..];
    assert!(!body.windows(AUTH.len()).any(|part| part == AUTH.as_bytes()));
    (headers, serde_json::from_slice(body).unwrap())
}

fn response(fixture: &Fixture, protocol: &str, replacement: &str, incomplete: bool) -> String {
    let mut decision = SyntheticTransport::new(&fixture.workspace, replacement).action;
    decision["action"]["parameters"]["expected"] = json!(fixture.contents("README.md"));
    wire_response(protocol, decision, incomplete)
}

fn wire_response(protocol: &str, decision: Value, incomplete: bool) -> String {
    wire_text_response(protocol, &decision.to_string(), incomplete)
}

fn wire_text_response(protocol: &str, content: &str, incomplete: bool) -> String {
    match protocol {
        OPENAI_COMPATIBLE_CHAT_PROTOCOL => json!({
            "id":"local-response","model":WIRE_MODEL,
            "choices":[{"message":{"role":"assistant","content":content},
                "finish_reason":if incomplete {"length"} else {"stop"}}],
            "usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}
        }),
        OPENAI_RESPONSES_PROTOCOL => json!({
            "object":"response","id":"local-response","model":WIRE_MODEL,
            "status":if incomplete {"incomplete"} else {"completed"},
            "incomplete_details":if incomplete {json!({"reason":"max_output_tokens"})} else {Value::Null},
            "output":[{"type":"message","role":"assistant","status":"completed",
                "content":[{"type":"output_text","text":content}]}],
            "usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5}
        }),
        ANTHROPIC_MESSAGES_PROTOCOL => json!({
            "id":"local-response","type":"message","role":"assistant","model":WIRE_MODEL,
            "content":[{"type":"text","text":content}],
            "stop_reason":if incomplete {"max_tokens"} else {"end_turn"},
            "usage":{"input_tokens":3,"output_tokens":2}
        }),
        _ => unreachable!(),
    }.to_string()
}

#[cfg(unix)]
#[test]
fn real_http_source_proposal_reviews_only_complete_strict_readonly_actions() {
    use std::os::unix::fs::PermissionsExt;
    use steerbox::anthropic_adapter::AnthropicAdapter;
    use steerbox::model_adapter::DecisionOutputRejection;
    use steerbox::provider_adapter::{
        OpenAiCompatibleAdapter, OpenAiWireProtocol, ProviderAdapterError, ProviderMessage,
        ProviderRequest,
    };
    use steerbox::tool_executor::source_patch::review_provider_response;

    const TARGET: &str = "src/value.rs";
    const SOURCE: &str = "fn value() -> i32 { 1 }\n";
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join(TARGET), SOURCE).unwrap();
    fs::set_permissions(root.join(TARGET), fs::Permissions::from_mode(0o600)).unwrap();
    let original = snapshot(&root);
    let before = format!("sha256:{}", source_sha256(SOURCE.as_bytes()));
    let after = format!("sha256:{}", source_sha256(b"fn value() -> i32 { 2 }\n"));

    for protocol in PROTOCOLS {
        for case in ["valid", "truncated", "edit_source", "duplicate"] {
            let tool = if case == "edit_source" {
                "edit_source"
            } else {
                "propose_source_patch"
            };
            // Preserve the duplicate inside parameters until strict review.
            let duplicate = if case == "duplicate" {
                r#""expected":"{ 1 }","#
            } else {
                ""
            };
            let text = format!(
                r#"{{"decision":"complete_loop","summary":"private-summary","action":{{
                    "schema_version":1,"action_id":"fix","tool_id":"{tool}",
                    "parameters":{{"path":"{TARGET}",{duplicate}"expected":"{{ 1 }}","replacement":"{{ 2 }}"}},
                    "path_scope":{{"root":"/workspace","allowed_paths":["{TARGET}"]}},
                    "verification":{{"verifier_tool_id":"preview_source","parameters":{{"path":"{TARGET}"}}}}
                }}}}"#
            );
            let server = LocalServer::new(
                wire_text_response(protocol, &text, case == "truncated"),
                false,
            );
            let request = ProviderRequest {
                model: WIRE_MODEL.into(),
                messages: vec![ProviderMessage::user("synthetic review fixture")],
                auth_ref: Some("env:SYNTHETIC_MARKDOWN_CLI_NOT_CONFIGURED".into()),
                timeout_ms: 5_000,
                stream: false,
            };
            let response = if protocol == ANTHROPIC_MESSAGES_PROTOCOL {
                let transport = HttpAnthropicTransport::new(SyntheticCredential)
                    .unwrap()
                    .allow_loopback_http_for_tests();
                Ok(
                    AnthropicAdapter::new("fixture", &server.endpoint, transport, None)
                        .complete(request)
                        .unwrap(),
                )
            } else {
                let transport = HttpProviderTransport::new(SyntheticCredential)
                    .unwrap()
                    .allow_loopback_http_for_tests();
                let wire = match protocol {
                    OPENAI_RESPONSES_PROTOCOL => OpenAiWireProtocol::Responses,
                    OPENAI_COMPATIBLE_CHAT_PROTOCOL => OpenAiWireProtocol::ChatCompletions,
                    _ => unreachable!(),
                };
                OpenAiCompatibleAdapter::new("fixture", &server.endpoint, transport)
                    .with_wire_protocol(wire)
                    .complete(request)
            };
            if protocol == OPENAI_RESPONSES_PROTOCOL && case == "truncated" {
                // Responses rejects incomplete output before returning any text.
                assert!(
                    matches!(response, Err(ProviderAdapterError::GenerationRejected(e))
                    if e.reason == DecisionOutputRejection::OutputTruncated)
                );
            } else {
                let response = response.unwrap();
                assert_eq!(response.text, text);
                let reviewed =
                    review_provider_response(&root, TARGET, &before, protocol, &response);
                if case == "valid" {
                    assert_eq!(
                        serde_json::to_value(reviewed.unwrap()).unwrap(),
                        json!({
                            "status":"proposed","written":false,"tests_run":false,
                            "before_sha256":before,"after_sha256":after,"start_line":1,
                            "patch":{"expected":"{ 1 }","replacement":"{ 2 }"}
                        })
                    );
                    let other = if protocol == ANTHROPIC_MESSAGES_PROTOCOL {
                        OPENAI_COMPATIBLE_CHAT_PROTOCOL
                    } else {
                        ANTHROPIC_MESSAGES_PROTOCOL
                    };
                    assert!(
                        review_provider_response(&root, TARGET, &before, other, &response).is_err()
                    );
                    let mut partial = response;
                    partial.usage.as_mut().unwrap().completion_tokens = None;
                    assert!(
                        review_provider_response(&root, TARGET, &before, protocol, &partial)
                            .is_err()
                    );
                    partial.usage = None;
                    assert!(
                        review_provider_response(&root, TARGET, &before, protocol, &partial)
                            .is_err()
                    );
                } else {
                    assert!(reviewed.is_err(), "{protocol} accepted {case}");
                }
            }
            assert_eq!(server.request_count(), 1);
            let requests = server.finish();
            assert_eq!(requests.len(), 1);
            assert_wire_request(&requests[0], protocol);
            let body = requests[0].1.to_string();
            assert!(body.contains("synthetic review fixture"));
            for private in [TARGET, "fn value", "{ 1 }", "{ 2 }", "private-summary"] {
                assert!(!body.contains(private));
            }
            assert_eq!(snapshot(&root), original);
        }
    }
}

#[cfg(unix)]
#[test]
fn real_http_source_proposal_cli_publishes_only_once_after_verified_read() {
    use crate::provider_readonly_cli::proposal;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Case {
        Valid,
        Truncated,
        WrongModel,
        EmptyModel,
        InvalidModelType,
        NonAssistant,
        MissingRole,
        MultipleChoices,
        MixedDelta,
        MissingUsage,
        PartialUsage,
        ConflictingUsage,
    }

    const TARGET: &str = "src/value.rs";
    const SOURCE: &str = "fn private_value() -> i32 { 107 }\n";
    let version = format!("sha256:{}", source_sha256(SOURCE.as_bytes()));
    // Keep noncanonical whitespace to catch reserialization or a trailing newline.
    let decision = r#"{"decision":"complete_loop", "summary":"private-proposal", "action":{
        "schema_version":1,"action_id":"fix","tool_id":"propose_source_patch",
        "parameters":{"path":"src/value.rs","expected":"{ 107 }","replacement":"{ 208 }"},
        "path_scope":{"root":"/workspace","allowed_paths":["src/value.rs"]},
        "verification":{"verifier_tool_id":"preview_source","parameters":{"path":"src/value.rs"}}
    }}"#;
    let digest = format!("sha256:{}", source_sha256(decision.as_bytes()));
    let assert_public = |text: &str| {
        for marker in [
            AUTH,
            "private_value",
            "{ 107 }",
            "{ 208 }",
            "private-read",
            "private-proposal",
            "private-wrong-model",
            "private-delta",
            "synthetic hidden objective",
            "synthetic hidden observation",
        ] {
            assert!(!text.contains(marker), "private proposal data leaked");
        }
    };

    for protocol in PROTOCOLS {
        let mut cases = vec![(Case::Valid, 2usize), (Case::Truncated, 2)];
        cases.extend([(Case::InvalidModelType, 1), (Case::InvalidModelType, 2)]);
        if protocol == OPENAI_COMPATIBLE_CHAT_PROTOCOL {
            for case in [
                Case::WrongModel,
                Case::EmptyModel,
                Case::NonAssistant,
                Case::MissingRole,
                Case::MultipleChoices,
                Case::MixedDelta,
                Case::MissingUsage,
                Case::PartialUsage,
                Case::ConflictingUsage,
            ] {
                cases.extend([(case, 1), (case, 2)]);
            }
        }
        for (case, expected_requests) in cases {
            let mut fixture = prepare_fixture(protocol);
            let source = fixture.workspace.join(TARGET);
            fs::create_dir(source.parent().unwrap()).unwrap();
            fs::write(&source, SOURCE).unwrap();
            fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).unwrap();
            let original = snapshot(&fixture.workspace);
            let identity = fs::metadata(&source).unwrap();
            let dir = tempfile::tempdir().unwrap();
            let private = dir.path().canonicalize().unwrap();
            fs::set_permissions(&private, fs::Permissions::from_mode(0o700)).unwrap();
            let output = private.join("proposal.json");
            let read = json!({
                "decision":"continue_observation","summary":"private-read","action":{
                    "schema_version":1,"action_id":"inspect","tool_id":"read_file",
                    "parameters":{"path":TARGET},
                    "path_scope":{"root":fixture.workspace,"allowed_paths":[TARGET]},
                    "verification":{"verifier_tool_id":"file_write_verification",
                        "parameters":{"path":TARGET,"expected_sha256":version}}
                }
            });
            let mut bodies = vec![
                wire_response(protocol, read, false),
                wire_text_response(protocol, decision, case == Case::Truncated),
            ];
            // Corrupt only the selected reply, keeping the other valid to expose retries.
            let reply = &mut bodies[expected_requests - 1];
            let mut wire: Value = serde_json::from_str(reply).unwrap();
            match case {
                Case::Valid | Case::Truncated => (),
                Case::WrongModel => wire["model"] = json!("private-wrong-model"),
                Case::EmptyModel => wire["model"] = json!(""),
                Case::InvalidModelType => wire["model"] = json!(false),
                Case::NonAssistant => wire["choices"][0]["message"]["role"] = json!("user"),
                Case::MissingRole => assert!(wire["choices"][0]["message"]
                    .as_object_mut()
                    .unwrap()
                    .remove("role")
                    .is_some()),
                Case::MultipleChoices => {
                    let other = wire["choices"][0].clone();
                    wire["choices"].as_array_mut().unwrap().push(other);
                }
                Case::MixedDelta => {
                    wire["choices"][0]["delta"] = json!({"content":"private-delta"});
                }
                Case::MissingUsage => {
                    assert!(wire.as_object_mut().unwrap().remove("usage").is_some())
                }
                Case::PartialUsage => assert!(wire["usage"]
                    .as_object_mut()
                    .unwrap()
                    .remove("completion_tokens")
                    .is_some()),
                Case::ConflictingUsage => wire["usage"]["total_tokens"] = json!(9),
            }
            *reply = wire.to_string();
            let server = LocalServer::scripted(bodies, false);
            configure_http(&mut fixture, &server.endpoint);
            let mut args = http_args(&fixture);
            args.truncate(8); // Keep only the shared positional arguments.
            args.extend([
                "--workspace".into(),
                fixture.workspace.display().to_string(),
                "--max-iterations".into(),
                "2".into(),
                "--share-source-with".into(),
                fixture.config.model_profiles[0].provider.clone(),
                "--source".into(),
                TARGET.into(),
                version.clone(),
                "--credential-source".into(),
                "env".into(),
            ]);
            let authorize = |directory: &Path| {
                let mut scope = args.clone();
                scope.extend(["--proposal-dir".into(), directory.display().to_string()]);
                let preflight = proposal::preflight(scope.clone().into_iter()).unwrap();
                assert_public(&preflight);
                let plan: Value = serde_json::from_str(&preflight).unwrap();
                let authorization = plan["authorization_sha256"].as_str().unwrap();
                scope.extend(["--authorize-proposal".into(), authorization.into()]);
                scope
            };
            let before = snapshot(&fixture.config.data_root);
            let authorized = authorize(&private);
            assert_eq!(server.request_count(), 0);
            assert_eq!(snapshot(&fixture.config.data_root), before);
            assert!(snapshot(&private).is_empty());
            let run = |cli_args: Vec<String>| {
                proposal::run_with(cli_args.into_iter(), SyntheticCredential)
            };
            let result = run(authorized.clone());
            assert_eq!(
                server.request_count(),
                expected_requests,
                "{protocol}: {case:?}"
            );
            let store = ModelCallStore::open(fixture.config.model_calls_path()).unwrap();
            let calls = store.read_all().unwrap();
            let failures = store.read_failures().unwrap();
            assert_eq!(calls.len() + failures.len(), expected_requests);
            assert_eq!(failures.len(), usize::from(case != Case::Valid));
            if expected_requests == 2 {
                let first = &calls[0];
                assert_eq!(first.model_id, LOCAL_MODEL_ID);
                assert_eq!(first.verification_status, "passed");
                assert_eq!(first.tool_call_count, 2);
                assert_eq!(
                    (first.input_tokens, first.output_tokens),
                    (Some(3), Some(2))
                );
            }
            if case != Case::Valid {
                assert_public(&result.unwrap_err().to_string());
                assert!(snapshot(&private).is_empty());
                assert_state(&fixture, LoopStatus::Failed, false);
                let failure = &failures[0];
                assert_eq!(failure.model_id, LOCAL_MODEL_ID);
                assert!(failure.input_context_hash.is_some());
                assert!(failure.output_artifact_ref.is_none());
                if case == Case::InvalidModelType {
                    assert_eq!(failure.failure_class, "response_parse");
                }
                let expected_usage = match case {
                    Case::NonAssistant
                    | Case::MissingRole
                    | Case::MultipleChoices
                    | Case::MixedDelta => {
                        assert_eq!(failure.failure_class, "response_parse");
                        (Some(3), Some(2), Some(5))
                    }
                    Case::MissingUsage => (None, None, None),
                    Case::PartialUsage => (Some(3), None, Some(5)),
                    Case::ConflictingUsage => (Some(3), Some(2), Some(9)),
                    _ if protocol == ANTHROPIC_MESSAGES_PROTOCOL => (Some(3), Some(2), None),
                    _ => (Some(3), Some(2), Some(5)),
                };
                assert_eq!(
                    (
                        failure.input_tokens,
                        failure.output_tokens,
                        failure.reported_total_tokens
                    ),
                    expected_usage,
                    "{protocol}: {case:?} at step {expected_requests}"
                );
                let events = EventLog::open(fixture.config.events_path())
                    .unwrap()
                    .read_all()
                    .unwrap();
                let tools: Vec<_> = events
                    .iter()
                    .filter(|event| event.event_type == "tool_call_requested")
                    .map(|event| event.payload["tool_id"].as_str().unwrap())
                    .collect();
                assert_eq!(
                    tools,
                    ["read_file", "file_write_verification"].repeat(expected_requests - 1)
                );
            } else {
                let summary = result.unwrap();
                assert_public(&summary);
                let report: Value = serde_json::from_str(&summary).unwrap();
                assert_eq!(report["status"], "proposed");
                assert_eq!(report["written"], false);
                assert_eq!(report["tests_run"], false);
                assert_eq!(report["decision_sha256"], digest);
                assert_eq!(report["iterations"], 2);
                assert_eq!(fs::read(&output).unwrap(), decision.as_bytes());
                assert_eq!(fs::metadata(&output).unwrap().mode() & 0o777, 0o600);
                assert_state(&fixture, LoopStatus::Completed, true);
                assert_eq!(calls[1].tool_call_count, 0);

                let history = snapshot(&fixture.config.data_root);
                let projection = fs::metadata(fixture.config.state_path()).unwrap();
                let (verified, review) = steerbox::recovery_input::proposal::compare_proposal(
                    &fixture.config.events_path(),
                    &args[3],
                    &args[4],
                    &private,
                    Some(authorized.last().unwrap()),
                )
                .unwrap();
                assert!(!review);
                assert_eq!(verified["scope_match"], true);
                assert_eq!(verified["decision_sha256"], digest);
                assert_eq!(verified["content_match"], true);
                assert_public(&verified.to_string());
                let published = snapshot(&private);
                assert_eq!(published.len(), 1);
                assert_public(&run(authorized).unwrap_err().to_string());
                assert_eq!(snapshot(&fixture.config.data_root), history);

                // A fresh destination rules out refusal solely because proposal.json exists.
                let retry = tempfile::tempdir().unwrap();
                let fresh = retry.path().canonicalize().unwrap();
                fs::set_permissions(&fresh, fs::Permissions::from_mode(0o700)).unwrap();
                assert_eq!(
                    run(authorize(&fresh)).unwrap_err().to_string(),
                    "source proposal identity already used"
                );
                assert_eq!(snapshot(&fixture.config.data_root), history);
                let after = fs::metadata(fixture.config.state_path()).unwrap();
                assert_eq!(
                    (after.dev(), after.ino()),
                    (projection.dev(), projection.ino())
                );
                assert_eq!(server.request_count(), 2);
                assert!(snapshot(&fresh).is_empty());
                assert_eq!(snapshot(&private), published);
            }

            let requests = server.finish();
            assert_eq!(requests.len(), expected_requests);
            for request in &requests {
                assert_wire_request(request, protocol);
            }
            let first = &requests[0].1;
            assert!(!first.to_string().contains("private_value"));
            assert_eq!(
                user_payload(first, protocol)["context_package"]["source_files"],
                json!([{"path":TARGET,"expected_sha256":version}])
            );
            if expected_requests == 2 {
                let second = user_payload(&requests[1].1, protocol);
                let observation: Value =
                    serde_json::from_str(second["observation"].as_str().unwrap()).unwrap();
                assert_eq!(
                    observation["action_output"]["result"],
                    json!({"tool_id":"read_file","path":TARGET,"content":SOURCE,"executed":true})
                );
                let verified = &observation["verification_output"]["result"];
                assert_eq!(verified["path"], TARGET);
                assert_eq!(verified["expected_sha256"], version);
                assert_eq!(verified["actual_sha256"], version);
                assert_eq!(verified["verified"], true);
            }
            assert_eq!(snapshot(&fixture.workspace), original);
            let current = fs::metadata(&source).unwrap();
            assert_eq!(current.ino(), identity.ino());
            assert_eq!(current.modified().unwrap(), identity.modified().unwrap());
            for bytes in snapshot(&fixture.config.data_root.join(".steerbox"))
                .values()
                .flatten()
            {
                assert_public(&String::from_utf8_lossy(bytes));
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn real_http_source_proposal_cli_searches_then_reads_before_proposing() {
    use crate::provider_readonly_cli::proposal;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    const TARGET: &str = "src/value.rs";
    const SOURCE: &str = "fn private_value() -> i32 { 107 }\n";
    let version = format!("sha256:{}", source_sha256(SOURCE.as_bytes()));
    let decision = json!({
        "decision":"complete_loop", "summary":"private-summary", "action":{
            "schema_version":1,"action_id":"fix","tool_id":"propose_source_patch",
            "parameters":{"path":TARGET,"expected":"{ 107 }","replacement":"{ 208 }"},
            "path_scope":{"root":"/workspace","allowed_paths":[TARGET]},
            "verification":{"verifier_tool_id":"preview_source","parameters":{"path":TARGET}}
        }
    });
    let decision_text = decision.to_string();
    let decision_hash = format!("sha256:{}", source_sha256(decision_text.as_bytes()));

    for protocol in PROTOCOLS {
        let mut fixture = prepare_fixture(protocol);
        let source = fixture.workspace.join(TARGET);
        fs::create_dir(source.parent().unwrap()).unwrap();
        fs::write(&source, SOURCE).unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).unwrap();
        let original = snapshot(&fixture.workspace);
        let identity = fs::metadata(&source).unwrap();
        let original_mode = identity.mode() & 0o7777;

        let search = json!({
            "decision":"continue_observation", "summary":"Locate authorized source text", "action":{
                "schema_version":1,"action_id":"search","tool_id":"rg_fixed",
                "parameters":{"path":TARGET,"query":"private_value","expected_sha256":version},
                "path_scope":{"root":fixture.workspace,"allowed_paths":[TARGET]},
                "verification":{"verifier_tool_id":"file_write_verification",
                    "parameters":{"path":TARGET,"expected_sha256":version}}
            }
        });
        let read = json!({
            "decision":"continue_observation", "summary":"Read selected source", "action":{
                "schema_version":1,"action_id":"read","tool_id":"read_file",
                "parameters":{"path":TARGET},
                "path_scope":{"root":fixture.workspace,"allowed_paths":[TARGET]},
                "verification":{"verifier_tool_id":"file_write_verification",
                    "parameters":{"path":TARGET,"expected_sha256":version}}
            }
        });
        let server = LocalServer::scripted(
            vec![
                wire_response(protocol, search, false),
                wire_response(protocol, read, false),
                wire_response(protocol, decision.clone(), false),
            ],
            false,
        );
        configure_http(&mut fixture, &server.endpoint);

        let mut args = http_args(&fixture);
        args.truncate(8);
        args.extend([
            "--workspace".into(),
            fixture.workspace.display().to_string(),
            "--max-iterations".into(),
            "3".into(),
            "--share-source-with".into(),
            fixture.config.model_profiles[0].provider.clone(),
            "--source".into(),
            TARGET.into(),
            version.clone(),
            "--credential-source".into(),
            "env".into(),
        ]);
        let private_dir = tempfile::tempdir().unwrap();
        let private = private_dir.path().canonicalize().unwrap();
        fs::set_permissions(&private, fs::Permissions::from_mode(0o700)).unwrap();
        let mut authorized = args.clone();
        authorized.extend(["--proposal-dir".into(), private.display().to_string()]);
        let preflight = proposal::preflight(authorized.clone().into_iter()).unwrap();
        let plan: Value = serde_json::from_str(&preflight).unwrap();
        let authorization = plan["authorization_sha256"].as_str().unwrap();
        assert_eq!(server.request_count(), 0);
        assert!(snapshot(&private).is_empty());
        authorized.extend(["--authorize-proposal".into(), authorization.into()]);

        let result = proposal::run_with(authorized.into_iter(), SyntheticCredential).unwrap();
        let report: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(report["status"], "proposed");
        assert_eq!(report["written"], false);
        assert_eq!(report["tests_run"], false);
        assert_eq!(report["iterations"], 3);
        assert_eq!(report["decision_sha256"], decision_hash);
        assert!(!result.contains("private_value"));
        assert!(!result.contains("{ 107 }"));
        assert!(!result.contains("{ 208 }"));
        assert_eq!(
            fs::read(private.join("proposal.json")).unwrap(),
            decision_text.as_bytes()
        );

        let calls = ModelCallStore::open(fixture.config.model_calls_path())
            .unwrap()
            .read_all()
            .unwrap();
        assert_eq!(calls.len(), 3);
        assert_eq!(
            calls
                .iter()
                .map(|call| call.tool_call_count)
                .collect::<Vec<_>>(),
            [2, 2, 0]
        );
        assert_eq!(server.request_count(), 3);
        assert_state(&fixture, LoopStatus::Completed, true);

        let events = EventLog::open(fixture.config.events_path())
            .unwrap()
            .read_all()
            .unwrap();
        let tools = events
            .iter()
            .filter(|event| event.event_type == "tool_call_requested")
            .map(|event| event.payload["tool_id"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            tools,
            [
                "rg_fixed",
                "file_write_verification",
                "read_file",
                "file_write_verification"
            ]
        );

        let requests = server.finish();
        assert_eq!(requests.len(), 3);
        for request in &requests {
            assert_wire_request(request, protocol);
        }
        let initial_request = requests[0].1.to_string();
        assert!(!initial_request.contains("private_value"));
        assert!(!initial_request.contains(SOURCE.trim_end()));
        assert!(!initial_request.contains("{ 107 }"));
        let search_payload = user_payload(&requests[1].1, protocol);
        let search_observation: Value =
            serde_json::from_str(search_payload["observation"].as_str().unwrap()).unwrap();
        assert_eq!(search_observation["tool_id"], "rg_fixed");
        assert_eq!(
            search_observation["action_output"]["result"]["matches"],
            json!([{"line":1,"text":SOURCE.trim_end(),"line_truncated":false}])
        );
        assert_eq!(
            search_observation["verification_output"]["result"]["expected_sha256"],
            version
        );
        let read_payload = user_payload(&requests[2].1, protocol);
        let read_observation: Value =
            serde_json::from_str(read_payload["observation"].as_str().unwrap()).unwrap();
        assert_eq!(read_observation["tool_id"], "read_file");
        assert_eq!(
            read_observation["action_output"]["result"]["content"],
            SOURCE
        );
        assert_eq!(
            read_observation["verification_output"]["result"]["expected_sha256"],
            version
        );

        assert_eq!(snapshot(&fixture.workspace), original);
        let current = fs::metadata(&source).unwrap();
        assert_eq!(current.ino(), identity.ino());
        assert_eq!(current.modified().unwrap(), identity.modified().unwrap());
        assert_eq!(current.mode() & 0o7777, original_mode);
        for bytes in snapshot(&fixture.config.data_root.join(".steerbox"))
            .values()
            .flatten()
        {
            let text = String::from_utf8_lossy(bytes);
            for secret_or_source in [
                "private_value",
                "{ 107 }",
                "{ 208 }",
                "private-summary",
                AUTH,
            ] {
                assert!(
                    !text.contains(secret_or_source),
                    "durable leak: {secret_or_source}"
                );
            }
        }
    }
}

fn prepare_fixture(protocol: &str) -> Fixture {
    let mut fixture = Fixture::new(protocol == ANTHROPIC_MESSAGES_PROTOCOL);
    let workspace = fixture.workspace.with_file_name("开发 workspace");
    fs::rename(&fixture.workspace, &workspace).unwrap();
    fixture.workspace = workspace;
    let profile = &mut fixture.config.model_profiles[0];
    profile.endpoint_protocol = protocol.into();
    profile.model_id = LOCAL_MODEL_ID.into();
    profile.wire_model = Some(WIRE_MODEL.into());
    fixture
}

fn http_args(fixture: &Fixture) -> Vec<String> {
    let mut args = fixture.args();
    assert_eq!(args[5], "fixture-model");
    args[5] = LOCAL_MODEL_ID.into();
    args
}

fn configure_http(fixture: &mut Fixture, endpoint: &str) {
    fixture.config.model_profiles[0].endpoint = endpoint.into();
    fixture
        .config
        .write_json(fixture.config.config_path())
        .unwrap();
}

fn run_http(fixture: &Fixture, protocol: &str) -> Result<String, Box<dyn Error>> {
    run_http_args(http_args(fixture), protocol)
}

fn run_http_args(cli_args: Vec<String>, protocol: &str) -> Result<String, Box<dyn Error>> {
    run_http_args_with_warnings(cli_args, protocol, std::io::sink())
}

fn run_http_args_with_warnings(
    cli_args: Vec<String>,
    protocol: &str,
    warnings: impl Write + 'static,
) -> Result<String, Box<dyn Error>> {
    // Only this existing private CLI test seam opts into plain loopback HTTP.
    // Production run_with_resolver continues to require HTTPS and real caller credentials.
    run_with(
        cli_args.into_iter(),
        |prepared, credentials, events, calls| {
            assert!(matches!(credentials, CliCredentialResolver::Unconfigured));
            let sink = MetadataProgress(StreamReporter::new(Vec::new()));
            let sink = crate::provider_cli::ProviderProgress::new(sink, warnings);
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

fn developer_payload(body: &Value, protocol: &str) -> Value {
    let developer = |messages: &Value| {
        let mut entries = messages
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["role"] == "developer");
        let content = entries.next().unwrap()["content"].clone();
        assert!(entries.next().is_none());
        content
    };
    let content = match protocol {
        OPENAI_COMPATIBLE_CHAT_PROTOCOL => developer(&body["messages"]),
        OPENAI_RESPONSES_PROTOCOL => {
            let content = developer(&body["input"]);
            let blocks = content.as_array().unwrap();
            assert_eq!(blocks.len(), 1);
            assert_eq!(blocks[0]["type"], "input_text");
            blocks[0]["text"].clone()
        }
        ANTHROPIC_MESSAGES_PROTOCOL => {
            let (_, text) = body["system"].as_str().unwrap().rsplit_once('\n').unwrap();
            Value::String(text.into())
        }
        _ => unreachable!(),
    };
    serde_json::from_str(content.as_str().unwrap()).unwrap()
}

fn assert_action_schema(body: &Value, protocol: &str) {
    let developer = developer_payload(body, protocol);
    assert!(!developer.to_string().contains(r"before\n"));
    let summary = &developer["tool_summary"];
    assert_eq!(summary["decision_for_action"], "complete_loop");
    let schema = &summary["action_schema"];
    assert_eq!(schema["schema_version"], 1);
    assert_eq!(schema["tool_id"], "edit_markdown");
    assert_eq!(
        schema["verification"]["verifier_tool_id"],
        "markdown_link_check"
    );
    let described = |value: &Value| value.as_str().is_some_and(|s| !s.trim().is_empty());
    for field in [
        "/action_id",
        "/path_scope/root",
        "/parameters/path",
        "/parameters/expected",
        "/parameters/replacement",
        "/verification/parameters/path",
    ] {
        assert!(
            schema.pointer(field).is_some_and(described),
            "{protocol}: {field}"
        );
    }
    let paths = schema["path_scope"]["allowed_paths"].as_array().unwrap();
    assert_eq!(paths.len(), 1);
    assert!(described(&paths[0]));
}

fn assert_request(requests: &[(String, Value)], protocol: &str) {
    assert_eq!(requests.len(), 1, "mutation must never retry");
    assert_wire_request(&requests[0], protocol);
    assert_action_schema(&requests[0].1, protocol);
}

fn assert_wire_request(request: &(String, Value), protocol: &str) {
    let (headers, body) = request;
    let suffix = match protocol {
        OPENAI_RESPONSES_PROTOCOL => "responses",
        ANTHROPIC_MESSAGES_PROTOCOL => "messages",
        _ => "chat/completions",
    };
    assert!(headers.starts_with(&format!("POST /v1/{suffix} HTTP/1.1\r\n")));
    let mut fields = headers.lines().filter_map(|line| line.split_once(':'));
    let mut auth = fields.clone().filter(|(name, _)| {
        name.eq_ignore_ascii_case("authorization") || name.eq_ignore_ascii_case("x-api-key")
    });
    let (name, value) = auth.next().expect("missing authentication header");
    assert!(auth.next().is_none(), "multiple authentication headers");
    if protocol == ANTHROPIC_MESSAGES_PROTOCOL {
        assert!(name.eq_ignore_ascii_case("x-api-key"));
        assert!(value.trim() == AUTH);
        assert!(fields.any(|(name, _)| name.eq_ignore_ascii_case("anthropic-version")));
    } else {
        assert!(name.eq_ignore_ascii_case("authorization"));
        let (scheme, token) = value.trim().split_once(' ').expect("missing bearer token");
        assert!(scheme.eq_ignore_ascii_case("bearer") && token == AUTH);
    }
    assert_eq!(body["model"], WIRE_MODEL, "{protocol}");
    assert_eq!(body["stream"], false);
    let body = body.to_string();
    assert!(!body.contains(AUTH));
    assert!(!body.contains("SYNTHETIC_MARKDOWN_CLI_NOT_CONFIGURED"));
}

fn assert_public_artifacts(fixture: &Fixture, required: &[PathBuf]) {
    let files = snapshot(fixture._directory.path());
    for path in [
        fixture.config.config_path(),
        fixture.config.events_path(),
        fixture.config.state_path(),
    ]
    .iter()
    .chain(required)
    {
        assert!(
            files
                .get(path)
                .and_then(Option::as_ref)
                .is_some_and(|bytes| !bytes.is_empty()),
            "missing or empty artifact: {path:?}"
        );
    }
    for (path, bytes) in files {
        let Some(bytes) = bytes else { continue };
        assert!(
            !bytes
                .windows(AUTH.len())
                .any(|part| part == AUTH.as_bytes()),
            "authentication marker in {path:?}"
        );
        // Decode JSON escapes before checking persisted keys and string values.
        let check = |text: &str| {
            let value: Value = serde_json::from_str(text).unwrap();
            assert!(
                !value.to_string().contains(AUTH),
                "authentication marker in {path:?}"
            );
        };
        match path.extension().and_then(|ext| ext.to_str()) {
            Some("json") => check(std::str::from_utf8(&bytes).unwrap()),
            Some("jsonl") => {
                for line in std::str::from_utf8(&bytes).unwrap().lines() {
                    check(line);
                }
            }
            _ => {}
        }
    }
}

fn assert_state(fixture: &Fixture, status: LoopStatus, completed: bool) {
    let state = StateStore::load(fixture.config.state_path()).unwrap();
    assert_eq!(state.loop_run("loop").unwrap().status, status);
    let events = EventLog::open(fixture.config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    assert_eq!(state, StateStore::rebuild(&events).unwrap());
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

fn assert_verified_artifact(
    summary: Value,
    events: &[steerbox::domain::EventEnvelope],
    step: usize,
) {
    let event = |suffix: &str| {
        let id = format!("step-{step}:{suffix}");
        events.iter().find(|e| e.local_event_id() == id).unwrap()
    };
    let check = event("verification:tool_completed");
    let outcome = event("action_verified");
    assert_eq!(check.event_type, "tool_call_completed");
    assert_eq!(check.payload["tool_id"], "markdown_link_check");
    assert_eq!(outcome.event_type, "model_action_verified");
    let reference = &summary["verified_artifact"];
    assert_eq!(
        reference["verification_sequence"],
        check.sequence_no.unwrap()
    );
    assert_eq!(reference["outcome_sequence"], outcome.sequence_no.unwrap());
    assert_eq!(reference["tool_started_row"], 3);
    assert_eq!(reference["tool_completed_row"], 4);
    assert_eq!(reference["artifact_checkpoint_row"], 2);
}

fn snapshot(root: &Path) -> std::collections::BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut entries = std::collections::BTreeMap::new();
    for entry in fs::read_dir(root).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            entries.extend(snapshot(&path));
            entries.insert(path, None);
        } else {
            assert!(kind.is_file());
            entries.insert(path.clone(), Some(fs::read(path).unwrap()));
        }
    }
    entries
}

fn user_payload(body: &Value, protocol: &str) -> Value {
    let messages = match protocol {
        OPENAI_RESPONSES_PROTOCOL => &body["input"],
        _ => &body["messages"],
    };
    let mut users = messages
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "user");
    let content = &users.next().unwrap()["content"];
    assert!(users.next().is_none());
    let text = match protocol {
        OPENAI_COMPATIBLE_CHAT_PROTOCOL => content,
        OPENAI_RESPONSES_PROTOCOL | ANTHROPIC_MESSAGES_PROTOCOL => {
            assert_eq!(content.as_array().unwrap().len(), 1);
            &content[0]["text"]
        }
        _ => unreachable!(),
    };
    serde_json::from_str(text.as_str().unwrap()).unwrap()
}

#[test]
fn real_http_markdown_source_only_in_authorized_user_context() {
    use sha2::{Digest, Sha256};

    const MARKER: &str = "synthetic-original-58f31";
    let source = format!("# {MARKER}\r\nQuoted \"text\"\r\n");
    for protocol in PROTOCOLS {
        for authorized in [false, true] {
            let mut fixture = prepare_fixture(protocol);
            let path = fixture.workspace.join("README.md");
            fs::write(&path, &source).unwrap();
            let server = LocalServer::new(response(&fixture, protocol, "after\n", false), false);
            configure_http(&mut fixture, &server.endpoint);
            let mut args = http_args(&fixture);
            if authorized {
                let digest = Sha256::digest(fs::read(&path).unwrap());
                args.extend(["--authorize-source-sha256".into(), format!("{digest:x}")]);
            }
            assert_eq!(
                run_http_args(args, protocol).unwrap(),
                "decision=CompleteLoop loop_status=Completed scope=markdown"
            );
            assert_eq!(fixture.contents("README.md"), "after\n");
            assert_eq!(fixture.contents("OTHER.md"), "untouched\n");
            assert_state(&fixture, LoopStatus::Completed, true);

            let requests = server.finish();
            assert_request(&requests, protocol);
            let (headers, body) = &requests[0];
            let user = user_payload(body, protocol);
            let context = user["context_package"].as_object().unwrap();
            if authorized {
                assert_eq!(
                    context["markdown_source"],
                    json!({"path": "README.md", "content": source})
                );
            } else {
                assert!(!context.contains_key("markdown_source"));
            }
            // Count across the entire wire body, including system and developer text.
            assert!(!headers.contains(MARKER));
            let wire = body.to_string();
            assert_eq!(wire.matches(MARKER).count(), usize::from(authorized));
        }
    }
}

#[test]
fn real_http_partial_expected_is_audited_without_edit_or_draft_retry() {
    use steerbox::execution_query::ExecutionQuery;

    const ORIGINAL: &str = "private-original-381";
    const FRAGMENT: &str = "private-fragment-381";
    const EDIT: &str = "private-edit-381";
    const ACTION: &str = "private-action-381";
    const SUMMARY: &str = "private-summary-381";
    let source = format!("# {ORIGINAL}\r\n{FRAGMENT}\r\n");
    for protocol in PROTOCOLS {
        let mut fixture = prepare_fixture(protocol);
        fixture.config.reported_token_limit = Some(10);
        fs::write(fixture.workspace.join("README.md"), &source).unwrap();
        let mut decision = SyntheticTransport::new(&fixture.workspace, EDIT).action;
        decision["summary"] = json!(SUMMARY);
        decision["action"]["action_id"] = json!(ACTION);
        // A valid, unique substring is not the authorized full source.
        decision["action"]["parameters"]["expected"] = json!(FRAGMENT);
        let server = LocalServer::new(wire_response(protocol, decision, false), false);
        configure_http(&mut fixture, &server.endpoint);
        let mut args = http_args(&fixture);
        args.extend([
            "--authorize-source-sha256".into(),
            source_sha256(source.as_bytes()),
            "--authorize-draft-correction".into(),
            "once".into(),
        ]);
        let warnings = Warnings::default();
        let error = run_http_args_with_warnings(args, protocol, warnings.clone()).unwrap_err();
        let requests = server.finish();
        assert_request(&requests, protocol);
        let user = user_payload(&requests[0].1, protocol);
        assert_eq!(
            user["context_package"]["markdown_source"]["content"],
            source
        );
        assert_state(&fixture, LoopStatus::Failed, false);
        let log = EventLog::open(fixture.config.events_path()).unwrap();
        let query = ExecutionQuery::from_event_log(&log).unwrap();
        let surface = query.surface_snapshot("loop").unwrap();
        let mut failures = surface
            .events
            .iter()
            .filter(|e| e.event_type == "model_call_failed");
        let seq = failures.next().unwrap().sequence_no.unwrap();
        assert!(failures.next().is_none());
        assert_eq!(
            error.to_string(),
            format!("Markdown action rejected; audit_seq={seq}"),
            "{protocol}"
        );
        let assert_public = |text: &str, channel: &str| {
            for marker in [ORIGINAL, FRAGMENT, EDIT, ACTION, SUMMARY, AUTH] {
                assert!(
                    !text.contains(marker),
                    "{protocol}: private data in {channel}"
                );
            }
        };
        assert_public(&error.to_string(), "CLI refusal");
        assert_public(&String::from_utf8(warnings.0.take()).unwrap(), "warnings");
        assert_public(&serde_json::to_string(&surface).unwrap(), "snapshot");
        let page = query
            .events_page("loop", 0, log.read_all().unwrap().len())
            .unwrap();
        assert!(!page.has_more);
        assert_public(&serde_json::to_string(&page).unwrap(), "events page");
        for (path, bytes) in snapshot(&fixture.config.data_root.join(".steerbox")) {
            if let Some(bytes) = bytes {
                assert_public(&String::from_utf8_lossy(&bytes), &path.to_string_lossy());
            }
        }
        let calls = ModelCallStore::open(fixture.config.model_calls_path()).unwrap();
        assert!(calls.read_all().unwrap().is_empty());
        let failures = calls.read_failures().unwrap();
        assert_eq!(failures.len(), 1);
        let state = StateStore::load(fixture.config.state_path()).unwrap();
        let task = state.task_run("task").unwrap();
        assert_eq!(task.budget.model_calls_used, 1);
        assert_eq!(task.budget.tool_calls_used, 0);
        let tokens = task.reported_token_budget().unwrap();
        assert_eq!(tokens.records().len(), 1);
        assert_eq!(
            tokens.records()[0].model_call_id(),
            failures[0].model_call_id
        );
        assert_eq!(tokens.known_total_tokens(), 5);
        assert!(!fixture.config.tool_calls_path().exists());
        assert!(!fixture.config.checkpoints_path().exists());
        assert!(!fixture.config.side_effects_path().exists());
        assert_eq!(fixture.contents("README.md"), source);
        assert_eq!(fixture.contents("OTHER.md"), "untouched\n");
        if let Some(bin) = std::env::var_os("STEERBOX_TEST_INSTALLED_BIN") {
            assert!(Path::new(&bin).is_absolute());
            let before = snapshot(&fixture.config.data_root);
            let output = std::process::Command::new(bin)
                .env_clear()
                .args(["execution", "show"])
                .arg(fixture.config.config_path())
                .arg("loop")
                .output()
                .unwrap();
            assert!(output.status.success(), "{protocol}");
            assert_public(&String::from_utf8_lossy(&output.stdout), "installed stdout");
            assert_public(&String::from_utf8_lossy(&output.stderr), "installed stderr");
            let show: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(show["execution"]["status"], json!(LoopStatus::Failed));
            assert_eq!(show["events"], json!(surface.events));
            assert_eq!(snapshot(&fixture.config.data_root), before);
            println!("installed_partial_refusal_redaction=passed");
        }
    }
}

#[test]
fn real_http_authorized_source_then_tool_free_feedback_on_same_wire_model() {
    use sha2::{Digest, Sha256};
    use steerbox::execution_query::{
        verify_markdown_artifact, MarkdownArtifactStatus, MarkdownResultStatus,
    };

    const SOURCE: &str = "synthetic-source-862da\r\n";
    const EDIT: &str = "synthetic-edit-943cb\n";
    for protocol in PROTOCOLS {
        let mut fixture = prepare_fixture(protocol);
        fixture.config.reported_token_limit = Some(10);
        fs::write(fixture.workspace.join("README.md"), SOURCE).unwrap();
        let server = LocalServer::scripted(
            vec![
                response(&fixture, protocol, EDIT, false),
                wire_response(
                    protocol,
                    json!({"decision":"complete_loop","summary":"verified"}),
                    false,
                ),
            ],
            false,
        );
        configure_http(&mut fixture, &server.endpoint);
        let digest = format!("{:x}", Sha256::digest(SOURCE.as_bytes()));
        let mut args = http_args(&fixture);
        args.extend([
            "--authorize-source-sha256".into(),
            digest.clone(),
            "--authorize-feedback".into(),
            "once".into(),
        ]);
        assert_eq!(
            run_http_args(args, protocol).unwrap(),
            "decision=CompleteLoop loop_status=Completed scope=markdown"
        );
        let requests = server.finish();
        assert_eq!(requests.len(), 2, "{protocol}");
        assert_request(&requests[..1], protocol);
        let first = &requests[0].1;
        assert_eq!(
            user_payload(first, protocol)["context_package"]["markdown_source"],
            json!({"path":"README.md","content":SOURCE})
        );
        assert_eq!(first.to_string().matches(SOURCE.trim()).count(), 1);

        assert_wire_request(&requests[1], protocol);
        let (headers, second) = &requests[1];
        let developer = developer_payload(second, protocol);
        assert_eq!(developer["policy_summary"]["tool_execution"], false);
        assert_eq!(developer["tool_summary"], json!({"tools":[]}));
        for field in ["tools", "tool_choice", "functions", "previous_response_id"] {
            assert!(second.get(field).is_none(), "{protocol}: {field}");
        }
        let user = user_payload(second, protocol);
        assert_eq!(user["context_package"], json!({}));
        let observation: Value =
            serde_json::from_str(user["observation"].as_str().unwrap()).unwrap();
        assert_eq!(
            observation,
            json!({
                "write_status":"written", "verification_status":"passed",
                "content_hash_matches":true, "missing_local_links":0
            })
        );
        let wire = second.to_string();
        for marker in [
            SOURCE.trim(),
            EDIT.trim(),
            &digest,
            fixture.workspace.to_str().unwrap(),
            "README.md",
            "synthetic hidden objective",
            "synthetic hidden observation",
            "edit_markdown",
            "markdown_link_check",
        ] {
            assert!(
                !headers.contains(marker) && !wire.contains(marker),
                "{protocol}: {marker}"
            );
        }
        assert_eq!(fixture.contents("README.md"), EDIT);
        assert_eq!(fixture.contents("OTHER.md"), "untouched\n");
        assert_state(&fixture, LoopStatus::Completed, true);
        let state = StateStore::load(fixture.config.state_path()).unwrap();
        let task = state.task_run("task").unwrap();
        assert_eq!(task.status, steerbox::domain::TaskRunStatus::Succeeded);
        assert_eq!(task.attempts.len(), 1);
        assert_eq!(task.budget.model_calls_used, 2);
        assert_eq!(task.budget.tool_calls_used, 2);
        assert_eq!(task.verification_status, "passed");
        let tokens = task.reported_token_budget().unwrap();
        assert_eq!(tokens.records().len(), 2);
        assert_eq!(tokens.known_total_tokens(), 10);

        let events = EventLog::open(fixture.config.events_path())
            .unwrap()
            .read_all()
            .unwrap();
        let check = events
            .iter()
            .find(|event| event.event_id == "step-1:verification:tool_completed")
            .unwrap();
        assert_eq!(check.event_type, "tool_call_completed");
        assert_eq!(check.payload["tool_id"], "markdown_link_check");
        let sequence = check.sequence_no.unwrap();
        let verify = || {
            verify_markdown_artifact(
                &fixture.config,
                "loop",
                "task",
                &fixture.workspace,
                "README.md",
            )
            .unwrap()
        };
        let intact = verify();
        assert!(intact.verified, "{protocol}: {intact:?}");
        assert_eq!(intact.history_status, MarkdownResultStatus::Success);
        assert_eq!(intact.verification_sequence, Some(sequence));
        assert_eq!(
            intact.artifact_status,
            MarkdownArtifactStatus::MatchesCheckpoint
        );
        assert_eq!(intact.content_hash_matches, Some(true));
        assert_eq!(intact.missing_local_links, Some(0));

        fs::write(fixture.workspace.join("README.md"), EDIT.trim_end()).unwrap();
        let changed = verify();
        assert!(!changed.verified, "{protocol}: {changed:?}");
        assert_eq!(changed.history_status, MarkdownResultStatus::Success);
        assert_eq!(changed.verification_sequence, Some(sequence));
        assert_eq!(
            changed.artifact_status,
            MarkdownArtifactStatus::ContentChanged
        );
        assert_eq!(changed.content_hash_matches, Some(false));
        assert_eq!(changed.missing_local_links, None);
    }
}

fn completed_markdown_feedback_fixture() -> Fixture {
    let protocol = OPENAI_COMPATIBLE_CHAT_PROTOCOL;
    let mut fixture = prepare_fixture(protocol);
    fixture.config.reported_token_limit = Some(10);
    let server = LocalServer::scripted(
        vec![
            response(&fixture, protocol, "after\n", false),
            wire_response(
                protocol,
                json!({"decision":"complete_loop","summary":"verified"}),
                false,
            ),
        ],
        false,
    );
    configure_http(&mut fixture, &server.endpoint);
    let mut args = http_args(&fixture);
    args.extend(["--authorize-feedback".into(), "once".into()]);
    run_http_args(args, protocol).unwrap();
    assert_eq!(server.finish().len(), 2);
    fixture
}

#[test]
fn real_http_markdown_feedback_requires_task_success_for_verified_artifact() {
    use steerbox::domain::TaskRunStatus;
    use steerbox::execution_query::{
        provider_markdown_summary, verify_markdown_artifact, MarkdownArtifactStatus,
        MarkdownResultStatus,
    };

    let fixture = completed_markdown_feedback_fixture();
    let path = fixture.config.events_path();
    let events = EventLog::read_existing(&path).unwrap();
    let summary = || {
        provider_markdown_summary(&fixture.config, "loop", "task")
            .unwrap()
            .unwrap()
    };
    let verify = || {
        verify_markdown_artifact(
            &fixture.config,
            "loop",
            "task",
            &fixture.workspace,
            "README.md",
        )
        .unwrap()
    };
    let complete = summary();
    assert_eq!(complete.status, MarkdownResultStatus::Success);
    assert_verified_artifact(serde_json::to_value(&complete).unwrap(), &events, 1);
    let intact = verify();
    assert_eq!(intact.history_status, MarkdownResultStatus::Success);
    assert!(intact.verified);

    let prefixes = [
        ("loop_completed", 1),
        ("task_run_model_settled", 2),
        ("attempt_finished", 2),
    ];
    let actual = prefixes.map(|(last, settlements)| {
        let end = events.iter().rposition(|e| e.event_type == last).unwrap();
        let prefix = &events[..=end];
        let state = StateStore::rebuild(prefix).unwrap();
        let task = state.task_run("task").unwrap();
        assert_eq!(task.status, TaskRunStatus::Running, "{last}");
        assert_eq!(
            task.reported_token_budget().unwrap().records().len(),
            settlements,
            "{last}"
        );

        let mut bytes = Vec::new();
        for event in prefix {
            serde_json::to_writer(&mut bytes, event).unwrap();
            bytes.push(b'\n');
        }
        fs::write(&path, bytes).unwrap();
        let report = summary();
        let artifact = verify();
        assert_eq!(report.loop_status, LoopStatus::Completed, "{last}");
        assert_eq!(
            report.verification_sequence, complete.verification_sequence,
            "{last}"
        );
        (
            report.status,
            report.verified_artifact.is_some(),
            artifact.history_status,
            artifact.verified,
            artifact.artifact_status,
        )
    });
    assert_eq!(
        actual,
        [(
            MarkdownResultStatus::Partial,
            false,
            MarkdownResultStatus::Partial,
            false,
            MarkdownArtifactStatus::InsufficientEvidence,
        ); 3],
        "prefixes: {prefixes:?}"
    );
}

#[test]
fn real_http_markdown_feedback_rejects_unreconciled_success_history() {
    use steerbox::domain::{EventEnvelope, TaskRunStatus};
    use steerbox::execution_query::{
        provider_markdown_summary, verify_markdown_artifact, MarkdownArtifactStatus,
        MarkdownResultStatus,
    };

    let fixture = completed_markdown_feedback_fixture();
    let path = fixture.config.events_path();
    let original = EventLog::read_existing(&path).unwrap();
    let summary = || {
        provider_markdown_summary(&fixture.config, "loop", "task")
            .unwrap()
            .unwrap()
    };
    let complete = summary();
    assert_eq!(complete.status, MarkdownResultStatus::Success);
    assert!(complete.verified_artifact.is_some());

    let mut mismatches = Vec::new();
    let mut check = |case: &str, events: &[EventEnvelope]| {
        // The task alone still looks successful. Only cross-checking the call history can reject it.
        let state = StateStore::rebuild(events).unwrap();
        let task = state.task_run("task").unwrap();
        assert_eq!(task.status, TaskRunStatus::Succeeded, "{case}");
        assert_eq!(task.verification_status, "passed", "{case}");
        let mut bytes = Vec::new();
        for event in events {
            serde_json::to_writer(&mut bytes, event).unwrap();
            bytes.push(b'\n');
        }
        fs::write(&path, bytes).unwrap();
        let report = summary();
        let artifact = verify_markdown_artifact(
            &fixture.config,
            "loop",
            "task",
            &fixture.workspace,
            "README.md",
        )
        .unwrap();
        assert_eq!(report.loop_status, LoopStatus::Completed, "{case}");
        if report.status != MarkdownResultStatus::Partial
            || report.verified_artifact.is_some()
            || artifact.history_status != MarkdownResultStatus::Partial
            || artifact.verified
            || artifact.artifact_status != MarkdownArtifactStatus::InsufficientEvidence
        {
            mismatches.push((
                case.to_owned(),
                report.status,
                report.verified_artifact,
                artifact,
            ));
        }
    };

    for (index, step) in ["step-1", "step-2"].into_iter().enumerate() {
        let mut events = original.clone();
        let usage = events
            .iter_mut()
            .filter(|e| e.event_type == "task_run_model_settled")
            .nth(index)
            .unwrap();
        assert_eq!(usage.payload["model_call_id"], format!("call-loop-{step}"));
        assert_eq!(usage.payload["input_tokens"], 3);
        assert_eq!(usage.payload["output_tokens"], 2);
        usage.payload["input_tokens"] = json!(2);
        usage.payload["output_tokens"] = json!(3);
        check(&format!("{step} usage split"), &events);
    }

    let mut foreign = original.clone();
    for event in foreign.iter_mut().filter(|e| {
        e.attempt_id.is_some() && (e.aggregate_type == "task_run" || e.event_type == "loop_started")
    }) {
        event.attempt_id = Some("foreign-attempt".into());
    }
    check("foreign lifecycle attempt", &foreign);
    for field in ["route_decision_id", "resolved_prompt_pack_id"] {
        let mut events = original.clone();
        let start = events
            .iter_mut()
            .find(|e| e.event_type == "attempt_started")
            .unwrap();
        start.payload[field] = json!("foreign");
        check(field, &events);
    }

    // Preserve sequence numbers and a replayable lifecycle without the selected charges.
    for (case, kinds) in [
        (
            "missing feedback charge",
            &["task_run_model_step_consumed", "task_run_model_settled"][..],
        ),
        (
            "missing verifier charge",
            &["task_run_tool_call_consumed"][..],
        ),
    ] {
        let mut events = original.clone();
        for kind in kinds {
            let row = events.iter_mut().rfind(|e| e.event_type == *kind).unwrap();
            row.event_type = "task_run_heartbeat".into();
            row.payload = json!({});
        }
        check(case, &events);
    }
    assert!(
        mismatches.is_empty(),
        "unreconciled histories: {mismatches:?}"
    );
}

const BROKEN_DRAFT: &str = "[a](private-broken-a.md)\n[b](private-broken-b.md)\n";
const VALID_DRAFT: &str = "[ok](OTHER.md)\n";

fn check_http_append(protocol: &str, append: &str, expected_suffix: &str, succeeds: bool) {
    use steerbox::execution_query::{verify_markdown_artifact, MarkdownResultStatus};

    const MARKER: &str = "synthetic-private-original-d88";
    let mut fixture = prepare_fixture(protocol);
    let source = format!("# {MARKER}\r\nOriginal without trailing LF");
    fs::write(fixture.workspace.join("README.md"), &source).unwrap();
    let mut decision = SyntheticTransport::new(&fixture.workspace, "").action;
    decision["action"]["parameters"] = json!({"path":"README.md","append":append});
    decision["action"]["action_id"] = json!(MARKER);
    decision["summary"] = json!("synthetic-d88-model-label");
    let server = LocalServer::new(wire_response(protocol, decision, false), false);
    configure_http(&mut fixture, &server.endpoint);
    let mut args = http_args(&fixture);
    args.extend(["--append-only".into(), "once".into()]);
    let result = run_http_args(args, protocol);

    let requests = server.finish();
    assert_eq!(requests.len(), 1, "{protocol}: append must never retry");
    assert_wire_request(&requests[0], protocol);
    let (headers, body) = &requests[0];
    assert!(!headers.contains(MARKER));
    let wire = body.to_string();
    assert!(!wire.contains(MARKER));
    assert!(!wire.contains("Copy it exactly into expected"));
    assert!(!wire.contains("entire updated file"));
    let user = user_payload(body, protocol);
    let context = &user["context_package"];
    assert_eq!(context["allowed_paths"], json!(["README.md"]));
    assert!(context.get("markdown_source").is_none());
    let developer = developer_payload(body, protocol);
    let summary = &developer["tool_summary"];
    assert_eq!(summary["decision_for_action"], "complete_loop");
    let schema = &summary["action_schema"];
    assert_eq!(schema["tool_id"], "edit_markdown");
    let parameters = schema["parameters"].as_object().unwrap();
    assert_eq!(parameters.len(), 2);
    for key in ["path", "append"] {
        assert!(!parameters[key].as_str().unwrap().trim().is_empty());
    }
    assert_eq!(
        schema["verification"]["verifier_tool_id"],
        "markdown_link_check"
    );
    let paths = schema["path_scope"]["allowed_paths"].as_array().unwrap();
    assert_eq!(paths.len(), 1);
    assert!(!paths[0].as_str().unwrap().trim().is_empty());

    let expected = if succeeds {
        assert_eq!(
            result.unwrap(),
            "decision=CompleteLoop loop_status=Completed scope=markdown"
        );
        assert_state(&fixture, LoopStatus::Completed, true);
        MarkdownResultStatus::Success
    } else {
        assert_eq!(result.unwrap_err().to_string(), EXECUTION_FAILED);
        assert_state(&fixture, LoopStatus::Failed, false);
        MarkdownResultStatus::Failed
    };
    assert_eq!(
        fixture.contents("README.md"),
        format!("{source}{expected_suffix}")
    );
    assert_eq!(fixture.contents("OTHER.md"), "untouched\n");
    let calls = ModelCallStore::open(fixture.config.model_calls_path())
        .unwrap()
        .read_all()
        .unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].verification_status,
        if succeeds { "passed" } else { "failed" }
    );
    let events = EventLog::open(fixture.config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    let mut checks = events.iter().filter(|event| {
        event.event_type == "tool_call_completed"
            && event.payload["tool_id"] == "markdown_link_check"
    });
    let sequence = checks.next().unwrap().sequence_no.unwrap();
    assert!(checks.next().is_none());
    assert_eq!(
        events
            .iter()
            .filter(|e| e.event_type == "model_action_verified")
            .count(),
        usize::from(succeeds)
    );
    if !succeeds {
        assert!(events.iter().any(|event| {
            event.event_type == "model_action_failed"
                && event.payload["verification_sequence"].as_u64() == Some(sequence)
                && event.payload["verification_failure"] == "missing_local_links"
                && event.payload["missing_local_links"] == 2
        }));
    }
    let artifact = verify_markdown_artifact(
        &fixture.config,
        "loop",
        "task",
        &fixture.workspace,
        "README.md",
    )
    .unwrap();
    assert_eq!(artifact.history_status, expected, "{protocol}");
    assert_eq!(artifact.verified, succeeds, "{protocol}");
    assert_eq!(artifact.verification_sequence, Some(sequence));
    let history = snapshot(fixture.config.events_path().parent().unwrap());
    for bytes in history.values().flatten() {
        let text = String::from_utf8_lossy(bytes);
        for marker in [
            MARKER,
            "synthetic-d88-model-label",
            "synthetic-d88-fragment",
        ] {
            assert!(!text.contains(marker), "unexpected audit echo: {marker}");
        }
    }

    // The test has stopped its loopback server. The installed CLI only reads evidence.
    if let Some(bin) = std::env::var_os("STEERBOX_TEST_INSTALLED_BIN") {
        let workspace_before = snapshot(&fixture.workspace);
        let status = if succeeds {
            LoopStatus::Completed
        } else {
            LoopStatus::Failed
        };
        let installed = installed_history(&fixture, &bin, &calls, status);
        assert_eq!(installed["verification_sequence"], sequence);
        if succeeds {
            assert_verified_artifact(installed, &events, 1);
            let before = snapshot(&fixture.config.data_root);
            let output = std::process::Command::new(&bin)
                .env_clear()
                .args(["execution", "verify-markdown"])
                .arg(fixture.config.config_path())
                .args(["loop", "task"])
                .arg(&fixture.workspace)
                .arg("README.md")
                .output()
                .unwrap();
            assert!(output.status.success(), "{protocol}");
            let report: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(report, serde_json::to_value(artifact).unwrap());
            assert_eq!(report["artifact_status"], "matches_checkpoint");
            assert_eq!(report["missing_local_links"], 0);
            assert_eq!(snapshot(&fixture.config.data_root), before);
            println!("installed_append_success=passed protocol={protocol} http=test_loopback");
        } else {
            let failure = &installed["failure"];
            assert_eq!(failure["stage"], "post_write_verification");
            assert_eq!(failure["reason"], "missing_local_links");
            assert_eq!(failure["missing_local_links"], 2);
            assert_eq!(failure["write_recorded"], true);
            assert_eq!(failure["next_step"], "diagnose_markdown");
            println!("installed_append_failure=passed protocol={protocol} http=test_loopback");
        }
        assert_eq!(snapshot(&fixture.workspace), workspace_before, "{protocol}");
    }
}

#[test]
fn real_http_markdown_append_only_three_protocols_preserve_private_source() {
    let append = format!("synthetic-d88-fragment\n{VALID_DRAFT}");
    for protocol in PROTOCOLS {
        check_http_append(protocol, &append, &format!("\n{append}"), true);
    }
}

#[test]
fn real_http_markdown_append_only_broken_links_fail_after_write_without_retry() {
    let append = format!("\n\nsynthetic-d88-fragment\n{BROKEN_DRAFT}");
    for protocol in PROTOCOLS {
        check_http_append(protocol, &append, &append, false);
    }
}

fn assert_draft_projection(
    fixture: &Fixture,
    events: &[steerbox::domain::EventEnvelope],
    status: LoopStatus,
    rejected: usize,
    switched: bool,
) {
    use steerbox::domain::{AttemptReason, AttemptStatus, LoopBudget, TaskRunStatus};
    use steerbox::reported_token_budget::{ReportedTokenBudget, ReportedTokenBudgetError};

    let state = StateStore::load(fixture.config.state_path()).unwrap();
    assert_eq!(state, StateStore::rebuild(events).unwrap());
    assert_eq!(state.loop_run("loop").unwrap().status, status);
    assert_eq!(state.task_runs().count(), 1);
    let task = state.task_run("task").expect("missing draft TaskRun");
    let rows = |kind: &str| {
        events
            .iter()
            .filter(|e| e.event_type == kind)
            .collect::<Vec<_>>()
    };
    let mut ids = std::collections::HashSet::new();
    assert!(events.iter().all(|e| ids.insert(&e.event_id)));
    let writes = usize::from(status == LoopStatus::Completed);
    let attempts = 1 + usize::from(switched);
    let starts = rows("attempt_started");
    let finishes = rows("attempt_finished");
    assert_eq!(starts.len(), attempts);
    assert_eq!(
        finishes.len(),
        attempts - usize::from(status == LoopStatus::Paused)
    );
    assert_eq!(task.attempts.len(), attempts);
    let initial = &task.attempts[0];
    let last = task.attempts.last().unwrap();
    assert_eq!(initial.reason, AttemptReason::Initial);
    assert_eq!(initial.parent_attempt_id, None);
    assert_eq!(task.current_attempt_id.as_ref(), Some(&last.attempt_id));
    let (task_status, attempt_status) = match status {
        LoopStatus::Completed => (TaskRunStatus::Succeeded, AttemptStatus::Succeeded),
        LoopStatus::Failed => (TaskRunStatus::Failed, AttemptStatus::Failed),
        LoopStatus::Paused => (TaskRunStatus::Running, AttemptStatus::Running),
        LoopStatus::Cancelled => (TaskRunStatus::Cancelled, AttemptStatus::Cancelled),
        _ => panic!("unexpected draft status"),
    };
    assert_eq!(task.status, task_status);
    assert_eq!(last.status, attempt_status);
    let switches = rows("markdown_draft_attempt_switched");
    assert_eq!(switches.len(), usize::from(switched));
    if switched {
        assert_eq!(initial.status, AttemptStatus::Failed);
        assert_eq!(initial.verification_status, "markdown_draft_rejected");
        assert_eq!(last.reason, AttemptReason::Retry);
        assert_eq!(last.parent_attempt_id.as_ref(), Some(&initial.attempt_id));
        assert_eq!(switches[0].attempt_id.as_ref(), Some(&last.attempt_id));
        assert_eq!(switches[0].payload["parent_attempt_id"], initial.attempt_id);
        assert!(finishes[0].sequence_no < starts[1].sequence_no);
        assert!(starts[1].sequence_no < switches[0].sequence_no);
    }

    let store = ModelCallStore::open(fixture.config.model_calls_path()).unwrap();
    let calls = store.read_all().unwrap();
    let failures = store.read_failures().unwrap();
    let ledger = calls
        .iter()
        .map(|c| {
            (
                &c.model_call_id,
                &c.route_decision_id,
                &c.resolved_prompt_pack_id,
                c.input_tokens,
                c.output_tokens,
            )
        })
        .chain(failures.iter().map(|f| {
            (
                &f.model_call_id,
                &f.route_decision_id,
                &f.resolved_prompt_pack_id,
                f.input_tokens,
                f.output_tokens,
            )
        }));
    let limit = fixture.config.reported_token_limit;
    let mut tokens = limit.map(ReportedTokenBudget::new);
    let charges = rows("task_run_model_step_consumed");
    let models = rows("model_call_started");
    let settlements = rows("task_run_model_settled");
    assert_eq!(charges.len(), calls.len() + failures.len());
    assert_eq!(models.len(), charges.len());
    assert_eq!(settlements.len(), limit.map_or(0, |_| charges.len()));
    if charges.len() == 2 {
        let end = events.iter().position(|e| e == charges[1]).unwrap();
        let prefix = StateStore::rebuild(&events[..end]).unwrap();
        let before = prefix.task_run("task").unwrap();
        assert_eq!(before.status, TaskRunStatus::Running);
        assert_eq!(before.budget.consecutive_verification_failures, 1);
        assert_eq!(before.budget.model_calls_used, 1);
        assert_eq!(before.budget.tool_calls_used, 0);
        if let Some(tokens) = before.reported_token_budget() {
            assert_eq!(tokens.known_total_tokens(), 5);
        }
    }
    for (i, (id, route, pack, input, output)) in ledger.enumerate() {
        let attempt = if switched && i == 1 { last } else { initial };
        if i == 0 || switched {
            assert_eq!(attempt.route_decision_id.as_ref(), Some(route));
            assert_eq!(attempt.resolved_prompt_pack_id.as_ref(), Some(pack));
        }
        assert_eq!(charges[i].attempt_id.as_ref(), Some(&attempt.attempt_id));
        assert_eq!(charges[i].payload["model_call_id"], *id);
        assert!(charges[i].sequence_no < models[i].sequence_no);
        assert_eq!(models[i].attempt_id.as_ref(), Some(&attempt.attempt_id));
        assert_eq!(models[i].payload["model_call_id"], *id);
        assert_eq!(models[i].payload["route_decision_id"], *route);
        assert_eq!(models[i].payload["resolved_prompt_pack_id"], *pack);
        assert!(attempt.evidence_refs.contains(&models[i].event_id));
        if let Some(budget) = &mut tokens {
            let result = budget.settle(id, input, output);
            if input.is_none() || output.is_none() {
                assert_eq!(result, Err(ReportedTokenBudgetError::UnknownUsage));
            } else {
                result.unwrap();
            }
            assert_eq!(settlements[i].payload, json!(budget.records()[i]));
            assert_eq!(
                settlements[i].attempt_id.as_ref(),
                Some(&attempt.attempt_id)
            );
            assert!(models[i].sequence_no < settlements[i].sequence_no);
            if i + 1 < charges.len() {
                assert!(settlements[i].sequence_no < charges[i + 1].sequence_no);
            }
            if switched && i == 0 {
                assert!(settlements[i].sequence_no < finishes[0].sequence_no);
            }
        }
    }
    assert_eq!(task.reported_token_budget(), tokens.as_ref());
    let alternate = fixture.config.model_profiles.len() == 2;
    let mut budget = LoopBudget::new(2, 2, 2, 1 + u32::from(alternate), 0, 2, 2, 2);
    assert_eq!(events[0].event_type, "task_run_started");
    assert_eq!(events[0].attempt_id, None);
    assert_eq!(events[0].payload["budget"], json!(budget));
    budget.attempts_used = attempts as u32;
    budget.steps_used = charges.len() as u32;
    budget.model_calls_used = budget.steps_used;
    budget.tool_calls_used = (writes * 2) as u32;
    budget.consecutive_verification_failures = if writes == 1 { 0 } else { rejected as u32 };
    assert_eq!(task.budget, budget);
    let debits = rows("task_run_verification_failure_consumed");
    let resets = rows("task_run_verification_failures_reset");
    let rejections = rows("model_call_draft_rejected");
    assert_eq!(debits.len(), rejected);
    assert_eq!(rejections.len(), rejected);
    assert_eq!(resets.len(), usize::from(rejected > 0 && writes == 1));
    for i in 0..rejected {
        assert_eq!(debits[i].attempt_id, models[i].attempt_id);
        assert_eq!(rejections[i].attempt_id, models[i].attempt_id);
        assert_eq!(
            rejections[i].payload["model_call_id"],
            calls[i].model_call_id
        );
        let draft = rows("markdown_draft_rejected")[i];
        assert!(models[i].sequence_no < draft.sequence_no);
        assert!(draft.sequence_no < debits[i].sequence_no);
        assert!(debits[i].sequence_no < rejections[i].sequence_no);
        let owner = if switched && i == 1 { last } else { initial };
        assert!(owner.evidence_refs.contains(&rejections[i].event_id));
        assert_eq!(calls[i].tool_call_count, 0);
        assert_eq!(
            calls[i].error_class.as_deref(),
            Some("markdown_draft_rejected")
        );
    }
    for kind in [
        "model_action_started",
        "file_change_recorded",
        "model_action_verified",
    ] {
        assert_eq!(rows(kind).len(), writes, "{kind}");
    }
    let tools = rows("task_run_tool_call_consumed");
    assert_eq!(tools.len(), writes * 2);
    if writes == 1 {
        assert_eq!(task.verification_status, "passed");
        assert_eq!(last.verification_status, "passed");
        let step = format!("step-{}", calls.len());
        assert_eq!(calls.last().unwrap().tool_call_count, 2);
        assert_eq!(
            tools[0].payload,
            json!({"step_id":step,"tool_id":"edit_markdown"})
        );
        assert_eq!(
            tools[1].payload,
            json!({"step_id":format!("{step}:verification"),"tool_id":"markdown_link_check"})
        );
        assert!(tools[0].sequence_no < rows("file_change_recorded")[0].sequence_no);
        assert!(tools[1].sequence_no < rows("tool_call_requested")[0].sequence_no);
        if rejected > 0 {
            assert_eq!(resets[0].attempt_id.as_ref(), Some(&last.attempt_id));
            assert!(rows("model_action_verified")[0].sequence_no < resets[0].sequence_no);
            assert!(resets[0].sequence_no < finishes.last().unwrap().sequence_no);
        }
    }
}

// Called only after the intact two-call fixture passed both delivery queries.
fn assert_draft_history_required(
    fixture: &Fixture,
    original: &[steerbox::domain::EventEnvelope],
    switched: bool,
) {
    use steerbox::domain::{EventEnvelope, TaskRunStatus};
    use steerbox::execution_query::{
        provider_markdown_summary, verify_markdown_artifact, MarkdownArtifactStatus,
        MarkdownResultStatus,
    };

    let check = |case: &str, events: &[EventEnvelope], status| {
        let state = StateStore::rebuild(events).unwrap();
        assert_eq!(
            state.loop_run("loop").unwrap().status,
            LoopStatus::Completed
        );
        assert_eq!(state.task_run("task").unwrap().status, status, "{case}");
        let mut bytes = Vec::new();
        for event in events {
            serde_json::to_writer(&mut bytes, event).unwrap();
            bytes.push(b'\n');
        }
        fs::write(fixture.config.events_path(), bytes).unwrap();
        let report = provider_markdown_summary(&fixture.config, "loop", "task")
            .unwrap()
            .unwrap();
        assert_eq!(report.status, MarkdownResultStatus::Partial, "{case}");
        assert!(report.verified_artifact.is_none(), "{case}");
        let artifact = verify_markdown_artifact(
            &fixture.config,
            "loop",
            "task",
            &fixture.workspace,
            "README.md",
        )
        .unwrap();
        assert!(!artifact.verified, "{case}");
        assert_eq!(
            artifact.history_status,
            MarkdownResultStatus::Partial,
            "{case}"
        );
        assert_eq!(
            artifact.artifact_status,
            MarkdownArtifactStatus::InsufficientEvidence,
            "{case}"
        );
    };
    for kind in [
        "loop_completed",
        "task_run_model_settled",
        "attempt_finished",
    ] {
        let end = original.iter().rposition(|e| e.event_type == kind).unwrap();
        check(kind, &original[..=end], TaskRunStatus::Running);
    }
    // These mutations still replay as Succeeded. The independent call and
    // verification evidence must agree even when the final totals match.
    let second = |kind: &str| {
        original
            .iter()
            .enumerate()
            .filter(|(_, e)| e.event_type == kind)
            .nth(1)
            .unwrap()
            .0
    };
    let after_charge = second("task_run_model_step_consumed") + 1;
    let start = second("model_call_started");
    let settlement = second("task_run_model_settled");
    assert!(after_charge <= start && start < settlement);
    let mut early = original.to_vec();
    early[after_charge..=settlement].rotate_right(1);
    for i in after_charge..=settlement {
        early[i].sequence_no = original[i].sequence_no;
    }
    // Keep the verification link valid when its tool receipt moves one slot.
    let tool = early
        .iter()
        .position(|e| e.event_type == "tool_call_completed")
        .unwrap();
    let verified = early
        .iter()
        .position(|e| e.event_type == "model_action_verified")
        .unwrap();
    early[verified].payload["verification_sequence"] = json!(early[tool].sequence_no.unwrap());
    check(
        "premature second settlement",
        &early,
        TaskRunStatus::Succeeded,
    );

    let mut events = original.to_vec();
    let evidence = events
        .iter_mut()
        .find(|e| e.event_type == "task_run_evidence")
        .unwrap();
    evidence.event_type = "task_run_heartbeat".into();
    evidence.payload = json!({});
    check(
        "missing first draft evidence",
        &events,
        TaskRunStatus::Succeeded,
    );

    for i in 0..2 {
        let mut events = original.to_vec();
        let usage = events
            .iter_mut()
            .filter(|e| e.event_type == "task_run_model_settled")
            .nth(i)
            .unwrap();
        assert_eq!(usage.payload["input_tokens"], 3);
        assert_eq!(usage.payload["output_tokens"], 2);
        usage.payload["input_tokens"] = json!(2);
        usage.payload["output_tokens"] = json!(3);
        check(
            &format!("usage split {i}"),
            &events,
            TaskRunStatus::Succeeded,
        );
    }
    let mut events = original.to_vec();
    for kind in [
        "task_run_verification_failure_consumed",
        "task_run_verification_failures_reset",
    ] {
        let row = events.iter_mut().find(|e| e.event_type == kind).unwrap();
        row.event_type = "task_run_heartbeat".into();
    }
    check(
        "missing rejection accounting",
        &events,
        TaskRunStatus::Succeeded,
    );
    if switched {
        let mut events = original.to_vec();
        let switch = events
            .iter_mut()
            .find(|e| e.event_type == "markdown_draft_attempt_switched")
            .unwrap();
        switch.payload["parent_attempt_id"] = json!("foreign-parent");
        check("wrong switch parent", &events, TaskRunStatus::Succeeded);

        for (kind, field, value) in [
            ("attempt_finished", "verification_status", "not_run"),
            ("attempt_started", "reason", "fallback"),
            ("attempt_started", "resolved_prompt_pack_id", "other-pack"),
        ] {
            let mut events = original.to_vec();
            let index = usize::from(kind == "attempt_started");
            let row = events
                .iter_mut()
                .filter(|e| e.event_type == kind)
                .nth(index)
                .unwrap();
            row.payload[field] = json!(value);
            check(field, &events, TaskRunStatus::Succeeded);
        }
    }
}

#[test]
fn draft_correction_with_budget_stops_on_incomplete_usage() {
    for protocol in PROTOCOLS {
        let fields = if protocol == OPENAI_COMPATIBLE_CHAT_PROTOCOL {
            ["prompt_tokens", "completion_tokens"]
        } else {
            ["input_tokens", "output_tokens"]
        };
        for omitted in [None, Some(fields[0]), Some(fields[1])] {
            let mut fixture = prepare_fixture(protocol);
            fixture.config.reported_token_limit = Some(100);
            let original = fixture.contents("README.md");
            let mut first: Value = serde_json::from_str(&response(
                &fixture,
                protocol,
                "[broken](absent.md)\n",
                false,
            ))
            .unwrap();
            if let Some(field) = omitted {
                assert!(first["usage"]
                    .as_object_mut()
                    .unwrap()
                    .remove(field)
                    .is_some());
            } else {
                assert!(first.as_object_mut().unwrap().remove("usage").is_some());
            }
            let server = LocalServer::scripted(
                vec![
                    first.to_string(),
                    response(&fixture, protocol, "unexpected second edit\n", false),
                ],
                false,
            );
            configure_http(&mut fixture, &server.endpoint);
            let mut args = http_args(&fixture);
            args.extend([
                "--authorize-source-sha256".into(),
                source_sha256(original.as_bytes()),
                "--authorize-draft-correction".into(),
                "once".into(),
            ]);
            let result = run_http_args(args, protocol);
            assert_eq!(server.finish().len(), 1, "{protocol}: {omitted:?}");
            assert!(result.is_err());
            assert_eq!(fixture.contents("README.md"), original);
            let events = EventLog::open(fixture.config.events_path())
                .unwrap()
                .read_all()
                .unwrap();
            let rejected = events
                .iter()
                .any(|event| event.event_type == "markdown_draft_rejected");
            assert!(!events.iter().any(|event| matches!(
                event.event_type.as_str(),
                "model_action_started" | "file_change_recorded" | "loop_completed"
            )));
            let store = ModelCallStore::open(fixture.config.model_calls_path()).unwrap();
            let calls = store.read_all().unwrap();
            let failures = store.read_failures().unwrap();
            let parse_failed = protocol == OPENAI_RESPONSES_PROTOCOL && omitted.is_some();
            assert_draft_projection(
                &fixture,
                &events,
                LoopStatus::Failed,
                usize::from(!parse_failed),
                false,
            );
            if parse_failed {
                // Actions require both counters even when the total is known.
                assert!(!rejected);
                assert!(calls.is_empty());
                assert_eq!(failures.len(), 1);
                let failure = &failures[0];
                assert_eq!(failure.failure_class, "response_parse");
                assert_eq!(failure.reported_total_tokens, Some(5));
                assert_eq!(
                    failure.input_tokens,
                    (omitted == Some(fields[1])).then_some(3)
                );
                assert_eq!(
                    failure.output_tokens,
                    (omitted == Some(fields[0])).then_some(2)
                );
                assert!(events.iter().any(|e| e.event_type == "model_call_failed"));
                continue;
            }
            assert!(rejected, "{protocol}: {omitted:?}");
            assert!(failures.is_empty());
            assert_eq!(calls.len(), 1);
            assert_eq!(
                calls[0].input_tokens,
                (omitted == Some(fields[1])).then_some(3)
            );
            assert_eq!(
                calls[0].output_tokens,
                (omitted == Some(fields[0])).then_some(2)
            );
        }
    }
}

#[test]
fn cross_protocol_draft_correction_writes_once_and_preserves_attempts() {
    run_cross_protocol_drafts(CrossDraft::Corrected);
}

#[test]
fn cross_protocol_draft_correction_exhausted_budget_skips_alternate() {
    run_cross_protocol_drafts(CrossDraft::Exhausted);
}

#[test]
fn cross_protocol_draft_unknown_usage_skips_alternate() {
    run_cross_protocol_drafts(CrossDraft::UnknownUsage);
}

#[test]
fn cross_protocol_draft_second_rejection_never_writes() {
    run_cross_protocol_drafts(CrossDraft::RejectedTwice);
}

#[test]
fn cross_protocol_draft_correction_valid_first_draft_skips_alternate() {
    run_cross_protocol_drafts(CrossDraft::FirstAccepted);
}

#[test]
fn cross_protocol_draft_intervention_before_alternate_response() {
    for kind in [CommandKind::Pause, CommandKind::Cancel] {
        run_cross_protocol_drafts(CrossDraft::Interrupted(kind));
    }
}

enum CrossDraft {
    Corrected,
    FirstAccepted,
    Exhausted,
    UnknownUsage,
    RejectedTwice,
    Interrupted(CommandKind),
}

fn run_cross_protocol_drafts(case: CrossDraft) {
    use steerbox::execution_query::{
        provider_markdown_summary, verify_markdown_artifact, MarkdownResultStatus,
    };

    const ALTERNATE: &str = "draft-alternate";
    let accepted_first = matches!(case, CrossDraft::FirstAccepted);
    let first_draft = if accepted_first {
        VALID_DRAFT
    } else {
        BROKEN_DRAFT
    };
    let second_draft = if matches!(case, CrossDraft::RejectedTwice) {
        BROKEN_DRAFT
    } else {
        VALID_DRAFT
    };
    let limit = if matches!(case, CrossDraft::Exhausted) {
        5
    } else {
        10
    };
    let stop = match case {
        CrossDraft::Interrupted(kind) => Some(kind),
        _ => None,
    };
    let switched = matches!(
        case,
        CrossDraft::Corrected | CrossDraft::RejectedTwice | CrossDraft::Interrupted(_)
    );
    let rejected =
        usize::from(!accepted_first) + usize::from(matches!(case, CrossDraft::RejectedTwice));
    let status = match case {
        CrossDraft::Interrupted(CommandKind::Pause) => LoopStatus::Paused,
        CrossDraft::Interrupted(CommandKind::Cancel) => LoopStatus::Cancelled,
        CrossDraft::Interrupted(_) => unreachable!(),
        CrossDraft::FirstAccepted | CrossDraft::Corrected => LoopStatus::Completed,
        _ => LoopStatus::Failed,
    };
    for first in PROTOCOLS {
        for second in PROTOCOLS.into_iter().filter(|p| *p != first) {
            let mut fixture = prepare_fixture(first);
            let source = fixture.contents("README.md");
            let draft_response = |protocol: &str, draft: &str, cached: u64| {
                let body = response(&fixture, protocol, draft, false);
                if !matches!(case, CrossDraft::Corrected) {
                    return body;
                }
                let mut wire: Value = serde_json::from_str(&body).unwrap();
                let usage = &mut wire["usage"];
                match protocol {
                    OPENAI_COMPATIBLE_CHAT_PROTOCOL => {
                        usage["prompt_tokens_details"] = json!({"cached_tokens": cached});
                    }
                    OPENAI_RESPONSES_PROTOCOL => {
                        usage["input_tokens_details"] = json!({"cached_tokens": cached});
                    }
                    ANTHROPIC_MESSAGES_PROTOCOL => {
                        // Messages reports uncached input separately from cache reads.
                        usage["input_tokens"] = json!(3 - cached);
                        usage["cache_read_input_tokens"] = json!(cached);
                    }
                    _ => unreachable!(),
                }
                wire.to_string()
            };
            let mut body = draft_response(first, first_draft, 2);
            if matches!(case, CrossDraft::UnknownUsage) {
                let mut wire: Value = serde_json::from_str(&body).unwrap();
                assert!(wire.as_object_mut().unwrap().remove("usage").is_some());
                body = wire.to_string();
            }
            let primary = LocalServer::new(body, false);
            let path = fixture.workspace.join("README.md");
            let expected = source.clone();
            let commands = fixture.config.commands_path();
            let alternate = LocalServer::scripted_with_check(
                vec![draft_response(second, second_draft, 0)],
                false,
                move || {
                    assert_eq!(fs::read_to_string(&path).unwrap(), expected);
                    if let Some(kind) = stop {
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
                        UserCommandInbox::open(commands.clone())
                            .submit(command)
                            .unwrap();
                    }
                },
            );
            fixture.config.reported_token_limit = Some(limit);
            fixture.config.model_profiles[0].provider = "relay-first".into();
            let mut profile = fixture.config.model_profiles[0].clone();
            profile.model_id = ALTERNATE.into();
            profile.provider = "relay-second".into();
            profile.endpoint_protocol = second.into();
            profile.endpoint = alternate.endpoint.clone();
            fixture.config.model_profiles.push(profile);
            configure_http(&mut fixture, &primary.endpoint);

            let mut args = http_args(&fixture);
            args.extend([
                "--authorize-source-sha256".into(),
                source_sha256(source.as_bytes()),
                "--authorize-draft-correction".into(),
                "once".into(),
                "--draft-correction-model".into(),
                ALTERNATE.into(),
            ]);
            let result = run_with(args.into_iter(), |prepared, credentials, events, calls| {
                assert!(matches!(credentials, CliCredentialResolver::Unconfigured));
                let openai = HttpProviderTransport::new(SyntheticCredential)
                    .unwrap()
                    .allow_loopback_http_for_tests();
                let anthropic = HttpAnthropicTransport::new(SyntheticCredential)
                    .unwrap()
                    .allow_loopback_http_for_tests();
                let sink = MetadataProgress(StreamReporter::new(Vec::new()));
                let outcome =
                    prepared.run_with_draft_transports(openai, anthropic, events, calls, sink)?;
                assert_eq!(
                    outcome
                        .reported_token_budget()
                        .unwrap()
                        .known_total_tokens(),
                    if accepted_first { 5 } else { 10 }
                );
                Ok(outcome)
            });
            let requests = primary.finish();
            let corrections = alternate.finish();
            assert_eq!(requests.len(), 1, "{first} -> {second}: {result:?}");
            assert_wire_request(&requests[0], first);
            assert_eq!(corrections.len(), usize::from(switched), "{result:?}");
            let events = EventLog::open(fixture.config.events_path())
                .unwrap()
                .read_all()
                .unwrap();
            let count = |kind: &str| events.iter().filter(|e| e.event_type == kind).count();
            let authorization = events
                .iter()
                .find(|e| e.event_type == "markdown_draft_correction_authorized")
                .unwrap();
            assert_eq!(authorization.payload["alternate_authorized"], true);
            assert!(authorization.payload.get("switched_model").is_none());
            assert_eq!(
                count("markdown_draft_attempt_switched"),
                usize::from(switched)
            );
            assert_eq!(
                authorization.payload["correction_route"],
                json!({"route_decision_id":"loop:route:step-2","provider_id":"relay-second",
                    "endpoint_id":format!("foreground:{ALTERNATE}"),"model_id":ALTERNATE})
            );
            assert_eq!(count("markdown_draft_rejected"), rejected);
            assert_draft_projection(&fixture, &events, status, rejected, switched);
            let store = ModelCallStore::open(fixture.config.model_calls_path()).unwrap();
            let calls = store.read_all().unwrap();
            assert_eq!(calls.len(), 1 + usize::from(switched));
            assert!(store.read_failures().unwrap().is_empty());
            assert_eq!(calls[0].model_id, LOCAL_MODEL_ID);
            assert_eq!(calls[0].provider_id, "relay-first");
            let expected_usage = if matches!(case, CrossDraft::UnknownUsage) {
                (None, None)
            } else {
                (Some(3), Some(2))
            };
            let usage = (calls[0].input_tokens, calls[0].output_tokens);
            assert_eq!(usage, expected_usage);
            if matches!(case, CrossDraft::Corrected) {
                assert_eq!(calls[0].cache_read_tokens, Some(2), "{first}");
                assert_eq!(calls[1].cache_read_tokens, Some(0), "{second}");
                assert_eq!(
                    (calls[1].input_tokens, calls[1].output_tokens),
                    expected_usage
                );
            } else {
                assert!(calls.iter().all(|call| call.cache_read_tokens.is_none()));
            }
            if !accepted_first {
                let terminal = events
                    .iter()
                    .find(|e| e.event_type == "model_call_draft_rejected")
                    .unwrap();
                let rejection = events
                    .iter()
                    .find(|e| e.event_type == "markdown_draft_rejected")
                    .unwrap();
                assert_eq!(terminal.payload["model_call_id"], calls[0].model_call_id);
                assert_eq!(
                    terminal.payload["draft_rejection_sequence"],
                    rejection.sequence_no.unwrap()
                );
                assert!(terminal.sequence_no > rejection.sequence_no);
            }
            if let Some(kind) = stop {
                assert!(result.is_err());
                assert_eq!(count("user_command_applied"), 1);
                assert_eq!(
                    count("loop_paused"),
                    usize::from(kind == CommandKind::Pause)
                );
                assert_eq!(
                    count("loop_cancelled"),
                    usize::from(kind == CommandKind::Cancel)
                );
                assert_eq!(count("loop_failed"), 0);
                assert_eq!(fixture.contents("README.md"), source);
                assert_eq!(calls[1].model_id, ALTERNATE);
                for call in &calls {
                    assert_eq!((call.input_tokens, call.output_tokens), (Some(3), Some(2)));
                    assert_eq!(call.tool_call_count, 0);
                }
                assert_eq!(calls[1].verification_status, "not_run");
                continue;
            }
            if accepted_first {
                result.unwrap();
                assert_eq!(count("markdown_draft_attempt_switched"), 0);
                assert_eq!(count("model_call_started"), 1);
                assert_eq!(calls[0].route_decision_id, "loop:route:step-1");
                assert_eq!(fixture.contents("README.md"), VALID_DRAFT);
                let summary = provider_markdown_summary(&fixture.config, "loop", "task")
                    .unwrap()
                    .unwrap();
                assert_eq!(summary.status, MarkdownResultStatus::Success);
                let artifact = verify_markdown_artifact(
                    &fixture.config,
                    "loop",
                    "task",
                    &fixture.workspace,
                    "README.md",
                )
                .unwrap();
                assert!(artifact.verified);
                continue;
            }
            assert_eq!(calls[0].tool_call_count, 0);
            if status == LoopStatus::Failed {
                assert!(result.is_err());
                assert_eq!(fixture.contents("README.md"), source);
                assert_eq!(count("loop_failed"), 1);
                continue;
            }

            result.unwrap();
            assert_wire_request(&corrections[0], second);
            assert_eq!(
                user_payload(&corrections[0].1, second)["context_package"]["markdown_source"],
                json!({"path":"README.md","content":source})
            );
            assert_eq!(fixture.contents("README.md"), VALID_DRAFT);
            assert_eq!(calls[1].model_id, ALTERNATE);
            assert_eq!(calls[1].provider_id, "relay-second");
            assert_eq!(calls[1].route_decision_id, "loop:route:step-2");
            let starts: Vec<_> = events
                .iter()
                .filter(|e| e.event_type == "model_call_started")
                .collect();
            assert_eq!(starts.len(), 2);
            let parent = starts[0].attempt_id.as_deref().unwrap();
            let child = starts[1].attempt_id.as_deref().unwrap();
            assert_ne!(parent, child);
            assert!(events.iter().any(|e| {
                e.attempt_id.as_deref() == Some(child) && e.payload["parent_attempt_id"] == parent
            }));
            let summary = provider_markdown_summary(&fixture.config, "loop", "task")
                .unwrap()
                .unwrap();
            assert_eq!(summary.status, MarkdownResultStatus::Success);
            assert_verified_artifact(serde_json::to_value(summary).unwrap(), &events, 2);
            let artifact = verify_markdown_artifact(
                &fixture.config,
                "loop",
                "task",
                &fixture.workspace,
                "README.md",
            )
            .unwrap();
            assert!(artifact.verified);
            if let Some(bin) = std::env::var_os("STEERBOX_TEST_INSTALLED_BIN") {
                let installed = installed_history(&fixture, &bin, &calls, LoopStatus::Completed);
                assert_verified_artifact(installed, &events, 2);
                verify_installed_report(
                    &fixture,
                    &calls,
                    &bin,
                    artifact.verification_sequence.unwrap(),
                );
                println!("installed_draft_delivery=passed");
            }
            if first == OPENAI_COMPATIBLE_CHAT_PROTOCOL && second == ANTHROPIC_MESSAGES_PROTOCOL {
                assert_draft_history_required(&fixture, &events, true);
            }
        }
    }
}

// Each fixture owns one fresh runtime, including its workspace. Check the installed
// queries against the fixture's call journal and the exact rows for this outcome.
fn installed_history(
    fixture: &Fixture,
    bin: &std::ffi::OsStr,
    calls: &[steerbox::model_contracts::ModelCallRecord],
    status: LoopStatus,
) -> Value {
    use std::process::Command;

    assert!(Path::new(bin).is_absolute());
    let before = snapshot(&fixture.config.data_root);
    let query_with_exit = |command: [&str; 2], args: &[&str], code: i32| -> Value {
        let output = Command::new(bin)
            .env_clear()
            .args(command)
            .arg(fixture.config.config_path())
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(code), "{command:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    };
    let query = |command, args: &[&str]| query_with_exit(command, args, 0);
    let show = query(["execution", "show"], &["loop"]);
    let summary = query(["execution", "summary"], &["loop", "task"]);
    let page = query(["model-call", "page"], &["0", "3"]);
    let execution = &show["execution"];
    assert_eq!(execution["loop_run_id"], "loop");
    assert_eq!(execution["task_run_id"], "task");
    assert_eq!(execution["status"], json!(status));
    assert_eq!(summary["loop_status"], execution["status"]);
    assert_eq!(page["count"], calls.len());
    assert!(page["model_calls"] == json!(calls));

    let events = show["events"].as_array().unwrap();
    let history = EventLog::read_existing(fixture.config.events_path()).unwrap();
    let expected: Vec<_> = history
        .iter()
        .filter(|e| e.loop_run_id.as_deref() == Some("loop"))
        .collect();
    assert_eq!(events.len(), expected.len());
    for (event, raw) in events.iter().zip(expected) {
        assert_eq!(event["sequence_no"], raw.sequence_no.unwrap());
        assert_eq!(event["event_id"], raw.event_id);
        assert_eq!(event["event_type"], raw.event_type);
    }
    let sequences: Vec<_> = events
        .iter()
        .map(|e| e["sequence_no"].as_u64().unwrap())
        .collect();
    let count = |kind: &str| events.iter().filter(|e| e["event_type"] == kind).count();
    assert_eq!(count("model_call_started"), calls.len());
    let refs = &summary["refs"];
    assert_eq!(refs["event_sequences"], json!(sequences));
    let model_rows: Vec<_> = (1..=calls.len()).collect();
    assert_eq!(refs["model_rows"], json!(model_rows));
    assert_eq!(refs["failure_rows"], json!([]));
    // A failed link check adds a verification_failed audit row, not a second write.
    let (result, verification, audit_count) = match status {
        LoopStatus::Completed => ("success", "passed", 3),
        LoopStatus::Failed => ("failed", "failed", 4),
        LoopStatus::Cancelled => ("cancelled", "unconfirmed", 0),
        _ => panic!("expected a terminal Markdown fixture"),
    };
    assert_eq!(summary["status"], result);
    assert_eq!(summary["verification_status"], verification);
    let audit_rows: Vec<usize> = (1..=audit_count).collect();
    assert_eq!(refs["trace_rows"], json!(audit_rows));
    assert_eq!(refs["side_effect_rows"], json!(audit_rows));
    assert_eq!(summary["evidence"]["effects"], audit_count);
    assert_eq!(summary["evidence"]["trace"], audit_count);
    if status != LoopStatus::Completed {
        assert!(summary.get("verified_artifact").is_none());
    }
    if status == LoopStatus::Cancelled {
        let command = query(["command", "show"], &["cancel"]);
        assert_eq!(command["status"], "applied");
        assert_eq!(command["loop_run_id"], "loop");
        assert_eq!(command["task_run_id"], "task");
        assert_eq!(count("user_command_applied"), 1);
        assert_eq!(count("model_action_started"), 0);
        assert_eq!(count("file_change_recorded"), 0);
        assert_eq!(count("loop_cancelled"), 1);
        assert_eq!(summary.get("side_effect_state"), None);
        assert_eq!(refs["tool_rows"], json!([]));
        assert_eq!(refs["checkpoint_rows"], json!([]));
        assert_eq!(summary.get("verification_sequence"), Some(&Value::Null));
    } else {
        assert_eq!(count("model_action_started"), 1);
        assert_eq!(count("file_change_recorded"), 1);
        assert_eq!(refs["tool_rows"], json!([1, 2, 3, 4]));
        assert_eq!(refs["checkpoint_rows"], json!([1, 2]));
        let check = summary["verification_sequence"].as_u64().unwrap();
        assert!(events
            .iter()
            .any(|e| e["sequence_no"] == check && e["event_type"] == "tool_call_completed"));
        if status == LoopStatus::Failed {
            // One failed verification and its enclosing action, not a second attempt.
            let failures: Vec<_> = events
                .iter()
                .filter(|e| e["event_type"] == "model_action_failed")
                .collect();
            assert_eq!(failures.len(), 2);
            assert_eq!(failures[0]["event_id"], "step-1:verification_failed");
            assert_eq!(failures[1]["event_id"], "step-1:action_failed");
            assert!(failures[0]["sequence_no"].as_u64().unwrap() > check);
            assert_eq!(count("model_call_verification_failed"), 1);
            let workspace = fixture.workspace.to_str().unwrap();
            let diagnostic = query(
                ["execution", "diagnose-markdown"],
                &["loop", "task", workspace, "README.md"],
            );
            assert_eq!(diagnostic["history_status"], "failed");
            assert_eq!(diagnostic["verification_sequence"], check);
            assert_eq!(diagnostic["artifact_status"], "links_failed");
            assert_eq!(diagnostic["missing_local_links"], 2);
            assert_eq!(diagnostic["verified"], false);
            let rejected = query_with_exit(
                ["execution", "verify-markdown"],
                &["loop", "task", workspace, "README.md"],
                2,
            );
            assert_eq!(rejected["history_status"], "failed");
            assert_eq!(rejected["artifact_status"], "insufficient_evidence");
            assert_eq!(rejected["verified"], false);
        } else {
            assert_eq!(summary["verified_artifact"]["verification_sequence"], check);
        }
    }
    assert_eq!(snapshot(&fixture.config.data_root), before);
    summary
}

fn verify_installed_report(
    fixture: &Fixture,
    calls: &[steerbox::model_contracts::ModelCallRecord],
    bin: &std::ffi::OsStr,
    verification_sequence: u64,
) {
    use std::process::Command;
    assert!(std::path::Path::new(bin).is_absolute());
    let config = fixture.config.config_path();
    let prices = config.with_file_name("prices.jsonl");
    let mut rows = String::new();
    for (index, call) in calls.iter().enumerate() {
        assert_eq!((call.input_tokens, call.output_tokens), (Some(3), Some(2)));
        let row = json!({
            "model_call_id":call.model_call_id,
            "price":{
                "identity":{"provider_id":call.provider_id,"endpoint_id":call.endpoint_id,"model_id":call.model_id},
                "input_usd_per_million": index + 1,
                "cache_read_usd_per_million": index + 1,
                "output_usd_per_million": 2
            }
        });
        rows.push_str(&row.to_string());
        rows.push('\n');
    }
    fs::write(&prices, rows).unwrap();
    let before = snapshot(&fixture.config.data_root);
    let output = Command::new(bin)
        .env_clear()
        .args(["execution", "verify-markdown"])
        .arg(&config)
        .args(["loop", "task"])
        .arg(&fixture.workspace)
        .arg("README.md")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let artifact: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(artifact["verified"], true);
    assert_eq!(artifact["verification_sequence"], verification_sequence);
    assert_eq!(artifact["artifact_status"], "matches_checkpoint");
    assert_eq!(artifact["missing_local_links"], 0);
    let output = Command::new(bin)
        .env_clear()
        .args(["model-call", "usage"])
        .arg(&config)
        .args(["--by-task", "--reconcile", "--prices"])
        .arg(&prices)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let reports: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(reports.len(), 1);
    let report = &reports[0];
    assert_eq!(report["task_run_id"], "task");
    assert_eq!(report["coverage"]["matched_success_calls"], 2);
    assert_eq!(report["usage"]["priced_calls"], 2);
    assert_eq!(report["unpriced_calls"], 0);
    assert_eq!(
        report["coverage"]["started_without_model_terminal"], 0,
        "{report}"
    );
    assert!((report["complete_estimate_usd"].as_f64().unwrap() - 0.000017).abs() < 1e-12);
    assert_eq!(snapshot(&fixture.config.data_root), before);

    // The caller accepts the delivery only after checking the installed verifier.
    let deliveries = config.with_file_name("deliveries.jsonl");
    let delivery = json!({
        "schema_version":1, "delivery_id":"readme", "task_run_ids":["task"],
        "outcome":"accepted", "evidence_ref":format!("loop-check-{verification_sequence}")
    });
    fs::write(&deliveries, format!("{delivery}\n")).unwrap();

    // A complete price estimate is not evidence of an actual charge.
    let before = snapshot(&fixture.config.data_root);
    let output = Command::new(bin)
        .env_clear()
        .args(["model-call", "usage"])
        .arg(&config)
        .args(["--by-task", "--reconcile", "--prices"])
        .arg(&prices)
        .arg("--deliveries")
        .arg(&deliveries)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(snapshot(&fixture.config.data_root), before);
    let unbilled: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(unbilled["tasks"], json!(reports));
    assert!(report.get("billing").is_none());
    let models = report["models"].as_array().unwrap();
    assert_eq!(models.len(), 2);
    assert!(models.iter().all(|model| model.get("billing").is_none()));
    let usage = &unbilled["tasks"][0]["usage"];
    assert_eq!(usage["cache_measured_calls"], 2);
    assert_eq!(usage["cache_hit_calls"], 1);
    assert_eq!(usage["cache_read_tokens"], 2);
    assert_eq!(usage["input_tokens_in_cache_sample"], 6);
    assert_eq!(usage["cache_hit_rate_by_call"], 0.5);
    assert_eq!(usage["cache_hit_rate_by_input_token"], 2.0 / 6.0);
    for (provider, hits, read) in [("relay-first", 1, 2), ("relay-second", 0, 0)] {
        let model = models
            .iter()
            .find(|model| model["identity"]["provider_id"] == provider)
            .unwrap();
        let usage = &model["usage"];
        assert_eq!(usage["cache_measured_calls"], 1);
        assert_eq!(usage["cache_hit_calls"], hits);
        assert_eq!(usage["cache_read_tokens"], read);
        assert_eq!(usage["input_tokens_in_cache_sample"], 3);
        assert_eq!(usage["cache_hit_rate_by_call"], f64::from(hits));
        assert_eq!(
            usage["cache_hit_rate_by_input_token"],
            f64::from(read) / 3.0
        );
    }
    assert_eq!(
        unbilled["delivery_tokens"],
        json!({
            "recorded_calls":2, "measured_calls":2, "complete":true,
            "input_tokens":6, "output_tokens":4,
            "per_accepted_delivery":{"input_tokens":6,"output_tokens":4,"divisor":1}
        })
    );
    assert_eq!(
        unbilled["delivery_cost"],
        json!({
            "outcome_source":"external", "cost_basis":null, "deliveries":1,
            "accepted":1, "failed":0, "cancelled":0, "pending":0,
            "complete_usd_nanos":null, "per_accepted_delivery":null,
            "accepted_delivery_costs":[{"task_run_count":1,"complete_usd_nanos":null}]
        })
    );

    let bills = config.with_file_name("bills.jsonl");
    let charge = |index: usize, amount: u64| {
        let call = &calls[index];
        let line = json!({
            "schema_version":1, "bill_line_id":format!("charge-{index}"),
            "model_call_id":call.model_call_id, "task_run_id":call.task_run_id,
            "identity":{"provider_id":call.provider_id,"endpoint_id":call.endpoint_id,"model_id":call.model_id},
            "amount_usd_nanos":amount
        });
        format!("{line}\n")
    };
    // A rejected first draft still costs money. Its missing bill is not zero.
    let correction = charge(1, 9800);
    for complete in [false, true] {
        let mut lines = correction.clone();
        if complete {
            lines.push_str(&charge(0, 6700));
        }
        fs::write(&bills, lines).unwrap();
        let before = snapshot(&fixture.config.data_root);
        let output = Command::new(bin)
            .env_clear()
            .args(["model-call", "usage"])
            .arg(&config)
            .args(["--by-task", "--reconcile", "--prices"])
            .arg(&prices)
            .arg("--bills")
            .arg(&bills)
            .arg("--deliveries")
            .arg(&deliveries)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(snapshot(&fixture.config.data_root), before);
        let combined: Value = serde_json::from_slice(&output.stdout).unwrap();
        let tasks = combined["tasks"].as_array().unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0]["task_run_id"], "task");
        assert_eq!(
            tasks[0]["complete_estimate_usd"],
            report["complete_estimate_usd"]
        );
        let billing = &tasks[0]["billing"];
        assert_eq!(billing["unbilled_calls"], if complete { 0 } else { 1 });
        assert_eq!(
            billing["subtotal_usd_nanos"],
            if complete { 16500 } else { 9800 }
        );
        let cost = &combined["delivery_cost"];
        assert_eq!(cost["deliveries"], 1);
        assert_eq!(cost["accepted"], 1);
        if complete {
            assert_eq!(cost["complete_usd_nanos"], 16500);
            assert_eq!(
                cost["per_accepted_delivery"],
                json!({"usd_nanos":16500,"divisor":1})
            );
        } else {
            assert_eq!(cost.get("complete_usd_nanos"), Some(&Value::Null));
            assert_eq!(cost.get("per_accepted_delivery"), Some(&Value::Null));
        }
    }
}

#[test]
fn real_http_draft_correction_writes_only_corrected_draft() {
    check_drafts(&[BROKEN_DRAFT, VALID_DRAFT], Some(VALID_DRAFT));
}

#[test]
fn real_http_draft_correction_stops_after_two_rejections() {
    check_drafts(&[BROKEN_DRAFT, "[c](private-broken-c.md)\n"], None);
}

#[test]
fn real_http_draft_correction_accepts_first_valid_draft_without_retry() {
    check_drafts(&[VALID_DRAFT], Some(VALID_DRAFT));
}

fn check_drafts(drafts: &[&str], accepted: Option<&str>) {
    for limit in [None, Some(10)] {
        check_drafts_with_limit(drafts, accepted, limit);
    }
}

fn check_drafts_with_limit(drafts: &[&str], accepted: Option<&str>, limit: Option<u64>) {
    use sha2::{Digest, Sha256};
    use steerbox::execution_query::{
        provider_markdown_summary, verify_markdown_artifact, MarkdownResultStatus,
    };

    const SOURCE: &str = "# synthetic-original-625a\r\n";
    const GUIDANCE: &str = "The prior draft had broken local links and was not written. Propose a corrected edit against the original source. Do not invent link targets.";
    for protocol in PROTOCOLS {
        let mut fixture = prepare_fixture(protocol);
        fixture.config.reported_token_limit = limit;
        let path = fixture.workspace.join("README.md");
        fs::write(&path, SOURCE).unwrap();
        // Both edit responses must match the original bytes, even after rejection.
        let bodies = drafts
            .iter()
            .map(|draft| response(&fixture, protocol, draft, false))
            .collect();
        let server = LocalServer::scripted_with_check(bodies, false, move || {
            assert_eq!(fs::read_to_string(&path).unwrap(), SOURCE);
        });
        configure_http(&mut fixture, &server.endpoint);
        let mut args = http_args(&fixture);
        args.extend([
            "--authorize-source-sha256".into(),
            format!("{:x}", Sha256::digest(SOURCE.as_bytes())),
            "--authorize-draft-correction".into(),
            "once".into(),
        ]);
        let result = run_http_args(args, protocol);
        let requests = server.finish();
        let events = EventLog::open(fixture.config.events_path())
            .unwrap()
            .read_all()
            .unwrap();
        assert_eq!(
            requests.len(),
            drafts.len(),
            "{protocol}: {result:?}, events: {:?}",
            events.iter().map(|e| &e.event_type).collect::<Vec<_>>()
        );
        for request in &requests {
            assert_wire_request(request, protocol);
            let (headers, body) = request;
            assert_action_schema(body, protocol);
            assert_eq!(
                user_payload(body, protocol)["context_package"]["markdown_source"],
                json!({"path":"README.md","content":SOURCE})
            );
            let wire = body.to_string();
            assert_eq!(wire.matches(SOURCE.trim()).count(), 1);
            assert!(!headers.contains("private-broken-") && !wire.contains("private-broken-"));
        }
        let authorization = events
            .iter()
            .find(|e| e.event_type == "markdown_draft_correction_authorized")
            .unwrap();
        assert_eq!(
            authorization.payload["correction_route"],
            json!({
                "route_decision_id": "loop:route:step-2",
                "provider_id": fixture.config.model_profiles[0].provider,
                "endpoint_id": format!("foreground:{LOCAL_MODEL_ID}"),
                "model_id": LOCAL_MODEL_ID
            })
        );
        let rejected: Vec<_> = events
            .iter()
            .filter(|event| event.event_type == "markdown_draft_rejected")
            .collect();
        let writes = usize::from(accepted.is_some());
        assert_eq!(rejected.len(), drafts.len() - writes);
        if requests.len() == 2 {
            assert_eq!(rejected[0].event_id, "step-1:draft_rejected");
            assert_eq!(rejected[0].payload["missing_local_links"], 2);
            let user = user_payload(&requests[1].1, protocol);
            let observation: Value =
                serde_json::from_str(user["observation"].as_str().unwrap()).unwrap();
            assert_eq!(
                observation,
                json!({
                    "guidance":GUIDANCE,
                    "missing_local_links":2,
                    "verification_sequence":rejected[0].sequence_no.unwrap()
                })
            );
        }
        assert_eq!(fixture.contents("README.md"), accepted.unwrap_or(SOURCE));
        assert_eq!(fixture.contents("OTHER.md"), "untouched\n");
        let status = if accepted.is_some() {
            LoopStatus::Completed
        } else {
            LoopStatus::Failed
        };
        assert_draft_projection(&fixture, &events, status, drafts.len() - writes, false);
        for kind in ["file_change_recorded", "model_action_verified"] {
            assert_eq!(
                events.iter().filter(|e| e.event_type == kind).count(),
                writes,
                "{protocol}: {kind}"
            );
        }
        let checks: Vec<_> = events
            .iter()
            .filter(|e| {
                e.event_type == "tool_call_completed"
                    && e.payload["tool_id"] == "markdown_link_check"
            })
            .collect();
        assert_eq!(checks.len(), writes);
        let checkpoints = CheckpointStore::open(fixture.config.checkpoints_path())
            .read_all()
            .unwrap();
        assert_eq!(checkpoints.len(), writes * 2);
        let effects = SideEffectLedger::open(fixture.config.side_effects_path())
            .read_all()
            .unwrap();
        if accepted.is_none() {
            assert!(result.is_err());
            assert!(effects.is_empty());
            assert_eq!(rejected[1].event_id, "step-2:draft_rejected");
            assert_eq!(rejected[1].payload["missing_local_links"], 1);
            assert_state(&fixture, LoopStatus::Failed, false);
            continue;
        }
        assert_eq!(
            result.unwrap(),
            "decision=CompleteLoop loop_status=Completed scope=markdown"
        );
        assert_state(&fixture, LoopStatus::Completed, true);
        assert_eq!(
            checks[0].event_id,
            format!("step-{}:verification:tool_completed", drafts.len())
        );
        let summary = provider_markdown_summary(&fixture.config, "loop", "task")
            .unwrap()
            .unwrap();
        assert_eq!(summary.status, MarkdownResultStatus::Success, "{protocol}");
        let summary = serde_json::to_value(summary).unwrap();
        assert_verified_artifact(summary, &events, drafts.len());
        let artifact = verify_markdown_artifact(
            &fixture.config,
            "loop",
            "task",
            &fixture.workspace,
            "README.md",
        )
        .unwrap();
        assert!(artifact.verified, "{protocol}: {artifact:?}");
        assert_eq!(artifact.verification_sequence, checks[0].sequence_no);
        if protocol == OPENAI_COMPATIBLE_CHAT_PROTOCOL && limit.is_some() && drafts.len() == 2 {
            assert_draft_history_required(&fixture, &events, false);
        }
    }
}

#[derive(Clone, Default)]
struct Warnings(Rc<RefCell<Vec<u8>>>);

impl Write for Warnings {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn assert_persisted_model_warning(log: &EventLog, reported: &str) {
    const FLAG: &str = "reported_model_differs";
    let expected = (reported != WIRE_MODEL).then_some(Value::Bool(true));
    let events = log.read_all().unwrap();
    let mut quality = events
        .iter()
        .filter(|event| event.event_type == "model_quality_assessed");
    let assessed = quality.next().unwrap();
    assert!(quality.next().is_none());
    assert_eq!(assessed.payload.get(FLAG), expected.as_ref());
    for event in &events {
        if event.event_type != "model_quality_assessed" {
            assert!(event.payload.get(FLAG).is_none());
        }
    }

    let query = steerbox::execution_query::ExecutionQuery::from_event_log(log).unwrap();
    let snapshot = query.surface_snapshot("loop").unwrap();
    let page = query.events_page("loop", 0, events.len()).unwrap();
    assert!(!page.has_more);
    for view in [
        serde_json::to_value(snapshot).unwrap(),
        serde_json::to_value(page).unwrap(),
    ] {
        let serialized = view.to_string();
        for label in [LOCAL_MODEL_ID, WIRE_MODEL, reported] {
            assert!(!serialized.contains(label));
        }
        let mut quality = view["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|event| event["event_type"] == "model_quality_assessed");
        let record = quality.next().unwrap();
        assert!(quality.next().is_none());
        assert_eq!(record["event_id"], assessed.event_id);
        assert_eq!(record.get(FLAG), expected.as_ref());
        assert_eq!(
            serialized.matches(FLAG).count(),
            usize::from(expected.is_some())
        );
    }
}

#[test]
fn real_http_markdown_warns_only_when_reported_model_differs_from_wire() {
    const OTHER_MODEL: &str = "synthetic-private-reported-model";
    const EDIT: &str = "synthetic-private-edit\n";
    assert_ne!(LOCAL_MODEL_ID, WIRE_MODEL);
    for protocol in PROTOCOLS {
        for reported in [WIRE_MODEL, OTHER_MODEL] {
            let mut fixture = prepare_fixture(protocol);
            let mut body: Value =
                serde_json::from_str(&response(&fixture, protocol, EDIT, false)).unwrap();
            assert_eq!(body["model"], WIRE_MODEL);
            body["model"] = json!(reported);
            let server = LocalServer::new(body.to_string(), false);
            configure_http(&mut fixture, &server.endpoint);
            let mut expected = snapshot(&fixture.workspace);
            expected.insert(
                fixture.workspace.join("README.md"),
                Some(EDIT.as_bytes().to_vec()),
            );
            let warnings = Warnings::default();
            let result =
                run_http_args_with_warnings(http_args(&fixture), protocol, warnings.clone());
            assert_eq!(
                result.unwrap(),
                "decision=CompleteLoop loop_status=Completed scope=markdown"
            );
            assert_request(&server.finish(), protocol);
            assert_eq!(snapshot(&fixture.workspace), expected);
            let log = EventLog::open(fixture.config.events_path()).unwrap();
            let events = log.read_all().unwrap();
            let writes = events
                .iter()
                .filter(|e| e.event_type == "file_change_recorded");
            assert_eq!(writes.count(), 1, "{protocol}");
            assert_persisted_model_warning(&log, reported);

            let warning = String::from_utf8(warnings.0.take()).unwrap();
            if reported == WIRE_MODEL {
                assert!(warning.is_empty(), "{protocol}");
            } else {
                assert_eq!(warning.lines().count(), 1, "{protocol}");
                assert_eq!(warning.matches("reported_model_differs").count(), 1);
                for private in [
                    LOCAL_MODEL_ID,
                    WIRE_MODEL,
                    OTHER_MODEL,
                    AUTH,
                    EDIT.trim(),
                    "127.0.0.1",
                ] {
                    assert!(!warning.contains(private), "{protocol}");
                }
            }
        }
    }
}

#[test]
fn real_http_markdown_unmappable_decision_warns_only_on_wire_model_mismatch() {
    const OTHER_MODEL: &str = "synthetic-private-reported-model";
    const PRIVATE_DECISION: &str = "synthetic-private-invalid-decision";
    assert_ne!(LOCAL_MODEL_ID, WIRE_MODEL);
    for protocol in PROTOCOLS {
        for reported in [WIRE_MODEL, OTHER_MODEL] {
            let mut fixture = prepare_fixture(protocol);
            let decision = json!({"decision":PRIVATE_DECISION,"summary":"Inspect"});
            let mut body: Value =
                serde_json::from_str(&wire_response(protocol, decision, false)).unwrap();
            body["model"] = json!(reported);
            let server = LocalServer::new(body.to_string(), false);
            configure_http(&mut fixture, &server.endpoint);
            let before = snapshot(&fixture.workspace);
            let warnings = Warnings::default();
            let result =
                run_http_args_with_warnings(http_args(&fixture), protocol, warnings.clone());
            assert_eq!(result.unwrap_err().to_string(), EXECUTION_FAILED);
            assert_request(&server.finish(), protocol);
            assert_eq!(snapshot(&fixture.workspace), before);
            assert!(!fixture.config.checkpoints_path().exists());
            assert!(!fixture.config.side_effects_path().exists());
            assert_state(&fixture, LoopStatus::Failed, false);
            let calls = ModelCallStore::open(fixture.config.model_calls_path()).unwrap();
            assert!(calls.read_all().unwrap().is_empty());
            let failures = calls.read_failures().unwrap();
            assert_eq!(failures.len(), 1);
            assert_eq!(failures[0].model_id, LOCAL_MODEL_ID);
            assert_eq!(failures[0].failure_class, "response_unmappable");
            let log = EventLog::open(fixture.config.events_path()).unwrap();
            let events = log.read_all().unwrap();
            assert!(!events
                .iter()
                .any(|e| e.event_type == "file_change_recorded"));
            assert_persisted_model_warning(&log, reported);

            let warning = String::from_utf8(warnings.0.take()).unwrap();
            if reported == WIRE_MODEL {
                assert!(warning.is_empty(), "{protocol}");
            } else {
                assert_eq!(warning.lines().count(), 1, "{protocol}");
                assert_eq!(warning.matches("reported_model_differs").count(), 1);
                for private in [
                    LOCAL_MODEL_ID,
                    WIRE_MODEL,
                    OTHER_MODEL,
                    PRIVATE_DECISION,
                    AUTH,
                    "127.0.0.1",
                    "local-response",
                ] {
                    assert!(!warning.contains(private), "{protocol}");
                }
            }
        }
    }
}

#[test]
fn real_http_markdown_three_protocols_edit_verify_project_and_reject_replay() {
    for protocol in PROTOCOLS {
        let mut fixture = prepare_fixture(protocol);
        let server = LocalServer::new(response(&fixture, protocol, "after\n", false), false);
        configure_http(&mut fixture, &server.endpoint);
        let before = snapshot(fixture._directory.path());
        let mut args = http_args(&fixture);
        let flag = args
            .iter()
            .position(|arg| arg == "--authorize-markdown")
            .unwrap();
        args.drain(flag..flag + 2);
        assert_eq!(
            preflight(args.into_iter()).unwrap(),
            "preflight=passed scope=markdown execution=disabled credentials=not_checked transport=not_checked history=not_checked"
        );
        assert_eq!(server.request_count(), 0);
        assert_eq!(snapshot(fixture._directory.path()), before);
        assert_eq!(
            run_http(&fixture, protocol).unwrap(),
            "decision=CompleteLoop loop_status=Completed scope=markdown"
        );
        assert_eq!(server.request_count(), 1);
        assert_eq!(fixture.contents("README.md"), "after\n");
        assert_eq!(fixture.contents("OTHER.md"), "untouched\n");
        assert_state(&fixture, LoopStatus::Completed, true);
        assert_public_artifacts(
            &fixture,
            &[
                fixture.config.model_calls_path(),
                fixture.config.tool_calls_path(),
                fixture.config.checkpoints_path(),
                fixture.config.traces_path(),
                fixture.config.side_effects_path(),
            ],
        );
        let summary =
            steerbox::execution_query::provider_markdown_summary(&fixture.config, "loop", "task")
                .unwrap()
                .unwrap();
        let events = EventLog::open(fixture.config.events_path())
            .unwrap()
            .read_all()
            .unwrap();
        let summary = serde_json::to_value(summary).unwrap();
        assert!(!summary.to_string().contains(AUTH));
        assert_verified_artifact(summary, &events, 1);
        let calls = ModelCallStore::open(fixture.config.model_calls_path()).unwrap();
        let records = calls.read_all().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].verification_status, "passed");
        assert_eq!(records[0].task_run_id, "task");
        assert_eq!(records[0].model_id, LOCAL_MODEL_ID);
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
            run_http(&fixture, protocol).unwrap_err().to_string(),
            EXECUTION_FAILED
        );
        assert_eq!(fs::read(fixture.config.events_path()).unwrap(), history);
        assert_eq!(fixture.contents("README.md"), "after\n");
        assert_request(&server.finish(), protocol);
    }
}

#[test]
fn feedback_exhausted_after_verified_write_keeps_one_settlement_and_fails_task() {
    use steerbox::domain::{AttemptStatus, TaskRunStatus};

    for protocol in PROTOCOLS {
        let mut fixture = prepare_fixture(protocol);
        fixture.config.reported_token_limit = Some(5);
        let server = LocalServer::new(response(&fixture, protocol, "after\n", false), false);
        configure_http(&mut fixture, &server.endpoint);
        let mut args = http_args(&fixture);
        args.extend(["--authorize-feedback".into(), "once".into()]);
        assert_eq!(
            run_http_args(args, protocol).unwrap_err().to_string(),
            EXECUTION_FAILED
        );
        assert_request(&server.finish(), protocol);
        assert_eq!(fixture.contents("README.md"), "after\n");
        assert_state(&fixture, LoopStatus::Failed, false);
        let state = StateStore::load(fixture.config.state_path()).unwrap();
        let task = state.task_run("task").unwrap();
        assert_eq!(task.status, TaskRunStatus::Failed);
        assert_eq!(task.attempts[0].status, AttemptStatus::Failed);
        assert_eq!(task.verification_status, "passed");
        assert_eq!(task.budget.model_calls_used, 1);
        assert_eq!(task.budget.tool_calls_used, 2);
        let tokens = task.reported_token_budget().unwrap();
        assert_eq!(tokens.known_total_tokens(), 5);
        assert_eq!(tokens.records().len(), 1);
    }
}

#[test]
fn pause_during_markdown_request_keeps_open_attempt_and_settled_usage() {
    use steerbox::domain::{AttemptStatus, TaskRunStatus};
    use steerbox::user_command_inbox::CommandStatus;

    for protocol in PROTOCOLS {
        let mut fixture = prepare_fixture(protocol);
        fixture.config.reported_token_limit = Some(10);
        let commands = fixture.config.commands_path();
        let server = LocalServer::scripted_with_check(
            vec![response(&fixture, protocol, "after\n", false)],
            false,
            move || {
                let pause = UserCommand::new(
                    "pause",
                    "actor",
                    "project",
                    "goal",
                    "task",
                    "loop",
                    CommandKind::Pause,
                    "pause",
                    json!({}),
                )
                .unwrap();
                UserCommandInbox::open(commands.clone())
                    .submit(pause)
                    .unwrap();
            },
        );
        configure_http(&mut fixture, &server.endpoint);
        let before = snapshot(&fixture.workspace);
        assert_eq!(
            run_http(&fixture, protocol).unwrap_err().to_string(),
            EXECUTION_FAILED
        );
        assert_request(&server.finish(), protocol);
        assert_eq!(snapshot(&fixture.workspace), before);
        let inbox = UserCommandInbox::open(fixture.config.commands_path());
        assert_eq!(
            inbox.latest("pause").unwrap().status,
            CommandStatus::Applied
        );
        assert_state(&fixture, LoopStatus::Paused, false);
        assert_public_artifacts(
            &fixture,
            &[
                fixture.config.model_calls_path(),
                fixture.config.commands_path(),
            ],
        );
        let state = StateStore::load(fixture.config.state_path()).unwrap();
        let task = state.task_run("task").unwrap();
        assert_eq!(task.status, TaskRunStatus::Running);
        assert_eq!(task.attempts[0].status, AttemptStatus::Running);
        assert_eq!(task.budget.model_calls_used, 1);
        assert_eq!(task.budget.tool_calls_used, 0);
        let tokens = task.reported_token_budget().unwrap();
        assert_eq!(tokens.known_total_tokens(), 5);
        assert_eq!(tokens.records().len(), 1);
    }
}

#[test]
fn real_http_cancel_during_first_request_preserves_usage_and_prevents_edit() {
    use steerbox::user_command_inbox::CommandStatus;

    for protocol in PROTOCOLS {
        let mut fixture = prepare_fixture(protocol);
        fixture.config.reported_token_limit = Some(10);
        let commands = fixture.config.commands_path();
        let server = LocalServer::scripted_with_check(
            vec![response(&fixture, protocol, "after\n", false)],
            false,
            move || {
                // The server has read the full request but has sent no response yet.
                let cancel = UserCommand::new(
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
                let entry = UserCommandInbox::open(commands.clone())
                    .submit(cancel)
                    .unwrap();
                assert_eq!(entry.status, CommandStatus::Pending);
            },
        );
        configure_http(&mut fixture, &server.endpoint);
        let before = snapshot(&fixture.workspace);
        let error = run_http(&fixture, protocol).unwrap_err();
        assert!(error
            .to_string()
            .ends_with("cause=cancelled close_failed=false projection_failed=false"));
        assert_request(&server.finish(), protocol);
        assert_eq!(snapshot(&fixture.workspace), before);
        assert!(!fixture.config.checkpoints_path().exists());
        assert!(!fixture.config.side_effects_path().exists());
        let inbox = UserCommandInbox::open(fixture.config.commands_path());
        assert_eq!(
            inbox.latest("cancel").unwrap().status,
            CommandStatus::Applied
        );
        let store = ModelCallStore::open(fixture.config.model_calls_path()).unwrap();
        let calls = store.read_all().unwrap();
        assert_eq!(calls.len(), 1);
        assert!(store.read_failures().unwrap().is_empty());
        assert_eq!(
            (calls[0].input_tokens, calls[0].output_tokens),
            (Some(3), Some(2))
        );
        assert_eq!(calls[0].tool_call_count, 0);
        assert_eq!(calls[0].verification_status, "not_run");
        assert_state(&fixture, LoopStatus::Cancelled, false);
        let state = StateStore::load(fixture.config.state_path()).unwrap();
        let task = state.task_run("task").unwrap();
        assert_eq!(task.status, steerbox::domain::TaskRunStatus::Cancelled);
        assert_eq!(
            task.attempts[0].status,
            steerbox::domain::AttemptStatus::Cancelled
        );
        assert_eq!(task.budget.model_calls_used, 1);
        assert_eq!(task.budget.tool_calls_used, 0);
        assert_eq!(
            task.reported_token_budget().unwrap().known_total_tokens(),
            5
        );
        if let Some(bin) = std::env::var_os("STEERBOX_TEST_INSTALLED_BIN") {
            installed_history(&fixture, &bin, &calls, LoopStatus::Cancelled);
            println!("installed_inflight_cancel=passed");
        }
    }
}

fn assert_failed_call_measurements(fixture: &Fixture, call_id: &str, truncated: Option<bool>) {
    let events = EventLog::open(fixture.config.events_path())
        .unwrap()
        .read_all()
        .unwrap();
    let mut quality = events
        .iter()
        .filter(|event| event.event_type == "model_quality_assessed");
    let payload = &quality.next().unwrap().payload;
    assert!(quality.next().is_none());
    let measurements = &payload["measurements"];
    assert_eq!(measurements["model_call_id"], call_id);
    assert!(measurements["latency_ms"].is_u64());
    assert_eq!(
        measurements.get("output_truncated"),
        Some(&json!(truncated))
    );
    if truncated.is_some() {
        assert_eq!(payload["status"], "failed");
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
        configure_http(&mut fixture, &server.endpoint);
        assert_eq!(
            run_http(&fixture, protocol).unwrap_err().to_string(),
            EXECUTION_FAILED
        );
        assert_eq!(fixture.contents("README.md"), "before\n");
        assert!(!fixture.config.checkpoints_path().exists());
        assert!(!fixture.config.side_effects_path().exists());
        let calls = ModelCallStore::open(fixture.config.model_calls_path()).unwrap();
        assert!(calls.read_all().unwrap().is_empty());
        let failures = calls.read_failures().unwrap();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].model_id, LOCAL_MODEL_ID);
        assert_failed_call_measurements(&fixture, &failures[0].model_call_id, Some(true));
        assert_state(&fixture, LoopStatus::Failed, false);
        assert_public_artifacts(
            &fixture,
            &[ModelCallStore::storage_paths_for(fixture.config.model_calls_path())[1].clone()],
        );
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
        configure_http(&mut fixture, &server.endpoint);
        assert_eq!(
            run_http(&fixture, protocol).unwrap_err().to_string(),
            EXECUTION_FAILED
        );
        assert_eq!(fixture.contents("README.md"), "before\n");
        assert!(!fixture.config.checkpoints_path().exists());
        assert!(!fixture.config.side_effects_path().exists());
        let calls = ModelCallStore::open(fixture.config.model_calls_path()).unwrap();
        assert!(calls.read_all().unwrap().is_empty());
        let failures = calls.read_failures().unwrap();
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].model_id, LOCAL_MODEL_ID);
        assert_failed_call_measurements(&fixture, &failures[0].model_call_id, None);
        assert_state(&fixture, LoopStatus::Failed, false);
        assert_request(&server.finish(), protocol);
    }
}

#[test]
fn real_http_markdown_snapshot_survives_post_write_verification_failure() {
    const ORIGINAL: &str = "# Synthetic snapshot source\r\nQuoted \"text\"\r\n";
    const REPLACEMENT: &str = "after\n[broken](missing-snapshot-test.md)\n";
    for protocol in PROTOCOLS {
        let mut fixture = prepare_fixture(protocol);
        fs::write(fixture.workspace.join("README.md"), ORIGINAL).unwrap();
        let server = LocalServer::new(response(&fixture, protocol, REPLACEMENT, false), false);
        configure_http(&mut fixture, &server.endpoint);
        let mut args = http_args(&fixture);
        args.extend([
            "--authorize-snapshot".into(),
            "once".into(),
            "--authorize-source-sha256".into(),
            source_sha256(ORIGINAL.as_bytes()),
        ]);

        assert_eq!(
            run_http_args(args, protocol).unwrap_err().to_string(),
            EXECUTION_FAILED
        );
        assert_eq!(fixture.contents("README.md"), REPLACEMENT);
        assert_eq!(fixture.contents("OTHER.md"), "untouched\n");
        assert_state(&fixture, LoopStatus::Failed, false);
        let events_path = fixture.config.events_path();
        let events = EventLog::open(&events_path).unwrap().read_all().unwrap();
        let captured = events
            .iter()
            .find(|event| event.event_type == "workspace_snapshot_captured")
            .unwrap();
        let write_started = events
            .iter()
            .find(|event| event.event_type == "model_action_started")
            .unwrap();
        assert_eq!(write_started.payload["tool_id"], "edit_markdown");
        assert!(captured.sequence_no.unwrap() < write_started.sequence_no.unwrap());
        assert_eq!(captured.payload["relative_path"], "README.md");
        assert!(captured.payload.get("contents").is_none());
        let id = captured.payload["snapshot_id"].as_str().unwrap();
        let recovery = events
            .iter()
            .find(|event| event.event_type == "workspace_recovery_required")
            .unwrap();
        assert_eq!(recovery.payload["recovery_action"], "restore_required");
        assert_eq!(recovery.payload["snapshot_id"], id);

        let root = events_path.with_file_name("markdown-snapshots");
        let records = fs::read_dir(root)
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(
            records[0].file_name().to_str().unwrap(),
            format!("{id}.json")
        );
        let record: Value = serde_json::from_slice(&fs::read(records[0].path()).unwrap()).unwrap();
        assert_eq!(record["contents"], ORIGINAL);
        assert_eq!(record["metadata"]["snapshot_id"], id);
        assert_eq!(record["metadata"]["relative_path"], "README.md");
        assert_request(&server.finish(), protocol);
    }
}

#[test]
fn failed_markdown_diagnosis_bounds_remaining_reported_tokens() {
    use steerbox::execution_query::{diagnose_failed_markdown, MarkdownArtifactStatus};

    let mut fixture = Fixture::new(false);
    fixture.config.reported_token_limit = Some(10);
    fixture
        .config
        .write_json(fixture.config.config_path())
        .unwrap();
    let replacement = "[broken](missing.md)\n";
    let transport = SyntheticTransport::new(&fixture.workspace, replacement);
    let sends = transport.sends.clone();
    assert_eq!(
        fixture.run(transport).unwrap_err().to_string(),
        EXECUTION_FAILED
    );
    assert_eq!(fixture.contents("README.md"), replacement);
    assert_eq!(sends.get(), 1);

    let remaining = |limit| {
        let mut config = fixture.config.clone();
        config.reported_token_limit = limit;
        let report =
            diagnose_failed_markdown(&config, "loop", "task", &fixture.workspace, "README.md")
                .unwrap();
        assert_eq!(report.artifact_status, MarkdownArtifactStatus::LinksFailed);
        report.remaining_reported_tokens
    };
    let path = fixture.config.model_calls_path();
    let mut records = ModelCallStore::open(&path).unwrap().read_all().unwrap();
    assert_eq!(records.len(), 1);
    let mut call = records.pop().unwrap();
    assert_eq!((call.input_tokens, call.output_tokens), (Some(3), Some(2)));
    assert_eq!(remaining(Some(10)), Some(5));
    assert_eq!(remaining(Some(20)), Some(5));
    assert_eq!(remaining(Some(4)), Some(0));
    assert_eq!(remaining(None), None);

    let events_path = fixture.config.events_path();
    let original_events = fs::read(&events_path).unwrap();
    for field in ["audit_failure", "reported_token_limit", "model_call_id"] {
        let mut events = EventLog::open(&events_path).unwrap().read_all().unwrap();
        let start = events
            .iter_mut()
            .find(|e| e.event_type == "model_call_started")
            .unwrap();
        start.payload[field] = json!(true);
        let mut bytes = Vec::new();
        for event in events {
            serde_json::to_writer(&mut bytes, &event).unwrap();
            bytes.push(b'\n');
        }
        fs::write(&events_path, bytes).unwrap();
        assert_eq!(remaining(Some(10)), None, "{field}");
        fs::write(&events_path, &original_events).unwrap();
    }

    let original = fs::read(&path).unwrap();
    fs::write(&path, original.repeat(2)).unwrap();
    assert_eq!(remaining(Some(10)), None);

    call.input_tokens = None;
    call.output_tokens = None;
    let mut bytes = serde_json::to_vec(&call).unwrap();
    bytes.push(b'\n');
    fs::write(&path, bytes).unwrap();
    assert_eq!(remaining(Some(10)), None);
    assert_eq!(sends.get(), 1);
}

#[test]
fn failed_markdown_diagnosis_requires_matching_snapshot_references() {
    use steerbox::execution_query::{
        diagnose_failed_markdown, MarkdownArtifactStatus, MarkdownResultStatus,
    };

    let fixture = Fixture::new(false);
    let transport = SyntheticTransport::new(&fixture.workspace, "[broken](missing.md)\n");
    let sends = transport.sends.clone();
    let mut args = fixture.args();
    args.extend([
        "--authorize-snapshot".into(),
        "once".into(),
        "--authorize-source-sha256".into(),
        source_sha256(fixture.contents("README.md").as_bytes()),
    ]);
    let result = run_with(args.into_iter(), |prepared, _, events, calls| {
        execute(prepared, events, calls, transport, false)
    });
    assert_eq!(result.unwrap_err().to_string(), EXECUTION_FAILED);

    let diagnose = |workspace: &Path| {
        let before = snapshot(fixture._directory.path());
        let report =
            diagnose_failed_markdown(&fixture.config, "loop", "task", workspace, "README.md")
                .unwrap();
        assert_eq!(report.history_status, MarkdownResultStatus::Failed);
        assert!(!report.verified);
        assert_eq!(sends.get(), 1);
        assert!(snapshot(fixture._directory.path()) == before);
        report
    };
    let intact = diagnose(&fixture.workspace);
    assert_eq!(intact.workspace_root_matches, Some(true));
    assert_eq!(intact.artifact_status, MarkdownArtifactStatus::LinksFailed);
    assert_eq!(intact.missing_local_links, Some(1));

    let copy = fixture._directory.path().join("workspace-copy");
    fs::create_dir(&copy).unwrap();
    fs::copy(fixture.workspace.join("README.md"), copy.join("README.md")).unwrap();
    let copied = diagnose(&copy);
    assert_eq!(copied.workspace_root_matches, Some(false));
    assert_eq!(copied.content_hash_matches, Some(true));
    assert_eq!(copied.artifact_status, intact.artifact_status);
    assert_eq!(copied.missing_local_links, intact.missing_local_links);

    let path = fixture.config.events_path();
    let original = EventLog::open(&path).unwrap().read_all().unwrap();
    let replay = |events: &[steerbox::domain::EventEnvelope]| {
        let mut bytes = Vec::new();
        for event in events {
            serde_json::to_writer(&mut bytes, event).unwrap();
            bytes.push(b'\n');
        }
        fs::write(&path, bytes).unwrap();
        diagnose(&fixture.workspace)
    };
    let mut legacy = original.clone();
    let write = legacy
        .iter_mut()
        .find(|event| event.event_type == "model_action_started")
        .unwrap();
    assert!(write
        .payload
        .as_object_mut()
        .unwrap()
        .remove("workspace_root_hash")
        .is_some());
    let report = replay(&legacy);
    assert_eq!(report.workspace_root_matches, None);
    assert_eq!(report.artifact_status, intact.artifact_status);
    assert_eq!(report.missing_local_links, intact.missing_local_links);

    for invalid in [Value::Null, json!("invalid")] {
        let mut corrupt = original.clone();
        let write = corrupt
            .iter_mut()
            .find(|event| event.event_type == "model_action_started")
            .unwrap();
        write.payload["workspace_root_hash"] = invalid;
        let report = replay(&corrupt);
        assert_eq!(
            report.artifact_status,
            MarkdownArtifactStatus::InsufficientEvidence
        );
        assert_eq!(report.workspace_root_matches, None);
        assert_eq!(report.content_hash_matches, None);
        assert_eq!(report.missing_local_links, None);
    }

    let captured = original
        .iter()
        .find(|event| event.event_type == "workspace_snapshot_captured")
        .unwrap();
    let id = captured.payload["snapshot_id"].as_str().unwrap();
    let reference = format!("snapshot:{id}");
    // Keep the actual snapshot and checkpoints intact. A recovery hint alone
    // cannot substitute for the snapshot reference shared with the checkpoints.
    for case in [
        "missing-ref",
        "wrong-ref",
        "wrong-id",
        "wrong-hash",
        "wrong-path",
    ] {
        let mut events = original.clone();
        let recovery = events
            .iter_mut()
            .find(|event| event.event_type == "workspace_recovery_required")
            .unwrap();
        assert_eq!(recovery.payload["snapshot_id"], id);
        let refs = recovery.payload["side_effect_refs"].as_array_mut().unwrap();
        let index = refs
            .iter()
            .position(|v| v.as_str() == Some(reference.as_str()))
            .unwrap();
        match case {
            "missing-ref" => {
                refs.remove(index);
            }
            "wrong-ref" => refs[index] = json!("snapshot:another-snapshot"),
            "wrong-id" => recovery.payload["snapshot_id"] = json!("another-snapshot"),
            _ => {
                let capture = events
                    .iter_mut()
                    .find(|e| e.event_type == "workspace_snapshot_captured")
                    .unwrap();
                let field = if case == "wrong-hash" {
                    "before_hash"
                } else {
                    "relative_path"
                };
                capture.payload[field] = json!("mismatch");
            }
        }
        let report = replay(&events);
        assert_eq!(
            report.artifact_status,
            MarkdownArtifactStatus::InsufficientEvidence
        );
        assert_eq!(report.content_hash_matches, None);
        assert_eq!(report.missing_local_links, None);
    }
}

#[test]
fn real_http_markdown_snapshot_requires_source_sha256_and_capture_failure_blocks_write() {
    for protocol in PROTOCOLS {
        let mut fixture = prepare_fixture(protocol);
        let root = fixture
            .config
            .events_path()
            .with_file_name("markdown-snapshots");
        let blocked_root = root.clone();
        let server = LocalServer::scripted_with_check(
            vec![response(&fixture, protocol, "must not be written\n", false)],
            false,
            move || fs::write(&blocked_root, b"synthetic capture obstacle").unwrap(),
        );
        configure_http(&mut fixture, &server.endpoint);
        let mut args = http_args(&fixture);
        args.extend(["--authorize-snapshot".into(), "once".into()]);
        let before = snapshot(fixture._directory.path());
        assert_eq!(
            run_http_args(args.clone(), protocol)
                .unwrap_err()
                .to_string(),
            "invalid provider-markdown arguments"
        );
        assert_eq!(server.request_count(), 0);
        assert_eq!(snapshot(fixture._directory.path()), before);

        args.extend([
            "--authorize-source-sha256".into(),
            source_sha256(fixture.contents("README.md").as_bytes()),
        ]);
        let workspace_before = snapshot(&fixture.workspace);
        assert_eq!(
            run_http_args(args, protocol).unwrap_err().to_string(),
            EXECUTION_FAILED
        );
        assert_eq!(snapshot(&fixture.workspace), workspace_before);
        assert_eq!(fs::read(root).unwrap(), b"synthetic capture obstacle");
        assert!(!fixture.config.checkpoints_path().exists());
        assert!(!fixture.config.side_effects_path().exists());
        assert!(!fixture.config.tool_calls_path().exists());
        let events = EventLog::open(fixture.config.events_path())
            .unwrap()
            .read_all()
            .unwrap();
        assert!(events.iter().all(|event| !matches!(
            event.event_type.as_str(),
            "workspace_snapshot_captured" | "model_action_started"
        )));
        assert_state(&fixture, LoopStatus::Failed, false);
        assert_request(&server.finish(), protocol);
    }
}

#[test]
fn real_http_failed_markdown_verification_preserves_edit_without_retry_or_false_success() {
    use steerbox::audit_store::{append_jsonl, read_jsonl};
    use steerbox::domain::ToolCallRecord;
    use steerbox::execution_query::{
        diagnose_failed_markdown, provider_markdown_summary, verify_markdown_artifact,
        MarkdownArtifactStatus, MarkdownResultStatus,
    };

    let expected_failure = json!({
        "stage": "post_write_verification",
        "reason": "missing_local_links",
        "missing_local_links": 2,
        "write_recorded": true,
        "next_step": "diagnose_markdown"
    });
    for protocol in PROTOCOLS {
        let mut fixture = prepare_fixture(protocol);
        assert_eq!(fixture.config.reported_token_limit, None);
        let replacement = "after\n[a](private-broken-a.md)\n[b](private-broken-b.md)\n";
        let server = LocalServer::new(response(&fixture, protocol, replacement, false), false);
        configure_http(&mut fixture, &server.endpoint);
        assert_eq!(
            run_http(&fixture, protocol).unwrap_err().to_string(),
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
        assert_eq!(calls[0].model_id, LOCAL_MODEL_ID);
        let events = EventLog::open(fixture.config.events_path())
            .unwrap()
            .read_all()
            .unwrap();
        let mut failures = events.iter().filter(|event| {
            event.event_type == "model_action_failed" && event.payload["phase"] == "verification"
        });
        let failure = failures.next().unwrap();
        assert!(failures.next().is_none());
        assert_eq!(
            failure.payload["verification_failure"],
            "missing_local_links"
        );
        assert_eq!(failure.payload["missing_local_links"].as_u64(), Some(2));
        let sequence = failure.payload["verification_sequence"].as_u64().unwrap();
        let check = events
            .iter()
            .find(|event| event.sequence_no == Some(sequence))
            .unwrap();
        assert_eq!(check.event_id, "step-1:verification:tool_completed");
        assert_eq!(check.event_type, "tool_call_completed");
        assert_eq!(check.payload["tool_id"], "markdown_link_check");
        assert!(sequence < failure.sequence_no.unwrap());
        let mut terminals = events
            .iter()
            .filter(|event| event.event_type == "model_call_verification_failed");
        let terminal = terminals.next().unwrap();
        assert!(terminals.next().is_none());
        assert_eq!(
            terminal.payload["verification_failure_sequence"].as_u64(),
            failure.sequence_no
        );
        assert_eq!(server.request_count(), 1);
        let events_path = fixture.config.events_path();
        let history_root = events_path.parent().unwrap();
        let history = snapshot(history_root);
        for bytes in history.values().flatten() {
            assert!(!String::from_utf8_lossy(bytes).contains("private-broken-"));
        }

        let check_artifact = |expected, missing_links| {
            let workspace_before = snapshot(&fixture.workspace);
            // The summary describes the original write, not today's link check.
            let summary = provider_markdown_summary(&fixture.config, "loop", "task")
                .unwrap()
                .unwrap();
            assert_eq!(summary.status, MarkdownResultStatus::Failed);
            assert_eq!(summary.verification_sequence, Some(sequence));
            let summary = serde_json::to_value(summary).unwrap();
            assert_eq!(summary["failure"], expected_failure, "{protocol}");
            assert!(summary.get("verified_artifact").is_none(), "{protocol}");
            let diagnostic = diagnose_failed_markdown(
                &fixture.config,
                "loop",
                "task",
                &fixture.workspace,
                "README.md",
            )
            .unwrap();
            assert_eq!(diagnostic.artifact_status, expected, "{protocol}");
            assert_eq!(
                diagnostic.history_status,
                MarkdownResultStatus::Failed,
                "{protocol}"
            );
            assert_eq!(
                diagnostic.verification_sequence,
                Some(sequence),
                "{protocol}"
            );
            assert!(!diagnostic.verified, "{protocol}: {diagnostic:?}");
            if let Some(count) = missing_links {
                assert_eq!(diagnostic.missing_local_links, Some(count), "{protocol}");
            }

            let verification = verify_markdown_artifact(
                &fixture.config,
                "loop",
                "task",
                &fixture.workspace,
                "README.md",
            )
            .unwrap();
            assert_eq!(
                verification.artifact_status,
                MarkdownArtifactStatus::InsufficientEvidence,
                "{protocol}"
            );
            assert_eq!(
                verification.history_status,
                MarkdownResultStatus::Failed,
                "{protocol}"
            );
            assert_eq!(
                verification.verification_sequence,
                Some(sequence),
                "{protocol}"
            );
            assert!(!verification.verified, "{protocol}: {verification:?}");
            assert_eq!(snapshot(&fixture.workspace), workspace_before, "{protocol}");
            assert_eq!(snapshot(history_root), history, "{protocol}");
            assert_eq!(server.request_count(), 1, "{protocol}");
        };

        check_artifact(MarkdownArtifactStatus::LinksFailed, Some(2));
        if let Some(bin) = std::env::var_os("STEERBOX_TEST_INSTALLED_BIN") {
            let installed = installed_history(&fixture, &bin, &calls, LoopStatus::Failed);
            assert_eq!(installed["verification_sequence"], sequence);
            assert_eq!(installed["failure"], expected_failure);
            println!("installed_post_write_failure=passed");
        }
        // Change one piece of evidence per replay, never the original run.
        let workspace_before = snapshot(&fixture.workspace);
        for case in [
            "intact",
            "no-terminal",
            "wrong-reference",
            "no-verifier-end",
            "wrong-verifier-id",
            "duplicate-effect",
            "foreign-attempt",
            "same-hash",
            "mismatched-trace",
            "warn-policy",
            "swapped-policies",
        ] {
            let replay = prepare_fixture(protocol);
            let replay_path = replay.config.events_path();
            let root = replay_path.parent().unwrap();
            for (path, contents) in &history {
                if path == &events_path {
                    continue;
                }
                let target = root.join(path.strip_prefix(history_root).unwrap());
                if matches!(case, "no-verifier-end" | "wrong-verifier-id")
                    && target == replay.config.tool_calls_path()
                {
                    let tools: Vec<ToolCallRecord> = read_jsonl(path).unwrap();
                    for mut row in tools {
                        if row.tool_id == "markdown_link_check" && row.status == "completed" {
                            if case == "no-verifier-end" {
                                continue;
                            }
                            row.tool_call_id.push_str("-other");
                        }
                        append_jsonl(&target, &row).unwrap();
                    }
                } else if case == "same-hash" && target == replay.config.checkpoints_path() {
                    let rows: Vec<serde_json::Value> = read_jsonl(path).unwrap();
                    let after = rows[0]["expected_after_hash"].as_str().unwrap().to_owned();
                    for mut row in rows {
                        let (_, suffix) = row["diff_boundary"]
                            .as_str()
                            .unwrap()
                            .split_once(';')
                            .unwrap();
                        row["diff_boundary"] = json!(format!("before={after};{suffix}"));
                        append_jsonl(&target, &row).unwrap();
                    }
                } else if case == "mismatched-trace" && target == replay.config.traces_path() {
                    let mut rows: Vec<steerbox::audit_store::TraceRecord> =
                        read_jsonl(path).unwrap();
                    rows[2].occurred_at = "2000-01-01T00:00:00Z".into();
                    for row in rows {
                        append_jsonl(&target, &row).unwrap();
                    }
                } else if let Some(bytes) = contents {
                    fs::write(target, bytes).unwrap();
                } else {
                    fs::create_dir_all(target).unwrap();
                }
            }
            if case == "duplicate-effect" {
                let ledger = SideEffectLedger::open(replay.config.side_effects_path());
                let effects = ledger.read_all().unwrap();
                ledger.append(effects.last().unwrap()).unwrap();
            }
            let mut log = EventLog::open(&replay_path).unwrap();
            let mut replay_events = events.clone();
            if case == "swapped-policies" {
                let positions: Vec<_> = replay_events
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| e.event_type == "policy_decision")
                    .map(|(i, _)| i)
                    .collect();
                assert_eq!(positions.len(), 2);
                replay_events.swap(positions[0], positions[1]);
            }
            for mut event in replay_events {
                match (case, event.local_event_id()) {
                    ("warn-policy", "step-1:policy") => event.payload["decision"] = json!("warn"),
                    ("no-terminal", "step-1:model_verification_failed") => continue,
                    ("wrong-reference", "step-1:model_verification_failed") => {
                        event.payload["verification_failure_sequence"] = json!(sequence);
                    }
                    ("foreign-attempt", "step-1:verification:tool_requested") => {
                        event.attempt_id = Some("other-attempt".into());
                    }
                    _ => {}
                }
                log.append(event).unwrap();
            }
            let before = snapshot(root);
            let replay_workspace = snapshot(&replay.workspace);
            let summary = provider_markdown_summary(&replay.config, "loop", "task")
                .unwrap()
                .unwrap();
            assert_eq!(summary.status, MarkdownResultStatus::Failed);
            assert_eq!(summary.verification_sequence, Some(sequence));
            let summary = serde_json::to_value(summary).unwrap();
            assert_eq!(
                summary.get("failure"),
                (case == "intact").then_some(&expected_failure),
                "{protocol}: {case}"
            );
            assert_eq!(snapshot(root), before);
            assert_eq!(snapshot(&replay.workspace), replay_workspace);
            assert_eq!(server.request_count(), 1);
        }
        assert_eq!(snapshot(&fixture.workspace), workspace_before);
        assert_eq!(snapshot(history_root), history);
        fs::write(fixture.workspace.join("private-broken-a.md"), "a\n").unwrap();
        fs::write(fixture.workspace.join("private-broken-b.md"), "b\n").unwrap();
        check_artifact(MarkdownArtifactStatus::MatchesCheckpoint, Some(0));
        fs::write(fixture.workspace.join("README.md"), replacement.trim_end()).unwrap();
        check_artifact(MarkdownArtifactStatus::ContentChanged, None);

        assert!(fixture.config.checkpoints_path().is_file());
        assert!(fixture.config.side_effects_path().is_file());
        assert_state(&fixture, LoopStatus::Failed, false);
        assert_request(&server.finish(), protocol);
    }
}

mod post_write_repair {
    use super::*;
    use steerbox::domain::{EventEnvelope, GoalContract, LoopBudget, TaskRun, TaskRunStatus};
    use steerbox::loop_controller::ReadOnlyLoopController;
    use steerbox::recovery_input::{RecoveryInputPaths, RecoverySource, RecoveryVerdict};
    use steerbox::reported_token_budget::ReportedTokenBudget;

    const BROKEN: &str = "[broken](missing.md)\n";
    const ORIGINAL: (&str, &str) = ("loop", "task");
    const CHILD: (&str, &str) = ("repair-loop", "repair-task");
    const VERIFICATION_TERMINAL: &str = "model_call_verification_failed";
    const TERMINAL_ID: &str = "step-1:model_verification_failed";

    fn assert_verification_terminal(fixture: &Fixture, (run, task): (&str, &str)) {
        let store = ModelCallStore::open(fixture.config.model_calls_path()).unwrap();
        let records = store.read_all().unwrap();
        let mut calls = records.iter().filter(|row| row.task_run_id == task);
        let call = calls.next().unwrap();
        assert!(calls.next().is_none());
        assert!(store.read_failures().unwrap().is_empty());
        assert_eq!(call.model_call_id, format!("call-{run}-step-1"));
        assert_eq!(call.error_class.as_deref(), Some("verification_failed"));
        assert_eq!(call.verification_status, "failed");
        assert_eq!(call.tool_call_count, 2);

        let events = EventLog::open(fixture.config.events_path())
            .unwrap()
            .read_all()
            .unwrap();
        let chain: Vec<_> = events
            .iter()
            .enumerate()
            .filter(|(_, e)| e.loop_run_id.as_deref() == Some(run))
            .filter(|(_, e)| {
                e.event_type.starts_with("model_call_")
                    || matches!(
                        e.event_type.as_str(),
                        "file_change_recorded"
                            | "tool_call_completed"
                            | "model_action_failed"
                            | "step_failed"
                    )
            })
            .map(|(index, event)| {
                assert_eq!(event.sequence_no, Some(index as u64 + 1));
                event
            })
            .collect();
        let expected = [
            ("model_call_started", "step-1:model_started", None),
            ("file_change_recorded", "step-1:file_change_recorded", None),
            (
                "tool_call_completed",
                "step-1:verification:tool_completed",
                None,
            ),
            ("model_action_failed", "step-1:verification_failed", None),
            ("model_action_failed", "step-1:action_failed", None),
            (VERIFICATION_TERMINAL, TERMINAL_ID, None),
            ("step_failed", "step-1:step_action_failed", Some("step-1")),
        ];
        assert_eq!(chain.len(), expected.len());
        for (event, (kind, local, step_id)) in chain.iter().zip(expected) {
            assert_eq!(event.event_type, kind);
            assert_eq!(event.local_event_id(), local);
            assert_eq!(event.project_id.as_deref(), Some("project"));
            assert_eq!(event.goal_id.as_deref(), Some("goal"));
            assert_eq!(event.task_run_id.as_deref(), Some(task));
            if let Some(id) = step_id {
                assert_eq!(event.aggregate_type, "loop_step");
                assert_eq!(event.aggregate_id, id);
            } else {
                assert_eq!(event.aggregate_type, "loop_run");
                assert_eq!(event.aggregate_id, run);
            }
            assert_eq!(event.correlation_id, run);
            assert_eq!(event.step_id.as_deref(), step_id);
            assert_eq!(event.attempt_id, chain[0].attempt_id);
        }
        let [start, write, check, failure, generic, terminal, _] = chain.as_slice() else {
            panic!("unexpected verification failure chain");
        };
        assert!(start.attempt_id.as_deref().is_some_and(|id| !id.is_empty()));
        assert_eq!(start.payload["model_call_id"], call.model_call_id);
        assert_eq!(start.payload["model_id"], call.model_id);
        assert_eq!(start.payload["route_decision_id"], call.route_decision_id);
        assert_eq!(
            start.payload["resolved_prompt_pack_id"],
            call.resolved_prompt_pack_id
        );
        assert_eq!(write.payload["path"], "README.md");
        assert_eq!(write.payload["tool_id"], "edit_markdown");
        assert_eq!(write.payload["action_id"], failure.payload["action_id"]);
        assert_eq!(check.payload["tool_id"], "markdown_link_check");
        assert_eq!(failure.payload["phase"], "verification");
        assert_eq!(
            failure.payload["verification_failure"],
            "missing_local_links"
        );
        assert!(matches!(
            failure.payload["missing_local_links"].as_u64(),
            Some(1..)
        ));
        assert_eq!(
            failure.payload["verification_sequence"].as_u64(),
            check.sequence_no
        );
        assert_eq!(generic.payload["action_id"], failure.payload["action_id"]);
        assert_eq!(generic.payload["verification_status"], "failed");
        assert_eq!(
            terminal.payload,
            json!({
                "model_call_id": call.model_call_id,
                "provider_id": call.provider_id,
                "endpoint_id": call.endpoint_id,
                "model_id": call.model_id,
                "route_decision_id": call.route_decision_id,
                "resolved_prompt_pack_id": call.resolved_prompt_pack_id,
                "verification_failure_sequence": failure.sequence_no.unwrap(),
            })
        );
    }

    // Build a separate pre-terminal journal; never rewrite the actual run's history.
    fn legacy_history(source: &Fixture) -> Fixture {
        let mut legacy = Fixture::new(false);
        legacy.config.reported_token_limit = source.config.reported_token_limit;
        let mut log = EventLog::open(legacy.config.events_path()).unwrap();
        let mut omitted = 0;
        for event in EventLog::open(source.config.events_path())
            .unwrap()
            .read_all()
            .unwrap()
        {
            if event.loop_run_id.as_deref() == Some(ORIGINAL.0)
                && event.event_type == VERIFICATION_TERMINAL
            {
                assert_eq!(event.local_event_id(), TERMINAL_ID);
                omitted += 1;
            } else {
                log.append(event).unwrap();
            }
        }
        assert_eq!(omitted, 1);
        let calls = ModelCallStore::open(source.config.model_calls_path()).unwrap();
        let records = calls.read_all().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].task_run_id, ORIGINAL.1);
        assert!(calls.read_failures().unwrap().is_empty());
        ModelCallStore::open(legacy.config.model_calls_path())
            .unwrap()
            .append(&records[0])
            .unwrap();
        legacy
    }

    fn failed_run() -> Fixture {
        let mut fixture = Fixture::new(false);
        fixture.config.reported_token_limit = Some(10);
        fixture
            .config
            .write_json(fixture.config.config_path())
            .unwrap();
        let transport = SyntheticTransport::new(&fixture.workspace, BROKEN);
        let sends = transport.sends.clone();
        assert_eq!(
            fixture.run(transport).unwrap_err().to_string(),
            EXECUTION_FAILED
        );
        assert_eq!(sends.get(), 1);
        assert_eq!(fixture.contents("README.md"), BROKEN);
        assert_verification_terminal(&fixture, ORIGINAL);
        fixture
    }

    fn recovery_child(fixture: &Fixture, (run, task): (&str, &str)) -> ReadOnlyLoopController {
        let calls = ModelCallStore::open(fixture.config.model_calls_path())
            .unwrap()
            .read_all()
            .unwrap();
        assert_eq!(calls.len(), 1);
        let call = &calls[0];
        assert_eq!(call.task_run_id, ORIGINAL.1);
        assert_eq!(call.verification_status, "failed");
        let mut budget = ReportedTokenBudget::new(fixture.config.reported_token_limit.unwrap());
        budget
            .settle(&call.model_call_id, call.input_tokens, call.output_tokens)
            .unwrap();
        assert_eq!(budget.known_total_tokens(), 5);

        // Recreate the inherited ledger without executing a repair or authorizing a model call.
        let child = TaskRun::new(task, task, LoopBudget::new(1, 2, 1, 1, 0, 1, 1, 1)).unwrap();
        let mut child = serde_json::to_value(child).unwrap();
        child["reported_token_budget"] = serde_json::to_value(&budget).unwrap();
        let path = fixture.config.events_path();
        let controller = ReadOnlyLoopController::start_with_task_run(
            EventLog::open(&path).unwrap(),
            GoalContract::new("goal", "project", "repair", vec![], vec![], vec![]),
            run,
            serde_json::from_value(child).unwrap(),
        )
        .unwrap();

        // Reopen after loop_started so the claim gets the next journal sequence number.
        let mut log = EventLog::open(&path).unwrap();
        let local_id = "step-1:repair_claimed";
        let events = log.read_all().unwrap();
        let id = if events.iter().any(|e| e.event_id == local_id) {
            format!("@loop:{run}:{local_id}")
        } else {
            local_id.to_owned()
        };
        let mut claim = EventEnvelope::new(
            "loop_run",
            id,
            "markdown_repair_claimed",
            run,
            run,
            json!({
                "parent_loop_run_id": ORIGINAL.0,
                "parent_task_run_id": ORIGINAL.1,
                "inherited_tokens": budget.known_total_tokens(),
                "limit": budget.limit(),
            }),
        )
        .unwrap();
        claim.project_id = Some("project".into());
        claim.goal_id = Some("goal".into());
        claim.loop_run_id = Some(run.into());
        claim.task_run_id = Some(task.into());
        claim.attempt_id = controller.current_attempt_id().map(str::to_owned);
        log.append(claim).unwrap();
        controller
    }

    fn assert_repair_recovery(
        fixture: &Fixture,
        mut child: ReadOnlyLoopController,
        expected: RecoveryVerdict,
    ) {
        let paths = RecoveryInputPaths::events_only(fixture.config.events_path()).with_source(
            RecoverySource::ModelCalls,
            fixture.config.model_calls_path(),
        );
        // Capture after any mutation: assess the evidence itself, not a changed source digest.
        let input = child.capture_recovery_input(&paths).unwrap();
        let assessment = input.assess(&paths);
        assert!(!assessment.resume_authorized);
        assert!(!assessment.complete_recovery_coverage);
        assert_eq!(assessment.verdict, expected);
    }

    fn change_parent_event(
        fixture: &Fixture,
        local_id: &str,
        change: impl FnOnce(&mut EventEnvelope),
    ) {
        let path = fixture.config.events_path();
        let mut events = EventLog::open(&path).unwrap().read_all().unwrap();
        let mut matches = events.iter_mut().filter(|e| {
            e.loop_run_id.as_deref() == Some(ORIGINAL.0) && e.local_event_id() == local_id
        });
        let event = matches.next().unwrap();
        assert!(matches.next().is_none());
        change(event);
        write_test_events(fixture, events);
    }

    fn write_test_events(fixture: &Fixture, events: Vec<EventEnvelope>) {
        let mut bytes = Vec::new();
        for event in events {
            serde_json::to_writer(&mut bytes, &event).unwrap();
            bytes.push(b'\n');
        }
        fs::write(fixture.config.events_path(), bytes).unwrap();
    }

    #[test]
    fn repair_recovery_with_verified_failure_evidence_still_requires_reconciliation() {
        let fixture = failed_run();
        let child = recovery_child(&fixture, CHILD);
        // A legacy loop and claim do not imply a persisted child TaskRun.
        let events = EventLog::read_existing(fixture.config.events_path()).unwrap();
        let state = StateStore::rebuild(&events).unwrap();
        assert!(state.loop_run(CHILD.0).is_some());
        assert!(state.task_run(CHILD.1).is_none());
        assert_repair_recovery(
            &fixture,
            child,
            RecoveryVerdict::AuditReconciliationRequired,
        );
    }

    #[test]
    fn repair_recovery_cross_checks_the_recorded_parent_before_child_dispatch() {
        for case in ["intact", "wrong_task", "wrong_split"] {
            let fixture = failed_run();
            let child = recovery_child(&fixture, CHILD);
            let run = child.task_run();
            let usage = &run.reported_token_budget().unwrap().records()[0];
            let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
            let at = events
                .iter()
                .position(|e| e.loop_run_id.as_deref() == Some(CHILD.0))
                .unwrap();
            let mut start = events[at].clone();
            start.event_type = "task_run_started".into();
            start.event_id = format!("{}:task_run_started", CHILD.0);
            start.aggregate_type = "task_run".into();
            start.aggregate_id = CHILD.1.into();
            start.task_id = Some(CHILD.1.into());
            start.attempt_id = None;
            start.occurred_at = run.started_at.clone();
            start.payload = json!({
                "budget": LoopBudget::new(1, 2, 1, 1, 0, 1, 1, 1),
                "reported_token_limit": 10,
                "repair": {"parent_loop_run_id": ORIGINAL.0, "parent_task_run_id": ORIGINAL.1,
                    "usage": usage},
            });
            let mut attempt = start.clone();
            attempt.event_type = "attempt_started".into();
            attempt.event_id = format!("{}:attempt_started", CHILD.0);
            attempt.attempt_id = run.current_attempt_id.clone();
            attempt.occurred_at = run.attempts[0].started_at.clone();
            attempt.payload = json!({"reason":"initial"});
            if case == "wrong_task" {
                start.payload["repair"]["parent_task_run_id"] = json!("another-task");
            } else if case == "wrong_split" {
                let parent = events
                    .iter_mut()
                    .find(|e| e.event_type == "task_run_model_settled")
                    .unwrap();
                parent.payload["input_tokens"] = json!(2);
                parent.payload["output_tokens"] = json!(3);
            }
            events.splice(at..at, [start, attempt]);
            for (i, event) in events.iter_mut().enumerate().skip(at) {
                event.sequence_no = Some(i as u64 + 1);
            }
            assert_eq!(
                StateStore::rebuild(&events).unwrap().task_run(CHILD.1),
                Some(run)
            );
            write_test_events(&fixture, events);
            let verdict = if case == "intact" {
                RecoveryVerdict::AuditReconciliationRequired
            } else {
                RecoveryVerdict::InconsistentState
            };
            assert_repair_recovery(&fixture, child, verdict);
        }
    }

    #[test]
    fn repair_recovery_rejects_terminal_pointing_to_link_check_instead_of_failure() {
        let fixture = failed_run();
        let check = EventLog::open(fixture.config.events_path())
            .unwrap()
            .read_all()
            .unwrap()
            .into_iter()
            .find(|e| e.local_event_id() == "step-1:verification:tool_completed")
            .unwrap();
        change_parent_event(&fixture, TERMINAL_ID, |event| {
            event.payload["verification_failure_sequence"] = json!(check.sequence_no.unwrap());
        });
        let child = recovery_child(&fixture, CHILD);
        assert_repair_recovery(&fixture, child, RecoveryVerdict::InconsistentState);
    }

    fn as_completion(fixture: &Fixture, event: &mut EventEnvelope) {
        let calls = ModelCallStore::open(fixture.config.model_calls_path())
            .unwrap()
            .read_all()
            .unwrap();
        let call = &calls[0];
        assert_eq!(event.payload["model_call_id"], call.model_call_id);
        event.event_type = "model_call_completed".into();
        event.event_id = "step-1:model_completed".into();
        let payload = event.payload.as_object_mut().unwrap();
        payload.remove("verification_failure_sequence").unwrap();
        payload.insert("input_context_hash".into(), json!(call.input_context_hash));
        payload.insert(
            "output_artifact_ref".into(),
            json!(call.output_artifact_ref),
        );
        payload.insert("decision".into(), json!("complete_loop"));
        payload.insert("summary".into(), json!("verified"));
    }

    #[test]
    fn repair_recovery_rejects_completion_replacing_verification_failure() {
        let fixture = failed_run();
        change_parent_event(&fixture, TERMINAL_ID, |event| {
            as_completion(&fixture, event);
        });
        let child = recovery_child(&fixture, CHILD);
        assert_repair_recovery(&fixture, child, RecoveryVerdict::InconsistentState);
    }

    #[test]
    fn repair_recovery_rejects_loop_failure_before_step_failure() {
        let fixture = failed_run();
        let mut events = EventLog::open(fixture.config.events_path())
            .unwrap()
            .read_all()
            .unwrap();
        let position = |kind: &str| events.iter().position(|e| e.event_type == kind).unwrap();
        let step = position("step_failed");
        let end = position("loop_failed");
        assert!(step < end);
        events.swap(step, end);
        for i in [step, end] {
            events[i].sequence_no = Some(i as u64 + 1);
        }
        write_test_events(&fixture, events);
        let child = recovery_child(&fixture, CHILD);
        assert_repair_recovery(&fixture, child, RecoveryVerdict::InconsistentState);
    }

    #[test]
    fn repair_recovery_rejects_foreign_loop_terminal_for_parent_call() {
        let fixture = failed_run();
        let mut log = EventLog::open(fixture.config.events_path()).unwrap();
        let mut conflict = log
            .read_all()
            .unwrap()
            .into_iter()
            .find(|e| e.local_event_id() == TERMINAL_ID)
            .unwrap();
        as_completion(&fixture, &mut conflict);
        conflict.loop_run_id = Some("other-loop".into());
        conflict.aggregate_id = "other-loop".into();
        conflict.correlation_id = "other-loop".into();
        conflict.task_run_id = Some("other-task".into());
        conflict.attempt_id = Some("other-loop:attempt:1".into());
        log.append(conflict).unwrap();
        let child = recovery_child(&fixture, CHILD);
        assert_repair_recovery(&fixture, child, RecoveryVerdict::InconsistentState);
    }

    #[test]
    fn repair_recovery_without_parent_model_terminal_remains_pending() {
        let fixture = legacy_history(&failed_run());
        let events = EventLog::open(fixture.config.events_path())
            .unwrap()
            .read_all()
            .unwrap();
        assert!(!events.iter().any(|e| matches!(
            e.event_type.as_str(),
            "model_call_completed"
                | "model_call_failed"
                | "model_call_draft_rejected"
                | VERIFICATION_TERMINAL
        )));
        let child = recovery_child(&fixture, CHILD);
        assert_repair_recovery(&fixture, child, RecoveryVerdict::PendingAudit);
    }

    #[test]
    fn repair_recovery_rejects_parent_call_from_another_goal() {
        let fixture = failed_run();
        change_parent_event(&fixture, "step-1:model_started", |event| {
            assert_eq!(event.goal_id.as_deref(), Some("goal"));
            event.goal_id = Some("other-goal".into());
        });
        let child = recovery_child(&fixture, CHILD);
        assert_repair_recovery(&fixture, child, RecoveryVerdict::InconsistentState);
    }

    #[test]
    fn repair_recovery_rejects_two_children_claiming_the_same_parent() {
        let fixture = failed_run();
        let first = recovery_child(&fixture, CHILD);
        let second = recovery_child(&fixture, ("other-loop", "other-task"));
        assert_repair_recovery(&fixture, second, RecoveryVerdict::InconsistentState);
        assert_repair_recovery(&fixture, first, RecoveryVerdict::InconsistentState);
    }

    #[test]
    fn repair_recovery_rejects_foreign_step_or_verification_reference() {
        for change in [
            |e: &mut EventEnvelope| e.event_id = "step-2:verification_failed".into(),
            |e: &mut EventEnvelope| e.payload["verification_sequence"] = json!(1),
            |e: &mut EventEnvelope| e.attempt_id = Some("unrelated".into()),
        ] {
            let fixture = failed_run();
            change_parent_event(&fixture, "step-1:verification_failed", change);
            let child = recovery_child(&fixture, CHILD);
            assert_repair_recovery(&fixture, child, RecoveryVerdict::InconsistentState);
        }
    }

    #[test]
    fn repair_recovery_rejects_conflicting_parent_journal() {
        let fixture = failed_run();
        let child = recovery_child(&fixture, CHILD);
        change_parent_call(&fixture, |call| {
            call.verification_status = "passed".into();
            call.error_class = None;
        });
        assert_repair_recovery(&fixture, child, RecoveryVerdict::InconsistentState);
    }

    #[test]
    fn repair_recovery_rejects_matching_but_foreign_route() {
        let fixture = failed_run();
        let child = recovery_child(&fixture, CHILD);
        let route = "foreign:route:step-1";
        change_parent_event(&fixture, "step-1:model_started", |event| {
            event.payload["route_decision_id"] = json!(route);
        });
        change_parent_event(&fixture, TERMINAL_ID, |event| {
            event.payload["route_decision_id"] = json!(route);
        });
        change_parent_call(&fixture, |call| call.route_decision_id = route.into());
        assert_repair_recovery(&fixture, child, RecoveryVerdict::InconsistentState);
    }

    fn change_parent_call(
        fixture: &Fixture,
        change: impl FnOnce(&mut steerbox::model_contracts::ModelCallRecord),
    ) {
        let path = fixture.config.model_calls_path();
        let mut calls = ModelCallStore::open(&path).unwrap().read_all().unwrap();
        assert_eq!(calls.len(), 1);
        let call = &mut calls[0];
        change(call);
        call.validate().unwrap();
        fs::write(path, format!("{}\n", serde_json::to_string(call).unwrap())).unwrap();
    }

    #[test]
    fn repair_recovery_rejects_parent_failure_outside_verification() {
        let fixture = failed_run();
        change_parent_event(&fixture, "step-1:verification_failed", |event| {
            assert_eq!(event.payload["phase"], "verification");
            event.payload["phase"] = json!("execute");
        });
        let child = recovery_child(&fixture, CHILD);
        assert_repair_recovery(&fixture, child, RecoveryVerdict::InconsistentState);
    }

    fn repair_args(fixture: &Fixture, parent: (&str, &str), child: (&str, &str)) -> Vec<String> {
        let current = fixture.contents("README.md");
        let mut args = fixture.args();
        args[3] = child.0.into();
        args[4] = child.1.into();
        args.extend([
            "--repair-loop".into(),
            parent.0.into(),
            "--repair-task".into(),
            parent.1.into(),
            "--authorize-repair".into(),
            "once".into(),
            "--authorize-source-sha256".into(),
            source_sha256(current.as_bytes()),
        ]);
        args
    }

    fn repair(
        fixture: &Fixture,
        parent: (&str, &str),
        child: (&str, &str),
        replacement: &str,
        expected_sends: usize,
    ) -> Result<String, Box<dyn Error>> {
        let current = fixture.contents("README.md");
        let args = repair_args(fixture, parent, child);
        let mut transport = SyntheticTransport::new(&fixture.workspace, replacement);
        transport.action["action"]["parameters"]["expected"] = json!(current);
        let sends = transport.sends.clone();
        let result = run_with(args.into_iter(), |prepared, _, events, calls| {
            let outcome = execute(prepared, events, calls, transport, false)?;
            let budget = outcome.reported_token_budget().unwrap();
            assert_eq!(budget.known_total_tokens(), 10);
            Ok(outcome)
        });
        assert_eq!(sends.get(), expected_sends);
        if expected_sends == 0 {
            assert_eq!(fixture.contents("README.md"), current);
        }
        result
    }

    const MODE: &str = "STEERBOX_TEST_REPAIR_STAGE";
    const PROCESS_TEST: &str =
        "provider_markdown_cli::tests::http_tests::post_write_repair::repair_across_processes";

    #[test]
    fn repair_killed_after_request_before_response_rejects_another_child() {
        use std::process::{Child, Command, Stdio};
        use std::time::Instant;

        struct Reap(Child);
        impl Drop for Reap {
            fn drop(&mut self) {
                if self.0.kill().is_ok() {
                    let _ = self.0.wait();
                }
            }
        }

        let mut fixture = failed_run();
        let workspace = snapshot(&fixture.workspace);
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
        configure_http(&mut fixture, &endpoint);
        let args = repair_args(&fixture, ORIGINAL, CHILD);
        let mut child = Reap(
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", PROCESS_TEST])
                .current_dir(fixture._directory.path())
                .env_clear()
                .env(MODE, "response")
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        serde_json::to_writer(child.0.stdin.take().unwrap(), &args).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(child.0.try_wait().unwrap().is_none(), "child exited early");
                    assert!(Instant::now() < deadline, "no repair request");
                    thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("repair listener failed: {e}"),
            }
        };
        // Keep the connection open without sending any response until the child is dead.
        let (headers, body) = read_request(&mut stream);
        assert!(headers.starts_with("POST /v1/chat/completions HTTP/1.1\r\n"));
        assert_eq!(body["model"], "fixture-model");
        child.0.kill().unwrap();
        let status = child.0.wait().unwrap();
        assert!(!status.success());
        #[cfg(unix)]
        assert_eq!(status.code(), None);
        drop(stream);

        let events = EventLog::open(fixture.config.events_path())
            .unwrap()
            .read_all()
            .unwrap();
        let child_events: Vec<_> = events
            .iter()
            .filter(|e| e.loop_run_id.as_deref() == Some(CHILD.0))
            .collect();
        let mut claims = child_events
            .iter()
            .filter(|e| e.event_type == "markdown_repair_claimed");
        let claim = claims.next().unwrap();
        assert!(claims.next().is_none());
        assert_eq!(claim.task_run_id.as_deref(), Some(CHILD.1));
        assert_eq!(claim.payload["parent_loop_run_id"], ORIGINAL.0);
        assert_eq!(claim.payload["parent_task_run_id"], ORIGINAL.1);
        let started = child_events.last().unwrap();
        assert_eq!(started.event_type, "model_call_started");
        assert_eq!(started.task_run_id.as_deref(), Some(CHILD.1));
        let tasks: Value = serde_json::from_str(
            &crate::model_coverage_cli::report_json(&fixture.config, true).unwrap(),
        )
        .unwrap();
        let task = tasks
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["task_run_id"] == CHILD.1)
            .unwrap();
        assert_eq!(task["coverage"]["resolved_started_calls"], 1);
        assert_eq!(task["coverage"]["started_without_record"], 1);
        assert_eq!(task["coverage"]["started_without_model_terminal"], 1);
        assert_eq!(task["coverage"]["record_without_start"], 0);
        assert_eq!(snapshot(&fixture.workspace), workspace);

        let mut before = snapshot(fixture._directory.path());
        let retry = ("retry-loop", "retry-task");
        assert_eq!(
            repair(&fixture, ORIGINAL, retry, "fixed\n", 0)
                .unwrap_err()
                .to_string(),
            EXECUTION_FAILED
        );
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        let mut after = snapshot(fixture._directory.path());
        // Replay may refresh only the state projection of the interrupted run.
        let state = StateStore::load(fixture.config.state_path()).unwrap();
        assert_eq!(state, StateStore::rebuild(&events).unwrap());
        assert_repair_task(&fixture, TaskRunStatus::Running);
        before.remove(&fixture.config.state_path());
        after.remove(&fixture.config.state_path());
        assert!(before == after, "replay changed runtime or workspace files");
    }

    #[test]
    fn repair_across_processes() {
        use std::process::{Command, Stdio};
        fn coverage(config: &RuntimeConfig) -> Value {
            serde_json::from_str(&crate::model_coverage_cli::report_json(config, false).unwrap())
                .unwrap()
        }
        struct ExitAfterResponse;
        impl ProviderTransport for ExitAfterResponse {
            fn send(
                &self,
                endpoint: &str,
                auth: Option<&str>,
                body: &str,
                timeout: Duration,
                streaming: bool,
            ) -> Result<TransportResponse, TransportError> {
                assert!(endpoint.starts_with("http://127.0.0.1:"));
                let response = HttpProviderTransport::new(SyntheticCredential)
                    .unwrap()
                    .allow_loopback_http_for_tests()
                    .send(endpoint, auth, body, timeout, streaming)?;
                assert_eq!(response.status_code, 200);
                assert!(!response.body.is_empty());
                // Lose the response before the adapter can persist usage or apply the edit.
                std::process::exit(43);
            }
        }
        struct ExitAfterWrite(Rc<Cell<usize>>);
        impl ProgressSink for ExitAfterWrite {
            fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
                if event.subject == ProgressSubject::Tool
                    && event.subject_id == "step-1:workspace_write"
                    && event.status == ProgressStatus::Completed
                {
                    assert_eq!(self.0.get(), 1);
                    std::process::exit(44);
                }
                Ok(())
            }
        }
        struct ExitBeforeSend(Rc<Cell<usize>>);
        impl ProgressSink for ExitBeforeSend {
            fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
                if event.subject == ProgressSubject::Model
                    && event.status == ProgressStatus::Started
                {
                    assert_eq!(self.0.get(), 0);
                    std::process::exit(41);
                }
                Ok(())
            }
        }
        if let Ok(stage) = std::env::var(MODE) {
            let args: Vec<String> = serde_json::from_reader(std::io::stdin()).unwrap();
            let workspace = std::env::current_dir().unwrap().join("workspace");
            let initial = stage == "initial";
            let mut transport =
                SyntheticTransport::new(&workspace, if initial { BROKEN } else { "fixed\n" });
            if !initial {
                transport.action["action"]["parameters"]["expected"] = json!(BROKEN);
            }
            let sends = transport.sends.clone();
            let result = run_with(args.into_iter(), |prepared, _, events, calls| {
                if stage == "response" {
                    return prepared.run_with_transport(
                        ExitAfterResponse,
                        events,
                        calls,
                        MetadataProgress(StreamReporter::new(Vec::new())),
                    );
                }
                if stage == "after_write" {
                    return prepared.run_with_transport(
                        transport,
                        events,
                        calls,
                        ExitAfterWrite(sends.clone()),
                    );
                }
                if stage == "interrupt" {
                    return prepared.run_with_transport(
                        transport,
                        events,
                        calls,
                        ExitBeforeSend(sends.clone()),
                    );
                }
                let outcome = execute(prepared, events, calls, transport, false)?;
                assert_eq!(
                    outcome
                        .reported_token_budget()
                        .unwrap()
                        .known_total_tokens(),
                    10
                );
                Ok(outcome)
            });
            assert_eq!(sends.get(), usize::from(stage != "replay"));
            match stage.as_str() {
                "initial" | "replay" => {
                    assert_eq!(result.unwrap_err().to_string(), EXECUTION_FAILED)
                }
                "complete" => assert_eq!(
                    result.unwrap(),
                    "decision=CompleteLoop loop_status=Completed scope=markdown"
                ),
                _ => panic!("expected abrupt exit at {stage}"),
            }
            // A zero-test filter must not look like a successful child.
            std::process::exit(42);
        }

        for stage in ["complete", "interrupt", "response", "after_write"] {
            let mut fixture = Fixture::new(false);
            let run = |stage: &str, args: Vec<String>| {
                let mut process = Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", PROCESS_TEST])
                    .current_dir(fixture._directory.path())
                    .env_clear()
                    .env(MODE, stage)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .spawn()
                    .unwrap();
                serde_json::to_writer(process.stdin.take().unwrap(), &args).unwrap();
                assert_eq!(
                    process.wait().unwrap().code(),
                    Some(match stage {
                        "interrupt" => 41,
                        "response" => 43,
                        "after_write" => 44,
                        _ => 42,
                    })
                );
            };
            fixture.config.reported_token_limit = Some(10);
            fixture
                .config
                .write_json(fixture.config.config_path())
                .unwrap();
            run("initial", fixture.args());
            assert_eq!(fixture.contents("README.md"), BROKEN);
            assert_verification_terminal(&fixture, ORIGINAL);
            let baseline = coverage(&fixture.config);
            assert_eq!(baseline["resolved_started_calls"], 1);
            assert_eq!(baseline["started_without_record"], 0);
            assert_eq!(baseline["started_without_model_terminal"], 0);
            if stage == "response" {
                let old = coverage(&legacy_history(&fixture).config);
                assert_eq!(old["resolved_started_calls"], 1);
                assert_eq!(old["started_without_record"], 0);
                assert_eq!(old["started_without_model_terminal"], 1);
            }
            fixture.config.reported_token_limit = Some(20);
            let server = (stage == "response").then(|| {
                LocalServer::new(
                    response(&fixture, OPENAI_COMPATIBLE_CHAT_PROTOCOL, "fixed\n", false),
                    false,
                )
            });
            if let Some(server) = &server {
                fixture.config.model_profiles[0].endpoint = server.endpoint.clone();
            }
            fixture
                .config
                .write_json(fixture.config.config_path())
                .unwrap();
            run(stage, repair_args(&fixture, ORIGINAL, CHILD));
            let events = EventLog::open(fixture.config.events_path())
                .unwrap()
                .read_all()
                .unwrap();
            let child: Vec<_> = events
                .iter()
                .filter(|e| e.loop_run_id.as_deref() == Some(CHILD.0))
                .collect();
            let claim = child
                .iter()
                .find(|e| e.event_type == "markdown_repair_claimed")
                .unwrap();
            assert_eq!(claim.payload["inherited_tokens"], 5);
            assert_eq!(claim.payload["limit"], 10);
            assert_eq!(claim.payload["parent_loop_run_id"], ORIGINAL.0);
            assert_eq!(claim.payload["parent_task_run_id"], ORIGINAL.1);
            if stage == "after_write" {
                use steerbox::execution_query::{
                    diagnose_failed_markdown, provider_markdown_summary, verify_markdown_artifact,
                    MarkdownArtifactStatus, MarkdownResultStatus,
                };
                assert_eq!(fixture.contents("README.md"), "fixed\n");
                let count = |kind: &str| child.iter().filter(|e| e.event_type == kind).count();
                for kind in [
                    "model_call_started",
                    "file_change_recorded",
                    "task_run_tool_call_consumed",
                ] {
                    assert_eq!(count(kind), 1, "{kind}");
                }
                let charge = child
                    .iter()
                    .find(|e| e.event_type == "task_run_tool_call_consumed")
                    .unwrap();
                assert_eq!(charge.payload["tool_id"], "edit_markdown");
                for kind in [
                    "tool_call_requested",
                    "model_action_verified",
                    "model_call_completed",
                    "model_call_failed",
                    VERIFICATION_TERMINAL,
                    "task_run_model_settled",
                    "attempt_finished",
                    "task_run_succeeded",
                    "task_run_failed",
                ] {
                    assert_eq!(count(kind), 0, "{kind}");
                }
                let totals = coverage(&fixture.config);
                assert_eq!(totals["started_without_record"], 1);
                assert_eq!(totals["started_without_model_terminal"], 1);
                let report = provider_markdown_summary(&fixture.config, CHILD.0, CHILD.1)
                    .unwrap()
                    .unwrap();
                assert_eq!(report.status, MarkdownResultStatus::Partial);
                assert!(report.verified_artifact.is_none());
                let artifact = verify_markdown_artifact(
                    &fixture.config,
                    CHILD.0,
                    CHILD.1,
                    &fixture.workspace,
                    "README.md",
                )
                .unwrap();
                assert_eq!(artifact.history_status, MarkdownResultStatus::Partial);
                assert_eq!(
                    artifact.artifact_status,
                    MarkdownArtifactStatus::InsufficientEvidence
                );
                assert!(!artifact.verified);
                // Make the parent bytes eligible again so drift cannot mask a released claim.
                fs::write(fixture.workspace.join("README.md"), BROKEN).unwrap();
                let parent = diagnose_failed_markdown(
                    &fixture.config,
                    ORIGINAL.0,
                    ORIGINAL.1,
                    &fixture.workspace,
                    "README.md",
                )
                .unwrap();
                assert_eq!(parent.repair_slot_occupied, Some(true));
            } else if stage == "complete" {
                assert_eq!(fixture.contents("README.md"), "fixed\n");
                assert!(!child.iter().any(|e| e.event_type == VERIFICATION_TERMINAL));
                assert!(
                    steerbox::execution_query::verify_markdown_artifact(
                        &fixture.config,
                        CHILD.0,
                        CHILD.1,
                        &fixture.workspace,
                        "README.md"
                    )
                    .unwrap()
                    .verified
                );
                fs::write(fixture.workspace.join("README.md"), BROKEN).unwrap();
            } else if let Some(server) = &server {
                assert_eq!(server.request_count(), 1);
                let started: Vec<_> = child
                    .iter()
                    .filter(|e| e.event_type == "model_call_started")
                    .collect();
                assert_eq!(started.len(), 1);
                assert_eq!(started[0].payload["reported_token_limit"], 10);
                let aggregate = coverage(&fixture.config);
                assert_eq!(aggregate["resolved_started_calls"], 2);
                assert_eq!(aggregate["started_without_record"], 1);
                assert_eq!(aggregate["started_without_model_terminal"], 1);
                let old = coverage(&legacy_history(&fixture).config);
                assert_eq!(old["resolved_started_calls"], 2);
                assert_eq!(old["started_without_record"], 1);
                assert_eq!(old["started_without_model_terminal"], 2);
                let tasks: Value = serde_json::from_str(
                    &crate::model_coverage_cli::report_json(&fixture.config, true).unwrap(),
                )
                .unwrap();
                assert_eq!(tasks[0]["task_run_id"], CHILD.1);
                assert_eq!(tasks[0]["coverage"]["started_without_record"], 1);
                assert_eq!(tasks[0]["coverage"]["started_without_model_terminal"], 1);
                assert_eq!(tasks[1]["task_run_id"], ORIGINAL.1);
                assert_eq!(tasks[1]["coverage"]["started_without_record"], 0);
                assert_eq!(tasks[1]["coverage"]["started_without_model_terminal"], 0);
                assert!(!child.iter().any(|e| matches!(
                    e.event_type.as_str(),
                    "model_call_completed"
                        | "model_call_failed"
                        | "model_call_draft_rejected"
                        | VERIFICATION_TERMINAL
                        | "model_action_started"
                        | "loop_completed"
                        | "loop_failed"
                )));
            } else {
                assert!(!child.iter().any(|e| matches!(
                    e.event_type.as_str(),
                    "model_call_started" | "loop_completed" | "loop_failed"
                )));
            }
            assert_eq!(fixture.contents("README.md"), BROKEN);
            let before = snapshot(fixture._directory.path());
            run(
                "replay",
                repair_args(&fixture, ORIGINAL, ("retry-loop", "retry-task")),
            );
            let after = snapshot(fixture._directory.path());
            if let Some(server) = server {
                assert_eq!(server.finish().len(), 1);
            }
            // Rejected execution still projects the previous process's durable events.
            let state = StateStore::load(fixture.config.state_path()).unwrap();
            assert_eq!(state, StateStore::rebuild(&events).unwrap());
            if stage == "after_write" {
                assert_repair_budget(&fixture, TaskRunStatus::Running, 1);
            } else if stage != "complete" {
                assert_repair_task(&fixture, TaskRunStatus::Running);
            }
            assert_eq!(
                state.loop_run(ORIGINAL.0).unwrap().status,
                LoopStatus::Failed
            );
            assert_eq!(
                state.loop_run(CHILD.0).unwrap().status,
                if stage != "complete" {
                    LoopStatus::Running
                } else {
                    LoopStatus::Completed
                }
            );
            assert_eq!(
                after.keys().collect::<Vec<_>>(),
                before.keys().collect::<Vec<_>>()
            );
            for (path, contents) in before {
                if stage != "complete" && path == fixture.config.state_path() {
                    continue;
                }
                assert!(after[&path] == contents, "{stage}: changed {path:?}");
            }
        }
    }

    #[test]
    fn repair_switches_explicit_relay_and_protocol_once() {
        for first in PROTOCOLS {
            for second in PROTOCOLS.into_iter().filter(|p| *p != first) {
                let mut fixture = prepare_fixture(first);
                fixture.config.reported_token_limit = Some(10);
                fixture.config.model_profiles[0].provider = "relay-first".into();
                let primary = LocalServer::new(response(&fixture, first, BROKEN, false), false);
                configure_http(&mut fixture, &primary.endpoint);
                assert_eq!(
                    run_http(&fixture, first).unwrap_err().to_string(),
                    EXECUTION_FAILED
                );
                assert_eq!(fixture.contents("README.md"), BROKEN);
                assert_verification_terminal(&fixture, ORIGINAL);

                let alternate =
                    LocalServer::new(response(&fixture, second, "fixed\n", false), false);
                let mut profile = fixture.config.model_profiles[0].clone();
                profile.model_id = "repair-model".into();
                profile.provider = "relay-second".into();
                profile.endpoint_protocol = second.into();
                profile.endpoint = alternate.endpoint.clone();
                fixture.config.model_profiles.push(profile);
                fixture.config.reported_token_limit = Some(20);
                fixture
                    .config
                    .write_json(fixture.config.config_path())
                    .unwrap();
                let mut args = repair_args(&fixture, ORIGINAL, CHILD);
                args[5] = "repair-model".into();
                assert_eq!(
                    run_http_args(args, second).unwrap(),
                    "decision=CompleteLoop loop_status=Completed scope=markdown"
                );
                assert_eq!(fixture.contents("README.md"), "fixed\n");
                assert!(
                    steerbox::execution_query::verify_markdown_artifact(
                        &fixture.config,
                        CHILD.0,
                        CHILD.1,
                        &fixture.workspace,
                        "README.md"
                    )
                    .unwrap()
                    .verified
                );
                let records = ModelCallStore::open(fixture.config.model_calls_path())
                    .unwrap()
                    .read_all()
                    .unwrap();
                assert_eq!(records.len(), 2);
                for (row, task, model, provider, status) in [
                    (
                        &records[0],
                        ORIGINAL.1,
                        LOCAL_MODEL_ID,
                        "relay-first",
                        "failed",
                    ),
                    (
                        &records[1],
                        CHILD.1,
                        "repair-model",
                        "relay-second",
                        "passed",
                    ),
                ] {
                    assert_eq!(row.task_run_id, task);
                    assert_eq!(row.model_id, model);
                    assert_eq!(row.provider_id, provider);
                    assert_eq!(row.verification_status, status);
                }
                let events = EventLog::open(fixture.config.events_path())
                    .unwrap()
                    .read_all()
                    .unwrap();
                let claim = events
                    .iter()
                    .find(|e| e.event_type == "markdown_repair_claimed")
                    .unwrap();
                assert_eq!(claim.payload["limit"], 10);
                assert_eq!(claim.payload["inherited_tokens"], 5);
                assert_repair_task(&fixture, TaskRunStatus::Succeeded);
                let requests = primary.finish();
                assert_request(&requests, first);
                assert!(user_payload(&requests[0].1, first)["context_package"]
                    .get("markdown_source")
                    .is_none());
                let requests = alternate.finish();
                assert_eq!(requests.len(), 1);
                assert_wire_request(&requests[0], second);
                assert_eq!(
                    user_payload(&requests[0].1, second)["context_package"]["markdown_source"],
                    json!({"path":"README.md", "content":BROKEN})
                );
            }
        }
    }

    fn assert_parent_rejected(fixture: &Fixture, events: Vec<EventEnvelope>) {
        let state = StateStore::rebuild(&events).unwrap();
        assert_eq!(
            state.loop_run(ORIGINAL.0).unwrap().status,
            LoopStatus::Failed
        );
        write_test_events(fixture, events);
        // The CLI always projects the journal, even on refusal. Start at that projection.
        state.persist(fixture.config.state_path()).unwrap();
        let before = snapshot(&fixture.config.data_root);
        assert_eq!(
            repair(fixture, ORIGINAL, CHILD, "fixed\n", 0)
                .unwrap_err()
                .to_string(),
            EXECUTION_FAILED
        );
        let report = steerbox::execution_query::diagnose_failed_markdown(
            &fixture.config,
            ORIGINAL.0,
            ORIGINAL.1,
            &fixture.workspace,
            "README.md",
        )
        .unwrap();
        assert_eq!(
            report.artifact_status,
            steerbox::execution_query::MarkdownArtifactStatus::LinksFailed
        );
        assert_eq!(report.repair_slot_occupied, Some(false));
        assert_eq!(report.remaining_reported_tokens, None);
        assert!(snapshot(&fixture.config.data_root) == before);
    }

    #[test]
    fn repair_rejects_denied_parent_write_before_claim_or_send() {
        let fixture = failed_run();
        change_parent_event(&fixture, "step-1:policy", |policy| {
            assert_eq!(policy.event_type, "policy_decision");
            assert_eq!(policy.aggregate_id, "edit_markdown");
            assert!(matches!(
                policy.payload["decision"].as_str(),
                Some("allow" | "require_human_approval")
            ));
            policy.payload["decision"] = json!("deny");
        });
        let events = EventLog::read_existing(fixture.config.events_path()).unwrap();
        let state = StateStore::rebuild(&events).unwrap();
        assert_eq!(
            state.task_run(ORIGINAL.1).unwrap().status,
            TaskRunStatus::Failed
        );
        state.persist(fixture.config.state_path()).unwrap();
        let before = snapshot(&fixture.config.data_root);
        assert_eq!(
            repair(&fixture, ORIGINAL, CHILD, "fixed\n", 0)
                .unwrap_err()
                .to_string(),
            EXECUTION_FAILED
        );
        assert!(snapshot(&fixture.config.data_root) == before);
    }

    #[test]
    fn repair_rejects_unfinished_task_after_loop_failure() {
        for last in ["loop_failed", "task_run_model_settled", "attempt_finished"] {
            let fixture = failed_run();
            let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
            let end = events.iter().position(|e| e.event_type == last).unwrap();
            events.truncate(end + 1);
            assert_parent_rejected(&fixture, events);
        }
    }

    #[test]
    fn repair_rejects_cancelled_or_foreign_parent_lifecycle() {
        let fixture = failed_run();
        let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
        let mut foreign = events.clone();
        // Filtering the entire lifecycle out must not grant legacy repair eligibility.
        for row in foreign
            .iter_mut()
            .filter(|e| e.aggregate_type == "task_run")
        {
            row.project_id = Some("other-project".into());
        }
        assert!(matches!(
            StateStore::rebuild(&foreign),
            Err(steerbox::state_store::StateStoreError::InvalidField { field, .. })
                if field == "project_id"
        ));

        let finish = events
            .iter_mut()
            .find(|e| e.event_type == "attempt_finished")
            .unwrap();
        finish.payload["status"] = json!("cancelled");
        let terminal = events.last_mut().unwrap();
        assert_eq!(terminal.event_type, "task_run_failed");
        terminal.event_type = "task_run_cancelled".into();
        terminal.event_id = "loop:task_run_cancelled".into();
        assert_parent_rejected(&fixture, events);
    }

    #[test]
    fn repair_rejects_verification_charge_masked_by_initial_count() {
        let fixture = failed_run();
        let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
        let start = events
            .iter_mut()
            .find(|e| e.event_type == "task_run_started")
            .unwrap();
        start.payload["budget"]["consecutive_verification_failures"] = json!(1);
        let charge = events
            .iter_mut()
            .find(|e| e.event_type == "task_run_verification_failure_consumed")
            .unwrap();
        charge.event_type = "task_run_heartbeat".into();
        let state = StateStore::rebuild(&events).unwrap();
        let task = state.task_run(ORIGINAL.1).unwrap();
        assert_eq!(task.budget.consecutive_verification_failures, 1);
        assert_parent_rejected(&fixture, events);
    }

    fn assert_misordered_charge_rejected(boundary: &str) {
        let fixture = failed_run();
        let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
        let charge = events
            .iter()
            .position(|e| e.event_type == "task_run_verification_failure_consumed")
            .unwrap();
        let other = events
            .iter()
            .position(|e| e.local_event_id() == boundary)
            .unwrap();
        events.swap(charge, other);
        for i in [charge, other] {
            events[i].sequence_no = Some(i as u64 + 1);
        }
        assert_parent_rejected(&fixture, events);
    }

    #[test]
    fn repair_rejects_verification_charge_before_recovery() {
        assert_misordered_charge_rejected("step-1:workspace_recovery_required");
    }

    #[test]
    fn repair_rejects_verification_charge_after_action_failure() {
        assert_misordered_charge_rejected("step-1:action_failed");
    }

    #[test]
    fn repair_rejects_unreconciled_parent_accounting() {
        let fixture = failed_run();
        let original = EventLog::read_existing(fixture.config.events_path()).unwrap();
        for kind in [
            "task_run_started",
            "attempt_started",
            "task_run_tool_call_consumed",
            "task_run_verification_failure_consumed",
            "task_run_model_settled",
            "attempt_finished",
        ] {
            let mut events = original.clone();
            let row = events.iter_mut().find(|e| e.event_type == kind).unwrap();
            match kind {
                "task_run_started" => row.payload["reported_token_limit"] = json!(11),
                "attempt_started" => row.payload["resolved_prompt_pack_id"] = json!("foreign"),
                "task_run_tool_call_consumed" => row.payload["tool_id"] = json!("foreign"),
                "task_run_verification_failure_consumed" => {
                    row.event_type = "task_run_heartbeat".into();
                }
                "task_run_model_settled" => {
                    // The same total is insufficient: the recorded split was 3 + 2.
                    row.payload["input_tokens"] = json!(2);
                    row.payload["output_tokens"] = json!(3);
                }
                "attempt_finished" => row.payload["verification_status"] = json!("passed"),
                _ => unreachable!(),
            }
            assert_parent_rejected(&fixture, events);
        }
    }

    #[test]
    fn repair_rejects_missing_settlement_or_blocked_ledger_on_closed_task() {
        let fixture = failed_run();
        let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
        let index = events
            .iter()
            .position(|e| e.event_type == "task_run_model_settled")
            .unwrap();
        let mut unsettled = events.clone();
        unsettled[index].event_type = "task_run_heartbeat".into();
        unsettled[index].payload = json!({});
        assert_parent_rejected(&fixture, unsettled);

        let mut blocked = events[index].clone();
        blocked.event_id = "loop:task_run_audit_blocked".into();
        blocked.event_type = "task_run_audit_blocked".into();
        blocked.payload = json!({});
        events.insert(index + 1, blocked);
        for event in &mut events[index + 1..] {
            *event.sequence_no.as_mut().unwrap() += 1;
        }
        assert_parent_rejected(&fixture, events);
    }

    fn assert_repair_task(fixture: &Fixture, status: TaskRunStatus) {
        let tools = if status == TaskRunStatus::Running {
            0
        } else {
            2
        };
        assert_repair_budget(fixture, status, tools);
    }

    fn assert_repair_budget(fixture: &Fixture, status: TaskRunStatus, tools: u32) {
        use steerbox::domain::{AttemptReason, AttemptStatus};

        let events = EventLog::read_existing(fixture.config.events_path()).unwrap();
        let state = StateStore::rebuild(&events).unwrap();
        assert_eq!(
            state,
            StateStore::load(fixture.config.state_path()).unwrap()
        );
        assert_eq!(state.task_runs().count(), 2);
        let parent = state.task_run(ORIGINAL.1).unwrap();
        assert_eq!(parent.status, TaskRunStatus::Failed);
        let task = state.task_run(CHILD.1).expect("missing repair TaskRun");
        assert_eq!(task.status, status);
        let [attempt] = task.attempts.as_slice() else {
            panic!("repair must have one independent attempt");
        };
        assert_eq!(attempt.reason, AttemptReason::Initial);
        assert_eq!(attempt.parent_attempt_id, None);
        assert_ne!(attempt.attempt_id, parent.attempts[0].attempt_id);
        assert_eq!(task.current_attempt_id.as_ref(), Some(&attempt.attempt_id));

        let child: Vec<_> = events
            .iter()
            .filter(|e| e.loop_run_id.as_deref() == Some(CHILD.0))
            .collect();
        let rows = |kind: &str| {
            child
                .iter()
                .copied()
                .filter(|e| e.event_type == kind)
                .collect::<Vec<_>>()
        };
        let store = ModelCallStore::open(fixture.config.model_calls_path()).unwrap();
        let calls = store.read_all().unwrap();
        let closed = status != TaskRunStatus::Running;
        let failed = status == TaskRunStatus::Failed;
        assert!(store.read_failures().unwrap().is_empty());
        assert_eq!(calls.len(), 1 + usize::from(closed));
        let call = &calls[0];
        assert_eq!(call.task_run_id, ORIGINAL.1);
        let original = parent.reported_token_budget().unwrap();
        assert_eq!(original.limit(), 10);
        assert_eq!(original.known_total_tokens(), 5);
        assert_eq!(original.blocked(), None);
        let limit = original
            .limit()
            .min(fixture.config.reported_token_limit.unwrap());
        let mut tokens = ReportedTokenBudget::new(limit);
        tokens
            .settle(&call.model_call_id, call.input_tokens, call.output_tokens)
            .unwrap();
        assert_eq!(original.records(), tokens.records());
        let mut budget = LoopBudget::new(1, 2, 1, 1, 0, 1, 1, 1);
        assert_eq!(child[0].event_type, "task_run_started");
        assert_eq!(child[0].attempt_id, None);
        assert_eq!(child[0].payload["budget"], json!(budget));
        assert_eq!(child[0].payload["reported_token_limit"], limit);
        assert_eq!(
            child[0].payload["repair"],
            json!({"parent_loop_run_id": ORIGINAL.0, "parent_task_run_id": ORIGINAL.1,
                "usage": tokens.records()[0]})
        );
        assert_eq!(child[1].event_type, "attempt_started");
        assert_eq!(child[2].event_type, "loop_started");
        if child.len() > 3 {
            assert_eq!(rows("markdown_repair_claimed"), [child[3]]);
            assert_eq!(child[3].aggregate_type, "loop_run");
            assert_eq!(child[3].attempt_id.as_ref(), Some(&attempt.attempt_id));
            assert_eq!(
                child[3].payload,
                json!({"parent_loop_run_id": ORIGINAL.0, "parent_task_run_id": ORIGINAL.1,
                    "inherited_tokens": 5, "limit": limit})
            );
        }

        let starts = rows("model_call_started");
        let charges = rows("task_run_model_step_consumed");
        assert_eq!(charges.len(), starts.len());
        if let Some(start) = starts.first() {
            assert_eq!(starts.len(), 1);
            assert!(charges[0].sequence_no < start.sequence_no);
            assert_eq!(
                charges[0].payload["model_call_id"],
                start.payload["model_call_id"]
            );
            assert_eq!(start.payload["reported_token_limit"], limit);
        }
        budget.attempts_used = 1;
        budget.steps_used = starts.len() as u32;
        budget.model_calls_used = budget.steps_used;
        budget.tool_calls_used = tools;
        budget.consecutive_verification_failures = u32::from(failed);
        assert_eq!(task.budget, budget);
        assert_eq!(
            rows("task_run_tool_call_consumed").len(),
            budget.tool_calls_used as usize
        );
        assert_eq!(
            rows("task_run_verification_failure_consumed").len(),
            usize::from(failed)
        );
        let settlements = rows("task_run_model_settled");
        let finishes = rows("attempt_finished");
        assert_eq!(settlements.len(), usize::from(closed));
        assert_eq!(finishes.len(), usize::from(closed));
        if closed {
            let call = &calls[1];
            assert_eq!(call.task_run_id, CHILD.1);
            assert_eq!(call.model_call_id, starts[0].payload["model_call_id"]);
            assert_eq!(
                attempt.route_decision_id.as_ref(),
                Some(&call.route_decision_id)
            );
            assert_eq!(
                attempt.resolved_prompt_pack_id.as_ref(),
                Some(&call.resolved_prompt_pack_id)
            );
            tokens
                .settle(&call.model_call_id, call.input_tokens, call.output_tokens)
                .unwrap();
            assert_eq!(tokens.known_total_tokens(), 10);
            assert_eq!(settlements[0].payload, json!(tokens.records()[1]));
            assert_eq!(
                settlements[0].attempt_id.as_ref(),
                Some(&attempt.attempt_id)
            );
            let end = if failed {
                "loop_failed"
            } else {
                "loop_completed"
            };
            assert!(starts[0].sequence_no < rows(end)[0].sequence_no);
            assert!(rows(end)[0].sequence_no < settlements[0].sequence_no);
            assert!(settlements[0].sequence_no < finishes[0].sequence_no);
            let (terminal, verification, model) = if failed {
                assert_eq!(attempt.status, AttemptStatus::Failed);
                ("task_run_failed", "failed", VERIFICATION_TERMINAL)
            } else {
                assert_eq!(attempt.status, AttemptStatus::Succeeded);
                ("task_run_succeeded", "passed", "model_call_completed")
            };
            assert_eq!(attempt.verification_status, verification);
            assert_eq!(task.verification_status, verification);
            assert_eq!(call.verification_status, verification);
            assert!(attempt.evidence_refs.contains(&rows(model)[0].event_id));
            assert_eq!(child[child.len() - 2], finishes[0]);
            assert_eq!(child.last().unwrap().event_type, terminal);
        } else {
            assert_eq!(attempt.status, AttemptStatus::Running);
        }
        assert_eq!(task.reported_token_budget(), Some(&tokens));
    }

    #[test]
    fn repair_completes_with_cumulative_usage() {
        let fixture = failed_run();
        assert_eq!(
            repair(&fixture, ORIGINAL, CHILD, "fixed\n", 1).unwrap(),
            "decision=CompleteLoop loop_status=Completed scope=markdown"
        );
        assert_eq!(fixture.contents("README.md"), "fixed\n");
        assert_repair_task(&fixture, TaskRunStatus::Succeeded);
        let report = steerbox::execution_query::verify_markdown_artifact(
            &fixture.config,
            CHILD.0,
            CHILD.1,
            &fixture.workspace,
            "README.md",
        )
        .unwrap();
        assert!(report.verified);
        let parent = steerbox::execution_query::provider_markdown_summary(
            &fixture.config,
            ORIGINAL.0,
            ORIGINAL.1,
        )
        .unwrap()
        .unwrap();
        assert_eq!(parent.loop_status, LoopStatus::Failed);
        assert_eq!(parent.failure.unwrap().missing_local_links, 1);
    }

    #[test]
    fn repair_requires_reconciled_parent_and_child_history_for_delivery() {
        use steerbox::execution_query::{
            provider_markdown_summary, verify_markdown_artifact, MarkdownArtifactStatus,
            MarkdownResultStatus,
        };

        let fixture = failed_run();
        repair(&fixture, ORIGINAL, CHILD, "fixed\n", 1).unwrap();
        let original = EventLog::read_existing(fixture.config.events_path()).unwrap();
        let summary = || {
            provider_markdown_summary(&fixture.config, CHILD.0, CHILD.1)
                .unwrap()
                .unwrap()
        };
        let verify = || {
            verify_markdown_artifact(
                &fixture.config,
                CHILD.0,
                CHILD.1,
                &fixture.workspace,
                "README.md",
            )
            .unwrap()
        };
        assert_eq!(summary().status, MarkdownResultStatus::Success);
        assert!(verify().verified);
        let check = |case: &str, events: Vec<EventEnvelope>, status| {
            let state = StateStore::rebuild(&events).unwrap();
            assert_eq!(
                state.loop_run(CHILD.0).unwrap().status,
                LoopStatus::Completed
            );
            let task = state.task_run(CHILD.1).unwrap();
            assert_eq!(task.status, status, "{case}");
            let tokens = task.reported_token_budget().unwrap();
            assert_eq!(tokens.known_total_tokens(), 10, "{case}");
            write_test_events(&fixture, events);
            let report = summary();
            assert_eq!(report.status, MarkdownResultStatus::Partial, "{case}");
            assert!(report.verified_artifact.is_none(), "{case}");
            let artifact = verify();
            assert!(!artifact.verified, "{case}");
            assert_eq!(
                artifact.history_status,
                MarkdownResultStatus::Partial,
                "{case}"
            );
            assert_eq!(
                artifact.artifact_status,
                MarkdownArtifactStatus::InsufficientEvidence,
                "{case}"
            );
        };
        let index = |run: &str, kind: &str| {
            original
                .iter()
                .position(|e| e.loop_run_id.as_deref() == Some(run) && e.event_type == kind)
                .unwrap()
        };
        let mut events = original.clone();
        events[index(CHILD.0, "step_completed")].event_type = "step_failed".into();
        let state = StateStore::rebuild(&events).unwrap();
        assert_eq!(
            state.step(CHILD.0, "step-1").unwrap().status,
            steerbox::domain::LoopStepStatus::Failed
        );
        check("failed child step", events, TaskRunStatus::Succeeded);

        // Keep both calls at five tokens: totals alone cannot certify either split.
        for (case, run, kind) in [
            ("child settlement", CHILD.0, "task_run_model_settled"),
            ("inherited usage", CHILD.0, "task_run_started"),
            ("parent settlement", ORIGINAL.0, "task_run_model_settled"),
        ] {
            let mut events = original.clone();
            let payload = &mut events[index(run, kind)].payload;
            let usage = if kind == "task_run_started" {
                &mut payload["repair"]["usage"]
            } else {
                payload
            };
            assert_eq!(usage["input_tokens"], 3);
            assert_eq!(usage["output_tokens"], 2);
            usage["input_tokens"] = json!(2);
            usage["output_tokens"] = json!(3);
            check(case, events, TaskRunStatus::Succeeded);
        }
        for (field, value) in [
            ("parent_task_run_id", json!("other-task")),
            ("inherited_tokens", json!(4)),
            ("limit", json!(11)),
        ] {
            let mut events = original.clone();
            events[index(CHILD.0, "markdown_repair_claimed")].payload[field] = value;
            check(field, events, TaskRunStatus::Succeeded);
        }
        for kind in ["task_run_model_settled", "attempt_finished"] {
            let end = index(CHILD.0, kind);
            check(kind, original[..=end].to_vec(), TaskRunStatus::Running);
        }
    }

    #[test]
    fn legacy_repair_requires_matching_claim_and_parent_history() {
        use steerbox::execution_query::{
            provider_markdown_summary, verify_markdown_artifact, MarkdownArtifactStatus,
            MarkdownResultStatus,
        };

        let fixture = failed_run();
        repair(&fixture, ORIGINAL, CHILD, "fixed\n", 1).unwrap();
        let mut legacy = EventLog::read_existing(fixture.config.events_path()).unwrap();
        // Keep the original sequence numbers referenced by tool and verification evidence.
        legacy.retain(|e| {
            e.loop_run_id.as_deref() != Some(CHILD.0) || e.aggregate_type != "task_run"
        });
        let mut accepted = Vec::new();
        for case in ["intact", "no parent", "wrong task", "wrong usage"] {
            let mut events = legacy.clone();
            if case == "no parent" {
                events.retain(|e| e.loop_run_id.as_deref() != Some(ORIGINAL.0));
            }
            let claim = events
                .iter_mut()
                .find(|e| e.event_type == "markdown_repair_claimed")
                .unwrap();
            assert_eq!(claim.payload["parent_task_run_id"], ORIGINAL.1);
            if case == "wrong task" {
                claim.payload["parent_task_run_id"] = json!("other-task");
            } else if case == "wrong usage" {
                assert_eq!(claim.payload["inherited_tokens"], 5);
                claim.payload["inherited_tokens"] = json!(4);
            }
            let state = StateStore::rebuild(&events).unwrap();
            assert!(state.task_run(CHILD.1).is_none());
            assert_eq!(state.loop_run(ORIGINAL.0).is_some(), case != "no parent");
            assert_eq!(
                state.loop_run(CHILD.0).unwrap().status,
                LoopStatus::Completed
            );
            write_test_events(&fixture, events);
            let report = provider_markdown_summary(&fixture.config, CHILD.0, CHILD.1)
                .unwrap()
                .unwrap();
            let artifact = verify_markdown_artifact(
                &fixture.config,
                CHILD.0,
                CHILD.1,
                &fixture.workspace,
                "README.md",
            )
            .unwrap();
            if case == "intact" {
                assert_eq!(report.status, MarkdownResultStatus::Success);
                assert!(report.verified_artifact.is_some());
                assert!(artifact.verified);
            } else if report.status != MarkdownResultStatus::Partial
                || report.verified_artifact.is_some()
                || artifact.verified
                || artifact.history_status != MarkdownResultStatus::Partial
                || artifact.artifact_status != MarkdownArtifactStatus::InsufficientEvidence
            {
                accepted.push((case, report.status, artifact.verified));
            }
        }
        assert!(
            accepted.is_empty(),
            "legacy repair mismatches: {accepted:?}"
        );
    }

    #[test]
    fn failed_repair_rejects_chaining_and_new_child_replay() {
        let fixture = failed_run();
        let broken_again = "[still broken](absent.md)\n";
        assert_eq!(
            repair(&fixture, ORIGINAL, CHILD, broken_again, 1)
                .unwrap_err()
                .to_string(),
            EXECUTION_FAILED
        );
        assert_eq!(fixture.contents("README.md"), broken_again);
        assert_verification_terminal(&fixture, CHILD);
        assert_repair_task(&fixture, TaskRunStatus::Failed);
        let next = ("next-loop", "next-task");
        assert!(repair(&fixture, CHILD, next, "fixed\n", 0).is_err());

        // Restore the original failed bytes so stale source cannot explain rejection.
        fs::write(fixture.workspace.join("README.md"), BROKEN).unwrap();
        let replay = ("replay-loop", "replay-task");
        assert!(repair(&fixture, ORIGINAL, replay, "fixed\n", 0).is_err());
    }

    #[test]
    fn repair_inherits_usage_under_a_tighter_current_limit() {
        let mut fixture = failed_run();
        fixture.config.reported_token_limit = Some(7);
        fixture
            .config
            .write_json(fixture.config.config_path())
            .unwrap();
        // Five tokens were spent before dispatch. The final charge can exceed seven.
        repair(&fixture, ORIGINAL, CHILD, "fixed\n", 1).unwrap();
        assert_repair_task(&fixture, TaskRunStatus::Succeeded);
    }

    #[test]
    fn current_limit_already_spent_blocks_repair_before_send() {
        let mut fixture = failed_run();
        fixture.config.reported_token_limit = Some(5);
        fixture
            .config
            .write_json(fixture.config.config_path())
            .unwrap();
        assert!(repair(&fixture, ORIGINAL, CHILD, "fixed\n", 0).is_err());
    }

    #[test]
    fn repair_rejects_wrong_parent_and_reused_child_identity_before_send() {
        let fixture = failed_run();
        for (parent, child) in [
            (("other-loop", ORIGINAL.1), CHILD),
            ((ORIGINAL.0, "other-task"), CHILD),
            (ORIGINAL, (ORIGINAL.0, CHILD.1)),
            (ORIGINAL, (CHILD.0, ORIGINAL.1)),
            (ORIGINAL, ORIGINAL),
        ] {
            assert!(
                repair(&fixture, parent, child, "fixed\n", 0).is_err(),
                "parent={parent:?} child={child:?}"
            );
        }
        repair(&fixture, ORIGINAL, CHILD, "fixed\n", 1).unwrap();
    }

    #[test]
    fn repair_rejects_wrong_owner_and_stale_authorization_before_send() {
        let fixture = failed_run();
        for (project, goal, source) in [
            ("other-project", "goal", BROKEN),
            ("project", "other-goal", BROKEN),
            ("project", "goal", "before\n"),
        ] {
            let mut args = fixture.args();
            args[1] = project.into();
            args[2] = goal.into();
            args[3] = CHILD.0.into();
            args[4] = CHILD.1.into();
            args.extend([
                "--repair-loop".into(),
                ORIGINAL.0.into(),
                "--repair-task".into(),
                ORIGINAL.1.into(),
                "--authorize-repair".into(),
                "once".into(),
                "--authorize-source-sha256".into(),
                source_sha256(source.as_bytes()),
            ]);
            let mut transport = SyntheticTransport::new(&fixture.workspace, "fixed\n");
            transport.action["action"]["parameters"]["expected"] = json!(BROKEN);
            let sends = transport.sends.clone();
            let result = run_with(args.into_iter(), |prepared, _, events, calls| {
                execute(prepared, events, calls, transport, false)
            });
            assert!(result.is_err());
            assert_eq!(sends.get(), 0);
            assert_eq!(fixture.contents("README.md"), BROKEN);
        }
        repair(&fixture, ORIGINAL, CHILD, "fixed\n", 1).unwrap();
    }

    #[test]
    fn repair_rejects_drift_even_with_fresh_source_digest_before_send() {
        let fixture = failed_run();
        let path = fixture.workspace.join("README.md");
        fs::write(&path, "manual edit\n[broken](missing.md)\n").unwrap();
        assert!(repair(&fixture, ORIGINAL, CHILD, "fixed\n", 0).is_err());
        fs::write(path, BROKEN).unwrap();
        repair(&fixture, ORIGINAL, CHILD, "fixed\n", 1).unwrap();
    }

    #[test]
    fn repair_audit_and_close_failure_preserve_claim_and_both_errors() {
        struct BlockLog(PathBuf);
        impl ProgressSink for BlockLog {
            fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
                if event.subject == ProgressSubject::Loop && event.status == ProgressStatus::Started
                {
                    fs::rename(&self.0, self.0.with_extension("saved"))?;
                    fs::create_dir(&self.0)?;
                }
                Ok(())
            }
        }

        let fixture = failed_run();
        let path = fixture.config.events_path();
        let mut args = fixture.args();
        args[3] = CHILD.0.into();
        args[4] = CHILD.1.into();
        args.extend([
            "--repair-loop".into(),
            ORIGINAL.0.into(),
            "--repair-task".into(),
            ORIGINAL.1.into(),
            "--authorize-repair".into(),
            "once".into(),
            "--authorize-source-sha256".into(),
            source_sha256(BROKEN.as_bytes()),
        ]);
        let transport = SyntheticTransport::new(&fixture.workspace, "fixed\n");
        let sends = transport.sends.clone();
        let result = run_with(args.into_iter(), |prepared, _, events, calls| {
            let error = prepared
                .run_with_transport(transport, events, calls, BlockLog(path.clone()))
                .unwrap_err();
            assert!(
                matches!(&error, ProviderRunError::MarkdownRunAndCloseFailed {
                original_error, close_error
            } if matches!(**original_error, ProviderRunError::Controller(LoopControllerError::EventLog(_)))
                && matches!(**close_error, LoopControllerError::EventLog(_)))
            );
            fs::remove_dir(&path).unwrap();
            fs::rename(path.with_extension("saved"), &path).unwrap();
            Err(error)
        });
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("close_failed=true"));
        assert_eq!(sends.get(), 0);
        assert_eq!(fixture.contents("README.md"), BROKEN);
        let history = EventLog::open(&path).unwrap().read_all().unwrap();
        let child_events: Vec<_> = history
            .iter()
            .filter(|event| event.loop_run_id.as_deref() == Some(CHILD.0))
            .map(|event| event.event_type.as_str())
            .collect();
        assert_eq!(
            child_events,
            ["task_run_started", "attempt_started", "loop_started"]
        );
        assert_repair_task(&fixture, TaskRunStatus::Running);
        let before = snapshot(path.parent().unwrap());
        let report = steerbox::execution_query::diagnose_failed_markdown(
            &fixture.config,
            ORIGINAL.0,
            ORIGINAL.1,
            &fixture.workspace,
            "README.md",
        )
        .unwrap();
        assert_eq!(report.repair_slot_occupied, Some(true));
        assert_eq!(report.remaining_reported_tokens, None);
        assert_eq!(snapshot(path.parent().unwrap()), before);
        assert!(repair(&fixture, ORIGINAL, ("again", "again-task"), "fixed\n", 0).is_err());
        assert_eq!(snapshot(path.parent().unwrap()), before);
    }

    #[test]
    fn repair_rejects_identical_workspace_copy_before_send() {
        let mut fixture = failed_run();
        let original = fixture.workspace.clone();
        let copy = fixture._directory.path().join("workspace-copy");
        fs::create_dir(&copy).unwrap();
        fs::copy(original.join("README.md"), copy.join("README.md")).unwrap();
        fixture.workspace = copy;
        assert_eq!(fixture.contents("README.md"), BROKEN);
        assert!(repair(&fixture, ORIGINAL, CHILD, "fixed\n", 0).is_err());
        fixture.workspace = original;
        assert_eq!(fixture.contents("README.md"), BROKEN);
        repair(&fixture, ORIGINAL, CHILD, "fixed\n", 1).unwrap();
    }
}
