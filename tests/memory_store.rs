use std::fs;

use chrono::{DateTime, Duration, Utc};
use steerbox::approval_contract::{
    ApprovalDecision, ApprovalRequest, ApprovalScope, ApprovalStatus, ApprovalStore,
};
use steerbox::domain::{EventEnvelope, GoalContract, LoopBudget, ToolCallRecord};
use steerbox::event_log::EventLog;
use steerbox::loop_controller::{
    LoopControllerError, MemoryConsumerKind, MemoryMetricDirection, MemoryMetricUnit,
    MemoryMetricWindow, ProjectMemoryAdoption, ProjectMemoryEffectEvaluation, ProjectMemoryHit,
    ProjectMemoryMetricSpec, ReadOnlyLoopController,
};
use steerbox::memory::{
    MemoryCandidate, MemoryCandidateState, MemoryConfidence, MemoryProvenance, MemoryQuery,
    MemoryScope,
};
use steerbox::memory_record::{
    EnvironmentFingerprintKind, MemoryApplicability, MemoryEnvironmentFingerprint,
};
use steerbox::memory_store::{
    MemoryPromotionError, MemoryStore, MemoryStoreError, ProjectMemoryPromotion,
    ProjectMemoryVersionPromotion, PROJECT_MEMORY_PROMOTION_TOOL,
};
use steerbox::policy_gate::{PolicyGate, PolicyRequest};
use steerbox::tool_call_store::ToolCallRecordStore;
use steerbox::tool_executor::{ReadOnlyToolExecutor, ToolCallInput};
use steerbox::tool_registry::{
    ToolRegistry, PROJECT_MEMORY_ADOPTION_TOOL, PROJECT_MEMORY_RETRIEVAL_TOOL,
};

fn test_directory() -> tempfile::TempDir {
    tempfile::tempdir().expect("memory store test directory creates")
}

fn applicability(project: &str, version: &str) -> MemoryApplicability {
    MemoryApplicability {
        project_id: project.into(),
        repository_ref: None,
        revision_ref: None,
        environment_independent: false,
        environment_fingerprints: vec![MemoryEnvironmentFingerprint {
            kind: EnvironmentFingerprintKind::ToolVersion,
            subject_ref: "opaque:compiler".into(),
            fingerprint: version.into(),
        }],
    }
}

struct LocalRecipeCall {
    completion_event_id: String,
}

struct PromotionFixture {
    dir: tempfile::TempDir,
    store: MemoryStore,
    log: EventLog,
    approvals: ApprovalStore,
    goal: GoalContract,
    request: PolicyRequest,
    promotion: ProjectMemoryPromotion<'static>,
}

impl PromotionFixture {
    fn new() -> Self {
        Self::new_with_validation(false)
    }

    fn new_with_validation(validated: bool) -> Self {
        Self::new_with_validation_and_expiry(validated, validated.then_some(Duration::hours(2)))
    }

    fn new_without_expiry() -> Self {
        Self::new_with_validation_and_expiry(true, None)
    }

    fn new_with_validation_and_expiry(validated: bool, expires_after: Option<Duration>) -> Self {
        let dir = test_directory();
        let store = MemoryStore::open(dir.path().join("memory.jsonl"));
        let mut log = EventLog::open(dir.path().join("events.jsonl")).unwrap();
        let approvals = ApprovalStore::open(dir.path().join("approvals.jsonl"));
        let item = candidate("one", "private fixture claim");
        store.append(&item).unwrap();
        if validated {
            let now = Utc::now();
            store
                .record_project_validation(
                    &mut log,
                    &item,
                    &applicability(&item.project_id, "v1"),
                    now + Duration::hours(1),
                    expires_after.map(|after| now + after),
                )
                .unwrap();
        } else {
            let mut source = EventEnvelope::new(
                "verification",
                "event:one",
                "verification_completed",
                "source",
                "source",
                serde_json::json!({"status":"passed"}),
            )
            .unwrap();
            source.project_id = Some(item.project_id.clone());
            log.append(source).unwrap();
        }
        item.record_passing_review(&item.project_id, "review", &mut log)
            .unwrap();
        let mut goal = GoalContract::new(
            "goal",
            &item.project_id,
            "review project evidence",
            vec![],
            vec![],
            vec![],
        );
        goal.allowed_tools = vec![PROJECT_MEMORY_PROMOTION_TOOL.into()];
        let request = PolicyRequest {
            project_id: item.project_id,
            goal_id: goal.goal_id.clone(),
            tool_id: PROJECT_MEMORY_PROMOTION_TOOL.into(),
            human_steering_mode: goal.human_steering_mode,
            policy_event_id: "policy".into(),
            task_run_id: "task".into(),
            loop_run_id: "loop".into(),
            step_id: "step".into(),
            correlation_id: "correlation".into(),
        };
        let promotion = ProjectMemoryPromotion {
            candidate_id: "one",
            review_id: "review",
            promotion_id: "promotion",
            approval_request_id: "approval",
        };
        Self {
            dir,
            store,
            log,
            approvals,
            goal,
            request,
            promotion,
        }
    }

    fn prepare(&self) -> ApprovalRequest {
        let now = Utc::now();
        self.store
            .prepare_project_promotion(
                &self.promotion,
                &self.goal,
                &self.request,
                &self.log,
                now,
                now + Duration::minutes(5),
            )
            .unwrap()
    }

    fn approve(&self, scope: ApprovalScope) {
        self.approvals.submit(self.prepare()).unwrap();
        self.approvals
            .resolve("approval", ApprovalDecision::Approve(scope))
            .unwrap();
    }

    fn promote(&mut self) -> Result<u64, MemoryPromotionError> {
        self.store.promote_project_candidate(
            &self.promotion,
            &self.goal,
            &self.request,
            &mut self.log,
            &self.approvals,
        )
    }

    fn promoted() -> Self {
        let mut f = Self::new_with_validation(true);
        f.approve(ApprovalScope::Once);
        f.promote().unwrap();
        f
    }

    fn activate(&mut self) -> Result<u64, MemoryPromotionError> {
        self.store.activate_project_memory(
            "promotion",
            &self.goal,
            &mut self.log,
            &self.dir.path().join("approvals.jsonl"),
        )
    }

    fn retrieve(
        &self,
        query: &str,
        version: &str,
        forbidden: bool,
    ) -> Result<Option<ProjectMemoryHit>, LoopControllerError> {
        let mut current = GoalContract::new(
            "query-goal",
            &self.goal.project_id,
            "inspect project memory",
            vec![],
            vec![],
            vec![],
        );
        let tool = "retrieve_project_memory";
        current.allowed_tools.push(tool.into());
        if forbidden {
            current.forbidden_tools.push(tool.into());
        }
        let mut controller = ReadOnlyLoopController::start(
            EventLog::open(self.log.path()).unwrap(),
            current,
            format!("{query}-loop"),
            format!("{query}-task"),
            LoopBudget::new(2, 1, 0, 1, 0, 1, 1, 1),
        )
        .unwrap();
        let retrieval_id = format!("{query}-1");
        let result = controller.retrieve_project_memory(
            &self.store,
            &self.goal,
            &self.dir.path().join("approvals.jsonl"),
            "promotion",
            &applicability(&self.goal.project_id, version),
            retrieval_id.as_str(),
        );
        let events = EventLog::read_existing(self.log.path()).unwrap();
        if matches!(&result, Ok(Some(_))) {
            assert!(events.iter().any(|e| {
                e.event_type == "memory_retrieval_used" && e.payload["retrieval_id"] == retrieval_id
            }));
        }
        assert!(!events.iter().any(|e| e.event_type == "memory_adopted"));
        assert!(!serde_json::to_string(&events)
            .unwrap()
            .contains("private fixture claim"));
        if let Err(error) = &result {
            assert!(!format!("{error:?} {error}").contains("private fixture claim"));
        }
        result
    }

    fn reader_controller(
        &self,
        loop_id: &str,
        task_id: &str,
        allowed: &[&str],
    ) -> ReadOnlyLoopController {
        let mut goal = GoalContract::new(
            "adopt-goal",
            &self.goal.project_id,
            "inspect project memory",
            vec![],
            vec![],
            vec![],
        );
        goal.allowed_tools = allowed.iter().map(|tool| (*tool).to_owned()).collect();
        ReadOnlyLoopController::start(
            EventLog::open(self.log.path()).unwrap(),
            goal,
            loop_id,
            task_id,
            LoopBudget::new(4, 2, 0, 2, 0, 1, 1, 1),
        )
        .unwrap()
    }

    #[allow(clippy::too_many_arguments)]
    fn append_scoped_event(
        &self,
        loop_id: &str,
        task_id: &str,
        attempt: &str,
        event_id: &str,
        event_type: &str,
        payload: serde_json::Value,
        occurred_at: DateTime<Utc>,
    ) -> u64 {
        let mut event =
            EventEnvelope::new("loop_run", event_id, event_type, loop_id, loop_id, payload)
                .unwrap();
        event.project_id = Some(self.goal.project_id.clone());
        event.goal_id = Some("adopt-goal".into());
        event.task_run_id = Some(task_id.into());
        event.attempt_id = Some(attempt.into());
        event.loop_run_id = Some(loop_id.into());
        event.occurred_at = occurred_at.to_rfc3339();
        EventLog::open(self.log.path())
            .unwrap()
            .append(event)
            .unwrap()
    }

    fn tool_call_store(&self) -> ToolCallRecordStore {
        ToolCallRecordStore::open(self.dir.path().join("tool-calls.jsonl")).unwrap()
    }

    fn reader_controller_with_policy(
        &self,
        loop_id: &str,
        task_id: &str,
        allowed: &[&str],
        forbidden: &[&str],
        attach_store: bool,
    ) -> ReadOnlyLoopController {
        let mut goal = GoalContract::new(
            "adopt-goal",
            &self.goal.project_id,
            "inspect project memory",
            vec![],
            vec![],
            vec![],
        );
        goal.allowed_tools = allowed.iter().map(|tool| (*tool).to_owned()).collect();
        goal.forbidden_tools = forbidden.iter().map(|tool| (*tool).to_owned()).collect();
        let controller = ReadOnlyLoopController::start(
            EventLog::open(self.log.path()).unwrap(),
            goal,
            loop_id,
            task_id,
            LoopBudget::new(4, 2, 0, 2, 0, 1, 1, 1),
        )
        .unwrap();
        if attach_store {
            controller.with_tool_call_store(self.tool_call_store())
        } else {
            controller
        }
    }

    fn reader_controller_with_tool_store(
        &self,
        loop_id: &str,
        task_id: &str,
        allowed: &[&str],
    ) -> ReadOnlyLoopController {
        self.reader_controller_with_policy(loop_id, task_id, allowed, &[], true)
    }

