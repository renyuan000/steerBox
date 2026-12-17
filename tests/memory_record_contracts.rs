use steerbox::memory_record;

use memory_record::{
    EnvironmentFingerprintKind, MemoryApplicability, MemoryContentRef, MemoryEvidenceRelation,
    MemoryLifecycle, MemoryPromotion, MemoryRecord, MemoryRecordConfidence, MemoryRecordProvenance,
    MemoryRecordScope, MemoryRecordType, MemorySourceArtifactRef, MemorySourceEventRef,
    MemorySourceKind, MemoryVisibility, RepositoryEvidence,
};
use sha2::{Digest, Sha256};
use steerbox::memory::{MemoryPromotionDecision, MemoryScope};

const TIME: &str = "2026-12-17T10:00:00Z";
const DIGEST: &str = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn summary_digest(value: &str) -> String {
    format!("sha256:{:x}", Sha256::digest(value.as_bytes()))
}

fn record() -> MemoryRecord {
    let summary = "Verified UTF-8: café";
    MemoryRecord {
        memory_id: "memory-1".into(),
        schema_version: 1,
        object_version: 1,
        memory_type: MemoryRecordType::Procedural,
        scope: MemoryRecordScope::Project,
        portfolio_id: None,
        project_id: "project-a".into(),
        source_project_id: None,
        target_project_id: None,
        goal_id: None,
        task_id: None,
        task_run_id: None,
        title: "Build check".into(),
        content_ref: MemoryContentRef::RedactedSummary {
            value: summary.into(),
        },
        content_digest: summary_digest(summary),
        source_event_refs: vec![MemorySourceEventRef {
            event_id: "event-validation".into(),
            relation: MemoryEvidenceRelation::Support,
        }],
        source_artifact_refs: vec![MemorySourceArtifactRef {
            artifact_ref: "opaque:artifact-1".into(),
            relation: MemoryEvidenceRelation::Origin,
            repository_binding: Some(RepositoryEvidence {
                repository_ref: "opaque:repo".into(),
                commit: "a".repeat(40),
                path: "src/lib.rs".into(),
                content_digest: DIGEST.into(),
            }),
        }],
        provenance: MemoryRecordProvenance {
            producer: "test-fixture".into(),
            source_kind: MemorySourceKind::VerificationResult,
            observed_at: TIME.into(),
            validation_event_id: "event-validation".into(),
        },
        confidence: MemoryRecordConfidence::High,
        applicability: MemoryApplicability {
            project_id: "project-a".into(),
            repository_ref: Some("opaque:repo".into()),
            revision_ref: Some("opaque:revision".into()),
            environment_independent: true,
            environment_fingerprints: vec![],
        },
        visibility: MemoryVisibility::ProjectOnly,
        lifecycle_state: MemoryLifecycle::Accepted,
        supersedes_memory_id: None,
        expires_at: Some("2026-12-18T10:00:00Z".into()),
        validated_at: TIME.into(),
        fresh_until: "2026-12-17T18:00:00Z".into(),
        created_at: TIME.into(),
        updated_at: TIME.into(),
    }
}

fn promotion() -> MemoryPromotion {
    MemoryPromotion {
        schema_version: 1,
        promotion_id: "promotion-1".into(),
        candidate_id: "candidate-1".into(),
        from_scope: MemoryScope::Task,
        to_scope: MemoryRecordScope::Project,
        decision: MemoryPromotionDecision::Accept,
        decision_basis: "Reviewed verification evidence".into(),
        validation_refs: vec!["opaque:validation".into()],
        approver_ref: Some("opaque:approver".into()),
        policy_decision_ref: "opaque:policy".into(),
        rollback_ref: None,
        target_memory_id: Some("memory-1".into()),
        created_at: TIME.into(),
    }
}

#[test]
fn valid_record_checks_schema_shape_only_and_lifecycle_is_a_snapshot() {
    let value = record();
    assert!(value.validate().is_ok());
    assert_eq!(value.lifecycle_state, MemoryLifecycle::Accepted);
}

#[test]
fn only_project_record_scope_deserializes() {
    let base = serde_json::to_value(record()).unwrap();
    for scope in ["global", "cross_project", "run"] {
        let mut value = base.clone();
        value["scope"] = scope.into();
        assert!(serde_json::from_value::<MemoryRecord>(value).is_err());
    }
}

#[test]
fn project_binding_and_validation_event_support_are_required() {
    let mut value = record();
    value.applicability.project_id = "project-b".into();
    assert!(value.validate().is_err());
    let mut value = record();
    value.provenance.validation_event_id = "missing".into();
    assert!(value.validate().is_err());
    let mut value = record();
    value.source_event_refs[0].relation = MemoryEvidenceRelation::Origin;
    assert!(value.validate().is_err());
    let mut value = record();
    value.source_project_id = Some("project-b".into());
    assert!(value.validate().is_err());
    let mut value = record();
    value.target_project_id = Some("project-b".into());
    assert!(value.validate().is_err());
}

