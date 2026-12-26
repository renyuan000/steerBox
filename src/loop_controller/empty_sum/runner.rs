//! One exclusive build directory per intent. A partial directory is
//! reconciliation evidence, never permission to resume or start another build.
use super::{
    build_request, compiler, digest, with_mode_intent, ArtifactPolicy, BuildIntent, Mode,
    PinnedApprovalLedger, ORIGINAL_BYTES, TARGET,
};
use crate::approval_contract::{
    consume_fixed_build, live_fixed_build, ApprovalStatus, ApprovalWindow, FIXED_BUILD_TOOL,
};
use crate::audit_store::AuditParent;
use crate::recovery_input::persist_build_file;
use crate::workspace_read::read_single_link_regular_bounded;
use serde_json::{json, Value};
use std::fs::{self, DirBuilder, File};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::Path;

const FINALIZATION_PENDING: &str = "finalization-pending.json";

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

pub(super) fn finalization_complete(dir: &Path) -> Option<()> {
    let pending = AuditParent::open(&dir.join(FINALIZATION_PENDING), false).ok()??;
    pending.open_read_candidate().ok()?.is_none().then_some(())
}

fn finalize_build_with_io(
    dir: &Path,
    stage: &fs::Metadata,
    evidence: &Value,
    save_record: impl FnMut(&Path, &str, &Value) -> Option<()>,
    sync_removed: impl FnOnce(&AuditParent) -> std::io::Result<()>,
) -> Option<()> {
    finalize_receipt_with_io(
        dir,
        stage,
        "built.json",
        evidence,
        save_record,
        sync_removed,
    )
}

pub(super) fn finalize_test(dir: &Path, stage: &fs::Metadata, evidence: &Value) -> Option<()> {
    finalize_receipt_with_io(
        dir,
        stage,
        "tested.json",
        evidence,
        save,
        AuditParent::sync_directory,
    )
}

fn finalize_receipt_with_io(
    dir: &Path,
    stage: &fs::Metadata,
    name: &str,
    evidence: &Value,
    mut save_record: impl FnMut(&Path, &str, &Value) -> Option<()>,
    sync_removed: impl FnOnce(&AuditParent) -> std::io::Result<()>,
) -> Option<()> {
    same_directory(dir, stage)?;
    let pending = AuditParent::open(&dir.join(FINALIZATION_PENDING), false).ok()??;
    same_directory(dir, &pending.directory_metadata().ok()?)?;
    // A complete receipt left by an unconfirmed save must remain fenced.
    let mut marker = evidence.clone();
    marker["status"] = json!("finalization_pending");
    save_record(dir, FINALIZATION_PENDING, &marker)?;
    same_directory(dir, stage)?;
    save_record(dir, name, evidence)?;
    same_directory(dir, stage)?;
    pending.remove_file().ok()?;
    // If this sync fails, the receipt is already durable. Live absence is safe;
    // a crash that restores the pending entry makes test verification reject.
    sync_removed(&pending).ok()?;
    same_directory(dir, stage)
}

fn save_compile_failure(
    dir: &Path,
    mut evidence: Value,
    failure: compiler::CompileFailure,
) -> Option<()> {
    evidence["status"] = json!("uncertain");
    evidence["delivery_status"] = json!("incomplete");
    match failure {
        compiler::CompileFailure::StageFailed {
            stage,
            exit_code,
            candidate_diagnostics,
        } => {
            evidence["incomplete_reason"] = json!("compile_stage_failed");
            evidence["failure"] = json!({
                "stage":stage, "category":"nonzero_exit", "exit_code":exit_code,
            });
            if let Some(projection) = candidate_diagnostics {
                evidence["failure"]["candidate_diagnostics"] = projection;
            }
        }
        compiler::CompileFailure::Uncertain => {
            evidence["incomplete_reason"] = json!("build_uncertain");
        }
    }
    save(dir, "uncertain.json", &evidence)
}

pub fn build(
    config: &Path,
    publication_key: &str,
    workspace: &Path,
    verification_key: &str,
    expected: &str,
) -> Option<Value> {
    build_for_mode(
        config,
        publication_key,
        workspace,
        verification_key,
        expected,
        Mode::Published,
    )
}

pub fn baseline_build(
    config: &Path,
    publication_key: &str,
    workspace: &Path,
    verification_key: &str,
    expected: &str,
) -> Option<Value> {
    build_for_mode(
        config,
        publication_key,
        workspace,
        verification_key,
        expected,
        Mode::Baseline,
    )
}

