//! Private export of an explicitly authorized, already reviewed source decision.
use super::RecoveryInputError;
use crate::domain::EventEnvelope;
use std::path::Path;

mod inspect;
#[cfg(target_os = "linux")]
pub(crate) use inspect::review_final_proposal;
pub use inspect::{inspect_proposal, ProposalInspection};

/// Compare the bytes with one run's staging receipt. A match is not delivery.
pub fn compare_proposal(
    events_path: &Path,
    loop_id: &str,
    task_run_id: &str,
    directory: &Path,
    authorization: Option<&str>,
) -> Result<(serde_json::Value, bool), RecoveryInputError> {
    use super::{reconcile, RecoveryInputError::InvalidRecord, EVENT_CAP};
    use crate::recovery_inspector::bounded_bytes;
    use serde_json::json;

    if loop_id.trim().is_empty() || task_run_id.trim().is_empty() {
        return Err(InvalidRecord);
    }
    let bytes = bounded_bytes(events_path, EVENT_CAP)
        .map_err(|_| RecoveryInputError::UnsafeOrUnavailable)?;
    let events = reconcile::decode_events(&reconcile::lines(&bytes)?)?;
    let file = inspect_proposal(directory)?;
    let chain = proposal_history(&events, loop_id, task_run_id)?;
    let receipt = chain.receipt.map(|event| &event.payload["staged_proposal"]);
    let content_match = receipt.map(|r| {
        r["decision_sha256"] == file.decision_sha256 && r["byte_count"] == file.byte_count
    });
    let scope_match = authorization.map(|scope| {
        receipt.is_some_and(|r| r["authorization_ref"] == authorization_reference(scope))
    });
    let completed = chain.completed.is_some();
    let review = !completed
        || file.state != "final_only"
        || content_match != Some(true)
        || scope_match == Some(false);
    Ok((
        json!({
            "state":file.state, "decision_sha256":file.decision_sha256, "byte_count":file.byte_count,
            "content_match":content_match, "scope_match":scope_match, "loop_completed":completed,
            "review_required":review, "delivery_confirmed":false, "resume_authorized":false,
        }),
        review,
    ))
}

struct ProposalHistory<'a> {
    receipt: Option<&'a EventEnvelope>,
    completed: Option<&'a EventEnvelope>,
}

// Diagnostics can inspect incomplete runs. Only a paired receipt and successful
// terminal event can be used to reconstruct a publication approval.
fn proposal_history<'a>(
    events: &'a [EventEnvelope],
    loop_id: &str,
    task_run_id: &str,
) -> Result<ProposalHistory<'a>, RecoveryInputError> {
    use super::{reconcile, RecoveryInputError::InvalidRecord};
    let mut owner = None;
    let mut active_call = None;
    let mut failed_call = false;
    let mut seen_calls = std::collections::HashSet::new();
    let mut receipt = None;
    let mut terminal = None;
    for event in events
        .iter()
        .filter(|e| reconcile::belongs_to_loop(e, loop_id))
    {
        let identity = (&event.project_id, &event.goal_id, &event.attempt_id);
        if event.event_type == "loop_started" {
            if owner.is_some()
                || event.task_run_id.as_deref() != Some(task_run_id)
                || [&event.project_id, &event.goal_id, &event.attempt_id]
                    .iter()
                    .any(|id| id.as_deref().is_none_or(|s| s.trim().is_empty()))
            {
                return Err(InvalidRecord);
            }
            owner = Some(identity);
        }
        let staged = event.payload.get("staged_proposal");
        let end = matches!(
            event.event_type.as_str(),
            "loop_completed" | "loop_failed" | "loop_cancelled"
        );
        let model = matches!(
            event.event_type.as_str(),
            "model_call_started" | "model_call_completed" | "model_call_failed"
        );
        if staged.is_none() && !end && !model && event.event_type != "loop_started" {
            continue;
        }
        let expected_status = match event.event_type.as_str() {
            "loop_started" => Some("running"),
            "loop_completed" => Some("completed"),
            "loop_failed" => Some("failed"),
            "loop_cancelled" => Some("cancelled"),
            _ => None,
        };
        if terminal.is_some()
            || owner != Some(identity)
            || event.aggregate_type != "loop_run"
            || event.aggregate_id != loop_id
            || event.correlation_id != loop_id
            || event.loop_run_id.as_deref() != Some(loop_id)
            || event.task_run_id.as_deref() != Some(task_run_id)
            // Older records and command-driven cancellation can omit status.
            || expected_status.is_some_and(|expected| {
                event
                    .payload
                    .get("status")
                    .is_some_and(|value| value.as_str() != Some(expected))
            })
            || event
                .payload
                .get("attempt_id")
                .is_some_and(|value| value.as_str() != event.attempt_id.as_deref())
            || !reconcile::run_identity_matches(
                event,
                loop_id,
                event.project_id.as_deref().ok_or(InvalidRecord)?,
                event.goal_id.as_deref().ok_or(InvalidRecord)?,
                task_run_id,
            )
        {
            return Err(InvalidRecord);
        }
        // Source proposals use one sequential attempt without retries or fallback.
        if model {
            let id = event.payload["model_call_id"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .ok_or(InvalidRecord)?;
            if event.event_type == "model_call_started" {
                if failed_call
                    || receipt.is_some()
                    || active_call.is_some()
                    || !seen_calls.insert(id)
                {
                    return Err(InvalidRecord);
                }
                active_call = Some(id);
            } else if active_call.take() != Some(id) {
                return Err(InvalidRecord);
            } else {
                failed_call = event.event_type == "model_call_failed";
            }
        }
        if staged.is_some() {
            if receipt.is_some()
                || event.event_type != "model_call_completed"
                || event.payload["decision"] != "complete_loop"
            {
                return Err(InvalidRecord);
            }
            receipt = Some(event);
        }
        if end {
            if active_call.is_some() || (event.event_type == "loop_completed" && failed_call) {
                return Err(InvalidRecord);
            }
            terminal = Some(event);
        }
    }
    Ok(ProposalHistory {
        receipt,
        completed: terminal.filter(|event| event.event_type == "loop_completed"),
    })
}