    fn append_policy_decision(
        &self,
        loop_id: &str,
        task_id: &str,
        step_id: &str,
        tool_id: &str,
        event_id: &str,
        decision: &str,
    ) -> u64 {
        self.append_policy_decision_scoped(
            loop_id,
            task_id,
            &self.goal.project_id,
            "adopt-goal",
            "policy",
            tool_id,
            step_id,
            tool_id,
            event_id,
            decision,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn append_policy_decision_scoped(
        &self,
        loop_id: &str,
        task_id: &str,
        project_id: &str,
        goal_id: &str,
        aggregate_type: &str,
        aggregate_id: &str,
        step_id: &str,
        tool_id: &str,
        event_id: &str,
        decision: &str,
    ) -> u64 {
        let mut event = EventEnvelope::new(
            aggregate_type,
            event_id,
            "policy_decision",
            aggregate_id,
            loop_id,
            serde_json::json!({
                "decision": decision,
                "reason": "fixture tool policy",
                "tool_id": tool_id,
                "side_effect_class": "none",
                "risk_level": "low",
            }),
        )
        .unwrap();
        event.project_id = Some(project_id.into());
        event.goal_id = Some(goal_id.into());
        event.task_run_id = Some(task_id.into());
        event.loop_run_id = Some(loop_id.into());
        event.step_id = Some(step_id.into());
        EventLog::open(self.log.path())
            .unwrap()
            .append(event)
            .unwrap()
    }

    #[allow(clippy::too_many_arguments)]
    fn append_tool_request(
        &self,
        loop_id: &str,
        task_id: &str,
        attempt: &str,
        step_id: &str,
        tool_id: &str,
        recipe_ref: &str,
        event_id: &str,
    ) -> (u64, String) {
        let sequence = self.append_scoped_event(
            loop_id,
            task_id,
            attempt,
            event_id,
            "tool_call_requested",
            serde_json::json!({
                "step_id": step_id,
                "tool_id": tool_id,
                "recipe_ref": recipe_ref,
            }),
            Utc::now(),
        );
        let tool_call_id = format!("{loop_id}:tool:{sequence}:{step_id}:{tool_id}");
        (sequence, tool_call_id)
    }

    #[allow(clippy::too_many_arguments)]
    fn append_tool_completion(
        &self,
        loop_id: &str,
        task_id: &str,
        attempt: &str,
        step_id: &str,
        tool_id: &str,
        recipe_ref: &str,
        tool_call_id: &str,
        event_id: &str,
        executed: bool,
        output_redacted: bool,
    ) -> u64 {
        self.append_scoped_event(
            loop_id,
            task_id,
            attempt,
            event_id,
            "tool_call_completed",
            serde_json::json!({
                "tool_id": tool_id,
                "recipe_ref": recipe_ref,
                "step_id": step_id,
                "tool_call_id": tool_call_id,
                "executed": executed,
                "exit_code": 0,
                "stdout_truncated": false,
                "stderr_truncated": false,
                "output_redacted": output_redacted,
            }),
            Utc::now(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn append_tool_call_record(
        &self,
        loop_id: &str,
        task_id: &str,
        step_id: &str,
        tool_id: &str,
        tool_call_id: &str,
        status: &str,
    ) {
        self.tool_call_store()
            .append(&ToolCallRecord {
                tool_call_id: tool_call_id.to_owned(),
                tool_id: tool_id.to_owned(),
                project_id: self.goal.project_id.clone(),
                goal_id: "adopt-goal".into(),
                task_run_id: task_id.to_owned(),
                loop_run_id: loop_id.to_owned(),
                step_id: step_id.to_owned(),
                side_effect_class: "none".into(),
                status: status.to_owned(),
                summary: "tool call fixture record".into(),
                created_at: Utc::now().to_rfc3339(),
            })
            .unwrap();
    }

    fn assert_local_recipe_adoption_rejected(
        &self,
        controller: &mut ReadOnlyLoopController,
        retrieval_id: &str,
        consumer_event_ref: &str,
    ) {
        let path = self.dir.path().join("approvals.jsonl");
        let environment = applicability(&self.goal.project_id, "v1");
        let adoption = ProjectMemoryAdoption {
            adoption_id: "local-negative-adoption",
            retrieval_id,
            consumer_event_ref,
            consumer_kind: MemoryConsumerKind::LocalRecipe,
        };
        let before = EventLog::read_existing(self.log.path()).unwrap().len();
        assert!(matches!(
            controller.record_project_memory_adoption(
                &self.store,
                &self.goal,
                &path,
                &environment,
                &adoption
            ),
            Err(LoopControllerError::ProjectMemoryUnavailable)
        ));
        assert_eq!(
            EventLog::read_existing(self.log.path()).unwrap().len(),
            before
        );
        assert!(!EventLog::read_existing(self.log.path())
            .unwrap()
            .iter()
            .any(|event| event.event_type == "memory_adopted"));
    }

    #[allow(clippy::too_many_arguments)]
    fn append_local_recipe(
        &self,
        loop_id: &str,
        task_id: &str,
        attempt: &str,
        step_id: &str,
        tool_id: &str,
        recipe_ref: &str,
        event_prefix: &str,
    ) -> LocalRecipeCall {
        self.append_policy_decision(
            loop_id,
            task_id,
            step_id,
            tool_id,
            &format!("{event_prefix}:policy"),
            "allow",
        );
        let (_, tool_call_id) = self.append_tool_request(
            loop_id,
            task_id,
            attempt,
            step_id,
            tool_id,
            recipe_ref,
            &format!("{event_prefix}:requested"),
        );
        let completion_event_id = format!("{event_prefix}:completed");
        let _ = self.append_tool_completion(
            loop_id,
            task_id,
            attempt,
            step_id,
            tool_id,
            recipe_ref,
            &tool_call_id,
            &completion_event_id,
            true,
            true,
        );
        self.append_tool_call_record(
            loop_id,
            task_id,
            step_id,
            tool_id,
            &tool_call_id,
            "completed",
        );
        LocalRecipeCall {
            completion_event_id,
        }
    }

    fn append_model_request(&self, loop_id: &str, task_id: &str, attempt: &str, event_id: &str) {
        let mut consumer = EventEnvelope::new(
            "loop_run",
            event_id,
            "model_call_started",
            loop_id,
            loop_id,
            serde_json::json!({
                "model_call_id": "call-adoption",
                "model_id": "fixture-model",
                "route_decision_id": "route-adoption",
                "resolved_prompt_pack_id": "prompt-adoption",
            }),
        )
        .unwrap();
        consumer.project_id = Some(self.goal.project_id.clone());
        consumer.goal_id = Some("adopt-goal".into());
        consumer.task_run_id = Some(task_id.into());
        consumer.attempt_id = Some(attempt.into());
        consumer.loop_run_id = Some(loop_id.into());
        EventLog::open(self.log.path())
            .unwrap()
            .append(consumer)
            .unwrap();
    }

    fn assert_unpublished(&self, status: ApprovalStatus) {
        assert_eq!(self.approvals.latest("approval").unwrap().status, status);
        assert!(!self
            .log
            .read_all()
            .unwrap()
            .iter()
            .any(|e| e.event_type == "memory_promoted"));
    }
}

#[allow(clippy::too_many_arguments)]
fn metric_spec<'a>(
    metric_spec_id: &'a str,
    metric_spec_version: u32,
    direction: MemoryMetricDirection,
    threshold: u64,
    outcome_event_type: &'a str,
    min_observations: u64,
    start_offset_seconds: u64,
    end_offset_seconds: u64,
) -> ProjectMemoryMetricSpec<'a> {
    ProjectMemoryMetricSpec {
        metric_spec_id,
        metric_spec_version,
        unit: MemoryMetricUnit::Count,
        direction,
        threshold,
        window: MemoryMetricWindow {
            start_offset_seconds,
            end_offset_seconds,
        },
        outcome_event_type,
        min_observations,
    }
}

fn metric_spec_ref(metric_spec_id: &str, version: u32) -> String {
    format!("{metric_spec_id}@v{version}")
}

struct EffectFixture {
    f: PromotionFixture,
    controller: ReadOnlyLoopController,
    path: std::path::PathBuf,
    environment: MemoryApplicability,
    loop_id: String,
    task_id: String,
    attempt: String,
    anchor: DateTime<Utc>,
}

impl EffectFixture {
    fn new(loop_id: &str, task_id: &str, specs: &[ProjectMemoryMetricSpec<'_>]) -> Self {
        let mut f = PromotionFixture::promoted();
        f.activate().unwrap();
        let path = f.dir.path().join("approvals.jsonl");
        let environment = applicability(&f.goal.project_id, "v1");
        let mut controller = f.reader_controller(
            loop_id,
            task_id,
            &[PROJECT_MEMORY_RETRIEVAL_TOOL, PROJECT_MEMORY_ADOPTION_TOOL],
        );
        let attempt = controller.current_attempt_id().unwrap().to_owned();
        for spec in specs {
            controller.freeze_project_memory_metric_spec(spec).unwrap();
        }
        controller
            .retrieve_project_memory(
                &f.store,
                &f.goal,
                &path,
                "promotion",
                &environment,
                "retrieval-1",
            )
            .unwrap()
            .unwrap();
        f.append_model_request(loop_id, task_id, &attempt, "consumer-1");
        let adoption = ProjectMemoryAdoption {
            adoption_id: "adoption-1",
            retrieval_id: "retrieval-1",
            consumer_event_ref: "consumer-1",
            consumer_kind: MemoryConsumerKind::ModelInput,
        };
        controller
            .record_project_memory_adoption(&f.store, &f.goal, &path, &environment, &adoption)
            .unwrap();
        let events = EventLog::read_existing(f.log.path()).unwrap();
        let anchor = events
            .iter()
            .find(|event| {
                event.event_type == "memory_adopted" && event.payload["adoption_id"] == "adoption-1"
            })
            .unwrap()
            .occurred_at
            .parse::<DateTime<Utc>>()
            .unwrap();
        Self {
            f,
            controller,
            path,
            environment,
            loop_id: loop_id.to_owned(),
            task_id: task_id.to_owned(),
            attempt,
            anchor,
        }
    }

    fn new_local_recipe(
        loop_id: &str,
        task_id: &str,
        specs: &[ProjectMemoryMetricSpec<'_>],
    ) -> Self {
        let mut f = PromotionFixture::promoted();
        f.activate().unwrap();
        let path = f.dir.path().join("approvals.jsonl");
        let environment = applicability(&f.goal.project_id, "v1");
        let mut controller = f.reader_controller_with_tool_store(
            loop_id,
            task_id,
            &[
                PROJECT_MEMORY_RETRIEVAL_TOOL,
                PROJECT_MEMORY_ADOPTION_TOOL,
                "git_status",
            ],
        );
        let attempt = controller.current_attempt_id().unwrap().to_owned();
        for spec in specs {
            controller.freeze_project_memory_metric_spec(spec).unwrap();
        }
        controller
            .retrieve_project_memory(
                &f.store,
                &f.goal,
                &path,
                "promotion",
                &environment,
                "retrieval-1",
            )
            .unwrap()
            .unwrap();
        let workspace = std::env::current_dir().unwrap();
        let output = controller
            .execute_read_only_tool(
                &ToolRegistry::baseline().unwrap(),
                &PolicyGate::new(),
                &ReadOnlyToolExecutor,
                &workspace,
                ToolCallInput {
                    tool_id: "git_status".into(),
                    arguments: serde_json::json!({}),
                },
                "local-recipe-effect-step",
            )
            .unwrap();
        assert_eq!(output.result["executed"].as_bool(), Some(true));
        let events = EventLog::read_existing(f.log.path()).unwrap();
        let completion = events
            .iter()
            .rev()
            .find(|event| {
                event.event_type == "tool_call_completed"
                    && event.payload["step_id"] == "local-recipe-effect-step"
            })
            .unwrap();
        let adoption = ProjectMemoryAdoption {
            adoption_id: "adoption-1",
            retrieval_id: "retrieval-1",
            consumer_event_ref: &completion.event_id,
            consumer_kind: MemoryConsumerKind::LocalRecipe,
        };
        controller
            .record_project_memory_adoption(&f.store, &f.goal, &path, &environment, &adoption)
            .unwrap();
        let events = EventLog::read_existing(f.log.path()).unwrap();
        let anchor = events
            .iter()
            .find(|event| {
                event.event_type == "memory_adopted" && event.payload["adoption_id"] == "adoption-1"
            })
            .unwrap()
            .occurred_at
            .parse::<DateTime<Utc>>()
            .unwrap();
        Self {
            f,
            controller,
            path,
            environment,
            loop_id: loop_id.to_owned(),
            task_id: task_id.to_owned(),
            attempt,
            anchor,
        }
    }

    fn add_adoption(&mut self, adoption_id: &str, consumer_id: &str) {
        self.f
            .append_model_request(&self.loop_id, &self.task_id, &self.attempt, consumer_id);
        let adoption = ProjectMemoryAdoption {
            adoption_id,
            retrieval_id: "retrieval-1",
            consumer_event_ref: consumer_id,
            consumer_kind: MemoryConsumerKind::ModelInput,
        };
        self.controller
            .record_project_memory_adoption(
                &self.f.store,
                &self.f.goal,
                &self.path,
                &self.environment,
                &adoption,
            )
            .unwrap();
    }

    fn append_local_recipe_adoption_event(&self, adoption_id: &str, consumer_event_ref: &str) {
        self.append_local_recipe_adoption_event_with(adoption_id, consumer_event_ref, None, None);
    }

    fn append_local_recipe_adoption_event_with(
        &self,
        adoption_id: &str,
        consumer_event_ref: &str,
        step_id: Option<&str>,
        policy_event_id: Option<&str>,
    ) {
        let events = self.events();
        let base = events
            .iter()
            .find(|event| {
                event.event_type == "memory_adopted" && event.payload["adoption_id"] == "adoption-1"
            })
            .unwrap();
        let content_digest = base.payload["content_digest"].as_str().unwrap().to_owned();
        let policy_id = match policy_event_id {
            Some(policy_id) => policy_id.to_owned(),
            None => {
                let policy_id = format!("{adoption_id}:policy");
                self.f.append_policy_decision(
                    &self.loop_id,
                    &self.task_id,
                    adoption_id,
                    PROJECT_MEMORY_ADOPTION_TOOL,
                    &policy_id,
                    "allow",
                );
                policy_id
            }
        };
        let mut event_payload = base.payload.clone();
        event_payload["adoption_id"] = serde_json::json!(adoption_id);
        event_payload["policy_decision_ref"] = serde_json::json!(policy_id);
        event_payload["consumer_event_ref"] = serde_json::json!(consumer_event_ref);
        event_payload["consumer_kind"] = serde_json::json!("local_recipe");
        event_payload["content_digest"] = serde_json::json!(content_digest);
        let mut event = EventEnvelope::new(
            "loop_run",
            adoption_id,
            "memory_adopted",
            &self.loop_id,
            &self.loop_id,
            event_payload,
        )
        .unwrap();
        event.project_id = Some(self.f.goal.project_id.clone());
        event.goal_id = Some("adopt-goal".into());
        event.task_run_id = Some(self.task_id.clone());
        event.attempt_id = Some(self.attempt.clone());
        event.loop_run_id = Some(self.loop_id.clone());
        event.step_id = step_id.or(base.step_id.as_deref()).map(str::to_owned);
        EventLog::open(self.f.log.path())
            .unwrap()
            .append(event)
            .unwrap();
    }

    fn add_outcome(&self, event_id: &str, event_type: &str, offset_seconds: i64) -> String {
        self.f.append_scoped_event(
            &self.loop_id,
            &self.task_id,
            &self.attempt,
            event_id,
            event_type,
            serde_json::json!({"status":"passed"}),
            self.anchor + Duration::seconds(offset_seconds),
        );
        event_id.to_owned()
    }

    fn evaluate(
        &mut self,
        evaluation_id: &str,
        adoption_ids: &[&str],
        outcome_event_refs: &[&str],
        metric_spec_ref: &str,
        baseline_ref: Option<&str>,
        as_of: DateTime<Utc>,
    ) -> Result<u64, LoopControllerError> {
        let evaluation = ProjectMemoryEffectEvaluation {
            evaluation_id,
            adoption_ids,
            outcome_event_refs,
            metric_spec_ref,
            baseline_ref,
            as_of,
        };
        self.controller.record_project_memory_effect(&evaluation)
    }

    fn events(&self) -> Vec<EventEnvelope> {
        EventLog::read_existing(self.f.log.path()).unwrap()
    }
}

#[test]
fn validation_cannot_be_reused_after_dropping_an_origin_before_review() {
    let mut f = PromotionFixture::new_with_validation(true);
    let candidate = f.store.read_all().unwrap().pop().unwrap();
    let mut original = candidate.clone();
    original.source_event_refs.insert(0, "failure".into());
    let mut log = EventLog::open(f.dir.path().join("independent.jsonl")).unwrap();
    let mut failure = EventEnvelope::new(
        "tool_call",
        "failure",
        "tool_call_failed",
        "tool",
        "run",
        serde_json::json!({}),
    )
    .unwrap();
    failure.project_id = Some(f.goal.project_id.clone());
    log.append(failure).unwrap();
    f.store
        .record_project_validation(
            &mut log,
            &original,
            &applicability(&f.goal.project_id, "v1"),
            Utc::now() + Duration::hours(1),
            None,
        )
        .unwrap();
    candidate
        .record_passing_review(&f.goal.project_id, "review", &mut log)
        .unwrap();
    f.log = log;
    let now = Utc::now();
    assert!(matches!(
        f.store.prepare_project_promotion(
            &f.promotion,
            &f.goal,
            &f.request,
            &f.log,
            now,
            now + Duration::minutes(1),
        ),
        Err(MemoryPromotionError::InvalidEvidence)
    ));
}

#[test]
fn invalid_validation_environment_or_deadlines_leave_no_record() {
    let dir = test_directory();
    let store = MemoryStore::open(dir.path().join("memory.jsonl"));
    let mut log = EventLog::open(dir.path().join("events.jsonl")).unwrap();
    let item = candidate("one", "private fixture claim");
    let env = applicability(&item.project_id, "v1");
    let mut duplicate = env.clone();
    duplicate
        .environment_fingerprints
        .push(env.environment_fingerprints[0].clone());
    let now = Utc::now();
    let later = now + Duration::hours(1);
    for (scope, deadline, expiry) in [
        (&duplicate, later, None),
        (&env, now, None),
        (&env, later, Some(now)),
    ] {
        assert!(store
            .record_project_validation(&mut log, &item, scope, deadline, expiry)
            .is_err());
    }
    assert!(log.read_all().unwrap().is_empty());
}

#[test]
fn activated_project_memory_is_retrievable_but_not_adopted() {
    let mut f = PromotionFixture::promoted();
    let sequence = f.activate().unwrap();
    let events = f.log.read_all().unwrap();
    assert_eq!(events.last().unwrap().sequence_no, Some(sequence));
    let record = f.retrieve("query", "v1", false).unwrap().unwrap();
    assert!(!format!("{record:?}").contains("private fixture claim"));
    assert_eq!(record.memory_id, "promotion");
    assert_eq!(record.object_version, 1);
    assert_eq!(record.validation_event_id, "event:one");
    assert_eq!(events.last().unwrap().payload["lifecycle_state"], "active");
    assert_eq!(
        events[0].payload["memory_validation"]["fresh_until"],
        record.fresh_until
    );
    assert_eq!(
        events[0].payload["memory_validation"]["content_digest"],
        record.content_digest
    );
}

#[test]
fn activation_never_reuses_a_sequence_from_another_run() {
    let mut f = PromotionFixture::promoted();
    let mut other = EventLog::open(f.log.path()).unwrap();
    let next = other
        .append(
            EventEnvelope::new(
                "loop_run",
                "other:started",
                "loop_started",
                "other",
                "other",
                serde_json::json!({}),
            )
            .unwrap(),
        )
        .unwrap();
    let activated = f.activate().unwrap();
    assert_eq!(activated, next + 1);
    assert!(f.retrieve("fresh", "v1", false).unwrap().is_some());
}

#[test]
fn activation_is_once_only_and_requires_source_validation() {
    let mut f = PromotionFixture::promoted();
    f.activate().unwrap();
    assert!(f.activate().is_err());

    let mut legacy = PromotionFixture::new();
    legacy.approve(ApprovalScope::Once);
    legacy.promote().unwrap();
    assert!(legacy.activate().is_err());
}

#[test]
fn inactive_and_changed_tool_version_are_misses_not_policy_errors() {
    let f = PromotionFixture::promoted();
    assert!(f.retrieve("query", "v1", false).unwrap().is_none());

    let mut f = PromotionFixture::promoted();
    f.activate().unwrap();
    assert!(f.retrieve("query", "v2", false).unwrap().is_none());
}

#[test]
fn current_goal_can_forbid_retrieval_of_an_active_record() {
    let mut f = PromotionFixture::promoted();
    f.activate().unwrap();
    assert!(f.retrieve("query", "v1", true).is_err());
}

#[test]
fn retrieval_rechecks_source_time_and_consumed_approval() {
    for name in ["events.jsonl", "approvals.jsonl"] {
        let mut f = PromotionFixture::promoted();
        f.activate().unwrap();
        let path = f.dir.path().join(name);
        let original = fs::read_to_string(&path).unwrap();
        let mut lines: Vec<_> = original.lines().map(str::to_owned).collect();
        if name == "events.jsonl" {
            let mut source: EventEnvelope = serde_json::from_str(&lines[0]).unwrap();
            assert_eq!(source.event_id, "event:one");
            let time = source.occurred_at.parse::<chrono::DateTime<Utc>>().unwrap();
            source.occurred_at = (time - Duration::minutes(1)).to_rfc3339();
            source.recorded_at.clone_from(&source.occurred_at);
            lines[0] = serde_json::to_string(&source).unwrap();
        } else {
            let last = lines.last_mut().unwrap();
            let mut row: serde_json::Value = serde_json::from_str(last).unwrap();
            assert_eq!(row["status"], "consumed");
            row["status"] = "approved".into();
            *last = row.to_string();
        }
        fs::write(path, format!("{}\n", lines.join("\n"))).unwrap();
        assert!(f.retrieve("query", "v1", false).is_err(), "{name}");
    }
}

#[test]
fn revoked_memory_disappears_on_the_next_controller() {
    let mut f = PromotionFixture::promoted();
    f.activate().unwrap();
    assert!(f.retrieve("query", "v1", false).unwrap().is_some());

    // The first controller has dropped; reopen at its latest sequence before appending.
    let mut revoke = EventEnvelope::new(
        "memory_record",
        "revoke",
        "memory_revoked",
        "promotion",
        "revoke",
        serde_json::json!({"memory_id": "promotion", "object_version": 1}),
    )
    .unwrap();
    revoke.project_id = Some(f.goal.project_id.clone());
    EventLog::open(f.log.path())
        .unwrap()
        .append(revoke)
        .unwrap();
    assert!(f.retrieve("after-revoke", "v1", false).unwrap().is_none());
}

#[test]
fn host_revocation_records_metadata_and_hides_active_memory() {
    let mut f = PromotionFixture::promoted();
    f.activate().unwrap();
    let active = f.retrieve("before-revoke", "v1", false).unwrap().unwrap();
    let expires = active
        .expires_at
        .as_deref()
        .unwrap()
        .parse::<chrono::DateTime<Utc>>()
        .unwrap();
    assert!(!EventLog::read_existing(f.log.path())
        .unwrap()
        .iter()
        .any(|event| matches!(
            event.event_type.as_str(),
            "memory_revoked" | "memory_expired"
        )));
    let mut log = EventLog::open(f.log.path()).unwrap();
    let path = f.dir.path().join("approvals.jsonl");
    let before = log.read_all().unwrap().len();
    let mut wrong = f.goal.clone();
    wrong.project_id = "other-project".into();
    assert!(f
        .store
        .revoke_project_memory("promotion", &wrong, &mut log, &path, Utc::now())
        .is_err());
    assert_eq!(log.read_all().unwrap().len(), before);
    assert!(f
        .store
        .revoke_project_memory(
            "promotion",
            &f.goal,
            &mut log,
            &path,
            "2000-01-01T00:00:00Z".parse().unwrap(),
        )
        .is_err());
    assert_eq!(log.read_all().unwrap().len(), before);
    assert!(f
        .store
        .revoke_project_memory("promotion", &f.goal, &mut log, &path, expires)
        .is_err());
    assert_eq!(log.read_all().unwrap().len(), before);

    let sequence = f
        .store
        .revoke_project_memory("promotion", &f.goal, &mut log, &path, Utc::now())
        .unwrap();
    let events = log.read_all().unwrap();
    let event = events
        .iter()
        .find(|event| event.sequence_no == Some(sequence))
        .unwrap();
    assert_eq!(event.event_type, "memory_revoked");
    assert_eq!(event.aggregate_type, "memory_record");
    assert_eq!(event.aggregate_id, "promotion");
    assert_eq!(
        event.project_id.as_deref(),
        Some(f.goal.project_id.as_str())
    );
    assert_eq!(
        event.payload,
        serde_json::json!({"memory_id":"promotion", "object_version":1})
    );
    assert!(!serde_json::to_string(&events)
        .unwrap()
        .contains("private fixture claim"));
    assert!(f
        .store
        .reconstruct_project_memory("promotion", &f.goal, &log, &path)
        .is_ok());
    assert!(matches!(
        f.store
            .revoke_project_memory("promotion", &f.goal, &mut log, &path, Utc::now()),
        Err(MemoryPromotionError::Replay)
    ));
    assert!(f.retrieve("after-revoke", "v1", false).unwrap().is_none());

    let inactive = PromotionFixture::promoted();
    let mut inactive_log = EventLog::open(inactive.log.path()).unwrap();
    let inactive_before = inactive_log.read_all().unwrap().len();
    assert!(inactive
        .store
        .revoke_project_memory(
            "promotion",
            &inactive.goal,
            &mut inactive_log,
            &inactive.dir.path().join("approvals.jsonl"),
            Utc::now(),
        )
        .is_err());
    assert_eq!(inactive_log.read_all().unwrap().len(), inactive_before);
}

#[test]
fn host_expiry_requires_deadline_and_respects_the_boundary() {
    let mut f = PromotionFixture::promoted();
    f.activate().unwrap();
    let active = f.retrieve("before-expire", "v1", false).unwrap().unwrap();
    let expires = active
        .expires_at
        .as_deref()
        .unwrap()
        .parse::<chrono::DateTime<Utc>>()
        .unwrap();
    let mut log = EventLog::open(f.log.path()).unwrap();
    let path = f.dir.path().join("approvals.jsonl");
    let before = log.read_all().unwrap().len();
    assert!(f
        .store
        .expire_project_memory(
            "promotion",
            &f.goal,
            &mut log,
            &path,
            expires - Duration::nanoseconds(1),
        )
        .is_err());
    assert_eq!(log.read_all().unwrap().len(), before);
    let sequence = f
        .store
        .expire_project_memory("promotion", &f.goal, &mut log, &path, expires)
        .unwrap();
    let events = log.read_all().unwrap();
    let event = events
        .iter()
        .find(|event| event.sequence_no == Some(sequence))
        .unwrap();
    assert_eq!(event.event_type, "memory_expired");
    assert_eq!(event.occurred_at, expires.to_rfc3339());
    assert!(event.recorded_at.parse::<chrono::DateTime<Utc>>().unwrap() < expires);
    assert_eq!(
        event.payload,
        serde_json::json!({"memory_id":"promotion", "object_version":1})
    );
    assert!(!serde_json::to_string(&events)
        .unwrap()
        .contains("private fixture claim"));
    assert!(matches!(
        f.store
            .expire_project_memory("promotion", &f.goal, &mut log, &path, expires),
        Err(MemoryPromotionError::Replay)
    ));
    assert!(f.retrieve("after-expire", "v1", false).unwrap().is_none());

    let mut without_deadline = PromotionFixture::new_without_expiry();
    without_deadline.approve(ApprovalScope::Once);
    without_deadline.promote().unwrap();
    without_deadline.activate().unwrap();
    let mut log = EventLog::open(without_deadline.log.path()).unwrap();
    let before = log.read_all().unwrap().len();
    assert!(without_deadline
        .store
        .expire_project_memory(
            "promotion",
            &without_deadline.goal,
            &mut log,
            &without_deadline.dir.path().join("approvals.jsonl"),
            Utc::now() + Duration::hours(3),
        )
        .is_err());
    assert_eq!(log.read_all().unwrap().len(), before);
}

#[test]
fn host_records_memory_adoption_and_replays_idempotently() {
    assert!(ToolRegistry::baseline()
        .unwrap()
        .get(PROJECT_MEMORY_ADOPTION_TOOL)
        .is_none());
    let mut f = PromotionFixture::promoted();
    f.activate().unwrap();
    let path = f.dir.path().join("approvals.jsonl");
    let environment = applicability(&f.goal.project_id, "v1");
    let mut controller = f.reader_controller(
        "adopt-loop",
        "adopt-task",
        &[PROJECT_MEMORY_RETRIEVAL_TOOL, PROJECT_MEMORY_ADOPTION_TOOL],
    );
    let hit = controller
        .retrieve_project_memory(
            &f.store,
            &f.goal,
            &path,
            "promotion",
            &environment,
            "retrieval-1",
        )
        .unwrap()
        .unwrap();
    assert_eq!(hit.memory_id, "promotion");
    assert!(!EventLog::read_existing(f.log.path())
        .unwrap()
        .iter()
        .any(|event| event.event_type == "memory_adopted"));
    let attempt = controller.current_attempt_id().unwrap().to_owned();
    f.append_model_request("adopt-loop", "adopt-task", &attempt, "consumer-1");
    let adoption = ProjectMemoryAdoption {
        adoption_id: "adoption-1",
        retrieval_id: "retrieval-1",
        consumer_event_ref: "consumer-1",
        consumer_kind: MemoryConsumerKind::ModelInput,
    };
    let sequence = controller
        .record_project_memory_adoption(&f.store, &f.goal, &path, &environment, &adoption)
        .unwrap();
    let events = EventLog::read_existing(f.log.path()).unwrap();
    let adopted = events
        .iter()
        .find(|event| event.sequence_no == Some(sequence))
        .unwrap();
    assert_eq!(adopted.event_type, "memory_adopted");
    assert_eq!(adopted.aggregate_type, "loop_run");
    assert_eq!(adopted.aggregate_id, "adopt-loop");
    assert_eq!(
        adopted.project_id.as_deref(),
        Some(f.goal.project_id.as_str())
    );
    assert_eq!(adopted.goal_id.as_deref(), Some("adopt-goal"));
    assert_eq!(adopted.task_run_id.as_deref(), Some("adopt-task"));
    assert_eq!(adopted.loop_run_id.as_deref(), Some("adopt-loop"));
    assert_eq!(adopted.attempt_id.as_deref(), Some(attempt.as_str()));
    assert_eq!(adopted.payload["adoption_id"], "adoption-1");
    assert_eq!(adopted.payload["retrieval_id"], "retrieval-1");
    assert_eq!(adopted.payload["memory_id"], "promotion");
    assert_eq!(adopted.payload["object_version"], 1);
    assert_eq!(adopted.payload["consumer_event_ref"], "consumer-1");
    assert_eq!(adopted.payload["consumer_kind"], "model_input");
    let policy_ref = adopted.payload["policy_decision_ref"].as_str().unwrap();
    let policy = events
        .iter()
        .find(|event| event.event_id == policy_ref)
        .unwrap();
    assert_eq!(policy.event_type, "policy_decision");
    assert_eq!(policy.payload["tool_id"], PROJECT_MEMORY_ADOPTION_TOOL);
    assert_eq!(policy.payload["decision"], "allow");
    assert!(!serde_json::to_string(&events)
        .unwrap()
        .contains("private fixture claim"));

    let count = events.len();
    let replay = controller
        .record_project_memory_adoption(&f.store, &f.goal, &path, &environment, &adoption)
        .unwrap();
    assert_eq!(replay, sequence);
    assert_eq!(EventLog::read_existing(f.log.path()).unwrap().len(), count);

    let same_key = ProjectMemoryAdoption {
        adoption_id: "adoption-2",
        ..adoption
    };
    assert!(controller
        .record_project_memory_adoption(&f.store, &f.goal, &path, &environment, &same_key)
        .is_err());
    assert_eq!(EventLog::read_existing(f.log.path()).unwrap().len(), count);

    f.append_model_request("adopt-loop", "adopt-task", &attempt, "consumer-2");
    let count = EventLog::read_existing(f.log.path()).unwrap().len();
    let mismatched = ProjectMemoryAdoption {
        consumer_event_ref: "consumer-2",
        ..adoption
    };
    assert!(controller
        .record_project_memory_adoption(&f.store, &f.goal, &path, &environment, &mismatched)
        .is_err());
    assert_eq!(EventLog::read_existing(f.log.path()).unwrap().len(), count);
}

#[test]
fn local_recipe_memory_adoption_uses_baseline_tool_completion_and_replays() {
    let mut f = PromotionFixture::promoted();
    f.activate().unwrap();
    let path = f.dir.path().join("approvals.jsonl");
    let environment = applicability(&f.goal.project_id, "v1");
    let mut controller = f.reader_controller_with_tool_store(
        "local-recipe-loop",
        "local-recipe-task",
        &[
            PROJECT_MEMORY_RETRIEVAL_TOOL,
            PROJECT_MEMORY_ADOPTION_TOOL,
            "git_status",
        ],
    );
    assert!(controller
        .retrieve_project_memory(
            &f.store,
            &f.goal,
            &path,
            "promotion",
            &environment,
            "local-recipe-retrieval",
        )
        .unwrap()
        .is_some());
    let workspace = std::env::current_dir().unwrap();
    for _ in 0..2 {
        let output = controller
            .execute_read_only_tool(
                &ToolRegistry::baseline().unwrap(),
                &PolicyGate::new(),
                &ReadOnlyToolExecutor,
                &workspace,
                ToolCallInput {
                    tool_id: "git_status".into(),
                    arguments: serde_json::json!({}),
                },
                "local-recipe-step",
            )
            .unwrap();
        assert_eq!(output.result["executed"].as_bool(), Some(true));
    }
    let events = EventLog::read_existing(f.log.path()).unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type == "tool_call_requested"
                && event.payload["step_id"] == "local-recipe-step")
            .count(),
        2
    );
    let completion = events
        .iter()
        .rev()
        .find(|event| {
            event.event_type == "tool_call_completed"
                && event.payload["step_id"] == "local-recipe-step"
        })
        .unwrap();
    let consumer_event_ref = completion.event_id.clone();
    let completion_sequence = completion.sequence_no.unwrap();
    let adoption = ProjectMemoryAdoption {
        adoption_id: "local-recipe-adoption",
        retrieval_id: "local-recipe-retrieval",
        consumer_event_ref: consumer_event_ref.as_str(),
        consumer_kind: MemoryConsumerKind::LocalRecipe,
    };
    let sequence = controller
        .record_project_memory_adoption(&f.store, &f.goal, &path, &environment, &adoption)
        .unwrap();
    assert!(sequence > completion_sequence);
    let events = EventLog::read_existing(f.log.path()).unwrap();
    let adopted = events
        .iter()
        .find(|event| event.sequence_no == Some(sequence))
        .unwrap();
    assert_eq!(adopted.event_type, "memory_adopted");
    assert_eq!(adopted.step_id.as_deref(), Some("local-recipe-step"));
    assert_eq!(adopted.payload["consumer_kind"], "local_recipe");
    assert_eq!(adopted.payload["consumer_event_ref"], consumer_event_ref);
    assert_eq!(adopted.payload["retrieval_id"], "local-recipe-retrieval");
    assert_eq!(adopted.payload["memory_id"], "promotion");
    assert_eq!(adopted.payload["object_version"], 1);
    assert!(!serde_json::to_string(&events)
        .unwrap()
        .contains("private fixture claim"));

    let count = events.len();
    let replay = controller
        .record_project_memory_adoption(&f.store, &f.goal, &path, &environment, &adoption)
        .unwrap();
    assert_eq!(replay, sequence);
    assert_eq!(EventLog::read_existing(f.log.path()).unwrap().len(), count);

    let same_consumer = ProjectMemoryAdoption {
        adoption_id: "local-recipe-adoption-2",
        ..adoption
    };
    assert!(controller
        .record_project_memory_adoption(&f.store, &f.goal, &path, &environment, &same_consumer)
        .is_err());
    assert_eq!(EventLog::read_existing(f.log.path()).unwrap().len(), count);

    let output = controller
        .execute_read_only_tool(
            &ToolRegistry::baseline().unwrap(),
            &PolicyGate::new(),
            &ReadOnlyToolExecutor,
            &workspace,
            ToolCallInput {
                tool_id: "git_status".into(),
                arguments: serde_json::json!({}),
            },
            "local-recipe-step-2",
        )
        .unwrap();
    assert_eq!(output.result["executed"].as_bool(), Some(true));
    let events = EventLog::read_existing(f.log.path()).unwrap();
    let second = events
        .iter()
        .find(|event| {
            event.event_type == "tool_call_completed"
                && event.payload["step_id"] == "local-recipe-step-2"
        })
        .unwrap();
    let second_event_ref = second.event_id.clone();
    let count = events.len();
    let different_consumer = ProjectMemoryAdoption {
        consumer_event_ref: second_event_ref.as_str(),
        ..adoption
    };
    assert!(controller
        .record_project_memory_adoption(&f.store, &f.goal, &path, &environment, &different_consumer)
        .is_err());
    assert_eq!(EventLog::read_existing(f.log.path()).unwrap().len(), count);
}

#[test]
fn local_recipe_adoption_requires_full_tool_provenance() {
    let mut f = PromotionFixture::promoted();
    f.activate().unwrap();
    let mut controller = f.reader_controller_with_tool_store(
        "local-provenance-loop",
        "local-provenance-task",
        &[
            PROJECT_MEMORY_RETRIEVAL_TOOL,
            PROJECT_MEMORY_ADOPTION_TOOL,
            "read_file",
        ],
    );
    let path = f.dir.path().join("approvals.jsonl");
    let environment = applicability(&f.goal.project_id, "v1");
    assert!(controller
        .retrieve_project_memory(
            &f.store,
            &f.goal,
            &path,
            "promotion",
            &environment,
            "local-provenance-retrieval",
        )
        .unwrap()
        .is_some());
    let attempt = controller.current_attempt_id().unwrap().to_owned();
    let retrieval = "local-provenance-retrieval";

    for (event_id, payload) in [
        (
            "local-missing-step",
            serde_json::json!({
                "tool_call_id": "local-invalid-call",
                "tool_id": "read_file",
                "recipe_ref": "read-file-readonly",
                "executed": true,
                "output_redacted": true,
            }),
        ),
        (
            "local-missing-call-id",
            serde_json::json!({
                "step_id": "local-invalid-step",
                "tool_id": "read_file",
                "recipe_ref": "read-file-readonly",
                "executed": true,
                "output_redacted": true,
            }),
        ),
        (
            "local-missing-tool",
            serde_json::json!({
                "step_id": "local-invalid-step",
                "tool_call_id": "local-invalid-call",
                "recipe_ref": "read-file-readonly",
                "executed": true,
                "output_redacted": true,
            }),
        ),
        (
            "local-missing-recipe",
            serde_json::json!({
                "step_id": "local-invalid-step",
                "tool_call_id": "local-invalid-call",
                "tool_id": "read_file",
                "executed": true,
                "output_redacted": true,
            }),
        ),
        (
            "local-not-executed",
            serde_json::json!({
                "step_id": "local-invalid-step",
                "tool_call_id": "local-invalid-call",
                "tool_id": "read_file",
                "recipe_ref": "read-file-readonly",
                "executed": false,
                "output_redacted": true,
            }),
        ),
        (
            "local-not-redacted",
            serde_json::json!({
                "step_id": "local-invalid-step",
                "tool_call_id": "local-invalid-call",
                "tool_id": "read_file",
                "recipe_ref": "read-file-readonly",
                "executed": true,
                "output_redacted": false,
            }),
        ),
    ] {
        f.append_scoped_event(
            "local-provenance-loop",
            "local-provenance-task",
            &attempt,
            event_id,
            "tool_call_completed",
            payload,
            Utc::now(),
        );
        f.assert_local_recipe_adoption_rejected(&mut controller, retrieval, event_id);
    }

    let step = "local-mismatch-step";
    f.append_policy_decision(
        "local-provenance-loop",
        "local-provenance-task",
        step,
        "read_file",
        "local-mismatch:policy",
        "allow",
    );
    let (_, expected_call_id) = f.append_tool_request(
        "local-provenance-loop",
        "local-provenance-task",
        &attempt,
        step,
        "read_file",
        "read-file-readonly",
        "local-mismatch:requested",
    );
    f.append_tool_completion(
        "local-provenance-loop",
        "local-provenance-task",
        &attempt,
        step,
        "read_file",
        "read-file-readonly",
        "local-mismatched-call-id",
        "local-mismatch:completed",
        true,
        true,
    );
    f.append_tool_call_record(
        "local-provenance-loop",
        "local-provenance-task",
        step,
        "read_file",
        &expected_call_id,
        "completed",
    );
    f.assert_local_recipe_adoption_rejected(&mut controller, retrieval, "local-mismatch:completed");

    let step = "local-missing-request-step";
    f.append_policy_decision(
        "local-provenance-loop",
        "local-provenance-task",
        step,
        "read_file",
        "local-missing-request:policy",
        "allow",
    );
    f.append_tool_completion(
        "local-provenance-loop",
        "local-provenance-task",
        &attempt,
        step,
        "read_file",
        "read-file-readonly",
        "local-missing-request-call",
        "local-missing-request:completed",
        true,
        true,
    );
    f.append_tool_call_record(
        "local-provenance-loop",
        "local-provenance-task",
        step,
        "read_file",
        "local-missing-request-call",
        "completed",
    );
    f.assert_local_recipe_adoption_rejected(
        &mut controller,
        retrieval,
        "local-missing-request:completed",
    );

    let step = "local-missing-policy-step";
    let (_, call_id) = f.append_tool_request(
        "local-provenance-loop",
        "local-provenance-task",
        &attempt,
        step,
        "read_file",
        "read-file-readonly",
        "local-missing-policy:requested",
    );
    f.append_tool_completion(
        "local-provenance-loop",
        "local-provenance-task",
        &attempt,
        step,
        "read_file",
        "read-file-readonly",
        &call_id,
        "local-missing-policy:completed",
        true,
        true,
    );
    f.append_tool_call_record(
        "local-provenance-loop",
        "local-provenance-task",
        step,
        "read_file",
        &call_id,
        "completed",
    );
    f.assert_local_recipe_adoption_rejected(
        &mut controller,
        retrieval,
        "local-missing-policy:completed",
    );

    let step = "local-tool-policy-deny-step";
    f.append_policy_decision(
        "local-provenance-loop",
        "local-provenance-task",
        step,
        "read_file",
        "local-tool-policy-deny:policy",
        "block",
    );
    let (_, call_id) = f.append_tool_request(
        "local-provenance-loop",
        "local-provenance-task",
        &attempt,
        step,
        "read_file",
        "read-file-readonly",
        "local-tool-policy-deny:requested",
    );
    f.append_tool_completion(
        "local-provenance-loop",
        "local-provenance-task",
        &attempt,
        step,
        "read_file",
        "read-file-readonly",
        &call_id,
        "local-tool-policy-deny:completed",
        true,
        true,
    );
    f.append_tool_call_record(
        "local-provenance-loop",
        "local-provenance-task",
        step,
        "read_file",
        &call_id,
        "completed",
    );
    f.assert_local_recipe_adoption_rejected(
        &mut controller,
        retrieval,
        "local-tool-policy-deny:completed",
    );

    let step = "local-policy-after-request-step";
    let (_, call_id) = f.append_tool_request(
        "local-provenance-loop",
        "local-provenance-task",
        &attempt,
        step,
        "read_file",
        "read-file-readonly",
        "local-policy-after:requested",
    );
    f.append_policy_decision(
        "local-provenance-loop",
        "local-provenance-task",
        step,
        "read_file",
        "local-policy-after:policy",
        "allow",
    );
    f.append_tool_completion(
        "local-provenance-loop",
        "local-provenance-task",
        &attempt,
        step,
        "read_file",
        "read-file-readonly",
        &call_id,
        "local-policy-after:completed",
        true,
        true,
    );
    f.append_tool_call_record(
        "local-provenance-loop",
        "local-provenance-task",
        step,
        "read_file",
        &call_id,
        "completed",
    );
    f.assert_local_recipe_adoption_rejected(
        &mut controller,
        retrieval,
        "local-policy-after:completed",
    );

    let step = "local-missing-record-step";
    f.append_policy_decision(
        "local-provenance-loop",
        "local-provenance-task",
        step,
        "read_file",
        "local-missing-record:policy",
        "allow",
    );
    let (_, call_id) = f.append_tool_request(
        "local-provenance-loop",
        "local-provenance-task",
        &attempt,
        step,
        "read_file",
        "read-file-readonly",
        "local-missing-record:requested",
    );
    f.append_tool_completion(
        "local-provenance-loop",
        "local-provenance-task",
        &attempt,
        step,
        "read_file",
        "read-file-readonly",
        &call_id,
        "local-missing-record:completed",
        true,
        true,
    );
    f.assert_local_recipe_adoption_rejected(
        &mut controller,
        retrieval,
        "local-missing-record:completed",
    );

    let step = "local-started-record-step";
    f.append_policy_decision(
        "local-provenance-loop",
        "local-provenance-task",
        step,
        "read_file",
        "local-started-record:policy",
        "allow",
    );
    let (_, call_id) = f.append_tool_request(
        "local-provenance-loop",
        "local-provenance-task",
        &attempt,
        step,
        "read_file",
        "read-file-readonly",
        "local-started-record:requested",
    );
    f.append_tool_completion(
        "local-provenance-loop",
        "local-provenance-task",
        &attempt,
        step,
        "read_file",
        "read-file-readonly",
        &call_id,
        "local-started-record:completed",
        true,
        true,
    );
    f.append_tool_call_record(
        "local-provenance-loop",
        "local-provenance-task",
        step,
        "read_file",
        &call_id,
        "started",
    );
    f.assert_local_recipe_adoption_rejected(
        &mut controller,
        retrieval,
        "local-started-record:completed",
    );

    // Two matching requests are allowed, but this completion still binds the
    // earlier request's identity while the later request is the resolved one.
    let step = "local-duplicate-request-step";
    f.append_policy_decision(
        "local-provenance-loop",
        "local-provenance-task",
        step,
        "read_file",
        "local-duplicate-request:policy",
        "allow",
    );
    let (_, call_id) = f.append_tool_request(
        "local-provenance-loop",
        "local-provenance-task",
        &attempt,
        step,
        "read_file",
        "read-file-readonly",
        "local-duplicate-request:requested-1",
    );
    let _ = f.append_tool_request(
        "local-provenance-loop",
        "local-provenance-task",
        &attempt,
        step,
        "read_file",
        "read-file-readonly",
        "local-duplicate-request:requested-2",
    );
    f.append_tool_completion(
        "local-provenance-loop",
        "local-provenance-task",
        &attempt,
        step,
        "read_file",
        "read-file-readonly",
        &call_id,
        "local-duplicate-request:completed",
        true,
        true,
    );
    f.append_tool_call_record(
        "local-provenance-loop",
        "local-provenance-task",
        step,
        "read_file",
        &call_id,
        "completed",
    );
    f.assert_local_recipe_adoption_rejected(
        &mut controller,
        retrieval,
        "local-duplicate-request:completed",
    );

    let step = "local-latest-policy-block-step";
    f.append_policy_decision(
        "local-provenance-loop",
        "local-provenance-task",
        step,
        "read_file",
        "local-latest-policy:allow",
        "allow",
    );
    f.append_policy_decision(
        "local-provenance-loop",
        "local-provenance-task",
        step,
        "read_file",
        "local-latest-policy:block",
        "block",
    );
    let (_, call_id) = f.append_tool_request(
        "local-provenance-loop",
        "local-provenance-task",
        &attempt,
        step,
        "read_file",
        "read-file-readonly",
        "local-latest-policy:requested",
    );
    f.append_tool_completion(
        "local-provenance-loop",
        "local-provenance-task",
        &attempt,
        step,
        "read_file",
        "read-file-readonly",
        &call_id,
        "local-latest-policy:completed",
        true,
        true,
    );
    f.append_tool_call_record(
        "local-provenance-loop",
        "local-provenance-task",
        step,
        "read_file",
        &call_id,
        "completed",
    );
    f.assert_local_recipe_adoption_rejected(
        &mut controller,
        retrieval,
        "local-latest-policy:completed",
    );

    let project = f.goal.project_id.clone();
    for (label, project_id, goal_id, aggregate_type, aggregate_id) in [
        (
            "wrong-project",
            "other-project".to_owned(),
            "adopt-goal".to_owned(),
            "policy".to_owned(),
            "read_file".to_owned(),
        ),
        (
            "wrong-goal",
            project.clone(),
            "other-goal".to_owned(),
            "policy".to_owned(),
            "read_file".to_owned(),
        ),
        (
            "wrong-aggregate-type",
            project.clone(),
            "adopt-goal".to_owned(),
            "loop_run".to_owned(),
            "read_file".to_owned(),
        ),
        (
            "wrong-aggregate-id",
            project.clone(),
            "adopt-goal".to_owned(),
            "policy".to_owned(),
            "other_tool".to_owned(),
        ),
    ] {
        let step = format!("local-policy-{label}-step");
        let prefix = format!("local-policy-{label}");
        f.append_policy_decision_scoped(
            "local-provenance-loop",
            "local-provenance-task",
            &project_id,
            &goal_id,
            &aggregate_type,
            &aggregate_id,
            &step,
            "read_file",
            &format!("{prefix}:policy"),
            "allow",
        );
        let (_, call_id) = f.append_tool_request(
            "local-provenance-loop",
            "local-provenance-task",
            &attempt,
            &step,
            "read_file",
            "read-file-readonly",
            &format!("{prefix}:requested"),
        );
        f.append_tool_completion(
            "local-provenance-loop",
            "local-provenance-task",
            &attempt,
            &step,
            "read_file",
            "read-file-readonly",
            &call_id,
            &format!("{prefix}:completed"),
            true,
            true,
        );
        f.append_tool_call_record(
            "local-provenance-loop",
            "local-provenance-task",
            &step,
            "read_file",
            &call_id,
            "completed",
        );
        f.assert_local_recipe_adoption_rejected(
            &mut controller,
            retrieval,
            &format!("{prefix}:completed"),
        );
    }

    {
        let mut f = PromotionFixture::promoted();
        f.activate().unwrap();
        let path = f.dir.path().join("approvals.jsonl");
        let environment = applicability(&f.goal.project_id, "v1");
        let mut controller = f.reader_controller_with_policy(
            "local-no-store-loop",
            "local-no-store-task",
            &[
                PROJECT_MEMORY_RETRIEVAL_TOOL,
                PROJECT_MEMORY_ADOPTION_TOOL,
                "read_file",
            ],
            &[],
            false,
        );
        assert!(controller
            .retrieve_project_memory(
                &f.store,
                &f.goal,
                &path,
                "promotion",
                &environment,
                "local-no-store-retrieval",
            )
            .unwrap()
            .is_some());
        let attempt = controller.current_attempt_id().unwrap().to_owned();
        let call = f.append_local_recipe(
            "local-no-store-loop",
            "local-no-store-task",
            &attempt,
            "local-no-store-step",
            "read_file",
            "read-file-readonly",
            "local-no-store-call",
        );
        f.assert_local_recipe_adoption_rejected(
            &mut controller,
            "local-no-store-retrieval",
            &call.completion_event_id,
        );
    }

    {
        let mut f = PromotionFixture::promoted();
        f.activate().unwrap();
        let path = f.dir.path().join("approvals.jsonl");
        let environment = applicability(&f.goal.project_id, "v1");
        let mut controller = f.reader_controller_with_tool_store(
            "local-boundary-loop",
            "local-boundary-task",
            &[
                PROJECT_MEMORY_RETRIEVAL_TOOL,
                PROJECT_MEMORY_ADOPTION_TOOL,
                "read_file",
            ],
        );
        assert!(controller
            .retrieve_project_memory(
                &f.store,
                &f.goal,
                &path,
                "promotion",
                &environment,
                "local-boundary-retrieval",
            )
            .unwrap()
            .is_some());
        let attempt = controller.current_attempt_id().unwrap().to_owned();
        let retrieval = "local-boundary-retrieval";

        f.append_model_request(
            "local-boundary-loop",
            "local-boundary-task",
            &attempt,
            "local-boundary-model",
        );
        f.assert_local_recipe_adoption_rejected(&mut controller, retrieval, "local-boundary-model");

        let call = f.append_local_recipe(
            "local-boundary-loop",
            "local-boundary-task",
            "other-attempt",
            "local-wrong-attempt-step",
            "read_file",
            "read-file-readonly",
            "local-wrong-attempt",
        );
        f.assert_local_recipe_adoption_rejected(
            &mut controller,
            retrieval,
            &call.completion_event_id,
        );

        let call = f.append_local_recipe(
            "other-loop",
            "local-boundary-task",
            &attempt,
            "local-wrong-loop-step",
            "read_file",
            "read-file-readonly",
            "local-wrong-loop",
        );
        f.assert_local_recipe_adoption_rejected(
            &mut controller,
            retrieval,
            &call.completion_event_id,
        );

        let call = f.append_local_recipe(
            "local-boundary-loop",
            "other-task",
            &attempt,
            "local-wrong-task-step",
            "read_file",
            "read-file-readonly",
            "local-wrong-task",
        );
        f.assert_local_recipe_adoption_rejected(
            &mut controller,
            retrieval,
            &call.completion_event_id,
        );

        let call = f.append_local_recipe(
            "local-boundary-loop",
            "local-boundary-task",
            &attempt,
            "local-unknown-tool-step",
            "not_registered",
            "read-file-readonly",
            "local-unknown-tool",
        );
        f.assert_local_recipe_adoption_rejected(
            &mut controller,
            retrieval,
            &call.completion_event_id,
        );

        let call = f.append_local_recipe(
            "local-boundary-loop",
            "local-boundary-task",
            &attempt,
            "local-mismatched-recipe-step",
            "read_file",
            "git-status-readonly",
            "local-mismatched-recipe",
        );
        f.assert_local_recipe_adoption_rejected(
            &mut controller,
            retrieval,
            &call.completion_event_id,
        );

        let call = f.append_local_recipe(
            "local-boundary-loop",
            "local-boundary-task",
            &attempt,
            "local-write-recipe-step",
            "edit_markdown",
            "markdown-edit-workspace",
            "local-write-recipe",
        );
        f.assert_local_recipe_adoption_rejected(
            &mut controller,
            retrieval,
            &call.completion_event_id,
        );

        let mut not_allowed = f.reader_controller_with_tool_store(
            "local-not-allowed-loop",
            "local-not-allowed-task",
            &[PROJECT_MEMORY_RETRIEVAL_TOOL, PROJECT_MEMORY_ADOPTION_TOOL],
        );
        assert!(not_allowed
            .retrieve_project_memory(
                &f.store,
                &f.goal,
                &path,
                "promotion",
                &environment,
                "local-not-allowed-retrieval",
            )
            .unwrap()
            .is_some());
        let attempt = not_allowed.current_attempt_id().unwrap().to_owned();
        let call = f.append_local_recipe(
            "local-not-allowed-loop",
            "local-not-allowed-task",
            &attempt,
            "local-not-allowed-step",
            "read_file",
            "read-file-readonly",
            "local-not-allowed",
        );
        f.assert_local_recipe_adoption_rejected(
            &mut not_allowed,
            "local-not-allowed-retrieval",
            &call.completion_event_id,
        );

        let mut forbidden = f.reader_controller_with_policy(
            "local-forbidden-loop",
            "local-forbidden-task",
            &[
                PROJECT_MEMORY_RETRIEVAL_TOOL,
                PROJECT_MEMORY_ADOPTION_TOOL,
                "read_file",
            ],
            &["read_file"],
            true,
        );
        assert!(forbidden
            .retrieve_project_memory(
                &f.store,
                &f.goal,
                &path,
                "promotion",
                &environment,
                "local-forbidden-retrieval",
            )
            .unwrap()
            .is_some());
        let attempt = forbidden.current_attempt_id().unwrap().to_owned();
        let call = f.append_local_recipe(
            "local-forbidden-loop",
            "local-forbidden-task",
            &attempt,
            "local-forbidden-step",
            "read_file",
            "read-file-readonly",
            "local-forbidden",
        );
        f.assert_local_recipe_adoption_rejected(
            &mut forbidden,
            "local-forbidden-retrieval",
            &call.completion_event_id,
        );
    }
}

#[test]
fn local_recipe_adoption_rejects_pre_retrieval_consumer_and_policy_deny() {
    let mut f = PromotionFixture::promoted();
    f.activate().unwrap();
    let path = f.dir.path().join("approvals.jsonl");
    let environment = applicability(&f.goal.project_id, "v1");
    let mut controller = f.reader_controller_with_tool_store(
        "local-pre-loop",
        "local-pre-task",
        &[
            PROJECT_MEMORY_RETRIEVAL_TOOL,
            PROJECT_MEMORY_ADOPTION_TOOL,
            "read_file",
        ],
    );
    let attempt = controller.current_attempt_id().unwrap().to_owned();
    let pre_call = f.append_local_recipe(
        "local-pre-loop",
        "local-pre-task",
        &attempt,
        "local-pre-step",
        "read_file",
        "read-file-readonly",
        "local-pre-call",
    );
    assert!(controller
        .retrieve_project_memory(
            &f.store,
            &f.goal,
            &path,
            "promotion",
            &environment,
            "local-pre-retrieval",
        )
        .unwrap()
        .is_some());
    f.assert_local_recipe_adoption_rejected(
        &mut controller,
        "local-pre-retrieval",
        &pre_call.completion_event_id,
    );

    let mut denied = f.reader_controller_with_tool_store(
        "local-deny-loop",
        "local-deny-task",
        &[PROJECT_MEMORY_RETRIEVAL_TOOL, "read_file"],
    );
    assert!(denied
        .retrieve_project_memory(
            &f.store,
            &f.goal,
            &path,
            "promotion",
            &environment,
            "local-deny-retrieval",
        )
        .unwrap()
        .is_some());
    let deny_attempt = denied.current_attempt_id().unwrap().to_owned();
    let call = f.append_local_recipe(
        "local-deny-loop",
        "local-deny-task",
        &deny_attempt,
        "local-deny-step",
        "read_file",
        "read-file-readonly",
        "local-deny-call",
    );
    let denied_adoption = ProjectMemoryAdoption {
        adoption_id: "local-deny-adoption",
        retrieval_id: "local-deny-retrieval",
        consumer_event_ref: call.completion_event_id.as_str(),
        consumer_kind: MemoryConsumerKind::LocalRecipe,
    };
    assert!(matches!(
        denied.record_project_memory_adoption(
            &f.store,
            &f.goal,
            &path,
            &environment,
            &denied_adoption
        ),
        Err(LoopControllerError::PolicyDenied { .. })
    ));
    assert!(!EventLog::read_existing(f.log.path())
        .unwrap()
        .iter()
        .any(|event| event.event_type == "memory_adopted"));
}

#[test]
fn local_recipe_adoption_rejects_expired_or_revoked_active_memory() {
    let mut f = PromotionFixture::new_with_validation(true);
    f.approve(ApprovalScope::Once);
    f.promote().unwrap();
    f.activate().unwrap();
    let path = f.dir.path().join("approvals.jsonl");
    let environment = applicability(&f.goal.project_id, "v1");
    let mut controller = f.reader_controller_with_tool_store(
        "local-expired-loop",
        "local-expired-task",
        &[
            PROJECT_MEMORY_RETRIEVAL_TOOL,
            PROJECT_MEMORY_ADOPTION_TOOL,
            "read_file",
        ],
    );
    assert!(controller
        .retrieve_project_memory(
            &f.store,
            &f.goal,
            &path,
            "promotion",
            &environment,
            "local-expired-retrieval",
        )
        .unwrap()
        .is_some());
    let attempt = controller.current_attempt_id().unwrap().to_owned();
    let call = f.append_local_recipe(
        "local-expired-loop",
        "local-expired-task",
        &attempt,
        "local-expired-step",
        "read_file",
        "read-file-readonly",
        "local-expired-call",
    );
    let mut log = EventLog::open(f.log.path()).unwrap();
    f.store
        .expire_project_memory(
            "promotion",
            &f.goal,
            &mut log,
            &path,
            Utc::now() + Duration::hours(3),
        )
        .unwrap();
    f.assert_local_recipe_adoption_rejected(
        &mut controller,
        "local-expired-retrieval",
        &call.completion_event_id,
    );

    {
        let mut f = PromotionFixture::promoted();
        f.activate().unwrap();
        let path = f.dir.path().join("approvals.jsonl");
        let environment = applicability(&f.goal.project_id, "v1");
        let mut controller = f.reader_controller_with_tool_store(
            "local-revoked-loop",
            "local-revoked-task",
            &[
                PROJECT_MEMORY_RETRIEVAL_TOOL,
                PROJECT_MEMORY_ADOPTION_TOOL,
                "read_file",
            ],
        );
        assert!(controller
            .retrieve_project_memory(
                &f.store,
                &f.goal,
                &path,
                "promotion",
                &environment,
                "local-revoked-retrieval",
            )
            .unwrap()
            .is_some());
        let attempt = controller.current_attempt_id().unwrap().to_owned();
        let call = f.append_local_recipe(
            "local-revoked-loop",
            "local-revoked-task",
            &attempt,
            "local-revoked-step",
            "read_file",
            "read-file-readonly",
            "local-revoked-call",
        );
        let mut log = EventLog::open(f.log.path()).unwrap();
        f.store
            .revoke_project_memory("promotion", &f.goal, &mut log, &path, Utc::now())
            .unwrap();
        f.assert_local_recipe_adoption_rejected(
            &mut controller,
            "local-revoked-retrieval",
            &call.completion_event_id,
        );
    }
}

#[test]
fn memory_adoption_rejects_missing_consumer_wrong_kind_policy_and_revoked_memory() {
    let mut f = PromotionFixture::promoted();
    f.activate().unwrap();
    let path = f.dir.path().join("approvals.jsonl");
    let environment = applicability(&f.goal.project_id, "v1");
    let mut controller = f.reader_controller(
        "adopt-negative-loop",
        "adopt-negative-task",
        &[PROJECT_MEMORY_RETRIEVAL_TOOL],
    );
    assert!(controller
        .retrieve_project_memory(
            &f.store,
            &f.goal,
            &path,
            "promotion",
            &environment,
            "retrieval-negative",
        )
        .unwrap()
        .is_some());
    let attempt = controller.current_attempt_id().unwrap().to_owned();
    f.append_model_request(
        "adopt-negative-loop",
        "adopt-negative-task",
        &attempt,
        "consumer-negative",
    );
    let before = EventLog::read_existing(f.log.path()).unwrap().len();

    let missing_consumer = ProjectMemoryAdoption {
        adoption_id: "adopt-missing",
        retrieval_id: "retrieval-negative",
        consumer_event_ref: "does-not-exist",
        consumer_kind: MemoryConsumerKind::ModelInput,
    };
    assert!(matches!(
        controller.record_project_memory_adoption(
            &f.store,
            &f.goal,
            &path,
            &environment,
            &missing_consumer
        ),
        Err(LoopControllerError::ProjectMemoryUnavailable)
    ));
    assert_eq!(EventLog::read_existing(f.log.path()).unwrap().len(), before);

    let wrong_kind = ProjectMemoryAdoption {
        adoption_id: "adopt-local",
        retrieval_id: "retrieval-negative",
        consumer_event_ref: "consumer-negative",
        consumer_kind: MemoryConsumerKind::LocalRecipe,
    };
    assert!(matches!(
        controller.record_project_memory_adoption(
            &f.store,
            &f.goal,
            &path,
            &environment,
            &wrong_kind
        ),
        Err(LoopControllerError::ProjectMemoryUnavailable)
    ));
    assert_eq!(EventLog::read_existing(f.log.path()).unwrap().len(), before);

    let denied = ProjectMemoryAdoption {
        adoption_id: "adopt-policy",
        retrieval_id: "retrieval-negative",
        consumer_event_ref: "consumer-negative",
        consumer_kind: MemoryConsumerKind::ModelInput,
    };
    assert!(matches!(
        controller.record_project_memory_adoption(&f.store, &f.goal, &path, &environment, &denied),
        Err(LoopControllerError::PolicyDenied { .. })
    ));
    let after_policy = EventLog::read_existing(f.log.path()).unwrap();
    assert!(after_policy.len() > before);
    assert!(!after_policy
        .iter()
        .any(|event| event.event_type == "memory_adopted"));

    let mut revocation_log = EventLog::open(f.log.path()).unwrap();
    f.store
        .revoke_project_memory("promotion", &f.goal, &mut revocation_log, &path, Utc::now())
        .unwrap();
    let revoked_count = EventLog::read_existing(f.log.path()).unwrap().len();
    let revoked = ProjectMemoryAdoption {
        adoption_id: "adopt-revoked",
        retrieval_id: "retrieval-negative",
        consumer_event_ref: "consumer-negative",
        consumer_kind: MemoryConsumerKind::ModelInput,
    };
    assert!(matches!(
        controller.record_project_memory_adoption(&f.store, &f.goal, &path, &environment, &revoked),
        Err(LoopControllerError::ProjectMemoryUnavailable)
    ));
    assert_eq!(
        EventLog::read_existing(f.log.path()).unwrap().len(),
        revoked_count
    );
}

#[test]
fn memory_adoption_requires_retrieval_and_current_model_request_boundary() {
    let mut f = PromotionFixture::promoted();
    f.activate().unwrap();
    let path = f.dir.path().join("approvals.jsonl");
    let environment = applicability(&f.goal.project_id, "v1");
    let mut controller = f.reader_controller(
        "adopt-boundary-loop",
        "adopt-boundary-task",
        &[PROJECT_MEMORY_RETRIEVAL_TOOL, PROJECT_MEMORY_ADOPTION_TOOL],
    );
    let attempt = controller.current_attempt_id().unwrap().to_owned();
    f.append_model_request(
        "adopt-boundary-loop",
        "adopt-boundary-task",
        &attempt,
        "consumer-before-retrieval",
    );
    assert!(controller
        .retrieve_project_memory(
            &f.store,
            &f.goal,
            &path,
            "promotion",
            &environment,
            "retrieval-boundary",
        )
        .unwrap()
        .is_some());
    f.append_model_request(
        "adopt-boundary-loop",
        "adopt-boundary-task",
        &attempt,
        "consumer-boundary",
    );
    f.append_model_request(
        "adopt-boundary-loop",
        "adopt-boundary-task",
        "other:attempt",
        "consumer-wrong-attempt",
    );
    let events = EventLog::read_existing(f.log.path()).unwrap();
    let used = events
        .iter()
        .find(|event| {
            event.event_type == "memory_retrieval_used"
                && event.payload["retrieval_id"] == "retrieval-boundary"
        })
        .unwrap();
    let used_event_id = used.event_id.as_str();

    for (adoption_id, retrieval_id, consumer_event_ref, expected) in [
        (
            "adopt-before",
            "retrieval-boundary",
            "consumer-before-retrieval",
            LoopControllerError::ProjectMemoryUnavailable,
        ),
        (
            "adopt-wrong-type",
            "retrieval-boundary",
            used_event_id,
            LoopControllerError::ProjectMemoryUnavailable,
        ),
        (
            "adopt-wrong-attempt",
            "retrieval-boundary",
            "consumer-wrong-attempt",
            LoopControllerError::ProjectMemoryUnavailable,
        ),
        (
            "adopt-no-retrieval",
            "missing-retrieval",
            "consumer-boundary",
            LoopControllerError::ProjectMemoryUnavailable,
        ),
    ] {
        let adoption = ProjectMemoryAdoption {
            adoption_id,
            retrieval_id,
            consumer_event_ref,
            consumer_kind: MemoryConsumerKind::ModelInput,
        };
        let error = controller
            .record_project_memory_adoption(&f.store, &f.goal, &path, &environment, &adoption)
            .unwrap_err();
        assert_eq!(error.to_string(), expected.to_string(), "{adoption_id}");
    }
    assert!(!EventLog::read_existing(f.log.path())
        .unwrap()
        .iter()
        .any(|event| event.event_type == "memory_adopted"));
}

#[test]
fn project_promotion_is_explicit_durable_and_replay_safe() {
    let mut f = PromotionFixture::new();
    assert!(ToolRegistry::baseline()
        .unwrap()
        .get(PROJECT_MEMORY_PROMOTION_TOOL)
        .is_none());
    let path = f.dir.path().join("memory.jsonl");
    let original = fs::read(&path).unwrap();
    assert!(matches!(
        f.promote(),
        Err(MemoryPromotionError::ApprovalRequired)
    ));
    f.approvals.submit(f.prepare()).unwrap();
    assert!(matches!(
        f.promote(),
        Err(MemoryPromotionError::ApprovalRequired)
    ));
    f.assert_unpublished(ApprovalStatus::Pending);
    f.approve(ApprovalScope::Once);
    let sequence = f.promote().unwrap();
    assert_eq!(
        f.approvals.latest("approval").unwrap().status,
        ApprovalStatus::Consumed
    );
    let reopened = EventLog::open(f.log.path()).unwrap();
    let events = reopened.read_all().unwrap();
    assert_eq!(events.len(), 5);
    assert_eq!(events[2].event_type, "policy_decision");
    assert_eq!(events[2].payload["decision"], "require_human_approval");
    let intent = &events[3];
    assert_eq!(intent.event_type, "memory_promotion_requested");
    assert_eq!(intent.causation_id.as_deref(), Some("policy"));
    assert_eq!(intent.task_run_id.as_deref(), Some("task"));
    assert_eq!(intent.payload["approval_request_id"], "approval");
    let record = &events[4];
    assert_eq!(record.causation_id.as_ref(), Some(&intent.event_id));
    assert_eq!(record.event_type, "memory_promoted");
    assert_eq!(record.sequence_no, Some(sequence));
    assert_eq!(record.project_id.as_ref(), Some(&f.goal.project_id));
    assert_eq!(record.payload["policy_event_id"], events[2].event_id);
    assert_eq!(record.payload["review_event_id"], events[1].event_id);
    assert_eq!(
        record.payload["review_sequence"],
        events[1].sequence_no.unwrap()
    );
    assert_eq!(
        record.payload["candidate_fingerprint"],
        events[1].payload["candidate_fingerprint"]
    );
    assert_eq!(record.payload["approval_request_id"], "approval");
    assert_eq!(record.payload["lifecycle_state"], "accepted");
    assert!(!serde_json::to_string(&events)
        .unwrap()
        .contains("private fixture claim"));
    assert!(matches!(f.promote(), Err(MemoryPromotionError::Replay)));
    f.promotion.promotion_id = "second";
    f.request.policy_event_id = "policy-2".into();
    assert!(matches!(f.promote(), Err(MemoryPromotionError::Replay)));
    assert_eq!(reopened.read_all().unwrap(), events);
    assert_eq!(fs::read(path).unwrap(), original);
}

#[test]
fn promotion_denial_is_audited_before_spending_approval() {
    let mut f = PromotionFixture::new();
    f.approve(ApprovalScope::Once);
    f.goal
        .forbidden_tools
        .push(PROJECT_MEMORY_PROMOTION_TOOL.into());
    assert!(matches!(
        f.promote(),
        Err(MemoryPromotionError::PolicyDenied)
    ));
    f.assert_unpublished(ApprovalStatus::Approved);
    assert_eq!(
        f.log.read_all().unwrap().last().unwrap().payload["decision"],
        "block"
    );
}

#[test]
fn promotion_rejects_broad_consumed_and_mismatched_grants() {
    for scope in [ApprovalScope::Task, ApprovalScope::Session] {
        let mut f = PromotionFixture::new();
        f.approve(scope);
        assert!(matches!(
            f.promote(),
            Err(MemoryPromotionError::ApprovalRequired)
        ));
        f.assert_unpublished(ApprovalStatus::Approved);
    }
    let mut f = PromotionFixture::new();
    f.approve(ApprovalScope::Once);
    f.request.task_run_id = "other".into();
    assert!(matches!(
        f.promote(),
        Err(MemoryPromotionError::ApprovalRequired)
    ));
    f.assert_unpublished(ApprovalStatus::Approved);
    f.request.task_run_id = "task".into();
    assert!(f.approvals.consume(&f.prepare()).unwrap());
    assert!(matches!(
        f.promote(),
        Err(MemoryPromotionError::ApprovalRequired)
    ));
    f.assert_unpublished(ApprovalStatus::Consumed);
}

#[test]
fn promotion_rechecks_exact_review_and_scope_before_consumption() {
    let mut f = PromotionFixture::new();
    f.approve(ApprovalScope::Once);
    f.request.project_id = "other".into();
    assert!(matches!(
        f.promote(),
        Err(MemoryPromotionError::InvalidScope)
    ));
    f.request.project_id = f.goal.project_id.clone();
    f.promotion.review_id = "event:one";
    assert!(matches!(f.promote(), Err(MemoryPromotionError::Review(_))));
    let item = f.store.read_all().unwrap().pop().unwrap();
    item.record_passing_review(&item.project_id, "second", &mut f.log)
        .unwrap();
    f.promotion.review_id = "second";
    assert!(matches!(
        f.promote(),
        Err(MemoryPromotionError::ApprovalRequired)
    ));
    f.promotion.review_id = "review";
    let duplicate = f.log.read_all().unwrap()[1].clone();
    f.log.append(duplicate).unwrap();
    assert!(matches!(f.promote(), Err(MemoryPromotionError::Review(_))));
    f.assert_unpublished(ApprovalStatus::Approved);
}

#[test]
fn overlapping_session_approval_cannot_substitute_for_once() {
    let mut f = PromotionFixture::new();
    f.approve(ApprovalScope::Once);
    let mut other = f.prepare();
    other.request_id = "another".into();
    f.approvals.submit(other).unwrap();
    f.approvals
        .resolve("another", ApprovalDecision::Approve(ApprovalScope::Session))
        .unwrap();
    assert!(matches!(
        f.promote(),
        Err(MemoryPromotionError::ApprovalRequired)
    ));
    f.assert_unpublished(ApprovalStatus::Approved);
}

#[test]
fn expired_request_cannot_publish() {
    let mut f = PromotionFixture::new();
    let mut request = f.prepare();
    request.created_at -= Duration::hours(1);
    request.expires_at -= Duration::hours(1);
    f.approvals.submit(request).unwrap();
    assert!(f
        .approvals
        .resolve("approval", ApprovalDecision::Approve(ApprovalScope::Once))
        .is_err());
    assert!(matches!(
        f.promote(),
        Err(MemoryPromotionError::ApprovalRequired)
    ));
    f.assert_unpublished(ApprovalStatus::Expired);
}

#[test]
fn changed_stored_candidate_invalidates_review_before_consumption() {
    let mut f = PromotionFixture::new();
    f.approve(ApprovalScope::Once);
    f.store = MemoryStore::open(f.dir.path().join("changed.jsonl"));
    f.store.append(&candidate("one", "changed claim")).unwrap();
    assert!(matches!(f.promote(), Err(MemoryPromotionError::Review(_))));
    f.assert_unpublished(ApprovalStatus::Approved);
}

#[test]
fn damaged_project_log_preserves_evidence_and_approval() {
    use std::io::Write;

    let mut f = PromotionFixture::new();
    f.approve(ApprovalScope::Once);
    fs::OpenOptions::new()
        .append(true)
        .open(f.log.path())
        .unwrap()
        .write_all(b"{")
        .unwrap();
    let before = fs::read(f.log.path()).unwrap();
    assert!(matches!(f.promote(), Err(MemoryPromotionError::Audit)));
    assert_eq!(fs::read(f.log.path()).unwrap(), before);
    assert_eq!(
        f.approvals.latest("approval").unwrap().status,
        ApprovalStatus::Approved
    );
}

struct Snapshot {
    dir: tempfile::TempDir,
    goal: GoalContract,
    log: EventLog,
}

impl Snapshot {
    fn reopen() -> Self {
        let mut f = PromotionFixture::new();
        f.approve(ApprovalScope::Once);
        f.promote().unwrap();
        let dir = test_directory();
        for name in ["events.jsonl", "memory.jsonl", "approvals.jsonl"] {
            fs::copy(f.dir.path().join(name), dir.path().join(name)).unwrap();
        }
        let log = EventLog::open(dir.path().join("events.jsonl")).unwrap();
        Self {
            dir,
            goal: f.goal,
            log,
        }
    }

    fn lookup(
        &self,
    ) -> Result<steerbox::memory_store::AcceptedProjectMemory, MemoryPromotionError> {
        MemoryStore::open(self.dir.path().join("memory.jsonl")).reconstruct_project_memory(
            "promotion",
            &self.goal,
            &self.log,
            &self.dir.path().join("approvals.jsonl"),
        )
    }

    fn rows(&self, name: &str) -> Vec<serde_json::Value> {
        fs::read_to_string(self.dir.path().join(name))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn reject(&self, name: &str, rows: &[serde_json::Value]) {
        let mut bytes = String::new();
        for row in rows {
            bytes.push_str(&row.to_string());
            bytes.push('\n');
        }
        let path = self.dir.path().join(name);
        fs::write(&path, &bytes).unwrap();
        assert!(self.lookup().is_err(), "accepted changed {name}");
        assert_eq!(fs::read_to_string(path).unwrap(), bytes);
        assert_eq!(fs::read_dir(self.dir.path()).unwrap().count(), 3);
    }
}

#[test]
fn reconstruction_after_reopen_is_read_only_and_project_bound() {
    let mut snapshot = Snapshot::reopen();
    let files = || {
        fs::read_dir(snapshot.dir.path())
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                (entry.file_name(), fs::read(entry.path()).unwrap())
            })
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let before = files();
    let accepted = snapshot.lookup().unwrap();
    assert_eq!(
        accepted.candidate,
        candidate("one", "private fixture claim")
    );
    assert_eq!(accepted.publication, snapshot.log.read_all().unwrap()[4]);
    assert!(snapshot.lookup().is_ok());
    snapshot.goal.project_id = "foreign".into();
    assert!(snapshot.lookup().is_err());
    assert_eq!(files(), before);
    let missing = snapshot.dir.path().join("absent/approvals.jsonl");
    snapshot.goal.project_id = accepted.candidate.project_id;
    assert!(MemoryStore::open(snapshot.dir.path().join("memory.jsonl"))
        .reconstruct_project_memory("promotion", &snapshot.goal, &snapshot.log, &missing)
        .is_err());
    assert!(!missing.parent().unwrap().exists());
}

#[test]
fn reconstruction_requires_unique_ordered_events_and_exact_scope() {
    let snapshot = Snapshot::reopen();
    let name = "events.jsonl";
    let original = snapshot.rows(name);
    for index in 0..original.len() {
        let mut rows = original.clone();
        let mut duplicate = rows.remove(index);
        snapshot.reject(name, &rows);
        duplicate["sequence_no"] = 6.into();
        let mut rows = original.clone();
        rows.push(duplicate);
        snapshot.reject(name, &rows);
        let mut rows = original.clone();
        rows[index]["project_id"] = "foreign".into();
        snapshot.reject(name, &rows);
    }
    for index in 1..4 {
        let mut rows = original.clone();
        rows.swap(index, index + 1);
        rows[index]["sequence_no"] = (index + 1).into();
        rows[index + 1]["sequence_no"] = (index + 2).into();
        snapshot.reject(name, &rows);
    }
    for (index, key, value) in [
        (1, "status", "failed"),
        (2, "decision", "allow"),
        (3, "capability", "other"),
        (4, "scope", "global"),
        (4, "candidate_fingerprint", "stale"),
        (4, "lifecycle_state", "active"),
    ] {
        let mut rows = original.clone();
        rows[index]["payload"][key] = value.into();
        snapshot.reject(name, &rows);
    }
    let mut rows = original.clone();
    rows[2]["recorded_at"] = original[0]["recorded_at"].clone();
    rows[2]["occurred_at"] = original[0]["occurred_at"].clone();
    snapshot.reject(name, &rows);
    let mut rows = original.clone();
    rows[3]["step_id"] = "other".into();
    rows[2]["step_id"] = "other".into();
    snapshot.reject(name, &rows);
    let mut rows = original.clone();
    let mut alias = original[4].clone();
    alias["event_id"] = "other".into();
    alias["sequence_no"] = 6.into();
    rows.push(alias);
    snapshot.reject(name, &rows);
}

#[test]
fn reconstruction_requires_exact_consumed_once_history() {
    let snapshot = Snapshot::reopen();
    let name = "approvals.jsonl";
    let original = snapshot.rows(name);
    for index in 0..3 {
        let mut rows = original.clone();
        rows.remove(index);
        snapshot.reject(name, &rows);
    }
    let mut rows = original.clone();
    rows.push(original[2].clone());
    snapshot.reject(name, &rows);
    let mut rows = original.clone();
    rows.swap(1, 2);
    snapshot.reject(name, &rows);
    for field in [
        "project_id",
        "task_run_id",
        "session_id",
        "tool_id",
        "capability",
        "data_class",
        "summary",
    ] {
        let mut rows = original.clone();
        for row in &mut rows {
            row["request"][field] = "other".into();
        }
        snapshot.reject(name, &rows);
    }
    let mut rows = original.clone();
    for row in &mut rows[1..] {
        row["scope"] = serde_json::json!(ApprovalScope::Session);
    }
    snapshot.reject(name, &rows);
    let mut rows = original.clone();
    for row in &mut rows[1..] {
        row["resolved_at"] = original[0]["request"]["expires_at"].clone();
    }
    snapshot.reject(name, &rows);
}

#[test]
fn reconstruction_rejects_missing_duplicate_stale_or_unsealed_candidate() {
    let snapshot = Snapshot::reopen();
    let name = "memory.jsonl";
    let rows = snapshot.rows(name);
    snapshot.reject(name, &[]);
    snapshot.reject(name, &[rows[0].clone(), rows[0].clone()]);
    snapshot.reject(name, &[serde_json::json!(candidate("one", "changed"))]);
    fs::write(snapshot.dir.path().join(name), rows[0].to_string()).unwrap();
    assert!(snapshot.lookup().is_err());
}

fn candidate(candidate_id: &str, summary: &str) -> MemoryCandidate {
    MemoryCandidate::new(
        candidate_id,
        MemoryScope::Project,
        "project-memory-store",
        None,
        None,
        summary,
        MemoryProvenance {
            producer: "test-fixture".into(),
            source_kind: "verification".into(),
        },
        vec![format!("event:{candidate_id}")],
        MemoryConfidence::Medium,
        MemoryCandidateState::New,
    )
    .expect("memory candidate is valid")
}

#[test]
fn memory_store_round_trips_redacted_candidates_without_promotion() {
    let directory = test_directory();
    let path = directory.path().join("memory.jsonl");
    let store = MemoryStore::open(&path);
    let original = candidate(
        "candidate-1",
        "verified password=synthetic-password token=synthetic-token",
    );

    store.append(&original).expect("candidate appends");
    let persisted = fs::read_to_string(&path).expect("persisted candidate reads");
    assert!(!persisted.contains("synthetic-password"));
    assert!(!persisted.contains("synthetic-token"));
    assert!(persisted.contains("[REDACTED:PASSWORD]"));
    assert!(persisted.contains("[REDACTED:TOKEN]"));

    let loaded = store.read_all().expect("candidates read");
    assert_eq!(loaded, vec![original.clone()]);
    assert_eq!(loaded[0].lifecycle_state, MemoryCandidateState::New);
    assert_eq!(loaded[0].source_event_refs, vec!["event:candidate-1"]);
    assert!(!path.is_dir());
}

#[test]
fn memory_store_missing_file_read_does_not_create_it() {
    let directory = test_directory();
    let path = directory.path().join("nested/memory.jsonl");
    let store = MemoryStore::open(&path);

    assert!(store
        .read_all()
        .expect("missing memory file reads")
        .is_empty());
    assert!(!path.exists());
    assert!(path.parent().expect("memory parent exists").exists());
}

#[test]
fn memory_store_read_catalog_reuses_stable_query_filtering_without_changing_lifecycle() {
    let directory = test_directory();
    let path = directory.path().join("memory.jsonl");
    let store = MemoryStore::open(&path);
    let mut rejected = candidate("rejected", "rejected claim");
    rejected.lifecycle_state = MemoryCandidateState::Rejected;
    let mut superseded = candidate("superseded", "superseded claim");
    superseded.lifecycle_state = MemoryCandidateState::Superseded;
    let visible_z = candidate("z-visible", "visible claim z");
    let visible_a = candidate("a-visible", "visible claim a");

    for item in [
        rejected.clone(),
        visible_z.clone(),
        superseded.clone(),
        visible_a.clone(),
    ] {
        store.append(&item).expect("candidate appends");
    }

    let catalog = store.read_catalog().expect("catalog reads");
    let query = MemoryQuery::new("project-memory-store", None, None)
        .expect("project memory query is valid");
    let visible = catalog.retrieve(&query);

    assert_eq!(
        visible
            .iter()
            .map(|candidate| candidate.candidate_id.as_str())
            .collect::<Vec<_>>(),
        vec!["a-visible", "z-visible"]
    );
    assert!(visible
        .iter()
        .all(|candidate| candidate.lifecycle_state == MemoryCandidateState::New));
    assert_eq!(
        store.read_all().expect("candidates reread"),
        vec![rejected, visible_z, superseded, visible_a]
    );
}

#[test]
fn memory_store_read_catalog_preserves_error_line_numbers() {
    let directory = test_directory();
    let path = directory.path().join("memory.jsonl");
    let store = MemoryStore::open(&path);
    let valid = serde_json::to_string(&candidate("line-one", "valid claim"))
        .expect("valid candidate serializes");

    fs::write(&path, "\nnot-json\n").expect("invalid JSON fixture writes");
    assert!(matches!(
        store.read_catalog().expect_err("invalid JSON must fail"),
        MemoryStoreError::InvalidJson { line: 2 }
    ));

    let mut invalid = serde_json::to_value(candidate("invalid-schema", "invalid claim"))
        .expect("invalid candidate serializes");
    invalid["schema_version"] = serde_json::json!(2);
    let invalid = serde_json::to_string(&invalid).expect("invalid candidate JSON serializes");
    fs::write(&path, format!("{valid}\n{invalid}\n")).expect("invalid candidate fixture writes");
    assert!(matches!(
        store
            .read_catalog()
            .expect_err("invalid candidate must fail"),
        MemoryStoreError::InvalidCandidate { line: 2, .. }
    ));

    fs::write(&path, format!("{valid}\n\n{valid}\n")).expect("duplicate fixture writes");
    assert!(matches!(
        store.read_catalog().expect_err("duplicate must fail"),
        MemoryStoreError::DuplicateCandidate { line: 3 }
    ));
}

#[test]
fn memory_store_rejects_duplicate_candidate_ids_without_appending() {
    let directory = test_directory();
    let path = directory.path().join("memory.jsonl");
    let store = MemoryStore::open(&path);
    let original = candidate("duplicate-candidate", "first claim");
    store.append(&original).expect("first candidate appends");
    let before = fs::read(&path).expect("memory file reads");

    let error = store
        .append(&candidate("duplicate-candidate", "second claim"))
        .expect_err("duplicate candidate must fail");
    assert!(matches!(
        error,
        MemoryStoreError::DuplicateCandidate { line: 0 }
    ));
    assert_eq!(fs::read(&path).expect("memory file rereads"), before);
    assert_eq!(store.read_all().expect("candidates reread"), vec![original]);
}

#[test]
fn memory_store_reports_invalid_json_line_without_echoing_sensitive_text() {
    let directory = test_directory();
    let path = directory.path().join("memory.jsonl");
    fs::write(
        &path,
        "\nnot-json\n{\"claim_summary\":\"password=synthetic-secret\"}\n",
    )
    .expect("invalid memory fixture writes");

    let error = MemoryStore::open(&path)
        .read_all()
        .expect_err("invalid JSON must fail");
    assert!(matches!(error, MemoryStoreError::InvalidJson { line: 2 }));
    assert_eq!(
        error.to_string(),
        "memory candidate JSON is invalid at line 2"
    );
    assert!(!error.to_string().contains("synthetic-secret"));
}

#[test]
fn memory_store_reports_invalid_candidate_line_and_schema_without_echoing_summary() {
    let directory = test_directory();
    let path = directory.path().join("memory.jsonl");
    let mut invalid = serde_json::to_value(candidate(
        "invalid-schema",
        "password=synthetic-schema-secret",
    ))
    .expect("candidate serializes");
    invalid["schema_version"] = serde_json::json!(2);
    fs::write(
        &path,
        serde_json::to_string(&invalid).expect("invalid candidate serializes"),
    )
    .expect("invalid candidate fixture writes");

    let error = MemoryStore::open(&path)
        .read_all()
        .expect_err("unsupported schema must fail");
    assert!(matches!(
        error,
        MemoryStoreError::InvalidCandidate { line: 1, .. }
    ));
    assert!(!error.to_string().contains("synthetic-schema-secret"));
}

#[test]
fn memory_store_propagates_later_invalid_candidate_line_after_valid_records() {
    let directory = test_directory();
    let path = directory.path().join("memory.jsonl");
    let valid = serde_json::to_string(&candidate("valid-before-error", "valid claim"))
        .expect("valid candidate serializes");
    fs::write(&path, format!("{valid}\n{{\"schema_version\":2}}\n"))
        .expect("mixed memory fixture writes");

    let error = MemoryStore::open(&path)
        .read_all()
        .expect_err("later invalid candidate must fail");
    assert!(matches!(error, MemoryStoreError::InvalidJson { line: 2 }));
}

fn revoke_verification(f: &PromotionFixture, project: &str) {
    let mut event = EventEnvelope::new(
        "verification",
        "revoke-verification",
        "verification_revoked",
        "source",
        "revoke",
        serde_json::json!({"source_event_id": "event:one"}),
    )
    .unwrap();
    event.project_id = Some(project.into());
    EventLog::open(f.log.path()).unwrap().append(event).unwrap();
}

#[test]
fn revoked_verification_blocks_publication_without_spending_once() {
    let mut f = PromotionFixture::new_with_validation(true);
    f.approve(ApprovalScope::Once);
    let path = f.dir.path().join("approvals.jsonl");
    let approved = fs::read(&path).unwrap();
    revoke_verification(&f, &f.goal.project_id);
    f.log = EventLog::open(f.log.path()).unwrap();
    assert!(f.promote().is_err());
    f.assert_unpublished(ApprovalStatus::Approved);
    assert_eq!(fs::read(path).unwrap(), approved);
}

#[test]
fn revoked_verification_hides_active_memory_but_preserves_history() {
    let mut f = PromotionFixture::promoted();
    f.activate().unwrap();
    assert!(f.retrieve("before", "v1", false).unwrap().is_some());
    let history = || {
        f.store
            .reconstruct_project_memory(
                "promotion",
                &f.goal,
                &EventLog::open(f.log.path()).unwrap(),
                &f.dir.path().join("approvals.jsonl"),
            )
            .unwrap()
    };
    let original = history();
    revoke_verification(&f, &f.goal.project_id);
    assert!(f.retrieve("after", "v1", false).unwrap().is_none());
    let reconstructed = history();
    assert_eq!(reconstructed.publication, original.publication);
    assert_eq!(reconstructed.candidate, original.candidate);
}

#[test]
fn host_source_revocation_hides_memory_but_preserves_history() {
    let mut f = PromotionFixture::promoted();
    f.activate().unwrap();
    assert!(f.retrieve("before", "v1", false).unwrap().is_some());
    let history = || {
        f.store
            .reconstruct_project_memory(
                "promotion",
                &f.goal,
                &EventLog::open(f.log.path()).unwrap(),
                &f.dir.path().join("approvals.jsonl"),
            )
            .unwrap()
    };
    let original = history();
    let mut log = EventLog::open(f.log.path()).unwrap();
    let before = log.read_all().unwrap().len();
    assert!(f
        .store
        .revoke_project_memory_source(&f.goal.project_id, "missing-source", &mut log, Utc::now(),)
        .is_err());
    assert_eq!(log.read_all().unwrap().len(), before);
    assert!(f
        .store
        .revoke_project_memory_source("other-project", "event:one", &mut log, Utc::now(),)
        .is_err());
    assert_eq!(log.read_all().unwrap().len(), before);
    assert!(f
        .store
        .revoke_project_memory_source(
            &f.goal.project_id,
            "event:one",
            &mut log,
            "2000-01-01T00:00:00Z".parse().unwrap(),
        )
        .is_err());
    assert_eq!(log.read_all().unwrap().len(), before);

    let sequence = f
        .store
        .revoke_project_memory_source(&f.goal.project_id, "event:one", &mut log, Utc::now())
        .unwrap();
    let events = log.read_all().unwrap();
    let event = events
        .iter()
        .find(|event| event.sequence_no == Some(sequence))
        .unwrap();
    assert_eq!(event.event_type, "memory_source_revoked");
    assert_eq!(event.aggregate_type, "memory_source");
    assert_eq!(event.aggregate_id, "event:one");
    assert_eq!(
        event.project_id.as_deref(),
        Some(f.goal.project_id.as_str())
    );
    assert_eq!(event.causation_id.as_deref(), Some("event:one"));
    assert_eq!(
        event.payload,
        serde_json::json!({"source_event_id":"event:one"})
    );
    assert!(!serde_json::to_string(&events)
        .unwrap()
        .contains("private fixture claim"));
    let count = log.read_all().unwrap().len();
    assert!(matches!(
        f.store
            .revoke_project_memory_source(&f.goal.project_id, "event:one", &mut log, Utc::now(),),
        Err(MemoryPromotionError::Replay)
    ));
    assert_eq!(log.read_all().unwrap().len(), count);
    let reconstructed = history();
    assert_eq!(reconstructed.publication, original.publication);
    assert_eq!(reconstructed.candidate, original.candidate);
    assert!(f.retrieve("after", "v1", false).unwrap().is_none());
}

#[test]
fn host_source_revocation_replays_existing_verification_revocation_without_file_changes() {
    let mut f = PromotionFixture::promoted();
    f.activate().unwrap();
    revoke_verification(&f, &f.goal.project_id);
    let approvals = f.dir.path().join("approvals.jsonl");
    let memory = f.dir.path().join("memory.jsonl");
    let approvals_before = fs::read(&approvals).unwrap();
    let memory_before = fs::read(&memory).unwrap();
    let mut log = EventLog::open(f.log.path()).unwrap();
    let before = log.read_all().unwrap().len();
    let log_before = fs::read(f.log.path()).unwrap();
    assert!(matches!(
        f.store
            .revoke_project_memory_source(&f.goal.project_id, "event:one", &mut log, Utc::now(),),
        Err(MemoryPromotionError::Replay)
    ));
    assert_eq!(log.read_all().unwrap().len(), before);
    assert!(matches!(
        f.store.revoke_project_memory_source(
            &f.goal.project_id,
            "revoke-verification",
            &mut log,
            Utc::now(),
        ),
        Err(MemoryPromotionError::InvalidEvidence)
    ));
    assert_eq!(log.read_all().unwrap().len(), before);
    assert_eq!(fs::read(f.log.path()).unwrap(), log_before);
    assert_eq!(fs::read(&approvals).unwrap(), approvals_before);
    assert_eq!(fs::read(&memory).unwrap(), memory_before);
}

#[test]
fn foreign_verification_revocation_does_not_hide_the_same_source_id() {
    let mut f = PromotionFixture::new_with_validation(true);
    f.approve(ApprovalScope::Once);
    revoke_verification(&f, "other-project");
    f.log = EventLog::open(f.log.path()).unwrap();
    f.promote().unwrap();
    f.activate().unwrap();
    assert!(f.retrieve("query", "v1", false).unwrap().is_some());
}

#[test]
fn activation_writes_nothing_while_another_run_holds_the_log() {
    let mut f = PromotionFixture::promoted();
    {
        let mut other = EventLog::open(f.log.path()).unwrap();
        let _writer = other.try_run_writer().unwrap();
        let before = fs::read(f.log.path()).unwrap();
        assert!(f.activate().is_err());
        assert_eq!(fs::read(f.log.path()).unwrap(), before);
    }
    f.activate().unwrap();
}

#[test]
fn retrieval_rejects_regressed_or_unsealed_log_without_rewriting_it() {
    use std::io::Write;

    for truncate in [true, false] {
        let mut f = PromotionFixture::promoted();
        f.activate().unwrap();
        let path = f.log.path().to_path_buf();
        let prefix = fs::read(&path).unwrap();
        let mut log = EventLog::open(&path).unwrap();
        let _writer = log.try_run_writer().unwrap();
        let mut goal = GoalContract::new(
            "query-goal",
            &f.goal.project_id,
            "retrieve memory",
            vec![],
            vec![],
            vec![],
        );
        goal.allowed_tools.push("retrieve_project_memory".into());
        let mut controller = ReadOnlyLoopController::start(
            log,
            goal,
            "query-loop",
            "query-task",
            LoopBudget::new(2, 1, 0, 1, 0, 1, 1, 1),
        )
        .unwrap();
        let events = EventLog::read_existing(&path).unwrap();
        let start = events.last().unwrap();
        assert_eq!(start.event_type, "loop_started");
        if truncate {
            fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_len(prefix.len() as u64)
                .unwrap();
            assert_eq!(fs::read(&path).unwrap(), prefix);
        } else {
            let mut tail = EventEnvelope::new(
                "verification",
                "event:tail",
                "verification_completed",
                "tail",
                "tail",
                serde_json::json!({"status":"passed"}),
            )
            .unwrap();
            tail.project_id = Some(f.goal.project_id.clone());
            tail.sequence_no = Some(start.sequence_no.unwrap() + 1);
            let mut file = fs::File::options().append(true).open(&path).unwrap();
            file.write_all(&serde_json::to_vec(&tail).unwrap()).unwrap();
        }
        let corrupt = fs::read(&path).unwrap();
        let result = controller.retrieve_project_memory(
            &f.store,
            &f.goal,
            &f.dir.path().join("approvals.jsonl"),
            "promotion",
            &applicability(&f.goal.project_id, "v1"),
            "query-1",
        );
        assert!(result.is_err());
        assert_eq!(fs::read(&path).unwrap(), corrupt);
    }
}

#[test]
fn publication_rejects_candidate_file_without_final_newline_and_keeps_approval() {
    let mut f = PromotionFixture::new_with_validation(true);
    f.approve(ApprovalScope::Once);
    let approvals = fs::read(f.dir.path().join("approvals.jsonl")).unwrap();
    let path = f.dir.path().join("memory.jsonl");
    let mut candidate = fs::read(&path).unwrap();
    assert_eq!(candidate.last(), Some(&b'\n'));
    candidate.pop();
    fs::write(&path, &candidate).unwrap();

    assert!(f.promote().is_err());
    f.assert_unpublished(ApprovalStatus::Approved);
    assert_eq!(
        fs::read(f.dir.path().join("approvals.jsonl")).unwrap(),
        approvals
    );
    assert_eq!(fs::read(path).unwrap(), candidate);
}

#[test]
fn memory_effect_metric_spec_freeze_is_versioned_idempotent_and_rejects_conflicts() {
    let f = PromotionFixture::promoted();
    let mut controller = f.reader_controller("spec-loop", "spec-task", &[]);
    let spec = metric_spec(
        "verification-failures",
        1,
        MemoryMetricDirection::LowerIsBetter,
        1,
        "verification_completed",
        1,
        0,
        3600,
    );
    let sequence = controller.freeze_project_memory_metric_spec(&spec).unwrap();
    let events = EventLog::read_existing(f.log.path()).unwrap();
    let frozen = events
        .iter()
        .find(|event| event.sequence_no == Some(sequence))
        .unwrap();
    assert_eq!(frozen.event_type, "memory_effect_metric_spec_frozen");
    assert_eq!(frozen.aggregate_type, "loop_run");
    assert_eq!(frozen.aggregate_id, "spec-loop");
    assert_eq!(
        frozen.project_id.as_deref(),
        Some(f.goal.project_id.as_str())
    );
    assert_eq!(frozen.goal_id.as_deref(), Some("adopt-goal"));
    assert_eq!(frozen.task_run_id.as_deref(), Some("spec-task"));
    assert_eq!(frozen.loop_run_id.as_deref(), Some("spec-loop"));
    assert!(frozen.attempt_id.is_some());
    assert_eq!(frozen.payload["metric_spec_id"], "verification-failures");
    assert_eq!(frozen.payload["metric_spec_version"], 1);
    assert_eq!(frozen.payload["unit"], "count");
    assert_eq!(frozen.payload["direction"], "lower_is_better");
    assert_eq!(frozen.payload["threshold"], 1);
    assert_eq!(frozen.payload["window"]["anchor"], "latest_adoption");
    assert_eq!(frozen.payload["window"]["start_offset_seconds"], 0);
    assert_eq!(frozen.payload["window"]["end_offset_seconds"], 3600);
    assert_eq!(
        frozen.payload["outcome_event_type"],
        "verification_completed"
    );
    assert_eq!(frozen.payload["min_observations"], 1);
    let digest = frozen.payload["metric_spec_digest"].as_str().unwrap();
    assert!(digest.starts_with("sha256:"));
    assert_eq!(digest.len(), 71);
    assert!(!serde_json::to_string(&events)
        .unwrap()
        .contains("private fixture claim"));

    let count = events.len();
    let replay = controller.freeze_project_memory_metric_spec(&spec).unwrap();
    assert_eq!(replay, sequence);
    assert_eq!(EventLog::read_existing(f.log.path()).unwrap().len(), count);

    let changed = metric_spec(
        "verification-failures",
        1,
        MemoryMetricDirection::LowerIsBetter,
        2,
        "verification_completed",
        1,
        0,
        3600,
    );
    assert!(matches!(
        controller.freeze_project_memory_metric_spec(&changed),
        Err(LoopControllerError::ProjectMemoryEffectSpecUnsupported)
    ));
    assert_eq!(EventLog::read_existing(f.log.path()).unwrap().len(), count);

    let second = metric_spec(
        "verification-failures",
        2,
        MemoryMetricDirection::LowerIsBetter,
        1,
        "verification_completed",
        1,
        0,
        3600,
    );
    let second_sequence = controller
        .freeze_project_memory_metric_spec(&second)
        .unwrap();
    assert!(second_sequence > sequence);
    let second_events = EventLog::read_existing(f.log.path()).unwrap();
    let frozen_second = second_events
        .iter()
        .find(|event| event.sequence_no == Some(second_sequence))
        .unwrap();
    assert_ne!(
        frozen_second.payload["metric_spec_digest"],
        frozen.payload["metric_spec_digest"]
    );

    let mut other = f.reader_controller("spec-loop-2", "spec-task-2", &[]);
    assert!(matches!(
        other.freeze_project_memory_metric_spec(&spec),
        Err(LoopControllerError::ProjectMemoryEffectSpecUnsupported)
    ));
    assert!(!EventLog::read_existing(f.log.path())
        .unwrap()
        .iter()
        .any(|event| matches!(
            event.event_type.as_str(),
            "memory_adopted" | "memory_retrieval_used" | "memory_effect_evaluated"
        )));
}

#[test]
fn observed_memory_effect_preserves_favorable_neutral_and_harmful() {
    let specs = [
        metric_spec(
            "effect-class",
            1,
            MemoryMetricDirection::LowerIsBetter,
            2,
            "verification_completed",
            1,
            0,
            3600,
        ),
        metric_spec(
            "effect-class",
            2,
            MemoryMetricDirection::LowerIsBetter,
            1,
            "verification_completed",
            1,
            0,
            3600,
        ),
        metric_spec(
            "effect-class",
            3,
            MemoryMetricDirection::LowerIsBetter,
            0,
            "verification_completed",
            1,
            0,
            3600,
        ),
    ];
    let mut fixture = EffectFixture::new("effect-class-loop", "effect-class-task", &specs);
    let outcome = fixture.add_outcome("effect-outcome", "verification_completed", 60);
    let as_of = fixture.anchor + Duration::seconds(3601);
    let before = fixture.events();
    let retrieval_count = before
        .iter()
        .filter(|event| event.event_type.starts_with("memory_retrieval_"))
        .count();
    let adoption_count = before
        .iter()
        .filter(|event| event.event_type == "memory_adopted")
        .count();
    for (version, expected) in [(1, "favorable"), (2, "neutral"), (3, "harmful")] {
        let spec_ref = metric_spec_ref("effect-class", version);
        let sequence = fixture
            .evaluate(
                &format!("effect-class-{version}"),
                &["adoption-1"],
                &[outcome.as_str()],
                &spec_ref,
                None,
                as_of,
            )
            .unwrap();
        let events = fixture.events();
        let event = events
            .iter()
            .find(|event| event.sequence_no == Some(sequence))
            .unwrap();
        assert_eq!(event.event_type, "memory_effect_evaluated");
        assert_eq!(event.aggregate_type, "loop_run");
        assert_eq!(event.aggregate_id, "effect-class-loop");
        assert_eq!(
            event.project_id.as_deref(),
            Some(fixture.f.goal.project_id.as_str())
        );
        assert_eq!(event.goal_id.as_deref(), Some("adopt-goal"));
        assert_eq!(event.task_run_id.as_deref(), Some("effect-class-task"));
        assert_eq!(event.loop_run_id.as_deref(), Some("effect-class-loop"));
        assert_eq!(event.attempt_id.as_deref(), Some(fixture.attempt.as_str()));
        assert_eq!(
            event.payload["evaluation_id"],
            format!("effect-class-{version}")
        );
        assert_eq!(
            event.payload["adoption_ids"],
            serde_json::json!(["adoption-1"])
        );
        assert_eq!(
            event.payload["outcome_event_refs"],
            serde_json::json!(["effect-outcome"])
        );
        assert_eq!(event.payload["metric_spec_ref"], spec_ref);
        assert_eq!(event.payload["attribution_scope"], "single_adoption");
        assert_eq!(event.payload["status"], "observed");
        assert_eq!(event.payload["reason_code"], "observed");
        assert_eq!(event.payload["observed_value"], 1);
        assert_eq!(event.payload["classification"], expected);
        assert!(event.payload.get("baseline_ref").is_none());
        assert_eq!(event.occurred_at, as_of.to_rfc3339());
        assert!(!serde_json::to_string(&events)
            .unwrap()
            .contains("private fixture claim"));
    }
    let after = fixture.events();
    assert_eq!(
        after
            .iter()
            .filter(|event| event.event_type.starts_with("memory_retrieval_"))
            .count(),
        retrieval_count
    );
    assert_eq!(
        after
            .iter()
            .filter(|event| event.event_type == "memory_adopted")
            .count(),
        adoption_count
    );
}

#[test]
fn memory_effect_inconclusive_covers_open_window_incomplete_and_insufficient_evidence() {
    let specs = [
        metric_spec(
            "effect-open",
            1,
            MemoryMetricDirection::LowerIsBetter,
            1,
            "verification_completed",
            1,
            0,
            3600,
        ),
        metric_spec(
            "effect-incomplete",
            1,
            MemoryMetricDirection::LowerIsBetter,
            1,
            "verification_completed",
            1,
            0,
            3600,
        ),
        metric_spec(
            "effect-insufficient",
            1,
            MemoryMetricDirection::LowerIsBetter,
            1,
            "verification_completed",
            3,
            0,
            3600,
        ),
        metric_spec(
            "effect-zero",
            1,
            MemoryMetricDirection::LowerIsBetter,
            0,
            "verification_completed",
            0,
            0,
            30,
        ),
    ];
    let mut fixture = EffectFixture::new(
        "effect-inconclusive-loop",
        "effect-inconclusive-task",
        &specs,
    );
    let first = fixture.add_outcome("effect-outcome-1", "verification_completed", 60);
    let second = fixture.add_outcome("effect-outcome-2", "verification_completed", 120);
    let open_as_of = fixture.anchor + Duration::seconds(200);
    let closed_as_of = fixture.anchor + Duration::seconds(3601);
    let open_sequence = fixture
        .evaluate(
            "effect-open-eval",
            &["adoption-1"],
            &[first.as_str(), second.as_str()],
            &metric_spec_ref("effect-open", 1),
            None,
            open_as_of,
        )
        .unwrap();
    let events = fixture.events();
    let open_event = events
        .iter()
        .find(|event| event.sequence_no == Some(open_sequence))
        .unwrap();
    assert_eq!(open_event.payload["status"], "inconclusive");
    assert_eq!(open_event.payload["reason_code"], "window_not_closed");
    assert!(open_event.payload.get("observed_value").is_none());
    assert!(open_event.payload.get("classification").is_none());
    let count = fixture.events().len();
    assert!(matches!(
        fixture.evaluate(
            "effect-open-retry",
            &["adoption-1"],
            &[first.as_str(), second.as_str()],
            &metric_spec_ref("effect-open", 1),
            None,
            closed_as_of,
        ),
        Err(LoopControllerError::ProjectMemoryEffectUnavailable)
    ));
    assert_eq!(fixture.events().len(), count);

    let incomplete_sequence = fixture
        .evaluate(
            "effect-incomplete-eval",
            &["adoption-1"],
            &[first.as_str()],
            &metric_spec_ref("effect-incomplete", 1),
            None,
            closed_as_of,
        )
        .unwrap();
    let events = fixture.events();
    let incomplete_event = events
        .iter()
        .find(|event| event.sequence_no == Some(incomplete_sequence))
        .unwrap();
    assert_eq!(incomplete_event.payload["status"], "inconclusive");
    assert_eq!(
        incomplete_event.payload["reason_code"],
        "outcome_evidence_incomplete"
    );
    assert!(incomplete_event.payload.get("observed_value").is_none());
    assert!(incomplete_event.payload.get("classification").is_none());

    let insufficient_sequence = fixture
        .evaluate(
            "effect-insufficient-eval",
            &["adoption-1"],
            &[first.as_str(), second.as_str()],
            &metric_spec_ref("effect-insufficient", 1),
            None,
            closed_as_of,
        )
        .unwrap();
    let events = fixture.events();
    let insufficient_event = events
        .iter()
        .find(|event| event.sequence_no == Some(insufficient_sequence))
        .unwrap();
    assert_eq!(insufficient_event.payload["status"], "inconclusive");
    assert_eq!(
        insufficient_event.payload["reason_code"],
        "insufficient_observations"
    );
    assert_eq!(insufficient_event.payload["observed_value"], 2);
    assert!(insufficient_event.payload.get("classification").is_none());

    let zero_sequence = fixture
        .evaluate(
            "effect-zero-eval",
            &["adoption-1"],
            &[],
            &metric_spec_ref("effect-zero", 1),
            None,
            fixture.anchor + Duration::seconds(31),
        )
        .unwrap();
    let events = fixture.events();
    let zero_event = events
        .iter()
        .find(|event| event.sequence_no == Some(zero_sequence))
        .unwrap();
    assert_eq!(zero_event.payload["status"], "observed");
    assert_eq!(zero_event.payload["reason_code"], "observed");
    assert_eq!(zero_event.payload["observed_value"], 0);
    assert_eq!(zero_event.payload["classification"], "neutral");
    assert_eq!(
        zero_event.payload["outcome_event_refs"],
        serde_json::json!([])
    );
}

#[test]
fn memory_effect_enforces_window_boundaries_and_run_identity() {
    let specs = [metric_spec(
        "effect-boundary",
        1,
        MemoryMetricDirection::LowerIsBetter,
        2,
        "verification_completed",
        1,
        100,
        200,
    )];
    let mut fixture = EffectFixture::new("effect-boundary-loop", "effect-boundary-task", &specs);
    let start = fixture.add_outcome("effect-start", "verification_completed", 100);
    let end = fixture.add_outcome("effect-end", "verification_completed", 200);
    let before = fixture.add_outcome("effect-before", "verification_completed", 99);
    let after = fixture.add_outcome("effect-after", "verification_completed", 201);
    fixture.f.append_scoped_event(
        "other-effect-loop",
        "effect-boundary-task",
        &fixture.attempt,
        "effect-other-run",
        "verification_completed",
        serde_json::json!({"status":"passed"}),
        fixture.anchor + Duration::seconds(150),
    );
    let spec_ref = metric_spec_ref("effect-boundary", 1);
    let as_of = fixture.anchor + Duration::seconds(200);
    let sequence = fixture
        .evaluate(
            "effect-boundary-eval",
            &["adoption-1"],
            &[start.as_str(), end.as_str()],
            &spec_ref,
            None,
            as_of,
        )
        .unwrap();
    let events = fixture.events();
    let event = events
        .iter()
        .find(|event| event.sequence_no == Some(sequence))
        .unwrap();
    assert_eq!(event.payload["status"], "observed");
    assert_eq!(event.payload["observed_value"], 2);
    let count = events.len();
    for (evaluation_id, outcome_ref) in [
        ("effect-before-eval", before.as_str()),
        ("effect-after-eval", after.as_str()),
        ("effect-other-run-eval", "effect-other-run"),
        ("effect-consumer-eval", "consumer-1"),
    ] {
        assert!(
            matches!(
                fixture.evaluate(
                    evaluation_id,
                    &["adoption-1"],
                    &[outcome_ref],
                    &spec_ref,
                    None,
                    as_of,
                ),
                Err(LoopControllerError::ProjectMemoryEffectUnavailable)
            ),
            "{evaluation_id}"
        );
    }
    assert_eq!(fixture.events().len(), count);
}

#[test]
fn memory_effect_rejects_baseline_and_idempotency_conflicts() {
    let specs = [
        metric_spec(
            "effect-idem",
            1,
            MemoryMetricDirection::LowerIsBetter,
            1,
            "verification_completed",
            1,
            0,
            3600,
        ),
        metric_spec(
            "effect-idem",
            2,
            MemoryMetricDirection::LowerIsBetter,
            1,
            "verification_completed",
            1,
            0,
            3600,
        ),
    ];
    let mut fixture = EffectFixture::new("effect-idem-loop", "effect-idem-task", &specs);
    let outcome = fixture.add_outcome("effect-idem-outcome", "verification_completed", 60);
    let spec_ref = metric_spec_ref("effect-idem", 1);
    let as_of = fixture.anchor + Duration::seconds(3601);
    let sequence = fixture
        .evaluate(
            "effect-idem-1",
            &["adoption-1"],
            &[outcome.as_str()],
            &spec_ref,
            None,
            as_of,
        )
        .unwrap();
    let count = fixture.events().len();
    assert!(matches!(
        fixture.evaluate(
            "effect-baseline",
            &["adoption-1"],
            &[outcome.as_str()],
            &spec_ref,
            Some("baseline-1"),
            as_of,
        ),
        Err(LoopControllerError::ProjectMemoryEffectComparisonUnsupported)
    ));
    assert_eq!(fixture.events().len(), count);

    let replay = fixture
        .evaluate(
            "effect-idem-1",
            &["adoption-1"],
            &[outcome.as_str()],
            &spec_ref,
            None,
            as_of,
        )
        .unwrap();
    assert_eq!(replay, sequence);
    assert_eq!(fixture.events().len(), count);

    assert!(matches!(
        fixture.evaluate(
            "effect-idem-2",
            &["adoption-1"],
            &[outcome.as_str()],
            &spec_ref,
            None,
            as_of,
        ),
        Err(LoopControllerError::ProjectMemoryEffectUnavailable)
    ));
    assert!(matches!(
        fixture.evaluate(
            "effect-idem-1",
            &["adoption-1"],
            &[outcome.as_str()],
            &metric_spec_ref("effect-idem", 2),
            None,
            as_of,
        ),
        Err(LoopControllerError::ProjectMemoryEffectUnavailable)
    ));
    assert!(matches!(
        fixture.evaluate(
            "effect-idem-3",
            &["adoption-1"],
            &[outcome.as_str()],
            &spec_ref,
            None,
            fixture.anchor + Duration::seconds(100),
        ),
        Err(LoopControllerError::ProjectMemoryEffectUnavailable)
    ));
    assert_eq!(fixture.events().len(), count);

    fixture.f.append_scoped_event(
        "effect-idem-foreign-loop",
        "effect-idem-task",
        &fixture.attempt,
        "effect-foreign",
        "memory_effect_evaluated",
        serde_json::json!({"evaluation_id":"effect-foreign"}),
        Utc::now(),
    );
    let foreign_count = fixture.events().len();
    assert!(matches!(
        fixture.evaluate(
            "effect-foreign",
            &["adoption-1"],
            &[outcome.as_str()],
            &metric_spec_ref("effect-idem", 2),
            None,
            as_of,
        ),
        Err(LoopControllerError::ProjectMemoryEffectUnavailable)
    ));
    assert_eq!(fixture.events().len(), foreign_count);
}

#[test]
fn memory_effect_group_attribution_has_no_memory_or_retrieval_side_effects() {
    let specs = [metric_spec(
        "effect-group",
        1,
        MemoryMetricDirection::LowerIsBetter,
        1,
        "verification_completed",
        1,
        0,
        3600,
    )];
    let mut fixture = EffectFixture::new("effect-group-loop", "effect-group-task", &specs);
    fixture.add_adoption("adoption-2", "consumer-2");
    let outcome = fixture.add_outcome("effect-group-outcome", "verification_completed", 60);
    let spec_ref = metric_spec_ref("effect-group", 1);
    let events_before = fixture.events();
    let retrieval_count = events_before
        .iter()
        .filter(|event| event.event_type.starts_with("memory_retrieval_"))
        .count();
    let adoption_count = events_before
        .iter()
        .filter(|event| event.event_type == "memory_adopted")
        .count();
    let policy_count = events_before
        .iter()
        .filter(|event| event.event_type == "policy_decision")
        .count();
    let memory_bytes = fs::read(fixture.f.dir.path().join("memory.jsonl")).unwrap();
    let sequence = fixture
        .evaluate(
            "effect-group-eval",
            &["adoption-2", "adoption-1"],
            &[outcome.as_str()],
            &spec_ref,
            None,
            fixture.anchor + Duration::seconds(3601),
        )
        .unwrap();
    let events = fixture.events();
    let event = events
        .iter()
        .find(|event| event.sequence_no == Some(sequence))
        .unwrap();
    assert_eq!(event.payload["status"], "observed");
    assert_eq!(event.payload["attribution_scope"], "adoption_group");
    assert_eq!(
        event.payload["adoption_ids"],
        serde_json::json!(["adoption-1", "adoption-2"])
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type.starts_with("memory_retrieval_"))
            .count(),
        retrieval_count
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type == "memory_adopted")
            .count(),
        adoption_count
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| event.event_type == "policy_decision")
            .count(),
        policy_count
    );
    assert_eq!(
        fs::read(fixture.f.dir.path().join("memory.jsonl")).unwrap(),
        memory_bytes
    );
}

