//! Caller-selected, ordered fallback for observation only.
use super::recovery::DeadlineTransport;
use super::*;
use crate::http_transport::HttpAnthropicTransport;
use crate::loop_controller::ResolvedProviderCandidate;
use std::time::Instant;

const ROUTED_STEPS: [&str; 3] = ["step-1", "step-1:fallback:1", "step-1:fallback:2"];

pub struct ForegroundRoutedProviderRun {
    candidates: Vec<ForegroundProviderRun>,
    timeout: Duration,
}

impl ForegroundProviderRun {
    /// Freeze all bindings before opening history or resolving any credential.
    pub fn prepare_routed(
        config: &RuntimeConfig,
        request: ProviderRunRequest,
        fallback_models: Vec<String>,
        total_timeout_ms: u64,
    ) -> Result<ForegroundRoutedProviderRun, ProviderRunError> {
        if !(1..=2).contains(&fallback_models.len()) || !(1..=120_000).contains(&total_timeout_ms) {
            return Err(ProviderRunError::InvalidRequest);
        }
        if ROUTED_STEPS[..=fallback_models.len()].contains(&request.loop_run_id.as_str()) {
            return Err(ProviderRunError::InvalidRequest);
        }
        let mut models = vec![request.model_id.clone()];
        for model in &fallback_models {
            if model.trim().is_empty() || models.contains(model) {
                return Err(ProviderRunError::InvalidRequest);
            }
            models.push(model.clone());
        }
        let mut candidates = Vec::with_capacity(models.len());
        for (index, model) in models.iter().enumerate() {
            let mut selected = request.clone();
            selected.model_id = model.clone();
            let bound = Self::prepare_bound(config, selected, None, None, None, |route| {
                route.candidate_models = models.clone();
                if index == 0 {
                    route.fallback_chain = fallback_models.clone();
                } else {
                    route
                        .route_decision_id
                        .push_str(&format!(":fallback:{index}"));
                }
            })?;
            if bound
                .profile
                .effect
                .as_ref()
                .is_some_and(|effect| effect.automatic_upgrade)
            {
                return Err(ProviderRunError::InvalidRequest);
            }
            candidates.push(bound);
        }
        Ok(ForegroundRoutedProviderRun {
            candidates,
            timeout: Duration::from_millis(total_timeout_ms),
        })
    }
}

impl ForegroundRoutedProviderRun {
    pub fn run_with_resolver<R: CredentialResolver + Clone + 'static, S: ProgressSink + 'static>(
        self,
        resolver: R,
        events: EventLog,
        calls: ModelCallStore,
        sink: S,
    ) -> Result<ProviderRunOutcome, ProviderRunError> {
        let deadline = Instant::now() + self.timeout;
        let mut openai = None;
        let mut anthropic = None;
        for candidate in &self.candidates {
            if candidate.profile.endpoint_protocol == ANTHROPIC_MESSAGES_PROTOCOL {
                if anthropic.is_none() {
                    anthropic = Some(
                        HttpAnthropicTransport::new(resolver.clone())
                            .map_err(|_| ProviderRunError::TransportBuild)?
                            .with_deadline(deadline),
                    );
                }
            } else if openai.is_none() {
                openai = Some(
                    HttpProviderTransport::new(resolver.clone())
                        .map_err(|_| ProviderRunError::TransportBuild)?
                        .with_deadline(deadline),
                );
            }
        }
        self.run(openai, anthropic, events, calls, sink, deadline)
    }

    pub fn run_with_transports<
        T: ProviderTransport + 'static,
        A: AnthropicTransport + 'static,
        S: ProgressSink + 'static,
    >(
        self,
        openai: T,
        anthropic: A,
        events: EventLog,
        calls: ModelCallStore,
        sink: S,
    ) -> Result<ProviderRunOutcome, ProviderRunError> {
        let deadline = Instant::now() + self.timeout;
        self.run(Some(openai), Some(anthropic), events, calls, sink, deadline)
    }

