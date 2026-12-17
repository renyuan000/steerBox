//! Versioned metadata payload for `side_effect_recorded`.
//!
//! This schema does not change the legacy ledger or authorize execution,
//! recovery, compensation or replay. Caller-supplied envelope metadata is
//! preserved. Redaction recognizes existing local patterns, not arbitrary
//! sensitive prose. IDs and references must already be safe metadata.

use super::EventEnvelope;
use crate::audit_store::SideEffectAuditStatus;
use crate::redaction::Redactor;
use crate::tool_registry::{SideEffectClass, SideEffectDisposition};
use serde::{Deserialize, Serialize, Serializer};
use thiserror::Error;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(try_from = "SideEffectPayload")]
pub struct SideEffectEvent {
    pub schema_version: u32,
    pub side_effect_id: String,
    pub tool_call_id: String,
    pub tool_id: String,
    pub class: String,
    pub status: String,
    #[serde(serialize_with = "serialize_summary")]
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checkpoint_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SideEffectPayload {
    schema_version: u32,
    side_effect_id: String,
    tool_call_id: String,
    tool_id: String,
    class: String,
    status: String,
    summary: String,
    checkpoint_id: Option<String>,
    approval_ref: Option<String>,
    trace_id: Option<String>,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum SideEffectContractError {
    #[error("unsupported side effect schema version")]
    UnsupportedSchemaVersion,
    #[error("invalid side effect metadata field: {field}")]
    InvalidField { field: &'static str },
    #[error("side effect envelope mismatch: {field}")]
    EnvelopeMismatch { field: &'static str },
    #[error("invalid side effect event payload")]
    InvalidPayload,
}

impl SideEffectEvent {
    pub fn validate(&self) -> Result<(), SideEffectContractError> {
        if self.schema_version != 1 {
            return Err(SideEffectContractError::UnsupportedSchemaVersion);
        }
        for (field, value) in [
            ("side_effect_id", self.side_effect_id.as_str()),
            ("tool_call_id", self.tool_call_id.as_str()),
            ("tool_id", self.tool_id.as_str()),
        ] {
            validate_id(field, value)?;
        }
        for (field, value) in [
            ("checkpoint_id", self.checkpoint_id.as_deref()),
            ("approval_ref", self.approval_ref.as_deref()),
            ("trace_id", self.trace_id.as_deref()),
        ] {
            if let Some(value) = value {
                validate_id(field, value)?;
            }
        }
        for (field, value) in [("class", &self.class), ("status", &self.status)] {
            if value.trim().is_empty() {
                return Err(SideEffectContractError::InvalidField { field });
            }
        }
        Ok(())
    }

    pub fn parsed_class(&self) -> SideEffectClass {
        SideEffectClass::from_audit_label(&self.class)
    }

    pub fn disposition(&self) -> SideEffectDisposition {
        self.parsed_class().disposition()
    }

    /// Matches the legacy ledger's status aliases without changing its format.
    pub fn audit_status(&self) -> SideEffectAuditStatus {
        SideEffectAuditStatus::from_audit_label(&self.status)
    }

    /// Metadata eligibility only. This is never execution or replay authorization
    /// and does not replace PolicyGate, approval, checkpoint or recovery checks.
    pub fn automatic_execution_allowed(&self) -> bool {
        self.validate().is_ok()
            && self.parsed_class().automatic_execution_allowed()
            && !matches!(
                self.audit_status(),
                SideEffectAuditStatus::Unknown | SideEffectAuditStatus::Uncertain
            )
    }

    /// Replaces only the payload of an already identified, caller-owned envelope.
    /// No IDs, timestamps, sequence numbers or TaskRun/Attempt links are generated.
    pub fn to_envelope(
        &self,
        envelope: &EventEnvelope,
    ) -> Result<EventEnvelope, SideEffectContractError> {
        self.validate()?;
        self.validate_envelope(envelope)?;
        let payload =
            serde_json::to_value(self).map_err(|_| SideEffectContractError::InvalidPayload)?;
        let mut encoded = envelope.clone();
        encoded.payload = payload;
        Ok(encoded)
    }

    pub fn from_envelope(envelope: &EventEnvelope) -> Result<Self, SideEffectContractError> {
        let event: Self = serde_json::from_value(envelope.payload.clone())
            .map_err(|_| SideEffectContractError::InvalidPayload)?;
        event.validate_envelope(envelope)?;
        Ok(event)
    }

    fn validate_envelope(&self, envelope: &EventEnvelope) -> Result<(), SideEffectContractError> {
        if envelope.schema_version != self.schema_version {
            return Err(SideEffectContractError::EnvelopeMismatch {
                field: "schema_version",
            });
        }
        for (field, actual, expected) in [
            (
                "event_type",
                envelope.event_type.as_str(),
                "side_effect_recorded",
            ),
            (
                "aggregate_type",
                envelope.aggregate_type.as_str(),
                "side_effect",
            ),
            (
                "aggregate_id",
                envelope.aggregate_id.as_str(),
                self.side_effect_id.as_str(),
            ),
            (
                "redaction_class",
                envelope.redaction_class.as_str(),
                "metadata_only",
            ),
        ] {
            if actual != expected {
                return Err(SideEffectContractError::EnvelopeMismatch { field });
            }
        }
        validate_id("event_id", &envelope.event_id)?;
        validate_id("correlation_id", &envelope.correlation_id)?;
        for (field, value) in [
            ("portfolio_id", envelope.portfolio_id.as_deref()),
            ("project_id", envelope.project_id.as_deref()),
            ("goal_id", envelope.goal_id.as_deref()),
            ("task_id", envelope.task_id.as_deref()),
            ("task_run_id", envelope.task_run_id.as_deref()),
            ("attempt_id", envelope.attempt_id.as_deref()),
            ("loop_run_id", envelope.loop_run_id.as_deref()),
            ("step_id", envelope.step_id.as_deref()),
            ("causation_id", envelope.causation_id.as_deref()),
        ] {
            if let Some(value) = value {
                validate_id(field, value)?;
            }
        }
        Ok(())
    }
}

impl TryFrom<SideEffectPayload> for SideEffectEvent {
    type Error = SideEffectContractError;

    fn try_from(payload: SideEffectPayload) -> Result<Self, Self::Error> {
        let event = Self {
            schema_version: payload.schema_version,
            side_effect_id: payload.side_effect_id,
            tool_call_id: payload.tool_call_id,
            tool_id: payload.tool_id,
            class: payload.class,
            status: payload.status,
            summary: Redactor::default().redact_text_fail_closed(&payload.summary),
            checkpoint_id: payload.checkpoint_id,
            approval_ref: payload.approval_ref,
            trace_id: payload.trace_id,
        };
        event.validate()?;
        Ok(event)
    }
}

fn validate_id(field: &'static str, value: &str) -> Result<(), SideEffectContractError> {
    if value.is_empty() || value.trim() != value {
        return Err(SideEffectContractError::InvalidField { field });
    }
    Ok(())
}

fn serialize_summary<S: Serializer>(summary: &str, serializer: S) -> Result<S::Ok, S::Error> {
    Redactor::default()
        .redact_text_fail_closed(summary)
        .serialize(serializer)
}
