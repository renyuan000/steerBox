#![cfg(unix)]

use super::*;
use chrono::Duration;
use std::ffi::OsStr;
use std::fs;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::MetadataExt;

type FileIdentity = (u64, u64, u32, u32, u32);

#[test]
fn approval_release_is_not_delayed_by_a_duplicate_descriptor() {
    let fixture = Fixture::approved_once();
    let guard = fixture.store.lock_state().unwrap();
    let duplicate = guard._lock.file().try_clone().unwrap();
    let other = ApprovalStore::open(&fixture.path);
    assert!(matches!(
        other.read_all(),
        Err(ApprovalError::Initialization(_))
    ));
    drop(guard);
    assert_eq!(other.read_all().unwrap().len(), 1);
    drop(duplicate);
    assert_eq!(fs::read(&fixture.path).unwrap(), fixture.before);
}

fn identity(metadata: &fs::Metadata) -> FileIdentity {
    (
        metadata.dev(),
        metadata.ino(),
        metadata.mode(),
        metadata.uid(),
        metadata.gid(),
    )
}

struct Fixture {
    _root: tempfile::TempDir,
    directory: PathBuf,
    moved_directory: PathBuf,
    path: PathBuf,
    store: ApprovalStore,
    request: ApprovalRequest,
    before: Vec<u8>,
    identity: FileIdentity,
}

impl Fixture {
    fn approved_once() -> Self {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("live");
        let moved_directory = root.path().join("moved");
        let path = directory.join("approvals.jsonl");
        let store = ApprovalStore::open(&path);
        let now = Utc::now();
        let request = ApprovalRequest::at(
            "synthetic-once",
            "synthetic-project",
            "synthetic-session",
            "synthetic-task",
            "read_file",
            "workspace-source",
            "metadata_only",
            "inspect synthetic source metadata",
            now,
            now + Duration::minutes(15),
        )
        .unwrap();
        store.submit(request.clone()).unwrap();
        store
            .resolve(
                &request.request_id,
                ApprovalDecision::Approve(ApprovalScope::Once),
            )
            .unwrap();
        let before = fs::read(&path).unwrap();
        let identity = identity(&fs::metadata(&path).unwrap());
        Self {
            _root: root,
            directory,
            moved_directory,
            path,
            store,
            request,
            before,
            identity,
        }
    }

    // Inspect the cache directly: public queries would reload and conceal an
    // incorrect early in-memory update by the failed consume operation.
    fn cached_status(&self) -> ApprovalStatus {
        self.store.state.lock().unwrap().records[&self.request.request_id].status
    }
}

fn register_fixed_build(
    fixture: &Fixture,
    after_verification: impl FnOnce(),
) -> Result<ApprovalRecord, ApprovalError> {
    let raw_lines = fixture.before.iter().filter(|&&byte| byte == b'\n').count();
    register_fixed_build_with_lines(fixture, raw_lines, after_verification)
}

fn register_fixed_build_with_lines(
    fixture: &Fixture,
    raw_lines: usize,
    after_verification: impl FnOnce(),
) -> Result<ApprovalRecord, ApprovalError> {
    let guard = fixture.store.lock_state().unwrap();
    let ledger = guard.parent.open_read().unwrap().unwrap();
    let verified = ledger.metadata().unwrap();
    assert_eq!(identity(&verified), fixture.identity);
    let now = Utc::now();
    let request = ApprovalRequest::at(
        "synthetic-build:build:approval",
        &fixture.request.project_id,
        "synthetic-build",
        "synthetic-build",
        FIXED_BUILD_TOOL,
        format!("empty-sum-build-v1:sha256:{}", "a".repeat(64)),
        "metadata_only",
        "Compile the fixed empty-sum verification inputs in isolation",
        now,
        now + FIXED_BUILD_TTL,
    )
    .unwrap();
    assert!(!guard.records.contains_key(&request.request_id));
    after_verification();
    record_fixed_build(
        &guard.parent,
        &verified,
        raw_lines,
        &guard.records,
        request,
        None,
    )
}

#[test]
fn fixed_build_appends_one_pending_request_to_verified_ledger() {
    let fixture = Fixture::approved_once();
    let record = register_fixed_build(&fixture, || {}).unwrap();
    assert_eq!(record.status, ApprovalStatus::Pending);
    assert_eq!(record.request.tool_id, FIXED_BUILD_TOOL);
    let mut expected = fixture.before.clone();
    serde_json::to_writer(&mut expected, &record).unwrap();
    expected.push(b'\n');
    assert_eq!(fs::read(&fixture.path).unwrap(), expected);
    assert_eq!(
        identity(&fs::metadata(&fixture.path).unwrap()),
        fixture.identity
    );
}

