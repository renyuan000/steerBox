#![cfg(unix)]

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use steerbox::transcript_store::{
    SyncPolicy, TranscriptEntry, TranscriptKind, TranscriptReader, TranscriptRef, TranscriptStore,
};

const SESSION: &str = "session-1";
const FILE: &str = "session-1.jsonl";
const BODY: &str = "synthetic-body";

// A Deserialize implementation would make the marker type ambiguous.
const _: fn() = || {
    trait Marker<T> {
        fn check() {}
    }
    impl<T> Marker<()> for T {}
    impl<T: serde::de::DeserializeOwned> Marker<u8> for T {}
    let _ = <TranscriptRef as Marker<_>>::check;
};

fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("history");
    let workspace = temp.path().join("workspace");
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    fs::create_dir(&workspace).unwrap();
    (temp, root, workspace)
}

fn chunk(content: &str) -> TranscriptEntry {
    TranscriptEntry {
        message_id: "message-1".into(),
        model_call_id: Some("call-1".into()),
        kind: TranscriptKind::AssistantChunk,
        content: content.into(),
    }
}

fn seed(root: &Path, workspace: &Path, session: &str) -> TranscriptRef {
    let store = TranscriptStore::create(root, workspace, session, SyncPolicy::default()).unwrap();
    let reference = store.append_durable(chunk(BODY)).unwrap();
    store.close().unwrap();
    TranscriptReader::verify(root, workspace, session, &reference).unwrap();
    reference
}

#[test]
fn durable_chunk_syncs_pending_prefix_and_returns_a_private_reference() {
    let (_temp, root, workspace) = fixture();
    let store = TranscriptStore::create(&root, &workspace, SESSION, SyncPolicy::default()).unwrap();
    let first = store.append(chunk("pending")).unwrap();
    assert_eq!((first.written_sequence, first.durable_sequence), (1, 0));
    let reference = store.append_durable(chunk(BODY)).unwrap();
    assert_eq!(reference.sequence(), 2_u64);
    assert_eq!(store.status().unwrap().durable_sequence, 2);
    store.close().unwrap();
    TranscriptReader::verify(&root, &workspace, SESSION, &reference).unwrap();
    let debug = format!("{reference:?}");
    for marker in [SESSION, "message-1", "call-1", BODY] {
        assert!(!debug.contains(marker));
    }
}

#[test]
fn same_sequence_requires_the_original_session_and_exact_body() {
    let (_temp, root, workspace) = fixture();
    let reference = seed(&root, &workspace, SESSION);
    let other = seed(&root, &workspace, "session-2");
    assert_eq!(reference.sequence(), other.sequence());
    assert!(TranscriptReader::verify(&root, &workspace, "session-2", &reference).is_err());

    let path = root.join(FILE);
    let original = fs::read_to_string(&path).unwrap();
    let (before, after) = original.split_once(BODY).unwrap();
    fs::write(&path, format!("{before}synthetic-copy{after}")).unwrap();
    assert!(TranscriptReader::verify(&root, &workspace, SESSION, &reference).is_err());
}

