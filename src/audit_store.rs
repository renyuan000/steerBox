use crate::redaction::Redactor;
use crate::tool_registry::{SideEffectClass, SideEffectDisposition};
use serde::{Deserialize, Serialize};
#[cfg(test)]
use std::fs;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;
use thiserror::Error;

mod safe_file;
pub(crate) use safe_file::AuditParent;

/// A duplicate descriptor (including one inherited before exec) can outlive
/// the critical section. Only the acquiring process may release the lock.
#[derive(Debug)]
pub(crate) struct AuditLock {
    file: File,
    owner: u32,
}

impl AuditLock {
    pub(crate) fn from_locked(file: File) -> Self {
        Self {
            file,
            owner: std::process::id(),
        }
    }

    pub(crate) fn file(&self) -> &File {
        &self.file
    }
}

impl Drop for AuditLock {
    fn drop(&mut self) {
        if self.owner == std::process::id() {
            let _ = self.file.unlock();
        }
    }
}

#[cfg(all(test, unix))]
mod run_summary_tests;

#[derive(Debug, Error)]
pub enum AuditStoreError {
    #[error("audit store I/O failed: {message}")]
    Io { message: String },
    #[error("audit record JSON is invalid at line {line}: {message}")]
    InvalidJson { line: usize, message: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TraceRecord {
    pub trace_id: String,
    pub goal_id: Option<String>,
    pub loop_run_id: Option<String>,
    pub step_id: Option<String>,
    pub kind: String,
    pub summary: String,
    pub occurred_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CheckpointMetadata {
    pub checkpoint_id: String,
    pub goal_id: String,
    pub loop_run_id: String,
    pub step_id: Option<String>,
    pub files: Vec<String>,
    pub diff_boundary: String,
    pub recoverability: String,
    pub side_effect_refs: Vec<String>,
    pub created_at: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct CheckpointWithIntent {
    #[serde(flatten)]
    pub checkpoint: CheckpointMetadata,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_after_hash: Option<String>,
}

pub(crate) const WORKSPACE_WRITE_UNCERTAIN: &str = "write_uncertain_local_workspace_escalate";

/// A recovery recommendation derived only from recorded checkpoint metadata.
/// This does not prove current workspace contents or authorize or perform a restore.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryAction {
    NoAction,
    RestoreRequired,
    ManualIntervention,
}

impl std::fmt::Display for RecoveryAction {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let label = match self {
            Self::NoAction => "no_action",
            Self::RestoreRequired => "restore_required",
            Self::ManualIntervention => "manual_intervention",
        };
        formatter.write_str(label)
    }
}

/// A read-only interpretation of a checkpoint's recorded hashes and recovery status.
/// No workspace files are read, rehashed, or restored, and no restore snapshot is validated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoveryCheckpoint {
    pub metadata: CheckpointMetadata,
    pub before_hash: Option<String>,
    pub after_hash: Option<String>,
    pub action: RecoveryAction,
    hash_metadata_consistent: bool,
}

impl RecoveryCheckpoint {
    pub fn from_metadata(metadata: CheckpointMetadata) -> Self {
        let parsed = parse_hash_boundary(&metadata.diff_boundary);
        let hash_metadata_consistent =
            parsed.consistent && (!parsed.explicit_no_workspace_write || metadata.files.is_empty());
        let action = if !hash_metadata_consistent
            || metadata.recoverability == WORKSPACE_WRITE_UNCERTAIN
        {
            RecoveryAction::ManualIntervention
        } else if parsed.explicit_no_workspace_write || parsed.before_hash == parsed.after_hash {
            RecoveryAction::NoAction
        } else {
            match metadata.recoverability.as_str() {
                "write_failed_local_workspace_restore_or_escalate"
                | "verification_failed_local_workspace_restore_or_escalate" => {
                    RecoveryAction::RestoreRequired
                }
                "verified_local_workspace_restore_or_escalate" => RecoveryAction::NoAction,
                _ => RecoveryAction::ManualIntervention,
            }
        };
        Self {
            metadata,
            before_hash: parsed.before_hash,
            after_hash: parsed.after_hash,
            action,
            hash_metadata_consistent,
        }
    }

