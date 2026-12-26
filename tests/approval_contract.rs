use chrono::{Duration, Utc};
use steerbox::approval_contract::{
    ApprovalDecision, ApprovalRecord, ApprovalRequest, ApprovalScope, ApprovalStatus, ApprovalStore,
};

fn request(request_id: &str) -> ApprovalRequest {
    let now = Utc::now();
    ApprovalRequest::at(
        request_id,
        "project-1",
        "session-1",
        "task-1",
        "read_file",
        "workspace-source",
        "D1",
        "read project source",
        now,
        now + Duration::minutes(15),
    )
    .expect("request is valid")
}

#[test]
fn submit_is_metadata_only_and_idempotent() {
    let dir = tempfile::tempdir().expect("tempdir creates");
    let store = ApprovalStore::open(dir.path().join("approvals.jsonl"));
    let first = store
        .submit(request("approval-1"))
        .expect("submit succeeds");
    let second = store
        .submit(request("approval-1"))
        .expect("retry is idempotent");

    assert_eq!(first, second);
    assert_eq!(first.status, ApprovalStatus::Pending);
    assert_eq!(store.read_all().expect("read succeeds").len(), 1);
}

#[test]
fn conflicting_request_id_fails_closed() {
    let dir = tempfile::tempdir().expect("tempdir creates");
    let store = ApprovalStore::open(dir.path().join("approvals.jsonl"));
    store.submit(request("approval-1")).expect("first submit");
    let mut conflict = request("approval-1");
    conflict.tool_id = "write_file".into();

    let error = store
        .submit(conflict)
        .expect_err("different intent is rejected");
    assert!(error.to_string().contains("conflict"));
}

#[test]
fn approval_is_idempotent_and_once_scope_is_consumed() {
    let dir = tempfile::tempdir().expect("tempdir creates");
    let store = ApprovalStore::open(dir.path().join("approvals.jsonl"));
    store.submit(request("approval-1")).expect("submit");

    let approved = store
        .resolve("approval-1", ApprovalDecision::Approve(ApprovalScope::Once))
        .expect("approve");
    let retried = store
        .resolve("approval-1", ApprovalDecision::Approve(ApprovalScope::Once))
        .expect("same approve is idempotent");
    assert_eq!(approved, retried);
    assert_eq!(approved.status, ApprovalStatus::Approved);

    assert!(store
        .consume(&request("approval-1"))
        .expect("consume succeeds"));
    assert!(!store
        .consume(&request("approval-1"))
        .expect("second consume succeeds"));
}

#[test]
fn task_scope_matches_only_same_task_and_metadata() {
    let dir = tempfile::tempdir().expect("tempdir creates");
    let store = ApprovalStore::open(dir.path().join("approvals.jsonl"));
    store.submit(request("approval-1")).expect("submit");
    store
        .resolve("approval-1", ApprovalDecision::Approve(ApprovalScope::Task))
        .expect("approve");

    assert!(store
        .consume(&request("different-request"))
        .expect("same task allowed"));

    let mut different_task = request("different-task-request");
    different_task.task_run_id = "task-2".into();
    assert!(!store
        .consume(&different_task)
        .expect("different task is denied without an approval"));
}

#[test]
fn expired_approval_does_not_authorize() {
    let dir = tempfile::tempdir().expect("tempdir creates");
    let store = ApprovalStore::open(dir.path().join("approvals.jsonl"));
    let now = Utc::now();
    let expired = ApprovalRequest::at(
        "approval-expired",
        "project-1",
        "session-1",
        "task-1",
        "read_file",
        "workspace-source",
        "D1",
        "read project source",
        now - Duration::minutes(20),
        now - Duration::minutes(5),
    )
    .expect("request is valid");
    store.submit(expired).expect("submit");
    let error = store
        .resolve(
            "approval-expired",
            ApprovalDecision::Approve(ApprovalScope::Task),
        )
        .expect_err("expired request cannot be approved");
    assert!(error.to_string().contains("terminal"));

    assert!(!store
        .consume(&request("approval-expired"))
        .expect("expired request fails closed"));
    assert_eq!(
        store
            .latest("approval-expired")
            .expect("latest exists")
            .status,
        ApprovalStatus::Expired
    );
}