#[test]
fn local_recipe_memory_effect_uses_real_producer_and_replays() {
    let specs = [metric_spec(
        "local-effect",
        1,
        MemoryMetricDirection::LowerIsBetter,
        1,
        "verification_completed",
        1,
        0,
        3600,
    )];
    let mut fixture =
        EffectFixture::new_local_recipe("local-effect-loop", "local-effect-task", &specs);
    let events = fixture.events();
    assert!(events.iter().any(|event| {
        event.event_type == "memory_adopted" && event.payload["consumer_kind"] == "local_recipe"
    }));
    let memory_bytes = fs::read(fixture.f.dir.path().join("memory.jsonl")).unwrap();
    let outcome = fixture.add_outcome("local-effect-outcome", "verification_completed", 60);
    let spec_ref = metric_spec_ref("local-effect", 1);
    let as_of = fixture.anchor + Duration::seconds(3601);
    let sequence = fixture
        .evaluate(
            "local-effect-eval",
            &["adoption-1"],
            &[outcome.as_str()],
            &spec_ref,
            None,
            as_of,
        )
        .unwrap();
    let events = fixture.events();
    let event = events
        .iter()
        .find(|event| event.sequence_no == Some(sequence))
        .unwrap();
    assert_eq!(event.event_type, "memory_effect_evaluated");
    assert_eq!(event.payload["status"], "observed");
    assert_eq!(event.payload["observed_value"], 1);
    assert_eq!(event.payload["attribution_scope"], "single_adoption");
    assert!(event.payload.get("baseline_ref").is_none());
    assert_eq!(
        fs::read(fixture.f.dir.path().join("memory.jsonl")).unwrap(),
        memory_bytes
    );

    let count = events.len();
    let replay = fixture
        .evaluate(
            "local-effect-eval",
            &["adoption-1"],
            &[outcome.as_str()],
            &spec_ref,
            None,
            as_of,
        )
        .unwrap();
    assert_eq!(replay, sequence);
    assert_eq!(fixture.events().len(), count);

    assert!(matches!(
        fixture.evaluate(
            "local-effect-baseline",
            &["adoption-1"],
            &[outcome.as_str()],
            &spec_ref,
            Some("baseline-1"),
            as_of,
        ),
        Err(LoopControllerError::ProjectMemoryEffectComparisonUnsupported)
    ));
    assert_eq!(fixture.events().len(), count);
}

