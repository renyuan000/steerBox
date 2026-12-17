#![cfg(unix)]

use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{symlink, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::json;
use steerbox::domain::EventEnvelope;
use steerbox::reflection_summary::{
    query_failure_reflection_summary, ReflectionQueryResult, ReflectionSummaryError,
};
use steerbox::runtime_config::RuntimeConfig;

const GOAL: &str = "reflection-query-goal";
const LOOP: &str = "reflection-query-loop";
const TASK: &str = "reflection-query-task";
const PROBE_CONFIG: &str = "STEERBOX_REFLECTION_QUERY_PROBE_CONFIG";
const PROBE_KIND: &str = "STEERBOX_REFLECTION_QUERY_PROBE_KIND";
const CONFIG_BYTES: usize = 2 * 1024 * 1024;
const LOG_BYTES: usize = 16 * 1024 * 1024;
const LINE_BYTES: usize = 1024 * 1024;
const LOG_RECORDS: u64 = 10_000;

#[derive(Debug, PartialEq, Eq)]
struct Entry {
    kind: u8,
    inode: u64,
    mode: u32,
    links: u64,
    modified: (i64, i64),
    changed: (i64, i64),
    bytes: Vec<u8>,
}

fn snapshot(root: &Path) -> BTreeMap<PathBuf, Entry> {
    let mut entries = BTreeMap::new();
    let mut pending = vec![root.to_owned()];
    while let Some(path) = pending.pop() {
        let metadata = fs::symlink_metadata(&path).unwrap();
        let file_type = metadata.file_type();
        let (kind, bytes) = if file_type.is_symlink() {
            (
                3,
                fs::read_link(&path)
                    .unwrap()
                    .as_os_str()
                    .as_bytes()
                    .to_vec(),
            )
        } else if file_type.is_dir() {
            pending.extend(
                fs::read_dir(&path)
                    .unwrap()
                    .map(|entry| entry.unwrap().path()),
            );
            (2, Vec::new())
        } else if file_type.is_file() {
            (1, fs::read(&path).unwrap())
        } else {
            (4, Vec::new())
        };
        entries.insert(
            path,
            Entry {
                kind,
                inode: metadata.ino(),
                mode: metadata.mode(),
                links: metadata.nlink(),
                modified: (metadata.mtime(), metadata.mtime_nsec()),
                changed: (metadata.ctime(), metadata.ctime_nsec()),
                bytes,
            },
        );
    }
    entries
}

struct Fixture {
    _root: tempfile::TempDir,
    config: RuntimeConfig,
    config_path: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        fs::create_dir_all("/temp/steerbox").unwrap();
        let root = tempfile::Builder::new()
            .prefix("reflection-query-")
            .tempdir_in("/temp/steerbox")
            .unwrap();
        let project = root.path().file_name().unwrap().to_str().unwrap();
        let config = RuntimeConfig::default_for_project(project).unwrap();
        let config_path = root.path().join("query-config.json");
        config.write_json(&config_path).unwrap();
        Self {
            _root: root,
            config,
            config_path,
        }
    }

    fn query(&self) -> Result<ReflectionQueryResult, ReflectionSummaryError> {
        query_failure_reflection_summary(&self.config_path, GOAL, LOOP, TASK)
    }

    fn events_path(&self) -> PathBuf {
        self.config.events_path()
    }

    fn write_log(&self, bytes: &[u8]) {
        let path = self.events_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    fn cli(&self, ids: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_steerbox"));
        command
            .env_clear()
            .current_dir(self._root.path())
            .args(["execution", "reflection"])
            .arg(&self.config_path)
            .args(ids);
        bounded_output(&mut command)
    }

    fn assert_unavailable(&self) {
        let before = snapshot(self._root.path());
        assert_eq!(
            self.query(),
            Err(ReflectionSummaryError::HistoryUnavailable)
        );
        assert_cli_error(
            self.cli(&[GOAL, LOOP, TASK]),
            "reflection history unavailable or incomplete",
        );
        assert_eq!(snapshot(self._root.path()), before);
    }

    fn assert_not_found(&self) {
        let before = snapshot(self._root.path());
        assert_eq!(self.query(), Ok(ReflectionQueryResult::ExecutionNotFound));
        assert_eq!(
            cli_result(self.cli(&[GOAL, LOOP, TASK])),
            ReflectionQueryResult::ExecutionNotFound
        );
        assert_eq!(snapshot(self._root.path()), before);
    }
}

fn event(sequence: u64) -> EventEnvelope {
    let mut event = EventEnvelope::new(
        "loop_run",
        format!("synthetic-reflection-event-{sequence}"),
        "synthetic_observation",
        LOOP,
        LOOP,
        json!({"synthetic": true}),
    )
    .unwrap();
    event.sequence_no = Some(sequence);
    event.project_id = Some("synthetic-reflection-project".into());
    event.goal_id = Some(GOAL.into());
    event.loop_run_id = Some(LOOP.into());
    event.task_run_id = Some(TASK.into());
    event.occurred_at = "2026-12-17T00:00:00Z".into();
    event.recorded_at = event.occurred_at.clone();
    event
}

fn event_line(sequence: u64) -> Vec<u8> {
    let mut line = serde_json::to_vec(&event(sequence)).unwrap();
    line.push(b'\n');
    line
}

fn padded_line(sequence: u64, bytes: usize) -> Vec<u8> {
    let mut line = serde_json::to_vec(&event(sequence)).unwrap();
    assert!(line.len() < bytes);
    line.resize(bytes - 1, b' ');
    line.push(b'\n');
    line
}

fn cli_result(output: Output) -> ReflectionQueryResult {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    serde_json::from_slice(&output.stdout).unwrap()
}

fn assert_cli_error(output: Output, message: &str) {
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(
        stderr.lines().next(),
        Some(format!("steerbox: {message}").as_str())
    );
    for marker in ["reflection-query-", "synthetic-invalid", "synthetic-target"] {
        assert!(
            !stderr.contains(marker),
            "CLI echoed a fixture path or input"
        );
    }
}

fn invoke_probe(config_path: &Path, kind: &str) -> Output {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "reflection_query_path_probe", "--nocapture"])
        .env_clear()
        .env(PROBE_CONFIG, config_path)
        .env(PROBE_KIND, kind);
    bounded_output(&mut command)
}

