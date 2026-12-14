//! Host-authenticated balance recovery. A persisted claim is at most once per
//! task and notice. A crash after the claim requires host reconciliation.

use crate::agent_watch::{BalanceNotice, WatchError, WatchReport, WatchStatus};
use crate::agent_watch_store::WatchStore;
use std::io;
use std::time::{SystemTime, UNIX_EPOCH};

/// Trusted host decisions for one task. Obtain `expected` with a heartbeat
/// timeout of `u64::MAX`. Times are Unix milliseconds.
#[derive(Debug, Clone)]
pub struct WakeGuard {
    pub expected: WatchReport,
    pub authorized: bool,
    pub budget_available: bool,
    pub side_effects_clear: bool,
    pub approved_version: u64,
    pub current_version: u64,
    pub confirmed_at_ms: u64,
    pub expires_at_ms: u64,
}

impl WakeGuard {
    fn check(&self, now: u64) -> Result<(), WatchError> {
        if !self.authorized
            || !self.budget_available
            || self.approved_version != self.current_version
            || self.confirmed_at_ms < self.expected.updated_at_ms
            || self.confirmed_at_ms > now
            || now >= self.expires_at_ms
        {
            return Err(WatchError::InvalidTransition);
        }
        if !self.side_effects_clear || self.expected.side_effect_unknown {
            return Err(WatchError::SideEffectUnknown);
        }
        Ok(())
    }
}

/// Supply a new trusted notice, or None to claim the pending notice in the
/// confirmed report. The callback receives (task_id, notice_id) outside the lock.
/// The executor must fence the action and recheck live authority and budget at
/// the effect boundary. The task can change after the final local check.
/// The worker must acknowledge the persisted notice before sending heartbeats.
pub fn dispatch_wakeup(
    store: &WatchStore,
    guard: &WakeGuard,
    notice: Option<&BalanceNotice>,
    execute: impl FnOnce(&str, &str) -> io::Result<()>,
) -> io::Result<()> {
    dispatch(store, guard, notice, execute, || {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as u64)
    })
}

