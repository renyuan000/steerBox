//! Bounded Markdown CLI: offline preparation or one explicitly authorized run.

mod refusal;

use crate::CliCredentialResolver;
use std::{
    error::Error,
    fs,
    path::{Component, Path, PathBuf},
};
use steerbox::domain::HumanSteeringMode;
use steerbox::event_log::EventLog;
use steerbox::loop_controller::LoopControllerError;
use steerbox::model_call_store::ModelCallStore;
use steerbox::provider_runner::{
    BoundedMarkdownProviderRun, BoundedMarkdownRunConfig, ForegroundProviderRun,
    MarkdownRuntimePathCheck, ProviderRunError, ProviderRunOutcome, ProviderRunRequest,
};
use steerbox::runtime_config::RuntimeConfig;
use steerbox::state_store::StateStore;
use steerbox::stream_reporter::{ProgressEvent, ProgressSink, StreamReporter};
use steerbox::user_command_inbox::{CommandKind, UserCommand, UserCommandInbox};

const INVALID: &str = "invalid preflight-markdown arguments";
const CHECK_FAILED: &str = "preflight-markdown scope or runtime check failed";
const EXECUTION_FAILED: &str = "provider-markdown execution failed; audit or workspace may have changed; no automatic rollback";
const PROJECTION_FAILED: &str = "provider-markdown state projection failed; audit or workspace may have changed; no automatic rollback";

fn execution_failure(error: &ProviderRunError, projection_failed: bool) -> String {
    let (original, close) = match error {
        ProviderRunError::MarkdownRunAndCloseFailed {
            original_error,
            close_error,
        } => (original_error.as_ref(), Some(close_error.as_ref())),
        other => (other, None),
    };
    let close_failed = close.is_some();
    let interrupt = match close {
        Some(LoopControllerError::ObservationAndCloseFailed { original_error, .. }) => {
            Some(original_error.as_ref())
        }
        other => other,
    };
    let detail = match interrupt {
        Some(LoopControllerError::InterruptWaitingHuman) => {
            " interrupt=waiting_human side_effect_state=side_effect_uncertain"
        }
        Some(LoopControllerError::InterruptAuditIncomplete) => " interrupt=audit_incomplete",
        _ => "",
    };
    if let ProviderRunError::Controller(controller) = original {
        if let Some((cause, secondary)) = refusal::compound_failure(controller) {
            return format!(
                "{EXECUTION_FAILED}; cause={cause} secondary={secondary} close_failed={close_failed} projection_failed={projection_failed}{detail}"
            );
        }
    }
    if !close_failed
        && !projection_failed
        && !matches!(
            original,
            ProviderRunError::Cancelled | ProviderRunError::IncompleteMarkdownRun
        )
    {
        return EXECUTION_FAILED.into();
    }
    let cause = match original {
        ProviderRunError::Cancelled => "cancelled",
        ProviderRunError::TransportBuild => "transport_build",
        ProviderRunError::IncompleteMarkdownRun => "incomplete_decision",
        ProviderRunError::Controller(LoopControllerError::BudgetExhausted(_)) => "budget_exhausted",
        ProviderRunError::Controller(LoopControllerError::ReportedTokenBudget(_)) => "token_budget",
        ProviderRunError::Controller(LoopControllerError::Paused) => "paused",
        ProviderRunError::Controller(LoopControllerError::WorkspaceToolExecution(_)) => {
            "workspace_action"
        }
        ProviderRunError::Controller(LoopControllerError::MarkdownActionRejected { .. }) => {
            "markdown_action_rejected"
        }
        ProviderRunError::Controller(LoopControllerError::PolicyDenied { .. }) => "policy_denied",
        ProviderRunError::Controller(LoopControllerError::StopConditionAuditFailed { .. }) => {
            "stop_audit"
        }
        _ => "execution",
    };
    format!(
        "{EXECUTION_FAILED}; cause={cause} close_failed={close_failed} projection_failed={projection_failed}{detail}"
    )
}