#[test]
fn fixed_build_rejects_append_at_raw_line_limit() {
    let fixture = Fixture::approved_once();
    register_fixed_build_with_lines(&fixture, 10_000, || {}).unwrap_err();
    assert_eq!(fs::read(&fixture.path).unwrap(), fixture.before);
}

fn fixed_build_grant() -> ApprovalRecord {
    let now = Utc::now();
    let created = now - Duration::minutes(1);
    let request = ApprovalRequest::at(
        "synthetic-build:build:approval",
        "synthetic-project",
        "synthetic-build",
        "synthetic-build",
        FIXED_BUILD_TOOL,
        format!("empty-sum-build-v1:sha256:{}", "a".repeat(64)),
        "metadata_only",
        "Compile the fixed empty-sum verification inputs in isolation",
        created,
        created + FIXED_BUILD_TTL,
    )
    .unwrap();
    ApprovalRecord {
        request,
        status: ApprovalStatus::Approved,
        scope: Some(ApprovalScope::Once),
        resolved_at: Some(now),
    }
}

fn fixed_build_ledger(grant: &ApprovalRecord) -> Fixture {
    let mut fixture = Fixture::approved_once();
    let pending = ApprovalRecord::pending(grant.request.clone());
    let mut bytes = serde_json::to_vec(&pending).unwrap();
    bytes.push(b'\n');
    if grant.status != ApprovalStatus::Pending {
        serde_json::to_writer(&mut bytes, grant).unwrap();
        bytes.push(b'\n');
    }
    fs::write(&fixture.path, &bytes).unwrap();
    fixture.before = bytes;
    fixture.request = grant.request.clone();
    assert_eq!(
        fixture.store.read_all().unwrap().as_slice(),
        std::slice::from_ref(grant)
    );
    fixture
}

#[cfg(target_os = "linux")]
fn fixed_disclosure_grant() -> ApprovalRecord {
    let now = Utc::now();
    let created = now - Duration::minutes(1);
    let request = ApprovalRequest::at(
        "disclose-fixture:model:approval",
        "synthetic-project",
        "disclose-fixture",
        "disclose-fixture",
        FIXED_DISCLOSURE_TOOL,
        format!("empty-sum-repair-disclosure-v1:sha256:{}", "b".repeat(64)),
        "source_disclosure",
        "Disclose the fixed source and diagnostic once",
        created,
        created + FIXED_BUILD_TTL,
    )
    .unwrap();
    ApprovalRecord {
        request,
        status: ApprovalStatus::Approved,
        scope: Some(ApprovalScope::Once),
        resolved_at: Some(now),
    }
}

#[cfg(target_os = "linux")]
#[test]
fn fixed_disclosure_decisions_are_exclusive_and_idempotent_after_reopen() {
    let once = ApprovalDecision::Approve(ApprovalScope::Once);
    for (decision, opposite, status, scope) in [
        (
            once.clone(),
            ApprovalDecision::Reject,
            ApprovalStatus::Approved,
            Some(ApprovalScope::Once),
        ),
        (
            ApprovalDecision::Reject,
            once.clone(),
            ApprovalStatus::Rejected,
            None,
        ),
    ] {
        let fixture = Fixture::approved_once();
        let request = fixed_disclosure_grant().request;
        let record = |req: &ApprovalRequest, decision| {
            let store = ApprovalStore::open(&fixture.path);
            let guard = store.lock_state().unwrap();
            let mut file = guard.parent.open_read().unwrap().unwrap();
            let verified = file.metadata().unwrap();
            assert_eq!(identity(&verified), fixture.identity);
            let (lines, records) = crate::recovery_input::read_pinned_approvals(&mut file).unwrap();
            record_fixed_disclosure(
                &guard.parent,
                &verified,
                lines,
                &records,
                req.clone(),
                decision,
            )
        };

        let candidate = ApprovalRecord::pending(request.clone());
        assert!(disclosure_fits(0, 9_997, &candidate).unwrap());
        assert!(!disclosure_fits(0, 9_998, &candidate).unwrap());
        let size = encoded_snapshot(&candidate).unwrap().len() as u64;
        let boundary = 4 * 1024 * 1024 - 3 * size - 128;
        assert!(disclosure_fits(boundary - 1, 0, &candidate).unwrap());
        assert!(!disclosure_fits(boundary, 0, &candidate).unwrap());
        {
            let guard = fixture.store.lock_state().unwrap();
            let metadata = guard
                .parent
                .open_read()
                .unwrap()
                .unwrap()
                .metadata()
                .unwrap();
            assert!(matches!(
                record_fixed_disclosure(
                    &guard.parent,
                    &metadata,
                    9_999,
                    &guard.records,
                    request.clone(),
                    None
                ),
                Err(ApprovalError::Conflict)
            ));
            assert_eq!(fs::read(&fixture.path).unwrap(), fixture.before);
        }
        let pending = record(&request, None).unwrap();
        assert_eq!(pending, ApprovalRecord::pending(request.clone()));
        let mut expected = fixture.before.clone();
        expected.extend_from_slice(&encoded_snapshot(&pending).unwrap());
        assert_eq!(fs::read(&fixture.path).unwrap(), expected);
        assert_eq!(record(&request, None).unwrap(), pending);
        assert_eq!(fs::read(&fixture.path).unwrap(), expected);

        for broad in [ApprovalScope::Task, ApprovalScope::Session] {
            assert!(matches!(
                record(&request, Some(ApprovalDecision::Approve(broad))),
                Err(ApprovalError::Conflict)
            ));
            assert_eq!(fs::read(&fixture.path).unwrap(), expected);
        }
        let mut changed = request.clone();
        changed.capability = format!("empty-sum-repair-disclosure-v1:sha256:{}", "c".repeat(64));
        for attempt in [None, Some(decision.clone())] {
            assert!(matches!(
                record(&changed, attempt),
                Err(ApprovalError::Conflict)
            ));
            assert_eq!(fs::read(&fixture.path).unwrap(), expected);
        }

        let decided = record(&request, Some(decision.clone())).unwrap();
        assert_eq!(decided.request, request);
        assert_eq!(decided.status, status);
        assert_eq!(decided.scope, scope);
        assert!(decided.resolved_at.is_some());
        expected.extend_from_slice(&encoded_snapshot(&decided).unwrap());
        assert_eq!(fs::read(&fixture.path).unwrap(), expected);
        assert!(matches!(
            record(&changed, Some(decision.clone())),
            Err(ApprovalError::Conflict)
        ));
        assert_eq!(fs::read(&fixture.path).unwrap(), expected);
        assert_eq!(record(&request, Some(decision)).unwrap(), decided);
        assert_eq!(fs::read(&fixture.path).unwrap(), expected);
        assert!(matches!(
            record(&request, Some(opposite)),
            Err(ApprovalError::Terminal)
        ));
        assert_eq!(fs::read(&fixture.path).unwrap(), expected);
        assert_eq!(fixture.store.latest(&request.request_id).unwrap(), decided);
    }
}

