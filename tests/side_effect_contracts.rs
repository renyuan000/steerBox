use serde_json::{json, Value};
use steerbox::audit_store::{SideEffectAuditStatus, SideEffectRecord};
use steerbox::domain::side_effect::{SideEffectContractError, SideEffectEvent};
use steerbox::domain::EventEnvelope;
use steerbox::redaction::{Redactor, DEFAULT_MAX_INPUT_BYTES, FAIL_CLOSED_MARKER};
use steerbox::tool_registry::{SideEffectClass, SideEffectDisposition};

fn payload() -> Value {
    json!({
        "schema_version": 1,
        "side_effect_id": "effect-1",
        "tool_call_id": "call-1",
        "tool_id": "edit_source",
        "class": "workspace_write",
        "status": "completed",
        "summary": "fixture edit completed"
    })
}

fn event() -> SideEffectEvent {
    serde_json::from_value(payload()).expect("synthetic event decodes")
}

fn envelope() -> EventEnvelope {
    EventEnvelope {
        event_id: "event-1".into(),
        event_type: "side_effect_recorded".into(),
        schema_version: 1,
        sequence_no: Some(19),
        aggregate_type: "side_effect".into(),
        aggregate_id: "effect-1".into(),
        portfolio_id: Some("portfolio-1".into()),
        project_id: Some("project-1".into()),
        goal_id: Some("goal-1".into()),
        task_id: Some("task-1".into()),
        task_run_id: Some("run-1".into()),
        attempt_id: Some("attempt-1".into()),
        loop_run_id: Some("loop-1".into()),
        step_id: Some("step-1".into()),
        correlation_id: "correlation-1".into(),
        causation_id: Some("request-1".into()),
        producer: "synthetic-test-runtime".into(),
        occurred_at: "2026-12-17T01:00:00Z".into(),
        recorded_at: "2026-12-17T01:00:01Z".into(),
        payload: Value::Null,
        redaction_class: "metadata_only".into(),
    }
}

fn legacy(class: &str, status: &str) -> SideEffectRecord {
    SideEffectRecord {
        side_effect_id: "legacy-effect".into(),
        goal_id: "legacy-goal".into(),
        loop_run_id: "legacy-loop".into(),
        tool_id: "fixture-tool".into(),
        class: class.into(),
        status: status.into(),
        summary: "legacy metadata".into(),
        created_at: "2026-12-17T01:00:00Z".into(),
    }
}

#[test]
fn payload_round_trips_with_absent_optional_references() {
    let event = event();
    assert_eq!(event.validate(), Ok(()));
    assert_eq!(event.checkpoint_id, None);
    assert_eq!(event.approval_ref, None);
    assert_eq!(event.trace_id, None);
    assert_eq!(serde_json::to_value(&event).unwrap(), payload());
    assert_eq!(
        serde_json::from_str::<SideEffectEvent>(&serde_json::to_string(&event).unwrap()).unwrap(),
        event
    );
}

#[test]
fn optional_references_round_trip_without_inference() {
    let mut raw = payload();
    raw["checkpoint_id"] = json!("checkpoint-1");
    raw["approval_ref"] = json!("approval-1");
    raw["trace_id"] = json!("trace-1");
    let event: SideEffectEvent = serde_json::from_value(raw.clone()).unwrap();
    assert_eq!(serde_json::to_value(&event).unwrap(), raw);
    for field in ["checkpoint_id", "approval_ref", "trace_id"] {
        raw[field] = Value::Null;
    }
    assert_eq!(
        serde_json::from_value::<SideEffectEvent>(raw).unwrap(),
        self::event()
    );
}