#[test]
fn waiting_for_human_survives_settlement_and_projection_failure() {
    for nested in [false, true] {
        let waiting = LoopControllerError::InterruptWaitingHuman;
        let close = if nested {
            LoopControllerError::ObservationAndCloseFailed {
                original_error: Box::new(waiting),
                close_error: Box::new(LoopControllerError::WorkspaceToolExecution(
                    "private".into(),
                )),
            }
        } else {
            waiting
        };
        let error = ProviderRunError::MarkdownRunAndCloseFailed {
            original_error: Box::new(ProviderRunError::IncompleteMarkdownRun),
            close_error: Box::new(close),
        };
        for projection in [false, true] {
            assert_eq!(
                execution_failure(&error, projection),
                format!("{EXECUTION_FAILED}; cause=incomplete_decision close_failed=true projection_failed={projection} interrupt=waiting_human side_effect_state=side_effect_uncertain")
            );
        }
    }
}

struct Arguments {
    config_path: String,
    request: ProviderRunRequest,
    workspace: PathBuf,
    paths: Vec<String>,
    credentials: CliCredentialResolver,
    source_digest: Option<String>,
    append_only: bool,
    feedback: bool,
    draft_correction: bool,
    draft_correction_model: Option<String>,
    fallback_model: Option<String>,
    repair: Option<(String, String)>,
    snapshot_once: bool,
    stdin_commands: bool,
}

