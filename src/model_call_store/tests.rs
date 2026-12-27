use super::*;
use std::fs;
use std::os::unix::fs::MetadataExt;

fn success_record() -> ModelCallRecord {
    serde_json::from_value(serde_json::json!({
        "model_call_id": "call-1", "task_id": "task-1", "task_run_id": "run-1",
        "agent_role": "implementer", "provider_id": "fixture",
        "endpoint_id": "local://fixture", "model_id": "fixture-model",
        "route_decision_id": "route-1", "resolved_prompt_pack_id": "prompt-1",
        "input_context_hash": "sha256:input", "output_artifact_ref": "trace://output",
        "latency_ms": 12, "input_tokens": 20, "output_tokens": 30,
        "estimated_cost": 0.0, "streaming": false, "finish_reason": "stop",
        "tool_call_count": 0, "verification_status": "not_run", "error_class": null,
        "started_at": "2026-11-22T00:00:00Z",
        "completed_at": "2026-11-22T00:00:01Z", "created_at": "2026-11-22T00:00:01Z"
    }))
    .unwrap()
}

fn failure_record() -> ModelCallFailureRecord {
    serde_json::from_value(serde_json::json!({
        "schema_version": 1, "model_call_id": "call-1", "task_id": "task-1",
        "task_run_id": "run-1", "agent_role": "implementer", "provider_id": "fixture",
        "endpoint_id": "local://fixture", "model_id": "fixture-model",
        "route_decision_id": "route-1", "resolved_prompt_pack_id": "prompt-1",
        "started_at": "2026-11-22T00:00:00Z", "ended_at": "2026-11-22T00:00:01Z",
        "failure_stage": "provider_request", "failure_class": "timeout",
        "input_context_hash": null, "output_artifact_ref": null, "finish_reason": null,
        "input_tokens": null, "output_tokens": null, "estimated_cost": null
    }))
    .unwrap()
}

#[derive(Default)]
struct FaultIo {
    events: Vec<&'static str>,
    fail: Option<&'static str>,
    rename: Option<(PathBuf, PathBuf)>,
    expected_file: Option<(u64, u64)>,
    expected_directory_witness: Option<(u64, u64)>,
    lock_contender: Option<File>,
}

impl FaultIo {
    fn at(stage: &'static str) -> Self {
        Self {
            fail: Some(stage),
            ..Self::default()
        }
    }

    fn stage(&mut self, stage: &'static str) -> io::Result<()> {
        if let Some(contender) = &self.lock_contender {
            assert!(
                matches!(contender.try_lock(), Err(fs::TryLockError::WouldBlock)),
                "real lock was released before {stage}"
            );
        }
        self.events.push(stage);
        if self.fail == Some(stage) {
            Err(io::Error::other("synthetic-private-io"))
        } else {
            Ok(())
        }
    }
}

impl ModelStoreIo for FaultIo {
    fn after_lock(&mut self) -> io::Result<()> {
        self.stage("locked")?;
        if let Some((old, pinned)) = &self.rename {
            fs::rename(old, pinned)?;
            fs::create_dir(old)?;
            fs::write(old.join("calls.jsonl"), b"replacement-sentinel")?;
            fs::write(old.join("calls.failures.jsonl"), b"replacement-sentinel")?;
        }
        Ok(())
    }

    fn write(&mut self, file: &mut File, encoded: &[u8]) -> io::Result<()> {
        let metadata = file.metadata()?;
        self.expected_file = Some((metadata.dev(), metadata.ino()));
        if self.fail == Some("write") {
            file.write_all(&encoded[..encoded.len() / 2])?;
        }
        self.stage("write")?;
        file.write_all(encoded)
    }

    fn sync_file(&mut self, file: &File) -> io::Result<()> {
        let metadata = file.metadata()?;
        assert_eq!(self.expected_file, Some((metadata.dev(), metadata.ino())));
        self.stage("file")?;
        file.sync_data()
    }

    fn sync_directory(&mut self, parent: &AuditParent) -> io::Result<()> {
        if let Some(expected) = self.expected_directory_witness {
            let witness = parent.sibling(std::ffi::OsStr::new("directory-witness"))?;
            let metadata = witness.open_read()?.unwrap().metadata()?;
            assert_eq!(expected, (metadata.dev(), metadata.ino()));
        }
        self.stage("directory")?;
        parent.sync_directory()
    }
}