pub fn reproduce_build(
    config: &Path,
    task: &str,
    workspace: &Path,
    key: &str,
    expected: &str,
) -> Option<Value> {
    build_for_mode(config, task, workspace, key, expected, Mode::Reproduce)
}

fn build_for_mode(
    config: &Path,
    publication_key: &str,
    workspace: &Path,
    verification_key: &str,
    expected: &str,
    mode: Mode,
) -> Option<Value> {
    if publication_key == verification_key {
        return None;
    }
    let staged = with_mode_intent(
        config,
        publication_key,
        workspace,
        mode,
        None,
        |intent, ledger, sources| {
            stage_build(intent, &ledger, sources, verification_key, expected, None)
        },
    )?;
    run_staged(staged, || true)
}

pub(super) struct RepairGuard<'a> {
    pub(super) start: &'a crate::domain::EventEnvelope,
    pub(super) clear: &'a dyn Fn() -> bool,
}

pub(super) struct StagedBuild {
    dir: std::path::PathBuf,
    evidence: Value,
    version: String,
    mode: Mode,
    artifact_policy: ArtifactPolicy,
    store: fs::Metadata,
    stage: fs::Metadata,
}

impl StagedBuild {
    pub(super) fn started_at(&self) -> Option<&str> {
        self.evidence["started_at"].as_str()
    }
}

pub(super) fn stage_build(
    intent: BuildIntent,
    ledger: &PinnedApprovalLedger<'_>,
    sources: std::collections::BTreeMap<String, String>,
    verification_key: &str,
    expected: &str,
    guard: Option<RepairGuard<'_>>,
) -> Option<StagedBuild> {
    stage_build_with_clock(
        intent,
        ledger,
        sources,
        verification_key,
        expected,
        guard,
        chrono::Utc::now,
    )
}

pub(super) fn stage_build_with_clock(
    intent: BuildIntent,
    ledger: &PinnedApprovalLedger<'_>,
    sources: std::collections::BTreeMap<String, String>,
    verification_key: &str,
    expected: &str,
    guard: Option<RepairGuard<'_>>,
    mut now: impl FnMut() -> chrono::DateTime<chrono::Utc>,
) -> Option<StagedBuild> {
    let mode = intent.mode;
    if guard.is_some() != (intent.metadata["schema"] == "empty-sum-v1:repair-build:1") {
        return None;
    }
    let request = build_request(&intent, verification_key, expected)?;
    let grant = live_fixed_build(ledger.records, &request).ok()?;
    let window = if guard.is_some() {
        Some(ApprovalWindow::from_live(grant)?)
    } else {
        None
    };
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
    let version = intent.source_sha256()?.to_owned();
    let store = ledger.parent.directory_metadata().ok()?;
    same_directory(dir.parent()?, &store)?;
    if let Some(guard) = &guard {
        if !fs::symlink_metadata(&dir).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            || !(guard.clear)()
        {
            return None;
        }
        ledger.append_original_events(&intent.project_id, std::slice::from_ref(guard.start))?;
    }
    let planned = now();
    if let Some(guard) = &guard {
        let recorded = guard
            .start
            .recorded_at
            .parse::<chrono::DateTime<chrono::Utc>>()
            .ok()?;
        if planned < recorded || !window?.contains(planned) {
            return None;
        }
    }
    let mut evidence = json!({
        "schema": "empty-sum-v1:build-run:1",
        "verification_key": verification_key,
        "approval_request_id": request.request_id,
        "build_intent_sha256": expected,
        "build_intent": intent.metadata,
        "tests_authorized": false,
        "tests_run": false,
        "planned_at": planned,
        "status": "planned",
    });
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
        let bytes = match (mode, path) {
            (Mode::Baseline, TARGET) => ORIGINAL_BYTES,
            _ => sources.get(path)?.as_bytes(),
        };
        persist_build_file(&dir.join(name), bytes).ok()?;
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
    if guard.as_ref().is_some_and(|guard| !(guard.clear)()) {
        return None;
    }
    consume_fixed_build(
        ledger.parent,
        ledger.metadata,
        ledger.raw_lines,
        ledger.records,
        &request,
    )
    .ok()?;
    let started = now();
    if window.is_some_and(|window| started < planned || !window.contains(started)) {
        return None;
    }
    evidence["started_at"] = json!(started);
    evidence["status"] = json!("started");
    save(&dir, "started.json", &evidence)?;
    Some(StagedBuild {
        dir,
        evidence,
        version,
        mode,
        artifact_policy: intent.artifact_policy,
        store,
        stage,
    })
}

