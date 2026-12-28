pub(crate) mod feedback;
pub(crate) mod proposal;
mod refusal;

use crate::CliCredentialResolver;
use std::{
    error::Error,
    path::{Component, PathBuf},
};
use steerbox::event_log::EventLog;
use steerbox::model_call_store::ModelCallStore;
use steerbox::provider_runner::{
    BoundedReadOnlyProviderRun, BoundedReadOnlyProviderRunOutcome, BoundedReadOnlyRunConfig,
    ForegroundProviderRun, ProviderRunError, ProviderRunRequest,
};
use steerbox::runtime_config::RuntimeConfig;
use steerbox::stream_reporter::StreamReporter;

const INVALID: &str = "invalid provider-readonly arguments";

struct Arguments {
    config_path: String,
    request: ProviderRunRequest,
    run: BoundedReadOnlyRunConfig,
    share_with_provider: Option<String>,
    sha256: Vec<String>,
    credentials: CliCredentialResolver,
}

impl Arguments {
    fn prepare(
        self,
        config: &RuntimeConfig,
    ) -> Result<BoundedReadOnlyProviderRun, ProviderRunError> {
        match self.share_with_provider {
            Some(provider) => ForegroundProviderRun::prepare_source_readonly(
                config,
                self.request,
                self.run,
                &provider,
                self.sha256,
            ),
            None => ForegroundProviderRun::prepare_readonly(config, self.request, self.run),
        }
    }
}

fn parse(args: impl Iterator<Item = String>) -> Result<Arguments, &'static str> {
    parse_scope(args, None)
}

fn parse_scope(
    mut args: impl Iterator<Item = String>,
    mut proposal: Option<&mut proposal::Options>,
) -> Result<Arguments, &'static str> {
    let config_path = args.next().ok_or(INVALID)?;
    let request = ProviderRunRequest {
        project_id: args.next().ok_or(INVALID)?,
        goal_id: args.next().ok_or(INVALID)?,
        loop_run_id: args.next().ok_or(INVALID)?,
        task_run_id: args.next().ok_or(INVALID)?,
        model_id: args.next().ok_or(INVALID)?,
        objective: args.next().ok_or(INVALID)?,
        observation: args.next().ok_or(INVALID)?,
    };
    let mut workspace = None;
    let mut iterations = None;
    let mut paths = Vec::new();
    let mut share_with_provider = None;
    let mut sha256 = Vec::new();
    let mut credentials = None;
    while let Some(flag) = args.next() {
        let value = args.next().ok_or(INVALID)?;
        match flag.as_str() {
            "--workspace" if workspace.is_none() => {
                let path = PathBuf::from(value);
                if !path.is_absolute() {
                    return Err(INVALID);
                }
                workspace = Some(path);
            }
            "--max-iterations" if iterations.is_none() => {
                if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
                    return Err(INVALID);
                }
                let count = value.parse::<u32>().map_err(|_| INVALID)?;
                if !(1..=16).contains(&count) {
                    return Err(INVALID);
                }
                iterations = Some(count);
            }
            "--share-source-with" if share_with_provider.is_none() => {
                if value.trim().is_empty() || value.starts_with("--") {
                    return Err(INVALID);
                }
                share_with_provider = Some(value);
            }
            "--path" | "--source" if paths.len() < 256 => {
                let source = flag == "--source";
                let relative = PathBuf::from(&value);
                let normalized: PathBuf = relative.components().collect();
                if value.is_empty()
                    || value.starts_with("--")
                    || !(source || value.ends_with(".md") || value.ends_with(".markdown"))
                    || !relative
                        .components()
                        .all(|part| matches!(part, Component::Normal(_)))
                    || normalized.as_os_str() != relative.as_os_str()
                    || paths.contains(&value)
                {
                    return Err(INVALID);
                }
                if source {
                    let digest = args.next().ok_or(INVALID)?;
                    let hex = digest.strip_prefix("sha256:").ok_or(INVALID)?;
                    if hex.len() != 64
                        || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                    {
                        return Err(INVALID);
                    }
                    sha256.push(digest);
                }
                paths.push(value);
            }
            "--credential-source" if credentials.is_none() && value == "env" => {
                credentials = Some(CliCredentialResolver::Environment);
            }
            "--proposal-dir"
            | "--authorize-proposal"
            | "--after-verification"
            | "--require-verification-history"
            | "--check-credential"
            | "--retain-task"
            | "--continue-task" => {
                proposal.as_deref_mut().ok_or(INVALID)?.set(&flag, value)?;
            }
            _ => return Err(INVALID),
        }
    }
    if paths.is_empty()
        || match share_with_provider {
            Some(_) => sha256.len() != paths.len(),
            None => !sha256.is_empty(),
        }
    {
        return Err(INVALID);
    }
    Ok(Arguments {
        config_path,
        request,
        run: BoundedReadOnlyRunConfig {
            workspace: workspace.ok_or(INVALID)?,
            allowed_paths: paths,
            max_iterations: iterations.ok_or(INVALID)?,
        },
        share_with_provider,
        sha256,
        credentials: credentials.unwrap_or(CliCredentialResolver::Unconfigured),
    })
}

/// Offline preparation only: no credential lookup, transport, store open or run.
pub fn preflight(args: impl Iterator<Item = String>) -> Result<String, Box<dyn Error>> {
    let args = parse(args)?;
    let scope = if args.share_with_provider.is_some() {
        "source-readonly"
    } else {
        "readonly"
    };
    let config = RuntimeConfig::load(&args.config_path)?;
    let prepared = args.prepare(&config)?;
    prepared.validate_runtime_paths(
        &config.events_path(),
        &config.model_calls_path(),
        Some(&config.state_path()),
    )?;
    Ok(format!("preflight=passed scope={scope} credentials=not_checked transport=not_checked history=not_checked"))
}

pub fn run(args: impl Iterator<Item = String>) -> Result<String, Box<dyn Error>> {
    let args = parse(args)?;
    if args.share_with_provider.is_some() {
        return Err("source inspection is available only in preflight-readonly".into());
    }
    execute_prepared(args, |prepared, credentials, events, calls, paths| {
        let progress = crate::provider_cli::ProviderProgress::observation_checked(
            StreamReporter::stdout(),
            std::io::stderr(),
            &events,
            move || paths.revalidate(),
        );
        prepared.run_with_resolver(credentials, events, calls, progress)
    })
}