#[cfg(target_os = "linux")]
fn consume_disclosure_after_reopen(
    fixture: &Fixture,
    request: &ApprovalRequest,
) -> Result<ApprovalRecord, ApprovalError> {
    let store = ApprovalStore::open(&fixture.path);
    let guard = store.lock_state().unwrap();
    let mut file = guard.parent.open_read().unwrap().unwrap();
    let verified = file.metadata().unwrap();
    let (lines, records) = crate::recovery_input::read_pinned_approvals(&mut file).unwrap();
    consume_fixed_disclosure(&guard.parent, &verified, lines, &records, request)
}

#[cfg(target_os = "linux")]
#[test]
fn fixed_disclosure_consumes_only_the_exact_once_grant() {
    let grant = fixed_disclosure_grant();
    let fixture = fixed_build_ledger(&grant);
    let request = &grant.request;
    fixture.store.consume(request).unwrap_err();
    let mut changed = request.clone();
    changed.capability = format!("empty-sum-repair-disclosure-v1:sha256:{}", "c".repeat(64));
    assert!(matches!(
        consume_disclosure_after_reopen(&fixture, &changed),
        Err(ApprovalError::Conflict)
    ));
    assert_eq!(fs::read(&fixture.path).unwrap(), fixture.before);
    let mut expected = grant.clone();
    expected.status = ApprovalStatus::Consumed;
    assert_eq!(
        consume_disclosure_after_reopen(&fixture, request).unwrap(),
        expected
    );
    let mut bytes = fixture.before.clone();
    bytes.extend(encoded_snapshot(&expected).unwrap());
    assert!(matches!(
        consume_disclosure_after_reopen(&fixture, request),
        Err(ApprovalError::Terminal)
    ));
    assert_eq!(fs::read(&fixture.path).unwrap(), bytes);
}

#[cfg(target_os = "linux")]
#[test]
fn fixed_disclosure_rejects_other_tools_and_non_live_grants() {
    let deny = |grant: &ApprovalRecord| {
        let fixture = fixed_build_ledger(grant);
        consume_disclosure_after_reopen(&fixture, &grant.request).unwrap_err();
        assert_eq!(fs::read(&fixture.path).unwrap(), fixture.before);
    };
    deny(&fixed_build_grant());
    let mut grant = fixed_disclosure_grant();
    deny(&ApprovalRecord::pending(grant.request.clone()));
    for scope in [ApprovalScope::Task, ApprovalScope::Session] {
        let mut wide = grant.clone();
        wide.scope = Some(scope);
        deny(&wide);
    }
    let mut rejected = grant.clone();
    rejected.status = ApprovalStatus::Rejected;
    rejected.scope = None;
    deny(&rejected);
    grant.request.created_at -= FIXED_BUILD_TTL;
    grant.request.expires_at -= FIXED_BUILD_TTL;
    grant.resolved_at = Some(grant.request.created_at);
    deny(&grant);
}

