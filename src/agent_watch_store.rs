//! Local supervision snapshot. Writers share a stable lock across atomic replacements.
use crate::agent_watch::{AgentWatch, WatchError, WatchReport};
use crate::audit_store::AuditParent;
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::path::PathBuf;

const MAX_BYTES: u64 = 8 * 1024 * 1024;
type Tasks = BTreeMap<String, AgentWatch>;

pub struct WatchStore {
    path: PathBuf,
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid agent watch snapshot")
}

fn read(parent: &AuditParent) -> io::Result<Tasks> {
    let Some(file) = parent.open_read()? else {
        return Ok(Tasks::new());
    };
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(invalid());
    }
    let rows: Vec<AgentWatch> = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    let mut tasks = Tasks::new();
    for row in rows {
        row.validate().map_err(|_| invalid())?;
        if tasks.insert(row.task_id().to_owned(), row).is_some() {
            return Err(invalid());
        }
    }
    Ok(tasks)
}

impl WatchStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    fn snapshot(&self) -> io::Result<Tasks> {
        let Some(parent) = AuditParent::open(&self.path, false)? else {
            return Ok(Tasks::new());
        };
        read(&parent)
    }

    pub fn result_id(&self, task: &str, attempt: &str) -> io::Result<String> {
        self.snapshot()?
            .get(task)
            .ok_or(io::ErrorKind::NotFound)?
            .result_id(attempt)
            .map(str::to_owned)
            .map_err(io::Error::other)
    }

    pub fn reports(&self, now_ms: u64, timeout_ms: u64) -> io::Result<Vec<WatchReport>> {
        Ok(self
            .snapshot()?
            .values()
            .map(|watch| watch.report(now_ms, timeout_ms))
            .collect())
    }

    pub fn register(&self, watch: AgentWatch) -> io::Result<()> {
        watch.validate().map_err(|_| invalid())?;
        self.commit(|tasks| {
            if tasks.insert(watch.task_id().to_owned(), watch).is_some() {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            Ok(())
        })
    }

    /// Change state only. External dispatch belongs after successful persistence.
    pub fn update<T>(
        &self,
        task_id: &str,
        change: impl FnOnce(&mut AgentWatch) -> Result<T, WatchError>,
    ) -> io::Result<T> {
        self.commit(|tasks| {
            let task = tasks.get_mut(task_id).ok_or(io::ErrorKind::NotFound)?;
            let previous = task.clone();
            let result = change(task).map_err(io::Error::other)?;
            task.validate().map_err(|_| invalid())?;
            if task.task_id() != task_id
                || !task.preserves_delivery(&previous)
                || task.agent_id() != previous.agent_id()
                || task.provider_id() != previous.provider_id()
                || task.account_id() != previous.account_id()
            {
                return Err(invalid());
            }
            Ok(result)
        })
    }

    fn commit<T>(&self, change: impl FnOnce(&mut Tasks) -> io::Result<T>) -> io::Result<T> {
        let parent = AuditParent::open(&self.path, true)?.ok_or(io::ErrorKind::NotFound)?;
        let name = self.path.file_name().ok_or_else(invalid)?;
        let mut lock_name = name.to_owned();
        lock_name.push(".lock");
        let lock = parent.sibling(&lock_name)?.open_lock()?;
        lock.lock()?;
        let mut tasks = read(&parent)?;
        let result = change(&mut tasks)?;
        let bytes = serde_json::to_vec(&tasks.values().collect::<Vec<_>>())?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(invalid());
        }
        let mut temp = name.to_owned();
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let sequence = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        temp.push(format!(".{}.{sequence}.tmp", std::process::id()));
        let staged = parent.sibling(&temp)?;
        let mut file = staged.open_create_new()?;
        if let Err(error) = file
            .write_all(&bytes)
            .and_then(|_| file.sync_all())
            .and_then(|_| parent.rename_from(&temp))
        {
            let _ = staged.remove_file();
            return Err(error);
        }
        parent.sync_directory()?;
        Ok(result)
    }
}
