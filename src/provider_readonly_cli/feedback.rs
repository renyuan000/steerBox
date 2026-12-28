//! Explicit same-root, tool-free source-feedback model call after a verified apply.
use super::*;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};
use steerbox::event_log::EventLog;
use steerbox::http_transport::{
    valid_environment_reference, CredentialResolver, EnvironmentCredentialResolver,
    HttpAnthropicTransport, HttpProviderTransport,
};
use steerbox::loop_controller::source_patch::SourceFeedback;
use steerbox::provider_runner::{
    source_feedback_target, BoundedSourceFeedbackProviderRun, ForegroundProviderRun,
    ProviderRunError, ProviderRunRequest,
};
use steerbox::runtime_config::ANTHROPIC_MESSAGES_PROTOCOL;
use steerbox::state_store::StateStore;

const REFUSED: &str = "source feedback scope refused";
const AUTHORIZATION: &str = "matching source feedback authorization required";
const CREDENTIAL_UNAVAILABLE: &str = "source feedback credential unavailable";
const CREDENTIAL_CHECK_PREFLIGHT_ONLY: &str = "credential check is preflight-only";
const APPLY_RESULT_KEYS: &[&str] = &[
    "status",
    "written",
    "bytes_verified",
    "tests_run",
    "verification_result",
    "verification_event_id",
    "verification_sequence",
    "before_sha256",
    "after_sha256",
    "state_projection",
    "loop_run_id",
    "task_run_id",
    "attempt_id",
    "parent_attempt_id",
    "model_feedback",
    "approval_sha256",
    "approval_request_id",
    "source_binding",
    "proposal_source",
];

#[derive(Default)]
struct Options {
    authorization: Option<String>,
    apply_result: Option<PathBuf>,
    workspace: Option<PathBuf>,
    provider: Option<String>,
    credentials: Option<CliCredentialResolver>,
    credential_check: bool,
    continue_task: bool,
}

struct Arguments {
    config_path: String,
    root_task_run_id: String,
    model_id: String,
    objective: String,
    observation: String,
    apply_result: PathBuf,
    workspace: PathBuf,
    provider: String,
    credentials: CliCredentialResolver,
    credential_check: bool,
    continue_task: bool,
    authorization: Option<String>,
}

struct Plan {
    config: RuntimeConfig,
    prepared: BoundedSourceFeedbackProviderRun,
    paths: steerbox::provider_runner::SourceFeedbackRuntimePathCheck,
    target: steerbox::provider_runner::SourceFeedbackTarget,
    feedback: SourceFeedback,
    apply_result_path: PathBuf,
    apply_result_sha256: String,
    digest: String,
    prompt_hash: String,
    workspace_ref: String,
    messages: bool,
    credentials_checked: bool,
    continue_task: bool,
}

fn digest(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}

fn parse(args: impl Iterator<Item = String>) -> Result<Arguments, &'static str> {
    let mut args = args;
    let config_path = args.next().ok_or(REFUSED)?;
    let root_task_run_id = args.next().ok_or(REFUSED)?;
    let apply_result = PathBuf::from(args.next().ok_or(REFUSED)?);
    let model_id = args.next().ok_or(REFUSED)?;
    let objective = args.next().ok_or(REFUSED)?;
    let observation = args.next().ok_or(REFUSED)?;
    if [&config_path, &root_task_run_id, &model_id, &objective]
        .iter()
        .any(|value| value.trim().is_empty())
    {
        return Err(REFUSED);
    }
    let mut options = Options {
        apply_result: Some(apply_result),
        ..Options::default()
    };
    while let Some(flag) = args.next() {
        let value = args.next().ok_or(REFUSED)?;
        match flag.as_str() {
            "--workspace" if options.workspace.is_none() => {
                let path = PathBuf::from(value);
                if !path.is_absolute() {
                    return Err(REFUSED);
                }
                options.workspace = Some(path);
            }
            "--share-source-with" if options.provider.is_none() => {
                if value.trim().is_empty() || value.starts_with("--") {
                    return Err(REFUSED);
                }
                options.provider = Some(value);
            }
            "--credential-source" if options.credentials.is_none() && value == "env" => {
                options.credentials = Some(CliCredentialResolver::Environment);
            }
            "--check-credential" if !options.credential_check && value == "once" => {
                options.credential_check = true;
            }
            "--continue-task" if !options.continue_task && value == "once" => {
                options.continue_task = true;
            }
            "--authorize-feedback" if options.authorization.is_none() => {
                options.authorization = Some(value);
            }
            _ => return Err(REFUSED),
        }
    }
    Ok(Arguments {
        config_path,
        root_task_run_id,
        model_id,
        objective,
        observation,
        apply_result: options.apply_result.ok_or(REFUSED)?,
        workspace: options.workspace.ok_or(REFUSED)?,
        provider: options.provider.ok_or(REFUSED)?,
        credentials: options.credentials.ok_or(AUTHORIZATION)?,
        credential_check: options.credential_check,
        continue_task: options.continue_task,
        authorization: options.authorization,
    })
}