#[test]
fn approval_summary_is_redacted_before_persistence() {
    let dir = tempfile::tempdir().expect("tempdir creates");
    let store = ApprovalStore::open(dir.path().join("approvals.jsonl"));
    let now = Utc::now();
    let request = ApprovalRequest::at(
        "approval-summary",
        "project-1",
        "session-1",
        "task-1",
        "read_file",
        "workspace-source",
        "D1",
        "inspect password=do-not-leak",
        now,
        now + Duration::minutes(15),
    )
    .expect("request is valid");
    store.submit(request).expect("submit");
    let content = std::fs::read_to_string(dir.path().join("approvals.jsonl"))
        .expect("approval snapshot is readable");
    assert!(!content.contains("do-not-leak"));
    assert!(content.contains("[REDACTED:PASSWORD]"));
}

#[test]
fn reject_is_terminal_and_cannot_be_overridden() {
    let dir = tempfile::tempdir().expect("tempdir creates");
    let store = ApprovalStore::open(dir.path().join("approvals.jsonl"));
    store.submit(request("approval-1")).expect("submit");
    store
        .resolve("approval-1", ApprovalDecision::Reject)
        .expect("reject");

    let error = store
        .resolve("approval-1", ApprovalDecision::Approve(ApprovalScope::Task))
        .expect_err("reject cannot be overridden");
    assert!(error.to_string().contains("terminal"));
    assert!(!store
        .consume(&request("approval-1"))
        .expect("reject denies"));
}

#[test]
fn once_approval_does_not_cross_session_or_task() {
    let dir = tempfile::tempdir().unwrap();
    let store = ApprovalStore::open(dir.path().join("approvals.jsonl"));
    store.submit(request("once")).unwrap();
    store
        .resolve("once", ApprovalDecision::Approve(ApprovalScope::Once))
        .unwrap();
    let mut different_session = request("once");
    different_session.session_id = "other-session".into();
    assert!(!store.consume(&different_session).unwrap());
    let mut different_task = request("once");
    different_task.task_run_id = "other-task".into();
    assert!(!store.consume(&different_task).unwrap());
    assert!(store.consume(&request("once")).unwrap());
}

#[test]
fn independent_stores_cannot_consume_the_same_once_grant_twice() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("approvals.jsonl");
    let first = ApprovalStore::open(&path);
    first.submit(request("once")).unwrap();
    first
        .resolve("once", ApprovalDecision::Approve(ApprovalScope::Once))
        .unwrap();
    let second = ApprovalStore::open(&path);
    assert!(first.consume(&request("once")).unwrap());
    assert!(!second.consume(&request("once")).unwrap());
    let reopened = ApprovalStore::open(&path);
    assert_eq!(
        reopened.latest("once").unwrap().status,
        ApprovalStatus::Consumed
    );
}

#[test]
fn once_approval_expires_before_consumption() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("approvals.jsonl");
    let now = Utc::now();
    let mut short = request("short");
    short.created_at = now - Duration::minutes(20);
    short.expires_at = now - Duration::minutes(5);
    write_replay_snapshots(
        &path,
        &[
            replay_snapshot(&short, ApprovalStatus::Pending),
            replay_snapshot(&short, ApprovalStatus::Approved),
        ],
    );
    let store = ApprovalStore::open(&path);
    assert_eq!(
        store.latest("short").unwrap().status,
        ApprovalStatus::Approved
    );
    assert!(!store.consume(&short).unwrap());
    assert_eq!(
        store.latest("short").unwrap().status,
        ApprovalStatus::Expired
    );
}

fn replay_snapshot(request: &ApprovalRequest, status: ApprovalStatus) -> ApprovalRecord {
    ApprovalRecord {
        request: request.clone(),
        status,
        scope: match status {
            ApprovalStatus::Approved | ApprovalStatus::Consumed => Some(ApprovalScope::Once),
            _ => None,
        },
        resolved_at: match status {
            ApprovalStatus::Approved | ApprovalStatus::Consumed | ApprovalStatus::Rejected => {
                Some(request.created_at + Duration::seconds(1))
            }
            _ => None,
        },
    }
}

fn write_replay_snapshots(path: &std::path::Path, records: &[ApprovalRecord]) {
    let mut encoded = String::new();
    for record in records {
        encoded.push_str(&serde_json::to_string(record).unwrap());
        encoded.push('\n');
    }
    std::fs::write(path, encoded).unwrap();
}

