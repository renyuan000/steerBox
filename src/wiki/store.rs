//! Trusted host-owned, append-only snapshot store for published project wiki
//! publications. The store validates snapshots and revision lineage; it does
//! not generate revisions, publish candidates, consume approval, authorize
//! reads, authenticate sources, or write publication events to EventLog.

use super::{
    WikiDecision, WikiError, WikiLifecycle, WikiPublication, WikiReadHost, WikiSourceState,
};
use crate::audit_store::{AuditLock, AuditParent};
use crate::memory::MemoryQuery;
use crate::memory_record::MemoryRecordScope;
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, Metadata};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};

#[derive(Debug, thiserror::Error)]
pub enum WikiStoreError {
    #[error("wiki publication store I/O failed: {0}")]
    Io(#[from] io::Error),
    #[error("wiki publication record line {line} is invalid JSON: {source}")]
    InvalidJson {
        line: usize,
        source: serde_json::Error,
    },
    #[error("wiki publication store path is not a single-linked regular non-symlink file")]
    UnsafePath,
    #[error("wiki publication store path must be owner-only")]
    UnsafePermissions,
    #[error("invalid wiki publication: {0}")]
    Invalid(#[from] WikiError),
    #[error("wiki publication revision chain conflict")]
    RevisionConflict,
    #[error("ambiguous or duplicate wiki revision record")]
    DuplicateRevision,
    #[error("wiki publication store has an unterminated final record")]
    UnterminatedRecord,
}

/// Append-only JSONL persistence for complete published project wiki
/// snapshots. `open` only prechecks the leaf path; `append` and reads acquire
/// the lock, validate the pinned parent/owner-only single-link file, and
/// validate the complete newline-terminated history. Malformed, ambiguous,
/// blank/whitespace-only, or unterminated history fails closed.
#[derive(Debug, Clone)]
pub struct WikiPublicationStore {
    path: PathBuf,
}

impl WikiPublicationStore {
    /// Precheck the leaf path (creating missing parents) without acquiring the
    /// lock or validating existing history; append/read operations do that.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, WikiStoreError> {
        let path = path.as_ref().to_path_buf();
        let _ = AuditParent::open(&path, true)?;
        validate_path(&path)?;
        Ok(Self { path })
    }

    pub fn append(&self, publication: &WikiPublication) -> Result<u64, WikiStoreError> {
        validate_publication(publication)?;
        let (parent, _lock) = self.acquire_lock()?;
        let existing = read_from_parent(&parent)?;
        validate_append(&existing, publication)?;
        let mut encoded = serde_json::to_vec(publication)
            .map_err(|_| WikiStoreError::Invalid(WikiError::Invalid))?;
        encoded.push(b'\n');
        let mut file = parent.open_append().map_err(leaf_error)?;
        validate_opened_file(&file)?;
        file.write_all(&encoded)
            .map_err(|error| WikiStoreError::Io(store_io_error("append write", error)))?;
        file.sync_data()
            .map_err(|error| WikiStoreError::Io(store_io_error("append file sync", error)))?;
        parent
            .sync_directory()
            .map_err(|error| WikiStoreError::Io(store_io_error("append directory sync", error)))?;
        Ok((existing.len() + 1) as u64)
    }

    pub fn read_all(&self) -> Result<Vec<WikiPublication>, WikiStoreError> {
        let (parent, _lock) = self.acquire_lock()?;
        read_from_parent(&parent)
    }

    pub fn current_publications(&self) -> Result<Vec<WikiPublication>, WikiStoreError> {
        let records = self.read_all()?;
        let mut current: BTreeMap<(String, String), WikiPublication> = BTreeMap::new();
        for publication in records {
            current.insert(
                (
                    publication.page.project_id.clone(),
                    publication.page.wiki_page_id.clone(),
                ),
                publication,
            );
        }
        Ok(current.into_values().collect())
    }

    fn acquire_lock(&self) -> Result<(AuditParent, AuditLock), WikiStoreError> {
        let parent = AuditParent::open(&self.path, false)?
            .ok_or_else(|| WikiStoreError::Io(io::Error::from(io::ErrorKind::NotFound)))?;
        let mut lock_name = self
            .path
            .file_name()
            .ok_or_else(|| WikiStoreError::Io(io::Error::from(io::ErrorKind::InvalidInput)))?
            .to_os_string();
        lock_name.push(".lock");
        let lock_parent = parent.sibling(&lock_name)?;
        let lock = lock_parent.open_lock().map_err(leaf_error)?;
        validate_opened_file(&lock)?;
        lock.lock()?;
        Ok((parent, AuditLock::from_locked(lock)))
    }
}

/// Read-only host adapter: loads a publication snapshot once at construction;
/// later appends are not observed. The store parent directory must be a trusted
/// private host directory, and `authority` must resolve authorization, source
/// state, and time independently of the store.
pub struct WikiPublicationStoreHost<'a, H: WikiReadHost> {
    publications: Vec<WikiPublication>,
    authority: &'a H,
}

impl<'a, H: WikiReadHost> WikiPublicationStoreHost<'a, H> {
    pub fn new(store: &WikiPublicationStore, authority: &'a H) -> Result<Self, WikiStoreError> {
        Ok(Self {
            publications: store.current_publications()?,
            authority,
        })
    }
}

impl<H: WikiReadHost> WikiReadHost for WikiPublicationStoreHost<'_, H> {
    fn authorized_scope(&self, topic_key: &str) -> Option<&MemoryQuery> {
        self.authority.authorized_scope(topic_key)
    }

    fn publications(&self) -> &[WikiPublication] {
        &self.publications
    }

    fn now_utc(&self) -> chrono::DateTime<chrono::Utc> {
        self.authority.now_utc()
    }

    fn source(&self, project_id: &str, source_ref: &str) -> WikiSourceState<'_> {
        self.authority.source(project_id, source_ref)
    }
}

