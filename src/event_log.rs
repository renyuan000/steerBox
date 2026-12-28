use crate::audit_store::{AuditLock, AuditParent};
use crate::domain::EventEnvelope;
use serde_json::Error as JsonError;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum EventLogError {
    #[error("duplicate controller event ID")]
    DuplicateId,
    #[error("runtime writer busy")]
    WriterBusy,
    #[error("event log I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("event log line {line} is invalid JSON: {source}")]
    InvalidEvent { line: usize, source: JsonError },
    #[error("event log line {line} is unterminated; history was not modified")]
    UnterminatedRecord { line: usize },
    #[error("event log sequence number overflow")]
    SequenceOverflow,
}

#[derive(Debug)]
pub struct EventLog {
    path: PathBuf,
    owners: std::collections::HashMap<String, Option<String>>,
    next_sequence: u64,
    uncertain_append: bool,
    writer: Option<RunWriter>,
}

/// Kept by both the active log and its caller through projection persistence.
#[derive(Debug, Clone)]
#[must_use]
pub struct RunWriter {
    lock: std::sync::Arc<AuditLock>,
}

impl RunWriter {
    /// Metadata for the locked history file, used to bind a pinned read to the
    /// writer's file identity.
    pub(crate) fn metadata(&self) -> Result<std::fs::Metadata, EventLogError> {
        self.lock.file().metadata().map_err(EventLogError::from)
    }

    /// Wrap a history file whose exclusive lock has already been acquired by
    /// this process. The caller remains responsible for keeping it alive.
    pub(crate) fn from_locked_file(file: File) -> Self {
        Self {
            lock: std::sync::Arc::new(AuditLock::from_locked(file)),
        }
    }
}

// Observation preflight and direct controller startup must agree before either
// can append history. A claim's event ID survives a missing payload binding.
fn repair_conflict<'a>(
    task: &'a str,
    attempt: Option<&'a str>,
    call: &'a str,
) -> Option<impl Fn(&EventEnvelope) -> bool + 'a> {
    use crate::domain::repair_claim::RepairClaim;
    let attempt_root = attempt
        .and_then(|id| {
            id.strip_suffix(":attempt:1")
                .or_else(|| id.strip_suffix(":attempt:2"))
        })
        .filter(|id| RepairClaim::is_root(id));
    let call_root = RepairClaim::call_root(call);
    let task_root = RepairClaim::is_root(task).then_some(task);
    let roots = [task_root, attempt_root, call_root];
    if roots.iter().all(Option::is_none) {
        return None;
    }
    let claims = roots.map(|root| root.map(|id| format!("{id}:repair-claim:1")));
    // Legacy provider histories can omit loop_run_id. Only a fixed
    // reproduction start reserves the entire task before its claim exists.
    Some(move |event: &EventEnvelope| {
        claims.iter().flatten().any(|id| id == &event.event_id)
            || (event.loop_run_id.is_none()
                && task_root.is_some()
                && event.task_run_id.as_deref() == task_root
                && event.event_type == "task_run_started"
                && event.payload["workspace_ref"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("sha256:"))
                && event.payload["budget"]
                    == serde_json::json!(crate::domain::LoopBudget::new(4, 3, 1, 2, 0, 2, 2, 2)))
            || (event.loop_run_id.is_none()
                && attempt_root.is_some()
                && event.task_run_id.as_deref() == attempt_root
                && event.attempt_id.as_deref() == attempt)
            || (event.event_type == "attempt_started"
                && event.payload.get("repair_claim").is_some()
                && (event.task_run_id.as_deref() == Some(task)
                    || event.payload["repair_claim"]["model_call_id"].as_str() == Some(call)))
    })
}

impl EventLog {
    /// Allocate an ID for a distinct invocation or checkpoint under the run
    /// writer. A step in this or a previous loop can own the local name.
    pub fn invocation_id(&self, run: &str, local: &str) -> Result<String, EventLogError> {
        match self.controller_id(run, local) {
            Err(EventLogError::DuplicateId) => {
                self.controller_id(run, &format!("invocation:{}:{local}", self.next_sequence))
            }
            other => other,
        }
    }

    pub(crate) fn controller_id(&self, run: &str, local: &str) -> Result<String, EventLogError> {
        let id = match self.owners.get(local) {
            None if !local.starts_with("@loop:") => return Ok(local.to_owned()),
            Some(owner) if owner.as_deref() == Some(run) => return Err(EventLogError::DuplicateId),
            _ => format!("@loop:{run}:{local}"),
        };
        if self.owners.contains_key(&id) {
            return Err(EventLogError::DuplicateId);
        }
        Ok(id)
    }

