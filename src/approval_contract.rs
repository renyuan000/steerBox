//! Durable, metadata-only approval requests.
//!
//! This module deliberately stores only the request metadata needed to match a
//! later action.  It does not accept arbitrary payloads or credentials.  The
//! JSONL file contains immutable snapshots; reopening the store folds the
//! snapshots by `request_id` and therefore preserves the latest state without
//! requiring an in-memory database.

use crate::audit_store::{AuditLock, AuditParent};
use crate::redaction::Redactor;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use thiserror::Error;

#[cfg(all(test, unix))]
#[path = "approval_io_tests.rs"]
mod io_tests;

pub(crate) const FIXED_BUILD_TOOL: &str = "build_empty_sum_v1";
pub(crate) const FIXED_TEST_TOOL: &str = "test_empty_sum_v1";
pub(crate) const FIXED_DISCLOSURE_TOOL: &str = "disclose_empty_sum_repair_v1";
pub(crate) const FIXED_PUBLICATION_TOOL: &str = "publish_empty_sum_repair_v1";
pub(crate) const FIXED_BUILD_TTL: chrono::Duration = chrono::Duration::minutes(15);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ApprovalRequest {
    pub request_id: String,
    pub project_id: String,
    pub session_id: String,
    pub task_run_id: String,
    pub tool_id: String,
    pub capability: String,
    pub data_class: String,
    pub summary: String,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

impl ApprovalRequest {
    pub(crate) fn allows_action_rejection_at(&self, at: DateTime<Utc>) -> bool {
        self.data_class == "metadata_only"
            && self.created_at <= at
            && at < self.expires_at
            && reject_reserved_tool(self).is_ok()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn at(
        request_id: impl Into<String>,
        project_id: impl Into<String>,
        session_id: impl Into<String>,
        task_run_id: impl Into<String>,
        tool_id: impl Into<String>,
        capability: impl Into<String>,
        data_class: impl Into<String>,
        summary: impl Into<String>,
        created_at: DateTime<Utc>,
        expires_at: DateTime<Utc>,
    ) -> Result<Self, ApprovalError> {
        let raw_summary = summary.into();
        let summary = Redactor::default()
            .redact_text(&raw_summary)
            .map_err(|_| ApprovalError::InvalidRequest("summary exceeds redaction limit".into()))?;
        let request = Self {
            request_id: request_id.into(),
            project_id: project_id.into(),
            session_id: session_id.into(),
            task_run_id: task_run_id.into(),
            tool_id: tool_id.into(),
            capability: capability.into(),
            data_class: data_class.into(),
            summary,
            created_at,
            expires_at,
        };
        request.validate()?;
        Ok(request)
    }

    fn validate(&self) -> Result<(), ApprovalError> {
        for (name, value) in [
            ("request_id", &self.request_id),
            ("project_id", &self.project_id),
            ("session_id", &self.session_id),
            ("task_run_id", &self.task_run_id),
            ("tool_id", &self.tool_id),
            ("capability", &self.capability),
            ("data_class", &self.data_class),
        ] {
            if value.trim().is_empty() {
                return Err(ApprovalError::InvalidRequest(format!(
                    "{name} must not be empty"
                )));
            }
        }
        if self.expires_at <= self.created_at {
            return Err(ApprovalError::InvalidRequest(
                "expires_at must be after created_at".into(),
            ));
        }
        if self.summary.trim().is_empty() {
            return Err(ApprovalError::InvalidRequest(
                "summary must not be empty".into(),
            ));
        }
        let redacted_summary = Redactor::default()
            .redact_text(&self.summary)
            .map_err(|_| ApprovalError::InvalidRequest("summary exceeds redaction limit".into()))?;
        if redacted_summary != self.summary {
            return Err(ApprovalError::InvalidRequest(
                "summary must be locally redacted".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn same_intent(&self, other: &Self) -> bool {
        // Timestamps are intentionally excluded: retrying the same request
        // creates a fresh envelope, but must remain idempotent.
        self.session_id == other.session_id
            && self.task_run_id == other.task_run_id
            && self.same_action(other)
    }

    fn same_action(&self, other: &Self) -> bool {
        self.project_id == other.project_id
            && self.tool_id == other.tool_id
            && self.capability == other.capability
            && self.data_class == other.data_class
            && self.summary == other.summary
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalScope {
    Once,
    Task,
    Session,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum ApprovalDecision {
    Approve(ApprovalScope),
    Reject,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalStatus {
    Pending,
    Approved,
    Rejected,
    Consumed,
    Expired,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ApprovalRecord {
    pub request: ApprovalRequest,
    pub status: ApprovalStatus,
    pub scope: Option<ApprovalScope>,
    pub resolved_at: Option<DateTime<Utc>>,
}

/// Time bounds copied from a verified live grant while its ledger is locked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ApprovalWindow {
    pub(crate) created: DateTime<Utc>,
    pub(crate) resolved: DateTime<Utc>,
    pub(crate) expires: DateTime<Utc>,
}

impl ApprovalWindow {
    pub(crate) fn from_live(grant: &ApprovalRecord) -> Option<Self> {
        Some(Self {
            created: grant.request.created_at,
            resolved: grant.resolved_at?,
            expires: grant.request.expires_at,
        })
    }

    pub(crate) fn contains(self, now: DateTime<Utc>) -> bool {
        self.created <= self.resolved && self.resolved <= now && now < self.expires
    }
}

#[cfg(test)]
mod approval_window_tests {
    use super::*;
    use chrono::{Duration, TimeZone};

    #[test]
    fn window_requires_ordered_creation_decision_and_exclusive_expiry() {
        let created = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let window = ApprovalWindow {
            created,
            resolved: created + Duration::seconds(1),
            expires: created + Duration::seconds(2),
        };
        assert!(!window.contains(window.resolved - Duration::nanoseconds(1)));
        assert!(window.contains(window.resolved));
        assert!(window.contains(window.expires - Duration::nanoseconds(1)));
        assert!(!window.contains(window.expires));
        assert!(!ApprovalWindow {
            created: window.resolved + Duration::nanoseconds(1),
            ..window
        }
        .contains(window.resolved));
    }
}

impl ApprovalRecord {
    fn pending(request: ApprovalRequest) -> Self {
        Self {
            request,
            status: ApprovalStatus::Pending,
            scope: None,
            resolved_at: None,
        }
    }
}

#[derive(Debug, Error)]
pub enum ApprovalError {
    #[error("invalid approval request: {0}")]
    InvalidRequest(String),
    #[error("approval request id conflict")]
    Conflict,
    #[error("approval request is terminal")]
    Terminal,
    #[error("approval request store I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("approval request line {line} is invalid JSON")]
    InvalidJson { line: usize },
    #[error("approval request history is invalid at line {line}")]
    InvalidHistory { line: usize },
    #[error("approval request store initialization failed: {0}")]
    Initialization(String),
}

#[derive(Debug)]
struct ApprovalState {
    records: BTreeMap<String, ApprovalRecord>,
    initialization_error: Option<String>,
}

struct ApprovalStateGuard<'a> {
    // Release the OS lock before the mutex. Keep the lock inode in place so
    // every process competes for the same lock.
    _lock: AuditLock,
    state: std::sync::MutexGuard<'a, ApprovalState>,
    parent: AuditParent,
}

impl std::ops::Deref for ApprovalStateGuard<'_> {
    type Target = ApprovalState;
    fn deref(&self) -> &Self::Target {
        &self.state
    }
}

impl std::ops::DerefMut for ApprovalStateGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.state
    }
}

#[derive(Debug)]
pub struct ApprovalStore {
    path: PathBuf,
    state: Mutex<ApprovalState>,
}

pub(crate) enum PolicyApproval {
    Granted,
    Denied,
    Pending,
}

impl ApprovalStore {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Advisory snapshot only. No directory, ledger or lock file is created.
    pub fn inspect(path: impl AsRef<Path>) -> Result<Vec<ApprovalRecord>, ApprovalError> {
        let Some(parent) = AuditParent::open(path.as_ref(), false)? else {
            return Ok(Vec::new());
        };
        let Some(file) = parent.open_read()? else {
            return Ok(Vec::new());
        };
        Ok(replay_records(file)?.into_values().collect())
    }

    pub fn open(path: impl AsRef<Path>) -> Self {
        let path = path.as_ref().to_path_buf();
        let loaded = load_records(&path);
        let (records, initialization_error) = match loaded {
            Ok(records) => (records, None),
            Err(error) => (BTreeMap::new(), Some(error.to_string())),
        };
        Self {
            path,
            state: Mutex::new(ApprovalState {
                records,
                initialization_error,
            }),
        }
    }

    pub fn submit(&self, request: ApprovalRequest) -> Result<ApprovalRecord, ApprovalError> {
        request.validate()?;
        reject_reserved_tool(&request)?;
        let mut state = self.lock_state()?;
        self.ensure_initialized(&state)?;
        Self::submit_locked(&mut state, request)
    }

    fn submit_locked(
        state: &mut ApprovalStateGuard<'_>,
        request: ApprovalRequest,
    ) -> Result<ApprovalRecord, ApprovalError> {
        if let Some(existing) = state.records.get(&request.request_id) {
            if !existing.request.same_intent(&request) {
                return Err(ApprovalError::Conflict);
            }
            return Ok(existing.clone());
        }
        let record = ApprovalRecord::pending(request);
        append_snapshot(&state.parent, &record)?;
        state
            .records
            .insert(record.request.request_id.clone(), record.clone());
        Ok(record)
    }

    pub fn resolve(
        &self,
        request_id: &str,
        decision: ApprovalDecision,
    ) -> Result<ApprovalRecord, ApprovalError> {
        let mut state = self.lock_state()?;
        self.ensure_initialized(&state)?;
        let current = state
            .records
            .get(request_id)
            .cloned()
            .ok_or_else(|| ApprovalError::InvalidRequest("unknown request_id".into()))?;
        reject_reserved_tool(&current.request)?;
        let now = Utc::now();
        match (&current.status, decision) {
            (ApprovalStatus::Pending | ApprovalStatus::Approved, ApprovalDecision::Approve(_))
                if current.request.expires_at <= now =>
            {
                let mut expired = current;
                expired.status = ApprovalStatus::Expired;
                append_snapshot(&state.parent, &expired)?;
                state.records.insert(request_id.to_owned(), expired);
                Err(ApprovalError::Terminal)
            }
            (ApprovalStatus::Pending, ApprovalDecision::Approve(scope)) => {
                let mut approved = current;
                approved.status = ApprovalStatus::Approved;
                approved.scope = Some(scope);
                approved.resolved_at = Some(now);
                append_snapshot(&state.parent, &approved)?;
                state
                    .records
                    .insert(request_id.to_owned(), approved.clone());
                Ok(approved)
            }
            (ApprovalStatus::Pending, ApprovalDecision::Reject) => {
                Self::reject_locked(&mut state, current, now)
            }
            (ApprovalStatus::Approved, ApprovalDecision::Approve(scope))
                if current.scope == Some(scope) =>
            {
                Ok(current)
            }
            (ApprovalStatus::Rejected, _)
            | (ApprovalStatus::Consumed, _)
            | (ApprovalStatus::Expired, _) => Err(ApprovalError::Terminal),
            _ => Err(ApprovalError::Conflict),
        }
    }

    fn reject_locked(
        state: &mut ApprovalStateGuard<'_>,
        mut record: ApprovalRecord,
        resolved_at: DateTime<Utc>,
    ) -> Result<ApprovalRecord, ApprovalError> {
        record.status = ApprovalStatus::Rejected;
        record.resolved_at = Some(resolved_at);
        append_snapshot(&state.parent, &record)?;
        state
            .records
            .insert(record.request.request_id.clone(), record.clone());
        Ok(record)
    }

    /// Keep a competing approval from winning between target validation and the interrupt.
    pub(crate) fn reject_pending_action<E: From<ApprovalError>>(
        &self,
        request_id: &str,
        project: &str,
        session: &str,
        task: &str,
        before_reject: impl FnOnce() -> Result<(), E>,
    ) -> Result<bool, E> {
        let mut state = self.lock_state()?;
        self.ensure_initialized(&state)?;
        let Some(record) = state.records.get(request_id) else {
            return Ok(false);
        };
        let request = &record.request;
        let now = Utc::now();
        if record.status != ApprovalStatus::Pending
            || request.project_id != project
            || request.session_id != session
            || request.task_run_id != task
            || !request.allows_action_rejection_at(now)
        {
            return Ok(false);
        }
        let current = record.clone();
        ensure_sealed_ledger(&state.parent)?;
        before_reject()?;
        let resolved_at = Utc::now();
        if !current.request.allows_action_rejection_at(resolved_at) {
            return Err(ApprovalError::Terminal.into());
        }
        Self::reject_locked(&mut state, current, resolved_at)?;
        Ok(true)
    }

    pub fn consume(&self, request: &ApprovalRequest) -> Result<bool, ApprovalError> {
        self.consume_with_io(request, &mut FileApprovalIo)
    }

    pub(crate) fn check_policy<E: From<ApprovalError>>(
        &self,
        request: ApprovalRequest,
        notify_pending: impl FnOnce() -> Result<(), E>,
    ) -> Result<PolicyApproval, E> {
        request.validate()?;
        reject_reserved_tool(&request)?;
        let mut state = self.lock_state()?;
        self.ensure_initialized(&state)?;
        if state
            .records
            .get(&request.request_id)
            .is_some_and(|r| !r.request.same_intent(&request))
        {
            return Err(ApprovalError::Conflict.into());
        }
        if Self::consume_locked(&mut state, &request, &mut FileApprovalIo)? {
            return Ok(PolicyApproval::Granted);
        }
        if let Some(record) = state.records.get(&request.request_id) {
            if record.status != ApprovalStatus::Pending {
                return Ok(PolicyApproval::Denied);
            }
        } else {
            Self::submit_locked(&mut state, request)?;
        }
        // Serialize notification repair with decisions and other pending checks.
        notify_pending()?;
        Ok(PolicyApproval::Pending)
    }

    fn consume_with_io(
        &self,
        request: &ApprovalRequest,
        io: &mut impl ApprovalIo,
    ) -> Result<bool, ApprovalError> {
        request.validate()?;
        reject_reserved_tool(request)?;
        let mut state = self.lock_state()?;
        self.ensure_initialized(&state)?;
        Self::consume_locked(&mut state, request, io)
    }

    fn consume_locked(
        guard: &mut ApprovalStateGuard<'_>,
        request: &ApprovalRequest,
        io: &mut impl ApprovalIo,
    ) -> Result<bool, ApprovalError> {
        let ApprovalStateGuard { state, parent, .. } = guard;
        // A specific decision takes precedence over every reusable grant.
        if let Some(record) = state.records.get_mut(&request.request_id) {
            if !record.request.same_intent(request)
                || !matches!(
                    record.status,
                    ApprovalStatus::Pending | ApprovalStatus::Approved
                )
            {
                return Ok(false);
            }
            if record.request.expires_at <= Utc::now() {
                let mut expired = record.clone();
                expired.status = ApprovalStatus::Expired;
                append_snapshot_with_io(parent, &expired, io)?;
                *record = expired;
                return Ok(false);
            }
            if record.status == ApprovalStatus::Pending {
                return Ok(false);
            }
            if record.scope == Some(ApprovalScope::Once) {
                let mut consumed = record.clone();
                consumed.status = ApprovalStatus::Consumed;
                append_snapshot_with_io(parent, &consumed, io)?;
                *record = consumed;
            }
            return Ok(true);
        }

        for record in state.records.values_mut() {
            if record.status != ApprovalStatus::Approved
                || record.request.session_id != request.session_id
                || !(record.scope == Some(ApprovalScope::Session)
                    || (record.scope == Some(ApprovalScope::Task)
                        && record.request.task_run_id == request.task_run_id))
                || !record.request.same_action(request)
            {
                continue;
            }
            if record.request.expires_at > Utc::now() {
                return Ok(true);
            }
            let mut expired = record.clone();
            expired.status = ApprovalStatus::Expired;
            append_snapshot_with_io(parent, &expired, io)?;
            *record = expired;
        }
        Ok(false)
    }

    /// Persist each expiry under the same lock as decisions and consumption.
    /// On error a prefix may already be durable. Reopening skips terminal records.
    pub fn expire_due(&self, project_id: &str) -> Result<usize, ApprovalError> {
        let mut state = self.lock_state()?;
        self.ensure_initialized(&state)?;
        let now = Utc::now();
        let mut count = 0;
        let ApprovalStateGuard { state, parent, .. } = &mut state;
        for record in state.records.values_mut() {
            if record.request.project_id != project_id
                || record.request.expires_at > now
                || !matches!(
                    record.status,
                    ApprovalStatus::Pending | ApprovalStatus::Approved
                )
            {
                continue;
            }
            let mut expired = record.clone();
            expired.status = ApprovalStatus::Expired;
            append_snapshot(parent, &expired)?;
            *record = expired;
            count += 1;
        }
        Ok(count)
    }

    pub fn latest(&self, request_id: &str) -> Option<ApprovalRecord> {
        let state = self.lock_state().ok()?;
        state.records.get(request_id).cloned()
    }

    pub fn read_all(&self) -> Result<Vec<ApprovalRecord>, ApprovalError> {
        let state = self.lock_state()?;
        self.ensure_initialized(&state)?;
        Ok(state.records.values().cloned().collect())
    }

    fn lock_state(&self) -> Result<ApprovalStateGuard<'_>, ApprovalError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| ApprovalError::Initialization("approval store mutex poisoned".into()))?;
        let parent = approval_parent(&self.path)?;
        let mut lock_name = self
            .path
            .file_name()
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?
            .to_os_string();
        lock_name.push(".lock");
        let lock_file = parent.sibling(&lock_name)?.open_lock()?;
        lock_file.try_lock().map_err(|_| {
            ApprovalError::Initialization("approval store is busy or locking is unsupported".into())
        })?;
        let lock = AuditLock::from_locked(lock_file);
        // Refresh under the same OS lock as submit/resolve/consume, so separate
        // stores and restarted workers cannot consume a stale approved snapshot.
        state.records = load_records_at(&parent)?;
        state.initialization_error = None;
        Ok(ApprovalStateGuard {
            _lock: lock,
            state,
            parent,
        })
    }

    fn ensure_initialized(&self, state: &ApprovalState) -> Result<(), ApprovalError> {
        state
            .initialization_error
            .as_ref()
            .map(|error| Err(ApprovalError::Initialization(error.clone())))
            .unwrap_or(Ok(()))
    }
}

fn reject_reserved_tool(request: &ApprovalRequest) -> Result<(), ApprovalError> {
    let message = match request.tool_id.as_str() {
        FIXED_BUILD_TOOL => "fixed build approval requires the dedicated operator command",
        FIXED_TEST_TOOL => "fixed test approval requires the dedicated operator command",
        FIXED_DISCLOSURE_TOOL => {
            "fixed disclosure approval requires the dedicated operator command"
        }
        FIXED_PUBLICATION_TOOL => {
            "fixed publication approval requires the dedicated operator command"
        }
        _ => return Ok(()),
    };
    Err(ApprovalError::InvalidRequest(message.into()))
}

/// The caller holds the publication and approval locks and supplies the records
/// decoded from the verified ledger. Append only to that ledger's inode.
pub(crate) fn record_fixed_build(
    parent: &AuditParent,
    verified: &std::fs::Metadata,
    raw_lines: usize,
    records: &BTreeMap<String, ApprovalRecord>,
    request: ApprovalRequest,
    decision: Option<ApprovalDecision>,
) -> Result<ApprovalRecord, ApprovalError> {
    record_fixed(
        FIXED_BUILD_TOOL,
        parent,
        verified,
        raw_lines,
        records,
        request,
        decision,
    )
}

pub(crate) fn record_fixed_test(
    parent: &AuditParent,
    verified: &std::fs::Metadata,
    raw_lines: usize,
    records: &BTreeMap<String, ApprovalRecord>,
    request: ApprovalRequest,
    decision: Option<ApprovalDecision>,
) -> Result<ApprovalRecord, ApprovalError> {
    record_fixed(
        FIXED_TEST_TOOL,
        parent,
        verified,
        raw_lines,
        records,
        request,
        decision,
    )
}

#[cfg(target_os = "linux")]
pub(crate) fn record_fixed_disclosure(
    parent: &AuditParent,
    verified: &std::fs::Metadata,
    raw_lines: usize,
    records: &BTreeMap<String, ApprovalRecord>,
    request: ApprovalRequest,
    decision: Option<ApprovalDecision>,
) -> Result<ApprovalRecord, ApprovalError> {
    record_fixed(
        FIXED_DISCLOSURE_TOOL,
        parent,
        verified,
        raw_lines,
        records,
        request,
        decision,
    )
}

#[cfg(target_os = "linux")]
pub(crate) fn record_fixed_publication(
    parent: &AuditParent,
    verified: &std::fs::Metadata,
    raw_lines: usize,
    records: &BTreeMap<String, ApprovalRecord>,
    request: ApprovalRequest,
    decision: Option<ApprovalDecision>,
) -> Result<ApprovalRecord, ApprovalError> {
    record_fixed(
        FIXED_PUBLICATION_TOOL,
        parent,
        verified,
        raw_lines,
        records,
        request,
        decision,
    )
}

#[cfg(target_os = "linux")]
#[test]
fn fixed_publication_reserves_capacity_and_rejects_generic_policy_actions() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("approvals.jsonl");
    let session = format!("publish-p13-{}", "a".repeat(64));
    let now = Utc::now();
    let request = ApprovalRequest::at(
        format!("{session}:source:approval"),
        "project",
        &session,
        &session,
        FIXED_PUBLICATION_TOOL,
        format!("empty-sum-repair-publication-v1:sha256:{}", "b".repeat(64)),
        "metadata_only",
        "Publish the reviewed repair once",
        now,
        now + FIXED_BUILD_TTL,
    )
    .unwrap();
    let store = ApprovalStore::open(&path);
    // Supply synthetic line counts while retaining the actual pinned file and records.
    let record = |lines, decision| {
        let guard = store.lock_state().unwrap();
        let file = guard.parent.open_read().unwrap().unwrap();
        record_fixed_publication(
            &guard.parent,
            &file.metadata().unwrap(),
            lines,
            &guard.records,
            request.clone(),
            decision,
        )
    };
    assert!(matches!(record(9_998, None), Err(ApprovalError::Conflict)));
    assert!(std::fs::read(&path).unwrap().is_empty());
    let pending = record(9_997, None).unwrap();
    assert_eq!(pending.status, ApprovalStatus::Pending);
    let before = std::fs::read(&path).unwrap();
    assert!(matches!(
        store.check_policy::<ApprovalError>(request.clone(), || panic!("generic notification")),
        Err(ApprovalError::InvalidRequest(_))
    ));
    assert!(!store
        .reject_pending_action::<ApprovalError>(
            &request.request_id,
            &request.project_id,
            &session,
            &session,
            || panic!("generic rejection"),
        )
        .unwrap());
    for scope in [ApprovalScope::Task, ApprovalScope::Session] {
        assert!(matches!(
            record(1, Some(ApprovalDecision::Approve(scope))),
            Err(ApprovalError::Conflict)
        ));
    }
    let once = Some(ApprovalDecision::Approve(ApprovalScope::Once));
    assert!(matches!(
        record(9_999, once.clone()),
        Err(ApprovalError::Conflict)
    ));
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let approved = record(9_998, once.clone()).unwrap();
    assert_eq!(approved.status, ApprovalStatus::Approved);
    let mut consumed = approved.clone();
    consumed.status = ApprovalStatus::Consumed;
    let size = encoded_snapshot(&consumed).unwrap().len() as u64;
    let boundary = 4 * 1024 * 1024 - size;
    assert!(disclosure_fits(boundary - 1, 9_999, &consumed).unwrap());
    assert!(!disclosure_fits(boundary, 9_999, &consumed).unwrap());
    assert!(!disclosure_fits(0, 10_000, &consumed).unwrap());
    assert_eq!(approved.scope, Some(ApprovalScope::Once));
    assert_eq!(approved.request, pending.request);
    let before = std::fs::read(&path).unwrap();
    assert_eq!(record(2, once).unwrap(), approved);
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

#[cfg(target_os = "linux")]
#[test]
fn only_recheck_tests_reserve_capacity_for_decision_and_consumption() {
    for (capability, recheck) in [
        ("empty-sum-recheck-test-v1", true),
        ("empty-sum-test-v1", false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("approvals.jsonl");
        let store = ApprovalStore::open(&path);
        let now = Utc::now();
        let request = ApprovalRequest::at(
            "verify-key:test:approval",
            "project",
            "verify-key",
            "verify-key",
            FIXED_TEST_TOOL,
            format!("{capability}:sha256:{}", "a".repeat(64)),
            "metadata_only",
            "Run the fixed test suite once",
            now,
            now + FIXED_BUILD_TTL,
        )
        .unwrap();
        let record = |lines, decision| {
            let guard = store.lock_state().unwrap();
            let file = guard.parent.open_read().unwrap().unwrap();
            record_fixed_test(
                &guard.parent,
                &file.metadata().unwrap(),
                lines,
                &guard.records,
                request.clone(),
                decision,
            )
        };
        let once = Some(ApprovalDecision::Approve(ApprovalScope::Once));
        let approved = if recheck {
            assert!(matches!(record(9_998, None), Err(ApprovalError::Conflict)));
            assert!(std::fs::read(&path).unwrap().is_empty());
            assert_eq!(record(9_997, None).unwrap().status, ApprovalStatus::Pending);
            let before = std::fs::read(&path).unwrap();
            assert!(matches!(
                record(9_999, once.clone()),
                Err(ApprovalError::Conflict)
            ));
            assert_eq!(std::fs::read(&path).unwrap(), before);
            record(9_998, once).unwrap()
        } else {
            assert_eq!(record(9_998, None).unwrap().status, ApprovalStatus::Pending);
            record(9_999, once).unwrap()
        };
        assert_eq!(approved.status, ApprovalStatus::Approved);
        assert_eq!(approved.scope, Some(ApprovalScope::Once));
    }
}

fn record_fixed(
    tool: &str,
    parent: &AuditParent,
    verified: &std::fs::Metadata,
    raw_lines: usize,
    records: &BTreeMap<String, ApprovalRecord>,
    request: ApprovalRequest,
    decision: Option<ApprovalDecision>,
) -> Result<ApprovalRecord, ApprovalError> {
    request.validate()?;
    if request.tool_id != tool
        || matches!(
            decision,
            Some(ApprovalDecision::Approve(
                ApprovalScope::Task | ApprovalScope::Session
            ))
        )
    {
        return Err(ApprovalError::Conflict);
    }
    let now = Utc::now();
    let existing = records.get(&request.request_id);
    if let Some(current) = existing {
        if current.request.request_id != request.request_id
            || !current.request.same_intent(&request)
            || current.request.created_at > now
            || current.resolved_at.is_some_and(|at| {
                at < current.request.created_at || at >= current.request.expires_at || at > now
            })
            || current.request.expires_at - current.request.created_at != FIXED_BUILD_TTL
            || matches!(
                current.scope,
                Some(ApprovalScope::Task | ApprovalScope::Session)
            )
        {
            return Err(ApprovalError::Conflict);
        }
        if current.request.expires_at <= now {
            return Err(ApprovalError::Terminal);
        }
    }
    let record = match (existing, decision) {
        (None, None)
            if request.created_at > now
                || request.expires_at - request.created_at != FIXED_BUILD_TTL =>
        {
            return Err(ApprovalError::Conflict);
        }
        (None, None) if request.expires_at <= now => return Err(ApprovalError::Terminal),
        (None, None) => ApprovalRecord::pending(request),
        (None, Some(_)) => return Err(ApprovalError::InvalidRequest("unknown request_id".into())),
        (Some(current), None)
            if matches!(
                current.status,
                ApprovalStatus::Pending | ApprovalStatus::Approved
            ) =>
        {
            return Ok(current.clone());
        }
        (Some(current), Some(decision)) if current.status == ApprovalStatus::Pending => {
            let mut record = current.clone();
            record.resolved_at = Some(now);
            match decision {
                ApprovalDecision::Approve(scope) => {
                    record.status = ApprovalStatus::Approved;
                    record.scope = Some(scope);
                }
                ApprovalDecision::Reject => record.status = ApprovalStatus::Rejected,
            }
            record
        }
        (Some(current), Some(ApprovalDecision::Approve(ApprovalScope::Once)))
            if current.status == ApprovalStatus::Approved =>
        {
            return Ok(current.clone());
        }
        (Some(current), Some(ApprovalDecision::Reject))
            if current.status == ApprovalStatus::Rejected =>
        {
            return Ok(current.clone());
        }
        _ => return Err(ApprovalError::Terminal),
    };
    if (matches!(tool, FIXED_DISCLOSURE_TOOL | FIXED_PUBLICATION_TOOL)
        || (tool == FIXED_BUILD_TOOL
            && record
                .request
                .capability
                .starts_with("empty-sum-recheck-build-v1:"))
        || (tool == FIXED_TEST_TOOL
            && record
                .request
                .capability
                .starts_with("empty-sum-recheck-test-v1:")))
        && !disclosure_fits(verified.len(), raw_lines, &record)?
    {
        return Err(ApprovalError::Conflict);
    }
    append_verified_fixed(parent, verified, raw_lines, record, &mut FileApprovalIo)
}

// Check headroom at this snapshot, not a reservation against other writers.
// An approval and its consumption can replace nulls with "once" and an RFC3339
// UTC timestamp with nanoseconds. Allow 64 extra bytes for those fields and status.
pub(crate) fn disclosure_fits(
    bytes: u64,
    lines: usize,
    next: &ApprovalRecord,
) -> Result<bool, ApprovalError> {
    let following = match next.status {
        ApprovalStatus::Pending => 2,
        ApprovalStatus::Approved => 1,
        _ => 0,
    };
    let size = encoded_snapshot(next)?.len();
    let mut total = bytes;
    for offset in 0..=following {
        let bound = if offset == 0 {
            size
        } else {
            size.saturating_add(64)
        };
        if !crate::recovery_input::audit_append_fits(total, lines.saturating_add(offset), bound) {
            return Ok(false);
        }
        total = total.saturating_add(bound as u64);
    }
    Ok(true)
}

/// Use the snapshot obtained under both locks. Reload after every attempt:
/// a failed sync can leave a complete consumption visible on disk.
pub(crate) fn consume_fixed_build(
    parent: &AuditParent,
    verified: &std::fs::Metadata,
    raw_lines: usize,
    records: &BTreeMap<String, ApprovalRecord>,
    request: &ApprovalRequest,
) -> Result<ApprovalRecord, ApprovalError> {
    consume_fixed_build_with_io(
        parent,
        verified,
        raw_lines,
        records,
        request,
        &mut FileApprovalIo,
    )
}

fn consume_fixed_build_with_io(
    parent: &AuditParent,
    verified: &std::fs::Metadata,
    raw_lines: usize,
    records: &BTreeMap<String, ApprovalRecord>,
    request: &ApprovalRequest,
    io: &mut impl ApprovalIo,
) -> Result<ApprovalRecord, ApprovalError> {
    let grant = live_fixed_build(records, request)?;
    consume_verified_fixed(parent, verified, raw_lines, grant, io)
}

pub(crate) fn consume_fixed_test(
    parent: &AuditParent,
    verified: &std::fs::Metadata,
    raw_lines: usize,
    records: &BTreeMap<String, ApprovalRecord>,
    request: &ApprovalRequest,
) -> Result<ApprovalRecord, ApprovalError> {
    let grant = live_fixed_test(records, request)?;
    consume_verified_fixed(parent, verified, raw_lines, grant, &mut FileApprovalIo)
}

#[cfg(target_os = "linux")]
pub(crate) fn consume_fixed_disclosure(
    parent: &AuditParent,
    verified: &std::fs::Metadata,
    raw_lines: usize,
    records: &BTreeMap<String, ApprovalRecord>,
    request: &ApprovalRequest,
) -> Result<ApprovalRecord, ApprovalError> {
    consume_fixed_disclosure_with_io(
        parent,
        verified,
        raw_lines,
        records,
        request,
        &mut FileApprovalIo,
    )
}

#[cfg(target_os = "linux")]
fn consume_fixed_disclosure_with_io(
    parent: &AuditParent,
    verified: &std::fs::Metadata,
    raw_lines: usize,
    records: &BTreeMap<String, ApprovalRecord>,
    request: &ApprovalRequest,
    io: &mut impl ApprovalIo,
) -> Result<ApprovalRecord, ApprovalError> {
    let grant = live_fixed_disclosure(records, request)?;
    consume_verified_fixed(parent, verified, raw_lines, grant, io)
}

#[cfg(target_os = "linux")]
pub(crate) fn consume_fixed_publication(
    parent: &AuditParent,
    verified: &std::fs::Metadata,
    raw_lines: usize,
    records: &BTreeMap<String, ApprovalRecord>,
    request: &ApprovalRequest,
) -> Result<ApprovalRecord, ApprovalError> {
    consume_fixed_publication_with_io(
        parent,
        verified,
        raw_lines,
        records,
        request,
        &mut FileApprovalIo,
    )
}

#[cfg(target_os = "linux")]
fn consume_fixed_publication_with_io(
    parent: &AuditParent,
    verified: &std::fs::Metadata,
    raw_lines: usize,
    records: &BTreeMap<String, ApprovalRecord>,
    request: &ApprovalRequest,
    io: &mut impl ApprovalIo,
) -> Result<ApprovalRecord, ApprovalError> {
    let grant = live_fixed_publication(records, request)?;
    consume_verified_fixed(parent, verified, raw_lines, grant, io)
}

fn consume_verified_fixed(
    parent: &AuditParent,
    verified: &std::fs::Metadata,
    raw_lines: usize,
    grant: &ApprovalRecord,
    io: &mut impl ApprovalIo,
) -> Result<ApprovalRecord, ApprovalError> {
    let mut consumed = grant.clone();
    consumed.status = ApprovalStatus::Consumed;
    append_verified_fixed(parent, verified, raw_lines, consumed, io)
}

pub(crate) fn live_fixed_build<'a>(
    records: &'a BTreeMap<String, ApprovalRecord>,
    request: &ApprovalRequest,
) -> Result<&'a ApprovalRecord, ApprovalError> {
    live_fixed(FIXED_BUILD_TOOL, records, request)
}

pub(crate) fn live_fixed_test<'a>(
    records: &'a BTreeMap<String, ApprovalRecord>,
    request: &ApprovalRequest,
) -> Result<&'a ApprovalRecord, ApprovalError> {
    live_fixed(FIXED_TEST_TOOL, records, request)
}

#[cfg(target_os = "linux")]
pub(crate) fn live_fixed_disclosure<'a>(
    records: &'a BTreeMap<String, ApprovalRecord>,
    request: &ApprovalRequest,
) -> Result<&'a ApprovalRecord, ApprovalError> {
    live_fixed(FIXED_DISCLOSURE_TOOL, records, request)
}