#[test]
fn all_required_fields_are_required_and_unknown_fields_are_rejected() {
    for field in [
        "schema_version",
        "side_effect_id",
        "tool_call_id",
        "tool_id",
        "class",
        "status",
        "summary",
    ] {
        let mut raw = payload();
        raw.as_object_mut().unwrap().remove(field);
        assert!(
            serde_json::from_value::<SideEffectEvent>(raw).is_err(),
            "missing {field}"
        );
        let mut raw = payload();
        raw[field] = Value::Null;
        assert!(
            serde_json::from_value::<SideEffectEvent>(raw).is_err(),
            "null {field}"
        );
    }
    for field in ["request", "response", "raw_output", "future_field"] {
        let mut raw = payload();
        raw[field] = json!("synthetic-only");
        assert!(serde_json::from_value::<SideEffectEvent>(raw).is_err());
    }
}

#[test]
fn unsupported_versions_are_rejected_on_decode_and_encode() {
    for version in [0, 2, u32::MAX] {
        let mut raw = payload();
        raw["schema_version"] = json!(version);
        assert!(serde_json::from_value::<SideEffectEvent>(raw).is_err());
        let mut event = event();
        event.schema_version = version;
        assert_eq!(
            event.validate(),
            Err(SideEffectContractError::UnsupportedSchemaVersion)
        );
        assert!(event.to_envelope(&envelope()).is_err());
        assert!(!event.automatic_execution_allowed());
    }
}

#[test]
fn ids_reject_empty_or_padded_values_including_optional_references() {
    for field in [
        "side_effect_id",
        "tool_call_id",
        "tool_id",
        "checkpoint_id",
        "approval_ref",
        "trace_id",
    ] {
        for value in ["", " ", " leading", "trailing ", "\tvalue", "value\n"] {
            let mut raw = payload();
            raw[field] = json!(value);
            assert!(
                serde_json::from_value::<SideEffectEvent>(raw).is_err(),
                "{field}"
            );
        }
    }
    let mut event = event();
    event.tool_call_id.clear();
    assert!(event.to_envelope(&envelope()).is_err());
    assert!(!event.automatic_execution_allowed());
}

#[test]
fn opaque_ids_have_no_new_character_set_or_length_restriction() {
    let opaque = format!("opaque / : ? {}", "x".repeat(2048));
    let mut raw = payload();
    for field in [
        "side_effect_id",
        "tool_call_id",
        "tool_id",
        "checkpoint_id",
        "approval_ref",
        "trace_id",
    ] {
        raw[field] = json!(opaque);
    }
    let event: SideEffectEvent = serde_json::from_value(raw).unwrap();
    let mut metadata = envelope();
    metadata.aggregate_id = opaque;
    assert!(event.to_envelope(&metadata).is_ok());
}

#[test]
fn class_and_status_require_text_but_preserve_unknown_labels() {
    for field in ["class", "status"] {
        for value in ["", " \t\n"] {
            let mut raw = payload();
            raw[field] = json!(value);
            assert!(serde_json::from_value::<SideEffectEvent>(raw).is_err());
        }
    }
    let mut event = event();
    event.class = "future-class".into();
    event.status = "future-status".into();
    assert_eq!(event.validate(), Ok(()));
    assert_eq!(event.parsed_class(), SideEffectClass::Unknown);
    assert_eq!(event.audit_status(), SideEffectAuditStatus::Unknown);
    assert_eq!(event.disposition(), SideEffectDisposition::ManualRequired);
    assert!(!event.automatic_execution_allowed());
}

#[test]
fn parsed_aliases_and_metadata_eligibility_match_legacy_semantics() {
    for class in [
        "none",
        "read_only",
        "readonly",
        "workspace_read",
        "WorkspaceRead",
        "workspace_write",
        "WorkspaceWrite",
        "reversible_local_change",
        "external_network",
        "ExternalNetwork",
        "external_system",
        "ExternalSystem",
        "unknown",
        "future-class",
        " WORKSPACE_WRITE ",
    ] {
        for status in [
            "planned",
            "started",
            "completed",
            "failed",
            "verification_failed",
            "blocked",
            "uncertain",
            "side_effect_uncertain",
            "future-status",
            " COMPLETED ",
        ] {
            let mut event = event();
            event.class = class.into();
            event.status = status.into();
            let legacy = legacy(class, status);
            assert_eq!(
                event.audit_status(),
                legacy.audit_status(),
                "{class}/{status}"
            );
            assert_eq!(
                event.disposition(),
                legacy.disposition(),
                "{class}/{status}"
            );
            assert_eq!(
                event.automatic_execution_allowed(),
                legacy.automatic_execution_allowed(),
                "{class}/{status}"
            );
        }
    }
}

