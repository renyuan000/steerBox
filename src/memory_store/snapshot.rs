use super::{
    AcceptedProjectMemory, EventEnvelope, EventLog, GoalContract, MemoryCandidate,
    MemoryPromotionError, MemoryStore,
};
use crate::approval_contract::{replay_snapshot, ApprovalRecord};
use crate::audit_store::AuditParent;
use crate::recovery_input::{read_memory_events, read_memory_records};
use crate::recovery_inspector::metadata_changed;
use std::collections::{BTreeMap, HashSet};
use std::fs::{File, Metadata};
use std::path::{Path, PathBuf};
use MemoryPromotionError::InvalidEvidence;

pub(super) struct MemorySnapshot {
    pub(super) events: Vec<EventEnvelope>,
    candidates: Vec<MemoryCandidate>,
    approvals: Vec<ApprovalRecord>,
    sources: [PinnedSource; 3],
}

struct PinnedSource {
    path: PathBuf,
    file: File,
    before: Metadata,
}

impl PinnedSource {
    fn open(path: &Path) -> Result<Self, MemoryPromotionError> {
        let file = AuditParent::open(path, false)
            .map_err(|_| InvalidEvidence)?
            .ok_or(InvalidEvidence)?
            .open_read()
            .map_err(|_| InvalidEvidence)?
            .ok_or(InvalidEvidence)?;
        let before = file.metadata().map_err(|_| InvalidEvidence)?;
        Ok(Self {
            path: path.to_path_buf(),
            file,
            before,
        })
    }

    fn recheck(&self) -> Result<(), MemoryPromotionError> {
        let reopened = Self::open(&self.path)?;
        let current = self.file.metadata().map_err(|_| InvalidEvidence)?;
        if metadata_changed(&self.before, &reopened.before)
            || metadata_changed(&self.before, &current)
        {
            return Err(InvalidEvidence);
        }
        Ok(())
    }
}

impl MemoryStore {
    pub(super) fn memory_snapshot<'a>(
        &'a self,
        log: &'a EventLog,
        approval_path: &'a Path,
    ) -> Result<MemorySnapshot, MemoryPromotionError> {
        // Establish all three baselines before reading the first byte of any journal.
        let mut sources = [
            PinnedSource::open(log.path())?,
            PinnedSource::open(&self.path)?,
            PinnedSource::open(approval_path)?,
        ];
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let identities = sources.each_ref().map(|s| (s.before.dev(), s.before.ino()));
            if HashSet::from(identities).len() != sources.len() {
                return Err(InvalidEvidence);
            }
        }

        let events = read_memory_events(&mut sources[0].file).map_err(|_| InvalidEvidence)?;
        // decode_events requires consecutive sequence numbers starting at one.
        if !log.covers_acknowledged_history(events.len() as u64) {
            return Err(InvalidEvidence);
        }
        let candidates: Vec<MemoryCandidate> =
            read_memory_records(&mut sources[1].file).map_err(|_| InvalidEvidence)?;
        let mut ids = HashSet::new();
        for candidate in &candidates {
            candidate.validate().map_err(|_| InvalidEvidence)?;
            if !ids.insert(&candidate.candidate_id) {
                return Err(InvalidEvidence);
            }
        }

        // Validate transitions but keep the full approval chain for reconstruction.
        let approvals: Vec<ApprovalRecord> =
            read_memory_records(&mut sources[2].file).map_err(|_| InvalidEvidence)?;
        let mut latest = BTreeMap::new();
        for (index, record) in approvals.iter().enumerate() {
            replay_snapshot(&mut latest, record.clone(), index + 1).map_err(|_| InvalidEvidence)?;
        }
        let snapshot = MemorySnapshot {
            events,
            candidates,
            approvals,
            sources,
        };
        snapshot.recheck()?;
        Ok(snapshot)
    }
}

impl MemorySnapshot {
    pub(super) fn matches_candidate(&self, id: &str, fingerprint: &str) -> bool {
        self.candidates.iter().any(|item| {
            item.candidate_id == id && item.fingerprint().is_ok_and(|digest| digest == fingerprint)
        })
    }

    pub(super) fn reconstruct(
        &self,
        memory_id: &str,
        goal: &GoalContract,
    ) -> Result<AcceptedProjectMemory, MemoryPromotionError> {
        MemoryStore::reconstruct_snapshot(
            memory_id,
            goal,
            &self.events,
            &self.candidates,
            &self.approvals,
        )
        .map_err(|_| InvalidEvidence)
    }

    pub(super) fn reconstruct_version(
        &self,
        memory_id: &str,
        object_version: u64,
        goal: &GoalContract,
    ) -> Result<AcceptedProjectMemory, MemoryPromotionError> {
        MemoryStore::reconstruct_snapshot_version(
            memory_id,
            object_version,
            goal,
            &self.events,
            &self.candidates,
            &self.approvals,
        )
        .map_err(|_| InvalidEvidence)
    }