fn append(
    store: &ModelCallStore,
    failure: bool,
    io: &mut FaultIo,
) -> Result<(), ModelCallStoreError> {
    if failure {
        store.append_failure_with_io(&failure_record(), io)
    } else {
        store.append_with_io(&success_record(), io)
    }
}

fn assert_io_error(error: ModelCallStoreError) {
    assert!(!error.to_string().contains("synthetic-private-io"));
    assert!(!format!("{error:?}").contains("synthetic-private-io"));
    let ModelCallStoreError::Io(error) = error else {
        panic!("expected typed I/O error");
    };
    assert_eq!(error.kind(), io::ErrorKind::Other);
}

fn uncertain_retry(failure: bool, stage: &'static str) {
    let directory = tempfile::tempdir().unwrap();
    let store = ModelCallStore::open(directory.path().join("calls.jsonl")).unwrap();
    let path = store.storage_paths()[usize::from(failure)].clone();
    let mut first = FaultIo::at(stage);
    let error = append(&store, failure, &mut first).expect_err("first barrier must fail");
    let bytes = fs::read(&path).unwrap();
    assert!(
        bytes.ends_with(b"\n"),
        "uncertain full record remains visible"
    );
    assert_eq!(bytes.iter().filter(|byte| **byte == b'\n').count(), 1);
    // Check retry before diagnostics: the old early-Ok bug must be reproduced.
    let mut retry = FaultIo::at(stage);
    let metadata = fs::metadata(&path).unwrap();
    retry.expected_file = Some((metadata.dev(), metadata.ino()));
    let retry_error = append(&store, failure, &mut retry)
        .expect_err("identical retry cannot ACK while its barrier still fails");
    let expected = if stage == "file" {
        vec!["locked", "file"]
    } else {
        vec!["locked", "file", "directory"]
    };
    let mut first_expected = vec!["locked", "write"];
    first_expected.extend_from_slice(&expected[1..]);
    assert_eq!(first.events, first_expected);
    assert_eq!(retry.events, expected);
    assert_eq!(fs::read(&path).unwrap(), bytes);
    assert_io_error(error);
    assert_io_error(retry_error);
    let mut recovered = FaultIo {
        expected_file: retry.expected_file,
        ..FaultIo::default()
    };
    append(&store, failure, &mut recovered).unwrap();
    assert_eq!(recovered.events, ["locked", "file", "directory"]);
    assert_eq!(fs::read(path).unwrap(), bytes, "retry must never append");
}

#[test]
fn success_identical_retry_repeats_failed_file_barrier() {
    uncertain_retry(false, "file");
}

#[test]
fn failure_identical_retry_repeats_failed_file_barrier() {
    uncertain_retry(true, "file");
}

#[test]
fn success_identical_retry_repeats_failed_directory_barrier() {
    uncertain_retry(false, "directory");
}

#[test]
fn failure_identical_retry_repeats_failed_directory_barrier() {
    uncertain_retry(true, "directory");
}

fn append_repair_outcome(
    store: &ModelCallStore,
    failure: bool,
    io: &mut FaultIo,
) -> Result<(), ModelCallStoreError> {
    let task_run_id = format!("p13-{}", "ab12".repeat(16));
    let model_call_id = format!("call-{task_run_id}-repair-step-1");
    if failure {
        let mut record = failure_record();
        record.task_run_id = task_run_id;
        record.model_call_id = model_call_id;
        store.append_failure_with_io(&record, io)
    } else {
        let mut record = success_record();
        record.task_run_id = task_run_id;
        record.model_call_id = model_call_id;
        store.append_with_io(&record, io)
    }
}