#[test]
fn unknown_and_uncertain_never_supply_automatic_execution_metadata() {
    for class in ["none", "workspace_read", "workspace_write", "future-class"] {
        for status in ["uncertain", "side_effect_uncertain", "future-status"] {
            let mut event = event();
            event.class = class.into();
            event.status = status.into();
            assert!(!event.automatic_execution_allowed());
        }
    }
}

#[test]
fn envelope_decoding_keeps_unknown_class_and_status_fail_closed() {
    for (class, status) in [
        ("future-class", "completed"),
        ("workspace_write", "future-status"),
        ("workspace_write", "uncertain"),
    ] {
        let mut encoded = event().to_envelope(&envelope()).unwrap();
        encoded.payload["class"] = json!(class);
        encoded.payload["status"] = json!(status);
        let decoded = SideEffectEvent::from_envelope(&encoded).unwrap();
        assert!(!decoded.automatic_execution_allowed(), "{class}/{status}");
    }
}

#[test]
fn envelope_round_trip_preserves_all_caller_metadata() {
    let metadata = envelope();
    let encoded = event().to_envelope(&metadata).unwrap();
    let mut expected = metadata.clone();
    expected.payload = payload();
    assert_eq!(encoded, expected);
    assert_eq!(metadata.payload, Value::Null);
    assert_eq!(SideEffectEvent::from_envelope(&encoded).unwrap(), event());
}

#[test]
fn envelope_missing_lineage_stays_missing() {
    let mut metadata = envelope();
    metadata.portfolio_id = None;
    metadata.project_id = None;
    metadata.goal_id = None;
    metadata.task_id = None;
    metadata.task_run_id = None;
    metadata.attempt_id = None;
    metadata.loop_run_id = None;
    metadata.step_id = None;
    metadata.causation_id = None;
    metadata.sequence_no = None;
    let encoded = event().to_envelope(&metadata).unwrap();
    let mut expected = metadata;
    expected.payload = payload();
    assert_eq!(encoded, expected);
    assert_eq!(SideEffectEvent::from_envelope(&encoded).unwrap(), event());
}

#[test]
fn mismatched_envelope_fields_are_rejected_in_both_directions() {
    let valid = event().to_envelope(&envelope()).unwrap();
    for field in [
        "event_type",
        "aggregate_type",
        "aggregate_id",
        "schema_version",
        "redaction_class",
    ] {
        let mut raw = serde_json::to_value(&valid).unwrap();
        raw[field] = if field == "schema_version" {
            json!(2)
        } else {
            json!("mismatch")
        };
        let wrong: EventEnvelope = serde_json::from_value(raw).unwrap();
        assert_eq!(
            event().to_envelope(&wrong),
            Err(SideEffectContractError::EnvelopeMismatch { field })
        );
        assert_eq!(
            SideEffectEvent::from_envelope(&wrong),
            Err(SideEffectContractError::EnvelopeMismatch { field })
        );
    }
}

#[test]
fn malformed_envelope_ids_are_rejected_without_fabricating_links() {
    let valid = event().to_envelope(&envelope()).unwrap();
    for field in [
        "event_id",
        "correlation_id",
        "portfolio_id",
        "project_id",
        "goal_id",
        "task_id",
        "task_run_id",
        "attempt_id",
        "loop_run_id",
        "step_id",
        "causation_id",
    ] {
        for value in ["", " padded"] {
            let mut raw = serde_json::to_value(&valid).unwrap();
            raw[field] = json!(value);
            let invalid: EventEnvelope = serde_json::from_value(raw).unwrap();
            assert!(event().to_envelope(&invalid).is_err(), "{field}");
            assert!(SideEffectEvent::from_envelope(&invalid).is_err(), "{field}");
        }
    }
}

