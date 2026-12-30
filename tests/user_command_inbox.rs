use std::collections::VecDeque;
use std::fs;
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
#[cfg(unix)]
use steerbox::user_command_inbox::UnixCommandReader;
use steerbox::user_command_inbox::{
    CommandDrainStopReason, CommandKind, CommandPollResult, CommandPoller, CommandRead,
    CommandStatus, NonBlockingCommandReader, ReadCommandReader, RuntimeTick, RuntimeTickError,
    UserCommand, UserCommandInbox, UserCommandInboxError,
};

#[test]
fn strict_inbox_inspection_rejects_conflicts_and_unsealed_history_without_writes() {
    use steerbox::user_command_inbox::InboxInspectionError;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("inbox.jsonl");
    let inbox = UserCommandInbox::open(&path);
    assert_eq!(inbox.inspect_history(), Err(InboxInspectionError::Missing));
    assert!(!path.exists());
    fs::write(&path, b"").unwrap();
    assert!(inbox.inspect_history().unwrap().records.is_empty());
    let first = inbox.submit(command("a", serde_json::Value::Null)).unwrap();
    inbox.submit(command("b", serde_json::Value::Null)).unwrap();
    inbox.update_status("a", CommandStatus::Applied).unwrap();
    let snapshot = inbox.inspect_history().unwrap();
    assert_eq!(snapshot.history_rows, 3);
    assert_eq!(snapshot.records[0].command.command_id, "a");
    assert_eq!(snapshot.records[0].status, CommandStatus::Applied);
    assert_eq!(snapshot.records[1].command.command_id, "b");
    let original = fs::read(&path).unwrap();
    let mut changed = first.clone();
    changed.command.loop_run_id = "other".into();
    let mut invalid = original.clone();
    invalid.extend(serde_json::to_vec(&changed).unwrap());
    invalid.push(b'\n');
    fs::write(&path, &invalid).unwrap();
    assert!(matches!(
        inbox.inspect_history(),
        Err(InboxInspectionError::Invalid { .. })
    ));
    assert_eq!(fs::read(&path).unwrap(), invalid);
    let mut conflicting_pending = first.clone();
    conflicting_pending.command.loop_run_id = "other".into();
    let mut invalid_identity = serde_json::to_vec(&first).unwrap();
    invalid_identity.push(b'\n');
    invalid_identity.extend(serde_json::to_vec(&conflicting_pending).unwrap());
    invalid_identity.push(b'\n');
    fs::write(&path, &invalid_identity).unwrap();
    assert_eq!(
        inbox.inspect_history(),
        Err(InboxInspectionError::Invalid { line: 2 })
    );
    assert_eq!(fs::read(&path).unwrap(), invalid_identity);
    let mut invalid = original.clone();
    invalid.extend(serde_json::to_vec(&first).unwrap());
    invalid.push(b'\n');
    fs::write(&path, &invalid).unwrap();
    assert!(matches!(
        inbox.inspect_history(),
        Err(InboxInspectionError::Invalid { .. })
    ));
    fs::write(&path, &original[..original.len() - 1]).unwrap();
    assert_eq!(inbox.inspect_history(), Err(InboxInspectionError::Unsealed));
}

#[test]
fn strict_inbox_inspection_uses_existing_line_limit_and_reports_limit() {
    use steerbox::user_command_inbox::InboxInspectionError;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("inbox.jsonl");
    let inbox = UserCommandInbox::open(&path);
    let mut line = vec![b'x'; steerbox::user_command_inbox::DEFAULT_MAX_COMMAND_LINE_BYTES + 1];
    line.push(b'\n');
    fs::write(&path, line).unwrap();
    assert_eq!(inbox.inspect_history(), Err(InboxInspectionError::Limit));
}

#[test]
fn unsealed_valid_history_blocks_new_command_and_status_append() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("inbox.jsonl");
    let inbox = UserCommandInbox::open(&path);
    inbox
        .submit(command("existing", serde_json::Value::Null))
        .unwrap();
    let mut unsealed = fs::read(&path).unwrap();
    assert_eq!(unsealed.pop(), Some(b'\n'));
    fs::write(&path, &unsealed).unwrap();
    assert!(matches!(
        inbox.submit(command("new", serde_json::Value::Null)),
        Err(UserCommandInboxError::PartialLineAtEof)
    ));
    assert_eq!(fs::read(&path).unwrap(), unsealed);
    assert!(matches!(
        inbox.update_status("existing", CommandStatus::Applied),
        Err(UserCommandInboxError::PartialLineAtEof)
    ));
    assert_eq!(fs::read(&path).unwrap(), unsealed);
}