#[test]
fn fixed_test_approval_is_dedicated_and_consumable_only_once() {
    let fixture = Fixture::approved_once();
    let mut request = fixed_build_grant().request;
    request.request_id = "synthetic-build:test:approval".into();
    request.tool_id = FIXED_TEST_TOOL.into();
    request.capability = format!("empty-sum-test-v1:sha256:{}", "b".repeat(64));
    request.summary = "Run the fixed empty-sum tests in isolation".into();
    let store = &fixture.store;
    let record = |req: &ApprovalRequest, decision| {
        let guard = store.lock_state().unwrap();
        let file = guard.parent.open_read().unwrap().unwrap();
        let lines = fs::read(&fixture.path)
            .unwrap()
            .iter()
            .filter(|&&b| b == b'\n')
            .count();
        record_fixed_test(
            &guard.parent,
            &file.metadata().unwrap(),
            lines,
            &guard.records,
            req.clone(),
            decision,
        )
    };
    store.submit(request.clone()).unwrap_err();
    let mut invalid = request.clone();
    invalid.expires_at += Duration::seconds(1);
    record(&invalid, None).unwrap_err();
    assert_eq!(fs::read(&fixture.path).unwrap(), fixture.before);
    let pending = record(&request, None).unwrap();
    assert_eq!(pending.status, ApprovalStatus::Pending);
    let before = fs::read(&fixture.path).unwrap();
    for scope in [ApprovalScope::Task, ApprovalScope::Session] {
        record(&request, Some(ApprovalDecision::Approve(scope))).unwrap_err();
    }
    let once = ApprovalDecision::Approve(ApprovalScope::Once);
    for decision in [once.clone(), ApprovalDecision::Reject] {
        store.resolve(&request.request_id, decision).unwrap_err();
    }
    assert_eq!(fs::read(&fixture.path).unwrap(), before);
    let approved = record(&request, Some(once.clone())).unwrap();
    assert_eq!(approved.status, ApprovalStatus::Approved);
    assert_eq!(approved.scope, Some(ApprovalScope::Once));
    let before = fs::read(&fixture.path).unwrap();
    assert_eq!(record(&request, Some(once)).unwrap(), approved);
    assert!(store
        .check_policy::<ApprovalError>(request.clone(), || panic!("unexpected notification"))
        .is_err());
    store.consume(&request).unwrap_err();
    {
        let guard = store.lock_state().unwrap();
        let file = guard.parent.open_read().unwrap().unwrap();
        let verified = file.metadata().unwrap();
        let records = &guard.records;
        assert_eq!(live_fixed_test(records, &request).unwrap(), &approved);
        live_fixed_build(records, &request).unwrap_err();
        record_fixed_build(&guard.parent, &verified, 4, records, request.clone(), None)
            .unwrap_err();
        consume_fixed_build(&guard.parent, &verified, 4, records, &request).unwrap_err();
        let mut changed = request.clone();
        changed.capability.push('a');
        consume_fixed_test(&guard.parent, &verified, 4, records, &changed).unwrap_err();
        changed = request.clone();
        changed.request_id.push_str("-other");
        consume_fixed_test(&guard.parent, &verified, 4, records, &changed).unwrap_err();
        assert_eq!(fs::read(&fixture.path).unwrap(), before);
        let consumed = consume_fixed_test(&guard.parent, &verified, 4, records, &request).unwrap();
        assert_eq!(consumed.status, ApprovalStatus::Consumed);
        assert_eq!(consumed.resolved_at, approved.resolved_at);
        let mut expected = before;
        expected.extend_from_slice(&encoded_snapshot(&consumed).unwrap());
        assert_eq!(fs::read(&fixture.path).unwrap(), expected);
    }
    let after = fs::read(&fixture.path).unwrap();
    let guard = store.lock_state().unwrap();
    let file = guard.parent.open_read().unwrap().unwrap();
    assert_eq!(
        guard.records[&request.request_id].status,
        ApprovalStatus::Consumed
    );
    consume_fixed_test(
        &guard.parent,
        &file.metadata().unwrap(),
        5,
        &guard.records,
        &request,
    )
    .unwrap_err();
    assert_eq!(fs::read(&fixture.path).unwrap(), after);
}