fn execute_prepared(
    args: Arguments,
    execute: impl FnOnce(
        BoundedReadOnlyProviderRun,
        CliCredentialResolver,
        EventLog,
        ModelCallStore,
        std::rc::Rc<steerbox::provider_runner::ReadOnlyRuntimePathCheck>,
    ) -> Result<BoundedReadOnlyProviderRunOutcome, ProviderRunError>,
) -> Result<String, Box<dyn Error>> {
    let config = RuntimeConfig::load(&args.config_path)?;
    let credentials = args.credentials.clone();
    let identity = refusal::Identity::new(&args.request, args.run.max_iterations);
    let prepared = args.prepare(&config)?;
    let paths = std::rc::Rc::new(prepared.validate_runtime_paths(
        &config.events_path(),
        &config.model_calls_path(),
        Some(&config.state_path()),
    )?);
    let mut events = EventLog::open(config.events_path())?;
    let _writer = events.try_run_writer()?;
    let calls = ModelCallStore::open(config.model_calls_path())?;
    let prior = events.read_all().ok().map(|history| history.len());
    let result = execute(prepared, credentials, events, calls, paths.clone());
    let outcome =
        crate::provider_cli::finish_with_projection(&config, result, || paths.revalidate())
            .map_err(|error| identity.annotate(error, &config, prior))?;
    Ok(format!(
        "decision={:?} stop_reason={:?} iterations={} loop_status={:?}",
        outcome.outcome.decision,
        outcome.outcome.stop_reason,
        outcome.outcome.iterations,
        outcome.loop_status
    ))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::provider_cli::ExecutionAndProjectionFailed;
    use serde_json::{json, Value};
    use std::{cell::RefCell, collections::VecDeque, fs, time::Duration};
    use steerbox::anthropic_adapter::{
        AnthropicHeaders, AnthropicTransport, AnthropicTransportError,
    };
    use steerbox::domain::{AttemptStatus, LoopStatus, TaskRunStatus};
    use steerbox::execution_query::ExecutionQuery;
    use steerbox::http_transport::CredentialResolver;
    use steerbox::provider_adapter::{ProviderTransport, TransportError, TransportResponse};
    use steerbox::state_store::StateStore;

    fn run_with(
        args: impl Iterator<Item = String>,
        execute: impl FnOnce(
            BoundedReadOnlyProviderRun,
            CliCredentialResolver,
            EventLog,
            ModelCallStore,
        ) -> Result<BoundedReadOnlyProviderRunOutcome, ProviderRunError>,
    ) -> Result<String, Box<dyn Error>> {
        execute_prepared(parse(args)?, |prepared, credentials, events, calls, _| {
            execute(prepared, credentials, events, calls)
        })
    }

    struct Fixture {
        _directory: tempfile::TempDir,
        config: RuntimeConfig,
        workspace: PathBuf,
    }

    impl Fixture {
        fn new(provider: &str) -> Self {
            fs::create_dir_all("/temp/steerbox").unwrap();
            let directory = tempfile::Builder::new()
                .prefix("readonly-cli-unit-")
                .tempdir_in("/temp/steerbox")
                .unwrap();
            let workspace = directory.path().join("workspace");
            fs::create_dir(&workspace).unwrap();
            fs::write(workspace.join("README.md"), "# Fixture\n").unwrap();
            let config = RuntimeConfig::from_json_str(&json!({
                "schema_version":1,"project_ref":directory.path().file_name().unwrap().to_str().unwrap(),"data_root":directory.path(),
                "model_profiles":[{"model_id":"fixture-model","provider":provider,"endpoint":"https://fixture.example.test/v1","auth_ref":"secret-ref:synthetic-cli","capabilities":["text"]}]
            }).to_string()).unwrap();
            config.write_json(config.config_path()).unwrap();
            fs::create_dir(config.events_path().parent().unwrap()).unwrap();
            Self {
                _directory: directory,
                config,
                workspace,
            }
        }

        fn base_args(&self) -> Vec<String> {
            vec![
                self.config.config_path().display().to_string(),
                "project".into(),
                "goal".into(),
                "loop".into(),
                "task".into(),
                "fixture-model".into(),
                "Inspect".into(),
                "Observe".into(),
                "--workspace".into(),
                self.workspace.display().to_string(),
                "--max-iterations".into(),
                "2".into(),
            ]
        }

        fn args(&self) -> std::vec::IntoIter<String> {
            let mut args = self.base_args();
            args.extend(["--path".into(), "README.md".into()]);
            args.into_iter()
        }
    }

    struct SyntheticTransport {
        responses: RefCell<VecDeque<Value>>,
    }

    impl SyntheticTransport {
        fn new(decision: &str) -> Self {
            Self {
                responses: RefCell::new(VecDeque::from([
                    json!({"decision":decision,"summary":"Synthetic bounded CLI result"}),
                ])),
            }
        }

        fn action(workspace: &std::path::Path) -> Self {
            Self {
                responses: RefCell::new(VecDeque::from([
                    json!({"decision":"continue_observation","summary":"Inspect and verify","action":{
                        "schema_version":1,"action_id":"inspect-1","tool_id":"git_status","parameters":{"scope":"workspace"},
                        "path_scope":{"root":workspace,"allowed_paths":["README.md"]},
                        "verification":{"verifier_tool_id":"markdown_link_check","parameters":{"path":"README.md"}}
                    }}),
                    json!({"decision":"complete_loop","summary":"Synthetic completed inspection"}),
                ])),
            }
        }

        fn response(&self, anthropic: bool, body: &str) -> TransportResponse {
            if body.contains("source_files") {
                assert!(!body.contains("UNSELECTED_BODY"));
                assert_eq!(
                    body.matches("SELECTED_BODY").count(),
                    usize::from(self.responses.borrow().len() == 1)
                );
            }
            let content = self
                .responses
                .borrow_mut()
                .pop_front()
                .expect("bounded synthetic response")
                .to_string();
            let wire: Value = if anthropic {
                json!({"id":"synthetic-response","type":"message","role":"assistant","model":"fixture-model","content":[{"type":"text","text":content}],"stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":2}})
            } else {
                json!({"id":"synthetic-response","model":"fixture-model","choices":[{"message":{"content":content},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}})
            };
            TransportResponse::body(200, wire.to_string())
        }
    }

    impl ProviderTransport for SyntheticTransport {
        fn send(
            &self,
            _: &str,
            _: Option<&str>,
            body: &str,
            _: Duration,
            streaming: bool,
        ) -> Result<TransportResponse, TransportError> {
            assert!(!streaming);
            Ok(self.response(false, body))
        }
    }

    impl AnthropicTransport for SyntheticTransport {
        fn send(
            &self,
            _: &str,
            _: &AnthropicHeaders,
            body: &str,
            _: Duration,
            streaming: bool,
        ) -> Result<TransportResponse, AnthropicTransportError> {
            assert!(!streaming);
            Ok(self.response(true, body))
        }
    }

    const MAIN_SHA: &str =
        "sha256:536e506bb90914c243a12b397b9a998f85ae2cbd9ba02dfd03a9e155ca5ca0f4";

    #[test]
    fn source_cli_preserves_pairs_and_requires_exclusive_explicit_sharing() {
        let fixture = Fixture::new("fixture");
        let args = |flags: &[&str]| {
            let mut args = fixture.base_args();
            args.extend(flags.iter().copied().map(str::to_owned));
            parse(args.into_iter())
        };
        let other = format!("sha256:{}", "a".repeat(64));
        let parsed = args(&[
            "--source",
            "src/main.rs",
            MAIN_SHA,
            "--share-source-with",
            "fixture",
            "--source",
            "src/lib.rs",
            &other,
        ])
        .unwrap();
        assert_eq!(parsed.request.model_id, "fixture-model");
        assert_eq!(parsed.share_with_provider.as_deref(), Some("fixture"));
        assert_eq!(parsed.run.allowed_paths, ["src/main.rs", "src/lib.rs"]);
        assert_eq!(parsed.sha256, [MAIN_SHA, other.as_str()]);

        let share = ["--share-source-with", "fixture"];
        let source = ["--source", "src/main.rs", MAIN_SHA];
        let markdown = ["--path", "README.md"];
        let upper = format!("sha256:{}", "A".repeat(64));
        for flags in [
            share.to_vec(),
            source.to_vec(),
            [&share[..], &markdown].concat(),
            [&share[..], &source, &markdown].concat(),
            [&markdown[..], &source, &share].concat(),
            [&share[..], &share, &source].concat(),
            [&share[..], &source, &source].concat(),
            [&share[..], &source[..2]].concat(),
            [&share[..], &source[..2], &["sha256:private"]].concat(),
            [&share[..], &source[..2], &[upper.as_str()]].concat(),
            [&share[..], &["--source", "../private.rs", MAIN_SHA]].concat(),
        ] {
            assert_eq!(args(&flags).err(), Some(INVALID));
        }
    }

    #[test]
    fn source_cli_sends_only_the_verified_file_and_keeps_public_records_body_free() {
        use sha2::{Digest, Sha256};
        for provider in ["fixture", "anthropic"] {
            for case in [
                "ok",
                "unlisted",
                "wrong_digest",
                "wrong_file",
                "wrong_tool",
                "extra",
                "terminal",
            ] {
                let fixture = Fixture::new(provider);
                let mut args = fixture.base_args();
                args.extend(["--share-source-with".into(), provider.into()]);
                for (path, body) in [("lib.rs", "SELECTED_BODY"), ("test.rs", "UNSELECTED_BODY")] {
                    fs::write(fixture.workspace.join(path), body).unwrap();
                    args.extend([
                        "--source".into(),
                        path.into(),
                        format!("sha256:{:x}", Sha256::digest(body)),
                    ]);
                }
                let mut response = json!({"decision":"continue_observation","summary":"SELECTED_BODY","action":{
                    "schema_version":1,"action_id":"SELECTED_BODY","tool_id":"read_file","parameters":{"path":"lib.rs"},
                    "path_scope":{"root":fixture.workspace,"allowed_paths":["lib.rs","test.rs"]},
                    "verification":{"verifier_tool_id":"file_write_verification",
                        "parameters":{"path":"lib.rs","expected_sha256":format!("sha256:{:x}",Sha256::digest("SELECTED_BODY"))}}
                }});
                match case {
                    "ok" => (),
                    "unlisted" => response["action"]["parameters"]["path"] = json!("other.rs"),
                    "wrong_digest" => {
                        response["action"]["verification"]["parameters"]["expected_sha256"] =
                            json!(MAIN_SHA)
                    }
                    "wrong_file" => {
                        response["action"]["verification"]["parameters"]["path"] = json!("test.rs")
                    }
                    "wrong_tool" => response["action"]["tool_id"] = json!("git_status"),
                    "extra" => response["action"]["parameters"]["extra"] = json!(true),
                    "terminal" => response["decision"] = json!("complete_loop"),
                    _ => unreachable!(),
                }
                let result = run_with(args.into_iter(), |prepared, _, events, calls| {
                    let transport = SyntheticTransport {
                        responses: RefCell::new(VecDeque::from([
                            response,
                            json!({"decision":"complete_loop","summary":"SELECTED_BODY"}),
                        ])),
                    };
                    let sink = StreamReporter::new(Vec::new());
                    if provider == "anthropic" {
                        prepared.run_with_anthropic_transport(transport, events, calls, sink)
                    } else {
                        prepared.run_with_transport(transport, events, calls, sink)
                    }
                });
                let tools = steerbox::tool_call_store::ToolCallRecordStore::open(
                    fixture.config.tool_calls_path(),
                )
                .unwrap()
                .read_page(0, 10)
                .unwrap();
                if case == "ok" {
                    assert!(result.unwrap().contains("iterations=2"));
                    assert_eq!(tools.len(), 4);
                    let records = ModelCallStore::open(fixture.config.model_calls_path())
                        .unwrap()
                        .read_all()
                        .unwrap();
                    assert_eq!(records.len(), 2);
                    assert_eq!(records[0].verification_status, "passed");
                } else {
                    assert!(result.is_err(), "{case}");
                    assert!(tools.is_empty(), "{case}");
                }
                for path in [
                    fixture.config.events_path(),
                    fixture.config.model_calls_path(),
                    fixture.config.state_path(),
                    fixture.config.tool_calls_path(),
                ] {
                    if path.exists() {
                        let public = fs::read_to_string(path).unwrap();
                        assert!(!public.contains("SELECTED_BODY"));
                    }
                }
            }
        }
    }

    #[test]
    fn source_preflight_reports_scope_without_opening_stores() {
        let fixture = Fixture::new("fixture");
        fs::create_dir(fixture.workspace.join("src")).unwrap();
        fs::write(fixture.workspace.join("src/main.rs"), "fn main() {}\n").unwrap();
        let args = fixture.base_args().into_iter();
        let flags = [
            "--share-source-with",
            "fixture",
            "--source",
            "src/main.rs",
            MAIN_SHA,
        ];
        assert_eq!(
            preflight(args.chain(flags.into_iter().map(str::to_owned))).unwrap(),
            "preflight=passed scope=source-readonly credentials=not_checked transport=not_checked history=not_checked"
        );
        assert!(!fixture.config.events_path().exists());
        assert!(!fixture.config.model_calls_path().exists());
    }

    #[test]
    fn source_preflight_rejects_mismatched_provider_version_and_unsafe_files() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let fixture = Fixture::new("fixture");
        let path = fixture.workspace.join("main.rs");
        fs::write(&path, "fn main() {}\n").unwrap();
        let args = |provider: &str, name: &str| {
            let mut args = fixture.base_args();
            args.extend(
                ["--share-source-with", provider, "--source", name, MAIN_SHA]
                    .into_iter()
                    .map(str::to_owned),
            );
            args.into_iter()
        };
        assert!(preflight(args("fixture", "main.rs")).is_ok());
        assert!(preflight(args("other", "main.rs")).is_err());
        assert_eq!(
            run(args("fixture", "main.rs")).unwrap_err().to_string(),
            "source inspection is available only in preflight-readonly"
        );
        for name in [".hidden.rs", "main.txt"] {
            fs::copy(&path, fixture.workspace.join(name)).unwrap();
            assert!(preflight(args("fixture", name)).is_err());
        }
        symlink(&path, fixture.workspace.join("link.rs")).unwrap();
        assert!(preflight(args("fixture", "link.rs")).is_err());
        fs::write(&path, "fn main() { }\n").unwrap();
        assert!(preflight(args("fixture", "main.rs")).is_err());
        fs::write(&path, "fn main() {}\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o664)).unwrap();
        assert!(preflight(args("fixture", "main.rs")).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(preflight(args("fixture", "main.rs")).is_ok());
        fs::hard_link(&path, fixture.workspace.join("alias.rs")).unwrap();
        assert!(preflight(args("fixture", "main.rs")).is_err());
        assert!(!fixture.config.events_path().exists());
        assert!(!fixture.config.model_calls_path().exists());
        assert!(!fixture.config.state_path().exists());
    }

    #[test]
    fn readonly_cli_parser_rejects_invalid_scope_and_all_flag_boundary_cases() {
        let positional = [
            "missing-config",
            "project",
            "goal",
            "loop",
            "task",
            "fixture-model",
            "Inspect",
            "Observe",
        ];
        let valid = [
            "--workspace",
            "/tmp",
            "--max-iterations",
            "16",
            "--path",
            "README.md",
        ];
        for invalid in [
            vec![],
            vec!["--workspace", "/tmp", "--path", "README.md"],
            vec!["--max-iterations", "1", "--path", "README.md"],
            vec!["--workspace", "/tmp", "--max-iterations", "1"],
            vec![
                "--workspace",
                "relative",
                "--max-iterations",
                "1",
                "--path",
                "README.md",
            ],
            vec![
                "--workspace",
                "/tmp",
                "--max-iterations",
                "+1",
                "--path",
                "README.md",
            ],
            vec![
                "--workspace",
                "/tmp",
                "--max-iterations",
                "1",
                "--path",
                "../README.md",
            ],
            vec![
                "--workspace",
                "/tmp",
                "--max-iterations",
                "1",
                "--path",
                "/README.md",
            ],
            vec![
                "--workspace",
                "/tmp",
                "--max-iterations",
                "1",
                "--path",
                "README.txt",
            ],
            vec![
                "--workspace",
                "/tmp",
                "--max-iterations",
                "1",
                "--path",
                "./README.md",
            ],
        ] {
            assert!(parse(positional.into_iter().chain(invalid).map(str::to_owned)).is_err());
        }
        for extra in [
            vec!["--max-iterations", "2"],
            vec!["--credential-source", "env", "--credential-source", "env"],
            vec!["--path", "README.md"],
            vec!["--credential-source", "env", "trailing-input"],
        ] {
            assert!(parse(
                positional
                    .into_iter()
                    .chain(valid)
                    .chain(extra)
                    .map(str::to_owned)
            )
            .is_err());
        }
        let mut flags: Vec<String> = positional
            .into_iter()
            .chain(["--workspace", "/tmp", "--max-iterations", "1"])
            .map(str::to_owned)
            .collect();
        for index in 0..256 {
            flags.extend(["--path".into(), format!("file-{index}.md")]);
        }
        assert_eq!(
            parse(flags.clone().into_iter())
                .unwrap()
                .run
                .allowed_paths
                .len(),
            256
        );
        flags.extend(["--path".into(), "overflow.md".into()]);
        assert!(parse(flags.into_iter()).is_err());
        let parsed = parse(
            positional
                .into_iter()
                .chain(valid)
                .chain(["--credential-source", "env"])
                .map(str::to_owned),
        )
        .unwrap();
        assert!(matches!(
            parsed.credentials,
            CliCredentialResolver::Environment
        ));
    }

    #[test]
    fn readonly_running_projection_rechecks_paths_and_preserves_model_failure() {
        use std::cell::Cell;
        use std::rc::Rc;

        struct InspectTransport {
            state: PathBuf,
            workspace: PathBuf,
            drifted: bool,
            calls: Rc<Cell<usize>>,
        }
        impl ProviderTransport for InspectTransport {
            fn send(
                &self,
                _: &str,
                _: Option<&str>,
                body: &str,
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
                        b"# Fixture\n"
                    );
                    Err(TransportError::Timeout)
                } else {
                    let state = StateStore::load(&self.state).unwrap();
                    assert_eq!(state.loop_run("loop").unwrap().status, LoopStatus::Running);
                    assert_eq!(
                        state.task_run("task").unwrap().status,
                        TaskRunStatus::Running
                    );
                    Ok(SyntheticTransport::new("complete_loop").response(false, body))
                }
            }
        }

        for drift_stage in 0..=2 {
            let fixture = Fixture::new("fixture");
            let calls = Rc::new(Cell::new(0));
            let result = execute_prepared(
                parse(fixture.args()).unwrap(),
                |prepared, _, events, store, paths| {
                    if drift_stage == 1 {
                        std::os::unix::fs::symlink(
                            fixture.workspace.join("README.md"),
                            fixture.config.state_path(),
                        )
                        .unwrap();
                    }
                    let checks = Cell::new(0);
                    let target = fixture.workspace.join("README.md");
                    let state = fixture.config.state_path();
                    let progress = crate::provider_cli::ProviderProgress::observation_checked(
                        StreamReporter::new(Vec::new()),
                        Vec::new(),
                        &events,
                        move || {
                            checks.set(checks.get() + 1);
                            if drift_stage == 2 && checks.get() == 2 {
                                std::os::unix::fs::symlink(&target, &state).unwrap();
                            }
                            paths.revalidate()
                        },
                    );
                    prepared.run_with_transport(
                        InspectTransport {
                            state: fixture.config.state_path(),
                            workspace: fixture.workspace.clone(),
                            drifted: drift_stage != 0,
                            calls: calls.clone(),
                        },
                        events,
                        store,
                        progress,
                    )
                },
            );
            assert_eq!(calls.get(), 1);
            if drift_stage != 0 {
                let error = result.unwrap_err();
                let both = error
                    .downcast_ref::<ExecutionAndProjectionFailed>()
                    .unwrap();
                assert_eq!(both.projection().0, "history path recheck");
                assert!(error.to_string().contains("Timeout"));
                assert_eq!(
                    fs::read(fixture.workspace.join("README.md")).unwrap(),
                    b"# Fixture\n"
                );
            } else {
                assert!(result.unwrap().contains("loop_status=Completed"));
                let events = EventLog::read_existing(fixture.config.events_path()).unwrap();
                assert_eq!(
                    StateStore::load(fixture.config.state_path()).unwrap(),
                    StateStore::rebuild(&events).unwrap()
                );
            }
        }
    }

    #[test]
    fn readonly_cli_both_protocols_preserve_actual_stops_and_correlated_projection() {
        for provider in ["fixture", "anthropic"] {
            for (decision, expected, status) in [
                ("complete_loop", "CompleteLoop", LoopStatus::Completed),
                ("request_human", "RequestHuman", LoopStatus::Running),
                (
                    "continue_observation",
                    "ContinueObservationWithoutAction",
                    LoopStatus::Running,
                ),
            ] {
                let fixture = Fixture::new(provider);
                let summary = run_with(fixture.args(), |prepared, credentials, events, calls| {
                    assert!(credentials.resolve("secret-ref:synthetic-cli").is_err());
                    let transport = SyntheticTransport::new(decision);
                    if provider == "anthropic" {
                        prepared.run_with_anthropic_transport(
                            transport,
                            events,
                            calls,
                            StreamReporter::new(Vec::new()),
                        )
                    } else {
                        prepared.run_with_transport(
                            transport,
                            events,
                            calls,
                            StreamReporter::new(Vec::new()),
                        )
                    }
                })
                .unwrap();
                assert!(
                    summary.contains(&format!("stop_reason={expected}")),
                    "{summary}"
                );
                assert!(summary.contains("iterations=1"));
                assert!(summary.contains(&format!("loop_status={status:?}")));
                let state = StateStore::load(fixture.config.state_path()).unwrap();
                let loop_run = state.loop_run("loop").unwrap();
                assert_eq!(loop_run.task_run_id, "task");
                assert_eq!(loop_run.goal_id, "goal");
                assert_eq!(loop_run.status, status);
                let events = EventLog::open(fixture.config.events_path())
                    .unwrap()
                    .read_all()
                    .unwrap();
                assert_eq!(state, StateStore::rebuild(&events).unwrap());
                let task = state.task_run("task").unwrap();
                assert_eq!(task.budget.model_calls_used, 1);
                assert_eq!(task.budget.tool_calls_used, 0);
                assert_eq!(task.attempts.len(), 1);
                let (task_status, attempt_status) = if status == LoopStatus::Completed {
                    (TaskRunStatus::Succeeded, AttemptStatus::Succeeded)
                } else {
                    (TaskRunStatus::Running, AttemptStatus::Running)
                };
                assert_eq!(task.status, task_status);
                assert_eq!(task.attempts[0].status, attempt_status);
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
                assert_eq!(calls[0].task_run_id, "task");
                assert_eq!(calls[0].model_id, "fixture-model");
                let coverage =
                    crate::model_coverage_cli::report_json(&fixture.config, false).unwrap();
                let counts: Value = serde_json::from_str(&coverage).unwrap();
                assert_eq!(counts["resolved_started_calls"], 1);
                assert_eq!(counts["matched_success_calls"], 1);
                assert_eq!(counts["terminal_without_start"], 0);
                assert_eq!(counts["matched_failure_calls"], 0);
                assert_eq!(
                    events
                        .iter()
                        .filter(|e| e.event_type == "human_intervention_required")
                        .count(),
                    usize::from(decision == "request_human")
                );
                assert!(events
                    .iter()
                    .any(|event| event.event_type == "model_call_completed"
                        && event.payload["model_call_id"] == calls[0].model_call_id));
                let query = ExecutionQuery::from_events(&events).unwrap();
                assert_eq!(query.list().len(), 1);
                assert_eq!(
                    fs::read_to_string(fixture.workspace.join("README.md")).unwrap(),
                    "# Fixture\n"
                );
            }
        }
    }

    fn refused_action(
        fixture: &Fixture,
        provider: &str,
        second: bool,
        after_run: impl FnOnce(),
    ) -> Box<dyn Error> {
        run_with(fixture.args(), |prepared, _, events, calls| {
            let transport = SyntheticTransport::action(&fixture.workspace);
            {
                let mut replies = transport.responses.borrow_mut();
                let mut rejected = replies[0].clone();
                rejected["summary"] = json!("private-summary");
                rejected["action"]["action_id"] = json!("private-action");
                rejected["action"]["verification"]["parameters"]["path"] = json!("private.md");
                if second {
                    rejected["action"]["path_scope"]["allowed_paths"] = json!(["private.md"]);
                    replies[0]["action"]["tool_id"] = json!("markdown_link_check");
                    replies[0]["action"]["parameters"] = json!({"path":"README.md"});
                    replies[1] = rejected;
                } else {
                    *replies = VecDeque::from([rejected]);
                }
            }
            let sink = StreamReporter::new(Vec::new());
            let result = if provider == "anthropic" {
                prepared.run_with_anthropic_transport(transport, events, calls, sink)
            } else {
                prepared.run_with_transport(transport, events, calls, sink)
            };
            after_run();
            result
        })
        .unwrap_err()
    }

    #[test]
    fn readonly_refusal_is_queryable_only_for_the_current_response_on_both_protocols() {
        for provider in ["fixture", "anthropic"] {
            for second in [false, true] {
                let fixture = Fixture::new(provider);
                let error = refused_action(&fixture, provider, second, || {});
                let log = EventLog::open(fixture.config.events_path()).unwrap();
                let query = ExecutionQuery::from_event_log(&log).unwrap();
                let page = query.events_page("loop", 0, 100).unwrap();
                let mut failures = page
                    .events
                    .iter()
                    .filter(|e| e.event_type == "model_call_failed");
                let seq = failures.next().unwrap().sequence_no.unwrap();
                assert!(failures.next().is_none());
                let expected = format!("read-only response rejected; audit_seq={seq}");
                assert_eq!(error.to_string(), expected);
                assert_eq!(format!("{error:?}"), expected);
                assert!(error.source().unwrap().is::<ProviderRunError>());
                let state = StateStore::load(fixture.config.state_path()).unwrap();
                let task = state.task_run("task").unwrap();
                assert_eq!(task.status, TaskRunStatus::Failed);
                assert_eq!(task.budget.model_calls_used, if second { 2 } else { 1 });
                assert_eq!(task.budget.tool_calls_used, if second { 2 } else { 0 });

                let before = log.read_all().unwrap();
                assert!(preflight(fixture.args())
                    .unwrap()
                    .ends_with("history=not_checked"));
                let duplicate = refused_action(&fixture, provider, second, || {});
                assert!(
                    matches!(
                        duplicate.downcast_ref::<ProviderRunError>(),
                        Some(ProviderRunError::DuplicateRunIdentity)
                    ),
                    "{provider} second={second} writer_busy={} projection_failed={} history_unavailable={}",
                    matches!(
                        duplicate.downcast_ref::<steerbox::event_log::EventLogError>(),
                        Some(steerbox::event_log::EventLogError::WriterBusy)
                    ),
                    duplicate.is::<ExecutionAndProjectionFailed>(),
                    matches!(
                        duplicate.downcast_ref::<ProviderRunError>(),
                        Some(ProviderRunError::RunHistoryUnavailable)
                    )
                );
                let unsent = run_with(fixture.args(), |_, _, _, _| {
                    Err(ProviderRunError::Controller(
                        steerbox::loop_controller::LoopControllerError::ModelAdapter(
                            steerbox::model_adapter::ModelAdapterError::ProviderTextUnmappable,
                        ),
                    ))
                })
                .unwrap_err();
                assert!(unsent.is::<ProviderRunError>());
                assert!(!unsent.to_string().contains("audit_seq"));
                assert_eq!(log.read_all().unwrap(), before);
            }
        }
    }

    #[test]
    fn readonly_refusal_requires_consistent_event_and_failure_evidence() {
        use steerbox::loop_controller::LoopControllerError;
        use steerbox::model_adapter::ModelAdapterError;

        let fixture = Fixture::new("fixture");
        let error = refused_action(&fixture, "fixture", true, || {});
        let source = error.source().unwrap().downcast_ref::<ProviderRunError>();
        let Some(ProviderRunError::Controller(LoopControllerError::ModelAdapter(cause))) = source
        else {
            panic!("expected an annotated response rejection");
        };
        let args = parse(fixture.args()).unwrap();
        let identity = refusal::Identity::new(&args.request, args.run.max_iterations);
        let path = fixture.config.events_path();
        let mut history = EventLog::read_existing(&path).unwrap();
        let start = history
            .iter()
            .rposition(|e| e.event_type == "model_call_started")
            .unwrap();
        let failed = history
            .iter()
            .position(|e| e.event_type == "model_call_failed")
            .unwrap();
        let finished = history
            .iter()
            .position(|e| e.event_type == "attempt_finished")
            .unwrap();
        for index in [start, failed] {
            let original = history[index].event_id.clone();
            let scoped = format!("@loop:loop:{}", history[index].local_event_id());
            let refs = history[finished].payload["evidence_refs"]
                .as_array_mut()
                .unwrap();
            *refs.iter_mut().find(|id| **id == original).unwrap() = json!(scoped);
            history[index].event_id = scoped;
        }
        // Check annotation directly so a projection error cannot mask a bad reference.
        let check = |events: &[steerbox::domain::EventEnvelope], case: &str, valid: bool| {
            let mut bytes = Vec::new();
            for event in events {
                serde_json::to_writer(&mut bytes, event).unwrap();
                bytes.push(b'\n');
            }
            fs::write(&path, bytes).unwrap();
            let rejection = match cause {
                ModelAdapterError::DecisionOutputRejected { reason } => {
                    ModelAdapterError::DecisionOutputRejected { reason: *reason }
                }
                ModelAdapterError::ProviderTextUnmappable => {
                    ModelAdapterError::ProviderTextUnmappable
                }
                _ => panic!("unexpected rejection"),
            };
            let original =
                ProviderRunError::Controller(LoopControllerError::ModelAdapter(rejection));
            let result = identity.annotate(Box::new(original), &fixture.config, Some(0));
            if valid {
                assert_eq!(result.to_string(), error.to_string(), "{case}");
            } else {
                assert!(result.is::<ProviderRunError>(), "{case}");
                assert!(!result.to_string().contains("audit_seq"), "{case}");
            }
        };
        check(&history, "scoped ids", true);
        let mut extra_failure = history.clone();
        let mut other = history[failed].clone();
        other.event_id = "step-1:model_failed".into();
        other.payload["model_call_id"] = json!("call-loop-step-1");
        extra_failure.insert(failed + 1, other);
        for (index, event) in extra_failure.iter_mut().enumerate().skip(failed + 1) {
            event.sequence_no = Some(index as u64 + 1);
        }
        check(&extra_failure, "failed calls in two steps", false);
        for (index, field, value) in [
            (failed, "/sequence_no", json!(1)),
            (failed, "/attempt_id", json!("loop:attempt:2")),
            (failed, "/payload/model_call_id", json!("call-loop-step-1")),
            (start, "/event_id", json!("step-3:model_started")),
            (failed, "/event_id", json!("step-3:model_failed")),
            (failed, "/step_id", json!("step-1")),
        ] {
            let mut events = history.clone();
            let mut event = serde_json::to_value(&events[index]).unwrap();
            *event.pointer_mut(field).unwrap() = value;
            if field == "/event_id" {
                let original = &history[index].event_id;
                let refs = events[finished].payload["evidence_refs"]
                    .as_array_mut()
                    .unwrap();
                *refs.iter_mut().find(|id| **id == *original).unwrap() = event["event_id"].clone();
            }
            events[index] = serde_json::from_value(event).unwrap();
            check(&events, field, false);
        }
        let mut audit = history.clone();
        audit[failed].payload["audit_failure"] = json!(true);
        check(&audit, "audit failure", false);

        let [_, failures, _, _] =
            ModelCallStore::storage_paths_for(fixture.config.model_calls_path());
        let mut tail = fs::read(&failures).unwrap();
        assert_eq!(tail.pop(), Some(b'\n'));
        fs::write(&failures, tail).unwrap();
        check(&history, "unsealed failure ledger", false);
        fs::remove_file(failures).unwrap();
        check(&history, "missing failure ledger", false);
    }

    #[test]
    fn readonly_refusal_requires_the_prepared_backend_in_the_failure_ledger() {
        for provider in ["fixture", "anthropic"] {
            for second in [false, true] {
                for field in ["provider_id", "endpoint_id"] {
                    let fixture = Fixture::new(provider);
                    let error = refused_action(&fixture, provider, second, || {
                        let [_, path, _, _] =
                            ModelCallStore::storage_paths_for(fixture.config.model_calls_path());
                        let mut row: Value =
                            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                        assert_ne!(row[field].as_str().unwrap(), "unrelated");
                        row[field] = json!("unrelated");
                        fs::write(path, format!("{row}\n")).unwrap();
                    });
                    assert!(
                        !error.to_string().contains("audit_seq"),
                        "{provider} second={second} {field}: {error}"
                    );
                    assert!(error.is::<ProviderRunError>());
                }
            }
        }
    }

    #[test]
    fn readonly_refusal_omits_conflicting_references_even_when_projection_succeeds() {
        for case in [
            "missing step start reference",
            "missing step failure reference",
            "successful step",
            "successful call",
            "duplicate start",
            "wrong quality call",
            "wrong initial route",
            "wrong initial prompt",
            "unknown quality version",
            "verified quality",
            "timeout signal",
            "duplicate failure evidence",
            "late quality",
            "missing failure evidence",
            "wrong failure stage",
        ] {
            let fixture = Fixture::new("fixture");
            let error = refused_action(&fixture, "fixture", true, || {
                if case == "wrong failure stage" {
                    let [_, path, _, _] =
                        ModelCallStore::storage_paths_for(fixture.config.model_calls_path());
                    let mut row: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                    assert_eq!(row["failure_stage"], "provider_response");
                    row["failure_stage"] = json!("provider_request");
                    fs::write(path, format!("{row}\n")).unwrap();
                    return;
                }
                let path = fixture.config.events_path();
                let mut history = EventLog::read_existing(&path).unwrap();
                let last = |kind: &str| history.iter().rposition(|e| e.event_type == kind).unwrap();
                let opened = last("step_started");
                let initial = last("attempt_started");
                let closed = last("step_failed");
                let quality = last("model_quality_assessed");
                let finished = last("attempt_finished");
                let call = history[last("model_call_failed")].payload["model_call_id"].clone();
                match case {
                    "missing step start reference" => history[opened].step_id = None,
                    "missing step failure reference" => history[closed].step_id = None,
                    "successful step" => history[closed].event_type = "step_completed".into(),
                    "successful call" | "duplicate start" => {
                        let kind = if case == "successful call" {
                            "model_call_completed"
                        } else {
                            "model_call_started"
                        };
                        let first = history.iter_mut().find(|e| e.event_type == kind).unwrap();
                        assert_ne!(first.payload["model_call_id"], call);
                        first.payload["model_call_id"] = call;
                    }
                    "wrong quality call" => {
                        history[quality].payload["measurements"]["model_call_id"] =
                            json!("call-loop-step-1");
                    }
                    "wrong initial route" => {
                        history[initial].payload["route_decision_id"] = json!("unrelated");
                    }
                    "wrong initial prompt" => {
                        history[initial].payload["resolved_prompt_pack_id"] = json!("unrelated");
                    }
                    "unknown quality version" => {
                        history[quality].payload["schema_version"] = json!(999);
                    }
                    "verified quality" => history[quality].payload["status"] = json!("verified"),
                    "timeout signal" => {
                        history[quality].payload["signal"] = json!("provider_timeout");
                    }
                    "duplicate failure evidence" => {
                        let failure = history[last("model_call_failed")].event_id.clone();
                        history[finished].payload["evidence_refs"]
                            .as_array_mut()
                            .unwrap()
                            .push(json!(failure));
                    }
                    "late quality" => {
                        history.swap(quality, closed);
                        history[quality].sequence_no = Some(quality as u64 + 1);
                        history[closed].sequence_no = Some(closed as u64 + 1);
                    }
                    "missing failure evidence" => {
                        let refs = history[finished].payload["evidence_refs"]
                            .as_array_mut()
                            .unwrap();
                        let id = refs
                            .iter_mut()
                            .find(|id| **id == "step-1:loop:2:model_failed")
                            .unwrap();
                        *id = json!("unrelated");
                    }
                    _ => unreachable!(),
                }
                let mut bytes = Vec::new();
                for event in history {
                    serde_json::to_writer(&mut bytes, &event).unwrap();
                    bytes.push(b'\n');
                }
                fs::write(path, bytes).unwrap();
            });
            assert!(error.is::<ProviderRunError>(), "{case}");
            assert!(!error.to_string().contains("audit_seq"), "{case}");
        }
    }

    #[test]
    fn readonly_refusal_with_two_step_outcomes_preserves_rebuild_failure() {
        let fixture = Fixture::new("fixture");
        let error = refused_action(&fixture, "fixture", false, || {
            let path = fixture.config.events_path();
            let mut history = EventLog::read_existing(&path).unwrap();
            let closed = history
                .iter()
                .position(|e| e.event_type == "step_failed")
                .unwrap();
            let mut conflict = history[closed].clone();
            conflict.event_type = "step_completed".into();
            conflict.event_id = "step-1:completed".into();
            history.insert(closed + 1, conflict);
            let mut bytes = Vec::new();
            for (i, event) in history.iter_mut().enumerate() {
                event.sequence_no = Some(i as u64 + 1);
                serde_json::to_writer(&mut bytes, event).unwrap();
                bytes.push(b'\n');
            }
            fs::write(path, bytes).unwrap();
        });
        let both = error
            .downcast_ref::<ExecutionAndProjectionFailed>()
            .unwrap();
        assert_eq!(both.projection().0, "state rebuild");
        assert!(both.source().unwrap().is::<ProviderRunError>());
        assert!(!error.to_string().contains("audit_seq"));
    }

    #[test]
    fn readonly_refusal_preserves_projection_failure_on_both_protocols() {
        for provider in ["fixture", "anthropic"] {
            let fixture = Fixture::new(provider);
            let error = refused_action(&fixture, provider, false, || {
                fs::create_dir(fixture.config.state_path()).unwrap();
            });
            let both = error
                .downcast_ref::<ExecutionAndProjectionFailed>()
                .unwrap();
            assert_eq!(both.projection().0, "history path recheck");
            assert!(both.source().unwrap().is::<ProviderRunError>());
            assert!(!error.to_string().contains("audit_seq"));
        }
    }

    #[test]
    fn readonly_cli_preserves_execution_error_when_projection_recheck_also_fails() {
        let fixture = Fixture::new("fixture");
        let error = run_with(fixture.args(), |_, _, _, _| {
            fs::create_dir(fixture.config.state_path()).unwrap();
            Err(ProviderRunError::TransportBuild)
        })
        .unwrap_err();
        let both = error
            .downcast_ref::<ExecutionAndProjectionFailed>()
            .unwrap();
        assert!(matches!(
            both.source().unwrap().downcast_ref::<ProviderRunError>(),
            Some(ProviderRunError::TransportBuild)
        ));
        let (stage, diagnostic) = both.projection();
        assert_eq!(stage, "history path recheck");
        assert!(matches!(
            diagnostic.downcast_ref::<ProviderRunError>(),
            Some(ProviderRunError::InvalidRequest)
        ));
        let expected = "provider execution failed: TransportBuild; state projection failed at history path recheck";
        assert_eq!(error.to_string(), expected);
        assert_eq!(format!("{error:?}"), expected);
        assert!(fixture.config.state_path().is_dir());
        assert!(fs::read_dir(fixture.config.state_path())
            .unwrap()
            .next()
            .is_none());
    }

    #[test]
    fn failed_second_path_recheck_preserves_execution_without_persisting() {
        use std::cell::Cell;
        use steerbox::event_log::EventLogError;
        use steerbox::loop_controller::LoopControllerError;

        let fixture = Fixture::new("fixture");
        let checks = Cell::new(0);
        let execution = ProviderRunError::Controller(LoopControllerError::EventLog(
            EventLogError::SequenceOverflow,
        ));
        let error = crate::provider_cli::finish_with_projection(
            &fixture.config,
            Err::<(), _>(execution),
            || {
                checks.set(checks.get() + 1);
                if checks.get() == 1 {
                    Ok(())
                } else {
                    Err(ProviderRunError::InvalidRequest)
                }
            },
        )
        .unwrap_err();
        assert_eq!(checks.get(), 2);
        assert!(!fixture.config.state_path().exists());
        let both = error
            .downcast_ref::<ExecutionAndProjectionFailed>()
            .unwrap();
        assert_eq!(both.projection().0, "state path recheck");
        assert_eq!(
            error.to_string(),
            "provider execution failed: EventLog; state projection failed at state path recheck"
        );
    }

    #[test]
    fn readonly_cli_rechecks_projection_after_success_before_persisting() {
        let fixture = Fixture::new("fixture");
        let error = run_with(fixture.args(), |prepared, _, events, calls| {
            let result = prepared.run_with_transport(
                SyntheticTransport::new("complete_loop"),
                events,
                calls,
                StreamReporter::new(Vec::new()),
            );
            std::os::unix::fs::symlink(
                fixture.workspace.join("README.md"),
                fixture.config.state_path(),
            )
            .unwrap();
            result
        })
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            ProviderRunError::InvalidRequest.to_string()
        );
        assert_eq!(
            fs::read_to_string(fixture.workspace.join("README.md")).unwrap(),
            "# Fixture\n"
        );
    }

    #[test]
    fn readonly_cli_two_protocol_action_verification_and_completion_share_identity_and_budget() {
        for provider in ["fixture", "anthropic"] {
            let mut fixture = Fixture::new(provider);
            fixture.config.reported_token_limit = Some(100);
            fixture
                .config
                .write_json(fixture.config.config_path())
                .unwrap();
            assert!(std::process::Command::new("git")
                .args(["init", "--quiet"])
                .current_dir(&fixture.workspace)
                .status()
                .unwrap()
                .success());
            let summary = run_with(fixture.args(), |prepared, _, events, calls| {
                let transport = SyntheticTransport::action(&fixture.workspace);
                let outcome = if provider == "anthropic" {
                    prepared.run_with_anthropic_transport(
                        transport,
                        events,
                        calls,
                        StreamReporter::new(Vec::new()),
                    )
                } else {
                    prepared.run_with_transport(
                        transport,
                        events,
                        calls,
                        StreamReporter::new(Vec::new()),
                    )
                }?;
                assert_eq!(outcome.budget().model_calls_used, 2);
                assert_eq!(outcome.budget().tool_calls_used, 2);
                Ok(outcome)
            })
            .unwrap();
            assert_eq!(
                summary,
                "decision=CompleteLoop stop_reason=CompleteLoop iterations=2 loop_status=Completed"
            );
            let state = StateStore::load(fixture.config.state_path()).unwrap();
            assert_eq!(state.loop_run("loop").unwrap().task_run_id, "task");
            assert_eq!(state.steps().count(), 2);
            let events = EventLog::open(fixture.config.events_path())
                .unwrap()
                .read_all()
                .unwrap();
            assert_eq!(state, StateStore::rebuild(&events).unwrap());
            assert!(!events
                .iter()
                .any(|event| event.event_type == "human_intervention_required"));
            let policies: Vec<_> = events
                .iter()
                .filter(|event| event.event_type == "policy_decision")
                .map(|event| {
                    (
                        event.payload["tool_id"].as_str(),
                        event.payload["decision"].as_str(),
                    )
                })
                .collect();
            assert_eq!(
                policies,
                [
                    (Some("git_status"), Some("allow")),
                    (Some("markdown_link_check"), Some("allow")),
                ]
            );
            let task = state.task_run("task").unwrap();
            assert_eq!(task.status, TaskRunStatus::Succeeded);
            assert_eq!(task.verification_status, "passed");
            assert_eq!(task.budget.attempts_used, 1);
            assert_eq!(task.budget.steps_used, 2);
            assert_eq!(task.budget.model_calls_used, 2);
            assert_eq!(task.budget.tool_calls_used, 2);
            let tokens = task.reported_token_budget().unwrap();
            assert_eq!(tokens.known_total_tokens(), 10);
            assert_eq!(tokens.records().len(), 2);
            let query = ExecutionQuery::from_events(&events).unwrap();
            assert_eq!(query.list().len(), 1);
            let calls = ModelCallStore::open(fixture.config.model_calls_path())
                .unwrap()
                .read_all()
                .unwrap();
            assert_eq!(calls.len(), 2);
            assert_ne!(
                calls[0].resolved_prompt_pack_id,
                calls[1].resolved_prompt_pack_id
            );
            assert_ne!(calls[0].model_call_id, calls[1].model_call_id);
            for call in &calls {
                assert_eq!(call.task_run_id, "task");
                assert_eq!(call.model_id, "fixture-model");
                assert!(events
                    .iter()
                    .any(|event| event.event_type == "model_call_completed"
                        && event.payload["model_call_id"] == call.model_call_id));
            }
            let tools = steerbox::tool_call_store::ToolCallRecordStore::open(
                fixture.config.tool_calls_path(),
            )
            .unwrap()
            .read_page(0, 10)
            .unwrap();
            assert_eq!(tools.len(), 4);
            assert_eq!(
                tools
                    .iter()
                    .filter(|tool| tool.status == "completed")
                    .count(),
                2
            );
            for tool in tools {
                assert_eq!(tool.project_id, "project");
                assert_eq!(tool.goal_id, "goal");
                assert_eq!(tool.loop_run_id, "loop");
                assert_eq!(tool.task_run_id, "task");
                let owner_step = tool
                    .step_id
                    .strip_suffix(":verification")
                    .unwrap_or(&tool.step_id);
                assert!(state.step("loop", owner_step).is_some());
                assert!(events
                    .iter()
                    .any(|event| event.step_id.as_deref() == Some(tool.step_id.as_str())));
            }
            assert_eq!(
                fs::read_to_string(fixture.workspace.join("README.md")).unwrap(),
                "# Fixture\n"
            );
        }
    }
}
