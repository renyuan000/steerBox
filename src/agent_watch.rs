//! One task per record. Callers supply Unix milliseconds and serialize each
//! read/modify/persist operation. Dispatch only after persisting a successful claim.

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BalanceNotice {
    pub notice_id: String,
    pub provider_id: String,
    pub account_id: String,
    pub issued_at_ms: u64,
    pub expires_at_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchStatus {
    Queued,
    Running,
    AwaitingReview,
    Paused,
    WaitingForApproval,
    WaitingForBalance,
    WakePending,
    WakeClaimed,
    SideEffectUnknown,
    Cancelled,
    Completed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchReport {
    pub agent_id: String,
    pub task_id: String,
    pub provider_id: String,
    pub account_id: String,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub last_heartbeat_ms: u64,
    pub status: WatchStatus,
    pub paused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_approval_id: Option<String>,
    pub lost: bool,
    pub side_effect_unknown: bool,
    pub waiting_since_ms: Option<u64>,
    pub pending_notice_id: Option<String>,
    pub claimed_notice_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegation: Option<DelegationReport>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DelegationReport {
    pub attempt_id: String,
    pub phase: DeliveryPhase,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryPhase {
    Queued,
    Started,
    ResultReady,
    Received,
    Accepted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Delegation {
    attempt_id: String,
    phase: DeliveryPhase,
    result_id: Option<String>,
    review_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum WatchError {
    #[error("invalid watch identifier")]
    InvalidId,
    #[error("inconsistent watch snapshot")]
    InvalidSnapshot,
    #[error("watch time moved backwards")]
    ClockRegression,
    #[error("task cancelled")]
    Cancelled,
    #[error("task completed")]
    Completed,
    #[error("task paused")]
    Paused,
    #[error("task awaiting approval")]
    WaitingForApproval,
    #[error("side effect requires reconciliation")]
    SideEffectUnknown,
    #[error("invalid watch transition")]
    InvalidTransition,
    #[error("provider or account mismatch")]
    AccountMismatch,
    #[error("stale or future balance notice")]
    StaleNotice,
    #[error("balance notice expired")]
    ExpiredNotice,
    #[error("balance notice already accepted")]
    DuplicateNotice,
    #[error("no wakeup pending")]
    NoWakeup,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BalanceWait {
    since_ms: u64,
    pending: Option<BalanceNotice>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentWatch {
    agent_id: String,
    task_id: String,
    provider_id: String,
    account_id: String,
    created_at_ms: u64,
    updated_at_ms: u64,
    last_heartbeat_ms: u64,
    running_since_ms: u64,
    paused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending_approval_id: Option<String>,
    cancelled: bool,
    completed: bool,
    side_effect_unknown: bool,
    balance: Option<BalanceWait>,
    accepted_notice_ids: BTreeSet<String>,
    claimed_notice_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    delegation: Option<Delegation>,
}

fn valid_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn valid_approval_id(id: &str) -> bool {
    id.len() <= 512 && id.split(':').all(valid_id)
}

impl AgentWatch {
    pub fn new(
        agent_id: impl Into<String>,
        task_id: impl Into<String>,
        provider_id: impl Into<String>,
        account_id: impl Into<String>,
        now_ms: u64,
    ) -> Result<Self, WatchError> {
        let watch = Self {
            agent_id: agent_id.into(),
            task_id: task_id.into(),
            provider_id: provider_id.into(),
            account_id: account_id.into(),
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            last_heartbeat_ms: now_ms,
            running_since_ms: now_ms,
            paused: false,
            pending_approval_id: None,
            cancelled: false,
            completed: false,
            side_effect_unknown: false,
            balance: None,
            accepted_notice_ids: BTreeSet::new(),
            claimed_notice_id: None,
            delegation: None,
        };
        watch.validate()?;
        Ok(watch)
    }

    /// Register this record before dispatch. Task IDs cannot be reused in a store.
    pub fn queued(
        agent: &str,
        task: &str,
        attempt: &str,
        provider: &str,
        account: &str,
        now: u64,
    ) -> Result<Self, WatchError> {
        let mut watch = Self::new(agent, task, provider, account, now)?;
        watch.delegation = Some(Delegation {
            attempt_id: attempt.into(),
            phase: DeliveryPhase::Queued,
            result_id: None,
            review_id: None,
        });
        watch.validate()?;
        Ok(watch)
    }

    fn attempt(&self, attempt: &str) -> Result<&Delegation, WatchError> {
        self.delegation
            .as_ref()
            .filter(|d| d.attempt_id == attempt)
            .ok_or(WatchError::InvalidTransition)
    }

    pub fn start_attempt(&mut self, attempt: &str, now: u64) -> Result<(), WatchError> {
        self.check_safe(now)?;
        if self.attempt(attempt)?.phase != DeliveryPhase::Queued
            || self.report(now, u64::MAX).status != WatchStatus::Queued
        {
            return Err(WatchError::InvalidTransition);
        }
        self.heartbeat(now)?;
        self.delegation.as_mut().unwrap().phase = DeliveryPhase::Started;
        Ok(())
    }

    /// Only an opaque reference is persisted here; a duplicate cannot replace it.
    pub fn submit_result(
        &mut self,
        attempt: &str,
        result: &str,
        now: u64,
    ) -> Result<(), WatchError> {
        if !valid_id(result) {
            return Err(WatchError::InvalidId);
        }
        let d = self.attempt(attempt)?;
        if d.result_id.as_deref() == Some(result) {
            return Ok(());
        }
        self.check_safe(now)?;
        if self.report(now, u64::MAX).status != WatchStatus::Running {
            return Err(WatchError::InvalidTransition);
        }
        let d = self.delegation.as_mut().unwrap();
        d.result_id = Some(result.into());
        d.phase = DeliveryPhase::ResultReady;
        self.updated_at_ms = now;
        Ok(())
    }

    pub fn result_id(&self, attempt: &str) -> Result<&str, WatchError> {
        self.attempt(attempt)?
            .result_id
            .as_deref()
            .ok_or(WatchError::InvalidTransition)
    }

    /// A durable receipt does not certify the evidence or authorize work.
    pub fn receive_result(
        &mut self,
        attempt: &str,
        result: &str,
        now: u64,
    ) -> Result<(), WatchError> {
        if self.result_id(attempt)? != result {
            return Err(WatchError::InvalidTransition);
        }
        if self.attempt(attempt)?.phase != DeliveryPhase::ResultReady {
            return Ok(());
        }
        self.check_active(now)?;
        self.delegation.as_mut().unwrap().phase = DeliveryPhase::Received;
        self.updated_at_ms = now;
        Ok(())
    }

    /// Trusted Main only, after independent validation of the exact result.
    pub fn accept_result(
        &mut self,
        attempt: &str,
        result: &str,
        review: &str,
        now: u64,
    ) -> Result<(), WatchError> {
        if !valid_id(review) {
            return Err(WatchError::InvalidId);
        }
        if self.result_id(attempt)? != result {
            return Err(WatchError::InvalidTransition);
        }
        let d = self.attempt(attempt)?;
        if d.review_id.as_deref() == Some(review) {
            return Ok(());
        }
        if d.phase != DeliveryPhase::Received {
            return Err(WatchError::InvalidTransition);
        }
        self.finish(now)?;
        let d = self.delegation.as_mut().unwrap();
        d.phase = DeliveryPhase::Accepted;
        d.review_id = Some(review.into());
        Ok(())
    }

    pub(crate) fn preserves_delivery(&self, previous: &Self) -> bool {
        match (&previous.delegation, &self.delegation) {
            (None, None) => true,
            (Some(old), Some(new)) => {
                old.attempt_id == new.attempt_id
                    && self.created_at_ms == previous.created_at_ms
                    && self.updated_at_ms >= previous.updated_at_ms
                    && (!previous.cancelled || self.cancelled)
                    && (!previous.completed || self.completed)
                    && (old.result_id.is_none() || old.result_id == new.result_id)
                    && (old.review_id.is_none() || old.review_id == new.review_id)
                    && new.phase >= old.phase
            }
            _ => false,
        }
    }

    /// Validate a restored record before exposing it to the scheduler.
    pub(crate) fn validate(&self) -> Result<(), WatchError> {
        if let Some(d) = &self.delegation {
            use DeliveryPhase::*;
            let submitted = matches!(d.phase, ResultReady | Received | Accepted);
            if !valid_id(&d.attempt_id)
                || d.result_id
                    .iter()
                    .chain(&d.review_id)
                    .any(|id| !valid_id(id))
                || d.result_id.is_some() != submitted
                || d.review_id.is_some() != (d.phase == Accepted)
                || self.completed != (d.phase == Accepted)
                || (d.phase != Started
                    && (self.balance.is_some() || self.claimed_notice_id.is_some()))
            {
                return Err(WatchError::InvalidSnapshot);
            }
        }
        if ![
            self.agent_id(),
            self.task_id(),
            self.provider_id(),
            self.account_id(),
        ]
        .into_iter()
        .chain(self.accepted_notice_ids.iter().map(String::as_str))
        .all(valid_id)
            || self
                .pending_approval_id
                .as_deref()
                .is_some_and(|id| !valid_approval_id(id))
        {
            return Err(WatchError::InvalidId);
        }
        if self
            .claimed_notice_id
            .as_ref()
            .is_some_and(|id| self.balance.is_some() || !self.accepted_notice_ids.contains(id))
        {
            return Err(WatchError::InvalidSnapshot);
        }
        if self.pending_approval_id.is_some()
            && (self.completed || self.cancelled || self.claimed_notice_id.is_some())
        {
            return Err(WatchError::InvalidSnapshot);
        }
        let lifetime = self.created_at_ms..=self.updated_at_ms;
        if !lifetime.contains(&self.last_heartbeat_ms) || !lifetime.contains(&self.running_since_ms)
        {
            return Err(WatchError::InvalidSnapshot);
        }
        // Cancellation preserves the uncertainty flag for later reconciliation.
        if (self.completed && (self.cancelled || self.side_effect_unknown))
            || ((self.completed || self.cancelled) && self.paused)
            || ((self.completed || self.cancelled || self.side_effect_unknown)
                && self.balance.is_some())
        {
            return Err(WatchError::InvalidSnapshot);
        }
        if let Some(wait) = &self.balance {
            if !lifetime.contains(&wait.since_ms) {
                return Err(WatchError::InvalidSnapshot);
            }
            if let Some(notice) = &wait.pending {
                // Later heartbeats may postdate expiry. Enforce freshness at claim.
                self.check_notice(notice, wait.since_ms, notice.issued_at_ms)?;
                if notice.issued_at_ms > self.updated_at_ms
                    || !self.accepted_notice_ids.contains(&notice.notice_id)
                {
                    return Err(WatchError::InvalidSnapshot);
                }
            }
        }
        Ok(())
    }

    pub fn agent_id(&self) -> &str {
        &self.agent_id
    }

    pub fn task_id(&self) -> &str {
        &self.task_id
    }

    pub fn provider_id(&self) -> &str {
        &self.provider_id
    }

    pub fn account_id(&self) -> &str {
        &self.account_id
    }

    fn check_active(&self, now_ms: u64) -> Result<(), WatchError> {
        if self.completed {
            return Err(WatchError::Completed);
        }
        if self.cancelled {
            return Err(WatchError::Cancelled);
        }
        if now_ms < self.updated_at_ms {
            return Err(WatchError::ClockRegression);
        }
        Ok(())
    }

    fn check_safe(&self, now_ms: u64) -> Result<(), WatchError> {
        self.check_active(now_ms)?;
        if self.side_effect_unknown {
            return Err(WatchError::SideEffectUnknown);
        }
        Ok(())
    }

    pub fn heartbeat(&mut self, now_ms: u64) -> Result<(), WatchError> {
        self.check_active(now_ms)?;
        if self.claimed_notice_id.is_some() {
            return Err(WatchError::InvalidTransition);
        }
        self.last_heartbeat_ms = now_ms;
        self.updated_at_ms = now_ms;
        Ok(())
    }

    pub fn acknowledge_wakeup(&mut self, notice_id: &str, now_ms: u64) -> Result<(), WatchError> {
        self.check_safe(now_ms)?;
        if self.paused || self.claimed_notice_id.as_deref() != Some(notice_id) {
            return Err(WatchError::InvalidTransition);
        }
        self.claimed_notice_id = None;
        self.heartbeat(now_ms)
    }

    pub fn pause(&mut self, now_ms: u64) -> Result<(), WatchError> {
        self.check_active(now_ms)?;
        self.paused = true;
        self.updated_at_ms = now_ms;
        Ok(())
    }

    pub fn resume(&mut self, now_ms: u64) -> Result<(), WatchError> {
        self.check_safe(now_ms)?;
        if !self.paused {
            return Err(WatchError::InvalidTransition);
        }
        self.paused = false;
        self.running_since_ms = now_ms;
        self.updated_at_ms = now_ms;
        Ok(())
    }

    /// Project one outstanding request per task. The approval store owns the decision.
    pub fn wait_for_approval(&mut self, request: &str, now_ms: u64) -> Result<(), WatchError> {
        self.check_safe(now_ms)?;
        if !valid_approval_id(request) {
            return Err(WatchError::InvalidId);
        }
        if self.claimed_notice_id.is_some()
            || self
                .pending_approval_id
                .as_deref()
                .is_some_and(|id| id != request)
        {
            return Err(WatchError::InvalidTransition);
        }
        self.pending_approval_id = Some(request.into());
        self.updated_at_ms = now_ms;
        Ok(())
    }

    /// Trusted host only, after revalidation. This is not an execution grant.
    pub fn clear_approval_wait(&mut self, request: &str, now_ms: u64) -> Result<(), WatchError> {
        self.check_safe(now_ms)?;
        if self.pending_approval_id.as_deref() != Some(request) {
            return Err(WatchError::InvalidTransition);
        }
        self.pending_approval_id = None;
        self.running_since_ms = now_ms;
        self.updated_at_ms = now_ms;
        Ok(())
    }

    pub fn complete(&mut self, now_ms: u64) -> Result<(), WatchError> {
        if self.delegation.is_some() {
            return Err(WatchError::InvalidTransition);
        }
        self.finish(now_ms)
    }

    fn finish(&mut self, now_ms: u64) -> Result<(), WatchError> {
        self.check_safe(now_ms)?;
        if self.paused {
            return Err(WatchError::Paused);
        }
        if self.pending_approval_id.is_some() {
            return Err(WatchError::WaitingForApproval);
        }
        if self.balance.is_some() {
            return Err(WatchError::InvalidTransition);
        }
        if self.claimed_notice_id.is_some() {
            return Err(WatchError::InvalidTransition);
        }
        self.completed = true;
        self.updated_at_ms = now_ms;
        Ok(())
    }

    pub fn cancel(&mut self, now_ms: u64) -> Result<(), WatchError> {
        self.check_active(now_ms)?;
        self.cancelled = true;
        self.pending_approval_id = None;
        self.paused = false;
        self.balance = None;
        self.updated_at_ms = now_ms;
        Ok(())
    }

    pub fn balance_exhausted(&mut self, now_ms: u64) -> Result<(), WatchError> {
        self.check_safe(now_ms)?;
        if self.balance.is_some()
            || self
                .delegation
                .as_ref()
                .is_some_and(|d| d.phase != DeliveryPhase::Started)
        {
            return Err(WatchError::InvalidTransition);
        }
        self.claimed_notice_id = None;
        self.balance = Some(BalanceWait {
            since_ms: now_ms,
            pending: None,
        });
        self.updated_at_ms = now_ms;
        Ok(())
    }

    /// Automatic recovery cannot resolve an uncertain external effect.
    pub fn mark_side_effect_unknown(&mut self, now_ms: u64) -> Result<(), WatchError> {
        self.check_active(now_ms)?;
        self.side_effect_unknown = true;
        self.balance = None;
        self.updated_at_ms = now_ms;
        Ok(())
    }

    fn check_notice(
        &self,
        notice: &BalanceNotice,
        since_ms: u64,
        now_ms: u64,
    ) -> Result<(), WatchError> {
        if !valid_id(&notice.notice_id)
            || !valid_id(&notice.provider_id)
            || !valid_id(&notice.account_id)
        {
            return Err(WatchError::InvalidId);
        }
        if notice.provider_id != self.provider_id || notice.account_id != self.account_id {
            return Err(WatchError::AccountMismatch);
        }
        if notice.issued_at_ms <= since_ms || notice.issued_at_ms > now_ms {
            return Err(WatchError::StaleNotice);
        }
        if notice.expires_at_ms <= now_ms {
            return Err(WatchError::ExpiredNotice);
        }
        Ok(())
    }

    pub fn notify_available(
        &mut self,
        notice: &BalanceNotice,
        now_ms: u64,
    ) -> Result<(), WatchError> {
        self.check_safe(now_ms)?;
        if self.accepted_notice_ids.contains(&notice.notice_id) {
            return Err(WatchError::DuplicateNotice);
        }
        let wait = self.balance.as_ref().ok_or(WatchError::InvalidTransition)?;
        self.check_notice(notice, wait.since_ms, now_ms)?;
        if wait
            .pending
            .as_ref()
            .is_some_and(|n| n.expires_at_ms > now_ms)
        {
            return Err(WatchError::InvalidTransition);
        }
        self.accepted_notice_ids.insert(notice.notice_id.clone());
        self.balance = Some(BalanceWait {
            since_ms: wait.since_ms,
            pending: Some(notice.clone()),
        });
        self.updated_at_ms = now_ms;
        Ok(())
    }

    pub fn claim_wakeup(&mut self, now_ms: u64) -> Result<String, WatchError> {
        self.check_safe(now_ms)?;
        if self.paused {
            return Err(WatchError::Paused);
        }
        if self.pending_approval_id.is_some() {
            return Err(WatchError::WaitingForApproval);
        }
        let wait = self.balance.as_ref().ok_or(WatchError::NoWakeup)?;
        let notice = wait.pending.as_ref().ok_or(WatchError::NoWakeup)?;
        self.check_notice(notice, wait.since_ms, now_ms)?;
        let id = notice.notice_id.clone();
        self.claimed_notice_id = Some(id.clone());
        self.balance = None;
        self.running_since_ms = now_ms;
        self.updated_at_ms = now_ms;
        Ok(id)
    }

    /// Both running agents and outstanding claims owe a liveness signal.
    pub fn report(&self, now_ms: u64, timeout_ms: u64) -> WatchReport {
        let pending = self
            .balance
            .as_ref()
            .and_then(|wait| wait.pending.as_ref())
            .filter(|notice| notice.expires_at_ms > now_ms);
        let status = if self.completed {
            WatchStatus::Completed
        } else if self.cancelled {
            WatchStatus::Cancelled
        } else if self.side_effect_unknown {
            WatchStatus::SideEffectUnknown
        } else if self.paused {
            WatchStatus::Paused
        } else if self.pending_approval_id.is_some() {
            WatchStatus::WaitingForApproval
        } else if pending.is_some() {
            WatchStatus::WakePending
        } else if self.balance.is_some() {
            WatchStatus::WaitingForBalance
        } else if self.claimed_notice_id.is_some() {
            WatchStatus::WakeClaimed
        } else if let Some(d) = &self.delegation {
            match d.phase {
                DeliveryPhase::Queued => WatchStatus::Queued,
                DeliveryPhase::Started => WatchStatus::Running,
                _ => WatchStatus::AwaitingReview,
            }
        } else {
            WatchStatus::Running
        };
        let monitored_since = self.last_heartbeat_ms.max(self.running_since_ms);
        WatchReport {
            agent_id: self.agent_id.clone(),
            task_id: self.task_id.clone(),
            provider_id: self.provider_id.clone(),
            account_id: self.account_id.clone(),
            created_at_ms: self.created_at_ms,
            updated_at_ms: self.updated_at_ms,
            last_heartbeat_ms: self.last_heartbeat_ms,
            status,
            paused: self.paused,
            pending_approval_id: self.pending_approval_id.clone(),
            lost: matches!(status, WatchStatus::Running | WatchStatus::WakeClaimed)
                && now_ms.saturating_sub(monitored_since) >= timeout_ms,
            side_effect_unknown: self.side_effect_unknown,
            waiting_since_ms: self.balance.as_ref().map(|wait| wait.since_ms),
            pending_notice_id: pending.map(|notice| notice.notice_id.clone()),
            claimed_notice_id: self.claimed_notice_id.clone(),
            delegation: self.delegation.as_ref().map(|d| DelegationReport {
                attempt_id: d.attempt_id.clone(),
                phase: d.phase,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(id: &str) -> AgentWatch {
        AgentWatch::new("agent", id, "provider", "account", 10).unwrap()
    }

    fn notice() -> BalanceNotice {
        BalanceNotice {
            notice_id: "available".into(),
            provider_id: "provider".into(),
            account_id: "account".into(),
            issued_at_ms: 30,
            expires_at_ms: 50,
        }
    }

    fn reload(watch: &AgentWatch) -> AgentWatch {
        let restored: AgentWatch =
            serde_json::from_slice(&serde_json::to_vec(watch).unwrap()).unwrap();
        restored.validate().unwrap();
        restored
    }

    #[test]
    fn restored_snapshots_reject_inconsistent_ids_times_states_and_notices() {
        use serde_json::json;

        let mut watch = task("one");
        watch.balance_exhausted(20).unwrap();
        watch.notify_available(&notice(), 30).unwrap();
        let snapshot = serde_json::to_value(&watch).unwrap();
        for (pointer, value) in [
            ("/agent_id", json!("")),
            ("/task_id", json!("bad/id")),
            ("/provider_id", json!("bad id")),
            ("/account_id", json!("x".repeat(129))),
            ("/created_at_ms", json!(11)),
            ("/updated_at_ms", json!(29)),
            ("/last_heartbeat_ms", json!(31)),
            ("/running_since_ms", json!(9)),
            ("/balance/since_ms", json!(9)),
            ("/completed", json!(true)),
            ("/cancelled", json!(true)),
            ("/side_effect_unknown", json!(true)),
            ("/balance/pending/account_id", json!("another")),
            ("/balance/pending/provider_id", json!("another")),
            ("/balance/pending/notice_id", json!("unknown")),
            ("/balance/pending/issued_at_ms", json!(20)),
            ("/balance/pending/expires_at_ms", json!(30)),
            ("/accepted_notice_ids", json!([])),
            ("/accepted_notice_ids", json!(["available", "bad id"])),
        ] {
            let mut corrupted = snapshot.clone();
            *corrupted.pointer_mut(pointer).unwrap() = value;
            let restored: AgentWatch = serde_json::from_value(corrupted).unwrap();
            assert!(restored.validate().is_err(), "{pointer}");
        }
        watch.heartbeat(55).unwrap();
        let mut restored = reload(&watch);
        assert_eq!(restored.claim_wakeup(55), Err(WatchError::ExpiredNotice));
    }

    #[test]
    fn restored_terminal_states_reject_conflicts_but_keep_uncertainty_on_cancel() {
        let mut watch = task("one");
        watch.mark_side_effect_unknown(20).unwrap();
        watch.cancel(21).unwrap();
        assert!(reload(&watch).report(22, 1).side_effect_unknown);
        watch.paused = true;
        assert_eq!(watch.validate(), Err(WatchError::InvalidSnapshot));
        watch.paused = false;
        watch.completed = true;
        assert_eq!(watch.validate(), Err(WatchError::InvalidSnapshot));
        watch.cancelled = false;
        assert_eq!(watch.validate(), Err(WatchError::InvalidSnapshot));
    }

    #[test]
    fn completed_is_terminal_and_never_lost() {
        let mut watch = task("one");
        watch.complete(20).unwrap();
        let mut watch = reload(&watch);
        let report = watch.report(u64::MAX, 1);
        assert_eq!(report.status, WatchStatus::Completed);
        assert!(!report.lost);
        assert_eq!(watch.cancel(21), Err(WatchError::Completed));
        assert_eq!(watch.heartbeat(21), Err(WatchError::Completed));
        assert_eq!(watch.claim_wakeup(21), Err(WatchError::Completed));
        assert_eq!(watch.balance_exhausted(21), Err(WatchError::Completed));
        assert_eq!(watch.report(u64::MAX, 1), report);
    }

    #[test]
    fn heartbeats_and_controls_are_task_local_and_resume_resets_grace() {
        let mut first = task("one");
        let mut second = task("two");
        first.heartbeat(15).unwrap();
        assert!(!first.report(24, 10).lost);
        assert!(first.report(25, 10).lost);
        first.heartbeat(26).unwrap();
        assert!(!first.report(26, 10).lost);
        second.pause(11).unwrap();
        assert_eq!(second.complete(12), Err(WatchError::Paused));
        assert!(!second.report(100, 10).lost);
        assert!(first.report(100, 10).lost);
        second.resume(100).unwrap();
        assert!(!second.report(109, 10).lost);
        assert!(second.report(110, 10).lost);
        assert_eq!(second.report(110, 10).last_heartbeat_ms, 10);
        second.cancel(111).unwrap();
        assert_eq!(first.report(111, 10).status, WatchStatus::Running);
        assert_eq!(second.report(111, 10).status, WatchStatus::Cancelled);
        assert!(!second.report(200, 10).lost);
    }

    #[test]
    fn paused_notification_survives_reload_and_claim_resets_grace_once() {
        let mut watch = task("one");
        watch.balance_exhausted(20).unwrap();
        assert_eq!(watch.complete(20), Err(WatchError::InvalidTransition));
        watch.pause(21).unwrap();
        watch.notify_available(&notice(), 30).unwrap();
        let mut watch = reload(&watch);
        assert_eq!(watch.report(31, 5).status, WatchStatus::Paused);
        assert_eq!(watch.claim_wakeup(31), Err(WatchError::Paused));
        watch.resume(32).unwrap();
        assert_eq!(watch.report(32, 5).status, WatchStatus::WakePending);
        assert_eq!(watch.claim_wakeup(40).unwrap(), "available");
        let mut watch = reload(&watch);
        assert_eq!(watch.claim_wakeup(40), Err(WatchError::NoWakeup));
        assert!(!watch.report(44, 5).lost);
        assert!(watch.report(45, 5).lost);
        assert_eq!(watch.report(45, 5).last_heartbeat_ms, 10);
        watch.balance_exhausted(46).unwrap();
        let mut replay = notice();
        replay.issued_at_ms = 47;
        assert_eq!(
            watch.notify_available(&replay, 47),
            Err(WatchError::DuplicateNotice)
        );
    }

    #[test]
    fn rejects_foreign_stale_same_millisecond_future_and_expired_notices() {
        let mut watch = task("one");
        watch.balance_exhausted(20).unwrap();
        let original = watch.clone();
        let mut foreign = notice();
        foreign.account_id = "other".into();
        assert_eq!(
            watch.notify_available(&foreign, 30),
            Err(WatchError::AccountMismatch)
        );
        let mut foreign = notice();
        foreign.provider_id = "other".into();
        assert_eq!(
            watch.notify_available(&foreign, 30),
            Err(WatchError::AccountMismatch)
        );
        for issued_at_ms in [19, 20, 31] {
            let stale = BalanceNotice {
                issued_at_ms,
                ..notice()
            };
            assert_eq!(
                watch.notify_available(&stale, 30),
                Err(WatchError::StaleNotice)
            );
        }
        assert_eq!(
            watch.notify_available(&notice(), 50),
            Err(WatchError::ExpiredNotice)
        );
        assert_eq!(watch, original);
        assert!(!watch.report(100, 10).lost);
    }

    #[test]
    fn expiry_is_rechecked_at_claim_and_fresh_notice_can_replace_expired_one() {
        let mut watch = task("one");
        watch.balance_exhausted(20).unwrap();
        watch.notify_available(&notice(), 30).unwrap();
        assert_eq!(
            watch.notify_available(&notice(), 31),
            Err(WatchError::DuplicateNotice)
        );
        assert_eq!(watch.claim_wakeup(50), Err(WatchError::ExpiredNotice));
        let report = watch.report(50, 10);
        assert_eq!(report.status, WatchStatus::WaitingForBalance);
        assert!(report.pending_notice_id.is_none());
        let fresh = BalanceNotice {
            notice_id: "fresh".into(),
            issued_at_ms: 50,
            expires_at_ms: 60,
            ..notice()
        };
        watch.notify_available(&fresh, 50).unwrap();
        assert_eq!(watch.claim_wakeup(51).unwrap(), "fresh");
    }

    #[test]
    fn cancellation_or_uncertain_effect_blocks_pending_wake() {
        let mut watch = task("one");
        watch.balance_exhausted(20).unwrap();
        watch.notify_available(&notice(), 30).unwrap();
        let mut cancelled = watch.clone();
        cancelled.cancel(31).unwrap();
        assert_eq!(cancelled.claim_wakeup(32), Err(WatchError::Cancelled));
        assert_eq!(cancelled.heartbeat(32), Err(WatchError::Cancelled));
        assert_eq!(cancelled.resume(32), Err(WatchError::Cancelled));
        watch.mark_side_effect_unknown(31).unwrap();
        let mut watch = reload(&watch);
        assert_eq!(watch.report(32, 5).status, WatchStatus::SideEffectUnknown);
        assert_eq!(watch.claim_wakeup(32), Err(WatchError::SideEffectUnknown));
        assert_eq!(
            watch.notify_available(&notice(), 32),
            Err(WatchError::SideEffectUnknown)
        );
        assert_eq!(watch.complete(32), Err(WatchError::SideEffectUnknown));
        assert_eq!(watch.resume(32), Err(WatchError::SideEffectUnknown));
        watch.cancel(33).unwrap();
        assert!(watch.report(34, 5).side_effect_unknown);
    }

    #[test]
    fn identifiers_are_bounded_ascii_and_clock_cannot_regress() {
        let mut watch = task(&"Aa0-_.".repeat(21));
        assert!(valid_id(&"x".repeat(128)));
        assert_eq!(watch.pause(9), Err(WatchError::ClockRegression));
        watch.balance_exhausted(20).unwrap();
        for invalid in ["", "a b", "中", "a/b", "a:b", &"x".repeat(129)] {
            assert_eq!(
                AgentWatch::new("agent", "task", "provider", invalid, 10),
                Err(WatchError::InvalidId)
            );
            let bad = BalanceNotice {
                notice_id: invalid.into(),
                ..notice()
            };
            assert_eq!(watch.notify_available(&bad, 30), Err(WatchError::InvalidId));
        }
    }
}