#[test]
fn strict_inbox_inspection_documents_permissive_writer_mismatch() {
    use steerbox::user_command_inbox::InboxInspectionError;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("inbox.jsonl");
    let inbox = UserCommandInbox::open(&path);
    inbox.submit(command("a", serde_json::Value::Null)).unwrap();
    inbox.update_status("a", CommandStatus::Applied).unwrap();
    inbox.update_status("a", CommandStatus::Rejected).unwrap();
    assert!(matches!(
        inbox.inspect_history(),
        Err(InboxInspectionError::Invalid { line: 3 })
    ));
}

fn command(command_id: &str, payload: serde_json::Value) -> UserCommand {
    UserCommand::new(
        command_id,
        "operator-1",
        "project-1",
        "goal-1",
        "task-run-1",
        "loop-1",
        CommandKind::Pause,
        "corr-1",
        payload,
    )
    .expect("command is valid")
}

struct ScriptedReader {
    events: VecDeque<Result<CommandRead, UserCommandInboxError>>,
}

impl ScriptedReader {
    fn new(events: impl IntoIterator<Item = Result<CommandRead, UserCommandInboxError>>) -> Self {
        Self {
            events: events.into_iter().collect(),
        }
    }
}

impl NonBlockingCommandReader for ScriptedReader {
    fn read_available(&mut self) -> Result<CommandRead, UserCommandInboxError> {
        self.events.pop_front().unwrap_or_else(|| {
            Err(UserCommandInboxError::Io {
                message: "scripted reader exhausted".into(),
            })
        })
    }
}

struct ScriptedRead {
    events: VecDeque<io::Result<Vec<u8>>>,
}

impl Read for ScriptedRead {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self.events.pop_front().expect("scripted read event") {
            Ok(bytes) => {
                buffer[..bytes.len()].copy_from_slice(&bytes);
                Ok(bytes.len())
            }
            Err(error) => Err(error),
        }
    }
}

#[test]
fn read_command_reader_maps_would_block_interruptions_data_eof_and_io_error() {
    let mut reader = ReadCommandReader::new(ScriptedRead {
        events: VecDeque::from([
            Err(io::Error::from(io::ErrorKind::WouldBlock)),
            Err(io::Error::from(io::ErrorKind::Interrupted)),
            Ok(b"data".to_vec()),
            Ok(Vec::new()),
            Err(io::Error::other("synthetic read failure")),
        ]),
    });

    assert_eq!(
        reader.read_available().expect("would block maps"),
        CommandRead::NoInput
    );
    assert_eq!(
        reader
            .read_available()
            .expect("interrupted read retries as no input"),
        CommandRead::NoInput
    );
    assert_eq!(
        reader.read_available().expect("data maps"),
        CommandRead::Data(b"data".to_vec())
    );
    assert_eq!(reader.read_available().expect("eof maps"), CommandRead::Eof);
    assert!(matches!(
        reader.read_available(),
        Err(UserCommandInboxError::Io { .. })
    ));
}

#[cfg(unix)]
#[test]
fn unix_command_reader_does_not_wait_for_pipe_input_and_detects_eof() {
    let (mut writer, reader_side) = UnixStream::pair().expect("pipe pair creates");
    let mut reader = UnixCommandReader::from_fd(reader_side.as_raw_fd()).expect("fd duplicates");
    drop(reader_side);

    assert_eq!(
        reader.read_available().expect("empty pipe does not block"),
        CommandRead::NoInput
    );
    writer.write_all(b"pipe-data").expect("pipe write succeeds");
    assert_eq!(
        reader.read_available().expect("pipe data reads"),
        CommandRead::Data(b"pipe-data".to_vec())
    );
    drop(writer);
    assert_eq!(
        reader.read_available().expect("closed pipe reads eof"),
        CommandRead::Eof
    );
}

#[cfg(unix)]
#[test]
fn unix_command_reader_restores_shared_nonblocking_flag_on_drop() {
    use std::os::fd::AsRawFd;

    let (writer, reader_side) = UnixStream::pair().expect("pipe pair creates");
    let fd = reader_side.as_raw_fd();
    let initial = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    assert!(initial >= 0);
    assert_eq!(initial & libc::O_NONBLOCK, 0);
    {
        let _reader = UnixCommandReader::from_fd(fd).expect("fd duplicates");
        let active = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        assert_ne!(active & libc::O_NONBLOCK, 0);
    }
    let restored = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    assert_eq!(restored & libc::O_NONBLOCK, 0);
    drop(writer);
}

