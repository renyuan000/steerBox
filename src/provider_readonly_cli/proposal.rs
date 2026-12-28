//! Explicit permission to send a bounded source set and receive one private proposal.
use super::*;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::sync::Arc;
use steerbox::event_log::EventLog;
use steerbox::http_transport::{
    valid_environment_reference, CredentialResolver, EnvironmentCredentialResolver,
    HttpAnthropicTransport, HttpProviderTransport,
};
use steerbox::loop_controller::source_patch::SourceFeedback;
use steerbox::provider_runner::ReadOnlyRuntimePathCheck;
use steerbox::recovery_input::proposal::ProposalDestination;
use steerbox::runtime_config::ANTHROPIC_MESSAGES_PROTOCOL;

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
    })
}

pub(crate) fn preflight(args: impl Iterator<Item = String>) -> Result<String, Box<dyn Error>> {
    let plan = prepare(args, false)?;
    Ok(json!({
        "status":"ready", "authorization_sha256":plan.digest, "max_calls":plan.max_calls,
        "source_files":plan.files, "reported_token_limit":plan.config.reported_token_limit,
        "credentials_checked":plan.credentials_checked, "history_checked":plan.history_checked, "network_used":false,
        "workspace_write_authorized":false,
    })
    .to_string())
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
    destination
        .publish(decision)
        .map_err(|_| "private proposal delivery unconfirmed; inspect before retry")?;
    Ok(json!({
        "status":"proposed", "written":false, "tests_run":false,
        "iterations":outcome.outcome.iterations, "decision_sha256":digest(decision.as_bytes()),
    })
    .to_string())
}
