use std::fs;
use std::process::{Command, Output};
use std::sync::Barrier;
use std::thread;

use steerbox::agent_watch::{AgentWatch, BalanceNotice, WatchError, WatchReport, WatchStatus};
use steerbox::agent_watch_store::WatchStore;
use steerbox::runtime_config::RuntimeConfig;

fn watch(task: &str) -> AgentWatch {
    AgentWatch::new("agent", task, "provider", "account", 10).unwrap()
}

fn notice() -> BalanceNotice {
    BalanceNotice {
        notice_id: "notice-1".into(),
        provider_id: "provider".into(),
        account_id: "account".into(),
        issued_at_ms: 21,
        expires_at_ms: 100,
    }
}

#[test]
fn reports_on_missing_store_create_neither_directories_nor_files() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["watch.json", "absent/watch.json"] {
        let store = WatchStore::new(dir.path().join(name));
        assert!(store.reports(30, 10).unwrap().is_empty());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}

#[test]
fn approval_wait_survives_restart_and_does_not_block_an_independent_task() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("watch.json");
    let store = WatchStore::new(&path);
    let id = "loop:step:publish:approval";
    store.register(watch("a")).unwrap();
    store.register(watch("b")).unwrap();
    assert!(!fs::read_to_string(&path)
        .unwrap()
        .contains("pending_approval_id"));
    store.update("a", |w| w.wait_for_approval(id, 11)).unwrap();
    store.update("b", |w| w.complete(12)).unwrap();
    let reopened = WatchStore::new(&path);
    let reports = reopened.reports(86_400_000, 50).unwrap();
    assert_eq!(reports[0].status, WatchStatus::WaitingForApproval);
    assert_eq!(reports[0].pending_approval_id.as_deref(), Some(id));
    assert!(!reports[0].lost);
    assert_eq!(reports[1].status, WatchStatus::Completed);
    assert!(reopened.update("a", |w| w.complete(20)).is_err());
    assert!(reopened
        .update("a", |w| w.wait_for_approval("other", 20))
        .is_err());
    assert!(reopened
        .update("a", |w| w.clear_approval_wait("other", 20))
        .is_err());
    reopened
        .update("a", |w| w.clear_approval_wait(id, 86_400_001))
        .unwrap();
    assert!(!reopened.reports(86_400_002, 50).unwrap()[0].lost);
    assert!(reopened.reports(86_400_051, 50).unwrap()[0].lost);
}

#[test]
fn approval_is_independent_of_pause_balance_and_cancellation() {
    let mut task = watch("a");
    assert_eq!(
        task.wait_for_approval("bad/id", 11),
        Err(WatchError::InvalidId)
    );
    task.balance_exhausted(20).unwrap();
    task.wait_for_approval("req", 21).unwrap();
    task.notify_available(&notice(), 22).unwrap();
    task.pause(23).unwrap();
    assert_eq!(task.report(24, 1).status, WatchStatus::Paused);
    task.resume(25).unwrap();
    assert_eq!(task.claim_wakeup(26), Err(WatchError::WaitingForApproval));
    let mut uncertain = task.clone();
    uncertain.mark_side_effect_unknown(27).unwrap();
    assert_eq!(
        uncertain.report(28, 1).status,
        WatchStatus::SideEffectUnknown
    );
    assert_eq!(
        uncertain.clear_approval_wait("req", 28),
        Err(WatchError::SideEffectUnknown)
    );
    let mut cancelled = task.clone();
    cancelled.cancel(27).unwrap();
    assert_eq!(
        cancelled.clear_approval_wait("req", 28),
        Err(WatchError::Cancelled)
    );
    task.pause(27).unwrap();
    task.clear_approval_wait("req", 28).unwrap();
    assert_eq!(task.claim_wakeup(29), Err(WatchError::Paused));
    task.resume(30).unwrap();
    assert_eq!(task.claim_wakeup(31).unwrap(), "notice-1");
    assert_eq!(
        task.wait_for_approval("req", 32),
        Err(WatchError::InvalidTransition)
    );
}