#[test]
fn submit_is_idempotent_and_status_updates_append_latest_record() {
    let path = std::env::temp_dir().join(format!(
        "steerbox-user-command-inbox-{}-{}.jsonl",
        std::process::id(),
        std::thread::current().name().unwrap_or("test")
    ));
    let _ = fs::remove_file(&path);
    let inbox = UserCommandInbox::open(&path);
    let first = inbox
        .submit(command(
            "command-1",
            serde_json::json!({"reason": "review"}),
        ))
        .expect("command submits");
    assert_eq!(first.command.expected_object_version, None);
    let retry = inbox
        .submit(command(
            "command-1",
            serde_json::json!({"reason": "review"}),
        ))
        .expect("retry returns prior command");
    assert_eq!(retry, first);

    let applied = inbox
        .update_status("command-1", CommandStatus::Applied)
        .expect("status updates");
    assert_eq!(applied.status, CommandStatus::Applied);
    assert_eq!(inbox.read_all().expect("records read").len(), 2);
    assert!(inbox
        .pending_for_loop("project-1", "loop-1")
        .expect("pending commands read")
        .is_empty());
    assert_eq!(inbox.latest("command-1").expect("latest exists"), applied);
    fs::remove_file(path).expect("temporary inbox removes");
}

// STEERBOX_INBOX_PERF=1 cargo test --release --test user_command_inbox pending_for_loop_scan -- --nocapture
#[test]
fn pending_for_loop_scan() {
    use std::time::Instant;
    use steerbox::user_command_inbox::UserCommandEntry;

    fn pending(id: &str, loop_id: &str) -> UserCommandEntry {
        let mut command = command(id, serde_json::json!({}));
        command.loop_run_id = loop_id.into();
        command.requested_at = "2026-01-01T00:00:00Z".into();
        UserCommandEntry {
            updated_at: command.requested_at.clone(),
            command,
            status: CommandStatus::Pending,
        }
    }

    fn measure(case: &str, rows: usize, history: &[u8], expected: &[UserCommandEntry]) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("commands.jsonl");
        fs::write(&path, history).unwrap();
        let inbox = UserCommandInbox::open(&path);
        assert_eq!(inbox.read_all().unwrap().len(), rows);
        let scan = || inbox.pending_for_loop("project-1", "loop-1").unwrap();
        assert_eq!(scan(), expected);
        let mut samples = [std::time::Duration::ZERO; 7];
        for sample in &mut samples {
            let start = Instant::now();
            let actual = scan();
            *sample = start.elapsed();
            assert_eq!(actual, expected);
        }
        samples.sort_unstable();
        eprintln!(
            "pending_for_loop case={case} rows={rows} pending={} samples={} median={:?}",
            expected.len(),
            samples.len(),
            samples[samples.len() / 2]
        );
    }

    let sizes: &[usize] = if std::env::var("STEERBOX_INBOX_PERF").as_deref() == Ok("1") {
        &[100, 1_000, 10_000]
    } else {
        &[100]
    };
    for &rows in sizes {
        // Build JSONL once: submit/update_status would rescan every preceding row.
        let mut history = Vec::new();
        let mut append = |entry: &UserCommandEntry| {
            history.extend(serde_json::to_vec(entry).unwrap());
            history.push(b'\n');
        };
        let mut classified = pending("target-a", "loop-1");
        let mut applied = pending("target-b", "loop-1");
        let first = pending("target-c", "loop-1");
        let last = pending("target-d", "loop-1");
        let mut foreign = pending("foreign", "loop-1");
        foreign.command.project_id = "project-2".into();
        append(&classified);
        append(&applied);
        append(&first);
        append(&foreign);

        // Seven fixed rows plus one settled and one open command per three noise rows.
        for i in 0..(rows - 7) / 3 {
            let mut closed = pending(&format!("closed-{i}"), &format!("closed-loop-{i}"));
            append(&closed);
            closed.status = CommandStatus::Applied;
            append(&closed);
            append(&pending(&format!("open-{i}"), &format!("open-loop-{i}")));
        }
        applied.status = CommandStatus::Applied;
        classified.status = CommandStatus::Classified;
        append(&applied);
        append(&classified);
        append(&last);
        measure("mixed", rows, &history, &[first, classified, last]);

        // Reverse numeric IDs so sorting by command ID cannot pass as log order.
        history.clear();
        let mut expected = Vec::with_capacity(rows);
        for i in (0..rows).rev() {
            let mut entry = pending(&format!("target-{i}"), "loop-1");
            if i % 2 == 0 {
                entry.status = CommandStatus::Classified;
            }
            history.extend(serde_json::to_vec(&entry).unwrap());
            history.push(b'\n');
            expected.push(entry);
        }
        measure("all_open", rows, &history, &expected);
    }
}

