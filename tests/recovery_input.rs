#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use steerbox::domain::{
    AttemptReason, AttemptStatus, EventEnvelope, GoalContract, LoopBudget, PlanExecutionStage,
    PlanRevision, TaskRun,
};
use steerbox::event_log::EventLog;
use steerbox::loop_controller::ReadOnlyLoopController;
use steerbox::recovery_input::{
    RecoveryInput, RecoveryInputError, RecoveryInputPaths, RecoverySource, RecoveryVerdict,
};
use steerbox::user_command_inbox::{
    CommandKind, CommandPoller, CommandStatus, ReadCommandReader, UserCommand, UserCommandInbox,
};

fn private_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

fn controller(dir: &Path) -> (ReadOnlyLoopController, RecoveryInputPaths) {
    let events = dir.join("events.jsonl");
    let controller = ReadOnlyLoopController::start(
        EventLog::open(&events).unwrap(),
        GoalContract::new(
            "goal",
            "project",
            "private objective",
            vec![],
            vec![],
            vec![],
        ),
        "loop",
        "task-run",
        LoopBudget::new(8, 5, 4, 3, 2, 2, 2, 2),
    )
    .unwrap();
    (controller, RecoveryInputPaths::events_only(events))
}

fn rewrite_record(path: &Path, edit: impl FnOnce(&mut serde_json::Value)) {
    let mut value: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    edit(&mut value);
    let mut bytes = serde_json::to_vec(&value).unwrap();
    bytes.push(b'\n');
    fs::write(path, bytes).unwrap();
}

fn control_command(id: &str, kind: CommandKind) -> UserCommand {
    UserCommand::new(
        id,
        "operator",
        "project",
        "goal",
        "task-run",
        "loop",
        kind,
        format!("corr-{id}"),
        serde_json::json!({}),
    )
    .unwrap()
}

fn write_control_history(path: &Path, events: &mut [EventEnvelope]) {
    // Keep the JSONL boundary valid so only command reconciliation is under test.
    let mut bytes = Vec::new();
    for (offset, event) in events.iter_mut().enumerate() {
        event.sequence_no = Some(offset as u64 + 1);
        serde_json::to_writer(&mut bytes, event).unwrap();
        bytes.push(b'\n');
    }
    fs::write(path, bytes).unwrap();
}

// Keep legacy receipt failures independent of interrupt ID, order and inbox checks.
fn legacy_control_history(path: &Path) -> Vec<EventEnvelope> {
    let mut events = EventLog::read_existing(path).unwrap();
    events.retain(|e| {
        !matches!(
            e.event_type.as_str(),
            "interrupt_requested" | "interrupt_applied"
        )
    });
    for event in &mut events {
        if matches!(event.event_type.as_str(), "loop_paused" | "loop_cancelled") {
            let payload = event.payload.as_object_mut().unwrap();
            payload.remove("interrupt_id");
        }
    }
    events
}

fn apply_legacy_pending(c: &mut ReadOnlyLoopController, inbox_path: &Path) {
    apply_pending(c);
    let path = inbox_path.with_file_name("events.jsonl");
    write_control_history(&path, &mut legacy_control_history(&path));
}

fn check_control_receipts(
    expected: RecoveryVerdict,
    edit: impl Fn(&mut Vec<EventEnvelope>, usize),
) {
    let controls = [
        ("cmd-1", CommandKind::Pause, "loop_paused"),
        ("cmd-2", CommandKind::Resume, "loop_resumed"),
        ("cmd-3", CommandKind::Cancel, "loop_cancelled"),
    ];
    let mut verdicts = Vec::new();
    for (index, (id, kind, transition)) in controls.into_iter().enumerate() {
        let dir = private_dir();
        let (c, paths) = controller(dir.path());
        let inbox = UserCommandInbox::open(dir.path().join("commands.jsonl"));
        let mut c = c.with_command_inbox(inbox);
        let mut input = Vec::new();
        for (command_id, command_kind, _) in controls[..=index].iter().copied() {
            let command = control_command(command_id, command_kind);
            serde_json::to_writer(&mut input, &command).unwrap();
            input.push(b'\n');
        }
        let mut poller = CommandPoller::new(ReadCommandReader::new(input.as_slice()));
        let tick = c.poll_and_apply_commands(&mut poller, index + 1).unwrap();
        assert_eq!(tick.applied_count, index + 1);

        let path = dir.path().join("events.jsonl");
        let mut events = legacy_control_history(&path);
        let receipt = events
            .iter()
            .position(|e| e.event_type == "user_command_applied" && e.payload["command_id"] == id)
            .unwrap();
        assert!(events[..receipt]
            .iter()
            .any(|e| e.event_type == transition && e.payload["command_id"] == id));
        assert_eq!(
            events[receipt].payload["command_kind"],
            serde_json::json!(kind)
        );
        edit(&mut events, receipt);

        write_control_history(&path, &mut events);
        let result = c.capture_recovery_input(&paths).unwrap().assess(&paths);
        assert!(!result.resume_authorized, "{kind:?}");
        verdicts.push((kind, result.verdict));
    }
    assert_eq!(verdicts, controls.map(|(_, kind, _)| (kind, expected)));
}

#[test]
fn paired_control_receipts_match_without_authorizing_resume() {
    check_control_receipts(RecoveryVerdict::InputsMatchOnly, |_, _| {});
}

fn check_interrupt_chain(
    case: &str,
    expected: RecoveryVerdict,
    edit: impl Fn(&mut Vec<EventEnvelope>),
) {
    for (kind, transition) in [
        (CommandKind::Pause, "loop_paused"),
        (CommandKind::Cancel, "loop_cancelled"),
        (CommandKind::Takeover, "human_takeover_requested"),
    ] {
        let dir = private_dir();
        let (c, paths) = controller(dir.path());
        let inbox = UserCommandInbox::open(dir.path().join("commands.jsonl"));
        inbox.submit(control_command("cmd", kind)).unwrap();
        let mut c = c.with_command_inbox(inbox);
        apply_pending(&mut c);
        let path = dir.path().join("events.jsonl");
        let mut events = EventLog::read_existing(&path).unwrap();
        let mut chain = events.split_off(1);
        assert_eq!(
            chain
                .iter()
                .map(|e| e.event_type.as_str())
                .collect::<Vec<_>>(),
            [
                "interrupt_requested",
                transition,
                "interrupt_applied",
                "user_command_applied"
            ]
        );
        assert_eq!(chain[0].event_id, "cmd:interrupt_requested");
        assert_eq!(chain[2].event_id, "cmd:interrupt_applied");
        if kind == CommandKind::Takeover {
            assert_eq!(chain[1].event_id, "cmd:takeover");
            assert_eq!(chain[1].payload["command_id"], "cmd");
            assert_eq!(chain[3].payload["command_kind"], "takeover");
        }
        for event in &chain[..3] {
            assert_eq!(event.payload["interrupt_id"], "cmd:interrupt");
        }
        edit(&mut chain);
        let case = format!("{kind:?}: {case}");
        // Without a transition, a paused/cancelled snapshot would itself
        // conflict, masking the interrupt verdict under test.
        if !chain.iter().any(|e| e.event_type == transition) {
            let running = private_dir();
            let (mut before, paths) = controller(running.path());
            let path = running.path().join("events.jsonl");
            let mut history = EventLog::read_existing(&path).unwrap();
            history.extend(chain);
            write_control_history(&path, &mut history);
            let input = before.capture_recovery_input(&paths).unwrap();
            assert_verdict(&case, &input, &paths, expected);
        } else {
            events.extend(chain);
            write_control_history(&path, &mut events);
            let input = c.capture_recovery_input(&paths).unwrap();
            assert_verdict(&case, &input, &paths, expected);
        }
    }
}

#[test]
fn paired_interrupts_match_without_authorizing_resume() {
    check_interrupt_chain("complete", RecoveryVerdict::InputsMatchOnly, |_| {});
    check_interrupt_chain(
        "marked receipt",
        RecoveryVerdict::InputsMatchOnly,
        |chain| {
            chain[3].payload["interrupt_id"] = "cmd:interrupt".into();
        },
    );
    check_interrupt_chain("namespaced", RecoveryVerdict::InputsMatchOnly, |chain| {
        for event in chain {
            event.event_id = format!("@loop:loop:{}", event.event_id);
        }
    });
}

#[test]
fn unfinished_interrupt_prefixes_leave_a_pending_audit() {
    for len in 1..=3 {
        let case = format!("prefix {len}");
        check_interrupt_chain(&case, RecoveryVerdict::PendingAudit, |chain| {
            chain.truncate(len);
        });
    }
}

fn check_interrupt_conflict(case: &str, edit: impl Fn(&mut Vec<EventEnvelope>)) {
    check_interrupt_chain(case, RecoveryVerdict::InconsistentState, edit);
}

#[test]
fn interrupt_requested_at_must_be_null_or_canonical_without_inbox() {
    use serde_json::json;
    use RecoveryVerdict::{InconsistentState, InputsMatchOnly};

    for (at, expected) in [
        (None, InconsistentState),
        (Some(json!(false)), InconsistentState),
        (Some(json!("not-a-time")), InconsistentState),
        (Some(json!("2026-01-02T03:04:05Z")), InconsistentState),
        (Some(json!(null)), InputsMatchOnly),
        (Some(json!("2026-01-02T03:04:05+05:30")), InputsMatchOnly),
    ] {
        check_interrupt_chain(&format!("requested_at {at:?}"), expected, |chain| {
            // Keep both payloads in sync so a mismatch cannot mask invalid input.
            for index in [0, 2] {
                let payload = chain[index].payload.as_object_mut().unwrap();
                if let Some(value) = &at {
                    payload.insert("requested_at".into(), value.clone());
                } else {
                    payload.remove("requested_at");
                }
            }
        });
    }
    check_interrupt_conflict("request prefix missing requested_at", |chain| {
        chain.truncate(1);
        let payload = chain[0].payload.as_object_mut().unwrap();
        payload.remove("requested_at");
    });
}

