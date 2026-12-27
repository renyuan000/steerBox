use super::*;
use crate::memory_record::MemoryApplicability;
use crate::tool_registry::PROJECT_MEMORY_RETRIEVAL_TOOL;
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
}