#[cfg(target_os = "linux")]
pub(crate) fn live_fixed_publication<'a>(
    records: &'a BTreeMap<String, ApprovalRecord>,
    request: &ApprovalRequest,
) -> Result<&'a ApprovalRecord, ApprovalError> {
    let grant = live_fixed(FIXED_PUBLICATION_TOOL, records, request)?;
    // Another request may have claimed the publication scope since approval.
    if records.iter().any(|(id, row)| {
        id != &request.request_id
            && (row.request.session_id == request.session_id
                || row.request.task_run_id == request.task_run_id
                || row.request.capability == request.capability)
    }) {
        return Err(ApprovalError::Conflict);
    }
    Ok(grant)
}

fn live_fixed<'a>(
    tool: &str,
    records: &'a BTreeMap<String, ApprovalRecord>,
    request: &ApprovalRequest,
) -> Result<&'a ApprovalRecord, ApprovalError> {
    request.validate()?;
    let current = records
        .get(&request.request_id)
        .ok_or_else(|| ApprovalError::InvalidRequest("unknown request_id".into()))?;
    let stored = &current.request;
    if stored.tool_id != tool
        || stored.request_id != request.request_id
        || !stored.same_intent(request)
        || stored.expires_at - stored.created_at != FIXED_BUILD_TTL
    {
        return Err(ApprovalError::Conflict);
    }
    let now = Utc::now();
    if current.status != ApprovalStatus::Approved
        || current.scope != Some(ApprovalScope::Once)
        || !current
            .resolved_at
            .is_some_and(|at| stored.created_at <= at && at <= now)
        || now >= stored.expires_at
    {
        return Err(ApprovalError::Terminal);
    }
    Ok(current)
}

