use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;

use steerbox::model_call_store::{ModelCallStore, ModelCallStoreError};
use steerbox::model_contracts::{ModelCallFailureRecord, ModelCallRecord};

static NEXT_DIRECTORY_ID: AtomicU64 = AtomicU64::new(0);

struct TestDirectory {
    path: PathBuf,
}

impl TestDirectory {
    fn new() -> Self {
        for _ in 0..128 {
            let id = NEXT_DIRECTORY_ID.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "steerbox-model-call-store-{}-{id}",
                std::process::id()
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Self { path },
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("cannot create model call test directory: {error}"),
            }
        }
        panic!("cannot allocate a unique model call test directory");
    }

    fn file(&self) -> PathBuf {
        self.path.join("model-calls.jsonl")
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        // This path was exclusively created by this instance. Drop also runs
        // during panic unwinding, but never panics itself if cleanup fails.
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn record(id: &str) -> ModelCallRecord {
    ModelCallRecord {
        model_call_id: id.into(),
        task_id: "task-1".into(),
        task_run_id: "task-run-1".into(),
        agent_role: "implementer".into(),
        provider_id: "fixture".into(),
        endpoint_id: "local://fixture".into(),
        model_id: "fixture-model".into(),
        route_decision_id: "route-1".into(),
        resolved_prompt_pack_id: "prompt-1".into(),
        input_context_hash: "sha256:input".into(),
        output_artifact_ref: format!("trace://{id}/output"),
        latency_ms: Some(12),
        input_tokens: Some(20),
        output_tokens: Some(30),
        reasoning_tokens: None,
        reported_total_tokens: None,
        cache_read_tokens: None,
        cache_write_tokens: None,
        estimated_cost: Some(0.0),
        streaming: false,
        finish_reason: "stop".into(),
        tool_call_count: 0,
        verification_status: "not_run".into(),
        error_class: None,
        started_at: "2026-10-10T00:00:00Z".into(),
        completed_at: Some("2026-10-10T00:00:01Z".into()),
        created_at: "2026-10-10T00:00:01Z".into(),
    }
}

fn failure_record(id: &str) -> ModelCallFailureRecord {
    ModelCallFailureRecord {
        schema_version: 1,
        model_call_id: id.into(),
        task_id: "task-1".into(),
        task_run_id: "task-run-1".into(),
        agent_role: "implementer".into(),
        provider_id: "fixture".into(),
        endpoint_id: "local://fixture".into(),
        model_id: "fixture-model".into(),
        route_decision_id: "route-1".into(),
        resolved_prompt_pack_id: "prompt-1".into(),
        started_at: "2026-10-10T00:00:00Z".into(),
        ended_at: "2026-10-10T00:00:01Z".into(),
        failure_stage: "provider_request".into(),
        failure_class: "timeout".into(),
        input_context_hash: None,
        output_artifact_ref: None,
        finish_reason: None,
        input_tokens: None,
        output_tokens: None,
        reasoning_tokens: None,
        reported_total_tokens: None,
        cache_read_tokens: None,
        cache_write_tokens: None,
        estimated_cost: None,
    }
}

#[test]
fn append_and_read_all_preserve_append_only_order() {
    let directory = TestDirectory::new();
    let file = directory.file();
    let store = ModelCallStore::open(&file).expect("store opens");

    store.append(&record("call-1")).expect("first append");
    store.append(&record("call-2")).expect("second append");

    let records = store.read_all().expect("records read");
    assert_eq!(records, vec![record("call-1"), record("call-2")]);
    let lines = fs::read_to_string(&file).expect("jsonl exists");
    assert_eq!(lines.lines().count(), 2);
}

#[test]
fn append_of_an_identical_model_call_id_is_idempotent_and_does_not_add_a_line() {
    let directory = TestDirectory::new();
    let file = directory.file();
    let store = ModelCallStore::open(&file).expect("store opens");
    let first = record("call-idempotent");

    store.append(&first).expect("first append");
    let bytes_after_first = fs::read(&file).expect("first snapshot exists");
    store.append(&first).expect("identical retry is idempotent");

    assert_eq!(
        fs::read(&file).expect("snapshot remains readable"),
        bytes_after_first
    );
    assert_eq!(store.read_all().expect("records read"), vec![first]);
}

#[test]
fn append_of_same_model_call_id_with_different_content_fails_closed_without_echoing_body() {
    let directory = TestDirectory::new();
    let file = directory.file();
    let store = ModelCallStore::open(&file).expect("store opens");
    let first = record("call-conflict");
    store.append(&first).expect("first append");
    let bytes_after_first = fs::read(&file).expect("first snapshot exists");

    let mut conflict = first.clone();
    conflict.output_artifact_ref = "trace://synthetic-private-record-body/output".into();
    let error = store
        .append(&conflict)
        .expect_err("same id with changed content must fail closed");

    assert!(error.to_string().contains("duplicate model call id"));
    assert!(!error.to_string().contains("synthetic-private-record-body"));
    assert!(!format!("{error:?}").contains("synthetic-private-record-body"));
    assert_eq!(
        fs::read(&file).expect("snapshot remains readable"),
        bytes_after_first
    );
    assert_eq!(store.read_all().expect("records read"), vec![first]);
}

#[test]
fn a_successful_append_is_visible_after_reopening_the_store() {
    let directory = TestDirectory::new();
    let file = directory.file();
    let first = record("call-durable");
    ModelCallStore::open(&file)
        .expect("store opens")
        .append(&first)
        .expect("append succeeds");

    let reopened = ModelCallStore::open(&file).expect("reopened store opens");
    assert_eq!(
        reopened.read_all().expect("reopened records read"),
        vec![first]
    );
}

#[test]
fn concurrent_stores_append_one_identical_record_only_once() {
    let directory = TestDirectory::new();
    let file = directory.file();
    let barrier = Arc::new(Barrier::new(8));
    let mut handles = Vec::new();

    for _ in 0..8 {
        let barrier = Arc::clone(&barrier);
        let file = file.clone();
        handles.push(thread::spawn(move || {
            let store = ModelCallStore::open(file).expect("store opens");
            barrier.wait();
            store
                .append(&record("call-concurrent"))
                .expect("append is serialized");
        }));
    }
    for handle in handles {
        handle.join().expect("append thread joins");
    }

    let store = ModelCallStore::open(&file).expect("store reopens");
    assert_eq!(store.read_all().expect("records read").len(), 1);
}

#[test]
fn concurrent_stores_with_same_id_and_different_content_have_one_winner() {
    let directory = TestDirectory::new();
    let file = directory.file();
    let barrier = Arc::new(Barrier::new(2));
    let mut handles = Vec::new();

    for suffix in ["a", "b"] {
        let barrier = Arc::clone(&barrier);
        let file = file.clone();
        handles.push(thread::spawn(move || {
            let store = ModelCallStore::open(file).expect("store opens");
            let mut candidate = record("call-concurrent-conflict");
            candidate.output_artifact_ref = format!("trace://conflict-{suffix}/output");
            barrier.wait();
            store.append(&candidate)
        }));
    }

    let results: Vec<_> = handles
        .into_iter()
        .map(|handle| handle.join().expect("append thread joins"))
        .collect();
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    assert_eq!(
        results
            .iter()
            .filter_map(|result| result.as_ref().err())
            .filter(|error| error.to_string().contains("duplicate model call id"))
            .count(),
        1
    );
    assert_eq!(
        ModelCallStore::open(&file)
            .expect("store reopens")
            .read_all()
            .expect("records read")
            .len(),
        1
    );
}

#[test]
fn repair_outcome_rejects_opposite_result_in_both_orders() {
    for success_first in [true, false] {
        for change_task in [false, true] {
            let directory = TestDirectory::new();
            let store = ModelCallStore::open(directory.file()).unwrap();
            let (mut success, mut failure) = repair_outcome_records();
            if success_first {
                store.append(&success).unwrap();
                store.append(&success).unwrap();
                if change_task {
                    failure.task_run_id = "other-run".into();
                }
                assert!(matches!(
                    store.append_failure(&failure),
                    Err(ModelCallStoreError::DuplicateModelCallId)
                ));
                assert_eq!(
                    store.read_sealed_history().unwrap(),
                    (vec![success], vec![])
                );
            } else {
                store.append_failure(&failure).unwrap();
                store.append_failure(&failure).unwrap();
                if change_task {
                    success.task_run_id = "other-run".into();
                }
                assert!(matches!(
                    store.append(&success),
                    Err(ModelCallStoreError::DuplicateModelCallId)
                ));
                assert_eq!(
                    store.read_sealed_history().unwrap(),
                    (vec![], vec![failure])
                );
            }
        }
    }
}

fn repair_outcome_records() -> (ModelCallRecord, ModelCallFailureRecord) {
    let root = format!("p13-{}", "0123456789abcdef".repeat(4));
    let call = format!("call-{root}-repair-step-1");
    let mut success = record(&call);
    let mut failure = failure_record(&call);
    success.task_run_id = root.clone();
    failure.task_run_id = root;
    (success, failure)
}

#[test]
fn repair_outcome_never_confirms_an_unsealed_or_duplicated_record() {
    let (success, failure) = repair_outcome_records();
    for failed in [false, true] {
        let directory = TestDirectory::new();
        let store = ModelCallStore::open(directory.file()).unwrap();
        let path = &store.storage_paths()[usize::from(failed)];
        let confirm = || {
            if failed {
                store.append_failure(&failure)
            } else {
                store.append(&success)
            }
        };
        confirm().unwrap();
        let line = fs::read(path).unwrap();
        let unsealed = line.strip_suffix(b"\n").unwrap();
        fs::write(path, unsealed).unwrap();
        assert!(matches!(
            confirm(),
            Err(ModelCallStoreError::UnterminatedRecord { line: 1 })
        ));
        assert_eq!(fs::read(path).unwrap(), unsealed);
        let repeated = line.repeat(2);
        fs::write(path, &repeated).unwrap();
        assert!(matches!(
            confirm(),
            Err(ModelCallStoreError::DuplicateModelCallId)
        ));
        assert_eq!(fs::read(path).unwrap(), repeated);
    }
}

#[test]
fn repair_outcome_concurrent_stores_allow_only_one_result() {
    let directory = TestDirectory::new();
    let first = ModelCallStore::open(directory.file()).unwrap();
    let second = ModelCallStore::open(directory.file()).unwrap();
    let (success, failure) = repair_outcome_records();
    let barrier = Arc::new(Barrier::new(2));
    let ready = Arc::clone(&barrier);
    let candidate = success.clone();
    let writer = thread::spawn(move || {
        ready.wait();
        first.append(&candidate)
    });
    barrier.wait();
    let failed = second.append_failure(&failure);
    let succeeded = writer.join().unwrap();
    let expected = match (succeeded, failed) {
        (Ok(()), Err(ModelCallStoreError::DuplicateModelCallId)) => (vec![success], vec![]),
        (Err(ModelCallStoreError::DuplicateModelCallId), Ok(())) => (vec![], vec![failure]),
        results => panic!("expected one durable outcome and one duplicate: {results:?}"),
    };
    let reopened = ModelCallStore::open(directory.file()).unwrap();
    assert_eq!(reopened.read_sealed_history().unwrap(), expected);
}

#[test]
fn repair_outcome_allows_other_calls_on_a_lookalike_task() {
    let directory = TestDirectory::new();
    let store = ModelCallStore::open(directory.file()).unwrap();
    let (repair, _) = repair_outcome_records();
    let root = &repair.task_run_id;
    let mut ordinary = record(&format!("call-{root}-step-1"));
    ordinary.task_run_id = root.clone();
    let mut other = failure_record(&format!("call-{root}-repair-step-2"));
    other.task_run_id = root.clone();
    store.append(&ordinary).unwrap();
    store.append_failure(&other).unwrap();
    store.append(&repair).unwrap();
    assert_eq!(
        store.read_sealed_history().unwrap(),
        (vec![ordinary, repair], vec![other])
    );
}

#[test]
fn read_page_returns_a_bounded_slice_of_non_blank_records() {
    let directory = TestDirectory::new();
    let file = directory.file();
    let store = ModelCallStore::open(&file).expect("store opens");

    for id in ["call-1", "call-2", "call-3", "call-4"] {
        store.append(&record(id)).expect("record appends");
    }

    assert_eq!(
        store.read_page(1, 2).expect("page reads"),
        [record("call-2"), record("call-3")]
    );
}

#[test]
fn read_page_counts_blank_lines_out_of_the_offset() {
    let directory = TestDirectory::new();
    let file = directory.file();
    let first = serde_json::to_string(&record("call-1")).expect("record encodes");
    let second = serde_json::to_string(&record("call-2")).expect("record encodes");
    let third = serde_json::to_string(&record("call-3")).expect("record encodes");
    fs::write(&file, format!("{first}\n\n \t\n{second}\n{third}\n")).expect("fixture writes");
    let store = ModelCallStore::open(&file).expect("store opens");

    assert_eq!(
        store.read_page(1, 1).expect("page reads"),
        [record("call-2")]
    );
}

#[test]
fn read_page_handles_empty_and_out_of_range_requests() {
    let directory = TestDirectory::new();
    let file = directory.file();
    let store = ModelCallStore::open(&file).expect("store opens");
    store.append(&record("call-1")).expect("record appends");

    assert!(store.read_page(0, 0).expect("empty page reads").is_empty());
    assert!(store
        .read_page(10, 2)
        .expect("out-of-range page reads")
        .is_empty());
}

#[test]
fn read_page_reports_invalid_records_before_the_requested_page() {
    let directory = TestDirectory::new();
    let file = directory.file();
    let first = serde_json::to_string(&record("call-1")).expect("record encodes");
    fs::write(&file, format!("{first}\n\nnot-json\n")).expect("fixture writes");
    let store = ModelCallStore::open(&file).expect("store opens");

    assert!(matches!(
        store
            .read_page(1, 1)
            .expect_err("invalid history must fail"),
        ModelCallStoreError::InvalidJson { line: 3, .. }
    ));
}

#[test]
fn missing_model_call_log_reads_as_empty() {
    let directory = TestDirectory::new();
    let file = directory.file();
    let store = ModelCallStore::open(&file).expect("store opens");

    assert!(store.read_all().expect("empty log reads").is_empty());
    assert!(!file.exists());
}

#[test]
fn sealed_history_rejects_either_unterminated_ledger_but_diagnostics_still_read_it() {
    for unsealed in [0, 1] {
        let directory = TestDirectory::new();
        let store = ModelCallStore::open(directory.file()).unwrap();
        let [success_path, failure_path, _, _] = store.storage_paths();
        let success = record("call-success");
        let failure = failure_record("call-failure");
        let mut rows = [
            format!("\n{}\n", serde_json::to_string(&success).unwrap()),
            format!("\n\n{}\n", serde_json::to_string(&failure).unwrap()),
        ];
        assert_eq!(rows[unsealed].pop(), Some('\n'));
        fs::write(&success_path, &rows[0]).unwrap();
        fs::write(&failure_path, &rows[1]).unwrap();

        assert_eq!(store.read_all().unwrap(), vec![success]);
        assert_eq!(store.read_failures().unwrap(), vec![failure]);
        assert!(matches!(
            store.read_sealed_history(),
            Err(ModelCallStoreError::UnterminatedRecord { line }) if line == unsealed + 2
        ));
        assert_eq!(fs::read_to_string(success_path).unwrap(), rows[0]);
        assert_eq!(fs::read_to_string(failure_path).unwrap(), rows[1]);
    }
}

#[test]
fn sealed_history_preserves_missing_empty_and_complete_ledgers() {
    let directory = TestDirectory::new();
    let store = ModelCallStore::open(directory.file()).unwrap();
    let [success_path, failure_path, _, _] = store.storage_paths();
    assert_eq!(store.read_sealed_history().unwrap(), (vec![], vec![]));
    assert!(!success_path.exists());
    assert!(!failure_path.exists());

    let failure = failure_record("call-failure");
    store.append_failure(&failure).unwrap();
    let failure_only = (vec![], vec![failure]);
    assert_eq!(store.read_sealed_history().unwrap(), failure_only);
    assert!(!success_path.exists());
    fs::write(&success_path, b"").unwrap();
    assert_eq!(store.read_sealed_history().unwrap(), failure_only);

    let success = record("call-success");
    store.append(&success).unwrap();
    let both = (vec![success], failure_only.1);
    assert_eq!(store.read_sealed_history().unwrap(), both);
}

#[test]
fn malformed_json_reports_the_one_based_line_number() {
    let directory = TestDirectory::new();
    let file = directory.file();
    let first_line = serde_json::to_string(&record("call-1")).expect("record encodes");
    fs::write(&file, format!("{first_line}\nnot-json\n")).expect("fixture writes");
    let store = ModelCallStore::open(&file).expect("store opens");

    let error = store.read_all().expect_err("malformed line must fail");
    assert!(matches!(
        error,
        ModelCallStoreError::InvalidJson { line: 2, .. }
    ));
}

#[test]
fn append_accepts_a_record_with_the_secret_free_field_schema() {
    let directory = TestDirectory::new();
    let file = directory.file();
    let store = ModelCallStore::open(&file).expect("store opens");
    let safe = record("call-safe");
    safe.validate_secret_free().expect("fixture is secret-free");

    store.append(&safe).expect("safe record appends");
    assert_eq!(store.read_all().expect("safe record reads").len(), 1);
}

#[test]
fn unknown_authentication_fields_are_rejected_on_deserialization_and_read() {
    let directory = TestDirectory::new();
    let file = directory.file();
    let store = ModelCallStore::open(&file).expect("store opens");
    for field in [
        "api_key",
        "authorization",
        "credential",
        "auth_ref",
        "token",
    ] {
        let mut value = serde_json::to_value(record("call-1")).expect("record encodes");
        value[field] = serde_json::Value::String("synthetic-fixture-only".into());
        assert!(serde_json::from_value::<ModelCallRecord>(value.clone()).is_err());
        fs::write(&file, format!("{value}\n")).expect("fixture writes");
        assert!(matches!(
            store.read_all().expect_err("unknown field must fail"),
            ModelCallStoreError::InvalidJson { line: 1, .. }
        ));
    }
}

#[test]
fn blank_lines_are_skipped_without_changing_error_line_numbers() {
    let directory = TestDirectory::new();
    let file = directory.file();
    let first_line = serde_json::to_string(&record("call-1")).expect("record encodes");
    fs::write(&file, format!("\n{first_line}\n \t\n")).expect("fixture writes");
    let store = ModelCallStore::open(&file).expect("store opens");
    assert_eq!(
        store.read_all().expect("blank lines skipped"),
        [record("call-1")]
    );

    fs::write(&file, format!("\n{first_line}\n \t\nnot-json\n")).expect("malformed fixture writes");
    assert!(matches!(
        store.read_all().expect_err("malformed line must fail"),
        ModelCallStoreError::InvalidJson { line: 4, .. }
    ));
}

#[test]
fn a_directory_as_log_target_returns_io_errors_for_append_and_read() {
    let directory = TestDirectory::new();
    let store = ModelCallStore::open(&directory.path).expect("store opens");
    assert!(matches!(
        store
            .append(&record("call-1"))
            .expect_err("directory cannot be appended"),
        ModelCallStoreError::Io(_)
    ));
    assert!(matches!(
        store
            .read_all()
            .expect_err("directory cannot be read as log"),
        ModelCallStoreError::Io(_)
    ));
}

#[test]
fn a_file_as_parent_returns_an_io_error_on_open() {
    let directory = TestDirectory::new();
    let parent_file = directory.path.join("not-a-directory");
    fs::write(&parent_file, "fixture").expect("parent fixture writes");
    assert!(matches!(
        ModelCallStore::open(parent_file.join("model-calls.jsonl"))
            .expect_err("file cannot be a parent directory"),
        ModelCallStoreError::Io(_)
    ));
}

#[test]
fn test_directories_are_unique_and_cleaned_on_drop() {
    let first = TestDirectory::new();
    let second = TestDirectory::new();
    assert_ne!(first.path, second.path);
    let path = first.path.clone();
    fs::write(first.file(), "fixture").expect("cleanup fixture writes");
    drop(first);
    assert!(!path.exists());
}

#[test]
fn test_directory_is_cleaned_during_panic_unwinding() {
    let directory = TestDirectory::new();
    let path = directory.path.clone();
    fs::write(directory.file(), "fixture").expect("cleanup fixture writes");
    let result = std::panic::catch_unwind(move || {
        let _owned_directory = directory;
        panic!("synthetic test panic");
    });
    assert!(result.is_err());
    assert!(!path.exists());
}

fn assert_invalid_cost_does_not_create_or_change_log(cost: f64) {
    let directory = TestDirectory::new();
    let file = directory.file();
    let store = ModelCallStore::open(&file).expect("store opens");
    let mut invalid = record("call-invalid");
    invalid.estimated_cost = Some(cost);

    let error = store.append(&invalid).expect_err("invalid cost must fail");
    assert!(error.to_string().contains("invalid model call contract"));
    assert!(matches!(error, ModelCallStoreError::InvalidContract(_)));
    assert!(!file.exists(), "invalid append must not create a log");

    store.append(&record("call-1")).expect("valid append");
    let bytes_before = fs::read(&file).expect("read original bytes");
    store.append(&invalid).expect_err("invalid cost must fail");
    assert_eq!(fs::read(&file).expect("read unchanged bytes"), bytes_before);
}

#[test]
fn append_rejects_negative_cost_without_creating_or_changing_log() {
    assert_invalid_cost_does_not_create_or_change_log(-1.0);
}

#[test]
fn append_rejects_nan_cost_without_creating_or_changing_log() {
    assert_invalid_cost_does_not_create_or_change_log(f64::NAN);
}

#[test]
fn append_rejects_infinite_cost_without_creating_or_changing_log() {
    assert_invalid_cost_does_not_create_or_change_log(f64::INFINITY);
}

#[test]
fn append_rejects_negative_infinite_cost_without_creating_or_changing_log() {
    assert_invalid_cost_does_not_create_or_change_log(f64::NEG_INFINITY);
}

#[test]
fn append_rejects_blank_identity_without_creating_log() {
    let directory = TestDirectory::new();
    let file = directory.file();
    let store = ModelCallStore::open(&file).expect("store opens");
    let mut invalid = record("call-invalid");
    invalid.task_run_id = " \t".into();
    let error = store
        .append(&invalid)
        .expect_err("blank identity must fail");
    assert!(error.to_string().contains("invalid model call contract"));
    assert!(matches!(error, ModelCallStoreError::InvalidContract(_)));
    assert!(!file.exists());
}

#[test]
fn read_rejects_invalid_identity_or_cost_with_actual_line_and_no_record_text() {
    let directory = TestDirectory::new();
    let file = directory.file();
    let store = ModelCallStore::open(&file).expect("store opens");
    let first_line = serde_json::to_string(&record("call-1")).expect("record encodes");
    for (field, invalid_value) in [
        ("task_id", serde_json::json!(" \t")),
        ("estimated_cost", serde_json::json!(-1.0)),
    ] {
        let mut value =
            serde_json::to_value(record("synthetic-private-marker")).expect("record becomes JSON");
        value[field] = invalid_value;
        fs::write(&file, format!("{first_line}\n\n{value}\n")).expect("fixture writes");
        let error = store.read_all().expect_err("invalid contract must fail");
        let message = error.to_string();
        assert!(message.contains("invalid model call contract"));
        assert!(message.contains("line 3"));
        assert!(!message.contains("synthetic-private-marker"));
        assert!(!format!("{error:?}").contains("synthetic-private-marker"));
        assert!(matches!(
            error,
            ModelCallStoreError::InvalidContractAtLine { line: 3, .. }
        ));
    }
}

#[test]
fn both_ledgers_preserve_reported_totals_and_read_legacy_rows() {
    let directory = TestDirectory::new();
    let file = directory.file();
    let failure_file = file.with_extension("failures.jsonl");
    let legacy = record("legacy-ok");
    let legacy_failure = failure_record("legacy-failed");
    steerbox::audit_store::append_jsonl(&file, &legacy).unwrap();
    steerbox::audit_store::append_jsonl(&failure_file, &legacy_failure).unwrap();
    for path in [&file, &failure_file] {
        assert!(!fs::read_to_string(path)
            .unwrap()
            .contains("reported_total_tokens"));
    }

    let mut success = record("new-ok");
    success.reported_total_tokens = Some(50);
    let mut failure = failure_record("new-failed");
    failure.input_tokens = Some(20);
    failure.output_tokens = Some(30);
    failure.reported_total_tokens = Some(99);
    let store = ModelCallStore::open(&file).unwrap();
    store.append(&success).unwrap();
    store.append_failure(&failure).unwrap();
    let reopened = ModelCallStore::open(&file).unwrap();
    assert_eq!(reopened.read_all().unwrap(), vec![legacy, success]);
    assert_eq!(
        reopened.read_failures().unwrap(),
        vec![legacy_failure, failure]
    );
}

#[test]
fn failure_append_and_read_use_a_separate_jsonl_without_changing_success_records() {
    let directory = TestDirectory::new();
    let file = directory.file();
    let failure_file = file.with_extension("failures.jsonl");
    let store = ModelCallStore::open(&file).expect("store opens");
    let failure = failure_record("call-failure-1");

    store
        .append(&record("call-success-1"))
        .expect("success record appends");
    store
        .append_failure(&failure)
        .expect("failure record appends");

    assert_eq!(
        store.read_all().expect("success records read"),
        vec![record("call-success-1")]
    );
    assert_eq!(
        store.read_failures().expect("failure records read"),
        vec![failure]
    );
    assert!(file.exists());
    assert!(failure_file.exists());
}

#[test]
fn failure_append_is_idempotent_and_rejects_conflicting_duplicate_ids() {
    let directory = TestDirectory::new();
    let file = directory.file();
    let failure_file = file.with_extension("failures.jsonl");
    let store = ModelCallStore::open(&file).expect("store opens");
    let failure = failure_record("call-failure-duplicate");

    store
        .append_failure(&failure)
        .expect("first failure appends");
    let bytes_after_first = fs::read(&failure_file).expect("failure log exists");
    store
        .append_failure(&failure)
        .expect("identical failure retry is idempotent");
    assert_eq!(
        fs::read(&failure_file).expect("failure log rereads"),
        bytes_after_first
    );

    let mut conflict = failure.clone();
    conflict.failure_class = "transport".into();
    assert!(matches!(
        store
            .append_failure(&conflict)
            .expect_err("conflicting failure ID must fail"),
        ModelCallStoreError::DuplicateModelCallId
    ));
}

#[test]
fn read_failures_reports_physical_json_line_without_echoing_sensitive_text() {
    let directory = TestDirectory::new();
    let file = directory.file();
    let failure_file = file.with_extension("failures.jsonl");
    let store = ModelCallStore::open(&file).expect("store opens");
    fs::write(
        &failure_file,
        "\nnot-json\n{\"failure_class\":\"password=synthetic-secret\"}\n",
    )
    .expect("failure fixture writes");

    let error = store
        .read_failures()
        .expect_err("invalid failure JSON must fail");
    assert!(matches!(
        error,
        ModelCallStoreError::InvalidJson { line: 2, .. }
    ));
    assert!(!error.to_string().contains("synthetic-secret"));
}

#[test]
fn read_failures_reports_invalid_contract_at_physical_line() {
    let directory = TestDirectory::new();
    let file = directory.file();
    let failure_file = file.with_extension("failures.jsonl");
    let store = ModelCallStore::open(&file).expect("store opens");
    let valid =
        serde_json::to_string(&failure_record("call-failure-valid")).expect("failure serializes");
    let mut invalid = serde_json::to_value(failure_record("call-failure-invalid")).unwrap();
    invalid["failure_class"] = serde_json::json!("provider said password=synthetic-secret");
    fs::write(
        &failure_file,
        format!(
            "{valid}\n{}\n",
            serde_json::to_string(&invalid).expect("invalid failure serializes")
        ),
    )
    .expect("failure fixture writes");

    let error = store
        .read_failures()
        .expect_err("invalid failure contract must fail");
    assert!(matches!(
        error,
        ModelCallStoreError::InvalidContractAtLine { line: 2, .. }
    ));
    assert!(!error.to_string().contains("synthetic-secret"));
}
