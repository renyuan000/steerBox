use super::RecoveryInputError;
use std::path::Path;

/// Evidence about the bytes present, not a publication receipt or authorization.
#[derive(Debug, PartialEq, Eq)]
pub struct ProposalInspection {
    pub state: &'static str,
    pub decision_sha256: String,
    pub byte_count: u64,
}

#[cfg(unix)]
mod unix {
    use super::{Path, RecoveryInputError};
    use crate::audit_store::AuditParent;
    use crate::recovery_input::{io, validate_path, RECORD_CAP};
    use crate::recovery_inspector::metadata_changed;
    use std::fs::{File, Metadata};
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;
    use RecoveryInputError::{LimitReached, UnsafeOrUnavailable};

    pub(super) const FINAL: &str = "proposal.json";
    pub(super) const PENDING: &str = ".proposal.pending";

    pub(super) struct Snapshot {
        pub state: &'static str,
        directory: Metadata,
        metadata: Metadata,
        file: File,
    }

    impl Snapshot {
        pub fn open(directory: &Path) -> Result<Self, RecoveryInputError> {
            validate_path(directory)?;
            let parent = AuditParent::open(&directory.join(FINAL), false)
                .map_err(|_| UnsafeOrUnavailable)?
                .ok_or(UnsafeOrUnavailable)?;
            let dir = parent
                .directory_metadata()
                .map_err(|_| UnsafeOrUnavailable)?;
            let owner = unsafe { libc::geteuid() };
            if !dir.is_dir() || dir.uid() != owner || dir.mode() & 0o7777 != 0o700 {
                return Err(UnsafeOrUnavailable);
            }
            let pending = parent
                .sibling(PENDING.as_ref())
                .and_then(|p| p.open_read_candidate())
                .map_err(|_| UnsafeOrUnavailable)?;
            let published = parent
                .open_read_candidate()
                .map_err(|_| UnsafeOrUnavailable)?;
            let (state, file, other) = match (pending, published) {
                (Some(file), None) => ("pending_only", file, None),
                (None, Some(file)) => ("final_only", file, None),
                (Some(file), Some(other)) => ("dual_name", file, Some(other)),
                (None, None) => return Err(UnsafeOrUnavailable),
            };
            let metadata = file.metadata().map_err(|_| UnsafeOrUnavailable)?;
            let links = if other.is_some() { 2 } else { 1 };
            if !metadata.is_file()
                || metadata.uid() != owner
                || metadata.mode() & 0o7777 != 0o600
                || metadata.nlink() != links
            {
                return Err(UnsafeOrUnavailable);
            }
            if let Some(other) = other {
                let second = other.metadata().map_err(|_| UnsafeOrUnavailable)?;
                // Includes device, inode and link count, not just length and timestamps.
                if metadata_changed(&metadata, &second) {
                    return Err(UnsafeOrUnavailable);
                }
            }
            if metadata.len() >= RECORD_CAP as u64 {
                return Err(LimitReached);
            }
            Ok(Self {
                state,
                directory: dir,
                metadata,
                file,
            })
        }

        pub fn read(&mut self) -> Result<Vec<u8>, RecoveryInputError> {
            if self.metadata.nlink() == 1 {
                return io::read_pinned(&mut self.file, RECORD_CAP);
            }
            // Only the two verified names may bypass the single-link reader.
            let mut bytes = Vec::new();
            (&mut self.file)
                .take(RECORD_CAP as u64)
                .read_to_end(&mut bytes)
                .map_err(|_| UnsafeOrUnavailable)?;
            if bytes.len() >= RECORD_CAP {
                return Err(LimitReached);
            }
            Ok(bytes)
        }

        pub fn recheck(&self, directory: &Path, length: usize) -> Result<(), RecoveryInputError> {
            let current = Self::open(directory)?;
            let held = self.file.metadata().map_err(|_| UnsafeOrUnavailable)?;
            if length as u64 != self.metadata.len()
                || self.state != current.state
                || metadata_changed(&self.directory, &current.directory)
                || metadata_changed(&self.metadata, &held)
                || metadata_changed(&self.metadata, &current.metadata)
            {
                return Err(UnsafeOrUnavailable);
            }
            Ok(())
        }

        #[cfg(target_os = "linux")]
        pub(super) fn unchanged(&mut self, directory: &Path, bytes: &[u8]) -> Option<()> {
            use std::io::Seek;

            // Compare bytes on the same descriptor even on coarse timestamp filesystems.
            self.file.rewind().ok()?;
            if self.read().ok()? != bytes {
                return None;
            }
            self.recheck(directory, bytes.len()).ok()
        }
    }
}