fn append_verified_fixed(
    parent: &AuditParent,
    verified: &std::fs::Metadata,
    raw_lines: usize,
    record: ApprovalRecord,
    io: &mut impl ApprovalIo,
) -> Result<ApprovalRecord, ApprovalError> {
    // Keep registration and consumption on the same bounded, pinned append path.
    let encoded = encoded_snapshot(&record)?;
    if !crate::recovery_input::audit_append_fits(verified.len(), raw_lines, encoded.len()) {
        return Err(ApprovalError::Conflict);
    }
    let mut file = parent.open_existing_append()?;
    if crate::recovery_inspector::metadata_changed(verified, &file.metadata()?) {
        return Err(ApprovalError::Conflict);
    }
    write_snapshot(parent, &mut file, &encoded, io)?;
    let current = parent.open_read()?.ok_or(ApprovalError::Conflict)?;
    if crate::recovery_inspector::metadata_changed(&file.metadata()?, &current.metadata()?) {
        return Err(ApprovalError::Conflict);
    }
    Ok(record)
}

fn load_records(path: &Path) -> Result<BTreeMap<String, ApprovalRecord>, ApprovalError> {
    load_records_at(&approval_parent(path)?)
}

fn approval_parent(path: &Path) -> Result<AuditParent, ApprovalError> {
    AuditParent::open(path, true)?.ok_or_else(|| io::Error::from(io::ErrorKind::NotFound).into())
}

