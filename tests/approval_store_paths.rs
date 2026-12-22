#![cfg(unix)]

use chrono::{Duration, Utc};
use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{symlink, FileTypeExt, MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration as StdDuration, Instant};
use steerbox::approval_contract::{
    ApprovalDecision, ApprovalError, ApprovalRecord, ApprovalRequest, ApprovalStatus, ApprovalStore,
};

const PATH_SENTINEL: &str = "synthetic-private-approval-path-sentinel";
const PROBE_OPERATION: &str = "STEERBOX_APPROVAL_PATH_TEST_OPERATION";
const PROBE_PATH: &str = "STEERBOX_APPROVAL_PATH_TEST_PATH";

fn request(id: &str) -> ApprovalRequest {
    let now = Utc::now();
    ApprovalRequest::at(
        id,
        "project-1",
        "session-1",
        "task-1",
        "read_file",
        "workspace-source",
        "D1",
        "read project source",
        now,
        now + Duration::minutes(15),
    )
    .unwrap()
}

fn pending_history() -> Vec<u8> {
    let record = ApprovalRecord {
        request: request("approval-1"),
        status: ApprovalStatus::Pending,
        scope: None,
        resolved_at: None,
    };
    let mut encoded = serde_json::to_vec(&record).unwrap();
    encoded.push(b'\n');
    encoded
}

fn write_private(path: &Path, bytes: &[u8]) {
    fs::write(path, bytes).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

fn identity(path: &Path) -> (u64, u64, u32, u32, u32, u64) {
    let metadata = fs::symlink_metadata(path).unwrap();
    (
        metadata.dev(),
        metadata.ino(),
        metadata.mode(),
        metadata.uid(),
        metadata.gid(),
        metadata.nlink(),
    )
}

fn assert_io<T: std::fmt::Debug>(result: Result<T, ApprovalError>) {
    let error = result.expect_err("unsafe approval path must be rejected");
    assert!(matches!(&error, ApprovalError::Io(_)), "got {error:?}");
    assert!(!error.to_string().contains(PATH_SENTINEL));
    assert!(!format!("{error:?}").contains(PATH_SENTINEL));
}

fn reject_locked_operations(store: &ApprovalStore) {
    assert_io(store.read_all());
    assert!(store.latest("approval-1").is_none());
    assert_io(store.submit(request("approval-2")));
    assert_io(store.resolve("approval-1", ApprovalDecision::Reject));
    assert_io(store.consume(&request("approval-1")));
    assert_io(store.expire_due("project-1"));
}

fn reject_data_path(path: &Path) {
    assert_io(ApprovalStore::inspect(path));
    reject_locked_operations(&ApprovalStore::open(path));
}

fn rejection_probe(path: &Path, operation: &str) -> Output {
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "approval_path_rejection_probe", "--nocapture"])
        .env_clear()
        .env(PROBE_OPERATION, operation)
        .env(PROBE_PATH, path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_for_probe(child)
}

fn wait_for_probe(mut child: std::process::Child) -> Output {
    let started = Instant::now();
    loop {
        if child.try_wait().unwrap().is_some() {
            return child.wait_with_output().unwrap();
        }
        if started.elapsed() >= StdDuration::from_secs(10) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("unsafe approval path operation blocked instead of rejecting");
        }
        thread::sleep(StdDuration::from_millis(10));
    }
}

fn assert_probe_rejected(output: Output) {
    assert!(
        output.status.success(),
        "approval path rejection probe failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("approval_path_rejected=passed"));
}

#[test]
fn data_symlink_is_rejected_without_following_valid_pending_history() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("approvals.jsonl");
    let lock = root.path().join("approvals.jsonl.lock");
    let target = root.path().join("protected-history.jsonl");
    let history = pending_history();
    write_private(&target, &history);
    write_private(&lock, b"lock marker\n");
    symlink(&target, &data).unwrap();
    let target_before = identity(&target);
    let link_before = identity(&data);
    let lock_before = identity(&lock);

    reject_data_path(&data);

    assert_eq!(fs::read(&target).unwrap(), history);
    assert_eq!(identity(&target), target_before);
    assert_eq!(identity(&data), link_before);
    assert_eq!(fs::read_link(&data).unwrap(), target);
    assert_eq!(identity(&lock), lock_before);
    assert_eq!(fs::read(&lock).unwrap(), b"lock marker\n");
}

