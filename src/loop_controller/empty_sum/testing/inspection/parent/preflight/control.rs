//! A read-only veto at one action boundary. A clear snapshot says nothing
//! about worker liveness and cannot resume an interrupted repair.
use crate::audit_store::AuditParent;
use crate::runtime_config::RuntimeConfig;
use crate::user_command_inbox::{CommandKind, CommandStatus, UserCommandEntry};
use std::collections::HashMap;
use std::path::Path;

pub(super) fn clear(config: &RuntimeConfig, root: &str, approval_id: &str) -> bool {
    clear_for(config, root, approval_id, None, None, None)
}

pub(crate) fn publication_clear(config: &RuntimeConfig, root: &str, approval_id: &str) -> bool {
    let disclosure_id = format!("disclose-{root}:model:approval");
    clear_for(config, root, &disclosure_id, Some(approval_id), None, None)
}

pub(super) fn recheck_clear(config: &RuntimeConfig, root: &str, key: &str) -> bool {
    recheck_for(config, root, key, None)
}

pub(super) fn recheck_test_clear(config: &RuntimeConfig, root: &str, key: &str) -> bool {
    let test_id = format!("verify-{key}:test:approval");
    recheck_for(config, root, key, Some(&test_id))
}

fn recheck_for(config: &RuntimeConfig, root: &str, key: &str, test_id: Option<&str>) -> bool {
    let disclosure_id = format!("disclose-{root}:model:approval");
    let publication_id = format!("publish-{root}:source:approval");
    clear_for(
        config,
        root,
        &disclosure_id,
        Some(&publication_id),
        Some(key),
        test_id,
    )
}

fn clear_for(
    config: &RuntimeConfig,
    root: &str,
    disclosure_id: &str,
    publication_id: Option<&str>,
    verification_key: Option<&str>,
    test_id: Option<&str>,
) -> bool {
    let Some(commands) = snapshot(&config.commands_path()) else {
        return false;
    };
    clear_commands(
        config,
        root,
        disclosure_id,
        publication_id,
        verification_key,
        test_id,
        &commands,
    )
}

fn clear_commands(
    config: &RuntimeConfig,
    root: &str,
    disclosure_id: &str,
    publication_id: Option<&str>,
    verification_key: Option<&str>,
    test_id: Option<&str>,
    commands: &HashMap<String, UserCommandEntry>,
) -> bool {
    let repair_loop = format!("{root}-repair");
    let verification = verification_key.map(|key| format!("verify-{key}"));
    let build_id = verification
        .as_ref()
        .map(|id| format!("{id}:build:approval"));
    let sessions = [
        Some(format!("disclose-{root}")),
        publication_id.map(|_| format!("publish-{root}")),
        verification,
    ];
    !commands.values().any(|entry| {
        let command = &entry.command;
        if command.project_id != config.project_ref
            || (command.task_run_id != root
                && command.loop_run_id != repair_loop
                && !sessions.iter().flatten().any(|session| {
                    session == &command.task_run_id || session == &command.loop_run_id
                }))
        {
            return false;
        }
        match entry.status {
            CommandStatus::WaitingHuman => true,
            CommandStatus::Pending | CommandStatus::Classified | CommandStatus::Applied => {
                match command.command_kind {
                    CommandKind::Pause | CommandKind::Cancel | CommandKind::Takeover => true,
                    CommandKind::RejectAction => command.rejection_target().is_none_or(|target| {
                        target == disclosure_id
                            || Some(target) == publication_id
                            || Some(target) == build_id.as_deref()
                            || Some(target) == test_id
                    }),
                    _ => false,
                }
            }
            _ => false,
        }
    })
}

fn replay_commands(rows: Vec<UserCommandEntry>) -> Option<HashMap<String, UserCommandEntry>> {
    let mut latest = HashMap::<String, UserCommandEntry>::new();
    // Match recovery's command replay before filtering by target. A changed
    // target on a later receipt must not erase an earlier veto.
    for row in rows {
        row.command.validate().ok()?;
        let id = &row.command.command_id;
        let valid = match latest.get(id) {
            None => row.status == CommandStatus::Pending,
            Some(prev) => {
                prev.command == row.command
                    && (prev.status == row.status
                        || matches!(
                            prev.status,
                            CommandStatus::Pending | CommandStatus::Classified
                        ))
            }
        };
        if !valid {
            return None;
        }
        latest.insert(id.clone(), row);
    }
    Some(latest)
}