    pub fn try_run_writer(&mut self) -> Result<RunWriter, EventLogError> {
        if let Some(writer) = &self.writer {
            return Ok(writer.clone());
        }
        let writer = self.lock_writer()?;
        // Another run may have completed since this log was opened.
        let fresh = Self::open(&self.path)?;
        if fresh.next_sequence < self.next_sequence {
            return Err(io::Error::from(io::ErrorKind::InvalidData).into());
        }
        self.next_sequence = fresh.next_sequence;
        self.owners = fresh.owners;
        self.writer = Some(writer.clone());
        Ok(writer)
    }

    pub(crate) fn lock_writer(&self) -> Result<RunWriter, EventLogError> {
        if let Some(writer) = &self.writer {
            return Ok(writer.clone());
        }
        let file = self
            .open_history()?
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        file.try_lock().map_err(|error| match error {
            std::fs::TryLockError::WouldBlock => EventLogError::WriterBusy,
            std::fs::TryLockError::Error(error) => EventLogError::Io(error),
        })?;
        Ok(RunWriter {
            lock: std::sync::Arc::new(AuditLock::from_locked(file)),
        })
    }

    /// Recheck sealed history even if the enclosing run already holds its writer.
    pub(crate) fn try_scoped_writer(&mut self) -> Result<RunWriter, EventLogError> {
        let writer = self.lock_writer()?;
        self.refresh_memory_writer(&writer)?;
        Ok(writer)
    }

    pub(crate) fn refresh_memory_writer(
        &mut self,
        writer: &RunWriter,
    ) -> Result<(), EventLogError> {
        let mut file = self
            .open_history()?
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        let events = crate::recovery_input::read_memory_events(&mut file)
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
        if !self.covers_acknowledged_history(events.len() as u64)
            || crate::recovery_inspector::metadata_changed(
                &writer.lock.file().metadata()?,
                &file.metadata()?,
            )
        {
            return Err(io::Error::from(io::ErrorKind::InvalidData).into());
        }
        self.next_sequence = events.len() as u64 + 1;
        self.owners = events
            .into_iter()
            .map(|e| (e.event_id, e.loop_run_id))
            .collect();
        Ok(())
    }

    pub(crate) fn matches_snapshot(&self, count: usize) -> bool {
        self.covers_acknowledged_history(count as u64) && self.next_sequence == count as u64 + 1
    }

    pub(crate) fn ensure_memory_capacity(&self, pending: u32) -> Result<(), EventLogError> {
        let file = self
            .open_history()?
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        let bytes = file.metadata()?.len();
        if self.uncertain_append
            || !crate::recovery_input::memory_events_fit(bytes, self.next_sequence - 1, pending)
        {
            return Err(io::Error::from(io::ErrorKind::InvalidData).into());
        }
        Ok(())
    }

    pub fn open(path: impl AsRef<Path>) -> Result<Self, EventLogError> {
        Self::open_with_access(path.as_ref(), false)
    }

    /// Validate history and check append access without writing a record.
    pub fn open_for_append(path: impl AsRef<Path>) -> Result<Self, EventLogError> {
        Self::open_with_access(path.as_ref(), true)
    }

    fn open_with_access(path: &Path, require_append: bool) -> Result<Self, EventLogError> {
        Self::scan(path, require_append, |_| {})
    }

    fn scan(
        path: &Path,
        require_append: bool,
        mut visit: impl FnMut(&EventEnvelope),
    ) -> Result<Self, EventLogError> {
        let path = path.to_path_buf();
        let parent = AuditParent::open(&path, true)?
            .ok_or_else(|| event_io_error("parent open", io::ErrorKind::NotFound.into()))?;
        // Query callers keep read-only access. Initialization also checks append.
        let file = match parent.open_read()? {
            Some(file) if require_append => {
                parent.open_append()?;
                file
            }
            Some(file) => file,
            None => {
                let file = parent.open_append()?;
                file.sync_data()
                    .map_err(|error| event_io_error("create sync", error))?;
                parent.sync_directory()?;
                parent
                    .open_read()?
                    .ok_or_else(|| event_io_error("history open", io::ErrorKind::NotFound.into()))?
            }
        };
        let mut owners = std::collections::HashMap::new();
        let next_sequence = Self::scan_records(file, |event| {
            visit(&event);
            owners.insert(event.event_id, event.loop_run_id);
        })?;
        Ok(Self {
            path,
            owners,
            next_sequence,
            uncertain_append: false,
            writer: None,
        })
    }