fn cancel(id: &str) -> UserCommand {
    let mut request = command(id, serde_json::json!({"reason": "fixture"}));
    request.command_kind = CommandKind::Cancel;
    request.expected_object_version = Some(7);
    request
}

fn observe(
    inbox: &UserCommandInbox,
    id: &str,
) -> Result<Option<steerbox::user_command_inbox::UserCommandEntry>, UserCommandInboxError> {
    inbox.mark_cancel_waiting_for_boundary("project-1", "goal-1", "task-run-1", "loop-1", id)
}

#[test]
fn cancel_observation_keeps_original_queue_position_and_is_idempotent() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("commands.jsonl");
    let inbox = UserCommandInbox::open(&path);
    let first = inbox.submit(cancel("z")).unwrap();
    let pause = inbox
        .submit(command("pause", serde_json::json!({})))
        .unwrap();
    inbox.submit(cancel("a")).unwrap();
    let second = observe(&inbox, "a").unwrap().unwrap();
    let observed = observe(&inbox, "z").unwrap().unwrap();
    assert_eq!(observed.status, CommandStatus::Classified);
    assert_eq!(observed.command, first.command);
    let before = fs::read(&path).unwrap();
    let reopened = UserCommandInbox::open(&path);
    assert_eq!(observe(&reopened, "z").unwrap(), Some(observed.clone()));
    assert_eq!(reopened.submit(first.command).unwrap(), observed);
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(
        reopened.pending_for_loop("project-1", "loop-1").unwrap(),
        [observed, pause.clone(), second.clone()]
    );
    let applied = reopened.update_status("z", CommandStatus::Applied).unwrap();
    assert_eq!(observe(&reopened, "z").unwrap(), Some(applied));
    assert_eq!(
        reopened.pending_for_loop("project-1", "loop-1").unwrap(),
        [pause, second]
    );
    assert_eq!(reopened.read_all().unwrap().len(), 6);
}

#[test]
fn cancel_observation_requires_exact_target_kind_and_id() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("commands.jsonl");
    let inbox = UserCommandInbox::open(&path);
    assert!(observe(&inbox, "missing").unwrap().is_none());
    assert!(!path.exists());
    inbox.submit(cancel("cancel")).unwrap();
    inbox
        .submit(command("pause", serde_json::json!({})))
        .unwrap();
    let before = fs::read(&path).unwrap();
    for (project, goal, task, run) in [
        ("other", "goal-1", "task-run-1", "loop-1"),
        ("project-1", "other", "task-run-1", "loop-1"),
        ("project-1", "goal-1", "other", "loop-1"),
        ("project-1", "goal-1", "task-run-1", "other"),
    ] {
        assert!(inbox
            .mark_cancel_waiting_for_boundary(project, goal, task, run, "cancel")
            .unwrap()
            .is_none());
    }
    assert!(observe(&inbox, "pause").unwrap().is_none());
    assert!(observe(&inbox, "missing").unwrap().is_none());
    assert_eq!(fs::read(&path).unwrap(), before);
}

#[test]
fn cancel_observation_never_reopens_non_pending_statuses() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("commands.jsonl");
    let inbox = UserCommandInbox::open(&path);
    for status in [
        CommandStatus::Classified,
        CommandStatus::Applied,
        CommandStatus::Rejected,
        CommandStatus::Conflict,
        CommandStatus::Expired,
        CommandStatus::WaitingHuman,
        CommandStatus::Superseded,
    ] {
        let id = format!("{status:?}");
        inbox.submit(cancel(&id)).unwrap();
        let prior = inbox.update_status(&id, status).unwrap();
        let before = fs::read(&path).unwrap();
        assert_eq!(observe(&inbox, &id).unwrap(), Some(prior));
        assert_eq!(fs::read(&path).unwrap(), before);
    }
}

#[test]
fn cancel_observation_serializes_with_other_observers_and_application() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("commands.jsonl");
    let inbox = UserCommandInbox::open(&path);
    inbox.submit(cancel("first")).unwrap();
    let receipts = race_inbox(&path, |other, _| observe(&other, "first").unwrap().unwrap());
    assert_eq!(receipts[0].status, CommandStatus::Classified);
    assert!(receipts.iter().all(|entry| entry == &receipts[0]));
    assert_eq!(inbox.read_all().unwrap().len(), 2);

    inbox.submit(cancel("second")).unwrap();
    race_inbox(&path, |other, index| {
        if index == 0 {
            other
                .update_status("second", CommandStatus::Applied)
                .unwrap()
        } else {
            observe(&other, "second").unwrap().unwrap()
        }
    });
    assert_eq!(
        inbox.latest("second").unwrap().status,
        CommandStatus::Applied
    );
    assert!((4..=5).contains(&inbox.read_all().unwrap().len()));
}

