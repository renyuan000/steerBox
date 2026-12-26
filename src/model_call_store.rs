use crate::audit_store::{AuditLock, AuditParent};
use crate::model_contracts::{ModelCallFailureRecord, ModelCallRecord, ModelContractError};
use serde_json::Error as JsonError;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use thiserror::Error;

pub(crate) mod repair;

#[derive(Debug, Error)]
pub enum ModelCallStoreError {
    #[error("model call store I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("model call line {line} is invalid JSON: {source}")]
    InvalidJson { line: usize, source: JsonError },
    #[error("model call history is not newline-terminated at line {line}")]
    UnterminatedRecord { line: usize },
    #[error("invalid model call contract: {0}")]
    InvalidContract(#[from] ModelContractError),
    #[error("invalid model call contract at line {line}: {source}")]
    InvalidContractAtLine {
        line: usize,
        source: ModelContractError,
    },
    #[error("duplicate model call id with different record content")]
    DuplicateModelCallId,
    #[error("model call record serialization failed: {0}")]
    Serialization(#[from] serde_json::Error),
}

#[derive(Debug, Clone)]
pub struct ModelCallStore {
    path: PathBuf,
    failure_path: PathBuf,
}

impl ModelCallStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, ModelCallStoreError> {
        let path = path.as_ref().to_path_buf();
        AuditParent::open(&path, true)?
            .ok_or_else(|| model_io_error("parent open", io::ErrorKind::NotFound.into()))?;
        let failure_path = Self::storage_paths_for(&path)[1].clone();
        Ok(Self { path, failure_path })
    }

    /// Return every path used by this store, including the two advisory lock
    /// files. Callers that place the store beside mutable workspace data must
    /// validate all four paths before starting a side-effecting run.
    pub fn storage_paths(&self) -> [PathBuf; 4] {
        Self::storage_paths_for(&self.path)
    }

    /// Derive success, failure, and advisory-lock names without filesystem I/O
    /// or creating parent directories. This does not validate their safety.
    pub fn storage_paths_for(path: impl AsRef<Path>) -> [PathBuf; 4] {
        let path = path.as_ref();
        let failure_path = path.with_extension("failures.jsonl");
        let mut main_lock = path.as_os_str().to_os_string();
        main_lock.push(".lock");
        let mut failure_lock = failure_path.as_os_str().to_os_string();
        failure_lock.push(".lock");
        [
            path.to_path_buf(),
            failure_path,
            PathBuf::from(main_lock),
            PathBuf::from(failure_lock),
        ]
    }

    /// Validate identifiers, cost and field schema before serialization or log
    /// creation. This does not scan arbitrary string values for credentials.
    pub fn append(&self, record: &ModelCallRecord) -> Result<(), ModelCallStoreError> {
        self.append_with_io(record, &mut ModelStoreDisk)
    }

    fn append_with_io(
        &self,
        record: &ModelCallRecord,
        io: &mut impl ModelStoreIo,
    ) -> Result<(), ModelCallStoreError> {
        record.validate()?;
        let (parent, _lock, opposite) = self.acquire_append(false, &record.model_call_id)?;
        io.after_lock()
            .map_err(|error| model_io_error("locked operation", error))?;
        let history = parent.open_read()?;
        if matching_history(
            history.as_ref(),
            opposite.is_some(),
            parse_success,
            |existing| (existing.model_call_id == record.model_call_id).then(|| existing == record),
        )? {
            // Sync the exact history fd that was validated, including on a
            // retry after readable bytes were left by an uncertain append.
            return confirm_durable(
                history.as_ref().expect("matching history was opened"),
                &parent,
                io,
            );
        }
        let mut encoded = serde_json::to_vec(record)?;
        encoded.push(b'\n');
        let mut file = parent.open_append()?;
        io.write(&mut file, &encoded)
            .map_err(|error| model_io_error("append write", error))?;
        confirm_durable(&file, &parent, io)
    }

    pub fn read_all(&self) -> Result<Vec<ModelCallRecord>, ModelCallStoreError> {
        let (records, _) = self.read_ledger(false, parse_success)?;
        Ok(records)
    }

    /// Append a provider invocation failure without inventing unavailable
    /// response fields or persisting the provider's raw error body.
    pub fn append_failure(
        &self,
        record: &ModelCallFailureRecord,
    ) -> Result<(), ModelCallStoreError> {
        self.append_failure_with_io(record, &mut ModelStoreDisk)
    }

    fn append_failure_with_io(
        &self,
        record: &ModelCallFailureRecord,
        io: &mut impl ModelStoreIo,
    ) -> Result<(), ModelCallStoreError> {
        record.validate()?;
        let (parent, _lock, opposite) = self.acquire_append(true, &record.model_call_id)?;
        io.after_lock()
            .map_err(|error| model_io_error("locked operation", error))?;
        let history = parent.open_read()?;
        if matching_history(
            history.as_ref(),
            opposite.is_some(),
            parse_failure,
            |existing| (existing.model_call_id == record.model_call_id).then(|| existing == record),
        )? {
            return confirm_durable(
                history.as_ref().expect("matching history was opened"),
                &parent,
                io,
            );
        }
        let mut encoded = serde_json::to_vec(record)?;
        encoded.push(b'\n');
        let mut file = parent.open_append()?;
        io.write(&mut file, &encoded)
            .map_err(|error| model_io_error("append write", error))?;
        confirm_durable(&file, &parent, io)
    }

    pub fn read_failures(&self) -> Result<Vec<ModelCallFailureRecord>, ModelCallStoreError> {
        let (records, _) = self.read_ledger(true, parse_failure)?;
        Ok(records)
    }

    /// Read successes and failures for audit references, requiring sealed JSONL
    /// in both ledgers. Locks are per ledger, not a cross-ledger snapshot.
    pub fn read_sealed_history(
        &self,
    ) -> Result<(Vec<ModelCallRecord>, Vec<ModelCallFailureRecord>), ModelCallStoreError> {
        let (successes, success_tail) = self.read_ledger(false, parse_success)?;
        let (failures, failure_tail) = self.read_ledger(true, parse_failure)?;
        if let Some(line) = success_tail.or(failure_tail) {
            return Err(ModelCallStoreError::UnterminatedRecord { line });
        }
        Ok((successes, failures))
    }

    fn read_ledger<T>(
        &self,
        failure: bool,
        parse: impl Fn(usize, &str) -> Result<T, ModelCallStoreError>,
    ) -> Result<(Vec<T>, Option<usize>), ModelCallStoreError> {
        let (parent, _lock) = self.acquire_lock(failure)?;
        let file = parent.open_read()?;
        let mut records = Vec::new();
        let tail = scan_history(file.as_ref(), |line, text| {
            records.push(parse(line, text)?);
            Ok(())
        })?;
        Ok((records, tail))
    }

    pub(crate) fn contains_run_identity(
        &self,
        task_run_id: &str,
        model_call_id: &str,
    ) -> Result<bool, ModelCallStoreError> {
        self.contains_run_or_calls(task_run_id, &[model_call_id])
    }

    /// Hold both append locks through the caller's claim, always success first.
    /// The action must not re-enter either ledger. No identity is stored here.
    pub(crate) fn with_unused_run_identity<T>(
        &self,
        task_run_id: &str,
        model_call_id: &str,
        action: impl FnOnce() -> Option<T>,
    ) -> Result<Option<T>, ModelCallStoreError> {
        let (success, _success_lock) = self.acquire_lock(false)?;
        let (failure, _failure_lock) = self.acquire_failure_lock(&success)?;
        let ids = [model_call_id];
        let (used_success, success_tail) = scan_identity(&success, false, task_run_id, &ids)?;
        let (used_failure, failure_tail) = scan_identity(&failure, true, task_run_id, &ids)?;
        if let Some(line) = success_tail.or(failure_tail) {
            return Err(ModelCallStoreError::UnterminatedRecord { line });
        }
        if used_success || used_failure {
            return Ok(None);
        }
        Ok(action())
    }

    pub(crate) fn contains_run_or_calls(
        &self,
        task_run_id: &str,
        model_call_ids: &[&str],
    ) -> Result<bool, ModelCallStoreError> {
        // Per-file read locks are not an atomic claim across the run history set.
        let mut found = false;
        let mut unsealed = None;
        for failure in [false, true] {
            let (parent, _lock) = self.acquire_lock(failure)?;
            let (used, tail) = scan_identity(&parent, failure, task_run_id, model_call_ids)?;
            found |= used;
            unsealed = unsealed.or(tail);
        }
        // Existing identities still reject reuse. Never admit a new send if
        // either possible outcome would append to an unterminated history.
        if !found {
            if let Some(line) = unsealed {
                return Err(ModelCallStoreError::UnterminatedRecord { line });
            }
        }
        Ok(found)
    }

    /// Read a bounded page of non-blank JSONL records without loading the full log.
    pub fn read_page(
        &self,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<ModelCallRecord>, ModelCallStoreError> {
        let (parent, _lock) = self.acquire_lock(false)?;
        let mut records = Vec::new();
        // Query locks are intentional, even for a zero page. Do not open the
        // data leaf after that short circuit.
        if limit == 0 {
            return Ok(records);
        }
        let Some(file) = parent.open_read()? else {
            return Ok(records);
        };
        let reader = BufReader::new(file);
        let mut record_index = 0usize;
        for (line_index, line) in reader.lines().enumerate() {
            let line = line.map_err(|error| model_io_error("history read", error))?;
            if line.trim().is_empty() {
                continue;
            }

            let record = serde_json::from_str::<ModelCallRecord>(&line).map_err(|source| {
                ModelCallStoreError::InvalidJson {
                    line: line_index + 1,
                    source,
                }
            })?;
            record
                .validate()
                .map_err(|source| ModelCallStoreError::InvalidContractAtLine {
                    line: line_index + 1,
                    source,
                })?;

            if record_index >= offset {
                records.push(record);
                if records.len() >= limit {
                    break;
                }
            }
            record_index += 1;
        }

        Ok(records)
    }

    // Keep both locks through confirmation for a fixed repair call. Check the
    // opposite journal even on a retry of a previously readable outcome.
    fn acquire_append(
        &self,
        failure: bool,
        call: &str,
    ) -> Result<(AuditParent, AuditLock, Option<AuditLock>), ModelCallStoreError> {
        if crate::domain::repair_claim::RepairClaim::call_root(call).is_none() {
            let (parent, lock) = self.acquire_lock(failure)?;
            return Ok((parent, lock, None));
        }
        let (success, success_lock) = self.acquire_lock(false)?;
        let (failed, failure_lock) = self.acquire_failure_lock(&success)?;
        if failure {
            matching_history(success.open_read()?.as_ref(), true, parse_success, |row| {
                (row.model_call_id == call).then_some(false)
            })?;
            Ok((failed, failure_lock, Some(success_lock)))
        } else {
            matching_history(failed.open_read()?.as_ref(), true, parse_failure, |row| {
                (row.model_call_id == call).then_some(false)
            })?;
            Ok((success, success_lock, Some(failure_lock)))
        }
    }

    fn acquire_lock(&self, failure: bool) -> Result<(AuditParent, AuditLock), ModelCallStoreError> {
        // Missing parents remain errors after construction. Each operation
        // pins once, then opens both the real lock and its data as siblings.
        let parent = AuditParent::open(&self.path, false)?
            .ok_or_else(|| model_io_error("parent open", io::ErrorKind::NotFound.into()))?;
        if failure {
            return self.acquire_failure_lock(&parent);
        }
        lock_ledger(parent, &self.storage_paths()[2])
    }

    fn acquire_failure_lock(
        &self,
        parent: &AuditParent,
    ) -> Result<(AuditParent, AuditLock), ModelCallStoreError> {
        let failure = parent.sibling(self.failure_path.file_name().ok_or_else(|| {
            model_io_error("path validation", io::ErrorKind::InvalidInput.into())
        })?)?;
        lock_ledger(failure, &self.storage_paths()[3])
    }
}

fn lock_ledger(
    parent: AuditParent,
    lock_path: &Path,
) -> Result<(AuditParent, AuditLock), ModelCallStoreError> {
    let name = lock_path
        .file_name()
        .ok_or_else(|| model_io_error("path validation", io::ErrorKind::InvalidInput.into()))?;
    let lock = parent.sibling(name)?.open_lock()?;
    lock.lock()
        .map_err(|error| model_io_error("lock acquire", error))?;
    Ok((parent, AuditLock::from_locked(lock)))
}

fn scan_identity(
    parent: &AuditParent,
    failure: bool,
    task_run_id: &str,
    model_call_ids: &[&str],
) -> Result<(bool, Option<usize>), ModelCallStoreError> {
    let file = parent.open_read()?;
    let mut found = false;
    let tail = scan_history(file.as_ref(), |line, text| {
        let (record_task, record_call) = if failure {
            let record = parse_failure(line, text)?;
            (record.task_run_id, record.model_call_id)
        } else {
            let record = parse_success(line, text)?;
            (record.task_run_id, record.model_call_id)
        };
        found |= record_task == task_run_id || model_call_ids.contains(&record_call.as_str());
        Ok(())
    })?;
    Ok((found, tail))
}

// Keep the delimiter until after validation. A complete JSON value at EOF
// may be read for diagnostics, but is not a safe boundary for another record.
fn scan_history(
    file: Option<&File>,
    mut visit: impl FnMut(usize, &str) -> Result<(), ModelCallStoreError>,
) -> Result<Option<usize>, ModelCallStoreError> {
    let Some(file) = file else {
        return Ok(None);
    };
    let mut reader = BufReader::new(file);
    let mut text = String::new();
    let mut line = 0;
    loop {
        text.clear();
        if reader
            .read_line(&mut text)
            .map_err(|error| model_io_error("history read", error))?
            == 0
        {
            return Ok(None);
        }
        line += 1;
        if !text.trim().is_empty() {
            visit(line, &text)?;
        }
        if !text.ends_with('\n') {
            return Ok(Some(line));
        }
    }
}

fn parse_success(line: usize, text: &str) -> Result<ModelCallRecord, ModelCallStoreError> {
    let record: ModelCallRecord = serde_json::from_str(text)
        .map_err(|source| ModelCallStoreError::InvalidJson { line, source })?;
    record
        .validate()
        .map_err(|source| ModelCallStoreError::InvalidContractAtLine { line, source })?;
    Ok(record)
}

fn parse_failure(line: usize, text: &str) -> Result<ModelCallFailureRecord, ModelCallStoreError> {
    let record: ModelCallFailureRecord = serde_json::from_str(text)
        .map_err(|source| ModelCallStoreError::InvalidJson { line, source })?;
    record
        .validate()
        .map_err(|source| ModelCallStoreError::InvalidContractAtLine { line, source })?;
    Ok(record)
}

fn matching_history<T>(
    file: Option<&File>,
    require_single_sealed: bool,
    parse: impl Fn(usize, &str) -> Result<T, ModelCallStoreError>,
    same_id: impl Fn(&T) -> Option<bool>,
) -> Result<bool, ModelCallStoreError> {
    // Validate the entire history even after an ID match. A malformed later
    // row must still take precedence over an idempotent retry or conflict.
    let mut identical = false;
    let mut conflict = false;
    let tail = scan_history(file, |line, text| {
        match same_id(&parse(line, text)?) {
            Some(true) if require_single_sealed && identical => conflict = true,
            Some(true) => identical = true,
            Some(false) => conflict = true,
            None => {}
        }
        Ok(())
    })?;
    if conflict {
        return Err(ModelCallStoreError::DuplicateModelCallId);
    }
    if require_single_sealed || !identical {
        if let Some(line) = tail {
            return Err(ModelCallStoreError::UnterminatedRecord { line });
        }
    }
    Ok(identical)
}

fn confirm_durable(
    file: &File,
    parent: &AuditParent,
    io: &mut impl ModelStoreIo,
) -> Result<(), ModelCallStoreError> {
    io.sync_file(file)
        .map_err(|error| model_io_error("append file sync", error))?;
    io.sync_directory(parent)
        .map_err(|error| model_io_error("append directory sync", error))?;
    Ok(())
}

fn model_io_error(stage: &str, error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!("model call store {stage} failed: {:?}", error.kind()),
    )
}

// Per-call seam: fault tests exercise the real validation/dedup/ACK control
// flow using real files and locks, without process-wide injection settings.
trait ModelStoreIo {
    fn after_lock(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn write(&mut self, file: &mut File, encoded: &[u8]) -> io::Result<()>;
    fn sync_file(&mut self, file: &File) -> io::Result<()>;
    fn sync_directory(&mut self, parent: &AuditParent) -> io::Result<()>;
}

struct ModelStoreDisk;

impl ModelStoreIo for ModelStoreDisk {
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

#[cfg(all(test, unix))]
#[path = "model_call_store/tests.rs"]
mod tests;
