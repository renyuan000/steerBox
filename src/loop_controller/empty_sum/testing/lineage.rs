use crate::domain::{Attempt, AttemptReason, AttemptStatus, TaskRun, TaskRunStatus};

/// Match a replayed run against the four references rebuilt by inspection.
/// This snapshot neither reserves a child nor authorizes any operation.
pub(super) fn failed_parent<'a>(run: &'a TaskRun, refs: &[String]) -> Option<&'a Attempt> {
    let [parent] = run.attempts.as_slice() else {
        return None;
    };
    if run.status != TaskRunStatus::Running
        || run.finished_at.is_some()
        || run.current_attempt_id.as_deref() != Some(parent.attempt_id.as_str())
        || parent.task_run_id != run.task_run_id
        || parent.attempt_no != 1
        || parent.reason != AttemptReason::Initial
        || parent.parent_attempt_id.is_some()
        || parent.status != AttemptStatus::Failed
        || parent.finished_at.is_none()
        || parent.verification_status != "functional_test_failed"
        || refs.len() != 4
        || parent.evidence_refs != refs
    {
        return None;
    }

    let budget = &run.budget;
    let tokens = run.reported_token_budget()?;
    if budget.attempts_used != 1
        || budget.attempts_used >= budget.max_attempts
        || budget.steps_used >= budget.max_steps
        || budget.tool_calls_used >= budget.max_tool_calls
        || budget.model_calls_used >= budget.max_model_calls
        || budget.no_progress_steps_used >= budget.max_no_progress_steps
        || budget.same_action_repetitions_used >= budget.max_same_action_repetitions
        || budget.consecutive_verification_failures >= budget.max_consecutive_verification_failures
        || tokens.blocked().is_some()
        || tokens.known_total_tokens() >= tokens.limit()
    {
        return None;
    }
    Some(parent)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::LoopBudget;
    use crate::reported_token_budget::ReportedTokenBudget;

    fn fixture() -> (TaskRun, Vec<String>) {
        let refs = ["build", "test", "receipt", "diagnostic"]
            .map(String::from)
            .to_vec();
        let mut run = TaskRun::new("run", "task", LoopBudget::new(2, 2, 2, 2, 0, 2, 2, 2)).unwrap();
        run.reported_token_budget = Some(ReportedTokenBudget::new(10));
        run.start_attempt("parent", AttemptReason::Initial, None)
            .unwrap();
        run.finish_attempt(
            "parent",
            AttemptStatus::Failed,
            "functional_test_failed",
            vec![],
            refs.clone(),
        )
        .unwrap();
        (run, refs)
    }

    #[test]
    fn only_the_current_failed_initial_attempt_matches() {
        let (run, refs) = fixture();
        assert_eq!(failed_parent(&run, &refs), Some(&run.attempts[0]));
        let changes: &[fn(&mut TaskRun)] = &[
            |r| r.status = TaskRunStatus::Failed,
            |r| r.current_attempt_id = None,
            |r| r.attempts[0].task_run_id = "other".into(),
            |r| r.attempts[0].attempt_no = 2,
            |r| r.attempts[0].reason = AttemptReason::Retry,
            |r| r.attempts[0].parent_attempt_id = Some("earlier".into()),
            |r| r.attempts[0].status = AttemptStatus::Blocked,
            |r| r.attempts[0].finished_at = None,
            |r| r.attempts[0].verification_status = "failed".into(),
            |r| r.attempts.clear(),
            |r| r.attempts.push(r.attempts[0].clone()),
        ];
        for change in changes {
            let mut changed = run.clone();
            change(&mut changed);
            assert!(failed_parent(&changed, &refs).is_none());
        }
    }

    #[test]
    fn evidence_must_match_the_entire_ordered_set() {
        let (mut run, refs) = fixture();
        for i in 0..refs.len() {
            let mut changed = refs.clone();
            changed[i] = "wrong".into();
            assert!(failed_parent(&run, &changed).is_none());
        }
        run.attempts[0].evidence_refs.swap(2, 3);
        assert!(failed_parent(&run, &refs).is_none());
        run.attempts[0].evidence_refs = refs[..3].to_vec();
        assert!(failed_parent(&run, &refs[..3]).is_none());
        run.attempts[0].evidence_refs = refs.clone();
        run.attempts[0].evidence_refs.push("extra".into());
        assert!(failed_parent(&run, &refs).is_none());
    }

    #[test]
    fn exhausted_counters_or_inconsistent_attempt_count_stop_the_reduction() {
        let (run, refs) = fixture();
        let changes: &[fn(&mut LoopBudget)] = &[
            |b| b.attempts_used = 0,
            |b| b.max_attempts = 1,
            |b| b.steps_used = b.max_steps,
            |b| b.tool_calls_used = b.max_tool_calls,
            |b| b.model_calls_used = b.max_model_calls,
            |b| b.no_progress_steps_used = b.max_no_progress_steps,
            |b| b.same_action_repetitions_used = b.max_same_action_repetitions,
            |b| b.consecutive_verification_failures = b.max_consecutive_verification_failures,
        ];
        for change in changes {
            let mut changed = run.clone();
            change(&mut changed.budget);
            assert!(failed_parent(&changed, &refs).is_none());
        }
    }

    #[test]
    fn tokens_require_known_unblocked_headroom() {
        let (mut run, refs) = fixture();
        run.reported_token_budget = None;
        assert!(failed_parent(&run, &refs).is_none());
        for (input, output, eligible) in [
            (8, Some(1), true),
            (9, Some(1), false),
            (10, Some(1), false),
            (1, None, false),
            (u64::MAX, Some(1), false),
        ] {
            let mut tokens = ReportedTokenBudget::new(10);
            let _ = tokens.settle("call", Some(input), output);
            run.reported_token_budget = Some(tokens);
            assert_eq!(failed_parent(&run, &refs).is_some(), eligible);
        }
        let mut blocked = ReportedTokenBudget::new(10);
        blocked.block_audit_failure();
        run.reported_token_budget = Some(blocked);
        assert!(failed_parent(&run, &refs).is_none());
    }
}