#[test]
fn repair_outcome_visible_after_sync_failure_excludes_opposite_and_allows_confirmation() {
    for failure in [false, true] {
        for stage in ["file", "directory"] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("calls.jsonl");
            let store = ModelCallStore::open(&path).unwrap();
            let paths = store.storage_paths();
            let written = &paths[usize::from(failure)];
            let opposite = &paths[usize::from(!failure)];
            let mut first = FaultIo::at(stage);
            assert_io_error(append_repair_outcome(&store, failure, &mut first).unwrap_err());
            assert_eq!(first.events.last(), Some(&stage));
            let bytes = fs::read(written).unwrap();
            assert!(bytes.ends_with(b"\n"));
            assert_eq!(bytes.iter().filter(|&&b| b == b'\n').count(), 1);
            let store = ModelCallStore::open(&path).unwrap();
            let mut rejected = FaultIo::default();
            assert!(matches!(
                append_repair_outcome(&store, !failure, &mut rejected),
                Err(ModelCallStoreError::DuplicateModelCallId)
            ));
            assert!(!opposite.try_exists().unwrap());
            assert_eq!(fs::read(written).unwrap(), bytes);

            let mut confirm = FaultIo {
                expected_file: first.expected_file,
                ..FaultIo::default()
            };
            append_repair_outcome(&store, failure, &mut confirm).unwrap();
            assert_eq!(confirm.events, ["locked", "file", "directory"]);
            assert_eq!(fs::read(written).unwrap(), bytes);
            assert!(!opposite.try_exists().unwrap());
        }
    }
}

#[test]
fn repair_outcome_rejects_unterminated_other_ledger_even_for_an_unrelated_call() {
    for failure in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let store = ModelCallStore::open(directory.path().join("calls.jsonl")).unwrap();
        let paths = store.storage_paths();
        let other = &paths[usize::from(!failure)];
        let mut bytes = b"\n".to_vec();
        bytes.extend(first_record_bytes(!failure));
        fs::write(other, &bytes).unwrap();
        let mut io = FaultIo::default();
        assert!(matches!(
            append_repair_outcome(&store, failure, &mut io),
            Err(ModelCallStoreError::UnterminatedRecord { line: 2 })
        ));
        assert!(!paths[usize::from(failure)].try_exists().unwrap());
        assert_eq!(fs::read(other).unwrap(), bytes);
    }
}

#[test]
fn complete_append_orders_both_barriers_for_both_channels() {
    for failure in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let store = ModelCallStore::open(directory.path().join("calls.jsonl")).unwrap();
        let mut io = FaultIo::default();
        append(&store, failure, &mut io).unwrap();
        assert_eq!(io.events, ["locked", "write", "file", "directory"]);
    }
}

#[test]
fn partial_write_stops_before_barriers_and_preserves_uncertain_bytes() {
    for failure in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let store = ModelCallStore::open(directory.path().join("calls.jsonl")).unwrap();
        let mut io = FaultIo::at("write");
        let error = append(&store, failure, &mut io).unwrap_err();
        assert_eq!(io.events, ["locked", "write"]);
        let path = store.storage_paths()[usize::from(failure)].clone();
        let bytes = fs::read(&path).unwrap();
        assert!(!bytes.is_empty());
        assert!(!bytes.ends_with(b"\n"));
        assert_io_error(error);
        let mut retry = FaultIo::default();
        assert!(matches!(
            append(&store, failure, &mut retry),
            Err(ModelCallStoreError::InvalidJson { line: 1, .. })
        ));
        assert_eq!(retry.events, ["locked"]);
        assert_eq!(fs::read(path).unwrap(), bytes);
    }
}

#[test]
fn each_append_keeps_lock_history_write_and_sync_in_one_parent() {
    for failure in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let old = directory.path().join("original");
        let pinned = directory.path().join("moved");
        let store = ModelCallStore::open(old.join("calls.jsonl")).unwrap();
        fs::write(old.join("directory-witness"), b"pinned-directory").unwrap();
        let metadata = fs::metadata(old.join("directory-witness")).unwrap();
        let mut io = FaultIo {
            rename: Some((old.clone(), pinned.clone())),
            expected_directory_witness: Some((metadata.dev(), metadata.ino())),
            ..FaultIo::default()
        };
        append(&store, failure, &mut io).unwrap();
        let name = if failure {
            "calls.failures.jsonl"
        } else {
            "calls.jsonl"
        };
        assert_eq!(fs::read(old.join(name)).unwrap(), b"replacement-sentinel");
        assert!(fs::read(pinned.join(name)).unwrap().ends_with(b"\n"));
        assert_eq!(io.events, ["locked", "write", "file", "directory"]);
    }
}