#[test]
fn unmarked_side_effect_uncertain_is_not_an_interrupt_receipt() {
    check_interrupt_chain(
        "ordinary effect",
        RecoveryVerdict::InputsMatchOnly,
        |chain| {
            let mut effect = chain[0].clone();
            effect.event_type = "side_effect_uncertain".into();
            effect.event_id = "step:side_effect_uncertain".into();
            effect.payload = serde_json::json!({"side_effect_status": "uncertain"});
            chain.insert(0, effect);
        },
    );
}

#[test]
fn missing_interrupt_events_with_applied_receipt_are_inconsistent() {
    for index in 0..3 {
        check_interrupt_conflict(&format!("missing {index}"), |chain| {
            chain.remove(index);
        });
    }
    check_interrupt_conflict("marked transition only", |chain| {
        chain.remove(2);
        chain.remove(0);
    });
    check_interrupt_conflict("missing marker", |chain| {
        let payload = chain[1].payload.as_object_mut().unwrap();
        payload.remove("interrupt_id");
    });
}

#[test]
fn orphan_interrupt_applied_is_inconsistent() {
    check_interrupt_conflict("orphan applied", |chain| {
        chain.retain(|e| e.event_type == "interrupt_applied");
    });
}

#[test]
fn mismatched_interrupt_ids_are_inconsistent() {
    for index in 0..4 {
        check_interrupt_conflict(&format!("wrong interrupt ID {index}"), |chain| {
            chain[index].payload["interrupt_id"] = "other:interrupt".into();
        });
    }
    check_interrupt_conflict("null receipt interrupt ID", |chain| {
        chain[3].payload["interrupt_id"] = serde_json::Value::Null;
    });
    check_interrupt_conflict("wrong transition event ID", |chain| {
        chain[1].event_id = "cmd:other".into();
    });
    check_interrupt_conflict("wrong transition aggregate", |chain| {
        chain[1].aggregate_id = "other-loop".into();
    });
    for index in [0, 2] {
        check_interrupt_conflict(&format!("wrong event ID {index}"), |chain| {
            chain[index].event_id = format!("other:{}", chain[index].event_type);
        });
    }
}

#[test]
fn reordered_interrupt_events_are_inconsistent() {
    for (a, b) in [(0, 1), (0, 2), (1, 2), (2, 3)] {
        check_interrupt_conflict(&format!("swap {a} and {b}"), |chain| {
            chain.swap(a, b);
        });
    }
}

#[test]
fn duplicate_interrupt_events_with_distinct_event_ids_are_inconsistent() {
    for index in [0, 2] {
        check_interrupt_conflict(&format!("duplicate {index}"), |chain| {
            // Distinct stored IDs avoid a decode error before reconciliation.
            let mut duplicate = chain[index].clone();
            duplicate.event_id = format!("@loop:loop:{}", duplicate.event_id);
            chain.insert(index + 1, duplicate);
        });
    }
}

fn check_command_inbox(
    case: &str,
    expected: RecoveryVerdict,
    prepare: impl FnOnce(&mut ReadOnlyLoopController, &UserCommandInbox, &Path),
) {
    let dir = private_dir();
    let (c, paths) = controller(dir.path());
    let inbox_path = dir.path().join("commands.jsonl");
    let inbox = UserCommandInbox::open(&inbox_path);
    let paths = paths.with_source(RecoverySource::Commands, &inbox_path);
    let mut c = c.with_command_inbox(inbox.clone());
    prepare(&mut c, &inbox, &inbox_path);

    let input = c.capture_recovery_input(&paths).unwrap();
    assert_verdict(case, &input, &paths, expected);
}

fn assert_verdict(
    case: &str,
    input: &RecoveryInput,
    paths: &RecoveryInputPaths,
    expected: RecoveryVerdict,
) {
    let result = input.assess(paths);
    assert!(!result.resume_authorized, "{case}");
    assert_eq!(result.verdict, expected, "{case}");
}

fn apply_pending(c: &mut ReadOnlyLoopController) {
    let mut poller = CommandPoller::new(ReadCommandReader::new(&b""[..]));
    c.poll_and_apply_commands(&mut poller, 1).unwrap();
}

#[test]
fn takeover_receipts_match_the_prior_status_and_version_until_cancelled() {
    use steerbox::domain::LoopStatus::{Cancelled, Paused};
    use CommandKind::{Cancel, Pause, Resume, Takeover};
    use CommandStatus::{Applied, Rejected};
    use RecoveryVerdict::{InconsistentState, InputsMatchOnly};

    for paused in [false, true] {
        let dir = private_dir();
        let (c, paths) = controller(dir.path());
        let path = dir.path().join("events.jsonl");
        let commands = dir.path().join("commands.jsonl");
        let paths = paths.with_source(RecoverySource::Commands, &commands);
        let inbox = UserCommandInbox::open(&commands);
        let mut c = c.with_command_inbox(inbox.clone());
        let mut version = 1;
        if paused {
            inbox.submit(control_command("pause", Pause)).unwrap();
            apply_pending(&mut c);
            version += 1;
        }
        for (id, kind, status) in [
            ("take", Takeover, Applied),
            ("resume", Resume, Rejected),
            ("again", Takeover, Rejected),
            ("cancel", Cancel, Applied),
            ("terminal", Takeover, Rejected),
        ] {
            let mut command = control_command(id, kind);
            command.expected_object_version = Some(version);
            inbox.submit(command).unwrap();
            apply_pending(&mut c);
            assert_eq!(inbox.latest(id).unwrap().status, status, "{id}");
            if status == Applied {
                version += 1;
            }
            let input = c.capture_recovery_input(&paths).unwrap();
            let run = input.state().loop_run();
            assert_eq!(run.object_version, version, "{id}");
            let cancelled = matches!(id, "cancel" | "terminal");
            assert_eq!(run.status, if cancelled { Cancelled } else { Paused });
            assert_verdict(id, &input, &paths, InputsMatchOnly);
        }

        let history = EventLog::read_existing(&path).unwrap();
        let active = "manual takeover active";
        let invalid = "invalid loop transition";
        for (id, reason, forged) in [
            ("resume", active, invalid),
            ("again", active, invalid),
            ("terminal", invalid, active),
        ] {
            let mut events = history.clone();
            let receipt_id = format!("{id}:rejected");
            let receipt = events
                .iter_mut()
                .find(|e| e.event_id == receipt_id)
                .unwrap();
            assert_eq!(receipt.payload["reason"], reason);
            receipt.payload["reason"] = forged.into();
            write_control_history(&path, &mut events);
            let input = c.capture_recovery_input(&paths).unwrap();
            assert_verdict(id, &input, &paths, InconsistentState);
        }
    }
}

#[test]
fn legacy_unsupported_takeover_rejections_still_match() {
    for terminal in [false, true] {
        check_command_inbox(
            "legacy takeover",
            RecoveryVerdict::InputsMatchOnly,
            |c, inbox, path| {
                if terminal {
                    c.complete().unwrap();
                }
                inbox
                    .submit(control_command("old", CommandKind::Takeover))
                    .unwrap();
                inbox.update_status("old", CommandStatus::Rejected).unwrap();
                let path = path.with_file_name("events.jsonl");
                let mut events = EventLog::read_existing(&path).unwrap();
                let mut receipt = events.last().unwrap().clone();
                receipt.event_id = "old:rejected".into();
                receipt.event_type = "user_command_rejected".into();
                receipt.payload = serde_json::json!({
                    "command_id": "old",
                    "reason": "command kind is not implemented at this safe boundary"
                });
                events.push(receipt);
                write_control_history(&path, &mut events);
            },
        );
    }
}

#[test]
fn takeover_cannot_use_a_legacy_pair_or_resume_without_inbox() {
    use CommandKind::{Pause, Resume, Takeover};
    use RecoveryVerdict::{InconsistentState, InputsMatchOnly};

    let dir = private_dir();
    let (c, paths) = controller(dir.path());
    let path = dir.path().join("events.jsonl");
    let inbox = UserCommandInbox::open(dir.path().join("commands.jsonl"));
    let mut c = c.with_command_inbox(inbox.clone());
    inbox.submit(control_command("take", Takeover)).unwrap();
    apply_pending(&mut c);
    let mut events = EventLog::read_existing(&path).unwrap();
    let mut legacy = legacy_control_history(&path);
    assert_eq!(legacy[1].event_type, "human_takeover_requested");
    let payload = legacy[1].payload.as_object_mut().unwrap();
    payload.remove("interrupt_id");
    write_control_history(&path, &mut legacy);
    let input = c.capture_recovery_input(&paths).unwrap();
    assert_verdict("unmarked pair", &input, &paths, InconsistentState);

    // A second request alone must conflict before a duplicate transition exists.
    let mut duplicate = events[1].clone();
    duplicate.event_id = "again:interrupt_requested".into();
    duplicate.payload["command_id"] = "again".into();
    duplicate.payload["interrupt_id"] = "again:interrupt".into();
    events.push(duplicate);
    write_control_history(&path, &mut events);
    let input = c.capture_recovery_input(&paths).unwrap();
    assert_verdict("duplicate request", &input, &paths, InconsistentState);
    events.pop();

    // Replace a real pause with takeover, keeping the resumed snapshot and version.
    let running = private_dir();
    let (c, paths) = controller(running.path());
    let path = running.path().join("events.jsonl");
    let inbox = UserCommandInbox::open(running.path().join("commands.jsonl"));
    let mut c = c.with_command_inbox(inbox.clone());
    for (id, kind) in [("pause", Pause), ("resume", Resume)] {
        inbox.submit(control_command(id, kind)).unwrap();
        apply_pending(&mut c);
    }
    let input = c.capture_recovery_input(&paths).unwrap();
    assert_verdict("ordinary resume", &input, &paths, InputsMatchOnly);
    let history = EventLog::read_existing(&path).unwrap();
    events.extend_from_slice(&history[history.len() - 2..]);
    write_control_history(&path, &mut events);
    let input = c.capture_recovery_input(&paths).unwrap();
    assert_verdict("forged resume", &input, &paths, InconsistentState);
}