fn parse(
    mut args: impl Iterator<Item = String>,
    executing: bool,
) -> Result<Arguments, &'static str> {
    let invalid = if executing {
        "invalid provider-markdown arguments"
    } else {
        INVALID
    };
    let config_path = args.next().ok_or(invalid)?;
    let request = ProviderRunRequest {
        project_id: args.next().ok_or(invalid)?,
        goal_id: args.next().ok_or(invalid)?,
        loop_run_id: args.next().ok_or(invalid)?,
        task_run_id: args.next().ok_or(invalid)?,
        model_id: args.next().ok_or(invalid)?,
        objective: args.next().ok_or(invalid)?,
        observation: args.next().ok_or(invalid)?,
    };
    let mut workspace = None;
    let mut paths = Vec::new();
    let mut authorized = false;
    let mut credentials = None;
    let mut source_digest = None;
    let mut append_only = false;
    let mut feedback = false;
    let mut draft_correction = false;
    let mut draft_correction_model = None;
    let mut fallback_model = None;
    let mut repair_loop = None;
    let mut repair_task = None;
    let mut repair_authorized = false;
    let mut snapshot_once = false;
    let mut stdin_commands = false;
    while let Some(flag) = args.next() {
        let value = args.next().ok_or(invalid)?;
        match flag.as_str() {
            "--workspace" if workspace.is_none() && Path::new(&value).is_absolute() => {
                workspace = Some(PathBuf::from(value));
            }
            "--path" if paths.len() < 256 => {
                let relative = Path::new(&value);
                let normalized: PathBuf = relative.components().collect();
                if value.is_empty()
                    || value.starts_with("--")
                    || value.contains('\\')
                    || value.chars().any(char::is_control)
                    || !(value.ends_with(".md") || value.ends_with(".markdown"))
                    || !relative
                        .components()
                        .all(|part| matches!(part, Component::Normal(_)))
                    || normalized.as_os_str() != relative.as_os_str()
                    || paths.contains(&value)
                {
                    return Err(invalid);
                }
                paths.push(value);
            }
            "--authorize-markdown" if executing && !authorized && value == "once" => {
                authorized = true;
            }
            "--append-only" if executing && !append_only && value == "once" => {
                append_only = true;
            }
            "--authorize-feedback" if executing && !feedback && value == "once" => {
                feedback = true;
            }
            "--authorize-draft-correction" if executing && !draft_correction && value == "once" => {
                draft_correction = true;
            }
            "--draft-correction-model" | "--check-draft-model"
                if executing == (flag == "--draft-correction-model")
                    && draft_correction_model.is_none()
                    && !value.trim().is_empty()
                    && !value.starts_with("--") =>
            {
                draft_correction_model = Some(value);
            }
            "--fallback-model"
                if fallback_model.is_none()
                    && !value.trim().is_empty()
                    && !value.starts_with("--")
                    && value != request.model_id =>
            {
                fallback_model = Some(value);
            }
            "--repair-loop" if executing && repair_loop.is_none() => repair_loop = Some(value),
            "--repair-task" if executing && repair_task.is_none() => repair_task = Some(value),
            "--authorize-repair" if executing && !repair_authorized && value == "once" => {
                repair_authorized = true;
            }
            "--authorize-snapshot" if executing && !snapshot_once && value == "once" => {
                snapshot_once = true;
            }
            "--stdin-commands" if executing && !stdin_commands && value == "once" => {
                stdin_commands = true;
            }
            "--credential-source" if executing && credentials.is_none() && value == "env" => {
                credentials = Some(CliCredentialResolver::Environment);
            }
            "--authorize-source-sha256"
                if executing
                    && source_digest.is_none()
                    && value.len() == 64
                    && value
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) =>
            {
                source_digest = Some(value);
            }
            _ => return Err(invalid),
        }
    }
    if paths.is_empty()
        || (executing && !authorized)
        || (append_only && (paths.len() != 1 || source_digest.is_some() || feedback))
        || (source_digest.is_some() && paths.len() != 1)
        || (draft_correction && (source_digest.is_none() || feedback))
        || (draft_correction_model.is_some()
            && (paths.len() != 1 || (executing && !draft_correction)))
        || (snapshot_once && source_digest.is_none())
    {
        return Err(invalid);
    }
    let repair = match (repair_loop, repair_task, repair_authorized) {
        (None, None, false) => None,
        (Some(parent_loop), Some(parent_task), true)
            if source_digest.is_some()
                && !feedback
                && !draft_correction
                && [&parent_loop, &parent_task]
                    .iter()
                    .all(|id| !id.trim().is_empty() && !id.starts_with("--")) =>
        {
            Some((parent_loop, parent_task))
        }
        _ => return Err(invalid),
    };
    if fallback_model.is_some()
        && (feedback || draft_correction || draft_correction_model.is_some() || repair.is_some())
    {
        return Err(invalid);
    }
    Ok(Arguments {
        config_path,
        request,
        workspace: workspace.ok_or(invalid)?,
        paths,
        credentials: credentials.unwrap_or(CliCredentialResolver::Unconfigured),
        source_digest,
        append_only,
        feedback,
        draft_correction,
        draft_correction_model,
        fallback_model,
        repair,
        snapshot_once,
        stdin_commands,
    })
}

pub fn preflight(args: impl Iterator<Item = String>) -> Result<String, Box<dyn Error>> {
    let args = parse(args, false)?;
    // Config errors can contain input text. Do not forward them to the terminal.
    let config = RuntimeConfig::load(args.config_path)
        .map_err(|_| "invalid preflight-markdown configuration")?;
    let prepared = ForegroundProviderRun::prepare_markdown(
        &config,
        args.request,
        BoundedMarkdownRunConfig {
            workspace: args.workspace.clone(),
            allowed_paths: args.paths,
            checkpoint_path: config.checkpoints_path(),
            trace_path: config.traces_path(),
            side_effect_path: config.side_effects_path(),
            approved: false,
            human_steering_mode: HumanSteeringMode::HumanSteerableLoop,
        },
    )
    .map_err(|_| CHECK_FAILED)?;
    let events_path = config.events_path();
    prepared
        .validate_runtime_paths(
            &events_path,
            &config.model_calls_path(),
            Some(&config.state_path()),
        )
        .map_err(|_| CHECK_FAILED)?;
    // Keep the runner's no-symlink and inode checks above: canonicalization alone
    // would conceal symlinks. This extra separation is CLI policy, not a permit.
    validate_separation(&args.workspace, &events_path).map_err(|_| CHECK_FAILED)?;
    let mut result = String::from("preflight=passed scope=markdown execution=disabled credentials=not_checked transport=not_checked history=not_checked");
    if let Some(model_id) = args.draft_correction_model {
        prepared
            .check_draft_model(&config, &model_id)
            .map_err(|_| CHECK_FAILED)?;
        result.push_str(" draft_model=checked");
    }
    if let Some(model_id) = args.fallback_model {
        prepared
            .check_fallback_model(&config, &model_id)
            .map_err(|_| CHECK_FAILED)?;
        result.push_str(" fallback_model=checked");
    }
    Ok(result)
}

