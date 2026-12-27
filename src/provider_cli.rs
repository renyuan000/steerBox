//! Explicit pure-observation CLI. No tools, implicit retries or credential lookup in preflight.
use super::CliCredentialResolver;
use std::error::Error;
use std::fmt;
use steerbox::event_log::EventLog;
use steerbox::loop_controller::LoopControllerError;
use steerbox::model_adapter::ModelAdapterError;
use steerbox::model_call_store::ModelCallStore;
use steerbox::provider_runner::{
    ForegroundProviderRun, ForegroundRecoveryProviderRun, ForegroundRoutedProviderRun,
    ProviderRunError, ProviderRunOutcome, ProviderRunRequest,
};
use steerbox::runtime_config::RuntimeConfig;
use steerbox::state_store::StateStore;
use steerbox::stream_reporter::{
    ProgressDetails, ProgressEvent, ProgressSink, ProgressStatus, ProgressSubject, StreamReporter,
};
use steerbox::user_command_inbox::{CommandKind, UserCommand, UserCommandInbox};

pub(crate) struct ProviderProgress<S, W> {
    inner: S,
    warnings: W,
    notified: bool,
    observation_history: Option<std::path::PathBuf>,
    observation_revalidate: Option<Box<dyn Fn() -> Result<(), ProviderRunError>>>,
}

impl<S, W> ProviderProgress<S, W> {
    pub(crate) fn new(inner: S, warnings: W) -> Self {
        Self {
            inner,
            warnings,
            notified: false,
            observation_history: None,
            observation_revalidate: None,
        }
    }

    pub(super) fn observation(inner: S, warnings: W, events: &EventLog) -> Self {
        Self {
            observation_history: Some(events.path().to_owned()),
            ..Self::new(inner, warnings)
        }
    }

    pub(super) fn observation_checked(
        inner: S,
        warnings: W,
        events: &EventLog,
        revalidate: impl Fn() -> Result<(), ProviderRunError> + 'static,
    ) -> Self {
        Self {
            observation_revalidate: Some(Box::new(revalidate)),
            ..Self::observation(inner, warnings, events)
        }
    }

    fn project_start_once(&mut self, event: &ProgressEvent) {
        if event.subject == ProgressSubject::Loop && event.status == ProgressStatus::Started {
            if let Some(path) = self.observation_history.take() {
                // loop_started is durable; command checks and step accounting still follow.
                // Only the closing projection determines CLI errors.
                let check = || match &self.observation_revalidate {
                    Some(revalidate) => revalidate().map_err(|e| Box::new(e) as Box<dyn Error>),
                    None => Ok(()),
                };
                let _ = project_running_loop(&path, &event.subject_id, check);
            }
        }
    }
}

impl<S: ProgressSink, W: std::io::Write> ProgressSink for ProviderProgress<S, W> {
    fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
        self.project_start_once(&event);
        self.inner.report(event)
    }

    fn report_with_details(
        &mut self,
        event: ProgressEvent,
        details: ProgressDetails,
    ) -> std::io::Result<()> {
        self.project_start_once(&event);
        self.inner.report_with_details(event, details)
    }

    fn reported_model_differs(&mut self) {
        if !self.notified {
            // A closed stderr must not turn a received response into a retry.
            self.notified = writeln!(
                self.warnings,
                "steerbox: warning=reported_model_differs; response model differs from requested wire model; check aliases or snapshots; upstream input unverified"
            )
            .is_ok();
        }
    }
}

const INVALID: &str = "invalid provider options; use [--credential-source env] [--stdin-commands once] [--recover-once --total-timeout-ms <1..120000> | --fallback-model <id> [--fallback-model <id>] [--total-timeout-ms <1..120000>]]; no inline credentials";
const MAX_TIMEOUT_MS: u64 = 120_000;

fn project_running_loop(
    path: &std::path::Path,
    loop_id: &str,
    revalidate: impl Fn() -> Result<(), Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    revalidate()?;
    let history = EventLog::read_existing(path)?;
    let state = StateStore::rebuild(&history)?;
    if state.loop_run(loop_id).map(|run| run.status) == Some(steerbox::domain::LoopStatus::Running)
    {
        revalidate()?;
        state.persist(path.with_file_name("state.json"))?;
    }
    Ok(())
}

enum Mode {
    Single,
    Recovering(u64),
    Routed {
        models: Vec<String>,
        timeout_ms: u64,
    },
}

struct Arguments {
    config_path: String,
    request: ProviderRunRequest,
    credentials: CliCredentialResolver,
    mode: Mode,
    stdin_commands: bool,
}

fn parse(mut args: impl Iterator<Item = String>) -> Result<Arguments, &'static str> {
    let config_path = args.next().ok_or("missing config path")?;
    let request = ProviderRunRequest {
        project_id: args.next().ok_or("missing project_id")?,
        goal_id: args.next().ok_or("missing goal_id")?,
        loop_run_id: args.next().ok_or("missing loop_run_id")?,
        task_run_id: args.next().ok_or("missing task_run_id")?,
        model_id: args.next().ok_or("missing model_id")?,
        objective: args.next().ok_or("missing objective")?,
        observation: args.next().ok_or("missing observation")?,
    };
    let mut credentials = None;
    let mut stdin_commands = false;
    let mut recover_once = false;
    let mut fallback_models = Vec::new();
    let mut total_timeout_ms = None;
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--credential-source" if credentials.is_none() => {
                if args.next().as_deref() != Some("env") {
                    return Err(
                        "credential source must be `env`; inline credentials are not accepted",
                    );
                }
                credentials = Some(CliCredentialResolver::Environment);
            }
            "--stdin-commands" if !stdin_commands => {
                if args.next().as_deref() != Some("once") {
                    return Err(INVALID);
                }
                stdin_commands = true;
            }
            "--recover-once" if !recover_once => recover_once = true,
            "--fallback-model" if fallback_models.len() < 2 => {
                let model = args.next().ok_or(INVALID)?;
                if model.trim().is_empty()
                    || model.starts_with("--")
                    || model == request.model_id
                    || fallback_models.contains(&model)
                {
                    return Err(INVALID);
                }
                fallback_models.push(model);
            }
            "--total-timeout-ms" if total_timeout_ms.is_none() => {
                let value = args.next().ok_or(INVALID)?;
                if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
                    return Err(INVALID);
                }
                let value = value.parse::<u64>().map_err(|_| INVALID)?;
                if !(1..=MAX_TIMEOUT_MS).contains(&value) {
                    return Err(INVALID);
                }
                total_timeout_ms = Some(value);
            }
            _ => return Err(INVALID),
        }
    }
    let mode = match (recover_once, fallback_models.is_empty(), total_timeout_ms) {
        (false, true, None) => Mode::Single,
        (true, true, Some(timeout)) => Mode::Recovering(timeout),
        (false, false, timeout) => Mode::Routed {
            models: fallback_models,
            timeout_ms: timeout.unwrap_or(MAX_TIMEOUT_MS),
        },
        _ => return Err(INVALID),
    };
    Ok(Arguments {
        config_path,
        request,
        credentials: credentials.unwrap_or(CliCredentialResolver::Unconfigured),
        mode,
        stdin_commands,
    })
}

enum Prepared {
    Single(Box<ForegroundProviderRun>),
    Recovering(Box<ForegroundRecoveryProviderRun>),
    Routed(Box<ForegroundRoutedProviderRun>),
}

fn prepare(config: &RuntimeConfig, args: &Arguments) -> Result<Prepared, ProviderRunError> {
    match &args.mode {
        Mode::Routed { models, timeout_ms } => Ok(Prepared::Routed(Box::new(
            ForegroundProviderRun::prepare_routed(
                config,
                args.request.clone(),
                models.clone(),
                *timeout_ms,
            )?,
        ))),
        Mode::Recovering(timeout) => Ok(Prepared::Recovering(Box::new(
            ForegroundProviderRun::prepare_recovering(config, args.request.clone(), *timeout)?,
        ))),
        Mode::Single => Ok(Prepared::Single(Box::new(ForegroundProviderRun::prepare(
            config,
            args.request.clone(),
        )?))),
    }
}

/// Offline only: do not construct a transport or open any runtime store.
pub fn preflight(args: impl Iterator<Item = String>) -> Result<String, Box<dyn Error>> {
    let args = parse(args)?;
    if args.stdin_commands {
        return Err("stdin commands are only available for provider execution".into());
    }
    let config = RuntimeConfig::load(&args.config_path)?;
    let _prepared = prepare(&config, &args)?;
    let recovery = match args.mode {
        Mode::Routed { models, timeout_ms } => format!(
            "disabled fallback_count={} total_timeout_ms={timeout_ms}",
            models.len()
        ),
        Mode::Recovering(timeout) => format!("once total_timeout_ms={timeout}"),
        Mode::Single => "disabled".into(),
    };
    Ok(format!("preflight=passed scope=observation recovery={recovery} credentials=not_checked transport=not_checked history=not_checked"))
}

pub fn run(args: impl Iterator<Item = String>) -> Result<String, Box<dyn Error>> {
    run_with(args, |prepared, credentials, events, calls| {
        let sink =
            ProviderProgress::observation(StreamReporter::stdout(), std::io::stderr(), &events);
        match prepared {
            Prepared::Single(run) => run.run_with_resolver(credentials, events, calls, sink),
            Prepared::Recovering(run) => run.run_with_resolver(credentials, events, calls, sink),
            Prepared::Routed(run) => run.run_with_resolver(credentials, events, calls, sink),
        }
    })
}

pub(super) struct ExecutionAndProjectionFailed {
    original: ProviderRunError,
    projection: Box<dyn Error>,
    stage: &'static str,
}

impl ExecutionAndProjectionFailed {
    fn original(&self) -> &ProviderRunError {
        &self.original
    }