fn bounded_output(command: &mut Command) -> Output {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Usage text can fill the stderr pipe before the child exits.
    let mut stderr = child.stderr.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        stderr.read_to_end(&mut bytes).unwrap();
        bytes
    });
    let started = Instant::now();
    loop {
        if child.try_wait().unwrap().is_some() {
            let mut output = child.wait_with_output().unwrap();
            output.stderr = reader.join().unwrap();
            return output;
        }
        if started.elapsed() >= Duration::from_secs(3) {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
            panic!("reflection query subprocess exceeded its three-second deadline");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn make_fifo(path: &Path) {
    let path = CString::new(path.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
}

#[test]
fn reflection_query_path_probe() {
    let (Some(config), Some(kind)) = (std::env::var_os(PROBE_CONFIG), std::env::var_os(PROBE_KIND))
    else {
        return;
    };
    let config = PathBuf::from(config);
    let kind = kind.to_string_lossy();
    let result = query_failure_reflection_summary(&config, GOAL, LOOP, TASK);
    assert_eq!(
        result,
        Err(ReflectionSummaryError::HistoryUnavailable),
        "{kind}"
    );
    println!("checked-path-{kind}");
}

#[test]
fn missing_and_empty_history_have_distinct_results_without_mutation() {
    let fixture = Fixture::new();
    fixture.assert_unavailable();
    assert!(!fixture.events_path().parent().unwrap().exists());

    fs::create_dir(fixture.events_path().parent().unwrap()).unwrap();
    fixture.assert_unavailable();
    assert!(!fixture.events_path().exists());

    fixture.write_log(b"");
    fixture.assert_not_found();
}

#[test]
fn config_invalid_and_over_limit_are_history_unavailable() {
    let fixture = Fixture::new();
    fixture.write_log(b"");
    let valid = fs::read(&fixture.config_path).unwrap();
    fs::write(&fixture.config_path, b"{invalid-json").unwrap();
    fixture.assert_unavailable();

    let mut invalid = serde_json::to_value(&fixture.config).unwrap();
    invalid["data_root"] = json!(fixture._root.path().join("foreign-project"));
    fs::write(&fixture.config_path, serde_json::to_vec(&invalid).unwrap()).unwrap();
    fixture.assert_unavailable();

    fs::write(&fixture.config_path, [0xff, b'\n']).unwrap();
    fixture.assert_unavailable();
    fs::remove_file(&fixture.config_path).unwrap();
    fixture.assert_unavailable();

    // Valid JSON plus whitespace isolates the byte cap from JSON validation.
    let mut padded = valid;
    padded.resize(CONFIG_BYTES - 1, b' ');
    fs::write(&fixture.config_path, &padded).unwrap();
    fixture.assert_not_found();
    for size in [CONFIG_BYTES, CONFIG_BYTES + 1] {
        padded.resize(size, b' ');
        fs::write(&fixture.config_path, &padded).unwrap();
        fixture.assert_unavailable();
    }
}

#[test]
fn log_total_byte_limit_rejects_a_valid_sealed_history() {
    let fixture = Fixture::new();
    // Each record stays below the line cap and the count stays below 10,000.
    let mut bytes = Vec::with_capacity(LOG_BYTES + 1);
    for sequence in 1..=32 {
        let size = LINE_BYTES / 2 - usize::from(sequence == 32);
        bytes.extend_from_slice(&padded_line(sequence, size));
    }
    assert_eq!(bytes.len(), LOG_BYTES - 1);
    fixture.write_log(&bytes);
    fixture.assert_not_found();
    for size in [LOG_BYTES, LOG_BYTES + 1] {
        bytes.push(b'\n');
        assert_eq!(bytes.len(), size);
        fixture.write_log(&bytes);
        fixture.assert_unavailable();
    }
}

#[test]
fn log_line_limit_includes_the_newline() {
    let fixture = Fixture::new();
    fixture.write_log(&padded_line(1, LINE_BYTES));
    fixture.assert_not_found();
    fixture.write_log(&padded_line(1, LINE_BYTES + 1));
    fixture.assert_unavailable();
}

#[test]
fn log_record_limit_counts_valid_contiguous_records() {
    let fixture = Fixture::new();
    let line = event_line(1);
    let mut too_many_records = Vec::with_capacity(line.len() * 10_001);
    for sequence in 1..=LOG_RECORDS {
        too_many_records.extend_from_slice(&event_line(sequence));
    }
    fixture.write_log(&too_many_records);
    fixture.assert_not_found();
    too_many_records.extend_from_slice(&event_line(LOG_RECORDS + 1));
    assert!(too_many_records.len() < LOG_BYTES);
    fixture.write_log(&too_many_records);
    fixture.assert_unavailable();
}

#[test]
fn unsealed_tail_and_sequence_gap_are_unavailable() {
    let fixture = Fixture::new();
    let mut unsealed = serde_json::to_vec(&event(1)).unwrap();
    fixture.write_log(&unsealed);
    fixture.assert_unavailable();
    unsealed.push(b'\n');
    fixture.write_log(&unsealed);
    fixture.assert_not_found();

    let mut gap = event_line(1);
    gap.extend_from_slice(&event_line(3));
    fixture.write_log(&gap);
    fixture.assert_unavailable();

    let mut corrupt = event_line(1);
    corrupt.extend_from_slice(b"{synthetic-invalid-json}\n");
    fixture.write_log(&corrupt);
    fixture.assert_unavailable();
    fixture.write_log(&[0xff, b'\n']);
    fixture.assert_unavailable();
}

fn install_unsafe_path(root: &Path, path: &Path, kind: &str, contents: &[u8]) {
    let parent = path.parent().unwrap();
    fs::create_dir_all(parent).unwrap();
    let target = root.join("synthetic-target");
    if kind == "parent_symlink" {
        fs::create_dir(&target).unwrap();
        fs::write(target.join(path.file_name().unwrap()), contents).unwrap();
        fs::remove_dir(parent).unwrap();
        symlink(&target, parent).unwrap();
        return;
    }
    fs::write(&target, contents).unwrap();
    match kind {
        "leaf_symlink" => symlink(&target, path).unwrap(),
        "dangling_leaf" => symlink(root.join("missing-target"), path).unwrap(),
        "hardlink" => fs::hard_link(&target, path).unwrap(),
        "fifo" => make_fifo(path),
        "directory" => {
            fs::create_dir(path).unwrap();
            fs::write(path.join("marker"), b"synthetic-marker").unwrap();
        }
        _ => panic!("unsupported path kind"),
    }
}

fn unsafe_paths_rejected(config_path: bool) {
    for kind in [
        "parent_symlink",
        "leaf_symlink",
        "dangling_leaf",
        "hardlink",
        "fifo",
        "directory",
    ] {
        let mut fixture = Fixture::new();
        let (path, bytes) = if config_path {
            fixture.write_log(b"");
            let bytes = fs::read(&fixture.config_path).unwrap();
            fixture.config_path = fixture._root.path().join("config-parent/config.json");
            (fixture.config_path.clone(), bytes)
        } else {
            (fixture.events_path(), Vec::new())
        };
        install_unsafe_path(fixture._root.path(), &path, kind, &bytes);
        let before = snapshot(fixture._root.path());
        let output = invoke_probe(&fixture.config_path, kind);
        assert!(
            output.status.success()
                && String::from_utf8_lossy(&output.stdout)
                    .contains(&format!("checked-path-{kind}")),
            "{kind}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(snapshot(fixture._root.path()), before, "{kind}");
        assert_cli_error(
            fixture.cli(&[GOAL, LOOP, TASK]),
            "reflection history unavailable or incomplete",
        );
        assert_eq!(snapshot(fixture._root.path()), before, "CLI {kind}");
    }
}

#[test]
fn unsafe_history_paths_are_rejected_without_blocking_or_mutation() {
    unsafe_paths_rejected(false);
}

#[test]
fn unsafe_config_paths_are_rejected_without_blocking_or_mutation() {
    unsafe_paths_rejected(true);
}

#[test]
fn cli_rejects_extra_and_invalid_identity_arguments() {
    let fixture = Fixture::new();
    let before = snapshot(fixture._root.path());
    for ids in [
        vec![],
        vec![GOAL],
        vec![GOAL, LOOP],
        vec![GOAL, LOOP, TASK, "extra"],
    ] {
        assert_cli_error(fixture.cli(&ids), "invalid execution reflection arguments");
        assert_eq!(snapshot(fixture._root.path()), before);
    }

    for invalid in [
        "".to_owned(),
        "../synthetic-invalid".into(),
        "synthetic\ninvalid".into(),
        "x".repeat(129),
    ] {
        for index in 0..3 {
            let mut ids = [GOAL, LOOP, TASK];
            ids[index] = &invalid;
            assert_eq!(
                query_failure_reflection_summary(&fixture.config_path, ids[0], ids[1], ids[2]),
                Err(ReflectionSummaryError::InvalidRequestedIdentity)
            );
            assert_cli_error(fixture.cli(&ids), "requested scope has an invalid identity");
            assert_eq!(snapshot(fixture._root.path()), before);
        }
    }
    assert!(!fixture.events_path().exists());
}

#[test]
fn successful_api_and_cli_reads_preserve_bytes_metadata_and_directory_entries() {
    let fixture = Fixture::new();
    for terminal in [None, Some("loop_completed"), Some("loop_failed")] {
        let mut start = event(1);
        start.event_type = "loop_started".into();
        start.project_id = Some(fixture.config.project_ref.clone());
        start.attempt_id = Some("synthetic-initial-attempt".into());
        start.payload = json!({"status": "running"});
        let mut bytes = serde_json::to_vec(&start).unwrap();
        bytes.push(b'\n');
        if let Some(kind) = terminal {
            let mut end = start;
            end.event_id = "synthetic-reflection-terminal".into();
            end.sequence_no = Some(2);
            end.event_type = kind.into();
            end.payload =
                json!({"status": if kind == "loop_failed" { "failed" } else { "completed" }});
            serde_json::to_writer(&mut bytes, &end).unwrap();
            bytes.push(b'\n');
        }
        fixture.write_log(&bytes);
        let before = snapshot(fixture._root.path());
        let result = fixture.query().unwrap();
        if terminal == Some("loop_failed") {
            assert!(matches!(&result, ReflectionQueryResult::Summary(_)));
        } else {
            assert_eq!(result, ReflectionQueryResult::NoFailureSummary);
        }
        assert_eq!(snapshot(fixture._root.path()), before);
        assert_eq!(cli_result(fixture.cli(&[GOAL, LOOP, TASK])), result);
        assert_eq!(snapshot(fixture._root.path()), before);
    }
}