fn load_records_at(
    parent: &AuditParent,
) -> Result<BTreeMap<String, ApprovalRecord>, ApprovalError> {
    let Some(file) = parent.open_read()? else {
        // Preserve constructor missing-file creation, but acknowledge it only
        // after syncing this actual fd and the same pinned directory.
        let file = parent.open_append()?;
        file.sync_data()?;
        parent.sync_directory()?;
        return Ok(BTreeMap::new());
    };
    replay_records(file)
}

// A final JSON value without a delimiter is readable, but cannot be appended to.
fn ensure_sealed_ledger(parent: &AuditParent) -> Result<(), ApprovalError> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = parent.open_read()?.ok_or(ApprovalError::Conflict)?;
    file.seek(SeekFrom::End(-1))?;
    let mut tail = [0];
    file.read_exact(&mut tail)?;
    if tail[0] != b'\n' {
        return Err(io::Error::from(io::ErrorKind::InvalidData).into());
    }
    Ok(())
}

fn replay_records(file: File) -> Result<BTreeMap<String, ApprovalRecord>, ApprovalError> {
    let reader = BufReader::new(file);
    let mut records = BTreeMap::new();
    for (line_index, line) in reader.lines().enumerate() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let line_number = line_index + 1;
        let record = serde_json::from_str::<ApprovalRecord>(&line)
            .map_err(|_| ApprovalError::InvalidJson { line: line_number })?;
        replay_snapshot(&mut records, record, line_number)?;
    }
    Ok(records)
}

