use std::collections::VecDeque;
use steerbox::resident_control::{
    CommandSource, OperationOutcome, ResidentControl, SourcePoll, WorkerIdentity, WorkerStatus,
};
use steerbox::user_command_inbox::{CommandKind, UserCommand};

struct Source(VecDeque<SourcePoll>);
impl CommandSource for Source {
    fn poll(&mut self) -> SourcePoll {
        self.0.pop_front().expect("unexpected poll")
    }
}
fn source(poll: SourcePoll) -> Source {
    Source(VecDeque::from([poll]))
}
fn worker() -> ResidentControl {
    ResidentControl::new(
        WorkerIdentity {
            process_id: 42,
            worker_id: "worker".into(),
            project_id: "project".into(),
            goal_id: "goal".into(),
            task_run_id: "task".into(),
            loop_run_id: "loop".into(),
            attempt_id: "attempt".into(),
        },
        10,
    )
    .unwrap()
}
fn command(kind: CommandKind) -> UserCommand {
    UserCommand::new(
        "cmd",
        "operator",
        "project",
        "goal",
        "task",
        "loop",
        kind,
        "corr",
        serde_json::Value::Null,
    )
    .unwrap()
}
fn poll(worker: &mut ResidentControl, commands: Vec<UserCommand>) {
    worker.poll(&mut source(SourcePoll::Commands(commands)));
}

#[test]
fn pause_resume_and_dispatch_require_a_boundary_poll() {
    let mut w = worker();
    assert!(w.begin_operation().is_err());
    poll(&mut w, vec![]);
    w.begin_operation().unwrap();
    poll(&mut w, vec![command(CommandKind::Pause)]);
    assert!(w.snapshot().pause_requested);
    assert_eq!(w.snapshot().status, WorkerStatus::Running);
    w.finish_operation(OperationOutcome::Succeeded, Some(12))
        .unwrap();
    assert_eq!(w.snapshot().status, WorkerStatus::Paused);
    assert!(w.begin_operation().is_err());
    poll(&mut w, vec![command(CommandKind::Resume)]);
    w.begin_operation().unwrap();
}

#[test]
fn cancel_waits_for_inflight_and_preserves_usage() {
    let mut w = worker();
    poll(&mut w, vec![]);
    w.begin_operation().unwrap();
    poll(&mut w, vec![command(CommandKind::Cancel)]);
    assert_eq!(w.snapshot().status, WorkerStatus::Running);
    assert!(w.snapshot().cancel_requested);
    assert!(w.begin_operation().is_err());
    w.finish_operation(OperationOutcome::Succeeded, Some(18))
        .unwrap();
    assert_eq!(w.snapshot().status, WorkerStatus::Cancelled);
    assert_eq!(w.snapshot().usage, 18);
    poll(&mut w, vec![command(CommandKind::Resume)]);
    assert!(w.begin_operation().is_err());
}

#[test]
fn failure_eof_and_termination_block_dispatch_and_wait_for_inflight() {
    for input in [SourcePoll::Eof, SourcePoll::Failed] {
        let mut w = worker();
        poll(&mut w, vec![]);
        w.begin_operation().unwrap();
        w.poll(&mut source(input));
        assert!(w.snapshot().failure);
        assert!(w.snapshot().in_flight);
        w.finish_operation(OperationOutcome::Succeeded, Some(11))
            .unwrap();
        assert_eq!(w.snapshot().status, WorkerStatus::Failed);
        assert_eq!(w.snapshot().usage, 11);
    }
    let mut w = worker();
    poll(&mut w, vec![]);
    w.terminate();
    assert_eq!(w.snapshot().status, WorkerStatus::Failed);
    assert!(w.begin_operation().is_err());
}

#[test]
fn wrong_lineage_unsupported_commands_and_usage_regression_fail_closed() {
    let mut wrong = command(CommandKind::Cancel);
    wrong.task_run_id = "another".into();
    for cmd in [wrong, command(CommandKind::Steer)] {
        let mut w = worker();
        poll(&mut w, vec![cmd]);
        assert_eq!(w.snapshot().status, WorkerStatus::Failed);
        assert!(w.begin_operation().is_err());
    }
    let mut w = worker();
    poll(&mut w, vec![]);
    w.begin_operation().unwrap();
    assert!(w
        .finish_operation(OperationOutcome::Succeeded, Some(9))
        .is_err());
    assert_eq!(w.snapshot().usage, 10);
    assert!(w.snapshot().failure);
    assert!(!w.snapshot().in_flight);
    assert!(w.snapshot().settlement_pending);
    w.settle_usage(10).unwrap();
    assert_eq!(w.snapshot().status, WorkerStatus::Failed);
}

#[test]
fn failure_overrides_pending_cancel_and_blocks_later_resume() {
    let mut w = worker();
    poll(&mut w, vec![]);
    w.begin_operation().unwrap();
    poll(&mut w, vec![command(CommandKind::Cancel)]);
    w.terminate();
    assert!(w.snapshot().failure);
    assert!(w.snapshot().cancel_requested);
    poll(&mut w, vec![command(CommandKind::Resume)]);
    w.finish_operation(OperationOutcome::Succeeded, Some(13))
        .unwrap();
    assert_eq!(w.snapshot().status, WorkerStatus::Failed);
    assert_eq!(w.snapshot().usage, 13);
    assert!(w.begin_operation().is_err());
}

#[test]
fn eof_at_boundary_revokes_dispatch_permission() {
    let mut w = worker();
    poll(&mut w, vec![]);
    w.poll(&mut source(SourcePoll::Eof));
    assert_eq!(w.snapshot().status, WorkerStatus::Failed);
    assert!(w.begin_operation().is_err());
}