#[test]
fn fixed_test_rejects_build_grants_and_invalid_test_grants() {
    let build = fixed_build_grant();
    let fixture = fixed_build_ledger(&build);
    let guard = fixture.store.lock_state().unwrap();
    let verified = guard
        .parent
        .open_read()
        .unwrap()
        .unwrap()
        .metadata()
        .unwrap();
    live_fixed_build(&guard.records, &build.request).unwrap();
    record_fixed_test(
        &guard.parent,
        &verified,
        2,
        &guard.records,
        build.request.clone(),
        None,
    )
    .unwrap_err();
    consume_fixed_test(&guard.parent, &verified, 2, &guard.records, &build.request).unwrap_err();
    assert_eq!(fs::read(&fixture.path).unwrap(), fixture.before);

    let mut test = build;
    test.request.tool_id = FIXED_TEST_TOOL.into();
    let request = test.request.clone();
    let check = |grant: &ApprovalRecord| {
        let records = BTreeMap::from([(request.request_id.clone(), grant.clone())]);
        live_fixed_test(&records, &request).cloned()
    };
    assert_eq!(check(&test).unwrap(), test);
    for scope in [ApprovalScope::Task, ApprovalScope::Session] {
        let mut wide = test.clone();
        wide.scope = Some(scope);
        check(&wide).unwrap_err();
    }
    let mut bad_ttl = test.clone();
    bad_ttl.request.expires_at += Duration::seconds(1);
    check(&bad_ttl).unwrap_err();
    test.request.created_at -= FIXED_BUILD_TTL;
    test.request.expires_at -= FIXED_BUILD_TTL;
    test.resolved_at = Some(test.request.created_at);
    check(&test).unwrap_err();
}

#[test]
fn fixed_build_consumes_once_and_rejects_stale_and_reloaded_replays() {
    let grant = fixed_build_grant();
    let fixture = fixed_build_ledger(&grant);
    let mut expected = grant.clone();
    expected.status = ApprovalStatus::Consumed;
    let mut bytes = fixture.before.clone();
    serde_json::to_writer(&mut bytes, &expected).unwrap();
    bytes.push(b'\n');
    {
        let guard = fixture.store.lock_state().unwrap();
        let verified = guard
            .parent
            .open_read()
            .unwrap()
            .unwrap()
            .metadata()
            .unwrap();
        let consume =
            || consume_fixed_build(&guard.parent, &verified, 2, &guard.records, &grant.request);
        assert_eq!(consume().unwrap(), expected);
        consume().unwrap_err();
    }
    let reopened = ApprovalStore::open(&fixture.path);
    let guard = reopened.lock_state().unwrap();
    assert_eq!(guard.records[&grant.request.request_id], expected);
    let verified = guard
        .parent
        .open_read()
        .unwrap()
        .unwrap()
        .metadata()
        .unwrap();
    consume_fixed_build(&guard.parent, &verified, 3, &guard.records, &grant.request).unwrap_err();
    assert_eq!(fs::read(&fixture.path).unwrap(), bytes);
}

#[test]
fn fixed_build_requires_exact_live_once_grant() {
    let original = fixed_build_grant();
    let deny = |grant: &ApprovalRecord, request: &ApprovalRequest| {
        let fixture = fixed_build_ledger(grant);
        let guard = fixture.store.lock_state().unwrap();
        let verified = guard
            .parent
            .open_read()
            .unwrap()
            .unwrap()
            .metadata()
            .unwrap();
        let lines = fixture.before.iter().filter(|&&b| b == b'\n').count();
        consume_fixed_build(&guard.parent, &verified, lines, &guard.records, request).unwrap_err();
        assert_eq!(fs::read(&fixture.path).unwrap(), fixture.before);
    };
    let mut other = original.request.clone();
    other.request_id.push_str("-other");
    deny(&original, &other);
    for scope in [ApprovalScope::Task, ApprovalScope::Session] {
        let mut wide = original.clone();
        wide.scope = Some(scope);
        deny(&wide, &original.request);
        deny(&wide, &other);
    }
    let mut changed = original.request.clone();
    changed.capability.push('b');
    deny(&original, &changed);
    let mut wrong_tool = original.clone();
    wrong_tool.request.tool_id = "read_file".into();
    deny(&wrong_tool, &wrong_tool.request);
    deny(
        &ApprovalRecord::pending(original.request.clone()),
        &original.request,
    );
    let mut rejected = original.clone();
    rejected.status = ApprovalStatus::Rejected;
    rejected.scope = None;
    deny(&rejected, &original.request);
    let mut bad_ttl = original.clone();
    bad_ttl.request.expires_at += Duration::seconds(1);
    deny(&bad_ttl, &original.request);
    let mut expired = original.clone();
    expired.request.created_at -= FIXED_BUILD_TTL;
    expired.request.expires_at -= FIXED_BUILD_TTL;
    expired.resolved_at = Some(expired.request.created_at);
    deny(&expired, &original.request);
    for at in [
        original.request.created_at - Duration::seconds(1),
        Utc::now() + Duration::minutes(1),
    ] {
        let mut invalid = original.clone();
        invalid.resolved_at = Some(at);
        deny(&invalid, &original.request);
    }
}