    fn run<
        T: ProviderTransport + 'static,
        A: AnthropicTransport + 'static,
        S: ProgressSink + 'static,
    >(
        self,
        openai: Option<T>,
        anthropic: Option<A>,
        events: EventLog,
        calls: ModelCallStore,
        sink: S,
        deadline: Instant,
    ) -> Result<ProviderRunOutcome, ProviderRunError> {
        let primary = &self.candidates[0];
        let entry = primary.route.clone();
        let limit = primary.reported_token_limit;
        let request = &primary.request;
        let events = lock_run(events)?;
        reject_reused_observation_identity(
            &events,
            &calls,
            request,
            &ROUTED_STEPS[..self.candidates.len()],
        )?;
        let inbox = UserCommandInbox::open(events.path().with_file_name("commands.jsonl"));
        let tools = ToolCallRecordStore::open(tool_call_store_path(events.path()))?;
        let mut goal = GoalContract::new(
            &request.goal_id,
            &request.project_id,
            &request.objective,
            Vec::new(),
            Vec::new(),
            vec!["model_result_recorded".into()],
        );
        goal.allowed_models = entry.candidate_models.clone();
        let n = self.candidates.len() as u32;
        let openai = openai.map(Rc::new);
        let anthropic = anthropic.map(Rc::new);
        let mut candidates = Vec::new();
        for (index, bound) in self.candidates.into_iter().enumerate() {
            let profile = bound.profile;
            let adapter: Box<dyn ResolvedModelAdapter> = match profile.endpoint_protocol.as_str() {
                ANTHROPIC_MESSAGES_PROTOCOL => Box::new(
                    AnthropicAdapter::new(
                        &profile.provider,
                        &profile.endpoint,
                        DeadlineTransport {
                            inner: anthropic
                                .clone()
                                .ok_or(ProviderRunError::UnsupportedProtocol)?,
                            deadline,
                        },
                        profile.auth_ref.clone(),
                    )
                    .with_endpoint_mode(profile.endpoint_mode)
                    .with_model_id(&profile.model_id),
                ),
                OPENAI_COMPATIBLE_CHAT_PROTOCOL | OPENAI_RESPONSES_PROTOCOL => Box::new(
                    profile.build_openai_adapter(DeadlineTransport {
                        inner: openai
                            .clone()
                            .ok_or(ProviderRunError::UnsupportedProtocol)?,
                        deadline,
                    })?,
                ),
                _ => return Err(ProviderRunError::UnsupportedProtocol),
            };
            let req = bound.request;
            candidates.push(ResolvedProviderCandidate {
                adapter,
                request: ModelRequest {
                    model_id: req.model_id,
                    goal_id: req.goal_id,
                    loop_run_id: req.loop_run_id,
                    step_id: ROUTED_STEPS[index].into(),
                    objective: req.objective,
                    observation: req.observation,
                },
                pack: bound.prompt,
                route: bound.route,
            });
        }
        let request = &candidates[0].request;
        let mut controller = ReadOnlyLoopController::start_with_progress_sink(
            events,
            goal,
            &request.loop_run_id,
            &entry.task_id,
            LoopBudget::new(n, 0, n, n, 0, n, n, n),
            sink,
        )?
        .with_model_call_store(calls)
        .with_command_inbox(inbox)
        .with_tool_call_store(tools);
        configure_reported_token_budget(&mut controller, limit).or_else(|error| {
            controller.close_failed_foreground_run()?;
            Err(error)
        })?;
        let mut candidates = candidates.into_iter();
        let decision = controller
            .run_resolved_routed_model_step(&entry, "step-1", |_, model| {
                if deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis()
                    == 0
                {
                    return Err(LoopControllerError::RouteDeadlineExceeded);
                }
                candidates
                    .next()
                    .filter(|candidate| candidate.route.selected_model == model)
                    .ok_or_else(|| LoopControllerError::ModelAdapterNotFound(model.to_owned()))
            })
            .map_err(|error| close_observation_error(&mut controller, error))?;
        Ok(ProviderRunOutcome {
            decision,
            loop_status: controller.status(),
            reported_token_budget: controller.task_run().reported_token_budget.clone(),
        })
    }
}
