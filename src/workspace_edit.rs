use crate::audit_store::AuditParent;
use crate::domain::GoalContract;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum WorkspaceEditError {
    #[error("file write requires explicit human approval")]
    ApprovalRequired,
    #[error("path is outside goal scope: {0}")]
    OutOfScope(String),
    #[error("only Markdown files may be edited: {0}")]
    NotMarkdown(String),
    #[error("workspace file is invalid: {0}")]
    InvalidPath(String),
    #[error("workspace edit I/O failed: {message}")]
    Io { message: String },
    #[error("expected file content did not match")]
    ExpectedContentMismatch,
    #[error("Markdown changed before verification")]
    VerificationContentMismatch,
    #[error("workspace path crosses a symbolic link: {0}")]
    SymbolicLink(String),
    #[error("workspace path resolves outside workspace: {0}")]
    OutsideWorkspaceResolved(String),
    #[error("workspace path is not a regular file: {0}")]
    NotRegularFile(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditResult {
    pub relative_path: String,
    pub changed: bool,
    pub bytes_before: usize,
    pub bytes_after: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkVerification {
    pub passed: bool,
    pub checked_links: Vec<String>,
    pub missing_links: Vec<String>,
}

trait WorkspaceEditIo {
    fn read(&mut self, file: &mut fs::File, limit: u64) -> io::Result<String> {
        let mut contents = String::new();
        file.take(limit).read_to_string(&mut contents)?;
        Ok(contents)
    }

    fn write(&mut self, file: &mut fs::File, bytes: &[u8]) -> io::Result<()> {
        file.write_all(bytes)
    }

    fn set_permissions(&mut self, file: &fs::File, permissions: fs::Permissions) -> io::Result<()> {
        file.set_permissions(permissions)
    }

    fn sync_file(&mut self, file: &fs::File) -> io::Result<()> {
        file.sync_all()
    }

    fn publish(&mut self, parent: &AuditParent, temp_name: &OsStr) -> io::Result<()> {
        parent.rename_from(temp_name)
    }

    fn sync_directory(&mut self, parent: &AuditParent) -> io::Result<()> {
        parent.sync_directory()
    }
}

struct RealWorkspaceEditIo;

impl WorkspaceEditIo for RealWorkspaceEditIo {}

pub fn edit_markdown(
    workspace: &Path,
    goal: &GoalContract,
    relative_path: &str,
    expected: &str,
    replacement: &str,
    approved: bool,
) -> Result<EditResult, WorkspaceEditError> {
    edit_markdown_with_io(
        workspace,
        goal,
        relative_path,
        expected,
        replacement,
        approved,
        &mut RealWorkspaceEditIo,
    )
}

fn edit_markdown_with_io(
    workspace: &Path,
    goal: &GoalContract,
    relative_path: &str,
    expected: &str,
    replacement: &str,
    approved: bool,
    io: &mut impl WorkspaceEditIo,
) -> Result<EditResult, WorkspaceEditError> {
    if !approved {
        return Err(WorkspaceEditError::ApprovalRequired);
    }
    let relative = safe_relative_path(relative_path)
        .ok_or_else(|| WorkspaceEditError::InvalidPath(relative_path.into()))?;
    if !goal.is_within_scope(&relative) {
        return Err(WorkspaceEditError::OutOfScope(relative));
    }
    if !relative.ends_with(".md") && !relative.ends_with(".markdown") {
        return Err(WorkspaceEditError::NotMarkdown(relative));
    }
    checked_existing_file(workspace, &relative)?;
    // Preserve workspace-root aliases, then keep every edit operation on the
    // same parent FD. Preflight and expected comparison are not a writer CAS.
    let target = fs::canonicalize(workspace)
        .map_err(io_error)?
        .join(&relative);
    let parent = AuditParent::open(&target, false)
        .map_err(io_error)?
        .ok_or_else(|| io_error(io::ErrorKind::NotFound.into()))?;
    let mut source = parent.open_read_for_replacement().map_err(io_error)?;
    let before = io
        .read(&mut source, expected.len() as u64 + 1)
        .map_err(io_error)?;
    if before != expected {
        return Err(WorkspaceEditError::ExpectedContentMismatch);
    }
    if before == replacement {
        return Ok(EditResult {
            relative_path: relative,
            changed: false,
            bytes_before: before.len(),
            bytes_after: before.len(),
        });
    }
    let permissions = source.metadata().map_err(io_error)?.permissions();
    publish_replacement(
        &target,
        &parent,
        permissions,
        replacement,
        io,
        |_, _| Ok(()),
    )?;
    Ok(EditResult {
        relative_path: relative,
        changed: true,
        bytes_before: before.len(),
        bytes_after: replacement.len(),
    })
}

/// Only for the controller after approval and checkpointing of this exact edit.
pub(crate) fn publish_source(
    workspace: &Path,
    goal: &GoalContract,
    relative_path: &str,
    expected: &str,
    replacement: &str,
    still_authorized: impl FnOnce() -> bool,
) -> Result<EditResult, WorkspaceEditError> {
    publish_source_with_io(
        workspace,
        goal,
        relative_path,
        expected,
        replacement,
        &mut RealWorkspaceEditIo,
        still_authorized,
    )
}

fn publish_source_with_io(
    workspace: &Path,
    goal: &GoalContract,
    relative_path: &str,
    expected: &str,
    replacement: &str,
    io: &mut impl WorkspaceEditIo,
    still_authorized: impl FnOnce() -> bool,
) -> Result<EditResult, WorkspaceEditError> {
    if !crate::tool_executor::source_patch::valid_target(workspace, relative_path) {
        return Err(WorkspaceEditError::InvalidPath("source".into()));
    }
    if !goal.is_within_scope(relative_path) {
        return Err(WorkspaceEditError::OutOfScope("source".into()));
    }
    let target = workspace.join(relative_path);
    let open_parent = || {
        AuditParent::open(&target, false)
            .map_err(io_error)?
            .ok_or(WorkspaceEditError::ExpectedContentMismatch)
    };
    let parent = open_parent()?;
    // Keep the original inode alive until publication, even if unlinked.
    let (_original, metadata) = check_source(&parent, expected, None)?;
    if expected != replacement {
        publish_replacement(
            &target,
            &parent,
            metadata.permissions(),
            replacement,
            io,
            |entry, staged| {
                let staged_metadata = staged.metadata().map_err(io_error)?;
                check_source(entry, replacement, Some(&staged_metadata))?;
                // Check both the visible path and the pinned entry. This narrows
                // the race with other writers; rename itself is not a CAS.
                check_source(&open_parent()?, expected, Some(&metadata))?;
                check_source(&parent, expected, Some(&metadata))?;
                if !still_authorized() {
                    return Err(WorkspaceEditError::ApprovalRequired);
                }
                Ok(())
            },
        )?;
    }
    Ok(EditResult {
        relative_path: relative_path.into(),
        changed: expected != replacement,
        bytes_before: expected.len(),
        bytes_after: replacement.len(),
    })
}

#[cfg(unix)]
fn check_source(
    entry: &AuditParent,
    expected: &str,
    original: Option<&fs::Metadata>,
) -> Result<(fs::File, fs::Metadata), WorkspaceEditError> {
    use std::os::unix::fs::MetadataExt;

    let file = entry
        .open_read()
        .map_err(io_error)?
        .ok_or(WorkspaceEditError::ExpectedContentMismatch)?;
    let metadata = file.metadata().map_err(io_error)?;
    // SAFETY: geteuid has no arguments and cannot fail.
    if !metadata.is_file()
        || metadata.nlink() != 1
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o7022 != 0
        || metadata.len() != expected.len() as u64
        || original.is_some_and(|old| {
            (old.dev(), old.ino(), old.mode()) != (metadata.dev(), metadata.ino(), metadata.mode())
        })
    {
        return Err(WorkspaceEditError::ExpectedContentMismatch);
    }
    let mut bytes = Vec::new();
    (&file)
        .take(expected.len() as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(io_error)?;
    if bytes != expected.as_bytes() {
        return Err(WorkspaceEditError::ExpectedContentMismatch);
    }
    Ok((file, metadata))
}

#[cfg(not(unix))]
fn check_source(
    _: &AuditParent,
    _: &str,
    _: Option<&fs::Metadata>,
) -> Result<(fs::File, fs::Metadata), WorkspaceEditError> {
    Err(io_error(io::ErrorKind::Unsupported.into()))
}

fn publish_replacement(
    target: &Path,
    parent: &AuditParent,
    permissions: fs::Permissions,
    replacement: &str,
    io: &mut impl WorkspaceEditIo,
    before_publish: impl FnOnce(&AuditParent, &fs::File) -> Result<(), WorkspaceEditError>,
) -> Result<(), WorkspaceEditError> {
    let temporary = target.with_extension(format!(
        "{}.steerbox-tmp-{}",
        target
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or("md"),
        std::process::id()
    ));
    let temporary_name = temporary
        .file_name()
        .ok_or_else(|| WorkspaceEditError::InvalidPath("temporary".into()))?;
    let temporary_entry = parent.sibling(temporary_name).map_err(io_error)?;
    let mut temporary_file = temporary_entry.open_create_new().map_err(io_error)?;
    let staged = (|| {
        io.write(&mut temporary_file, replacement.as_bytes())?;
        io.set_permissions(&temporary_file, permissions)?;
        io.sync_file(&temporary_file)
    })()
    .map_err(io_error)
    .and_then(|()| before_publish(&temporary_entry, &temporary_file));
    drop(temporary_file);
    if let Err(error) = staged {
        let _ = temporary_entry.remove_file();
        return Err(error);
    }
    if let Err(error) = io.publish(parent, temporary_name) {
        let _ = temporary_entry.remove_file();
        return Err(io_error(error));
    }
    // Publication has happened; sync failure must report uncertainty without
    // rolling back or unlinking the now-published target.
    io.sync_directory(parent).map_err(io_error)
}

pub fn verify_markdown_links(
    workspace: &Path,
    relative_path: &str,
) -> Result<LinkVerification, WorkspaceEditError> {
    verify_markdown_snapshot(workspace, relative_path, None)
}

pub fn verify_written_markdown(
    workspace: &Path,
    relative_path: &str,
    written_content: &str,
) -> Result<LinkVerification, WorkspaceEditError> {
    verify_markdown_snapshot(workspace, relative_path, Some(written_content))
}

fn verify_markdown_snapshot(
    workspace: &Path,
    relative_path: &str,
    written_content: Option<&str>,
) -> Result<LinkVerification, WorkspaceEditError> {
    let relative = safe_relative_path(relative_path)
        .ok_or_else(|| WorkspaceEditError::InvalidPath(relative_path.into()))?;
    if !relative.ends_with(".md") && !relative.ends_with(".markdown") {
        return Err(WorkspaceEditError::NotMarkdown(relative));
    }
    let source = checked_existing_file(workspace, &relative)?;
    let contents = fs::read_to_string(&source).map_err(io_error)?;
    if written_content.is_some_and(|written| written != contents) {
        return Err(WorkspaceEditError::VerificationContentMismatch);
    }
    Ok(check_markdown_link_targets(workspace, &source, &contents))
}

pub(crate) fn check_markdown_link_targets(
    workspace: &Path,
    source: &Path,
    contents: &str,
) -> LinkVerification {
    let workspace_canonical = fs::canonicalize(workspace).ok();
    let mut checked_links = Vec::new();
    let mut missing_links = Vec::new();
    let mut seen_missing = std::collections::HashSet::new();
    let mut remaining = contents;
    while let Some(start) = remaining.find("](") {
        let target_start = start + 2;
        let Some(end) = remaining[target_start..].find(')') else {
            break;
        };
        let target = remaining[target_start..target_start + end].trim();
        let target = target
            .rsplit_once(" \"")
            .filter(|(_, title)| title.ends_with('"'))
            .map_or(target, |(path, _)| path.trim_end());
        remaining = &remaining[target_start + end + 1..];
        if target.is_empty()
            || target.starts_with('#')
            || target.contains("://")
            || target.starts_with("mailto:")
        {
            continue;
        }
        let target = target.split('#').next().unwrap_or(target);
        checked_links.push(target.to_owned());
        let link_path = source.parent().unwrap_or(workspace).join(target);
        let valid = workspace_canonical
            .as_deref()
            .is_some_and(|root| resolved_regular_file_within_workspace(root, &link_path));
        if !valid && seen_missing.insert(target) {
            missing_links.push(target.to_owned());
        }
    }
    LinkVerification {
        passed: missing_links.is_empty(),
        checked_links,
        missing_links,
    }
}

pub(crate) fn checked_existing_file(
    workspace: &Path,
    relative: &str,
) -> Result<PathBuf, WorkspaceEditError> {
    let target = workspace.join(relative);
    let metadata = fs::symlink_metadata(&target).map_err(io_error)?;
    if metadata.file_type().is_symlink() {
        return Err(WorkspaceEditError::SymbolicLink(relative.into()));
    }
    if !metadata.is_file() {
        return Err(WorkspaceEditError::NotRegularFile(relative.into()));
    }
    ensure_no_symlink_ancestors(workspace, &target, relative)?;
    let workspace_canonical = fs::canonicalize(workspace).map_err(io_error)?;
    let target_canonical = fs::canonicalize(&target).map_err(io_error)?;
    if !target_canonical.starts_with(&workspace_canonical) {
        return Err(WorkspaceEditError::OutsideWorkspaceResolved(
            relative.into(),
        ));
    }
    Ok(target)
}

fn ensure_no_symlink_ancestors(
    workspace: &Path,
    target: &Path,
    relative: &str,
) -> Result<(), WorkspaceEditError> {
    let mut current = target.parent();
    while let Some(path) = current {
        if path == workspace {
            break;
        }
        let metadata = fs::symlink_metadata(path).map_err(io_error)?;
        if metadata.file_type().is_symlink() {
            return Err(WorkspaceEditError::SymbolicLink(relative.into()));
        }
        current = path.parent();
    }
    Ok(())
}

fn resolved_regular_file_within_workspace(workspace_canonical: &Path, path: &Path) -> bool {
    let Ok(path_metadata) = fs::symlink_metadata(path) else {
        return false;
    };
    if !path_metadata.is_file() {
        return false;
    }
    let Ok(path_canonical) = fs::canonicalize(path) else {
        return false;
    };
    path_canonical.starts_with(workspace_canonical)
}

pub(crate) fn safe_relative_path(path: &str) -> Option<String> {
    if path.is_empty() || path.contains('\\') || Path::new(path).is_absolute() {
        return None;
    }
    let mut components = Vec::new();
    for component in Path::new(path).components() {
        match component {
            Component::Normal(value) => components.push(value.to_str()?.to_owned()),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if components.is_empty() {
        None
    } else {
        Some(components.join("/"))
    }
}

fn io_error(error: std::io::Error) -> WorkspaceEditError {
    WorkspaceEditError::Io {
        message: error.to_string(),
    }
}

#[cfg(all(test, unix))]
#[path = "workspace_edit_path_tests.rs"]
mod path_tests;

#[cfg(all(test, unix))]
#[path = "workspace_edit_io_tests.rs"]
mod io_tests;