    /// Read sealed records once, without creating a missing log or its parent.
    pub fn read_existing(path: impl AsRef<Path>) -> Result<Vec<EventEnvelope>, EventLogError> {
        let file = AuditParent::open(path.as_ref(), false)?
            .map(|parent| parent.open_read())
            .transpose()?
            .flatten()
            .ok_or_else(|| event_io_error("history open", io::ErrorKind::NotFound.into()))?;
        let mut events = Vec::new();
        Self::scan_records(file, |event| events.push(event))?;
        Ok(events)
    }

    fn scan_records(
        file: File,
        mut visit: impl FnMut(EventEnvelope),
    ) -> Result<u64, EventLogError> {
        let mut reader = BufReader::new(file);
        let mut last_sequence = 0;
        let mut line_number = 0;
        let mut line = String::new();
        loop {
            line.clear();
            if reader
                .read_line(&mut line)
                .map_err(|error| event_io_error("history read", error))?
                == 0
            {
                break;
            }
            line_number += 1;
            // A complete JSON value without its newline is not a sealed
            // record: appending would concatenate the next event onto it.
            // Refuse to open for append, preserving all recovery evidence.
            if !line.ends_with('\n') {
                return Err(EventLogError::UnterminatedRecord { line: line_number });
            }
            if line.trim().is_empty() {
                continue;
            }
            let event = serde_json::from_str::<EventEnvelope>(&line).map_err(|source| {
                EventLogError::InvalidEvent {
                    line: line_number,
                    source,
                }
            })?;
            if let Some(sequence) = event.sequence_no {
                last_sequence = last_sequence.max(sequence);
            }
            visit(event);
        }
        last_sequence
            .checked_add(1)
            .ok_or(EventLogError::SequenceOverflow)
    }

    /// Called under the approval ledger lock. Recover the sequence even if a
    /// previous notification reached disk but its append was not acknowledged.
    pub(crate) fn ensure_notification(
        &mut self,
        event: EventEnvelope,
    ) -> Result<(), EventLogError> {
        let mut found = false;
        let mut conflict = false;
        let log = Self::scan(&self.path, true, |row| {
            if row.event_id == event.event_id {
                conflict |= found
                    || matches!(row.sequence_no, None | Some(0))
                    || row.correlation_id != event.correlation_id
                    || row.aggregate_type != event.aggregate_type
                    || row.aggregate_id != event.aggregate_id
                    || row.event_type != event.event_type
                    || row.project_id != event.project_id
                    || row.goal_id != event.goal_id
                    || row.loop_run_id != event.loop_run_id
                    || row.task_run_id != event.task_run_id
                    || row.payload != event.payload;
                found = true;
            }
        })?;
        if conflict || log.next_sequence < self.next_sequence {
            return Err(event_io_error(
                "approval history conflict",
                io::ErrorKind::InvalidData.into(),
            )
            .into());
        }
        if found {
            let parent = AuditParent::open(&self.path, false)?
                .ok_or_else(|| event_io_error("history open", io::ErrorKind::NotFound.into()))?;
            parent.open_append()?.sync_data()?;
            parent.sync_directory()?;
        }
        self.next_sequence = log.next_sequence;
        self.owners = log.owners;
        self.uncertain_append = false;
        if !found {
            self.append(event)?;
        }
        Ok(())
    }

    pub fn append(&mut self, event: EventEnvelope) -> Result<u64, EventLogError> {
        if self.writer.is_some() {
            return self.append_under_writer(event);
        }
        let writer = self.lock_writer()?;
        self.refresh_append_state(&writer)?;
        self.append_under_writer(event)
    }

    fn refresh_append_state(&mut self, writer: &RunWriter) -> Result<(), EventLogError> {
        let current = self
            .open_history()?
            .ok_or_else(|| event_io_error("history open", io::ErrorKind::NotFound.into()))?;
        if crate::recovery_inspector::metadata_changed(
            &writer.lock.file().metadata()?,
            &current.metadata()?,
        ) {
            return Err(
                event_io_error("history replaced", io::ErrorKind::InvalidData.into()).into(),
            );
        }
        let fresh = if self.uncertain_append {
            Self::open_for_append(&self.path)?
        } else {
            Self::open(&self.path)?
        };
        if fresh.next_sequence < self.next_sequence {
            return Err(
                event_io_error("history regressed", io::ErrorKind::InvalidData.into()).into(),
            );
        }
        self.next_sequence = fresh.next_sequence;
        self.owners = fresh.owners;
        Ok(())
    }