/// Hold the inbox history lock through `action` so a conforming command writer
/// cannot record a veto between the final snapshot and the event append.
pub(super) fn with_recheck_test_clear<T>(
    config: &RuntimeConfig,
    root: &str,
    key: &str,
    action: impl FnOnce() -> Option<T>,
) -> Option<T> {
    let path = config.commands_path();
    let parent = AuditParent::open(&path, false).ok()??;
    let Some(mut file) = parent.open_read().ok()? else {
        return action();
    };
    file.try_lock().ok()?;
    let pinned = file.metadata().ok()?;
    if pinned.len() >= 4 * 1024 * 1024 {
        return None;
    }
    let rows = crate::recovery_input::read_memory_records::<UserCommandEntry>(&mut file).ok()?;
    let commands = replay_commands(rows)?;
    let test_id = format!("verify-{key}:test:approval");
    let publication_id = format!("publish-{root}:source:approval");
    if !clear_commands(
        config,
        root,
        &format!("disclose-{root}:model:approval"),
        Some(&publication_id),
        Some(key),
        Some(&test_id),
        &commands,
    ) {
        return None;
    }
    action()
}

fn snapshot(path: &Path) -> Option<HashMap<String, UserCommandEntry>> {
    let parent = AuditParent::open(path, false).ok()??;
    let Some(mut file) = parent.open_read().ok()? else {
        return Some(HashMap::new());
    };
    // The inbox locks the history itself. Never re-enter it or wait on a
    // writer while the caller may hold event, approval and model locks.
    file.try_lock().ok()?;
    let pinned = file.metadata().ok()?;
    if pinned.len() >= 4 * 1024 * 1024 {
        return None;
    }
    let rows = crate::recovery_input::read_memory_records::<UserCommandEntry>(&mut file).ok()?;
    let latest = replay_commands(rows)?;
    let current = AuditParent::open(path, false).ok()??.open_read().ok()??;
    (!crate::recovery_inspector::metadata_changed(&pinned, &current.metadata().ok()?))
        .then_some(latest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::user_command_inbox::{UserCommand, UserCommandInbox};
    use serde_json::json;
    use std::fs;

    const ROOT: &str = "p13-fixture";
    const APPROVAL: &str = "disclose-p13-fixture:model:approval";
    const PUBLICATION: &str = "publish-p13-fixture:source:approval";
    const KEY: &str = "candidate";
    const BUILD: &str = "verify-candidate:build:approval";
    const TEST: &str = "verify-candidate:test:approval";

    fn fixture() -> (tempfile::TempDir, RuntimeConfig, UserCommandInbox) {
        let temp = tempfile::tempdir().unwrap();
        let mut config = RuntimeConfig::default_for_project("fixture").unwrap();
        config.data_root = temp.path().into();
        fs::create_dir(config.commands_path().parent().unwrap()).unwrap();
        let inbox = UserCommandInbox::open(config.commands_path());
        (temp, config, inbox)
    }

    fn command(id: &str, kind: CommandKind) -> UserCommand {
        UserCommand::new(
            id,
            "operator",
            "fixture",
            "goal",
            ROOT,
            "other",
            kind,
            id,
            json!({}),
        )
        .unwrap()
    }

    #[test]
    fn repair_control_holds_by_task_or_loop_without_applying_or_resuming() {
        for kind in [
            CommandKind::Pause,
            CommandKind::Cancel,
            CommandKind::Takeover,
        ] {
            for by_loop in [false, true] {
                let (_temp, config, inbox) = fixture();
                let mut stop = command("stop", kind);
                if by_loop {
                    stop.task_run_id = "other".into();
                    stop.loop_run_id = format!("{ROOT}-repair");
                }
                inbox.submit(stop).unwrap();
                assert!(!clear(&config, ROOT, APPROVAL));
                assert!(!publication_clear(&config, ROOT, PUBLICATION));
                assert!(!recheck_clear(&config, ROOT, KEY));
                inbox
                    .update_status("stop", CommandStatus::Classified)
                    .unwrap();
                assert!(!clear(&config, ROOT, APPROVAL));
                inbox.update_status("stop", CommandStatus::Applied).unwrap();
                inbox
                    .submit(command("resume", CommandKind::Resume))
                    .unwrap();
                let before = fs::read(config.commands_path()).unwrap();
                assert!(!clear(&config, ROOT, APPROVAL));
                assert_eq!(fs::read(config.commands_path()).unwrap(), before);
            }
        }
    }

    #[test]
    fn repair_control_honors_the_disclosure_task_and_session() {
        let disclosure = format!("disclose-{ROOT}");
        let other = format!("{disclosure}-other");
        for kind in [
            CommandKind::Pause,
            CommandKind::Cancel,
            CommandKind::Takeover,
            CommandKind::RejectAction,
        ] {
            for (task, session) in [
                (&disclosure, &disclosure),
                (&disclosure, &other),
                (&other, &disclosure),
            ] {
                let (_temp, config, inbox) = fixture();
                let mut stop = command("stop", kind);
                stop.task_run_id = task.clone();
                stop.loop_run_id = session.clone();
                if kind == CommandKind::RejectAction {
                    stop.payload = json!({"approval_request_id":APPROVAL});
                }
                let mut unrelated = stop.clone();
                unrelated.command_id = "unrelated".into();
                unrelated.task_run_id = other.clone();
                unrelated.loop_run_id = other.clone();
                inbox.submit(unrelated).unwrap();
                assert!(clear(&config, ROOT, APPROVAL));
                assert!(publication_clear(&config, ROOT, PUBLICATION));
                assert!(recheck_clear(&config, ROOT, KEY));
                inbox.submit(stop).unwrap();
                assert!(!clear(&config, ROOT, APPROVAL));
                assert!(!publication_clear(&config, ROOT, PUBLICATION));
                assert!(!recheck_clear(&config, ROOT, KEY));
            }
        }
    }

    #[test]
    fn publication_control_checks_publish_task_or_session_only_at_publication() {
        check_session_controls(&format!("publish-{ROOT}"), PUBLICATION, |config| {
            assert!(!publication_clear(config, ROOT, PUBLICATION));
        });
    }

    #[test]
    fn recheck_control_honors_only_the_selected_verification_task_or_session() {
        check_session_controls(&format!("verify-{KEY}"), BUILD, |config| {
            assert!(publication_clear(config, ROOT, PUBLICATION));
            assert!(recheck_clear(config, ROOT, "candidate-other"));
        });
    }

    fn check_session_controls(session: &str, target: &str, check: impl Fn(&RuntimeConfig)) {
        for kind in [
            CommandKind::Pause,
            CommandKind::Cancel,
            CommandKind::Takeover,
            CommandKind::RejectAction,
            CommandKind::Steer,
        ] {
            for by_loop in [false, true] {
                let (_temp, config, inbox) = fixture();
                let mut stop = command("stop", kind);
                if by_loop {
                    stop.task_run_id = "other".into();
                    stop.loop_run_id = session.into();
                } else {
                    stop.task_run_id = session.into();
                }
                if kind == CommandKind::RejectAction {
                    stop.payload = json!({"approval_request_id": target});
                }
                inbox.submit(stop).unwrap();
                if kind == CommandKind::Steer {
                    assert!(publication_clear(&config, ROOT, PUBLICATION));
                    assert!(recheck_clear(&config, ROOT, KEY));
                    inbox
                        .update_status("stop", CommandStatus::WaitingHuman)
                        .unwrap();
                }
                let before = fs::read(config.commands_path()).unwrap();
                assert!(clear(&config, ROOT, APPROVAL));
                check(&config);
                assert!(!recheck_clear(&config, ROOT, KEY));
                assert_eq!(fs::read(config.commands_path()).unwrap(), before);
            }
        }
    }

    #[test]
    fn recheck_control_matches_the_exact_build_rejection_on_the_root() {
        let (_temp, config, inbox) = fixture();
        assert!(recheck_clear(&config, ROOT, KEY));
        assert!(!config.commands_path().try_exists().unwrap());
        for (id, target) in [
            ("test", "verify-candidate:test:approval"),
            ("similar", "verify-candidate:build:approval-other"),
            ("foreign", BUILD),
        ] {
            let mut other = command(id, CommandKind::RejectAction);
            other.loop_run_id = format!("verify-{KEY}");
            other.payload = json!({"approval_request_id": target});
            if id == "foreign" {
                other.project_id = "other".into();
            }
            inbox.submit(other).unwrap();
        }
        assert!(recheck_clear(&config, ROOT, KEY));
        let mut reject = command("reject", CommandKind::RejectAction);
        reject.payload = json!({"approval_request_id": BUILD});
        inbox.submit(reject).unwrap();
        assert!(clear(&config, ROOT, APPROVAL));
        assert!(publication_clear(&config, ROOT, PUBLICATION));
        assert!(recheck_clear(&config, ROOT, "candidate-other"));
        assert!(!recheck_clear(&config, ROOT, KEY));
        inbox
            .update_status("reject", CommandStatus::Rejected)
            .unwrap();
        assert!(recheck_clear(&config, ROOT, KEY));
    }

    #[test]
    fn recheck_test_control_checks_all_four_rejection_targets_on_the_root() {
        for target in [APPROVAL, PUBLICATION, BUILD, TEST] {
            let (_temp, config, inbox) = fixture();
            assert!(recheck_test_clear(&config, ROOT, KEY));
            assert!(!config.commands_path().try_exists().unwrap());
            let mut reject = command("reject", CommandKind::RejectAction);
            reject.payload = json!({"approval_request_id": target});
            inbox.submit(reject).unwrap();
            assert!(!recheck_test_clear(&config, ROOT, KEY), "{target}");
            assert_eq!(
                recheck_test_clear(&config, ROOT, "candidate-other"),
                target == BUILD || target == TEST,
                "{target}"
            );
            assert_eq!(recheck_clear(&config, ROOT, KEY), target == TEST);
            inbox
                .update_status("reject", CommandStatus::Rejected)
                .unwrap();
            assert!(recheck_test_clear(&config, ROOT, KEY));
        }
    }

    #[test]
    fn recheck_test_rejection_is_scoped_to_the_test_and_selected_session() {
        let session = format!("verify-{KEY}");
        let repair_loop = format!("{ROOT}-repair");
        for (task, by_loop) in [
            (session.as_str(), "other"),
            ("other", session.as_str()),
            ("other", repair_loop.as_str()),
        ] {
            let (_temp, config, inbox) = fixture();
            let mut reject = command("reject", CommandKind::RejectAction);
            reject.task_run_id = task.into();
            reject.loop_run_id = by_loop.into();
            reject.payload = json!({"approval_request_id": TEST});
            let mut unrelated = reject.clone();
            unrelated.command_id = "other-session".into();
            unrelated.task_run_id = "other".into();
            unrelated.loop_run_id = "verify-candidate-other".into();
            inbox.submit(unrelated).unwrap();
            assert!(recheck_test_clear(&config, ROOT, KEY));

            inbox.submit(reject).unwrap();
            let before = fs::read(config.commands_path()).unwrap();
            assert!(!recheck_test_clear(&config, ROOT, KEY));
            assert!(recheck_test_clear(&config, ROOT, "candidate-other"));
            assert!(recheck_clear(&config, ROOT, KEY));
            assert!(publication_clear(&config, ROOT, PUBLICATION));
            assert!(clear(&config, ROOT, APPROVAL));
            assert_eq!(fs::read(config.commands_path()).unwrap(), before);
        }
    }

    #[test]
    fn publication_control_scopes_rejections_by_project_target_and_latest_receipt() {
        let (_temp, config, inbox) = fixture();
        let mut reject = command("reject", CommandKind::RejectAction);
        reject.payload = json!({"approval_request_id": PUBLICATION});
        let mut foreign = reject.clone();
        foreign.command_id = "foreign".into();
        foreign.project_id = "other".into();
        inbox.submit(foreign).unwrap();
        let mut other = reject.clone();
        other.command_id = "other".into();
        other.task_run_id = format!("publish-{ROOT}");
        other.payload = json!({"approval_request_id": format!("{PUBLICATION}-other")});
        inbox.submit(other).unwrap();
        assert!(publication_clear(&config, ROOT, PUBLICATION));

        inbox.submit(reject).unwrap();
        assert!(clear(&config, ROOT, APPROVAL));
        assert!(!publication_clear(&config, ROOT, PUBLICATION));
        inbox
            .update_status("reject", CommandStatus::Rejected)
            .unwrap();
        assert!(publication_clear(&config, ROOT, PUBLICATION));
    }

    #[test]
    fn repair_control_scopes_rejections_and_uses_latest_receipts() {
        let (_temp, config, inbox) = fixture();
        assert!(clear(&config, ROOT, APPROVAL));
        assert!(!config.commands_path().try_exists().unwrap());
        let mut foreign = command("foreign", CommandKind::Cancel);
        foreign.project_id = "other".into();
        inbox.submit(foreign).unwrap();
        let mut unrelated = command("other", CommandKind::Pause);
        unrelated.task_run_id = "other".into();
        inbox.submit(unrelated).unwrap();
        let mut reject = command("reject-other", CommandKind::RejectAction);
        reject.payload = json!({"approval_request_id":"other"});
        inbox.submit(reject).unwrap();
        let mut disclosure = command("disclose-other", CommandKind::RejectAction);
        disclosure.task_run_id = format!("disclose-{ROOT}");
        disclosure.loop_run_id = disclosure.task_run_id.clone();
        disclosure.payload = json!({"approval_request_id":format!("{APPROVAL}-other")});
        inbox.submit(disclosure).unwrap();
        assert!(clear(&config, ROOT, APPROVAL));

        let mut reject = command("reject", CommandKind::RejectAction);
        reject.payload = json!({"approval_request_id":APPROVAL});
        inbox.submit(reject).unwrap();
        assert!(!clear(&config, ROOT, APPROVAL));
        inbox
            .update_status("reject", CommandStatus::Rejected)
            .unwrap();
        assert!(clear(&config, ROOT, APPROVAL));
        inbox.submit(command("hold", CommandKind::Steer)).unwrap();
        inbox
            .update_status("hold", CommandStatus::WaitingHuman)
            .unwrap();
        assert!(!clear(&config, ROOT, APPROVAL));
    }

    #[test]
    fn repair_control_fails_closed_on_busy_damaged_or_retargeted_history() {
        let (_temp, config, inbox) = fixture();
        let mut row = inbox
            .submit(command("resume", CommandKind::Resume))
            .unwrap();
        let path = config.commands_path();
        let file = fs::File::open(&path).unwrap();
        file.try_lock().unwrap();
        assert!(!clear(&config, ROOT, APPROVAL));
        assert!(!publication_clear(&config, ROOT, PUBLICATION));
        assert!(!recheck_clear(&config, ROOT, KEY));
        drop(file);
        assert!(clear(&config, ROOT, APPROVAL));
        let original = fs::read(&path).unwrap();
        fs::write(&path, original.strip_suffix(b"\n").unwrap()).unwrap();
        assert!(!clear(&config, ROOT, APPROVAL));
        assert!(!publication_clear(&config, ROOT, PUBLICATION));
        assert!(!recheck_clear(&config, ROOT, KEY));
        fs::write(&path, b"{broken}\n").unwrap();
        assert!(!clear(&config, ROOT, APPROVAL));
        let mut changed = original;
        row.command.task_run_id = "other".into();
        row.status = CommandStatus::Rejected;
        serde_json::to_writer(&mut changed, &row).unwrap();
        changed.push(b'\n');
        fs::write(&path, &changed).unwrap();
        assert!(!clear(&config, ROOT, APPROVAL));
        assert_eq!(fs::read(&path).unwrap(), changed);
    }
}