fn read_apply_result(path: &Path) -> Result<(Value, SourceFeedback, String), &'static str> {
    const MAX_RESULT_BYTES: u64 = 64 * 1024;
    let file = std::fs::File::open(path).map_err(|_| REFUSED)?;
    let mut bytes = Vec::new();
    file.take(MAX_RESULT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| REFUSED)?;
    if bytes.len() as u64 > MAX_RESULT_BYTES {
        return Err(REFUSED);
    }
    let raw_digest = digest(&bytes);
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| REFUSED)?;
    let object = value.as_object().ok_or(REFUSED)?;
    if object
        .keys()
        .any(|key| !APPLY_RESULT_KEYS.contains(&key.as_str()))
    {
        return Err(REFUSED);
    }
    let feedback = SourceFeedback::from_result(&value).ok_or(REFUSED)?;
    let text = |field: &str| value.get(field).and_then(Value::as_str).ok_or(REFUSED);
    if text("status")? != "applied"
        || value.get("written") != Some(&json!(true))
        || value.get("bytes_verified") != Some(&json!(true))
        || value.get("tests_run") != Some(&json!(false))
        || text("state_projection")? != "updated"
        || text("source_binding")? != "verified_model_proposal"
        || text("loop_run_id")? != feedback.loop_run_id
        || text("task_run_id")? != feedback.task_run_id
        || text("attempt_id")? != feedback.attempt_id
        || text("before_sha256")? != feedback.before_sha256
        || text("after_sha256")? != feedback.after_sha256
        || text("verification_event_id")? != feedback.verification_event_id
        || value.get("verification_sequence").and_then(Value::as_u64)
            != Some(feedback.verification_sequence)
        || text("parent_attempt_id")?.trim().is_empty()
        || text("approval_sha256")?.trim().is_empty()
        || text("approval_request_id")?.trim().is_empty()
    {
        return Err(REFUSED);
    }
    let verification = value
        .get("verification_result")
        .and_then(Value::as_object)
        .ok_or(REFUSED)?;
    let expected_verification_id = format!("{}:step-1:source_bytes", feedback.loop_run_id);
    if verification.get("status").and_then(Value::as_str) != Some("passed")
        || verification.get("verification_id").and_then(Value::as_str)
            != Some(expected_verification_id.as_str())
        || verification
            .get("task_id")
            .and_then(Value::as_str)
            .is_none_or(|id| id.trim().is_empty())
        || verification.get("task_run_id").and_then(Value::as_str)
            != Some(feedback.task_run_id.as_str())
        || verification.get("attempt_id").and_then(Value::as_str)
            != Some(feedback.attempt_id.as_str())
        || verification.get("check_type").and_then(Value::as_str) != Some("source_bytes")
        || verification
            .get("command_or_evaluator_ref")
            .and_then(Value::as_str)
            != Some("source_readback_v1")
        || !verification
            .get("artifact_refs")
            .and_then(Value::as_array)
            .is_some_and(|refs| {
                refs.iter()
                    .any(|value| value.as_str() == Some(feedback.after_sha256.as_str()))
            })
    {
        return Err(REFUSED);
    }
    let source = value
        .get("proposal_source")
        .and_then(Value::as_object)
        .ok_or(REFUSED)?;
    for field in [
        "project_id",
        "loop_run_id",
        "task_run_id",
        "attempt_id",
        "model_call_id",
        "proposal_event_id",
        "terminal_event_id",
        "decision_sha256",
        "authorization_ref",
    ] {
        if source
            .get(field)
            .and_then(Value::as_str)
            .is_none_or(|value| value.trim().is_empty())
        {
            return Err(REFUSED);
        }
    }
    if source
        .get("proposal_sequence")
        .and_then(Value::as_u64)
        .is_none()
        || source
            .get("terminal_sequence")
            .and_then(Value::as_u64)
            .is_none()
        || source.get("byte_count").and_then(Value::as_u64).is_none()
        || source.get("task_run_id").and_then(Value::as_str) != Some(feedback.task_run_id.as_str())
    {
        return Err(REFUSED);
    }
    Ok((value, feedback, raw_digest))
}

fn prepare(args: impl Iterator<Item = String>, execute: bool) -> Result<Plan, &'static str> {
    let args = parse(args)?;
    if args.authorization.is_some() != execute
        || !matches!(args.credentials, CliCredentialResolver::Environment)
    {
        return Err(AUTHORIZATION);
    }
    if args.credential_check && execute {
        return Err(CREDENTIAL_CHECK_PREFLIGHT_ONLY);
    }
    let config = RuntimeConfig::load_bounded(&args.config_path)?;
    let (apply_result, feedback, apply_result_sha256) = read_apply_result(&args.apply_result)?;
    let target =
        source_feedback_target(&config, &args.workspace, &args.root_task_run_id, &feedback)
            .map_err(|_| REFUSED)?;
    if apply_result["parent_attempt_id"].as_str() != Some(target.proposal_attempt_id.as_str()) {
        return Err(REFUSED);
    }
    let source = apply_result["proposal_source"].as_object().ok_or(REFUSED)?;
    if source.get("project_id").and_then(Value::as_str) != Some(target.project_id.as_str())
        || source.get("loop_run_id").and_then(Value::as_str)
            != Some(target.proposal_loop_id.as_str())
        || source.get("task_run_id").and_then(Value::as_str)
            != Some(target.root_task_run_id.as_str())
        || source.get("attempt_id").and_then(Value::as_str)
            != Some(target.proposal_attempt_id.as_str())
    {
        return Err(REFUSED);
    }
    let observation = feedback
        .task_feedback_observation(&args.observation)
        .ok_or(REFUSED)?;
    let request = ProviderRunRequest {
        project_id: target.project_id.clone(),
        goal_id: target.goal_id.clone(),
        loop_run_id: target.feedback_loop_id.clone(),
        task_run_id: target.root_task_run_id.clone(),
        model_id: args.model_id.clone(),
        objective: args.objective.clone(),
        observation,
    };
    let profile = config
        .model_profiles
        .iter()
        .find(|profile| profile.model_id == args.model_id)
        .ok_or(REFUSED)?;
    if profile.provider != args.provider {
        return Err(REFUSED);
    }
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
    if args.credential_check {
        let reference = profile.auth_ref.as_deref().ok_or(CREDENTIAL_UNAVAILABLE)?;
        EnvironmentCredentialResolver
            .resolve(reference)
            .map_err(|_| CREDENTIAL_UNAVAILABLE)?;
        credentials_checked = true;
    }
    let prepared = ForegroundProviderRun::prepare_source_feedback(
        &config,
        request.clone(),
        &args.workspace,
        feedback.clone(),
    )
    .map_err(|_| REFUSED)?;
    let prepared = if args.continue_task {
        prepared.with_continue_task().map_err(|_| REFUSED)?
    } else {
        prepared
    };
    if prepared.target() != &target {
        return Err(REFUSED);
    }
    let workspace_ref = prepared.workspace_ref().ok_or(REFUSED)?;
    if workspace_ref != target.workspace_ref {
        return Err(REFUSED);
    }
    let paths = prepared
        .validate_runtime_paths(
            &config.events_path(),
            &config.model_calls_path(),
            Some(&config.state_path()),
        )
        .map_err(|_| REFUSED)?;
    let prompt_hash = prepared.feedback_prompt_hash().to_owned();
    let messages = profile.endpoint_protocol == ANTHROPIC_MESSAGES_PROTOCOL;
    let scope = json!({
        "contract":"source-feedback-task-v1",
        "config":config,
        "credentials":"env",
        "provider":args.provider,
        "model":args.model_id,
        "root_task_run_id":target.root_task_run_id,
        "project":target.project_id,
        "goal":target.goal_id,
        "task":target.task_id,
        "proposal_attempt_id":target.proposal_attempt_id,
        "apply_attempt_id":target.apply_attempt_id,
        "feedback_attempt_id":target.feedback_attempt_id,
        "feedback_loop_run_id":target.feedback_loop_id,
        "workspace":args.workspace,
        "workspace_ref":workspace_ref,
        "apply_result_sha256":apply_result_sha256,
        "feedback":feedback,
        "objective":args.objective,
        "observation":request.observation,
        "caller_observation":args.observation,
        "prompt":prompt_hash,
        "max_calls":1,
    });
    let mut scope = scope;
    if args.continue_task {
        scope["continue_task"] = json!("once");
    }
    let digest = digest(&serde_json::to_vec(&scope).map_err(|_| REFUSED)?);
    if execute && args.authorization.as_deref() != Some(digest.as_str()) {
        return Err(AUTHORIZATION);
    }
    Ok(Plan {
        config,
        prepared,
        paths,
        target,
        feedback,
        apply_result_path: args.apply_result,
        apply_result_sha256,
        digest,
        prompt_hash,
        workspace_ref,
        messages,
        credentials_checked,
        continue_task: args.continue_task,
    })
}