    /// Adopt an existing history writer held by a containing gate lock.
    pub(crate) fn attach_writer(&mut self, writer: &RunWriter) -> Result<(), EventLogError> {
        self.refresh_append_state(writer)?;
        self.writer = Some(writer.clone());
        Ok(())
    }

    /// Append under a caller-held history writer. The lock must already be
    /// held by the same open file description represented by `writer`.
    pub(crate) fn append_with_writer(
        &mut self,
        event: EventEnvelope,
        writer: &RunWriter,
    ) -> Result<u64, EventLogError> {
        self.refresh_append_state(writer)?;
        self.append_under_writer(event)
    }

    /// Replace the active writer for a scoped operation, returning the
    /// previous one so the caller can restore it before releasing the guard.
    pub(crate) fn swap_writer(&mut self, writer: RunWriter) -> Option<RunWriter> {
        self.writer.replace(writer)
    }

    pub(crate) fn restore_writer(&mut self, previous: Option<RunWriter>) {
        self.writer = previous;
    }

    /// Temporarily let the log use a caller-held writer. This keeps scoped
    /// writers from being mistaken for an unlocked public append.
    pub(crate) fn with_writer<T>(
        &mut self,
        writer: RunWriter,
        callback: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let previous = self.writer.replace(writer);
        let result = callback(self);
        self.writer = previous;
        result
    }

    fn append_under_writer(&mut self, event: EventEnvelope) -> Result<u64, EventLogError> {
        if self.uncertain_append {
            let reopened = Self::open_for_append(&self.path)?;
            if reopened.next_sequence < self.next_sequence {
                return Err(
                    event_io_error("history regressed", io::ErrorKind::InvalidData.into()).into(),
                );
            }
            self.next_sequence = reopened.next_sequence;
            self.owners = reopened.owners;
        }
        let parent = AuditParent::open(&self.path, true)?
            .ok_or_else(|| event_io_error("parent open", io::ErrorKind::NotFound.into()))?;
        let mut file = parent.open_append()?;
        self.append_with_file(event, &mut file, || {
            #[cfg(test)]
            if FAIL_NEXT_DIRECTORY_SYNC.replace(false) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            parent.sync_directory()
        })
    }

    pub(crate) fn append_uncertain(&self) -> bool {
        self.uncertain_append
    }

    fn append_with_file(
        &mut self,
        mut event: EventEnvelope,
        file: &mut impl EventAppendFile,
        sync_directory: impl FnOnce() -> io::Result<()>,
    ) -> Result<u64, EventLogError> {
        let sequence = self.next_sequence;
        event.sequence_no = Some(sequence);
        let mut encoded = serde_json::to_vec(&event)
            .map_err(|source| EventLogError::InvalidEvent { line: 0, source })?;
        encoded.push(b'\n');
        self.uncertain_append = true;
        file.write_all(&encoded)
            .map_err(|error| event_io_error("append write", error))?;
        file.sync_data()
            .map_err(|error| event_io_error("append file sync", error))?;
        sync_directory().map_err(|error| event_io_error("append directory sync", error))?;
        self.next_sequence = sequence
            .checked_add(1)
            .ok_or(EventLogError::SequenceOverflow)?;
        self.uncertain_append = false;
        self.owners.insert(event.event_id, event.loop_run_id);
        Ok(sequence)
    }

    pub fn read_all(&self) -> Result<Vec<EventEnvelope>, EventLogError> {
        let Some(file) = self.open_history()? else {
            return Ok(Vec::new());
        };
        let reader = BufReader::new(file);
        let mut events = Vec::new();
        for (index, line) in reader.lines().enumerate() {
            let line = line.map_err(|error| event_io_error("history read", error))?;
            if line.trim().is_empty() {
                continue;
            }
            events.push(
                serde_json::from_str::<EventEnvelope>(&line).map_err(|source| {
                    EventLogError::InvalidEvent {
                        line: index + 1,
                        source,
                    }
                })?,
            );
        }
        Ok(events)
    }

