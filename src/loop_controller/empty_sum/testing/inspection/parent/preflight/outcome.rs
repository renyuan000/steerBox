//! Journal one provider outcome for a replay-checked P13 start. No terminal or settlement here.
use crate::domain::{repair_claim::RepairClaim, EventEnvelope};
use crate::loop_controller::{empty_sum::digest, model_call_failure_metadata, source_patch};
use crate::model_adapter::ModelAdapterError;
use crate::model_call_store::ModelCallStore;
use crate::model_contracts::{
    ModelCallFailureRecord, ModelCallRecord, MODEL_CALL_FAILURE_SCHEMA_VERSION,
};
use crate::provider_adapter::{ProviderErrorClass, ProviderResponse, ProviderUsage};
use chrono::{DateTime, Utc};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Start<'a> {
    schema: &'a str,
    dispatch_sequence: u64,
    review_sha256: &'a str,
    input_hash: &'a str,
    reported_token_limit: u64,
    model_call_id: &'a str,
    provider_id: &'a str,
    endpoint_id: &'a str,
    model_id: &'a str,
    route_decision_id: &'a str,
    resolved_prompt_pack_id: &'a str,
}

fn binding(event: &EventEnvelope) -> Option<Start<'_>> {
    event.payload.as_object()?;
    let payload = Start::deserialize(&event.payload).ok()?;
    let root = RepairClaim::call_root(payload.model_call_id)?;
    let intent = payload.route_decision_id.strip_prefix("route:")?;
    let occurred = DateTime::parse_from_rfc3339(&event.occurred_at).ok()?;
    let recorded = DateTime::parse_from_rfc3339(&event.recorded_at).ok()?;
    if event.schema_version != 1
        || event.event_type != "model_call_started"
        || event.event_id != format!("{root}:repair:model_started")
        || event.aggregate_type != "task_run"
        || event.aggregate_id != root
        || event.correlation_id != root
        || event.task_run_id.as_deref()? != root
        || event.project_id.as_deref()?.trim().is_empty()
        || !source_patch::valid_key(event.task_id.as_deref()?)
        || event.attempt_id.as_deref()? != format!("{root}:attempt:2")
        || event.loop_run_id.is_some()
        || event.step_id.is_some()
        || event.goal_id.is_some()
        || event.portfolio_id.is_some()
        || event.causation_id.is_some()
        || event.producer != "steerbox-runtime"
        || event.redaction_class != "summary"
        || occurred.offset().local_minus_utc() != 0
        || recorded.offset().local_minus_utc() != 0
        || occurred > recorded
        || recorded > Utc::now()
        || payload.schema != "empty-sum-v1:repair-call:1"
        || payload.dispatch_sequence == 0
        || payload.dispatch_sequence >= event.sequence_no?
        || payload.reported_token_limit == 0
        || payload.endpoint_id != format!("foreground:{}", payload.model_id)
        || payload.resolved_prompt_pack_id != format!("empty-sum-v1:repair:{intent}")
    {
        return None;
    }
    for hash in [intent, payload.review_sha256, payload.input_hash] {
        crate::workspace_snapshot::validate_content_hash(hash).ok()?;
        if hash.bytes().any(|b| b.is_ascii_uppercase()) {
            return None;
        }
    }
    // Match the local reservation's identifier restrictions before copying labels.
    for id in [payload.provider_id, payload.endpoint_id, payload.model_id] {
        if id.len() > 128
            || !id.split(':').all(|part| {
                let lower = part.to_ascii_lowercase();
                part.as_bytes()
                    .first()
                    .is_some_and(u8::is_ascii_alphanumeric)
                    && !matches!(
                        lower.as_str(),
                        "env" | "keychain" | "secret-ref" | "http" | "https"
                    )
                    && !["sk-", "pk-", "rk-"].iter().any(|p| lower.starts_with(p))
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            })
            || crate::redaction::redact_text(id).ok()? != id
        {
            return None;
        }
    }
    Some(payload)
}