fn replay_grant(req: &ApprovalRequest, scope: ApprovalScope) -> [ApprovalRecord; 2] {
    let mut approved = replay_snapshot(req, ApprovalStatus::Approved);
    approved.scope = Some(scope);
    [replay_snapshot(req, ApprovalStatus::Pending), approved]
}

fn fixed_build_request() -> ApprovalRequest {
    let mut build = request("fixed-build");
    build.created_at -= Duration::minutes(1);
    build.tool_id = "build_empty_sum_v1".into();
    build.capability = format!("empty-sum-build-v1:{}", "a".repeat(64));
    build.data_class = "metadata_only".into();
    build.summary = "build the fixed empty-sum fixture once".into();
    build
}

#[test]
fn generic_submit_cannot_register_a_fixed_build() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("approvals.jsonl");
    let store = ApprovalStore::open(&path);
    store
        .submit(fixed_build_request())
        .expect_err("reserved tool");
    assert!(ApprovalStore::inspect(&path).unwrap().is_empty());
}

#[test]
fn generic_resolve_cannot_decide_a_pending_fixed_build() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("approvals.jsonl");
    let build = fixed_build_request();
    let pending = replay_snapshot(&build, ApprovalStatus::Pending);
    write_replay_snapshots(&path, std::slice::from_ref(&pending));
    let before = std::fs::read(&path).unwrap();
    let store = ApprovalStore::open(&path);
    assert_eq!(store.read_all().unwrap(), [pending]);
    for decision in [
        ApprovalDecision::Approve(ApprovalScope::Once),
        ApprovalDecision::Approve(ApprovalScope::Task),
        ApprovalDecision::Approve(ApprovalScope::Session),
        ApprovalDecision::Reject,
    ] {
        store
            .resolve(&build.request_id, decision)
            .expect_err("reserved tool");
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
}

#[test]
fn generic_consume_cannot_use_exact_or_reusable_fixed_build_grants() {
    use steerbox::approval_contract::ApprovalError;

    for scope in [
        ApprovalScope::Once,
        ApprovalScope::Task,
        ApprovalScope::Session,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("approvals.jsonl");
        let mut build = fixed_build_request();
        let history = replay_grant(&build, scope);
        write_replay_snapshots(&path, &history);
        let before = std::fs::read(&path).unwrap();
        let store = ApprovalStore::open(&path);
        assert_eq!(store.read_all().unwrap(), [history[1].clone()]);
        for id in ["fixed-build", "other-build"] {
            build.request_id = id.into();
            assert!(matches!(
                store.consume(&build),
                Ok(false) | Err(ApprovalError::Conflict | ApprovalError::InvalidRequest(_))
            ));
            assert_eq!(std::fs::read(&path).unwrap(), before);
        }
    }
}

fn fixed_disclosure_request() -> ApprovalRequest {
    let mut disclosure = request("disclose-fixture:model:approval");
    disclosure.created_at -= Duration::minutes(1);
    disclosure.expires_at = disclosure.created_at + Duration::minutes(15);
    disclosure.session_id = "disclose-fixture".into();
    disclosure.task_run_id = "disclose-fixture".into();
    disclosure.tool_id = "disclose_empty_sum_repair_v1".into();
    disclosure.capability = format!("empty-sum-repair-disclosure-v1:sha256:{}", "b".repeat(64));
    disclosure.data_class = "source_disclosure".into();
    disclosure.summary = "Disclose the fixed source and diagnostic once".into();
    disclosure
}

fn fixed_publication_request() -> ApprovalRequest {
    let session = format!("publish-p13-{}", "a".repeat(64));
    let mut publication = request(&format!("{session}:source:approval"));
    publication.created_at -= Duration::minutes(1);
    publication.expires_at = publication.created_at + Duration::minutes(15);
    publication.session_id = session.clone();
    publication.task_run_id = session;
    publication.tool_id = "publish_empty_sum_repair_v1".into();
    publication.capability = format!("empty-sum-repair-publication-v1:sha256:{}", "b".repeat(64));
    publication.data_class = "metadata_only".into();
    publication.summary = "Publish the reviewed repair once".into();
    publication
}

#[test]
fn generic_submit_and_resolve_cannot_register_or_decide_fixed_disclosure() {
    assert_generic_decisions_refused(fixed_disclosure_request());
}

#[test]
fn generic_submit_and_resolve_cannot_register_or_decide_fixed_publication() {
    assert_generic_decisions_refused(fixed_publication_request());
}