#[test]
fn independent_stores_claim_one_wakeup_exactly_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("watch.json");
    let store = WatchStore::new(&path);
    store.register(watch("a")).unwrap();
    store.update("a", |w| w.balance_exhausted(20)).unwrap();
    store
        .update("a", |w| w.notify_available(&notice(), 22))
        .unwrap();
    drop(store);

    const WORKERS: usize = 8;
    let start = Barrier::new(WORKERS);
    let claims = thread::scope(|scope| {
        let workers: Vec<_> = (0..WORKERS)
            .map(|_| {
                scope.spawn(|| {
                    let store = WatchStore::new(&path);
                    start.wait();
                    store.update("a", |w| w.claim_wakeup(23))
                })
            })
            .collect();
        workers
            .into_iter()
            .filter_map(|worker| match worker.join().unwrap() {
                Ok(id) => Some(id),
                Err(error) => {
                    assert_eq!(
                        error.get_ref().and_then(|e| e.downcast_ref::<WatchError>()),
                        Some(&WatchError::NoWakeup),
                        "{error:?}"
                    );
                    None
                }
            })
            .collect::<Vec<_>>()
    });
    assert_eq!(claims, ["notice-1"]);

    let reopened = WatchStore::new(&path);
    let reports = reopened.reports(24, 50).unwrap();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].status, WatchStatus::WakeClaimed);
    assert_eq!(reports[0].claimed_notice_id.as_deref(), Some("notice-1"));
    assert!(reopened.update("a", |w| w.heartbeat(24)).is_err());
    assert!(reopened
        .update("a", |w| w.acknowledge_wakeup("other", 24))
        .is_err());
    reopened
        .update("a", |w| w.acknowledge_wakeup("notice-1", 24))
        .unwrap();
    assert_eq!(reports[0].pending_notice_id, None);
    assert_eq!(reports[0].waiting_since_ms, None);
    assert!(reopened.update("a", |w| w.claim_wakeup(24)).is_err());
    reopened.update("a", |w| w.balance_exhausted(25)).unwrap();
    let mut replay = notice();
    replay.issued_at_ms = 26;
    let error = reopened
        .update("a", |w| w.notify_available(&replay, 27))
        .unwrap_err();
    assert_eq!(
        error.get_ref().and_then(|e| e.downcast_ref::<WatchError>()),
        Some(&WatchError::DuplicateNotice)
    );
}

#[test]
fn rejected_changes_and_duplicate_registration_preserve_existing_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("watch.json");
    let store = WatchStore::new(&path);
    store.register(watch("a")).unwrap();
    store.update("a", |w| w.pause(15)).unwrap();
    let before = fs::read(&path).unwrap();
    let mut invoked = false;
    let result = store.update("a", |w| {
        w.cancel(16)?;
        invoked = true;
        Err::<(), _>(WatchError::InvalidTransition)
    });
    assert!(invoked);
    assert!(result.is_err());
    assert_eq!(fs::read(&path).unwrap(), before);
    assert!(store.update("missing", |w| w.pause(17)).is_err());
    assert_eq!(fs::read(&path).unwrap(), before);
    assert!(store.register(watch("a")).is_err());
    assert_eq!(fs::read(&path).unwrap(), before);
    let reports = WatchStore::new(path).reports(20, 5).unwrap();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].status, WatchStatus::Paused);
}

