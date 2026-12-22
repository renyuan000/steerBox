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
            CommandKind::Pause | CommandKind::Cancel | CommandKind::Takeover
        ) {
            return Ok(None);
        }
        let request = InterruptRequest {
            command,
            effect: self.interrupt_effect,
        };
        if request.effect == Effect::Uncertain {
            // Block further work even if the event log or the inbox fails.
            self.interrupt_effect = Effect::WaitingHuman;
            self.record_interrupt(&request, "interrupt_requested", "requested")?;
            self.record_interrupt(&request, "side_effect_uncertain", "waiting_human")?;
            inbox.update_status(&command.command_id, CommandStatus::WaitingHuman)?;
            return Err(LoopControllerError::InterruptWaitingHuman);
        }
        // An open failure is retryable, but a failed sync can leave a whole
        // request on disk that the in-memory ID index has not acknowledged.
        let result = self.record_interrupt(&request, "interrupt_requested", "requested");
        self.interrupt_audit_open = result.is_ok() || self.event_log.append_uncertain();
        result?;
        Ok(Some(request))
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
        self.append_model_event(
            kind,
            &format!("{}:{kind}", command.command_id),
            json!({
                "interrupt_id": request.id(), "command_id": command.command_id,
                "target_type": "loop_run", "target_id": self.loop_run.loop_run_id,
                "kind": command.command_kind, "requested_at": requested_at,
                "safe_boundary": boundary, "status": status, "side_effect_state": effect,
            }),
        )?;
        Ok(())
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