fn assert_generic_decisions_refused(fixed: ApprovalRequest) {
    use steerbox::approval_contract::ApprovalError;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("approvals.jsonl");
    let store = ApprovalStore::open(&path);
    let before = std::fs::read(&path).unwrap();
    assert!(matches!(
        store.submit(fixed.clone()),
        Err(ApprovalError::InvalidRequest(_))
    ));
    assert_eq!(std::fs::read(&path).unwrap(), before);

    let pending = replay_snapshot(&fixed, ApprovalStatus::Pending);
    write_replay_snapshots(&path, std::slice::from_ref(&pending));
    let before = std::fs::read(&path).unwrap();
    assert_eq!(store.read_all().unwrap(), [pending]);
    for decision in [
        ApprovalDecision::Approve(ApprovalScope::Once),
        ApprovalDecision::Approve(ApprovalScope::Task),
        ApprovalDecision::Approve(ApprovalScope::Session),
        ApprovalDecision::Reject,
    ] {
        assert!(matches!(
            store.resolve(&fixed.request_id, decision),
            Err(ApprovalError::InvalidRequest(_))
        ));
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
}

#[test]
fn generic_consume_cannot_use_exact_or_reusable_fixed_disclosure_grants() {
    assert_generic_consumption_refused(fixed_disclosure_request());
}

#[test]
fn generic_consume_cannot_use_exact_or_reusable_fixed_publication_grants() {
    assert_generic_consumption_refused(fixed_publication_request());
}

fn assert_generic_consumption_refused(fixed: ApprovalRequest) {
    use steerbox::approval_contract::ApprovalError;

    for scope in [
        ApprovalScope::Once,
        ApprovalScope::Task,
        ApprovalScope::Session,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("approvals.jsonl");
        let mut grant = fixed.clone();
        let history = replay_grant(&grant, scope);
        write_replay_snapshots(&path, &history);
        let before = std::fs::read(&path).unwrap();
        let store = ApprovalStore::open(&path);
        assert_eq!(store.read_all().unwrap(), [history[1].clone()]);
        assert!(matches!(
            store.consume(&grant),
            Err(ApprovalError::InvalidRequest(_))
        ));
        assert_eq!(std::fs::read(&path).unwrap(), before);

        grant.request_id = "other-request".into();
        if scope == ApprovalScope::Session {
            grant.task_run_id = "another-task".into();
        }
        assert!(matches!(
            store.consume(&grant),
            Err(ApprovalError::InvalidRequest(_))
        ));
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
}

#[test]
fn metadata_field_boundaries_are_part_of_the_approval() {
    let dir = tempfile::tempdir().unwrap();
    let store = ApprovalStore::open(dir.path().join("approvals.jsonl"));
    let mut original = request("boundary");
    original.capability = "workspace\u{1f}source".into();
    store.submit(original.clone()).unwrap();
    store
        .resolve(
            "boundary",
            ApprovalDecision::Approve(ApprovalScope::Session),
        )
        .unwrap();
    let mut changed = original.clone();
    changed.capability = "workspace".into();
    changed.data_class = "source\u{1f}D1".into();
    assert!(matches!(
        store.submit(changed.clone()),
        Err(steerbox::approval_contract::ApprovalError::Conflict)
    ));
    changed.request_id = "another-request".into();
    assert!(!store.consume(&changed).unwrap());
    assert!(store.consume(&original).unwrap());
}

#[test]
fn pending_request_cannot_silently_use_a_later_grant() {
    for scope in [ApprovalScope::Task, ApprovalScope::Session] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("approvals.jsonl");
        let exact = request("pending");
        let mut history = vec![replay_snapshot(&exact, ApprovalStatus::Pending)];
        history.extend(replay_grant(&request("wide"), scope));
        write_replay_snapshots(&path, &history);
        let before = std::fs::read(&path).unwrap();
        let store = ApprovalStore::open(&path);
        assert!(!store.consume(&exact).unwrap());
        assert!(store.consume(&request("new")).unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
}

#[test]
fn same_id_terminal_or_due_request_blocks_broader_grants() {
    use ApprovalStatus::{Approved, Consumed, Expired, Pending, Rejected};

    for scope in [ApprovalScope::Task, ApprovalScope::Session] {
        for status in [Rejected, Consumed, Expired, Pending, Approved] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("approvals.jsonl");
            let mut history = replay_grant(&request("a-wide"), scope).to_vec();
            let mut original = request("z-exact");
            if matches!(status, Expired | Pending | Approved) {
                original.created_at -= Duration::minutes(20);
                original.expires_at -= Duration::minutes(20);
            }
            history.push(replay_snapshot(&original, Pending));
            if status == Consumed {
                history.push(replay_snapshot(&original, Approved));
            }
            if status != Pending {
                history.push(replay_snapshot(&original, status));
            }
            let mut expected = history.last().unwrap().clone();
            if matches!(status, Pending | Approved) {
                expected.status = Expired;
            }
            write_replay_snapshots(&path, &history);

            // A retry has fresh timestamps but cannot renew the stored request.
            let store = ApprovalStore::open(&path);
            assert!(
                !store.consume(&request("z-exact")).unwrap(),
                "{scope:?} {status:?}"
            );
            let reopened = ApprovalStore::open(&path);
            assert_eq!(reopened.latest("z-exact").unwrap(), expected);
            assert!(reopened.consume(&request("other-action")).unwrap());
        }
    }
}

#[test]
fn same_id_once_is_consumed_before_earlier_broader_grants() {
    for scope in [ApprovalScope::Task, ApprovalScope::Session] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("approvals.jsonl");
        let exact = request("z-once");
        let mut history = replay_grant(&request("a-wide"), scope).to_vec();
        history.extend(replay_grant(&exact, ApprovalScope::Once));
        write_replay_snapshots(&path, &history);

        assert!(ApprovalStore::open(&path).consume(&exact).unwrap());
        let reopened = ApprovalStore::open(&path);
        assert_eq!(
            reopened.latest("z-once").unwrap(),
            replay_snapshot(&exact, ApprovalStatus::Consumed)
        );
        assert!(!reopened.consume(&exact).unwrap());
        assert!(reopened.consume(&request("other-action")).unwrap());
    }
}

#[test]
fn expired_other_grant_does_not_mask_a_valid_scoped_grant() {
    for scope in [ApprovalScope::Task, ApprovalScope::Session] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("approvals.jsonl");
        let mut due = request("a-due");
        due.created_at -= Duration::minutes(20);
        due.expires_at -= Duration::minutes(20);
        let mut history = replay_grant(&due, scope).to_vec();
        let mut expired = history[1].clone();
        expired.status = ApprovalStatus::Expired;
        history.extend(replay_grant(&request("z-live"), scope));
        write_replay_snapshots(&path, &history);

        let store = ApprovalStore::open(&path);
        assert!(store.consume(&request("other-action")).unwrap());
        let reopened = ApprovalStore::open(&path);
        assert_eq!(reopened.latest("a-due").unwrap(), expired);
        assert_eq!(reopened.latest("z-live").unwrap(), history[3]);
    }
}