    pub(super) fn projection(&self) -> (&'static str, &(dyn Error + 'static)) {
        (self.stage, self.projection.as_ref())
    }

    fn write_categories(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut cause = match self.original() {
            ProviderRunError::Controller(error) => error,
            ProviderRunError::StopAuditAndCloseFailed { stop_error, .. } => {
                f.write_str(": StopAuditAndCloseFailed")?;
                stop_error.as_ref()
            }
            ProviderRunError::DuplicateRunIdentity => return f.write_str(": DuplicateRunIdentity"),
            ProviderRunError::RecoveryDeadlineExceeded => {
                return f.write_str(": RecoveryDeadlineExceeded")
            }
            ProviderRunError::Cancelled => return f.write_str(": Cancelled"),
            ProviderRunError::TransportBuild => return f.write_str(": TransportBuild"),
            _ => return Ok(()),
        };
        while let LoopControllerError::StopConditionAuditFailed { original_error, .. } = cause {
            f.write_str(": StopConditionAuditFailed")?;
            cause = original_error.as_ref();
        }
        let adapter = match cause {
            LoopControllerError::InitialProgressAndCloseFailed { .. } => {
                return f.write_str(": InitialProgressAndCloseFailed")
            }
            LoopControllerError::RouteDeadlineExceeded => {
                return f.write_str(": RouteDeadlineExceeded")
            }
            LoopControllerError::Paused => return f.write_str(": Paused"),
            LoopControllerError::Terminal => return f.write_str(": Terminal"),
            LoopControllerError::MarkdownActionRejected { .. } => {
                return f.write_str(": MarkdownActionRejected")
            }
            LoopControllerError::UpgradeSecurityBlocked { .. } => {
                return f.write_str(": UpgradeSecurityBlocked")
            }
            LoopControllerError::PolicyDenied { .. } => return f.write_str(": PolicyDenied"),
            LoopControllerError::EventLog(_) => return f.write_str(": EventLog"),
            LoopControllerError::BudgetExhausted(kind) => {
                return write!(f, ": BudgetExhausted: {kind:?}")
            }
            LoopControllerError::ReportedTokenBudget(_) => {
                return f.write_str(": ReportedTokenBudget")
            }
            LoopControllerError::ModelAdapter(error) => error,
            LoopControllerError::ModelCallAndProgressFailed { original_error, .. } => {
                f.write_str(": ModelCallAndProgressFailed")?;
                original_error.as_ref()
            }
            _ => return Ok(()),
        };
        if let ModelAdapterError::Provider { class } = adapter {
            write!(f, ": {class:?}")?;
        }
        Ok(())
    }
}

// Display only fixed categories and stages, never the underlying diagnostics.
impl fmt::Display for ExecutionAndProjectionFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (stage, _) = self.projection();
        f.write_str("provider execution failed")?;
        self.write_categories(f)?;
        write!(f, "; state projection failed at {stage}")
    }
}

impl fmt::Debug for ExecutionAndProjectionFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl Error for ExecutionAndProjectionFailed {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(self.original())
    }
}

fn start_stdin_bridge(
    inbox: UserCommandInbox,
    cancel: UserCommand,
    events_path: std::path::PathBuf,
) -> Result<crate::provider_stdin::StdinCommandBridge, String> {
    #[cfg(unix)]
    {
        let reader = steerbox::user_command_inbox::UnixCommandReader::stdin()
            .map_err(|_| "stdin command reader unavailable".to_string())?;
        crate::provider_stdin::StdinCommandBridge::start(reader, inbox, cancel, events_path)
            .map_err(str::to_string)
    }
    #[cfg(not(unix))]
    {
        let _ = (inbox, cancel, events_path);
        Err("stdin command bridge is not supported on this platform".into())
    }
}

// Same private test seam as the bounded read-only CLI; production has no fixture bypass.
fn run_with(
    args: impl Iterator<Item = String>,
    execute: impl FnOnce(
        Prepared,
        CliCredentialResolver,
        EventLog,
        ModelCallStore,
    ) -> Result<ProviderRunOutcome, ProviderRunError>,
) -> Result<String, Box<dyn Error>> {
    run_with_bridge(args, execute, start_stdin_bridge)
}

fn run_with_bridge<F>(
    args: impl Iterator<Item = String>,
    execute: impl FnOnce(
        Prepared,
        CliCredentialResolver,
        EventLog,
        ModelCallStore,
    ) -> Result<ProviderRunOutcome, ProviderRunError>,
    start_bridge: F,
) -> Result<String, Box<dyn Error>>
where
    F: FnOnce(
        UserCommandInbox,
        UserCommand,
        std::path::PathBuf,
    ) -> Result<crate::provider_stdin::StdinCommandBridge, String>,
{
    let args = parse(args)?;
    let config = RuntimeConfig::load(&args.config_path)?;
    let prepared = prepare(&config, &args)?;
    let mut events = EventLog::open(config.events_path())?;
    let _writer = events.try_run_writer()?;
    let calls = ModelCallStore::open(config.model_calls_path())?;
    let bridge = if args.stdin_commands {
        let request = &args.request;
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
        .map_err(|_| "invalid stdin command target")?;
        Some(
            start_bridge(
                UserCommandInbox::open(config.commands_path()),
                cancel,
                config.events_path(),
            )
            .map_err(|_| "stdin command bridge unavailable")?,
        )
    } else {
        None
    };
    let result = execute(prepared, args.credentials, events, calls);
    let bridge_result = bridge.map(|bridge| bridge.finish()).transpose();
    let outcome = finish_with_projection(&config, result, || Ok(()));
    match (outcome, bridge_result) {
        (Err(error), _) => Err(error),
        (Ok(_), Err(_)) => Err("stdin command bridge failed".into()),
        (Ok(outcome), Ok(_)) => Ok(format!(
            "decision={:?} loop_status={:?}",
            outcome.decision, outcome.loop_status
        )),
    }
}

// The caller retains its run writer until both execution and projection finish.
pub(super) fn finish_with_projection<T>(
    config: &RuntimeConfig,
    result: Result<T, ProviderRunError>,
    revalidate: impl Fn() -> Result<(), ProviderRunError>,
) -> Result<T, Box<dyn Error>> {
    let mut stage = "history path recheck";
    let projection = (|| -> Result<(), Box<dyn Error>> {
        revalidate()?;
        stage = "history read";
        let events = EventLog::open(config.events_path())?.read_all()?;
        stage = "state rebuild";
        let state = StateStore::rebuild(&events)?;
        stage = "state path recheck";
        revalidate()?;
        stage = "state persist";
        state.persist(config.state_path())?;
        Ok(())
    })();
    match (result, projection) {
        (Err(original), Err(projection)) => Err(Box::new(ExecutionAndProjectionFailed {
            original,
            projection,
            stage,
        })),
        (Err(original), Ok(())) => Err(original.into()),
        (Ok(_), Err(projection)) => Err(projection),
        (Ok(outcome), Ok(())) => Ok(outcome),
    }
}