#[test]
fn local_recipe_memory_effect_supports_mixed_adoption_group() {
    let specs = [metric_spec(
        "local-mixed-effect",
        1,
        MemoryMetricDirection::LowerIsBetter,
        1,
        "verification_completed",
        1,
        0,
        3600,
    )];
    let mut fixture = EffectFixture::new_local_recipe(
        "local-mixed-effect-loop",
        "local-mixed-effect-task",
        &specs,
    );
    fixture.add_adoption("adoption-2", "consumer-2");
    let outcome = fixture.add_outcome("local-mixed-outcome", "verification_completed", 60);
    let spec_ref = metric_spec_ref("local-mixed-effect", 1);
    let sequence = fixture
        .evaluate(
            "local-mixed-effect-eval",
            &["adoption-1", "adoption-2"],
            &[outcome.as_str()],
            &spec_ref,
            None,
            fixture.anchor + Duration::seconds(3601),
        )
        .unwrap();
    let events = fixture.events();
    let event = events
        .iter()
        .find(|event| event.sequence_no == Some(sequence))
        .unwrap();
    assert_eq!(event.payload["status"], "observed");
    assert_eq!(event.payload["observed_value"], 1);
    assert_eq!(event.payload["attribution_scope"], "adoption_group");
    assert_eq!(
        event.payload["adoption_ids"],
        serde_json::json!(["adoption-1", "adoption-2"])
    );
    let adoption_kinds: Vec<_> = events
        .iter()
        .filter(|event| event.event_type == "memory_adopted")
        .map(|event| event.payload["consumer_kind"].as_str().unwrap().to_owned())
        .collect();
    assert!(adoption_kinds.contains(&"model_input".to_owned()));
    assert!(adoption_kinds.contains(&"local_recipe".to_owned()));
}

