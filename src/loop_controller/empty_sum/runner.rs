//! One exclusive build directory per published intent. A partial directory is
//! reconciliation evidence, never permission to resume or start another build.
use super::{build_request, compiler, with_intent, TARGET};
use crate::approval_contract::{
    consume_fixed_build, live_fixed_build, ApprovalStatus, FIXED_BUILD_TOOL,
};
use crate::recovery_input::persist_build_file;
use serde_json::{json, Value};
use std::fs::{self, DirBuilder, File};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::Path;

pub(super) fn create_private(dir: &Path) -> Option<()> {
    DirBuilder::new().mode(0o700).create(dir).ok()?;
    File::open(dir.parent()?).ok()?.sync_all().ok()
}

pub(super) fn save(dir: &Path, name: &str, record: &Value) -> Option<()> {
    persist_build_file(&dir.join(name), &serde_json::to_vec(record).ok()?).ok()
}

pub(super) fn same_directory(path: &Path, pinned: &fs::Metadata) -> Option<()> {
    let meta = fs::symlink_metadata(path).ok()?;
    (meta.is_dir()
        && (meta.dev(), meta.ino(), meta.uid(), meta.mode())
            == (pinned.dev(), pinned.ino(), pinned.uid(), pinned.mode())
        && path.canonicalize().ok()? == path)
        .then_some(())
}

pub fn build(
    config: &Path,
    publication_key: &str,
    workspace: &Path,
    verification_key: &str,
    expected: &str,
) -> Option<Value> {
    if publication_key == verification_key {
        return None;
    }
    let (dir, mut evidence, version, store, stage) = with_intent(
        config,
        publication_key,
        workspace,
        |intent, ledger, sources| {
            let request = build_request(&intent, verification_key, expected)?;
            live_fixed_build(ledger.records, &request).ok()?;
            // Also catch an orphaned consumption if the build directory was lost.
            if ledger.records.values().any(|record| {
                record.status == ApprovalStatus::Consumed
                    && record.request.tool_id == FIXED_BUILD_TOOL
                    && record.request.capability == request.capability
            }) || !compiler::tools_match()
            {
                return None;
            }
            let dir = ledger
                .runtime
                .join(".steerbox")
                .join(format!("build-{}", expected.strip_prefix("sha256:")?));
            let version = intent.metadata["after_sha256"].as_str()?.to_owned();
            let mut evidence = json!({
                "schema": "empty-sum-v1:build-run:1",
                "verification_key": verification_key,
                "approval_request_id": request.request_id,
                "build_intent_sha256": expected,
                "build_intent": intent.metadata,
                "tests_authorized": false,
                "tests_run": false,
                "planned_at": chrono::Utc::now(),
                "status": "planned",
            });
            let store = ledger.parent.directory_metadata().ok()?;
            same_directory(dir.parent()?, &store)?;
            create_private(&dir)?;
            let stage = fs::symlink_metadata(&dir).ok()?;
            same_directory(dir.parent()?, &store)?;
            same_directory(&dir, &stage)?;
            save(&dir, "planned.json", &evidence)?;
            for (path, name) in [
                (TARGET, "totals.rs"),
                ("src/lib.rs", "lib.rs"),
                ("checks.rs", "checks.rs"),
            ] {
                persist_build_file(&dir.join(name), sources.get(path)?.as_bytes()).ok()?;
            }
            persist_build_file(
                &dir.join("probe.rs"),
                include_bytes!("../../../scripts/empty_sum_probe.rs"),
            )
            .ok()?;
            for driver in ["checks", "probe"] {
                create_private(&dir.join(driver))?;
            }
            same_directory(dir.parent()?, &store)?;
            same_directory(&dir, &stage)?;
            consume_fixed_build(
                ledger.parent,
                ledger.metadata,
                ledger.raw_lines,
                ledger.records,
                &request,
            )
            .ok()?;
            evidence["started_at"] = json!(chrono::Utc::now());
            evidence["status"] = json!("started");
            save(&dir, "started.json", &evidence)?;
            Some((dir, evidence, version, store, stage))
        },
    )?;

    // The exclusive intent directory and durable consumption fence replays
    // after releasing the project locks, including across process restarts.
    same_directory(dir.parent()?, &store)?;
    same_directory(&dir, &stage)?;
    let result = compiler::compile(&dir, &version);
    same_directory(dir.parent()?, &store)?;
    same_directory(&dir, &stage)?;
    let Some((checks, probe)) = result else {
        evidence["status"] = json!("uncertain");
        save(&dir, "uncertain.json", &evidence)?;
        return None;
    };
    let artifact = |role: &str, hash: String| {
        let size = fs::symlink_metadata(dir.join(role).join("program"))
            .ok()?
            .len();
        Some(json!({"path": format!("{role}/program"), "sha256": hash, "bytes": size}))
    };
    evidence["artifacts"] = json!({
        "checks": artifact("checks", checks)?,
        "probe": artifact("probe", probe)?,
    });
    evidence["completed_at"] = json!(chrono::Utc::now());
    evidence["status"] = json!("built");
    save(&dir, "built.json", &evidence)?;
    Some(evidence)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_rejects_replaced_runtime_even_when_directory_modes_match() {
        let tmp = tempfile::tempdir().unwrap();
        let runtime = tmp.path().join("runtime");
        create_private(&runtime).unwrap();
        let pinned = fs::symlink_metadata(&runtime).unwrap();
        assert_eq!(same_directory(&runtime, &pinned), Some(()));
        fs::rename(&runtime, tmp.path().join("previous")).unwrap();
        create_private(&runtime).unwrap();
        assert_eq!(same_directory(&runtime, &pinned), None);
    }
}
