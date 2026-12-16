//! Private export of an explicitly authorized, already reviewed source decision.
use super::RecoveryInputError;
use std::path::Path;

mod inspect;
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
    let mut owner = None;
    let mut active_call = None;
    let mut seen_calls = std::collections::HashSet::new();
    let mut receipt = None;
    let mut terminal = None;
    for event in events
        .iter()
        .filter(|e| e.loop_run_id.as_deref() == Some(loop_id))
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
        if staged.is_none() && !end && !model {
            continue;
        }
        if terminal.is_some()
            || owner != Some(identity)
            || event.task_run_id.as_deref() != Some(task_run_id)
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
                if receipt.is_some() || active_call.is_some() || !seen_calls.insert(id) {
                    return Err(InvalidRecord);
                }
                active_call = Some(id);
            } else if active_call.take() != Some(id) {
                return Err(InvalidRecord);
            }
        }
        if let Some(value) = staged {
            if receipt.is_some()
                || event.event_type != "model_call_completed"
                || event.payload["decision"] != "complete_loop"
            {
                return Err(InvalidRecord);
            }
            receipt = Some(value);
        }
        if end {
            terminal = Some(event.event_type.as_str());
        }
    }
    let content_match = receipt.map(|r| {
        r["decision_sha256"] == file.decision_sha256 && r["byte_count"] == file.byte_count
    });
    let scope_match = authorization.map(|scope| {
        receipt.is_some_and(|r| r["authorization_ref"] == authorization_reference(scope))
    });
    let completed = terminal == Some("loop_completed");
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

/// Correlate the original scope without logging the reusable CLI argument.
pub fn authorization_reference(authorization: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    hash.update(b"steerbox:proposal-scope:v1\0");
    hash.update(authorization.as_bytes());
    format!("sha256:{:x}", hash.finalize())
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
        pub fn prepare(
            directory: &Path,
            workspace: &Path,
            data_root: &Path,
        ) -> Result<Self, RecoveryInputError> {
            let destination = Self {
                authorization_ref: None,
                output: Directory::pin(directory)?,
                excluded: [Directory::pin(workspace)?, Directory::pin(data_root)?],
                staged: Default::default(),
            };
            destination.revalidate()?;
            Ok(destination)
        }

        fn check_directories(&self) -> Result<(), RecoveryInputError> {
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