#[test]
fn repeated_approval_cannot_return_an_expired_grant() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("approvals.jsonl");
    let mut req = request("expired-grant");
    req.created_at = Utc::now() - Duration::minutes(20);
    req.expires_at = req.created_at + Duration::minutes(15);
    let approved = replay_snapshot(&req, ApprovalStatus::Approved);
    write_replay_snapshots(
        &path,
        &[
            replay_snapshot(&req, ApprovalStatus::Pending),
            approved.clone(),
        ],
    );
    let store = ApprovalStore::open(&path);
    assert!(matches!(
        store.resolve(
            &req.request_id,
            ApprovalDecision::Approve(ApprovalScope::Once)
        ),
        Err(steerbox::approval_contract::ApprovalError::Terminal)
    ));
    let expired = ApprovalStore::open(&path).latest(&req.request_id).unwrap();
    assert_eq!(expired.status, ApprovalStatus::Expired);
    assert_eq!(expired.resolved_at, approved.resolved_at);
    assert_eq!(expired.scope, approved.scope);
}

#[test]
fn expire_due_only_expires_due_project_requests_and_is_idempotent_after_reopen() {
    use ApprovalStatus::{Approved, Consumed, Expired, Pending, Rejected};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("approvals.jsonl");
    let now = Utc::now();
    let mut history = Vec::new();
    let mut expected = Vec::new();
    for (id, project, status, due, final_status) in [
        ("due-pending", "project-1", Pending, true, Expired),
        ("due-approved", "project-1", Approved, true, Expired),
        ("live-pending", "project-1", Pending, false, Pending),
        ("live-approved", "project-1", Approved, false, Approved),
        ("other-pending", "project-2", Pending, true, Pending),
        ("other-approved", "project-2", Approved, true, Approved),
        ("rejected", "project-1", Rejected, true, Rejected),
        ("consumed", "project-1", Consumed, true, Consumed),
        ("expired", "project-1", Expired, true, Expired),
    ] {
        let mut req = request(id);
        req.project_id = project.into();
        req.created_at = now - Duration::minutes(20);
        req.expires_at = if due {
            now - Duration::minutes(5)
        } else {
            now + Duration::minutes(15)
        };
        history.push(replay_snapshot(&req, Pending));
        if status == Consumed {
            history.push(replay_snapshot(&req, Approved));
        }
        if status != Pending {
            history.push(replay_snapshot(&req, status));
        }
        let mut record = history.last().unwrap().clone();
        record.status = final_status;
        expected.push(record);
    }
    write_replay_snapshots(&path, &history);
    let before = std::fs::read_to_string(&path).unwrap();
    let store = ApprovalStore::open(&path);
    assert_eq!(store.expire_due("project-1").unwrap(), 2);
    drop(store);

    let after = std::fs::read_to_string(&path).unwrap();
    assert!(after.starts_with(&before));
    assert_eq!(after.lines().count(), history.len() + 2);
    let reopened = ApprovalStore::open(&path);
    let records = reopened.read_all().unwrap();
    assert_eq!(records.len(), expected.len());
    for record in expected {
        assert!(records.contains(&record), "{}", record.request.request_id);
    }
    assert_eq!(reopened.expire_due("project-1").unwrap(), 0);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), after);
}