fn validate_separation(workspace: &Path, events_path: &Path) -> Result<(), Box<dyn Error>> {
    let workspace = fs::canonicalize(workspace)?;
    let runtime = fs::canonicalize(events_path.parent().ok_or(CHECK_FAILED)?)?;
    if workspace.starts_with(&runtime) || runtime.starts_with(&workspace) {
        return Err(CHECK_FAILED.into());
    }
    Ok(())
}

fn revalidate(
    paths: &MarkdownRuntimePathCheck,
    _workspace: &Path,
    _events: &Path,
) -> Result<(), Box<dyn Error>> {
    paths.revalidate_separated()?;
    Ok(())
}

/// Keep lifecycle feedback without echoing user IDs, model text or tool payloads.
struct MetadataProgress<S>(S);

impl<S: ProgressSink> ProgressSink for MetadataProgress<S> {
    fn report(&mut self, mut event: ProgressEvent) -> std::io::Result<()> {
        event.subject_id = "bounded-markdown".into();
        event.summary = None;
        event.progress = None;
        self.0.report(event)
    }
}

pub fn run(args: impl Iterator<Item = String>) -> Result<String, Box<dyn Error>> {
    run_with_checked(
        args,
        |prepared, credentials, events, calls, paths, workspace, event_path| {
            let progress = crate::provider_cli::ProviderProgress::observation_checked(
                MetadataProgress(StreamReporter::stdout()),
                std::io::stderr(),
                &events,
                move || {
                    revalidate(&paths, &workspace, &event_path)
                        .map_err(|_| ProviderRunError::InvalidRequest)
                },
            );
            prepared.run_with_resolver(credentials, events, calls, progress)
        },
    )
}

#[cfg(all(test, unix))]
fn run_with(
    args: impl Iterator<Item = String>,
    execute: impl FnOnce(
        BoundedMarkdownProviderRun,
        CliCredentialResolver,
        EventLog,
        ModelCallStore,
    ) -> Result<ProviderRunOutcome, ProviderRunError>,
) -> Result<String, Box<dyn Error>> {
    run_with_checked(args, |prepared, credentials, events, calls, _, _, _| {
        execute(prepared, credentials, events, calls)
    })
}

fn run_with_checked(
    args: impl Iterator<Item = String>,
    execute: impl FnOnce(
        BoundedMarkdownProviderRun,
        CliCredentialResolver,
        EventLog,
        ModelCallStore,
        std::rc::Rc<MarkdownRuntimePathCheck>,
        PathBuf,
        PathBuf,
    ) -> Result<ProviderRunOutcome, ProviderRunError>,
) -> Result<String, Box<dyn Error>> {
    run_with_checked_bridge(args, execute, crate::provider_stdin::start_stdin_bridge)
}