#[test]
fn cancel_observation_does_not_append_to_malformed_or_unsealed_history() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("commands.jsonl");
    let inbox = UserCommandInbox::open(&path);
    let pending = inbox.submit(cancel("cancel")).unwrap();
    let mut bytes = serde_json::to_vec(&pending).unwrap();
    for tail in [b"".as_slice(), b"\nnot-json\n"] {
        bytes.extend_from_slice(tail);
        fs::write(&path, &bytes).unwrap();
        assert!(observe(&inbox, "cancel").is_err());
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
}

#[test]
fn pending_scan_uses_latest_global_id_and_rejects_malformed_tail() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("commands.jsonl");
    let inbox = UserCommandInbox::open(&path);
    let mut entry = inbox.submit(command("id", serde_json::json!({}))).unwrap();
    entry.command.loop_run_id = "loop-2".into();
    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(file, "{}", serde_json::to_string(&entry).unwrap()).unwrap();
    assert!(inbox
        .pending_for_loop("project-1", "loop-1")
        .unwrap()
        .is_empty());
    assert_eq!(
        inbox.pending_for_loop("project-1", "loop-2").unwrap(),
        vec![entry]
    );
    writeln!(file, "\nnot-json").unwrap();
    assert!(matches!(
        inbox.pending_for_loop("project-1", "loop-2"),
        Err(UserCommandInboxError::InvalidJson { line: 4, .. })
    ));
}

#[test]
fn single_command_operations_reject_malformed_tail_without_appending() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("commands.jsonl");
    let inbox = UserCommandInbox::open(&path);
    let original = command("id", serde_json::json!({"reason": "review"}));
    inbox.submit(original.clone()).unwrap();
    let classified = inbox
        .update_status("id", CommandStatus::Classified)
        .unwrap();
    assert_eq!(inbox.latest("id").unwrap(), classified);

    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(file, "\nnot-json").unwrap();
    drop(file);
    let before = fs::read(&path).unwrap();
    let check = |result| {
        assert!(matches!(
            result,
            Err(UserCommandInboxError::InvalidJson { line: 4, .. })
        ));
        assert_eq!(fs::read(&path).unwrap(), before);
    };
    check(inbox.latest("id"));
    check(inbox.submit(original));
    check(inbox.update_status("id", CommandStatus::Applied));
}

#[test]
fn duplicate_command_id_with_different_payload_is_rejected() {
    let path = std::env::temp_dir().join(format!(
        "steerbox-user-command-conflict-{}.jsonl",
        std::process::id()
    ));
    let _ = fs::remove_file(&path);
    let inbox = UserCommandInbox::open(&path);
    inbox
        .submit(command(
            "command-1",
            serde_json::json!({"reason": "review"}),
        ))
        .expect("command submits");
    let error = inbox
        .submit(command(
            "command-1",
            serde_json::json!({"reason": "cancel"}),
        ))
        .expect_err("different command content conflicts");
    assert!(matches!(
        error,
        UserCommandInboxError::CommandIdConflict { .. }
    ));
    fs::remove_file(path).expect("temporary inbox removes");
}

fn race_inbox<T: Send>(
    path: &std::path::Path,
    operation: impl Fn(UserCommandInbox, usize) -> T + Sync,
) -> Vec<T> {
    const WORKERS: usize = 8;
    let start = std::sync::Barrier::new(WORKERS);
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..WORKERS)
            .map(|index| {
                let inbox = UserCommandInbox::open(path);
                let start = &start;
                let operation = &operation;
                scope.spawn(move || {
                    start.wait();
                    operation(inbox, index)
                })
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .collect()
    })
}

#[test]
fn parallel_identical_submits_return_one_persisted_entry() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("commands.jsonl");
    let results = race_inbox(&path, |inbox, _| {
        inbox
            .submit(command("same", serde_json::json!({})))
            .unwrap()
    });
    let records = UserCommandInbox::open(path).read_all().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].status, CommandStatus::Pending);
    assert!(results.iter().all(|entry| entry == &records[0]));
}