fn dispatch(
    store: &WatchStore,
    guard: &WakeGuard,
    notice: Option<&BalanceNotice>,
    execute: impl FnOnce(&str, &str) -> io::Result<()>,
    clock: impl Fn() -> u64,
) -> io::Result<()> {
    let task = guard.expected.task_id.as_str();
    let (id, mut pending, claimed, claimed_at) = store.update(task, |watch| {
        let now = clock();
        guard.check(now)?;
        let current = watch.report(now, u64::MAX);
        if current != guard.expected {
            return Err(WatchError::InvalidTransition);
        }
        match (current.status, notice) {
            (WatchStatus::WaitingForBalance, Some(new)) => watch.notify_available(new, now)?,
            (WatchStatus::WakePending, None) => {}
            _ => return Err(WatchError::InvalidTransition),
        }
        let pending = watch.clone();
        let id = watch.claim_wakeup(now)?;
        Ok((id, pending, watch.clone(), now))
    })?;

    // Read the published snapshot again without rewriting it or holding a lock.
    let read_at = clock();
    let current = store
        .reports(read_at, u64::MAX)?
        .into_iter()
        .find(|row| row.task_id == task)
        .ok_or(io::ErrorKind::NotFound)?;
    if current.status != WatchStatus::WakeClaimed || current != claimed.report(read_at, u64::MAX) {
        return Err(io::Error::other("task changed after wakeup claim"));
    }
    // Sync and reread can outlast either validity window. Recheck the original
    // notice on a private copy, including when recovering a pending notice.
    let now = clock();
    if read_at < claimed_at || now < read_at {
        return Err(io::Error::other(WatchError::ClockRegression));
    }
    guard.check(now).map_err(io::Error::other)?;
    pending.claim_wakeup(now).map_err(io::Error::other)?;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| execute(task, &id)))
        .unwrap_or_else(|_| Err(io::Error::other("wakeup callback panicked")));
    if let Err(error) = result {
        let now = clock().max(claimed_at);
        store
            .update(task, |watch| {
                if *watch != claimed {
                    return Err(WatchError::InvalidTransition);
                }
                watch.mark_side_effect_unknown(now)
            })
            .map_err(|mark_error| {
                if mark_error
                    .get_ref()
                    .and_then(|e| e.downcast_ref::<WatchError>())
                    == Some(&WatchError::InvalidTransition)
                {
                    io::Error::other(
                        "wakeup callback failed after task changed; reconcile externally",
                    )
                } else {
                    io::Error::other("wakeup callback failed and uncertainty could not be recorded")
                }
            })?;
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_watch::AgentWatch;
    use std::cell::Cell;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Barrier;

    fn notice() -> BalanceNotice {
        BalanceNotice {
            notice_id: "credit-1".into(),
            provider_id: "provider".into(),
            account_id: "account".into(),
            issued_at_ms: 21,
            expires_at_ms: 100,
        }
    }

    fn report(store: &WatchStore) -> WatchReport {
        store.reports(30, u64::MAX).unwrap().pop().unwrap()
    }

    fn fixture(pending: bool) -> (tempfile::TempDir, WatchStore, WakeGuard) {
        let dir = tempfile::tempdir().unwrap();
        let store = WatchStore::new(dir.path().join("watch.json"));
        let mut watch = AgentWatch::new("agent", "task", "provider", "account", 10).unwrap();
        watch.balance_exhausted(20).unwrap();
        if pending {
            watch.notify_available(&notice(), 22).unwrap();
        }
        store.register(watch).unwrap();
        let guard = WakeGuard {
            expected: report(&store),
            authorized: true,
            budget_available: true,
            side_effects_clear: true,
            approved_version: 4,
            current_version: 4,
            confirmed_at_ms: 25,
            expires_at_ms: 90,
        };
        (dir, store, guard)
    }

    #[test]
    fn credit_during_approval_survives_reopen_but_never_grants_permission() {
        for expires_at_ms in [30, 100] {
            let (dir, store, mut guard) = fixture(false);
            let credit = BalanceNotice {
                expires_at_ms,
                ..notice()
            };
            store
                .update("task", |w| w.wait_for_approval("req", 21))
                .unwrap();
            store
                .update("task", |w| w.notify_available(&credit, 22))
                .unwrap();
            drop(store);
            let reopened = WatchStore::new(dir.path().join("watch.json"));
            guard.expected = reopened.reports(26, u64::MAX).unwrap().pop().unwrap();
            assert_eq!(guard.expected.status, WatchStatus::WaitingForApproval);
            let calls = Cell::new(0);
            let execute = |_: &str, _: &str| {
                calls.set(calls.get() + 1);
                Ok(())
            };
            assert!(dispatch(&reopened, &guard, None, execute, || 26).is_err());
            assert_eq!(calls.get(), 0);
            reopened
                .update("task", |w| w.clear_approval_wait("req", 29))
                .unwrap();
            guard.expected = report(&reopened);
            guard.confirmed_at_ms = 30;
            let valid = expires_at_ms > 30;
            assert_eq!(
                dispatch(&reopened, &guard, None, execute, || 30).is_ok(),
                valid
            );
            assert!(dispatch(&reopened, &guard, None, execute, || 30).is_err());
            assert_eq!(calls.get(), usize::from(valid));
        }
    }

    #[test]
    fn only_one_concurrent_dispatch_and_no_replay_after_reopen() {
        let (dir, store, guard) = fixture(false);
        let path = dir.path().join("watch.json");
        let calls = AtomicUsize::new(0);
        let start = Barrier::new(6);
        let attempt = || {
            let handle = WatchStore::new(&path);
            dispatch(
                &handle,
                &guard,
                Some(&notice()),
                |task, id| {
                    calls.fetch_add(1, Ordering::SeqCst);
                    assert_eq!((task, id), ("task", "credit-1"));
                    assert_eq!(report(&store).status, WatchStatus::WakeClaimed);
                    handle.update(task, |watch| watch.acknowledge_wakeup(id, 31))
                },
                || 30,
            )
        };
        std::thread::scope(|scope| {
            let workers: Vec<_> = (0..6)
                .map(|_| {
                    scope.spawn(|| {
                        start.wait();
                        attempt()
                    })
                })
                .collect();
            let successes = workers
                .into_iter()
                .map(|worker| worker.join().unwrap())
                .filter(Result::is_ok)
                .count();
            assert_eq!(successes, 1);
        });
        assert!(attempt().is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(report(&store).last_heartbeat_ms, 31);
        assert_eq!(report(&store).status, WatchStatus::Running);
    }

    #[test]
    fn pending_notice_recovers_after_reopen_and_failure_is_durable() {
        let (dir, store, guard) = fixture(true);
        drop(store);
        let path = dir.path().join("watch.json");
        let calls = Cell::new(0);
        for _ in 0..2 {
            let reopened = WatchStore::new(&path);
            let result = dispatch(
                &reopened,
                &guard,
                None,
                |_, id| {
                    calls.set(calls.get() + 1);
                    assert_eq!(id, "credit-1");
                    Err(io::Error::other("simulated failure"))
                },
                || 30,
            );
            assert!(result.is_err());
            assert_eq!(report(&reopened).status, WatchStatus::SideEffectUnknown);
        }
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn invalid_guards_or_wrong_account_leave_wait_untouched() {
        let (_dir, store, guard) = fixture(false);
        let calls = Cell::new(0);
        let reject = |check: &WakeGuard, notice: &BalanceNotice| {
            let result = dispatch(
                &store,
                check,
                Some(notice),
                |_, _| {
                    calls.set(calls.get() + 1);
                    Ok(())
                },
                || 30,
            );
            assert!(result.is_err());
            assert_eq!(report(&store), guard.expected);
        };
        let changes: [fn(&mut WakeGuard); 7] = [
            |g| g.authorized = false,
            |g| g.budget_available = false,
            |g| g.side_effects_clear = false,
            |g| g.current_version += 1,
            |g| g.expires_at_ms = 30,
            |g| g.confirmed_at_ms = 31,
            |g| g.expected.agent_id = "other".into(),
        ];
        for change in changes {
            let mut invalid = guard.clone();
            change(&mut invalid);
            reject(&invalid, &notice());
        }
        let mut other = notice();
        other.account_id = "other".into();
        reject(&guard, &other);
        assert_eq!(calls.get(), 0);
    }

    #[test]
    fn cancellation_or_pause_after_claim_prevents_callback() {
        for cancel in [true, false] {
            let (_dir, store, guard) = fixture(true);
            let ticks = Cell::new(0);
            let called = Cell::new(false);
            let result = dispatch(
                &store,
                &guard,
                None,
                |_, _| {
                    called.set(true);
                    Ok(())
                },
                || {
                    let tick = ticks.get();
                    ticks.set(tick + 1);
                    if tick == 1 {
                        store
                            .update("task", |w| if cancel { w.cancel(31) } else { w.pause(31) })
                            .unwrap();
                    }
                    30 + tick
                },
            );
            assert!(result.is_err());
            assert!(!called.get());
            let expected = if cancel {
                WatchStatus::Cancelled
            } else {
                WatchStatus::Paused
            };
            assert_eq!(report(&store).status, expected);
        }
    }

    #[test]
    fn callback_failure_does_not_overwrite_a_newer_task_state() {
        let (_dir, store, guard) = fixture(false);
        let result = dispatch(
            &store,
            &guard,
            Some(&notice()),
            |task, _| {
                store.update(task, |watch| watch.balance_exhausted(31))?;
                Err(io::Error::other("host rejected execution"))
            },
            || 30,
        );
        assert!(result.is_err());
        let current = report(&store);
        assert_eq!(current.status, WatchStatus::WaitingForBalance);
        assert_eq!(current.waiting_since_ms, Some(31));
        assert!(!current.side_effect_unknown);
    }

    #[test]
    fn approval_and_persisted_notice_must_still_be_fresh_after_sync() {
        for expiry in [90, 100] {
            let (_dir, store, mut guard) = fixture(true);
            if expiry == 100 {
                guard.expires_at_ms = 200;
            }
            let called = Cell::new(false);
            let ticks = Cell::new(0);
            let result = dispatch(
                &store,
                &guard,
                None,
                |_, _| {
                    called.set(true);
                    Ok(())
                },
                || {
                    ticks.set(ticks.get() + 1);
                    if ticks.get() < 3 {
                        30
                    } else {
                        expiry
                    }
                },
            );
            assert!(result.is_err());
            assert!(!called.get());
            assert!(!report(&store).side_effect_unknown);
            assert_eq!(report(&store).status, WatchStatus::WakeClaimed);
        }
    }
}
