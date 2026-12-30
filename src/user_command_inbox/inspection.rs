//! Strict, read-only diagnostics. This is not a dispatch or recovery grant.
use super::*;
use crate::recovery_inspector::metadata_changed;
use std::io::Read;

const MAX_BYTES: u64 = 8 * 1024 * 1024;
const MAX_LINE_BYTES: usize = DEFAULT_MAX_COMMAND_LINE_BYTES;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StrictEntry {
    command: UserCommand,
    status: CommandStatus,
    updated_at: String,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum InboxInspectionError {
    #[error("inbox is missing")]
    Missing,
    #[error("inbox unavailable or changed")]
    Unavailable,
    #[error("inbox exceeds inspection limit")]
    Limit,
    #[error("inbox has an incomplete final record")]
    Unsealed,
    #[error("invalid inbox history at line {line}")]
    Invalid { line: usize },
}

/// A snapshot of the visible file only; it cannot establish completeness or authority.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboxHistoryInspection {
    pub records: Vec<UserCommandEntry>,
    pub history_rows: usize,
}

impl UserCommandInbox {
    /// Check structural and strict recovery-consistency rules for visible rows
    /// in first-enqueue order. The transition rules match recovery reconciliation,
    /// not every history that the permissive `update_status` writer can produce;
    /// timestamps and duplicate JSON keys in payloads are not validated. This
    /// does not create files, consume commands, or authorize a worker to run.
    pub fn inspect_history(&self) -> Result<InboxHistoryInspection, InboxInspectionError> {
        use InboxInspectionError::{Invalid, Limit, Missing, Unavailable, Unsealed};
        let parent = AuditParent::open(&self.path, false)
            .map_err(|_| Unavailable)?
            .ok_or(Missing)?;
        let mut file = parent
            .open_read()
            .map_err(|_| Unavailable)?
            .ok_or(Missing)?;
        file.try_lock().map_err(|_| Unavailable)?;
        let before = file.metadata().map_err(|_| Unavailable)?;
        if before.len() > MAX_BYTES {
            return Err(Limit);
        }
        let mut bytes = Vec::new();
        (&mut file)
            .take(MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| Unavailable)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(Limit);
        }
        let after = file.metadata().map_err(|_| Unavailable)?;
        let current_parent = AuditParent::open(&self.path, false)
            .map_err(|_| Unavailable)?
            .ok_or(Unavailable)?;
        let path = current_parent
            .open_read()
            .map_err(|_| Unavailable)?
            .ok_or(Unavailable)?;
        let path_metadata = path.metadata().map_err(|_| Unavailable)?;
        if metadata_changed(&before, &after) || metadata_changed(&before, &path_metadata) {
            return Err(Unavailable);
        }
        if !bytes.is_empty() && !bytes.ends_with(b"\n") {
            return Err(Unsealed);
        }
        let mut records: Vec<UserCommandEntry> = Vec::new();
        let mut positions: HashMap<String, usize> = HashMap::new();
        let mut history_rows = 0;
        let body = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
        for (index, line) in body
            .split(|byte| *byte == b'\n')
            .filter(|_| !bytes.is_empty())
            .enumerate()
        {
            let number = index + 1;
            if line.is_empty() {
                return Err(Invalid { line: number });
            }
            if line.len() > MAX_LINE_BYTES {
                return Err(Limit);
            }
            let row: StrictEntry =
                serde_json::from_slice(line).map_err(|_| Invalid { line: number })?;
            let entry = UserCommandEntry {
                command: row.command,
                status: row.status,
                updated_at: row.updated_at,
            };
            entry
                .command
                .validate()
                .map_err(|_| Invalid { line: number })?;
            if let Some(&position) = positions.get(&entry.command.command_id) {
                let prior = &records[position];
                if prior.command != entry.command
                    || !(entry.status == prior.status
                        || prior.status == CommandStatus::Pending
                        || (prior.status == CommandStatus::Classified
                            && entry.status != CommandStatus::Pending))
                {
                    return Err(Invalid { line: number });
                }
                records[position] = entry;
            } else {
                if entry.status != CommandStatus::Pending {
                    return Err(Invalid { line: number });
                }
                positions.insert(entry.command.command_id.clone(), records.len());
                records.push(entry);
            }
            history_rows += 1;
        }
        Ok(InboxHistoryInspection {
            records,
            history_rows,
        })
    }
}