#[test]
fn replay_rejects_changes_to_every_immutable_request_field() {
    let original = request("replay-immutable");
    for field in [
        "project_id",
        "session_id",
        "task_run_id",
        "tool_id",
        "capability",
        "data_class",
        "summary",
        "created_at",
        "expires_at",
    ] {
        let mut changed = original.clone();
        match field {
            "project_id" => changed.project_id = "tampered-project".into(),
            "session_id" => changed.session_id = "tampered-session".into(),
            "task_run_id" => changed.task_run_id = "tampered-task".into(),
            "tool_id" => changed.tool_id = "tampered-tool".into(),
            "capability" => changed.capability = "tampered-capability".into(),
            "data_class" => changed.data_class = "tampered-class".into(),
            "summary" => changed.summary = "tampered-summary".into(),
            "created_at" => changed.created_at += Duration::seconds(1),
            "expires_at" => changed.expires_at += Duration::days(1),
            _ => unreachable!(),
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("approvals.jsonl");
        write_replay_snapshots(
            &path,
            &[
                replay_snapshot(&original, ApprovalStatus::Pending),
                replay_snapshot(&changed, ApprovalStatus::Approved),
            ],
        );
        let store = ApprovalStore::open(&path);
        let error = store
            .read_all()
            .expect_err("changed intent must fail closed");
        assert!(!error.to_string().contains("tampered"));
        assert!(store.latest(&original.request_id).is_none());
        assert!(
            store.consume(&changed).is_err(),
            "replayed change in {field}"
        );
    }
}

#[test]
fn replay_rejects_every_illegal_state_transition() {
    let original = request("replay-transition");
    let states = [
        ApprovalStatus::Pending,
        ApprovalStatus::Approved,
        ApprovalStatus::Rejected,
        ApprovalStatus::Consumed,
        ApprovalStatus::Expired,
    ];
    for from in states {
        for to in states {
            if from == to
                || matches!(
                    (from, to),
                    (
                        ApprovalStatus::Pending,
                        ApprovalStatus::Approved
                            | ApprovalStatus::Rejected
                            | ApprovalStatus::Expired
                    ) | (
                        ApprovalStatus::Approved,
                        ApprovalStatus::Consumed | ApprovalStatus::Expired
                    )
                )
            {
                continue;
            }
            let mut records = vec![replay_snapshot(&original, ApprovalStatus::Pending)];
            if matches!(from, ApprovalStatus::Approved | ApprovalStatus::Consumed) {
                records.push(replay_snapshot(&original, ApprovalStatus::Approved));
            }
            records.push(replay_snapshot(&original, from));
            records.push(replay_snapshot(&original, to));
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("approvals.jsonl");
            write_replay_snapshots(&path, &records);
            let store = ApprovalStore::open(&path);
            assert!(
                store.read_all().is_err(),
                "illegal transition {from:?} -> {to:?}"
            );
            assert!(store.consume(&original).is_err());
        }
    }
}

#[test]
fn replay_rejects_orphan_decisions_and_inconsistent_snapshot_shapes() {
    let original = request("replay-shape");
    let pending = replay_snapshot(&original, ApprovalStatus::Pending);
    let approved = replay_snapshot(&original, ApprovalStatus::Approved);
    let mut missing_scope = approved.clone();
    missing_scope.scope = None;
    let mut missing_resolution = approved.clone();
    missing_resolution.resolved_at = None;
    let mut pending_grant = pending.clone();
    pending_grant.scope = Some(ApprovalScope::Session);
    let mut rejected_grant = replay_snapshot(&original, ApprovalStatus::Rejected);
    rejected_grant.scope = Some(ApprovalScope::Once);
    let mut consumed_task = replay_snapshot(&original, ApprovalStatus::Consumed);
    consumed_task.scope = Some(ApprovalScope::Task);
    for records in [
        vec![approved.clone()],
        vec![pending.clone(), missing_scope],
        vec![pending.clone(), missing_resolution],
        vec![pending_grant],
        vec![pending.clone(), rejected_grant],
        vec![pending, approved, consumed_task],
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("approvals.jsonl");
        write_replay_snapshots(&path, &records);
        assert!(ApprovalStore::open(path).read_all().is_err());
    }
}

#[test]
fn replay_rejects_scope_or_resolution_changes_after_approval() {
    let original = request("replay-resolution");
    let pending = replay_snapshot(&original, ApprovalStatus::Pending);
    let approved = replay_snapshot(&original, ApprovalStatus::Approved);
    let mut broader = approved.clone();
    broader.scope = Some(ApprovalScope::Session);
    let mut new_resolution = approved.clone();
    new_resolution.resolved_at = Some(original.created_at + Duration::seconds(2));
    let mut changed_consumption = replay_snapshot(&original, ApprovalStatus::Consumed);
    changed_consumption.resolved_at = Some(original.created_at + Duration::seconds(2));
    let mut changed_expiry = approved.clone();
    changed_expiry.status = ApprovalStatus::Expired;
    changed_expiry.scope = None;
    changed_expiry.resolved_at = None;
    for changed in [broader, new_resolution, changed_consumption, changed_expiry] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("approvals.jsonl");
        write_replay_snapshots(&path, &[pending.clone(), approved.clone(), changed]);
        assert!(ApprovalStore::open(path).read_all().is_err());
    }
}