pub(crate) fn preflight(args: impl Iterator<Item = String>) -> Result<String, Box<dyn Error>> {
    let plan = prepare(args, false)?;
    let summary = json!({
        "status":"ready",
        "authorization_sha256":plan.digest,
        "max_calls":1,
        "source_files":0,
        "task_run_id":plan.target.root_task_run_id,
        "apply_attempt_id":plan.target.apply_attempt_id,
        "feedback_attempt_id":plan.target.feedback_attempt_id,
        "feedback_loop_run_id":plan.target.feedback_loop_id,
        "workspace_ref":plan.workspace_ref,
        "apply_result_sha256":plan.apply_result_sha256,
        "prompt_hash":plan.prompt_hash,
        "continue_task":plan.continue_task,
        "source_binding":"metadata_only",
        "credentials_checked":plan.credentials_checked,
        "network_used":false,
        "workspace_write_authorized":false,
    });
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
    let (_, current_feedback, current_digest) = read_apply_result(&plan.apply_result_path)?;
    if current_feedback != plan.feedback || current_digest != plan.apply_result_sha256 {
        return Err(REFUSED.into());
    }
    let config = plan.config;
    let prepared = plan.prepared;
    let paths = plan.paths;
    let target = plan.target;
    let mut events =
        EventLog::open(config.events_path()).map_err(|_| "feedback history unavailable")?;
    let _writer = events
        .try_run_writer()
        .map_err(|_| "feedback writer unavailable")?;
    let calls = ModelCallStore::open(config.model_calls_path())
        .map_err(|_| "feedback accounting unavailable")?;
    paths.revalidate().map_err(|_| REFUSED)?;
    let sink = crate::provider_cli::ProviderProgress::new(
        StreamReporter::new(std::io::sink()),
        std::io::stderr(),
    );
    let result = if plan.messages {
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
    let projected =
        crate::provider_cli::finish_with_projection(&config, result, || paths.revalidate());
    let outcome = projected.map_err(|error| match error.downcast_ref::<ProviderRunError>() {
        Some(ProviderRunError::Cancelled) => "source feedback cancelled",
        Some(ProviderRunError::IncompleteSourceFeedbackRun) => {
            "source feedback requires complete_loop with no action"
        }
        Some(ProviderRunError::Controller(
            steerbox::loop_controller::LoopControllerError::ModelAdapter(
                steerbox::model_adapter::ModelAdapterError::ResolvedBindingMismatch {
                    field: "workspace_ref",
                },
            ),
        )) => "feedback workspace changed; inspect history before retry",
        _ => "source feedback failed; check history and billing; do not resend",
    })?;
    paths
        .revalidate()
        .map_err(|_| "feedback scope changed after execution")?;
    let history = EventLog::read_existing(config.events_path())
        .map_err(|_| "feedback state unavailable after execution")?;
    let state =
        StateStore::rebuild(&history).map_err(|_| "feedback state unavailable after execution")?;
    let task = state
        .task_run(&target.root_task_run_id)
        .ok_or("feedback state mismatch after execution")?;
    let attempt = task
        .attempt(&target.feedback_attempt_id)
        .ok_or("feedback state mismatch after execution")?;
    if if plan.continue_task {
        !target.continuation_matches(&state)
    } else {
        !target.completion_matches(&state)
    } {
        return Err("feedback state mismatch after execution".into());
    }
    let result = json!({
        "status":"feedback_completed",
        "continue_task":plan.continue_task,
        "decision":outcome.outcome.decision,
        "iterations":outcome.outcome.iterations,
        "task_run_id":target.root_task_run_id,
        "proposal_attempt_id":target.proposal_attempt_id,
        "apply_attempt_id":target.apply_attempt_id,
        "feedback_attempt_id":target.feedback_attempt_id,
        "feedback_loop_run_id":target.feedback_loop_id,
        "task_run_status":task.status,
        "attempt_status":attempt.status,
        "verification_status":attempt.verification_status,
        "loop_status":outcome.loop_status,
        "workspace_ref":plan.workspace_ref,
        "prompt_hash":plan.prompt_hash,
        "apply_result_sha256":plan.apply_result_sha256,
        "source_binding":"metadata_only",
        "tools_used":false,
        "source_inspected":false,
    });
    Ok(result.to_string())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serde_json::json;
    use std::cell::Cell;
    use std::collections::BTreeMap;
    use std::fs;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};
    use steerbox::domain::{AttemptStatus, EventEnvelope, TaskRunStatus};
    use steerbox::http_transport::{CredentialError, ResolvedCredential};
    use steerbox::loop_controller::source_patch::{apply_scoped_in_task, review_scoped_in_task};
    use steerbox::provider_adapter::{ProviderTransport, TransportError, TransportResponse};
    use steerbox::provider_runner::{
        BoundedReadOnlyRunConfig, ForegroundProviderRun, ProviderRunRequest, SourceFeedbackTarget,
    };
    use steerbox::recovery_input::proposal::{ProposalDestination, ProposalSourceSelector};
    use steerbox::runtime_config::OPENAI_COMPATIBLE_CHAT_PROTOCOL;
    use steerbox::stream_reporter::StreamReporter;

    const SOURCE: &str = include_str!("../../docs/fixtures/empty-sum-v1/src/totals.rs");
    const TARGET: &str = "src/totals.rs";
    const EXPECTED: &str =
        "let mut total = i64::from(values[0]);\n    for &value in &values[1..] {";
    const REPLACEMENT: &str = "let mut total = 0_i64;\n    for &value in values {";
    const UNITS: &str = "src/units.rs";
    const SCALE: &str = "pub const SCALE: u32 = 10;\n";
    const ENV_REF: &str = "env:STEERBOX_FEEDBACK_TEST_ENV";

    fn source_decision() -> String {
        json!({
            "decision":"complete_loop", "summary":"fix empty sum",
            "action":{
                "schema_version":1, "action_id":"fix", "tool_id":"propose_source_patch",
                "parameters":{"path":TARGET, "expected":EXPECTED, "replacement":REPLACEMENT},
                "path_scope":{"root":"/workspace", "allowed_paths":[TARGET]},
                "verification":{"verifier_tool_id":"preview_source", "parameters":{"path":TARGET}}
            }
        })
        .to_string()
    }

    fn assert_no_source_bytes(text: &str) {
        for fragment in [
            "values[0]",
            "let mut total",
            "pub fn sum",
            "total +=",
            "0_i64",
            "pub const SCALE",
        ] {
            assert!(!text.contains(fragment), "source body leaked: {fragment}");
        }
    }

    struct ProposalScript {
        root: PathBuf,
        proposal: String,
        turn: Cell<u8>,
    }

    impl ProviderTransport for ProposalScript {
        fn send(
            &self,
            _: &str,
            _: Option<&str>,
            _: &str,
            _: Duration,
            streaming: bool,
        ) -> Result<TransportResponse, TransportError> {
            assert!(!streaming);
            let turn = self.turn.get();
            self.turn.set(turn + 1);
            let content = match turn {
                0 => json!({
                    "decision":"continue_observation", "summary":"Inspect sum",
                    "action":{
                        "schema_version":1, "action_id":"inspect-sum", "tool_id":"read_file",
                        "parameters":{"path":TARGET},
                        "path_scope":{"root":self.root, "allowed_paths":[TARGET]},
                        "verification":{"verifier_tool_id":"file_write_verification",
                            "parameters":{"path":TARGET, "expected_sha256":digest(SOURCE.as_bytes())}}
                    }
                })
                .to_string(),
                1 => self.proposal.clone(),
                _ => panic!("unexpected extra proposal request"),
            };
            let response = json!({
                "id":format!("response-{turn}"), "model":"fixture-model",
                "choices":[{"message":{"role":"assistant","content":content},"finish_reason":"stop"}],
                "usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}
            });
            Ok(TransportResponse::body(200, response.to_string()))
        }
    }

    struct Fixture {
        _runtime: tempfile::TempDir,
        _workspace_dir: tempfile::TempDir,
        _private: tempfile::TempDir,
        workspace: PathBuf,
        config_path: PathBuf,
        config: RuntimeConfig,
        apply_result_path: PathBuf,
        receipt: Value,
        feedback: SourceFeedback,
        target: SourceFeedbackTarget,
        listener: Option<TcpListener>,
    }

    struct EnvResolver;

    impl CredentialResolver for EnvResolver {
        fn resolve(&self, reference: &str) -> Result<ResolvedCredential, CredentialError> {
            assert_eq!(reference, ENV_REF);
            ResolvedCredential::bearer("unit-loopback-only")
        }
    }

    impl Fixture {
        fn new_with_response(endpoint: &str) -> Self {
            fs::create_dir_all("/temp/steerbox").unwrap();
            let runtime_dir = tempfile::Builder::new()
                .prefix("feedback-runtime-")
                .tempdir_in("/temp/steerbox")
                .unwrap();
            let runtime = runtime_dir.path().canonicalize().unwrap();
            let project_ref = runtime.file_name().unwrap().to_str().unwrap().to_owned();
            fs::create_dir(runtime.join(".steerbox")).unwrap();
            fs::set_permissions(runtime.join(".steerbox"), fs::Permissions::from_mode(0o700))
                .unwrap();
            let workspace_dir = tempfile::Builder::new()
                .prefix("feedback-workspace-")
                .tempdir_in("/temp/steerbox")
                .unwrap();
            let workspace = workspace_dir.path().canonicalize().unwrap();
            fs::create_dir(workspace.join("src")).unwrap();
            fs::set_permissions(&workspace, fs::Permissions::from_mode(0o700)).unwrap();
            fs::set_permissions(workspace.join("src"), fs::Permissions::from_mode(0o700)).unwrap();
            for (path, contents) in [(TARGET, SOURCE), (UNITS, SCALE)] {
                let file = workspace.join(path);
                fs::write(&file, contents).unwrap();
                fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
            }
            let private_root = tempfile::tempdir().unwrap();
            let private_dir = private_root.path().canonicalize().unwrap().join("out");
            fs::create_dir(&private_dir).unwrap();
            fs::set_permissions(&private_dir, fs::Permissions::from_mode(0o700)).unwrap();

            let config_path = runtime.join("config.json");
            fs::write(
                &config_path,
                json!({
                    "schema_version":1, "project_ref":project_ref,
                    "data_root":runtime, "reported_token_limit":100,
                    "model_profiles":[{
                        "model_id":"fixture-model", "provider":"openai-compatible",
                        "endpoint_protocol":OPENAI_COMPATIBLE_CHAT_PROTOCOL,
                        "endpoint":endpoint, "auth_ref":ENV_REF, "capabilities":["text"]
                    }]
                })
                .to_string(),
            )
            .unwrap();
            fs::set_permissions(&config_path, fs::Permissions::from_mode(0o600)).unwrap();
            let config = RuntimeConfig::load(&config_path).unwrap();
            let raw = source_decision();
            let prepared = ForegroundProviderRun::prepare_source_proposal(
                &config,
                ProviderRunRequest {
                    project_id: config.project_ref.clone(),
                    goal_id: "goal-propose".into(),
                    loop_run_id: "loop-propose".into(),
                    task_run_id: "task-propose".into(),
                    model_id: "fixture-model".into(),
                    objective: "Propose a fix for empty input".into(),
                    observation: "Inspect the sum function".into(),
                },
                BoundedReadOnlyRunConfig {
                    workspace: workspace.clone(),
                    allowed_paths: vec![TARGET.into(), UNITS.into()],
                    max_iterations: 2,
                },
                "openai-compatible",
                vec![digest(SOURCE.as_bytes()), digest(SCALE.as_bytes())],
            )
            .unwrap();
            let destination = Arc::new(
                ProposalDestination::prepare(&private_dir, &workspace, &config.data_root)
                    .unwrap()
                    .with_authorization_reference("synthetic-source-proposal-authorization"),
            );
            let prepared = prepared
                .with_proposal_destination(Arc::clone(&destination))
                .unwrap()
                .with_task_handoff()
                .unwrap();
            let outcome = prepared
                .run_with_transport(
                    ProposalScript {
                        root: workspace.clone(),
                        proposal: raw.clone(),
                        turn: Cell::new(0),
                    },
                    EventLog::open(config.events_path()).unwrap(),
                    ModelCallStore::open(config.model_calls_path()).unwrap(),
                    StreamReporter::new(Vec::new()),
                )
                .unwrap();
            destination
                .publish(outcome.source_proposal_decision().unwrap())
                .unwrap();
            let events = EventLog::read_existing(config.events_path()).unwrap();
            let started = events
                .iter()
                .find(|event| {
                    event.event_type == "loop_started"
                        && event.loop_run_id.as_deref() == Some("loop-propose")
                })
                .unwrap();
            let selector = ProposalSourceSelector {
                loop_run_id: started.loop_run_id.clone().unwrap(),
                task_run_id: started.task_run_id.clone().unwrap(),
                attempt_id: started.attempt_id.clone().unwrap(),
                directory: private_dir,
                authorization: "synthetic-source-proposal-authorization".into(),
            };
            let versions = BTreeMap::from([
                (TARGET.to_owned(), digest(SOURCE.as_bytes())),
                (UNITS.to_owned(), digest(SCALE.as_bytes())),
            ]);
            let review = review_scoped_in_task(
                &config_path,
                "task-propose",
                &selector.attempt_id,
                &workspace,
                &versions,
                selector.clone(),
                raw.as_bytes(),
            )
            .unwrap();
            let approval = review["approval_sha256"].as_str().unwrap().to_owned();
            let receipt = apply_scoped_in_task(
                &config_path,
                "task-propose",
                &selector.attempt_id,
                &workspace,
                &versions,
                selector.clone(),
                &approval,
                raw.as_bytes(),
            )
            .unwrap();
            let feedback = SourceFeedback::from_result(&receipt).unwrap();
            let target =
                source_feedback_target(&config, &workspace, "task-propose", &feedback).unwrap();
            let apply_result_path = private_root
                .path()
                .canonicalize()
                .unwrap()
                .join("apply-result.json");
            fs::write(&apply_result_path, serde_json::to_vec(&receipt).unwrap()).unwrap();
            fs::set_permissions(&apply_result_path, fs::Permissions::from_mode(0o600)).unwrap();
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let _ = listener;
            Self {
                _runtime: runtime_dir,
                _workspace_dir: workspace_dir,
                _private: private_root,
                workspace,
                config_path,
                config,
                apply_result_path,
                receipt,
                feedback,
                target,
                listener: Some(listener),
            }
        }

        fn new() -> Self {
            // Bind a loopback endpoint first, then rebuild with its exact URL.
            let probe = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let address = probe.local_addr().unwrap();
            drop(probe);
            let fixture = Self::new_with_response(&format!("http://{address}/v1"));
            // The listener above is intentionally replaced below with the configured port.
            let listener = TcpListener::bind(address).unwrap();
            Self {
                listener: Some(listener),
                ..fixture
            }
        }

        fn args(&self, authorization: Option<&str>, extra: &[&str]) -> Vec<String> {
            let mut args = vec![
                self.config_path.display().to_string(),
                "task-propose".into(),
                self.apply_result_path.display().to_string(),
                "fixture-model".into(),
                "Assess the verified source change and complete feedback.".into(),
                "Caller observation: metadata only".into(),
                "--workspace".into(),
                self.workspace.display().to_string(),
                "--share-source-with".into(),
                "openai-compatible".into(),
                "--credential-source".into(),
                "env".into(),
            ];
            if let Some(authorization) = authorization {
                args.push("--authorize-feedback".into());
                args.push(authorization.into());
            }
            args.extend(extra.iter().map(|value| (*value).to_owned()));
            args
        }

        fn preflight_digest(&self) -> String {
            let summary = preflight(self.args(None, &[]).into_iter()).unwrap();
            serde_json::from_str::<Value>(&summary).unwrap()["authorization_sha256"]
                .as_str()
                .unwrap()
                .to_owned()
        }
    }

    fn serve_one(
        listener: TcpListener,
        status: u16,
        content: String,
    ) -> thread::JoinHandle<String> {
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut lines = reader.by_ref().take(32 * 1024).lines();
            assert!(lines.next().unwrap().unwrap().starts_with("POST /v1/"));
            let mut length = None;
            let mut authorized = false;
            for line in lines {
                let line = line.unwrap();
                if line.is_empty() {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = Some(value.trim().parse::<usize>().unwrap());
                }
                if line.to_ascii_lowercase() == "authorization: bearer unit-loopback-only" {
                    authorized = true;
                }
            }
            assert!(authorized);
            let mut body = vec![0; length.unwrap()];
            reader.read_exact(&mut body).unwrap();
            let response = json!({
                "id":"response-feedback", "model":"fixture-model",
                "choices":[{"message":{"role":"assistant","content":content},
                    "finish_reason":"stop"}],
                "usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}
            });
            let bytes = response.to_string();
            let reason = if status == 200 {
                "OK"
            } else {
                "Internal Server Error"
            };
            write!(
                stream,
                "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                bytes.len(),
                bytes
            )
            .unwrap();
            stream.flush().unwrap();
            String::from_utf8(body).unwrap()
        })
    }

    fn no_call_server(listener: TcpListener) -> thread::JoinHandle<usize> {
        thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            let deadline = Instant::now() + Duration::from_millis(500);
            let mut calls = 0;
            while Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        calls += 1;
                        let _ = write!(
                            stream,
                            "HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                        );
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
            calls
        })
    }

    fn event_failure_state(fixture: &Fixture) {
        let events = EventLog::read_existing(fixture.config.events_path()).unwrap();
        assert!(!events
            .iter()
            .any(|event| event.event_type == "task_run_succeeded"));
        let state = StateStore::rebuild(&events).unwrap();
        let task = state.task_run("task-propose").unwrap();
        assert_ne!(task.status, TaskRunStatus::Succeeded);
        let apply = task.attempt("task-propose:attempt:2").unwrap();
        assert_eq!(apply.status, AttemptStatus::Succeeded);
        assert_eq!(apply.verification_status, "passed");
        assert!(events.iter().any(|event| {
            event.event_type == "source_bytes_verified"
                && event.attempt_id.as_deref() == Some("task-propose:attempt:2")
        }));
    }

    #[test]
    fn cli_accepts_legacy_source_verification_without_envelope_task_id() {
        let fixture = Fixture::new();
        let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
        let verified = events
            .iter_mut()
            .find(|event| event.event_type == "source_bytes_verified")
            .unwrap();
        assert_eq!(verified.task_id.as_deref(), Some("task-propose"));
        verified.task_id = None;
        write_events(&fixture, &events);
        let summary = preflight(fixture.args(None, &[]).into_iter()).unwrap();
        let value: Value = serde_json::from_str(&summary).unwrap();
        assert_eq!(value["status"], "ready");
        assert_eq!(value["task_run_id"], "task-propose");
        assert_eq!(value["feedback_attempt_id"], "task-propose:attempt:3");
    }

    #[test]
    fn cli_preflight_and_execute_succeed_with_loopback_http() {
        let mut fixture = Fixture::new();
        let baseline = EventLog::read_existing(fixture.config.events_path()).unwrap();
        let baseline_state = StateStore::rebuild(&baseline).unwrap();
        let baseline_task = baseline_state.task_run("task-propose").unwrap();
        assert_eq!(baseline_task.status, TaskRunStatus::Running);
        assert_eq!(baseline_task.attempts.len(), 2);
        let listener = fixture.listener.take().unwrap();
        let summary = preflight(fixture.args(None, &[]).into_iter()).unwrap();
        let preflight_value: Value = serde_json::from_str(&summary).unwrap();
        assert_eq!(preflight_value["status"], "ready");
        assert_eq!(preflight_value["max_calls"], 1);
        assert_eq!(preflight_value["source_files"], 0);
        assert_eq!(preflight_value["source_binding"], "metadata_only");
        assert_eq!(
            preflight_value["workspace_ref"],
            fixture.target.workspace_ref
        );
        assert_eq!(
            preflight_value["feedback_loop_run_id"],
            "task-propose-source-feedback-3"
        );
        assert_eq!(
            preflight_value["feedback_attempt_id"],
            "task-propose:attempt:3"
        );
        assert_eq!(preflight_value["network_used"], false);
        assert_eq!(preflight_value["workspace_write_authorized"], false);
        let authorization = preflight_value["authorization_sha256"]
            .as_str()
            .unwrap()
            .to_owned();
        let server = serve_one(
            listener,
            200,
            json!({"decision":"complete_loop","summary":"Verified; no action."}).to_string(),
        );
        let output = run_with(
            fixture.args(Some(&authorization), &[]).into_iter(),
            EnvResolver,
        )
        .unwrap();
        let body = server.join().unwrap();
        assert_no_source_bytes(&body);
        assert!(body.contains("steerbox-source-feedback-task-observation:1"));
        assert!(body.contains(TARGET));
        assert!(body.contains(&fixture.feedback.verification_event_id));
        assert!(body.contains(&fixture.feedback.after_sha256));
        let result: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(result["status"], "feedback_completed");
        assert_eq!(result["decision"], "complete_loop");
        assert_eq!(result["iterations"], 1);
        assert_eq!(result["task_run_id"], "task-propose");
        assert_eq!(
            result["proposal_attempt_id"],
            fixture.target.proposal_attempt_id
        );
        assert_eq!(result["apply_attempt_id"], "task-propose:attempt:2");
        assert_eq!(result["feedback_attempt_id"], "task-propose:attempt:3");
        assert_eq!(
            result["feedback_loop_run_id"],
            "task-propose-source-feedback-3"
        );
        assert_eq!(result["task_run_status"], "succeeded");
        assert_eq!(result["attempt_status"], "succeeded");
        assert_eq!(result["loop_status"], "completed");
        assert_eq!(result["tools_used"], false);
        assert_eq!(result["source_inspected"], false);
        assert_eq!(result["source_binding"], "metadata_only");
        assert_eq!(result["workspace_ref"], fixture.target.workspace_ref);
        assert_eq!(
            result["apply_result_sha256"],
            *preflight_value["apply_result_sha256"].as_str().unwrap()
        );
        assert_no_source_bytes(&output);
        assert_no_source_bytes(&fs::read_to_string(&fixture.apply_result_path).unwrap());
        let events = EventLog::read_existing(fixture.config.events_path()).unwrap();
        let state = StateStore::rebuild(&events).unwrap();
        assert!(fixture.target.completion_matches(&state));
        let task = state.task_run("task-propose").unwrap();
        assert_eq!(task.status, TaskRunStatus::Succeeded);
        assert_eq!(task.attempts.len(), 3);
        assert_eq!(task.attempts[1].status, AttemptStatus::Succeeded);
        assert_eq!(task.attempts[1].verification_status, "passed");
        assert_eq!(task.attempts[2].status, AttemptStatus::Succeeded);
        assert_eq!(
            task.attempts[2].evidence_refs,
            task.attempts[2]
                .evidence_refs
                .iter()
                .cloned()
                .collect::<Vec<_>>()
        );
        assert!(task.attempts[2]
            .evidence_refs
            .contains(&fixture.feedback.verification_event_id));
        assert_eq!(
            events
                .iter()
                .filter(|event| {
                    event.event_type == "model_call_started"
                        && event.loop_run_id.as_deref() == Some("task-propose-source-feedback-3")
                })
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| event.event_type == "task_run_succeeded")
                .count(),
            1
        );
        let state_file = StateStore::load(fixture.config.state_path()).unwrap();
        assert_eq!(state_file, state);
        let mut log = EventLog::open(fixture.config.events_path()).unwrap();
        assert!(log.try_run_writer().is_ok());
        assert_no_source_bytes(&String::from_utf8_lossy(
            &fs::read(fixture.config.events_path()).unwrap(),
        ));
        assert_no_source_bytes(&String::from_utf8_lossy(
            &fs::read(fixture.config.state_path()).unwrap(),
        ));
        let duplicate = run_with(
            fixture.args(Some(&authorization), &[]).into_iter(),
            EnvResolver,
        );
        assert!(duplicate.is_err());
        assert_eq!(
            EventLog::read_existing(fixture.config.events_path())
                .unwrap()
                .len(),
            events.len()
        );
    }

    #[test]
    fn cli_action_non_complete_and_provider_failures_do_not_succeed_or_retry() {
        for case in 0..3 {
            let mut fixture = Fixture::new();
            let listener = fixture.listener.take().unwrap();
            let authorization = fixture.preflight_digest();
            let (status, content) = match case {
                0 => {
                    let action = json!({
                        "decision":"continue_observation", "summary":"Inspect source",
                        "action":{
                            "schema_version":1, "action_id":"inspect", "tool_id":"read_file",
                            "parameters":{"path":TARGET},
                            "path_scope":{"root":fixture.workspace, "allowed_paths":[TARGET]},
                            "verification":{"verifier_tool_id":"file_write_verification",
                                "parameters":{"path":TARGET, "expected_sha256":digest(SOURCE.as_bytes())}}
                        }
                    })
                    .to_string();
                    (200, action)
                }
                1 => (
                    200,
                    json!({"decision":"request_human", "summary":"Need help."}).to_string(),
                ),
                _ => (500, String::new()),
            };
            let server = serve_one(listener, status, content);
            let result = run_with(
                fixture.args(Some(&authorization), &[]).into_iter(),
                EnvResolver,
            );
            assert!(result.is_err(), "unexpected success for case {case}");
            let _ = server.join().unwrap();
            event_failure_state(&fixture);
            let events = EventLog::read_existing(fixture.config.events_path()).unwrap();
            assert_eq!(
                events
                    .iter()
                    .filter(|event| {
                        event.event_type == "model_call_started"
                            && event.loop_run_id.as_deref()
                                == Some("task-propose-source-feedback-3")
                    })
                    .count(),
                1
            );
            let retry = run_with(
                fixture.args(Some(&authorization), &[]).into_iter(),
                EnvResolver,
            );
            assert!(retry.is_err());
            assert_eq!(
                EventLog::read_existing(fixture.config.events_path())
                    .unwrap()
                    .len(),
                events.len()
            );
            event_failure_state(&fixture);
        }
    }

    #[test]
    fn cli_cancel_and_pause_prevent_model_calls_and_success() {
        use steerbox::user_command_inbox::{CommandKind, UserCommand, UserCommandInbox};
        for (kind, expected) in [
            (CommandKind::Cancel, steerbox::domain::LoopStatus::Cancelled),
            (CommandKind::Pause, steerbox::domain::LoopStatus::Paused),
        ] {
            let mut fixture = Fixture::new();
            let listener = fixture.listener.take().unwrap();
            let server = no_call_server(listener);
            let authorization = fixture.preflight_digest();
            let command = UserCommand::new(
                "feedback-command",
                "operator",
                &fixture.target.project_id,
                &fixture.target.goal_id,
                "task-propose",
                &fixture.target.feedback_loop_id,
                kind,
                "correlation",
                json!({}),
            )
            .unwrap();
            UserCommandInbox::open(fixture.config.commands_path())
                .submit(command)
                .unwrap();
            let result = run_with(
                fixture.args(Some(&authorization), &[]).into_iter(),
                EnvResolver,
            );
            assert!(result.is_err());
            assert_eq!(server.join().unwrap(), 0);
            event_failure_state(&fixture);
            let events = EventLog::read_existing(fixture.config.events_path()).unwrap();
            let state = StateStore::rebuild(&events).unwrap();
            assert_eq!(
                state
                    .loop_run(&fixture.target.feedback_loop_id)
                    .unwrap()
                    .status,
                expected
            );
            let retry = run_with(
                fixture.args(Some(&authorization), &[]).into_iter(),
                EnvResolver,
            );
            assert!(retry.is_err());
            assert_eq!(
                EventLog::read_existing(fixture.config.events_path())
                    .unwrap()
                    .len(),
                events.len()
            );
            assert!(!events
                .iter()
                .any(|event| event.event_type == "model_call_started"
                    && event.loop_run_id.as_deref() == Some("task-propose-source-feedback-3")));
        }
    }

    fn write_events(fixture: &Fixture, events: &[EventEnvelope]) {
        let mut bytes = Vec::new();
        for event in events {
            serde_json::to_writer(&mut bytes, event).unwrap();
            bytes.push(b'\n');
        }
        fs::write(fixture.config.events_path(), bytes).unwrap();
    }

    #[test]
    fn cli_rejects_hardened_apply_chain_identity_and_loop_mismatches() {
        for case in 0..7 {
            let fixture = Fixture::new();
            let mut args = fixture.args(None, &[]);
            match case {
                0 => args[1] = "other-task".into(),
                1 => {
                    let mut stale = fixture.receipt.clone();
                    stale["parent_attempt_id"] = json!("other-parent");
                    fs::write(
                        &fixture.apply_result_path,
                        serde_json::to_vec(&stale).unwrap(),
                    )
                    .unwrap();
                }
                2 => {
                    let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
                    let claim = events
                        .iter_mut()
                        .find(|event| {
                            event.event_type == "loop_started"
                                && event.loop_run_id.as_deref()
                                    == Some("task-propose-source-apply-2")
                        })
                        .unwrap();
                    claim.payload["source_apply"]["child_attempt_id"] =
                        json!("other-apply-attempt");
                    write_events(&fixture, &events);
                }
                3 => {
                    let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
                    let finished = events
                        .iter_mut()
                        .find(|event| {
                            event.event_type == "attempt_finished"
                                && event.attempt_id.as_deref() == Some("task-propose:attempt:2")
                        })
                        .unwrap();
                    finished.payload["evidence_refs"] = json!([]);
                    write_events(&fixture, &events);
                }
                4 => {
                    let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
                    let verified = events
                        .iter_mut()
                        .find(|event| event.event_type == "source_bytes_verified")
                        .unwrap();
                    verified.payload["verification_result"]["verification_id"] =
                        json!("other:verification");
                    write_events(&fixture, &events);
                }
                5 => {
                    let mut events = EventLog::read_existing(fixture.config.events_path()).unwrap();
                    let next = events
                        .iter()
                        .filter_map(|event| event.sequence_no)
                        .max()
                        .unwrap()
                        + 1;
                    let started = events
                        .iter()
                        .find(|event| {
                            event.event_type == "loop_started"
                                && event.loop_run_id.as_deref()
                                    == Some("task-propose-source-apply-2")
                        })
                        .unwrap()
                        .clone();
                    let completed = events
                        .iter()
                        .find(|event| {
                            event.event_type == "loop_completed"
                                && event.loop_run_id.as_deref()
                                    == Some("task-propose-source-apply-2")
                        })
                        .unwrap()
                        .clone();
                    let mut extra_start = started;
                    extra_start.event_id = "extra-loop:started".into();
                    extra_start.aggregate_id = "extra-loop".into();
                    extra_start.correlation_id = "extra-loop".into();
                    extra_start.loop_run_id = Some("extra-loop".into());
                    extra_start.sequence_no = Some(next);
                    extra_start.payload = json!({"status":"running"});
                    let mut extra_completed = completed;
                    extra_completed.event_id = "extra-loop:completed".into();
                    extra_completed.aggregate_id = "extra-loop".into();
                    extra_completed.correlation_id = "extra-loop".into();
                    extra_completed.loop_run_id = Some("extra-loop".into());
                    extra_completed.sequence_no = Some(next + 1);
                    extra_completed.payload = json!({"status":"completed"});
                    events.push(extra_start);
                    events.push(extra_completed);
                    write_events(&fixture, &events);
                }
                _ => {
                    let mut stale = fixture.receipt.clone();
                    stale["loop_run_id"] = json!("task-propose-source-apply-9");
                    stale["model_feedback"]["loop_run_id"] = json!("task-propose-source-apply-9");
                    stale["verification_result"]["verification_id"] =
                        json!("task-propose-source-apply-9:step-1:source_bytes");
                    fs::write(
                        &fixture.apply_result_path,
                        serde_json::to_vec(&stale).unwrap(),
                    )
                    .unwrap();
                }
            }
            assert!(
                preflight(args.into_iter()).is_err(),
                "accepted hardened mismatch case {case}"
            );
        }
        let fixture = Fixture::new();
        let mut config: Value =
            serde_json::from_slice(&fs::read(&fixture.config_path).unwrap()).unwrap();
        config["reported_token_limit"] = json!(50);
        fs::write(&fixture.config_path, config.to_string()).unwrap();
        assert!(preflight(fixture.args(None, &[]).into_iter()).is_err());
    }

    #[test]
    fn cli_rejects_wrong_authorization_occupancy_and_credential_gate_without_writes() {
        let fixture = Fixture::new();
        let events_before = fs::read(fixture.config.events_path()).unwrap();
        let state_before = fs::read(fixture.config.state_path()).unwrap();
        let wrong = format!("sha256:{}", "0".repeat(64));
        assert!(run_with(fixture.args(Some(&wrong), &[]).into_iter(), EnvResolver,).is_err());
        assert_eq!(
            fs::read(fixture.config.events_path()).unwrap(),
            events_before
        );
        assert_eq!(fs::read(fixture.config.state_path()).unwrap(), state_before);
        let authorization = fixture.preflight_digest();
        assert!(run_with(
            fixture
                .args(Some(&authorization), &["--check-credential", "once"])
                .into_iter(),
            EnvResolver,
        )
        .is_err());
        assert_eq!(
            fs::read(fixture.config.events_path()).unwrap(),
            events_before
        );
        assert_eq!(fs::read(fixture.config.state_path()).unwrap(), state_before);
        assert!(preflight(
            fixture
                .args(None, &["--check-credential", "once"])
                .into_iter()
        )
        .is_err());
        // A stale/mutated receipt is rejected before any provider call or write.
        let mut stale = fixture.receipt.clone();
        stale["after_sha256"] = json!(format!("sha256:{}", "1".repeat(64)));
        fs::write(
            &fixture.apply_result_path,
            serde_json::to_vec(&stale).unwrap(),
        )
        .unwrap();
        assert!(preflight(fixture.args(None, &[]).into_iter()).is_err());
        assert!(run_with(
            fixture.args(Some(&authorization), &[]).into_iter(),
            EnvResolver,
        )
        .is_err());
        assert_eq!(
            fs::read(fixture.config.events_path()).unwrap(),
            events_before
        );
        assert_eq!(fs::read(fixture.config.state_path()).unwrap(), state_before);
    }
}
