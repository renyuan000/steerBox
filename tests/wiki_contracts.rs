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

mod query {
    use super::*;
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::{symlink, PermissionsExt};
    use steerbox::approval_contract::{
        ApprovalRecord, ApprovalRequest, ApprovalScope, ApprovalStatus,
    };
    use steerbox::domain::{AttemptReason, EventEnvelope, GoalContract, LoopBudget, TaskRun};
    use steerbox::event_log::EventLog;
    use steerbox::loop_controller::{LoopControllerError, ReadOnlyLoopController, WikiFirstResult};
    use steerbox::memory::MemoryQuery;
    use steerbox::memory_store::MemoryStore;
    use steerbox::recovery_input::{RecoveryInputPaths, RecoveryVerdict};
    use steerbox::tool_registry::PROJECT_WIKI_RETRIEVAL_TOOL;
    use steerbox::wiki::{
        generate_project_wiki_revision, project_wiki_publish_capability,
        publish_project_wiki_revision, query_project_wiki, record_project_wiki_revision_published,
        record_project_wiki_revision_rejected, revoke_project_wiki_page, WikiPageCandidate,
        WikiPublication, WikiPublicationStore, WikiPublicationStoreHost, WikiPublishError,
        WikiReadHost, WikiRevisionGenerationError, WikiRevisionRejectionError, WikiSourceState,
        WikiStoreError, PROJECT_WIKI_PUBLICATION_TOOL,
    };

    const TOPIC: &str = "build-check";

    fn source_candidate() -> WikiPageCandidate {
        let (page, revision, packs) = published();
        let pack = packs[0].clone();
        WikiPageCandidate {
            schema_version: 1,
            candidate_id: "candidate-1".into(),
            candidate_state: "new",
            topic_key: "candidate-topic".into(),
            risk_class: "high",
            validation_plan: "source_readback_v1",
            freshness_status: "verified_at_creation",
            conflict_refs: Vec::new(),
            proposed_scope: MemoryRecordScope::Project,
            project_id: page.project_id.clone(),
            proposed_title: "Candidate title".into(),
            proposed_claims: vec![revision.structured_claims[0].clone()],
            evidence_pack_ids: vec![pack.evidence_pack_id.clone()],
            source_refs: vec!["event:build".into()],
            evidence_pack: pack,
            created_at: "2026-12-18T10:02:00Z".into(),
        }
    }

    fn utc(value: &str) -> chrono::DateTime<chrono::Utc> {
        value.parse().unwrap()
    }

    #[allow(clippy::too_many_arguments)]
    fn write_approval_ledger(
        path: &std::path::Path,
        request_id: &str,
        project_id: &str,
        tool_id: &str,
        capability: &str,
        created_at: &str,
        resolved_at: Option<&str>,
        expires_at: &str,
        status: ApprovalStatus,
        scope: Option<ApprovalScope>,
    ) {
        let request = ApprovalRequest::at(
            request_id,
            project_id,
            "session-1",
            "task-1",
            tool_id,
            capability,
            "metadata_only",
            "publish generated wiki revision once",
            utc(created_at),
            utc(expires_at),
        )
        .unwrap();
        let pending = ApprovalRecord {
            request,
            status: ApprovalStatus::Pending,
            scope: None,
            resolved_at: None,
        };
        let mut records = vec![pending.clone()];
        if matches!(status, ApprovalStatus::Approved | ApprovalStatus::Consumed) {
            let mut approved = pending;
            approved.status = ApprovalStatus::Approved;
            approved.scope = scope;
            approved.resolved_at = resolved_at.map(utc);
            records.push(approved.clone());
            if status == ApprovalStatus::Consumed {
                approved.status = ApprovalStatus::Consumed;
                records.push(approved);
            }
        }
        let mut encoded = String::new();
        for record in records {
            encoded.push_str(&serde_json::to_string(&record).unwrap());
            encoded.push('\n');
        }
        std::fs::write(path, encoded).unwrap();
    }

    fn published_snapshot(
        publication: &WikiPublication,
        as_of: chrono::DateTime<chrono::Utc>,
    ) -> WikiPublication {
        let mut published = publication.clone();
        published.page.lifecycle_state = WikiLifecycle::Published;
        published.revision.verification_status = WikiVerification::Passed;
        published.revision.publish_decision = WikiDecision::Published;
        published.page.updated_at = as_of.to_rfc3339();
        published
            .page
            .validate(&published.revision, &published.packs)
            .unwrap();
        published
    }

    fn consumed_approval(
        dir: &std::path::Path,
        request_id: &str,
        capability: &str,
        resolved_at: &str,
    ) -> std::path::PathBuf {
        let path = dir.join(format!("{request_id}.jsonl"));
        write_approval_ledger(
            &path,
            request_id,
            "project-a",
            PROJECT_WIKI_PUBLICATION_TOOL,
            capability,
            "2026-12-18T10:02:00Z",
            Some(resolved_at),
            "2026-12-18T10:05:00Z",
            ApprovalStatus::Consumed,
            Some(ApprovalScope::Once),
        );
        path
    }

    fn append_candidate_event(log: &mut EventLog, candidate: &WikiPageCandidate) {
        let mut event = EventEnvelope::new(
            "wiki_candidate",
            format!("wiki:{}:created", candidate.candidate_id),
            "wiki_page_candidate_created",
            candidate.candidate_id.clone(),
            candidate.candidate_id.clone(),
            serde_json::to_value(candidate).unwrap(),
        )
        .unwrap();
        event.project_id = Some(candidate.project_id.clone());
        event.occurred_at = candidate.created_at.clone();
        event.recorded_at = candidate.created_at.clone();
        log.append(event).unwrap();
    }

    fn next_revision(previous: &WikiPublication) -> WikiPublication {
        let mut next = previous.clone();
        next.page.object_version = 2;
        next.page.current_revision_id = "revision-2".into();
        next.page.updated_at = "2026-12-18T10:04:00Z".into();
        next.revision.object_version = 2;
        next.revision.revision_id = "revision-2".into();
        next.revision.parent_revision_id = Some(previous.revision.revision_id.clone());
        next.revision.created_at = "2026-12-18T10:03:00Z".into();
        next
    }

    struct Host {
        scope: Option<MemoryQuery>,
        pages: Vec<WikiPublication>,
        now: &'static str,
        sources: Vec<EvidenceSource>,
        source_project: &'static str,
        revoked: bool,
        publication_reads: std::cell::Cell<usize>,
        scope_reads: std::cell::Cell<usize>,
    }

    impl WikiReadHost for Host {
        fn authorized_scope(&self, _: &str) -> Option<&MemoryQuery> {
            self.scope_reads.set(self.scope_reads.get() + 1);
            self.scope.as_ref()
        }

        fn publications(&self) -> &[WikiPublication] {
            self.publication_reads.set(self.publication_reads.get() + 1);
            self.scope.as_ref().expect("authorization before lookup");
            &self.pages
        }

        fn now_utc(&self) -> chrono::DateTime<chrono::Utc> {
            self.now.parse().unwrap()
        }