/// Review the exact final decision. A successful review grants no publication authority.
#[cfg(target_os = "linux")]
pub(crate) fn review_final_proposal<T>(
    directory: &Path,
    workspace: &Path,
    data_root: &Path,
    expected_sha256: &str,
    review: impl FnOnce(&[u8]) -> Option<T>,
) -> Option<T> {
    use super::ProposalDestination;
    use crate::recovery_input::decode_strict;
    use sha2::{Digest, Sha256};

    let roots = ProposalDestination::pin_for_review(directory, workspace, data_root).ok()?;
    let mut snapshot = unix::Snapshot::open(directory).ok()?;
    if snapshot.state != "final_only" {
        return None;
    }
    let bytes = snapshot.read().ok()?;
    if format!("sha256:{:x}", Sha256::digest(&bytes)) != expected_sha256
        || !decode_strict::<serde_json::Value>(&bytes).ok()?.is_object()
    {
        return None;
    }
    snapshot.recheck(directory, bytes.len()).ok()?;
    roots.check_directories().ok()?;
    let result = review(&bytes);
    snapshot.unchanged(directory, &bytes)?;
    roots.check_directories().ok()?;
    result
}

/// Inspect the original decision without creating, publishing or removing either name.
#[cfg(unix)]
pub fn inspect_proposal(directory: &Path) -> Result<ProposalInspection, RecoveryInputError> {
    use crate::recovery_input::decode_strict;
    use sha2::{Digest, Sha256};

    let mut snapshot = unix::Snapshot::open(directory)?;
    let bytes = snapshot.read()?;
    if !decode_strict::<serde_json::Value>(&bytes)?.is_object() {
        return Err(RecoveryInputError::InvalidRecord);
    }
    let decision_sha256 = format!("sha256:{:x}", Sha256::digest(&bytes));
    snapshot.recheck(directory, bytes.len())?;
    Ok(ProposalInspection {
        state: snapshot.state,
        decision_sha256,
        byte_count: bytes.len() as u64,
    })
}

#[cfg(not(unix))]
pub fn inspect_proposal(_: &Path) -> Result<ProposalInspection, RecoveryInputError> {
    Err(RecoveryInputError::UnsafeOrUnavailable)
}

#[cfg(all(test, unix))]
mod tests {
    use super::unix::{Snapshot, FINAL, PENDING};
    use super::*;
    use crate::recovery_input::{io, RECORD_CAP};
    use std::fs::{self, Permissions};
    use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
    use std::path::PathBuf;
    use tempfile::TempDir;

    const RAW: &[u8] = b" { \"x\": 1 }\n";

    fn setup() -> (TempDir, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().canonicalize().unwrap().join("private");
        fs::create_dir(&directory).unwrap();
        fs::set_permissions(&directory, Permissions::from_mode(0o700)).unwrap();
        (temp, directory)
    }

    fn write(path: &Path, bytes: &[u8]) {
        fs::write(path, bytes).unwrap();
        fs::set_permissions(path, Permissions::from_mode(0o600)).unwrap();
    }

    #[cfg(target_os = "linux")]
    mod final_review {
        use super::*;
        use crate::recovery_input::proposal::review_final_proposal;
        use sha2::{Digest, Sha256};

        fn roots() -> (TempDir, PathBuf, PathBuf, PathBuf) {
            let (temp, dir) = setup();
            let work = dir.with_extension("work");
            let data = dir.with_extension("data");
            fs::create_dir(&work).unwrap();
            fs::create_dir(&data).unwrap();
            (temp, dir, work, data)
        }

        fn hash(raw: &[u8]) -> String {
            format!("sha256:{:x}", Sha256::digest(raw))
        }

        fn reject(dir: &Path, work: &Path, data: &Path, raw: &[u8]) {
            let result = review_final_proposal(dir, work, data, &hash(raw), |_| -> Option<()> {
                panic!("unexpected proposal review")
            });
            assert!(result.is_none());
        }

