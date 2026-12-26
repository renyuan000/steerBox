//! A single advisory review. The human approval record remains pending.
use crate::CliCredentialResolver;
use std::error::Error;
use steerbox::approval_contract::{ApprovalRecord, ApprovalStatus, ApprovalStore};
use steerbox::approval_model;
use steerbox::domain::EventEnvelope;
use steerbox::event_log::EventLog;
use steerbox::model_call_store::ModelCallStore;
use steerbox::provider_runner::{
    ForegroundProviderRun, ProviderRunError, ProviderRunOutcome, ProviderRunRequest,
};
use steerbox::runtime_config::RuntimeConfig;
use steerbox::state_store::StateStore;
use steerbox::stream_reporter::StreamReporter;
use steerbox::tool_registry::ToolRegistry;

pub fn status(mut args: impl Iterator<Item = String>) -> Result<String, Box<dyn Error>> {
    use crate::profile_cli::{private_fields, safe_id};
    let path = args.next().ok_or("missing config")?;
    if args.next().is_some() {
        return Err("unexpected approval status argument".into());
    }
    let config = RuntimeConfig::load(path).map_err(|_| "invalid configuration")?;
    let private = private_fields(&config);
    let records =
        ApprovalStore::inspect(config.approvals_path()).map_err(|_| "invalid approval history")?;
    let now = chrono::Utc::now();
    let mut rows = Vec::new();
    for record in records {
        let request = record.request;
        if request.project_id != config.project_ref {
            continue;
        }
        let safe = |id: &str| safe_id(id, false) && !private.contains(id);
        if request.request_id.len() > 512
            || private.contains(request.request_id.as_str())
            || !request.request_id.split(':').all(safe)
            || !safe(&request.task_run_id)
            || !safe(&request.tool_id)
        {
            return Err("unsafe approval metadata".into());
        }
        let effective = match record.status {
            ApprovalStatus::Pending | ApprovalStatus::Approved if request.expires_at <= now => {
                ApprovalStatus::Expired
            }
            status => status,
        };
        rows.push(serde_json::json!({
            "request_id": request.request_id, "task_run_id": request.task_run_id,
            "tool_id": request.tool_id, "status": record.status,
            "effective_status": effective, "expires_at": request.expires_at,
        }));
    }
    Ok(serde_json::to_string_pretty(&rows)?)
}

fn pending(config: &RuntimeConfig, id: &str) -> Result<ApprovalRecord, Box<dyn Error>> {
    let record = ApprovalStore::open(config.approvals_path())
        .read_all()?
        .into_iter()
        .find(|row| row.request.request_id == id)
        .ok_or("unknown approval request")?;
    let request = &record.request;
    let now = chrono::Utc::now();
    if record.status != ApprovalStatus::Pending
        || request.created_at > now
        || request.expires_at <= now
        || request.project_id != config.project_ref
        || request.data_class != "metadata_only"
    {
        return Err("expected an active metadata-only request for this project".into());
    }
    Ok(record)
}

pub fn run(args: impl Iterator<Item = String>, offline: bool) -> Result<String, Box<dyn Error>> {
    run_with(args, offline, |prepared, events, calls| {
        let progress = crate::provider_cli::ProviderProgress::observation(
            StreamReporter::new(std::io::stdout()),
            std::io::stderr(),
            &events,
        );
        prepared.run_with_resolver(CliCredentialResolver::Environment, events, calls, progress)
    })
}

