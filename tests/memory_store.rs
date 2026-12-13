use std::fs;

use chrono::{Duration, Utc};
use steerbox::approval_contract::{
    ApprovalDecision, ApprovalRequest, ApprovalScope, ApprovalStatus, ApprovalStore,
};
use steerbox::domain::{EventEnvelope, GoalContract};
use steerbox::event_log::EventLog;
use steerbox::memory::{
    MemoryCandidate, MemoryCandidateState, MemoryConfidence, MemoryProvenance, MemoryQuery,
    MemoryScope,
};
use steerbox::memory_store::{
    MemoryPromotionError, MemoryStore, MemoryStoreError, ProjectMemoryPromotion,
    PROJECT_MEMORY_PROMOTION_TOOL,
};
use steerbox::policy_gate::PolicyRequest;
use steerbox::tool_registry::ToolRegistry;

fn test_directory() -> tempfile::TempDir {
    tempfile::tempdir().expect("memory store test directory creates")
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
        let dir = test_directory();
        let store = MemoryStore::open(dir.path().join("memory.jsonl"));
        let mut log = EventLog::open(dir.path().join("events.jsonl")).unwrap();
        let approvals = ApprovalStore::open(dir.path().join("approvals.jsonl"));
        let item = candidate("one", "private fixture claim");
        store.append(&item).unwrap();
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