    pub(crate) fn contains_run_identity(
        &self,
        loop_run_id: &str,
        task_run_id: &str,
    ) -> Result<bool, EventLogError> {
        // Serial history query only; it does not atomically claim an identity.
        let Some(file) = self.open_history()? else {
            return Ok(false);
        };
        // P13 holds the first call before either model ledger can contain it.
        let first_call = format!("call-{loop_run_id}-step-1");
        let initial = format!("{loop_run_id}:attempt:1");
        let conflict = repair_conflict(task_run_id, Some(&initial), &first_call);
        let mut found = false;
        for (index, line) in BufReader::new(file).lines().enumerate() {
            let line = line.map_err(|error| event_io_error("history read", error))?;
            if line.trim().is_empty() {
                continue;
            }
            let event: EventEnvelope =
                serde_json::from_str(&line).map_err(|source| EventLogError::InvalidEvent {
                    line: index + 1,
                    source,
                })?;
            found |= event.loop_run_id.as_deref() == Some(loop_run_id)
                || conflict.as_ref().is_some_and(|check| check(&event))
                || (conflict.is_none()
                    && event.event_type == "attempt_started"
                    && event.payload["repair_claim"]["model_call_id"].as_str()
                        == Some(first_call.as_str()))
                || event.task_run_id.as_deref() == Some(task_run_id)
                // Legacy loop starts can carry only a payload task binding.
                || (event.event_type == "loop_started"
                    && event.payload["task_run_id"].as_str() == Some(task_run_id))
                || (event.aggregate_type == "loop_run" && event.aggregate_id == loop_run_id)
                || (event.aggregate_type == "task_run" && event.aggregate_id == task_run_id);
        }
        Ok(found)
    }

    pub(crate) fn guard_repair_identity(
        &mut self,
        task_run_id: &str,
        attempt_id: Option<&str>,
        model_call_id: &str,
    ) -> Result<bool, EventLogError> {
        let Some(conflict) = repair_conflict(task_run_id, attempt_id, model_call_id) else {
            return Ok(false);
        };
        // Refresh stale handles under the same writer as reserve_repair. The log
        // retains the guard through startup and any subsequent model dispatch.
        let _writer = self.try_run_writer()?;
        let file = self
            .open_history()?
            .ok_or(io::ErrorKind::NotFound)
            .map_err(io::Error::from)?;
        let mut found = false;
        Self::scan_records(file, |event| {
            found |= conflict(&event);
        })?;
        Ok(found)
    }

    pub fn read_page(
        &self,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<EventEnvelope>, EventLogError> {
        if limit == 0 {
            return Ok(Vec::new());
        }

        let Some(file) = self.open_history()? else {
            return Ok(Vec::new());
        };
        let reader = BufReader::new(file);
        let mut events = Vec::with_capacity(limit);
        let mut event_index = 0usize;
        for (line_index, line) in reader.lines().enumerate() {
            let line = line.map_err(|error| event_io_error("history read", error))?;
            if line.trim().is_empty() {
                continue;
            }
            if event_index < offset {
                event_index += 1;
                continue;
            }
            events.push(
                serde_json::from_str::<EventEnvelope>(&line).map_err(|source| {
                    EventLogError::InvalidEvent {
                        line: line_index + 1,
                        source,
                    }
                })?,
            );
            event_index += 1;
            if events.len() == limit {
                break;
            }
        }
        Ok(events)
    }

    /// A sealed prefix can still have lost an entire acknowledged suffix.
    pub(crate) fn covers_acknowledged_history(&self, last: u64) -> bool {
        !self.uncertain_append && last >= self.next_sequence.saturating_sub(1)
    }

    fn open_history(&self) -> io::Result<Option<File>> {
        let Some(parent) = AuditParent::open(&self.path, false)? else {
            return Ok(None);
        };
        parent.open_read()
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static FAIL_NEXT_DIRECTORY_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

trait EventAppendFile: Write {
    fn sync_data(&mut self) -> io::Result<()>;
}

impl EventAppendFile for File {
    fn sync_data(&mut self) -> io::Result<()> {
        File::sync_data(self)
    }
}

fn event_io_error(stage: &str, error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!("event log {stage} failed: {:?}", error.kind()),
    )
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    fn event() -> EventEnvelope {
        EventEnvelope::new(
            "loop_run",
            "event",
            "probe",
            "loop",
            "correlation",
            serde_json::json!({}),
        )
        .unwrap()
    }

    #[test]
    fn writer_release_is_not_delayed_by_a_duplicate_descriptor() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("events.jsonl");
        let mut log = EventLog::open(&path).unwrap();
        let writer = log.try_run_writer().unwrap();
        let duplicate = writer.lock.file().try_clone().unwrap();
        let mut next = EventLog::open(&path).unwrap();
        drop(log);
        assert!(matches!(
            next.try_run_writer(),
            Err(EventLogError::WriterBusy)
        ));
        drop(writer);
        let _next_writer = next.try_run_writer().unwrap();
        drop(duplicate);
        assert!(matches!(
            EventLog::open(&path).unwrap().try_run_writer(),
            Err(EventLogError::WriterBusy)
        ));
    }

    #[test]
    fn append_respects_another_writer_and_releases_its_temporary_writer() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("events.jsonl");
        let mut log = EventLog::open(&path).unwrap();
        let mut other = EventLog::open(&path).unwrap();
        let guard = other.try_run_writer().unwrap();
        assert!(matches!(
            log.append(event()),
            Err(EventLogError::WriterBusy)
        ));
        drop(guard);
        drop(other);
        assert_eq!(log.append(event()).unwrap(), 1);
        let mut next = EventLog::open(&path).unwrap();
        let _guard = next.try_run_writer().unwrap();
    }

