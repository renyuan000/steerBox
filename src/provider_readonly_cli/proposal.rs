//! Explicit permission to send a bounded source set and receive one private proposal.
use super::*;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::sync::Arc;
use steerbox::domain::{AttemptStatus, LoopBudget, TaskRunStatus};
use steerbox::event_log::EventLog;
use steerbox::http_transport::{
    valid_environment_reference, CredentialResolver, EnvironmentCredentialResolver,
    HttpAnthropicTransport, HttpProviderTransport,
};
use steerbox::loop_controller::source_patch::SourceFeedback;
use steerbox::provider_runner::{
    source_proposal_handoff_budget_for_cycles, ReadOnlyRuntimePathCheck,
    SourceProposalContinuationTarget,
};
use steerbox::recovery_input::proposal::ProposalDestination;
use steerbox::runtime_config::ANTHROPIC_MESSAGES_PROTOCOL;
use steerbox::state_store::StateStore;

const REFUSED: &str = "source proposal scope refused";
const AUTHORIZATION: &str = "matching source proposal authorization required";
const CREDENTIAL_UNAVAILABLE: &str = "source proposal credential unavailable";
const CREDENTIAL_CHECK_PREFLIGHT_ONLY: &str = "credential check is preflight-only";

#[derive(Default)]
pub(super) struct Options {
    directory: Option<PathBuf>,
    authorization: Option<String>,
    verification: Option<PathBuf>,
    require_history: bool,
    credential_check: bool,
    retain_task: Option<u8>,
    continue_parent: Option<String>,
}

impl Options {
    pub(super) fn set(&mut self, flag: &str, value: String) -> Result<(), &'static str> {
        match flag {
            "--proposal-dir" if self.directory.is_none() => self.directory = Some(value.into()),
            "--authorize-proposal" if self.authorization.is_none() => {
                self.authorization = Some(value)
            }
            "--after-verification" if self.verification.is_none() => {
                self.verification = Some(value.into())
            }
            "--require-verification-history" if !self.require_history && value == "once" => {
                self.require_history = true
            }
            "--check-credential" if !self.credential_check && value == "once" => {
                self.credential_check = true
            }
            "--retain-task" if self.retain_task.is_none() && value == "once" => {
                self.retain_task = Some(1)
            }
            "--retain-task" if self.retain_task.is_none() && value == "twice" => {
                self.retain_task = Some(2)
            }
            "--continue-task"
                if self.continue_parent.is_none()
                    && !value.trim().is_empty()
                    && !value.starts_with("--") =>
            {
                self.continue_parent = Some(value)
            }
            _ => return Err(REFUSED),
        }
        Ok(())
    }
}

struct Plan {
    config: RuntimeConfig,
    prepared: BoundedReadOnlyProviderRun,
    paths: ReadOnlyRuntimePathCheck,
    destination: ProposalDestination,
    digest: String,
    max_calls: u32,
    files: usize,
    messages: bool,
    history_checked: bool,
    credentials_checked: bool,
    task_handoff: bool,
    task_handoff_cycles: u8,
    task_continuation: Option<SourceProposalContinuationTarget>,
    task_run_id: String,
    workspace_ref: Option<String>,
    task_handoff_budget: Option<LoopBudget>,
}

fn digest(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}

fn read_feedback(path: &std::path::Path) -> Result<serde_json::Value, &'static str> {
    const MAX_FEEDBACK_BYTES: u64 = 64 * 1024;
    let file = std::fs::File::open(path).map_err(|_| REFUSED)?;
    let mut bytes = Vec::new();
    file.take(MAX_FEEDBACK_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| REFUSED)?;
    if bytes.len() as u64 > MAX_FEEDBACK_BYTES {
        return Err(REFUSED);
    }
    serde_json::from_slice(&bytes).map_err(|_| REFUSED)
}