#[test]
fn local_recipe_memory_effect_rejects_tampered_or_missing_provenance() {
    let specs = [metric_spec(
        "local-forged-effect",
        1,
        MemoryMetricDirection::LowerIsBetter,
        1,
        "verification_completed",
        1,
        0,
        3600,
    )];
    let mut fixture = EffectFixture::new_local_recipe(
        "local-forged-effect-loop",
        "local-forged-effect-task",
        &specs,
    );
    let spec_ref = metric_spec_ref("local-forged-effect", 1);
    let as_of = fixture.anchor + Duration::seconds(3601);
    let check_rejected = |fixture: &mut EffectFixture, adoption_id: &str| {
        let before = fixture.events().len();
        assert!(matches!(
            fixture.evaluate(adoption_id, &[adoption_id], &[], &spec_ref, None, as_of),
            Err(LoopControllerError::ProjectMemoryEffectUnavailable)
        ));
        assert_eq!(fixture.events().len(), before);
        assert!(!fixture
            .events()
            .iter()
            .any(|event| event.event_type == "memory_effect_evaluated"));
    };

    fixture.f.append_scoped_event(
        &fixture.loop_id,
        &fixture.task_id,
        &fixture.attempt,
        "forged-no-request-consumer",
        "tool_call_completed",
        serde_json::json!({
            "step_id": "forged-no-request-step",
            "tool_call_id": "forged-no-request-call",
            "tool_id": "read_file",
            "recipe_ref": "read-file-readonly",
            "executed": true,
            "output_redacted": true,
        }),
        Utc::now(),
    );
    fixture.append_local_recipe_adoption_event(
        "forged-adoption-no-request",
        "forged-no-request-consumer",
    );
    check_rejected(&mut fixture, "forged-adoption-no-request");

    let call = fixture.f.append_local_recipe(
        &fixture.loop_id,
        &fixture.task_id,
        &fixture.attempt,
        "forged-wrong-recipe-step",
        "read_file",
        "git-status-readonly",
        "forged-wrong-recipe-call",
    );
    fixture.append_local_recipe_adoption_event(
        "forged-adoption-wrong-recipe",
        &call.completion_event_id,
    );
    check_rejected(&mut fixture, "forged-adoption-wrong-recipe");

    let step = "forged-mismatch-id-step";
    fixture.f.append_policy_decision(
        &fixture.loop_id,
        &fixture.task_id,
        step,
        "read_file",
        "forged-mismatch-id:policy",
        "allow",
    );
    let (_, call_id) = fixture.f.append_tool_request(
        &fixture.loop_id,
        &fixture.task_id,
        &fixture.attempt,
        step,
        "read_file",
        "read-file-readonly",
        "forged-mismatch-id:requested",
    );
    fixture.f.append_tool_completion(
        &fixture.loop_id,
        &fixture.task_id,
        &fixture.attempt,
        step,
        "read_file",
        "read-file-readonly",
        "forged-mismatch-tool-call-id",
        "forged-mismatch-id:completed",
        true,
        true,
    );
    fixture.f.append_tool_call_record(
        &fixture.loop_id,
        &fixture.task_id,
        step,
        "read_file",
        &call_id,
        "completed",
    );
    fixture.append_local_recipe_adoption_event(
        "forged-adoption-mismatch-id",
        "forged-mismatch-id:completed",
    );
    check_rejected(&mut fixture, "forged-adoption-mismatch-id");

    let call = fixture.f.append_local_recipe(
        &fixture.loop_id,
        &fixture.task_id,
        "other-attempt",
        "forged-wrong-scope-step",
        "read_file",
        "read-file-readonly",
        "forged-wrong-scope-call",
    );
    fixture.append_local_recipe_adoption_event(
        "forged-adoption-wrong-scope",
        &call.completion_event_id,
    );
    check_rejected(&mut fixture, "forged-adoption-wrong-scope");

    let step = "forged-wrong-policy-step";
    fixture.f.append_policy_decision(
        &fixture.loop_id,
        &fixture.task_id,
        step,
        "read_file",
        "forged-wrong-policy:policy",
        "block",
    );
    let (_, call_id) = fixture.f.append_tool_request(
        &fixture.loop_id,
        &fixture.task_id,
        &fixture.attempt,
        step,
        "read_file",
        "read-file-readonly",
        "forged-wrong-policy:requested",
    );
    fixture.f.append_tool_completion(
        &fixture.loop_id,
        &fixture.task_id,
        &fixture.attempt,
        step,
        "read_file",
        "read-file-readonly",
        &call_id,
        "forged-wrong-policy:completed",
        true,
        true,
    );
    fixture.f.append_tool_call_record(
        &fixture.loop_id,
        &fixture.task_id,
        step,
        "read_file",
        &call_id,
        "completed",
    );
    fixture.append_local_recipe_adoption_event(
        "forged-adoption-wrong-policy",
        "forged-wrong-policy:completed",
    );
    check_rejected(&mut fixture, "forged-adoption-wrong-policy");

    let call = fixture.f.append_local_recipe(
        &fixture.loop_id,
        &fixture.task_id,
        &fixture.attempt,
        "step-mismatch-call-step",
        "git_status",
        "git-status-readonly",
        "step-mismatch-call",
    );
    fixture.append_local_recipe_adoption_event_with(
        "forged-step-mismatch",
        &call.completion_event_id,
        Some("wrong-adoption-step"),
        None,
    );
    check_rejected(&mut fixture, "forged-step-mismatch");

    let call = fixture.f.append_local_recipe(
        &fixture.loop_id,
        &fixture.task_id,
        &fixture.attempt,
        "missing-policy-consumer-step",
        "git_status",
        "git-status-readonly",
        "missing-policy-call",
    );
    fixture.append_local_recipe_adoption_event_with(
        "forged-missing-adoption-policy",
        &call.completion_event_id,
        Some("missing-policy-consumer-step"),
        Some("missing-adoption-policy-event"),
    );
    check_rejected(&mut fixture, "forged-missing-adoption-policy");

    let call = fixture.f.append_local_recipe(
        &fixture.loop_id,
        &fixture.task_id,
        &fixture.attempt,
        "denied-policy-consumer-step",
        "git_status",
        "git-status-readonly",
        "denied-policy-call",
    );
    fixture.f.append_policy_decision(
        &fixture.loop_id,
        &fixture.task_id,
        "forged-denied-adoption-policy",
        PROJECT_MEMORY_ADOPTION_TOOL,
        "forged-denied-adoption-policy:decision",
        "block",
    );
    fixture.append_local_recipe_adoption_event_with(
        "forged-denied-adoption-policy",
        &call.completion_event_id,
        Some("denied-policy-consumer-step"),
        Some("forged-denied-adoption-policy:decision"),
    );
    check_rejected(&mut fixture, "forged-denied-adoption-policy");

    let adoption_ids = ["adoption-1"];
    let outcome_refs: [&str; 0] = [];
    let mut not_allowed = fixture.f.reader_controller_with_policy(
        &fixture.loop_id,
        &fixture.task_id,
        &[PROJECT_MEMORY_RETRIEVAL_TOOL, PROJECT_MEMORY_ADOPTION_TOOL],
        &[],
        true,
    );
    let before = fixture.events().len();
    let not_allowed_eval = ProjectMemoryEffectEvaluation {
        evaluation_id: "goal-not-allowed-eval",
        adoption_ids: &adoption_ids,
        outcome_event_refs: &outcome_refs,
        metric_spec_ref: &spec_ref,
        baseline_ref: None,
        as_of,
    };
    assert!(matches!(
        not_allowed.record_project_memory_effect(&not_allowed_eval),
        Err(LoopControllerError::ProjectMemoryEffectUnavailable)
    ));
    assert_eq!(fixture.events().len(), before);
    let mut forbidden = fixture.f.reader_controller_with_policy(
        &fixture.loop_id,
        &fixture.task_id,
        &[
            PROJECT_MEMORY_RETRIEVAL_TOOL,
            PROJECT_MEMORY_ADOPTION_TOOL,
            "git_status",
        ],
        &["git_status"],
        true,
    );
    let before = fixture.events().len();
    let forbidden_eval = ProjectMemoryEffectEvaluation {
        evaluation_id: "goal-forbidden-eval",
        adoption_ids: &adoption_ids,
        outcome_event_refs: &outcome_refs,
        metric_spec_ref: &spec_ref,
        baseline_ref: None,
        as_of,
    };
    assert!(matches!(
        forbidden.record_project_memory_effect(&forbidden_eval),
        Err(LoopControllerError::ProjectMemoryEffectUnavailable)
    ));
    assert_eq!(fixture.events().len(), before);
    assert!(!fixture
        .events()
        .iter()
        .any(|event| event.event_type == "memory_effect_evaluated"));

    fs::remove_file(fixture.f.dir.path().join("tool-calls.jsonl")).unwrap();
    let before = fixture.events().len();
    assert!(matches!(
        fixture.evaluate(
            "local-effect-missing-record",
            &["adoption-1"],
            &[],
            &spec_ref,
            None,
            as_of,
        ),
        Err(LoopControllerError::ProjectMemoryEffectUnavailable)
    ));
    assert_eq!(fixture.events().len(), before);
    assert!(!fixture
        .events()
        .iter()
        .any(|event| event.event_type == "memory_effect_evaluated"));

    {
        let mut f = PromotionFixture::promoted();
        f.activate().unwrap();
        let path = f.dir.path().join("approvals.jsonl");
        let environment = applicability(&f.goal.project_id, "v1");
        let mut controller = f.reader_controller_with_policy(
            "local-no-store-effect-loop",
            "local-no-store-effect-task",
            &[
                PROJECT_MEMORY_RETRIEVAL_TOOL,
                PROJECT_MEMORY_ADOPTION_TOOL,
                "read_file",
            ],
            &[],
            false,
        );
        let attempt = controller.current_attempt_id().unwrap().to_owned();
        let spec = metric_spec(
            "local-no-store-effect",
            1,
            MemoryMetricDirection::LowerIsBetter,
            1,
            "verification_completed",
            1,
            0,
            3600,
        );
        controller.freeze_project_memory_metric_spec(&spec).unwrap();
        let hit = controller
            .retrieve_project_memory(
                &f.store,
                &f.goal,
                &path,
                "promotion",
                &environment,
                "retrieval-1",
            )
            .unwrap()
            .unwrap();
        let call = f.append_local_recipe(
            "local-no-store-effect-loop",
            "local-no-store-effect-task",
            &attempt,
            "local-no-store-effect-step",
            "read_file",
            "read-file-readonly",
            "local-no-store-effect-call",
        );
        f.append_policy_decision(
            "local-no-store-effect-loop",
            "local-no-store-effect-task",
            "adoption-1",
            PROJECT_MEMORY_ADOPTION_TOOL,
            "local-no-store-effect-policy",
            "allow",
        );
        let now = Utc::now();
        f.append_scoped_event(
            "local-no-store-effect-loop",
            "local-no-store-effect-task",
            &attempt,
            "adoption-1",
            "memory_adopted",
            serde_json::json!({
                "adoption_id": "adoption-1",
                "retrieval_id": "retrieval-1",
                "memory_id": hit.memory_id,
                "object_version": hit.object_version,
                "content_digest": hit.content_digest,
                "policy_decision_ref": "local-no-store-effect-policy",
                "consumer_event_ref": call.completion_event_id,
                "consumer_kind": "local_recipe",
            }),
            now,
        );
        f.append_scoped_event(
            "local-no-store-effect-loop",
            "local-no-store-effect-task",
            &attempt,
            "local-no-store-effect-outcome",
            "verification_completed",
            serde_json::json!({"status":"passed"}),
            now + Duration::seconds(60),
        );
        let adoption_ids = ["adoption-1"];
        let outcome_refs = ["local-no-store-effect-outcome"];
        let evaluation = ProjectMemoryEffectEvaluation {
            evaluation_id: "local-no-store-effect-eval",
            adoption_ids: &adoption_ids,
            outcome_event_refs: &outcome_refs,
            metric_spec_ref: "local-no-store-effect@v1",
            baseline_ref: None,
            as_of: now + Duration::seconds(3601),
        };
        assert!(matches!(
            controller.record_project_memory_effect(&evaluation),
            Err(LoopControllerError::ProjectMemoryEffectUnavailable)
        ));
        assert!(!EventLog::read_existing(f.log.path())
            .unwrap()
            .iter()
            .any(|event| event.event_type == "memory_effect_evaluated"));
    }
}