#[test]
fn identical_match_never_hides_corrupt_suffix() {
    for failure in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let store = ModelCallStore::open(directory.path().join("calls.jsonl")).unwrap();
        append(&store, failure, &mut FaultIo::default()).unwrap();
        let paths = store.storage_paths();
        let mut bytes = fs::read(&paths[usize::from(failure)]).unwrap();
        bytes.extend_from_slice(b"not-json\n");
        fs::write(&paths[usize::from(failure)], &bytes).unwrap();
        let mut io = FaultIo::default();
        assert!(matches!(
            append(&store, failure, &mut io),
            Err(ModelCallStoreError::InvalidJson { line: 2, .. })
        ));
        assert_eq!(io.events, ["locked"]);
        assert!(store.contains_run_identity("run-1", "call-1").is_err());
        assert_eq!(fs::read(&paths[usize::from(failure)]).unwrap(), bytes);
    }
}

#[test]
fn success_identity_match_does_not_hide_corrupt_failure_history() {
    for corrupt in [b"not-json\n".as_slice(), b"\xff\n", b"{}\n"] {
        let directory = tempfile::tempdir().unwrap();
        let store = ModelCallStore::open(directory.path().join("calls.jsonl")).unwrap();
        store.append(&success_record()).unwrap();
        fs::write(&store.failure_path, corrupt).unwrap();
        assert!(store.contains_run_identity("run-1", "call-1").is_err());
        assert_eq!(fs::read(&store.failure_path).unwrap(), corrupt);
    }
}

#[test]
fn unused_identity_holds_both_append_locks_until_action_returns() {
    let directory = tempfile::tempdir().unwrap();
    let store = ModelCallStore::open(directory.path().join("calls.jsonl")).unwrap();
    let paths = store.storage_paths();
    for expected in [Some(17), None] {
        let mut called = false;
        let result = store
            .with_unused_run_identity("run-2", "call-2", || {
                called = true;
                for path in &paths[2..] {
                    let contender = File::open(path).unwrap();
                    assert!(matches!(
                        contender.try_lock(),
                        Err(fs::TryLockError::WouldBlock)
                    ));
                }
                expected
            })
            .unwrap();
        assert!(called);
        assert_eq!(result, expected);
        for path in &paths[2..] {
            File::open(path).unwrap().try_lock().unwrap();
        }
        assert!(!paths[0].exists() && !paths[1].exists());
    }
}

#[test]
fn unused_identity_rejects_either_id_in_either_ledger_without_writing() {
    for failure in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let store = ModelCallStore::open(directory.path().join("calls.jsonl")).unwrap();
        append(&store, failure, &mut FaultIo::default()).unwrap();
        let paths = store.storage_paths();
        let path = &paths[usize::from(failure)];
        let before = fs::read(path).unwrap();
        for (run, call) in [("run-1", "call-2"), ("run-2", "call-1")] {
            let result = store
                .with_unused_run_identity::<()>(run, call, || panic!("identity in use"))
                .unwrap();
            assert_eq!(result, None);
        }
        assert_eq!(
            store
                .with_unused_run_identity("run-2", "call-2", || Some(17))
                .unwrap(),
            Some(17)
        );
        assert_eq!(fs::read(path).unwrap(), before);
        assert!(!paths[usize::from(!failure)].exists());
    }
}

#[test]
fn unused_identity_requires_sealed_valid_ledgers_even_on_a_match() {
    for failure in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let store = ModelCallStore::open(directory.path().join("calls.jsonl")).unwrap();
        append_second(&store, !failure).unwrap();
        let paths = store.storage_paths();
        let path = &paths[usize::from(failure)];
        let other = &paths[usize::from(!failure)];
        let before = fs::read(other).unwrap();
        let record = first_record_bytes(failure);
        fs::write(path, &record).unwrap();
        assert!(store.contains_run_identity("run-3", "call-2").unwrap());
        for call in ["call-2", "call-3"] {
            assert!(matches!(
                store.with_unused_run_identity::<()>("run-3", call, || panic!("unsealed")),
                Err(ModelCallStoreError::UnterminatedRecord { line: 1 })
            ));
        }
        assert_eq!(fs::read(path).unwrap(), record);
        fs::write(path, b"not-json\n").unwrap();
        assert!(matches!(
            store.with_unused_run_identity::<()>("run-3", "call-2", || panic!("corrupt")),
            Err(ModelCallStoreError::InvalidJson { line: 1, .. })
        ));
        assert_eq!(fs::read(path).unwrap(), b"not-json\n");
        assert_eq!(fs::read(other).unwrap(), before);
        for lock in &paths[2..] {
            File::open(lock).unwrap().try_lock().unwrap();
        }
    }
}