/// Correlate the original scope without logging the reusable CLI argument.
pub fn authorization_reference(authorization: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update(b"steerbox:proposal-scope:v1\0");
    hash.update(authorization.as_bytes());
    format!("sha256:{:x}", hash.finalize())
}

/// Caller-supplied selectors for looking up a proposal; none of these fields
/// are trusted until the event log and private proposal have been rechecked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProposalSourceSelector {
    pub loop_run_id: String,
    pub task_run_id: String,
    pub attempt_id: String,
    pub directory: std::path::PathBuf,
    pub authorization: String,
}

/// Stable source identity re-derived from the completed run and its private bytes.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerifiedProposalSource {
    pub project_id: String,
    pub loop_run_id: String,
    pub task_run_id: String,
    pub attempt_id: String,
    pub model_call_id: String,
    pub proposal_event_id: String,
    pub proposal_sequence: u64,
    pub terminal_event_id: String,
    pub terminal_sequence: u64,
    pub decision_sha256: String,
    pub byte_count: u64,
    pub authorization_ref: String,
}

/// Re-derive one completed model proposal from durable events and private bytes.
pub fn verify_completed_proposal(
    events_path: &Path,
    project_id: &str,
    selector: &ProposalSourceSelector,
) -> Result<VerifiedProposalSource, RecoveryInputError> {
    use super::{reconcile, RecoveryInputError::InvalidRecord, EVENT_CAP};
    use crate::recovery_inspector::bounded_bytes;

    if [
        project_id,
        selector.loop_run_id.as_str(),
        selector.task_run_id.as_str(),
        selector.attempt_id.as_str(),
        selector.authorization.as_str(),
    ]
    .iter()
    .any(|value| value.trim().is_empty())
    {
        return Err(InvalidRecord);
    }
    let bytes = bounded_bytes(events_path, EVENT_CAP)
        .map_err(|_| RecoveryInputError::UnsafeOrUnavailable)?;
    let events = reconcile::decode_events(&reconcile::lines(&bytes)?)?;
    let file = inspect_proposal(&selector.directory)?;
    if file.state != "final_only" {
        return Err(InvalidRecord);
    }

    let source = completed_proposal_history(&events, &selector.loop_run_id, &selector.task_run_id)?;
    if source.project_id != project_id
        || source.attempt_id != selector.attempt_id
        || source.decision_sha256 != file.decision_sha256
        || source.byte_count != file.byte_count
        || source.authorization_ref != authorization_reference(&selector.authorization)
    {
        return Err(InvalidRecord);
    }
    Ok(source)
}