#[test]
fn envelope_payload_validation_rejects_malformed_or_unsupported_payloads() {
    for invalid in [
        Value::Null,
        json!([]),
        json!({}),
        json!({"schema_version": 2}),
    ] {
        let mut metadata = envelope();
        metadata.payload = invalid;
        assert_eq!(
            SideEffectEvent::from_envelope(&metadata),
            Err(SideEffectContractError::InvalidPayload)
        );
    }
    let mut metadata = envelope();
    metadata.payload = payload();
    metadata.payload["schema_version"] = json!(2);
    assert!(SideEffectEvent::from_envelope(&metadata).is_err());
    metadata.payload = payload();
    metadata.payload["side_effect_id"] = json!("different-effect");
    assert_eq!(
        SideEffectEvent::from_envelope(&metadata),
        Err(SideEffectContractError::EnvelopeMismatch {
            field: "aggregate_id"
        })
    );
}

#[test]
fn summary_is_redacted_on_direct_serialization_and_envelope_encoding() {
    let summary = "password=synthetic-password\naccess_token=synthetic-token\nhttps://bot:synthetic-url-password@example.test/api";
    let expected = Redactor::default().redact_text_fail_closed(summary);
    let mut event = event();
    event.summary = summary.into();
    let direct = serde_json::to_value(&event).unwrap();
    assert_eq!(direct["summary"], json!(expected));
    let encoded = event.to_envelope(&envelope()).unwrap();
    assert_eq!(encoded.payload, direct);
    for secret in [
        "synthetic-password",
        "synthetic-token",
        "synthetic-url-password",
    ] {
        assert!(!encoded.payload.to_string().contains(secret));
    }
    let mut inbound = encoded;
    inbound.payload["summary"] = json!(summary);
    let decoded = SideEffectEvent::from_envelope(&inbound).unwrap();
    assert_eq!(decoded.summary, expected);
    assert_eq!(serde_json::to_value(&decoded).unwrap(), direct);
}

#[test]
fn oversized_summary_fails_closed_and_errors_do_not_echo_payloads() {
    let mut event = event();
    event.summary = format!("password={}", "x".repeat(DEFAULT_MAX_INPUT_BYTES));
    assert_eq!(
        serde_json::to_value(&event).unwrap()["summary"],
        json!(FAIL_CLOSED_MARKER)
    );
    let mut metadata = envelope();
    metadata.payload = payload();
    metadata.payload["raw_request"] = json!("synthetic-private-body");
    let error = SideEffectEvent::from_envelope(&metadata).unwrap_err();
    assert_eq!(error, SideEffectContractError::InvalidPayload);
    assert!(!format!("{error:?} {error}").contains("synthetic-private-body"));
}

#[test]
fn legacy_records_keep_exactly_eight_fields_and_require_no_new_links() {
    let old = legacy("WorkspaceWrite", "verification_failed");
    let raw = serde_json::to_value(&old).unwrap();
    let object = raw.as_object().unwrap();
    assert_eq!(object.len(), 8);
    for field in [
        "side_effect_id",
        "goal_id",
        "loop_run_id",
        "tool_id",
        "class",
        "status",
        "summary",
        "created_at",
    ] {
        assert!(object.contains_key(field));
    }
    assert_eq!(
        serde_json::from_value::<SideEffectRecord>(raw.clone()).unwrap(),
        old
    );
    assert!(serde_json::from_value::<SideEffectEvent>(raw).is_err());
    assert_eq!(old.audit_status(), SideEffectAuditStatus::Failed);
}