#[test]
fn unused_identity_releases_success_lock_if_failure_lock_cannot_open() {
    let directory = tempfile::tempdir().unwrap();
    let store = ModelCallStore::open(directory.path().join("calls.jsonl")).unwrap();
    let paths = store.storage_paths();
    fs::create_dir(&paths[3]).unwrap();
    assert!(matches!(
        store.with_unused_run_identity::<()>("run-1", "call-1", || panic!("unlocked")),
        Err(ModelCallStoreError::Io(_))
    ));
    File::open(&paths[2]).unwrap().try_lock().unwrap();
    assert!(!paths[0].exists() && !paths[1].exists());
}

#[test]
fn existing_outcome_reads_both_ledgers_under_locks_and_propagates_callback_error() {
    for failure in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let store = ModelCallStore::open(directory.path().join("calls.jsonl")).unwrap();
        append(&store, failure, &mut FaultIo::default()).unwrap();
        let paths = store.storage_paths();
        for path in &paths {
            if !path.exists() {
                fs::write(path, b"").unwrap();
            }
        }
        let before = paths
            .iter()
            .map(fs::read)
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let result = store.with_existing_outcome("run-1", "call-1", |outcome| {
            for path in &paths[2..] {
                assert!(matches!(
                    File::open(path).unwrap().try_lock(),
                    Err(fs::TryLockError::WouldBlock)
                ));
            }
            match outcome {
                ExistingModelOutcome::Success(record) => {
                    assert!(!failure);
                    assert_eq!(record, &success_record());
                }
                ExistingModelOutcome::Failure(record) => {
                    assert!(failure);
                    assert_eq!(record, &failure_record());
                }
            }
            Err::<(), _>(ModelCallStoreError::DuplicateModelCallId)
        });
        assert!(matches!(
            result,
            Err(ModelCallStoreError::DuplicateModelCallId)
        ));
        assert_eq!(
            paths
                .iter()
                .map(fs::read)
                .collect::<Result<Vec<_>, _>>()
                .unwrap(),
            before
        );
        for path in &paths[2..] {
            let lock = File::open(path).unwrap();
            lock.try_lock().unwrap();
            lock.unlock().unwrap();
        }
    }
}

#[test]
fn existing_outcome_lock_contention_is_nonblocking_and_success_first() {
    let directory = tempfile::tempdir().unwrap();
    let store = ModelCallStore::open(directory.path().join("calls.jsonl")).unwrap();
    store.append(&success_record()).unwrap();
    let paths = store.storage_paths();
    fs::create_dir(&paths[3]).unwrap();
    let held = File::open(&paths[2]).unwrap();
    held.try_lock().unwrap();
    assert!(matches!(
        store.with_existing_outcome::<()>("run-1", "call-1", |_| panic!("busy")),
        Err(ModelCallStoreError::SnapshotUnavailable)
    ));
    held.unlock().unwrap();
    assert!(matches!(
        store.with_existing_outcome::<()>("run-1", "call-1", |_| panic!("unsafe failure lock")),
        Err(ModelCallStoreError::Io(_))
    ));
    fs::remove_dir(&paths[3]).unwrap();
    fs::write(&paths[3], b"").unwrap();
    let held = File::open(&paths[3]).unwrap();
    held.try_lock().unwrap();
    assert!(matches!(
        store.with_existing_outcome::<()>("run-1", "call-1", |_| panic!("busy")),
        Err(ModelCallStoreError::SnapshotUnavailable)
    ));
    let success = File::open(&paths[2]).unwrap();
    success.try_lock().unwrap();
    success.unlock().unwrap();
    held.unlock().unwrap();
}