#[test]
fn replay_allows_exact_duplicate_snapshots_and_legitimate_api_histories() {
    let original = request("replay-duplicates");
    let pending = replay_snapshot(&original, ApprovalStatus::Pending);
    let approved = replay_snapshot(&original, ApprovalStatus::Approved);
    let consumed = replay_snapshot(&original, ApprovalStatus::Consumed);
    let rejected = replay_snapshot(&original, ApprovalStatus::Rejected);
    let expired_pending = replay_snapshot(&original, ApprovalStatus::Expired);
    let mut expired_approved = approved.clone();
    expired_approved.status = ApprovalStatus::Expired;
    for records in [
        vec![pending.clone(), pending.clone()],
        vec![
            pending.clone(),
            approved.clone(),
            approved.clone(),
            consumed.clone(),
            consumed,
        ],
        vec![pending.clone(), rejected.clone(), rejected],
        vec![pending.clone(), expired_pending.clone(), expired_pending],
        vec![
            pending,
            approved,
            expired_approved.clone(),
            expired_approved,
        ],
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("approvals.jsonl");
        write_replay_snapshots(&path, &records);
        let store = ApprovalStore::open(&path);
        assert_eq!(
            store.read_all().unwrap(),
            vec![records.last().unwrap().clone()]
        );
    }
}

#[test]
fn replay_errors_do_not_echo_invalid_record_values() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("approvals.jsonl");
    let mut record = serde_json::to_value(replay_snapshot(
        &request("bad-record"),
        ApprovalStatus::Pending,
    ))
    .unwrap();
    record["status"] = serde_json::json!("synthetic-private-marker");
    std::fs::write(&path, format!("{record}\n")).unwrap();
    let error = ApprovalStore::open(path).read_all().unwrap_err();
    assert!(!error.to_string().contains("synthetic-private-marker"));
    assert!(!format!("{error:?}").contains("synthetic-private-marker"));
}
