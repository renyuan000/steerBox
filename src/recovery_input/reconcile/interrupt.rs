use super::{
    command_target_matches, same_call_context, CommandKind, CommandStatus, EventEnvelope, HashMap,
    HashSet, LoopStatus, RecoveryState, UserCommandEntry,
};

#[derive(Default)]
pub(super) enum Chain<'a> {
    #[default]
    Idle,
    Requested(&'a EventEnvelope),
    Transitioned(&'a EventEnvelope),
    Applied(&'a EventEnvelope),
    Waiting,
}

impl<'a> Chain<'a> {
    pub(super) fn pending(&self) -> bool {
        !matches!(self, Self::Idle)
    }

    // The controller serializes transitions per loop. Keep legacy two-event
    // receipts, but never downgrade a marked transition to a legacy one.
    pub(super) fn observe(
        &mut self,
        event: &'a EventEnvelope,
        state: &RecoveryState,
        inbox: Option<&HashMap<String, UserCommandEntry>>,
        status: Option<LoopStatus>,
        version: u64,
        settled: &HashSet<&str>,
    ) -> bool {
        let kind = event.event_type.as_str();
        let payload = &event.payload;
        let marked = payload.get("interrupt_id").is_some();
        if !matches!(
            kind,
            "interrupt_requested"
                | "interrupt_applied"
                | "loop_paused"
                | "loop_cancelled"
                | "human_takeover_requested"
                | "action_rejected"
                | "loop_resumed"
                | "user_command_applied"
                | "user_command_rejected"
        ) && !(kind == "side_effect_uncertain" && marked)
        {
            // A rejection cannot span a LoopRun lifecycle change.
            return !super::lifecycle_event(event)
                || !matches!(self, Self::Requested(r) | Self::Transitioned(r) | Self::Applied(r)
                    if r.payload["kind"] == "reject_action");
        }
        let Some(id) = payload["command_id"].as_str() else {
            return false;
        };
        let target = &state.loop_run.loop_run_id;
        if matches!(
            kind,
            "interrupt_requested" | "interrupt_applied" | "side_effect_uncertain"
        ) && (event.aggregate_type != "loop_run"
            || event.aggregate_id != *target
            || event.loop_run_id.as_ref() != Some(target)
            || event.local_event_id() != format!("{id}:{kind}")
            || payload["interrupt_id"] != format!("{id}:interrupt")
            || payload["target_type"] != "loop_run"
            || payload["target_id"] != *target)
        {
            return false;
        }
        *self = match (&*self, kind) {
            (Self::Idle, "interrupt_requested") => {
                let command = match payload["kind"].as_str() {
                    Some("pause") => CommandKind::Pause,
                    Some("cancel") => CommandKind::Cancel,
                    Some("takeover") => CommandKind::Takeover,
                    Some("reject_action") => CommandKind::RejectAction,
                    _ => return false,
                };
                let approval = match (command, payload.get("approval_request_id")) {
                    (CommandKind::RejectAction, Some(serde_json::Value::String(key)))
                        if !key.trim().is_empty() =>
                    {
                        Some(key.as_str())
                    }
                    (CommandKind::RejectAction, _) | (_, Some(_)) => return false,
                    (_, None) => None,
                };
                if settled.contains(id)
                    || id.trim().is_empty()
                    || !status.is_some_and(|s| command.transition_allowed(s))
                    || payload["status"] != "requested"
                    || !matches!(
                        (
                            payload["safe_boundary"].as_str(),
                            payload["side_effect_state"].as_str()
                        ),
                        (Some("next_boundary"), Some("none" | "known"))
                            | (Some("human_required"), Some("side_effect_uncertain"))
                    )
                {
                    return false;
                }
                let Some(requested_at) = payload.get("requested_at") else {
                    return false;
                };
                if let Some(rows) = inbox {
                    let Some(row) = rows.get(id) else {
                        return false;
                    };
                    let at = canonical_requested_at(&row.command.requested_at);
                    if !command_target_matches(row, state)
                        || row.command.command_kind != command
                        || row.command.rejection_target() != approval
                        || row
                            .command
                            .expected_object_version
                            .is_some_and(|v| v != version)
                        || requested_at != &serde_json::json!(at)
                        || !matches!(
                            row.status,
                            CommandStatus::Pending
                                | CommandStatus::Classified
                                | CommandStatus::Applied
                                | CommandStatus::WaitingHuman
                        )
                    {
                        return false;
                    }
                } else if !requested_at.is_null() {
                    let Some(raw) = requested_at.as_str() else {
                        return false;
                    };
                    if canonical_requested_at(raw).as_deref() != Some(raw) {
                        return false;
                    }
                }
                Self::Requested(event)
            }
            // Neither command has a legacy two-event form.
            (Self::Idle, "human_takeover_requested" | "action_rejected") => return false,
            (Self::Idle, "interrupt_applied" | "side_effect_uncertain") => return false,
            (Self::Idle, _) => return !marked,
            (Self::Requested(request), _)
                if request.payload["safe_boundary"] == "next_boundary"
                    && matches!(
                        (kind, request.payload["kind"].as_str()),
                        ("loop_paused", Some("pause"))
                            | ("loop_cancelled", Some("cancel"))
                            | ("human_takeover_requested", Some("takeover"))
                            | ("action_rejected", Some("reject_action"))
                    )
                    && (kind != "action_rejected"
                        || (payload["approval_request_id"]
                            == request.payload["approval_request_id"]
                            && payload.as_object().is_some_and(|fields| fields.len() == 3)))
                    && request.payload["command_id"] == id
                    && request.payload["interrupt_id"] == payload["interrupt_id"]
                    && same_call_context(request, event) =>
            {
                Self::Transitioned(request)
            }
            (Self::Transitioned(request), "interrupt_applied")
                if matches_request(request, event, "applied") =>
            {
                Self::Applied(request)
            }
            (Self::Applied(request), "user_command_applied")
                if request.payload["command_id"] == id
                    && (request.payload["kind"] != "reject_action"
                        || (payload.as_object().is_some_and(|fields| fields.len() == 3)
                            && payload["actor_ref"]
                                .as_str()
                                .is_some_and(|s| !s.trim().is_empty())))
                    && (!marked || payload["interrupt_id"] == request.payload["interrupt_id"])
                    && same_call_context(request, event) =>
            {
                Self::Idle
            }
            (Self::Requested(request), "side_effect_uncertain")
                if request.payload["safe_boundary"] == "human_required"
                    && matches_request(request, event, "waiting_human")
                    && !inbox.is_some_and(|rows| rows[id].status == CommandStatus::Applied) =>
            {
                Self::Waiting
            }
            _ => return false,
        };
        true
    }
}

fn canonical_requested_at(raw: &str) -> Option<String> {
    chrono::DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|time| time.to_rfc3339())
}

fn matches_request(request: &EventEnvelope, event: &EventEnvelope, status: &str) -> bool {
    let mut expected = request.payload.clone();
    expected["status"] = status.into();
    same_call_context(request, event) && event.payload == expected
}
