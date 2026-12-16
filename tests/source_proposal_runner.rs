#![cfg(unix)]

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    time::SystemTime,
};
use steerbox::tool_executor::source_patch::{review_scoped, PreviewError};
use tempfile::TempDir;

type Versions = BTreeMap<String, String>;
type Snapshot = BTreeMap<String, (Vec<u8>, u64, u32, SystemTime)>;

const TARGET: &str = "src/totals.rs";
const OTHER: &str = "src/other.rs";
const COMPANION: &str = "src/units.rs";
const UNITS: &str = "pub const SCALE: u32 = 10;\n";
const SOURCE: &str = "pub fn sum(values: &[i32]) -> i64 {\n    i64::from(values[0])\n}\n";
const CANDIDATE: &str =
    "pub fn sum(values: &[i32]) -> i64 {\n    values.iter().copied().map(i64::from).sum()\n}\n";
const EXPECTED: &str = "i64::from(values[0])";
const REPLACEMENT: &str = "values.iter().copied().map(i64::from).sum()";
const SUMMARY: &str = "private-review-summary";

fn digest(text: &str) -> String {
    format!("sha256:{:x}", Sha256::digest(text.as_bytes()))
}

fn proposal(path: &str, expected: &str, replacement: &str) -> Value {
    json!({
        "decision": "complete_loop", "summary": SUMMARY,
        "action": {
            "schema_version": 1, "action_id": "fix", "tool_id": "propose_source_patch",
            "parameters": {"path": path, "expected": expected, "replacement": replacement},
            "path_scope": {"root": "/workspace", "allowed_paths": [path]},
            "verification": {"verifier_tool_id": "preview_source", "parameters": {"path": path}}
        }
    })
}

struct Fixture {
    workspace: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let fixture = Self {
            workspace: tempfile::tempdir().unwrap(),
        };
        fs::create_dir(fixture.workspace.path().join("src")).unwrap();
        fixture.write(TARGET, SOURCE);
        fixture.write(COMPANION, UNITS);
        // The unauthorized target also matches the proposed edit.
        fixture.write(OTHER, SOURCE);
        fixture
    }

    fn write(&self, path: &str, text: &str) {
        let file = self.workspace.path().join(path);
        fs::write(&file, text).unwrap();
        fs::set_permissions(file, fs::Permissions::from_mode(0o600)).unwrap();
    }

    fn versions() -> Versions {
        Versions::from([
            (TARGET.into(), digest(SOURCE)),
            (COMPANION.into(), digest(UNITS)),
        ])
    }

    fn snapshot(&self) -> Snapshot {
        let root = self.workspace.path();
        assert_eq!(fs::read_dir(root).unwrap().count(), 1);
        let src = root.join("src");
        assert!(fs::symlink_metadata(&src).unwrap().is_dir());
        fs::read_dir(src)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                let meta = fs::symlink_metadata(entry.path()).unwrap();
                assert!(meta.is_file());
                let name = entry.file_name().into_string().unwrap();
                let bytes = fs::read(entry.path()).unwrap();
                let state = (bytes, meta.ino(), meta.mode(), meta.modified().unwrap());
                (name, state)
            })
            .collect()
    }

    fn review(&self, versions: &Versions, input: &str) -> Result<Value, PreviewError> {
        let before = self.snapshot();
        let root = self.workspace.path().canonicalize().unwrap();
        // On atime/relatime mounts, isolate unexpected reads from our snapshots.
        let other = fs::File::open(root.join(OTHER)).unwrap();
        let past = SystemTime::UNIX_EPOCH;
        other
            .set_times(fs::FileTimes::new().set_accessed(past))
            .unwrap();
        let result = review_scoped(&root, versions, input.as_bytes());
        assert_eq!(other.metadata().unwrap().accessed().unwrap(), past);
        assert_eq!(self.snapshot(), before);
        result.map(|proposal| serde_json::to_value(proposal).unwrap())
    }
}

fn sum_proposal() -> String {
    proposal(TARGET, EXPECTED, REPLACEMENT).to_string()
}

#[test]
fn reviews_either_authorized_file_as_a_single_flat_proposal() {
    let fixture = Fixture::new();
    let versions = Fixture::versions();
    for (path, source, candidate, expected, replacement, line) in [
        (TARGET, SOURCE, CANDIDATE, EXPECTED, REPLACEMENT, 2),
        (
            COMPANION,
            UNITS,
            "pub const SCALE: u32 = 12;\n",
            "10",
            "12",
            1,
        ),
    ] {
        let input = proposal(path, expected, replacement).to_string();
        assert_eq!(
            fixture.review(&versions, &input).unwrap(),
            json!({
                "path": path, "status": "proposed", "written": false, "tests_run": false,
                "before_sha256": digest(source), "after_sha256": digest(candidate),
                "start_line": line, "patch": {"expected": expected, "replacement": replacement}
            })
        );
    }
}

#[test]
fn rejects_unlisted_target_and_inconsistent_single_file_scope() {
    let fixture = Fixture::new();
    let versions = Fixture::versions();
    let unlisted = proposal(OTHER, EXPECTED, REPLACEMENT);
    let mut broad = proposal(TARGET, EXPECTED, REPLACEMENT);
    broad["action"]["path_scope"]["allowed_paths"] = json!([TARGET, COMPANION]);
    let mut redirected = proposal(TARGET, EXPECTED, REPLACEMENT);
    redirected["action"]["verification"]["parameters"]["path"] = json!(COMPANION);
    for input in [unlisted, broad, redirected] {
        assert_eq!(
            fixture.review(&versions, &input.to_string()),
            Err(PreviewError::Input)
        );
    }
}

