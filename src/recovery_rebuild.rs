//! Explicit reconstruction of derived state, never execution.
use crate::audit_store::AuditParent;
use crate::recovery_inspector::{bounded_state, decode_state_strict, sealed_events, InspectLimits};
use crate::runtime_config::RuntimeConfig;
use crate::state_store::StateStore;

#[cfg(test)]
thread_local! {
    static AFTER_HISTORY_CHECK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
}

pub fn rebuild_state(
    config_path: impl AsRef<std::path::Path>,
) -> Result<&'static str, &'static str> {
    let config = RuntimeConfig::load(config_path).map_err(|_| "invalid runtime configuration")?;
    rebuild_config(&config)
}

fn rebuild_config(config: &RuntimeConfig) -> Result<&'static str, &'static str> {
    let path = config.events_path();
    const UNAVAILABLE: &str = "event history unavailable";
    let parent = AuditParent::open(&path, false)
        .map_err(|_| UNAVAILABLE)?
        .ok_or(UNAVAILABLE)?;
    let mut file = parent
        .open_read()
        .map_err(|_| UNAVAILABLE)?
        .ok_or(UNAVAILABLE)?;
    file.try_lock().map_err(|error| match error {
        std::fs::TryLockError::WouldBlock => "runtime writer busy",
        _ => UNAVAILABLE,
    })?;
    let locked = file.metadata().map_err(|_| UNAVAILABLE)?;
    let events = sealed_events(&mut file).ok_or("invalid or incomplete event history")?;
    let rebuilt = StateStore::rebuild(&events).map_err(|_| "invalid projection")?;
    let state = config.state_path();
    let previous = bounded_state(&state)?;
    if let Some(bytes) = &previous {
        const CONFLICT: &str = "state conflicts with event history";
        let stored = decode_state_strict(bytes).ok_or(CONFLICT)?;
        if stored == rebuilt {
            return Ok("unchanged");
        }
        // Goal contracts carry no sequence. Locate their first creation, then
        // verify the entire proposed prefix below, including contract contents.
        let mut seen = std::collections::BTreeSet::new();
        let goal_sequences = events.iter().filter_map(|event| {
            let id = &event.aggregate_id;
            if event.event_type == "goal_created" && stored.goal(id).is_some() && seen.insert(id) {
                event.sequence_no
            } else {
                None
            }
        });
        // Full replay above validated the publication start. It advances the
        // task version once, unlike an ordinary loop start.
        // This only locates a candidate prefix; equality below verifies all fields.
        let mut versions = std::collections::BTreeMap::new();
        let run_sequences = events.iter().filter_map(|event| {
            let publication_start = event.event_type == "loop_started"
                && event.payload["repair_publication"].is_object();
            if !publication_start && !crate::state_store::is_lifecycle_event(event) {
                return None;
            }
            let id = event.task_run_id.as_deref()?;
            let run = stored.task_run(id)?;
            let version = versions.entry(id).or_insert(0_u64);
            *version += 1;
            (*version == run.object_version)
                .then_some(event.sequence_no)
                .flatten()
        });
        let last = stored
            .loops()
            .filter_map(|row| row.last_sequence_no)
            .chain(stored.steps().filter_map(|row| row.last_sequence_no))
            .chain(goal_sequences)
            .chain(run_sequences)
            .max()
            .ok_or(CONFLICT)?;
        let end = usize::try_from(last).map_err(|_| CONFLICT)?;
        let prefix = events.get(..end).ok_or(CONFLICT)?;
        if StateStore::rebuild(prefix).map_err(|_| CONFLICT)? != stored {
            return Err(CONFLICT);
        }
    }
    let expected = serde_json::to_vec_pretty(&rebuilt).map_err(|_| "invalid projection")?;
    if expected.len() >= InspectLimits::default().state_bytes {
        return Err("projection exceeds inspection limit");
    }
    if bounded_state(&state)? != previous {
        return Err("state changed during rebuild");
    }
    let current = AuditParent::open(&path, false)
        .and_then(|parent| parent.map_or(Ok(None), |p| p.open_read()))
        .map_err(|_| UNAVAILABLE)?
        .ok_or(UNAVAILABLE)?;
    if crate::recovery_inspector::metadata_changed(
        &locked,
        &current.metadata().map_err(|_| UNAVAILABLE)?,
    ) {
        return Err("event history changed during rebuild");
    }
    #[cfg(test)]
    AFTER_HISTORY_CHECK.with(|hook| {
        if let Some(hook) = hook.borrow_mut().take() {
            hook();
        }
    });
    rebuilt
        .persist(&state)
        .map_err(|_| "state publication uncertain; inspect before retry")?;
    if bounded_state(&state)?.as_ref() != Some(&expected) {
        return Err("state verification failed");
    }
    Ok("rebuilt")
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::domain::{EventEnvelope, LoopBudget};
    use crate::event_log::{EventLog, EventLogError};
    use std::sync::mpsc;
    use std::time::Duration;

    fn start(task: &str) -> EventEnvelope {
        let mut event = EventEnvelope::new(
            "task_run",
            format!("{task}:started"),
            "task_run_started",
            task,
            task,
            serde_json::json!({"budget": LoopBudget::new(1, 1, 1, 1, 0, 1, 1, 1)}),
        )
        .unwrap();
        event.task_id = Some(task.into());
        event.task_run_id = Some(task.into());
        event
    }

    #[test]
    fn append_cannot_run_between_history_check_and_state_publication() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = RuntimeConfig::default_for_project("race-fixture").unwrap();
        config.data_root = directory.path().to_path_buf();
        let mut first = EventLog::open(config.events_path()).unwrap();
        assert_eq!(first.append(start("before")).unwrap(), 1);
        drop(first);
        let mut writer = EventLog::open(config.events_path()).unwrap();
        let (checked_tx, checked_rx) = mpsc::channel();
        let (appended_tx, appended_rx) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            checked_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(matches!(
                writer.try_run_writer(),
                Err(EventLogError::WriterBusy)
            ));
            assert!(matches!(
                writer.append(start("after")),
                Err(EventLogError::WriterBusy)
            ));
            appended_tx.send(()).unwrap();
            writer
        });
        AFTER_HISTORY_CHECK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                checked_tx.send(()).unwrap();
                appended_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            }));
        });

        assert_eq!(rebuild_config(&config), Ok("rebuilt"));
        let mut writer = thread.join().unwrap();
        let published = StateStore::load(config.state_path()).unwrap();
        assert!(published.task_run("before").is_some());
        assert!(published.task_run("after").is_none());
        let history = EventLog::read_existing(config.events_path()).unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(
            published,
            StateStore::rebuild(&history).unwrap(),
            "state must match the history visible at publication"
        );

        assert_eq!(writer.append(start("after")).unwrap(), 2);
        assert_eq!(rebuild_config(&config), Ok("rebuilt"));
        let history = EventLog::read_existing(config.events_path()).unwrap();
        let current = StateStore::rebuild(&history).unwrap();
        assert!(current.task_run("after").is_some());
        assert_eq!(StateStore::load(config.state_path()).unwrap(), current);
    }
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn check_build_rebuild(config: &RuntimeConfig) {
    let before = StateStore::load(config.state_path()).unwrap();
    let run = before.task_runs().next().unwrap();
    assert_eq!(run.repair_publication().unwrap().sequence, 11);
    assert!(run.repair_build().is_none());

    assert_eq!(rebuild_config(config), Ok("rebuilt"));
    let after = StateStore::load(config.state_path()).unwrap();
    let updated = after.task_run(&run.task_run_id).unwrap();
    assert_eq!(updated.repair_build().unwrap().sequence, 20);
    assert_eq!(updated.object_version, run.object_version + 1);
    assert_eq!(rebuild_config(config), Ok("unchanged"));

    // The saved run version now includes both the publication and the
    // build. A later independent task forces prefix location by version.
    let mut unrelated = crate::domain::EventEnvelope::new(
        "task_run",
        "unrelated-start",
        "task_run_started",
        "unrelated-run",
        "unrelated",
        serde_json::json!({"budget":crate::domain::LoopBudget::new(1,2,1,1,0,1,1,1)}),
    )
    .unwrap();
    unrelated.project_id = Some(config.project_ref.clone());
    unrelated.task_id = Some("unrelated-task".into());
    unrelated.task_run_id = Some("unrelated-run".into());
    unrelated.sequence_no = Some(21);
    crate::event_log::EventLog::open_for_append(config.events_path())
        .unwrap()
        .append(unrelated)
        .unwrap();
    assert_eq!(rebuild_config(config), Ok("rebuilt"));
    let later = StateStore::load(config.state_path()).unwrap();
    assert_eq!(later.task_run(&run.task_run_id), Some(updated));
    assert!(later.task_run("unrelated-run").is_some());
}
