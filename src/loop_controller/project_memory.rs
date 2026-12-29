use super::*;
use crate::memory_record::MemoryApplicability;
use crate::tool_registry::{
    SideEffectClass, PROJECT_MEMORY_ADOPTION_TOOL, PROJECT_MEMORY_RETRIEVAL_TOOL,
};
use serde_json::Value;
use std::path::Path;

/// Retrieval receipt, deliberately without the summary or environment data.
#[derive(Debug, PartialEq, Eq)]
pub struct ProjectMemoryHit {
    pub memory_id: String,
    pub object_version: u64,
    pub content_digest: String,
    pub validation_event_id: String,
    pub fresh_until: String,
    pub expires_at: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryConsumerKind {
    ModelInput,
    LocalRecipe,
}

impl MemoryConsumerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ModelInput => "model_input",
            Self::LocalRecipe => "local_recipe",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProjectMemoryAdoption<'a> {
    pub adoption_id: &'a str,
    pub retrieval_id: &'a str,
    pub consumer_event_ref: &'a str,
    pub consumer_kind: MemoryConsumerKind,
}

impl ReadOnlyLoopController {
    /// Trusted host only. The publishing goal proves historical approval, never
    /// the current reader's authority. Results are not injected into a prompt.
    pub fn retrieve_project_memory(
        &mut self,
        store: &MemoryStore,
        publishing_goal: &GoalContract,
        approvals: &Path,
        memory_id: &str,
        environment: &MemoryApplicability,
        retrieval_id: &str,
    ) -> Result<Option<ProjectMemoryHit>, LoopControllerError> {
        let writer = self
            .event_log
            .try_scoped_writer()
            .map_err(|_| LoopControllerError::ProjectMemoryUnavailable)?;
        let previous = self.event_log.swap_writer(writer);
        let result = self.retrieve_project_memory_locked(
            store,
            publishing_goal,
            approvals,
            memory_id,
            environment,
            retrieval_id,
        );
        self.event_log.restore_writer(previous);
        result
    }

    fn retrieve_project_memory_locked(
        &mut self,
        store: &MemoryStore,
        publishing_goal: &GoalContract,
        approvals: &Path,
        memory_id: &str,
        environment: &MemoryApplicability,
        retrieval_id: &str,
    ) -> Result<Option<ProjectMemoryHit>, LoopControllerError> {
        use LoopControllerError::ProjectMemoryUnavailable;

        self.prepare_action()?;
        if publishing_goal.project_id != self.goal.project_id
            || environment.project_id != self.goal.project_id
            || !crate::memory_store::valid_memory_id(memory_id)
            || !crate::memory_store::valid_memory_id(retrieval_id)
        {
            return Err(LoopControllerError::MemoryQueryScopeMismatch);
        }
        self.event_log
            .ensure_memory_capacity(4)
            .map_err(|_| ProjectMemoryUnavailable)?;
        let run = &self.loop_run.loop_run_id;
        let request = PolicyRequest {
            policy_event_id: self
                .event_log
                .controller_id(run, &format!("{retrieval_id}:policy"))?,
            tool_id: PROJECT_MEMORY_RETRIEVAL_TOOL.into(),
            project_id: self.goal.project_id.clone(),
            goal_id: self.goal.goal_id.clone(),
            task_run_id: self.task_run.task_run_id.clone(),
            loop_run_id: run.clone(),
            step_id: retrieval_id.into(),
            correlation_id: run.clone(),
            human_steering_mode: self.goal.human_steering_mode,
        };
        let registry =
            ToolRegistry::project_memory_retrieval().map_err(|_| ProjectMemoryUnavailable)?;
        let gate = PolicyGate::new();
        let policy = gate.evaluate(&registry, &self.goal, &request);
        let policy_seq = gate.record_decision(&mut self.event_log, &request, &policy)?;
        if policy.decision != PolicyDecision::Allow {
            return Err(LoopControllerError::PolicyDenied {
                decision: policy.decision,
                reason: policy.reason,
                audit_seq: Some(policy_seq),
            });
        }
        let as_of = chrono::Utc::now();
        let position = self.append_model_event(
            "memory_retrieval_requested",
            &format!("{retrieval_id}:requested"),
            json!({"retrieval_id":retrieval_id,"policy_event_id":request.policy_event_id,
                "scope":"active_project","as_of":as_of}),
        )?;
        let result = store.active_record(
            memory_id,
            publishing_goal,
            &self.event_log,
            approvals,
            environment,
            as_of,
        );
        let (outcome, reason) = match &result {
            Ok((Some(_), reason)) => ("hit", *reason),
            Ok((None, reason)) => ("empty", *reason),
            Err(_) => ("error", "evidence_unavailable"),
        };
        self.append_model_event(
            "memory_retrieval_filtered",
            &format!("{retrieval_id}:filtered"),
            json!({"retrieval_id":retrieval_id,"outcome":outcome,"reason":reason,
                "snapshot_sequence":position}),
        )?;
        let (record, _) = result.map_err(|_| ProjectMemoryUnavailable)?;
        if let Some(item) = &record {
            self.append_model_event(
                "memory_retrieval_used",
                &format!("{retrieval_id}:used"),
                json!({"retrieval_id":retrieval_id,"usage":"returned_metadata_only",
                    "memory_id":item.memory_id,"object_version":item.object_version,
                    "content_digest":item.content_digest}),
            )?;
        }
        Ok(record.map(|item| ProjectMemoryHit {
            memory_id: item.memory_id,
            object_version: item.object_version,
            content_digest: item.content_digest,
            validation_event_id: item.provenance.validation_event_id,
            fresh_until: item.fresh_until,
            expires_at: item.expires_at,
        }))
    }