        #[test]
        fn only_reviews_the_final_original_bytes_without_writing() {
            let (_temp, dir, work, data) = roots();
            let pending = dir.join(PENDING);
            let target = dir.join(FINAL);
            reject(&dir, &work, &data, RAW);
            write(&pending, RAW);
            reject(&dir, &work, &data, RAW);
            fs::hard_link(&pending, &target).unwrap();
            reject(&dir, &work, &data, RAW);
            fs::remove_file(&pending).unwrap();
            let before = Snapshot::open(&dir).unwrap();
            reject(&dir, &work, &data, br#"{"x":1}"#);
            let digest = hash(RAW);
            let reviewed = review_final_proposal(&dir, &work, &data, &digest, |bytes| {
                assert_eq!(bytes, RAW);
                Some(bytes.len())
            });
            assert_eq!(reviewed, Some(RAW.len()));
            assert_eq!(
                review_final_proposal(&dir, &work, &data, &digest, |_| None::<()>),
                None
            );
            before.recheck(&dir, RAW.len()).unwrap();
            assert_eq!(fs::read(&target).unwrap(), RAW);
            assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
            assert_eq!(fs::read_dir(work).unwrap().count(), 0);
            assert_eq!(fs::read_dir(data).unwrap().count(), 0);
        }

        #[test]
        fn rejects_invalid_objects_and_nonprivate_or_overlapping_paths_before_review() {
            let (_temp, dir, work, data) = roots();
            let target = dir.join(FINAL);
            for invalid in ["[]", "null", "{} {}", r#"{"a":{"k":1,"k":2}}"#] {
                write(&target, invalid.as_bytes());
                reject(&dir, &work, &data, invalid.as_bytes());
            }
            write(&target, RAW);
            let alias = dir.with_extension("alias");
            symlink(&dir, &alias).unwrap();
            reject(&alias, &work, &data, RAW);
            reject(&dir, &dir, &data, RAW);
            reject(&dir, &work, &dir, RAW);
            reject(&dir, &work, &work, RAW);
            let child = dir.join("child");
            fs::create_dir(&child).unwrap();
            reject(&dir, &child, &data, RAW);
            reject(&dir, &work, &child, RAW);
            let nested = work.join("inside");
            fs::create_dir(&nested).unwrap();
            fs::set_permissions(&nested, Permissions::from_mode(0o700)).unwrap();
            write(&nested.join(FINAL), RAW);
            reject(&nested, &work, &data, RAW);
            reject(&nested, &data, &work, RAW);
            reject(&dir, &work, &nested, RAW);
            reject(&dir, &nested, &work, RAW);
            fs::set_permissions(&target, Permissions::from_mode(0o640)).unwrap();
            reject(&dir, &work, &data, RAW);
            fs::set_permissions(&target, Permissions::from_mode(0o600)).unwrap();
            fs::set_permissions(&dir, Permissions::from_mode(0o750)).unwrap();
            reject(&dir, &work, &data, RAW);
        }

        #[test]
        fn discards_review_after_content_name_or_directory_drift() {
            for change in ["rewrite", "replace", "pending", "output", "work", "data"] {
                let (_temp, dir, work, data) = roots();
                let target = dir.join(FINAL);
                write(&target, RAW);
                let mut called = false;
                let result = review_final_proposal(&dir, &work, &data, &hash(RAW), |_| {
                    called = true;
                    match change {
                        "rewrite" => write(&target, b" { \"x\": 2 }\n"),
                        "replace" => {
                            let other = dir.with_extension("other");
                            write(&other, RAW);
                            fs::rename(other, &target).unwrap();
                        }
                        "pending" => fs::hard_link(&target, dir.join(PENDING)).unwrap(),
                        _ => {
                            let path = match change {
                                "work" => &work,
                                "data" => &data,
                                _ => &dir,
                            };
                            fs::rename(path, dir.with_extension("old")).unwrap();
                            fs::create_dir(path).unwrap();
                            fs::set_permissions(path, Permissions::from_mode(0o700)).unwrap();
                            if change == "output" {
                                write(&target, RAW);
                            }
                        }
                    }
                    Some(())
                });
                assert!(called && result.is_none(), "{change}");
            }
        }
    }

    #[test]
    fn reports_original_bytes_without_publishing_or_cleaning_up() {
        let (_temp, dir) = setup();
        let pending = dir.join(PENDING);
        let target = dir.join(FINAL);
        write(&pending, RAW);
        let inode = pending.metadata().unwrap().ino();
        let check = |state: &'static str, names: &[&Path]| {
            assert_eq!(
                inspect_proposal(&dir).unwrap(),
                ProposalInspection {
                    state,
                    decision_sha256:
                        "sha256:1db68c29704d3af44e839dc1c315c04d58f353617905e1de4112bac705af2993"
                            .into(),
                    byte_count: RAW.len() as u64,
                }
            );
            assert_eq!(fs::read_dir(&dir).unwrap().count(), names.len());
            for path in names {
                assert_eq!(path.metadata().unwrap().ino(), inode);
                assert_eq!(fs::read(path).unwrap(), RAW);
            }
        };
        check("pending_only", &[&pending]);
        fs::hard_link(&pending, &target).unwrap();
        check("dual_name", &[&pending, &target]);
        assert!(io::read_private(&target, RECORD_CAP).is_err());
        fs::remove_file(&pending).unwrap();
        check("final_only", &[&target]);
    }

