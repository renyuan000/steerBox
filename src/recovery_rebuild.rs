//! Explicit reconstruction of derived state, never execution.
use crate::audit_store::AuditParent;
use crate::recovery_inspector::{bounded_state, decode_state_strict, sealed_events, InspectLimits};
use crate::runtime_config::RuntimeConfig;
use crate::state_store::StateStore;

pub fn rebuild_state(
    config_path: impl AsRef<std::path::Path>,
) -> Result<&'static str, &'static str> {
    let config = RuntimeConfig::load(config_path).map_err(|_| "invalid runtime configuration")?;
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
        // Each accepted run lifecycle event advances its version exactly once.
        // This only locates a candidate prefix; equality below verifies all fields.
        let mut versions = std::collections::BTreeMap::new();
        let run_sequences = events.iter().filter_map(|event| {
            if !crate::state_store::is_lifecycle_event(event) {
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
    rebuilt
        .persist(&state)
        .map_err(|_| "state publication uncertain; inspect before retry")?;
    if bounded_state(&state)?.as_ref() != Some(&expected) {
        return Err("state verification failed");
    }
    Ok("rebuilt")
}
