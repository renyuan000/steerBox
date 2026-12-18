use steerbox::memory_record::{MemoryRecordConfidence, MemoryRecordScope};
use steerbox::wiki::{
    CompletenessStatus, EvidencePack, EvidenceSource, RedactionStatus, WikiClaim, WikiDecision,
    WikiLifecycle, WikiPage, WikiRevision, WikiVerification,
};

const RETRIEVED: &str = "2026-12-18T10:00:00Z";
const CREATED: &str = "2026-12-18T10:01:00Z";
const UPDATED: &str = "2026-12-18T10:02:00Z";

fn pack(id: &str, source: &str) -> EvidencePack {
    EvidencePack {
        schema_version: 1,
        evidence_pack_id: id.into(),
        project_id: "project-a".into(),
        scope: MemoryRecordScope::Project,
        query_ref: "query-1".into(),
        retrieval_policy_ref: "policy-1".into(),
        sources: vec![EvidenceSource {
            source_ref: source.into(),
            source_version: "v1".into(),
            excerpt_hash: format!("sha256:{}", "ab".repeat(32)),
        }],
        retrieved_at: RETRIEVED.into(),
        source_trust: MemoryRecordConfidence::High,
        redaction_status: RedactionStatus::Redacted,
        completeness_status: CompletenessStatus::Complete,
    }
}

fn published() -> (WikiPage, WikiRevision, Vec<EvidencePack>) {
    let packs = vec![
        pack("pack-1", "event:build"),
        pack("pack-2", "artifact:report"),
    ];
    let page = WikiPage {
        schema_version: 1,
        object_version: 1,
        wiki_page_id: "page-1".into(),
        project_id: "project-a".into(),
        scope: MemoryRecordScope::Project,
        topic_key: "build-check".into(),
        title: "Build verification".into(),
        current_revision_id: "revision-1".into(),
        lifecycle_state: WikiLifecycle::Published,
        source_count: 2,
        citation_coverage: 100,
        confidence: MemoryRecordConfidence::High,
        goal_id: Some("goal-1".into()),
        task_id: Some("task-1".into()),
        updated_at: UPDATED.into(),
        expires_at: Some("2026-12-19T10:00:00Z".into()),
    };
    let revision = WikiRevision {
        schema_version: 1,
        object_version: 1,
        revision_id: "revision-1".into(),
        wiki_page_id: "page-1".into(),
        project_id: "project-a".into(),
        parent_revision_id: None,
        content_ref: "content-1".into(),
        structured_claims: vec![
            WikiClaim {
                claim_id: "claim-1".into(),
                summary: "Build passed".into(),
                source_refs: vec!["event:build".into()],
            },
            WikiClaim {
                claim_id: "claim-2".into(),
                summary: "Report lists two checks".into(),
                source_refs: vec!["artifact:report".into()],
            },
        ],
        evidence_pack_ids: vec!["pack-1".into(), "pack-2".into()],
        evidence_digests: packs
            .iter()
            .map(|pack| (pack.evidence_pack_id.clone(), pack.fingerprint().unwrap()))
            .collect(),
        source_refs: vec!["event:build".into(), "artifact:report".into()],
        rejected_claims: vec![],
        conflict_refs: vec![],
        generated_by: "test-fixture".into(),
        generator_prompt_version: "v1".into(),
        verification_status: WikiVerification::Passed,
        publish_decision: WikiDecision::Published,
        created_at: CREATED.into(),
    };
    (page, revision, packs)
}

#[track_caller]
fn rejects(change: impl FnOnce(&mut WikiPage, &mut WikiRevision, &mut Vec<EvidencePack>)) {
    let (mut page, mut revision, mut packs) = published();
    change(&mut page, &mut revision, &mut packs);
    assert!(page.validate(&revision, &packs).is_err());
}

