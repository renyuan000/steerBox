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

fn first_notices(config: &RuntimeConfig) -> serde_json::Value {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;
    use std::time::Duration;

    let mut child = Command::new(env!("CARGO_BIN_EXE_steerbox"))
        .env_clear()
        .args(["agent", "notices"])
        .arg(config.config_path())
        .args(["100", "100"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let output = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = thread::spawn(move || {
        let _ = tx.send(BufReader::new(output).lines().next());
    });
    let line = rx.recv_timeout(Duration::from_secs(5));
    let _ = child.kill();
    child.wait().unwrap();
    reader.join().unwrap();
    let line = line.unwrap().unwrap().unwrap();
    assert!(!line.contains("account") && !line.contains("artifact"));
    serde_json::from_str::<serde_json::Value>(&line).unwrap()["notices"].take()
}

#[test]
fn batch_delivery_survives_reporter_restarts_and_partial_receipt() {
    use steerbox::agent_watch::DeliveryPhase;
    let (_dir, config) = cli_project();
    config.write_json(config.config_path()).unwrap();
    let path = config.events_path().with_file_name("agent-watch.json");
    let store = WatchStore::new(&path);
    for (task, attempt) in [("a", "one"), ("b", "two")] {
        let row = AgentWatch::queued("worker", task, attempt, "relay", "account", 1).unwrap();
        store.register(row).unwrap();
        assert!(store.update(task, |w| w.complete(2)).is_err());
        assert!(store
            .update(task, |w| w.submit_result(attempt, "early", 2))
            .is_err());
        store.update(task, |w| w.start_attempt(attempt, 2)).unwrap();
        store
            .update(task, |w| {
                w.submit_result(attempt, &format!("artifact-{task}"), 3)
            })
            .unwrap();
    }
    let bytes = fs::read(&path).unwrap();
    let first = first_notices(&config);
    assert_eq!(first.as_array().unwrap().len(), 2);
    assert_eq!(first[0]["phase"], "result_ready");
    assert_eq!(first[1]["attempt_id"], "two");
    assert_eq!(first_notices(&config), first);
    let fetch = |attempt: &str| {
        Command::new(env!("CARGO_BIN_EXE_steerbox"))
            .env_clear()
            .args(["agent", "result"])
            .arg(config.config_path())
            .args(["a", attempt])
            .output()
            .unwrap()
    };
    let wrong = fetch("two");
    assert!(!wrong.status.success() && wrong.stdout.is_empty());
    let result = fetch("one");
    assert!(result.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&result.stdout).unwrap()["result_id"],
        "artifact-a"
    );
    assert!(store
        .update("a", |w| w.receive_result("two", "artifact-a", 4))
        .is_err());
    assert!(store
        .update("a", |w| w.receive_result("one", "artifact-b", 4))
        .is_err());
    assert!(store
        .update("a", |w| w.submit_result("one", "changed", 4))
        .is_err());
    assert!(store
        .update("a", |w| w.accept_result("one", "artifact-a", "evidence", 4))
        .is_err());
    assert_eq!(fs::read(&path).unwrap(), bytes);
    store
        .update("a", |w| w.receive_result("one", "artifact-a", 4))
        .unwrap();
    let reopened = WatchStore::new(&path);
    reopened
        .update("a", |w| w.submit_result("one", "artifact-a", 3))
        .unwrap();
    reopened
        .update("a", |w| w.receive_result("one", "artifact-a", 4))
        .unwrap();
    assert_eq!(first_notices(&config), serde_json::json!([first[1]]));
    let reports = cli_reports(&config, 1);
    assert_eq!(reports[0].status, WatchStatus::AwaitingReview);
    assert_eq!(
        reports[0].delegation.as_ref().unwrap().phase,
        DeliveryPhase::Received
    );
    assert!(!reports[0].lost && !reports[1].lost);
    reopened.update("a", |w| w.pause(5)).unwrap();
    assert!(reopened
        .update("a", |w| w.accept_result("one", "artifact-a", "proof", 6))
        .is_err());
    reopened.update("a", |w| w.resume(7)).unwrap();
    reopened
        .update("a", |w| w.accept_result("one", "artifact-a", "proof", 8))
        .unwrap();
    assert_eq!(cli_reports(&config, 1)[0].status, WatchStatus::Completed);
    assert_eq!(first_notices(&config), serde_json::json!([first[1]]));
}

#[test]
fn blocked_and_lost_attempts_remain_visible_beside_queued_work() {
    let (_dir, config) = cli_project();
    config.write_json(config.config_path()).unwrap();
    let path = config.events_path().with_file_name("agent-watch.json");
    let store = WatchStore::new(&path);
    for task in ["a", "b", "c", "d"] {
        store
            .register(AgentWatch::queued("worker", task, "try1", "relay", "account", 1).unwrap())
            .unwrap();
        if task != "d" {
            store.update(task, |w| w.start_attempt("try1", 2)).unwrap();
        }
    }
    store.update("a", |w| w.balance_exhausted(3)).unwrap();
    store
        .update("b", |w| w.mark_side_effect_unknown(3))
        .unwrap();
    store.update("b", |w| w.cancel(4)).unwrap();
    let before = fs::read(&path).unwrap();
    for task in ["a", "b", "d"] {
        assert!(store
            .update(task, |w| w.submit_result("try1", "result", 5))
            .is_err());
    }
    let notices = first_notices(&config);
    assert_eq!(notices[0]["status"], "waiting_for_balance");
    assert_eq!(notices[1]["side_effect_unknown"], true);
    assert_eq!(notices[2]["lost"], true);
    assert_eq!(notices[3]["status"], "queued");
    assert_eq!(notices[3]["lost"], false);
    assert_eq!(fs::read(&path).unwrap(), before);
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

fn agent_inbox(config: &RuntimeConfig, extra_args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_steerbox"))
        .env_clear()
        .args(["agent", "inbox"])
        .arg(config.config_path())
        .args(extra_args)
        .output()
        .unwrap()
}

#[test]
fn agent_inbox_cli_rejects_missing_corrupt_and_extra_arguments_without_writes() {
    let (_dir, config) = cli_project();
    config.write_json(config.config_path()).unwrap();
    let data_root_entries = || {
        let mut entries: Vec<_> = fs::read_dir(&config.data_root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        entries.sort();
        entries
    };
    let initial_entries = data_root_entries();
    let snapshot = config.events_path().with_file_name("agent-watch.json");

    for extra_args in [&[][..], &["unexpected"][..]] {
        let output = agent_inbox(&config, extra_args);
        assert!(!output.status.success(), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        assert_eq!(data_root_entries(), initial_entries);
        assert!(!snapshot.exists());
        assert!(!snapshot.parent().unwrap().exists());
    }

    fs::create_dir_all(snapshot.parent().unwrap()).unwrap();
    fs::write(&snapshot, b"{").unwrap();
    let before = fs::read(&snapshot).unwrap();
    let parent_entries = || {
        let mut entries: Vec<_> = fs::read_dir(snapshot.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        entries.sort();
        entries
    };
    let initial_parent_entries = parent_entries();
    let output = agent_inbox(&config, &[]);
    assert!(!output.status.success(), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert_eq!(fs::read(&snapshot).unwrap(), before);
    assert_eq!(parent_entries(), initial_parent_entries);
}

#[test]
fn agent_inbox_cli_projects_pending_results_across_restart() {
    let (_dir, config) = cli_project();
    config.write_json(config.config_path()).unwrap();
    let path = config.events_path().with_file_name("agent-watch.json");
    let store = WatchStore::new(&path);
    let cases = [
        ("j", "worker", "accepted"),
        ("i", "worker", "received"),
        ("h", "worker-two", "ready"),
        ("g", "worker", "paused_approval"),
        ("f", "worker", "unknown"),
        ("e", "worker", "cancelled"),
        ("d", "worker", "approval"),
        ("c", "worker", "paused"),
        ("b", "worker", "received"),
        ("a", "worker", "ready"),
    ];
    for (task, agent, state) in cases {
        let attempt = format!("attempt-{task}");
        let result = format!("private-result-{task}");
        store
            .register(
                AgentWatch::queued(
                    agent,
                    task,
                    &attempt,
                    &format!("private-provider-{task}"),
                    &format!("private-account-{task}"),
                    1,
                )
                .unwrap(),
            )
            .unwrap();
        store
            .update(task, |watch| watch.start_attempt(&attempt, 2))
            .unwrap();
        store
            .update(task, |watch| watch.submit_result(&attempt, &result, 3))
            .unwrap();
        match state {
            "ready" => {}
            "received" => store
                .update(task, |watch| watch.receive_result(&attempt, &result, 4))
                .unwrap(),
            "paused" => store.update(task, |watch| watch.pause(4)).unwrap(),
            "approval" => {
                store
                    .update(task, |watch| watch.receive_result(&attempt, &result, 4))
                    .unwrap();
                store
                    .update(task, |watch| {
                        watch.wait_for_approval(&format!("private-approval-{task}"), 5)
                    })
                    .unwrap();
            }
            "cancelled" => store.update(task, |watch| watch.cancel(4)).unwrap(),
            "unknown" => {
                store
                    .update(task, |watch| watch.receive_result(&attempt, &result, 4))
                    .unwrap();
                store
                    .update(task, |watch| watch.mark_side_effect_unknown(5))
                    .unwrap();
            }
            "paused_approval" => {
                store
                    .update(task, |watch| watch.receive_result(&attempt, &result, 4))
                    .unwrap();
                store.update(task, |watch| watch.pause(5)).unwrap();
                store
                    .update(task, |watch| {
                        watch.wait_for_approval(&format!("private-approval-{task}"), 6)
                    })
                    .unwrap();
            }
            "accepted" => {
                store
                    .update(task, |watch| watch.receive_result(&attempt, &result, 4))
                    .unwrap();
                store
                    .update(task, |watch| {
                        watch.accept_result(&attempt, &result, &format!("private-review-{task}"), 5)
                    })
                    .unwrap();
            }
            _ => unreachable!(),
        }
    }
    drop(store);
    let snapshot_before = fs::read(&path).unwrap();

    let first = agent_inbox(&config, &[]);
    assert!(first.status.success(), "{first:?}");
    let expected = serde_json::json!({
        "items": [
            {"task_id":"a","agent_id":"worker","attempt_id":"attempt-a","phase":"result_ready","status":"awaiting_review","paused":false,"side_effect_unknown":false,"waiting_for_approval":false},
            {"task_id":"b","agent_id":"worker","attempt_id":"attempt-b","phase":"received","status":"awaiting_review","paused":false,"side_effect_unknown":false,"waiting_for_approval":false},
            {"task_id":"c","agent_id":"worker","attempt_id":"attempt-c","phase":"result_ready","status":"paused","paused":true,"side_effect_unknown":false,"waiting_for_approval":false},
            {"task_id":"d","agent_id":"worker","attempt_id":"attempt-d","phase":"received","status":"waiting_for_approval","paused":false,"side_effect_unknown":false,"waiting_for_approval":true},
            {"task_id":"e","agent_id":"worker","attempt_id":"attempt-e","phase":"result_ready","status":"cancelled","paused":false,"side_effect_unknown":false,"waiting_for_approval":false},
            {"task_id":"f","agent_id":"worker","attempt_id":"attempt-f","phase":"received","status":"side_effect_unknown","paused":false,"side_effect_unknown":true,"waiting_for_approval":false},
            {"task_id":"g","agent_id":"worker","attempt_id":"attempt-g","phase":"received","status":"paused","paused":true,"side_effect_unknown":false,"waiting_for_approval":true},
            {"task_id":"h","agent_id":"worker-two","attempt_id":"attempt-h","phase":"result_ready","status":"awaiting_review","paused":false,"side_effect_unknown":false,"waiting_for_approval":false},
            {"task_id":"i","agent_id":"worker","attempt_id":"attempt-i","phase":"received","status":"awaiting_review","paused":false,"side_effect_unknown":false,"waiting_for_approval":false}
        ]
    });
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&first.stdout).unwrap(),
        expected
    );
    let stdout = String::from_utf8(first.stdout.clone()).unwrap();
    for private_field in [
        "private-result-",
        "private-review-",
        "private-account-",
        "private-provider-",
        "private-approval-",
    ] {
        assert!(!stdout.contains(private_field), "private field leaked");
    }

    let reopened_store = WatchStore::new(&path);
    assert_eq!(reopened_store.reports(10, 100).unwrap().len(), 10);
    let second = agent_inbox(&config, &[]);
    assert!(second.status.success(), "{second:?}");
    assert_eq!(second.stdout, first.stdout);
    assert_eq!(fs::read(&path).unwrap(), snapshot_before);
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