fn prepare(args: impl Iterator<Item = String>, execute: bool) -> Result<Plan, &'static str> {
    let mut options = Options::default();
    let args = parse_scope(args, Some(&mut options)).map_err(|_| REFUSED)?;
    if options.authorization.is_some() != execute
        || !matches!(args.credentials, CliCredentialResolver::Environment)
    {
        return Err(AUTHORIZATION);
    }
    if options.credential_check && execute {
        return Err(CREDENTIAL_CHECK_PREFLIGHT_ONLY);
    }
    if options.retain_task.is_some() && options.continue_parent.is_some() {
        return Err(REFUSED);
    }
    let directory = options.directory.ok_or(REFUSED)?;
    let provider = args.share_with_provider.ok_or(REFUSED)?;
    let config = RuntimeConfig::load_bounded(&args.config_path)?;
    let mut request = args.request;
    let mut history_checked = false;
    if let Some(path) = options.verification.as_ref() {
        let feedback = SourceFeedback::from_result(&read_feedback(path)?).ok_or(REFUSED)?;
        let index = args
            .run
            .allowed_paths
            .iter()
            .position(|allowed| allowed == &feedback.path)
            .ok_or(REFUSED)?;
        if args.sha256.get(index) != Some(&feedback.after_sha256) {
            return Err(REFUSED);
        }
        if options.require_history {
            if request.project_id != config.project_ref {
                return Err(REFUSED);
            }
            let events = EventLog::read_existing(config.events_path()).map_err(|_| REFUSED)?;
            if !feedback.matches_history_in_workspace(
                &events,
                &request.project_id,
                &args.run.workspace,
            ) {
                return Err(REFUSED);
            }
            history_checked = true;
        }
        request.observation = feedback.observation().ok_or(REFUSED)?;
    } else if options.require_history {
        return Err(REFUSED);
    }
    let profile = config
        .model_profiles
        .iter()
        .find(|p| p.model_id == request.model_id)
        .ok_or(REFUSED)?;
    let endpoint = reqwest::Url::parse(&profile.endpoint).map_err(|_| REFUSED)?;
    let test_endpoint =
        cfg!(test) && endpoint.scheme() == "http" && endpoint.host_str() == Some("127.0.0.1");
    if (endpoint.scheme() != "https" && !test_endpoint)
        || !endpoint.username().is_empty()
        || endpoint.password().is_some()
        || endpoint.fragment().is_some()
        || endpoint.query().is_some()
        || !profile
            .auth_ref
            .as_deref()
            .is_some_and(valid_environment_reference)
    {
        return Err(REFUSED);
    }
    let mut credentials_checked = false;
    if options.credential_check {
        let reference = profile.auth_ref.as_deref().ok_or(CREDENTIAL_UNAVAILABLE)?;
        EnvironmentCredentialResolver
            .resolve(reference)
            .map_err(|_| CREDENTIAL_UNAVAILABLE)?;
        credentials_checked = true;
    }
    let destination =
        ProposalDestination::prepare(&directory, &args.run.workspace, &config.data_root)
            .map_err(|_| REFUSED)?;
    let prepared = ForegroundProviderRun::prepare_source_proposal(
        &config,
        request.clone(),
        args.run.clone(),
        &provider,
        args.sha256.clone(),
    )
    .map_err(|_| REFUSED)?;
    let retain_cycles = options.retain_task.unwrap_or(0);
    let prepared = if retain_cycles > 0 {
        prepared
            .with_task_handoff_cycles(retain_cycles)
            .map_err(|_| REFUSED)?
    } else if let Some(parent) = options.continue_parent.as_deref() {
        prepared
            .with_task_continuation(parent)
            .map_err(|_| REFUSED)?
    } else {
        prepared
    };
    let task_continuation = prepared.continuation_target().cloned();
    if options.continue_parent.is_some() && task_continuation.is_none() {
        return Err(REFUSED);
    }
    let paths = prepared
        .validate_runtime_paths(
            &config.events_path(),
            &config.model_calls_path(),
            Some(&config.state_path()),
        )
        .map_err(|_| REFUSED)?;
    let messages = profile.endpoint_protocol == ANTHROPIC_MESSAGES_PROTOCOL;
    let max_calls = args.run.max_iterations;
    let files = args.run.allowed_paths.len();
    let workspace_ref = if retain_cycles > 0 {
        Some(prepared.workspace_ref().ok_or(REFUSED)?)
    } else {
        None
    };
    let task_handoff_budget = (retain_cycles > 0)
        .then(|| source_proposal_handoff_budget_for_cycles(max_calls, retain_cycles));
    // Bind normalized profiles (including opaque references), never resolved credentials.
    let mut scope = json!({
        "contract":"source-proposal-v1", "config":config, "credentials":"env",
        "provider":provider, "model":request.model_id,
        "project":request.project_id, "goal":request.goal_id, "loop":request.loop_run_id,
        "task":request.task_run_id, "objective":request.objective, "observation":request.observation,
        "prompt":prepared.proposal_prompt_hash().ok_or(REFUSED)?, "max_calls":max_calls,
        "workspace":args.run.workspace, "paths":args.run.allowed_paths, "sha256":args.sha256,
        "destination":directory,
    });
    if history_checked {
        scope["feedback_history"] = json!(true);
    }
    if let Some(budget) = &task_handoff_budget {
        scope["task_handoff"] = json!("source-feedback-v1");
        scope["task_handoff_budget"] = json!(budget);
        scope["workspace_ref"] = json!(workspace_ref);
        if retain_cycles > 1 {
            scope["task_handoff_cycles"] = json!(retain_cycles);
        }
    }
    if let Some(target) = &task_continuation {
        scope["task_continuation"] = json!({
            "root_task_run_id":target.root_task_run_id,
            "parent_attempt_id":target.parent_attempt_id,
            "proposal_attempt_id":target.proposal_attempt_id,
            "loop_run_id":target.loop_run_id,
            "project_id":target.project_id,
            "goal_id":target.goal_id,
            "task_id":target.task_id,
            "workspace_ref":target.workspace_ref,
            "budget":target.budget,
        });
    }
    let digest = digest(&serde_json::to_vec(&scope).map_err(|_| REFUSED)?);
    if execute && options.authorization.as_deref() != Some(digest.as_str()) {
        return Err(AUTHORIZATION);
    }
    Ok(Plan {
        config,
        prepared,
        paths,
        destination,
        digest,
        max_calls,
        files,
        messages,
        history_checked,
        credentials_checked,
        task_handoff: retain_cycles > 0,
        task_handoff_cycles: retain_cycles,
        task_continuation,
        task_run_id: request.task_run_id,
        workspace_ref,
        task_handoff_budget,
    })
}