        fn source(&self, project: &str, reference: &str) -> WikiSourceState<'_> {
            assert_eq!(project, "project-a");
            if self.revoked && reference == "artifact:report" {
                return WikiSourceState::Revoked;
            }
            match self.sources.iter().find(|s| s.source_ref == reference) {
                Some(source) => WikiSourceState::Current {
                    project_id: self.source_project,
                    source,
                },
                None => WikiSourceState::Unavailable,
            }
        }
    }

    fn fixture() -> (tempfile::TempDir, EventLog, Host) {
        let dir = tempfile::tempdir().unwrap();
        let log = EventLog::open(dir.path().join("events.jsonl")).unwrap();
        let (page, revision, packs) = published();
        let host = Host {
            scope: Some(MemoryQuery::new("project-a", Some("goal-1"), Some("task-1")).unwrap()),
            sources: packs.iter().flat_map(|p| p.sources.clone()).collect(),
            pages: vec![WikiPublication {
                page,
                revision,
                packs,
            }],
            now: UPDATED,
            source_project: "project-a",
            revoked: false,
            publication_reads: std::cell::Cell::new(0),
            scope_reads: std::cell::Cell::new(0),
        };
        (dir, log, host)
    }

    #[test]
    fn revalidated_claims_resolve_both_citations_then_expire_without_rewriting_history() {
        let (_dir, mut log, mut host) = fixture();
        let (page, revision, packs) = published();
        let hit = query_project_wiki(&host, &mut log, TOPIC).unwrap().unwrap();
        assert_eq!(hit.wiki_page_id, page.wiki_page_id);
        assert_eq!(hit.revision_id, revision.revision_id);
        assert_eq!(hit.object_version, page.object_version);
        assert_eq!(hit.claims.unwrap(), revision.structured_claims);
        assert_eq!(hit.citations.len(), 2);
        for (claim, pack) in hit.claims.unwrap().iter().zip(&packs) {
            let citation = &hit.citations[claim.source_refs[0].as_str()];
            assert_eq!(citation.evidence_pack_id, pack.evidence_pack_id);
            assert_eq!(citation.evidence_digest, pack.fingerprint().unwrap());
            assert_eq!(citation.source, &pack.sources[0]);
        }

        host.now = "2026-12-19T10:00:00Z";
        log = EventLog::open(log.path()).unwrap();
        let nav = query_project_wiki(&host, &mut log, TOPIC).unwrap().unwrap();
        assert!(nav.claims.is_none());
        assert_eq!(nav.citations.len(), 2);
        assert_eq!(host.pages[0].page, page);
        assert_eq!(host.pages[0].revision, revision);
        let events = EventLog::read_existing(log.path()).unwrap();
        assert_eq!(events.len(), 2);
        assert_ne!(events[0].event_id, events[1].event_id);
        assert_eq!(events[0].event_type, "wiki_page_revalidated");
        assert_eq!(events[1].event_type, "wiki_page_staled");
        assert_eq!(events[1].payload["reason"], "expired");
        for (index, event) in events.iter().enumerate() {
            assert_eq!(event.sequence_no, Some(index as u64 + 1));
            assert_eq!(event.project_id.as_deref(), Some("project-a"));
            assert_eq!(event.aggregate_id, page.wiki_page_id);
            assert_eq!(event.payload["revision_id"], revision.revision_id);
            assert_eq!(
                event.payload["source_refs"],
                serde_json::json!(revision.source_refs)
            );
            assert_eq!(
                event.payload["evidence_pack_ids"],
                serde_json::json!(revision.evidence_pack_ids)
            );
            let raw = serde_json::to_string(event).unwrap();
            assert!(!raw.contains(&page.title));
            assert!(!raw.contains("Build passed"));
        }
    }

    #[track_caller]
    fn assert_miss(host: &Host, log: &mut EventLog) {
        assert!(query_project_wiki(host, log, TOPIC).unwrap().is_none());
    }

    #[test]
    fn query_requires_independent_authorization_scope_and_published_topic() {
        let (_dir, mut log, mut host) = fixture();
        assert!(query_project_wiki(&host, &mut log, "other")
            .unwrap()
            .is_none());
        let scope = host.scope.take();
        assert!(query_project_wiki(&host, &mut log, TOPIC).is_err());
        for (project, goal, task) in [
            ("project-b", "goal-1", "task-1"),
            ("project-a", "goal-2", "task-1"),
            ("project-a", "goal-1", "task-2"),
        ] {
            host.scope = Some(MemoryQuery::new(project, Some(goal), Some(task)).unwrap());
            assert_miss(&host, &mut log);
        }
        host.scope = scope;
        host.now = CREATED;
        assert!(query_project_wiki(&host, &mut log, TOPIC).is_err());
        host.now = UPDATED;
        let (page, revision, packs) = published();
        host.pages.push(WikiPublication {
            page,
            revision,
            packs,
        });
        assert!(query_project_wiki(&host, &mut log, TOPIC).is_err());
        host.pages.pop();
        host.pages[0].page.lifecycle_state = WikiLifecycle::Stale;
        assert_miss(&host, &mut log);
        host.pages[0].page.lifecycle_state = WikiLifecycle::Draft;
        host.pages[0].revision.publish_decision = WikiDecision::Pending;
        assert_miss(&host, &mut log);
        assert!(log.read_all().unwrap().is_empty());
    }

    #[test]
    fn low_page_or_source_confidence_is_navigation_only() {
        for low_page in [true, false] {
            let (_dir, mut log, mut host) = fixture();
            let entry = &mut host.pages[0];
            if low_page {
                entry.page.confidence = MemoryRecordConfidence::Low;
            } else {
                entry.packs[1].source_trust = MemoryRecordConfidence::Low;
                entry
                    .revision
                    .evidence_digests
                    .insert("pack-2".into(), entry.packs[1].fingerprint().unwrap());
            }
            let nav = query_project_wiki(&host, &mut log, TOPIC).unwrap().unwrap();
            assert!(nav.claims.is_none());
            assert_eq!(nav.citations.len(), 2);
            let events = log.read_all().unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].event_type, "wiki_page_staled");
            assert_eq!(events[0].payload["reason"], "low_confidence");
            assert_eq!(events[0].loop_run_id, None);
            assert_eq!(events[0].task_run_id, None);
            assert_eq!(events[0].attempt_id, None);
            assert!(events[0].payload.get("retrieval_id").is_none());
        }
    }

    #[test]
    fn a_single_changed_missing_or_revoked_source_blocks_the_whole_hit() {
        for change in 0..5 {
            let (_dir, mut log, mut host) = fixture();
            match change {
                0 => host.sources[1].source_version = "v2".into(),
                1 => host.sources[1].excerpt_hash = format!("sha256:{}", "cd".repeat(32)),
                2 => host.source_project = "project-b",
                3 => host.sources.truncate(1),
                _ => host.revoked = true,
            }
            assert_miss(&host, &mut log);
            let events = log.read_all().unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].event_type, "wiki_page_staled");
            let reason = match change {
                3 => "source_unavailable",
                4 => "source_revoked",
                _ => "source_changed",
            };
            assert_eq!(events[0].payload["reason"], reason);
        }
    }

    #[test]
    fn writer_conflict_and_new_revocation_cannot_return_a_fresh_hit() {
        let (_dir, mut log, host) = fixture();
        let mut other = EventLog::open(log.path()).unwrap();
        let writer = other.try_run_writer().unwrap();
        assert!(query_project_wiki(&host, &mut log, TOPIC).is_err());
        assert!(log.read_all().unwrap().is_empty());
        let mut revoke = EventEnvelope::new(
            "verification",
            "revoke-1",
            "verification_revoked",
            "verification-1",
            "revoke-1",
            serde_json::json!({"source_event_id": "build"}),
        )
        .unwrap();
        revoke.project_id = Some("project-a".into());
        other.append(revoke).unwrap();
        drop((writer, other));
        assert_miss(&host, &mut log);
        let events = log.read_all().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[1].sequence_no, Some(2));
        assert_eq!(events[1].event_type, "wiki_page_staled");
        assert_eq!(events[1].payload["reason"], "source_revoked");
    }

    fn start_controller(log: EventLog, allowed_tools: Vec<&str>) -> ReadOnlyLoopController {
        let mut goal = GoalContract::new(
            "goal-1",
            "project-a",
            "inspect repository",
            vec![".".into()],
            Vec::new(),
            vec!["manual_review".into()],
        );
        goal.allowed_tools = allowed_tools.into_iter().map(str::to_owned).collect();
        let budget = LoopBudget::new(2, 0, 0, 1, 0, 1, 1, 1);
        let mut task = TaskRun::new("task-1", "task-1", budget).unwrap();
        task.start_attempt("attempt-1", AttemptReason::Initial, None)
            .unwrap();
        ReadOnlyLoopController::start_with_task_run(log, goal, "loop-wiki", task).unwrap()
    }

    #[test]
    fn wiki_first_only_returns_current_claims_and_preserves_audit_privacy() {
        let (dir, log, mut host) = fixture();
        let mut controller = start_controller(log, vec![PROJECT_WIKI_RETRIEVAL_TOOL]);
        assert!(
            matches!(controller.retrieve_wiki_first(&host, TOPIC, "first-current"),
            Ok(WikiFirstResult::Wiki(hit)) if hit.claims.is_some())
        );
        let count = EventLog::read_existing(dir.path().join("events.jsonl"))
            .unwrap()
            .len();
        assert!(controller
            .retrieve_wiki_first(&host, TOPIC, "first-current")
            .is_err());
        assert_eq!(
            EventLog::read_existing(dir.path().join("events.jsonl"))
                .unwrap()
                .len(),
            count
        );
        assert!(matches!(
            controller.retrieve_wiki_first(&host, "other", "first-miss"),
            Ok(WikiFirstResult::MemoryFallbackNeeded)
        ));
        host.now = "2026-12-19T10:00:00Z";
        assert!(matches!(
            controller.retrieve_wiki_first(&host, TOPIC, "first-expired"),
            Ok(WikiFirstResult::MemoryFallbackNeeded)
        ));
        host.now = UPDATED;
        host.pages[0].page.confidence = MemoryRecordConfidence::Low;
        assert!(matches!(
            controller.retrieve_wiki_first(&host, TOPIC, "first-low"),
            Ok(WikiFirstResult::MemoryFallbackNeeded)
        ));
        host.pages[0].page.confidence = MemoryRecordConfidence::High;
        host.sources.clear();
        assert!(matches!(
            controller.retrieve_wiki_first(&host, TOPIC, "first-unavailable"),
            Ok(WikiFirstResult::MemoryFallbackNeeded)
        ));
        host.revoked = true;
        assert!(matches!(
            controller.retrieve_wiki_first(&host, TOPIC, "first-revoked"),
            Ok(WikiFirstResult::MemoryFallbackNeeded)
        ));
        let events = EventLog::read_existing(dir.path().join("events.jsonl")).unwrap();
        let raw = serde_json::to_string(&events).unwrap();
        assert!(!raw.contains(&host.pages[0].page.title));
        assert!(!raw.contains("Build passed"));
        assert!(!events
            .iter()
            .any(|event| event.event_type.starts_with("memory_retrieval")
                || event.event_type == "wiki_revision_published"));
    }

    #[test]
    fn wiki_first_never_turns_authorization_policy_or_conflict_errors_into_fallback() {
        let (_dir, log, mut host) = fixture();
        let mut controller = start_controller(log, vec![PROJECT_WIKI_RETRIEVAL_TOOL]);
        host.scope = None;
        assert!(matches!(
            controller.retrieve_wiki_first(&host, TOPIC, "first-scope"),
            Err(LoopControllerError::ProjectWikiScopeMismatch)
        ));
        assert_eq!(host.publication_reads.get(), 0);
        host.scope = Some(MemoryQuery::new("project-a", Some("goal-1"), Some("task-1")).unwrap());
        host.pages.push(host.pages[0].clone());
        assert!(matches!(
            controller.retrieve_wiki_first(&host, TOPIC, "first-conflict"),
            Err(LoopControllerError::ProjectWikiInvalid)
        ));

        let (_dir, log, host) = fixture();
        let mut denied = start_controller(log, vec!["git_status"]);
        assert!(matches!(
            denied.retrieve_wiki_first(&host, TOPIC, "first-denied"),
            Err(LoopControllerError::PolicyDenied { .. })
        ));
        assert_eq!(host.publication_reads.get(), 0);
    }

    #[test]
    fn controller_retrieval_requires_scope_and_policy_and_returns_citations() {
        assert!(steerbox::tool_registry::ToolRegistry::baseline()
            .unwrap()
            .get(PROJECT_WIKI_RETRIEVAL_TOOL)
            .is_none());
        let (dir, log, host) = fixture();
        let path = dir.path().join("events.jsonl");
        let mut controller = start_controller(log, vec![PROJECT_WIKI_RETRIEVAL_TOOL]);
        let hit = controller
            .retrieve_project_wiki(&host, TOPIC, "wiki-read-1")
            .unwrap()
            .unwrap();
        assert_eq!(hit.wiki_page_id, "page-1");
        assert_eq!(hit.citations.len(), 2);
        let events = EventLog::read_existing(&path).unwrap();
        let policy = events
            .iter()
            .find(|event| event.event_type == "policy_decision")
            .unwrap();
        assert_eq!(policy.payload["tool_id"], PROJECT_WIKI_RETRIEVAL_TOOL);
        assert_eq!(policy.step_id.as_deref(), Some("wiki-read-1"));
        assert_eq!(policy.loop_run_id.as_deref(), Some("loop-wiki"));
        assert_eq!(policy.task_run_id.as_deref(), Some("task-1"));
        let request = events
            .iter()
            .find(|event| event.event_type == "wiki_retrieval_requested")
            .expect("wiki request event");
        assert_eq!(request.payload["retrieval_id"], "wiki-read-1");
        assert_eq!(request.payload["policy_event_id"], policy.event_id.as_str());
        assert_eq!(request.payload["project_id"], "project-a");
        assert_eq!(request.payload["goal_id"], "goal-1");
        assert_eq!(request.payload["task_id"], "task-1");
        assert_eq!(request.loop_run_id.as_deref(), Some("loop-wiki"));
        assert_eq!(request.task_run_id.as_deref(), Some("task-1"));
        assert_eq!(request.attempt_id.as_deref(), Some("attempt-1"));
        let wiki = events
            .iter()
            .filter(|event| event.event_type == "wiki_page_revalidated")
            .collect::<Vec<_>>();
        assert_eq!(wiki.len(), 1);
        assert!(
            policy.sequence_no.unwrap() < request.sequence_no.unwrap()
                && request.sequence_no.unwrap() < wiki[0].sequence_no.unwrap()
        );
        assert_eq!(wiki[0].loop_run_id.as_deref(), Some("loop-wiki"));
        assert_eq!(wiki[0].task_run_id.as_deref(), Some("task-1"));
        assert_eq!(wiki[0].attempt_id.as_deref(), Some("attempt-1"));
        assert_eq!(wiki[0].payload["retrieval_id"], "wiki-read-1");
        assert_eq!(wiki[0].payload["policy_event_id"], policy.event_id.as_str());
        assert_eq!(host.publication_reads.get(), 1);
        assert_eq!(host.scope_reads.get(), 1);
    }

    #[test]
    fn controller_retrieval_rejects_foreign_scope_and_denied_policy() {
        let (dir, log, mut host) = fixture();
        let path = dir.path().join("events.jsonl");
        host.scope =
            Some(MemoryQuery::new("project-a", Some("other-goal"), Some("task-1")).unwrap());
        let mut controller = start_controller(log, vec![PROJECT_WIKI_RETRIEVAL_TOOL]);
        assert!(matches!(
            controller.retrieve_project_wiki(&host, TOPIC, "wiki-read-scope"),
            Err(LoopControllerError::ProjectWikiScopeMismatch)
        ));
        host.scope =
            Some(MemoryQuery::new("other-project", Some("goal-1"), Some("task-1")).unwrap());
        assert!(matches!(
            controller.retrieve_project_wiki(&host, TOPIC, "wiki-read-project"),
            Err(LoopControllerError::ProjectWikiScopeMismatch)
        ));
        host.scope =
            Some(MemoryQuery::new("project-a", Some("goal-1"), Some("other-task")).unwrap());
        assert!(matches!(
            controller.retrieve_project_wiki(&host, TOPIC, "wiki-read-task"),
            Err(LoopControllerError::ProjectWikiScopeMismatch)
        ));
        host.scope = None;
        assert!(matches!(
            controller.retrieve_project_wiki(&host, TOPIC, "wiki-read-missing-scope"),
            Err(LoopControllerError::ProjectWikiScopeMismatch)
        ));
        host.scope = Some(MemoryQuery::new("project-a", None, Some("task-1")).unwrap());
        assert!(matches!(
            controller.retrieve_project_wiki(&host, TOPIC, "wiki-read-task-only"),
            Err(LoopControllerError::ProjectWikiScopeMismatch)
        ));
        assert_eq!(host.publication_reads.get(), 0);
        let events = EventLog::read_existing(&path).unwrap();
        assert!(!events.iter().any(|event| {
            matches!(
                event.event_type.as_str(),
                "policy_decision" | "wiki_retrieval_requested"
            ) || event.event_type.starts_with("wiki_page_")
        }));

        let (_dir, log, host) = fixture();
        let path = _dir.path().join("events.jsonl");
        let mut controller = start_controller(log, vec!["git_status"]);
        let error = match controller.retrieve_project_wiki(&host, TOPIC, "wiki-read-denied") {
            Err(error) => error,
            Ok(_) => panic!("denied wiki retrieval returned a hit"),
        };
        assert!(matches!(error, LoopControllerError::PolicyDenied { .. }));
        assert_eq!(host.publication_reads.get(), 0);
        let events = EventLog::read_existing(&path).unwrap();
        assert!(events
            .iter()
            .any(|event| event.event_type == "policy_decision"));
        assert!(!events.iter().any(|event| {
            event.event_type == "wiki_retrieval_requested"
                || event.event_type.starts_with("wiki_page_")
        }));
    }

    #[test]
    fn controller_retrieval_validates_topic_and_retrieval_ids_before_policy() {
        let (dir, log, host) = fixture();
        let path = dir.path().join("events.jsonl");
        let mut controller = start_controller(log, vec![PROJECT_WIKI_RETRIEVAL_TOOL]);
        for (topic, retrieval_id) in [
            (TOPIC, String::new()),
            (TOPIC, "bad id".to_owned()),
            (TOPIC, "a".repeat(161)),
            ("bad topic", "wiki-read-bad-topic".to_owned()),
        ] {
            assert!(matches!(
                controller.retrieve_project_wiki(&host, topic, retrieval_id),
                Err(LoopControllerError::ProjectWikiInvalid)
            ));
        }
        assert_eq!(host.publication_reads.get(), 0);
        assert_eq!(host.scope_reads.get(), 0);
        let events = EventLog::read_existing(&path).unwrap();
        assert!(!events.iter().any(|event| {
            matches!(
                event.event_type.as_str(),
                "policy_decision" | "wiki_retrieval_requested"
            ) || event.event_type.starts_with("wiki_page_")
        }));
    }

    #[test]
    fn memory_source_revocation_invalidates_published_wiki_source() {
        let (dir, mut log, host) = fixture();
        let mut source = EventEnvelope::new(
            "verification",
            "build",
            "verification_completed",
            "source",
            "source",
            serde_json::json!({"status":"passed"}),
        )
        .unwrap();
        source.project_id = Some("project-a".into());
        log.append(source).unwrap();
        let store = MemoryStore::open(dir.path().join("memory.jsonl"));
        store
            .revoke_project_memory_source("project-a", "build", &mut log, chrono::Utc::now())
            .unwrap();
        assert!(query_project_wiki(&host, &mut log, TOPIC)
            .unwrap()
            .is_none());
        let events = log.read_all().unwrap();
        let revoked = events
            .iter()
            .find(|event| event.event_type == "memory_source_revoked")
            .unwrap();
        assert_eq!(revoked.aggregate_id, "build");
        let stale = events
            .iter()
            .find(|event| event.event_type == "wiki_page_staled")
            .expect("revoked source produces a stale audit event");
        assert_eq!(stale.payload["reason"], "source_revoked");
    }

    #[test]
    fn controller_project_wide_scope_does_not_leak_goal_or_task_bound_pages() {
        let (dir, log, mut host) = fixture();
        host.scope = Some(MemoryQuery::new("project-a", None, None).unwrap());
        let path = dir.path().join("events.jsonl");
        let mut controller = start_controller(log, vec![PROJECT_WIKI_RETRIEVAL_TOOL]);
        assert!(matches!(
            controller.retrieve_project_wiki(&host, TOPIC, "wiki-project-wide"),
            Ok(None)
        ));
        let events = EventLog::read_existing(&path).unwrap();
        assert!(events
            .iter()
            .any(|event| event.event_type == "policy_decision"));
        let request = events
            .iter()
            .find(|event| event.event_type == "wiki_retrieval_requested")
            .expect("wiki request event");
        assert_eq!(request.payload["project_id"], "project-a");
        assert_eq!(request.payload["goal_id"], serde_json::Value::Null);
        assert_eq!(request.payload["task_id"], serde_json::Value::Null);
        assert!(!events
            .iter()
            .any(|event| event.event_type.starts_with("wiki_page_")));
    }

    #[test]
    fn controller_project_page_retrieval_uses_current_run_identity_for_recovery() {
        let (dir, log, mut host) = fixture();
        host.pages[0].page.goal_id = None;
        host.pages[0].page.task_id = None;
        let path = dir.path().join("events.jsonl");
        let mut controller = start_controller(log, vec![PROJECT_WIKI_RETRIEVAL_TOOL]);
        let hit = controller
            .retrieve_project_wiki(&host, TOPIC, "wiki-read-project-page")
            .unwrap()
            .unwrap();
        assert_eq!(hit.wiki_page_id, "page-1");
        let events = EventLog::read_existing(&path).unwrap();
        let wiki = events
            .iter()
            .find(|event| event.event_type == "wiki_page_revalidated")
            .expect("wiki event");
        assert_eq!(wiki.goal_id.as_deref(), Some("goal-1"));
        assert_eq!(wiki.task_id.as_deref(), Some("task-1"));
        assert_eq!(wiki.task_run_id.as_deref(), Some("task-1"));
        assert_eq!(wiki.loop_run_id.as_deref(), Some("loop-wiki"));
        assert_eq!(wiki.attempt_id.as_deref(), Some("attempt-1"));
        assert_eq!(wiki.payload["page_goal_id"], serde_json::Value::Null);
        assert_eq!(wiki.payload["page_task_id"], serde_json::Value::Null);
        let paths = RecoveryInputPaths::events_only(&path);
        let input = controller.capture_recovery_input(&paths).unwrap();
        let assessment = input.assess(&paths);
        assert_ne!(assessment.verdict, RecoveryVerdict::InconsistentState);
    }

    #[test]
    fn explicit_wiki_page_revocation_hides_the_page_and_keeps_history() {
        let (_dir, mut log, host) = fixture();
        let as_of = "2026-12-18T10:03:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();
        let sequence = revoke_project_wiki_page(&host.pages[0], &mut log, as_of).unwrap();
        let events = log.read_all().unwrap();
        let revoked = events
            .iter()
            .find(|event| event.sequence_no == Some(sequence))
            .unwrap();
        assert_eq!(revoked.event_type, "wiki_page_revoked");
        assert_eq!(revoked.aggregate_type, "wiki_page");
        assert_eq!(revoked.aggregate_id, "page-1");
        assert_eq!(revoked.project_id.as_deref(), Some("project-a"));
        assert_eq!(revoked.payload["wiki_page_id"], "page-1");
        assert_eq!(revoked.payload["revision_id"], "revision-1");
        assert_eq!(revoked.payload["object_version"], 1);
        assert_eq!(revoked.payload["reason"], "host_revoked");
        assert_eq!(revoked.occurred_at, as_of.to_rfc3339());
        let count = events.len();
        let replay = revoke_project_wiki_page(&host.pages[0], &mut log, as_of).unwrap();
        assert_eq!(replay, sequence);
        assert_eq!(log.read_all().unwrap().len(), count);

        assert!(query_project_wiki(&host, &mut log, TOPIC)
            .unwrap()
            .is_none());
        let events = log.read_all().unwrap();
        let stale = events
            .iter()
            .find(|event| event.event_type == "wiki_page_staled")
            .expect("revoked page produces a stale audit event");
        assert_eq!(stale.payload["reason"], "page_revoked");
        assert_eq!(
            events
                .iter()
                .filter(|event| event.event_type == "wiki_page_revoked")
                .count(),
            1
        );

        let (_dir, mut before_log, host) = fixture();
        let before = "2026-12-18T10:01:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();
        assert!(revoke_project_wiki_page(&host.pages[0], &mut before_log, before).is_err());
        assert!(before_log.read_all().unwrap().is_empty());

        let (mut page, revision, packs) = published();
        page.wiki_page_id = "bad/id".into();
        let invalid = WikiPublication {
            page,
            revision,
            packs,
        };
        let (_dir, mut invalid_log, _) = fixture();
        assert!(revoke_project_wiki_page(&invalid, &mut invalid_log, as_of).is_err());
        assert!(invalid_log.read_all().unwrap().is_empty());
    }

    #[test]
    fn wiki_page_revocation_requires_a_published_page() {
        for state in [
            WikiLifecycle::Draft,
            WikiLifecycle::Stale,
            WikiLifecycle::Revoked,
        ] {
            let (mut page, mut revision, packs) = published();
            page.lifecycle_state = state;
            if state == WikiLifecycle::Draft {
                revision.publish_decision = WikiDecision::Pending;
                revision.verification_status = WikiVerification::Pending;
            }
            let publication = WikiPublication {
                page,
                revision,
                packs,
            };
            let (_dir, mut log, _) = fixture();
            let as_of = "2026-12-18T10:03:00Z"
                .parse::<chrono::DateTime<chrono::Utc>>()
                .unwrap();
            assert!(revoke_project_wiki_page(&publication, &mut log, as_of).is_err());
            assert!(log.read_all().unwrap().is_empty());
        }
    }

    #[test]
    fn wiki_page_revocation_ids_are_scoped_by_project() {
        let (_dir, mut log, host) = fixture();
        let as_of = "2026-12-18T10:03:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();
        let first = revoke_project_wiki_page(&host.pages[0], &mut log, as_of).unwrap();

        let (mut page, mut revision, mut packs) = published();
        page.project_id = "project-b".into();
        revision.project_id = "project-b".into();
        for pack in &mut packs {
            pack.project_id = "project-b".into();
        }
        revision.evidence_digests = packs
            .iter()
            .map(|pack| (pack.evidence_pack_id.clone(), pack.fingerprint().unwrap()))
            .collect();
        let other = WikiPublication {
            page,
            revision,
            packs,
        };
        let second = revoke_project_wiki_page(&other, &mut log, as_of).unwrap();
        assert_ne!(first, second);
        let events = log.read_all().unwrap();
        let revoked: Vec<_> = events
            .iter()
            .filter(|event| event.event_type == "wiki_page_revoked")
            .collect();
        assert_eq!(revoked.len(), 2);
        assert!(revoked
            .iter()
            .any(|event| event.project_id.as_deref() == Some("project-a")));
        assert!(revoked
            .iter()
            .any(|event| event.project_id.as_deref() == Some("project-b")));
        assert_ne!(revoked[0].event_id, revoked[1].event_id);
        assert_eq!(
            revoke_project_wiki_page(&host.pages[0], &mut log, as_of).unwrap(),
            first
        );
        assert_eq!(
            revoke_project_wiki_page(&other, &mut log, as_of).unwrap(),
            second
        );
    }

    #[test]
    fn publication_store_roundtrips_and_store_host_query_uses_snapshot() {
        let (dir, mut log, host) = fixture();
        let store_path = dir.path().join("wiki-publications.jsonl");
        let store = WikiPublicationStore::open(&store_path).unwrap();
        let publication = host.pages[0].clone();
        assert_eq!(store.append(&publication).unwrap(), 1);
        assert_eq!(store.read_all().unwrap(), vec![publication.clone()]);
        assert_eq!(
            store.current_publications().unwrap(),
            vec![publication.clone()]
        );
        let store_host = WikiPublicationStoreHost::new(&store, &host).unwrap();
        let hit = query_project_wiki(&store_host, &mut log, TOPIC)
            .unwrap()
            .unwrap();
        assert_eq!(hit.revision_id, "revision-1");
        assert_eq!(hit.claims.unwrap(), publication.revision.structured_claims);
        assert_eq!(hit.citations.len(), 2);
        let events = log.read_all().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_type, "wiki_page_revalidated");
        assert!(!events
            .iter()
            .any(|event| event.event_type.starts_with("wiki_revision_")));
        assert_eq!(host.publication_reads.get(), 0);
        assert_eq!(host.scope_reads.get(), 1);
        assert_eq!(store.read_all().unwrap(), vec![publication]);
    }

    #[test]
    fn publication_store_enforces_revision_chain_and_no_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let (page, revision, packs) = published();
        let first = WikiPublication {
            page,
            revision,
            packs,
        };
        let second = next_revision(&first);
        let store = WikiPublicationStore::open(dir.path().join("store.jsonl")).unwrap();
        assert_eq!(store.append(&first).unwrap(), 1);
        assert_eq!(store.append(&second).unwrap(), 2);
        assert_eq!(
            store.read_all().unwrap(),
            vec![first.clone(), second.clone()]
        );
        assert_eq!(store.current_publications().unwrap(), vec![second.clone()]);

        // Duplicate revision/object version and rewrites are rejected.
        assert!(matches!(
            store.append(&first),
            Err(WikiStoreError::DuplicateRevision)
        ));
        assert_eq!(store.read_all().unwrap().len(), 2);
        let mut duplicate = first.clone();
        duplicate.page.object_version = 2;
        duplicate.page.current_revision_id = "revision-dup".into();
        duplicate.page.updated_at = "2026-12-18T10:04:00Z".into();
        duplicate.revision.object_version = 2;
        duplicate.revision.revision_id = "revision-dup".into();
        duplicate.revision.parent_revision_id = Some("revision-1".into());
        duplicate.revision.created_at = "2026-12-18T10:03:00Z".into();
        assert!(store.append(&duplicate).is_err());

        // A fresh chain must start at version 1 and advance without gaps.
        let fresh = WikiPublicationStore::open(dir.path().join("fresh.jsonl")).unwrap();
        assert!(fresh.append(&second).is_err());
        assert_eq!(fresh.read_all().unwrap().len(), 0);
        assert_eq!(fresh.append(&first).unwrap(), 1);
        let mut gap = second.clone();
        gap.page.object_version = 3;
        gap.page.current_revision_id = "revision-3".into();
        gap.page.updated_at = "2026-12-18T10:05:00Z".into();
        gap.revision.object_version = 3;
        gap.revision.revision_id = "revision-3".into();
        gap.revision.parent_revision_id = Some("revision-1".into());
        gap.revision.created_at = "2026-12-18T10:04:00Z".into();
        assert!(matches!(
            fresh.append(&gap),
            Err(WikiStoreError::RevisionConflict)
        ));
        let mut wrong_parent = second.clone();
        wrong_parent.revision.parent_revision_id = Some("revision-0".into());
        assert!(fresh.append(&wrong_parent).is_err());

        // Reordered/missing history is rejected on read.
        let ordered = fs::read_to_string(dir.path().join("store.jsonl")).unwrap();
        let mut lines: Vec<&str> = ordered.lines().collect();
        lines.reverse();
        fs::write(
            dir.path().join("store.jsonl"),
            format!("{}\n", lines.join("\n")),
        )
        .unwrap();
        assert!(matches!(
            store.read_all(),
            Err(WikiStoreError::RevisionConflict)
        ));
    }

    #[test]
    fn publication_store_rejects_invalid_malformed_and_unsafe_storage() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.jsonl");
        let store = WikiPublicationStore::open(&path).unwrap();
        let (mut page, mut revision, packs) = published();
        page.lifecycle_state = WikiLifecycle::Draft;
        revision.verification_status = WikiVerification::Pending;
        revision.publish_decision = WikiDecision::Pending;
        let invalid = WikiPublication {
            page,
            revision,
            packs,
        };
        assert!(store.append(&invalid).is_err());
        assert_eq!(store.read_all().unwrap().len(), 0);

        let (page, revision, packs) = published();
        let valid = WikiPublication {
            page,
            revision,
            packs,
        };
        assert_eq!(store.append(&valid).unwrap(), 1);
        let original = fs::read_to_string(&path).unwrap();
        let original_lines = original.lines().count();

        let mut payload = serde_json::to_value(&valid).unwrap();
        payload["body"] = "raw publication body".into();
        fs::write(
            &path,
            format!("{}\n", serde_json::to_string(&payload).unwrap()),
        )
        .unwrap();
        assert!(matches!(
            store.read_all(),
            Err(WikiStoreError::InvalidJson { .. })
        ));
        fs::write(&path, format!("{original}\nnot-json\n")).unwrap();
        assert!(matches!(
            store.read_all(),
            Err(WikiStoreError::InvalidJson { .. })
        ));
        fs::write(&path, &original).unwrap();
        assert_eq!(store.read_all().unwrap().len(), original_lines);

        let malformed = dir.path().join("malformed.jsonl");
        fs::write(&malformed, "{}\n").unwrap();
        #[cfg(unix)]
        fs::set_permissions(&malformed, fs::Permissions::from_mode(0o600)).unwrap();
        let malformed_store = WikiPublicationStore::open(&malformed).unwrap();
        assert!(matches!(
            malformed_store.read_all(),
            Err(WikiStoreError::InvalidJson { .. })
        ));

        #[cfg(unix)]
        {
            let world_readable = dir.path().join("world-readable.jsonl");
            fs::write(&world_readable, &original).unwrap();
            fs::set_permissions(&world_readable, fs::Permissions::from_mode(0o644)).unwrap();
            assert!(matches!(
                WikiPublicationStore::open(&world_readable),
                Err(WikiStoreError::UnsafePermissions)
            ));
            let link = dir.path().join("linked.jsonl");
            symlink(&path, &link).unwrap();
            assert!(matches!(
                WikiPublicationStore::open(&link),
                Err(WikiStoreError::UnsafePath)
            ));
        }
    }

    #[test]
    fn publication_store_host_keeps_authority_source_expiry_and_low_confidence_rules() {
        let (dir, mut log, mut host) = fixture();
        let store = WikiPublicationStore::open(dir.path().join("store.jsonl")).unwrap();
        let publication = host.pages[0].clone();
        store.append(&publication).unwrap();

        let saved_scope = host.scope.take();
        let store_host = WikiPublicationStoreHost::new(&store, &host).unwrap();
        assert!(query_project_wiki(&store_host, &mut log, TOPIC).is_err());
        host.scope = saved_scope;
        assert_eq!(host.publication_reads.get(), 0);

        host.revoked = true;
        let store_host = WikiPublicationStoreHost::new(&store, &host).unwrap();
        assert!(query_project_wiki(&store_host, &mut log, TOPIC)
            .unwrap()
            .is_none());
        let events = log.read_all().unwrap();
        assert_eq!(events.last().unwrap().event_type, "wiki_page_staled");
        assert_eq!(events.last().unwrap().payload["reason"], "source_revoked");
        assert_eq!(host.publication_reads.get(), 0);
        host.revoked = false;

        host.now = "2026-12-19T10:00:00Z";
        let store_host = WikiPublicationStoreHost::new(&store, &host).unwrap();
        let hit = query_project_wiki(&store_host, &mut log, TOPIC)
            .unwrap()
            .unwrap();
        assert!(hit.claims.is_none());
        let events = log.read_all().unwrap();
        assert_eq!(events.last().unwrap().payload["reason"], "expired");
        assert_eq!(host.publication_reads.get(), 0);

        let (low_dir, mut low_log, low_host) = fixture();
        let low_store = WikiPublicationStore::open(low_dir.path().join("store.jsonl")).unwrap();
        let (mut low_page, low_revision, low_packs) = published();
        low_page.confidence = MemoryRecordConfidence::Low;
        low_store
            .append(&WikiPublication {
                page: low_page,
                revision: low_revision,
                packs: low_packs,
            })
            .unwrap();
        let low_store_host = WikiPublicationStoreHost::new(&low_store, &low_host).unwrap();
        let low_hit = query_project_wiki(&low_store_host, &mut low_log, TOPIC)
            .unwrap()
            .unwrap();
        assert!(low_hit.claims.is_none());
        let low_events = low_log.read_all().unwrap();
        assert_eq!(
            low_events.last().unwrap().payload["reason"],
            "low_confidence"
        );
        assert_eq!(low_host.publication_reads.get(), 0);
    }

    #[test]
    fn publication_store_requires_newline_terminated_records() {
        let dir = tempfile::tempdir().unwrap();
        let (page, revision, packs) = published();
        let first = WikiPublication {
            page,
            revision,
            packs,
        };
        let second = next_revision(&first);
        let path = dir.path().join("store.jsonl");
        let store = WikiPublicationStore::open(&path).unwrap();
        store.append(&first).unwrap();
        let original = fs::read(&path).unwrap();
        assert_eq!(original.last(), Some(&b'\n'));

        // A valid JSON record without its final newline is not a complete store.
        fs::write(&path, &original[..original.len() - 1]).unwrap();
        assert!(matches!(
            store.read_all(),
            Err(WikiStoreError::UnterminatedRecord)
        ));
        let before = fs::read(&path).unwrap();
        assert!(matches!(
            store.append(&second),
            Err(WikiStoreError::UnterminatedRecord)
        ));
        assert_eq!(fs::read(&path).unwrap(), before);

        // Restoring the newline restores normal read/append behavior.
        fs::write(&path, &original).unwrap();
        assert_eq!(store.read_all().unwrap(), vec![first.clone()]);
        assert_eq!(store.append(&second).unwrap(), 2);
        assert_eq!(
            store.read_all().unwrap(),
            vec![first.clone(), second.clone()]
        );

        // Unterminated whitespace after a valid record fails closed and is not
        // modified by append.
        fs::write(&path, &original).unwrap();
        let mut whitespace_tail = original.clone();
        whitespace_tail.extend_from_slice(b"   ");
        fs::write(&path, &whitespace_tail).unwrap();
        assert!(matches!(
            store.read_all(),
            Err(WikiStoreError::UnterminatedRecord)
        ));
        let before = fs::read(&path).unwrap();
        assert!(matches!(
            store.append(&second),
            Err(WikiStoreError::UnterminatedRecord)
        ));
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn publication_store_rejects_blank_or_whitespace_lines() {
        let dir = tempfile::tempdir().unwrap();
        let (page, revision, packs) = published();
        let first = WikiPublication {
            page,
            revision,
            packs,
        };
        let path = dir.path().join("store.jsonl");
        let store = WikiPublicationStore::open(&path).unwrap();
        store.append(&first).unwrap();
        let original = fs::read(&path).unwrap();
        assert_eq!(original.last(), Some(&b'\n'));

        for (label, tail) in [
            ("interior empty line", b"\n".as_slice()),
            ("interior whitespace line", b"   \n".as_slice()),
        ] {
            let mut bytes = original.clone();
            bytes.extend_from_slice(tail);
            fs::write(&path, &bytes).unwrap();
            assert!(
                matches!(store.read_all(), Err(WikiStoreError::InvalidJson { .. })),
                "{label}"
            );
            let before = fs::read(&path).unwrap();
            let second = next_revision(&first);
            assert!(
                matches!(
                    store.append(&second),
                    Err(WikiStoreError::InvalidJson { .. })
                ),
                "{label}"
            );
            assert_eq!(fs::read(&path).unwrap(), before, "{label}");
        }

        // A leading blank line is also invalid; a whitespace-only file without
        // any record is rejected rather than treated as an empty store.
        let mut leading = b"\n".to_vec();
        leading.extend_from_slice(&original);
        fs::write(&path, leading).unwrap();
        assert!(matches!(
            store.read_all(),
            Err(WikiStoreError::InvalidJson { .. })
        ));
        fs::write(&path, b"   \n").unwrap();
        assert!(matches!(
            store.read_all(),
            Err(WikiStoreError::InvalidJson { .. })
        ));
    }

    #[test]
    fn publication_audit_records_metadata_and_replays_idempotently() {
        let (dir, mut log, host) = fixture();
        let store_path = dir.path().join("store.jsonl");
        let store = WikiPublicationStore::open(&store_path).unwrap();
        let publication = host.pages[0].clone();
        store.append(&publication).unwrap();
        let store_before = fs::read(&store_path).unwrap();
        let as_of = "2026-12-18T10:03:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();
        let sequence =
            record_project_wiki_revision_published(&publication, &store, &mut log, as_of).unwrap();
        let events = log.read_all().unwrap();
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.sequence_no, Some(sequence));
        assert_eq!(event.event_type, "wiki_revision_published");
        assert_eq!(event.project_id.as_deref(), Some("project-a"));
        assert_eq!(event.aggregate_type, "wiki_page");
        assert_eq!(event.aggregate_id, "page-1");
        assert_eq!(event.payload["project_id"], "project-a");
        assert_eq!(event.payload["wiki_page_id"], "page-1");
        assert_eq!(event.payload["revision_id"], "revision-1");
        assert_eq!(event.payload["object_version"], 1);
        assert_eq!(event.payload["parent_revision_id"], serde_json::Value::Null);
        assert_eq!(
            event.payload["evidence_pack_ids"],
            serde_json::json!(["pack-1", "pack-2"])
        );
        assert_eq!(
            event.payload["source_refs"],
            serde_json::json!(["event:build", "artifact:report"])
        );
        assert!(!serde_json::to_string(&events)
            .unwrap()
            .contains("Build passed"));
        assert!(!serde_json::to_string(&events)
            .unwrap()
            .contains("Build verification"));
        assert_eq!(fs::read(&store_path).unwrap(), store_before);

        let replay = record_project_wiki_revision_published(
            &publication,
            &store,
            &mut log,
            as_of + chrono::Duration::hours(1),
        )
        .unwrap();
        assert_eq!(replay, sequence);
        assert_eq!(log.read_all().unwrap().len(), 1);

        // A second/conflicting event for the same page/revision is ambiguous.
        let mut conflicting = EventEnvelope::new(
            "wiki_page",
            "conflicting-wiki-revision-published",
            "wiki_revision_published",
            "page-1",
            "page-1",
            serde_json::json!({
                "project_id": "project-a",
                "wiki_page_id": "page-1",
                "revision_id": "revision-1",
                "object_version": 99,
                "parent_revision_id": null,
                "evidence_pack_ids": ["pack-1"],
                "source_refs": ["event:build"],
            }),
        )
        .unwrap();
        conflicting.project_id = Some("project-a".into());
        log.append(conflicting).unwrap();
        let count = log.read_all().unwrap().len();
        assert!(matches!(
            record_project_wiki_revision_published(&publication, &store, &mut log, as_of),
            Err(WikiPublishError::Conflict)
        ));
        assert_eq!(log.read_all().unwrap().len(), count);
    }

    #[test]
    fn publication_audit_requires_exact_current_store_snapshot() {
        let (dir, mut log, host) = fixture();
        let store = WikiPublicationStore::open(dir.path().join("store.jsonl")).unwrap();
        let first = host.pages[0].clone();
        let second = next_revision(&first);
        let as_of = "2026-12-18T10:03:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();

        assert!(matches!(
            record_project_wiki_revision_published(&first, &store, &mut log, as_of),
            Err(WikiPublishError::Invalid(_))
        ));
        assert!(log.read_all().unwrap().is_empty());

        store.append(&first).unwrap();
        let mut mismatched = first.clone();
        mismatched.page.title = "Different title".into();
        assert!(matches!(
            record_project_wiki_revision_published(&mismatched, &store, &mut log, as_of),
            Err(WikiPublishError::Invalid(_))
        ));
        assert!(log.read_all().unwrap().is_empty());

        // Store has revision 1; auditing revision 2 before it is current fails.
        assert!(matches!(
            record_project_wiki_revision_published(&second, &store, &mut log, as_of),
            Err(WikiPublishError::Invalid(_))
        ));
        assert!(log.read_all().unwrap().is_empty());

        store.append(&second).unwrap();
        // Store now has revision 2; auditing the superseded revision 1 fails.
        assert!(matches!(
            record_project_wiki_revision_published(&first, &store, &mut log, as_of),
            Err(WikiPublishError::Invalid(_))
        ));
        assert!(log.read_all().unwrap().is_empty());
        assert_eq!(store.current_publications().unwrap(), vec![second]);
    }

    #[test]
    fn publication_audit_rejects_invalid_publication_and_early_time() {
        let (dir, mut log, host) = fixture();
        let store = WikiPublicationStore::open(dir.path().join("store.jsonl")).unwrap();
        let publication = host.pages[0].clone();
        store.append(&publication).unwrap();
        let as_of = "2026-12-18T10:03:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();

        let mut draft = publication.clone();
        draft.page.lifecycle_state = WikiLifecycle::Draft;
        draft.revision.verification_status = WikiVerification::Pending;
        draft.revision.publish_decision = WikiDecision::Pending;
        assert!(matches!(
            record_project_wiki_revision_published(&draft, &store, &mut log, as_of),
            Err(WikiPublishError::Invalid(_))
        ));
        let mut invalid = publication.clone();
        invalid.page.current_revision_id = "revision-other".into();
        assert!(matches!(
            record_project_wiki_revision_published(&invalid, &store, &mut log, as_of),
            Err(WikiPublishError::Invalid(_))
        ));
        let early = "2026-12-18T10:01:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();
        assert!(matches!(
            record_project_wiki_revision_published(&publication, &store, &mut log, early),
            Err(WikiPublishError::Invalid(_))
        ));
        assert!(log.read_all().unwrap().is_empty());
    }

    #[test]
    fn publication_audit_does_not_publish_authorize_mutate_or_leak() {
        let (dir, mut log, host) = fixture();
        let store_path = dir.path().join("store.jsonl");
        let store = WikiPublicationStore::open(&store_path).unwrap();
        let publication = host.pages[0].clone();
        store.append(&publication).unwrap();
        let store_before = fs::read(&store_path).unwrap();
        let as_of = "2026-12-18T10:03:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();
        record_project_wiki_revision_published(&publication, &store, &mut log, as_of).unwrap();
        let events = log.read_all().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_type, "wiki_revision_published");
        assert!(!events.iter().any(|event| event
            .event_type
            .starts_with("wiki_revision_generated")
            || event.event_type.starts_with("wiki_revision_rejected")
            || event.event_type == "wiki_page_revalidated"
            || event.event_type == "wiki_page_staled"));
        assert_eq!(fs::read(&store_path).unwrap(), store_before);
        assert_eq!(host.publication_reads.get(), 0);
        assert_eq!(host.scope_reads.get(), 0);
        assert!(!host.revoked);
        assert_eq!(host.sources.len(), 2);
        assert_eq!(store.current_publications().unwrap(), vec![publication]);
    }

    #[test]
    fn publication_audit_rejects_noncanonical_replay_envelopes() {
        let (dir, mut log, host) = fixture();
        let store = WikiPublicationStore::open(dir.path().join("store.jsonl")).unwrap();
        let publication = host.pages[0].clone();
        store.append(&publication).unwrap();
        let as_of = "2026-12-18T10:03:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();
        record_project_wiki_revision_published(&publication, &store, &mut log, as_of).unwrap();
        let canonical = log.read_all().unwrap().pop().unwrap();

        fn goal(event: &mut EventEnvelope) {
            event.goal_id = Some("other-goal".into());
        }
        fn task_run(event: &mut EventEnvelope) {
            event.task_run_id = Some("other-task-run".into());
        }
        fn producer(event: &mut EventEnvelope) {
            event.producer = "other-producer".into();
        }
        fn redaction(event: &mut EventEnvelope) {
            event.redaction_class = "public".into();
        }
        fn early_occurred_at(event: &mut EventEnvelope) {
            event.occurred_at = "2026-12-18T10:01:00Z".into();
        }

        type Mutation = fn(&mut EventEnvelope);
        let mutations: [(&str, Mutation); 5] = [
            ("goal", goal),
            ("task_run", task_run),
            ("producer", producer),
            ("redaction", redaction),
            ("early occurred_at", early_occurred_at),
        ];
        for (label, mutate) in mutations {
            let (dir, mut log, host) = fixture();
            let store = WikiPublicationStore::open(dir.path().join("store.jsonl")).unwrap();
            store.append(&host.pages[0]).unwrap();
            let mut conflicting = canonical.clone();
            mutate(&mut conflicting);
            log.append(conflicting).unwrap();
            let before = log.read_all().unwrap().len();
            assert!(
                matches!(
                    record_project_wiki_revision_published(&publication, &store, &mut log, as_of),
                    Err(WikiPublishError::Conflict)
                ),
                "{label}"
            );
            assert_eq!(log.read_all().unwrap().len(), before, "{label}");
        }
    }

    #[test]
    fn wiki_revision_generation_records_draft_and_replays() {
        let (dir, mut log, host) = fixture();
        let candidate = source_candidate();
        append_candidate_event(&mut log, &candidate);
        let as_of = "2026-12-18T10:03:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();
        let generated = generate_project_wiki_revision(&candidate, &mut log, as_of).unwrap();
        assert_eq!(generated.event_sequence, 2);
        assert_eq!(
            generated.publication.page.lifecycle_state,
            WikiLifecycle::Draft
        );
        assert_eq!(generated.publication.page.object_version, 1);
        assert_eq!(
            generated.publication.revision.verification_status,
            WikiVerification::Pending
        );
        assert_eq!(
            generated.publication.revision.publish_decision,
            WikiDecision::Pending
        );
        assert_eq!(generated.publication.revision.parent_revision_id, None);
        assert!(generated
            .publication
            .page
            .wiki_page_id
            .starts_with("wiki-page-"));
        assert!(generated
            .publication
            .revision
            .revision_id
            .starts_with("wiki-revision-"));
        generated
            .publication
            .page
            .validate(
                &generated.publication.revision,
                &generated.publication.packs,
            )
            .unwrap();
        assert_eq!(
            generated.publication.revision.structured_claims,
            candidate.proposed_claims
        );
        assert_eq!(
            generated.publication.revision.evidence_pack_ids,
            candidate.evidence_pack_ids
        );
        assert_eq!(
            generated.publication.revision.source_refs,
            candidate.source_refs
        );
        assert_eq!(
            generated.publication.revision.generated_by,
            "steerbox-host-wiki-generator"
        );
        assert_eq!(
            generated.publication.revision.generator_prompt_version,
            "source-readback-v1"
        );

        let events = log.read_all().unwrap();
        assert_eq!(events.len(), 2);
        let event = &events[1];
        assert_eq!(event.event_type, "wiki_revision_generated");
        assert_eq!(event.project_id.as_deref(), Some("project-a"));
        assert_eq!(event.aggregate_type, "wiki_page");
        assert_eq!(event.aggregate_id, generated.publication.page.wiki_page_id);
        assert_eq!(event.payload["candidate_id"], "candidate-1");
        assert_eq!(event.payload["project_id"], "project-a");
        assert_eq!(
            event.payload["wiki_page_id"],
            generated.publication.page.wiki_page_id
        );
        assert_eq!(
            event.payload["revision_id"],
            generated.publication.revision.revision_id
        );
        assert_eq!(event.payload["object_version"], 1);
        assert_eq!(event.payload["parent_revision_id"], serde_json::Value::Null);
        assert_eq!(
            event.payload["evidence_pack_ids"],
            serde_json::json!(candidate.evidence_pack_ids)
        );
        assert_eq!(
            event.payload["source_refs"],
            serde_json::json!(candidate.source_refs)
        );
        assert_eq!(event.payload["risk_class"], "high");
        let event_json = serde_json::to_string(event).unwrap();
        assert!(!event_json.contains("Candidate title"));
        assert!(!event_json.contains("Build passed"));
        assert!(!event_json.contains(candidate.evidence_pack.sources[0].excerpt_hash.as_str()));

        let store = WikiPublicationStore::open(dir.path().join("store.jsonl")).unwrap();
        assert!(store.current_publications().unwrap().is_empty());
        let store_host = WikiPublicationStoreHost::new(&store, &host).unwrap();
        assert!(query_project_wiki(&store_host, &mut log, "candidate-topic")
            .unwrap()
            .is_none());
        let replay = generate_project_wiki_revision(
            &candidate,
            &mut log,
            as_of + chrono::Duration::hours(1),
        )
        .unwrap();
        assert_eq!(replay, generated);
        assert_eq!(log.read_all().unwrap().len(), 2);
        assert!(!log
            .read_all()
            .unwrap()
            .iter()
            .any(|event| event.event_type == "wiki_revision_published"));
    }

    #[test]
    fn wiki_revision_generation_requires_unique_exact_candidate_event() {
        let (_dir, mut log, _host) = fixture();
        let candidate = source_candidate();
        let as_of = "2026-12-18T10:03:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();

        assert!(matches!(
            generate_project_wiki_revision(&candidate, &mut log, as_of),
            Err(WikiRevisionGenerationError::Invalid(_))
        ));
        assert!(log
            .read_all()
            .unwrap()
            .iter()
            .all(|event| { event.event_type != "wiki_revision_generated" }));

        let mut tampered = candidate.clone();
        tampered.proposed_title = "Tampered candidate".into();
        append_candidate_event(&mut log, &tampered);
        assert!(matches!(
            generate_project_wiki_revision(&candidate, &mut log, as_of),
            Err(WikiRevisionGenerationError::Invalid(_))
        ));
        assert!(log
            .read_all()
            .unwrap()
            .iter()
            .all(|event| { event.event_type != "wiki_revision_generated" }));

        let (_dir, mut duplicate_log, _host) = fixture();
        append_candidate_event(&mut duplicate_log, &candidate);
        let mut duplicate_event = EventEnvelope::new(
            "wiki_candidate",
            "wiki:candidate-1:created:duplicate",
            "wiki_page_candidate_created",
            candidate.candidate_id.clone(),
            candidate.candidate_id.clone(),
            serde_json::to_value(&candidate).unwrap(),
        )
        .unwrap();
        duplicate_event.project_id = Some(candidate.project_id.clone());
        duplicate_event.occurred_at = candidate.created_at.clone();
        duplicate_event.recorded_at = candidate.created_at.clone();
        duplicate_log.append(duplicate_event).unwrap();
        assert!(matches!(
            generate_project_wiki_revision(&candidate, &mut duplicate_log, as_of),
            Err(WikiRevisionGenerationError::Conflict)
        ));
        assert!(duplicate_log
            .read_all()
            .unwrap()
            .iter()
            .all(|event| { event.event_type != "wiki_revision_generated" }));

        let (_dir, mut wrong_project_log, _host) = fixture();
        let mut wrong_project = candidate.clone();
        wrong_project.project_id = "project-b".into();
        append_candidate_event(&mut wrong_project_log, &wrong_project);
        assert!(matches!(
            generate_project_wiki_revision(&candidate, &mut wrong_project_log, as_of),
            Err(WikiRevisionGenerationError::Invalid(_))
        ));
    }

    #[test]
    fn wiki_revision_generation_rejects_invalid_evidence_claims_and_early_time() {
        let (_dir, mut log, _host) = fixture();
        let candidate = source_candidate();
        let as_of = "2026-12-18T10:03:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();
        append_candidate_event(&mut log, &candidate);
        let early = "2026-12-18T10:01:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();
        assert!(matches!(
            generate_project_wiki_revision(&candidate, &mut log, early),
            Err(WikiRevisionGenerationError::Invalid(_))
        ));
        assert!(log
            .read_all()
            .unwrap()
            .iter()
            .all(|event| event.event_type != "wiki_revision_generated"));

        let (_dir, mut invalid_claim_log, _host) = fixture();
        let mut invalid_claim = candidate.clone();
        invalid_claim.proposed_claims[0].source_refs = vec!["artifact:other".into()];
        append_candidate_event(&mut invalid_claim_log, &invalid_claim);
        assert!(matches!(
            generate_project_wiki_revision(&invalid_claim, &mut invalid_claim_log, as_of),
            Err(WikiRevisionGenerationError::Invalid(_))
        ));
        assert!(invalid_claim_log
            .read_all()
            .unwrap()
            .iter()
            .all(|event| event.event_type != "wiki_revision_generated"));

        let (_dir, mut invalid_pack_log, _host) = fixture();
        let mut invalid_pack = candidate.clone();
        invalid_pack.evidence_pack.sources.clear();
        append_candidate_event(&mut invalid_pack_log, &invalid_pack);
        assert!(matches!(
            generate_project_wiki_revision(&invalid_pack, &mut invalid_pack_log, as_of),
            Err(WikiRevisionGenerationError::Invalid(_))
        ));
        assert!(invalid_pack_log
            .read_all()
            .unwrap()
            .iter()
            .all(|event| event.event_type != "wiki_revision_generated"));

        let (_dir, mut invalid_marker_log, _host) = fixture();
        let mut invalid_marker = candidate.clone();
        invalid_marker.risk_class = "medium";
        append_candidate_event(&mut invalid_marker_log, &invalid_marker);
        assert!(matches!(
            generate_project_wiki_revision(&invalid_marker, &mut invalid_marker_log, as_of),
            Err(WikiRevisionGenerationError::Invalid(_))
        ));
        assert!(invalid_marker_log
            .read_all()
            .unwrap()
            .iter()
            .all(|event| event.event_type != "wiki_revision_generated"));
    }

    #[test]
    fn wiki_revision_generation_rejects_revoked_source_and_conflicts() {
        let (_dir, mut log, _host) = fixture();
        let candidate = source_candidate();
        const AS_OF: &str = "2026-12-18T10:03:00Z";
        let as_of = AS_OF.parse::<chrono::DateTime<chrono::Utc>>().unwrap();
        append_candidate_event(&mut log, &candidate);
        let mut revoked = EventEnvelope::new(
            "source",
            "source-revoked",
            "verification_revoked",
            "build",
            "build",
            serde_json::json!({"source_event_id": "build"}),
        )
        .unwrap();
        revoked.project_id = Some(candidate.project_id.clone());
        log.append(revoked).unwrap();
        assert!(matches!(
            generate_project_wiki_revision(&candidate, &mut log, as_of),
            Err(WikiRevisionGenerationError::Invalid(_))
        ));
        assert!(log
            .read_all()
            .unwrap()
            .iter()
            .all(|event| event.event_type != "wiki_revision_generated"));

        let (_dir, mut conflict_log, _host) = fixture();
        append_candidate_event(&mut conflict_log, &candidate);
        let first = generate_project_wiki_revision(&candidate, &mut conflict_log, as_of).unwrap();
        let mut conflicting = EventEnvelope::new(
            "wiki_page",
            "conflicting-generated-event",
            "wiki_revision_generated",
            &first.publication.page.wiki_page_id,
            &first.publication.page.wiki_page_id,
            serde_json::json!({
                "candidate_id": candidate.candidate_id,
                "project_id": candidate.project_id,
                "wiki_page_id": first.publication.page.wiki_page_id,
                "revision_id": first.publication.revision.revision_id,
                "object_version": 1,
                "parent_revision_id": null,
                "evidence_pack_ids": candidate.evidence_pack_ids,
                "source_refs": candidate.source_refs,
                "risk_class": "high",
            }),
        )
        .unwrap();
        conflicting.project_id = Some(candidate.project_id.clone());
        conflict_log.append(conflicting).unwrap();
        let before = conflict_log.read_all().unwrap().len();
        assert!(matches!(
            generate_project_wiki_revision(&candidate, &mut conflict_log, as_of),
            Err(WikiRevisionGenerationError::Conflict)
        ));
        assert_eq!(conflict_log.read_all().unwrap().len(), before);
    }

    #[test]
    fn wiki_revision_generation_rejects_candidate_event_before_candidate_created() {
        let (_dir, mut log, _host) = fixture();
        let candidate = source_candidate();
        let as_of = "2026-12-18T10:03:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();
        let mut event = EventEnvelope::new(
            "wiki_candidate",
            format!("wiki:{}:created", candidate.candidate_id),
            "wiki_page_candidate_created",
            candidate.candidate_id.clone(),
            candidate.candidate_id.clone(),
            serde_json::to_value(&candidate).unwrap(),
        )
        .unwrap();
        event.project_id = Some(candidate.project_id.clone());
        event.occurred_at = "2026-12-18T10:01:00Z".into();
        event.recorded_at = "2026-12-18T10:01:00Z".into();
        log.append(event).unwrap();
        assert!(matches!(
            generate_project_wiki_revision(&candidate, &mut log, as_of),
            Err(WikiRevisionGenerationError::Invalid(_))
        ));
        assert!(log
            .read_all()
            .unwrap()
            .iter()
            .all(|event| event.event_type != "wiki_revision_generated"));
    }

    #[test]
    fn wiki_revision_generation_rejects_generated_event_before_candidate_event() {
        let (_dir, mut source_log, _host) = fixture();
        let candidate = source_candidate();
        let as_of = "2026-12-18T10:03:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();
        append_candidate_event(&mut source_log, &candidate);
        let generated = generate_project_wiki_revision(&candidate, &mut source_log, as_of).unwrap();
        let canonical = source_log
            .read_all()
            .unwrap()
            .into_iter()
            .find(|event| event.event_type == "wiki_revision_generated")
            .unwrap();

        let (_dir, mut log, _host) = fixture();
        log.append(canonical).unwrap();
        append_candidate_event(&mut log, &candidate);
        let before = log.read_all().unwrap().len();
        assert!(matches!(
            generate_project_wiki_revision(&candidate, &mut log, as_of),
            Err(WikiRevisionGenerationError::Conflict)
        ));
        assert_eq!(log.read_all().unwrap().len(), before);
        assert_eq!(before, 2);
        assert!(generated.event_sequence > 1);
    }

    #[test]
    fn wiki_revision_rejection_records_metadata_and_replays() {
        let (dir, mut log, host) = fixture();
        let candidate = source_candidate();
        append_candidate_event(&mut log, &candidate);
        let generated_at = "2026-12-18T10:03:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();
        let generated = generate_project_wiki_revision(&candidate, &mut log, generated_at).unwrap();
        let as_of = "2026-12-18T10:04:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();
        let sequence = record_project_wiki_revision_rejected(
            &generated.publication,
            "conflict",
            &mut log,
            as_of,
        )
        .unwrap();
        assert_eq!(sequence, 3);
        let events = log.read_all().unwrap();
        assert_eq!(events.len(), 3);
        let rejection = &events[2];
        assert_eq!(rejection.event_type, "wiki_revision_rejected");
        assert_eq!(rejection.project_id.as_deref(), Some("project-a"));
        assert_eq!(rejection.aggregate_type, "wiki_page");
        assert_eq!(
            rejection.aggregate_id,
            generated.publication.page.wiki_page_id
        );
        assert_eq!(rejection.payload["candidate_id"], "candidate-1");
        assert_eq!(
            rejection.payload["wiki_page_id"],
            generated.publication.page.wiki_page_id
        );
        assert_eq!(
            rejection.payload["revision_id"],
            generated.publication.revision.revision_id
        );
        assert_eq!(rejection.payload["object_version"], 1);
        assert_eq!(
            rejection.payload["parent_revision_id"],
            serde_json::Value::Null
        );
        assert_eq!(
            rejection.payload["evidence_pack_ids"],
            serde_json::json!(candidate.evidence_pack_ids)
        );
        assert_eq!(
            rejection.payload["source_refs"],
            serde_json::json!(candidate.source_refs)
        );
        assert_eq!(rejection.payload["reason_code"], "conflict");
        assert!(rejection.payload.get("project_id").is_none());
        let rejection_json = serde_json::to_string(rejection).unwrap();
        assert!(!rejection_json.contains("Candidate title"));
        assert!(!rejection_json.contains("Build passed"));
        assert!(!rejection_json.contains(candidate.evidence_pack.sources[0].excerpt_hash.as_str()));
        assert!(!events
            .iter()
            .any(|event| event.event_type == "wiki_revision_published"));

        assert_eq!(host.publication_reads.get(), 0);
        assert_eq!(host.scope_reads.get(), 0);
        assert!(!host.revoked);
        assert_eq!(host.sources.len(), 2);
        let store = WikiPublicationStore::open(dir.path().join("store.jsonl")).unwrap();
        assert!(store.current_publications().unwrap().is_empty());
        let store_host = WikiPublicationStoreHost::new(&store, &host).unwrap();
        assert!(query_project_wiki(&store_host, &mut log, "candidate-topic")
            .unwrap()
            .is_none());

        let replay = record_project_wiki_revision_rejected(
            &generated.publication,
            "conflict",
            &mut log,
            as_of + chrono::Duration::hours(1),
        )
        .unwrap();
        assert_eq!(replay, sequence);
        assert_eq!(log.read_all().unwrap().len(), 3);
    }

    #[test]
    fn wiki_revision_rejection_requires_unique_canonical_generation() {
        let (_dir, mut source_log, _host) = fixture();
        let candidate = source_candidate();
        append_candidate_event(&mut source_log, &candidate);
        let generated_at = "2026-12-18T10:03:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();
        let generated =
            generate_project_wiki_revision(&candidate, &mut source_log, generated_at).unwrap();
        let canonical_generated = source_log
            .read_all()
            .unwrap()
            .into_iter()
            .find(|event| event.event_type == "wiki_revision_generated")
            .unwrap();
        let as_of = "2026-12-18T10:04:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();

        let (_dir, mut missing_log, _host) = fixture();
        append_candidate_event(&mut missing_log, &candidate);
        assert!(matches!(
            record_project_wiki_revision_rejected(
                &generated.publication,
                "conflict",
                &mut missing_log,
                as_of
            ),
            Err(WikiRevisionRejectionError::Invalid(_))
        ));
        assert!(missing_log
            .read_all()
            .unwrap()
            .iter()
            .all(|event| event.event_type != "wiki_revision_rejected"));

        let (_dir, mut tampered_log, _host) = fixture();
        append_candidate_event(&mut tampered_log, &candidate);
        let mut tampered = canonical_generated.clone();
        tampered.payload["risk_class"] = "low".into();
        tampered_log.append(tampered).unwrap();
        assert!(matches!(
            record_project_wiki_revision_rejected(
                &generated.publication,
                "conflict",
                &mut tampered_log,
                as_of
            ),
            Err(WikiRevisionRejectionError::Invalid(_))
        ));
        assert!(tampered_log
            .read_all()
            .unwrap()
            .iter()
            .all(|event| event.event_type != "wiki_revision_rejected"));

        let (_dir, mut duplicate_log, _host) = fixture();
        append_candidate_event(&mut duplicate_log, &candidate);
        duplicate_log.append(canonical_generated.clone()).unwrap();
        let mut duplicate = canonical_generated;
        duplicate.event_id = "duplicate-generated-event".into();
        duplicate_log.append(duplicate).unwrap();
        assert!(matches!(
            record_project_wiki_revision_rejected(
                &generated.publication,
                "conflict",
                &mut duplicate_log,
                as_of
            ),
            Err(WikiRevisionRejectionError::Conflict)
        ));
        assert!(duplicate_log
            .read_all()
            .unwrap()
            .iter()
            .all(|event| event.event_type != "wiki_revision_rejected"));
    }

    #[test]
    fn wiki_revision_rejection_rejects_early_time_and_invalid_inputs() {
        let (_dir, mut log, _host) = fixture();
        let candidate = source_candidate();
        append_candidate_event(&mut log, &candidate);
        let generated_at = "2026-12-18T10:03:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();
        let generated = generate_project_wiki_revision(&candidate, &mut log, generated_at).unwrap();
        let early = "2026-12-18T10:02:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();
        let as_of = "2026-12-18T10:04:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();
        assert!(matches!(
            record_project_wiki_revision_rejected(
                &generated.publication,
                "conflict",
                &mut log,
                early
            ),
            Err(WikiRevisionRejectionError::Invalid(_))
        ));
        assert!(matches!(
            record_project_wiki_revision_rejected(
                &generated.publication,
                "not_allowed",
                &mut log,
                as_of
            ),
            Err(WikiRevisionRejectionError::Invalid(_))
        ));

        let mut published = generated.publication.clone();
        published.page.lifecycle_state = WikiLifecycle::Published;
        published.revision.verification_status = WikiVerification::Passed;
        published.revision.publish_decision = WikiDecision::Published;
        assert!(matches!(
            record_project_wiki_revision_rejected(&published, "conflict", &mut log, as_of),
            Err(WikiRevisionRejectionError::Invalid(_))
        ));

        let mut invalid_id = generated.publication.clone();
        invalid_id.revision.revision_id = "bad revision id".into();
        assert!(matches!(
            record_project_wiki_revision_rejected(&invalid_id, "conflict", &mut log, as_of),
            Err(WikiRevisionRejectionError::Invalid(_))
        ));
        assert!(log
            .read_all()
            .unwrap()
            .iter()
            .all(|event| event.event_type != "wiki_revision_rejected"));
    }

    #[test]
    fn wiki_revision_rejection_rejects_conflicts_and_wrong_order() {
        let (_dir, mut source_log, _host) = fixture();
        let candidate = source_candidate();
        append_candidate_event(&mut source_log, &candidate);
        let generated_at = "2026-12-18T10:03:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();
        let as_of = "2026-12-18T10:04:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();
        let generated =
            generate_project_wiki_revision(&candidate, &mut source_log, generated_at).unwrap();
        let sequence = record_project_wiki_revision_rejected(
            &generated.publication,
            "conflict",
            &mut source_log,
            as_of,
        )
        .unwrap();
        let canonical_rejection = source_log
            .read_all()
            .unwrap()
            .into_iter()
            .find(|event| event.event_type == "wiki_revision_rejected")
            .unwrap();
        assert_eq!(canonical_rejection.sequence_no, Some(sequence));

        assert!(matches!(
            record_project_wiki_revision_rejected(
                &generated.publication,
                "stale",
                &mut source_log,
                as_of
            ),
            Err(WikiRevisionRejectionError::Conflict)
        ));

        let mut duplicate_rejection = canonical_rejection.clone();
        duplicate_rejection.event_id = "duplicate-rejection-event".into();
        source_log.append(duplicate_rejection).unwrap();
        let before = source_log.read_all().unwrap().len();
        assert!(matches!(
            record_project_wiki_revision_rejected(
                &generated.publication,
                "conflict",
                &mut source_log,
                as_of
            ),
            Err(WikiRevisionRejectionError::Conflict)
        ));
        assert_eq!(source_log.read_all().unwrap().len(), before);

        let (_dir, mut order_log, _host) = fixture();
        append_candidate_event(&mut order_log, &candidate);
        order_log.append(canonical_rejection).unwrap();
        let canonical_generated = source_log
            .read_all()
            .unwrap()
            .into_iter()
            .find(|event| event.event_type == "wiki_revision_generated")
            .unwrap();
        order_log.append(canonical_generated).unwrap();
        let before = order_log.read_all().unwrap().len();
        assert!(matches!(
            record_project_wiki_revision_rejected(
                &generated.publication,
                "conflict",
                &mut order_log,
                as_of
            ),
            Err(WikiRevisionRejectionError::Conflict)
        ));
        assert_eq!(order_log.read_all().unwrap().len(), before);
    }

    #[test]
    fn wiki_revision_rejection_requires_exact_generated_draft() {
        let (_dir, mut log, _host) = fixture();
        let candidate = source_candidate();
        append_candidate_event(&mut log, &candidate);
        let generated_at = "2026-12-18T10:03:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();
        let as_of = "2026-12-18T10:04:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();
        let generated = generate_project_wiki_revision(&candidate, &mut log, generated_at).unwrap();

        let mut variants: Vec<(&str, WikiPublication)> = Vec::new();
        let mut title = generated.publication.clone();
        title.page.title = "Mutated title".into();
        variants.push(("title", title));
        let mut claims = generated.publication.clone();
        claims.revision.structured_claims[0].summary = "Mutated claim summary".into();
        variants.push(("claims", claims));
        let mut pack = generated.publication.clone();
        pack.packs[0].query_ref = "mutated-query".into();
        let fingerprint = pack.packs[0].fingerprint().unwrap();
        let pack_id = pack.packs[0].evidence_pack_id.clone();
        pack.revision.evidence_digests.insert(pack_id, fingerprint);
        variants.push(("pack", pack));
        let mut timestamps = generated.publication.clone();
        timestamps.page.updated_at = "2026-12-18T10:05:00Z".into();
        timestamps.revision.created_at = "2026-12-18T10:05:00Z".into();
        variants.push(("timestamps", timestamps));
        let mut content_ref = generated.publication.clone();
        content_ref.revision.content_ref = "content-tampered".into();
        variants.push(("content_ref", content_ref));
        let mut generator = generated.publication.clone();
        generator.revision.generated_by = "tampered-generator".into();
        generator.revision.generator_prompt_version = "tampered-version".into();
        variants.push(("generator fields", generator));

        for (label, publication) in variants {
            assert!(
                publication
                    .page
                    .validate(&publication.revision, &publication.packs)
                    .is_ok(),
                "{label} must remain self-consistent"
            );
            assert!(
                matches!(
                    record_project_wiki_revision_rejected(
                        &publication,
                        "conflict",
                        &mut log,
                        as_of
                    ),
                    Err(WikiRevisionRejectionError::Invalid(_))
                ),
                "{label}"
            );
            assert!(log
                .read_all()
                .unwrap()
                .iter()
                .all(|event| event.event_type != "wiki_revision_rejected"));
        }
    }

    #[test]
    fn wiki_revision_rejection_requires_canonical_candidate_event() {
        let (_dir, mut source_log, _host) = fixture();
        let candidate = source_candidate();
        append_candidate_event(&mut source_log, &candidate);
        let generated_at = "2026-12-18T10:03:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();
        let as_of = "2026-12-18T10:04:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();
        let generated =
            generate_project_wiki_revision(&candidate, &mut source_log, generated_at).unwrap();
        let canonical_generated = source_log
            .read_all()
            .unwrap()
            .into_iter()
            .find(|event| event.event_type == "wiki_revision_generated")
            .unwrap();

        let mut duplicate_candidate = source_log
            .read_all()
            .unwrap()
            .into_iter()
            .find(|event| event.event_type == "wiki_page_candidate_created")
            .unwrap();
        duplicate_candidate.event_id = "duplicate-candidate-event".into();
        source_log.append(duplicate_candidate).unwrap();
        assert!(matches!(
            record_project_wiki_revision_rejected(
                &generated.publication,
                "conflict",
                &mut source_log,
                as_of
            ),
            Err(WikiRevisionRejectionError::Conflict)
        ));
        assert!(source_log
            .read_all()
            .unwrap()
            .iter()
            .all(|event| event.event_type != "wiki_revision_rejected"));

        let (_dir, mut tampered_log, _host) = fixture();
        let mut tampered_candidate = candidate.clone();
        tampered_candidate.proposed_title = "Tampered candidate".into();
        append_candidate_event(&mut tampered_log, &tampered_candidate);
        tampered_log.append(canonical_generated.clone()).unwrap();
        assert!(matches!(
            record_project_wiki_revision_rejected(
                &generated.publication,
                "conflict",
                &mut tampered_log,
                as_of
            ),
            Err(WikiRevisionRejectionError::Invalid(_))
        ));
        assert!(tampered_log
            .read_all()
            .unwrap()
            .iter()
            .all(|event| event.event_type != "wiki_revision_rejected"));

        let (_dir, mut early_log, _host) = fixture();
        let mut early_event = EventEnvelope::new(
            "wiki_candidate",
            format!("wiki:{}:created", candidate.candidate_id),
            "wiki_page_candidate_created",
            candidate.candidate_id.clone(),
            candidate.candidate_id.clone(),
            serde_json::to_value(&candidate).unwrap(),
        )
        .unwrap();
        early_event.project_id = Some(candidate.project_id.clone());
        early_event.occurred_at = "2026-12-18T10:01:00Z".into();
        early_event.recorded_at = "2026-12-18T10:01:00Z".into();
        early_log.append(early_event).unwrap();
        early_log.append(canonical_generated).unwrap();
        assert!(matches!(
            record_project_wiki_revision_rejected(
                &generated.publication,
                "conflict",
                &mut early_log,
                as_of
            ),
            Err(WikiRevisionRejectionError::Invalid(_))
        ));
        assert!(early_log
            .read_all()
            .unwrap()
            .iter()
            .all(|event| event.event_type != "wiki_revision_rejected"));
    }

    #[test]
    fn wiki_publication_with_consumed_approval_appends_store_and_audit() {
        let (dir, mut log, host) = fixture();
        let candidate = source_candidate();
        append_candidate_event(&mut log, &candidate);
        let generated_at = utc("2026-12-18T10:03:00Z");
        let as_of = utc("2026-12-18T10:04:00Z");
        let generated = generate_project_wiki_revision(&candidate, &mut log, generated_at).unwrap();
        let capability = project_wiki_publish_capability(&generated.publication).unwrap();
        let approval_path = consumed_approval(
            dir.path(),
            "approval-1",
            &capability,
            "2026-12-18T10:03:30Z",
        );
        let approval_before = fs::read(&approval_path).unwrap();
        let store = WikiPublicationStore::open(dir.path().join("store.jsonl")).unwrap();

        let sequence = publish_project_wiki_revision(
            &generated.publication,
            &approval_path,
            "approval-1",
            &store,
            &mut log,
            as_of,
        )
        .unwrap();
        assert_eq!(sequence, 3);
        let current = store.current_publications().unwrap();
        assert_eq!(current.len(), 1);
        let published = &current[0];
        assert_eq!(published.page.lifecycle_state, WikiLifecycle::Published);
        assert_eq!(
            published.revision.verification_status,
            WikiVerification::Passed
        );
        assert_eq!(published.revision.publish_decision, WikiDecision::Published);
        assert_eq!(published.page.updated_at, as_of.to_rfc3339());
        assert_eq!(
            published.revision.created_at,
            generated.publication.revision.created_at
        );
        assert_eq!(
            published.revision.structured_claims,
            generated.publication.revision.structured_claims
        );
        assert_eq!(
            published.revision.evidence_pack_ids,
            generated.publication.revision.evidence_pack_ids
        );
        assert_eq!(
            published
                .page
                .validate(&published.revision, &published.packs),
            Ok(())
        );

        let events = log.read_all().unwrap();
        assert_eq!(events.len(), 3);
        let published_event = &events[2];
        assert_eq!(published_event.event_type, "wiki_revision_published");
        assert_eq!(published_event.project_id.as_deref(), Some("project-a"));
        assert_eq!(published_event.aggregate_type, "wiki_page");
        assert_eq!(published_event.aggregate_id, published.page.wiki_page_id);
        let event_json = serde_json::to_string(published_event).unwrap();
        assert!(!event_json.contains("Candidate title"));
        assert!(!event_json.contains("Build passed"));
        assert!(!event_json.contains(candidate.evidence_pack.sources[0].excerpt_hash.as_str()));
        assert_eq!(
            events
                .iter()
                .filter(|event| event.event_type == "wiki_revision_published")
                .count(),
            1
        );
        assert!(events.iter().all(|event| {
            event.event_type != "wiki_revision_rejected"
                && event.event_type != "wiki_page_revalidated"
                && event.event_type != "wiki_page_staled"
                && !event.event_type.contains("approval")
        }));
        assert_eq!(fs::read(&approval_path).unwrap(), approval_before);
        let approvals =
            steerbox::approval_contract::ApprovalStore::inspect(&approval_path).unwrap();
        assert_eq!(approvals.len(), 1);
        assert_eq!(approvals[0].status, ApprovalStatus::Consumed);
        assert_eq!(approvals[0].scope, Some(ApprovalScope::Once));
        assert_eq!(host.publication_reads.get(), 0);
        assert_eq!(host.scope_reads.get(), 0);
        assert_eq!(
            project_wiki_publish_capability(&generated.publication).unwrap(),
            capability
        );
        let mut changed = generated.publication.clone();
        changed.page.title = "Changed title".into();
        assert_ne!(
            project_wiki_publish_capability(&changed).unwrap(),
            capability
        );

        let replay = publish_project_wiki_revision(
            &generated.publication,
            &approval_path,
            "approval-1",
            &store,
            &mut log,
            as_of,
        )
        .unwrap();
        assert_eq!(replay, sequence);
        assert_eq!(store.current_publications().unwrap().len(), 1);
        assert_eq!(log.read_all().unwrap().len(), 3);
        assert_eq!(fs::read(&approval_path).unwrap(), approval_before);
    }

    #[test]
    fn wiki_publication_replays_after_partial_store_or_audit_state() {
        let (_dir, mut log, _host) = fixture();
        let candidate = source_candidate();
        append_candidate_event(&mut log, &candidate);
        let generated_at = utc("2026-12-18T10:03:00Z");
        let as_of = utc("2026-12-18T10:04:00Z");
        let generated = generate_project_wiki_revision(&candidate, &mut log, generated_at).unwrap();
        let capability = project_wiki_publish_capability(&generated.publication).unwrap();
        let approval_path = consumed_approval(
            _dir.path(),
            "approval-store-only",
            &capability,
            "2026-12-18T10:03:30Z",
        );
        let store = WikiPublicationStore::open(_dir.path().join("store-only.jsonl")).unwrap();
        let published = published_snapshot(&generated.publication, as_of);
        store.append(&published).unwrap();
        let sequence = publish_project_wiki_revision(
            &generated.publication,
            &approval_path,
            "approval-store-only",
            &store,
            &mut log,
            as_of,
        )
        .unwrap();
        assert_eq!(sequence, 3);
        assert_eq!(store.current_publications().unwrap(), vec![published]);
        assert_eq!(log.read_all().unwrap().len(), 3);

        let (_dir, mut source_log, _host) = fixture();
        let source_candidate = source_candidate();
        append_candidate_event(&mut source_log, &source_candidate);
        let generated =
            generate_project_wiki_revision(&source_candidate, &mut source_log, generated_at)
                .unwrap();
        let capability = project_wiki_publish_capability(&generated.publication).unwrap();
        let source_approval = consumed_approval(
            _dir.path(),
            "approval-audit-only",
            &capability,
            "2026-12-18T10:03:30Z",
        );
        let source_store =
            WikiPublicationStore::open(_dir.path().join("source-store.jsonl")).unwrap();
        assert_eq!(
            publish_project_wiki_revision(
                &generated.publication,
                &source_approval,
                "approval-audit-only",
                &source_store,
                &mut source_log,
                as_of,
            )
            .unwrap(),
            3
        );
        let source_events = source_log.read_all().unwrap();
        let generated_event = source_events
            .iter()
            .find(|event| event.event_type == "wiki_revision_generated")
            .unwrap()
            .clone();
        let published_event = source_events
            .iter()
            .find(|event| event.event_type == "wiki_revision_published")
            .unwrap()
            .clone();

        let (_dir, mut log, _host) = fixture();
        append_candidate_event(&mut log, &source_candidate);
        log.append(generated_event).unwrap();
        log.append(published_event).unwrap();
        let capability = project_wiki_publish_capability(&generated.publication).unwrap();
        let approval_path = consumed_approval(
            _dir.path(),
            "approval-audit-only",
            &capability,
            "2026-12-18T10:03:30Z",
        );
        let store = WikiPublicationStore::open(_dir.path().join("audit-only-store.jsonl")).unwrap();
        let sequence = publish_project_wiki_revision(
            &generated.publication,
            &approval_path,
            "approval-audit-only",
            &store,
            &mut log,
            as_of,
        )
        .unwrap();
        assert_eq!(sequence, 3);
        assert_eq!(store.current_publications().unwrap().len(), 1);
        assert_eq!(log.read_all().unwrap().len(), 3);
    }

    #[test]
    fn wiki_publication_rejects_invalid_approvals() {
        let (dir, mut log, _host) = fixture();
        let candidate = source_candidate();
        append_candidate_event(&mut log, &candidate);
        let generated_at = utc("2026-12-18T10:03:00Z");
        let as_of = utc("2026-12-18T10:04:00Z");
        let generated = generate_project_wiki_revision(&candidate, &mut log, generated_at).unwrap();
        let capability = project_wiki_publish_capability(&generated.publication).unwrap();
        let store = WikiPublicationStore::open(dir.path().join("store.jsonl")).unwrap();

        let missing = dir.path().join("missing-approval.jsonl");
        assert!(matches!(
            publish_project_wiki_revision(
                &generated.publication,
                &missing,
                "approval-1",
                &store,
                &mut log,
                as_of
            ),
            Err(WikiPublishError::Invalid(_))
        ));

        let wrong_project = dir.path().join("wrong-project.jsonl");
        write_approval_ledger(
            &wrong_project,
            "approval-project",
            "project-b",
            PROJECT_WIKI_PUBLICATION_TOOL,
            &capability,
            "2026-12-18T10:02:00Z",
            Some("2026-12-18T10:03:30Z"),
            "2026-12-18T10:05:00Z",
            ApprovalStatus::Consumed,
            Some(ApprovalScope::Once),
        );
        assert!(matches!(
            publish_project_wiki_revision(
                &generated.publication,
                &wrong_project,
                "approval-project",
                &store,
                &mut log,
                as_of
            ),
            Err(WikiPublishError::Invalid(_))
        ));

        let wrong_tool = dir.path().join("wrong-tool.jsonl");
        write_approval_ledger(
            &wrong_tool,
            "approval-tool",
            "project-a",
            "other_tool",
            &capability,
            "2026-12-18T10:02:00Z",
            Some("2026-12-18T10:03:30Z"),
            "2026-12-18T10:05:00Z",
            ApprovalStatus::Consumed,
            Some(ApprovalScope::Once),
        );
        assert!(matches!(
            publish_project_wiki_revision(
                &generated.publication,
                &wrong_tool,
                "approval-tool",
                &store,
                &mut log,
                as_of
            ),
            Err(WikiPublishError::Invalid(_))
        ));

        let wrong_capability = dir.path().join("wrong-capability.jsonl");
        write_approval_ledger(
            &wrong_capability,
            "approval-capability",
            "project-a",
            PROJECT_WIKI_PUBLICATION_TOOL,
            "wrong-capability",
            "2026-12-18T10:02:00Z",
            Some("2026-12-18T10:03:30Z"),
            "2026-12-18T10:05:00Z",
            ApprovalStatus::Consumed,
            Some(ApprovalScope::Once),
        );
        assert!(matches!(
            publish_project_wiki_revision(
                &generated.publication,
                &wrong_capability,
                "approval-capability",
                &store,
                &mut log,
                as_of
            ),
            Err(WikiPublishError::Invalid(_))
        ));

        let approved_not_consumed = dir.path().join("approved.jsonl");
        write_approval_ledger(
            &approved_not_consumed,
            "approval-status",
            "project-a",
            PROJECT_WIKI_PUBLICATION_TOOL,
            &capability,
            "2026-12-18T10:02:00Z",
            Some("2026-12-18T10:03:30Z"),
            "2026-12-18T10:05:00Z",
            ApprovalStatus::Approved,
            Some(ApprovalScope::Once),
        );
        assert!(matches!(
            publish_project_wiki_revision(
                &generated.publication,
                &approved_not_consumed,
                "approval-status",
                &store,
                &mut log,
                as_of
            ),
            Err(WikiPublishError::Invalid(_))
        ));

        let wrong_scope = dir.path().join("wrong-scope.jsonl");
        write_approval_ledger(
            &wrong_scope,
            "approval-scope",
            "project-a",
            PROJECT_WIKI_PUBLICATION_TOOL,
            &capability,
            "2026-12-18T10:02:00Z",
            Some("2026-12-18T10:03:30Z"),
            "2026-12-18T10:05:00Z",
            ApprovalStatus::Consumed,
            Some(ApprovalScope::Task),
        );
        assert!(matches!(
            publish_project_wiki_revision(
                &generated.publication,
                &wrong_scope,
                "approval-scope",
                &store,
                &mut log,
                as_of
            ),
            Err(WikiPublishError::Invalid(_))
        ));

        let expired = dir.path().join("expired.jsonl");
        write_approval_ledger(
            &expired,
            "approval-expired",
            "project-a",
            PROJECT_WIKI_PUBLICATION_TOOL,
            &capability,
            "2026-12-18T10:02:00Z",
            Some("2026-12-18T10:03:30Z"),
            "2026-12-18T10:04:00Z",
            ApprovalStatus::Consumed,
            Some(ApprovalScope::Once),
        );
        assert!(matches!(
            publish_project_wiki_revision(
                &generated.publication,
                &expired,
                "approval-expired",
                &store,
                &mut log,
                as_of
            ),
            Err(WikiPublishError::Invalid(_))
        ));

        let future_resolved = dir.path().join("future-resolved.jsonl");
        write_approval_ledger(
            &future_resolved,
            "approval-future",
            "project-a",
            PROJECT_WIKI_PUBLICATION_TOOL,
            &capability,
            "2026-12-18T10:02:00Z",
            Some("2026-12-18T10:04:30Z"),
            "2026-12-18T10:05:00Z",
            ApprovalStatus::Consumed,
            Some(ApprovalScope::Once),
        );
        assert!(matches!(
            publish_project_wiki_revision(
                &generated.publication,
                &future_resolved,
                "approval-future",
                &store,
                &mut log,
                as_of
            ),
            Err(WikiPublishError::Invalid(_))
        ));

        assert!(store.current_publications().unwrap().is_empty());
        assert_eq!(log.read_all().unwrap().len(), 2);
        assert!(log
            .read_all()
            .unwrap()
            .iter()
            .all(|event| event.event_type != "wiki_revision_published"));
    }

    #[test]
    fn wiki_publication_rejects_tampered_draft_candidate_and_early_time() {
        let (dir, mut log, _host) = fixture();
        let candidate = source_candidate();
        append_candidate_event(&mut log, &candidate);
        let generated_at = utc("2026-12-18T10:03:00Z");
        let as_of = utc("2026-12-18T10:04:00Z");
        let generated = generate_project_wiki_revision(&candidate, &mut log, generated_at).unwrap();
        let store = WikiPublicationStore::open(dir.path().join("store.jsonl")).unwrap();

        let mut tampered = generated.publication.clone();
        tampered.page.title = "Tampered publication".into();
        let tampered_capability = project_wiki_publish_capability(&tampered).unwrap();
        let tampered_approval = consumed_approval(
            dir.path(),
            "approval-tampered",
            &tampered_capability,
            "2026-12-18T10:03:30Z",
        );
        assert!(matches!(
            publish_project_wiki_revision(
                &tampered,
                &tampered_approval,
                "approval-tampered",
                &store,
                &mut log,
                as_of
            ),
            Err(WikiPublishError::Invalid(_))
        ));

        let canonical_generated = log
            .read_all()
            .unwrap()
            .into_iter()
            .find(|event| event.event_type == "wiki_revision_generated")
            .unwrap();
        let (_dir, mut tampered_candidate_log, _host) = fixture();
        let mut tampered_candidate = candidate.clone();
        tampered_candidate.proposed_title = "Tampered candidate".into();
        append_candidate_event(&mut tampered_candidate_log, &tampered_candidate);
        tampered_candidate_log.append(canonical_generated).unwrap();
        let capability = project_wiki_publish_capability(&generated.publication).unwrap();
        let approval_path = consumed_approval(
            dir.path(),
            "approval-candidate",
            &capability,
            "2026-12-18T10:03:30Z",
        );
        assert!(matches!(
            publish_project_wiki_revision(
                &generated.publication,
                &approval_path,
                "approval-candidate",
                &store,
                &mut tampered_candidate_log,
                as_of
            ),
            Err(WikiPublishError::Invalid(_))
        ));

        let early_approval = dir.path().join("early-approval.jsonl");
        write_approval_ledger(
            &early_approval,
            "approval-early",
            "project-a",
            PROJECT_WIKI_PUBLICATION_TOOL,
            &capability,
            "2026-12-18T10:01:00Z",
            Some("2026-12-18T10:01:30Z"),
            "2026-12-18T10:05:00Z",
            ApprovalStatus::Consumed,
            Some(ApprovalScope::Once),
        );
        assert!(matches!(
            publish_project_wiki_revision(
                &generated.publication,
                &early_approval,
                "approval-early",
                &store,
                &mut log,
                utc("2026-12-18T10:02:00Z")
            ),
            Err(WikiPublishError::Invalid(_))
        ));
        assert!(store.current_publications().unwrap().is_empty());
        assert_eq!(log.read_all().unwrap().len(), 2);
        assert_eq!(tampered_candidate_log.read_all().unwrap().len(), 2);
    }

    #[test]
    fn wiki_publication_rejects_store_and_audit_conflicts() {
        let (dir, mut log, _host) = fixture();
        let candidate = source_candidate();
        append_candidate_event(&mut log, &candidate);
        let generated_at = utc("2026-12-18T10:03:00Z");
        let as_of = utc("2026-12-18T10:04:00Z");
        let generated = generate_project_wiki_revision(&candidate, &mut log, generated_at).unwrap();
        let capability = project_wiki_publish_capability(&generated.publication).unwrap();
        let store = WikiPublicationStore::open(dir.path().join("store.jsonl")).unwrap();
        let approval_path = consumed_approval(
            dir.path(),
            "approval-conflict",
            &capability,
            "2026-12-18T10:03:30Z",
        );

        let mut conflicting_snapshot = published_snapshot(&generated.publication, as_of);
        conflicting_snapshot.page.title = "Conflicting store title".into();
        conflicting_snapshot
            .page
            .validate(&conflicting_snapshot.revision, &conflicting_snapshot.packs)
            .unwrap();
        store.append(&conflicting_snapshot).unwrap();
        assert!(matches!(
            publish_project_wiki_revision(
                &generated.publication,
                &approval_path,
                "approval-conflict",
                &store,
                &mut log,
                as_of
            ),
            Err(WikiPublishError::Invalid(_))
        ));
        assert_eq!(
            store.current_publications().unwrap(),
            vec![conflicting_snapshot]
        );
        assert_eq!(log.read_all().unwrap().len(), 2);

        let (_dir, mut source_log, _host) = fixture();
        let candidate = source_candidate();
        append_candidate_event(&mut source_log, &candidate);
        let generated =
            generate_project_wiki_revision(&candidate, &mut source_log, generated_at).unwrap();
        let capability = project_wiki_publish_capability(&generated.publication).unwrap();
        let approval_path = consumed_approval(
            _dir.path(),
            "approval-audit-conflict",
            &capability,
            "2026-12-18T10:03:30Z",
        );
        let store =
            WikiPublicationStore::open(_dir.path().join("audit-conflict-store.jsonl")).unwrap();
        assert_eq!(
            publish_project_wiki_revision(
                &generated.publication,
                &approval_path,
                "approval-audit-conflict",
                &store,
                &mut source_log,
                as_of,
            )
            .unwrap(),
            3
        );
        let mut conflicting_event = source_log
            .read_all()
            .unwrap()
            .into_iter()
            .find(|event| event.event_type == "wiki_revision_published")
            .unwrap();
        conflicting_event.event_id = "conflicting-published-event".into();
        conflicting_event.payload["object_version"] = serde_json::json!(99);
        source_log.append(conflicting_event).unwrap();
        let before = source_log.read_all().unwrap().len();
        let stored_before = store.current_publications().unwrap();
        assert!(matches!(
            publish_project_wiki_revision(
                &generated.publication,
                &approval_path,
                "approval-audit-conflict",
                &store,
                &mut source_log,
                as_of,
            ),
            Err(WikiPublishError::Conflict)
        ));
        assert_eq!(source_log.read_all().unwrap().len(), before);
        assert_eq!(store.current_publications().unwrap(), stored_before);
    }

    #[test]
    fn wiki_publication_preflights_audit_and_sealed_log_before_store() {
        let (dir, mut source_log, _host) = fixture();
        let candidate = source_candidate();
        append_candidate_event(&mut source_log, &candidate);
        let generated_at = utc("2026-12-18T10:03:00Z");
        let as_of = utc("2026-12-18T10:04:00Z");
        let generated =
            generate_project_wiki_revision(&candidate, &mut source_log, generated_at).unwrap();
        let capability = project_wiki_publish_capability(&generated.publication).unwrap();
        let source_approval = consumed_approval(
            dir.path(),
            "approval-preflight-source",
            &capability,
            "2026-12-18T10:03:30Z",
        );
        let source_store =
            WikiPublicationStore::open(dir.path().join("preflight-source-store.jsonl")).unwrap();
        publish_project_wiki_revision(
            &generated.publication,
            &source_approval,
            "approval-preflight-source",
            &source_store,
            &mut source_log,
            as_of,
        )
        .unwrap();
        let source_events = source_log.read_all().unwrap();
        let generated_event = source_events
            .iter()
            .find(|event| event.event_type == "wiki_revision_generated")
            .unwrap()
            .clone();
        let published_event = source_events
            .iter()
            .find(|event| event.event_type == "wiki_revision_published")
            .unwrap()
            .clone();

        let (_dir, mut log, _host) = fixture();
        append_candidate_event(&mut log, &candidate);
        log.append(generated_event.clone()).unwrap();
        let mut conflicting = published_event.clone();
        conflicting.payload["object_version"] = serde_json::json!(99);
        log.append(conflicting).unwrap();
        let approval_path = consumed_approval(
            _dir.path(),
            "approval-preflight-conflict",
            &capability,
            "2026-12-18T10:03:30Z",
        );
        let store_path = _dir.path().join("preflight-conflict-store.jsonl");
        fs::write(&store_path, b"").unwrap();
        fs::set_permissions(&store_path, fs::Permissions::from_mode(0o600)).unwrap();
        let store = WikiPublicationStore::open(&store_path).unwrap();
        let before = log.read_all().unwrap().len();
        assert!(matches!(
            publish_project_wiki_revision(
                &generated.publication,
                &approval_path,
                "approval-preflight-conflict",
                &store,
                &mut log,
                as_of,
            ),
            Err(WikiPublishError::Conflict)
        ));
        assert_eq!(fs::read(&store_path).unwrap(), b"");
        assert_eq!(log.read_all().unwrap().len(), before);

        let (_dir, mut log, _host) = fixture();
        append_candidate_event(&mut log, &candidate);
        log.append(generated_event).unwrap();
        let approval_path = consumed_approval(
            _dir.path(),
            "approval-preflight-unsealed",
            &capability,
            "2026-12-18T10:03:30Z",
        );
        let store_path = _dir.path().join("preflight-unsealed-store.jsonl");
        fs::write(&store_path, b"").unwrap();
        fs::set_permissions(&store_path, fs::Permissions::from_mode(0o600)).unwrap();
        let store = WikiPublicationStore::open(&store_path).unwrap();
        let log_path = log.path().to_path_buf();
        let bytes = fs::read(&log_path).unwrap();
        fs::write(&log_path, &bytes[..bytes.len() - 1]).unwrap();
        assert!(publish_project_wiki_revision(
            &generated.publication,
            &approval_path,
            "approval-preflight-unsealed",
            &store,
            &mut log,
            as_of,
        )
        .is_err());
        assert_eq!(fs::read(&store_path).unwrap(), b"");
    }

    #[test]
    fn wiki_publication_rejects_changed_as_of_on_store_only_retry() {
        let (dir, mut log, _host) = fixture();
        let candidate = source_candidate();
        append_candidate_event(&mut log, &candidate);
        let generated_at = utc("2026-12-18T10:03:00Z");
        let original_as_of = utc("2026-12-18T10:04:00Z");
        let generated = generate_project_wiki_revision(&candidate, &mut log, generated_at).unwrap();
        let capability = project_wiki_publish_capability(&generated.publication).unwrap();
        let approval_path = dir.path().join("approval-store-only-as-of.jsonl");
        write_approval_ledger(
            &approval_path,
            "approval-store-only-as-of",
            "project-a",
            PROJECT_WIKI_PUBLICATION_TOOL,
            &capability,
            "2026-12-18T10:01:00Z",
            Some("2026-12-18T10:01:30Z"),
            "2026-12-18T10:10:00Z",
            ApprovalStatus::Consumed,
            Some(ApprovalScope::Once),
        );
        let store_path = dir.path().join("store-only-as-of.jsonl");
        let store = WikiPublicationStore::open(&store_path).unwrap();
        let published = published_snapshot(&generated.publication, original_as_of);
        store.append(&published).unwrap();
        let store_before = fs::read(&store_path).unwrap();
        for changed in [utc("2026-12-18T10:05:00Z"), utc("2026-12-18T10:03:00Z")] {
            assert!(publish_project_wiki_revision(
                &generated.publication,
                &approval_path,
                "approval-store-only-as-of",
                &store,
                &mut log,
                changed,
            )
            .is_err());
            assert_eq!(fs::read(&store_path).unwrap(), store_before);
            assert_eq!(
                store.current_publications().unwrap(),
                vec![published.clone()]
            );
            assert_eq!(log.read_all().unwrap().len(), 2);
        }
    }

    #[test]
    fn wiki_publication_rejects_changed_as_of_on_audit_only_retry() {
        let (dir, mut log, _host) = fixture();
        let candidate = source_candidate();
        append_candidate_event(&mut log, &candidate);
        let generated_at = utc("2026-12-18T10:03:00Z");
        let original_as_of = utc("2026-12-18T10:04:00Z");
        let generated = generate_project_wiki_revision(&candidate, &mut log, generated_at).unwrap();
        let capability = project_wiki_publish_capability(&generated.publication).unwrap();
        let source_approval = consumed_approval(
            dir.path(),
            "approval-audit-only-as-of",
            &capability,
            "2026-12-18T10:03:30Z",
        );
        let source_store =
            WikiPublicationStore::open(dir.path().join("audit-only-as-of-source.jsonl")).unwrap();
        publish_project_wiki_revision(
            &generated.publication,
            &source_approval,
            "approval-audit-only-as-of",
            &source_store,
            &mut log,
            original_as_of,
        )
        .unwrap();
        let audit_event = log
            .read_all()
            .unwrap()
            .into_iter()
            .find(|event| event.event_type == "wiki_revision_published")
            .unwrap();
        let generated_event = log
            .read_all()
            .unwrap()
            .into_iter()
            .find(|event| event.event_type == "wiki_revision_generated")
            .unwrap();

        let (_dir, mut replay_log, _host) = fixture();
        append_candidate_event(&mut replay_log, &candidate);
        replay_log.append(generated_event).unwrap();
        replay_log.append(audit_event).unwrap();
        let approval_path = _dir.path().join("approval-audit-only-changed.jsonl");
        write_approval_ledger(
            &approval_path,
            "approval-audit-only-changed",
            "project-a",
            PROJECT_WIKI_PUBLICATION_TOOL,
            &capability,
            "2026-12-18T10:01:00Z",
            Some("2026-12-18T10:01:30Z"),
            "2026-12-18T10:10:00Z",
            ApprovalStatus::Consumed,
            Some(ApprovalScope::Once),
        );
        let store_path = _dir.path().join("audit-only-changed-store.jsonl");
        fs::write(&store_path, b"").unwrap();
        fs::set_permissions(&store_path, fs::Permissions::from_mode(0o600)).unwrap();
        let store = WikiPublicationStore::open(&store_path).unwrap();
        for changed in [utc("2026-12-18T10:05:00Z"), utc("2026-12-18T10:03:00Z")] {
            assert!(publish_project_wiki_revision(
                &generated.publication,
                &approval_path,
                "approval-audit-only-changed",
                &store,
                &mut replay_log,
                changed,
            )
            .is_err());
            assert_eq!(fs::read(&store_path).unwrap(), b"");
            assert_eq!(replay_log.read_all().unwrap().len(), 3);
        }
    }

    #[test]
    fn wiki_publication_rejects_published_event_before_generated_event() {
        let (dir, mut source_log, _host) = fixture();
        let candidate = source_candidate();
        append_candidate_event(&mut source_log, &candidate);
        let generated_at = utc("2026-12-18T10:03:00Z");
        let as_of = utc("2026-12-18T10:04:00Z");
        let generated =
            generate_project_wiki_revision(&candidate, &mut source_log, generated_at).unwrap();
        let capability = project_wiki_publish_capability(&generated.publication).unwrap();
        let source_approval = consumed_approval(
            dir.path(),
            "approval-before-generated",
            &capability,
            "2026-12-18T10:03:30Z",
        );
        let source_store =
            WikiPublicationStore::open(dir.path().join("before-generated-source.jsonl")).unwrap();
        publish_project_wiki_revision(
            &generated.publication,
            &source_approval,
            "approval-before-generated",
            &source_store,
            &mut source_log,
            as_of,
        )
        .unwrap();
        let source_events = source_log.read_all().unwrap();
        let generated_event = source_events
            .iter()
            .find(|event| event.event_type == "wiki_revision_generated")
            .unwrap()
            .clone();
        let published_event = source_events
            .iter()
            .find(|event| event.event_type == "wiki_revision_published")
            .unwrap()
            .clone();

        let (_dir, mut log, _host) = fixture();
        append_candidate_event(&mut log, &candidate);
        log.append(published_event).unwrap();
        log.append(generated_event).unwrap();
        let approval_path = consumed_approval(
            _dir.path(),
            "approval-order",
            &capability,
            "2026-12-18T10:03:30Z",
        );
        let store_path = _dir.path().join("order-store.jsonl");
        fs::write(&store_path, b"").unwrap();
        fs::set_permissions(&store_path, fs::Permissions::from_mode(0o600)).unwrap();
        let store = WikiPublicationStore::open(&store_path).unwrap();
        let before = log.read_all().unwrap().len();
        assert!(matches!(
            publish_project_wiki_revision(
                &generated.publication,
                &approval_path,
                "approval-order",
                &store,
                &mut log,
                as_of,
            ),
            Err(WikiPublishError::Conflict)
        ));
        assert_eq!(fs::read(&store_path).unwrap(), b"");
        assert_eq!(log.read_all().unwrap().len(), before);
    }
}