#[test]
fn failed_snapshot_replacement_leaves_wakeup_available_after_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("watch.json");
    let store = WatchStore::new(&path);
    let mut task = watch("a");
    task.balance_exhausted(20).unwrap();
    task.notify_available(&notice(), 22).unwrap();
    store.register(task).unwrap();
    let before = fs::read(&path).unwrap();
    let original = dir.path().join("original.json");
    let result = store.update("a", |w| {
        let id = w.claim_wakeup(23)?;
        // Block atomic replacement after loading the snapshot, even when run as root.
        fs::rename(&path, &original).unwrap();
        fs::create_dir(&path).unwrap();
        Ok(id)
    });
    assert!(result.is_err());
    assert!(path.is_dir());
    fs::remove_dir(&path).unwrap();
    fs::rename(original, &path).unwrap();
    assert_eq!(fs::read(&path).unwrap(), before);
    let reopened = WatchStore::new(path);
    assert_eq!(
        reopened.update("a", |w| w.claim_wakeup(24)).unwrap(),
        "notice-1"
    );
}

#[test]
fn malformed_store_is_never_overwritten_or_treated_as_empty() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("watch.json");
    let partial = b"{";
    fs::write(&path, partial).unwrap();
    let store = WatchStore::new(&path);
    assert!(store.reports(20, 5).is_err());
    assert!(store.update("a", |w| w.heartbeat(20)).is_err());
    assert!(store.register(watch("a")).is_err());
    assert_eq!(fs::read(path).unwrap(), partial);
}

#[test]
fn reopened_store_preserves_independent_tasks_and_reports_without_writing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("watch.json");
    {
        let first = WatchStore::new(&path);
        let second = WatchStore::new(&path);
        first.register(watch("a")).unwrap();
        second.register(watch("b")).unwrap();
        first.update("a", |w| w.balance_exhausted(20)).unwrap();
        second.update("b", |w| w.heartbeat(30)).unwrap();
        first
            .update("a", |w| w.notify_available(&notice(), 31))
            .unwrap();
    }

    // Copy only the snapshot so a read that creates a lock file is observable.
    let snapshot = tempfile::tempdir().unwrap();
    let copy = snapshot.path().join("watch.json");
    fs::copy(&path, &copy).unwrap();
    let reopened = WatchStore::new(&copy);
    let mut reports = reopened.reports(40, 10).unwrap();
    reports.sort_by(|a, b| a.task_id.cmp(&b.task_id));
    assert_eq!(reports.len(), 2);
    assert_eq!(reports[0].task_id, "a");
    assert_eq!(reports[0].status, WatchStatus::WakePending);
    assert_eq!(reports[0].pending_notice_id.as_deref(), Some("notice-1"));
    assert!(!reports[0].lost);
    assert_eq!(reports[1].task_id, "b");
    assert_eq!(reports[1].last_heartbeat_ms, 30);
    assert!(reports[1].lost);
    let expired = reopened.reports(100, 10).unwrap();
    let a = expired.iter().find(|r| r.task_id == "a").unwrap();
    assert_eq!(a.status, WatchStatus::WaitingForBalance);
    assert_eq!(a.pending_notice_id, None);
    assert_eq!(fs::read(copy).unwrap(), fs::read(path).unwrap());
    assert_eq!(fs::read_dir(snapshot.path()).unwrap().count(), 1);
}

fn cli_project() -> (tempfile::TempDir, RuntimeConfig) {
    fs::create_dir_all("/temp/steerbox").unwrap();
    let dir = tempfile::Builder::new()
        .prefix("agent-status-")
        .tempdir_in("/temp/steerbox")
        .unwrap();
    let name = dir.path().file_name().unwrap().to_str().unwrap();
    let config = RuntimeConfig::default_for_project(name).unwrap();
    (dir, config)
}

fn agent_status(config: &RuntimeConfig, timeout: &str) -> Output {
    let cwd = tempfile::tempdir().unwrap();
    let path = cwd.path().join("settings/config.json");
    config.write_json(&path).unwrap();
    Command::new(env!("CARGO_BIN_EXE_steerbox"))
        .env_clear()
        .current_dir(cwd.path())
        .args(["agent", "status"])
        .arg(path)
        .arg(timeout)
        .output()
        .unwrap()
}