#[test]
fn controller_receipts_match_latest_inbox_status_and_ignore_other_loop_pending() {
    let expected = RecoveryVerdict::InputsMatchOnly;
    check_command_inbox("controller receipts", expected, |c, inbox, _| {
        let mut other = control_command("other", CommandKind::Pause);
        other.loop_run_id = "other-loop".into();
        inbox.submit(other).unwrap();
        inbox
            .submit(control_command("resume", CommandKind::Resume))
            .unwrap();
        let mut conflict = control_command("conflict", CommandKind::Pause);
        conflict.expected_object_version = Some(u64::MAX);
        inbox.submit(conflict).unwrap();
        inbox
            .submit(control_command("pause", CommandKind::Pause))
            .unwrap();
        apply_pending(c);

        for (id, status) in [
            ("other", CommandStatus::Pending),
            ("resume", CommandStatus::Rejected),
            ("conflict", CommandStatus::Conflict),
            ("pause", CommandStatus::Applied),
        ] {
            assert_eq!(inbox.latest(id).unwrap().status, status, "{id}");
        }
    });
}

#[test]
fn inbox_without_command_events_requires_a_pending_audit() {
    for (case, applied) in [("pending only", false), ("applied without receipt", true)] {
        check_command_inbox(case, RecoveryVerdict::PendingAudit, |_, inbox, _| {
            inbox
                .submit(control_command("pause", CommandKind::Pause))
                .unwrap();
            if applied {
                inbox
                    .update_status("pause", CommandStatus::Applied)
                    .unwrap();
            }
        });
    }
}

#[test]
fn applied_receipt_requires_matching_inbox_command_status_and_actor() {
    for (case, counterpart) in [
        ("missing command", None),
        ("wrong status", Some(("operator", CommandStatus::Rejected))),
        ("wrong actor", Some(("other", CommandStatus::Applied))),
    ] {
        let expected = RecoveryVerdict::InconsistentState;
        check_command_inbox(case, expected, |c, inbox, path| {
            let mut command = control_command("pause", CommandKind::Pause);
            inbox.submit(command.clone()).unwrap();
            apply_legacy_pending(c, path);
            assert_eq!(
                inbox.latest("pause").unwrap().status,
                CommandStatus::Applied
            );

            // Leave the legacy receipt intact and rebuild only the synthetic inbox.
            fs::write(path, b"").unwrap();
            if let Some((actor, status)) = counterpart {
                command.actor_ref = actor.into();
                inbox.submit(command).unwrap();
                inbox.update_status("pause", status).unwrap();
            } else {
                let mut other = control_command("other", CommandKind::Pause);
                other.loop_run_id = "other-loop".into();
                inbox.submit(other).unwrap();
            }
        });
    }
}

#[test]
fn command_source_round_trip_preserves_legacy_schema_and_excludes_command_body() {
    let dir = private_dir();
    let (c, legacy) = controller(dir.path());
    let inbox_path = dir.path().join("commands.jsonl");
    let configured = legacy
        .clone()
        .with_source(RecoverySource::Commands, &inbox_path);
    let inbox = UserCommandInbox::open(&inbox_path);
    let mut command = control_command("pause", CommandKind::Pause);
    let body = "synthetic-command-body-only-in-inbox";
    command.payload = serde_json::json!({"text": body});
    inbox.submit(command).unwrap();
    assert!(fs::read_to_string(&inbox_path).unwrap().contains(body));
    let mut c = c.with_command_inbox(inbox);

    for (version, paths, changed, verdict) in [
        (1, &legacy, &configured, RecoveryVerdict::InputsMatchOnly),
        (2, &configured, &legacy, RecoveryVerdict::PendingAudit),
    ] {
        let saved = dir.path().join(format!("v{version}.json"));
        let copy = dir.path().join(format!("v{version}-copy.json"));
        let input = c.capture_recovery_input(paths).unwrap();
        input.persist_new(&saved, paths).unwrap();
        let raw = fs::read_to_string(&saved).unwrap();
        assert!(!raw.contains(body));
        let record: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(record["schema_version"], version);
        let sources = record["sources"].as_array().unwrap();
        if version == 1 {
            assert_eq!(sources.len(), 7);
            assert!(sources.iter().all(|source| source["kind"] != "commands"));
        } else {
            assert_eq!(sources.len(), 8);
            assert_eq!(sources[7]["kind"], "commands");
            assert_eq!(sources[7]["content"]["presence"], "present");
            assert_eq!(sources[7]["content"]["records"], 1);
        }

        let loaded = RecoveryInput::load(&saved).unwrap();
        assert_verdict(
            "changed configuration",
            &loaded,
            changed,
            RecoveryVerdict::SourcesChanged,
        );
        assert_eq!(
            loaded.persist_new(&copy, changed),
            Err(RecoveryInputError::SourcesChanged)
        );
        assert!(!copy.exists());
        loaded.persist_new(&copy, paths).unwrap();
        let copied: serde_json::Value = serde_json::from_slice(&fs::read(&copy).unwrap()).unwrap();
        assert_eq!(copied, record);
        let reloaded = RecoveryInput::load(&copy).unwrap();
        assert_verdict("same configuration", &reloaded, paths, verdict);
    }
}

#[test]
fn configured_command_source_requires_the_bound_inbox_and_distinguishes_missing_from_empty() {
    let dir = private_dir();
    let (mut c, paths) = controller(dir.path());
    let inbox_path = dir.path().join("commands.jsonl");
    let paths = paths.with_source(RecoverySource::Commands, &inbox_path);
    assert_eq!(
        c.capture_recovery_input(&paths).unwrap_err(),
        RecoveryInputError::InvalidRecord
    );
    let mut c = c.with_command_inbox(UserCommandInbox::open(&inbox_path));
    let wrong = paths
        .clone()
        .with_source(RecoverySource::Commands, dir.path().join("other.jsonl"));
    assert_eq!(
        c.capture_recovery_input(&wrong).unwrap_err(),
        RecoveryInputError::InvalidRecord
    );

    let missing = c.capture_recovery_input(&paths).unwrap();
    assert_eq!(
        missing.persist_new(&inbox_path, &paths),
        Err(RecoveryInputError::UnsafeOrUnavailable)
    );
    assert!(!inbox_path.exists());
    let saved = dir.path().join("missing.json");
    missing.persist_new(&saved, &paths).unwrap();
    let loaded = RecoveryInput::load(&saved).unwrap();
    assert_verdict(
        "missing",
        &loaded,
        &paths,
        RecoveryVerdict::SourcesUnavailable,
    );
    fs::write(&inbox_path, []).unwrap();
    assert_verdict("created", &loaded, &paths, RecoveryVerdict::SourcesChanged);
    let empty = c.capture_recovery_input(&paths).unwrap();
    assert_verdict("empty", &empty, &paths, RecoveryVerdict::InputsMatchOnly);
    let preflight = empty.preflight_resume(&paths);
    assert_eq!(
        preflight.assessment.verdict,
        RecoveryVerdict::InputsMatchOnly
    );
    assert!(preflight
        .requested_unconfigured_sources
        .contains(&RecoverySource::Approvals));
    assert!(preflight
        .saved_unconfigured_sources
        .contains(&RecoverySource::Approvals));
    assert!(!preflight.runtime_ownership_verified);
    assert!(!preflight.resume_authorized);
    fs::write(&inbox_path, b"broken\n").unwrap();
    let changed = empty.preflight_resume(&paths);
    assert_eq!(changed.assessment.verdict, RecoveryVerdict::InvalidSources);
    assert!(!changed.resume_authorized);
}

#[test]
fn approval_source_requires_a_matching_store_and_does_not_create_missing_history() {
    use steerbox::approval_contract::ApprovalStore;

    let dir = private_dir();
    let (mut c, paths) = controller(dir.path());
    let path = dir.path().join("approvals.jsonl");
    let paths = paths.with_source(RecoverySource::Approvals, &path);
    assert_eq!(
        c.capture_recovery_input(&paths).unwrap_err(),
        RecoveryInputError::InvalidRecord
    );
    let mut c = c.with_approval_store(ApprovalStore::open(&path));
    let wrong = paths
        .clone()
        .with_source(RecoverySource::Approvals, dir.path().join("other.jsonl"));
    assert_eq!(
        c.capture_recovery_input(&wrong).unwrap_err(),
        RecoveryInputError::InvalidRecord
    );

    // ApprovalStore::open creates an empty ledger; simulate its loss after binding.
    assert_eq!(fs::metadata(&path).unwrap().len(), 0);
    fs::remove_file(&path).unwrap();
    assert!(!path.exists());
    let missing = c.capture_recovery_input(&paths).unwrap();
    assert_verdict(
        "missing approvals",
        &missing,
        &paths,
        RecoveryVerdict::SourcesUnavailable,
    );
    assert!(!path.exists());
    fs::write(&path, []).unwrap();
    assert_verdict("created", &missing, &paths, RecoveryVerdict::SourcesChanged);
    let empty = c.capture_recovery_input(&paths).unwrap();
    assert_verdict("empty", &empty, &paths, RecoveryVerdict::InputsMatchOnly);
}