fn run_with_checked_bridge<F>(
    args: impl Iterator<Item = String>,
    execute: impl FnOnce(
        BoundedMarkdownProviderRun,
        CliCredentialResolver,
        EventLog,
        ModelCallStore,
        std::rc::Rc<MarkdownRuntimePathCheck>,
        PathBuf,
        PathBuf,
    ) -> Result<ProviderRunOutcome, ProviderRunError>,
    start_bridge: F,
) -> Result<String, Box<dyn Error>>
where
    F: FnOnce(
        UserCommandInbox,
        UserCommand,
        PathBuf,
    ) -> Result<crate::provider_stdin::StdinCommandBridge, String>,
{
    const SCOPE_FAILED: &str = "provider-markdown scope or runtime check failed";
    let args = parse(args, true)?;
    let request = args.request.clone();
    let identity = refusal::Identity::new(&args);
    let config = RuntimeConfig::load(args.config_path)
        .map_err(|_| "invalid provider-markdown configuration")?;
    // Only the complete CLI parse grants this invocation's scope authorization.
    // This is not an ApprovalStore grant or a permission to retry/resume.
    let run = BoundedMarkdownRunConfig {
        workspace: args.workspace.clone(),
        allowed_paths: args.paths,
        checkpoint_path: config.checkpoints_path(),
        trace_path: config.traces_path(),
        side_effect_path: config.side_effects_path(),
        approved: true,
        human_steering_mode: HumanSteeringMode::HumanSteerableLoop,
    };
    let prepared = match args.source_digest.as_deref() {
        Some(digest) => {
            ForegroundProviderRun::prepare_markdown_with_source(&config, args.request, run, digest)
        }
        None if args.append_only => {
            ForegroundProviderRun::prepare_markdown_append(&config, args.request, run)
        }
        None => ForegroundProviderRun::prepare_markdown(&config, args.request, run),
    }
    .map_err(|_| SCOPE_FAILED)?;
    let prepared = if args.feedback {
        prepared
            .with_feedback_once(&config)
            .map_err(|_| SCOPE_FAILED)?
    } else if let Some(model_id) = args.draft_correction_model {
        prepared
            .with_draft_correction_model(&config, &model_id)
            .map_err(|_| SCOPE_FAILED)?
    } else if args.draft_correction {
        prepared
            .with_draft_correction_once(&config)
            .map_err(|_| SCOPE_FAILED)?
    } else {
        prepared
    };
    let prepared = if let Some(model_id) = args.fallback_model.as_deref() {
        prepared
            .with_fallback_model_once(&config, model_id)
            .map_err(|_| SCOPE_FAILED)?
    } else {
        prepared
    };
    let prepared = if args.snapshot_once {
        prepared.with_snapshot_once().map_err(|_| SCOPE_FAILED)?
    } else {
        prepared
    };
    let events_path = config.events_path();
    let paths = std::rc::Rc::new(
        prepared
            .validate_runtime_paths(
                &events_path,
                &config.model_calls_path(),
                Some(&config.state_path()),
            )
            .map_err(|_| SCOPE_FAILED)?,
    );
    validate_separation(&args.workspace, &events_path).map_err(|_| SCOPE_FAILED)?;
    let mut events = EventLog::open(&events_path).map_err(|_| EXECUTION_FAILED)?;
    let _writer = events.try_run_writer().map_err(|error| match error {
        steerbox::event_log::EventLogError::WriterBusy => "runtime writer busy",
        _ => EXECUTION_FAILED,
    })?;
    let calls = ModelCallStore::open(config.model_calls_path()).map_err(|_| EXECUTION_FAILED)?;
    revalidate(&paths, &args.workspace, &events_path).map_err(|_| EXECUTION_FAILED)?;
    let prepared = if let Some((parent_loop, parent_task)) = args.repair {
        prepared
            .with_repair_once(&config, &parent_loop, &parent_task)
            .map_err(|_| SCOPE_FAILED)?
    } else {
        prepared
    };
    let prepared = prepared.with_write_path_check((*paths).clone());
    let bridge = if args.stdin_commands {
        let command_id = format!("stdin-reader-error-{}", request.loop_run_id);
        let cancel = UserCommand::new(
            &command_id,
            "steerbox-stdin",
            &request.project_id,
            &request.goal_id,
            &request.task_run_id,
            &request.loop_run_id,
            CommandKind::Cancel,
            &command_id,
            serde_json::json!({}),
        )
        .map_err(|_| SCOPE_FAILED)?;
        Some(
            start_bridge(
                UserCommandInbox::open(config.commands_path()),
                cancel,
                events_path.clone(),
            )
            .map_err(|_| "stdin command bridge unavailable")?,
        )
    } else {
        None
    };
    let result = execute(
        prepared,
        args.credentials,
        events,
        calls,
        paths.clone(),
        args.workspace.clone(),
        events_path.clone(),
    );
    let bridge_result = bridge.map(|bridge| bridge.finish()).transpose();
    // Project actual events even on execution failure. Never retry the mutation.
    let projection = (|| -> Result<bool, Box<dyn Error>> {
        revalidate(&paths, &args.workspace, &events_path)?;
        let events = EventLog::open(&events_path)?.read_all()?;
        let state = StateStore::rebuild(&events)?;
        revalidate(&paths, &args.workspace, &events_path)?;
        state.persist(config.state_path())?;
        Ok(matches!(&result, Err(ProviderRunError::Controller(error))
            if identity.verify(error, &config, &events, &state) == Some(true)))
    })();
    let outcome = match (result, projection) {
        (Err(error), Ok(true)) => return Err(error.into()),
        (Err(error), projection) => {
            return Err(execution_failure(&error, projection.is_err()).into())
        }
        (Ok(_), Err(_)) => return Err(PROJECTION_FAILED.into()),
        (Ok(outcome), Ok(_)) => outcome,
    };
    if bridge_result.is_err() {
        return Err(
            "stdin command bridge failed; audit or workspace may have changed; verify history and files"
                .into(),
        );
    }
    Ok(format!(
        "decision={:?} loop_status={:?} scope=markdown",
        outcome.decision, outcome.loop_status
    ))
}