pub(super) fn record(
    store: &ModelCallStore,
    start: &EventEnvelope,
    response: &Result<ProviderResponse, (ProviderErrorClass, Option<ProviderUsage>)>,
) -> Option<()> {
    let call = binding(start)?;
    let task = start.task_id.as_ref()?;
    let root = start.task_run_id.as_ref()?;
    let ended = Utc::now().to_rfc3339();
    let usage = match response {
        Ok(reply) => reply.usage.as_ref(),
        Err((_, usage)) => usage.as_ref(),
    };
    let input_tokens = usage.and_then(|u| u.prompt_tokens);
    let output_tokens = usage.and_then(|u| u.completion_tokens);
    let reported_total_tokens = usage.and_then(|u| u.total_tokens);
    let reasoning_tokens = usage.and_then(|u| u.reasoning_tokens);
    let cache_read_tokens = usage.and_then(|u| u.cache_read_tokens);
    let cache_write_tokens = usage.and_then(|u| u.cache_write_tokens);
    match response {
        Ok(reply) => store.append(&ModelCallRecord {
            model_call_id: call.model_call_id.into(),
            task_id: task.clone(),
            task_run_id: root.clone(),
            agent_role: "repair".into(),
            provider_id: call.provider_id.into(),
            endpoint_id: call.endpoint_id.into(),
            model_id: call.model_id.into(),
            route_decision_id: call.route_decision_id.into(),
            resolved_prompt_pack_id: call.resolved_prompt_pack_id.into(),
            input_context_hash: call.input_hash.into(),
            output_artifact_ref: digest(reply.text.as_bytes()),
            latency_ms: None,
            input_tokens,
            output_tokens,
            reported_total_tokens,
            reasoning_tokens,
            cache_read_tokens,
            cache_write_tokens,
            estimated_cost: None,
            streaming: false,
            finish_reason: "response_received".into(),
            tool_call_count: 0,
            verification_status: "not_run".into(),
            error_class: None,
            started_at: start.occurred_at.clone(),
            completed_at: Some(ended.clone()),
            created_at: ended,
        }),
        Err((class, _)) => {
            let (stage, category) =
                model_call_failure_metadata(&ModelAdapterError::Provider { class: *class });
            store.append_failure(&ModelCallFailureRecord {
                schema_version: MODEL_CALL_FAILURE_SCHEMA_VERSION,
                model_call_id: call.model_call_id.into(),
                task_id: task.clone(),
                task_run_id: root.clone(),
                agent_role: "repair".into(),
                provider_id: call.provider_id.into(),
                endpoint_id: call.endpoint_id.into(),
                model_id: call.model_id.into(),
                route_decision_id: call.route_decision_id.into(),
                resolved_prompt_pack_id: call.resolved_prompt_pack_id.into(),
                started_at: start.occurred_at.clone(),
                ended_at: ended,
                failure_stage: stage.into(),
                failure_class: category.into(),
                input_context_hash: Some(call.input_hash.into()),
                output_artifact_ref: None,
                finish_reason: None,
                input_tokens,
                output_tokens,
                reported_total_tokens,
                reasoning_tokens,
                cache_read_tokens,
                cache_write_tokens,
                estimated_cost: None,
            })
        }
    }
    .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn start() -> EventEnvelope {
        let root = format!("p13-{}", "a".repeat(64));
        let intent = digest(b"intent");
        let mut event = EventEnvelope::new(
            "task_run",
            format!("{root}:repair:model_started"),
            "model_call_started",
            &root,
            &root,
            json!({
                "schema":"empty-sum-v1:repair-call:1", "dispatch_sequence":7,
                "review_sha256":digest(b"review"), "input_hash":digest(b"input"),
                "reported_token_limit":500, "model_call_id":format!("call-{root}-repair-step-1"),
                "provider_id":"relay", "endpoint_id":"foreground:fixture", "model_id":"fixture",
                "route_decision_id":format!("route:{intent}"),
                "resolved_prompt_pack_id":format!("empty-sum-v1:repair:{intent}"),
            }),
        )
        .unwrap();
        event.sequence_no = Some(8);
        event.project_id = Some("project".into());
        event.task_id = Some("original".into());
        event.attempt_id = Some(format!("{root}:attempt:2"));
        event.task_run_id = Some(root);
        event
    }

    #[test]
    fn journals_one_bound_outcome_without_provider_strings_or_inferred_usage() {
        let start = start();
        let call = &start.payload;
        let usage = ProviderUsage {
            prompt_tokens: Some(501),
            completion_tokens: Some(23),
            total_tokens: Some(525),
            reasoning_tokens: Some(11),
            cache_read_tokens: Some(201),
            cache_write_tokens: Some(7),
        };
        for measured in [Some(usage), None] {
            let reply = Ok(ProviderResponse {
                request_id: "PRIVATE_ID".into(),
                model: "PRIVATE_WIRE".into(),
                text: "PRIVATE_TEXT".into(),
                finish_reason: Some("PRIVATE_REASON".into()),
                usage: measured.clone(),
            });
            let failure = Err((ProviderErrorClass::ResponseParse, measured.clone()));
            for failed in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("calls.jsonl");
                let store = ModelCallStore::open(&path).unwrap();
                let (first, opposite) = if failed {
                    (&failure, &reply)
                } else {
                    (&reply, &failure)
                };
                assert_eq!(record(&store, &start, first), Some(()));
                let reopened = ModelCallStore::open(&path).unwrap();
                assert_eq!(record(&reopened, &start, opposite), None);
                let (ok, errors) = reopened.read_sealed_history().unwrap();
                assert_eq!(ok.len() + errors.len(), 1);
                let row = if failed {
                    let error = &errors[0];
                    assert_eq!(error.failure_stage, "provider_invocation");
                    assert_eq!(error.failure_class, "response_parse");
                    assert!(error.output_artifact_ref.is_none());
                    assert!(error.finish_reason.is_none());
                    serde_json::to_value(error).unwrap()
                } else {
                    let result = &ok[0];
                    assert_eq!(result.output_artifact_ref, digest(b"PRIVATE_TEXT"));
                    assert_eq!(result.finish_reason, "response_received");
                    assert_eq!(result.verification_status, "not_run");
                    assert_eq!(result.tool_call_count, 0);
                    assert!(!result.streaming);
                    serde_json::to_value(result).unwrap()
                };
                assert!(!row.to_string().contains("PRIVATE_"));
                assert_eq!(row["task_id"], "original");
                assert_eq!(row["task_run_id"], start.aggregate_id);
                assert_eq!(row["started_at"], start.occurred_at);
                assert_eq!(row["input_context_hash"], call["input_hash"]);
                for field in [
                    "model_call_id",
                    "model_id",
                    "provider_id",
                    "endpoint_id",
                    "route_decision_id",
                    "resolved_prompt_pack_id",
                ] {
                    assert_eq!(row[field], call[field]);
                }
                assert_eq!(row.get("estimated_cost"), Some(&Value::Null));
                for (field, count) in [
                    ("input_tokens", 501),
                    ("output_tokens", 23),
                    ("reported_total_tokens", 525),
                    ("reasoning_tokens", 11),
                    ("cache_read_tokens", 201),
                    ("cache_write_tokens", 7),
                ] {
                    assert_eq!(row[field], json!(measured.as_ref().map(|_| count)));
                }
            }
        }
    }

    #[test]
    fn rejects_mismatched_start_before_touching_either_journal() {
        let dir = tempfile::tempdir().unwrap();
        let store = ModelCallStore::open(dir.path().join("calls.jsonl")).unwrap();
        let changes: &[fn(&mut EventEnvelope)] = &[
            |e| e.event_type = "model_call_completed".into(),
            |e| e.event_id.push('x'),
            |e| e.task_id = None,
            |e| e.correlation_id.push('x'),
            |e| e.task_run_id = Some("other".into()),
            |e| e.attempt_id = Some(format!("{}:attempt:1", e.aggregate_id)),
            |e| e.loop_run_id = Some("other".into()),
            |e| e.sequence_no = Some(7),
            |e| e.payload["extra"] = Value::Null,
            |e| e.payload["model_call_id"] = json!("call-ordinary-step-1"),
            |e| e.payload["input_hash"] = json!("PRIVATE_HASH"),
            |e| e.payload["provider_id"] = json!("env:fixture"),
            |e| e.payload["endpoint_id"] = json!("foreground:other"),
            |e| e.payload["route_decision_id"] = json!(format!("route:{}", digest(b"other"))),
        ];
        for change in changes {
            let mut event = start();
            change(&mut event);
            let failure = Err((ProviderErrorClass::Timeout, None));
            assert_eq!(record(&store, &event, &failure), None);
        }
        assert!(store.storage_paths().iter().all(|path| !path.exists()));
    }
}