fn approval_request() -> steerbox::approval_contract::ApprovalRequest {
    use chrono::{Duration, Utc};
    use steerbox::approval_contract::ApprovalRequest;

    let now = Utc::now();
    ApprovalRequest::at(
        "approval-1",
        "project",
        "loop",
        "task-run",
        "read_file",
        "tool-call-registration",
        "metadata_only",
        "synthetic approval summary",
        now,
        now + Duration::minutes(15),
    )
    .unwrap()
}

fn consumed_approval_store(path: &Path) -> steerbox::approval_contract::ApprovalStore {
    use steerbox::approval_contract::{ApprovalDecision, ApprovalScope, ApprovalStore};

    let store = ApprovalStore::open(path);
    let request = approval_request();
    store.submit(request.clone()).unwrap();
    store
        .resolve(
            &request.request_id,
            ApprovalDecision::Approve(ApprovalScope::Once),
        )
        .unwrap();
    assert!(store.consume(&request).unwrap());
    store
}

mod reject_action {
    use super::*;
    use serde_json::json;
    use steerbox::approval_contract::{ApprovalDecision, ApprovalStore};
    use steerbox::domain::LoopStatus::{Paused, Running};
    use RecoveryVerdict::{AuditReconciliationRequired, InconsistentState, PendingAudit};

    fn rejected(root: &Path, paused: bool) -> (ReadOnlyLoopController, RecoveryInputPaths) {
        let (c, paths) = controller(root);
        let commands = root.join("commands.jsonl");
        let approvals = root.join("approvals.jsonl");
        let inbox = UserCommandInbox::open(&commands);
        let store = ApprovalStore::open(&approvals);
        store.submit(approval_request()).unwrap();
        let mut c = c
            .with_command_inbox(inbox.clone())
            .with_approval_store(store);
        if paused {
            inbox
                .submit(control_command("pause", CommandKind::Pause))
                .unwrap();
            apply_pending(&mut c);
        }
        let mut command = control_command("deny", CommandKind::RejectAction);
        command.payload = json!({"approval_request_id": "approval-1"});
        let version = if paused { 2 } else { 1 };
        command.expected_object_version = Some(version);
        inbox.submit(command).unwrap();
        apply_pending(&mut c);
        assert_eq!(inbox.latest("deny").unwrap().status, CommandStatus::Applied);
        let paths = paths
            .with_source(RecoverySource::Commands, commands)
            .with_source(RecoverySource::Approvals, approvals);
        let input = c.capture_recovery_input(&paths).unwrap();
        assert_eq!(input.state().loop_run().object_version, version);
        assert_eq!(
            input.state().loop_run().status,
            if paused { Paused } else { Running }
        );
        assert_verdict("complete", &input, &paths, AuditReconciliationRequired);
        (c, paths)
    }

    #[test]
    fn approval_source_is_required_even_with_a_matching_inbox() {
        let dir = private_dir();
        let root = dir.path();
        let (mut c, paths) = rejected(root, true);
        let omitted = RecoveryInputPaths::events_only(root.join("events.jsonl"))
            .with_source(RecoverySource::Commands, root.join("commands.jsonl"));
        let input = c.capture_recovery_input(&omitted).unwrap();
        assert_verdict("omitted", &input, &omitted, PendingAudit);
        let ledger = root.join("approvals.jsonl");
        fs::remove_file(&ledger).unwrap();
        let input = c.capture_recovery_input(&paths).unwrap();
        assert_verdict(
            "missing",
            &input,
            &paths,
            RecoveryVerdict::SourcesUnavailable,
        );
        fs::write(&ledger, []).unwrap();
        let input = c.capture_recovery_input(&paths).unwrap();
        assert_verdict("empty", &input, &paths, InconsistentState);
    }

    #[test]
    fn approval_must_be_rejected_for_this_project_loop_and_task() {
        let dir = private_dir();
        let (mut c, paths) = rejected(dir.path(), false);
        for case in ["project", "session", "task", "pending", "class", "expired"] {
            let path = dir.path().join(format!("{case}.jsonl"));
            let store = ApprovalStore::open(&path);
            let mut request = approval_request();
            match case {
                "project" => request.project_id = "other".into(),
                "session" => request.session_id = "other".into(),
                "task" => request.task_run_id = "other".into(),
                "class" => request.data_class = "other".into(),
                "expired" => {
                    request.created_at -= chrono::Duration::hours(1);
                    request.expires_at -= chrono::Duration::hours(1);
                }
                _ => {}
            }
            store.submit(request).unwrap();
            if case != "pending" {
                store
                    .resolve("approval-1", ApprovalDecision::Reject)
                    .unwrap();
            }
            c = c.with_approval_store(store);
            let paths = paths.clone().with_source(RecoverySource::Approvals, path);
            let input = c.capture_recovery_input(&paths).unwrap();
            assert_verdict(case, &input, &paths, InconsistentState);
        }
    }

    #[test]
    fn inbox_must_name_only_the_exact_approval_at_the_prior_version() {
        let dir = private_dir();
        let (mut c, paths) = rejected(dir.path(), false);
        let original = UserCommandInbox::open(dir.path().join("commands.jsonl"))
            .latest("deny")
            .unwrap()
            .command;
        for case in ["other", "extra", "version"] {
            let mut command = original.clone();
            match case {
                "other" => command.payload["approval_request_id"] = "other".into(),
                "extra" => command.payload["extra"] = true.into(),
                _ => command.expected_object_version = Some(2),
            }
            let path = dir.path().join(format!("{case}.jsonl"));
            let inbox = UserCommandInbox::open(&path);
            inbox.submit(command).unwrap();
            inbox.update_status("deny", CommandStatus::Applied).unwrap();
            c = c.with_command_inbox(inbox);
            let paths = paths.clone().with_source(RecoverySource::Commands, path);
            let input = c.capture_recovery_input(&paths).unwrap();
            assert_verdict(case, &input, &paths, InconsistentState);
        }
    }

    #[test]
    fn chain_requires_one_ordered_rejection_per_approval_without_inbox() {
        let dir = private_dir();
        let (mut c, _) = rejected(dir.path(), false);
        let path = dir.path().join("events.jsonl");
        let paths = RecoveryInputPaths::events_only(&path).with_source(
            RecoverySource::Approvals,
            dir.path().join("approvals.jsonl"),
        );
        let mut start = EventLog::read_existing(&path).unwrap();
        let chain = start.split_off(1);
        assert_eq!(chain.len(), 4);
        assert_eq!(chain[1].event_type, "action_rejected");
        let mut check = |case: &str, events: &[EventEnvelope], expected| {
            let mut history = start.clone();
            history.extend_from_slice(events);
            write_control_history(&path, &mut history);
            let input = c.capture_recovery_input(&paths).unwrap();
            assert_verdict(case, &input, &paths, expected);
        };
        check("complete", &chain, AuditReconciliationRequired);
        for i in 0..3 {
            check("prefix", &chain[..=i], PendingAudit);
            let mut broken = chain.clone();
            broken.remove(i);
            check("missing", &broken, InconsistentState);
            let mut broken = chain.clone();
            broken.swap(i, i + 1);
            check("order", &broken, InconsistentState);
            let mut broken = chain.clone();
            broken[i].payload["approval_request_id"] = "other".into();
            check("approval", &broken, InconsistentState);
        }
        // Both interrupt snapshots agree; the action still matches the ledger.
        let mut mismatched = chain.clone();
        for i in [0, 2] {
            mismatched[i].payload["approval_request_id"] = "other".into();
        }
        check("action vs interrupt", &mismatched, InconsistentState);
        let mut legacy = vec![chain[1].clone(), chain[3].clone()];
        legacy[0]
            .payload
            .as_object_mut()
            .unwrap()
            .remove("interrupt_id");
        check("legacy pair", &legacy, InconsistentState);
        let mut wrong = chain.clone();
        wrong[1].event_id = "deny:other".into();
        check("local id", &wrong, InconsistentState);
        let mut duplicate = chain.clone();
        for event in &mut duplicate {
            let suffix = event.event_id.strip_prefix("deny:").unwrap();
            event.event_id = format!("second:{suffix}");
            event.payload["command_id"] = "second".into();
            if event.payload.get("interrupt_id").is_some() {
                event.payload["interrupt_id"] = "second:interrupt".into();
            }
        }
        check("second alone", &duplicate, AuditReconciliationRequired);
        check("reuse", &[chain, duplicate].concat(), InconsistentState);
    }