pub(super) fn run_staged(staged: StagedBuild, clear: impl FnOnce() -> bool) -> Option<Value> {
    let StagedBuild {
        dir,
        mut evidence,
        version,
        mode,
        artifact_policy,
        store,
        stage,
    } = staged;
    // The exclusive intent directory and durable consumption fence replays
    // after releasing the project locks, including across process restarts.
    same_directory(dir.parent()?, &store)?;
    same_directory(&dir, &stage)?;
    if !clear() {
        return None;
    }
    let result = match (mode, artifact_policy) {
        (Mode::Baseline | Mode::Reproduce, _) => compiler::compile_baseline(&dir, &version),
        (Mode::Published, ArtifactPolicy::Calibrated) => compiler::compile(&dir, &version),
        (Mode::Published, ArtifactPolicy::LocalBuildReceipt) => {
            compiler::compile_candidate(&dir, &version)
        }
    };
    same_directory(dir.parent()?, &store)?;
    same_directory(&dir, &stage)?;
    let (checks, probe) = match result {
        Ok(hashes) => hashes,
        Err(failure) => {
            save_compile_failure(&dir, evidence, failure)?;
            return None;
        }
    };
    let artifact = |role: &str, hash: String| {
        let folder = dir.join(role);
        let pinned = fs::symlink_metadata(&folder).ok()?;
        same_directory(&folder, &pinned)?;
        if pinned.mode() & 0o7777 != 0o700 || pinned.uid() != stage.uid() {
            return None;
        }
        let path = folder.join("program");
        let before = fs::symlink_metadata(&path).ok()?;
        if before.mode() & 0o7777 != 0o700 {
            return None;
        }
        let bytes = read_single_link_regular_bounded(&path, 32 * 1024 * 1024).ok()?;
        if bytes.is_empty()
            || bytes.len() as u64 != before.len()
            || digest(&bytes) != hash
            || crate::recovery_inspector::metadata_changed(
                &before,
                &fs::symlink_metadata(path).ok()?,
            )
        {
            return None;
        }
        same_directory(&folder, &pinned)?;
        Some(json!({"path": format!("{role}/program"), "sha256": hash, "bytes": bytes.len()}))
    };
    evidence["artifacts"] = json!({
        "checks": artifact("checks", checks)?,
        "probe": artifact("probe", probe)?,
    });
    same_directory(dir.parent()?, &store)?;
    same_directory(&dir, &stage)?;
    evidence["completed_at"] = json!(chrono::Utc::now());
    evidence["status"] = json!("built");
    finalize_build_with_io(&dir, &stage, &evidence, save, AuditParent::sync_directory)?;
    Some(evidence)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::fs::symlink;

    #[test]
    fn uncertain_build_persists_incomplete_without_inventing_an_exit() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap().join("build");
        create_private(&dir).unwrap();
        let started = json!({"status":"started","tests_run":false});
        save_compile_failure(&dir, started, compiler::CompileFailure::Uncertain).unwrap();
        let bytes = crate::recovery_input::read_build_file(&dir.join("uncertain.json")).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap(),
            json!({"status":"uncertain", "tests_run":false,
                   "delivery_status":"incomplete", "incomplete_reason":"build_uncertain"})
        );
        assert!(!dir.join("built.json").exists());
    }

    #[derive(Clone, Copy)]
    enum SaveFailure {
        Write,
        FileSync,
        DirectorySync,
    }

    // Real exclusive file creation and writes, with a failure at the selected
    // persistence boundary. Write failure may leave all bytes on disk too.
    fn interrupted_save(
        dir: &Path,
        name: &str,
        record: &Value,
        failure: SaveFailure,
    ) -> Option<()> {
        let parent = AuditParent::open(&dir.join(name), false).ok()??;
        let mut file = parent.open_create_new_candidate().ok()?;
        file.write_all(&serde_json::to_vec(record).ok()?)
            .and_then(|()| match failure {
                SaveFailure::Write => Err(std::io::Error::other("injected write failure")),
                _ => Ok(()),
            })
            .ok()?;
        match failure {
            SaveFailure::FileSync => Err(std::io::Error::other("injected file sync failure")),
            _ => file.sync_all(),
        }
        .ok()?;
        match failure {
            SaveFailure::DirectorySync => {
                Err(std::io::Error::other("injected directory sync failure"))
            }
            _ => parent.sync_directory(),
        }
        .ok()
    }

    fn rejects_unconfirmed_save(name: &str, failure: SaveFailure) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap().join("build");
        create_private(&dir).unwrap();
        let stage = fs::symlink_metadata(&dir).unwrap();
        let evidence = json!({"status":"built", "build_intent_sha256":"synthetic"});
        let mut calls = Vec::new();
        let result = finalize_build_with_io(
            &dir,
            &stage,
            &evidence,
            |dir, candidate, record| {
                calls.push(candidate.to_owned());
                if candidate == "built.json" {
                    assert_eq!(finalization_complete(dir), None);
                    assert_eq!(
                        crate::recovery_input::read_build_file(&dir.join(FINALIZATION_PENDING))
                            .unwrap(),
                        {
                            let mut marker = record.clone();
                            marker["status"] = json!("finalization_pending");
                            serde_json::to_vec(&marker).unwrap()
                        }
                    );
                }
                if candidate == name {
                    interrupted_save(dir, candidate, record, failure)
                } else {
                    save(dir, candidate, record)
                }
            },
            |_| panic!("an unconfirmed save must not remove the pending marker"),
        );
        assert_eq!(result, None);
        assert_eq!(finalization_complete(&dir), None);
        let mut expected = evidence.clone();
        if name == FINALIZATION_PENDING {
            expected["status"] = json!("finalization_pending");
        }
        assert_eq!(
            crate::recovery_input::read_build_file(&dir.join(name)).unwrap(),
            serde_json::to_vec(&expected).unwrap()
        );
        if name == FINALIZATION_PENDING {
            assert_eq!(calls, [FINALIZATION_PENDING]);
            assert!(!dir.join("built.json").exists());
        } else {
            assert_eq!(calls, [FINALIZATION_PENDING, "built.json"]);
        }
    }

    #[test]
    fn unconfirmed_test_receipt_is_not_reproduction_evidence() {
        for failure in [
            SaveFailure::Write,
            SaveFailure::FileSync,
            SaveFailure::DirectorySync,
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().canonicalize().unwrap().join("test");
            create_private(&dir).unwrap();
            let stage = fs::symlink_metadata(&dir).unwrap();
            let receipt = json!({"status":"tested","test_exit":101});
            let result = finalize_receipt_with_io(
                &dir,
                &stage,
                "tested.json",
                &receipt,
                |dir, name, record| match name {
                    "tested.json" => interrupted_save(dir, name, record, failure),
                    FINALIZATION_PENDING => save(dir, name, record),
                    _ => panic!("unexpected receipt"),
                },
                |_| panic!("unconfirmed test must retain the marker"),
            );
            assert_eq!(result, None);
            assert_eq!(
                fs::read(dir.join("tested.json")).unwrap(),
                serde_json::to_vec(&receipt).unwrap()
            );
            assert_eq!(finalization_complete(&dir), None);
            assert!(finalize_test(&dir, &stage, &receipt).is_none());
        }
    }

    #[test]
    fn finalization_rejects_complete_built_after_write_failure() {
        rejects_unconfirmed_save("built.json", SaveFailure::Write);
    }

    #[test]
    fn finalization_rejects_complete_built_after_file_sync_failure() {
        rejects_unconfirmed_save("built.json", SaveFailure::FileSync);
    }

    #[test]
    fn finalization_rejects_complete_built_after_directory_sync_failure() {
        rejects_unconfirmed_save("built.json", SaveFailure::DirectorySync);
    }

    #[test]
    fn finalization_never_writes_built_after_pending_write_failure() {
        rejects_unconfirmed_save(FINALIZATION_PENDING, SaveFailure::Write);
    }

    #[test]
    fn finalization_never_writes_built_after_pending_file_sync_failure() {
        rejects_unconfirmed_save(FINALIZATION_PENDING, SaveFailure::FileSync);
    }

    #[test]
    fn finalization_never_writes_built_after_pending_directory_sync_failure() {
        rejects_unconfirmed_save(FINALIZATION_PENDING, SaveFailure::DirectorySync);
    }

    #[test]
    fn finalization_confirms_built_before_removing_and_syncing_pending() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap().join("build");
        create_private(&dir).unwrap();
        let stage = fs::symlink_metadata(&dir).unwrap();
        let evidence = json!({"status":"built"});
        let mut cleanup_calls = 0;
        assert_eq!(
            finalize_build_with_io(&dir, &stage, &evidence, save, |parent| {
                cleanup_calls += 1;
                assert_eq!(finalization_complete(&dir), Some(()));
                assert_eq!(
                    crate::recovery_input::read_build_file(&dir.join("built.json")).unwrap(),
                    serde_json::to_vec(&evidence).unwrap()
                );
                parent.sync_directory()
            }),
            Some(())
        );
        assert_eq!(cleanup_calls, 1);
        assert_eq!(finalization_complete(&dir), Some(()));
    }

    #[test]
    fn finalization_cleanup_sync_failure_keeps_confirmed_built_safe() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap().join("build");
        create_private(&dir).unwrap();
        let stage = fs::symlink_metadata(&dir).unwrap();
        let evidence = json!({"status":"built"});
        assert_eq!(
            finalize_build_with_io(&dir, &stage, &evidence, save, |_| {
                Err(std::io::Error::other(
                    "injected cleanup directory sync failure",
                ))
            }),
            None
        );
        assert_eq!(finalization_complete(&dir), Some(()));
        assert_eq!(
            crate::recovery_input::read_build_file(&dir.join("built.json")).unwrap(),
            serde_json::to_vec(&evidence).unwrap()
        );
        // A possible post-crash reappearance must restore the rejection gate.
        save(&dir, FINALIZATION_PENDING, &evidence).unwrap();
        assert_eq!(finalization_complete(&dir), None);
    }

    #[test]
    fn finalization_cleanup_sync_stays_bound_to_original_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let dir = base.join("build");
        let moved = base.join("moved");
        create_private(&dir).unwrap();
        let stage = fs::symlink_metadata(&dir).unwrap();
        let evidence = json!({"status":"built"});
        assert_eq!(
            finalize_build_with_io(&dir, &stage, &evidence, save, |parent| {
                fs::rename(&dir, &moved).unwrap();
                create_private(&dir).unwrap();
                save(&dir, FINALIZATION_PENDING, &json!({"replacement":true})).unwrap();
                let pinned = parent.directory_metadata().unwrap();
                assert_eq!((pinned.dev(), pinned.ino()), (stage.dev(), stage.ino()));
                parent.sync_directory()
            }),
            None
        );
        assert_eq!(finalization_complete(&dir), None);
        assert_eq!(finalization_complete(&moved), Some(()));
    }

    #[test]
    fn finalization_rejects_parent_replacement_before_cleanup() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let dir = base.join("build");
        let moved = base.join("moved");
        create_private(&dir).unwrap();
        let stage = fs::symlink_metadata(&dir).unwrap();
        assert_eq!(
            finalize_build_with_io(
                &dir,
                &stage,
                &json!({"status":"built"}),
                |dir, name, record| {
                    save(dir, name, record)?;
                    if name == "built.json" {
                        fs::rename(dir, &moved).unwrap();
                        create_private(dir).unwrap();
                        save(dir, FINALIZATION_PENDING, &json!({"replacement":true})).unwrap();
                    }
                    Some(())
                },
                |_| panic!("a replaced build directory must not reach cleanup")
            ),
            None
        );
        assert_eq!(finalization_complete(&dir), None);
        assert_eq!(finalization_complete(&moved), None);
    }

    #[test]
    fn finalization_rejects_pending_presence_or_unavailable_lookup() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap().join("build");
        create_private(&dir).unwrap();
        assert_eq!(finalization_complete(&dir), Some(()));
        let pending = dir.join(FINALIZATION_PENDING);
        symlink("missing", &pending).unwrap();
        assert_eq!(finalization_complete(&dir), None);
        fs::remove_file(&pending).unwrap();
        fs::write(&pending, b"partial").unwrap();
        assert_eq!(finalization_complete(&dir), None);
        // Resolving through a regular file produces an error other than ENOENT.
        assert_eq!(finalization_complete(&pending), None);
        assert_eq!(finalization_complete(&dir.join("missing")), None);
    }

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