pub(crate) fn replay_snapshot(
    records: &mut BTreeMap<String, ApprovalRecord>,
    record: ApprovalRecord,
    line_number: usize,
) -> Result<(), ApprovalError> {
    record.request.validate()?;
    if let Some(previous) = records.get(&record.request.request_id) {
        if previous == &record {
            return Ok(());
        }
        validate_replay_transition(previous, &record, line_number)?;
    } else {
        validate_initial_snapshot(&record, line_number)?;
    }
    records.insert(record.request.request_id.clone(), record);
    Ok(())
}

fn append_snapshot(parent: &AuditParent, record: &ApprovalRecord) -> Result<(), ApprovalError> {
    append_snapshot_with_io(parent, record, &mut FileApprovalIo)
}

trait ApprovalIo {
    fn write_line(&mut self, file: &mut File, bytes: &[u8]) -> io::Result<()> {
        file.write_all(bytes)
    }

    fn sync_file(&mut self, file: &File) -> io::Result<()> {
        file.sync_data()
    }

    fn sync_directory(&mut self, parent: &AuditParent) -> io::Result<()> {
        parent.sync_directory()
    }
}

struct FileApprovalIo;
impl ApprovalIo for FileApprovalIo {}

fn append_snapshot_with_io(
    parent: &AuditParent,
    record: &ApprovalRecord,
    io: &mut impl ApprovalIo,
) -> Result<(), ApprovalError> {
    let encoded = encoded_snapshot(record)?;
    let mut file = parent.open_append()?;
    write_snapshot(parent, &mut file, &encoded, io)
}