#[test]
fn real_lock_symlink_is_rejected_without_locking_its_target() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("approvals.jsonl");
    let lock = root.path().join("approvals.jsonl.lock");
    let target = root.path().join("protected-lock-target");
    let history = pending_history();
    write_private(&data, &history);
    write_private(&target, &history);
    symlink(&target, &lock).unwrap();
    let data_before = identity(&data);
    let target_before = identity(&target);
    let link_before = identity(&lock);

    assert_eq!(ApprovalStore::inspect(&data).unwrap().len(), 1);
    reject_locked_operations(&ApprovalStore::open(&data));

    assert_eq!(fs::read(&data).unwrap(), history);
    assert_eq!(identity(&data), data_before);
    assert_eq!(fs::read(&target).unwrap(), history);
    assert_eq!(identity(&target), target_before);
    assert_eq!(identity(&lock), link_before);
    assert_eq!(fs::read_link(&lock).unwrap(), target);
}

#[test]
fn symlinked_parent_and_parent_traversal_are_rejected_without_changes() {
    let root = tempfile::tempdir().unwrap();
    let target_dir = root.path().join("target");
    fs::create_dir(&target_dir).unwrap();
    let history = pending_history();
    let target = target_dir.join("approvals.jsonl");
    write_private(&target, &history);
    let target_before = identity(&target);
    let parent_link = root.path().join(PATH_SENTINEL);
    symlink(&target_dir, &parent_link).unwrap();
    let linked_path = parent_link.join("approvals.jsonl");

    reject_data_path(&linked_path);
    reject_data_path(&parent_link.join("missing/approvals.jsonl"));
    assert_eq!(fs::read(&target).unwrap(), history);
    assert_eq!(identity(&target), target_before);
    assert_eq!(fs::read_link(&parent_link).unwrap(), target_dir);
    assert_eq!(fs::read_dir(&target_dir).unwrap().count(), 1);

    let child_dir = root.path().join("child");
    fs::create_dir(&child_dir).unwrap();
    reject_data_path(&child_dir.join("../target/approvals.jsonl"));
    assert_eq!(fs::read(&target).unwrap(), history);
    assert_eq!(identity(&target), target_before);
    assert_eq!(fs::read_dir(&target_dir).unwrap().count(), 1);
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 3);
}

#[test]
fn hard_linked_approval_history_is_rejected_without_changing_either_name() {
    let root = tempfile::tempdir().unwrap();
    let original = root.path().join("original.jsonl");
    let linked = root.path().join(PATH_SENTINEL);
    let history = pending_history();
    write_private(&original, &history);
    fs::hard_link(&original, &linked).unwrap();
    let original_before = identity(&original);
    let linked_before = identity(&linked);

    reject_data_path(&linked);
    assert_eq!(fs::read(&original).unwrap(), history);
    assert_eq!(fs::read(&linked).unwrap(), history);
    assert_eq!(identity(&original), original_before);
    assert_eq!(identity(&linked), linked_before);
    assert_eq!(fs::metadata(&original).unwrap().nlink(), 2);
    let lock = root.path().join(format!("{PATH_SENTINEL}.lock"));
    assert!(fs::symlink_metadata(lock).unwrap().file_type().is_file());
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 3);
}

#[test]
fn fifo_data_and_lock_paths_are_rejected_within_a_process_deadline() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("data.jsonl");
    let data_name = CString::new(data.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(data_name.as_ptr(), 0o600) }, 0);
    let data_before = identity(&data);

    assert_probe_rejected(rejection_probe(&data, "data"));
    assert!(fs::symlink_metadata(&data).unwrap().file_type().is_fifo());
    assert_eq!(identity(&data), data_before);
    let data_lock = root.path().join("data.jsonl.lock");
    assert!(fs::symlink_metadata(data_lock)
        .unwrap()
        .file_type()
        .is_file());
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 2);

    let lock_root = tempfile::tempdir_in(root.path()).unwrap();
    let lock_data = lock_root.path().join("approvals.jsonl");
    let history = pending_history();
    write_private(&lock_data, &history);
    let lock = lock_root.path().join("approvals.jsonl.lock");
    let lock_name = CString::new(lock.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(lock_name.as_ptr(), 0o600) }, 0);
    let lock_before = identity(&lock);

    assert_probe_rejected(rejection_probe(&lock_data, "lock"));
    assert_eq!(fs::read(&lock_data).unwrap(), history);
    assert_eq!(identity(&lock), lock_before);
    assert!(fs::symlink_metadata(&lock).unwrap().file_type().is_fifo());
    assert_eq!(fs::read_dir(lock_root.path()).unwrap().count(), 2);
}