    #[test]
    fn uncertain_rejection_waits_for_a_human_with_the_same_reference() {
        let dir = private_dir();
        let (mut c, _) = rejected(dir.path(), false);
        let path = dir.path().join("events.jsonl");
        let paths = RecoveryInputPaths::events_only(&path);
        let mut events = EventLog::read_existing(&path).unwrap();
        events.truncate(2);
        events[1].payload["safe_boundary"] = "human_required".into();
        events[1].payload["side_effect_state"] = "side_effect_uncertain".into();
        let mut waiting = events[1].clone();
        waiting.event_type = "side_effect_uncertain".into();
        waiting.event_id = "deny:side_effect_uncertain".into();
        waiting.payload["status"] = "waiting_human".into();
        events.push(waiting);
        for (target, expected) in [("approval-1", PendingAudit), ("other", InconsistentState)] {
            events[2].payload["approval_request_id"] = target.into();
            write_control_history(&path, &mut events);
            let input = c.capture_recovery_input(&paths).unwrap();
            assert_verdict(target, &input, &paths, expected);
        }
    }

    #[test]
    fn unavailable_target_has_only_a_fixed_rejection_receipt() {
        for forged in [false, true] {
            let expected = if forged {
                InconsistentState
            } else {
                RecoveryVerdict::InputsMatchOnly
            };
            check_command_inbox("unavailable", expected, |c, inbox, path| {
                let mut command = control_command("deny", CommandKind::RejectAction);
                command.payload = json!({"approval_request_id": "approval-1"});
                inbox.submit(command).unwrap();
                apply_pending(c);
                let path = path.with_file_name("events.jsonl");
                let mut events = EventLog::read_existing(&path).unwrap();
                assert_eq!(events.len(), 2);
                assert_eq!(events[1].event_type, "user_command_rejected");
                assert_eq!(
                    events[1].payload["reason"],
                    "action rejection target unavailable"
                );
                if forged {
                    events[1].payload["reason"] = "invalid loop transition".into();
                    write_control_history(&path, &mut events);
                }
            });
        }
    }
}

#[test]
fn approval_source_round_trips_v3_without_commands_or_approval_body() {
    let dir = private_dir();
    let (c, legacy) = controller(dir.path());
    let path = dir.path().join("approvals.jsonl");
    let mut c = c.with_approval_store(consumed_approval_store(&path));
    let paths = legacy.clone().with_source(RecoverySource::Approvals, &path);
    let saved = dir.path().join("v3.json");
    let input = c.capture_recovery_input(&paths).unwrap();
    input.persist_new(&saved, &paths).unwrap();
    let raw = fs::read_to_string(&saved).unwrap();
    assert!(!raw.contains("synthetic approval summary"));
    let record: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(record["schema_version"], 3);
    let sources = record["sources"].as_array().unwrap();
    assert_eq!(sources.len(), 9);
    assert_eq!(sources[7]["kind"], "commands");
    assert_eq!(sources[7]["content"]["presence"], "unconfigured");
    assert_eq!(sources[8]["kind"], "approvals");
    assert_eq!(sources[8]["content"]["presence"], "present");
    assert_eq!(sources[8]["content"]["records"], 3);

    let loaded = RecoveryInput::load(&saved).unwrap();
    assert_verdict(
        "approval history",
        &loaded,
        &paths,
        RecoveryVerdict::AuditReconciliationRequired,
    );
    assert_verdict("omitted", &loaded, &legacy, RecoveryVerdict::SourcesChanged);
    rewrite_record(&saved, |record| {
        record["sources"][8]["content"] = serde_json::json!({"presence": "unconfigured"});
    });
    assert_eq!(
        RecoveryInput::load(&saved).unwrap_err(),
        RecoveryInputError::InvalidRecord
    );
}

#[test]
fn approval_source_rejects_forged_initial_consumption_and_skipped_approval() {
    let dir = private_dir();
    let (c, paths) = controller(dir.path());
    let path = dir.path().join("approvals.jsonl");
    let mut c = c.with_approval_store(consumed_approval_store(&path));
    let paths = paths.with_source(RecoverySource::Approvals, &path);
    let input = c.capture_recovery_input(&paths).unwrap();
    let history = fs::read_to_string(&path).unwrap();
    let rows: Vec<_> = history.split_inclusive('\n').collect();
    assert_eq!(rows.len(), 3);
    for (case, invalid) in [
        ("initial consumed", rows[2].to_owned()),
        ("pending to consumed", format!("{}{}", rows[0], rows[2])),
    ] {
        fs::write(&path, invalid).unwrap();
        assert_eq!(
            c.capture_recovery_input(&paths).unwrap_err(),
            RecoveryInputError::InvalidRecord,
            "{case}"
        );
        assert_verdict(case, &input, &paths, RecoveryVerdict::InvalidSources);
    }
}

#[test]
fn repeated_inbox_status_does_not_duplicate_the_transition() {
    for (status, expected) in [
        (CommandStatus::Classified, RecoveryVerdict::PendingAudit),
        (CommandStatus::Applied, RecoveryVerdict::InputsMatchOnly),
    ] {
        let case = format!("duplicate {status:?}");
        check_command_inbox(&case, expected, |c, inbox, _| {
            inbox
                .submit(control_command("pause", CommandKind::Pause))
                .unwrap();
            if status == CommandStatus::Applied {
                apply_pending(c);
            } else {
                inbox.update_status("pause", status).unwrap();
            }
            assert_eq!(inbox.latest("pause").unwrap().status, status);
            inbox.update_status("pause", status).unwrap();
        });
    }
}

#[test]
fn receipts_must_fit_the_prior_loop_status_and_version() {
    for (case, kind) in [
        ("rejection", CommandKind::Resume),
        ("version", CommandKind::Pause),
    ] {
        check_command_inbox(
            case,
            RecoveryVerdict::InconsistentState,
            |c, inbox, path| {
                let mut command = control_command("control", kind);
                inbox.submit(command.clone()).unwrap();
                apply_legacy_pending(c, path);
                let status = inbox.latest("control").unwrap().status;
                if kind == CommandKind::Resume {
                    assert_eq!(status, CommandStatus::Rejected);
                    command.command_kind = CommandKind::Pause;
                } else {
                    assert_eq!(status, CommandStatus::Applied);
                    command.expected_object_version = Some(99);
                }
                fs::write(path, []).unwrap();
                inbox.submit(command).unwrap();
                inbox.update_status("control", status).unwrap();
            },
        );
    }
}

#[test]
fn missing_control_receipt_leaves_a_pending_audit() {
    check_control_receipts(RecoveryVerdict::PendingAudit, |events, receipt| {
        events.remove(receipt);
    });
}

#[test]
fn another_loops_receipt_cannot_settle_a_missing_control_receipt() {
    check_control_receipts(RecoveryVerdict::PendingAudit, |events, receipt| {
        let other = &mut events[receipt];
        other.loop_run_id = Some("other-loop".into());
        other.aggregate_id = "other-loop".into();
        other.correlation_id = "other-loop".into();
    });
}

#[test]
fn command_payload_must_match_local_event_identity() {
    check_control_receipts(RecoveryVerdict::InconsistentState, |events, receipt| {
        let id = events[receipt].payload["command_id"].clone();
        for event in events
            .iter_mut()
            .filter(|event| event.payload["command_id"] == id)
        {
            event.payload["command_id"] = "renamed".into();
        }
    });
}

#[test]
fn command_receipts_cannot_cross_the_next_transition() {
    check_control_receipts(RecoveryVerdict::InconsistentState, |events, receipt| {
        let first = events
            .iter()
            .position(|event| event.event_type == "user_command_applied")
            .unwrap();
        if first == receipt {
            let transition = events
                .iter()
                .position(|event| event.event_type == "loop_paused")
                .unwrap();
            events.swap(transition, receipt);
        } else {
            events.swap(first, receipt);
        }
    });
}

#[test]
fn namespaced_control_events_and_unrelated_rejections_are_valid() {
    check_control_receipts(RecoveryVerdict::InputsMatchOnly, |events, receipt| {
        let mut rejected = events[receipt].clone();
        rejected.event_id = "other:conflict".into();
        rejected.event_type = "user_command_rejected".into();
        rejected.payload = serde_json::json!({"command_id": "other", "reason": "version conflict"});
        events.push(rejected);
        for event in events
            .iter_mut()
            .filter(|event| event.payload.get("command_id").is_some())
        {
            event.event_id = format!("@loop:loop:{}", event.event_id);
        }
    });
}

#[test]
fn orphan_control_receipt_is_inconsistent() {
    check_control_receipts(RecoveryVerdict::InconsistentState, |events, receipt| {
        let mut orphan = events[receipt].clone();
        orphan.event_id = "orphan:applied".into();
        orphan.payload["command_id"] = "orphan".into();
        events.push(orphan);
    });
}

#[test]
fn duplicate_control_receipt_with_distinct_event_id_is_inconsistent() {
    check_control_receipts(RecoveryVerdict::InconsistentState, |events, receipt| {
        let mut duplicate = events[receipt].clone();
        duplicate.event_id = "duplicate:applied".into();
        events.push(duplicate);
    });
}

#[test]
fn mismatched_control_receipt_kind_is_inconsistent() {
    check_control_receipts(RecoveryVerdict::InconsistentState, |events, receipt| {
        let kind = &mut events[receipt].payload["command_kind"];
        *kind = if *kind == "pause" { "resume" } else { "pause" }.into();
    });
}

#[test]
fn rejected_and_applied_control_receipts_are_inconsistent() {
    check_control_receipts(RecoveryVerdict::InconsistentState, |events, receipt| {
        let mut rejected = events[receipt].clone();
        let id = rejected.payload["command_id"].as_str().unwrap();
        rejected.event_id = format!("{id}:rejected");
        rejected.event_type = "user_command_rejected".into();
        rejected.payload = serde_json::json!({
            "command_id": id, "reason": "invalid loop transition"
        });
        events.push(rejected);
    });
}