#[test]
fn parallel_conflicting_submits_have_one_winner() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("commands.jsonl");
    let results = race_inbox(&path, |inbox, index| {
        inbox.submit(command("same", serde_json::json!({"writer": index})))
    });
    let records = UserCommandInbox::open(path).read_all().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
    for (index, result) in results.into_iter().enumerate() {
        match result {
            Ok(entry) => {
                assert_eq!(entry, records[0]);
                assert_eq!(entry.command.payload["writer"], index);
            }
            Err(UserCommandInboxError::CommandIdConflict { command_id }) => {
                assert_eq!(command_id, "same");
            }
            Err(error) => panic!("unexpected submit failure: {error}"),
        }
    }
}

#[test]
fn parallel_status_updates_and_retries_preserve_append_history() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("commands.jsonl");
    let inbox = UserCommandInbox::open(&path);
    let original = inbox
        .submit(command("same", serde_json::json!({})))
        .unwrap();
    let results = race_inbox(&path, |inbox, index| {
        if index % 2 == 0 {
            inbox
                .update_status("same", CommandStatus::Classified)
                .unwrap()
        } else {
            inbox.submit(original.command.clone()).unwrap()
        }
    });
    let records = inbox.read_all().unwrap();
    assert_eq!(records.len(), 1 + results.len() / 2);
    assert_eq!(records[0], original);
    assert!(records[1..].iter().all(|entry| {
        entry.command == original.command && entry.status == CommandStatus::Classified
    }));
    assert!(results.iter().all(|entry| records.contains(entry)));
}

#[test]
fn sensitive_command_payload_is_rejected_before_persistence() {
    let path = std::env::temp_dir().join(format!(
        "steerbox-user-command-sensitive-{}.jsonl",
        std::process::id()
    ));
    let _ = fs::remove_file(&path);
    let inbox = UserCommandInbox::open(&path);
    let mut unsafe_command = command("command-1", serde_json::json!({}));
    unsafe_command.payload = serde_json::json!({"access_token": "must-not-persist"});
    let error = inbox
        .submit(unsafe_command)
        .expect_err("sensitive payload is rejected");
    assert!(matches!(
        error,
        UserCommandInboxError::SensitivePayload { .. }
    ));
    assert!(!path.exists());
}

#[test]
fn command_must_bind_to_a_specific_runtime_target() {
    let error = UserCommand::new(
        "command-1",
        "operator-1",
        "project-1",
        "goal-1",
        "task-run-1",
        "",
        CommandKind::Pause,
        "corr-1",
        serde_json::json!({}),
    )
    .expect_err("unbound command is rejected");
    assert!(matches!(
        error,
        UserCommandInboxError::MissingField {
            field: "loop_run_id"
        }
    ));
}

#[test]
fn poll_returns_no_input_without_waiting_for_a_command() {
    let mut poller = CommandPoller::new(ScriptedReader::new([Ok(CommandRead::NoInput)]));

    assert_eq!(
        poller.poll().expect("poll succeeds"),
        CommandPollResult::NoInput
    );
}

#[test]
fn poll_keeps_partial_json_until_a_complete_line_arrives() {
    let expected = command("partial-1", serde_json::json!({"reason": "continue"}));
    let encoded = serde_json::to_vec(&expected).expect("command serializes");
    let split = encoded.len() / 2;
    let mut remainder = encoded[split..].to_vec();
    remainder.push(b'\n');
    let mut poller = CommandPoller::new(ScriptedReader::new([
        Ok(CommandRead::Data(encoded[..split].to_vec())),
        Ok(CommandRead::NoInput),
        Ok(CommandRead::Data(remainder)),
    ]));

    assert_eq!(
        poller.poll().expect("partial poll succeeds"),
        CommandPollResult::NoInput
    );
    assert_eq!(
        poller.poll().expect("completed poll succeeds"),
        CommandPollResult::Command(expected)
    );
}

#[test]
fn poll_rejects_unterminated_line_over_configured_limit_before_reading_again() {
    let mut poller = CommandPoller::new_with_max_line_bytes(
        ScriptedReader::new([
            Ok(CommandRead::Data(b"12345".to_vec())),
            Err(UserCommandInboxError::Io {
                message: "reader must not be called after limit breach".into(),
            }),
        ]),
        4,
    );

    assert!(matches!(
        poller.poll(),
        Err(UserCommandInboxError::InputLineTooLong { max_bytes: 4 })
    ));
}

#[test]
fn poll_rejects_complete_line_over_configured_limit() {
    let mut poller = CommandPoller::new_with_max_line_bytes(
        ScriptedReader::new([Ok(CommandRead::Data(b"12345\n".to_vec()))]),
        4,
    );

    assert!(matches!(
        poller.poll(),
        Err(UserCommandInboxError::InputLineTooLong { max_bytes: 4 })
    ));
}