fn cli_reports(config: &RuntimeConfig, timeout: u64) -> Vec<WatchReport> {
    let output = agent_status(config, &timeout.to_string());
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn agent_status_cli_missing_snapshot_returns_empty_array_without_creating_state() {
    let (_dir, config) = cli_project();
    assert!(cli_reports(&config, 100).is_empty());
    assert!(!config.events_path().parent().unwrap().exists());
    assert_eq!(fs::read_dir(&config.data_root).unwrap().count(), 0);
}

#[test]
fn agent_status_cli_reports_project_tasks_using_requested_timeout_without_writes() {
    let (_dir, config) = cli_project();
    let path = config.events_path().with_file_name("agent-watch.json");
    let store = WatchStore::new(&path);
    let running = watch("running");
    let mut waiting = watch("waiting");
    waiting.balance_exhausted(20).unwrap();
    store.register(waiting.clone()).unwrap();
    store.register(running).unwrap();
    let before = fs::read(&path).unwrap();

    for (timeout, lost) in [(1, true), (u64::MAX, false)] {
        let mut reports = cli_reports(&config, timeout);
        reports.sort_by(|a, b| a.task_id.cmp(&b.task_id));
        assert_eq!(reports.len(), 2);
        assert_eq!(reports[0].task_id, "running");
        assert_eq!(reports[0].status, WatchStatus::Running);
        assert_eq!(reports[0].lost, lost);
        assert_eq!(reports[1], waiting.report(30, timeout));
        assert_eq!(fs::read(&path).unwrap(), before);
        assert!(!config.events_path().exists());
    }
}

#[test]
fn agent_status_cli_rejects_invalid_timeouts_and_preserves_corrupt_snapshot() {
    let (_dir, config) = cli_project();
    for timeout in ["0", "invalid"] {
        let output = agent_status(&config, timeout);
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
    }
    let path = config.events_path().with_file_name("agent-watch.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, b"{").unwrap();
    let output = agent_status(&config, "100");
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert_eq!(fs::read(path).unwrap(), b"{");
}

#[test]
fn agent_watch_cli_streams_initial_and_updated_reports() {
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Stdio};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    struct Reporter(Child);
    impl Drop for Reporter {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let (_dir, config) = cli_project();
    config.write_json(config.config_path()).unwrap();
    let path = config.events_path().with_file_name("agent-watch.json");
    let store = WatchStore::new(&path);
    store.register(watch("a")).unwrap();
    thread::scope(|scope| {
        // Drop the reporter before the scope joins its blocking stdout reader.
        let mut reporter = Reporter(
            Command::new(env!("CARGO_BIN_EXE_steerbox"))
                .env_clear()
                .current_dir(&config.data_root)
                .args(["agent", "watch"])
                .arg(config.config_path())
                .args(["1", "100"])
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let stdout = reporter.0.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        scope.spawn(move || {
            for line in BufReader::new(stdout).lines() {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        let next = || {
            let line = rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("missing watch frame")
                .unwrap();
            let frame: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert!(frame["observed_at_ms"].is_u64());
            let tasks: Vec<WatchReport> = serde_json::from_value(frame["tasks"].clone()).unwrap();
            assert_eq!(tasks.len(), 1);
            tasks.into_iter().next().unwrap()
        };
        let initial = next();
        assert_eq!(initial, watch("a").report(30, 1));
        store.update("a", |w| w.balance_exhausted(20)).unwrap();
        let persisted = fs::read(&path).unwrap();
        let mut expected = watch("a");
        expected.balance_exhausted(20).unwrap();
        loop {
            let report = next();
            if report != initial {
                assert_eq!(report, expected.report(30, 1));
                break;
            }
            assert!(
                Instant::now() < deadline,
                "watch kept reporting stale state"
            );
        }
        assert_eq!(fs::read(&path).unwrap(), persisted);
    });
}