#[cfg(test)]
mod observation_http_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::{Cell, RefCell},
        collections::VecDeque,
        fs,
        rc::Rc,
        time::Duration,
    };
    use steerbox::anthropic_adapter::{
        AnthropicHeaders, AnthropicTransport, AnthropicTransportError,
    };
    use steerbox::provider_adapter::ProviderErrorClass;
    use steerbox::provider_adapter::{ProviderTransport, TransportError, TransportResponse};

    #[test]
    fn provider_progress_forwards_details_and_projects_start_only_once() {
        use steerbox::domain::{EventEnvelope, LoopStatus};

        let dir = tempfile::tempdir().unwrap();
        let mut events = EventLog::open(dir.path().join("events.jsonl")).unwrap();
        let mut start = EventEnvelope::new(
            "loop_run",
            "start",
            "loop_started",
            "loop-1",
            "corr",
            serde_json::json!({}),
        )
        .unwrap();
        start.loop_run_id = Some("loop-1".into());
        start.goal_id = Some("goal".into());
        start.task_run_id = Some("task".into());
        events.append(start).unwrap();

        let mut output = Vec::new();
        let mut reporter = StreamReporter::new(&mut output);
        reporter.set_layout(true, Some("80"));
        let mut wrapper = ProviderProgress::observation(reporter, Vec::new(), &events);
        let sink: &mut dyn ProgressSink = &mut wrapper;
        let event = ProgressEvent {
            subject: ProgressSubject::Loop,
            subject_id: "loop-1".into(),
            status: ProgressStatus::Started,
            summary: None,
            progress: None,
        };
        let details = ProgressDetails {
            elapsed_ms: Some(12),
            steps: Some((0, 4)),
            ..Default::default()
        };
        sink.report_with_details(event.clone(), details).unwrap();
        let path = dir.path().join("state.json");
        let state = StateStore::load(&path).unwrap();
        assert_eq!(
            state.loop_run("loop-1").unwrap().status,
            LoopStatus::Running
        );

        // A repeated start through either entry point must not recreate the snapshot.
        fs::rename(&path, dir.path().join("first.json")).unwrap();
        sink.report(event.clone()).unwrap();
        sink.report_with_details(event, details).unwrap();
        assert!(!path.exists());
        assert!(wrapper.warnings.is_empty());
        assert_eq!(
            output,
            concat!(
                "loop loop-1 started elapsed_ms=12 steps=0/4\n",
                "loop loop-1 started\n",
                "loop loop-1 started elapsed_ms=12 steps=0/4\n",
            )
            .as_bytes()
        );
    }

    #[test]
    fn reported_model_notice_is_best_effort_and_once_per_run() {
        let mut sink = ProviderProgress::new(StreamReporter::new(Vec::new()), Vec::new());
        sink.reported_model_differs();
        sink.reported_model_differs();
        let message = String::from_utf8(sink.warnings).unwrap();
        assert_eq!(message.lines().count(), 1);
        assert!(message.contains("warning=reported_model_differs"));
        assert!(message.contains("upstream input unverified"));

        let mut empty = [];
        let mut closed = ProviderProgress::new(sink.inner, &mut empty[..]);
        closed.reported_model_differs();
        assert!(!closed.notified);
    }

    const PROTOCOLS: [&str; 3] = [
        "openai-compatible-chat",
        "openai-responses",
        "anthropic-messages",
    ];

    struct Fixture {
        _directory: tempfile::TempDir,
        config: RuntimeConfig,
        protocol: &'static str,
    }

    impl Fixture {
        fn new(protocol: &'static str) -> Self {
            fs::create_dir_all("/temp/steerbox").unwrap();
            let directory = tempfile::Builder::new()
                .prefix("observation-execution-")
                .tempdir_in("/temp/steerbox")
                .unwrap();
            let config = RuntimeConfig::from_json_str(&serde_json::json!({
                "schema_version":1,"project_ref":directory.path().file_name().unwrap().to_str().unwrap(),
                "data_root":directory.path(),"model_profiles":[{"model_id":"fixture-model","provider":"relay",
                    "endpoint_protocol":protocol,"endpoint":"https://fixture.example.test/v1",
                    "auth_ref":"secret-ref:synthetic","capabilities":["text"]}]
            }).to_string()).unwrap();
            config.write_json(config.config_path()).unwrap();
            fs::create_dir(config.events_path().parent().unwrap()).unwrap();
            Self {
                _directory: directory,
                config,
                protocol,
            }
        }

        fn args(&self, recovering: bool) -> std::vec::IntoIter<String> {
            let mut args = vec![
                self.config.config_path().display().to_string(),
                "project".into(),
                "goal".into(),
                "loop".into(),
                "task".into(),
                "fixture-model".into(),
                "Inspect".into(),
                "Synthetic observation".into(),
            ];
            if recovering {
                args.extend([
                    "--recover-once".into(),
                    "--total-timeout-ms".into(),
                    "5000".into(),
                ]);
            }
            args.into_iter()
        }

        fn calls(&self) -> ModelCallStore {
            ModelCallStore::open(self.config.model_calls_path()).unwrap()
        }

        fn events(&self) -> Vec<steerbox::domain::EventEnvelope> {
            EventLog::open(self.config.events_path())
                .unwrap()
                .read_all()
                .unwrap()
        }

        fn reopen_projection(&self, events: &[steerbox::domain::EventEnvelope]) -> StateStore {
            let state = StateStore::load(self.config.state_path()).unwrap();
            assert_eq!(state, StateStore::rebuild(events).unwrap());
            state
        }

        fn execute(
            &self,
            recovering: bool,
            transport: Transport,
        ) -> Result<String, Box<dyn Error>> {
            run_with(
                self.args(recovering),
                |prepared, credentials, events, calls| {
                    assert!(matches!(credentials, CliCredentialResolver::Unconfigured));
                    execute(prepared, self.protocol, transport, events, calls)
                },
            )
        }
    }

    #[derive(Clone)]
    struct Transport {
        replies: Rc<RefCell<VecDeque<Result<TransportResponse, TransportError>>>>,
        sends: Rc<Cell<usize>>,
        on_first_send: Option<Rc<dyn Fn()>>,
    }

    impl Transport {
        fn new(replies: Vec<Result<TransportResponse, TransportError>>) -> (Self, Rc<Cell<usize>>) {
            let sends = Rc::new(Cell::new(0));
            (
                Self {
                    replies: Rc::new(RefCell::new(replies.into())),
                    sends: sends.clone(),
                    on_first_send: None,
                },
                sends,
            )
        }
    }

    impl ProviderTransport for Transport {
        fn send(
            &self,
            _: &str,
            _: Option<&str>,
            body: &str,
            _: Duration,
            streaming: bool,
        ) -> Result<TransportResponse, TransportError> {
            assert!(!streaming);
            assert!(!body.contains("secret-ref:synthetic"));
            self.sends.set(self.sends.get() + 1);
            if self.sends.get() == 1 {
                if let Some(callback) = &self.on_first_send {
                    callback();
                }
            }
            self.replies
                .borrow_mut()
                .pop_front()
                .expect("no hidden extra requests")
        }
    }

    impl AnthropicTransport for Transport {
        fn send(
            &self,
            endpoint: &str,
            _: &AnthropicHeaders,
            body: &str,
            timeout: Duration,
            streaming: bool,
        ) -> Result<TransportResponse, AnthropicTransportError> {
            ProviderTransport::send(self, endpoint, None, body, timeout, streaming).map_err(
                |error| match error {
                    TransportError::Timeout => AnthropicTransportError::Timeout,
                    TransportError::UnsafeResponse => AnthropicTransportError::UnsafeResponse,
                    _ => AnthropicTransportError::Other,
                },
            )
        }
    }

    fn execute(
        prepared: Prepared,
        protocol: &str,
        transport: Transport,
        events: EventLog,
        calls: ModelCallStore,
    ) -> Result<ProviderRunOutcome, ProviderRunError> {
        let sink = StreamReporter::new(Vec::new());
        match (prepared, protocol == "anthropic-messages") {
            (Prepared::Single(run), false) => {
                run.run_with_transport(transport, events, calls, sink)
            }
            (Prepared::Single(run), true) => {
                run.run_anthropic_with_transport(transport, events, calls, sink)
            }
            (Prepared::Recovering(run), false) => {
                run.run_with_transport(transport, events, calls, sink)
            }
            (Prepared::Recovering(run), true) => {
                run.run_anthropic_with_transport(transport, events, calls, sink)
            }
            (Prepared::Routed(run), _) => {
                run.run_with_transports(transport.clone(), transport, events, calls, sink)
            }
        }
    }

    fn answer(protocol: &str, decision: &str) -> Result<TransportResponse, TransportError> {
        let text =
            serde_json::json!({"decision":decision,"summary":"Synthetic result"}).to_string();
        wire_answer(protocol, &text)
    }

    fn wire_answer(protocol: &str, text: &str) -> Result<TransportResponse, TransportError> {
        let wire = match protocol {
            "anthropic-messages" => {
                serde_json::json!({"id":"r","type":"message","role":"assistant",
                "model":"fixture-model","content":[{"type":"text","text":text}],
                "stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":2}})
            }
            "openai-responses" => {
                serde_json::json!({"object":"response","id":"r","model":"fixture-model",
                "status":"completed","output":[{"type":"message","role":"assistant","status":"completed",
                    "content":[{"type":"output_text","text":text}]}],
                "usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5}})
            }
            _ => {
                serde_json::json!({"id":"r","model":"fixture-model","choices":[{"message":{"content":text},
                "finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}})
            }
        };
        Ok(TransportResponse::body(200, wire.to_string()))
    }

    mod recover_once {
        use super::*;
        use steerbox::domain::{
            AttemptReason, AttemptStatus, LoopBudget, LoopStatus, TaskRunStatus,
        };
        use steerbox::reported_token_budget::ReportedTokenBudgetError;
        use steerbox::user_command_inbox::{
            CommandKind, CommandStatus, UserCommand, UserCommandInbox,
        };

        fn metered(protocol: &'static str) -> Fixture {
            let mut fixture = Fixture::new(protocol);
            fixture.config.reported_token_limit = Some(10);
            fixture
                .config
                .write_json(fixture.config.config_path())
                .unwrap();
            fixture
        }

        fn reopen(fixture: &Fixture, status: LoopStatus, calls: usize) -> StateStore {
            let events = fixture.events();
            let state = fixture.reopen_projection(&events);
            assert_eq!(state.loop_run("loop").unwrap().status, status);
            let task = state.task_run("task").unwrap();
            let (task_status, attempt_status) = match status {
                LoopStatus::Completed => (TaskRunStatus::Succeeded, AttemptStatus::Succeeded),
                LoopStatus::Running => (TaskRunStatus::Running, AttemptStatus::Running),
                LoopStatus::Failed => (TaskRunStatus::Failed, AttemptStatus::Failed),
                LoopStatus::Cancelled => (TaskRunStatus::Cancelled, AttemptStatus::Cancelled),
                LoopStatus::Paused => unreachable!(),
            };
            assert_eq!(task.status, task_status);
            assert_eq!(task.finished_at.is_some(), attempt_status.is_terminal());
            let mut budget = LoopBudget::new(2, 0, 2, 2, 0, 1, 1, 1);
            budget.attempts_used = calls.max(1) as u32;
            budget.steps_used = calls as u32;
            budget.model_calls_used = calls as u32;
            assert_eq!(task.budget, budget);
            assert_eq!(task.attempts.len(), calls.max(1));
            let current = task.attempts.last().unwrap();
            assert_eq!(current.status, attempt_status);
            assert_eq!(current.finished_at.is_some(), attempt_status.is_terminal());
            assert_eq!(task.current_attempt_id.as_ref(), Some(&current.attempt_id));
            let count = |kind: &str| events.iter().filter(|e| e.event_type == kind).count();
            assert_eq!(count("task_run_started"), 1);
            assert_eq!(count("attempt_started"), task.attempts.len());
            assert_eq!(count("model_recovery_planned"), usize::from(calls == 2));
            assert_eq!(count("task_run_model_step_consumed"), calls);
            assert_eq!(count("model_call_started"), calls);
            assert_eq!(count("task_run_model_settled"), calls);
            assert_eq!(
                count("loop_completed"),
                usize::from(status == LoopStatus::Completed)
            );
            assert_eq!(
                count("loop_failed"),
                usize::from(status == LoopStatus::Failed)
            );
            assert_eq!(
                count("loop_cancelled"),
                usize::from(status == LoopStatus::Cancelled)
            );

            let tokens = task.reported_token_budget().unwrap();
            assert_eq!(tokens.limit(), 10);
            assert_eq!(tokens.records().len(), calls);
            let settlements = events
                .iter()
                .filter(|e| e.event_type == "task_run_model_settled");
            for (i, (event, usage)) in settlements.zip(tokens.records()).enumerate() {
                assert_eq!(
                    event.attempt_id.as_ref(),
                    Some(&task.attempts[i].attempt_id)
                );
                assert_eq!(event.payload, serde_json::to_value(usage).unwrap());
            }
            state
        }

        #[test]
        fn first_response_reopens_completed_or_still_running_without_retry() {
            for protocol in PROTOCOLS {
                for (decision, status) in [
                    ("complete_loop", LoopStatus::Completed),
                    ("request_human", LoopStatus::Running),
                    ("continue_observation", LoopStatus::Running),
                ] {
                    let fixture = metered(protocol);
                    let (transport, sends) = Transport::new(vec![answer(protocol, decision)]);
                    let output = fixture.execute(true, transport).unwrap();
                    assert!(output.ends_with(&format!("loop_status={status:?}")));
                    assert_eq!(sends.get(), 1);
                    assert!(fixture.calls().read_failures().unwrap().is_empty());
                    let records = fixture.calls().read_all().unwrap();
                    assert_eq!(records.len(), 1);
                    let state = reopen(&fixture, status, 1);
                    let task = state.task_run("task").unwrap();
                    let tokens = task.reported_token_budget().unwrap();
                    assert_eq!(tokens.known_total_tokens(), 5);
                    assert_eq!(tokens.blocked(), None);
                    assert_eq!(
                        tokens.records()[0].model_call_id(),
                        records[0].model_call_id
                    );
                    assert_eq!(task.attempts[0].evidence_refs.len(), 3);
                }
            }
        }

        #[test]
        fn schema_repair_reopens_both_attempts_and_settles_each_call_once() {
            for protocol in PROTOCOLS {
                let fixture = metered(protocol);
                // The protocol response is complete and metered; only the decision is invalid.
                let (transport, sends) = Transport::new(vec![
                    wire_answer(protocol, "not-json"),
                    answer(protocol, "complete_loop"),
                ]);
                let output = fixture.execute(true, transport).unwrap();
                assert_eq!(output, "decision=CompleteLoop loop_status=Completed");
                assert_eq!(sends.get(), 2);
                let failures = fixture.calls().read_failures().unwrap();
                let successes = fixture.calls().read_all().unwrap();
                assert_eq!((failures.len(), successes.len()), (1, 1));
                assert_ne!(failures[0].model_call_id, successes[0].model_call_id);

                let state = reopen(&fixture, LoopStatus::Completed, 2);
                let task = state.task_run("task").unwrap();
                let parent = &task.attempts[0];
                let child = &task.attempts[1];
                assert_eq!(parent.reason, AttemptReason::Initial);
                assert_eq!(parent.status, AttemptStatus::Failed);
                assert_eq!(child.reason, AttemptReason::Retry);
                assert_eq!(child.parent_attempt_id.as_ref(), Some(&parent.attempt_id));
                let events = fixture.events();
                let start = events
                    .iter()
                    .position(|e| {
                        e.event_type == "attempt_started"
                            && e.attempt_id.as_ref() == Some(&child.attempt_id)
                    })
                    .unwrap();
                let prefix = StateStore::rebuild(&events[..start]).unwrap();
                let prior = prefix.task_run("task").unwrap();
                assert_eq!(prior.status, TaskRunStatus::Running);
                assert_eq!(prior.attempts.as_slice(), std::slice::from_ref(parent));
                assert_eq!(prior.budget.attempts_used, 1);
                assert_eq!(prior.budget.model_calls_used, 1);
                let tokens = task.reported_token_budget().unwrap();
                assert_eq!(
                    prior.reported_token_budget().unwrap().records(),
                    &tokens.records()[..1]
                );
                assert_eq!(
                    tokens.records()[0].model_call_id(),
                    failures[0].model_call_id
                );
                assert_eq!(
                    tokens.records()[1].model_call_id(),
                    successes[0].model_call_id
                );
                assert_eq!(tokens.known_input_tokens(), 6);
                assert_eq!(tokens.known_output_tokens(), 4);
                assert_eq!(tokens.known_total_tokens(), 10);
                assert_eq!(
                    tokens.check_send("third"),
                    Err(ReportedTokenBudgetError::Exhausted)
                );
            }
        }

        #[test]
        fn unknown_usage_reopens_failed_and_prevents_a_second_call() {
            for protocol in PROTOCOLS {
                let fixture = metered(protocol);
                let (transport, sends) = Transport::new(vec![Err(TransportError::Timeout)]);
                let error = fixture.execute(true, transport).unwrap_err();
                assert!(matches!(
                    error.downcast_ref::<ProviderRunError>(),
                    Some(ProviderRunError::Controller(
                        LoopControllerError::ReportedTokenBudget(
                            ReportedTokenBudgetError::UnknownUsage
                        )
                    ))
                ));
                assert_eq!(sends.get(), 1);
                let failures = fixture.calls().read_failures().unwrap();
                assert_eq!(failures.len(), 1);
                assert_eq!(failures[0].failure_class, "timeout");
                assert!(fixture.calls().read_all().unwrap().is_empty());
                let state = reopen(&fixture, LoopStatus::Failed, 1);
                let tokens = state
                    .task_run("task")
                    .unwrap()
                    .reported_token_budget()
                    .unwrap();
                let record = &tokens.records()[0];
                assert_eq!(record.model_call_id(), failures[0].model_call_id);
                assert_eq!(
                    (record.input_tokens(), record.output_tokens()),
                    (None, None)
                );
                assert_eq!(
                    tokens.blocked(),
                    Some(ReportedTokenBudgetError::UnknownUsage)
                );
            }
        }

        #[test]
        fn cancellation_before_dispatch_or_repair_reopens_only_spent_usage() {
            for protocol in PROTOCOLS {
                for during_call in [false, true] {
                    let fixture = metered(protocol);
                    let inbox = UserCommandInbox::open(fixture.config.commands_path());
                    let cancel = move || {
                        let command = UserCommand::new(
                            "cancel",
                            "fixture-user",
                            "project",
                            "goal",
                            "task",
                            "loop",
                            CommandKind::Cancel,
                            "cancel",
                            serde_json::json!({}),
                        )
                        .unwrap();
                        inbox.submit(command).unwrap();
                    };
                    let (mut transport, sends) =
                        Transport::new(vec![wire_answer(protocol, "not-json")]);
                    if during_call {
                        transport.on_first_send = Some(Rc::new(cancel));
                    } else {
                        cancel();
                    }
                    let error = fixture.execute(true, transport).unwrap_err();
                    assert!(matches!(
                        error.downcast_ref::<ProviderRunError>(),
                        Some(ProviderRunError::Cancelled)
                    ));
                    let expected = usize::from(during_call);
                    assert_eq!(sends.get(), expected);
                    let inbox = UserCommandInbox::open(fixture.config.commands_path());
                    assert_eq!(
                        inbox.latest("cancel").unwrap().status,
                        CommandStatus::Applied
                    );
                    assert!(fixture.calls().read_all().unwrap().is_empty());
                    assert_eq!(fixture.calls().read_failures().unwrap().len(), expected);
                    let state = reopen(&fixture, LoopStatus::Cancelled, expected);
                    let task = state.task_run("task").unwrap();
                    let tokens = task.reported_token_budget().unwrap();
                    assert_eq!(tokens.known_total_tokens(), if during_call { 5 } else { 0 });
                    assert_eq!(tokens.blocked(), None);
                }
            }
        }
    }

    mod fallback_http {
        use super::*;
        use std::{
            io::{BufRead, BufReader, ErrorKind, Read, Write},
            net::TcpListener,
            thread,
            time::Instant,
        };
        use steerbox::domain::{AttemptReason, AttemptStatus, LoopStatus, TaskRunStatus};
        use steerbox::http_transport::{
            CredentialError, CredentialResolver, HttpAnthropicTransport, HttpProviderTransport,
            ResolvedCredential,
        };

        struct SyntheticResolver;

        impl CredentialResolver for SyntheticResolver {
            fn resolve(&self, reference: &str) -> Result<ResolvedCredential, CredentialError> {
                assert_eq!(reference, "secret-ref:synthetic");
                ResolvedCredential::bearer("synthetic-loopback-only")
            }
        }

        fn serve(listener: &TcpListener) {
            let deadline = Instant::now() + Duration::from_secs(10);
            let success = answer(PROTOCOLS[2], "complete_loop").unwrap();
            for (path, model, status, body) in [
                (
                    "chat/completions",
                    "primary-wire",
                    "503 Service Unavailable",
                    "{}",
                ),
                ("messages", "fixture-model", "200 OK", success.body.as_str()),
            ] {
                let mut stream = loop {
                    assert!(Instant::now() < deadline, "missing request for {path}");
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(e) if e.kind() == ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(e) => panic!("loopback accept failed: {e}"),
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
                assert_eq!(
                    lines.next().unwrap().unwrap(),
                    format!("POST /v1/{path} HTTP/1.1")
                );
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
                let length = length.unwrap();
                assert!(length <= 256 * 1024);
                let mut bytes = vec![0; length];
                reader.read_exact(&mut bytes).unwrap();
                let request: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(request["model"], model);
                assert_eq!(request["stream"], false);
                write!(stream, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        }

        #[test]
        fn explicit_fallback_model_reopens_direct_child_after_primary_503() {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            listener.set_nonblocking(true).unwrap();
            // A 503 has no reported usage, so a strict token limit would block fallback.
            let mut fixture = Fixture::new(PROTOCOLS[0]);
            let primary = &mut fixture.config.model_profiles[0];
            primary.endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
            primary.wire_model = Some("primary-wire".into());
            let mut backup = primary.clone();
            backup.model_id = "second".into();
            backup.endpoint_protocol = PROTOCOLS[2].into();
            backup.wire_model = Some("fixture-model".into());
            fixture.config.model_profiles.push(backup);
            fixture
                .config
                .write_json(fixture.config.config_path())
                .unwrap();
            let args = fixture.args(false).chain(
                ["--fallback-model", "second", "--total-timeout-ms", "5000"].map(String::from),
            );
            let output = thread::scope(|scope| {
                let server = scope.spawn(|| serve(&listener));
                let result = run_with(args, |prepared, credentials, events, calls| {
                    assert!(matches!(credentials, CliCredentialResolver::Unconfigured));
                    let Prepared::Routed(run) = prepared else {
                        panic!("expected explicit fallback");
                    };
                    let sink = ProviderProgress::observation(
                        StreamReporter::new(Vec::new()),
                        Vec::new(),
                        &events,
                    );
                    let chat = HttpProviderTransport::new(SyntheticResolver)
                        .unwrap()
                        .allow_loopback_http_for_tests();
                    let messages = HttpAnthropicTransport::new(SyntheticResolver)
                        .unwrap()
                        .allow_loopback_http_for_tests();
                    run.run_with_transports(chat, messages, events, calls, sink)
                });
                server.join().unwrap();
                result.unwrap()
            });
            assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
            assert_eq!(output, "decision=CompleteLoop loop_status=Completed");

            let failures = fixture.calls().read_failures().unwrap();
            let successes = fixture.calls().read_all().unwrap();
            assert_eq!((failures.len(), successes.len()), (1, 1));
            assert_eq!(failures[0].model_id, "fixture-model");
            assert_eq!(failures[0].failure_class, "upstream");
            assert_eq!(failures[0].model_call_id, "call-loop-step-1");
            assert_eq!(successes[0].model_id, "second");
            assert_eq!(successes[0].model_call_id, "call-loop-step-1:fallback:1");

            let events = fixture.events();
            let state = fixture.reopen_projection(&events);
            assert_eq!(
                state.loop_run("loop").unwrap().status,
                LoopStatus::Completed
            );
            let task = state.task_run("task").unwrap();
            assert_eq!(task.status, TaskRunStatus::Succeeded);
            assert_eq!(task.budget.attempts_used, 2);
            assert_eq!(task.budget.steps_used, 2);
            assert_eq!(task.budget.model_calls_used, 2);
            let [parent, child] = task.attempts.as_slice() else {
                panic!("expected exactly two attempts");
            };
            assert_eq!(parent.reason, AttemptReason::Initial);
            assert_eq!(parent.parent_attempt_id, None);
            assert_eq!(parent.status, AttemptStatus::Failed);
            assert_eq!(child.reason, AttemptReason::Fallback);
            assert_eq!(child.parent_attempt_id.as_ref(), Some(&parent.attempt_id));
            assert_eq!(child.status, AttemptStatus::Succeeded);
            assert_eq!(task.current_attempt_id.as_ref(), Some(&child.attempt_id));
            assert!(!events
                .iter()
                .any(|e| e.event_type == "model_recovery_planned"));
            let mut hops = events
                .iter()
                .filter(|e| e.event_type == "model_route_fallback");
            let hop = hops.next().unwrap();
            assert!(hops.next().is_none());
            assert_eq!(hop.attempt_id.as_ref(), Some(&child.attempt_id));
            assert_eq!(hop.payload["parent_attempt_id"], parent.attempt_id);
            assert_eq!(hop.payload["from_model"], failures[0].model_id);
            assert_eq!(hop.payload["to_model"], successes[0].model_id);
        }
    }

    #[test]
    fn stdin_flag_requires_once_and_is_rejected_by_preflight() {
        let fixture = Fixture::new(PROTOCOLS[0]);
        let base: Vec<String> = fixture.args(false).collect();
        assert!(!parse(base.clone().into_iter()).unwrap().stdin_commands);
        for suffix in [
            vec!["--stdin-commands"],
            vec!["--stdin-commands", "twice"],
            vec!["--stdin-commands", "once", "--stdin-commands", "once"],
        ] {
            let mut args = base.clone();
            args.extend(suffix.into_iter().map(str::to_owned));
            assert!(parse(args.into_iter()).is_err());
        }
        let mut args = base;
        args.extend(["--stdin-commands".into(), "once".into()]);
        assert!(parse(args.clone().into_iter()).unwrap().stdin_commands);
        assert!(preflight(args.into_iter()).is_err());
    }

    #[test]
    fn routed_observation_preserves_order_and_reports_shared_timeout() {
        let mut fixture = Fixture::new(PROTOCOLS[0]);
        for (id, protocol) in [("second", PROTOCOLS[2]), ("third", PROTOCOLS[1])] {
            let mut profile = fixture.config.model_profiles[0].clone();
            profile.model_id = id.into();
            profile.endpoint_protocol = protocol.into();
            profile.wire_model = Some("fixture-model".into());
            fixture.config.model_profiles.push(profile);
        }
        fixture
            .config
            .write_json(fixture.config.config_path())
            .unwrap();
        let args = || {
            fixture.args(false).chain(
                ["--fallback-model", "second", "--fallback-model", "third"].map(String::from),
            )
        };
        let options = |flag: &str, value: &str| args().chain([flag.to_owned(), value.to_owned()]);
        assert!(matches!(
            parse(options("--fallback-model", "fourth")),
            Err(INVALID)
        ));
        assert!(preflight(args())
            .unwrap()
            .contains("fallback_count=2 total_timeout_ms=120000"));
        assert!(preflight(options("--total-timeout-ms", "5000"))
            .unwrap()
            .contains("fallback_count=2 total_timeout_ms=5000 credentials=not_checked transport=not_checked history=not_checked"));
        assert!(!fixture.config.events_path().exists());
        let (transport, sends) = Transport::new(vec![
            Err(TransportError::Timeout),
            Err(TransportError::Timeout),
            answer(PROTOCOLS[1], "complete_loop"),
        ]);
        let output = run_with(args(), |prepared, credentials, events, calls| {
            assert!(matches!(credentials, CliCredentialResolver::Unconfigured));
            execute(prepared, fixture.protocol, transport, events, calls)
        })
        .unwrap();
        assert_eq!(output, "decision=CompleteLoop loop_status=Completed");
        assert_eq!(sends.get(), 3);
        let failures = fixture.calls().read_failures().unwrap();
        assert_eq!(failures.len(), 2);
        assert_eq!(failures[0].model_id, "fixture-model");
        assert_eq!(failures[1].model_id, "second");
        assert_eq!(fixture.calls().read_all().unwrap()[0].model_id, "third");
    }

    #[test]
    fn healthy_observation_uses_one_call_even_with_recovery_enabled() {
        for protocol in PROTOCOLS {
            for recovering in [false, true] {
                let fixture = Fixture::new(protocol);
                let (transport, sends) = Transport::new(vec![answer(protocol, "complete_loop")]);
                let output = fixture.execute(recovering, transport).unwrap();
                assert_eq!(output, "decision=CompleteLoop loop_status=Completed");
                assert_eq!(sends.get(), 1);
                assert_eq!(fixture.calls().read_all().unwrap().len(), 1);
                assert!(fixture.calls().read_failures().unwrap().is_empty());
                assert!(fixture.config.state_path().is_file());
            }
        }
    }

    #[test]
    fn only_explicit_opt_in_authorizes_a_second_audited_call() {
        for protocol in PROTOCOLS {
            for recovering in [false, true] {
                let fixture = Fixture::new(protocol);
                let (transport, sends) = Transport::new(vec![
                    Err(TransportError::Timeout),
                    answer(protocol, "complete_loop"),
                ]);
                let result = fixture.execute(recovering, transport);
                assert_eq!(result.is_ok(), recovering);
                assert_eq!(sends.get(), if recovering { 2 } else { 1 });
                assert_eq!(fixture.calls().read_failures().unwrap().len(), 1);
                assert_eq!(
                    fixture.calls().read_all().unwrap().len(),
                    usize::from(recovering)
                );
                let events = fixture.events();
                assert_eq!(
                    events
                        .iter()
                        .filter(|event| event.event_type == "model_recovery_planned")
                        .count(),
                    usize::from(recovering)
                );
                assert_eq!(
                    events
                        .iter()
                        .any(|event| event.event_type == "loop_completed"),
                    recovering
                );
            }
        }
    }

    #[test]
    fn refusal_and_repeated_outage_stop_without_false_completion() {
        for protocol in PROTOCOLS {
            for unsafe_signal in [false, true] {
                let fixture = Fixture::new(protocol);
                let replies = if unsafe_signal {
                    vec![
                        Err(TransportError::UnsafeResponse),
                        answer(protocol, "complete_loop"),
                    ]
                } else {
                    vec![Err(TransportError::Timeout), Err(TransportError::Timeout)]
                };
                let (transport, sends) = Transport::new(replies);
                assert!(fixture.execute(true, transport).is_err());
                assert_eq!(sends.get(), if unsafe_signal { 1 } else { 2 });
                assert!(fixture.calls().read_all().unwrap().is_empty());
                assert_eq!(fixture.calls().read_failures().unwrap().len(), sends.get());
                assert!(!fixture
                    .events()
                    .iter()
                    .any(|event| event.event_type == "loop_completed"));
            }
        }
    }

    #[test]
    fn human_request_and_continue_are_not_retried_or_reported_completed() {
        for protocol in PROTOCOLS {
            for decision in ["request_human", "continue_observation"] {
                let fixture = Fixture::new(protocol);
                let (transport, sends) = Transport::new(vec![answer(protocol, decision)]);
                let output = fixture.execute(true, transport).unwrap();
                assert!(output.ends_with("loop_status=Running"));
                assert_eq!(sends.get(), 1);
                assert!(!fixture
                    .events()
                    .iter()
                    .any(|event| event.event_type == "human_intervention_required"));
                assert!(!fixture
                    .events()
                    .iter()
                    .any(|event| event.event_type == "loop_completed"));
            }
        }
    }

    #[test]
    fn single_observation_keeps_open_decisions_and_usage_after_reopen() {
        use steerbox::domain::{AttemptStatus, TaskRunStatus};
        for protocol in PROTOCOLS {
            for decision in ["request_human", "continue_observation"] {
                let mut fixture = Fixture::new(protocol);
                fixture.config.reported_token_limit = Some(5);
                fixture
                    .config
                    .write_json(fixture.config.config_path())
                    .unwrap();
                let (transport, sends) = Transport::new(vec![answer(protocol, decision)]);
                let output = fixture.execute(false, transport).unwrap();
                assert!(output.ends_with("loop_status=Running"));
                assert_eq!(sends.get(), 1);
                let events = fixture.events();
                let state = StateStore::load(fixture.config.state_path()).unwrap();
                assert_eq!(state, StateStore::rebuild(&events).unwrap());
                let task = state.task_run("task").unwrap();
                assert_eq!(task.status, TaskRunStatus::Running);
                assert_eq!(task.attempts[0].status, AttemptStatus::Running);
                assert_eq!(task.attempts[0].evidence_refs.len(), 3);
                assert_eq!(task.object_version, 5);
                assert_eq!(task.budget.model_calls_used, 1);
                assert_eq!(
                    task.reported_token_budget().unwrap().known_total_tokens(),
                    5
                );
                assert!(task.finished_at.is_none());
                assert!(!events.iter().any(|e| matches!(
                    e.event_type.as_str(),
                    "loop_completed"
                        | "attempt_finished"
                        | "task_run_succeeded"
                        | "task_run_failed"
                )));
            }
        }
    }

    #[test]
    fn reused_run_identity_cannot_start_another_call() {
        for recovering in [false, true] {
            let fixture = Fixture::new(PROTOCOLS[0]);
            let (transport, _) = Transport::new(vec![answer(fixture.protocol, "complete_loop")]);
            fixture.execute(recovering, transport).unwrap();
            let before = fs::read(fixture.config.events_path()).unwrap();
            let (transport, sends) = Transport::new(vec![]);
            let error = fixture.execute(recovering, transport).unwrap_err();
            assert!(error.to_string().contains("identity already exists"));
            assert_eq!(sends.get(), 0);
            assert_eq!(fs::read(fixture.config.events_path()).unwrap(), before);
            assert_eq!(fixture.calls().read_all().unwrap().len(), 1);
        }
    }

    fn projected_observation(
        fixture: &Fixture,
        transport: impl ProviderTransport,
    ) -> Result<String, Box<dyn Error>> {
        run_with(fixture.args(false), |prepared, _, events, calls| {
            let Prepared::Single(run) = prepared else {
                panic!("expected single observation");
            };
            let sink =
                ProviderProgress::observation(StreamReporter::new(Vec::new()), vec![], &events);
            run.run_with_transport(transport, events, calls, sink)
        })
    }

    #[test]
    fn observation_is_running_during_send_and_completed_after_response() {
        use steerbox::domain::{LoopStatus, LoopStepStatus};

        struct WaitingTransport(std::path::PathBuf);

        impl ProviderTransport for WaitingTransport {
            fn send(
                &self,
                _: &str,
                _: Option<&str>,
                _: &str,
                _: Duration,
                _: bool,
            ) -> Result<TransportResponse, TransportError> {
                let path = self.0.clone();
                // Hold the response until an independent reader has loaded the on-disk state.
                let running = std::thread::spawn(move || StateStore::load(path))
                    .join()
                    .unwrap()
                    .expect("state must be visible before the first response");
                let active = running.loop_run("loop").unwrap();
                assert_eq!(active.status, LoopStatus::Running);
                let task = running.task_run("task").unwrap();
                assert_eq!(task.object_version, 2);
                assert_eq!(task.budget.attempts_used, 1);
                assert_eq!(task.budget.model_calls_used, 0);
                assert!(active.current_step_id.is_none());
                assert!(running.step("loop", "step-1").is_none());
                answer(PROTOCOLS[0], "complete_loop")
            }
        }

        let fixture = Fixture::new(PROTOCOLS[0]);
        let transport = WaitingTransport(fixture.config.state_path());
        projected_observation(&fixture, transport).unwrap();
        let final_state = StateStore::load(fixture.config.state_path()).unwrap();
        assert_eq!(final_state, StateStore::rebuild(&fixture.events()).unwrap());
        assert_eq!(
            final_state.loop_run("loop").unwrap().status,
            LoopStatus::Completed
        );
        assert_eq!(
            final_state.step("loop", "step-1").unwrap().status,
            LoopStepStatus::Completed
        );
    }

    #[test]
    fn stdin_bridge_delivers_queued_cancel_before_provider_send() {
        use std::io::Cursor;
        use steerbox::domain::LoopStatus;
        use steerbox::user_command_inbox::{
            CommandKind, CommandStatus, ReadCommandReader, UserCommand, UserCommandInbox,
        };

        let fixture = Fixture::new(PROTOCOLS[0]);
        let cancel = UserCommand::new(
            "stdin-cancel",
            "operator",
            "project",
            "goal",
            "task",
            "loop",
            CommandKind::Cancel,
            "stdin-cancel",
            serde_json::json!({}),
        )
        .unwrap();
        let line = format!("{}\n", serde_json::to_string(&cancel).unwrap());
        let mut args: Vec<String> = fixture.args(false).collect();
        args.extend(["--stdin-commands".into(), "once".into()]);
        assert!(preflight(args.clone().into_iter()).is_err());

        let (transport, sends) = Transport::new(vec![]);
        let result = run_with_bridge(
            args.into_iter(),
            |prepared, credentials, events, calls| {
                assert!(matches!(credentials, CliCredentialResolver::Unconfigured));
                execute(prepared, fixture.protocol, transport, events, calls)
            },
            move |inbox, fallback, events_path| {
                let reader = ReadCommandReader::new(Cursor::new(line.into_bytes()));
                Ok(crate::provider_stdin::StdinCommandBridge::start(
                    reader,
                    inbox,
                    fallback,
                    events_path,
                )
                .unwrap())
            },
        );
        let error = result.unwrap_err();
        assert!(matches!(
            error.downcast_ref::<ProviderRunError>(),
            Some(ProviderRunError::Cancelled)
        ));
        assert_eq!(sends.get(), 0);
        let inbox = UserCommandInbox::open(fixture.config.commands_path());
        assert_eq!(
            inbox.latest("stdin-cancel").unwrap().status,
            CommandStatus::Applied
        );
        assert!(inbox.latest("stdin-reader-error-loop").is_err());
        let events = fixture.events();
        assert!(!events
            .iter()
            .any(|event| event.event_type == "model_call_started"));
        let state = StateStore::load(fixture.config.state_path()).unwrap();
        assert_eq!(state, StateStore::rebuild(&events).unwrap());
        assert_eq!(
            state.loop_run("loop").unwrap().status,
            LoopStatus::Cancelled
        );
    }

    #[test]
    fn stdin_read_failure_during_call_requests_cancel() {
        use std::sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            mpsc, Arc,
        };
        use std::time::Instant;
        use steerbox::domain::LoopStatus;
        use steerbox::user_command_inbox::{
            CommandRead, CommandStatus, NonBlockingCommandReader, UserCommandInbox,
            UserCommandInboxError,
        };

        struct FailAfterStart {
            fail: Arc<AtomicBool>,
            failed: Arc<AtomicBool>,
        }
        impl NonBlockingCommandReader for FailAfterStart {
            fn read_available(&mut self) -> Result<CommandRead, UserCommandInboxError> {
                if self.fail.load(Ordering::SeqCst) {
                    self.failed.store(true, Ordering::SeqCst);
                    Err(UserCommandInboxError::Io {
                        message: "synthetic stdin failure".into(),
                    })
                } else {
                    Ok(CommandRead::NoInput)
                }
            }
        }

        struct BlockingTransport {
            fail: Arc<AtomicBool>,
            sends: Arc<AtomicUsize>,
            release: mpsc::Receiver<()>,
        }
        impl ProviderTransport for BlockingTransport {
            fn send(
                &self,
                _: &str,
                _: Option<&str>,
                _: &str,
                _: Duration,
                _: bool,
            ) -> Result<TransportResponse, TransportError> {
                self.sends.fetch_add(1, Ordering::SeqCst);
                self.fail.store(true, Ordering::SeqCst);
                self.release
                    .recv_timeout(Duration::from_secs(10))
                    .expect("cancel client did not release the blocked response");
                answer(PROTOCOLS[0], "complete_loop")
            }
        }

        let fixture = Fixture::new(PROTOCOLS[0]);
        let mut args: Vec<String> = fixture.args(false).collect();
        args.extend(["--stdin-commands".into(), "once".into()]);
        let fail = Arc::new(AtomicBool::new(false));
        let failed = Arc::new(AtomicBool::new(false));
        let sends = Arc::new(AtomicUsize::new(0));
        let (release, blocked) = mpsc::channel();
        let monitor_inbox = UserCommandInbox::open(fixture.config.commands_path());
        let monitor = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let classified = monitor_inbox
                    .latest("stdin-reader-error-loop")
                    .is_ok_and(|entry| entry.status != CommandStatus::Pending);
                if classified {
                    let _ = release.send(());
                    return;
                }
                if Instant::now() >= deadline {
                    let _ = release.send(());
                    panic!("fallback cancel was not classified");
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        let result = run_with_bridge(
            args.into_iter(),
            |prepared, credentials, events, calls| {
                assert!(matches!(credentials, CliCredentialResolver::Unconfigured));
                assert!(matches!(prepared, Prepared::Single(_)));
                let transport = BlockingTransport {
                    fail: Arc::clone(&fail),
                    sends: Arc::clone(&sends),
                    release: blocked,
                };
                match prepared {
                    Prepared::Single(run) => run.run_with_transport(
                        transport,
                        events,
                        calls,
                        StreamReporter::new(Vec::new()),
                    ),
                    _ => unreachable!(),
                }
            },
            {
                let fail = Arc::clone(&fail);
                let failed = Arc::clone(&failed);
                move |inbox, fallback, events_path| {
                    let reader = FailAfterStart { fail, failed };
                    Ok(crate::provider_stdin::StdinCommandBridge::start(
                        reader,
                        inbox,
                        fallback,
                        events_path,
                    )
                    .unwrap())
                }
            },
        );
        let error = result.unwrap_err();
        let _ = monitor.join().unwrap();
        assert!(failed.load(Ordering::SeqCst));
        assert!(matches!(
            error.downcast_ref::<ProviderRunError>(),
            Some(ProviderRunError::Cancelled)
        ));
        assert_eq!(sends.load(Ordering::SeqCst), 1);
        let inbox = UserCommandInbox::open(fixture.config.commands_path());
        assert_eq!(
            inbox.latest("stdin-reader-error-loop").unwrap().status,
            CommandStatus::Applied
        );
        let events = fixture.events();
        let count = |kind: &str| {
            events
                .iter()
                .filter(|event| event.event_type == kind)
                .count()
        };
        assert_eq!(count("model_call_started"), 1);
        assert_eq!(count("loop_cancelled"), 1);
        assert_eq!(count("tool_call_requested"), 0);
        let state = StateStore::load(fixture.config.state_path()).unwrap();
        assert_eq!(state, StateStore::rebuild(&events).unwrap());
        assert_eq!(
            state.loop_run("loop").unwrap().status,
            LoopStatus::Cancelled
        );
    }

    #[test]
    fn stdin_failure_before_loop_start_does_not_poison_retry() {
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };
        use std::time::Instant;
        use steerbox::user_command_inbox::{
            CommandRead, NonBlockingCommandReader, UserCommandInbox, UserCommandInboxError,
        };

        struct FailAfterStart {
            fail: Arc<AtomicBool>,
            failed: Arc<AtomicBool>,
        }
        impl NonBlockingCommandReader for FailAfterStart {
            fn read_available(&mut self) -> Result<CommandRead, UserCommandInboxError> {
                if self.fail.load(Ordering::SeqCst) {
                    self.failed.store(true, Ordering::SeqCst);
                    Err(UserCommandInboxError::Io {
                        message: "synthetic stdin failure".into(),
                    })
                } else {
                    Ok(CommandRead::NoInput)
                }
            }
        }

        let fixture = Fixture::new(PROTOCOLS[0]);
        let mut args: Vec<String> = fixture.args(false).collect();
        args.extend(["--stdin-commands".into(), "once".into()]);
        let fail = Arc::new(AtomicBool::new(false));
        let failed = Arc::new(AtomicBool::new(false));
        let result = run_with_bridge(
            args.into_iter(),
            {
                let fail = Arc::clone(&fail);
                let failed = Arc::clone(&failed);
                move |_, _, _, _| {
                    fail.store(true, Ordering::SeqCst);
                    let deadline = Instant::now() + Duration::from_secs(2);
                    while !failed.load(Ordering::SeqCst) {
                        assert!(Instant::now() < deadline, "stdin reader did not fail");
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(ProviderRunError::InvalidRequest)
                }
            },
            {
                let fail = Arc::clone(&fail);
                let failed = Arc::clone(&failed);
                move |inbox, fallback, events_path| {
                    let reader = FailAfterStart { fail, failed };
                    Ok(crate::provider_stdin::StdinCommandBridge::start(
                        reader,
                        inbox,
                        fallback,
                        events_path,
                    )
                    .unwrap())
                }
            },
        );
        let error = result.unwrap_err();
        assert!(matches!(
            error.downcast_ref::<ProviderRunError>(),
            Some(ProviderRunError::InvalidRequest)
        ));
        let inbox = UserCommandInbox::open(fixture.config.commands_path());
        assert!(inbox.read_all().unwrap().is_empty());
        assert!(!fixture
            .events()
            .iter()
            .any(|event| event.event_type == "loop_started"));

        let (transport, sends) = Transport::new(vec![answer(PROTOCOLS[0], "complete_loop")]);
        let output = fixture.execute(false, transport).unwrap();
        assert!(output.contains("loop_status=Completed"));
        assert_eq!(sends.get(), 1);
        assert_eq!(
            inbox
                .read_all()
                .unwrap()
                .iter()
                .filter(|entry| entry.command.command_kind == CommandKind::Cancel)
                .count(),
            0
        );
    }

    #[test]
    fn stdin_incomplete_line_fails_bridge_start_before_provider() {
        use std::io::Cursor;
        use steerbox::user_command_inbox::ReadCommandReader;

        let fixture = Fixture::new(PROTOCOLS[0]);
        let mut args: Vec<String> = fixture.args(false).collect();
        args.extend(["--stdin-commands".into(), "once".into()]);
        let result = run_with_bridge(
            args.into_iter(),
            |_, _, _, _| panic!("provider must not run after a failed initial stdin poll"),
            move |inbox, fallback, events_path| {
                let reader =
                    ReadCommandReader::new(Cursor::new(b"partial-line-without-lf".to_vec()));
                crate::provider_stdin::StdinCommandBridge::start(
                    reader,
                    inbox,
                    fallback,
                    events_path,
                )
                .map_err(str::to_string)
            },
        );
        assert!(result.is_err());
        assert!(fixture.events().is_empty());
        assert!(steerbox::user_command_inbox::UserCommandInbox::open(
            fixture.config.commands_path()
        )
        .read_all()
        .unwrap()
        .is_empty());
    }

    #[test]
    fn cancel_after_running_projection_stops_before_step_and_send() {
        use steerbox::domain::LoopStatus;
        use steerbox::user_command_inbox::{
            CommandKind, CommandStatus, UserCommand, UserCommandInbox,
        };

        struct CancelBeforeSend {
            state: std::path::PathBuf,
            inbox: UserCommandInbox,
        }

        impl ProgressSink for CancelBeforeSend {
            fn report(&mut self, event: ProgressEvent) -> std::io::Result<()> {
                // The last start callback precedes the final command check.
                if event.subject == ProgressSubject::Model
                    && event.status == ProgressStatus::Started
                {
                    let state = StateStore::load(&self.state).unwrap();
                    assert_eq!(state.loop_run("loop").unwrap().status, LoopStatus::Running);
                    assert!(state.step("loop", "step-1").is_none());
                    let cancel = UserCommand::new(
                        "cancel",
                        "fixture-user",
                        "project",
                        "goal",
                        "task",
                        "loop",
                        CommandKind::Cancel,
                        "cancel",
                        serde_json::json!({}),
                    )
                    .unwrap();
                    self.inbox.submit(cancel).unwrap();
                }
                Ok(())
            }
        }

        let fixture = Fixture::new(PROTOCOLS[0]);
        let (transport, sends) = Transport::new(vec![]);
        let error = run_with(fixture.args(false), |prepared, _, events, calls| {
            let Prepared::Single(run) = prepared else {
                panic!("expected single observation");
            };
            let cancel = CancelBeforeSend {
                state: fixture.config.state_path(),
                inbox: UserCommandInbox::open(fixture.config.commands_path()),
            };
            let sink = ProviderProgress::observation(cancel, vec![], &events);
            run.run_with_transport(transport, events, calls, sink)
        })
        .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<ProviderRunError>(),
            Some(ProviderRunError::Cancelled)
        ));
        let inbox = UserCommandInbox::open(fixture.config.commands_path());
        assert_eq!(
            inbox.latest("cancel").unwrap().status,
            CommandStatus::Applied
        );
        assert_eq!(sends.get(), 0);
        assert!(fixture.calls().read_all().unwrap().is_empty());
        assert!(fixture.calls().read_failures().unwrap().is_empty());
        let events = fixture.events();
        assert!(!events.iter().any(|event| matches!(
            event.event_type.as_str(),
            "step_started" | "model_call_started" | "model_call_failed"
        )));
        let state = StateStore::load(fixture.config.state_path()).unwrap();
        assert_eq!(state, StateStore::rebuild(&events).unwrap());
        assert_eq!(
            state.loop_run("loop").unwrap().status,
            LoopStatus::Cancelled
        );
        let task = state.task_run("task").unwrap();
        assert_eq!(task.status, steerbox::domain::TaskRunStatus::Cancelled);
        assert_eq!(
            task.attempts[0].status,
            steerbox::domain::AttemptStatus::Cancelled
        );
        assert_eq!(task.object_version, 4);
        assert_eq!(task.budget.steps_used, 0);
        assert_eq!(task.budget.model_calls_used, 0);
        assert!(task.heartbeat_at.is_none());
    }

    #[test]
    fn pause_before_single_observation_stays_open_without_spending_budget() {
        use steerbox::domain::{LoopStatus, TaskRunStatus};
        use steerbox::user_command_inbox::{CommandKind, UserCommand, UserCommandInbox};
        let fixture = Fixture::new(PROTOCOLS[0]);
        let pause = UserCommand::new(
            "pause",
            "operator",
            "project",
            "goal",
            "task",
            "loop",
            CommandKind::Pause,
            "pause",
            serde_json::json!({}),
        )
        .unwrap();
        UserCommandInbox::open(fixture.config.commands_path())
            .submit(pause)
            .unwrap();
        let (transport, sends) = Transport::new(vec![]);
        let error = fixture.execute(false, transport).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<ProviderRunError>(),
            Some(ProviderRunError::Controller(LoopControllerError::Paused))
        ));
        assert_eq!(sends.get(), 0);
        let state = StateStore::load(fixture.config.state_path()).unwrap();
        assert_eq!(state, StateStore::rebuild(&fixture.events()).unwrap());
        assert_eq!(state.loop_run("loop").unwrap().status, LoopStatus::Paused);
        let task = state.task_run("task").unwrap();
        assert_eq!(task.status, TaskRunStatus::Running);
        assert_eq!(task.budget.steps_used, 0);
        assert_eq!(task.budget.model_calls_used, 0);
        assert!(task.finished_at.is_none());
    }

    #[test]
    fn closing_projection_repairs_a_transient_start_failure() {
        struct RecoveringPath(std::path::PathBuf);

        impl ProviderTransport for RecoveringPath {
            fn send(
                &self,
                _: &str,
                _: Option<&str>,
                _: &str,
                _: Duration,
                _: bool,
            ) -> Result<TransportResponse, TransportError> {
                fs::rename(&self.0, self.0.with_extension("obstruction")).unwrap();
                answer(PROTOCOLS[0], "complete_loop")
            }
        }

        let fixture = Fixture::new(PROTOCOLS[0]);
        let path = fixture.config.state_path();
        fs::create_dir(&path).unwrap();
        projected_observation(&fixture, RecoveringPath(path.clone())).unwrap();
        assert_eq!(fixture.calls().read_all().unwrap().len(), 1);
        assert!(fixture.calls().read_failures().unwrap().is_empty());
        assert_eq!(
            StateStore::load(path).unwrap(),
            StateStore::rebuild(&fixture.events()).unwrap()
        );
    }

    #[test]
    fn unavailable_initial_projection_does_not_change_provider_accounting() {
        use steerbox::state_store::StateStoreError;

        for timeout in [false, true] {
            let fixture = Fixture::new(PROTOCOLS[0]);
            fs::create_dir(fixture.config.state_path()).unwrap();
            let reply = if timeout {
                Err(TransportError::Timeout)
            } else {
                answer(fixture.protocol, "complete_loop")
            };
            let (transport, sends) = Transport::new(vec![reply]);
            let error = projected_observation(&fixture, transport).unwrap_err();
            assert_eq!(sends.get(), 1);
            let failures = fixture.calls().read_failures().unwrap();
            assert_eq!(failures.len(), usize::from(timeout));
            assert_eq!(
                fixture.calls().read_all().unwrap().len(),
                usize::from(!timeout)
            );
            if timeout {
                assert_eq!(failures[0].failure_class, "timeout");
                let both = error
                    .downcast_ref::<ExecutionAndProjectionFailed>()
                    .unwrap();
                assert_eq!(both.projection().0, "state persist");
                assert!(matches!(
                    both.original(),
                    ProviderRunError::Controller(LoopControllerError::ModelAdapter(
                        ModelAdapterError::Provider {
                            class: ProviderErrorClass::Timeout
                        }
                    ))
                ));
            } else {
                assert!(error.is::<StateStoreError>());
            }
            let events = fixture.events();
            let kinds: Vec<_> = events.iter().map(|e| e.event_type.as_str()).collect();
            assert!(kinds.contains(&"loop_started"));
            assert!(kinds.contains(&"step_started"));
            assert!(kinds.contains(&"model_call_started"));
            assert!(!kinds.contains(&"model_recovery_planned"));
            assert_eq!(kinds.contains(&"model_call_failed"), timeout);
            assert_eq!(kinds.contains(&"loop_completed"), !timeout);
            StateStore::rebuild(&events).unwrap();
        }
    }

    #[test]
    fn projection_failure_neither_masks_original_error_nor_reports_success() {
        use steerbox::state_store::StateStoreError;

        for (execution_fails, projection_fails) in [(true, false), (false, true), (true, true)] {
            let fixture = Fixture::new(PROTOCOLS[0]);
            if projection_fails {
                fs::create_dir(fixture.config.state_path()).unwrap();
            }
            let reply = if execution_fails {
                Err(TransportError::Timeout)
            } else {
                answer(fixture.protocol, "complete_loop")
            };
            let (transport, sends) = Transport::new(vec![reply]);
            let error = fixture.execute(false, transport).unwrap_err();
            assert_eq!(sends.get(), 1);
            assert_eq!(fixture.config.state_path().is_dir(), projection_fails);
            assert!(!error.to_string().contains("loop_status=Completed"));
            if !execution_fails {
                assert!(matches!(
                    error.downcast_ref::<StateStoreError>(),
                    Some(StateStoreError::Io { .. })
                ));
                continue;
            }
            let original = if projection_fails {
                let both = error
                    .downcast_ref::<ExecutionAndProjectionFailed>()
                    .unwrap();
                let (stage, diagnostic) = both.projection();
                assert_eq!(stage, "state persist");
                assert_eq!(
                    error.to_string(),
                    "provider execution failed: Timeout; state projection failed at state persist"
                );
                assert!(matches!(
                    diagnostic.downcast_ref::<StateStoreError>(),
                    Some(StateStoreError::Io { .. })
                ));
                assert!(both.source().unwrap().is::<ProviderRunError>());
                both.original()
            } else {
                assert!(fixture.config.state_path().is_file());
                error.downcast_ref::<ProviderRunError>().unwrap()
            };
            assert!(matches!(
                original,
                ProviderRunError::Controller(LoopControllerError::ModelAdapter(
                    ModelAdapterError::Provider {
                        class: ProviderErrorClass::Timeout
                    }
                ))
            ));
        }
    }

    #[test]
    fn bad_history_preserves_execution_category_without_printing_diagnostics() {
        use steerbox::domain::EventEnvelope;
        use steerbox::event_log::EventLogError;
        use steerbox::state_store::StateStoreError;

        for recovering in [false, true] {
            let fixture = Fixture::new(PROTOCOLS[0]);
            let error = run_with(fixture.args(recovering), |_, _, mut events, _| {
                if recovering {
                    let orphan = EventEnvelope::new(
                        "loop_run",
                        "private-event-marker",
                        "loop_failed",
                        "loop",
                        "loop",
                        serde_json::json!({"summary": "private-body-marker"}),
                    )
                    .unwrap();
                    events.append(orphan).unwrap();
                    Err(ProviderRunError::RecoveryDeadlineExceeded)
                } else {
                    fs::write(
                        events.path(),
                        b"{\"schema_version\":\"private-body-marker\"}\n",
                    )
                    .unwrap();
                    Err(ProviderRunError::DuplicateRunIdentity)
                }
            })
            .unwrap_err();
            let both = error
                .downcast_ref::<ExecutionAndProjectionFailed>()
                .unwrap();
            let (stage, diagnostic) = both.projection();
            let expected = if recovering {
                assert_eq!(stage, "state rebuild");
                assert!(matches!(
                    diagnostic.downcast_ref::<StateStoreError>(),
                    Some(StateStoreError::InvalidTransition { .. })
                ));
                "provider execution failed: RecoveryDeadlineExceeded; state projection failed at state rebuild"
            } else {
                assert_eq!(stage, "history read");
                assert!(matches!(
                    diagnostic.downcast_ref::<EventLogError>(),
                    Some(EventLogError::InvalidEvent { line: 1, .. })
                ));
                "provider execution failed: DuplicateRunIdentity; state projection failed at history read"
            };
            assert_eq!(error.to_string(), expected);
            assert_eq!(format!("{error:?}"), expected);
        }
    }

    #[test]
    fn combined_failure_does_not_format_private_diagnostics() {
        use steerbox::state_store::StateStoreError;

        let error = ExecutionAndProjectionFailed {
            original: ProviderRunError::Controller(LoopControllerError::ModelAdapterNotFound(
                "private-model-marker".into(),
            )),
            projection: Box::new(StateStoreError::InvalidTransition {
                event_id: "private-event-marker".into(),
                reason: "private-reason-marker".into(),
            }),
            stage: "state rebuild",
        };
        let expected = "provider execution failed; state projection failed at state rebuild";
        assert_eq!(error.to_string(), expected);
        assert_eq!(format!("{error:?}"), expected);

        let wrapped = ExecutionAndProjectionFailed {
            original: ProviderRunError::Controller(LoopControllerError::StopConditionAuditFailed {
                original_error: Box::new(LoopControllerError::ModelAdapter(
                    ModelAdapterError::Provider {
                        class: ProviderErrorClass::RateLimit,
                    },
                )),
                audit_error: Box::new(LoopControllerError::ProgressReport(
                    "private-audit-marker".into(),
                )),
            }),
            ..error
        };
        let expected = "provider execution failed: StopConditionAuditFailed: RateLimit; state projection failed at state rebuild";
        assert_eq!(wrapped.to_string(), expected);
        assert_eq!(format!("{wrapped:?}"), expected);
    }

    #[test]
    fn projection_preserves_nested_stop_and_close_categories() {
        use LoopControllerError as Controller;
        let private = || Box::new(Controller::ProgressReport("private-diagnostic".into()));
        for (original, category) in [
            (
                ProviderRunError::Controller(Controller::MarkdownActionRejected {
                    audit_seq: 123,
                    cause: ModelAdapterError::EmptyModelId,
                }),
                "MarkdownActionRejected",
            ),
            (
                ProviderRunError::Controller(Controller::UpgradeSecurityBlocked {
                    audit_seq: 456,
                    cause: ModelAdapterError::EmptyModelId,
                }),
                "UpgradeSecurityBlocked",
            ),
            (
                ProviderRunError::Controller(Controller::PolicyDenied {
                    audit_seq: Some(789),
                    decision: steerbox::policy_gate::PolicyDecision::Block,
                    reason: "private-reason-marker".into(),
                }),
                "PolicyDenied",
            ),
            (
                ProviderRunError::Controller(Controller::RouteDeadlineExceeded),
                "RouteDeadlineExceeded",
            ),
            (
                ProviderRunError::Controller(Controller::InitialProgressAndCloseFailed {
                    original_error: private(),
                    close_error: private(),
                }),
                "InitialProgressAndCloseFailed",
            ),
            (
                ProviderRunError::StopAuditAndCloseFailed {
                    stop_error: Box::new(Controller::StopConditionAuditFailed {
                        original_error: Box::new(Controller::Paused),
                        audit_error: private(),
                    }),
                    close_error: private(),
                },
                "StopAuditAndCloseFailed: StopConditionAuditFailed: Paused",
            ),
            (
                ProviderRunError::Controller(Controller::ModelCallAndProgressFailed {
                    original_error: Box::new(ModelAdapterError::Provider {
                        class: ProviderErrorClass::Timeout,
                    }),
                    progress_error: private(),
                }),
                "ModelCallAndProgressFailed: Timeout",
            ),
        ] {
            let error = ExecutionAndProjectionFailed {
                original,
                projection: private(),
                stage: "state persist",
            };
            let expected = format!(
                "provider execution failed: {category}; state projection failed at state persist"
            );
            assert_eq!(error.to_string(), expected);
            assert_eq!(format!("{error:?}"), expected);
        }
    }
}