fn encoded_snapshot(record: &ApprovalRecord) -> Result<Vec<u8>, ApprovalError> {
    let mut encoded =
        serde_json::to_vec(record).map_err(|_| ApprovalError::InvalidJson { line: 0 })?;
    encoded.push(b'\n');
    Ok(encoded)
}

fn write_snapshot(
    parent: &AuditParent,
    file: &mut File,
    encoded: &[u8],
    io: &mut impl ApprovalIo,
) -> Result<(), ApprovalError> {
    io.write_line(file, encoded)?;
    io.sync_file(file)?;
    io.sync_directory(parent)?;
    Ok(())
}

fn validate_initial_snapshot(record: &ApprovalRecord, line: usize) -> Result<(), ApprovalError> {
    if record.status != ApprovalStatus::Pending
        || record.scope.is_some()
        || record.resolved_at.is_some()
    {
        return Err(ApprovalError::InvalidHistory { line });
    }
    Ok(())
}

fn validate_replay_transition(
    previous: &ApprovalRecord,
    next: &ApprovalRecord,
    line: usize,
) -> Result<(), ApprovalError> {
    if previous.request != next.request {
        return Err(ApprovalError::InvalidHistory { line });
    }
    validate_snapshot_shape(next, line)?;
    let legal = matches!(
        (previous.status, next.status),
        (ApprovalStatus::Pending, ApprovalStatus::Approved)
            | (ApprovalStatus::Pending, ApprovalStatus::Rejected)
            | (ApprovalStatus::Pending, ApprovalStatus::Expired)
            | (ApprovalStatus::Approved, ApprovalStatus::Consumed)
            | (ApprovalStatus::Approved, ApprovalStatus::Expired)
    );
    if !legal {
        return Err(ApprovalError::InvalidHistory { line });
    }
    // Consuming or expiring a grant preserves its original scope and decision.
    // Expiring an undecided request must not manufacture a decision either.
    if (previous.status == ApprovalStatus::Approved || next.status == ApprovalStatus::Expired)
        && (previous.scope != next.scope || previous.resolved_at != next.resolved_at)
    {
        return Err(ApprovalError::InvalidHistory { line });
    }
    Ok(())
}