#[cfg(all(test, unix))]
#[path = "provider_markdown_cli_tests.rs"]
mod tests;

#[cfg(test)]
mod repair_args_tests {
    use super::*;

    fn base() -> Vec<String> {
        "config project goal loop task model objective observation --workspace /work --path README.md"
            .split_whitespace()
            .map(str::to_owned)
            .collect()
    }

    fn repair() -> Vec<String> {
        let mut args = base();
        args.extend("--authorize-markdown once --repair-loop previous-loop --repair-task previous-task --authorize-repair once --authorize-source-sha256".split_whitespace().map(str::to_owned));
        args.push("a".repeat(64));
        args
    }

    #[test]
    fn repair_accepts_snapshot_and_preserves_parent_ids() {
        for snapshot in [false, true] {
            let mut args = repair();
            if snapshot {
                args.extend(["--authorize-snapshot".into(), "once".into()]);
            }
            let parsed = parse(args.into_iter(), true).unwrap();
            assert_eq!(parsed.snapshot_once, snapshot);
            assert_eq!(
                parsed.repair,
                Some(("previous-loop".into(), "previous-task".into()))
            );
        }
    }

    #[test]
    fn repair_requires_each_flag_once_and_rejects_preflight() {
        for flag in [
            "--repair-loop",
            "--repair-task",
            "--authorize-repair",
            "--authorize-markdown",
            "--authorize-source-sha256",
        ] {
            let mut args = repair();
            let pos = args.iter().position(|arg| arg == flag).unwrap();
            let pair: Vec<_> = args.drain(pos..pos + 2).collect();
            assert!(parse(args.into_iter(), true).is_err(), "missing {flag}");
            assert!(parse(repair().into_iter().chain(pair.clone()), true).is_err());
            assert!(parse(base().into_iter().chain(pair), false).is_err());
        }
    }

