//! Complete bounded reads for local verification, not display/prompt content.

use crate::audit_store::AuditParent;
use sha2::{Digest, Sha256};
use std::{
    io::{self, Read},
    path::Path,
};

pub(crate) const MAX_WORKSPACE_VERIFICATION_BYTES: usize = 2 * 1024 * 1024;

#[cfg(unix)]
pub(crate) fn workspace_root_hash(canonical: &Path, device: u64, inode: u64) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut hash = Sha256::new();
    hash.update(b"steerbox:workspace:v1\0");
    hash.update(device.to_be_bytes());
    hash.update(inode.to_be_bytes());
    hash.update(canonical.as_os_str().as_bytes());
    format!("sha256:{:x}", hash.finalize())
}

pub(crate) fn workspace_content_hash(relative_path: &str, contents: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(relative_path.as_bytes());
    hasher.update([0]);
    hasher.update(contents);
    format!("sha256:{:x}", hasher.finalize())
}

/// The caller owns path policy. Pin the parent and validate the actual regular
/// file FD; allow source hardlinks, but never follow a symlink during open.
/// This does not freeze bytes against concurrent writers or reserve run identity.
pub(crate) fn read_regular_bounded(path: &Path) -> io::Result<Vec<u8>> {
    let parent =
        AuditParent::open(path, false)?.ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
    let file = parent.open_read_for_replacement()?;
    let mut bytes = Vec::new();
    file.take((MAX_WORKSPACE_VERIFICATION_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_WORKSPACE_VERIFICATION_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(bytes)
}

/// Read an existing source with stricter FD checks. The caller owns path scope
/// and must validate the returned bytes against any authorized content digest.
pub(crate) fn read_single_link_regular_bounded(
    path: &Path,
    max_bytes: usize,
) -> io::Result<Vec<u8>> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        let not_found = || io::Error::from(io::ErrorKind::NotFound);
        let parent = AuditParent::open(path, false)?.ok_or_else(not_found)?;
        let file = parent.open_read_candidate()?.ok_or_else(not_found)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.nlink() != 1 {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        // SAFETY: geteuid has no arguments and cannot fail.
        if metadata.uid() != unsafe { libc::geteuid() } || metadata.mode() & 0o7022 != 0 {
            return Err(io::ErrorKind::PermissionDenied.into());
        }

        let limit = max_bytes as u64;
        if metadata.len() > limit {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut bytes = Vec::new();
        file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
        if bytes.len() > max_bytes {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(bytes)
    }
    #[cfg(not(unix))]
    {
        let _ = (path, max_bytes);
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{symlink, PermissionsExt},
    };

    #[test]
    fn single_link_read_enforces_exact_byte_limit() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("source.md");
        let original = b"line\r\n";
        fs::write(&path, original).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            read_single_link_regular_bounded(&path, original.len()).unwrap(),
            original
        );
        assert_eq!(
            read_single_link_regular_bounded(&path, original.len() - 1)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        fs::write(&path, b"").unwrap();
        assert!(read_single_link_regular_bounded(&path, 0)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn single_link_read_rejects_parent_and_leaf_symlinks() {
        let root = tempfile::tempdir().unwrap();
        let parent = root.path().join("parent");
        fs::create_dir(&parent).unwrap();
        let source = parent.join("source.md");
        fs::write(&source, b"original").unwrap();
        let parent_link = root.path().join("parent-link");
        let leaf_link = root.path().join("leaf-link.md");
        symlink(&parent, &parent_link).unwrap();
        symlink(&source, &leaf_link).unwrap();
        assert!(read_single_link_regular_bounded(&parent_link.join("source.md"), 64).is_err());
        assert!(read_single_link_regular_bounded(&leaf_link, 64).is_err());
    }

    #[test]
    fn single_link_read_rejects_hardlinks_and_directories() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source.md");
        fs::write(&source, b"original").unwrap();
        let alias = root.path().join("alias.md");
        fs::hard_link(&source, &alias).unwrap();
        for path in [&source, &alias, root.path()] {
            assert_eq!(
                read_single_link_regular_bounded(path, 64)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidInput
            );
        }
    }

    #[test]
    fn single_link_read_rejects_shared_write_and_special_modes() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source.md");
        fs::write(&source, b"original").unwrap();
        for mode in [0o664, 0o646, 0o4644, 0o2644, 0o1644] {
            fs::set_permissions(&source, fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(
                read_single_link_regular_bounded(&source, 64)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::PermissionDenied,
                "mode {mode:o}"
            );
        }
    }

    #[test]
    fn single_link_read_does_not_create_missing_paths() {
        let root = tempfile::tempdir().unwrap();
        let parent = root.path().join("missing");
        for path in [root.path().join("missing.md"), parent.join("missing.md")] {
            assert_eq!(
                read_single_link_regular_bounded(&path, 64)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::NotFound
            );
            assert!(!path.exists());
        }
        assert!(!parent.exists());
    }
}