    /// Whether the recorded boundary has valid, unambiguous SHA-256 metadata,
    /// or a recognized no-write marker with an empty file list.
    /// This does not compare the recorded hashes with the current workspace.
    pub fn hash_metadata_consistent(&self) -> bool {
        self.hash_metadata_consistent
    }
}

#[derive(Debug, Default)]
struct ParsedHashBoundary {
    before_hash: Option<String>,
    after_hash: Option<String>,
    consistent: bool,
    explicit_no_workspace_write: bool,
}

fn parse_hash_boundary(diff_boundary: &str) -> ParsedHashBoundary {
    if diff_boundary.trim() == "no_workspace_write_fixture_loop"
        || diff_boundary.trim() == "no_workspace_write"
    {
        return ParsedHashBoundary {
            consistent: true,
            explicit_no_workspace_write: true,
            ..ParsedHashBoundary::default()
        };
    }

    let mut before_hash = None;
    let mut after_hash = None;
    let mut malformed = false;
    for component in diff_boundary.split(';') {
        let Some((key, value)) = component.split_once('=') else {
            malformed = true;
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "before" if before_hash.is_none() && is_sha256_hash(value) => {
                before_hash = Some(value.to_owned());
            }
            "after" if after_hash.is_none() && is_sha256_hash(value) => {
                after_hash = Some(value.to_owned());
            }
            _ => malformed = true,
        }
    }
    ParsedHashBoundary {
        consistent: !malformed && before_hash.is_some() && after_hash.is_some(),
        before_hash,
        after_hash,
        explicit_no_workspace_write: false,
    }
}

fn is_sha256_hash(value: &str) -> bool {
    value.strip_prefix("sha256:").is_some_and(|digest| {
        digest.len() == 64
            && digest
                .chars()
                .all(|character| character.is_ascii_hexdigit())
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SideEffectRecord {
    pub side_effect_id: String,
    pub goal_id: String,
    pub loop_run_id: String,
    pub tool_id: String,
    pub class: String,
    pub status: String,
    pub summary: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SideEffectAuditStatus {
    Planned,
    Started,
    Completed,
    Failed,
    Blocked,
    Uncertain,
    Unknown,
}

impl std::fmt::Display for SideEffectAuditStatus {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let label = match self {
            Self::Planned => "planned",
            Self::Started => "started",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Blocked => "blocked",
            Self::Uncertain => "uncertain",
            Self::Unknown => "unknown",
        };
        formatter.write_str(label)
    }
}

impl SideEffectAuditStatus {
    pub(crate) fn from_audit_label(label: &str) -> Self {
        match label.trim().to_ascii_lowercase().as_str() {
            "planned" => SideEffectAuditStatus::Planned,
            "started" => SideEffectAuditStatus::Started,
            "completed" => SideEffectAuditStatus::Completed,
            "failed" | "verification_failed" => SideEffectAuditStatus::Failed,
            "blocked" => SideEffectAuditStatus::Blocked,
            "uncertain" | "side_effect_uncertain" => SideEffectAuditStatus::Uncertain,
            _ => SideEffectAuditStatus::Unknown,
        }
    }
}

impl SideEffectRecord {
    pub fn disposition(&self) -> SideEffectDisposition {
        SideEffectClass::from_audit_label(&self.class).disposition()
    }

    pub fn audit_status(&self) -> SideEffectAuditStatus {
        SideEffectAuditStatus::from_audit_label(&self.status)
    }

    pub fn automatic_execution_allowed(&self) -> bool {
        SideEffectClass::from_audit_label(&self.class).automatic_execution_allowed()
            && !matches!(
                self.audit_status(),
                SideEffectAuditStatus::Unknown | SideEffectAuditStatus::Uncertain
            )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunSummary {
    pub schema_version: u32,
    pub project_id: String,
    pub goal_id: String,
    pub loop_run_id: String,
    pub task_run_id: String,
    pub final_status: String,
    pub step_ids: Vec<String>,
    pub file_changes: Vec<String>,
    pub verification_status: String,
    pub event_ids: Vec<String>,
    pub verification_event_ids: Vec<String>,
    pub trace_ids: Vec<String>,
    pub checkpoint_ids: Vec<String>,
    pub side_effect_ids: Vec<String>,
    pub event_count: usize,
    pub generated_at: String,
}

impl RunSummary {
    /// Overwrite in place through a validated fd, then sync file and parent.
    /// Failure may leave empty, partial or complete new bytes; there is no
    /// atomic replacement, rollback, concurrency lock or automatic retry.
    pub fn write_json(&self, path: impl AsRef<Path>) -> Result<(), AuditStoreError> {
        self.write_json_with_io(path.as_ref(), &mut SummaryDisk)
    }

    fn write_json_with_io(
        &self,
        path: &Path,
        io: &mut impl SummaryIo,
    ) -> Result<(), AuditStoreError> {
        let encoded =
            serde_json::to_vec_pretty(self).map_err(|error| AuditStoreError::InvalidJson {
                line: 0,
                message: error.to_string(),
            })?;
        let parent = AuditParent::open(path, true)
            .map_err(io_error)?
            .ok_or_else(|| summary_io_error("parent open", io::ErrorKind::NotFound.into()))?;
        // open_write validates the actual fd before any truncation occurs.
        let mut file = parent.open_write().map_err(io_error)?;
        #[cfg(test)]
        io.after_open(&file)
            .map_err(|error| summary_io_error("opened file", error))?;
        io.truncate(&file)
            .map_err(|error| summary_io_error("truncate", error))?;
        io.write(&mut file, &encoded)
            .map_err(|error| summary_io_error("write", error))?;
        io.sync_file(&file)
            .map_err(|error| summary_io_error("file sync", error))?;
        io.sync_directory(&parent)
            .map_err(|error| summary_io_error("directory sync", error))
    }

    pub fn read_json(path: impl AsRef<Path>) -> Result<Self, AuditStoreError> {
        let parent = AuditParent::open(path.as_ref(), false)
            .map_err(io_error)?
            .ok_or_else(|| summary_io_error("parent open", io::ErrorKind::NotFound.into()))?;
        let mut file = parent
            .open_read()
            .map_err(io_error)?
            .ok_or_else(|| summary_io_error("file open", io::ErrorKind::NotFound.into()))?;
        let mut contents = String::new();
        file.read_to_string(&mut contents)
            .map_err(|error| summary_io_error("read", error))?;
        serde_json::from_str(&contents).map_err(|error| AuditStoreError::InvalidJson {
            line: 0,
            message: error.to_string(),
        })
    }
}

trait SummaryIo {
    #[cfg(test)]
    fn after_open(&mut self, _file: &File) -> io::Result<()> {
        Ok(())
    }

    fn truncate(&mut self, file: &File) -> io::Result<()> {
        file.set_len(0)
    }

    fn write(&mut self, file: &mut File, encoded: &[u8]) -> io::Result<()> {
        file.write_all(encoded)
    }

    fn sync_file(&mut self, file: &File) -> io::Result<()> {
        file.sync_data()
    }

    fn sync_directory(&mut self, parent: &AuditParent) -> io::Result<()> {
        parent.sync_directory()
    }
}

struct SummaryDisk;

impl SummaryIo for SummaryDisk {}

fn summary_io_error(stage: &str, error: io::Error) -> AuditStoreError {
    AuditStoreError::Io {
        message: format!("run summary {stage} failed: {:?}", error.kind()),
    }
}

#[derive(Debug, Clone)]
pub struct TraceStore {
    path: std::path::PathBuf,
}

impl TraceStore {
    pub fn open(path: impl Into<std::path::PathBuf>) -> Self {
        Self { path: path.into() }
    }
    pub fn append(&self, record: &TraceRecord) -> Result<(), AuditStoreError> {
        let mut redacted = record.clone();
        redacted.summary = Redactor::default().redact_text_fail_closed(&record.summary);
        append_jsonl(&self.path, &redacted)
    }
    pub fn read_all(&self) -> Result<Vec<TraceRecord>, AuditStoreError> {
        read_jsonl(&self.path)
    }
}

#[derive(Debug, Clone)]
pub struct CheckpointStore {
    path: std::path::PathBuf,
}

impl CheckpointStore {
    pub fn open(path: impl Into<std::path::PathBuf>) -> Self {
        Self { path: path.into() }
    }
    pub fn append(&self, record: &CheckpointMetadata) -> Result<(), AuditStoreError> {
        append_jsonl(&self.path, record)
    }
    pub(crate) fn append_write_intent(
        &self,
        checkpoint: CheckpointMetadata,
        expected_after_hash: String,
    ) -> Result<(), AuditStoreError> {
        append_jsonl(
            &self.path,
            &CheckpointWithIntent {
                checkpoint,
                expected_after_hash: Some(expected_after_hash),
            },
        )
    }
    pub fn read_all(&self) -> Result<Vec<CheckpointMetadata>, AuditStoreError> {
        read_jsonl(&self.path)
    }

    /// Interprets the last appended matching checkpoint without reading workspace files.
    /// A missing step filter matches any step, including records without a step ID.
    /// Scans the full JSONL log, retaining only the latest match and propagating any
    /// malformed record, even one outside the requested loop or step.
    pub fn latest_for(
        &self,
        loop_run_id: &str,
        step_id: Option<&str>,
    ) -> Result<Option<RecoveryCheckpoint>, AuditStoreError> {
        let mut latest = None;
        for_each_jsonl(&self.path, |checkpoint: CheckpointMetadata| {
            if checkpoint.loop_run_id == loop_run_id
                && step_id.is_none_or(|expected| checkpoint.step_id.as_deref() == Some(expected))
            {
                latest = Some(checkpoint);
            }
        })?;
        Ok(latest.map(RecoveryCheckpoint::from_metadata))
    }

    pub fn latest_for_loop_step(
        &self,
        loop_run_id: &str,
        step_id: &str,
    ) -> Result<Option<RecoveryCheckpoint>, AuditStoreError> {
        self.latest_for(loop_run_id, Some(step_id))
    }
}

#[derive(Debug, Clone)]
pub struct SideEffectLedger {
    path: std::path::PathBuf,
}

impl SideEffectLedger {
    pub fn open(path: impl Into<std::path::PathBuf>) -> Self {
        Self { path: path.into() }
    }
    pub fn append(&self, record: &SideEffectRecord) -> Result<(), AuditStoreError> {
        let mut redacted = record.clone();
        redacted.summary = Redactor::default().redact_text_fail_closed(&record.summary);
        append_jsonl(&self.path, &redacted)
    }
    pub fn read_all(&self) -> Result<Vec<SideEffectRecord>, AuditStoreError> {
        read_jsonl(&self.path)
    }
}

/// Appends through a per-access pinned parent and validates the opened file.
/// Success requires the complete record, same-file sync and parent-directory sync.
/// Errors may leave partial or complete bytes: callers must not blindly retry.
/// Unix only; rejects symlinks, non-regular files, multiple links and parent traversal.
/// It does not bind identity across accesses or make stores/workspace mutations
/// atomic. Concurrent writers and arbitrary same-UID modification remain unsupported.
pub fn append_jsonl<T: Serialize>(
    path: impl AsRef<Path>,
    record: &T,
) -> Result<(), AuditStoreError> {
    let encoded = serde_json::to_string(record).map_err(|error| AuditStoreError::InvalidJson {
        line: 0,
        message: error.to_string(),
    })?;
    let parent = AuditParent::open(path.as_ref(), true)
        .map_err(io_error)?
        .ok_or_else(|| append_io_error("parent open", std::io::ErrorKind::NotFound.into()))?;
    let mut file = parent.open_append().map_err(io_error)?;
    append_with_directory(&mut file, &encoded, || parent.sync_directory())
}

trait AuditAppendFile: Write {
    fn sync_data(&mut self) -> std::io::Result<()>;
}

impl AuditAppendFile for File {
    fn sync_data(&mut self) -> std::io::Result<()> {
        File::sync_data(self)
    }
}

fn append_encoded(file: &mut impl AuditAppendFile, encoded: &str) -> Result<(), AuditStoreError> {
    writeln!(file, "{encoded}").map_err(|error| append_io_error("write", error))?;
    file.sync_data()
        .map_err(|error| append_io_error("sync", error))
}

fn append_with_directory(
    file: &mut impl AuditAppendFile,
    encoded: &str,
    sync_directory: impl FnOnce() -> std::io::Result<()>,
) -> Result<(), AuditStoreError> {
    append_encoded(file, encoded)?;
    sync_directory().map_err(|error| append_io_error("directory sync", error))
}

fn append_io_error(stage: &str, error: std::io::Error) -> AuditStoreError {
    AuditStoreError::Io {
        message: format!("audit append {stage} failed: {:?}", error.kind()),
    }
}

pub fn read_jsonl<T: for<'de> Deserialize<'de>>(
    path: impl AsRef<Path>,
) -> Result<Vec<T>, AuditStoreError> {
    read_jsonl_with_seal(path).map(|(records, _)| records)
}

/// Read without creating files or locks. The flag reports whether the same
/// scan ended at an LF boundary. Missing and empty histories are sealed.
pub fn read_jsonl_with_seal<T: for<'de> Deserialize<'de>>(
    path: impl AsRef<Path>,
) -> Result<(Vec<T>, bool), AuditStoreError> {
    let mut records = Vec::new();
    let sealed = visit_jsonl(path, true, |record| records.push(record))?;
    Ok((records, sealed))
}

fn for_each_jsonl<T: for<'de> Deserialize<'de>>(
    path: impl AsRef<Path>,
    visit: impl FnMut(T),
) -> Result<(), AuditStoreError> {
    visit_jsonl(path, true, visit).map(|_| ())
}

/// External statements require one record per line, unlike legacy audit logs.
pub fn read_strict_jsonl<T: for<'de> Deserialize<'de>>(
    path: impl AsRef<Path>,
) -> Result<Vec<T>, AuditStoreError> {
    let mut records = Vec::new();
    visit_jsonl(path, false, |record| records.push(record))?;
    Ok(records)
}

fn visit_jsonl<T: for<'de> Deserialize<'de>>(
    path: impl AsRef<Path>,
    skip_blank_lines: bool,
    mut visit: impl FnMut(T),
) -> Result<bool, AuditStoreError> {
    let Some(parent) = AuditParent::open(path.as_ref(), false).map_err(io_error)? else {
        return Ok(true);
    };
    let Some(file) = parent.open_read().map_err(io_error)? else {
        return Ok(true);
    };
    let mut reader = BufReader::new(file);
    let mut text = String::new();
    let mut line = 0;
    let mut sealed = true;
    loop {
        text.clear();
        let count = reader
            .read_line(&mut text)
            .map_err(|error| AuditStoreError::Io {
                message: format!("audit read failed: {:?}", error.kind()),
            })?;
        if count == 0 {
            return Ok(sealed);
        }
        line += 1;
        sealed = text.ends_with('\n');
        // Match BufRead::lines for legacy callers, including CRLF.
        if sealed {
            text.pop();
            if text.ends_with('\r') {
                text.pop();
            }
        }
        if skip_blank_lines && text.trim().is_empty() {
            continue;
        }
        let record = serde_json::from_str(&text).map_err(|error| AuditStoreError::InvalidJson {
            line,
            message: error.to_string(),
        })?;
        visit(record);
    }
}

fn io_error(error: std::io::Error) -> AuditStoreError {
    AuditStoreError::Io {
        message: error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn safe_file_error_adapter_preserves_existing_audit_stage_text() {
        let error = AuditParent::open(Path::new("../synthetic-private-path/log"), false)
            .err()
            .expect("parent traversal must be rejected");
        let adapted = io_error(error);
        assert!(matches!(
            adapted,
            AuditStoreError::Io { ref message }
                if message == "audit path validation failed: InvalidInput"
        ));
        assert!(!format!("{adapted:?}").contains("synthetic-private-path"));
    }

    #[derive(Default)]
    struct AppendProbe {
        bytes: Vec<u8>,
        bytes_at_sync: Vec<u8>,
        sync_count: usize,
        fail_sync: bool,
        write_limit: Option<usize>,
    }

    impl Write for AppendProbe {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            let count = match self.write_limit {
                Some(limit) if self.bytes.len() >= limit => {
                    return Err(std::io::Error::other("synthetic private write detail"));
                }
                Some(limit) => bytes.len().min(limit - self.bytes.len()),
                None => bytes.len(),
            };
            self.bytes.extend_from_slice(&bytes[..count]);
            Ok(count)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl AuditAppendFile for AppendProbe {
        fn sync_data(&mut self) -> std::io::Result<()> {
            self.sync_count += 1;
            self.bytes_at_sync = self.bytes.clone();
            if self.fail_sync {
                return Err(std::io::Error::other("synthetic private sync detail"));
            }
            Ok(())
        }
    }

    #[test]
    fn audit_append_syncs_complete_record_and_newline_before_success() {
        let mut probe = AppendProbe::default();
        let encoded = r#"{"summary":"你好 🦀"}"#;
        append_encoded(&mut probe, encoded).unwrap();
        assert_eq!(probe.bytes, format!("{encoded}\n").as_bytes());
        assert_eq!(probe.sync_count, 1);
        assert_eq!(probe.bytes_at_sync, probe.bytes);
    }

    #[test]
    fn audit_append_sync_failure_is_reported_without_private_error_text() {
        let mut probe = AppendProbe {
            fail_sync: true,
            ..AppendProbe::default()
        };
        let error = append_encoded(&mut probe, "{}").expect_err("sync failure must fail append");
        assert!(matches!(error, AuditStoreError::Io { .. }));
        assert_eq!(probe.bytes, b"{}\n"); // Failure does not roll back a completed write.
        assert_eq!(probe.sync_count, 1);
        assert!(!format!("{error:?} {error}").contains("synthetic private"));
    }

    #[test]
    fn audit_append_partial_write_failure_never_syncs_or_reports_success() {
        let mut probe = AppendProbe {
            write_limit: Some(2),
            ..AppendProbe::default()
        };
        let error = append_encoded(&mut probe, "{\"record\":1}").unwrap_err();
        assert!(matches!(error, AuditStoreError::Io { .. }));
        assert_eq!(probe.bytes, b"{\"");
        assert_eq!(probe.sync_count, 0);
        assert!(!format!("{error:?} {error}").contains("synthetic private"));
    }

    #[test]
    fn audit_append_syncs_each_record_including_prior_successful_bytes() {
        let mut probe = AppendProbe::default();
        append_encoded(&mut probe, "1").unwrap();
        append_encoded(&mut probe, "2").unwrap();
        assert_eq!(probe.bytes_at_sync, b"1\n2\n");
        assert_eq!(probe.sync_count, 2);
    }

    #[test]
    fn audit_append_requires_directory_sync_after_file_sync() {
        let mut probe = AppendProbe::default();
        let directory_sync_count = std::cell::Cell::new(0);
        append_with_directory(&mut probe, "{}", || {
            directory_sync_count.set(directory_sync_count.get() + 1);
            Ok(())
        })
        .unwrap();
        assert_eq!(probe.bytes_at_sync, b"{}\n");
        assert_eq!(probe.sync_count, 1);
        assert_eq!(directory_sync_count.get(), 1);
    }

    #[test]
    fn audit_append_directory_sync_failure_reports_uncertain_completed_bytes() {
        let mut probe = AppendProbe::default();
        let error = append_with_directory(&mut probe, "{}", || {
            Err(std::io::Error::other("synthetic private directory detail"))
        })
        .unwrap_err();
        assert_eq!(probe.bytes_at_sync, b"{}\n");
        assert_eq!(probe.sync_count, 1);
        assert!(matches!(error, AuditStoreError::Io { ref message }
            if message == "audit append directory sync failed: Other"));
        assert!(!format!("{error:?} {error}").contains("synthetic private"));
    }

    #[test]
    fn audit_append_write_or_file_sync_failure_skips_directory_sync() {
        for mut probe in [
            AppendProbe {
                fail_sync: true,
                ..AppendProbe::default()
            },
            AppendProbe {
                write_limit: Some(1),
                ..AppendProbe::default()
            },
        ] {
            let directory_called = std::cell::Cell::new(false);
            let result = append_with_directory(&mut probe, "{}", || {
                directory_called.set(true);
                Ok(())
            });
            assert!(result.is_err());
            assert!(!directory_called.get());
        }
    }

    #[test]
    fn jsonl_records_are_visited_before_a_later_decode_error() {
        let path = std::env::temp_dir().join(format!(
            "steerbox-jsonl-streaming-{}.jsonl",
            std::process::id()
        ));
        fs::write(&path, "1\nnot-json\n").expect("streaming fixture writes");
        let mut visited = Vec::new();

        let error = for_each_jsonl::<u64>(&path, |record| visited.push(record))
            .expect_err("invalid JSON must fail");

        fs::remove_file(path).expect("streaming fixture removes");
        assert_eq!(visited, vec![1]);
        assert!(matches!(
            error,
            AuditStoreError::InvalidJson { line: 2, .. }
        ));
    }
}
