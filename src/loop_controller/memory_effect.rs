use super::project_memory::{validate_local_recipe_consumer, LocalRecipeScope};
use super::*;
use crate::tool_registry::{PROJECT_MEMORY_ADOPTION_TOOL, PROJECT_MEMORY_RETRIEVAL_TOOL};
use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

const METRIC_SPEC_FROZEN_EVENT: &str = "memory_effect_metric_spec_frozen";
const EFFECT_EVALUATED_EVENT: &str = "memory_effect_evaluated";
const MAX_EFFECT_ADOPTIONS: usize = 32;
const MAX_EFFECT_OUTCOME_REFS: usize = 256;
const OUTCOME_EVENT_TYPES: &[&str] = &[
    "model_call_started",
    "model_call_completed",
    "model_call_failed",
    "tool_call_completed",
    "tool_call_failed",
    "model_action_verified",
    "model_action_failed",
    "verification_completed",
    "step_completed",
    "step_failed",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryMetricUnit {
    Count,
}

impl MemoryMetricUnit {
    fn as_str(self) -> &'static str {
        match self {
            Self::Count => "count",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryMetricDirection {
    HigherIsBetter,
    LowerIsBetter,
}

impl MemoryMetricDirection {
    fn as_str(self) -> &'static str {
        match self {
            Self::HigherIsBetter => "higher_is_better",
            Self::LowerIsBetter => "lower_is_better",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "higher_is_better" => Some(Self::HigherIsBetter),
            "lower_is_better" => Some(Self::LowerIsBetter),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryMetricWindow {
    pub start_offset_seconds: u64,
    pub end_offset_seconds: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProjectMemoryMetricSpec<'a> {
    pub metric_spec_id: &'a str,
    pub metric_spec_version: u32,
    pub unit: MemoryMetricUnit,
    pub direction: MemoryMetricDirection,
    pub threshold: u64,
    pub window: MemoryMetricWindow,
    pub outcome_event_type: &'a str,
    pub min_observations: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryEffectClassification {
    Favorable,
    Neutral,
    Harmful,
}

impl MemoryEffectClassification {
    fn as_str(self) -> &'static str {
        match self {
            Self::Favorable => "favorable",
            Self::Neutral => "neutral",
            Self::Harmful => "harmful",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryEffectAttributionScope {
    SingleAdoption,
    AdoptionGroup,
}

impl MemoryEffectAttributionScope {
    fn as_str(self) -> &'static str {
        match self {
            Self::SingleAdoption => "single_adoption",
            Self::AdoptionGroup => "adoption_group",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProjectMemoryEffectEvaluation<'a> {
    pub evaluation_id: &'a str,
    pub adoption_ids: &'a [&'a str],
    pub outcome_event_refs: &'a [&'a str],
    pub metric_spec_ref: &'a str,
    pub baseline_ref: Option<&'a str>,
    pub as_of: DateTime<Utc>,
}

struct ValidatedMetricSpec {
    direction: MemoryMetricDirection,
    threshold: u64,
    start_offset_seconds: u64,
    end_offset_seconds: u64,
    outcome_event_type: String,
    min_observations: u64,
}

struct EffectScope<'a> {
    project: &'a str,
    goal: &'a str,
    task_run: &'a str,
    loop_run: &'a str,
    attempt: &'a str,
}

impl EffectScope<'_> {
    fn matches_loop_event(&self, event: &EventEnvelope) -> bool {
        event.project_id.as_deref() == Some(self.project)
            && event.goal_id.as_deref() == Some(self.goal)
            && event.task_run_id.as_deref() == Some(self.task_run)
            && event.loop_run_id.as_deref() == Some(self.loop_run)
            && event.attempt_id.as_deref() == Some(self.attempt)
            && event.aggregate_type == "loop_run"
            && event.aggregate_id == self.loop_run
    }

    fn matches_run_event(&self, event: &EventEnvelope) -> bool {
        event.project_id.as_deref() == Some(self.project)
            && event.goal_id.as_deref() == Some(self.goal)
            && event.task_run_id.as_deref() == Some(self.task_run)
            && event.loop_run_id.as_deref() == Some(self.loop_run)
            && event.attempt_id.as_deref() == Some(self.attempt)
    }

    fn matches_policy(&self, event: &EventEnvelope, step: &str) -> bool {
        event.project_id.as_deref() == Some(self.project)
            && event.goal_id.as_deref() == Some(self.goal)
            && event.task_run_id.as_deref() == Some(self.task_run)
            && event.loop_run_id.as_deref() == Some(self.loop_run)
            && event.step_id.as_deref() == Some(step)
    }
}

fn effect_outcome_event_type_allowed(value: &str) -> bool {
    OUTCOME_EVENT_TYPES.contains(&value)
}

fn valid_effect_ref(value: &str) -> bool {
    !value.trim().is_empty() && value.len() <= 512
}

fn parse_metric_spec_ref(value: &str) -> Result<(String, u32), LoopControllerError> {
    let invalid = LoopControllerError::MemoryQueryScopeMismatch;
    if !valid_effect_ref(value) {
        return Err(invalid);
    }
    let (id, version) = value
        .split_once("@v")
        .ok_or(LoopControllerError::MemoryQueryScopeMismatch)?;
    if !crate::memory_store::valid_memory_id(id) || version.is_empty() || version.len() > 10 {
        return Err(LoopControllerError::MemoryQueryScopeMismatch);
    }
    let version_text = version;
    let version: u32 = version_text
        .parse()
        .map_err(|_| LoopControllerError::MemoryQueryScopeMismatch)?;
    if version == 0 || version.to_string() != version_text {
        return Err(LoopControllerError::MemoryQueryScopeMismatch);
    }
    Ok((id.to_owned(), version))
}

fn find_unique_event<'a>(
    events: &'a [EventEnvelope],
    event_id: &str,
) -> Result<&'a EventEnvelope, LoopControllerError> {
    let mut found = events.iter().filter(|event| event.event_id == event_id);
    let event = found
        .next()
        .ok_or(LoopControllerError::ProjectMemoryEffectUnavailable)?;
    if found.next().is_some() {
        return Err(LoopControllerError::ProjectMemoryEffectUnavailable);
    }
    Ok(event)
}

fn require_policy_allow(
    events: &[EventEnvelope],
    scope: &EffectScope<'_>,
    event_id: &str,
    tool: &str,
    step: &str,
) -> Result<u64, LoopControllerError> {
    let event = find_unique_event(events, event_id)?;
    if event.event_type != "policy_decision"
        || !scope.matches_policy(event, step)
        || event.payload.get("tool_id").and_then(Value::as_str) != Some(tool)
        || event.payload.get("decision").and_then(Value::as_str) != Some("allow")
    {
        return Err(LoopControllerError::ProjectMemoryEffectUnavailable);
    }
    event
        .sequence_no
        .ok_or(LoopControllerError::ProjectMemoryEffectUnavailable)
}

fn parse_event_time(event: &EventEnvelope) -> Result<DateTime<Utc>, LoopControllerError> {
    DateTime::parse_from_rfc3339(&event.occurred_at)
        .map(|value| value.with_timezone(&Utc))
        .map_err(|_| LoopControllerError::ProjectMemoryEffectUnavailable)
}

fn metric_spec_digest(spec: &ProjectMemoryMetricSpec<'_>) -> String {
    let canonical = format!(
        "steerbox.memory.metric_spec.v1\nmetric_spec_id={}\nmetric_spec_version={}\nunit={}\ndirection={}\nthreshold={}\nwindow_anchor=latest_adoption\nwindow_start_offset_seconds={}\nwindow_end_offset_seconds={}\noutcome_event_type={}\nmin_observations={}\n",
        spec.metric_spec_id,
        spec.metric_spec_version,
        spec.unit.as_str(),
        spec.direction.as_str(),
        spec.threshold,
        spec.window.start_offset_seconds,
        spec.window.end_offset_seconds,
        spec.outcome_event_type,
        spec.min_observations,
    );
    format!("sha256:{:x}", Sha256::digest(canonical.as_bytes()))
}

fn metric_spec_payload(spec: &ProjectMemoryMetricSpec<'_>) -> Value {
    json!({
        "metric_spec_id": spec.metric_spec_id,
        "metric_spec_version": spec.metric_spec_version,
        "metric_spec_digest": metric_spec_digest(spec),
        "unit": spec.unit.as_str(),
        "direction": spec.direction.as_str(),
        "threshold": spec.threshold,
        "window": {
            "anchor": "latest_adoption",
            "start_offset_seconds": spec.window.start_offset_seconds,
            "end_offset_seconds": spec.window.end_offset_seconds,
        },
        "outcome_event_type": spec.outcome_event_type,
        "min_observations": spec.min_observations,
    })
}

fn parse_frozen_metric_spec(
    event: &EventEnvelope,
) -> Result<ValidatedMetricSpec, LoopControllerError> {
    use LoopControllerError::{ProjectMemoryEffectSpecUnsupported, ProjectMemoryEffectUnavailable};
    let payload = event
        .payload
        .as_object()
        .ok_or(ProjectMemoryEffectUnavailable)?;
    let id = payload
        .get("metric_spec_id")
        .and_then(Value::as_str)
        .filter(|value| crate::memory_store::valid_memory_id(value))
        .ok_or(ProjectMemoryEffectUnavailable)?;
    let version = payload
        .get("metric_spec_version")
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .filter(|value| *value >= 1)
        .ok_or(ProjectMemoryEffectSpecUnsupported)?;
    let unit = payload
        .get("unit")
        .and_then(Value::as_str)
        .ok_or(ProjectMemoryEffectUnavailable)?;
    if unit != "count" {
        return Err(ProjectMemoryEffectSpecUnsupported);
    }
    let direction = MemoryMetricDirection::parse(
        payload
            .get("direction")
            .and_then(Value::as_str)
            .ok_or(ProjectMemoryEffectUnavailable)?,
    )
    .ok_or(ProjectMemoryEffectSpecUnsupported)?;
    let threshold = payload
        .get("threshold")
        .and_then(Value::as_u64)
        .ok_or(ProjectMemoryEffectUnavailable)?;
    let window = payload
        .get("window")
        .and_then(Value::as_object)
        .ok_or(ProjectMemoryEffectUnavailable)?;
    if window.get("anchor").and_then(Value::as_str) != Some("latest_adoption") {
        return Err(ProjectMemoryEffectSpecUnsupported);
    }
    let start_offset_seconds = window
        .get("start_offset_seconds")
        .and_then(Value::as_u64)
        .ok_or(ProjectMemoryEffectUnavailable)?;
    let end_offset_seconds = window
        .get("end_offset_seconds")
        .and_then(Value::as_u64)
        .ok_or(ProjectMemoryEffectUnavailable)?;
    if start_offset_seconds > end_offset_seconds
        || i64::try_from(start_offset_seconds).is_err()
        || i64::try_from(end_offset_seconds).is_err()
    {
        return Err(ProjectMemoryEffectSpecUnsupported);
    }
    let outcome_event_type = payload
        .get("outcome_event_type")
        .and_then(Value::as_str)
        .ok_or(ProjectMemoryEffectUnavailable)?;
    if !effect_outcome_event_type_allowed(outcome_event_type) {
        return Err(ProjectMemoryEffectSpecUnsupported);
    }
    let min_observations = payload
        .get("min_observations")
        .and_then(Value::as_u64)
        .ok_or(ProjectMemoryEffectUnavailable)?;
    let digest = payload
        .get("metric_spec_digest")
        .and_then(Value::as_str)
        .ok_or(ProjectMemoryEffectUnavailable)?;
    let expected = metric_spec_digest(&ProjectMemoryMetricSpec {
        metric_spec_id: id,
        metric_spec_version: version,
        unit: MemoryMetricUnit::Count,
        direction,
        threshold,
        window: MemoryMetricWindow {
            start_offset_seconds,
            end_offset_seconds,
        },
        outcome_event_type,
        min_observations,
    });
    if digest != expected {
        return Err(ProjectMemoryEffectUnavailable);
    }
    Ok(ValidatedMetricSpec {
        direction,
        threshold,
        start_offset_seconds,
        end_offset_seconds,
        outcome_event_type: outcome_event_type.to_owned(),
        min_observations,
    })
}

fn validate_adoption_key_uniqueness(
    events: &[EventEnvelope],
    scope: &EffectScope<'_>,
) -> Result<(), LoopControllerError> {
    use LoopControllerError::ProjectMemoryEffectUnavailable as Unavailable;
    let mut adoption_ids = BTreeSet::new();
    let mut keys = BTreeSet::new();
    for event in events {
        if event.event_type != "memory_adopted" || !scope.matches_loop_event(event) {
            continue;
        }
        let payload = event.payload.as_object().ok_or(Unavailable)?;
        let adoption_id = payload
            .get("adoption_id")
            .and_then(Value::as_str)
            .filter(|value| crate::memory_store::valid_memory_id(value))
            .ok_or(Unavailable)?;
        let consumer_event_ref = payload
            .get("consumer_event_ref")
            .and_then(Value::as_str)
            .filter(|value| valid_effect_ref(value))
            .ok_or(Unavailable)?;
        let memory_id = payload
            .get("memory_id")
            .and_then(Value::as_str)
            .filter(|value| crate::memory_store::valid_memory_id(value))
            .ok_or(Unavailable)?;
        let object_version = payload
            .get("object_version")
            .and_then(Value::as_u64)
            .ok_or(Unavailable)?;
        if !adoption_ids.insert(adoption_id.to_owned()) {
            return Err(Unavailable);
        }
        if !keys.insert((
            consumer_event_ref.to_owned(),
            memory_id.to_owned(),
            object_version,
        )) {
            return Err(Unavailable);
        }
    }
    Ok(())
}

fn validate_historical_adoption(
    events: &[EventEnvelope],
    scope: &EffectScope<'_>,
    adoption_id: &str,
    adoption: &EventEnvelope,
    goal: &crate::domain::GoalContract,
    tool_call_store: Option<&crate::tool_call_store::ToolCallRecordStore>,
) -> Result<(), LoopControllerError> {
    use LoopControllerError::ProjectMemoryEffectUnavailable as Unavailable;
    let adoption_seq = adoption.sequence_no.ok_or(Unavailable)?;
    if adoption.event_type != "memory_adopted" || !scope.matches_loop_event(adoption) {
        return Err(Unavailable);
    }
    let payload = adoption.payload.as_object().ok_or(Unavailable)?;
    if payload.get("adoption_id").and_then(Value::as_str) != Some(adoption_id) {
        return Err(Unavailable);
    }
    let retrieval_id = payload
        .get("retrieval_id")
        .and_then(Value::as_str)
        .filter(|value| crate::memory_store::valid_memory_id(value))
        .ok_or(Unavailable)?;
    let memory_id = payload
        .get("memory_id")
        .and_then(Value::as_str)
        .filter(|value| crate::memory_store::valid_memory_id(value))
        .ok_or(Unavailable)?;
    let object_version = payload
        .get("object_version")
        .and_then(Value::as_u64)
        .ok_or(Unavailable)?;
    let content_digest = payload
        .get("content_digest")
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or(Unavailable)?;
    let consumer_kind = payload
        .get("consumer_kind")
        .and_then(Value::as_str)
        .ok_or(Unavailable)?;
    if !matches!(consumer_kind, "model_input" | "local_recipe") {
        return Err(Unavailable);
    }
    let consumer_event_ref = payload
        .get("consumer_event_ref")
        .and_then(Value::as_str)
        .filter(|value| valid_effect_ref(value))
        .ok_or(Unavailable)?;
    let policy_decision_ref = payload
        .get("policy_decision_ref")
        .and_then(Value::as_str)
        .filter(|value| valid_effect_ref(value))
        .ok_or(Unavailable)?;

    let mut requested = None;
    let mut filtered = None;
    let mut used = None;
    for event in events {
        if event.payload.get("retrieval_id").and_then(Value::as_str) != Some(retrieval_id) {
            continue;
        }
        if !matches!(
            event.event_type.as_str(),
            "memory_retrieval_requested" | "memory_retrieval_filtered" | "memory_retrieval_used"
        ) {
            continue;
        }
        if !scope.matches_loop_event(event) {
            return Err(Unavailable);
        }
        let slot = match event.event_type.as_str() {
            "memory_retrieval_requested" => &mut requested,
            "memory_retrieval_filtered" => &mut filtered,
            _ => &mut used,
        };
        if slot.replace(event).is_some() {
            return Err(Unavailable);
        }
    }
    let requested = requested.ok_or(Unavailable)?;
    let filtered = filtered.ok_or(Unavailable)?;
    let used = used.ok_or(Unavailable)?;
    let requested_seq = requested.sequence_no.ok_or(Unavailable)?;
    let filtered_seq = filtered.sequence_no.ok_or(Unavailable)?;
    let used_seq = used.sequence_no.ok_or(Unavailable)?;
    if requested_seq >= filtered_seq || filtered_seq >= used_seq {
        return Err(Unavailable);
    }
    let retrieval_policy = requested
        .payload
        .get("policy_event_id")
        .and_then(Value::as_str)
        .ok_or(Unavailable)?;
    let retrieval_policy_seq = require_policy_allow(
        events,
        scope,
        retrieval_policy,
        PROJECT_MEMORY_RETRIEVAL_TOOL,
        retrieval_id,
    )?;
    if retrieval_policy_seq >= requested_seq {
        return Err(Unavailable);
    }
    if filtered.payload.get("outcome").and_then(Value::as_str) != Some("hit")
        || used.payload.get("usage").and_then(Value::as_str) != Some("returned_metadata_only")
    {
        return Err(Unavailable);
    }
    if used.payload.get("memory_id").and_then(Value::as_str) != Some(memory_id)
        || used.payload.get("object_version").and_then(Value::as_u64) != Some(object_version)
        || used.payload.get("content_digest").and_then(Value::as_str) != Some(content_digest)
    {
        return Err(Unavailable);
    }

    let consumer = find_unique_event(events, consumer_event_ref)?;
    let consumer_seq = consumer.sequence_no.ok_or(Unavailable)?;
    match consumer_kind {
        "model_input" => {
            if consumer.event_type != "model_call_started"
                || !scope.matches_loop_event(consumer)
                || consumer_seq <= used_seq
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
                return Err(Unavailable);
            }
        }
        "local_recipe" => {
            if consumer_seq <= used_seq {
                return Err(Unavailable);
            }
            let provenance_scope = LocalRecipeScope {
                project_id: scope.project,
                goal_id: scope.goal,
                task_run_id: scope.task_run,
                loop_run_id: scope.loop_run,
                attempt_id: scope.attempt,
            };
            let step_id = validate_local_recipe_consumer(
                events,
                &provenance_scope,
                consumer,
                goal,
                tool_call_store,
            )
            .map_err(|_| Unavailable)?;
            if adoption.step_id.as_deref() != Some(step_id.as_str()) {
                return Err(Unavailable);
            }
        }
        _ => return Err(Unavailable),
    }
    if adoption_seq <= consumer_seq {
        return Err(Unavailable);
    }
    let adoption_policy_seq = require_policy_allow(
        events,
        scope,
        policy_decision_ref,
        PROJECT_MEMORY_ADOPTION_TOOL,
        adoption_id,
    )?;
    if adoption_policy_seq >= adoption_seq {
        return Err(Unavailable);
    }
    Ok(())
}

fn classify_observed(
    direction: MemoryMetricDirection,
    threshold: u64,
    value: u64,
) -> MemoryEffectClassification {
    match direction {
        MemoryMetricDirection::HigherIsBetter => {
            if value > threshold {
                MemoryEffectClassification::Favorable
            } else if value == threshold {
                MemoryEffectClassification::Neutral
            } else {
                MemoryEffectClassification::Harmful
            }
        }
        MemoryMetricDirection::LowerIsBetter => {
            if value < threshold {
                MemoryEffectClassification::Favorable
            } else if value == threshold {
                MemoryEffectClassification::Neutral
            } else {
                MemoryEffectClassification::Harmful
            }
        }
    }
}

fn payload_string_set(payload: &Value, field: &str) -> Option<BTreeSet<String>> {
    let values = payload.get(field)?.as_array()?;
    let mut set = BTreeSet::new();
    for value in values {
        set.insert(value.as_str()?.to_owned());
    }
    Some(set)
}

fn baseline_matches(payload: &Value, baseline_ref: Option<&str>) -> bool {
    match (payload.get("baseline_ref"), baseline_ref) {
        (None, None) | (Some(Value::Null), None) => true,
        (Some(Value::String(stored)), Some(expected)) => stored == expected,
        _ => false,
    }
}

fn effect_key_matches(
    payload: &Value,
    adoption_ids: &BTreeSet<String>,
    metric_spec_ref: &str,
    baseline_ref: Option<&str>,
) -> bool {
    payload.get("metric_spec_ref").and_then(Value::as_str) == Some(metric_spec_ref)
        && baseline_matches(payload, baseline_ref)
        && payload_string_set(payload, "adoption_ids").is_some_and(|stored| &stored == adoption_ids)
}

impl ReadOnlyLoopController {
    /// Trusted host records an immutable, versioned metric specification before
    /// any adoption it will evaluate. No model-facing tool or memory mutation.
    pub fn freeze_project_memory_metric_spec(
        &mut self,
        spec: &ProjectMemoryMetricSpec<'_>,
    ) -> Result<u64, LoopControllerError> {
        let writer = self
            .event_log
            .try_scoped_writer()
            .map_err(|_| LoopControllerError::ProjectMemoryEffectUnavailable)?;
        let previous = self.event_log.swap_writer(writer);
        let result = self.freeze_project_memory_metric_spec_locked(spec);
        self.event_log.restore_writer(previous);
        result
    }

    fn freeze_project_memory_metric_spec_locked(
        &mut self,
        spec: &ProjectMemoryMetricSpec<'_>,
    ) -> Result<u64, LoopControllerError> {
        use LoopControllerError::{
            MemoryQueryScopeMismatch, ProjectMemoryEffectSpecUnsupported,
            ProjectMemoryEffectUnavailable,
        };
        self.prepare_action()?;
        if !crate::memory_store::valid_memory_id(spec.metric_spec_id) {
            return Err(MemoryQueryScopeMismatch);
        }
        if spec.metric_spec_version == 0
            || !effect_outcome_event_type_allowed(spec.outcome_event_type)
            || spec.window.start_offset_seconds > spec.window.end_offset_seconds
            || i64::try_from(spec.window.start_offset_seconds).is_err()
            || i64::try_from(spec.window.end_offset_seconds).is_err()
        {
            return Err(ProjectMemoryEffectSpecUnsupported);
        }
        let project = self.goal.project_id.clone();
        let goal = self.goal.goal_id.clone();
        let loop_run = self.loop_run.loop_run_id.clone();
        let task_run = self.task_run.task_run_id.clone();
        let attempt = self
            .task_run
            .current_attempt_id
            .clone()
            .ok_or(ProjectMemoryEffectUnavailable)?;
        let events = self
            .event_log
            .read_all()
            .map_err(|_| ProjectMemoryEffectUnavailable)?;
        let scope = EffectScope {
            project: &project,
            goal: &goal,
            task_run: &task_run,
            loop_run: &loop_run,
            attempt: &attempt,
        };
        let payload = metric_spec_payload(spec);
        let mut matching = Vec::new();
        for event in &events {
            if event.event_type != METRIC_SPEC_FROZEN_EVENT
                || event.project_id.as_deref() != Some(project.as_str())
            {
                continue;
            }
            if event.payload.get("metric_spec_id").and_then(Value::as_str)
                != Some(spec.metric_spec_id)
                || event
                    .payload
                    .get("metric_spec_version")
                    .and_then(Value::as_u64)
                    != Some(u64::from(spec.metric_spec_version))
            {
                continue;
            }
            matching.push(event);
        }
        if matching.len() > 1 {
            return Err(ProjectMemoryEffectSpecUnsupported);
        }
        if let Some(existing) = matching.first().copied() {
            if !scope.matches_loop_event(existing) || existing.payload != payload {
                return Err(ProjectMemoryEffectSpecUnsupported);
            }
            return existing.sequence_no.ok_or(ProjectMemoryEffectUnavailable);
        }
        self.event_log
            .ensure_memory_capacity(1)
            .map_err(|_| ProjectMemoryEffectUnavailable)?;
        let stored_id = self
            .event_log
            .controller_id(
                &loop_run,
                &format!(
                    "memory-effect-spec:{}:v{}",
                    spec.metric_spec_id, spec.metric_spec_version
                ),
            )
            .map_err(|_| ProjectMemoryEffectUnavailable)?;
        let event = self
            .model_event(METRIC_SPEC_FROZEN_EVENT, &stored_id, payload)
            .map_err(|_| ProjectMemoryEffectUnavailable)?;
        self.event_log
            .append(event)
            .map_err(|_| ProjectMemoryEffectUnavailable)
    }

    /// Trusted host records an observed-only effect evaluation over already
    /// persisted adoption and outcome evidence. `evaluation.as_of` is trusted
    /// host business time; this API does not read a wall clock and the host must
    /// not evaluate before the declared window has actually closed. No prompt
    /// injection, memory mutation, authorization, or paired baseline comparison
    /// is performed.
    pub fn record_project_memory_effect(
        &mut self,
        evaluation: &ProjectMemoryEffectEvaluation<'_>,
    ) -> Result<u64, LoopControllerError> {
        let writer = self
            .event_log
            .try_scoped_writer()
            .map_err(|_| LoopControllerError::ProjectMemoryEffectUnavailable)?;
        let previous = self.event_log.swap_writer(writer);
        let result = self.record_project_memory_effect_locked(evaluation);
        self.event_log.restore_writer(previous);
        result
    }

    fn record_project_memory_effect_locked(
        &mut self,
        evaluation: &ProjectMemoryEffectEvaluation<'_>,
    ) -> Result<u64, LoopControllerError> {
        use LoopControllerError::{
            MemoryQueryScopeMismatch, ProjectMemoryEffectComparisonUnsupported,
            ProjectMemoryEffectSpecUnsupported, ProjectMemoryEffectUnavailable as Unavailable,
        };
        self.prepare_action()?;
        if evaluation.baseline_ref.is_some() {
            return Err(ProjectMemoryEffectComparisonUnsupported);
        }
        if !crate::memory_store::valid_memory_id(evaluation.evaluation_id)
            || evaluation.adoption_ids.is_empty()
            || evaluation.adoption_ids.len() > MAX_EFFECT_ADOPTIONS
            || evaluation.outcome_event_refs.len() > MAX_EFFECT_OUTCOME_REFS
        {
            return Err(MemoryQueryScopeMismatch);
        }
        let mut adoption_ids = BTreeSet::new();
        for id in evaluation.adoption_ids {
            if !crate::memory_store::valid_memory_id(id) || !adoption_ids.insert((*id).to_owned()) {
                return Err(MemoryQueryScopeMismatch);
            }
        }
        let mut outcome_refs = BTreeSet::new();
        for reference in evaluation.outcome_event_refs {
            if !valid_effect_ref(reference) || !outcome_refs.insert((*reference).to_owned()) {
                return Err(MemoryQueryScopeMismatch);
            }
        }
        let (spec_id, spec_version) = parse_metric_spec_ref(evaluation.metric_spec_ref)?;
        let project = self.goal.project_id.clone();
        let goal = self.goal.goal_id.clone();
        let loop_run = self.loop_run.loop_run_id.clone();
        let task_run = self.task_run.task_run_id.clone();
        let attempt = self
            .task_run
            .current_attempt_id
            .clone()
            .ok_or(Unavailable)?;
        let events = self.event_log.read_all().map_err(|_| Unavailable)?;
        let scope = EffectScope {
            project: &project,
            goal: &goal,
            task_run: &task_run,
            loop_run: &loop_run,
            attempt: &attempt,
        };

        let spec_events: Vec<_> = events
            .iter()
            .filter(|event| {
                event.event_type == METRIC_SPEC_FROZEN_EVENT
                    && event.project_id.as_deref() == Some(project.as_str())
                    && event.payload.get("metric_spec_id").and_then(Value::as_str)
                        == Some(spec_id.as_str())
                    && event
                        .payload
                        .get("metric_spec_version")
                        .and_then(Value::as_u64)
                        == Some(u64::from(spec_version))
            })
            .collect();
        if spec_events.len() != 1 || !scope.matches_loop_event(spec_events[0]) {
            return Err(Unavailable);
        }
        let spec_event = spec_events[0];
        let spec = parse_frozen_metric_spec(spec_event)?;
        let spec_seq = spec_event.sequence_no.ok_or(Unavailable)?;
        validate_adoption_key_uniqueness(&events, &scope)?;

        let mut max_adoption_seq = 0_u64;
        let mut anchor_time = None;
        for adoption_id in &adoption_ids {
            let mut found = None;
            for event in &events {
                if event.event_type != "memory_adopted"
                    || event.payload.get("adoption_id").and_then(Value::as_str)
                        != Some(adoption_id.as_str())
                {
                    continue;
                }
                if !scope.matches_loop_event(event) || found.replace(event).is_some() {
                    return Err(Unavailable);
                }
            }
            let adoption = found.ok_or(Unavailable)?;
            validate_historical_adoption(
                &events,
                &scope,
                adoption_id,
                adoption,
                &self.goal,
                self.tool_call_store.as_ref(),
            )?;
            let adoption_seq = adoption.sequence_no.ok_or(Unavailable)?;
            if spec_seq >= adoption_seq {
                return Err(Unavailable);
            }
            if adoption_seq > max_adoption_seq {
                max_adoption_seq = adoption_seq;
                anchor_time = Some(parse_event_time(adoption)?);
            }
        }
        let anchor_time = anchor_time.ok_or(Unavailable)?;
        if evaluation.as_of < anchor_time {
            return Err(Unavailable);
        }
        let start_offset = i64::try_from(spec.start_offset_seconds)
            .map_err(|_| ProjectMemoryEffectSpecUnsupported)?;
        let end_offset = i64::try_from(spec.end_offset_seconds)
            .map_err(|_| ProjectMemoryEffectSpecUnsupported)?;
        let window_start = anchor_time
            .checked_add_signed(Duration::seconds(start_offset))
            .ok_or(Unavailable)?;
        let window_end = anchor_time
            .checked_add_signed(Duration::seconds(end_offset))
            .ok_or(Unavailable)?;

        for reference in &outcome_refs {
            let event = find_unique_event(&events, reference)?;
            if !scope.matches_run_event(event) || event.event_type != spec.outcome_event_type {
                return Err(Unavailable);
            }
            let sequence = event.sequence_no.ok_or(Unavailable)?;
            if sequence <= max_adoption_seq {
                return Err(Unavailable);
            }
            let occurred_at = parse_event_time(event)?;
            if occurred_at < window_start
                || occurred_at > window_end
                || occurred_at > evaluation.as_of
            {
                return Err(Unavailable);
            }
        }

        let mut observed_value = None;
        let mut classification = None;
        let (status, reason_code) = if evaluation.as_of < window_end {
            ("inconclusive", "window_not_closed")
        } else {
            let mut complete = BTreeSet::new();
            for event in &events {
                if !scope.matches_run_event(event) || event.event_type != spec.outcome_event_type {
                    continue;
                }
                let sequence = event.sequence_no.ok_or(Unavailable)?;
                if sequence <= max_adoption_seq {
                    continue;
                }
                let occurred_at = parse_event_time(event)?;
                if occurred_at >= window_start && occurred_at <= window_end {
                    complete.insert(event.event_id.clone());
                }
            }
            if !outcome_refs.is_subset(&complete) {
                return Err(Unavailable);
            }
            if outcome_refs != complete {
                ("inconclusive", "outcome_evidence_incomplete")
            } else {
                let count = u64::try_from(complete.len()).map_err(|_| Unavailable)?;
                observed_value = Some(count);
                if count < spec.min_observations {
                    ("inconclusive", "insufficient_observations")
                } else {
                    classification = Some(classify_observed(spec.direction, spec.threshold, count));
                    ("observed", "observed")
                }
            }
        };
        let attribution_scope = if adoption_ids.len() == 1 {
            MemoryEffectAttributionScope::SingleAdoption
        } else {
            MemoryEffectAttributionScope::AdoptionGroup
        };
        let adoption_ids_set = adoption_ids.clone();
        let adoption_ids: Vec<String> = adoption_ids.into_iter().collect();
        let outcome_event_refs: Vec<String> = outcome_refs.into_iter().collect();
        let mut payload = json!({
            "evaluation_id": evaluation.evaluation_id,
            "adoption_ids": adoption_ids,
            "outcome_event_refs": outcome_event_refs,
            "metric_spec_ref": evaluation.metric_spec_ref,
            "attribution_scope": attribution_scope.as_str(),
            "status": status,
            "reason_code": reason_code,
        });
        if let Some(value) = observed_value {
            payload["observed_value"] = json!(value);
        }
        if let Some(classification) = classification {
            payload["classification"] = json!(classification.as_str());
        }

        let mut key_match = None;
        let mut same_evaluation_id = None;
        for event in &events {
            if event.event_type != EFFECT_EVALUATED_EVENT
                || event.project_id.as_deref() != Some(project.as_str())
            {
                continue;
            }
            let same_scope = scope.matches_loop_event(event);
            if event.payload.get("evaluation_id").and_then(Value::as_str)
                == Some(evaluation.evaluation_id)
                && (!same_scope || same_evaluation_id.replace(event).is_some())
            {
                return Err(Unavailable);
            }
            if same_scope
                && effect_key_matches(
                    &event.payload,
                    &adoption_ids_set,
                    evaluation.metric_spec_ref,
                    evaluation.baseline_ref,
                )
                && key_match.replace(event).is_some()
            {
                return Err(Unavailable);
            }
        }
        if let Some(existing) = key_match {
            if same_evaluation_id.is_some_and(|event| event.event_id != existing.event_id)
                || existing.payload != payload
            {
                return Err(Unavailable);
            }
            return existing.sequence_no.ok_or(Unavailable);
        }
        if same_evaluation_id.is_some() {
            return Err(Unavailable);
        }
        self.event_log
            .ensure_memory_capacity(1)
            .map_err(|_| Unavailable)?;
        let stored_id = self
            .event_log
            .controller_id(
                &loop_run,
                &format!("memory-effect:{}", evaluation.evaluation_id),
            )
            .map_err(|_| Unavailable)?;
        let mut event = self
            .model_event(EFFECT_EVALUATED_EVENT, &stored_id, payload)
            .map_err(|_| Unavailable)?;
        event.occurred_at = evaluation.as_of.to_rfc3339();
        self.event_log.append(event).map_err(|_| Unavailable)
    }
}