#[test]
fn poll_many_limits_flood_and_preserves_command_order() {
    let commands = [
        command("flood-1", serde_json::json!({"order": 1})),
        command("flood-2", serde_json::json!({"order": 2})),
        command("flood-3", serde_json::json!({"order": 3})),
    ];
    let mut input = Vec::new();
    for command in &commands {
        input.extend(serde_json::to_vec(command).expect("command serializes"));
        input.push(b'\n');
    }
    let mut poller = CommandPoller::new(ScriptedReader::new([
        Ok(CommandRead::Data(input)),
        Ok(CommandRead::NoInput),
    ]));

    let first = poller.poll_many(2).expect("first bounded drain succeeds");
    assert_eq!(
        first
            .commands
            .iter()
            .map(|command| command.command_id.as_str())
            .collect::<Vec<_>>(),
        vec!["flood-1", "flood-2"]
    );
    assert_eq!(first.stop_reason, CommandDrainStopReason::LimitReached);

    let second = poller.poll_many(2).expect("second bounded drain succeeds");
    assert_eq!(
        second
            .commands
            .iter()
            .map(|command| command.command_id.as_str())
            .collect::<Vec<_>>(),
        vec!["flood-3"]
    );
    assert_eq!(second.stop_reason, CommandDrainStopReason::NoInput);
}

#[test]
fn poll_many_reports_no_input_and_zero_limit_without_reading() {
    let mut no_input = CommandPoller::new(ScriptedReader::new([Ok(CommandRead::NoInput)]));
    let result = no_input.poll_many(2).expect("no input drain succeeds");
    assert!(result.commands.is_empty());
    assert_eq!(result.stop_reason, CommandDrainStopReason::NoInput);

    let mut zero_limit =
        CommandPoller::new(ScriptedReader::new([Err(UserCommandInboxError::Io {
            message: "reader must not be called for zero limit".into(),
        })]));
    let result = zero_limit.poll_many(0).expect("zero limit is a no-op");
    assert!(result.commands.is_empty());
    assert_eq!(result.stop_reason, CommandDrainStopReason::LimitReached);
}

#[test]
fn poll_many_reports_eof_after_draining_available_commands() {
    let expected = command("eof-1", serde_json::json!({"reason": "done"}));
    let mut input = serde_json::to_vec(&expected).expect("command serializes");
    input.push(b'\n');
    let mut poller = CommandPoller::new(ScriptedReader::new([
        Ok(CommandRead::Data(input)),
        Ok(CommandRead::Eof),
    ]));

    let result = poller.poll_many(2).expect("eof drain succeeds");
    assert_eq!(result.commands, vec![expected]);
    assert_eq!(result.stop_reason, CommandDrainStopReason::Eof);
}

#[test]
fn runtime_tick_applies_a_bounded_batch_in_input_order() {
    let commands = [
        command("tick-1", serde_json::json!({"order": 1})),
        command("tick-2", serde_json::json!({"order": 2})),
        command("tick-3", serde_json::json!({"order": 3})),
    ];
    let mut input = Vec::new();
    for command in &commands {
        input.extend(serde_json::to_vec(command).expect("command serializes"));
        input.push(b'\n');
    }
    let mut poller = CommandPoller::new(ScriptedReader::new([
        Ok(CommandRead::Data(input)),
        Ok(CommandRead::NoInput),
    ]));
    let mut applied = Vec::new();

    let result = RuntimeTick::run(&mut poller, 2, |command| {
        applied.push(command.command_id.clone());
        Ok::<_, ()>(())
    })
    .expect("runtime tick succeeds");

    assert_eq!(applied, vec!["tick-1", "tick-2"]);
    assert_eq!(result.applied_count, 2);
    assert_eq!(result.commands.len(), 2);
    assert_eq!(result.stop_reason, CommandDrainStopReason::LimitReached);
}

#[test]
fn runtime_tick_preserves_no_input_and_eof_without_calling_callback() {
    let mut no_input = CommandPoller::new(ScriptedReader::new([Ok(CommandRead::NoInput)]));
    let no_input_result =
        RuntimeTick::run(&mut no_input, 2, |_| Ok::<_, ()>(())).expect("no input tick succeeds");
    assert!(no_input_result.commands.is_empty());
    assert_eq!(no_input_result.applied_count, 0);
    assert_eq!(no_input_result.stop_reason, CommandDrainStopReason::NoInput);

    let mut eof = CommandPoller::new(ScriptedReader::new([Ok(CommandRead::Eof)]));
    let eof_result = RuntimeTick::run(&mut eof, 2, |_| Ok::<_, ()>(())).expect("eof tick succeeds");
    assert!(eof_result.commands.is_empty());
    assert_eq!(eof_result.applied_count, 0);
    assert_eq!(eof_result.stop_reason, CommandDrainStopReason::Eof);
}