    #[test]
    fn repair_rejects_invalid_values_and_incompatible_modes() {
        for (flag, value) in [
            ("--repair-loop", " "),
            ("--repair-task", ""),
            ("--authorize-repair", "always"),
            ("--authorize-source-sha256", "bad"),
        ] {
            let mut args = repair();
            let pos = args.iter().position(|arg| arg == flag).unwrap();
            args[pos + 1] = value.into();
            assert!(parse(args.into_iter(), true).is_err(), "{flag}");
        }
        for pair in [
            ["--path", "OTHER.md"],
            ["--authorize-feedback", "once"],
            ["--authorize-draft-correction", "once"],
        ] {
            assert!(parse(repair().into_iter().chain(pair.map(String::from)), true).is_err());
        }
    }
}

#[cfg(test)]
mod fallback_args_tests {
    use super::*;

    fn base() -> Vec<String> {
        "config project goal loop task model objective observation --workspace /work --path README.md"
            .split_whitespace()
            .map(str::to_owned)
            .collect()
    }

    fn fallback_args(value: &str) -> Vec<String> {
        base()
            .into_iter()
            .chain(["--fallback-model".into(), value.into()])
            .collect()
    }

    #[test]
    fn fallback_model_is_accepted_for_one_preflight_or_execution_candidate() {
        let preflight = parse(fallback_args("other-model").into_iter(), false).unwrap();
        assert_eq!(preflight.fallback_model.as_deref(), Some("other-model"));
        let executed = parse(
            fallback_args("other-model")
                .into_iter()
                .chain(["--authorize-markdown".into(), "once".into()]),
            true,
        )
        .unwrap();
        assert_eq!(executed.fallback_model.as_deref(), Some("other-model"));
    }

    #[test]
    fn fallback_model_rejects_empty_duplicate_and_primary_values() {
        for args in [
            fallback_args(""),
            fallback_args(" "),
            fallback_args("--authorize-markdown"),
            fallback_args("model"),
            fallback_args("other-model")
                .into_iter()
                .chain(["--fallback-model".into(), "third".into()])
                .collect(),
            fallback_args("other-model")
                .into_iter()
                .chain(["--fallback-model".into()])
                .collect(),
        ] {
            assert!(parse(args.into_iter(), true).is_err());
        }
    }

    #[test]
    fn fallback_model_rejects_feedback_correction_and_repair_combinations() {
        let digest = "a".repeat(64);
        for suffix in [
            vec!["--authorize-feedback", "once"],
            vec!["--check-draft-model", "other-model"],
            vec![
                "--repair-loop",
                "previous-loop",
                "--repair-task",
                "previous-task",
                "--authorize-repair",
                "once",
            ],
        ] {
            let mut args = fallback_args("other-model");
            args.extend(suffix.iter().map(|value| (*value).to_owned()));
            if suffix.contains(&"--authorize-feedback") {
                args.extend(["--authorize-markdown".into(), "once".into()]);
            }
            assert!(parse(args.into_iter(), true).is_err());
        }
        let mut draft = fallback_args("other-model");
        draft.extend(
            [
                "--authorize-markdown",
                "once",
                "--authorize-source-sha256",
                digest.as_str(),
                "--authorize-draft-correction",
                "once",
            ]
            .map(str::to_owned),
        );
        assert!(parse(draft.into_iter(), true).is_err());
        let mut repair = fallback_args("other-model");
        repair.extend(
            [
                "--authorize-markdown",
                "once",
                "--authorize-source-sha256",
                digest.as_str(),
                "--repair-loop",
                "previous-loop",
                "--repair-task",
                "previous-task",
                "--authorize-repair",
                "once",
            ]
            .map(str::to_owned),
        );
        assert!(parse(repair.into_iter(), true).is_err());
    }
}