#[test]
fn approval_path_rejection_probe() {
    let Some(operation) = std::env::var_os(PROBE_OPERATION) else {
        return;
    };
    let path = std::env::var_os(PROBE_PATH).expect("probe path is required");
    match operation.to_str().unwrap() {
        "data" => reject_data_path(Path::new(&path)),
        "lock" => {
            assert_eq!(ApprovalStore::inspect(Path::new(&path)).unwrap().len(), 1);
            reject_locked_operations(&ApprovalStore::open(Path::new(&path)));
        }
        _ => panic!("unsupported approval path probe operation"),
    }
    println!("approval_path_rejected=passed");
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires explicit approval for an isolated Linux permission probe"]
fn real_os_permissions_protect_approval_history_and_lock() {
    let child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--ignored",
            "--exact",
            "approval_permission_probe",
            "--nocapture",
        ])
        .env_clear()
        .env(PROBE_OPERATION, "permissions")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let output = wait_for_probe(child);
    assert!(
        output.status.success(),
        "approval permission probe failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("approval_permissions=passed"));
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "child of real_os_permissions_protect_approval_history_and_lock"]
fn approval_permission_probe() {
    if std::env::var(PROBE_OPERATION).as_deref() != Ok("permissions") {
        return;
    }

    // Only the isolated probe changes identity, before creating any fixture.
    if unsafe { libc::geteuid() } == 0 {
        assert_eq!(unsafe { libc::setgroups(0, std::ptr::null()) }, 0);
        assert_eq!(unsafe { libc::setgid(65534) }, 0);
        assert_eq!(unsafe { libc::setuid(65534) }, 0);
        assert_eq!(unsafe { libc::geteuid() }, 65534);
        assert_eq!(unsafe { libc::getegid() }, 65534);
        assert_eq!(unsafe { libc::getgroups(0, std::ptr::null_mut()) }, 0);
    }
    assert_ne!(unsafe { libc::geteuid() }, 0);
    check_approval_permissions();
    println!("approval_permissions=passed");
}

#[cfg(target_os = "linux")]
fn check_approval_permissions() {
    use std::io::ErrorKind;
    use steerbox::approval_contract::ApprovalScope;

    fn denied<T: std::fmt::Debug>(result: Result<T, ApprovalError>) {
        assert!(
            matches!(&result, Err(ApprovalError::Io(e)) if e.kind() == ErrorKind::PermissionDenied),
            "got {result:?}"
        );
        assert_io(result);
    }

    let root = tempfile::tempdir_in("/tmp").unwrap();
    let data = root.path().join(PATH_SENTINEL);
    let lock = root.path().join(format!("{PATH_SENTINEL}.lock"));
    write_private(&data, &pending_history());
    write_private(&lock, b"synthetic lock marker\n");
    let store = ApprovalStore::open(&data);
    let approved = store
        .resolve("approval-1", ApprovalDecision::Approve(ApprovalScope::Once))
        .unwrap();
    let expected = vec![approved.clone()];
    assert_eq!(store.read_all().unwrap(), expected);
    let history = fs::read(&data).unwrap();
    let original = (identity(&data), identity(&lock));

    for path in [&data, &lock] {
        for mode in [0o400, 0o200, 0o000] {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
            let restricted = (identity(&data), identity(&lock));
            let os_error = if mode == 0o400 {
                fs::OpenOptions::new().write(true).open(path).unwrap_err()
            } else {
                fs::File::open(path).unwrap_err()
            };
            assert_eq!(os_error.kind(), ErrorKind::PermissionDenied);

            // Advisory inspection needs only data; all other reads require a R/W lock.
            if path == &lock || mode == 0o400 {
                assert_eq!(ApprovalStore::inspect(&data).unwrap(), expected);
            } else {
                denied(ApprovalStore::inspect(&data));
            }
            let reopened = ApprovalStore::open(&data);
            for current in [&store, &reopened] {
                if path == &data && mode == 0o400 {
                    assert_eq!(current.read_all().unwrap(), expected);
                    assert_eq!(current.latest("approval-1").as_ref(), Some(&approved));
                    assert_eq!(current.submit(approved.request.clone()).unwrap(), approved);
                } else {
                    denied(current.read_all());
                    assert!(current.latest("approval-1").is_none());
                }
                denied(current.submit(request("approval-2")));
                denied(current.consume(&approved.request));
            }

            assert_eq!((identity(&data), identity(&lock)), restricted);
            fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!((identity(&data), identity(&lock)), original);
            assert_eq!(fs::read(&data).unwrap(), history);
            assert_eq!(fs::read(&lock).unwrap(), b"synthetic lock marker\n");
            assert_eq!(fs::read_dir(root.path()).unwrap().count(), 2);
            assert_eq!(store.read_all().unwrap(), expected);
            assert_eq!(reopened.read_all().unwrap(), expected);
        }
    }
}