/// Reconstruct durable provenance without requiring the staging directory to survive.
pub(crate) fn completed_proposal_history(
    events: &[EventEnvelope],
    loop_id: &str,
    task_run_id: &str,
) -> Result<VerifiedProposalSource, RecoveryInputError> {
    use super::RecoveryInputError::InvalidRecord;
    let chain = proposal_history(events, loop_id, task_run_id)?;
    let proposal = chain.receipt.ok_or(InvalidRecord)?;
    let terminal = chain.completed.ok_or(InvalidRecord)?;
    let receipt = &proposal.payload["staged_proposal"];
    let decision_sha256 = receipt["decision_sha256"].as_str().ok_or(InvalidRecord)?;
    let authorization_ref = receipt["authorization_ref"].as_str().ok_or(InvalidRecord)?;
    if proposal.sequence_no >= terminal.sequence_no
        || [decision_sha256, authorization_ref].iter().any(|hash| {
            crate::workspace_snapshot::validate_content_hash(hash).is_err()
                || hash.bytes().any(|byte| byte.is_ascii_uppercase())
        })
    {
        return Err(InvalidRecord);
    }

    Ok(VerifiedProposalSource {
        project_id: proposal.project_id.clone().ok_or(InvalidRecord)?,
        loop_run_id: loop_id.to_owned(),
        task_run_id: task_run_id.to_owned(),
        attempt_id: proposal.attempt_id.clone().ok_or(InvalidRecord)?,
        model_call_id: proposal.payload["model_call_id"]
            .as_str()
            .ok_or(InvalidRecord)?
            .to_owned(),
        proposal_event_id: proposal.event_id.clone(),
        proposal_sequence: proposal.sequence_no.ok_or(InvalidRecord)?,
        terminal_event_id: terminal.event_id.clone(),
        terminal_sequence: terminal.sequence_no.ok_or(InvalidRecord)?,
        decision_sha256: decision_sha256.to_owned(),
        byte_count: receipt["byte_count"]
            .as_u64()
            .filter(|count| *count > 0)
            .ok_or(InvalidRecord)?,
        authorization_ref: authorization_ref.to_owned(),
    })
}

/// Preparing a destination neither creates an entry nor grants execution authority.
pub struct ProposalDestination {
    pub(crate) authorization_ref: Option<String>,
    #[cfg(unix)]
    output: unix::Directory,
    #[cfg(unix)]
    excluded: [unix::Directory; 2],
    #[cfg(unix)]
    staged: std::sync::OnceLock<std::fs::File>,
}

impl ProposalDestination {
    pub fn with_authorization_reference(mut self, authorization: &str) -> Self {
        self.authorization_ref = Some(authorization_reference(authorization));
        self
    }
}

#[cfg(unix)]
mod unix {
    use super::super::{decode_strict, io, validate_path, RECORD_CAP};
    use super::{Path, ProposalDestination, RecoveryInputError};
    use crate::audit_store::AuditParent;
    use std::ffi::CString;
    use std::fs::{self, Metadata};
    use std::io::{ErrorKind, Write};
    use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
    use std::path::PathBuf;
    use RecoveryInputError::{InvalidRecord, LimitReached, UnsafeOrUnavailable, WriteUnconfirmed};

    const NAME: &str = "proposal.json";
    const STAGING: &str = ".proposal.pending";

    pub(super) struct Directory {
        path: PathBuf,
        parent: AuditParent,
    }

    fn identity(meta: &Metadata) -> (u64, u64) {
        (meta.dev(), meta.ino())
    }

    impl Directory {
        fn pin(path: &Path) -> Result<Self, RecoveryInputError> {
            validate_path(path)?;
            // AuditParent walks every component without following links. The
            // basename is only bound, never opened, for the excluded roots.
            let parent = AuditParent::open(&path.join(NAME), false)
                .map_err(|_| UnsafeOrUnavailable)?
                .ok_or(UnsafeOrUnavailable)?;
            Ok(Self {
                path: path.to_owned(),
                parent,
            })
        }

