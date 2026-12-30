use crate::audit_store::AuditParent;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use thiserror::Error;

mod inspection;
pub use inspection::{InboxHistoryInspection, InboxInspectionError};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CommandKind {
    Steer,
    Pause,
    Resume,
    Cancel,
    Approve,
    Takeover,
    RejectAction,
    NewTask,
}

impl CommandKind {
    pub(crate) fn transition_allowed(self, status: crate::domain::LoopStatus) -> bool {
        use crate::domain::LoopStatus::{Paused, Running};
        match self {
            Self::Pause => status == Running,
            Self::Resume => status == Paused,
            Self::Cancel | Self::Takeover | Self::RejectAction => {
                matches!(status, Running | Paused)
            }
            _ => true,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CommandStatus {
    Pending,
    Classified,
    Applied,
    Rejected,
    Conflict,
    Expired,
    WaitingHuman,
    Superseded,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct UserCommand {
    pub command_id: String,
    pub actor_ref: String,
    pub project_id: String,
    pub goal_id: String,
    pub task_run_id: String,
    pub loop_run_id: String,
    pub command_kind: CommandKind,
    pub correlation_id: String,
    pub expected_object_version: Option<u64>,
    pub requested_at: String,
    pub payload: Value,
}

impl UserCommand {
    pub(crate) fn rejection_target(&self) -> Option<&str> {
        if self.command_kind != CommandKind::RejectAction || self.payload.as_object()?.len() != 1 {
            return None;
        }
        self.payload["approval_request_id"]
            .as_str()
            .filter(|id| !id.trim().is_empty())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new(
        command_id: impl Into<String>,
        actor_ref: impl Into<String>,
        project_id: impl Into<String>,
        goal_id: impl Into<String>,
        task_run_id: impl Into<String>,
        loop_run_id: impl Into<String>,
        command_kind: CommandKind,
        correlation_id: impl Into<String>,
        payload: Value,
    ) -> Result<Self, UserCommandInboxError> {
        let command_id = command_id.into();
        let actor_ref = actor_ref.into();
        let project_id = project_id.into();
        let goal_id = goal_id.into();
        let task_run_id = task_run_id.into();
        let loop_run_id = loop_run_id.into();
        let correlation_id = correlation_id.into();
        let command = Self {
            command_id,
            actor_ref,
            project_id,
            goal_id,
            task_run_id,
            loop_run_id,
            command_kind,
            correlation_id,
            expected_object_version: None,
            requested_at: Utc::now().to_rfc3339(),
            payload,
        };
        command.validate()?;
        Ok(command)
    }

    pub(crate) fn validate(&self) -> Result<(), UserCommandInboxError> {
        for (field, value) in [
            ("command_id", &self.command_id),
            ("actor_ref", &self.actor_ref),
            ("project_id", &self.project_id),
            ("goal_id", &self.goal_id),
            ("task_run_id", &self.task_run_id),
            ("loop_run_id", &self.loop_run_id),
            ("correlation_id", &self.correlation_id),
        ] {
            if value.trim().is_empty() {
                return Err(UserCommandInboxError::MissingField { field });
            }
        }
        if let Some(field) = sensitive_payload_field(&self.payload) {
            return Err(UserCommandInboxError::SensitivePayload { field });
        }
        Ok(())
    }

    fn same_intent(&self, other: &Self) -> bool {
        self.command_id == other.command_id
            && self.actor_ref == other.actor_ref
            && self.project_id == other.project_id
            && self.goal_id == other.goal_id
            && self.task_run_id == other.task_run_id
            && self.loop_run_id == other.loop_run_id
            && self.command_kind == other.command_kind
            && self.correlation_id == other.correlation_id
            && self.expected_object_version == other.expected_object_version
            && self.payload == other.payload
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UserCommandEntry {
    pub command: UserCommand,
    pub status: CommandStatus,
    pub updated_at: String,
}

#[derive(Debug, Error)]
pub enum UserCommandInboxError {
    #[error("user command inbox I/O failed: {message}")]
    Io { message: String },
    #[error("user command inbox line {line} is invalid JSON: {message}")]
    InvalidJson { line: usize, message: String },
    #[error("user command contains forbidden sensitive field: {field}")]
    SensitivePayload { field: String },
    #[error("user command field is empty: {field}")]
    MissingField { field: &'static str },
    #[error("command_id already exists with different command content: {command_id}")]
    CommandIdConflict { command_id: String },
    #[error("command_id was not found: {command_id}")]
    CommandNotFound { command_id: String },
    #[error("user command input ended with an incomplete line")]
    PartialLineAtEof,
    #[error("user command line exceeds maximum size of {max_bytes} bytes")]
    InputLineTooLong { max_bytes: usize },
}

/// The result of one non-blocking read from an injected command source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandRead {
    Data(Vec<u8>),
    NoInput,
    Eof,
}

/// A source that never waits for more command input.
pub trait NonBlockingCommandReader {
    fn read_available(&mut self) -> Result<CommandRead, UserCommandInboxError>;
}

/// Adapts an injected [`Read`] implementation to the non-blocking command
/// reader contract. The caller must provide a reader that is already
/// configured not to block; this type only maps the read result.
pub struct ReadCommandReader<R> {
    reader: R,
}

impl<R> ReadCommandReader<R> {
    pub fn new(reader: R) -> Self {
        Self { reader }
    }
}

impl<R: Read> NonBlockingCommandReader for ReadCommandReader<R> {
    fn read_available(&mut self) -> Result<CommandRead, UserCommandInboxError> {
        let mut bytes = [0_u8; 8192];
        match self.reader.read(&mut bytes) {
            Ok(0) => Ok(CommandRead::Eof),
            Ok(count) => Ok(CommandRead::Data(bytes[..count].to_vec())),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ) =>
            {
                Ok(CommandRead::NoInput)
            }
            Err(error) => Err(io_error(error)),
        }
    }
}

/// Unix file-descriptor adapter for stdin, pipes, and other byte streams.
///
/// The descriptor is read with `O_NONBLOCK`. On Linux, `stdin()` opens a new
/// file description so the caller's terminal flags are untouched. The general
/// `from_fd` adapter duplicates the fd, and restores the shared file status
/// flags when it is dropped. Multiple adapters over the same open file
/// description are unsupported: all duplicated fds observe `O_NONBLOCK` while
/// any adapter is alive, and each drop restores only its own flag snapshot.
/// Windows has no implementation here yet; use
/// [`ReadCommandReader`] with a platform-owned non-blocking `Read`
/// implementation there.
#[cfg(unix)]
pub struct UnixCommandReader {
    file: std::fs::File,
    restore_flags: Option<i32>,
}

#[cfg(unix)]
impl UnixCommandReader {
    pub fn from_fd(fd: std::os::fd::RawFd) -> Result<Self, UserCommandInboxError> {
        use std::os::fd::FromRawFd;

        let duplicated_fd = unsafe { libc::dup(fd) };
        if duplicated_fd < 0 {
            return Err(io_error(std::io::Error::last_os_error()));
        }

        let file = unsafe { std::fs::File::from_raw_fd(duplicated_fd) };
        let flags = unsafe { libc::fcntl(duplicated_fd, libc::F_GETFL) };
        if flags < 0 {
            return Err(io_error(std::io::Error::last_os_error()));
        }
        if unsafe { libc::fcntl(duplicated_fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
            return Err(io_error(std::io::Error::last_os_error()));
        }
        Ok(Self {
            file,
            restore_flags: Some(flags),
        })
    }

    #[cfg(target_os = "linux")]
    pub fn stdin() -> Result<Self, UserCommandInboxError> {
        use std::os::unix::fs::OpenOptionsExt;

        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open("/proc/self/fd/0")
            .map_err(io_error)?;
        Ok(Self {
            file,
            restore_flags: None,
        })
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    pub fn stdin() -> Result<Self, UserCommandInboxError> {
        use std::os::fd::AsRawFd;

        Self::from_fd(std::io::stdin().as_raw_fd())
    }
}

#[cfg(unix)]
impl Drop for UnixCommandReader {
    fn drop(&mut self) {
        if let Some(flags) = self.restore_flags {
            use std::os::fd::AsRawFd;
            // dup shares the open file description, and therefore its status flags.
            unsafe {
                libc::fcntl(self.file.as_raw_fd(), libc::F_SETFL, flags);
            }
        }
    }
}

#[cfg(unix)]
impl NonBlockingCommandReader for UnixCommandReader {
    fn read_available(&mut self) -> Result<CommandRead, UserCommandInboxError> {
        ReadCommandReader::new(&mut self.file).read_available()
    }
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandPollResult {
    NoInput,
    Command(UserCommand),
    Eof,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandDrainStopReason {
    LimitReached,
    NoInput,
    Eof,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandDrainResult {
    pub commands: Vec<UserCommand>,
    pub stop_reason: CommandDrainStopReason,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeTickResult {
    pub commands: Vec<UserCommand>,
    pub stop_reason: CommandDrainStopReason,
    pub applied_count: usize,
}

#[derive(Debug)]
pub enum RuntimeTickError<E> {
    Poll(UserCommandInboxError),
    SafeBoundary {
        command_index: usize,
        command_id: String,
        applied_count: usize,
        source: E,
    },
}

pub struct RuntimeTick;

impl RuntimeTick {
    /// Drains one bounded command batch and invokes the supplied callback in
    /// input order. The callback is the caller's safe-boundary operation; this
    /// helper does not mutate controller state by itself.
    pub fn run<R, F, E>(
        poller: &mut CommandPoller<R>,
        max_commands: usize,
        mut apply_at_safe_boundary: F,
    ) -> Result<RuntimeTickResult, RuntimeTickError<E>>
    where
        R: NonBlockingCommandReader,
        F: FnMut(&UserCommand) -> Result<(), E>,
    {
        let drain = poller
            .poll_many(max_commands)
            .map_err(RuntimeTickError::Poll)?;
        let mut applied_count = 0;
        for (command_index, command) in drain.commands.iter().enumerate() {
            if let Err(source) = apply_at_safe_boundary(command) {
                return Err(RuntimeTickError::SafeBoundary {
                    command_index,
                    command_id: command.command_id.clone(),
                    applied_count,
                    source,
                });
            }
            applied_count += 1;
        }
        Ok(RuntimeTickResult {
            commands: drain.commands,
            stop_reason: drain.stop_reason,
            applied_count,
        })
    }
}

/// Maximum command line size used by [`CommandPoller::new`].
pub const DEFAULT_MAX_COMMAND_LINE_BYTES: usize = 1024 * 1024;

/// Incrementally extracts complete JSONL commands without treating partial bytes
/// as a command. The reader is injected so platform-specific descriptors remain
/// outside this domain module and the state machine is deterministic in tests.
pub struct CommandPoller<R: NonBlockingCommandReader> {
    reader: R,
    buffer: Vec<u8>,
    line_number: usize,
    max_line_bytes: usize,
    eof: bool,
}

impl<R: NonBlockingCommandReader> CommandPoller<R> {
    pub fn new(reader: R) -> Self {
        Self::new_with_max_line_bytes(reader, DEFAULT_MAX_COMMAND_LINE_BYTES)
    }

    pub fn new_with_max_line_bytes(reader: R, max_line_bytes: usize) -> Self {
        Self {
            reader,
            buffer: Vec::new(),
            line_number: 0,
            max_line_bytes,
            eof: false,
        }
    }

    pub fn poll(&mut self) -> Result<CommandPollResult, UserCommandInboxError> {
        loop {
            if let Some(line) = self.take_complete_line()? {
                if line.trim().is_empty() {
                    continue;
                }
                let command = serde_json::from_str::<UserCommand>(&line).map_err(|error| {
                    UserCommandInboxError::InvalidJson {
                        line: self.line_number,
                        message: error.to_string(),
                    }
                })?;
                command.validate()?;
                return Ok(CommandPollResult::Command(command));
            }
            self.ensure_partial_line_within_limit()?;
            if self.eof {
                return if self.buffer.is_empty() {
                    Ok(CommandPollResult::Eof)
                } else {
                    Err(UserCommandInboxError::PartialLineAtEof)
                };
            }
            match self.reader.read_available()? {
                CommandRead::Data(bytes) if bytes.is_empty() => {
                    return Ok(CommandPollResult::NoInput);
                }
                CommandRead::Data(bytes) => self.buffer.extend(bytes),
                CommandRead::NoInput => return Ok(CommandPollResult::NoInput),
                CommandRead::Eof => self.eof = true,
            }
        }
    }

    pub fn poll_many(
        &mut self,
        max_commands: usize,
    ) -> Result<CommandDrainResult, UserCommandInboxError> {
        if max_commands == 0 {
            return Ok(CommandDrainResult {
                commands: Vec::new(),
                stop_reason: CommandDrainStopReason::LimitReached,
            });
        }

        let mut commands = Vec::with_capacity(max_commands.min(8));
        while commands.len() < max_commands {
            match self.poll()? {
                CommandPollResult::Command(command) => commands.push(command),
                CommandPollResult::NoInput => {
                    return Ok(CommandDrainResult {
                        commands,
                        stop_reason: CommandDrainStopReason::NoInput,
                    });
                }
                CommandPollResult::Eof => {
                    return Ok(CommandDrainResult {
                        commands,
                        stop_reason: CommandDrainStopReason::Eof,
                    });
                }
            }
        }

        Ok(CommandDrainResult {
            commands,
            stop_reason: CommandDrainStopReason::LimitReached,
        })
    }

    fn take_complete_line(&mut self) -> Result<Option<String>, UserCommandInboxError> {
        let Some(newline) = self.buffer.iter().position(|byte| *byte == b'\n') else {
            return Ok(None);
        };
        if newline > self.max_line_bytes {
            return Err(UserCommandInboxError::InputLineTooLong {
                max_bytes: self.max_line_bytes,
            });
        }
        let line_bytes: Vec<u8> = self.buffer.drain(..=newline).collect();
        self.line_number += 1;
        let line_bytes = line_bytes.strip_suffix(b"\n").unwrap_or(&line_bytes);
        let line_bytes = line_bytes.strip_suffix(b"\r").unwrap_or(line_bytes);
        let line = String::from_utf8(line_bytes.to_vec()).map_err(|error| {
            UserCommandInboxError::InvalidJson {
                line: self.line_number,
                message: format!("input is not valid UTF-8: {error}"),
            }
        })?;
        Ok(Some(line))
    }

    fn ensure_partial_line_within_limit(&self) -> Result<(), UserCommandInboxError> {
        if !self.buffer.contains(&b'\n') && self.buffer.len() > self.max_line_bytes {
            return Err(UserCommandInboxError::InputLineTooLong {
                max_bytes: self.max_line_bytes,
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct UserCommandInbox {
    path: PathBuf,
}

impl UserCommandInbox {
    pub fn open(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub(crate) fn path(&self) -> &std::path::Path {
        &self.path
    }

    pub fn submit(&self, command: UserCommand) -> Result<UserCommandEntry, UserCommandInboxError> {
        command.validate()?;
        let (parent, lock) = self
            .locked_history(true)?
            .ok_or_else(|| inbox_io_error("append open", std::io::ErrorKind::NotFound.into()))?;
        if let Some(existing) = Self::latest_locked(&lock, &command.command_id)? {
            if !existing.command.same_intent(&command) {
                return Err(UserCommandInboxError::CommandIdConflict {
                    command_id: command.command_id,
                });
            }
            return Ok(existing);
        }
        let entry = UserCommandEntry {
            command,
            status: CommandStatus::Pending,
            updated_at: Utc::now().to_rfc3339(),
        };
        Self::append_locked(&parent, &lock, &entry, &mut InboxDisk)?;
        Ok(entry)
    }

    pub fn update_status(
        &self,
        command_id: &str,
        status: CommandStatus,
    ) -> Result<UserCommandEntry, UserCommandInboxError> {
        let missing = || UserCommandInboxError::CommandNotFound {
            command_id: command_id.into(),
        };
        let (parent, lock) = self.locked_history(false)?.ok_or_else(missing)?;
        let existing = Self::latest_locked(&lock, command_id)?.ok_or_else(missing)?;
        let entry = UserCommandEntry {
            command: existing.command,
            status,
            updated_at: Utc::now().to_rfc3339(),
        };
        Self::append_locked(&parent, &lock, &entry, &mut InboxDisk)?;
        Ok(entry)
    }

    /// Record that the matching cancel request is observed and waiting for a
    /// safe boundary. Repeated observations do not append duplicate receipts,
    /// and a terminal state is never downgraded.
    /// Returns None for a missing or mismatched cancel, otherwise its latest
    /// receipt. Version and transition checks remain at the application boundary.
    pub fn mark_cancel_waiting_for_boundary(
        &self,
        project_id: &str,
        goal_id: &str,
        task_run_id: &str,
        loop_run_id: &str,
        command_id: &str,
    ) -> Result<Option<UserCommandEntry>, UserCommandInboxError> {
        let Some((parent, lock)) = self.locked_history(false)? else {
            return Ok(None);
        };
        let Some(existing) = Self::latest_locked(&lock, command_id)? else {
            return Ok(None);
        };
        if existing.command.project_id != project_id
            || existing.command.goal_id != goal_id
            || existing.command.task_run_id != task_run_id
            || existing.command.loop_run_id != loop_run_id
            || existing.command.command_kind != CommandKind::Cancel
        {
            return Ok(None);
        }
        if existing.status != CommandStatus::Pending {
            return Ok(Some(existing));
        }
        Self::classify_cancel(&parent, &lock, existing).map(Some)
    }

    fn classify_cancel(
        parent: &AuditParent,
        mut lock: &File,
        existing: UserCommandEntry,
    ) -> Result<UserCommandEntry, UserCommandInboxError> {
        existing.command.validate()?;
        // A parseable last row without a newline must not be joined to our receipt.
        use std::io::{Seek, SeekFrom};
        let mut last = [0];
        lock.seek(SeekFrom::End(-1))
            .and_then(|_| lock.read_exact(&mut last))
            .map_err(|error| inbox_io_error("read tail", error))?;
        if last[0] != b'\n' {
            return Err(UserCommandInboxError::PartialLineAtEof);
        }
        let entry = UserCommandEntry {
            command: existing.command,
            status: CommandStatus::Classified,
            updated_at: Utc::now().to_rfc3339(),
        };
        Self::append_locked(parent, lock, &entry, &mut InboxDisk)?;
        Ok(entry)
    }

    // Observation is advisory. Never wait for a writer, apply a command here,
    // or turn an observer failure into a retry of a billable provider call.
    pub(crate) fn observe_during_call<T>(
        &self,
        project: &str,
        goal: &str,
        task: &str,
        run: &str,
        call: impl FnOnce() -> T,
    ) -> T {
        use std::sync::mpsc::{channel, RecvTimeoutError, TryRecvError};
        use std::time::Duration;
        std::thread::scope(|scope| {
            let (stop, signal) = channel::<()>();
            let observer = std::thread::Builder::new().spawn_scoped(scope, move || {
                let mut observed_len = 0;
                while signal.recv_timeout(Duration::from_millis(200))
                    == Err(RecvTimeoutError::Timeout)
                {
                    let Ok(Some(parent)) = AuditParent::open(&self.path, false) else {
                        continue;
                    };
                    let Ok(Some(file)) = parent.open_read() else {
                        continue;
                    };
                    if file.try_lock().is_err() {
                        continue;
                    }
                    let Ok(metadata) = file.metadata() else {
                        continue;
                    };
                    // The inbox is append-only. Scan once per change, not per tick or ID.
                    if metadata.len() == observed_len {
                        continue;
                    }
                    let Ok(entries) = Self::pending_locked(&file, project, run) else {
                        break;
                    };
                    observed_len = metadata.len();
                    for entry in entries {
                        if signal.try_recv() != Err(TryRecvError::Empty) {
                            return;
                        }
                        if entry.status == CommandStatus::Pending
                            && entry.command.command_kind == CommandKind::Cancel
                            && entry.command.goal_id == goal
                            && entry.command.task_run_id == task
                            && Self::classify_cancel(&parent, &file, entry).is_err()
                        {
                            return;
                        }
                    }
                }
            });
            let result = call();
            drop(stop);
            if let Ok(observer) = observer {
                let _ = observer.join();
            }
            result
        })
    }

    pub fn latest(&self, command_id: &str) -> Result<UserCommandEntry, UserCommandInboxError> {
        let missing = || UserCommandInboxError::CommandNotFound {
            command_id: command_id.into(),
        };
        let (_parent, lock) = self.locked_history(false)?.ok_or_else(missing)?;
        Self::latest_locked(&lock, command_id)?.ok_or_else(missing)
    }

    pub fn read_all(&self) -> Result<Vec<UserCommandEntry>, UserCommandInboxError> {
        let Some((_parent, lock)) = self.locked_history(false)? else {
            return Ok(Vec::new());
        };
        Self::history_rows(&lock).collect()
    }

    pub fn pending_for_loop(
        &self,
        project_id: &str,
        loop_run_id: &str,
    ) -> Result<Vec<UserCommandEntry>, UserCommandInboxError> {
        let Some((_parent, lock)) = self.locked_history(false)? else {
            return Ok(Vec::new());
        };
        Self::pending_locked(&lock, project_id, loop_run_id)
    }

    fn pending_locked(
        lock: &File,
        project_id: &str,
        loop_run_id: &str,
    ) -> Result<Vec<UserCommandEntry>, UserCommandInboxError> {
        let mut pending: HashMap<String, (usize, UserCommandEntry)> = HashMap::new();
        for (position, row) in Self::history_rows(lock).enumerate() {
            let record = row?;
            if record.command.project_id == project_id
                && record.command.loop_run_id == loop_run_id
                && matches!(
                    record.status,
                    CommandStatus::Pending | CommandStatus::Classified
                )
            {
                // A cancel receipt updates the existing queue slot, not the enqueue order.
                if record.command.command_kind == CommandKind::Cancel
                    && record.status == CommandStatus::Classified
                {
                    if let Some((_, prior)) = pending.get_mut(&record.command.command_id) {
                        if prior.command == record.command {
                            *prior = record;
                            continue;
                        }
                    }
                }
                pending.insert(record.command.command_id.clone(), (position, record));
            } else {
                // The latest row wins globally, even if its target differs.
                pending.remove(&record.command.command_id);
            }
        }
        let mut ordered: Vec<_> = pending.into_values().collect();
        ordered.sort_unstable_by_key(|(position, _)| *position);
        Ok(ordered.into_iter().map(|(_, record)| record).collect())
    }

    fn latest_locked(
        file: &File,
        command_id: &str,
    ) -> Result<Option<UserCommandEntry>, UserCommandInboxError> {
        // A later row can supersede the match or make the history unreadable.
        let mut latest = None;
        for row in Self::history_rows(file) {
            let entry = row?;
            if entry.command.command_id == command_id {
                latest = Some(entry);
            }
        }
        Ok(latest)
    }

    // Lock the history itself: existing read-only retries need no writable sidecar.
    fn locked_history(
        &self,
        create: bool,
    ) -> Result<Option<(AuditParent, File)>, UserCommandInboxError> {
        let Some(parent) = AuditParent::open(&self.path, create)
            .map_err(|error| inbox_io_error("read parent", error))?
        else {
            return Ok(None);
        };
        let file = match parent
            .open_read()
            .map_err(|error| inbox_io_error("read open", error))?
        {
            Some(file) => file,
            None if create => parent
                .open_lock()
                .map_err(|error| inbox_io_error("create history", error))?,
            None => return Ok(None),
        };
        file.lock().map_err(|error| inbox_io_error("lock", error))?;
        Ok(Some((parent, file)))
    }

    fn history_rows(
        file: &File,
    ) -> impl Iterator<Item = Result<UserCommandEntry, UserCommandInboxError>> + '_ {
        BufReader::new(file)
            .lines()
            .enumerate()
            .filter_map(|(index, line)| {
                let line = match line {
                    Ok(line) if !line.trim().is_empty() => line,
                    Ok(_) => return None,
                    Err(error) => return Some(Err(inbox_io_error("read", error))),
                };
                Some(serde_json::from_str(&line).map_err(|error| {
                    UserCommandInboxError::InvalidJson {
                        line: index + 1,
                        message: error.to_string(),
                    }
                }))
            })
    }

    #[cfg(all(test, unix))]
    fn append_record(&self, record: &UserCommandEntry) -> Result<(), UserCommandInboxError> {
        self.append_record_with_io(record, &mut InboxDisk)
    }

    #[cfg(all(test, unix))]
    fn append_record_with_io(
        &self,
        record: &UserCommandEntry,
        io: &mut impl InboxIo,
    ) -> Result<(), UserCommandInboxError> {
        let (parent, lock) = self.locked_history(true)?.expect("history created");
        Self::append_locked(&parent, &lock, record, io)
    }

    // A failed append may leave partial or complete bytes. Never truncate on retry.
    fn append_locked(
        parent: &AuditParent,
        lock: &File,
        record: &UserCommandEntry,
        io: &mut impl InboxIo,
    ) -> Result<(), UserCommandInboxError> {
        use std::io::{Seek, SeekFrom};
        let length = lock
            .metadata()
            .map_err(|error| inbox_io_error("read tail metadata", error))?
            .len();
        if length > 0 {
            let mut reader = lock
                .try_clone()
                .map_err(|error| inbox_io_error("read tail", error))?;
            let mut last = [0];
            reader
                .seek(SeekFrom::End(-1))
                .and_then(|_| reader.read_exact(&mut last))
                .map_err(|error| inbox_io_error("read tail", error))?;
            if last[0] != b'\n' {
                return Err(UserCommandInboxError::PartialLineAtEof);
            }
        }
        let mut encoded =
            serde_json::to_vec(record).map_err(|error| UserCommandInboxError::InvalidJson {
                line: 0,
                message: error.to_string(),
            })?;
        encoded.push(b'\n');
        let mut file = parent
            .open_append()
            .map_err(|error| inbox_io_error("append open", error))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let identity = |file: &File| {
                file.metadata()
                    .map(|metadata| (metadata.dev(), metadata.ino()))
                    .map_err(|error| inbox_io_error("file identity", error))
            };
            if identity(lock)? != identity(&file)? {
                return Err(inbox_io_error(
                    "history changed",
                    std::io::ErrorKind::InvalidData.into(),
                ));
            }
        }
        #[cfg(test)]
        io.after_open(&file)
            .map_err(|error| inbox_io_error("append opened hook", error))?;
        io.write(&mut file, &encoded)
            .map_err(|error| inbox_io_error("append write", error))?;
        io.sync_file(&file)
            .map_err(|error| inbox_io_error("append file sync", error))?;
        io.sync_directory(parent)
            .map_err(|error| inbox_io_error("append directory sync", error))?;
        Ok(())
    }
}

trait InboxIo {
    #[cfg(test)]
    fn after_open(&mut self, _file: &File) -> std::io::Result<()> {
        Ok(())
    }

    fn write(&mut self, file: &mut File, encoded: &[u8]) -> std::io::Result<()> {
        file.write_all(encoded)
    }

    fn sync_file(&mut self, file: &File) -> std::io::Result<()> {
        file.sync_data()
    }

    fn sync_directory(&mut self, parent: &AuditParent) -> std::io::Result<()> {
        parent.sync_directory()
    }
}

struct InboxDisk;

impl InboxIo for InboxDisk {}

fn inbox_io_error(stage: &str, error: std::io::Error) -> UserCommandInboxError {
    UserCommandInboxError::Io {
        message: format!("inbox {stage} failed: {:?}", error.kind()),
    }
}

#[cfg(all(test, unix))]
mod io_tests;

fn sensitive_payload_field(value: &Value) -> Option<String> {
    match value {
        Value::Object(fields) => fields.iter().find_map(|(key, value)| {
            let normalized: String = key
                .chars()
                .filter(|character| character.is_ascii_alphanumeric())
                .map(|character| character.to_ascii_lowercase())
                .collect();
            if matches!(
                normalized.as_str(),
                "apikey"
                    | "authorization"
                    | "accesstoken"
                    | "bearertoken"
                    | "clientsecret"
                    | "cookie"
                    | "password"
                    | "privatekey"
                    | "refreshtoken"
                    | "secret"
                    | "sessiontoken"
                    | "sshkey"
                    | "token"
            ) {
                Some(key.clone())
            } else {
                sensitive_payload_field(value)
            }
        }),
        Value::Array(values) => values.iter().find_map(sensitive_payload_field),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => None,
    }
}

fn io_error(error: std::io::Error) -> UserCommandInboxError {
    UserCommandInboxError::Io {
        message: error.to_string(),
    }
}