pub(crate) fn preflight(args: impl Iterator<Item = String>) -> Result<String, Box<dyn Error>> {
    let plan = prepare(args, false)?;
    let mut summary = json!({
        "status":"ready", "authorization_sha256":plan.digest, "max_calls":plan.max_calls,
        "source_files":plan.files, "reported_token_limit":plan.config.reported_token_limit,
        "credentials_checked":plan.credentials_checked, "history_checked":plan.history_checked, "network_used":false,
        "workspace_write_authorized":false,
    });
    if plan.task_handoff {
        summary["task_handoff"] = json!(true);
        summary["workspace_ref"] = json!(plan.workspace_ref);
        summary["task_handoff_budget"] = json!(plan.task_handoff_budget);
        if plan.task_handoff_cycles > 1 {
            summary["task_handoff_cycles"] = json!(plan.task_handoff_cycles);
        }
    }
    if let Some(target) = &plan.task_continuation {
        summary["workspace_ref"] = json!(target.workspace_ref);
        summary["continuation_history_checked"] = json!(true);
        summary["task_continuation"] = json!({
            "root_task_run_id":target.root_task_run_id,
            "parent_attempt_id":target.parent_attempt_id,
            "proposal_attempt_id":target.proposal_attempt_id,
            "loop_run_id":target.loop_run_id,
            "workspace_ref":target.workspace_ref,
            "budget":target.budget,
        });
    }
    Ok(summary.to_string())
}

pub(crate) fn run(args: impl Iterator<Item = String>) -> Result<String, Box<dyn Error>> {
    run_with(args, CliCredentialResolver::Environment)
}