        fn check(&self) -> Result<Metadata, RecoveryInputError> {
            let current = Self::pin(&self.path)?;
            let meta = self
                .parent
                .directory_metadata()
                .map_err(|_| UnsafeOrUnavailable)?;
            let named = current
                .parent
                .directory_metadata()
                .map_err(|_| UnsafeOrUnavailable)?;
            if identity(&meta) != identity(&named) {
                return Err(UnsafeOrUnavailable);
            }
            Ok(meta)
        }
    }

    impl ProposalDestination {
        fn pin_directories(
            directory: &Path,
            workspace: &Path,
            data_root: &Path,
        ) -> Result<Self, RecoveryInputError> {
            Ok(Self {
                authorization_ref: None,
                output: Directory::pin(directory)?,
                excluded: [Directory::pin(workspace)?, Directory::pin(data_root)?],
                staged: Default::default(),
            })
        }

        pub fn prepare(
            directory: &Path,
            workspace: &Path,
            data_root: &Path,
        ) -> Result<Self, RecoveryInputError> {
            let destination = Self::pin_directories(directory, workspace, data_root)?;
            destination.revalidate()?;
            Ok(destination)
        }

        #[cfg(target_os = "linux")]
        pub(super) fn pin_for_review(
            directory: &Path,
            workspace: &Path,
            data_root: &Path,
        ) -> Result<Self, RecoveryInputError> {
            if workspace.starts_with(data_root) || data_root.starts_with(workspace) {
                return Err(UnsafeOrUnavailable);
            }
            let pinned = Self::pin_directories(directory, workspace, data_root)?;
            let [work, data] = &pinned.excluded;
            if identity(&work.check()?) == identity(&data.check()?) {
                return Err(UnsafeOrUnavailable);
            }
            pinned.check_directories()?;
            Ok(pinned)
        }

        pub(super) fn check_directories(&self) -> Result<(), RecoveryInputError> {
            let path = &self.output.path;
            let meta = self.output.check()?;
            if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o7777 != 0o700 {
                return Err(UnsafeOrUnavailable);
            }
            for root in &self.excluded {
                if path.starts_with(&root.path)
                    || root.path.starts_with(path)
                    || identity(&meta) == identity(&root.check()?)
                {
                    return Err(UnsafeOrUnavailable);
                }
            }
            Ok(())
        }

        pub fn revalidate(&self) -> Result<(), RecoveryInputError> {
            self.check_directories()?;
            let path = CString::new(self.output.path.as_os_str().as_bytes())
                .map_err(|_| UnsafeOrUnavailable)?;
            // SAFETY: path is a live NUL-terminated string. Check access without
            // a probe file; only the exclusive create can confirm writability.
            if unsafe { libc::access(path.as_ptr(), libc::W_OK | libc::X_OK) } != 0 {
                return Err(UnsafeOrUnavailable);
            }
            for name in [NAME, STAGING] {
                match fs::symlink_metadata(self.output.path.join(name)) {
                    Err(error) if error.kind() == ErrorKind::NotFound => (),
                    _ => return Err(UnsafeOrUnavailable),
                }
            }
            Ok(())
        }

        #[cfg(test)]
        pub(super) fn save(&self, decision: &str) -> Result<(), RecoveryInputError> {
            self.stage(decision)?;
            self.publish(decision)
        }

        pub(crate) fn stage(&self, decision: &str) -> Result<(), RecoveryInputError> {
            let bytes = decision.as_bytes();
            if bytes.len() >= RECORD_CAP {
                return Err(LimitReached);
            }
            if !decode_strict::<serde_json::Value>(bytes)?.is_object() {
                return Err(InvalidRecord);
            }
            self.revalidate()?;
            self.stage_bytes(bytes).map_err(|_| WriteUnconfirmed)
        }