#[test]
fn published_project_page_roundtrips_with_both_source_kinds() {
    let fixture = published();
    let json = serde_json::to_value(&fixture).unwrap();
    assert_eq!(json[0]["scope"], "project");
    assert_eq!(json[0]["lifecycle_state"], "published");
    assert_eq!(json[1]["verification_status"], "passed");
    assert_eq!(json[1]["publish_decision"], "published");
    assert_eq!(json[2][0]["redaction_status"], "redacted");
    assert_eq!(json[2][0]["completeness_status"], "complete");
    let decoded: (WikiPage, WikiRevision, Vec<EvidencePack>) =
        serde_json::from_value(json).unwrap();
    assert_eq!(decoded, fixture);
    let (page, revision, mut packs) = decoded;
    page.validate(&revision, &packs).unwrap();
    packs.reverse();
    page.validate(&revision, &packs).unwrap();
}

#[test]
fn unknown_fields_and_unsupported_publication_states_are_rejected() {
    let (page, revision, packs) = published();
    let mut json = serde_json::to_value(page).unwrap();
    json["body"] = "raw page".into();
    assert!(serde_json::from_value::<WikiPage>(json).is_err());
    for field in ["body", "structured_claims"] {
        let mut json = serde_json::to_value(&revision).unwrap();
        if field == "body" {
            json["body"] = "raw revision".into();
        } else {
            json["structured_claims"][0]["body"] = "raw claim".into();
        }
        assert!(serde_json::from_value::<WikiRevision>(json).is_err());
    }
    for nested in [false, true] {
        let mut json = serde_json::to_value(&packs[0]).unwrap();
        if nested {
            json["sources"][0]["excerpt"] = "raw source".into();
        } else {
            json["excerpt"] = "raw pack".into();
        }
        assert!(serde_json::from_value::<EvidencePack>(json).is_err());
    }
    assert!(serde_json::from_str::<WikiVerification>(r#""unknown_verification""#).is_err());
    assert!(serde_json::from_str::<WikiDecision>(r#""unknown_decision""#).is_err());
    assert!(serde_json::from_str::<WikiLifecycle>(r#""unknown_lifecycle""#).is_err());
    assert!(serde_json::from_str::<RedactionStatus>(r#""unredacted""#).is_err());
    assert!(serde_json::from_str::<CompletenessStatus>(r#""partial""#).is_err());
}

#[test]
fn published_pages_require_passed_verification_and_no_conflicts() {
    rejects(|_, r, _| r.verification_status = WikiVerification::Failed);
    rejects(|_, r, _| r.verification_status = WikiVerification::Pending);
    rejects(|_, r, _| r.conflict_refs.push("conflict-1".into()));
    rejects(|_, r, _| r.publish_decision = WikiDecision::Rejected);
    rejects(|_, r, _| r.publish_decision = WikiDecision::Pending);
}

#[test]
fn drafts_allow_pending_and_rejected_revisions_but_not_published_ones() {
    let (mut page, mut revision, packs) = published();
    page.lifecycle_state = WikiLifecycle::Draft;
    revision.verification_status = WikiVerification::Pending;
    revision.publish_decision = WikiDecision::Pending;
    page.validate(&revision, &packs).unwrap();

    revision.verification_status = WikiVerification::Failed;
    revision.publish_decision = WikiDecision::Rejected;
    let json = serde_json::to_value((&page, &revision)).unwrap();
    assert_eq!(json[0]["lifecycle_state"], "draft");
    assert_eq!(json[1]["verification_status"], "failed");
    assert_eq!(json[1]["publish_decision"], "rejected");
    let (page, revision): (WikiPage, WikiRevision) = serde_json::from_value(json).unwrap();
    page.validate(&revision, &packs).unwrap();
    rejects(|p, _, _| p.lifecycle_state = WikiLifecycle::Draft);
}

#[test]
fn only_later_versions_require_a_distinct_parent_revision() {
    rejects(|_, r, _| r.parent_revision_id = Some("revision-0".into()));
    rejects(|p, _, _| p.object_version = 2);

    let (mut page, mut revision, packs) = published();
    page.object_version = 2;
    revision.object_version = 2;
    page.current_revision_id = "revision-2".into();
    revision.revision_id = page.current_revision_id.clone();
    assert!(page.validate(&revision, &packs).is_err());
    revision.parent_revision_id = Some(revision.revision_id.clone());
    assert!(page.validate(&revision, &packs).is_err());
    revision.parent_revision_id = Some("revision-1".into());
    page.validate(&revision, &packs).unwrap();
}

#[test]
fn page_revision_and_every_pack_must_belong_to_the_same_publication() {
    rejects(|_, r, _| r.project_id = "project-b".into());
    rejects(|_, _, packs| packs[1].project_id = "project-b".into());
    rejects(|_, r, _| r.wiki_page_id = "page-2".into());
    rejects(|p, _, _| p.current_revision_id = "revision-2".into());
    rejects(|_, r, _| r.evidence_pack_ids[1] = "pack-3".into());
    rejects(|_, r, _| r.evidence_pack_ids.push("pack-1".into()));
    rejects(|_, _, packs| packs.truncate(1));
    rejects(|_, _, packs| packs.push(packs[0].clone()));
}

#[test]
fn sources_must_match_exactly_and_support_every_claim() {
    rejects(|p, _, _| p.source_count = 1);
    rejects(|p, _, _| p.citation_coverage = 99);
    rejects(|_, _, packs| packs[1].sources[0].source_ref = "artifact:other".into());
    rejects(|_, r, _| r.source_refs[1] = "artifact:other".into());
    rejects(|_, r, _| r.source_refs.push("event:build".into()));
    rejects(|_, r, _| r.structured_claims.clear());
    rejects(|_, r, _| r.structured_claims[1].claim_id = "claim-1".into());
    rejects(|_, r, _| r.structured_claims[1].source_refs[0] = "event:missing".into());
    rejects(|_, r, _| r.structured_claims[1].source_refs[0] = "event:build".into());
    rejects(|_, r, _| {
        r.structured_claims[0].source_refs = r.source_refs.clone();
        r.structured_claims[1].source_refs.clear();
    });
}

#[test]
fn matching_references_still_require_a_known_kind_and_restricted_id() {
    for bad in [
        "build",
        "wiki:build",
        "event:",
        "artifact:../report",
        "event:bad id",
    ] {
        rejects(|_, r, packs| {
            packs[0].sources[0].source_ref = bad.into();
            r.source_refs[0] = bad.into();
            r.structured_claims[0].source_refs[0] = bad.into();
        });
    }
    rejects(|_, r, _| r.content_ref = "../body.md".into());
    rejects(|p, _, _| p.goal_id = Some("invalid id".into()));
    rejects(|_, _, packs| packs[0].query_ref.clear());
}

#[test]
fn versions_and_excerpt_hashes_are_strict() {
    rejects(|p, _, _| p.schema_version = 2);
    rejects(|_, r, _| r.schema_version = 2);
    rejects(|_, _, packs| packs[1].schema_version = 2);
    rejects(|p, _, _| p.object_version = 0);
    rejects(|_, r, _| r.object_version = 0);
    rejects(|_, r, _| r.generator_prompt_version.clear());
    rejects(|_, _, packs| packs[1].sources[0].source_version.clear());
    for hash in [
        "a".repeat(64),
        format!("sha256:{}", "a".repeat(63)),
        format!("sha256:{}", "A".repeat(64)),
        format!("sha256:{}", "g".repeat(64)),
    ] {
        rejects(|_, _, packs| packs[1].sources[0].excerpt_hash = hash);
    }
}

#[test]
fn retrieval_creation_and_update_allow_equality_but_expiry_is_exclusive() {
    let (mut page, mut revision, mut packs) = published();
    packs[1].retrieved_at = CREATED.into();
    revision
        .evidence_digests
        .insert("pack-2".into(), packs[1].fingerprint().unwrap());
    page.updated_at = CREATED.into();
    page.expires_at = None;
    page.validate(&revision, &packs).unwrap();

    rejects(|_, _, packs| packs[1].retrieved_at = UPDATED.into());
    rejects(|p, _, _| p.updated_at = RETRIEVED.into());
    rejects(|p, _, _| p.expires_at = Some(UPDATED.into()));
    rejects(|p, _, _| p.expires_at = Some(CREATED.into()));
    rejects(|_, r, _| r.created_at = "2026-12-18T11:01:00+01:00".into());
    rejects(|_, _, packs| packs[0].retrieved_at = "not-a-time".into());
}

#[test]
fn duplicate_pack_binding_cannot_be_hidden_by_map_decoding() {
    let (_, revision, _) = published();
    let json = serde_json::to_string(&revision).unwrap();
    let (before, after) = json.split_once(r#""evidence_digests":{"#).unwrap();
    let duplicate = format!(r#"{before}"evidence_digests":{{"pack-1":"discarded",{after}"#);
    assert!(serde_json::from_str::<WikiRevision>(&duplicate).is_err());
}

#[test]
fn evidence_content_is_bound_to_its_pack_identity() {
    for change in 0..5 {
        let (page, mut revision, mut packs) = published();
        match change {
            0 => packs[0].sources[0].source_version = "v2".into(),
            1 => packs[0].sources[0].excerpt_hash = format!("sha256:{}", "cd".repeat(32)),
            2 => {
                let source = packs[0].sources[0].clone();
                packs[0].sources[0] = packs[1].sources[0].clone();
                packs[1].sources[0] = source;
            }
            3 => {
                revision
                    .evidence_digests
                    .insert("pack-1".into(), format!("sha256:{}", "ef".repeat(32)));
            }
            _ => revision.evidence_digests.clear(),
        };
        assert!(page.validate(&revision, &packs).is_err());
    }
}

#[test]
fn published_expiry_is_exclusive_but_historical_stale_pages_remain_validatable() {
    let (mut page, revision, packs) = published();
    page.expires_at = Some(UPDATED.into());
    assert!(page.validate(&revision, &packs).is_err());

    page.lifecycle_state = WikiLifecycle::Stale;
    page.updated_at = "2026-12-20T10:00:00Z".into();
    page.validate(&revision, &packs).unwrap();
}

#[test]
fn unredacted_text_is_rejected_without_echoing_it_in_errors() {
    const SYNTHETIC: &str = "password=synthetic-secret";
    for title in [true, false] {
        let (mut page, mut revision, packs) = published();
        if title {
            page.title = SYNTHETIC.into();
        } else {
            revision.structured_claims[1].summary = SYNTHETIC.into();
        }
        let error = page.validate(&revision, &packs).unwrap_err();
        assert!(!format!("{error:?} {error}").contains("synthetic-secret"));
    }
}

#[test]
fn sensitive_identifier_values_and_debug_output_are_not_exposed() {
    rejects(|_, r, _| r.generated_by = "password:synthetic-marker".into());
    rejects(|_, _, packs| packs[0].query_ref = "password:synthetic-marker".into());
    rejects(|_, _, packs| packs[0].sources[0].source_version = "password:synthetic-marker".into());

    let (mut page, mut revision, mut packs) = published();
    page.title = "password=synthetic-marker".into();
    revision.structured_claims[0].summary = "password=synthetic-marker".into();
    packs[0].query_ref = "password=synthetic-marker".into();
    packs[0].sources[0].source_version = "password=synthetic-marker".into();
    let debug = format!(
        "{page:?} {revision:?} {:?} {:?} {:?}",
        revision.structured_claims[0], packs[0], packs[0].sources[0]
    );
    assert!(!debug.contains("synthetic-marker"));
}

#[test]
fn scoped_event_ids_are_preserved_only_in_citations() {
    let (page, mut revision, mut packs) = published();
    let scoped = "event:@loop:loop-second:step-1:bytes_verified";
    packs[0].sources[0].source_ref = scoped.into();
    revision
        .evidence_digests
        .insert("pack-1".into(), packs[0].fingerprint().unwrap());
    revision.source_refs[0] = scoped.into();
    revision.structured_claims[0].source_refs[0] = scoped.into();
    page.validate(&revision, &packs).unwrap();
    revision.generated_by = scoped.into();
    assert!(page.validate(&revision, &packs).is_err());
    for bad in [
        "event:@loop::step",
        "event:@loop:loop-a:",
        "artifact:@loop:loop-a:step",
    ] {
        packs[0].sources[0].source_ref = bad.into();
        assert!(packs[0].validate().is_err());
    }
}