#[test]
fn fixed_build_consumption_requires_capacity_and_the_verified_inode() {
    let grant = fixed_build_grant();
    let fixture = fixed_build_ledger(&grant);
    let guard = fixture.store.lock_state().unwrap();
    let verified = guard
        .parent
        .open_read()
        .unwrap()
        .unwrap()
        .metadata()
        .unwrap();
    let consume = |lines| {
        consume_fixed_build(
            &guard.parent,
            &verified,
            lines,
            &guard.records,
            &grant.request,
        )
    };
    consume(10_000).unwrap_err();
    assert_eq!(fs::read(&fixture.path).unwrap(), fixture.before);
    let moved = fixture.directory.join("original.jsonl");
    fs::rename(&fixture.path, &moved).unwrap();
    consume(2).unwrap_err();
    assert!(!fixture.path.try_exists().unwrap());
    fs::copy(&moved, &fixture.path).unwrap();
    consume(2).unwrap_err();
    assert_eq!(fs::read(&fixture.path).unwrap(), fixture.before);
    assert_eq!(fs::read(moved).unwrap(), fixture.before);
}

#[test]
fn fixed_build_does_not_recreate_a_missing_verified_ledger() {
    let fixture = Fixture::approved_once();
    let moved = fixture.directory.join("original.jsonl");
    register_fixed_build(&fixture, || {
        fs::rename(&fixture.path, &moved).unwrap();
    })
    .unwrap_err();
    assert_eq!(
        fs::symlink_metadata(&fixture.path).unwrap_err().kind(),
        io::ErrorKind::NotFound
    );
    assert_eq!(fs::read(moved).unwrap(), fixture.before);
}

#[test]
fn fixed_build_rejects_a_byte_identical_replacement_without_writing_either_ledger() {
    let fixture = Fixture::approved_once();
    let moved = fixture.directory.join("original.jsonl");
    register_fixed_build(&fixture, || {
        fs::rename(&fixture.path, &moved).unwrap();
        fs::copy(&moved, &fixture.path).unwrap();
        assert_ne!(
            fs::metadata(&fixture.path).unwrap().ino(),
            fs::metadata(&moved).unwrap().ino()
        );
        assert_eq!(fs::read(&fixture.path).unwrap(), fixture.before);
    })
    .unwrap_err();
    assert_eq!(fs::read(&fixture.path).unwrap(), fixture.before);
    assert_eq!(fs::read(moved).unwrap(), fixture.before);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    PartialWrite,
    CompleteWrite,
    FileSync,
    DirectorySync,
}

const REPLACEMENT_DATA: &[u8] = b"synthetic replacement data\n";
const REPLACEMENT_LOCK: &[u8] = b"synthetic replacement lock\n";
const WITNESS: &[u8] = b"pinned-directory-witness\n";

struct ObservedIo {
    fault: Option<Fault>,
    expected_identity: FileIdentity,
    actual_fd: Option<RawFd>,
    calls: Vec<&'static str>,
    encoded: Vec<u8>,
    written: usize,
    rename: Option<(PathBuf, PathBuf)>,
}

impl ObservedIo {
    fn new(fixture: &Fixture, fault: Option<Fault>) -> Self {
        Self {
            fault,
            expected_identity: fixture.identity,
            actual_fd: None,
            calls: Vec::new(),
            encoded: Vec::new(),
            written: 0,
            rename: None,
        }
    }

    fn observe_file(&mut self, file: &File) {
        assert_eq!(identity(&file.metadata().unwrap()), self.expected_identity);
        match self.actual_fd {
            Some(descriptor) => assert_eq!(file.as_raw_fd(), descriptor),
            None => self.actual_fd = Some(file.as_raw_fd()),
        }
    }

    fn injected_error() -> io::Error {
        io::Error::other("synthetic approval I/O failure")
    }
}

impl ApprovalIo for ObservedIo {
    fn write_line(&mut self, file: &mut File, bytes: &[u8]) -> io::Result<()> {
        assert!(self.calls.is_empty());
        self.observe_file(file);
        self.calls.push("write_line");
        assert_eq!(bytes.last(), Some(&b'\n'));
        let record: ApprovalRecord = serde_json::from_slice(bytes).unwrap();
        assert_eq!(record.status, ApprovalStatus::Consumed);
        assert_eq!(record.scope, Some(ApprovalScope::Once));
        self.encoded = bytes.to_vec();

        if let Some((original, moved)) = &self.rename {
            fs::rename(original, moved)?;
            fs::create_dir(original)?;
            fs::write(original.join("approvals.jsonl"), REPLACEMENT_DATA)?;
            fs::write(original.join("approvals.jsonl.lock"), REPLACEMENT_LOCK)?;
        }

        self.written = if self.fault == Some(Fault::PartialWrite) {
            bytes.len() / 2
        } else {
            bytes.len()
        };
        file.write_all(&bytes[..self.written])?;
        if matches!(self.fault, Some(Fault::PartialWrite | Fault::CompleteWrite)) {
            return Err(Self::injected_error());
        }
        Ok(())
    }