        fn stage_bytes(&self, bytes: &[u8]) -> Result<(), RecoveryInputError> {
            let parent = &self.output.parent;
            let staging = parent
                .sibling(STAGING.as_ref())
                .map_err(|_| WriteUnconfirmed)?;
            let mut file = staging.open_create_new().map_err(|_| WriteUnconfirmed)?;
            let created = file.metadata().map_err(|_| WriteUnconfirmed)?;
            if created.uid() != unsafe { libc::geteuid() } || created.mode() & 0o7777 != 0o600 {
                return Err(WriteUnconfirmed);
            }
            self.check_directories()?;
            file.write_all(bytes).map_err(|_| WriteUnconfirmed)?;
            file.sync_all().map_err(|_| WriteUnconfirmed)?;
            // Keep a durable pending entry until the complete, no-clobber link
            // has been synced. A crash leaving either name blocks a new run.
            parent.sync_directory().map_err(|_| WriteUnconfirmed)?;
            self.staged.set(file).map_err(|_| WriteUnconfirmed)?;
            self.check_pending(bytes).map(|_| ())
        }

        fn check_pending(&self, bytes: &[u8]) -> Result<Metadata, RecoveryInputError> {
            self.check_directories()?;
            let created = self
                .staged
                .get()
                .ok_or(WriteUnconfirmed)?
                .metadata()
                .map_err(|_| WriteUnconfirmed)?;
            let pending = self.output.path.join(STAGING);
            if io::read_private(&pending, bytes.len() + 1)? != bytes
                || identity(&fs::symlink_metadata(&pending).map_err(|_| WriteUnconfirmed)?)
                    != identity(&created)
            {
                return Err(WriteUnconfirmed);
            }
            Ok(created)
        }

        pub(crate) fn verify_staged(&self, decision: &str) -> Result<(), RecoveryInputError> {
            self.check_pending(decision.as_bytes()).map(|_| ())
        }

        /// Publish only this run's staged bytes, after the host commits its projection.
        pub fn publish(&self, decision: &str) -> Result<(), RecoveryInputError> {
            let bytes = decision.as_bytes();
            let created = self.check_pending(bytes)?;
            let parent = &self.output.parent;
            let staging = parent
                .sibling(STAGING.as_ref())
                .map_err(|_| WriteUnconfirmed)?;
            parent
                .link_from(STAGING.as_ref())
                .map_err(|_| WriteUnconfirmed)?;
            parent.sync_directory().map_err(|_| WriteUnconfirmed)?;
            staging.remove_file().map_err(|_| WriteUnconfirmed)?;
            parent.sync_directory().map_err(|_| WriteUnconfirmed)?;

            let target = self.output.path.join(NAME);
            if io::read_private(&target, bytes.len() + 1)? != bytes
                || identity(&fs::symlink_metadata(&target).map_err(|_| WriteUnconfirmed)?)
                    != identity(&created)
            {
                return Err(WriteUnconfirmed);
            }
            self.check_directories()
        }
    }
}

#[cfg(not(unix))]
impl ProposalDestination {
    pub fn prepare(_: &Path, _: &Path, _: &Path) -> Result<Self, RecoveryInputError> {
        Err(RecoveryInputError::UnsafeOrUnavailable)
    }

    pub fn revalidate(&self) -> Result<(), RecoveryInputError> {
        Err(RecoveryInputError::UnsafeOrUnavailable)
    }

    pub(crate) fn stage(&self, _: &str) -> Result<(), RecoveryInputError> {
        Err(RecoveryInputError::UnsafeOrUnavailable)
    }

    pub(crate) fn verify_staged(&self, _: &str) -> Result<(), RecoveryInputError> {
        Err(RecoveryInputError::UnsafeOrUnavailable)
    }