#[test]
fn local_recipe_memory_effect_rejects_duplicate_adoption_idempotency_key() {
    let specs = [metric_spec(
        "local-duplicate-key-effect",
        1,
        MemoryMetricDirection::LowerIsBetter,
        1,
        "verification_completed",
        1,
        0,
        3600,
    )];
    let mut fixture = EffectFixture::new_local_recipe(
        "local-duplicate-key-effect-loop",
        "local-duplicate-key-effect-task",
        &specs,
    );
    let consumer_event_ref = fixture
        .events()
        .iter()
        .find(|event| {
            event.event_type == "memory_adopted" && event.payload["adoption_id"] == "adoption-1"
        })
        .unwrap()
        .payload["consumer_event_ref"]
        .as_str()
        .unwrap()
        .to_owned();
    fixture
        .append_local_recipe_adoption_event("forged-duplicate-key-adoption", &consumer_event_ref);
    let spec_ref = metric_spec_ref("local-duplicate-key-effect", 1);
    let as_of = fixture.anchor + Duration::seconds(3601);
    for (evaluation_id, adoption_ids) in [
        ("duplicate-key-eval-one", vec!["adoption-1"]),
        (
            "duplicate-key-eval-two",
            vec!["forged-duplicate-key-adoption"],
        ),
        (
            "duplicate-key-eval-both",
            vec!["adoption-1", "forged-duplicate-key-adoption"],
        ),
    ] {
        let before = fixture.events().len();
        let evaluation = ProjectMemoryEffectEvaluation {
            evaluation_id,
            adoption_ids: adoption_ids.as_slice(),
            outcome_event_refs: &[],
            metric_spec_ref: &spec_ref,
            baseline_ref: None,
            as_of,
        };
        assert!(matches!(
            fixture.controller.record_project_memory_effect(&evaluation),
            Err(LoopControllerError::ProjectMemoryEffectUnavailable)
        ));
        assert_eq!(fixture.events().len(), before);
        assert!(!fixture
            .events()
            .iter()
            .any(|event| event.event_type == "memory_effect_evaluated"));
    }
}