#[test]
fn event_references_must_be_nonempty_and_unique() {
    let mut value = record();
    value.source_event_refs.clear();
    assert!(value.validate().is_err());
    let mut value = record();
    value
        .source_event_refs
        .push(value.source_event_refs[0].clone());
    assert!(value.validate().is_err());
}

#[test]
fn summary_digest_is_exact_utf8_while_artifact_digest_is_format_only() {
    let mut value = record();
    value.content_digest = DIGEST.into();
    assert!(value.validate().is_err());
    let mut value = record();
    value.content_ref = MemoryContentRef::Artifact {
        artifact_ref: "opaque:body".into(),
    };
    value.content_digest = DIGEST.into();
    assert!(value.validate().is_ok());
    value.content_digest = "sha256:not-a-digest".into();
    assert!(value.validate().is_err());
}

#[test]
fn repository_binding_and_environment_independence_are_consistent() {
    let mut value = record();
    value.applicability.revision_ref = None;
    assert!(value.validate().is_err());
    let mut value = record();
    value.applicability.environment_independent = false;
    assert!(value.validate().is_err());
    let mut value = record();
    value.applicability.environment_independent = false;
    value.applicability.environment_fingerprints.push(
        memory_record::MemoryEnvironmentFingerprint {
            kind: EnvironmentFingerprintKind::ToolVersion,
            subject_ref: "opaque:compiler".into(),
            fingerprint: "v1".into(),
        },
    );
    assert!(value.validate().is_ok());
}

#[test]
fn repository_evidence_requires_full_commit_and_safe_relative_path_binding() {
    let mut value = record();
    value.provenance.source_kind = MemorySourceKind::RepositoryEvidence;
    value.source_artifact_refs.clear();
    assert!(value.validate().is_err());

    let mut value = record();
    value.source_artifact_refs[0]
        .repository_binding
        .as_mut()
        .unwrap()
        .commit = "abc123".into();
    assert!(value.validate().is_err());

    for path in [
        "/etc/passwd",
        "C:/Windows/system.ini",
        "../secret",
        "src/../secret",
        "src\\secret",
    ] {
        let mut value = record();
        value.source_artifact_refs[0]
            .repository_binding
            .as_mut()
            .unwrap()
            .path = path.into();
        assert!(value.validate().is_err(), "accepted unsafe path {path}");
    }
}

#[test]
fn timestamps_are_utc_and_ordered() {
    let mut value = record();
    value.provenance.observed_at = "2026-12-17T10:00:00+01:00".into();
    assert!(value.validate().is_err());
    let mut value = record();
    value.fresh_until = value.validated_at.clone();
    assert!(value.validate().is_err());
    let mut value = record();
    value.expires_at = Some("2026-12-17T17:59:59Z".into());
    assert!(value.validate().is_err());
}

#[test]
fn unknown_fields_and_unredacted_summary_are_rejected_without_echo() {
    let mut json = serde_json::to_value(record()).unwrap();
    json["unexpected"] = true.into();
    assert!(serde_json::from_value::<MemoryRecord>(json).is_err());
    let mut value = record();
    let sensitive = "password=synthetic-secret";
    value.content_ref = MemoryContentRef::RedactedSummary {
        value: sensitive.into(),
    };
    value.content_digest = summary_digest(sensitive);
    assert!(!value
        .validate()
        .unwrap_err()
        .to_string()
        .contains(sensitive));
    let oversized = "x".repeat(1024 * 1024 + 1);
    let mut value = record();
    value.content_ref = MemoryContentRef::RedactedSummary {
        value: oversized.clone(),
    };
    value.content_digest = summary_digest(&oversized);
    assert!(value.validate().is_err());
}

#[test]
fn option_null_and_absence_follow_serde_and_field_order_is_stable() {
    let encoded = serde_json::to_string(&record()).unwrap();
    assert_eq!(encoded, serde_json::to_string(&record()).unwrap());
    assert!(encoded.starts_with("{\"memory_id\":\"memory-1\",\"schema_version\":1"));
    let mut json = serde_json::to_value(record()).unwrap();
    json.as_object_mut().unwrap().remove("portfolio_id");
    let absent = serde_json::from_value::<MemoryRecord>(json.clone()).unwrap();
    assert_eq!(absent.portfolio_id, None);
    json["portfolio_id"] = serde_json::Value::Null;
    let null = serde_json::from_value::<MemoryRecord>(json).unwrap();
    assert_eq!(null.portfolio_id, None);
}

#[test]
fn promotion_validation_is_a_shape_gate_only() {
    assert!(promotion().validate().is_ok());
    let encoded = serde_json::to_value(promotion()).unwrap();
    assert!(serde_json::from_value::<MemoryPromotion>({
        let mut value = encoded.clone();
        value["from_scope"] = "global".into();
        value
    })
    .is_err());
    let mut value = promotion();
    value.validation_refs.clear();
    assert!(value.validate().is_err());
    let mut value = promotion();
    value.decision = MemoryPromotionDecision::Reject;
    value.target_memory_id = Some("memory-1".into());
    assert!(value.validate().is_err());
}