fn run_with(
    mut args: impl Iterator<Item = String>,
    offline: bool,
    execute: impl FnOnce(
        ForegroundProviderRun,
        EventLog,
        ModelCallStore,
    ) -> Result<ProviderRunOutcome, ProviderRunError>,
) -> Result<String, Box<dyn Error>> {
    let config = RuntimeConfig::load(args.next().ok_or("missing config")?)?;
    let id = args.next().ok_or("missing request_id")?;
    let run = args.next().ok_or("missing review_run_id")?;
    if !offline
        && (args.next().as_deref() != Some("--credential-source")
            || args.next().as_deref() != Some("env"))
    {
        return Err("review requires explicit --credential-source env".into());
    }
    if args.next().is_some() || run.trim().is_empty() {
        return Err("invalid review arguments".into());
    }
    let model = approval_model::current(&config)?.ok_or("select an approval model first")?;
    let record = pending(&config, &id)?;
    let registry = ToolRegistry::baseline()?;
    let tool = registry
        .get(&record.request.tool_id)
        .ok_or("unregistered review tool")?;
    // Keep all user-supplied descriptions, paths and approval fields out of the prompt.
    let metadata = serde_json::json!({
        "name":tool.name, "purpose":tool.description,
        "side_effect":tool.side_effect_class.audit_label(), "risk":tool.risk_level
    });
    let loop_id = format!("approval-review:{run}");
    let prepared = ForegroundProviderRun::prepare(&config, ProviderRunRequest {
        project_id: config.project_ref.clone(),
        goal_id: format!("approval:{id}"),
        loop_run_id: loop_id.clone(),
        task_run_id: format!("approval-review-task:{run}"),
        model_id: model.model_id.clone(),
        objective: "Assess only the inherent risk of the tool metadata. Use decision request_human and summary exactly LOW_RISK, HIGH_RISK or NEEDS_CONTEXT. Human authorization remains required.".into(),
        observation: metadata.to_string(),
    })?;
    if offline {
        return Ok(format!(
            "preflight=passed approval_model={} execution=disabled credentials=not_checked transport=not_checked history=not_checked",
            model.model_id
        ));
    }
    let mut events = EventLog::open(config.events_path())?;
    let _writer = events.try_run_writer()?;
    let result = execute(
        prepared,
        events,
        ModelCallStore::open(config.model_calls_path())?,
    );
    // These failures precede identity validation or reject an existing run.
    if let Err(
        error @ (ProviderRunError::DuplicateRunIdentity
        | ProviderRunError::RunHistoryUnavailable
        | ProviderRunError::TransportBuild),
    ) = result
    {
        return Err(error.into());
    }
    let review = match result {
        Err(error) => Err(("execution_failed", Box::new(error) as Box<dyn Error>)),
        Ok(outcome) => assess(&config, &record, &loop_id, &model.model_id, outcome),
    };
    let pending_human = matches!(&review, Ok("HIGH_RISK" | "NEEDS_CONTEXT"));
    let (kind, mut payload) = match &review {
        Ok(risk) => (
            "approval_review_completed",
            serde_json::json!({"model_id":model.model_id, "risk":risk}),
        ),
        Err((reason, _)) => (
            "approval_review_failed",
            serde_json::json!({"model_id":model.model_id, "reason":reason}),
        ),
    };
    if pending_human {
        payload["approval_request_id"] = serde_json::json!(record.request.request_id);
        payload["disposition"] = serde_json::json!("pending_human");
    }
    let audit = (|| -> Result<(), Box<dyn Error>> {
        let mut event = EventEnvelope::new(
            "approval_review",
            format!("{loop_id}:{kind}"),
            kind,
            &loop_id,
            &loop_id,
            payload,
        )?;
        event.project_id = Some(config.project_ref.clone());
        event.goal_id = Some(format!("approval:{id}"));
        event.loop_run_id = Some(loop_id);
        EventLog::open(config.events_path())?.append(event)?;
        Ok(())
    })();
    let projection = (|| -> Result<(), Box<dyn Error>> {
        let events = EventLog::open(config.events_path())?.read_all()?;
        StateStore::rebuild(&events)?.persist(config.state_path())?;
        Ok(())
    })();
    let mut result = review.map_err(|(_, error)| error);
    for (stage, status) in [("audit", audit), ("projection", projection)] {
        if let Err(error) = status {
            let failure = format!("approval review {stage} failed: {error}");
            result = Err(match result {
                Ok(_) => failure.into(),
                Err(primary) => format!("{primary}; {failure}").into(),
            });
        }
    }
    let risk = result?;
    let mut output = format!(
        "approval_model={} risk={risk} authorization=unchanged",
        model.model_id
    );
    if pending_human {
        let request_id = serde_json::json!(record.request.request_id);
        output.push_str(&format!(
            " approval_request_id={request_id} disposition=pending_human"
        ));
    }
    Ok(output)
}