    // Optimistic check only: callers must recheck immediately before use.
    pub(super) fn recheck(&self) -> Result<(), MemoryPromotionError> {
        for source in &self.sources {
            source.recheck()?;
        }
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::approval_contract::{ApprovalRequest, ApprovalScope, ApprovalStatus};
    use crate::memory::{MemoryCandidateState, MemoryConfidence, MemoryProvenance, MemoryScope};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn private_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        dir
    }

    fn sources(root: &Path) -> (EventLog, MemoryStore, PathBuf) {
        let events = root.join("events.jsonl");
        let directory = root.join("memory");
        fs::create_dir(&directory).unwrap();
        let candidates = directory.join("candidates.jsonl");
        let approvals = root.join("approvals.jsonl");
        let log = EventLog::open(&events).unwrap();
        for path in [&candidates, &approvals] {
            fs::write(path, b"").unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        (log, MemoryStore::open(candidates), approvals)
    }

    fn pending(id: usize) -> ApprovalRecord {
        let request = ApprovalRequest::at(
            format!("request-{id}"),
            "project",
            "loop",
            "task",
            "tool",
            "capability",
            "metadata_only",
            "Review project memory",
            "2026-01-01T00:00:00Z".parse().unwrap(),
            "2026-01-01T01:00:00Z".parse().unwrap(),
        )
        .unwrap();
        ApprovalRecord {
            request,
            status: ApprovalStatus::Pending,
            scope: None,
            resolved_at: None,
        }
    }

    fn journal_rows(id: usize) -> [String; 3] {
        let mut event = EventEnvelope::new(
            "loop_run",
            format!("event-{id}"),
            "probe",
            "loop",
            "correlation",
            serde_json::json!({"count": 1}),
        )
        .unwrap();
        event.sequence_no = Some(id as u64);
        let candidate = MemoryCandidate::new(
            format!("candidate-{id}"),
            MemoryScope::Project,
            "project",
            None,
            None,
            "Reviewed observation",
            MemoryProvenance {
                producer: "host".into(),
                source_kind: "probe".into(),
            },
            vec![event.event_id.clone()],
            MemoryConfidence::Medium,
            MemoryCandidateState::New,
        )
        .unwrap();
        [
            serde_json::to_string(&event).unwrap(),
            serde_json::to_string(&candidate).unwrap(),
            serde_json::to_string(&pending(id)).unwrap(),
        ]
    }

    #[test]
    fn snapshot_does_not_create_missing_journals_or_parents() {
        let root = private_dir();
        let (log, store, approvals) = sources(root.path());
        let moved = root.path().join("moved");
        for path in [log.path(), store.path.as_path(), approvals.as_path()] {
            fs::rename(path, &moved).unwrap();
            assert!(matches!(
                store.memory_snapshot(&log, &approvals),
                Err(InvalidEvidence)
            ));
            assert!(!path.try_exists().unwrap());
            assert!(!path.with_extension("jsonl.lock").try_exists().unwrap());
            fs::rename(&moved, path).unwrap();
        }
        let missing = root.path().join("missing");
        assert!(matches!(
            store.memory_snapshot(&log, &missing.join("approvals.jsonl")),
            Err(InvalidEvidence)
        ));
        assert!(!missing.try_exists().unwrap());
    }

    #[test]
    fn snapshot_rejects_unsealed_or_malformed_tail_in_each_journal() {
        let root = private_dir();
        let (log, store, approvals) = sources(root.path());
        let paths = [log.path(), store.path.as_path(), approvals.as_path()];
        for ((path, first), second) in paths.into_iter().zip(journal_rows(1)).zip(journal_rows(2)) {
            fs::write(path, format!("{first}\n{second}\n")).unwrap();
            store.memory_snapshot(&log, &approvals).unwrap();
            for tail in [second, "{\n".to_owned()] {
                fs::write(path, format!("{first}\n{tail}")).unwrap();
                assert!(matches!(
                    store.memory_snapshot(&log, &approvals),
                    Err(InvalidEvidence)
                ));
            }
            fs::write(path, b"").unwrap();
        }
    }

    #[test]
    fn snapshot_rejects_duplicate_keys_inside_event_payload() {
        let root = private_dir();
        let (log, store, approvals) = sources(root.path());
        let [row, _, _] = journal_rows(1);
        fs::write(log.path(), format!("{row}\n")).unwrap();
        store.memory_snapshot(&log, &approvals).unwrap();
        let (head, tail) = row.split_once(r#""count":1"#).unwrap();
        let duplicate = format!("{head}\"count\":1,\"count\":1{tail}\n");
        fs::write(log.path(), duplicate).unwrap();
        assert!(matches!(
            store.memory_snapshot(&log, &approvals),
            Err(InvalidEvidence)
        ));
    }

    #[test]
    fn snapshot_rejects_consumption_without_approval() {
        let root = private_dir();
        let (log, store, approvals) = sources(root.path());
        let initial = pending(1);
        let approved = ApprovalRecord {
            status: ApprovalStatus::Approved,
            scope: Some(ApprovalScope::Once),
            resolved_at: Some("2026-01-01T00:01:00Z".parse().unwrap()),
            request: initial.request.clone(),
        };
        let consumed = ApprovalRecord {
            status: ApprovalStatus::Consumed,
            ..approved.clone()
        };
        let line = |record: &ApprovalRecord| serde_json::to_string(record).unwrap();
        let (a, b, c) = (line(&initial), line(&approved), line(&consumed));
        fs::write(&approvals, format!("{a}\n{b}\n{c}\n")).unwrap();
        let snapshot = store.memory_snapshot(&log, &approvals).unwrap();
        assert_eq!(snapshot.approvals, [initial, approved, consumed]);
        fs::write(&approvals, format!("{a}\n{c}\n")).unwrap();
        assert!(matches!(
            store.memory_snapshot(&log, &approvals),
            Err(InvalidEvidence)
        ));
    }

    #[test]
    fn snapshot_enforces_exclusive_16_mib_cap_per_journal() {
        const CAP: usize = 16 * 1024 * 1024;
        const ROWS: usize = 32;
        let root = private_dir();
        let (log, store, approvals) = sources(root.path());
        let paths = [log.path(), store.path.as_path(), approvals.as_path()];
        let rows: Vec<_> = (1..=ROWS).map(journal_rows).collect();
        for (index, path) in paths.into_iter().enumerate() {
            // Pad with JSON whitespace so every sealed line stays below 1 MiB.
            let mut bytes = Vec::with_capacity(CAP);
            for (offset, row) in rows.iter().enumerate() {
                bytes.extend_from_slice(row[index].as_bytes());
                bytes.resize((offset + 1) * (CAP / ROWS) - 1, b' ');
                bytes.push(b'\n');
            }
            assert_eq!(bytes.len(), CAP);
            bytes.remove(CAP - 2);
            fs::write(path, &bytes).unwrap();
            store.memory_snapshot(&log, &approvals).unwrap();
            bytes.insert(CAP - 2, b' ');
            fs::write(path, &bytes).unwrap();
            assert!(matches!(
                store.memory_snapshot(&log, &approvals),
                Err(InvalidEvidence)
            ));
            fs::write(path, b"").unwrap();
        }
    }

    #[test]
    fn snapshot_recheck_rejects_replaced_path_even_when_bytes_match() {
        let root = private_dir();
        let (log, store, approvals) = sources(root.path());
        let snapshot = store.memory_snapshot(&log, &approvals).unwrap();
        // Moving the directory leaves the original candidate FD unchanged.
        let directory = root.path().join("memory");
        fs::rename(&directory, root.path().join("old")).unwrap();
        fs::create_dir(&directory).unwrap();
        fs::write(&store.path, b"").unwrap();

        assert!(matches!(
            snapshot.recheck(),
            Err(MemoryPromotionError::InvalidEvidence)
        ));
    }

    #[test]
    fn snapshot_checks_confirmed_watermark_across_runs() {
        let root = private_dir();
        let (mut log, store, approvals) = sources(root.path());
        let event = |run: &str, task: &str| {
            let mut event = EventEnvelope::new(
                "loop_run",
                format!("{run}:probe"),
                "probe",
                run,
                run,
                serde_json::json!({}),
            )
            .unwrap();
            event.loop_run_id = Some(run.to_owned());
            event.task_run_id = Some(task.to_owned());
            event
        };
        log.append(event("loop-a", "task-a")).unwrap();
        let prefix = fs::read(log.path()).unwrap();
        log.append(event("loop-b", "task-b")).unwrap();
        let snapshot = store.memory_snapshot(&log, &approvals).unwrap();
        assert_eq!(snapshot.events.len(), 2);
        assert_eq!(snapshot.events[0].loop_run_id.as_deref(), Some("loop-a"));
        assert_eq!(snapshot.events[1].loop_run_id.as_deref(), Some("loop-b"));

        // The prefix is valid JSONL but no longer covers the second acknowledged run.
        fs::write(log.path(), prefix).unwrap();
        assert!(matches!(
            snapshot.recheck(),
            Err(MemoryPromotionError::InvalidEvidence)
        ));
        assert!(matches!(
            store.memory_snapshot(&log, &approvals),
            Err(MemoryPromotionError::InvalidEvidence)
        ));
    }
}