#[test]
fn memory_effect_requires_spec_before_adoption_and_valid_evidence() {
    let mut f = PromotionFixture::promoted();
    f.activate().unwrap();
    let path = f.dir.path().join("approvals.jsonl");
    let environment = applicability(&f.goal.project_id, "v1");
    let mut controller = f.reader_controller(
        "late-spec-loop",
        "late-spec-task",
        &[PROJECT_MEMORY_RETRIEVAL_TOOL, PROJECT_MEMORY_ADOPTION_TOOL],
    );
    let attempt = controller.current_attempt_id().unwrap().to_owned();
    controller
        .retrieve_project_memory(
            &f.store,
            &f.goal,
            &path,
            "promotion",
            &environment,
            "retrieval-late",
        )
        .unwrap()
        .unwrap();
    f.append_model_request(
        "late-spec-loop",
        "late-spec-task",
        &attempt,
        "consumer-late",
    );
    let adoption = ProjectMemoryAdoption {
        adoption_id: "adoption-late",
        retrieval_id: "retrieval-late",
        consumer_event_ref: "consumer-late",
        consumer_kind: MemoryConsumerKind::ModelInput,
    };
    controller
        .record_project_memory_adoption(&f.store, &f.goal, &path, &environment, &adoption)
        .unwrap();
    let spec = metric_spec(
        "late-spec",
        1,
        MemoryMetricDirection::LowerIsBetter,
        1,
        "verification_completed",
        1,
        0,
        3600,
    );
    controller.freeze_project_memory_metric_spec(&spec).unwrap();
    let events = EventLog::read_existing(f.log.path()).unwrap();
    let anchor = events
        .iter()
        .find(|event| {
            event.event_type == "memory_adopted" && event.payload["adoption_id"] == "adoption-late"
        })
        .unwrap()
        .occurred_at
        .parse::<DateTime<Utc>>()
        .unwrap();
    f.append_scoped_event(
        "late-spec-loop",
        "late-spec-task",
        &attempt,
        "late-outcome",
        "verification_completed",
        serde_json::json!({"status":"passed"}),
        anchor + Duration::seconds(60),
    );
    let adoption_ids = ["adoption-late"];
    let outcome_refs = ["late-outcome"];
    let evaluation = ProjectMemoryEffectEvaluation {
        evaluation_id: "late-eval",
        adoption_ids: &adoption_ids,
        outcome_event_refs: &outcome_refs,
        metric_spec_ref: "late-spec@v1",
        baseline_ref: None,
        as_of: anchor + Duration::seconds(3601),
    };
    assert!(matches!(
        controller.record_project_memory_effect(&evaluation),
        Err(LoopControllerError::ProjectMemoryEffectUnavailable)
    ));
    assert!(!EventLog::read_existing(f.log.path())
        .unwrap()
        .iter()
        .any(|event| event.event_type == "memory_effect_evaluated"));

    let specs = [metric_spec(
        "effect-missing",
        1,
        MemoryMetricDirection::LowerIsBetter,
        1,
        "verification_completed",
        1,
        0,
        3600,
    )];
    let mut fixture = EffectFixture::new("missing-effect-loop", "missing-effect-task", &specs);
    let outcome = fixture.add_outcome("missing-effect-outcome", "verification_completed", 60);
    let as_of = fixture.anchor + Duration::seconds(3601);
    assert!(matches!(
        fixture.evaluate(
            "missing-spec-eval",
            &["adoption-1"],
            &[outcome.as_str()],
            "absent-spec@v1",
            None,
            as_of,
        ),
        Err(LoopControllerError::ProjectMemoryEffectUnavailable)
    ));
    assert!(matches!(
        fixture.evaluate(
            "missing-outcome-eval",
            &["adoption-1"],
            &["absent-outcome"],
            &metric_spec_ref("effect-missing", 1),
            None,
            as_of,
        ),
        Err(LoopControllerError::ProjectMemoryEffectUnavailable)
    ));
    assert!(matches!(
        fixture.evaluate(
            "missing-adoption-eval",
            &["absent-adoption"],
            &[outcome.as_str()],
            &metric_spec_ref("effect-missing", 1),
            None,
            as_of,
        ),
        Err(LoopControllerError::ProjectMemoryEffectUnavailable)
    ));
    assert!(!fixture
        .events()
        .iter()
        .any(|event| event.event_type == "memory_effect_evaluated"));
}

#[test]
fn memory_effect_rejects_a_tampered_metric_spec_digest() {
    let mut f = PromotionFixture::promoted();
    f.activate().unwrap();
    let path = f.dir.path().join("approvals.jsonl");
    let environment = applicability(&f.goal.project_id, "v1");
    let mut controller = f.reader_controller(
        "tampered-spec-loop",
        "tampered-spec-task",
        &[PROJECT_MEMORY_RETRIEVAL_TOOL, PROJECT_MEMORY_ADOPTION_TOOL],
    );
    let attempt = controller.current_attempt_id().unwrap().to_owned();
    f.append_scoped_event(
        "tampered-spec-loop",
        "tampered-spec-task",
        &attempt,
        "tampered-spec-event",
        "memory_effect_metric_spec_frozen",
        serde_json::json!({
            "metric_spec_id": "tampered-spec",
            "metric_spec_version": 1,
            "metric_spec_digest": format!("sha256:{}", "0".repeat(64)),
            "unit": "count",
            "direction": "lower_is_better",
            "threshold": 1,
            "window": {
                "anchor": "latest_adoption",
                "start_offset_seconds": 0,
                "end_offset_seconds": 3600,
            },
            "outcome_event_type": "verification_completed",
            "min_observations": 1,
        }),
        Utc::now(),
    );
    controller
        .retrieve_project_memory(
            &f.store,
            &f.goal,
            &path,
            "promotion",
            &environment,
            "retrieval-tampered",
        )
        .unwrap()
        .unwrap();
    f.append_model_request(
        "tampered-spec-loop",
        "tampered-spec-task",
        &attempt,
        "consumer-tampered",
    );
    let adoption = ProjectMemoryAdoption {
        adoption_id: "adoption-tampered",
        retrieval_id: "retrieval-tampered",
        consumer_event_ref: "consumer-tampered",
        consumer_kind: MemoryConsumerKind::ModelInput,
    };
    controller
        .record_project_memory_adoption(&f.store, &f.goal, &path, &environment, &adoption)
        .unwrap();
    let events = EventLog::read_existing(f.log.path()).unwrap();
    let anchor = events
        .iter()
        .find(|event| {
            event.event_type == "memory_adopted"
                && event.payload["adoption_id"] == "adoption-tampered"
        })
        .unwrap()
        .occurred_at
        .parse::<DateTime<Utc>>()
        .unwrap();
    f.append_scoped_event(
        "tampered-spec-loop",
        "tampered-spec-task",
        &attempt,
        "tampered-outcome",
        "verification_completed",
        serde_json::json!({"status":"passed"}),
        anchor + Duration::seconds(60),
    );
    let adoption_ids = ["adoption-tampered"];
    let outcome_refs = ["tampered-outcome"];
    let evaluation = ProjectMemoryEffectEvaluation {
        evaluation_id: "tampered-eval",
        adoption_ids: &adoption_ids,
        outcome_event_refs: &outcome_refs,
        metric_spec_ref: "tampered-spec@v1",
        baseline_ref: None,
        as_of: anchor + Duration::seconds(3601),
    };
    assert!(matches!(
        controller.record_project_memory_effect(&evaluation),
        Err(LoopControllerError::ProjectMemoryEffectUnavailable)
    ));
    assert!(!EventLog::read_existing(f.log.path())
        .unwrap()
        .iter()
        .any(|event| event.event_type == "memory_effect_evaluated"));
}
fn rewrite_log(path: &std::path::Path, mut rows: Vec<serde_json::Value>) {
    for (index, row) in rows.iter_mut().enumerate() {
        row["sequence_no"] = serde_json::json!(index + 1);
    }
    let mut encoded = String::new();
    for row in rows {
        encoded.push_str(&row.to_string());
        encoded.push('\n');
    }
    fs::write(path, encoded).unwrap();
}

fn move_event_before(rows: &mut Vec<serde_json::Value>, event_id: &str, target_id: &str) {
    let index = rows
        .iter()
        .position(|row| row["event_id"] == event_id)
        .unwrap();
    let row = rows.remove(index);
    let target = rows
        .iter()
        .position(|row| row["event_id"] == target_id)
        .unwrap();
    rows.insert(target, row);
}

fn add_v2_candidate(
    f: &mut PromotionFixture,
) -> (ProjectMemoryVersionPromotion<'static>, PolicyRequest) {
    add_v2_candidate_with_expiry(f, None)
}

fn add_v2_candidate_with_expiry(
    f: &mut PromotionFixture,
    expires_at: Option<DateTime<Utc>>,
) -> (ProjectMemoryVersionPromotion<'static>, PolicyRequest) {
    let item = candidate("two", "private fixture claim two");
    f.store.append(&item).unwrap();
    let now = Utc::now();
    f.store
        .record_project_validation(
            &mut f.log,
            &item,
            &applicability(&item.project_id, "v2"),
            now + Duration::hours(1),
            expires_at,
        )
        .unwrap();
    item.record_passing_review(&item.project_id, "review-two", &mut f.log)
        .unwrap();
    let mut request = f.request.clone();
    request.policy_event_id = "policy-v2".into();
    (
        ProjectMemoryVersionPromotion {
            memory_id: "promotion",
            object_version: 2,
            promotion_id: "promotion-v2",
            candidate_id: "two",
            review_id: "review-two",
            approval_request_id: "approval-v2",
        },
        request,
    )
}

fn approve_and_promote_v2(
    f: &mut PromotionFixture,
    promotion: &ProjectMemoryVersionPromotion<'_>,
    request: &PolicyRequest,
) {
    let now = Utc::now();
    let approval = f
        .store
        .prepare_project_promotion_version(
            promotion,
            &f.goal,
            request,
            &f.log,
            now,
            now + Duration::minutes(5),
        )
        .unwrap();
    f.approvals.submit(approval).unwrap();
    f.approvals
        .resolve(
            "approval-v2",
            ApprovalDecision::Approve(ApprovalScope::Once),
        )
        .unwrap();
    f.store
        .promote_project_candidate_version(promotion, &f.goal, request, &mut f.log, &f.approvals)
        .unwrap();
}