    #[test]
    fn rejects_missing_relative_traversal_and_symlinked_directories() {
        let (temp, dir) = setup();
        let missing = dir.join("absent");
        assert!(inspect_proposal(&missing).is_err());
        assert!(!missing.exists());
        assert!(inspect_proposal(&dir).is_err());
        write(&dir.join(FINAL), RAW);
        assert!(inspect_proposal(Path::new("relative")).is_err());
        assert!(inspect_proposal(&dir.join("../private")).is_err());
        let alias = temp.path().join("alias");
        symlink(&dir, &alias).unwrap();
        assert!(inspect_proposal(&alias).is_err());
    }

    #[test]
    fn rejects_wrong_modes_and_unsafe_siblings_of_a_valid_entry() {
        let (_temp, dir) = setup();
        let pending = dir.join(PENDING);
        let target = dir.join(FINAL);
        write(&pending, RAW);
        for mode in [0o400, 0o640, 0o700, 0o4600] {
            fs::set_permissions(&pending, Permissions::from_mode(mode)).unwrap();
            assert!(inspect_proposal(&dir).is_err());
        }
        fs::set_permissions(&pending, Permissions::from_mode(0o600)).unwrap();
        for mode in [0o500, 0o750, 0o1700] {
            fs::set_permissions(&dir, Permissions::from_mode(mode)).unwrap();
            assert!(inspect_proposal(&dir).is_err());
        }
        fs::set_permissions(&dir, Permissions::from_mode(0o700)).unwrap();
        for link in [pending, dir.join("absent")] {
            symlink(link, &target).unwrap();
            assert!(inspect_proposal(&dir).is_err());
            fs::remove_file(&target).unwrap();
        }
        fs::create_dir(&target).unwrap();
        assert!(inspect_proposal(&dir).is_err());
    }

    #[test]
    fn rejects_unknown_links_and_distinct_files_even_with_identical_bytes() {
        let (_temp, dir) = setup();
        let pending = dir.join(PENDING);
        let target = dir.join(FINAL);
        let extra = dir.join("extra");
        write(&pending, RAW);
        fs::hard_link(&pending, &extra).unwrap();
        assert!(inspect_proposal(&dir).is_err());
        fs::hard_link(&pending, &target).unwrap();
        assert!(inspect_proposal(&dir).is_err());
        fs::remove_file(&target).unwrap();
        write(&target, RAW);
        fs::hard_link(&target, dir.join("other")).unwrap();
        // Both candidates now have exactly two links, but distinct inodes.
        assert!(inspect_proposal(&dir).is_err());
    }

    #[test]
    fn rejects_partial_duplicate_non_object_and_oversize_records() {
        let (_temp, dir) = setup();
        let pending = dir.join(PENDING);
        for invalid in ["", "{", "[]", "null", "{} {}", r#"{"a":{"k":1,"k":2}}"#] {
            write(&pending, invalid.as_bytes());
            assert_eq!(
                inspect_proposal(&dir),
                Err(RecoveryInputError::InvalidRecord)
            );
        }
        let mut bytes = b"{}".to_vec();
        bytes.resize(RECORD_CAP - 1, b' ');
        write(&pending, &bytes);
        assert!(inspect_proposal(&dir).is_ok());
        bytes.push(b' ');
        write(&pending, &bytes);
        assert_eq!(
            inspect_proposal(&dir),
            Err(RecoveryInputError::LimitReached)
        );
        fs::hard_link(&pending, dir.join(FINAL)).unwrap();
        assert_eq!(
            inspect_proposal(&dir),
            Err(RecoveryInputError::LimitReached)
        );
    }

    #[test]
    fn recheck_rejects_name_transition_and_replaced_directory() {
        let (_temp, dir) = setup();
        write(&dir.join(PENDING), RAW);
        let snapshot = Snapshot::open(&dir).unwrap();
        fs::hard_link(dir.join(PENDING), dir.join(FINAL)).unwrap();
        assert!(snapshot.recheck(&dir, RAW.len()).is_err());
        let dual = Snapshot::open(&dir).unwrap();
        fs::rename(&dir, dir.with_extension("moved")).unwrap();
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, Permissions::from_mode(0o700)).unwrap();
        write(&dir.join(PENDING), RAW);
        fs::hard_link(dir.join(PENDING), dir.join(FINAL)).unwrap();
        assert!(dual.recheck(&dir, RAW.len()).is_err());
    }
}