#[test]
fn checks_full_versions_even_for_the_unselected_file() {
    let fixture = Fixture::new();
    let mut versions = Fixture::versions();
    let input = sum_proposal();
    let changed = "pub const SCALE: u32 = 11;\n";
    fixture.write(COMPANION, changed);
    assert_eq!(fixture.review(&versions, &input), Err(PreviewError::Source));
    versions.insert(COMPANION.into(), digest(changed));
    assert!(fixture.review(&versions, &input).is_ok());
    versions.insert(TARGET.into(), digest(CANDIDATE));
    assert_eq!(fixture.review(&versions, &input), Err(PreviewError::Source));
}

#[test]
fn binds_digests_and_patch_matches_to_their_own_paths() {
    let fixture = Fixture::new();
    let swapped = Versions::from([
        (TARGET.into(), digest(UNITS)),
        (COMPANION.into(), digest(SOURCE)),
    ]);
    assert_eq!(
        fixture.review(&swapped, &sum_proposal()),
        Err(PreviewError::Source)
    );

    let input = proposal(TARGET, "SCALE", "FACTOR").to_string();
    assert_eq!(
        fixture.review(&Fixture::versions(), &input),
        Err(PreviewError::Match)
    );
}

#[test]
fn requires_a_present_unselected_file_with_a_valid_digest() {
    let fixture = Fixture::new();
    let input = sum_proposal();
    let mut versions = Fixture::versions();
    let extra = "src/values.rs";
    versions.insert(extra.into(), digest(UNITS));
    assert_eq!(fixture.review(&versions, &input), Err(PreviewError::Source));

    fixture.write(extra, UNITS);
    assert!(fixture.review(&versions, &input).is_ok());
    versions.insert(extra.into(), "sha256:bad".into());
    assert_eq!(fixture.review(&versions, &input), Err(PreviewError::Source));
}

#[test]
fn rejects_disallowed_unselected_paths_even_with_matching_content() {
    let fixture = Fixture::new();
    fixture.write("src/.hidden.rs", UNITS);
    fixture.write("src/units.txt", UNITS);
    let input = sum_proposal();
    for path in [
        "src/./units.rs",
        "src/../src/units.rs",
        "src/.hidden.rs",
        "src/units.txt",
    ] {
        let versions = Versions::from([
            (TARGET.into(), digest(SOURCE)),
            (path.into(), digest(UNITS)),
        ]);
        assert_eq!(
            fixture.review(&versions, &input),
            Err(PreviewError::Source),
            "{path}"
        );
    }
}

#[test]
fn rejects_duplicate_keys_before_json_normalization() {
    let fixture = Fixture::new();
    let valid = sum_proposal();
    for (key, duplicate) in [
        (r#""summary":"#, r#""summary":"private-review-summary","#),
        (r#""path":"#, r#""path":"src/totals.rs","#),
        (r#""path":"#, r#""\u0070ath":"src/totals.rs","#),
    ] {
        let positions: Vec<_> = valid.match_indices(key).collect();
        assert_eq!(positions.len(), if key == r#""path":"# { 2 } else { 1 });
        for (index, _) in positions {
            let mut input = valid.clone();
            input.insert_str(index, duplicate);
            assert_eq!(
                serde_json::from_str::<Value>(&input).unwrap(),
                proposal(TARGET, EXPECTED, REPLACEMENT)
            );
            assert_eq!(
                fixture.review(&Fixture::versions(), &input),
                Err(PreviewError::Input)
            );
        }
    }
}

#[test]
fn rejects_empty_scope_and_ninth_file_below_byte_limit() {
    let fixture = Fixture::new();
    let input = sum_proposal();
    let mut versions = Versions::new();
    assert_eq!(fixture.review(&versions, &input), Err(PreviewError::Source));
    versions.insert(TARGET.into(), digest(SOURCE));
    assert!(fixture.review(&versions, &input).is_ok());
    for i in 1..=8 {
        let path = format!("src/file{i}.rs");
        fixture.write(&path, UNITS);
        versions.insert(path, digest(UNITS));
        if versions.len() == 8 {
            assert!(fixture.review(&versions, &input).is_ok());
        }
    }
    assert_eq!(versions.len(), 9);
    assert_eq!(fixture.review(&versions, &input), Err(PreviewError::Source));
}

#[test]
fn enforces_combined_byte_limit_across_matching_versions() {
    let fixture = Fixture::new();
    let input = sum_proposal();
    let mut versions = Versions::from([(TARGET.into(), digest(SOURCE))]);
    // Keep each file below 16 KiB; the multibyte comment distinguishes bytes from chars.
    let first = format!("//{}\n", "\u{03bb}".repeat(6000));
    let remaining = 32 * 1024 - SOURCE.len() - first.len();
    let second = format!("//{}\n", "x".repeat(remaining / 2 - 3));
    let mut last = format!("//{}\n", "y".repeat(remaining - second.len() - 3));
    for (path, text) in [
        ("src/a.rs", &first),
        ("src/b.rs", &second),
        (COMPANION, &last),
    ] {
        fixture.write(path, text);
        versions.insert(path.into(), digest(text));
    }
    assert_eq!(
        SOURCE.len() + first.len() + second.len() + last.len(),
        32 * 1024
    );
    assert!(fixture.review(&versions, &input).is_ok());

    last.push(' ');
    fixture.write(COMPANION, &last);
    versions.insert(COMPANION.into(), digest(&last));
    assert_eq!(fixture.review(&versions, &input), Err(PreviewError::Source));
}
