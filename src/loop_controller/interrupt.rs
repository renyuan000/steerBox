use super::{
    json, CommandKind, CommandStatus, LoopControllerError, ReadOnlyLoopController, UserCommand,
    UserCommandInbox,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Effect {
    None,
    Known,
    Uncertain,
    WaitingHuman,
}

pub(super) struct InterruptRequest<'a> {
    command: &'a UserCommand,
    effect: Effect,
}

impl InterruptRequest<'_> {
    pub(super) fn id(&self) -> String {
        format!("{}:interrupt", self.command.command_id)
    }
}

impl ReadOnlyLoopController {
    pub(crate) fn interrupt_needs_review(&self) -> bool {
        self.manual_takeover
            || self.interrupt_audit_open
            || self.interrupt_effect == Effect::WaitingHuman
    }

    pub(super) fn request_interrupt<'a>(
        &mut self,
        command: &'a UserCommand,
        inbox: &UserCommandInbox,
    ) -> Result<Option<InterruptRequest<'a>>, LoopControllerError> {
        if !matches!(
            command.command_kind,
            CommandKind::Pause
                | CommandKind::Cancel
                | CommandKind::Takeover
                | CommandKind::RejectAction
        ) {
            return Ok(None);
        }
        let request = InterruptRequest {
            command,
            effect: self.interrupt_effect,
        };
        if command.command_kind == CommandKind::RejectAction {
            let (Some(store), Some(id)) = (self.approval_store.clone(), command.rejection_target())
            else {
                return Ok(None);
            };
            if super::redact_audit_text(id) != id
                || !store.reject_pending_action(
                    id,
                    &command.project_id,
                    &command.loop_run_id,
                    &command.task_run_id,
                    || self.begin_interrupt(&request, inbox),
                )?
            {
                return Ok(None);
            }
            self.append_model_event(
                "action_rejected",
                &format!("{}:action_rejected", command.command_id),
                json!({
                    "command_id": command.command_id,
                    "interrupt_id": request.id(),
                    "approval_request_id": id
                }),
            )?;
        } else {
            self.begin_interrupt(&request, inbox)?;
        }
        Ok(Some(request))
    }

    fn begin_interrupt(
        &mut self,
        request: &InterruptRequest<'_>,
        inbox: &UserCommandInbox,
    ) -> Result<(), LoopControllerError> {
        if request.effect == Effect::Uncertain {
            // Block further work even if the event log or the inbox fails.
            self.interrupt_effect = Effect::WaitingHuman;
            self.record_interrupt(request, "interrupt_requested", "requested")?;
            self.record_interrupt(request, "side_effect_uncertain", "waiting_human")?;
            inbox.update_status(&request.command.command_id, CommandStatus::WaitingHuman)?;
            return Err(LoopControllerError::InterruptWaitingHuman);
        }
        // An open failure is retryable, but a failed sync can leave a whole
        // request on disk that the in-memory ID index has not acknowledged.
        let result = self.record_interrupt(request, "interrupt_requested", "requested");
        self.interrupt_audit_open = result.is_ok() || self.event_log.append_uncertain();
        result
    }

    pub(super) fn record_applied_interrupt(
        &mut self,
        request: InterruptRequest<'_>,
    ) -> Result<(), LoopControllerError> {
        self.record_interrupt(&request, "interrupt_applied", "applied")
    }

    fn record_interrupt(
        &mut self,
        request: &InterruptRequest<'_>,
        kind: &'static str,
        status: &'static str,
    ) -> Result<(), LoopControllerError> {
        let command = request.command;
        let (boundary, effect) = match request.effect {
            Effect::None => ("next_boundary", "none"),
            Effect::Known => ("next_boundary", "known"),
            Effect::Uncertain | Effect::WaitingHuman => ("human_required", "side_effect_uncertain"),
        };
        // Inbox timestamps come from the caller; never copy arbitrary text.
        let requested_at = chrono::DateTime::parse_from_rfc3339(&command.requested_at)
            .ok()
            .map(|time| time.to_rfc3339());
        let mut payload = json!({
            "interrupt_id": request.id(), "command_id": command.command_id,
            "target_type": "loop_run", "target_id": self.loop_run.loop_run_id,
            "kind": command.command_kind, "requested_at": requested_at,
            "safe_boundary": boundary, "status": status, "side_effect_state": effect,
        });
        if let Some(id) = command.rejection_target() {
            payload["approval_request_id"] = id.into();
        }
        self.append_model_event(kind, &format!("{}:{kind}", command.command_id), payload)?;
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn rejected_action_needs_sealed_history_and_a_certain_boundary() {
    use super::{
        ApprovalRequest, ApprovalStatus, ApprovalStore, EventLog, GoalContract, LoopBudget,
    };
    use std::fs;
    for case in [
        "unsealed",
        "uncertain",
        "request_sync",
        "action_rejected",
        "interrupt_applied",
        "applied",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.jsonl");
        let ledger = dir.path().join("approvals.jsonl");
        let inbox = UserCommandInbox::open(dir.path().join("commands.jsonl"));
        let store = ApprovalStore::open(&ledger);
        let now = chrono::Utc::now();
        store
            .submit(
                ApprovalRequest::at(
                    "pending",
                    "project",
                    "loop",
                    "task",
                    "edit_markdown",
                    "workspace-edit",
                    "metadata_only",
                    "local edit",
                    now - chrono::Duration::minutes(1),
                    now + chrono::Duration::minutes(5),
                )
                .unwrap(),
            )
            .unwrap();
        let mut c = ReadOnlyLoopController::start(
            EventLog::open(&path).unwrap(),
            GoalContract::new("goal", "project", "inspect", vec![], vec![], vec![]),
            "loop",
            "task",
            LoopBudget::new(2, 0, 0, 1, 0, 1, 1, 1),
        )
        .unwrap()
        .with_command_inbox(inbox.clone())
        .with_approval_store(store);
        inbox
            .submit(
                UserCommand::new(
                    "deny",
                    "operator",
                    "project",
                    "goal",
                    "task",
                    "loop",
                    CommandKind::RejectAction,
                    "corr",
                    json!({"approval_request_id":"pending"}),
                )
                .unwrap(),
            )
            .unwrap();
        let mut bytes = fs::read(&ledger).unwrap();
        let mut expected = CommandStatus::Pending;
        match case {
            "unsealed" => {
                assert_eq!(bytes.pop(), Some(b'\n'));
                fs::write(&ledger, &bytes).unwrap();
                assert!(matches!(
                    c.apply_pending_commands(),
                    Err(LoopControllerError::ApprovalContract(_))
                ));
            }
            "uncertain" => {
                c.interrupt_effect = Effect::Uncertain;
                expected = CommandStatus::WaitingHuman;
                for _ in 0..2 {
                    assert!(matches!(
                        c.apply_pending_commands(),
                        Err(LoopControllerError::InterruptWaitingHuman)
                    ));
                }
            }
            "action_rejected" | "interrupt_applied" | "applied" => {
                // Reserve just the later event ID so the approval write succeeds first.
                c.append_model_event("fixture", &format!("deny:{case}"), json!({}))
                    .unwrap();
                let budget = c.budget().clone();
                assert!(matches!(
                    c.apply_pending_commands(),
                    Err(LoopControllerError::EventLog(
                        crate::event_log::EventLogError::DuplicateId
                    ))
                ));
                assert!(c.interrupt_needs_review());
                assert_eq!(
                    ApprovalStore::inspect(&ledger).unwrap()[0].status,
                    ApprovalStatus::Rejected
                );
                let rejected = fs::read(&ledger).unwrap();
                let prefix = EventLog::read_existing(&path).unwrap();
                let kinds: Vec<_> = prefix[2..].iter().map(|e| e.event_type.as_str()).collect();
                match case {
                    "action_rejected" => assert_eq!(kinds, ["interrupt_requested"]),
                    "interrupt_applied" => {
                        assert_eq!(kinds, ["interrupt_requested", "action_rejected"]);
                    }
                    _ => {
                        expected = CommandStatus::Applied;
                        assert_eq!(
                            kinds,
                            [
                                "interrupt_requested",
                                "action_rejected",
                                "interrupt_applied"
                            ]
                        );
                    }
                }
                assert!(matches!(
                    c.run_observation("blocked", "not executed"),
                    Err(LoopControllerError::InterruptAuditIncomplete)
                ));
                assert_eq!(inbox.latest("deny").unwrap().status, expected);
                assert_eq!(c.budget(), &budget);
                assert_eq!(fs::read(&ledger).unwrap(), rejected);
                assert_eq!(EventLog::read_existing(&path).unwrap(), prefix);
                assert_eq!(
                    c.evaluate_stop_condition().unwrap(),
                    Some(super::LoopStopCondition::HumanRequired)
                );
                continue;
            }
            "request_sync" => {
                crate::event_log::FAIL_NEXT_DIRECTORY_SYNC.set(true);
                assert!(matches!(
                    c.apply_pending_commands(),
                    Err(LoopControllerError::EventLog(_))
                ));
                assert!(matches!(
                    c.apply_pending_commands(),
                    Err(LoopControllerError::InterruptAuditIncomplete)
                ));
            }
            _ => unreachable!(),
        }
        assert_eq!(fs::read(&ledger).unwrap(), bytes);
        assert_eq!(
            ApprovalStore::inspect(&ledger).unwrap()[0].status,
            ApprovalStatus::Pending
        );
        assert_eq!(inbox.latest("deny").unwrap().status, expected);
        let events = EventLog::read_existing(&path).unwrap();
        let kinds: Vec<_> = events[1..].iter().map(|e| e.event_type.as_str()).collect();
        match case {
            "unsealed" => assert!(kinds.is_empty()),
            "uncertain" => assert_eq!(kinds, ["interrupt_requested", "side_effect_uncertain"]),
            _ => assert_eq!(kinds, ["interrupt_requested"]),
        }
    }
}

#[cfg(test)]
#[test]
fn unacknowledged_request_cannot_be_replayed() {
    use super::{EventLog, GoalContract, LoopBudget, LoopStatus};
    for kind in [
        CommandKind::Pause,
        CommandKind::Cancel,
        CommandKind::Takeover,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.jsonl");
        let inbox = UserCommandInbox::open(dir.path().join("commands.jsonl"));
        let mut controller = ReadOnlyLoopController::start(
            EventLog::open(&path).unwrap(),
            GoalContract::new("goal", "project", "inspect", vec![], vec![], vec![]),
            "loop",
            "task",
            LoopBudget::new(2, 0, 0, 1, 0, 1, 1, 1),
        )
        .unwrap()
        .with_command_inbox(inbox.clone());
        let command = UserCommand::new(
            "hold",
            "operator",
            "project",
            "goal",
            "task",
            "loop",
            kind,
            "corr",
            json!({}),
        )
        .unwrap();
        inbox.submit(command).unwrap();
        let budget = controller.budget().clone();
        crate::event_log::FAIL_NEXT_DIRECTORY_SYNC.set(true);
        assert!(matches!(
            controller.run_observation("step-1", "not executed"),
            Err(LoopControllerError::EventLog(
                crate::event_log::EventLogError::Io(_)
            ))
        ));
        let prefix = EventLog::read_existing(&path).unwrap();
        assert_eq!(prefix.len(), 2);
        assert_eq!(prefix[1].event_type, "interrupt_requested");
        assert!(matches!(
            controller.run_observation("step-2", "not executed"),
            Err(LoopControllerError::InterruptAuditIncomplete)
        ));
        assert_eq!(controller.status(), LoopStatus::Running);
        assert_eq!(controller.budget(), &budget);
        assert_eq!(inbox.latest("hold").unwrap().status, CommandStatus::Pending);
        assert_eq!(EventLog::read_existing(&path).unwrap(), prefix);
    }
}