    fn sync_file(&mut self, file: &File) -> io::Result<()> {
        assert_eq!(self.calls, ["write_line"]);
        self.observe_file(file);
        self.calls.push("sync_file");
        if self.fault == Some(Fault::FileSync) {
            return Err(Self::injected_error());
        }
        file.sync_data()
    }

    fn sync_directory(&mut self, parent: &AuditParent) -> io::Result<()> {
        assert_eq!(self.calls, ["write_line", "sync_file"]);
        self.calls.push("sync_directory");
        if self.fault == Some(Fault::DirectorySync) {
            return Err(Self::injected_error());
        }
        if self.rename.is_some() {
            let mut witness = parent.sibling(OsStr::new("sync-witness"))?.open_append()?;
            witness.write_all(WITNESS)?;
            witness.sync_data()?;
        }
        parent.sync_directory()
    }
}

// Retry/reopen assertions cover currently readable bytes, not power-loss recovery.
#[test]
fn fixed_build_write_or_sync_failure_never_acknowledges_or_reauthorizes() {
    for fault in [
        Fault::PartialWrite,
        Fault::CompleteWrite,
        Fault::FileSync,
        Fault::DirectorySync,
    ] {
        let grant = fixed_build_grant();
        let fixture = fixed_build_ledger(&grant);
        let mut io = ObservedIo::new(&fixture, Some(fault));
        {
            let guard = fixture.store.lock_state().unwrap();
            let verified = guard
                .parent
                .open_read()
                .unwrap()
                .unwrap()
                .metadata()
                .unwrap();
            let error = consume_fixed_build_with_io(
                &guard.parent,
                &verified,
                2,
                &guard.records,
                &grant.request,
                &mut io,
            )
            .unwrap_err();
            assert!(
                matches!(error, ApprovalError::Io(_)),
                "{fault:?}: error={error:?}, calls={:?}",
                io.calls
            );
            assert_eq!(guard.records[&grant.request.request_id], grant);
        }
        let calls: &[&str] = match fault {
            Fault::PartialWrite | Fault::CompleteWrite => &["write_line"],
            Fault::FileSync => &["write_line", "sync_file"],
            Fault::DirectorySync => &["write_line", "sync_file", "sync_directory"],
        };
        assert_eq!(io.calls, calls, "{fault:?}");
        let mut expected = fixture.before.clone();
        expected.extend_from_slice(&io.encoded[..io.written]);
        assert_eq!(fs::read(&fixture.path).unwrap(), expected);

        let reopened = ApprovalStore::open(&fixture.path);
        if fault == Fault::PartialWrite {
            assert!(matches!(
                reopened.read_all(),
                Err(ApprovalError::InvalidJson { line: 3 })
            ));
        } else {
            let guard = reopened.lock_state().unwrap();
            assert_eq!(
                guard.records[&grant.request.request_id].status,
                ApprovalStatus::Consumed
            );
            let verified = guard
                .parent
                .open_read()
                .unwrap()
                .unwrap()
                .metadata()
                .unwrap();
            consume_fixed_build(&guard.parent, &verified, 3, &guard.records, &grant.request)
                .unwrap_err();
        }
        assert_eq!(fs::read(&fixture.path).unwrap(), expected);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn fixed_disclosure_unconfirmed_consumption_never_authorizes() {
    for fault in [
        Fault::PartialWrite,
        Fault::CompleteWrite,
        Fault::FileSync,
        Fault::DirectorySync,
    ] {
        let grant = fixed_disclosure_grant();
        let fixture = fixed_build_ledger(&grant);
        let mut io = ObservedIo::new(&fixture, Some(fault));
        {
            let guard = fixture.store.lock_state().unwrap();
            let file = guard.parent.open_read().unwrap().unwrap();
            let verified = file.metadata().unwrap();
            assert_eq!(
                live_fixed_disclosure(&guard.records, &grant.request).unwrap(),
                &grant
            );
            let result = consume_fixed_disclosure_with_io(
                &guard.parent,
                &verified,
                2,
                &guard.records,
                &grant.request,
                &mut io,
            );
            assert!(matches!(result, Err(ApprovalError::Io(_))), "{fault:?}");
        }
        let mut expected = fixture.before.clone();
        expected.extend_from_slice(&io.encoded[..io.written]);
        if fault == Fault::PartialWrite {
            assert!(matches!(
                ApprovalStore::open(&fixture.path).read_all(),
                Err(ApprovalError::InvalidJson { line: 3 })
            ));
        } else {
            assert!(matches!(
                consume_disclosure_after_reopen(&fixture, &grant.request),
                Err(ApprovalError::Terminal)
            ));
        }
        assert_eq!(fs::read(&fixture.path).unwrap(), expected);
    }
}

fn assert_failed_consume(fault: Fault, expected_calls: &[&str]) {
    let fixture = Fixture::approved_once();
    let mut io = ObservedIo::new(&fixture, Some(fault));
    let error = fixture
        .store
        .consume_with_io(&fixture.request, &mut io)
        .unwrap_err();
    assert!(matches!(error, ApprovalError::Io(ref error) if error.kind() == io::ErrorKind::Other));
    assert_eq!(io.calls.as_slice(), expected_calls);
    assert_eq!(fixture.cached_status(), ApprovalStatus::Approved);

    let after = fs::read(&fixture.path).unwrap();
    let mut expected = fixture.before.clone();
    expected.extend_from_slice(&io.encoded[..io.written]);
    assert_eq!(after, expected);
    assert_eq!(
        identity(&fs::metadata(&fixture.path).unwrap()),
        fixture.identity
    );

    if fault == Fault::PartialWrite {
        assert!(!after.ends_with(b"\n"));
        assert!(matches!(
            fixture.store.read_all(),
            Err(ApprovalError::InvalidJson { line: 3 })
        ));
        assert!(fixture.store.consume(&fixture.request).is_err());
        assert_eq!(fs::read(&fixture.path).unwrap(), after);
        let reopened = ApprovalStore::open(&fixture.path);
        assert!(reopened.read_all().is_err());
        assert!(reopened.consume(&fixture.request).is_err());
    } else {
        let records: Vec<ApprovalRecord> = after
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_slice(line).unwrap())
            .collect();
        assert_eq!(records.len(), 3);
        assert_eq!(records[2].status, ApprovalStatus::Consumed);
        assert_eq!(records[2].request, fixture.request);
        assert!(!fixture.store.consume(&fixture.request).unwrap());
        assert_eq!(fixture.cached_status(), ApprovalStatus::Consumed);
        assert_eq!(fs::read(&fixture.path).unwrap(), after);
        let reopened = ApprovalStore::open(&fixture.path);
        assert!(!reopened.consume(&fixture.request).unwrap());
        assert_eq!(reopened.read_all().unwrap(), vec![records[2].clone()]);
    }
    assert_eq!(fs::read(&fixture.path).unwrap(), after);
}

#[test]
fn partial_consumed_write_stops_sync_and_cannot_authorize_from_a_bad_tail() {
    assert_failed_consume(Fault::PartialWrite, &["write_line"]);
}

#[test]
fn complete_consumed_write_then_error_is_not_reauthorized_by_retry_or_reopen() {
    assert_failed_consume(Fault::CompleteWrite, &["write_line"]);
}

#[test]
fn consumed_file_sync_failure_stops_parent_sync_and_is_not_reauthorized() {
    assert_failed_consume(Fault::FileSync, &["write_line", "sync_file"]);
}

#[test]
fn consumed_parent_sync_failure_is_not_reauthorized_by_retry_or_reopen() {
    assert_failed_consume(
        Fault::DirectorySync,
        &["write_line", "sync_file", "sync_directory"],
    );
}

#[test]
fn successful_consume_syncs_actual_inode_and_original_pinned_parent_after_rename() {
    let fixture = Fixture::approved_once();
    let directory_identity = identity(&fs::metadata(&fixture.directory).unwrap());
    let mut io = ObservedIo::new(&fixture, None);
    io.rename = Some((fixture.directory.clone(), fixture.moved_directory.clone()));

    assert!(fixture
        .store
        .consume_with_io(&fixture.request, &mut io)
        .unwrap());
    assert_eq!(io.calls, ["write_line", "sync_file", "sync_directory"]);
    assert_eq!(fixture.cached_status(), ApprovalStatus::Consumed);
    assert_eq!(
        identity(&fs::metadata(&fixture.moved_directory).unwrap()),
        directory_identity
    );
    let moved_data = fixture.moved_directory.join("approvals.jsonl");
    assert_eq!(
        identity(&fs::metadata(&moved_data).unwrap()),
        fixture.identity
    );
    let mut expected = fixture.before.clone();
    expected.extend_from_slice(&io.encoded);
    assert_eq!(fs::read(&moved_data).unwrap(), expected);
    assert_eq!(fs::read(&fixture.path).unwrap(), REPLACEMENT_DATA);
    assert_eq!(
        fs::read(fixture.directory.join("approvals.jsonl.lock")).unwrap(),
        REPLACEMENT_LOCK
    );
    assert_eq!(
        fs::read(fixture.moved_directory.join("sync-witness")).unwrap(),
        WITNESS
    );
    assert!(!fixture.directory.join("sync-witness").exists());
}
