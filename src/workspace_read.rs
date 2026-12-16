//! Complete bounded reads for local verification, not display/prompt content.

use crate::audit_store::AuditParent;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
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
        let not_found = || io::Error::from(io::ErrorKind::NotFound);
        let parent = AuditParent::open(path, false)?.ok_or_else(not_found)?;
        let file = parent.open_read_candidate()?.ok_or_else(not_found)?;
        let metadata = file.metadata()?;
        read_single_link_fd(&file, &metadata, max_bytes)
    }
    #[cfg(not(unix))]
    {
        let _ = (path, max_bytes);
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(unix)]
fn read_single_link_fd(
    file: &std::fs::File,
    metadata: &std::fs::Metadata,
    max_bytes: usize,
) -> io::Result<Vec<u8>> {
    use std::os::unix::fs::MetadataExt;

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

/// The caller validates the scope and original manifest. Only the target
/// changes version; every other member must still match its original digest.
pub(crate) fn verify_published_files(
    workspace: &Path,
    target: &str,
    after: &str,
    versions: Option<&BTreeMap<String, String>>,
    expected_root: &str,
) -> bool {
    read_verified_published_files(workspace, target, after, versions, expected_root).is_some()
}

/// Same scope and manifest contract as verify_published_files. Use the returned
/// text directly: reopening a path would be a separate observation.
pub(crate) fn read_verified_published_files(
    workspace: &Path,
    target: &str,
    after: &str,
    versions: Option<&BTreeMap<String, String>>,
    expected_root: &str,
) -> Option<BTreeMap<String, String>> {
    #[cfg(unix)]
    {
        verify_published_with(workspace, target, after, versions, expected_root, || {})
    }
    #[cfg(not(unix))]
    {
        let _ = (workspace, target, after, versions, expected_root);
        None
    }
}

#[cfg(unix)]
fn open_source(root: &AuditParent, relative: &str) -> Option<std::fs::File> {
    // Only the fixed verification recipe supplies this root-level test driver.
    // Publication targets and user-supplied manifests remain restricted to src/.
    if relative == "checks.rs" {
        return root
            .sibling("checks.rs".as_ref())
            .ok()?
            .open_read_candidate()
            .ok()?;
    }
    let mut leaf = root.sibling("src".as_ref()).ok()?;
    for part in relative.strip_prefix("src/")?.split('/') {
        if matches!(part, "" | "." | "..") {
            return None;
        }
        leaf = leaf.enter_directory(part.as_ref(), false).ok()??;
    }
    leaf.open_read_candidate().ok()?
}

#[cfg(unix)]
fn verify_published_with(
    workspace: &Path,
    target: &str,
    after: &str,
    versions: Option<&BTreeMap<String, String>>,
    expected_root: &str,
    after_reads: impl FnOnce(),
) -> Option<BTreeMap<String, String>> {
    use crate::recovery_inspector::metadata_changed;
    use crate::tool_executor::read_authorized_source_with;
    use std::os::unix::fs::MetadataExt;

    // The parent of "src" is the workspace FD. Descend from it for every read.
    let open_root = || {
        AuditParent::open(&workspace.join("src"), false)
            .ok()
            .flatten()
    };
    let root = open_root()?;
    let initial = root.directory_metadata().ok()?;
    if workspace_root_hash(workspace, initial.dev(), initial.ino()) != expected_root {
        return None;
    }
    let others = versions
        .into_iter()
        .flatten()
        .filter_map(|(path, digest)| (path != target).then_some((path.as_str(), digest.as_str())));
    let mut held = Vec::new();
    let mut sources = BTreeMap::new();
    for (path, digest) in others.chain(std::iter::once((target, after))) {
        let file = open_source(&root, path)?;
        let before = file.metadata().ok()?;
        let source =
            read_authorized_source_with(digest, |limit| read_single_link_fd(&file, &before, limit))
                .ok()?;
        if metadata_changed(&before, &file.metadata().ok()?) {
            return None;
        }
        sources.insert(path.to_owned(), source);
        held.push((path, file, before));
    }

    after_reads();
    // Rewalk from the current root, including intermediate directories. A
    // replaced subtree need not change the original file's own metadata.
    let current = open_root()?;
    if metadata_changed(&initial, &current.directory_metadata().ok()?) {
        return None;
    }
    for (path, file, before) in &held {
        let reopened = open_source(&current, path)?;
        if metadata_changed(before, &reopened.metadata().ok()?)
            || metadata_changed(before, &file.metadata().ok()?)
        {
            return None;
        }
    }
    if metadata_changed(&initial, &root.directory_metadata().ok()?)
        || metadata_changed(&initial, &open_root()?.directory_metadata().ok()?)
    {
        return None;
    }
    Some(sources)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{symlink, MetadataExt, PermissionsExt},
    };

    fn root_hash(workspace: &Path) -> String {
        let meta = workspace.metadata().unwrap();
        workspace_root_hash(workspace, meta.dev(), meta.ino())
    }

    fn digest(bytes: &[u8]) -> String {
        format!("sha256:{:x}", Sha256::digest(bytes))
    }

    #[test]
    fn published_files_bind_the_original_root_even_at_the_same_path() {
        let base = tempfile::tempdir().unwrap();
        let workspace = base.path().join("work");
        let seed = || {
            fs::create_dir_all(workspace.join("src")).unwrap();
            fs::write(workspace.join("src/lib.rs"), b"after").unwrap();
        };
        seed();
        let expected = root_hash(&workspace);
        let verify =
            || verify_published_files(&workspace, "src/lib.rs", &digest(b"after"), None, &expected);
        assert!(verify());
        fs::rename(&workspace, base.path().join("original")).unwrap();
        seed();
        assert!(!verify());
    }

    #[test]
    fn published_files_recheck_every_read_against_the_current_path() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let target = "src/main.rs";
        let other = "src/nested/lib.rs";
        let versions = std::collections::BTreeMap::from([
            (target.to_owned(), digest(b"before")),
            (other.to_owned(), digest(b"unchanged")),
        ]);
        fs::create_dir_all(root.join("src/nested")).unwrap();
        fs::write(root.join(target), b"after").unwrap();
        fs::write(root.join(other), b"unchanged").unwrap();
        let expected = root_hash(root);
        let after = digest(b"after");
        let check = |change: &dyn Fn()| {
            verify_published_with(root, target, &after, Some(&versions), &expected, change)
                .is_some()
        };
        assert!(check(&|| {}));
        // Neither the workspace root nor the original leaf inode changes.
        assert!(!check(&|| {
            fs::rename(root.join("src/nested"), root.join("src/old")).unwrap();
            fs::create_dir(root.join("src/nested")).unwrap();
            fs::write(root.join(other), b"unchanged").unwrap();
        }));
        assert!(check(&|| {}));
        assert!(!check(&|| fs::write(root.join(target), b"changed").unwrap()));
    }

    #[test]
    fn published_text_preserves_line_endings_and_discards_stale_reads() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let target = "src/totals.rs";
        let original = BTreeMap::from([
            (target.to_owned(), "// fixed\n".to_owned()),
            ("src/lib.rs".to_owned(), "mod totals;\r\n".to_owned()),
            ("checks.rs".to_owned(), "// checks\n\n".to_owned()),
        ]);
        fs::create_dir(root.join("src")).unwrap();
        let mut versions = BTreeMap::new();
        for (path, text) in &original {
            fs::write(root.join(path), text).unwrap();
            if path != target {
                versions.insert(path.clone(), digest(text.as_bytes()));
            }
        }
        let expected = root_hash(root);
        let after = digest(original[target].as_bytes());
        assert_eq!(
            read_verified_published_files(root, target, &after, Some(&versions), &expected),
            Some(original)
        );
        let checks = root.join("checks.rs");
        let snapshot =
            verify_published_with(root, target, &after, Some(&versions), &expected, || {
                fs::write(&checks, "// changed after reads\n").unwrap();
            });
        assert_eq!(
            fs::read_to_string(checks).unwrap(),
            "// changed after reads\n"
        );
        assert!(snapshot.is_none());
    }

    #[test]
    fn published_files_reject_invalid_bytes_even_with_matching_digest() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("src")).unwrap();
        let expected = root_hash(root);
        for bytes in [b"a\0b".as_slice(), b"\xff"] {
            fs::write(root.join("src/lib.rs"), bytes).unwrap();
            assert!(!verify_published_files(
                root,
                "src/lib.rs",
                &digest(bytes),
                None,
                &expected
            ));
        }
    }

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
