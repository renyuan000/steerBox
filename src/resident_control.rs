//! Isolated host-side control state machine; not a resident runtime or inbox consumer.
use crate::user_command_inbox::{CommandKind, UserCommand};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerIdentity {
    pub process_id: u32,
    pub worker_id: String,
    pub project_id: String,
    pub goal_id: String,
    pub task_run_id: String,
    pub loop_run_id: String,
    pub attempt_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerStatus {
    Running,
    Paused,
    Cancelled,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperationOutcome {
    Succeeded,
    Failed,
    Uncertain,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerSnapshot {
    pub identity: WorkerIdentity,
    pub status: WorkerStatus,
    pub in_flight: bool,
    pub pause_requested: bool,
    pub cancel_requested: bool,
    pub failure: bool,
    pub last_outcome: Option<OperationOutcome>,
    pub settlement_pending: bool,
    pub usage: u64,
}

/// The host must supply a complete bounded poll, including any read/parse error.
pub enum SourcePoll {
    Commands(Vec<UserCommand>),
    /// Commands decoded before a later read or parse failure in this poll.
    PartialFailure(Vec<UserCommand>),
    Eof,
    Failed,
}
pub trait CommandSource {
    fn poll(&mut self) -> SourcePoll;
}

pub struct ResidentControl {
    snapshot: WorkerSnapshot,
    polled_at_boundary: bool,
}

impl ResidentControl {
    pub fn new(identity: WorkerIdentity, usage: u64) -> Result<Self, &'static str> {
        if identity.process_id == 0
            || [
                &identity.worker_id,
                &identity.project_id,
                &identity.goal_id,
                &identity.task_run_id,
                &identity.loop_run_id,
                &identity.attempt_id,
            ]
            .iter()
            .any(|id| id.trim().is_empty())
        {
            return Err("invalid worker identity");
        }
        Ok(Self {
            snapshot: WorkerSnapshot {
                identity,
                status: WorkerStatus::Running,
                in_flight: false,
                pause_requested: false,
                cancel_requested: false,
                failure: false,
                last_outcome: None,
                settlement_pending: false,
                usage,
            },
            polled_at_boundary: false,
        })
    }

    pub fn snapshot(&self) -> WorkerSnapshot {
        self.snapshot.clone()
    }

    /// EOF and any source or validation failure are fatal to this worker.
    pub fn poll(&mut self, source: &mut impl CommandSource) {
        if matches!(
            self.snapshot.status,
            WorkerStatus::Cancelled | WorkerStatus::Failed
        ) {
            return;
        }
        self.polled_at_boundary = false;
        let poll_result = source.poll();
        let partial_failure = matches!(&poll_result, SourcePoll::PartialFailure(_));
        match poll_result {
            SourcePoll::Commands(commands) | SourcePoll::PartialFailure(commands) => {
                for command in commands {
                    if !self.apply_command(&command) {
                        self.fail();
                    }
                }
                if partial_failure {
                    self.fail();
                }
                if !self.snapshot.in_flight
                    && self.snapshot.status == WorkerStatus::Running
                    && !self.snapshot.cancel_requested
                    && !self.snapshot.failure
                    && !self.snapshot.settlement_pending
                {
                    self.polled_at_boundary = true;
                }
            }
            SourcePoll::Eof | SourcePoll::Failed => self.fail(),
        }
    }

    fn apply_command(&mut self, command: &UserCommand) -> bool {
        let id = &self.snapshot.identity;
        if command.validate().is_err()
            || command.project_id != id.project_id
            || command.goal_id != id.goal_id
            || command.task_run_id != id.task_run_id
            || command.loop_run_id != id.loop_run_id
            || command.expected_object_version.is_some()
            || !(command.payload.is_null()
                || command.payload.as_object().is_some_and(|v| v.is_empty()))
        {
            return false;
        }
        match command.command_kind {
            CommandKind::Pause
                if self.snapshot.status == WorkerStatus::Running
                    && !self.snapshot.pause_requested
                    && !self.snapshot.cancel_requested
                    && !self.snapshot.failure =>
            {
                if self.snapshot.in_flight {
                    self.snapshot.pause_requested = true;
                } else {
                    self.snapshot.status = WorkerStatus::Paused;
                }
            }
            CommandKind::Resume
                if self.snapshot.status == WorkerStatus::Paused
                    && !self.snapshot.in_flight
                    && !self.snapshot.cancel_requested
                    && !self.snapshot.failure =>
            {
                self.snapshot.status = WorkerStatus::Running;
            }
            CommandKind::Cancel => {
                self.snapshot.cancel_requested = true;
                self.resolve_boundary();
            }
            _ => return false,
        }
        true
    }

    /// Call when termination is requested; no claim is made that an operation stopped.
    pub fn terminate(&mut self) {
        self.fail();
    }

    fn fail(&mut self) {
        self.polled_at_boundary = false;
        self.snapshot.failure = true;
        self.resolve_boundary();
    }

    fn resolve_boundary(&mut self) {
        if self.snapshot.in_flight {
            return;
        }
        if self.snapshot.failure {
            self.snapshot.status = WorkerStatus::Failed;
        } else if self.snapshot.cancel_requested {
            self.snapshot.status = WorkerStatus::Cancelled;
        } else if self.snapshot.pause_requested {
            self.snapshot.status = WorkerStatus::Paused;
        }
        self.snapshot.pause_requested = false;
    }

    pub fn begin_operation(&mut self) -> Result<(), &'static str> {
        if self.snapshot.status != WorkerStatus::Running
            || self.snapshot.in_flight
            || self.snapshot.pause_requested
            || self.snapshot.cancel_requested
            || self.snapshot.failure
            || self.snapshot.settlement_pending
            || !self.polled_at_boundary
        {
            return Err("dispatch blocked");
        }
        self.polled_at_boundary = false;
        self.snapshot.in_flight = true;
        Ok(())
    }

    /// Report the operation return and cumulative usage; None means unaccounted.
    pub fn finish_operation(
        &mut self,
        outcome: OperationOutcome,
        usage: Option<u64>,
    ) -> Result<(), &'static str> {
        if !self.snapshot.in_flight {
            return Err("no operation in flight");
        }
        self.snapshot.in_flight = false;
        self.snapshot.last_outcome = Some(outcome);
        if outcome != OperationOutcome::Succeeded {
            self.snapshot.failure = true;
        }
        if let Some(value) = usage.filter(|value| *value >= self.snapshot.usage) {
            self.snapshot.usage = value;
        } else {
            self.snapshot.settlement_pending = true;
            self.snapshot.failure = true;
            self.resolve_boundary();
            return Err("usage unavailable or regressed");
        }
        self.resolve_boundary();
        Ok(())
    }

    /// Accept corrected cumulative accounting without rerunning the operation.
    pub fn settle_usage(&mut self, usage: u64) -> Result<(), &'static str> {
        if !self.snapshot.settlement_pending || usage < self.snapshot.usage {
            return Err("invalid settlement");
        }
        self.snapshot.usage = usage;
        self.snapshot.settlement_pending = false;
        Ok(())
    }
}