#[test]
fn runtime_tick_fails_closed_when_safe_boundary_callback_rejects() {
    let command = command("tick-rejected", serde_json::json!({}));
    let mut input = serde_json::to_vec(&command).expect("command serializes");
    input.push(b'\n');
    let mut poller = CommandPoller::new(ScriptedReader::new([Ok(CommandRead::Data(input))]));

    let error = RuntimeTick::run(&mut poller, 1, |_| Err::<(), _>("boundary blocked"))
        .expect_err("callback rejection fails the tick");
    assert!(matches!(
        error,
        RuntimeTickError::SafeBoundary {
            command_index: 0,
            command_id,
            applied_count: 0,
            source: "boundary blocked",
        } if command_id == "tick-rejected"
    ));
}

#[test]
fn runtime_tick_fails_closed_on_reader_error_without_callback() {
    let mut poller = CommandPoller::new(ScriptedReader::new([Err(UserCommandInboxError::Io {
        message: "reader failed".into(),
    })]));
    let mut callback_called = false;

    let error = RuntimeTick::run(&mut poller, 1, |_| {
        callback_called = true;
        Ok::<_, ()>(())
    })
    .expect_err("reader error fails the tick");
    assert!(!callback_called);
    assert!(
        matches!(error, RuntimeTickError::Poll(UserCommandInboxError::Io { message }) if message == "reader failed")
    );
}

#[test]
fn poll_returns_one_command_per_complete_line() {
    let first = command("line-1", serde_json::json!({"reason": "first"}));
    let second = command("line-2", serde_json::json!({"reason": "second"}));
    let mut input = serde_json::to_vec(&first).expect("first command serializes");
    input.push(b'\n');
    input.extend(serde_json::to_vec(&second).expect("second command serializes"));
    input.push(b'\n');
    let mut poller = CommandPoller::new(ScriptedReader::new([Ok(CommandRead::Data(input))]));

    assert_eq!(
        poller.poll().expect("first poll succeeds"),
        CommandPollResult::Command(first)
    );
    assert_eq!(
        poller.poll().expect("second poll succeeds"),
        CommandPollResult::Command(second)
    );
}

#[test]
fn poll_distinguishes_clean_eof_from_partial_line_at_eof() {
    let mut clean = CommandPoller::new(ScriptedReader::new([Ok(CommandRead::Eof)]));
    assert_eq!(
        clean.poll().expect("clean eof succeeds"),
        CommandPollResult::Eof
    );

    let mut partial = CommandPoller::new(ScriptedReader::new([
        Ok(CommandRead::Data(b"{\"command_id\":".to_vec())),
        Ok(CommandRead::Eof),
    ]));
    assert!(matches!(
        partial.poll(),
        Err(UserCommandInboxError::PartialLineAtEof)
    ));
}

#[test]
fn poll_reports_invalid_json_with_physical_line_number() {
    let mut poller = CommandPoller::new(ScriptedReader::new([Ok(CommandRead::Data(
        b"\nnot-json\n".to_vec(),
    ))]));

    let error = poller.poll().expect_err("invalid JSON is rejected");
    assert!(matches!(
        error,
        UserCommandInboxError::InvalidJson { line: 2, .. }
    ));
}

#[test]
fn poll_rejects_sensitive_payload_before_returning_a_command() {
    let mut value = serde_json::to_value(command("sensitive-1", serde_json::json!({})))
        .expect("command converts to JSON");
    value["payload"] = serde_json::json!({"access_token": "redacted"});
    let mut input = serde_json::to_vec(&value).expect("command serializes");
    input.push(b'\n');
    let mut poller = CommandPoller::new(ScriptedReader::new([Ok(CommandRead::Data(input))]));

    assert!(matches!(
        poller.poll(),
        Err(UserCommandInboxError::SensitivePayload { field }) if field == "access_token"
    ));
}

#[test]
fn poll_rejects_invalid_utf8_instead_of_replacing_bytes() {
    let mut poller = CommandPoller::new(ScriptedReader::new([Ok(CommandRead::Data(vec![
        0xff, b'\n',
    ]))]));

    assert!(matches!(
        poller.poll(),
        Err(UserCommandInboxError::InvalidJson { line: 1, message })
            if message.contains("UTF-8")
    ));
}