#[test]
fn shared_history_allows_reused_step_names_but_not_duplicate_event_ids() {
    let dir = private_dir();
    let (mut first, paths) = controller(dir.path());
    first.run_observation("step-1", "first").unwrap();
    drop(first);
    let events = dir.path().join("events.jsonl");
    let mut second = ReadOnlyLoopController::start(
        EventLog::open(&events).unwrap(),
        GoalContract::new("goal", "project", "second", vec![], vec![], vec![]),
        "loop-2",
        "task-2",
        LoopBudget::new(8, 5, 4, 3, 2, 2, 2, 2),
    )
    .unwrap();
    second.run_observation("step-1", "second").unwrap();
    let input = second.capture_recovery_input(&paths).unwrap();
    let result = input.assess(&paths);
    assert_eq!(result.verdict, RecoveryVerdict::InputsMatchOnly);
    assert!(!result.resume_authorized);
    let mut log = EventLog::open(&events).unwrap();
    let duplicate = log.read_all().unwrap().pop().unwrap();
    log.append(duplicate).unwrap();
    assert!(matches!(
        second.capture_recovery_input(&paths),
        Err(RecoveryInputError::InvalidRecord)
    ));
}

fn check_step_and_loop_id_collision(step_first: bool) {
    use std::collections::HashSet;
    use steerbox::domain::{LoopStatus, LoopStepStatus};
    use steerbox::state_store::StateStore;

    let dir = private_dir();
    let events = dir.path().join("events.jsonl");
    let run_step = || {
        let (mut c, paths) = controller(dir.path());
        c.run_observation("step-1", "observation").unwrap();
        c.complete().unwrap();
        (c, paths)
    };
    let run_loop = || {
        let mut c = ReadOnlyLoopController::start(
            EventLog::open(&events).unwrap(),
            GoalContract::new("goal", "project", "second", vec![], vec![], vec![]),
            "step-1",
            "task-2",
            LoopBudget::new(8, 5, 4, 3, 2, 2, 2, 2),
        )
        .unwrap();
        c.run_observation("step-2", "other observation").unwrap();
        c.complete().unwrap();
        c
    };
    let ((mut first, paths), mut second) = if step_first {
        (run_step(), run_loop())
    } else {
        let named_loop = run_loop();
        (run_step(), named_loop)
    };

    let history = EventLog::open(&events).unwrap().read_all().unwrap();
    let mut ids = HashSet::new();
    for event in &history {
        assert!(
            ids.insert(&event.event_id),
            "duplicate ID: {}",
            event.event_id
        );
    }
    let state = StateStore::rebuild(&history).unwrap();
    assert_eq!(state.loops().count(), 2);
    assert_eq!(state.steps().count(), 2);
    for (run, step, c) in [
        ("loop", "step-1", &mut first),
        ("step-1", "step-2", &mut second),
    ] {
        let projected = state.loop_run(run).unwrap();
        assert_eq!(projected.status, LoopStatus::Completed);
        assert_eq!(projected.current_step_id.as_deref(), Some(step));
        let projected_step = state.step(run, step).unwrap();
        assert_eq!(projected_step.loop_run_id, run);
        assert_eq!(projected_step.status, LoopStepStatus::Completed);
        let input = c.capture_recovery_input(&paths).unwrap();
        assert_verdict(run, &input, &paths, RecoveryVerdict::InputsMatchOnly);
    }
}

#[test]
fn reopening_a_controller_keeps_distinct_ids_but_not_a_replayable_lifecycle() {
    let dir = private_dir();
    drop(controller(dir.path()));
    let (mut reopened, paths) = controller(dir.path());
    let history = EventLog::open(dir.path().join("events.jsonl"))
        .unwrap()
        .read_all()
        .unwrap();
    assert_eq!(history.len(), 2);
    assert!(history.iter().all(|e| e.event_type == "loop_started"));
    assert_ne!(history[0].event_id, history[1].event_id);
    assert!(steerbox::state_store::StateStore::rebuild(&history).is_err());
    let input = reopened.capture_recovery_input(&paths).unwrap();
    assert_verdict("loop", &input, &paths, RecoveryVerdict::InconsistentState);
}

#[test]
fn step_name_before_matching_loop_id_preserves_recoverable_history() {
    check_step_and_loop_id_collision(true);
}

#[test]
fn loop_id_before_matching_step_name_preserves_recoverable_history() {
    check_step_and_loop_id_collision(false);
}

#[test]
fn private_round_trip_preserves_state_without_granting_resume() {
    let dir = private_dir();
    let events = dir.path().join("events.jsonl");
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(&events).unwrap(),
        GoalContract::new(
            "goal",
            "project",
            "private objective",
            vec![],
            vec![],
            vec![],
        ),
        "loop",
        "task-run",
        LoopBudget::new(8, 5, 4, 3, 2, 2, 2, 2),
    )
    .unwrap();
    controller
        .run_observation("step-1", "safe observation")
        .unwrap();
    let paths = RecoveryInputPaths::events_only(&events);
    let input = controller.capture_recovery_input(&paths).unwrap();
    let saved = dir.path().join("recovery.json");
    input.persist_new(&saved, &paths).unwrap();
    drop(controller);
    let loaded = RecoveryInput::load(&saved).unwrap();
    assert_eq!(input.state(), loaded.state());
    assert_eq!(loaded.state().task_run().budget.steps_used, 1);
    assert_eq!(loaded.state().task_run().attempts.len(), 1);
    assert_eq!(loaded.state().next_step_no(), 2);
    let assessment = loaded.assess(&paths);
    assert_eq!(assessment.verdict, RecoveryVerdict::InputsMatchOnly);
    assert!(!assessment.resume_authorized);
    let public = format!("{loaded:?} {assessment:?}");
    assert!(!public.contains("private objective"));
    assert!(!public.contains(dir.path().to_str().unwrap()));
}

#[test]
fn attempt_parent_chain_and_spent_budget_survive_new_process() {
    let dir = private_dir();
    let events = dir.path().join("events.jsonl");
    let mut task =
        TaskRun::new("task-run", "task", LoopBudget::new(8, 5, 4, 3, 2, 2, 2, 2)).unwrap();
    task.start_attempt("a1", AttemptReason::Initial, None)
        .unwrap();
    task.finish_attempt("a1", AttemptStatus::Failed, "failed", vec![], vec![])
        .unwrap();
    task.start_attempt("a2", AttemptReason::Retry, Some("a1".into()))
        .unwrap();
    let mut c = ReadOnlyLoopController::start_with_task_run(
        EventLog::open(&events).unwrap(),
        GoalContract::new(
            "goal",
            "project",
            "private objective",
            vec![],
            vec![],
            vec![],
        ),
        "loop",
        task,
    )
    .unwrap();
    c.run_observation("s1", "observed").unwrap();
    let paths = RecoveryInputPaths::events_only(&events);
    let input = c.capture_recovery_input(&paths).unwrap();
    let saved = dir.path().join("recovery.json");
    input.persist_new(&saved, &paths).unwrap();
    drop(c);
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "fresh_process_reload_child", "--nocapture"])
        .env("STEERBOX_RECOVERY_TEST_RECORD", &saved)
        .env("STEERBOX_RECOVERY_TEST_EVENTS", &events)
        .output()
        .unwrap();
    assert!(output.status.success(), "child reload failed");
    assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
}

#[test]
fn controller_strategy_revisions_and_budget_survive_private_reload() {
    use steerbox::domain::RiskLevel;
    use steerbox::task_features::{BlastRadius, ProfessionalDomain, TaskFeatures};
    let dir = private_dir();
    let (mut c, paths) = controller(dir.path());
    let features = TaskFeatures {
        estimated_steps: 2,
        uncertainty_level: 0.1,
        interdependency_count: 0,
        risk_level: RiskLevel::Low,
        reversible: true,
        blast_radius: BlastRadius::Local,
        domain: ProfessionalDomain::SoftwareDevelopment,
        requires_human_approval: false,
        max_budget_multiplier: 4.0,
    };
    let base = LoopBudget::new(8, 5, 4, 3, 2, 2, 2, 2);
    c.select_strategy(features.clone(), &base).unwrap();
    let decision = c.select_strategy(features, &base).unwrap();
    let input = c.capture_recovery_input(&paths).unwrap();
    let path = dir.path().join("recovery.json");
    input.persist_new(&path, &paths).unwrap();
    let restored = RecoveryInput::load(path).unwrap();
    assert_eq!(restored.state(), input.state());
    assert_eq!(restored.state().strategy(), Some(&decision));
    assert_eq!(restored.state().strategy_revision(), 2);
    assert_eq!(
        restored.assess(&paths).verdict,
        RecoveryVerdict::InputsMatchOnly
    );
}

#[test]
fn fresh_process_reload_child() {
    let Some(record) = std::env::var_os("STEERBOX_RECOVERY_TEST_RECORD") else {
        return;
    };
    let events = std::env::var_os("STEERBOX_RECOVERY_TEST_EVENTS").unwrap();
    let input = RecoveryInput::load(Path::new(&record)).unwrap();
    assert_eq!(input.state().task_run().attempts.len(), 2);
    assert_eq!(
        input.state().task_run().attempts[1]
            .parent_attempt_id
            .as_deref(),
        Some("a1")
    );
    assert_eq!(input.state().task_run().budget.attempts_used, 2);
    assert_eq!(input.state().task_run().budget.steps_used, 1);
    assert_eq!(input.state().next_step_no(), 2);
    let result = input.assess(&RecoveryInputPaths::events_only(events));
    assert_eq!(result.verdict, RecoveryVerdict::InputsMatchOnly);
    assert!(!result.resume_authorized);
    assert!(!result.complete_recovery_coverage);
}