    pub fn publish(&self, _: &str) -> Result<(), RecoveryInputError> {
        Err(RecoveryInputError::UnsafeOrUnavailable)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs::{self, Permissions};
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::path::PathBuf;

    fn private(path: PathBuf) -> PathBuf {
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o700)).unwrap();
        path
    }

    fn setup() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        (
            temp,
            private(root.join("out")),
            private(root.join("work")),
            private(root.join("data")),
        )
    }

    fn completed_proposal_events() -> Vec<EventEnvelope> {
        use serde_json::json;
        use sha2::{Digest, Sha256};

        [
            ("loop_started", json!({"status":"running"})),
            ("model_call_started", json!({"model_call_id":"call-1"})),
            (
                "model_call_completed",
                json!({
                    "model_call_id":"call-1",
                    "decision":"complete_loop",
                    "staged_proposal":{
                        "decision_sha256":format!("sha256:{:x}", Sha256::digest(b"synthetic")),
                        "byte_count":9,
                        "authorization_ref":authorization_reference("synthetic-authorization")
                    }
                }),
            ),
            ("loop_completed", json!({"status":"completed"})),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, (event_type, payload))| {
            let mut event = EventEnvelope::new(
                "loop_run",
                format!("event-{}", index + 1),
                event_type,
                "loop-1",
                "loop-1",
                payload,
            )
            .unwrap();
            event.project_id = Some("project-1".into());
            event.goal_id = Some("goal-1".into());
            event.task_run_id = Some("task-run-1".into());
            event.attempt_id = Some("attempt-1".into());
            event.loop_run_id = Some("loop-1".into());
            event.sequence_no = Some(index as u64 + 1);
            event
        })
        .collect()
    }

    #[test]
    fn completed_proposal_history_accepts_producer_fields_and_legacy_missing_status() {
        let mut events = completed_proposal_events();
        let expected = completed_proposal_history(&events, "loop-1", "task-run-1").unwrap();
        assert_eq!(expected.model_call_id, "call-1");
        assert_eq!(expected.proposal_event_id, "event-3");
        assert_eq!(expected.terminal_event_id, "event-4");
        events[0].payload.as_object_mut().unwrap().remove("status");
        events[3].payload.as_object_mut().unwrap().remove("status");
        assert_eq!(
            completed_proposal_history(&events, "loop-1", "task-run-1").unwrap(),
            expected
        );
    }

    #[test]
    fn completed_proposal_history_rejects_mismatched_correlation() {
        for index in 0..4 {
            let mut events = completed_proposal_events();
            events[index].correlation_id = "other-loop".into();
            assert_eq!(
                completed_proposal_history(&events, "loop-1", "task-run-1"),
                Err(RecoveryInputError::InvalidRecord),
                "{} correlation_id",
                events[index].event_type
            );
        }
    }

    #[test]
    fn completed_proposal_history_rejects_mismatched_aggregate_type() {
        for index in 0..4 {
            let mut events = completed_proposal_events();
            events[index].aggregate_type = "task_run".into();
            assert_eq!(
                completed_proposal_history(&events, "loop-1", "task-run-1"),
                Err(RecoveryInputError::InvalidRecord),
                "{} aggregate_type",
                events[index].event_type
            );
        }
    }

    #[test]
    fn completed_proposal_history_rejects_mismatched_aggregate_id() {
        for index in 0..4 {
            let mut events = completed_proposal_events();
            events[index].aggregate_id = "other-loop".into();
            assert_eq!(
                completed_proposal_history(&events, "loop-1", "task-run-1"),
                Err(RecoveryInputError::InvalidRecord),
                "{} aggregate_id",
                events[index].event_type
            );
        }
    }

    #[test]
    fn proposal_history_rejects_contradictory_lifecycle_status() {
        use serde_json::json;

        for (index, event_type, expected_status) in [
            (0, "loop_started", "running"),
            (3, "loop_completed", "completed"),
            (3, "loop_failed", "failed"),
            (3, "loop_cancelled", "cancelled"),
        ] {
            for status in [
                json!("running"),
                json!("completed"),
                json!("failed"),
                json!("cancelled"),
                json!(null),
                json!(42),
            ] {
                if status.as_str() == Some(expected_status) {
                    continue;
                }
                let mut events = completed_proposal_events();
                events[index].event_type = event_type.into();
                events[index].payload["status"] = status.clone();
                assert!(
                    matches!(
                        proposal_history(&events, "loop-1", "task-run-1"),
                        Err(RecoveryInputError::InvalidRecord)
                    ),
                    "{event_type} with status {status}"
                );
            }
        }
    }

    #[test]
    fn proposal_history_accepts_failed_and_cancelled_status_or_legacy_absence() {
        for (event_type, status) in [("loop_failed", "failed"), ("loop_cancelled", "cancelled")] {
            let mut events = completed_proposal_events();
            events[3].event_type = event_type.into();
            events[3].payload["status"] = status.into();
            assert!(proposal_history(&events, "loop-1", "task-run-1")
                .unwrap()
                .completed
                .is_none());
            events[3].payload.as_object_mut().unwrap().remove("status");
            assert!(proposal_history(&events, "loop-1", "task-run-1")
                .unwrap()
                .completed
                .is_none());
            assert_eq!(
                completed_proposal_history(&events, "loop-1", "task-run-1"),
                Err(RecoveryInputError::InvalidRecord)
            );
        }
    }

    #[test]
    fn completed_proposal_rejects_second_model_call_after_failure() {
        use crate::domain::EventEnvelope;
        use serde_json::json;
        use sha2::{Digest, Sha256};

        let (temp, _out, _work, _data) = setup();
        let events_path = temp.path().join("events.jsonl");
        let proposal_dir = private(temp.path().join("proposal"));
        let proposal_bytes = br#"{"decision":"synthetic"}"#;
        let proposal_path = proposal_dir.join("proposal.json");
        fs::write(&proposal_path, proposal_bytes).unwrap();
        fs::set_permissions(&proposal_path, Permissions::from_mode(0o600)).unwrap();

        let mut events = Vec::new();
        let mut push = |event_id: &str, event_type: &str, payload: serde_json::Value| {
            let mut event = EventEnvelope::new(
                "loop_run", event_id, event_type, "loop-1", "loop-1", payload,
            )
            .unwrap();
            event.project_id = Some("project-1".into());
            event.goal_id = Some("goal-1".into());
            event.task_run_id = Some("task-run-1".into());
            event.attempt_id = Some("attempt-1".into());
            event.loop_run_id = Some("loop-1".into());
            event.sequence_no = Some(events.len() as u64 + 1);
            events.push(event);
        };

        push("event-1", "loop_started", json!({}));
        push(
            "event-2",
            "model_call_started",
            json!({"model_call_id":"call-1"}),
        );
        push(
            "event-3",
            "model_call_failed",
            json!({"model_call_id":"call-1"}),
        );
        push(
            "event-4",
            "model_call_started",
            json!({"model_call_id":"call-2"}),
        );
        push(
            "event-5",
            "model_call_completed",
            json!({
                "model_call_id":"call-2",
                "decision":"complete_loop",
                "staged_proposal":{
                    "decision_sha256":format!("sha256:{:x}", Sha256::digest(proposal_bytes)),
                    "byte_count":proposal_bytes.len(),
                    "authorization_ref":authorization_reference("synthetic-authorization")
                }
            }),
        );
        push("event-6", "loop_completed", json!({}));

        fs::write(
            &events_path,
            events
                .iter()
                .map(|event| serde_json::to_string(event).unwrap())
                .collect::<Vec<_>>()
                .join("\n")
                + "\n",
        )
        .unwrap();

        let selector = ProposalSourceSelector {
            loop_run_id: "loop-1".into(),
            task_run_id: "task-run-1".into(),
            attempt_id: "attempt-1".into(),
            directory: proposal_dir,
            authorization: "synthetic-authorization".into(),
        };
        assert_eq!(
            verify_completed_proposal(&events_path, "project-1", &selector).unwrap_err(),
            RecoveryInputError::InvalidRecord
        );
    }

    #[test]
    fn preflight_is_read_only_and_save_preserves_raw_bytes() {
        let (_temp, out, work, data) = setup();
        let dest = ProposalDestination::prepare(&out, &work, &data).unwrap();
        dest.revalidate().unwrap();
        assert_eq!(fs::read_dir(&out).unwrap().count(), 0);
        let raw = " { \"z\": 1, \"a\": true }\n";
        dest.save(raw).unwrap();
        let target = out.join("proposal.json");
        assert_eq!(fs::read(&target).unwrap(), raw.as_bytes());
        assert_eq!(
            target.metadata().unwrap().permissions().mode() & 0o7777,
            0o600
        );
        assert!(ProposalDestination::prepare(&out, &work, &data).is_err());
    }

    #[test]
    fn rejects_missing_relative_traversal_symlinks_and_protected_trees() {
        let (_temp, out, work, data) = setup();
        let missing = out.join("missing");
        let alias = out.with_file_name("alias");
        symlink(&out, &alias).unwrap();
        private(out.join("child"));
        for path in [
            missing.clone(),
            PathBuf::from("relative"),
            work.join("../out"),
            alias.clone(),
            alias.join("child"),
            work.clone(),
            data.clone(),
            private(work.join("out")),
            private(data.join("out")),
        ] {
            assert!(ProposalDestination::prepare(&path, &work, &data).is_err());
        }
        assert!(!missing.exists());
    }

    #[test]
    fn permissions_and_directory_identity_are_rechecked() {
        for mode in [0o500, 0o600, 0o750, 0o1700] {
            let (_temp, out, work, data) = setup();
            let dest = ProposalDestination::prepare(&out, &work, &data).unwrap();
            fs::set_permissions(&out, Permissions::from_mode(mode)).unwrap();
            assert!(dest.revalidate().is_err());
            assert!(dest.save("{}").is_err());
            fs::set_permissions(&out, Permissions::from_mode(0o700)).unwrap();
            assert!(!out.join("proposal.json").exists());
        }
        let (_temp, out, work, data) = setup();
        for path in [&out, &work, &data] {
            let dest = ProposalDestination::prepare(&out, &work, &data).unwrap();
            let moved = path.with_extension("moved");
            fs::rename(path, &moved).unwrap();
            private(path.to_owned());
            assert!(dest.revalidate().is_err());
            assert!(dest.save("{}").is_err());
            assert!(!moved.join("proposal.json").exists());
            assert!(!out.join("proposal.json").exists());
        }
    }

    #[test]
    fn staged_decision_survives_before_projection_and_never_clobbers_a_late_arrival() {
        let (_temp, out, work, data) = setup();
        let dest = ProposalDestination::prepare(&out, &work, &data).unwrap();
        let pending = out.join(".proposal.pending");
        let target = out.join("proposal.json");
        assert!(dest.publish("{}").is_err());
        dest.stage("{}").unwrap();
        assert_eq!(fs::read(&pending).unwrap(), b"{}");
        assert!(!target.exists());
        assert!(dest.publish("{ }").is_err());
        fs::write(&target, b"other").unwrap();
        assert!(dest.publish("{}").is_err());
        drop(dest);
        assert_eq!(fs::read(&target).unwrap(), b"other");
        assert_eq!(fs::read(&pending).unwrap(), b"{}");
        assert!(ProposalDestination::prepare(&out, &work, &data).is_err());
    }

    #[test]
    fn interrupted_publication_preserves_partial_and_dual_name_evidence() {
        let (_temp, out, work, data) = setup();
        let dest = ProposalDestination::prepare(&out, &work, &data).unwrap();
        let pending = out.join(".proposal.pending");
        let target = out.join("proposal.json");
        fs::write(&pending, b"{").unwrap();
        assert!(dest.save("{}").is_err());
        assert!(ProposalDestination::prepare(&out, &work, &data).is_err());
        assert!(!target.exists());
        assert_eq!(fs::read(&pending).unwrap(), b"{");
        fs::write(&pending, b"{}").unwrap();
        fs::hard_link(&pending, &target).unwrap();
        assert!(ProposalDestination::prepare(&out, &work, &data).is_err());
        assert_eq!(fs::read(&pending).unwrap(), b"{}");
        assert_eq!(fs::read(&target).unwrap(), b"{}");
    }

    #[test]
    fn late_collisions_and_dangling_links_are_preserved() {
        let (_temp, out, work, data) = setup();
        let target = out.join("proposal.json");
        let dest = ProposalDestination::prepare(&out, &work, &data).unwrap();
        fs::write(&target, b"original").unwrap();
        assert!(dest.save("{}").is_err());
        assert_eq!(fs::read(&target).unwrap(), b"original");
        fs::remove_file(&target).unwrap();
        let dest = ProposalDestination::prepare(&out, &work, &data).unwrap();
        let missing = work.join("missing");
        symlink(&missing, &target).unwrap();
        assert!(ProposalDestination::prepare(&out, &work, &data).is_err());
        assert!(dest.save("{}").is_err());
        assert_eq!(fs::read_link(&target).unwrap(), missing);
        assert!(!missing.exists());
    }

    #[test]
    fn invalid_decisions_leave_no_entry_or_error_detail() {
        let (_temp, out, work, data) = setup();
        let dest = ProposalDestination::prepare(&out, &work, &data).unwrap();
        let error = dest.save("synthetic private body").unwrap_err();
        assert_eq!(error, RecoveryInputError::InvalidRecord);
        assert!(!error.to_string().contains("synthetic"));
        assert!(!error.to_string().contains(out.to_str().unwrap()));
        assert!(!out.join("proposal.json").exists());
    }
}