pub(crate) fn run_with(
    args: impl Iterator<Item = String>,
    credentials: impl CredentialResolver,
) -> Result<String, Box<dyn Error>> {
    let plan = prepare(args, true)?;
    let Plan {
        config,
        prepared,
        paths,
        destination,
        messages,
        digest: authorization,
        task_handoff,
        task_handoff_cycles,
        task_continuation,
        task_run_id,
        ..
    } = plan;
    let mut events =
        EventLog::open(config.events_path()).map_err(|_| "proposal history unavailable")?;
    let _writer = events
        .try_run_writer()
        .map_err(|_| "proposal writer unavailable")?;
    let calls = ModelCallStore::open(config.model_calls_path())
        .map_err(|_| "proposal accounting unavailable")?;
    destination.revalidate().map_err(|_| REFUSED)?;
    paths.revalidate().map_err(|_| REFUSED)?;
    let destination = Arc::new(destination.with_authorization_reference(&authorization));
    let prepared = prepared.with_proposal_destination(Arc::clone(&destination))?;
    let sink = crate::provider_cli::ProviderProgress::new(
        StreamReporter::new(std::io::sink()),
        std::io::stderr(),
    );
    let result = if messages {
        let transport = HttpAnthropicTransport::new(credentials)
            .map_err(|_| ProviderRunError::TransportBuild)?;
        #[cfg(test)]
        let transport = transport.allow_loopback_http_for_tests();
        prepared.run_with_anthropic_transport(transport, events, calls, sink)
    } else {
        let transport = HttpProviderTransport::new(credentials)
            .map_err(|_| ProviderRunError::TransportBuild)?;
        #[cfg(test)]
        let transport = transport.allow_loopback_http_for_tests();
        prepared.run_with_transport(transport, events, calls, sink)
    };
    if matches!(result, Err(ProviderRunError::DuplicateRunIdentity)) {
        return Err("source proposal identity already used".into());
    }
    let awaiting_projection = result
        .as_ref()
        .is_ok_and(|outcome| outcome.source_proposal_decision().is_some());
    let projected =
        crate::provider_cli::finish_with_projection(&config, result, || paths.revalidate());
    let outcome = projected.map_err(|error| match error.downcast_ref::<ProviderRunError>() {
        Some(ProviderRunError::Cancelled) => "source proposal cancelled",
        Some(ProviderRunError::Controller(
            steerbox::loop_controller::LoopControllerError::ModelAdapter(
                steerbox::model_adapter::ModelAdapterError::ResolvedBindingMismatch {
                    field: "proposal_destination",
                },
            ),
        )) => "proposal staging unconfirmed; inspect private files and billing; do not resend",
        _ if awaiting_projection => "state projection failed after proposal staging; do not resend",
        _ => "proposal or audit failed; check history, private files and billing; do not resend",
    })?;
    let decision = outcome
        .source_proposal_decision()
        .ok_or("no source proposal; human review required")?;
    paths
        .revalidate()
        .map_err(|_| "proposal scope changed after execution")?;
    let handoff_state = if task_handoff || task_continuation.is_some() {
        let history = EventLog::read_existing(config.events_path()).map_err(|_| {
            "proposal handoff state unavailable; inspect private files before retry"
        })?;
        let state = StateStore::rebuild(&history).map_err(|_| {
            "proposal handoff state unavailable; inspect private files before retry"
        })?;
        let run = state
            .task_run(&task_run_id)
            .ok_or("proposal handoff state unavailable; inspect private files before retry")?;
        if run.status != TaskRunStatus::Running || run.task_run_id != task_run_id {
            return Err(
                "proposal handoff state mismatch; inspect private files before retry".into(),
            );
        }
        let attempt = run
            .current_attempt_id
            .as_deref()
            .and_then(|id| run.attempt(id))
            .ok_or("proposal handoff state mismatch; inspect private files before retry")?;
        if task_continuation.as_ref().is_some_and(|target| {
            run.task_run_id != target.root_task_run_id
                || attempt.attempt_id != target.proposal_attempt_id
        }) {
            return Err(
                "proposal handoff state mismatch; inspect private files before retry".into(),
            );
        }
        if attempt.status != AttemptStatus::WaitingHuman {
            return Err(
                "proposal handoff state mismatch; inspect private files before retry".into(),
            );
        }
        Some((
            run.task_run_id.clone(),
            attempt.attempt_id.clone(),
            run.status,
            attempt.status,
        ))
    } else {
        None
    };
    destination
        .publish(decision)
        .map_err(|_| "private proposal delivery unconfirmed; inspect before retry")?;
    let mut result = json!({
        "status":"proposed", "written":false, "tests_run":false,
        "iterations":outcome.outcome.iterations, "decision_sha256":digest(decision.as_bytes()),
    });
    if let Some((task_run_id, attempt_id, task_status, attempt_status)) = handoff_state {
        if task_handoff {
            result["task_handoff"] = json!(true);
            if task_handoff_cycles > 1 {
                result["task_handoff_cycles"] = json!(task_handoff_cycles);
            }
        }
        if let Some(target) = &task_continuation {
            result["task_continuation"] = json!(true);
            result["parent_attempt_id"] = json!(target.parent_attempt_id);
            result["proposal_loop_run_id"] = json!(target.loop_run_id);
        }
        result["task_run_id"] = json!(task_run_id);
        result["task_run_status"] = json!(task_status);
        result["attempt_id"] = json!(attempt_id);
        result["attempt_status"] = json!(attempt_status);
    }
    Ok(result.to_string())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::{
        fs,
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        os::unix::fs::PermissionsExt,
        thread,
        time::{Duration, Instant},
    };
    use steerbox::http_transport::{CredentialError, ResolvedCredential};

    struct Resolver;

    impl CredentialResolver for Resolver {
        fn resolve(&self, reference: &str) -> Result<ResolvedCredential, CredentialError> {
            assert_eq!(reference, "env:SYNTHETIC");
            ResolvedCredential::bearer("unit-loopback-only")
        }
    }

    #[test]
    fn retain_task_execute_reports_state_derived_handoff_status() {
        const SOURCE: &str = "pub fn value() -> i32 { 1 }\n";
        let workspace_dir = tempfile::tempdir().unwrap();
        let workspace = workspace_dir.path().canonicalize().unwrap();
        fs::create_dir(workspace.join("src")).unwrap();
        fs::set_permissions(&workspace, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(workspace.join("src"), fs::Permissions::from_mode(0o700)).unwrap();
        let source = workspace.join("src/value.rs");
        fs::write(&source, SOURCE).unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o600)).unwrap();
        let source_digest = format!("sha256:{:x}", Sha256::digest(SOURCE.as_bytes()));

        fs::create_dir_all("/temp/steerbox").unwrap();
        let runtime_dir = tempfile::Builder::new()
            .prefix("retain-task-")
            .tempdir_in("/temp/steerbox")
            .unwrap();
        let runtime = runtime_dir.path().canonicalize().unwrap();
        let project_ref = runtime.file_name().unwrap().to_str().unwrap().to_owned();
        fs::create_dir(runtime.join(".steerbox")).unwrap();
        fs::set_permissions(runtime.join(".steerbox"), fs::Permissions::from_mode(0o700)).unwrap();
        let output_dir = tempfile::tempdir().unwrap();
        let output = output_dir.path().canonicalize().unwrap().join("out");
        fs::create_dir(&output).unwrap();
        fs::set_permissions(&output, fs::Permissions::from_mode(0o700)).unwrap();

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
        let config_path = runtime.join("config.json");
        fs::write(
            &config_path,
            json!({
                "schema_version":1, "project_ref":project_ref, "data_root":runtime,
                "model_profiles":[{
                    "model_id":"fixture-model", "provider":"openai",
                    "endpoint_protocol":"openai-compatible-chat",
                    "endpoint":endpoint, "auth_ref":"env:SYNTHETIC",
                    "capabilities":["text"]
                }]
            })
            .to_string(),
        )
        .unwrap();
        fs::set_permissions(&config_path, fs::Permissions::from_mode(0o600)).unwrap();

        let args = vec![
            config_path.display().to_string(),
            project_ref,
            "goal".into(),
            "loop-task".into(),
            "task-run".into(),
            "fixture-model".into(),
            "Propose one replacement".into(),
            "Inspect the value".into(),
            "--workspace".into(),
            workspace.display().to_string(),
            "--max-iterations".into(),
            "2".into(),
            "--share-source-with".into(),
            "openai".into(),
            "--source".into(),
            "src/value.rs".into(),
            source_digest.clone(),
            "--proposal-dir".into(),
            output.display().to_string(),
            "--retain-task".into(),
            "once".into(),
            "--credential-source".into(),
            "env".into(),
        ];
        let prepared = preflight(args.clone().into_iter()).unwrap();
        let preflight: Value = serde_json::from_str(&prepared).unwrap();
        let authorization = preflight["authorization_sha256"]
            .as_str()
            .unwrap()
            .to_owned();

        let workspace_text = workspace.display().to_string();
        let digest_for_server = source_digest.clone();
        let server = thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            for turn in 0..2 {
                let mut stream = loop {
                    assert!(Instant::now() < deadline, "missing loopback request {turn}");
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2))
                        }
                        Err(error) => panic!("loopback accept failed: {error}"),
                    }
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(&stream);
                let mut lines = reader.by_ref().take(32 * 1024).lines();
                assert!(lines.next().unwrap().unwrap().starts_with("POST /v1/"));
                let mut length = None;
                for line in lines {
                    let line = line.unwrap();
                    if line.is_empty() {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = Some(value.trim().parse::<usize>().unwrap());
                    }
                }
                let mut body = vec![0; length.unwrap()];
                reader.read_exact(&mut body).unwrap();
                let content = if turn == 0 {
                    json!({
                        "decision":"continue_observation", "summary":"Inspect value",
                        "action":{
                            "schema_version":1, "action_id":"inspect-value", "tool_id":"read_file",
                            "parameters":{"path":"src/value.rs"},
                            "path_scope":{"root":workspace_text, "allowed_paths":["src/value.rs"]},
                            "verification":{"verifier_tool_id":"file_write_verification",
                                "parameters":{"path":"src/value.rs","expected_sha256":digest_for_server}}
                        }
                    })
                } else {
                    json!({
                        "decision":"complete_loop", "summary":"Private proposal",
                        "action":{
                            "schema_version":1, "action_id":"proposal-1",
                            "tool_id":"propose_source_patch",
                            "parameters":{
                                "path":"src/value.rs", "expected":"{ 1 }", "replacement":"{ 2 }"
                            },
                            "path_scope":{"root":"/workspace", "allowed_paths":["src/value.rs"]},
                            "verification":{"verifier_tool_id":"preview_source",
                                "parameters":{"path":"src/value.rs"}}
                        }
                    })
                }
                .to_string();
                let wire = json!({
                    "id":format!("response-{turn}"), "model":"fixture-model",
                    "choices":[{"message":{"role":"assistant","content":content},"finish_reason":"stop"}],
                    "usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}
                })
                .to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{wire}",
                    wire.len()
                )
                .unwrap();
            }
        });

        let mut execute = args;
        execute.extend(["--authorize-proposal".into(), authorization]);
        let result = run_with(execute.into_iter(), Resolver).unwrap();
        server.join().unwrap();
        let result: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(result["status"], "proposed");
        assert_eq!(result["task_handoff"], true);
        assert_eq!(result["task_run_id"], "task-run");
        assert_eq!(result["task_run_status"], "running");
        assert_eq!(result["attempt_id"], "loop-task:attempt:1");
        assert_eq!(result["attempt_status"], "waiting_human");

        let events = EventLog::read_existing(runtime.join(".steerbox/events.jsonl")).unwrap();
        let state = StateStore::rebuild(&events).unwrap();
        let run = state.task_run("task-run").unwrap();
        assert_eq!(run.status, TaskRunStatus::Running);
        assert_eq!(
            run.attempt("loop-task:attempt:1").unwrap().status,
            AttemptStatus::WaitingHuman
        );
    }
}
