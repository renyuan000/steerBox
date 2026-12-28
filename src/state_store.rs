use crate::audit_store::AuditParent;
use crate::domain::{
    EventEnvelope, GoalContract, LoopStatus, LoopStepStatus, TaskRun, TaskRunStatus,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use thiserror::Error;

mod task_run;
pub(crate) use task_run::{is_lifecycle_event, reported_tokens_settled};

static NEXT_TEMP_FILE_ID: AtomicU64 = AtomicU64::new(1);

trait StateIo {
    fn write(&mut self, file: &mut File, bytes: &[u8]) -> io::Result<()>;
    fn sync_file(&mut self, file: &File) -> io::Result<()>;
    fn publish(&mut self, parent: &AuditParent, temp_name: &OsStr) -> io::Result<()>;
    fn sync_directory(&mut self, parent: &AuditParent) -> io::Result<()>;
}

struct RealStateIo;

impl StateIo for RealStateIo {
    fn write(&mut self, file: &mut File, bytes: &[u8]) -> io::Result<()> {
        file.write_all(bytes)
    }

    fn sync_file(&mut self, file: &File) -> io::Result<()> {
        file.sync_all()
    }

    fn publish(&mut self, parent: &AuditParent, temp_name: &OsStr) -> io::Result<()> {
        parent.rename_from(temp_name)
    }

    fn sync_directory(&mut self, parent: &AuditParent) -> io::Result<()> {
        parent.sync_directory()
    }
}

struct PendingStateFile {
    parent: AuditParent,
    published: bool,
}

impl Drop for PendingStateFile {
    fn drop(&mut self) {
        if !self.published {
            // Best effort only: preserve the original write/sync/publish error.
            let _ = self.parent.remove_file();
        }
    }
}

fn state_io_error(stage: &str, error: io::Error) -> StateStoreError {
    StateStoreError::Io {
        message: format!("{stage} failed: {:?}", error.kind()),
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum StateStoreError {
    #[error("state store I/O failed: {message}")]
    Io { message: String },
    #[error("state store JSON is invalid: {message}")]
    InvalidJson { message: String },
    #[error("event {event_id} has invalid {field}: {reason}")]
    InvalidField {
        event_id: String,
        field: String,
        reason: String,
    },
    #[error("event {event_id} conflicts with projected {field}: {expected} != {actual}")]
    IdentityConflict {
        event_id: String,
        field: String,
        expected: String,
        actual: String,
    },
    #[error("event {event_id} has invalid lifecycle transition: {reason}")]
    InvalidTransition { event_id: String, reason: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LoopState {
    pub loop_run_id: String,
    pub goal_id: String,
    pub task_run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub portfolio_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_attempt_id: Option<String>,
    pub status: LoopStatus,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub manual_takeover: bool,
    pub current_step_id: Option<String>,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub last_sequence_no: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StepState {
    pub step_id: String,
    pub loop_run_id: String,
    pub step_no: u32,
    pub phase: String,
    pub status: LoopStepStatus,
    pub summary: Option<String>,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub last_sequence_no: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct StateStore {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    goals: BTreeMap<String, GoalContract>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    task_runs: BTreeMap<String, TaskRun>,
    loops: BTreeMap<String, LoopState>,
    // Nonempty legacy flat projections must be rebuilt from EventLog.
    steps: BTreeMap<String, BTreeMap<String, StepState>>,
}

impl StateStore {
    /// Rebuilds the in-memory current-state projection from events in log order.
    /// Unknown event types are ignored so the projection remains forward-compatible.
    pub fn rebuild(events: &[EventEnvelope]) -> Result<Self, StateStoreError> {
        Self::replay(events.iter())
    }

    /// Trial replay can borrow a pinned history and a proposed suffix without
    /// cloning every event payload while the journal locks are held.
    pub(crate) fn replay<'a>(
        events: impl Iterator<Item = &'a EventEnvelope>,
    ) -> Result<Self, StateStoreError> {
        let mut state = Self::default();
        let mut lineage = task_run::Replay::default();
        for event in events {
            lineage.apply(&mut state.task_runs, event)?;
            state.apply(event)?;
        }
        lineage.check_loops(&state.loops)?;
        Ok(state)
    }

    pub fn load(path: impl AsRef<Path>) -> Result<Self, StateStoreError> {
        let parent = AuditParent::open(path.as_ref(), false)
            .map_err(|error| state_io_error("parent open", error))?
            .ok_or_else(|| state_io_error("parent open", io::ErrorKind::NotFound.into()))?;
        let mut file = parent
            .open_read()
            .map_err(|error| state_io_error("state open", error))?
            .ok_or_else(|| state_io_error("state open", io::ErrorKind::NotFound.into()))?;
        let mut contents = String::new();
        file.read_to_string(&mut contents)
            .map_err(|error| state_io_error("state read", error))?;
        serde_json::from_str(&contents).map_err(|error| StateStoreError::InvalidJson {
            message: error.to_string(),
        })
    }

    pub fn persist(&self, path: impl AsRef<Path>) -> Result<(), StateStoreError> {
        self.persist_with_io(path.as_ref(), &mut RealStateIo)
    }

    fn persist_with_io(&self, path: &Path, io: &mut impl StateIo) -> Result<(), StateStoreError> {
        let parent = AuditParent::open(path, true)
            .map_err(|error| state_io_error("parent open", error))?
            .ok_or_else(|| state_io_error("parent open", io::ErrorKind::NotFound.into()))?;
        let encoded =
            serde_json::to_vec_pretty(self).map_err(|error| StateStoreError::InvalidJson {
                message: error.to_string(),
            })?;
        let temp_id = NEXT_TEMP_FILE_ID.fetch_add(1, Ordering::Relaxed);
        let temporary = path.with_extension(format!("json.tmp.{}.{}", std::process::id(), temp_id));
        let temp_name = temporary
            .file_name()
            .ok_or_else(|| state_io_error("temporary name", io::ErrorKind::InvalidInput.into()))?;
        let temp_parent = parent
            .sibling(temp_name)
            .map_err(|error| state_io_error("temporary parent", error))?;
        let mut file = temp_parent
            .open_create_new()
            .map_err(|error| state_io_error("temporary create", error))?;
        // Arm cleanup only after this invocation has exclusively created it.
        let mut pending = PendingStateFile {
            parent: temp_parent,
            published: false,
        };
        io.write(&mut file, &encoded)
            .map_err(|error| state_io_error("temporary write", error))?;
        io.sync_file(&file)
            .map_err(|error| state_io_error("temporary sync", error))?;
        io.publish(&parent, temp_name)
            .map_err(|error| state_io_error("state rename", error))?;
        // A later parent-sync error cannot undo a successful publication.
        pending.published = true;
        io.sync_directory(&parent)
            .map_err(|error| state_io_error("parent sync", error))?;
        Ok(())
    }

    pub fn loop_run(&self, loop_run_id: &str) -> Option<&LoopState> {
        self.loops.get(loop_run_id)
    }

    pub fn goal(&self, goal_id: &str) -> Option<&GoalContract> {
        self.goals.get(goal_id)
    }

    /// Lifecycle evidence only. Not a live budget or permission to resume.
    pub fn task_run(&self, task_run_id: &str) -> Option<&TaskRun> {
        self.task_runs.get(task_run_id)
    }

    pub fn task_runs(&self) -> impl Iterator<Item = &TaskRun> {
        self.task_runs.values()
    }

    /// Finds a step by its loop-scoped identity.
    pub fn step(&self, loop_run_id: &str, step_id: &str) -> Option<&StepState> {
        self.steps.get(loop_run_id)?.get(step_id)
    }

    pub fn loops(&self) -> impl Iterator<Item = &LoopState> {
        self.loops.values()
    }

    pub fn steps(&self) -> impl Iterator<Item = &StepState> {
        self.steps.values().flat_map(BTreeMap::values)
    }

    fn apply(&mut self, event: &EventEnvelope) -> Result<(), StateStoreError> {
        match event.event_type.as_str() {
            "goal_created" => self.apply_goal_created(event),
            "loop_started" => self.apply_loop_started(event),
            "loop_completed" | "loop_failed" => self.apply_loop_terminal(event),
            "loop_paused" | "loop_resumed" | "loop_cancelled" | "human_takeover_requested" => {
                self.apply_loop_control(event)
            }
            "step_started" => self.apply_step_started(event),
            "step_completed" | "step_failed" => self.apply_step_terminal(event),
            _ => Ok(()),
        }
    }

    fn apply_goal_created(&mut self, event: &EventEnvelope) -> Result<(), StateStoreError> {
        let payload = event
            .payload
            .get("goal")
            .ok_or_else(|| invalid_field(event, "goal", "missing goal contract"))?;
        let goal = GoalContract::deserialize(payload)
            .map_err(|_| invalid_field(event, "goal", "invalid goal contract"))?;
        check_identity(
            event,
            "goal_id",
            &goal.goal_id,
            &required_string(event, "goal_id", event.goal_id.as_deref())?,
        )?;
        check_identity(event, "aggregate_id", &goal.goal_id, &event.aggregate_id)?;
        check_identity(
            event,
            "project_id",
            &goal.project_id,
            &required_string(event, "project_id", event.project_id.as_deref())?,
        )?;
        if goal.objective.trim().is_empty()
            || [
                &goal.scope,
                &goal.out_of_scope,
                &goal.success_criteria,
                &goal.verification_plan,
            ]
            .iter()
            .any(|items| items.is_empty() || items.iter().any(|item| item.trim().is_empty()))
        {
            return Err(StateStoreError::InvalidField {
                event_id: event.event_id.clone(),
                field: "goal".into(),
                reason: "required goal criteria are empty".into(),
            });
        }
        if let Some(existing) = self.goals.get(&goal.goal_id) {
            if existing == &goal {
                return Ok(());
            }
            return Err(StateStoreError::InvalidTransition {
                event_id: event.event_id.clone(),
                reason: format!(
                    "goal {} was created with conflicting content",
                    existing.goal_id
                ),
            });
        }
        self.goals.insert(goal.goal_id.clone(), goal);
        Ok(())
    }

    fn apply_loop_started(&mut self, event: &EventEnvelope) -> Result<(), StateStoreError> {
        let loop_id = loop_id(event)?;
        let goal_id = required_string(event, "goal_id", event.goal_id.as_deref())?;
        let task_run_id = required_string(event, "task_run_id", event.task_run_id.as_deref())?;
        if let Some(attempt_id) = event.attempt_id.as_deref() {
            // Some legacy/operator publication histories start a loop before the
            // task lifecycle row; only a started TaskRun has a current Attempt to
            // compare. Once started, the loop must name that current Attempt.
            if let Some(run) = self.task_runs.get(&task_run_id) {
                if run.current_attempt_id.as_deref() != Some(attempt_id) {
                    return Err(StateStoreError::InvalidTransition {
                        event_id: event.event_id.clone(),
                        reason: "loop_started attempt is not current".into(),
                    });
                }
            }
        }
        if let Some(existing) = self.loops.get(&loop_id) {
            check_identity(event, "goal_id", &existing.goal_id, &goal_id)?;
            check_identity(event, "task_run_id", &existing.task_run_id, &task_run_id)?;
            return Err(StateStoreError::InvalidTransition {
                event_id: event.event_id.clone(),
                reason: "loop_started was recorded more than once".into(),
            });
        }
        let prior_loops: Vec<_> = self
            .loops
            .values()
            .filter(|loop_state| loop_state.task_run_id == task_run_id)
            .collect();
        if !prior_loops.is_empty() {
            // A second (or later) loop requires an existing Running TaskRun and
            // all earlier loops terminal. Single-loop legacy histories keep
            // their existing behavior.
            if self.task_runs.get(&task_run_id).map(|task| task.status)
                != Some(TaskRunStatus::Running)
            {
                return Err(StateStoreError::InvalidTransition {
                    event_id: event.event_id.clone(),
                    reason: "sequential loop requires a running TaskRun".into(),
                });
            }
            if prior_loops.iter().any(|loop_state| {
                matches!(loop_state.status, LoopStatus::Running | LoopStatus::Paused)
            }) {
                return Err(StateStoreError::InvalidTransition {
                    event_id: event.event_id.clone(),
                    reason: "another loop is active for task run".into(),
                });
            }
            // loop_completed before attempt_finished is an interrupted prefix.
            // A later loop may start only after the current Attempt is terminal
            // or after a new child Attempt has started since the prior loop.
            let run = self.task_runs.get(&task_run_id).ok_or_else(|| {
                StateStoreError::InvalidTransition {
                    event_id: event.event_id.clone(),
                    reason: "sequential loop requires attempt lineage".into(),
                }
            })?;
            let current_attempt_id = run.current_attempt_id.as_deref().ok_or_else(|| {
                StateStoreError::InvalidTransition {
                    event_id: event.event_id.clone(),
                    reason: "sequential loop requires current Attempt".into(),
                }
            })?;
            let current_attempt = run.attempt(current_attempt_id).ok_or_else(|| {
                StateStoreError::InvalidTransition {
                    event_id: event.event_id.clone(),
                    reason: "sequential loop current Attempt is missing".into(),
                }
            })?;
            let same_attempt = prior_loops.iter().any(|loop_state| {
                loop_state
                    .start_attempt_id
                    .as_deref()
                    .is_none_or(|prior| prior == current_attempt_id)
            });
            if same_attempt && !current_attempt.status.is_terminal() {
                return Err(StateStoreError::InvalidTransition {
                    event_id: event.event_id.clone(),
                    reason: "sequential loop requires a terminal or new Attempt".into(),
                });
            }
        }
        self.loops.insert(
            loop_id.clone(),
            LoopState {
                loop_run_id: loop_id,
                goal_id,
                task_run_id,
                project_id: event.project_id.clone(),
                portfolio_id: event.portfolio_id.clone(),
                start_attempt_id: event.attempt_id.clone(),
                status: LoopStatus::Running,
                manual_takeover: false,
                current_step_id: None,
                started_at: event.occurred_at.clone(),
                finished_at: None,
                last_sequence_no: event.sequence_no,
            },
        );
        Ok(())
    }

    fn apply_loop_terminal(&mut self, event: &EventEnvelope) -> Result<(), StateStoreError> {
        let loop_id = loop_id(event)?;
        let Some(loop_state) = self.loops.get_mut(&loop_id) else {
            return Err(StateStoreError::InvalidTransition {
                event_id: event.event_id.clone(),
                reason: "terminal event precedes loop_started".into(),
            });
        };
        if let Some(goal_id) = optional_string(event, "goal_id", event.goal_id.as_deref())? {
            check_identity(event, "goal_id", &loop_state.goal_id, &goal_id)?;
        }
        if let Some(task_run_id) =
            optional_string(event, "task_run_id", event.task_run_id.as_deref())?
        {
            check_identity(event, "task_run_id", &loop_state.task_run_id, &task_run_id)?;
        }
        if loop_state.status != LoopStatus::Running {
            return Err(StateStoreError::InvalidTransition {
                event_id: event.event_id.clone(),
                reason: "loop is already terminal".into(),
            });
        }
        loop_state.status = if event.event_type == "loop_completed" {
            LoopStatus::Completed
        } else {
            LoopStatus::Failed
        };
        loop_state.finished_at = Some(event.occurred_at.clone());
        loop_state.last_sequence_no = event.sequence_no.or(loop_state.last_sequence_no);
        Ok(())
    }

    fn apply_loop_control(&mut self, event: &EventEnvelope) -> Result<(), StateStoreError> {
        let loop_id = loop_id(event)?;
        let Some(loop_state) = self.loops.get_mut(&loop_id) else {
            return Err(StateStoreError::InvalidTransition {
                event_id: event.event_id.clone(),
                reason: "loop control event precedes loop_started".into(),
            });
        };
        if let Some(goal_id) = optional_string(event, "goal_id", event.goal_id.as_deref())? {
            check_identity(event, "goal_id", &loop_state.goal_id, &goal_id)?;
        }
        if let Some(task_run_id) =
            optional_string(event, "task_run_id", event.task_run_id.as_deref())?
        {
            check_identity(event, "task_run_id", &loop_state.task_run_id, &task_run_id)?;
        }
        match event.event_type.as_str() {
            "loop_paused" if loop_state.status == LoopStatus::Running => {
                loop_state.status = LoopStatus::Paused;
            }
            "human_takeover_requested"
                if !loop_state.manual_takeover
                    && matches!(loop_state.status, LoopStatus::Running | LoopStatus::Paused) =>
            {
                let command = required_string(event, "command_id", None)?;
                if command.trim().is_empty()
                    || event.aggregate_type != "loop_run"
                    || event.aggregate_id != loop_id
                    || event.loop_run_id.as_ref() != Some(&loop_id)
                    || event.local_event_id() != format!("{command}:takeover")
                    || event.payload["interrupt_id"] != format!("{command}:interrupt")
                {
                    return Err(invalid_field(
                        event,
                        "interrupt_id",
                        "invalid takeover binding",
                    ));
                }
                loop_state.status = LoopStatus::Paused;
                loop_state.manual_takeover = true;
            }
            "loop_resumed"
                if loop_state.status == LoopStatus::Paused && !loop_state.manual_takeover =>
            {
                loop_state.status = LoopStatus::Running;
            }
            "loop_cancelled"
                if matches!(loop_state.status, LoopStatus::Running | LoopStatus::Paused) =>
            {
                loop_state.status = LoopStatus::Cancelled;
                loop_state.manual_takeover = false;
                loop_state.finished_at = Some(event.occurred_at.clone());
            }
            _ => {
                return Err(StateStoreError::InvalidTransition {
                    event_id: event.event_id.clone(),
                    reason: "invalid loop control transition".into(),
                });
            }
        }
        loop_state.last_sequence_no = event.sequence_no.or(loop_state.last_sequence_no);
        Ok(())
    }

    fn apply_step_started(&mut self, event: &EventEnvelope) -> Result<(), StateStoreError> {
        let step_id = step_id(event)?;
        let loop_run_id = required_string(event, "loop_run_id", event.loop_run_id.as_deref())?;
        let step_no = required_u32(event, "step_no")?;
        let phase = required_string(event, "phase", None)?;
        let Some(loop_state) = self.loops.get_mut(&loop_run_id) else {
            return Err(StateStoreError::InvalidTransition {
                event_id: event.event_id.clone(),
                reason: "step_started references an unknown loop".into(),
            });
        };
        if loop_state.status != LoopStatus::Running {
            return Err(StateStoreError::InvalidTransition {
                event_id: event.event_id.clone(),
                reason: "step_started references a terminal loop".into(),
            });
        }
        if self
            .steps
            .get(&loop_run_id)
            .is_some_and(|steps| steps.contains_key(&step_id))
        {
            return Err(StateStoreError::InvalidTransition {
                event_id: event.event_id.clone(),
                reason: "step_started was recorded more than once".into(),
            });
        }
        loop_state.current_step_id = Some(step_id.clone());
        loop_state.last_sequence_no = event.sequence_no.or(loop_state.last_sequence_no);
        self.steps.entry(loop_run_id.clone()).or_default().insert(
            step_id.clone(),
            StepState {
                step_id,
                loop_run_id,
                step_no,
                phase,
                status: LoopStepStatus::Running,
                summary: None,
                started_at: event.occurred_at.clone(),
                finished_at: None,
                last_sequence_no: event.sequence_no,
            },
        );
        Ok(())
    }

    fn apply_step_terminal(&mut self, event: &EventEnvelope) -> Result<(), StateStoreError> {
        let step_id = step_id(event)?;
        let loop_run_id =
            match optional_string(event, "loop_run_id", event.loop_run_id.as_deref())? {
                Some(loop_run_id) => loop_run_id,
                None => {
                    let mut matching_loops = self
                        .steps
                        .iter()
                        .filter(|(_, steps)| steps.contains_key(&step_id));
                    let (loop_run_id, _) = matching_loops.next().ok_or_else(|| {
                        StateStoreError::InvalidTransition {
                            event_id: event.event_id.clone(),
                            reason: "terminal event precedes step_started".into(),
                        }
                    })?;
                    if matching_loops.next().is_some() {
                        return Err(StateStoreError::InvalidTransition {
                            event_id: event.event_id.clone(),
                            reason: "terminal event has an ambiguous step_id without loop_run_id"
                                .into(),
                        });
                    }
                    loop_run_id.clone()
                }
            };
        let Some(step_state) = self
            .steps
            .get_mut(&loop_run_id)
            .and_then(|steps| steps.get_mut(&step_id))
        else {
            return Err(StateStoreError::InvalidTransition {
                event_id: event.event_id.clone(),
                reason: "terminal event precedes step_started".into(),
            });
        };
        if step_state.status != LoopStepStatus::Running {
            return Err(StateStoreError::InvalidTransition {
                event_id: event.event_id.clone(),
                reason: "step is already terminal".into(),
            });
        }
        step_state.status = if event.event_type == "step_completed" {
            LoopStepStatus::Completed
        } else {
            LoopStepStatus::Failed
        };
        step_state.summary = optional_string(event, "summary", None)?;
        step_state.finished_at = Some(event.occurred_at.clone());
        step_state.last_sequence_no = event.sequence_no.or(step_state.last_sequence_no);
        if let Some(loop_state) = self.loops.get_mut(&step_state.loop_run_id) {
            loop_state.last_sequence_no = event.sequence_no.or(loop_state.last_sequence_no);
        }
        Ok(())
    }
}

fn loop_id(event: &EventEnvelope) -> Result<String, StateStoreError> {
    required_string(
        event,
        "loop_run_id",
        event.loop_run_id.as_deref().or(Some(&event.aggregate_id)),
    )
}

fn step_id(event: &EventEnvelope) -> Result<String, StateStoreError> {
    required_string(
        event,
        "step_id",
        event.step_id.as_deref().or(Some(&event.aggregate_id)),
    )
}

fn required_string(
    event: &EventEnvelope,
    field: &str,
    envelope_value: Option<&str>,
) -> Result<String, StateStoreError> {
    optional_string(event, field, envelope_value)?
        .ok_or_else(|| invalid_field(event, field, "is missing"))
}

fn optional_string(
    event: &EventEnvelope,
    field: &str,
    envelope_value: Option<&str>,
) -> Result<Option<String>, StateStoreError> {
    let payload_value = event.payload.get(field);
    let payload_value = match payload_value {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) => Some(value.as_str()),
        Some(_) => return Err(invalid_field(event, field, "must be a string")),
    };
    if let (Some(envelope_value), Some(payload_value)) = (envelope_value, payload_value) {
        check_identity(event, field, envelope_value, payload_value)?;
    }
    Ok(envelope_value
        .or(payload_value)
        .filter(|value| !value.is_empty())
        .map(str::to_owned))
}

fn required_u32(event: &EventEnvelope, field: &str) -> Result<u32, StateStoreError> {
    event
        .payload
        .get(field)
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok())
        .ok_or_else(|| invalid_field(event, field, "must be an unsigned 32-bit integer"))
}

fn check_identity(
    event: &EventEnvelope,
    field: &str,
    expected: &str,
    actual: &str,
) -> Result<(), StateStoreError> {
    if expected == actual {
        Ok(())
    } else {
        Err(StateStoreError::IdentityConflict {
            event_id: event.event_id.clone(),
            field: field.into(),
            expected: expected.into(),
            actual: actual.into(),
        })
    }
}

fn invalid_field(event: &EventEnvelope, field: &str, reason: &str) -> StateStoreError {
    StateStoreError::InvalidField {
        event_id: event.event_id.clone(),
        field: field.into(),
        reason: reason.into(),
    }
}

#[cfg(test)]
#[path = "state_io_tests.rs"]
mod io_tests;