fn validate_snapshot_shape(record: &ApprovalRecord, line: usize) -> Result<(), ApprovalError> {
    let valid = match record.status {
        ApprovalStatus::Pending => record.scope.is_none() && record.resolved_at.is_none(),
        ApprovalStatus::Approved => record.scope.is_some() && record.resolved_at.is_some(),
        ApprovalStatus::Rejected => record.scope.is_none() && record.resolved_at.is_some(),
        ApprovalStatus::Consumed => {
            record.scope == Some(ApprovalScope::Once) && record.resolved_at.is_some()
        }
        ApprovalStatus::Expired => {
            (record.scope.is_none() && record.resolved_at.is_none())
                || (record.scope.is_some() && record.resolved_at.is_some())
        }
    };
    if valid {
        Ok(())
    } else {
        Err(ApprovalError::InvalidHistory { line })
    }
}

#[cfg(all(test, target_os = "linux"))]
mod publication_tests {
    use super::*;
    use std::fs;

    fn pinned(guard: &ApprovalStateGuard<'_>) -> (fs::Metadata, usize) {
        let mut file = guard.parent.open_read().unwrap().unwrap();
        let verified = file.metadata().unwrap();
        let (lines, records) = crate::recovery_input::read_pinned_approvals(&mut file).unwrap();
        assert_eq!(records, guard.records);
        (verified, lines)
    }