    #[test]
    fn append_cannot_use_a_writer_only_held_by_a_scoped_guard() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("events.jsonl");
        let mut log = EventLog::open(&path).unwrap();
        let mut other = EventLog::open(&path).unwrap();
        let writer = log.try_scoped_writer().unwrap();
        assert!(matches!(
            other.try_run_writer(),
            Err(EventLogError::WriterBusy)
        ));
        assert!(matches!(
            log.append(event()),
            Err(EventLogError::WriterBusy)
        ));
        assert_eq!(log.append_with_writer(event(), &writer).unwrap(), 1);
        drop(writer);
        assert!(other.try_run_writer().is_ok());
    }

    #[test]
    fn existing_history_requires_a_sealed_log_and_never_initializes_it() {
        let root = tempfile::tempdir().unwrap();
        let parent = root.path().join("parent");
        let path = parent.join("events.jsonl");
        assert!(EventLog::read_existing(&path).is_err());
        assert!(!parent.exists());
        fs::create_dir(&parent).unwrap();
        assert!(EventLog::read_existing(&path).is_err());
        assert!(!path.exists());
        let bytes = serde_json::to_vec(&event()).unwrap();
        fs::write(&path, &bytes).unwrap();
        assert!(matches!(
            EventLog::read_existing(&path),
            Err(EventLogError::UnterminatedRecord { line: 1 })
        ));
        assert_eq!(fs::read(&path).unwrap(), bytes);
        let mut sealed = bytes;
        sealed.push(b'\n');
        fs::write(&path, &sealed).unwrap();
        let history = EventLog::read_existing(&path).unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].event_id, "event");
        assert_eq!(fs::read(&path).unwrap(), sealed);
    }

    #[test]
    fn identity_query_rejects_replaced_leaf_and_parent_without_reading_target() {
        let root = tempfile::tempdir().unwrap();
        let parent = root.path().join("parent");
        fs::create_dir(&parent).unwrap();
        let path = parent.join("events.jsonl");
        let log = EventLog::open(&path).unwrap();
        let target = root.path().join("target.jsonl");
        fs::write(
            &target,
            format!("{}\n", serde_json::to_string(&event()).unwrap()),
        )
        .unwrap();
        fs::remove_file(&path).unwrap();
        symlink(&target, &path).unwrap();
        assert!(log.contains_run_identity("loop", "task").is_err());
        fs::remove_file(&path).unwrap();
        fs::remove_dir(&parent).unwrap();
        let other = root.path().join("other");
        fs::create_dir(&other).unwrap();
        fs::copy(&target, other.join("events.jsonl")).unwrap();
        symlink(&other, &parent).unwrap();
        assert!(log.contains_run_identity("loop", "task").is_err());
    }

    #[test]
    fn identity_query_missing_history_does_not_create_nodes() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("parent/events.jsonl");
        let log = EventLog::open(&path).unwrap();
        fs::remove_file(&path).unwrap();
        fs::remove_dir(path.parent().unwrap()).unwrap();
        assert!(!log.contains_run_identity("loop", "task").unwrap());
        assert!(!path.parent().unwrap().exists());
    }

    #[test]
    fn identity_match_does_not_hide_later_corrupt_record() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("events.jsonl");
        let mut log = EventLog::open(&path).unwrap();
        log.append(event()).unwrap();
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"\ninvalid\n")
            .unwrap();
        assert!(matches!(
            log.contains_run_identity("loop", "task"),
            Err(EventLogError::InvalidEvent { line: 3, .. })
        ));
    }

    #[test]
    fn pages_skip_prior_json_but_keep_physical_line_numbers_and_stop_at_limit() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("events.jsonl");
        let log = EventLog::open(&path).unwrap();
        fs::write(
            &path,
            format!(
                "\ninvalid\n\n{}\ninvalid\n",
                serde_json::to_string(&event()).unwrap()
            ),
        )
        .unwrap();
        assert_eq!(log.read_page(1, 1).unwrap().len(), 1);
        assert!(matches!(
            log.read_page(1, 2),
            Err(EventLogError::InvalidEvent { line: 5, .. })
        ));
        assert!(matches!(
            log.read_all(),
            Err(EventLogError::InvalidEvent { line: 2, .. })
        ));
    }

    #[test]
    fn queries_keep_unsealed_tail_semantics_distinct_from_reopen() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("events.jsonl");
        let log = EventLog::open(&path).unwrap();
        let recorded = event();
        fs::write(&path, serde_json::to_vec(&recorded).unwrap()).unwrap();
        assert_eq!(log.read_all().unwrap(), vec![recorded.clone()]);
        assert_eq!(log.read_page(0, 1).unwrap(), vec![recorded]);
        assert!(log.contains_run_identity("loop", "task").unwrap());
        assert!(matches!(
            EventLog::open(&path),
            Err(EventLogError::UnterminatedRecord { line: 1 })
        ));
    }

    #[test]
    fn query_utf8_errors_are_not_skipped_before_offset_or_after_identity_match() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("events.jsonl");
        let log = EventLog::open(&path).unwrap();
        let mut bytes = serde_json::to_vec(&event()).unwrap();
        bytes.extend_from_slice(b"\n\xff\n");
        fs::write(&path, &bytes).unwrap();
        assert_eq!(log.read_page(0, 1).unwrap().len(), 1);
        for error in [
            log.read_page(2, 1).unwrap_err(),
            log.contains_run_identity("loop", "task").unwrap_err(),
        ] {
            assert!(
                matches!(error, EventLogError::Io(ref source) if source.kind() == io::ErrorKind::InvalidData)
            );
        }
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }

    #[derive(Default)]
    struct AppendProbe {
        bytes: Vec<u8>,
        synced_bytes: Vec<u8>,
        write_limit: Option<usize>,
        fail_sync: bool,
        calls: std::rc::Rc<std::cell::RefCell<Vec<&'static str>>>,
    }

    impl Write for AppendProbe {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.calls.borrow_mut().push("write");
            let count = match self.write_limit {
                Some(limit) if self.bytes.len() >= limit => {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "synthetic private write detail",
                    ))
                }
                Some(limit) => bytes.len().min(limit - self.bytes.len()),
                None => bytes.len(),
            };
            self.bytes.extend_from_slice(&bytes[..count]);
            Ok(count)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl EventAppendFile for AppendProbe {
        fn sync_data(&mut self) -> io::Result<()> {
            self.calls.borrow_mut().push("file sync");
            if self.fail_sync {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "synthetic private sync detail",
                ));
            }
            self.synced_bytes = self.bytes.clone();
            Ok(())
        }
    }

    #[test]
    fn append_ack_and_sequence_follow_complete_record_file_sync_and_directory_sync() {
        let mut log = EventLog {
            owners: Default::default(),
            path: PathBuf::new(),
            next_sequence: 7,
            uncertain_append: false,
            writer: None,
        };
        let mut probe = AppendProbe::default();
        let calls = probe.calls.clone();
        let sequence = log
            .append_with_file(event(), &mut probe, || {
                calls.borrow_mut().push("directory sync");
                Ok(())
            })
            .unwrap();
        assert_eq!(sequence, 7);
        assert_eq!(log.next_sequence, 8);
        assert_eq!(
            *calls.borrow(),
            vec!["write", "file sync", "directory sync"]
        );
        assert!(probe.bytes.ends_with(b"\n"));
        assert_eq!(probe.synced_bytes, probe.bytes);
        assert_eq!(
            serde_json::from_slice::<EventEnvelope>(&probe.bytes)
                .unwrap()
                .sequence_no,
            Some(7)
        );
    }

    #[test]
    fn append_write_and_file_sync_failures_short_circuit_without_sequence_advance() {
        for write_failure in [true, false] {
            let mut log = EventLog {
                owners: Default::default(),
                path: PathBuf::new(),
                next_sequence: 7,
                uncertain_append: false,
                writer: None,
            };
            let mut probe = AppendProbe {
                write_limit: write_failure.then_some(1),
                fail_sync: !write_failure,
                ..AppendProbe::default()
            };
            let error = log
                .append_with_file(event(), &mut probe, || {
                    panic!("directory sync must not run")
                })
                .unwrap_err();
            assert_eq!(log.next_sequence, 7);
            assert!(!probe.bytes.is_empty());
            let expected = if write_failure {
                "append write"
            } else {
                "append file sync"
            };
            assert!(
                matches!(error, EventLogError::Io(ref source) if source.kind() == io::ErrorKind::PermissionDenied)
            );
            assert!(error.to_string().contains(expected));
            assert!(!format!("{error:?}").contains("synthetic private"));
            assert_eq!(probe.calls.borrow().contains(&"file sync"), !write_failure);
        }
    }

    #[test]
    fn append_directory_sync_failure_keeps_uncertain_record_and_does_not_advance_sequence() {
        let mut log = EventLog {
            owners: Default::default(),
            path: PathBuf::new(),
            next_sequence: 7,
            uncertain_append: false,
            writer: None,
        };
        let mut probe = AppendProbe::default();
        let calls = probe.calls.clone();
        let error = log
            .append_with_file(event(), &mut probe, || {
                calls.borrow_mut().push("directory sync");
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "synthetic private directory detail",
                ))
            })
            .unwrap_err();
        assert_eq!(log.next_sequence, 7);
        assert_eq!(probe.synced_bytes, probe.bytes);
        assert!(probe.bytes.ends_with(b"\n"));
        assert_eq!(
            *calls.borrow(),
            vec!["write", "file sync", "directory sync"]
        );
        assert!(
            matches!(error, EventLogError::Io(ref source) if source.kind() == io::ErrorKind::PermissionDenied)
        );
        assert!(error.to_string().contains("append directory sync"));
        assert!(!format!("{error:?}").contains("synthetic private"));
    }

    #[test]
    fn ordinary_append_after_failed_sync_checks_tail_and_recovers_sequence() {
        for truncate in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("events.jsonl");
            let mut log = EventLog::open(&path).unwrap();
            let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
            let fail = || Err(io::ErrorKind::Interrupted.into());
            assert!(log.append_with_file(event(), &mut file, fail).is_err());
            let mut policy = event();
            policy.event_id = "policy".into();
            if truncate {
                let bytes = fs::read(&path).unwrap();
                let tail = &bytes[..bytes.len() - 1];
                fs::write(&path, tail).unwrap();
                assert!(matches!(
                    log.append(policy),
                    Err(EventLogError::UnterminatedRecord { .. })
                ));
                assert_eq!(fs::read(&path).unwrap(), tail);
            } else {
                assert_eq!(log.append(policy).unwrap(), 2);
                log.ensure_notification(event()).unwrap();
                assert_eq!(log.read_all().unwrap().len(), 2);
            }
        }
    }

    #[test]
    fn pending_notice_after_uncertain_append_recovers_sequence_without_duplicate() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.jsonl");
        let mut log = EventLog::open(&path).unwrap();
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        assert!(log
            .append_with_file(
                event(),
                &mut file,
                || Err(io::ErrorKind::Interrupted.into())
            )
            .is_err());
        assert_eq!(log.next_sequence, 1);
        log.ensure_notification(event()).unwrap();
        assert_eq!(log.next_sequence, 2);
        assert_eq!(log.read_all().unwrap().len(), 1);
        let mut other = event();
        other.event_id = "next".into();
        assert_eq!(log.append(other).unwrap(), 2);
        let bytes = fs::read(&path).unwrap();
        fs::write(&path, &bytes[..bytes.len() - 1]).unwrap();
        assert!(matches!(
            log.ensure_notification(event()),
            Err(EventLogError::UnterminatedRecord { .. })
        ));
        assert_eq!(fs::read(&path).unwrap(), &bytes[..bytes.len() - 1]);
    }

    #[test]
    fn existing_sequence_exhaustion_can_fail_after_writing_max_record() {
        // Characterization only: this slice does not move the overflow check.
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("events.jsonl");
        let mut previous = event();
        previous.sequence_no = Some(u64::MAX - 1);
        fs::write(
            &path,
            format!("{}\n", serde_json::to_string(&previous).unwrap()),
        )
        .unwrap();
        let mut log = EventLog::open(&path).unwrap();
        assert!(matches!(
            log.append(event()),
            Err(EventLogError::SequenceOverflow)
        ));
        assert_eq!(log.next_sequence, u64::MAX);
        assert_eq!(
            log.read_all().unwrap().last().unwrap().sequence_no,
            Some(u64::MAX)
        );
        let bytes = fs::read(&path).unwrap();
        assert!(matches!(
            EventLog::open(&path),
            Err(EventLogError::SequenceOverflow)
        ));
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
}