fn read_from_parent(parent: &AuditParent) -> Result<Vec<WikiPublication>, WikiStoreError> {
    let Some(mut file) = parent.open_read().map_err(leaf_error)? else {
        return Ok(Vec::new());
    };
    validate_opened_file(&file)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|error| WikiStoreError::Io(store_io_error("history read", error)))?;
    if !bytes.is_empty() && bytes.last() != Some(&b'\n') {
        return Err(WikiStoreError::UnterminatedRecord);
    }
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let mut records = Vec::new();
    for (line_index, chunk) in bytes.split_inclusive(|byte| *byte == b'\n').enumerate() {
        let line = chunk.strip_suffix(b"\n").unwrap_or(chunk);
        let publication: WikiPublication =
            serde_json::from_slice(line).map_err(|source| WikiStoreError::InvalidJson {
                line: line_index + 1,
                source,
            })?;
        records.push(publication);
    }
    validate_history(&records)?;
    Ok(records)
}

pub(crate) fn validate_publication(publication: &WikiPublication) -> Result<(), WikiStoreError> {
    if publication.page.scope != MemoryRecordScope::Project
        || publication.page.lifecycle_state != WikiLifecycle::Published
        || publication.revision.publish_decision != WikiDecision::Published
    {
        return Err(WikiStoreError::Invalid(WikiError::Invalid));
    }
    publication
        .page
        .validate(&publication.revision, &publication.packs)?;
    Ok(())
}

fn validate_history(records: &[WikiPublication]) -> Result<(), WikiStoreError> {
    let mut latest: BTreeMap<(String, String), (u64, String)> = BTreeMap::new();
    let mut revisions = HashSet::new();
    for publication in records {
        validate_publication(publication)?;
        let page = &publication.page;
        let revision = &publication.revision;
        if !revisions.insert(revision.revision_id.clone()) {
            return Err(WikiStoreError::DuplicateRevision);
        }
        let key = (page.project_id.clone(), page.wiki_page_id.clone());
        match latest.get(&key) {
            None => {
                if page.object_version != 1 || revision.parent_revision_id.is_some() {
                    return Err(WikiStoreError::RevisionConflict);
                }
            }
            Some((version, parent_revision)) => {
                let expected = version
                    .checked_add(1)
                    .ok_or(WikiStoreError::RevisionConflict)?;
                if page.object_version != expected
                    || revision.parent_revision_id.as_deref() != Some(parent_revision.as_str())
                {
                    return Err(WikiStoreError::RevisionConflict);
                }
            }
        }
        latest.insert(key, (page.object_version, revision.revision_id.clone()));
    }
    Ok(())
}

fn validate_append(
    existing: &[WikiPublication],
    publication: &WikiPublication,
) -> Result<(), WikiStoreError> {
    if existing
        .iter()
        .any(|record| record.revision.revision_id == publication.revision.revision_id)
    {
        return Err(WikiStoreError::DuplicateRevision);
    }
    let previous = existing.iter().rev().find(|record| {
        record.page.project_id == publication.page.project_id
            && record.page.wiki_page_id == publication.page.wiki_page_id
    });
    match previous {
        None => {
            if publication.page.object_version != 1
                || publication.revision.parent_revision_id.is_some()
            {
                return Err(WikiStoreError::RevisionConflict);
            }
        }
        Some(previous) => {
            let expected = previous
                .page
                .object_version
                .checked_add(1)
                .ok_or(WikiStoreError::RevisionConflict)?;
            if publication.page.object_version != expected
                || publication.revision.parent_revision_id.as_deref()
                    != Some(previous.revision.revision_id.as_str())
            {
                return Err(WikiStoreError::RevisionConflict);
            }
        }
    }
    Ok(())
}

fn validate_path(path: &Path) -> Result<(), WikiStoreError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(WikiStoreError::Io(error)),
    };
    validate_metadata(&metadata)
}

fn validate_metadata(metadata: &Metadata) -> Result<(), WikiStoreError> {
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(WikiStoreError::UnsafePath);
    }
    #[cfg(unix)]
    {
        if metadata.nlink() != 1 {
            return Err(WikiStoreError::UnsafePath);
        }
        if metadata.uid() != unsafe { libc::geteuid() } as u32
            || metadata.permissions().mode() & 0o077 != 0
        {
            return Err(WikiStoreError::UnsafePermissions);
        }
    }
    Ok(())
}

fn validate_opened_file(file: &File) -> Result<(), WikiStoreError> {
    validate_metadata(
        &file
            .metadata()
            .map_err(|error| WikiStoreError::Io(store_io_error("file metadata", error)))?,
    )
}

fn leaf_error(error: io::Error) -> WikiStoreError {
    let unsafe_path = matches!(
        error.kind(),
        io::ErrorKind::InvalidInput | io::ErrorKind::IsADirectory
    );
    #[cfg(unix)]
    let unsafe_path = {
        let loop_kind = io::Error::from_raw_os_error(libc::ELOOP).kind();
        unsafe_path || (loop_kind != io::ErrorKind::Other && error.kind() == loop_kind)
    };
    if unsafe_path {
        WikiStoreError::UnsafePath
    } else {
        WikiStoreError::Io(error)
    }
}

fn store_io_error(stage: &str, error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!("wiki publication store {stage} failed: {:?}", error.kind()),
    )
}