#[test]
fn existing_outcome_rejects_missing_corruption_and_identity_conflicts() {
    let directory = tempfile::tempdir().unwrap();
    let store = ModelCallStore::open(directory.path().join("calls.jsonl")).unwrap();
    let paths = store.storage_paths();
    assert!(store
        .with_existing_outcome::<()>("run-1", "call-1", |_| panic!("missing"))
        .is_err());
    assert!(paths.iter().all(|path| !path.exists()));
    store.append(&success_record()).unwrap();
    // The opposite history may be absent on a successful repair call; only
    // both append locks must already exist. An absent history is empty.
    fs::write(&paths[3], b"").unwrap();
    assert!(store
        .with_existing_outcome::<()>("run-1", "call-1", |outcome| {
            assert!(matches!(outcome, ExistingModelOutcome::Success(_)));
            Ok(())
        })
        .is_ok());
    fs::write(&paths[1], b"").unwrap();
    for (run, call) in [
        ("run-1", "other"),
        ("other", "call-1"),
        ("other", "other"),
        ("", "call-1"),
    ] {
        assert!(store
            .with_existing_outcome::<()>(run, call, |_| panic!("conflict"))
            .is_err());
    }
    fs::write(&paths[1], b"{}\n").unwrap();
    assert!(store
        .with_existing_outcome::<()>("run-1", "call-1", |_| panic!("invalid"))
        .is_err());
    fs::write(&paths[1], serde_json::to_vec(&failure_record()).unwrap()).unwrap();
    assert!(store
        .with_existing_outcome::<()>("run-1", "call-1", |_| panic!("unsealed"))
        .is_err());
    let mut row = serde_json::to_vec(&failure_record()).unwrap();
    row.push(b'\n');
    fs::write(&paths[1], &row).unwrap();
    assert!(store
        .with_existing_outcome::<()>("run-1", "call-1", |_| panic!("opposite outcome"))
        .is_err());
    assert_eq!(fs::read(&paths[1]).unwrap(), row);
}

#[test]
fn invalid_inputs_fail_before_lock_or_any_io_seam() {
    let directory = tempfile::tempdir().unwrap();
    let store = ModelCallStore::open(directory.path().join("calls.jsonl")).unwrap();
    let mut success = success_record();
    success.task_id.clear();
    let mut failure = failure_record();
    failure.task_id.clear();
    let mut io = FaultIo::default();
    assert!(matches!(
        store.append_with_io(&success, &mut io),
        Err(ModelCallStoreError::InvalidContract(_))
    ));
    assert!(matches!(
        store.append_failure_with_io(&failure, &mut io),
        Err(ModelCallStoreError::InvalidContract(_))
    ));
    assert!(io.events.is_empty());
    assert!(store.storage_paths().iter().all(|path| !path.exists()));
}

#[test]
fn model_lock_release_is_not_delayed_by_a_duplicate_descriptor() {
    let directory = tempfile::tempdir().unwrap();
    let store = ModelCallStore::open(directory.path().join("calls.jsonl")).unwrap();
    for failure in [false, true] {
        let (_parent, guard) = store.acquire_lock(failure).unwrap();
        let duplicate = guard.file().try_clone().unwrap();
        let contender = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&store.storage_paths()[if failure { 3 } else { 2 }])
            .unwrap();
        assert!(matches!(
            contender.try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));
        drop(guard);
        contender.try_lock().unwrap();
        drop(duplicate);
    }
}

#[test]
fn real_lock_is_held_through_new_and_retry_barriers_and_released_after_errors() {
    for failure in [false, true] {
        for retry in [false, true] {
            for fault in [None, Some("write"), Some("file"), Some("directory")] {
                if retry && fault == Some("write") {
                    continue; // Identical retry must not call write at all.
                }
                let directory = tempfile::tempdir().unwrap();
                let store = ModelCallStore::open(directory.path().join("calls.jsonl")).unwrap();
                let paths = store.storage_paths();
                if retry {
                    append(&store, failure, &mut FaultIo::default()).unwrap();
                }
                let lock_path = &paths[if failure { 3 } else { 2 }];
                let open_contender = || {
                    fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .create(true)
                        .truncate(false)
                        .open(lock_path)
                        .unwrap()
                };
                let available = open_contender();
                available
                    .try_lock()
                    .expect("locking is supported before operation");
                available.unlock().unwrap();
                drop(available);
                let expected_file = if retry {
                    let metadata = fs::metadata(&paths[usize::from(failure)]).unwrap();
                    Some((metadata.dev(), metadata.ino()))
                } else {
                    None
                };
                let mut io = FaultIo {
                    fail: fault,
                    expected_file,
                    lock_contender: Some(open_contender()),
                    ..FaultIo::default()
                };
                let result = append(&store, failure, &mut io);
                assert_eq!(result.is_ok(), fault.is_none());
                assert_eq!(io.events.contains(&"file"), fault != Some("write"));
                io.lock_contender
                    .as_ref()
                    .unwrap()
                    .try_lock()
                    .expect("store must release its real lock on success and failure");
            }
        }
    }
}