#[test]
fn verification_checks_the_entire_tail_without_repair_or_disclosure() {
    let (_temp, root, workspace) = fixture();
    let reference = seed(&root, &workspace, SESSION);
    let path = root.join(FILE);
    let prefix = fs::read_to_string(&path).unwrap();
    let line = |sequence: u64, text: &str| {
        let record = serde_json::json!({
            "schema_version": 1, "session_id": SESSION, "sequence": sequence, "entry": chunk(text)
        });
        format!("{record}\n")
    };
    let valid = line(2, "safe");
    fs::write(&path, format!("{prefix}{valid}")).unwrap();
    TranscriptReader::verify(&root, &workspace, SESSION, &reference).unwrap();

    let duplicate = format!(r#"{{"sequence":2,{}"#, valid.strip_prefix('{').unwrap());
    let entry_line = |entry: &str| {
        format!("{{\"schema_version\":1,\"session_id\":\"session-1\",\"sequence\":2,\"entry\":{entry}}}\n")
    };
    for (case, tail) in [
        ("malformed", "{\n".into()),
        ("missing newline", valid.trim_end().into()),
        ("gap", line(3, "safe")),
        (
            "array record",
            format!(
                "[1,\"session-1\",2,{}]\n",
                serde_json::to_string(&chunk("ok")).unwrap()
            ),
        ),
        (
            "array entry",
            entry_line(r#"["m",null,"user_message","ok"]"#),
        ),
        (
            "missing call field",
            entry_line(r#"{"message_id":"m","kind":"user_message","content":"ok"}"#),
        ),
        (
            "duplicate entry key",
            entry_line(
                r#"{"message_id":"m","model_call_id":null,"kind":"user_message","content":"a","content":"b"}"#,
            ),
        ),
        ("duplicate key", duplicate),
        ("duplicate body key", line(2, r#"{"x":1,"x":2}"#)),
        ("sensitive", line(2, "password=synthetic-marker")),
    ] {
        let bytes = format!("{prefix}{tail}");
        fs::write(&path, &bytes).unwrap();
        let error =
            TranscriptReader::verify(&root, &workspace, SESSION, &reference).expect_err(case);
        assert!(!format!("{error:?} {error}").contains("synthetic-marker"));
        assert_eq!(fs::read_to_string(&path).unwrap(), bytes, "{case}");
    }
}

#[test]
fn reference_rejects_an_identical_copy_on_a_different_inode() {
    let (temp, root, workspace) = fixture();
    let reference = seed(&root, &workspace, SESSION);
    let path = root.join(FILE);
    let saved = temp.path().join("saved");
    fs::rename(&path, &saved).unwrap();
    fs::copy(&saved, &path).unwrap();
    assert!(TranscriptReader::verify(&root, &workspace, SESSION, &reference).is_err());
}

#[test]
fn escaped_body_at_limit_verifies_but_oversize_line_and_file_fail() {
    use steerbox::transcript_store::MAX_CONTENT_BYTES;
    let (_temp, root, workspace) = fixture();
    let store = TranscriptStore::create(&root, &workspace, SESSION, SyncPolicy::default()).unwrap();
    let reference = store.append_durable(chunk(BODY)).unwrap();
    let large = store
        .append_durable(chunk(&"\u{1}".repeat(MAX_CONTENT_BYTES)))
        .unwrap();
    store.close().unwrap();
    TranscriptReader::verify(&root, &workspace, SESSION, &large).unwrap();
    let verify = || TranscriptReader::verify(&root, &workspace, SESSION, &reference);
    verify().unwrap();
    let path = root.join(FILE);
    let mut record = fs::read(&path).unwrap();
    record.pop();
    record.extend_from_slice(&[b' '; 2048]);
    record.push(b'\n');
    fs::write(&path, &record).unwrap();
    assert!(verify().is_err());
    record.truncate(record.len() - 2049);
    record.push(b'\n');
    fs::write(&path, record).unwrap();
    verify().unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len((1 << 30) + 1)
        .unwrap();
    assert!(verify().is_err());
}

#[test]
fn missing_history_is_never_created() {
    let (temp, root, workspace) = fixture();
    let reference = seed(&root, &workspace, SESSION);
    fs::rename(root.join(FILE), temp.path().join("saved")).unwrap();
    assert!(TranscriptReader::verify(&root, &workspace, SESSION, &reference).is_err());
    assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
    fs::remove_dir(&root).unwrap();
    assert!(TranscriptReader::verify(&root, &workspace, SESSION, &reference).is_err());
    assert!(!root.try_exists().unwrap());
}

#[test]
fn rejects_linked_or_public_history_and_overlapping_trees() {
    let (temp, root, workspace) = fixture();
    let reference = seed(&root, &workspace, SESSION);
    let verify = |r: &Path, w: &Path| TranscriptReader::verify(r, w, SESSION, &reference);
    let alias = temp.path().join("alias");
    symlink(&root, &alias).unwrap();
    assert!(verify(&alias, &workspace).is_err());
    let source_alias = temp.path().join("workspace-alias");
    symlink(&workspace, &source_alias).unwrap();
    assert!(verify(&root, &source_alias).is_err());
    let nested = root.join("nested");
    fs::create_dir(&nested).unwrap();
    for overlap in [temp.path(), &root, &nested] {
        assert!(verify(&root, overlap).is_err());
    }
    let path = root.join(FILE);
    for (target, mode) in [(&root, 0o700), (&path, 0o600)] {
        fs::set_permissions(target, fs::Permissions::from_mode(mode | 0o044)).unwrap();
        assert!(verify(&root, &workspace).is_err());
        fs::set_permissions(target, fs::Permissions::from_mode(mode)).unwrap();
    }
    verify(&root, &workspace).unwrap();
    let saved = temp.path().join("saved");
    fs::hard_link(&path, &saved).unwrap();
    assert!(verify(&root, &workspace).is_err());
    fs::remove_file(&path).unwrap();
    symlink(&saved, &path).unwrap();
    assert!(verify(&root, &workspace).is_err());
}