#[test]
fn project_memory_v2_requires_independent_evidence_and_supersedes_v1() {
    let mut f = PromotionFixture::new_with_validation(true);
    f.approve(ApprovalScope::Once);
    f.promote().unwrap();
    f.activate().unwrap();

    let item = candidate("two", "private fixture claim two");
    f.store.append(&item).unwrap();
    let now = Utc::now();
    f.store
        .record_project_validation(
            &mut f.log,
            &item,
            &applicability(&item.project_id, "v2"),
            now + Duration::hours(1),
            None,
        )
        .unwrap();
    item.record_passing_review(&item.project_id, "review-two", &mut f.log)
        .unwrap();
    let approval_now = Utc::now();
    let mut request = f.request.clone();
    request.policy_event_id = "policy-v2".into();
    let promotion = ProjectMemoryVersionPromotion {
        memory_id: "promotion",
        object_version: 2,
        promotion_id: "promotion-v2",
        candidate_id: "two",
        review_id: "review-two",
        approval_request_id: "approval-v2",
    };
    let approval = f
        .store
        .prepare_project_promotion_version(
            &promotion,
            &f.goal,
            &request,
            &f.log,
            approval_now,
            approval_now + Duration::minutes(5),
        )
        .unwrap();
    f.approvals.submit(approval).unwrap();
    f.approvals
        .resolve(
            "approval-v2",
            ApprovalDecision::Approve(ApprovalScope::Once),
        )
        .unwrap();
    f.store
        .promote_project_candidate_version(&promotion, &f.goal, &request, &mut f.log, &f.approvals)
        .unwrap();
    let before_activation = f
        .store
        .reconstruct_project_memory_version(
            "promotion",
            2,
            &f.goal,
            &f.log,
            &f.dir.path().join("approvals.jsonl"),
        )
        .unwrap();
    assert_eq!(before_activation.candidate.candidate_id, "two");
    f.store
        .activate_project_memory_version(
            "promotion",
            2,
            &f.goal,
            &mut f.log,
            &f.dir.path().join("approvals.jsonl"),
        )
        .unwrap();

    let hit = f.retrieve("query-v2", "v2", false).unwrap().unwrap();
    assert_eq!(hit.memory_id, "promotion");
    assert_eq!(hit.object_version, 2);

    let historical = f
        .store
        .reconstruct_project_memory_version(
            "promotion",
            1,
            &f.goal,
            &f.log,
            &f.dir.path().join("approvals.jsonl"),
        )
        .unwrap();
    assert_eq!(historical.candidate.candidate_id, "one");
    assert_eq!(historical.publication.event_id, "promotion:memory_promoted");
    let latest = f
        .store
        .reconstruct_project_memory_version(
            "promotion",
            2,
            &f.goal,
            &f.log,
            &f.dir.path().join("approvals.jsonl"),
        )
        .unwrap();
    assert_eq!(latest.candidate.candidate_id, "two");
    assert_eq!(latest.publication.event_id, "promotion:v2:memory_promoted");
    assert!(f.retrieve("query-v1", "v1", false).unwrap().is_none());
    assert!(matches!(f.activate(), Err(MemoryPromotionError::Replay)));
    assert!(matches!(
        f.store.activate_project_memory_version(
            "promotion",
            1,
            &f.goal,
            &mut f.log,
            &f.dir.path().join("approvals.jsonl"),
        ),
        Err(MemoryPromotionError::InvalidEvidence)
    ));
    assert!(matches!(
        f.store.activate_project_memory_version(
            "promotion",
            2,
            &f.goal,
            &mut f.log,
            &f.dir.path().join("approvals.jsonl"),
        ),
        Err(MemoryPromotionError::Replay)
    ));
    let reopened = EventLog::open(f.log.path()).unwrap();
    let reopened_store = MemoryStore::open(f.dir.path().join("memory.jsonl"));
    assert_eq!(
        reopened_store
            .reconstruct_project_memory_version(
                "promotion",
                2,
                &f.goal,
                &reopened,
                &f.dir.path().join("approvals.jsonl"),
            )
            .unwrap()
            .candidate
            .candidate_id,
        "two"
    );
    assert_eq!(
        reopened_store
            .reconstruct_project_memory_version(
                "promotion",
                1,
                &f.goal,
                &reopened,
                &f.dir.path().join("approvals.jsonl"),
            )
            .unwrap()
            .candidate
            .candidate_id,
        "one"
    );
    let repeat = ProjectMemoryVersionPromotion {
        memory_id: "promotion",
        object_version: 2,
        promotion_id: "promotion-v2-repeat",
        candidate_id: "two",
        review_id: "review-two",
        approval_request_id: "approval-v2-repeat",
    };
    let mut repeat_request = f.request.clone();
    repeat_request.policy_event_id = "policy-v2-repeat".into();
    let repeat_now = Utc::now();
    assert!(f
        .store
        .prepare_project_promotion_version(
            &repeat,
            &f.goal,
            &repeat_request,
            &reopened,
            repeat_now,
            repeat_now + Duration::minutes(5),
        )
        .is_err());
}
#[test]
fn project_memory_v2_rejects_missing_parent_and_reused_v1_approval() {
    let mut f = PromotionFixture::new_with_validation(true);
    f.approve(ApprovalScope::Once);
    f.promote().unwrap();
    let mut request = f.request.clone();
    request.policy_event_id = "policy-v2".into();
    let gap = ProjectMemoryVersionPromotion {
        memory_id: "promotion",
        object_version: 3,
        promotion_id: "promotion-v3",
        candidate_id: "one",
        review_id: "review",
        approval_request_id: "approval-v3",
    };
    let now = Utc::now();
    assert!(matches!(
        f.store.prepare_project_promotion_version(
            &gap,
            &f.goal,
            &request,
            &f.log,
            now,
            now + Duration::minutes(5),
        ),
        Err(MemoryPromotionError::InvalidEvidence)
    ));

    f.activate().unwrap();
    let item = candidate("two", "private fixture claim two");
    f.store.append(&item).unwrap();
    let now = Utc::now();
    f.store
        .record_project_validation(
            &mut f.log,
            &item,
            &applicability(&item.project_id, "v2"),
            now + Duration::hours(1),
            None,
        )
        .unwrap();
    item.record_passing_review(&item.project_id, "review-two", &mut f.log)
        .unwrap();
    let approval_now = Utc::now();
    let reused = ProjectMemoryVersionPromotion {
        memory_id: "promotion",
        object_version: 2,
        promotion_id: "promotion-v2-reused",
        candidate_id: "two",
        review_id: "review-two",
        approval_request_id: "approval",
    };
    assert!(matches!(
        f.store.prepare_project_promotion_version(
            &reused,
            &f.goal,
            &request,
            &f.log,
            approval_now,
            approval_now + Duration::minutes(5),
        ),
        Err(MemoryPromotionError::Replay)
    ));
    let mut cross_project = request.clone();
    cross_project.project_id = "project-other".into();
    let cross = ProjectMemoryVersionPromotion {
        memory_id: "promotion",
        object_version: 2,
        promotion_id: "promotion-v2-cross",
        candidate_id: "two",
        review_id: "review-two",
        approval_request_id: "approval-cross",
    };
    assert!(f
        .store
        .prepare_project_promotion_version(
            &cross,
            &f.goal,
            &cross_project,
            &f.log,
            approval_now,
            approval_now + Duration::minutes(5),
        )
        .is_err());
}
#[test]
fn project_memory_v2_rejects_revoked_source_and_wrong_parent() {
    let mut f = PromotionFixture::new_with_validation(true);
    f.approve(ApprovalScope::Once);
    f.promote().unwrap();
    f.activate().unwrap();
    let (promotion, request) = add_v2_candidate(&mut f);
    let now = Utc::now();
    f.store
        .revoke_project_memory_source(&f.goal.project_id, "event:two", &mut f.log, now)
        .unwrap();
    assert!(matches!(
        f.store.prepare_project_promotion_version(
            &promotion,
            &f.goal,
            &request,
            &f.log,
            now,
            now + Duration::minutes(5),
        ),
        Err(MemoryPromotionError::InvalidEvidence)
    ));

    let mut f = PromotionFixture::new_with_validation(true);
    f.approve(ApprovalScope::Once);
    f.promote().unwrap();
    f.activate().unwrap();
    let (promotion, request) = add_v2_candidate(&mut f);
    approve_and_promote_v2(&mut f, &promotion, &request);
    let path = f.dir.path().join("events.jsonl");
    let mut rows: Vec<serde_json::Value> = fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let publication = rows
        .iter_mut()
        .find(|row| {
            row["event_type"] == "memory_promoted"
                && row["payload"]["memory_id"] == "promotion"
                && row["payload"]["object_version"] == 2
        })
        .unwrap();
    publication["payload"]["parent_activation_event_id"] = "wrong-parent".into();
    let mut encoded = String::new();
    for row in rows {
        encoded.push_str(&row.to_string());
        encoded.push('\n');
    }
    fs::write(&path, encoded).unwrap();
    let reopened = EventLog::open(&path).unwrap();
    assert!(f
        .store
        .reconstruct_project_memory_version(
            "promotion",
            2,
            &f.goal,
            &reopened,
            &f.dir.path().join("approvals.jsonl"),
        )
        .is_err());
}
#[test]
fn project_memory_v2_preserves_v1_historical_reconstruction_and_adoption_replay() {
    let mut fixture = EffectFixture::new("loop-v2-history", "task-v2-history", &[]);
    let (promotion, request) = add_v2_candidate(&mut fixture.f);
    approve_and_promote_v2(&mut fixture.f, &promotion, &request);
    fixture
        .f
        .store
        .activate_project_memory_version(
            "promotion",
            2,
            &fixture.f.goal,
            &mut fixture.f.log,
            &fixture.path,
        )
        .unwrap();
    let adoption = ProjectMemoryAdoption {
        adoption_id: "adoption-1",
        retrieval_id: "retrieval-1",
        consumer_event_ref: "consumer-1",
        consumer_kind: MemoryConsumerKind::ModelInput,
    };
    fixture
        .controller
        .record_project_memory_adoption(
            &fixture.f.store,
            &fixture.f.goal,
            &fixture.path,
            &fixture.environment,
            &adoption,
        )
        .unwrap();
    let historical = fixture
        .f
        .store
        .reconstruct_project_memory_version(
            "promotion",
            1,
            &fixture.f.goal,
            &EventLog::open(fixture.f.log.path()).unwrap(),
            &fixture.path,
        )
        .unwrap();
    assert_eq!(historical.candidate.candidate_id, "one");
    assert_eq!(historical.publication.event_id, "promotion:memory_promoted");
}
#[test]
fn project_memory_v2_preserves_v1_effect_history() {
    let specs = [metric_spec(
        "effect-history",
        1,
        MemoryMetricDirection::HigherIsBetter,
        1,
        "verification_completed",
        1,
        0,
        3600,
    )];
    let mut fixture = EffectFixture::new("effect-history-loop", "effect-history-task", &specs);
    let (promotion, request) = add_v2_candidate(&mut fixture.f);
    approve_and_promote_v2(&mut fixture.f, &promotion, &request);
    fixture
        .f
        .store
        .activate_project_memory_version(
            "promotion",
            2,
            &fixture.f.goal,
            &mut fixture.f.log,
            &fixture.path,
        )
        .unwrap();
    let outcome = fixture.add_outcome("effect-history-outcome", "verification_completed", 60);
    let sequence = fixture
        .evaluate(
            "effect-history-1",
            &["adoption-1"],
            &[outcome.as_str()],
            &metric_spec_ref("effect-history", 1),
            None,
            fixture.anchor + Duration::seconds(3601),
        )
        .unwrap();
    assert!(sequence > 0);
}
#[test]
fn project_memory_v2_rejects_tampered_parent_activation() {
    for tamper_type in [false, true] {
        let mut f = PromotionFixture::new_with_validation(true);
        f.approve(ApprovalScope::Once);
        f.promote().unwrap();
        f.activate().unwrap();
        let (promotion, request) = add_v2_candidate(&mut f);
        approve_and_promote_v2(&mut f, &promotion, &request);
        let path = f.dir.path().join("events.jsonl");
        let mut rows: Vec<serde_json::Value> = fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let activation = rows
            .iter_mut()
            .find(|row| {
                row["event_type"] == "memory_activated"
                    && row["payload"]["memory_id"] == "promotion"
                    && row["payload"]["object_version"] == 1
            })
            .unwrap();
        if tamper_type {
            activation["event_type"] = "memory_activation_tampered".into();
        } else {
            activation["payload"]["content_digest"] = "sha256:tampered".into();
        }
        let mut encoded = String::new();
        for row in rows {
            encoded.push_str(&row.to_string());
            encoded.push('\n');
        }
        fs::write(&path, encoded).unwrap();
        let reopened = EventLog::open(&path).unwrap();
        assert!(f
            .store
            .reconstruct_project_memory_version(
                "promotion",
                2,
                &f.goal,
                &reopened,
                &f.dir.path().join("approvals.jsonl"),
            )
            .is_err());
        let mut reopened = EventLog::open(&path).unwrap();
        assert!(f
            .store
            .activate_project_memory_version(
                "promotion",
                2,
                &f.goal,
                &mut reopened,
                &f.dir.path().join("approvals.jsonl"),
            )
            .is_err());
        let retrieval = f.retrieve("query-parent-tamper", "v1", false);
        assert!(!matches!(retrieval, Ok(Some(_))));
    }
}

#[test]
fn project_memory_v2_enforces_parent_source_revocation_boundaries() {
    let mut f = PromotionFixture::new_with_validation(true);
    f.approve(ApprovalScope::Once);
    f.promote().unwrap();
    f.activate().unwrap();
    let (promotion, request) = add_v2_candidate(&mut f);
    let approvals_before = f.approvals.read_all().unwrap().len();
    let now = Utc::now();
    f.store
        .revoke_project_memory_source(&f.goal.project_id, "event:one", &mut f.log, now)
        .unwrap();
    assert!(matches!(
        f.store.prepare_project_promotion_version(
            &promotion,
            &f.goal,
            &request,
            &f.log,
            now,
            now + Duration::minutes(5),
        ),
        Err(MemoryPromotionError::InvalidEvidence)
    ));
    assert_eq!(f.approvals.read_all().unwrap().len(), approvals_before);
    let events = f.log.read_all().unwrap();
    assert!(!events.iter().any(|event| {
        event.event_type == "memory_promoted"
            && event.payload["memory_id"] == "promotion"
            && event.payload["object_version"] == 2
    }));
    assert!(!events.iter().any(|event| {
        event.event_type == "memory_activated"
            && event.payload["memory_id"] == "promotion"
            && event.payload["object_version"] == 2
    }));

    let mut f = PromotionFixture::new_with_validation(true);
    f.approve(ApprovalScope::Once);
    f.promote().unwrap();
    f.activate().unwrap();
    let (promotion, request) = add_v2_candidate(&mut f);
    approve_and_promote_v2(&mut f, &promotion, &request);
    let approvals_after_promotion = f.approvals.read_all().unwrap().len();
    let now = Utc::now();
    f.store
        .revoke_project_memory_source(&f.goal.project_id, "event:one", &mut f.log, now)
        .unwrap();
    let reopened = EventLog::open(f.log.path()).unwrap();
    assert!(f
        .store
        .reconstruct_project_memory_version(
            "promotion",
            2,
            &f.goal,
            &reopened,
            &f.dir.path().join("approvals.jsonl"),
        )
        .is_ok());
    let mut reopened = EventLog::open(f.log.path()).unwrap();
    assert!(f
        .store
        .activate_project_memory_version(
            "promotion",
            2,
            &f.goal,
            &mut reopened,
            &f.dir.path().join("approvals.jsonl"),
        )
        .is_err());
    assert_eq!(
        f.approvals.read_all().unwrap().len(),
        approvals_after_promotion
    );
    assert!(!f.log.read_all().unwrap().iter().any(|event| {
        event.event_type == "memory_activated"
            && event.payload["memory_id"] == "promotion"
            && event.payload["object_version"] == 2
    }));
}
#[test]
fn project_memory_v2_rejects_tampered_parent_publication_before_consuming_approval() {
    for tamper_type in [false, true] {
        let mut f = PromotionFixture::new_with_validation(true);
        f.approve(ApprovalScope::Once);
        f.promote().unwrap();
        f.activate().unwrap();
        let (promotion, request) = add_v2_candidate(&mut f);
        let now = Utc::now();
        let approval = f
            .store
            .prepare_project_promotion_version(
                &promotion,
                &f.goal,
                &request,
                &f.log,
                now,
                now + Duration::minutes(5),
            )
            .unwrap();
        f.approvals.submit(approval).unwrap();
        f.approvals
            .resolve(
                "approval-v2",
                ApprovalDecision::Approve(ApprovalScope::Once),
            )
            .unwrap();
        let path = f.dir.path().join("events.jsonl");
        let mut rows: Vec<serde_json::Value> = fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let publication = rows
            .iter_mut()
            .find(|row| row["event_id"] == "promotion:memory_promoted")
            .unwrap();
        if tamper_type {
            publication["event_type"] = "memory_publication_tampered".into();
        } else {
            publication["payload"]["lifecycle_state"] = "tampered".into();
        }
        let mut encoded = String::new();
        for row in rows {
            encoded.push_str(&row.to_string());
            encoded.push('\n');
        }
        fs::write(&path, encoded).unwrap();
        let reopened = EventLog::open(&path).unwrap();
        assert!(f
            .store
            .prepare_project_promotion_version(
                &promotion,
                &f.goal,
                &request,
                &reopened,
                now,
                now + Duration::minutes(5),
            )
            .is_err());
        let mut reopened = EventLog::open(&path).unwrap();
        assert!(f
            .store
            .promote_project_candidate_version(
                &promotion,
                &f.goal,
                &request,
                &mut reopened,
                &f.approvals,
            )
            .is_err());
        assert_eq!(
            f.approvals.latest("approval-v2").unwrap().status,
            ApprovalStatus::Approved
        );
        let events = f.log.read_all().unwrap();
        assert!(!events.iter().any(|event| {
            event.event_type == "memory_promoted"
                && event.payload["memory_id"] == "promotion"
                && event.payload["object_version"] == 2
        }));
        assert!(!events.iter().any(|event| {
            event.event_type == "memory_activated"
                && event.payload["memory_id"] == "promotion"
                && event.payload["object_version"] == 2
        }));
    }
}
#[test]
fn project_memory_v2_explicit_revoke_targets_current_active_version() {
    let mut f = PromotionFixture::new_with_validation(true);
    f.approve(ApprovalScope::Once);
    f.promote().unwrap();
    f.activate().unwrap();
    let (promotion, request) = add_v2_candidate(&mut f);
    approve_and_promote_v2(&mut f, &promotion, &request);
    let path = f.dir.path().join("approvals.jsonl");
    f.store
        .activate_project_memory_version("promotion", 2, &f.goal, &mut f.log, &path)
        .unwrap();
    let sequence = f
        .store
        .revoke_project_memory("promotion", &f.goal, &mut f.log, &path, Utc::now())
        .unwrap();
    let events = f.log.read_all().unwrap();
    let event = events
        .iter()
        .find(|event| event.sequence_no == Some(sequence))
        .unwrap();
    assert_eq!(event.event_id, "promotion:v2:memory_revoked");
    assert_eq!(event.event_type, "memory_revoked");
    assert_eq!(
        event.payload,
        serde_json::json!({"memory_id": "promotion", "object_version": 2})
    );
    assert!(!events
        .iter()
        .any(|event| event.event_id == "promotion:memory_revoked"));
    assert!(f
        .retrieve("after-v2-revoke", "v2", false)
        .unwrap()
        .is_none());
    assert!(f
        .store
        .reconstruct_project_memory_version("promotion", 2, &f.goal, &f.log, &path)
        .is_ok());
    assert!(f
        .store
        .reconstruct_project_memory("promotion", &f.goal, &f.log, &path)
        .is_ok());
    assert!(matches!(
        f.store
            .revoke_project_memory("promotion", &f.goal, &mut f.log, &path, Utc::now()),
        Err(MemoryPromotionError::Replay)
    ));
}

#[test]
fn project_memory_v2_explicit_expire_targets_current_active_version() {
    let mut f = PromotionFixture::new_with_validation(true);
    f.approve(ApprovalScope::Once);
    f.promote().unwrap();
    f.activate().unwrap();
    let expires = Utc::now() + Duration::hours(2);
    let (promotion, request) = add_v2_candidate_with_expiry(&mut f, Some(expires));
    approve_and_promote_v2(&mut f, &promotion, &request);
    let path = f.dir.path().join("approvals.jsonl");
    f.store
        .activate_project_memory_version("promotion", 2, &f.goal, &mut f.log, &path)
        .unwrap();
    let sequence = f
        .store
        .expire_project_memory("promotion", &f.goal, &mut f.log, &path, expires)
        .unwrap();
    let events = f.log.read_all().unwrap();
    let event = events
        .iter()
        .find(|event| event.sequence_no == Some(sequence))
        .unwrap();
    assert_eq!(event.event_id, "promotion:v2:memory_expired");
    assert_eq!(event.event_type, "memory_expired");
    assert_eq!(
        event.payload,
        serde_json::json!({"memory_id": "promotion", "object_version": 2})
    );
    assert!(f
        .retrieve("after-v2-expire", "v2", false)
        .unwrap()
        .is_none());
    assert!(f
        .store
        .reconstruct_project_memory_version("promotion", 2, &f.goal, &f.log, &path)
        .is_ok());
    assert!(matches!(
        f.store
            .expire_project_memory("promotion", &f.goal, &mut f.log, &path, expires),
        Err(MemoryPromotionError::Replay)
    ));
}

#[test]
fn project_memory_v2_rejects_parent_invalidation_before_publication_and_forged_activation() {
    let mut f = PromotionFixture::new_with_validation(true);
    f.approve(ApprovalScope::Once);
    f.promote().unwrap();
    f.activate().unwrap();
    let (promotion, request) = add_v2_candidate(&mut f);
    let now = Utc::now();
    f.store
        .revoke_project_memory(
            "promotion",
            &f.goal,
            &mut f.log,
            &f.dir.path().join("approvals.jsonl"),
            now,
        )
        .unwrap();
    assert!(matches!(
        f.store.prepare_project_promotion_version(
            &promotion,
            &f.goal,
            &request,
            &f.log,
            now,
            now + Duration::minutes(5),
        ),
        Err(MemoryPromotionError::InvalidEvidence)
    ));

    let mut f = PromotionFixture::new_with_validation(true);
    f.approve(ApprovalScope::Once);
    f.promote().unwrap();
    f.activate().unwrap();
    let (promotion, request) = add_v2_candidate(&mut f);
    approve_and_promote_v2(&mut f, &promotion, &request);
    let path = f.dir.path().join("events.jsonl");
    let now = Utc::now();
    f.store
        .revoke_project_memory(
            "promotion",
            &f.goal,
            &mut f.log,
            &f.dir.path().join("approvals.jsonl"),
            now,
        )
        .unwrap();
    let mut rows: Vec<serde_json::Value> = fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    move_event_before(
        &mut rows,
        "promotion:memory_revoked",
        "promotion:v2:memory_promoted",
    );
    rewrite_log(&path, rows);
    let reopened = EventLog::open(&path).unwrap();
    assert!(f
        .store
        .reconstruct_project_memory_version(
            "promotion",
            2,
            &f.goal,
            &reopened,
            &f.dir.path().join("approvals.jsonl"),
        )
        .is_err());

    let mut f = PromotionFixture::new_with_validation(true);
    f.approve(ApprovalScope::Once);
    f.promote().unwrap();
    f.activate().unwrap();
    let (promotion, request) = add_v2_candidate(&mut f);
    approve_and_promote_v2(&mut f, &promotion, &request);
    let now = Utc::now();
    f.store
        .revoke_project_memory(
            "promotion",
            &f.goal,
            &mut f.log,
            &f.dir.path().join("approvals.jsonl"),
            now,
        )
        .unwrap();
    let before = f.log.read_all().unwrap().len();
    assert!(f
        .store
        .activate_project_memory_version(
            "promotion",
            2,
            &f.goal,
            &mut f.log,
            &f.dir.path().join("approvals.jsonl"),
        )
        .is_err());
    assert_eq!(f.log.read_all().unwrap().len(), before);
    assert!(!f.log.read_all().unwrap().iter().any(|event| {
        event.event_type == "memory_activated"
            && event.payload["memory_id"] == "promotion"
            && event.payload["object_version"] == 2
    }));
}

#[test]
fn project_memory_v2_rejects_parent_source_revocation_before_existing_activation() {
    let mut f = PromotionFixture::new_with_validation(true);
    f.approve(ApprovalScope::Once);
    f.promote().unwrap();
    f.activate().unwrap();
    let (promotion, request) = add_v2_candidate(&mut f);
    approve_and_promote_v2(&mut f, &promotion, &request);
    f.store
        .activate_project_memory_version(
            "promotion",
            2,
            &f.goal,
            &mut f.log,
            &f.dir.path().join("approvals.jsonl"),
        )
        .unwrap();
    let path = f.dir.path().join("events.jsonl");
    let now = Utc::now();
    f.store
        .revoke_project_memory_source(&f.goal.project_id, "event:one", &mut f.log, now)
        .unwrap();
    let mut rows: Vec<serde_json::Value> = fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    move_event_before(
        &mut rows,
        "event:one:memory_source_revoked",
        "promotion:v2:memory_activated",
    );
    rewrite_log(&path, rows);
    let reopened = EventLog::open(&path).unwrap();
    assert!(f
        .store
        .reconstruct_project_memory_version(
            "promotion",
            2,
            &f.goal,
            &reopened,
            &f.dir.path().join("approvals.jsonl"),
        )
        .is_ok());
    let retrieval = f.retrieve("query-rewritten-revocation", "v2", false);
    assert!(retrieval.is_err());
}

#[test]
fn project_memory_v2_rejects_target_source_revocation_before_publication() {
    let mut f = PromotionFixture::new_with_validation(true);
    f.approve(ApprovalScope::Once);
    f.promote().unwrap();
    f.activate().unwrap();
    let (promotion, request) = add_v2_candidate(&mut f);
    approve_and_promote_v2(&mut f, &promotion, &request);
    let path = f.dir.path().join("events.jsonl");
    let now = Utc::now();
    f.store
        .revoke_project_memory_source(&f.goal.project_id, "event:two", &mut f.log, now)
        .unwrap();
    let mut rows: Vec<serde_json::Value> = fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    move_event_before(
        &mut rows,
        "event:two:memory_source_revoked",
        "promotion:v2:memory_promoted",
    );
    rewrite_log(&path, rows);
    let reopened = EventLog::open(&path).unwrap();
    assert!(f
        .store
        .reconstruct_project_memory_version(
            "promotion",
            2,
            &f.goal,
            &reopened,
            &f.dir.path().join("approvals.jsonl"),
        )
        .is_err());
    let mut reopened = EventLog::open(&path).unwrap();
    assert!(f
        .store
        .activate_project_memory_version(
            "promotion",
            2,
            &f.goal,
            &mut reopened,
            &f.dir.path().join("approvals.jsonl"),
        )
        .is_err());
}