fn assess(
    config: &RuntimeConfig,
    record: &ApprovalRecord,
    loop_id: &str,
    model_id: &str,
    outcome: ProviderRunOutcome,
) -> Result<&'static str, (&'static str, Box<dyn Error>)> {
    let current = pending(config, &record.request.request_id)
        .map_err(|error| ("request_recheck_failed", error))?;
    if &current != record {
        return Err((
            "request_changed",
            "approval request changed during review".into(),
        ));
    }
    let events = EventLog::open(config.events_path())
        .and_then(|log| log.read_all())
        .map_err(|error| ("history_unavailable", Box::new(error) as Box<dyn Error>))?;
    let mut replies = events.iter().filter(|e| {
        e.loop_run_id.as_deref() == Some(loop_id)
            && e.event_type == "model_call_completed"
            && e.payload["model_id"] == model_id
    });
    let summary = replies.next().and_then(|e| e.payload["summary"].as_str());
    if replies.next().is_some()
        || outcome.decision != steerbox::model_adapter::ModelDecision::RequestHuman
    {
        return Err((
            "invalid_response",
            "invalid approval review response".into(),
        ));
    }
    match summary {
        Some("LOW_RISK") => Ok("LOW_RISK"),
        Some("HIGH_RISK") => Ok("HIGH_RISK"),
        Some("NEEDS_CONTEXT") => Ok("NEEDS_CONTEXT"),
        _ => Err(("invalid_risk", "invalid approval risk assessment".into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::time::Duration;
    use steerbox::approval_contract::{ApprovalError, ApprovalRequest};
    use steerbox::provider_adapter::{ProviderTransport, TransportError, TransportResponse};

    struct Relay<'a> {
        suffix: &'a str,
        calls: &'a Cell<usize>,
    }

    impl ProviderTransport for Relay<'_> {
        fn send(
            &self,
            endpoint: &str,
            _: Option<&str>,
            body: &str,
            _: Duration,
            _: bool,
        ) -> Result<TransportResponse, TransportError> {
            self.calls.set(self.calls.get() + 1);
            assert_eq!(
                endpoint,
                format!("https://{}.example.test/infer", self.suffix)
            );
            let request: serde_json::Value = serde_json::from_str(body).unwrap();
            assert_eq!(request["model"], format!("wire-{}", self.suffix));
            for value in [
                "local-summary",
                "local-capability",
                "local-request",
                "local-session",
                "local-task",
            ] {
                assert!(!body.contains(value), "leaked {value}");
            }
            assert!(body.contains("git status"));
            let summary = match self.suffix {
                "a" => "HIGH_RISK",
                "b" => "NEEDS_CONTEXT",
                "c" => "LOW_RISK",
                _ => "invalid",
            };
            let reply =
                serde_json::json!({"decision":"request_human","summary":summary}).to_string();
            Ok(TransportResponse::body(
                200,
                serde_json::json!({
                    "id":"review-fixture", "model":request["model"],
                    "choices":[{"message":{"content":reply},"finish_reason":"stop"}]
                })
                .to_string(),
            ))
        }
    }

    fn fixture() -> (tempfile::TempDir, RuntimeConfig, ApprovalRecord) {
        fixture_with_window(-5, 5)
    }

    fn fixture_with_window(
        created_offset_minutes: i64,
        expires_offset_minutes: i64,
    ) -> (tempfile::TempDir, RuntimeConfig, ApprovalRecord) {
        std::fs::create_dir_all("/temp/steerbox").unwrap();
        let root = tempfile::Builder::new()
            .prefix("approval-review-")
            .tempdir_in("/temp/steerbox")
            .unwrap();
        let project = root.path().file_name().unwrap().to_str().unwrap();
        let config = RuntimeConfig::from_json_str(&serde_json::json!({
            "schema_version":1,"project_ref":project,"data_root":root.path(),
            "model_profiles":(["a","b","c","d"].map(|suffix| serde_json::json!({
                "model_id":format!("review-{suffix}"), "provider":format!("relay-{suffix}"),
                "endpoint":format!("https://{suffix}.example.test/infer"), "endpoint_mode":"full_url",
                "wire_model":format!("wire-{suffix}"),"auth_ref":"env:REVIEW_FIXTURE","capabilities":["text"]
            })))
        }).to_string()).unwrap();
        config.write_json(config.config_path()).unwrap();
        let store = ApprovalStore::open(config.approvals_path());
        let now = chrono::Utc::now();
        let record = store
            .submit(
                ApprovalRequest::at(
                    "local-request",
                    project,
                    "local-session",
                    "local-task",
                    "git_status",
                    "local-capability",
                    "metadata_only",
                    "local-summary",
                    now + chrono::Duration::minutes(created_offset_minutes),
                    now + chrono::Duration::minutes(expires_offset_minutes),
                )
                .unwrap(),
            )
            .unwrap();
        (root, config, record)
    }

    #[test]
    fn pending_rejects_future_request() {
        let (_root, config, record) = fixture_with_window(5, 10);
        assert_eq!(record.status, ApprovalStatus::Pending);
        assert_eq!(
            pending(&config, "local-request").unwrap_err().to_string(),
            "expected an active metadata-only request for this project"
        );
    }

    #[test]
    fn pending_rejects_expired_request() {
        let (_root, config, record) = fixture_with_window(-10, -5);
        assert_eq!(record.status, ApprovalStatus::Pending);
        assert_eq!(
            pending(&config, "local-request").unwrap_err().to_string(),
            "expected an active metadata-only request for this project"
        );
    }

    #[test]
    fn pending_preserves_approval_store_lock_error() {
        let (_root, config, record) = fixture();
        let mut lock_path = config.approvals_path().into_os_string();
        lock_path.push(".lock");
        let held_lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(lock_path)
            .unwrap();
        held_lock.try_lock().unwrap();
        let error = pending(&config, "local-request").unwrap_err();
        assert!(
            matches!(
                error.downcast_ref::<ApprovalError>(),
                Some(ApprovalError::Initialization(message))
                    if message == "approval store is busy or locking is unsupported"
            ),
            "{error}"
        );
        held_lock.unlock().unwrap();
        drop(held_lock);
        assert_eq!(pending(&config, "local-request").unwrap(), record);
    }

    #[test]
    fn review_projects_running_task_during_synthetic_call() {
        use steerbox::domain::{LoopStatus, TaskRunStatus};

        struct ObserveDuringCall<'a> {
            state_path: std::path::PathBuf,
            relay: Relay<'a>,
        }

        impl ProviderTransport for ObserveDuringCall<'_> {
            fn send(
                &self,
                endpoint: &str,
                token: Option<&str>,
                body: &str,
                timeout: Duration,
                streaming: bool,
            ) -> Result<TransportResponse, TransportError> {
                let state = StateStore::load(&self.state_path).unwrap();
                assert_eq!(
                    state.loop_run("approval-review:running").unwrap().status,
                    LoopStatus::Running
                );
                assert_eq!(
                    state
                        .task_run("approval-review-task:running")
                        .unwrap()
                        .status,
                    TaskRunStatus::Running
                );
                self.relay.send(endpoint, token, body, timeout, streaming)
            }
        }

        let (_root, config, _) = fixture();
        approval_model::select(&config, Some("review-c")).unwrap();
        let sent = Cell::new(0);
        let args = [
            config.config_path().display().to_string(),
            "local-request".into(),
            "running".into(),
            "--credential-source".into(),
            "env".into(),
        ];
        let output = run_with(args.into_iter(), false, |prepared, events, calls| {
            let progress = crate::provider_cli::ProviderProgress::observation(
                StreamReporter::new(Vec::new()),
                Vec::new(),
                &events,
            );
            prepared.run_with_transport(
                ObserveDuringCall {
                    state_path: config.state_path(),
                    relay: Relay {
                        suffix: "c",
                        calls: &sent,
                    },
                },
                events,
                calls,
                progress,
            )
        })
        .unwrap();
        assert!(output.contains("risk=LOW_RISK authorization=unchanged"));
        assert_eq!(sent.get(), 1);
        let events = EventLog::read_existing(config.events_path()).unwrap();
        let state = StateStore::load(config.state_path()).unwrap();
        assert_eq!(state, StateStore::rebuild(&events).unwrap());
        assert_eq!(
            pending(&config, "local-request").unwrap().status,
            ApprovalStatus::Pending
        );
    }

    #[test]
    fn review_repairs_temporarily_unavailable_start_projection() {
        struct RestoreStatePath<'a> {
            path: std::path::PathBuf,
            relay: Relay<'a>,
        }

        impl ProviderTransport for RestoreStatePath<'_> {
            fn send(
                &self,
                endpoint: &str,
                token: Option<&str>,
                body: &str,
                timeout: Duration,
                streaming: bool,
            ) -> Result<TransportResponse, TransportError> {
                assert!(self.path.is_dir());
                std::fs::rename(&self.path, self.path.with_extension("blocked")).unwrap();
                self.relay.send(endpoint, token, body, timeout, streaming)
            }
        }

        let (_root, config, record) = fixture();
        approval_model::select(&config, Some("review-c")).unwrap();
        std::fs::create_dir(config.state_path()).unwrap();
        let calls = Cell::new(0);
        let args = [
            config.config_path().display().to_string(),
            "local-request".into(),
            "restore-projection".into(),
            "--credential-source".into(),
            "env".into(),
        ];
        let result = run_with(args.into_iter(), false, |prepared, events, store| {
            let progress = crate::provider_cli::ProviderProgress::observation(
                StreamReporter::new(Vec::new()),
                Vec::new(),
                &events,
            );
            prepared.run_with_transport(
                RestoreStatePath {
                    path: config.state_path(),
                    relay: Relay {
                        suffix: "c",
                        calls: &calls,
                    },
                },
                events,
                store,
                progress,
            )
        })
        .unwrap();
        assert!(result.contains("risk=LOW_RISK authorization=unchanged"));
        assert_eq!(calls.get(), 1);
        let events = EventLog::read_existing(config.events_path()).unwrap();
        assert_eq!(
            events.last().unwrap().event_type,
            "approval_review_completed"
        );
        assert_eq!(
            StateStore::load(config.state_path()).unwrap(),
            StateStore::rebuild(&events).unwrap()
        );
        assert_eq!(pending(&config, "local-request").unwrap(), record);
    }

    #[test]
    fn review_preserves_model_failure_when_closing_projection_fails() {
        struct Timeout<'a>(&'a Cell<usize>);
        impl ProviderTransport for Timeout<'_> {
            fn send(
                &self,
                _: &str,
                _: Option<&str>,
                _: &str,
                _: Duration,
                _: bool,
            ) -> Result<TransportResponse, TransportError> {
                self.0.set(self.0.get() + 1);
                Err(TransportError::Timeout)
            }
        }

        let (_root, config, record) = fixture();
        approval_model::select(&config, Some("review-c")).unwrap();
        std::fs::create_dir(config.state_path()).unwrap();
        let calls = Cell::new(0);
        let args = [
            config.config_path().display().to_string(),
            "local-request".into(),
            "failed-projection".into(),
            "--credential-source".into(),
            "env".into(),
        ];
        let error = run_with(args.into_iter(), false, |prepared, events, store| {
            let progress = crate::provider_cli::ProviderProgress::observation(
                StreamReporter::new(Vec::new()),
                Vec::new(),
                &events,
            );
            prepared.run_with_transport(Timeout(&calls), events, store, progress)
        })
        .unwrap_err()
        .to_string();
        assert_eq!(calls.get(), 1);
        assert!(error.contains("provider call failed: Timeout"), "{error}");
        assert!(
            error.contains("approval review projection failed"),
            "{error}"
        );
        let events = EventLog::read_existing(config.events_path()).unwrap();
        assert!(events
            .iter()
            .any(|event| event.event_type == "model_call_failed"));
        assert_eq!(events.last().unwrap().event_type, "approval_review_failed");
        let store = ModelCallStore::open(config.model_calls_path()).unwrap();
        assert!(store.read_all().unwrap().is_empty());
        assert_eq!(store.read_failures().unwrap().len(), 1);
        assert_eq!(pending(&config, "local-request").unwrap(), record);
        assert!(config.state_path().is_dir());
    }

    #[test]
    fn review_uses_selected_relay_and_keeps_private_request_fields_local() {
        let (_root, config, record) = fixture();
        let store = ApprovalStore::open(config.approvals_path());
        let args = |suffix: &str| {
            [
                config.config_path().display().to_string(),
                "local-request".into(),
                suffix.into(),
            ]
            .into_iter()
        };
        assert!(run_with(args("a"), true, |_, _, _| panic!("preflight executed")).is_err());
        for (suffix, risk, needs_human) in [
            ("a", Some("HIGH_RISK"), true),
            ("b", Some("NEEDS_CONTEXT"), true),
            ("c", Some("LOW_RISK"), false),
            ("d", None, false),
        ] {
            approval_model::select(&config, Some(&format!("review-{suffix}"))).unwrap();
            let preflight =
                run_with(args(suffix), true, |_, _, _| panic!("preflight executed")).unwrap();
            assert!(preflight.contains(&format!("approval_model=review-{suffix}")));
            assert!(preflight.contains(
                "execution=disabled credentials=not_checked transport=not_checked history=not_checked"
            ));
            let sent = Cell::new(0);
            let review = || {
                run_with(
                    args(suffix).chain(["--credential-source".into(), "env".into()]),
                    false,
                    |prepared, events, calls| {
                        prepared.run_with_transport(
                            Relay {
                                suffix,
                                calls: &sent,
                            },
                            events,
                            calls,
                            StreamReporter::new(Vec::new()),
                        )
                    },
                )
            };
            let result = review();
            if let Some(risk) = risk {
                let expected =
                    format!("approval_model=review-{suffix} risk={risk} authorization=unchanged");
                let handoff = if needs_human {
                    " approval_request_id=\"local-request\" disposition=pending_human"
                } else {
                    ""
                };
                assert_eq!(result.unwrap(), format!("{expected}{handoff}"));
            } else {
                assert_eq!(
                    result.unwrap_err().to_string(),
                    "invalid approval risk assessment"
                );
            }
            let events = EventLog::open(config.events_path())
                .unwrap()
                .read_all()
                .unwrap();
            let event = events.last().unwrap();
            assert_eq!(event.loop_run_id, Some(format!("approval-review:{suffix}")));
            assert!(!events
                .iter()
                .any(|e| e.event_type == "human_intervention_required"));
            assert_eq!(event.goal_id.as_deref(), Some("approval:local-request"));
            if let Some(risk) = risk {
                assert_eq!(event.event_type, "approval_review_completed");
                let mut expected =
                    serde_json::json!({"model_id":format!("review-{suffix}"),"risk":risk});
                if needs_human {
                    expected["approval_request_id"] = serde_json::json!("local-request");
                    expected["disposition"] = serde_json::json!("pending_human");
                }
                assert_eq!(event.payload, expected);
            } else {
                assert_eq!(event.event_type, "approval_review_failed");
                assert_eq!(
                    event.payload,
                    serde_json::json!({"model_id":"review-d","reason":"invalid_risk"})
                );
            }
            let snapshot = || {
                [
                    config.events_path(),
                    config.model_calls_path(),
                    config.state_path(),
                ]
                .map(|path| std::fs::read(path).unwrap())
            };
            let before = snapshot();
            assert_eq!(
                review().unwrap_err().to_string(),
                ProviderRunError::DuplicateRunIdentity.to_string()
            );
            assert_eq!(before, snapshot());
            assert_eq!(sent.get(), 1);
            assert_eq!(store.latest("local-request"), Some(record.clone()));
        }
        let calls = ModelCallStore::open(config.model_calls_path())
            .unwrap()
            .read_all()
            .unwrap();
        assert_eq!(
            calls
                .iter()
                .map(|call| call.model_id.as_str())
                .collect::<Vec<_>>(),
            ["review-a", "review-b", "review-c", "review-d"]
        );
    }

    #[test]
    fn high_risk_projection_failure_returns_no_handoff_output() {
        let (_root, config, record) = fixture();
        approval_model::select(&config, Some("review-a")).unwrap();
        std::fs::create_dir(config.state_path()).unwrap();
        let args = [
            config.config_path().display().to_string(),
            "local-request".into(),
            "projection-failure".into(),
            "--credential-source".into(),
            "env".into(),
        ];
        let sent = Cell::new(0);
        let error = run_with(args.into_iter(), false, |prepared, events, calls| {
            prepared.run_with_transport(
                Relay {
                    suffix: "a",
                    calls: &sent,
                },
                events,
                calls,
                StreamReporter::new(Vec::new()),
            )
        })
        .unwrap_err()
        .to_string();
        assert!(error.starts_with("approval review projection failed"));
        assert!(!error.contains("pending_human"));
        assert_eq!(sent.get(), 1);
        assert_eq!(pending(&config, "local-request").unwrap(), record);
    }

    #[test]
    fn execution_and_projection_failures_are_both_reported() {
        let (_root, config, record) = fixture();
        approval_model::select(&config, Some("review-a")).unwrap();
        // A directory cannot be replaced by the state file, even when running as root.
        std::fs::create_dir(config.state_path()).unwrap();
        let args = [
            config.config_path().display().to_string(),
            "local-request".into(),
            "double-failure".into(),
            "--credential-source".into(),
            "env".into(),
        ];
        let error = run_with(args.into_iter(), false, |_, _, _| {
            Err(ProviderRunError::InvalidRequest)
        })
        .unwrap_err()
        .to_string();
        assert!(error.contains(&ProviderRunError::InvalidRequest.to_string()));
        assert!(error.contains("approval review projection failed"));
        let events = EventLog::open(config.events_path())
            .unwrap()
            .read_all()
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_type, "approval_review_failed");
        assert_eq!(
            events[0].payload,
            serde_json::json!({"model_id":"review-a","reason":"execution_failed"})
        );
        assert_eq!(pending(&config, "local-request").unwrap(), record);
    }
}