    /// Trusted host records that a previously retrieved active project memory
    /// was supplied at a committed model-input boundary or by a completed,
    /// fully attributed baseline read-only local recipe. The host attests
    /// actual consumption; this API does not inject content, grant permission,
    /// or infer consumption from retrieval alone. `local_recipe` also requires
    /// the matching committed request/policy/tool-completion events and the
    /// attached `ToolCallRecordStore` record; the current goal's tool allow/
    /// forbid lists and the tool policy allow must still authorize that tool.
    pub fn record_project_memory_adoption(
        &mut self,
        store: &MemoryStore,
        publishing_goal: &GoalContract,
        approvals: &Path,
        environment: &MemoryApplicability,
        adoption: &ProjectMemoryAdoption<'_>,
    ) -> Result<u64, LoopControllerError> {
        let writer = self
            .event_log
            .try_scoped_writer()
            .map_err(|_| LoopControllerError::ProjectMemoryUnavailable)?;
        let previous = self.event_log.swap_writer(writer);
        let result = self.record_project_memory_adoption_locked(
            store,
            publishing_goal,
            approvals,
            environment,
            adoption,
        );
        self.event_log.restore_writer(previous);
        result
    }

    fn record_project_memory_adoption_locked(
        &mut self,
        store: &MemoryStore,
        publishing_goal: &GoalContract,
        approvals: &Path,
        environment: &MemoryApplicability,
        adoption: &ProjectMemoryAdoption<'_>,
    ) -> Result<u64, LoopControllerError> {
        use LoopControllerError::{
            MemoryQueryScopeMismatch, PolicyDenied, ProjectMemoryUnavailable,
        };
        self.prepare_action()?;
        let project = self.goal.project_id.clone();
        let goal = self.goal.goal_id.clone();
        let loop_run = self.loop_run.loop_run_id.clone();
        let task_run = self.task_run.task_run_id.clone();
        let attempt = self
            .task_run
            .current_attempt_id
            .clone()
            .ok_or(ProjectMemoryUnavailable)?;
        if publishing_goal.project_id != project
            || environment.project_id != project
            || !crate::memory_store::valid_memory_id(adoption.adoption_id)
            || !crate::memory_store::valid_memory_id(adoption.retrieval_id)
            || adoption.consumer_event_ref.trim().is_empty()
            || adoption.consumer_event_ref.len() > 512
        {
            return Err(MemoryQueryScopeMismatch);
        }
        let events = self
            .event_log
            .read_all()
            .map_err(|_| ProjectMemoryUnavailable)?;
        let same_scope = |event: &EventEnvelope| {
            event.project_id.as_deref() == Some(project.as_str())
                && event.goal_id.as_deref() == Some(goal.as_str())
                && event.task_run_id.as_deref() == Some(task_run.as_str())
                && event.loop_run_id.as_deref() == Some(loop_run.as_str())
                && event.attempt_id.as_deref() == Some(attempt.as_str())
                && event.aggregate_type == "loop_run"
                && event.aggregate_id == loop_run
        };
        let policy_scope = |event: &EventEnvelope, step: &str| {
            event.project_id.as_deref() == Some(project.as_str())
                && event.goal_id.as_deref() == Some(goal.as_str())
                && event.task_run_id.as_deref() == Some(task_run.as_str())
                && event.loop_run_id.as_deref() == Some(loop_run.as_str())
                && event.step_id.as_deref() == Some(step)
        };
        let find_unique = |event_id: &str| -> Result<&EventEnvelope, LoopControllerError> {
            let mut found = events.iter().filter(|event| event.event_id == event_id);
            let event = found.next().ok_or(ProjectMemoryUnavailable)?;
            if found.next().is_some() {
                return Err(ProjectMemoryUnavailable);
            }
            Ok(event)
        };
        let policy_allow =
            |event_id: &str, tool: &str, step: &str| -> Result<(), LoopControllerError> {
                let event = find_unique(event_id)?;
                if event.event_type != "policy_decision"
                    || !policy_scope(event, step)
                    || event.payload["tool_id"] != tool
                    || event.payload["decision"] != "allow"
                {
                    return Err(ProjectMemoryUnavailable);
                }
                Ok(())
            };

        let mut requested = None;
        let mut filtered = None;
        let mut used = None;
        for event in &events {
            if event.payload.get("retrieval_id").and_then(Value::as_str)
                != Some(adoption.retrieval_id)
            {
                continue;
            }
            if !matches!(
                event.event_type.as_str(),
                "memory_retrieval_requested"
                    | "memory_retrieval_filtered"
                    | "memory_retrieval_used"
            ) {
                continue;
            }
            if !same_scope(event) {
                return Err(ProjectMemoryUnavailable);
            }
            let slot = match event.event_type.as_str() {
                "memory_retrieval_requested" => &mut requested,
                "memory_retrieval_filtered" => &mut filtered,
                _ => &mut used,
            };
            if slot.replace(event).is_some() {
                return Err(ProjectMemoryUnavailable);
            }
        }
        let requested = requested.ok_or(ProjectMemoryUnavailable)?;
        let filtered = filtered.ok_or(ProjectMemoryUnavailable)?;
        let used = used.ok_or(ProjectMemoryUnavailable)?;
        let requested_seq = requested.sequence_no.ok_or(ProjectMemoryUnavailable)?;
        let filtered_seq = filtered.sequence_no.ok_or(ProjectMemoryUnavailable)?;
        let used_seq = used.sequence_no.ok_or(ProjectMemoryUnavailable)?;
        if requested_seq >= filtered_seq || filtered_seq >= used_seq {
            return Err(ProjectMemoryUnavailable);
        }
        let retrieval_policy = requested
            .payload
            .get("policy_event_id")
            .and_then(Value::as_str)
            .ok_or(ProjectMemoryUnavailable)?;
        policy_allow(
            retrieval_policy,
            PROJECT_MEMORY_RETRIEVAL_TOOL,
            adoption.retrieval_id,
        )?;
        if filtered.payload["outcome"] != "hit" || used.payload["usage"] != "returned_metadata_only"
        {
            return Err(ProjectMemoryUnavailable);
        }
        let memory_id = used
            .payload
            .get("memory_id")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .ok_or(ProjectMemoryUnavailable)?;
        let object_version = used
            .payload
            .get("object_version")
            .and_then(Value::as_u64)
            .ok_or(ProjectMemoryUnavailable)?;
        let content_digest = used
            .payload
            .get("content_digest")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .ok_or(ProjectMemoryUnavailable)?;

        let consumer = find_unique(adoption.consumer_event_ref)?;
        let consumer_seq = consumer.sequence_no.ok_or(ProjectMemoryUnavailable)?;
        if !same_scope(consumer) || consumer_seq <= used_seq {
            return Err(ProjectMemoryUnavailable);
        }
        let mut local_recipe_step_id = None;
        match adoption.consumer_kind {
            MemoryConsumerKind::ModelInput => {
                if consumer.event_type != "model_call_started"
                    || [
                        "model_call_id",
                        "model_id",
                        "route_decision_id",
                        "resolved_prompt_pack_id",
                    ]
                    .iter()
                    .any(|field| {
                        consumer
                            .payload
                            .get(*field)
                            .and_then(Value::as_str)
                            .is_none_or(|value| value.trim().is_empty())
                    })
                {
                    return Err(ProjectMemoryUnavailable);
                }
            }
            MemoryConsumerKind::LocalRecipe => {
                // Only a committed, fully attributed baseline read-only recipe
                // completion plus its request, policy allow, and audit record
                // can attest this consumer. Workspace-writing recipes are
                // excluded: their mutation path has a different approval and
                // evidence chain and does not emit this completed-tool record.
                if consumer.event_type != "tool_call_completed" {
                    return Err(ProjectMemoryUnavailable);
                }
                let required_text = |field: &str| -> Result<&str, LoopControllerError> {
                    consumer
                        .payload
                        .get(field)
                        .and_then(Value::as_str)
                        .filter(|value| !value.trim().is_empty())
                        .ok_or(ProjectMemoryUnavailable)
                };
                let step_id = required_text("step_id")?;
                let tool_call_id = required_text("tool_call_id")?;
                let tool_id = required_text("tool_id")?;
                let recipe_ref = required_text("recipe_ref")?;
                if consumer.payload.get("executed").and_then(Value::as_bool) != Some(true)
                    || consumer
                        .payload
                        .get("output_redacted")
                        .and_then(Value::as_bool)
                        != Some(true)
                {
                    return Err(ProjectMemoryUnavailable);
                }
                if consumer
                    .step_id
                    .as_deref()
                    .is_some_and(|envelope_step| envelope_step != step_id)
                {
                    return Err(ProjectMemoryUnavailable);
                }
                let registry = ToolRegistry::baseline().map_err(|_| ProjectMemoryUnavailable)?;
                let profile = registry.get(tool_id).ok_or(ProjectMemoryUnavailable)?;
                if profile.side_effect_class != SideEffectClass::None
                    || profile.recipe_ref.as_deref() != Some(recipe_ref)
                {
                    return Err(ProjectMemoryUnavailable);
                }

                if self
                    .goal
                    .forbidden_tools
                    .iter()
                    .any(|forbidden| forbidden == tool_id)
                    || (!self.goal.allowed_tools.is_empty()
                        && !self
                            .goal
                            .allowed_tools
                            .iter()
                            .any(|allowed| allowed == tool_id))
                {
                    return Err(ProjectMemoryUnavailable);
                }

                // Resolve the latest matching request before this completion.
                // Repeating the same step/tool/recipe is legitimate; the
                // completion identity must bind to the resolved request.
                let mut request = None;
                for event in &events {
                    if event.event_type != "tool_call_requested" || !same_scope(event) {
                        continue;
                    }
                    if event.payload.get("step_id").and_then(Value::as_str) != Some(step_id)
                        || event.payload.get("tool_id").and_then(Value::as_str) != Some(tool_id)
                        || event.payload.get("recipe_ref").and_then(Value::as_str)
                            != Some(recipe_ref)
                        || event
                            .sequence_no
                            .is_none_or(|sequence| sequence >= consumer_seq)
                    {
                        continue;
                    }
                    if request.is_none_or(|current: &EventEnvelope| {
                        current.sequence_no < event.sequence_no
                    }) {
                        request = Some(event);
                    }
                }
                let request = request.ok_or(ProjectMemoryUnavailable)?;
                let request_seq = request.sequence_no.ok_or(ProjectMemoryUnavailable)?;
                let expected_tool_call_id =
                    tool_call_identity(&loop_run, request_seq, step_id, tool_id)
                        .map_err(|_| ProjectMemoryUnavailable)?;
                if tool_call_id != expected_tool_call_id {
                    return Err(ProjectMemoryUnavailable);
                }

                let mut latest_policy = None;
                for event in &events {
                    if event.event_type != "policy_decision"
                        || event.aggregate_type != "policy"
                        || event.aggregate_id != tool_id
                        || event.project_id.as_deref() != Some(project.as_str())
                        || event.goal_id.as_deref() != Some(goal.as_str())
                        || event.task_run_id.as_deref() != Some(task_run.as_str())
                        || event.loop_run_id.as_deref() != Some(loop_run.as_str())
                        || event.step_id.as_deref() != Some(step_id)
                        || event.payload.get("tool_id").and_then(Value::as_str) != Some(tool_id)
                        || event
                            .sequence_no
                            .is_none_or(|sequence| sequence >= request_seq)
                    {
                        continue;
                    }
                    if latest_policy.is_none_or(|current: &EventEnvelope| {
                        current.sequence_no < event.sequence_no
                    }) {
                        latest_policy = Some(event);
                    }
                }
                let policy_decision = latest_policy.ok_or(ProjectMemoryUnavailable)?;
                if policy_decision
                    .payload
                    .get("decision")
                    .and_then(Value::as_str)
                    != Some("allow")
                {
                    return Err(ProjectMemoryUnavailable);
                }

                let records = self
                    .tool_call_store
                    .as_ref()
                    .ok_or(ProjectMemoryUnavailable)?;
                if !records
                    .has_completed_tool_call(
                        &project,
                        &goal,
                        &task_run,
                        &loop_run,
                        step_id,
                        tool_id,
                        tool_call_id,
                    )
                    .map_err(|_| ProjectMemoryUnavailable)?
                {
                    return Err(ProjectMemoryUnavailable);
                }
                local_recipe_step_id = Some(step_id.to_owned());
            }
        }

        let mut same_adoption = None;
        for event in &events {
            if event.event_type != "memory_adopted"
                || event.payload.get("adoption_id").and_then(Value::as_str)
                    != Some(adoption.adoption_id)
            {
                continue;
            }
            if !same_scope(event) || same_adoption.replace(event).is_some() {
                return Err(ProjectMemoryUnavailable);
            }
        }
        let keyed: Vec<_> = events
            .iter()
            .filter(|event| {
                event.event_type == "memory_adopted"
                    && same_scope(event)
                    && event
                        .payload
                        .get("consumer_event_ref")
                        .and_then(Value::as_str)
                        == Some(adoption.consumer_event_ref)
                    && event.payload.get("memory_id").and_then(Value::as_str) == Some(memory_id)
                    && event.payload.get("object_version").and_then(Value::as_u64)
                        == Some(object_version)
            })
            .collect();
        if keyed.len() > 1 {
            return Err(ProjectMemoryUnavailable);
        }
        if let Some(existing) = keyed.first().copied() {
            if existing.payload.get("adoption_id").and_then(Value::as_str)
                != Some(adoption.adoption_id)
                || same_adoption.is_some_and(|event| event.event_id != existing.event_id)
            {
                return Err(ProjectMemoryUnavailable);
            }
            let matches = existing.payload.get("retrieval_id").and_then(Value::as_str)
                == Some(adoption.retrieval_id)
                && existing
                    .payload
                    .get("consumer_event_ref")
                    .and_then(Value::as_str)
                    == Some(adoption.consumer_event_ref)
                && existing
                    .payload
                    .get("consumer_kind")
                    .and_then(Value::as_str)
                    == Some(adoption.consumer_kind.as_str())
                && existing.payload.get("memory_id").and_then(Value::as_str) == Some(memory_id)
                && existing
                    .payload
                    .get("object_version")
                    .and_then(Value::as_u64)
                    == Some(object_version)
                && existing
                    .payload
                    .get("content_digest")
                    .and_then(Value::as_str)
                    == Some(content_digest);
            let policy_ref = existing
                .payload
                .get("policy_decision_ref")
                .and_then(Value::as_str)
                .ok_or(ProjectMemoryUnavailable)?;
            if !matches || existing.sequence_no.is_none_or(|seq| seq <= consumer_seq) {
                return Err(ProjectMemoryUnavailable);
            }
            policy_allow(
                policy_ref,
                PROJECT_MEMORY_ADOPTION_TOOL,
                adoption.adoption_id,
            )?;
            return existing.sequence_no.ok_or(ProjectMemoryUnavailable);
        }
        if same_adoption.is_some() {
            return Err(ProjectMemoryUnavailable);
        }

        let as_of = chrono::Utc::now();
        let (record, _) = store
            .active_record(
                memory_id,
                publishing_goal,
                &self.event_log,
                approvals,
                environment,
                as_of,
            )
            .map_err(|_| ProjectMemoryUnavailable)?;
        let record = record.ok_or(ProjectMemoryUnavailable)?;
        if record.memory_id != memory_id
            || record.object_version != object_version
            || record.content_digest != content_digest
        {
            return Err(ProjectMemoryUnavailable);
        }
        self.event_log
            .ensure_memory_capacity(2)
            .map_err(|_| ProjectMemoryUnavailable)?;
        let policy_event_id = self
            .event_log
            .controller_id(
                &loop_run,
                &format!("{}:adoption:policy", adoption.adoption_id),
            )
            .map_err(|_| ProjectMemoryUnavailable)?;
        let policy_request = PolicyRequest {
            policy_event_id: policy_event_id.clone(),
            tool_id: PROJECT_MEMORY_ADOPTION_TOOL.into(),
            project_id: project,
            goal_id: goal,
            task_run_id: task_run,
            loop_run_id: loop_run.clone(),
            step_id: adoption.adoption_id.into(),
            correlation_id: loop_run.clone(),
            human_steering_mode: self.goal.human_steering_mode,
        };
        let registry =
            ToolRegistry::project_memory_adoption().map_err(|_| ProjectMemoryUnavailable)?;
        let gate = PolicyGate::new();
        let policy = gate.evaluate(&registry, &self.goal, &policy_request);
        let policy_seq = gate
            .record_decision(&mut self.event_log, &policy_request, &policy)
            .map_err(|_| ProjectMemoryUnavailable)?;
        if policy.decision != PolicyDecision::Allow {
            return Err(PolicyDenied {
                decision: policy.decision,
                reason: policy.reason,
                audit_seq: Some(policy_seq),
            });
        }
        let stored_id = self
            .event_log
            .controller_id(&loop_run, &format!("{}:adopted", adoption.adoption_id))
            .map_err(|_| ProjectMemoryUnavailable)?;
        let mut event = self
            .model_event(
                "memory_adopted",
                &stored_id,
                json!({
                    "adoption_id": adoption.adoption_id,
                    "retrieval_id": adoption.retrieval_id,
                    "memory_id": memory_id,
                    "object_version": object_version,
                    "content_digest": content_digest,
                    "policy_decision_ref": policy_event_id,
                    "consumer_event_ref": adoption.consumer_event_ref,
                    "consumer_kind": adoption.consumer_kind.as_str(),
                }),
            )
            .map_err(|_| ProjectMemoryUnavailable)?;
        event.step_id = match adoption.consumer_kind {
            MemoryConsumerKind::ModelInput => consumer.step_id.clone(),
            MemoryConsumerKind::LocalRecipe => local_recipe_step_id,
        };
        self.event_log
            .append(event)
            .map_err(|_| ProjectMemoryUnavailable)
    }
}