fn first_record_bytes(failure: bool) -> Vec<u8> {
    if failure {
        serde_json::to_vec(&failure_record()).unwrap()
    } else {
        serde_json::to_vec(&success_record()).unwrap()
    }
}

fn append_second(store: &ModelCallStore, failure: bool) -> Result<(), ModelCallStoreError> {
    if failure {
        let mut next = failure_record();
        next.model_call_id = "call-2".into();
        store.append_failure(&next)
    } else {
        let mut next = success_record();
        next.model_call_id = "call-2".into();
        store.append(&next)
    }
}

fn assert_unsealed_history(failure: bool, bytes: &[u8], expected_line: usize) {
    let directory = tempfile::tempdir().unwrap();
    let store = ModelCallStore::open(directory.path().join("calls.jsonl")).unwrap();
    let path = store.storage_paths()[usize::from(failure)].clone();
    fs::write(&path, bytes).unwrap();
    if failure {
        assert_eq!(store.read_failures().unwrap(), [failure_record()]);
    } else {
        assert_eq!(store.read_all().unwrap(), [success_record()]);
    }
    let metadata = fs::metadata(&path).unwrap();
    let mut retry = FaultIo {
        expected_file: Some((metadata.dev(), metadata.ino())),
        ..FaultIo::default()
    };
    append(&store, failure, &mut retry).unwrap();
    assert_eq!(retry.events, ["locked", "file", "directory"]);
    assert_eq!(fs::read(&path).unwrap(), bytes);
    assert!(store.contains_run_identity("run-1", "call-1").unwrap());
    assert!(store.contains_run_identity("run-2", "call-1").unwrap());
    assert!(matches!(
        store.contains_run_identity("run-2", "call-2"),
        Err(ModelCallStoreError::UnterminatedRecord { line }) if line == expected_line
    ));
    assert!(matches!(
        append_second(&store, failure),
        Err(ModelCallStoreError::UnterminatedRecord { line }) if line == expected_line
    ));
    assert_eq!(fs::read(&path).unwrap(), bytes);
}

#[test]
fn complete_unsealed_history_remains_readable_and_retry_does_not_repair_it() {
    for failure in [false, true] {
        let record = first_record_bytes(failure);
        assert_unsealed_history(failure, &record, 1);
        let mut prefixed = b"\n \t\r\n".to_vec();
        prefixed.extend_from_slice(&record);
        assert_unsealed_history(failure, &prefixed, 3);
    }
}

#[test]
fn unterminated_whitespace_tail_blocks_append_at_its_physical_line() {
    for failure in [false, true] {
        let mut bytes = first_record_bytes(failure);
        bytes.extend_from_slice(b"\r\n\n \t");
        assert_unsealed_history(failure, &bytes, 3);
    }
}

#[test]
fn crlf_terminated_history_accepts_a_new_record_without_rewriting_the_prefix() {
    for failure in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let store = ModelCallStore::open(directory.path().join("calls.jsonl")).unwrap();
        let path = store.storage_paths()[usize::from(failure)].clone();
        let mut bytes = first_record_bytes(failure);
        bytes.extend_from_slice(b"\r\n");
        fs::write(&path, &bytes).unwrap();
        assert!(!store.contains_run_identity("run-2", "call-2").unwrap());
        append_second(&store, failure).unwrap();
        let after = fs::read(&path).unwrap();
        assert!(after.starts_with(&bytes));
        assert!(after.ends_with(b"\n"));
        assert!(store.contains_run_identity("run-2", "call-2").unwrap());
        if failure {
            let records = store.read_failures().unwrap();
            assert_eq!(records.len(), 2);
            assert_eq!(records[0], failure_record());
            assert_eq!(records[1].model_call_id, "call-2");
        } else {
            let records = store.read_all().unwrap();
            assert_eq!(records.len(), 2);
            assert_eq!(records[0], success_record());
            assert_eq!(records[1].model_call_id, "call-2");
        }
    }
}