#[test]
fn cancellation_then_invalid_resume_preserves_both_facts() {
    let mut w = worker();
    poll(&mut w, vec![]);
    w.begin_operation().unwrap();
    poll(&mut w, vec![command(CommandKind::Cancel)]);
    poll(&mut w, vec![command(CommandKind::Resume)]);
    assert!(w.snapshot().cancel_requested && w.snapshot().failure && w.snapshot().in_flight);
    w.finish_operation(OperationOutcome::Succeeded, Some(15))
        .unwrap();
    let snapshot = w.snapshot();
    assert_eq!(snapshot.status, WorkerStatus::Failed);
    assert!(snapshot.cancel_requested && snapshot.failure && !snapshot.in_flight);
    assert_eq!(snapshot.last_outcome, Some(OperationOutcome::Succeeded));
}

#[test]
fn failure_then_cancel_inflight_preserves_both_facts() {
    let mut w = worker();
    poll(&mut w, vec![]);
    w.begin_operation().unwrap();
    w.poll(&mut source(SourcePoll::Failed));
    poll(&mut w, vec![command(CommandKind::Cancel)]);
    assert!(w.snapshot().failure && w.snapshot().cancel_requested);
    w.finish_operation(OperationOutcome::Uncertain, Some(16))
        .unwrap();
    assert_eq!(w.snapshot().last_outcome, Some(OperationOutcome::Uncertain));
    assert_eq!(w.snapshot().status, WorkerStatus::Failed);
    assert!(w.snapshot().cancel_requested);
}

#[test]
fn operation_failure_and_uncertainty_never_become_cancel_success() {
    for outcome in [OperationOutcome::Failed, OperationOutcome::Uncertain] {
        let mut w = worker();
        poll(&mut w, vec![]);
        w.begin_operation().unwrap();
        poll(&mut w, vec![command(CommandKind::Cancel)]);
        w.finish_operation(outcome, Some(14)).unwrap();
        let snapshot = w.snapshot();
        assert_eq!(snapshot.status, WorkerStatus::Failed);
        assert_eq!(snapshot.last_outcome, Some(outcome));
        assert!(snapshot.cancel_requested && snapshot.failure);
        assert_eq!(snapshot.usage, 14);
    }
}

#[test]
fn missing_or_regressed_usage_is_not_inflight_and_never_reenables_dispatch() {
    for usage in [None, Some(9)] {
        let mut w = worker();
        poll(&mut w, vec![]);
        w.begin_operation().unwrap();
        poll(&mut w, vec![command(CommandKind::Cancel)]);
        assert!(w
            .finish_operation(OperationOutcome::Uncertain, usage)
            .is_err());
        let snapshot = w.snapshot();
        assert!(!snapshot.in_flight && snapshot.settlement_pending);
        assert!(snapshot.cancel_requested && snapshot.failure);
        assert_eq!(snapshot.last_outcome, Some(OperationOutcome::Uncertain));
        assert_eq!(snapshot.usage, 10);
        assert!(w
            .finish_operation(OperationOutcome::Succeeded, Some(11))
            .is_err());
        assert!(w.settle_usage(9).is_err());
        w.settle_usage(12).unwrap();
        assert_eq!(w.snapshot().usage, 12);
        assert!(!w.snapshot().settlement_pending);
        assert_eq!(w.snapshot().status, WorkerStatus::Failed);
        assert!(w.begin_operation().is_err());
    }
}

#[test]
fn same_batch_failure_and_cancel_are_both_observable() {
    for commands in [
        vec![command(CommandKind::Resume), command(CommandKind::Cancel)],
        vec![command(CommandKind::Cancel), command(CommandKind::Resume)],
    ] {
        let mut w = worker();
        poll(&mut w, commands);
        assert_eq!(w.snapshot().status, WorkerStatus::Failed);
        assert!(w.snapshot().failure && w.snapshot().cancel_requested);
        assert!(w.begin_operation().is_err());
    }
}

#[test]
fn termination_after_cancelled_preserves_cancel_and_records_failure() {
    let mut w = worker();
    poll(&mut w, vec![command(CommandKind::Cancel)]);
    assert_eq!(w.snapshot().status, WorkerStatus::Cancelled);
    w.terminate();
    assert_eq!(w.snapshot().status, WorkerStatus::Failed);
    assert!(w.snapshot().cancel_requested && w.snapshot().failure);
    assert!(w.begin_operation().is_err());
}

#[test]
fn terminal_poll_does_not_read_or_record_later_commands() {
    let mut w = worker();
    w.terminate();
    let mut later = source(SourcePoll::Commands(vec![command(CommandKind::Cancel)]));
    w.poll(&mut later);
    assert_eq!(later.0.len(), 1);
    assert!(!w.snapshot().cancel_requested);
    assert!(w.snapshot().failure);
}

#[test]
fn partial_poll_preserves_decoded_cancel_and_source_failure() {
    for inflight in [false, true] {
        let mut w = worker();
        if inflight {
            poll(&mut w, vec![]);
            w.begin_operation().unwrap();
        }
        w.poll(&mut source(SourcePoll::PartialFailure(vec![command(
            CommandKind::Cancel,
        )])));
        assert!(w.snapshot().cancel_requested && w.snapshot().failure);
        if inflight {
            assert!(w.snapshot().in_flight);
            w.finish_operation(OperationOutcome::Uncertain, Some(10))
                .unwrap();
        }
        assert_eq!(w.snapshot().status, WorkerStatus::Failed);
        assert!(w.begin_operation().is_err());
    }
}