    fn ledger(path: &Path, decision: ApprovalDecision) -> ApprovalRecord {
        let session = format!("publish-p13-{}", "a".repeat(64));
        let now = Utc::now() - chrono::Duration::minutes(1);
        let request = ApprovalRequest::at(
            format!("{session}:source:approval"),
            "project",
            &session,
            &session,
            FIXED_PUBLICATION_TOOL,
            format!("empty-sum-repair-publication-v1:sha256:{}", "b".repeat(64)),
            "source_write",
            "Publish the reviewed repair to src/totals.rs once",
            now,
            now + FIXED_BUILD_TTL,
        )
        .unwrap();
        let store = ApprovalStore::open(path);
        let record = |decision| {
            let guard = store.lock_state().unwrap();
            let (verified, lines) = pinned(&guard);
            record_fixed_publication(
                &guard.parent,
                &verified,
                lines,
                &guard.records,
                request.clone(),
                decision,
            )
            .unwrap()
        };
        assert_eq!(record(None).status, ApprovalStatus::Pending);
        assert!(matches!(
            consume(path, &request),
            Err(ApprovalError::Terminal)
        ));
        record(Some(decision))
    }

    fn consume(path: &Path, request: &ApprovalRequest) -> Result<ApprovalRecord, ApprovalError> {
        let store = ApprovalStore::open(path);
        let guard = store.lock_state()?;
        let (verified, lines) = pinned(&guard);
        consume_fixed_publication(&guard.parent, &verified, lines, &guard.records, request)
    }

    #[test]
    fn consumes_only_the_exact_once_grant_and_rejects_both_replays() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("approvals.jsonl");
        let grant = ledger(&path, ApprovalDecision::Approve(ApprovalScope::Once));
        let request = &grant.request;
        let mut expected = fs::read(&path).unwrap();
        let mut changed = request.clone();
        changed.capability = format!("empty-sum-repair-publication-v1:sha256:{}", "c".repeat(64));
        assert!(matches!(
            consume(&path, &changed),
            Err(ApprovalError::Conflict)
        ));
        assert_eq!(fs::read(&path).unwrap(), expected);
        let mut consumed = grant.clone();
        consumed.status = ApprovalStatus::Consumed;
        {
            let store = ApprovalStore::open(&path);
            let guard = store.lock_state().unwrap();
            let (verified, lines) = pinned(&guard);
            assert_eq!(
                live_fixed_publication(&guard.records, request).unwrap(),
                &grant
            );
            let attempt = || {
                consume_fixed_publication(&guard.parent, &verified, lines, &guard.records, request)
            };
            assert_eq!(attempt().unwrap(), consumed);
            assert!(matches!(attempt(), Err(ApprovalError::Conflict)));
        }
        expected.extend(encoded_snapshot(&consumed).unwrap());
        assert!(matches!(
            consume(&path, request),
            Err(ApprovalError::Terminal)
        ));
        assert_eq!(fs::read(&path).unwrap(), expected);
    }

    #[test]
    fn refuses_competing_scopes_or_candidate_without_appending() {
        for collision in ["session", "task", "capability"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("approvals.jsonl");
            let grant = ledger(&path, ApprovalDecision::Approve(ApprovalScope::Once));
            let request = &grant.request;
            let mut other = request.clone();
            other.request_id.push('x');
            if collision != "session" {
                other.session_id.push('x');
            }
            if collision != "task" {
                other.task_run_id.push('x');
            }
            if collision != "capability" {
                other.capability.push('x');
            }
            {
                let store = ApprovalStore::open(&path);
                let guard = store.lock_state().unwrap();
                append_snapshot(&guard.parent, &ApprovalRecord::pending(other)).unwrap();
            }
            let before = fs::read(&path).unwrap();
            assert!(matches!(
                consume(&path, request),
                Err(ApprovalError::Conflict)
            ));
            assert_eq!(fs::read(&path).unwrap(), before);
        }
    }

    #[test]
    fn rejects_denied_expired_wide_and_other_tool_grants() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("approvals.jsonl");
        let mut row = ledger(&path, ApprovalDecision::Reject);
        let before = fs::read(&path).unwrap();
        assert!(matches!(
            consume(&path, &row.request),
            Err(ApprovalError::Terminal)
        ));
        assert_eq!(fs::read(&path).unwrap(), before);

        let deny = |row: &ApprovalRecord| {
            let records = BTreeMap::from([(row.request.request_id.clone(), row.clone())]);
            live_fixed_publication(&records, &row.request).unwrap_err();
        };
        row.status = ApprovalStatus::Approved;
        for scope in [ApprovalScope::Session, ApprovalScope::Task] {
            row.scope = Some(scope);
            deny(&row);
        }
        row.scope = Some(ApprovalScope::Once);
        for tool in [FIXED_BUILD_TOOL, FIXED_TEST_TOOL, FIXED_DISCLOSURE_TOOL] {
            let mut other = row.clone();
            other.request.tool_id = tool.into();
            deny(&other);
        }
        row.request.created_at -= FIXED_BUILD_TTL;
        row.request.expires_at -= FIXED_BUILD_TTL;
        row.resolved_at = Some(row.request.created_at);
        deny(&row);
    }

    #[test]
    fn unconfirmed_consumption_never_returns_a_grant_or_allows_replay() {
        struct Fault {
            partial: bool,
        }
        impl ApprovalIo for Fault {
            fn write_line(&mut self, file: &mut File, bytes: &[u8]) -> io::Result<()> {
                if self.partial {
                    file.write_all(&bytes[..1])?;
                    return Err(io::Error::other("partial write"));
                }
                file.write_all(bytes)
            }

            fn sync_file(&mut self, _: &File) -> io::Result<()> {
                Err(io::Error::other("unconfirmed sync"))
            }
        }
        for partial in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("approvals.jsonl");
            let mut grant = ledger(&path, ApprovalDecision::Approve(ApprovalScope::Once));
            let mut expected = fs::read(&path).unwrap();
            {
                let store = ApprovalStore::open(&path);
                let guard = store.lock_state().unwrap();
                let (verified, lines) = pinned(&guard);
                let result = consume_fixed_publication_with_io(
                    &guard.parent,
                    &verified,
                    lines,
                    &guard.records,
                    &grant.request,
                    &mut Fault { partial },
                );
                assert!(matches!(result, Err(ApprovalError::Io(_))));
            }
            let replay = consume(&path, &grant.request);
            if partial {
                expected.push(b'{');
                assert!(matches!(
                    replay,
                    Err(ApprovalError::InvalidJson { line: 3 })
                ));
            } else {
                grant.status = ApprovalStatus::Consumed;
                expected.extend(encoded_snapshot(&grant).unwrap());
                assert!(matches!(replay, Err(ApprovalError::Terminal)));
            }
            assert_eq!(fs::read(&path).unwrap(), expected);
        }
    }
}