#[test]
fn no_progress_rejection_preserves_consumed_budget_and_fingerprint() {
    use steerbox::model_adapter::{LocalFixtureModelAdapter, ModelDecision};
    let dir = private_dir();
    let (mut c, paths) = controller(dir.path());
    let adapter = LocalFixtureModelAdapter::new(ModelDecision::ContinueObservation, "continue");
    c.run_model_step(&adapter, "fixture-model", "s1", "private observation")
        .unwrap();
    assert!(c
        .run_model_step(&adapter, "fixture-model", "s2", "private observation")
        .is_err());
    let input = c.capture_recovery_input(&paths).unwrap();
    assert_eq!(input.state().task_run().budget.steps_used, 2);
    assert_eq!(input.state().next_step_no(), 2);
    assert_eq!(input.state().no_progress().no_progress_steps, 2);
    assert_eq!(input.state().no_progress().same_action_repetitions, 2);
    let fingerprint = input
        .state()
        .no_progress()
        .last_action_fingerprint
        .as_deref()
        .unwrap();
    let hex = fingerprint.strip_prefix("sha256:").unwrap();
    assert_eq!(hex.len(), 64);
    assert!(hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
    assert!(!fingerprint.contains("private observation"));
    let saved = dir.path().join("recovery.json");
    input.persist_new(&saved, &paths).unwrap();
    assert!(!fs::read_to_string(&saved)
        .unwrap()
        .contains("private observation"));
    let loaded = RecoveryInput::load(&saved).unwrap();
    assert_eq!(input.state(), loaded.state());
    assert!(!format!("{loaded:?} {:?}", loaded.state()).contains("private observation"));
}

#[test]
fn same_length_source_edit_or_append_is_not_a_matching_boundary() {
    let dir = private_dir();
    let (mut c, paths) = controller(dir.path());
    c.run_observation("s1", "alpha").unwrap();
    let input = c.capture_recovery_input(&paths).unwrap();
    let events = dir.path().join("events.jsonl");
    let original = fs::read(&events).unwrap();
    let mut changed = original.clone();
    let offset = changed
        .windows(5)
        .position(|window| window == b"alpha")
        .unwrap();
    changed[offset..offset + 5].copy_from_slice(b"bravo");
    fs::write(&events, changed).unwrap();
    assert_eq!(
        input.assess(&paths).verdict,
        RecoveryVerdict::SourcesChanged
    );
    assert_eq!(
        input.persist_new(dir.path().join("not-created.json"), &paths),
        Err(RecoveryInputError::SourcesChanged)
    );
    assert!(!dir.path().join("not-created.json").exists());
    fs::write(&events, original).unwrap();
    c.run_observation("s2", "more").unwrap();
    assert_eq!(
        input.assess(&paths).verdict,
        RecoveryVerdict::SourcesChanged
    );
}

#[test]
fn missing_partial_duplicate_and_discontinuous_event_logs_fail_closed() {
    for problem in [
        "missing",
        "tail",
        "duplicate",
        "sequence",
        "sensitive",
        "blank",
    ] {
        let dir = private_dir();
        let (mut c, paths) = controller(dir.path());
        let input = c.capture_recovery_input(&paths).unwrap();
        let events = dir.path().join("events.jsonl");
        let mut bytes = fs::read(&events).unwrap();
        match problem {
            "missing" => fs::remove_file(&events).unwrap(),
            "tail" => {
                bytes.pop();
                fs::write(&events, bytes).unwrap();
            }
            "blank" => {
                bytes.push(b'\n');
                fs::write(&events, bytes).unwrap();
            }
            other => {
                let mut value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                match other {
                    "sequence" => value["sequence_no"] = 9.into(),
                    "sensitive" => value["payload"]["api_key"] = "synthetic".into(),
                    "duplicate" => {
                        bytes.extend_from_within(..);
                        fs::write(&events, bytes).unwrap();
                    }
                    _ => unreachable!(),
                }
                if other != "duplicate" {
                    let mut bytes = serde_json::to_vec(&value).unwrap();
                    bytes.push(b'\n');
                    fs::write(&events, bytes).unwrap();
                }
            }
        }
        let result = input.assess(&paths);
        assert_ne!(
            result.verdict,
            RecoveryVerdict::InputsMatchOnly,
            "{problem}"
        );
        assert!(!result.resume_authorized);
    }
}

#[test]
fn configured_missing_and_present_empty_sources_are_distinct() {
    let dir = private_dir();
    let (mut c, events_only) = controller(dir.path());
    let effects = dir.path().join("effects.jsonl");
    let paths = events_only
        .clone()
        .with_source(RecoverySource::SideEffects, &effects);
    let input = c.capture_recovery_input(&paths).unwrap();
    assert_eq!(
        input.assess(&paths).verdict,
        RecoveryVerdict::SourcesUnavailable
    );
    assert_eq!(
        input.assess(&events_only).verdict,
        RecoveryVerdict::SourcesChanged
    );
    fs::write(&effects, []).unwrap();
    assert_eq!(
        input.assess(&paths).verdict,
        RecoveryVerdict::SourcesChanged
    );
    let empty = c.capture_recovery_input(&paths).unwrap();
    assert_eq!(
        empty.assess(&paths).verdict,
        RecoveryVerdict::InputsMatchOnly
    );
    assert!(!empty.assess(&paths).complete_recovery_coverage);
}

#[test]
fn missing_envelope_loop_id_does_not_bypass_identity_checks() {
    for field in ["project_id", "attempt_id"] {
        let dir = private_dir();
        let (mut c, paths) = controller(dir.path());
        let events = dir.path().join("events.jsonl");
        rewrite_record(&events, |event| {
            event["loop_run_id"] = serde_json::Value::Null;
            event[field] = "unrelated-identity".into();
        });
        let input = c.capture_recovery_input(&paths).unwrap();
        assert_eq!(
            input.assess(&paths).verdict,
            RecoveryVerdict::InconsistentState,
            "{field}"
        );
    }
}

#[test]
fn step_allocations_must_be_nonzero_unique_and_increasing() {
    for numbers in [[2, 2], [2, 1], [0, 2]] {
        let dir = private_dir();
        let (mut c, paths) = controller(dir.path());
        c.run_observation("first", "first observation").unwrap();
        c.run_observation("second", "second observation").unwrap();
        let events = dir.path().join("events.jsonl");
        let original = fs::read_to_string(&events).unwrap();
        let mut bytes = Vec::new();
        let mut allocations = numbers.into_iter();
        for line in original.lines() {
            let mut event: serde_json::Value = serde_json::from_str(line).unwrap();
            if event["event_type"] == "step_started" {
                event["payload"]["step_no"] = allocations.next().unwrap().into();
            }
            serde_json::to_writer(&mut bytes, &event).unwrap();
            bytes.push(b'\n');
        }
        fs::write(&events, bytes).unwrap();
        let input = c.capture_recovery_input(&paths).unwrap();
        assert_eq!(
            input.assess(&paths).verdict,
            RecoveryVerdict::InconsistentState,
            "{numbers:?}"
        );
    }
}

#[test]
fn explicit_loop_identity_conflicts_are_not_matching_inputs() {
    for conflict in ["aggregate", "model_payload"] {
        let dir = private_dir();
        let (mut c, paths) = controller(dir.path());
        let events = dir.path().join("events.jsonl");
        if conflict == "aggregate" {
            rewrite_record(&events, |event| {
                event["aggregate_id"] = "unrelated-loop".into()
            });
        } else {
            let mut bytes = fs::read(&events).unwrap();
            let mut event: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            event["sequence_no"] = 2.into();
            event["event_id"] = "model-action".into();
            event["event_type"] = "model_action_started".into();
            event["payload"] = serde_json::json!({"loop_run_id": "unrelated-loop"});
            serde_json::to_writer(&mut bytes, &event).unwrap();
            bytes.push(b'\n');
            fs::write(&events, bytes).unwrap();
        }
        let input = c.capture_recovery_input(&paths).unwrap();
        assert_eq!(
            input.assess(&paths).verdict,
            RecoveryVerdict::InconsistentState,
            "{conflict}"
        );
    }
}

#[test]
fn pending_effects_block_and_completed_effects_still_require_join_reconciliation() {
    let dir = private_dir();
    let (mut c, paths) = controller(dir.path());
    let effects = dir.path().join("effects.jsonl");
    let paths = paths.with_source(RecoverySource::SideEffects, &effects);
    for status in [
        "planned",
        "started",
        "uncertain",
        "unknown",
        "completed",
        "failed",
    ] {
        let mut bytes = serde_json::to_vec(&serde_json::json!({
            "side_effect_id": "effect", "goal_id": "goal", "loop_run_id": "loop",
            "tool_id": "edit_markdown", "class": "workspace_write", "status": status,
            "summary": "synthetic effect", "created_at": "2026-11-23T00:00:00Z"
        }))
        .unwrap();
        bytes.push(b'\n');
        fs::write(&effects, bytes).unwrap();
        let input = c.capture_recovery_input(&paths).unwrap();
        let result = input.assess(&paths);
        let expected = if matches!(status, "completed" | "failed") {
            RecoveryVerdict::AuditReconciliationRequired
        } else {
            RecoveryVerdict::PendingAudit
        };
        assert_eq!(result.verdict, expected, "{status}");
        assert!(!result.resume_authorized);
    }
}

#[test]
fn record_destinations_cannot_alias_even_missing_configured_sources() {
    let dir = private_dir();
    let (mut c, paths) = controller(dir.path());
    let missing = dir.path().join("missing.jsonl");
    let paths = paths.with_source(RecoverySource::ToolCalls, &missing);
    let input = c.capture_recovery_input(&paths).unwrap();
    assert_eq!(
        input.persist_new(&missing, &paths),
        Err(RecoveryInputError::UnsafeOrUnavailable)
    );
    assert!(!missing.exists());
    assert!(c
        .capture_recovery_input(&RecoveryInputPaths::events_only(
            dir.path().join("other.jsonl")
        ))
        .is_err());
}

#[test]
fn malformed_saved_state_never_loads_and_errors_do_not_echo_private_content() {
    for corruption in [
        "schema",
        "parent",
        "unknown",
        "next_step",
        "counter",
        "token",
        "plan_unknown",
    ] {
        let dir = private_dir();
        let (mut c, paths) = controller(dir.path());
        let saved = dir.path().join("recovery.json");
        c.capture_recovery_input(&paths)
            .unwrap()
            .persist_new(&saved, &paths)
            .unwrap();
        rewrite_record(&saved, |value| match corruption {
            "schema" => value["schema_version"] = 22.into(),
            "parent" => {
                value["state"]["task_run"]["attempts"][0]["parent_attempt_id"] = "self".into()
            }
            "unknown" => value["state"]["task_run"]["budget"]["ignore_safety"] = true.into(),
            "next_step" => value["state"]["next_step_no"] = 0.into(),
            "counter" => value["state"]["task_run"]["budget"]["attempts_used"] = 0.into(),
            "token" => {
                value["state"]["task_run"]["reported_token_budget"] = serde_json::json!({"limit":2})
            }
            "plan_unknown" => {
                value["state"]["plan"] = serde_json::json!({
                    "schema_version": 1,
                    "plan_id": "plan",
                    "plan_revision": 1,
                    "goal_revision": 1,
                    "stage": "planning",
                    "object_version": 1,
                    "unexpected": true
                });
            }
            _ => unreachable!(),
        });
        let error = RecoveryInput::load(&saved).unwrap_err();
        assert_eq!(error, RecoveryInputError::InvalidRecord, "{corruption}");
        assert!(!error.to_string().contains("private objective"));
        assert!(!error.to_string().contains(dir.path().to_str().unwrap()));
    }
}

#[test]
fn lifecycle_facts_must_match_the_recovery_snapshot_without_authorizing_resume() {
    for (case, expected) in [
        ("matching", RecoveryVerdict::InputsMatchOnly),
        ("budget", RecoveryVerdict::InconsistentState),
        ("worker", RecoveryVerdict::InconsistentState),
        ("scope", RecoveryVerdict::InconsistentState),
        ("unfinished_start", RecoveryVerdict::InconsistentState),
    ] {
        let dir = private_dir();
        let (mut c, paths) = controller(dir.path());
        let run = c.task_run();
        let mut budget = run.budget.clone();
        budget.attempts_used = 0;
        if case == "budget" {
            budget.max_model_calls += 1;
        }
        let mut start = serde_json::json!({"budget": budget});
        if case == "worker" {
            start["worker_id"] = "another-worker".into();
        }
        let mut log = EventLog::open(dir.path().join("events.jsonl")).unwrap();
        for (kind, payload, time) in [
            ("task_run_started", start, &run.started_at),
            (
                "attempt_started",
                serde_json::json!({"reason":"initial"}),
                &run.attempts[0].started_at,
            ),
        ] {
            let mut event =
                EventEnvelope::new("task_run", kind, kind, &run.task_run_id, "corr", payload)
                    .unwrap();
            event.task_id = Some(run.task_id.clone());
            event.task_run_id = Some(run.task_run_id.clone());
            event.project_id = Some(if case == "scope" { "other" } else { "project" }.into());
            event.goal_id = Some("goal".into());
            event.occurred_at = time.clone();
            if kind == "attempt_started" {
                event.attempt_id = run.current_attempt_id.clone();
            }
            log.append(event).unwrap();
            if case == "unfinished_start" {
                break;
            }
        }
        let input = c.capture_recovery_input(&paths).unwrap();
        assert_verdict(case, &input, &paths, expected);
    }
}

#[test]
fn inconsistent_event_identity_is_diagnostic_not_resume_authority() {
    let dir = private_dir();
    let (mut c, paths) = controller(dir.path());
    let events = dir.path().join("events.jsonl");
    rewrite_record(&events, |value| {
        value["project_id"] = "different-project".into()
    });
    let input = c.capture_recovery_input(&paths).unwrap();
    let result = input.assess(&paths);
    assert_eq!(result.verdict, RecoveryVerdict::InconsistentState);
    assert!(!result.resume_authorized);
}

#[test]
fn recovery_plan_metadata_round_trips_and_is_reconciled() {
    let dir = private_dir();
    let (mut controller, paths) = controller(dir.path());
    controller
        .begin_plan_execution(PlanRevision::initial("plan-1", "goal", 1))
        .unwrap();
    controller
        .advance_plan_execution(PlanExecutionStage::Executing)
        .unwrap();
    controller
        .revise_plan_objective(1, 2, "private revised objective")
        .unwrap();
    let history = EventLog::read_existing(dir.path().join("events.jsonl")).unwrap();
    assert!(steerbox::state_store::StateStore::rebuild(&history)
        .unwrap()
        .task_run("task-run")
        .is_none());
    let input = controller.capture_recovery_input(&paths).unwrap();
    assert_eq!(input.state().task_run().budget.goal_revisions_used, 1);
    let plan = input.state().plan().unwrap();
    assert_eq!(plan.schema_version(), 1);
    assert_eq!(plan.plan_id(), "plan-1");
    assert_eq!(plan.plan_revision(), 2);
    assert_eq!(plan.goal_revision(), 2);
    assert_eq!(plan.stage(), PlanExecutionStage::Planning);
    assert_eq!(plan.object_version(), 3);
    let saved = dir.path().join("recovery.json");
    input.persist_new(&saved, &paths).unwrap();
    let loaded = RecoveryInput::load(&saved).unwrap();
    assert_eq!(loaded.state(), input.state());
    let loaded_plan = loaded.state().plan().unwrap();
    assert_eq!(loaded_plan.plan_revision(), 2);
    assert_eq!(loaded_plan.goal_revision(), 2);
    assert_eq!(loaded_plan.stage(), PlanExecutionStage::Planning);
    let assessment = loaded.assess(&paths);
    assert_eq!(assessment.verdict, RecoveryVerdict::InputsMatchOnly);
    assert!(!assessment.resume_authorized);
    assert!(!format!("{loaded_plan:?}").contains("plan-1"));

    let valid_record = fs::read(&saved).unwrap();
    let check_tampered = |edit: &dyn Fn(&mut serde_json::Value)| {
        fs::write(&saved, &valid_record).unwrap();
        rewrite_record(&saved, |record| edit(record));
        let tampered = RecoveryInput::load(&saved).unwrap();
        assert_eq!(
            tampered.assess(&paths).verdict,
            RecoveryVerdict::InconsistentState
        );
    };
    check_tampered(&|record| record["state"]["plan"]["plan_id"] = "plan-9".into());
    check_tampered(&|record| record["state"]["plan"]["plan_revision"] = 9.into());
    check_tampered(&|record| record["state"]["plan"]["goal_revision"] = 9.into());
    check_tampered(&|record| record["state"]["plan"]["stage"] = "executing".into());
    check_tampered(&|record| record["state"]["plan"]["object_version"] = 9.into());
    check_tampered(&|record| {
        record["state"]["task_run"]["budget"]["goal_revisions_used"] = 0.into()
    });
    check_tampered(&|record| {
        record["state"]["task_run"]["budget"]["goal_revisions_used"] = 2.into()
    });
    check_tampered(&|record| {
        record["state"]["task_run"]["budget"]["max_goal_revisions"] = 0.into()
    });

    fs::write(&saved, &valid_record).unwrap();
    rewrite_record(&saved, |record| {
        record["state"].as_object_mut().unwrap().remove("plan");
    });
    let legacy = RecoveryInput::load(&saved).unwrap();
    assert!(legacy.state().plan().is_none());
    assert!(legacy.state().task_run().budget.goal_revisions_used > 0);
    assert_eq!(
        legacy.assess(&paths).verdict,
        RecoveryVerdict::InconsistentState
    );
}

#[test]
fn recovery_plan_metadata_requires_matching_event_history() {
    let dir = private_dir();
    let (mut controller, paths) = controller(dir.path());
    let input = controller.capture_recovery_input(&paths).unwrap();
    assert!(input.state().plan().is_none());
    let saved = dir.path().join("recovery.json");
    input.persist_new(&saved, &paths).unwrap();
    assert!(!fs::read_to_string(&saved).unwrap().contains("\"plan\""));
    rewrite_record(&saved, |record| {
        record["state"]["plan"] = serde_json::json!({
            "schema_version": 1,
            "plan_id": "plan-1",
            "plan_revision": 1,
            "goal_revision": 1,
            "stage": "planning",
            "object_version": 1
        });
    });
    let loaded = RecoveryInput::load(&saved).unwrap();
    assert!(loaded.state().plan().is_some());
    assert_eq!(
        loaded.assess(&paths).verdict,
        RecoveryVerdict::InconsistentState
    );
}
