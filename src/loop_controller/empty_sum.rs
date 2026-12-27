//! Build intent and operator approval for the fixed empty-sum recipe.
use super::source_patch::{
    valid_key, verified_source_publication, PinnedApprovalLedger, VerifiedSourcePublication,
};
use crate::approval_contract::{
    record_fixed_build, ApprovalDecision, ApprovalRequest, FIXED_BUILD_TOOL, FIXED_BUILD_TTL,
};
use crate::domain::repair_claim::{ORIGINAL, TARGET};
use crate::workspace_read::read_verified_published_files;
#[cfg(target_os = "linux")]
mod compiler;
pub mod repair_pair;
#[cfg(target_os = "linux")]
mod runner;
#[cfg(target_os = "linux")]
mod test_executor;
#[cfg(target_os = "linux")]
mod testing;
use chrono::Utc;
#[cfg(target_os = "linux")]
pub use runner::{baseline_build, build, reproduce_build};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, path::Path};
#[cfg(target_os = "linux")]
pub use testing::{
    baseline_inspect, baseline_test_stage, begin_reproduction, build_recheck,
    close_repair_verification, disclosure_approval, inspect, inspect_pair, inspect_recheck,
    inspect_repair_proposal, plan_repair, preflight_recheck, preflight_recheck_test,
    preflight_repair, publication_approval, publish_repair, recheck_build_approval,
    recheck_test_approval, record_failure, reproduce_inspect, reproduce_test_stage,
    request_repair_proposal, reserve_repair, start_repair_dispatch, test_recheck, test_stage,
    RepairFeeOnce, RepairProposalRequest, RepairReview, TestAction,
};

const ORIGINAL_BYTES: &[u8] = include_bytes!("../../docs/fixtures/empty-sum-v1/src/totals.rs");
const COMMENT: &str = "sha256:23d9eca3ea10366e65e07ccca7ffa419619c4cebe859797e45813f93a13b3b65";
const FIXED: &str = "sha256:1c1e7306578c35e6517eb861f3478a13319b40368ab93e73f75dcc28731c8980";
const INTERFACE: &str = "sha256:7e7d116607bd088c29699dd06ee6b3e43f2247966844a392a205baed82464746";
const CHECKS: &str = "sha256:4b7edd3e9687758415a5f1aa210252a628633c9448a097e1b0d92b8ce58bb43b";

#[derive(Clone, Copy, PartialEq, Eq)]
enum ArtifactPolicy {
    Calibrated,
    LocalBuildReceipt,
}

impl ArtifactPolicy {
    fn for_publication(publication: &VerifiedSourcePublication) -> Option<Self> {
        if publication.path != TARGET || publication.before_sha256 != ORIGINAL {
            return None;
        }
        let calibrated = matches!(publication.after_sha256.as_str(), COMMENT | FIXED);
        match (&publication.proposal_source, &publication.source_set_sha256) {
            (None, None) if calibrated => Some(Self::Calibrated),
            (Some(_), Some(_)) if calibrated => Some(Self::Calibrated),
            (Some(_), Some(_)) => Some(Self::LocalBuildReceipt),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Published,
    Baseline,
    Reproduce,
}

#[derive(Clone)]
struct BuildIntent {
    metadata: Value,
    sha256: String,
    project_id: String,
    artifact_policy: ArtifactPolicy,
    mode: Mode,
}

impl BuildIntent {
    // A post-publication counterfactual, not a new publication or evidence
    // that the model observed a failure before proposing its change.
    fn for_mode(mut self, mode: Mode) -> Option<Self> {
        if self.mode != Mode::Published || mode == Mode::Reproduce {
            return None;
        }
        if mode == Mode::Baseline {
            if digest(ORIGINAL_BYTES) != ORIGINAL
                || self.metadata["before_sha256"] != ORIGINAL
                || self.metadata["after_sha256"].as_str()? == ORIGINAL
            {
                return None;
            }
            self.metadata["schema"] = json!("empty-sum-v1:baseline:1");
            self.metadata["published_intent_sha256"] = json!(self.sha256);
            self.metadata["source_sha256"] = json!(ORIGINAL);
            self.artifact_policy = ArtifactPolicy::LocalBuildReceipt;
            self.sha256 = digest(&serde_json::to_vec(&self.metadata).ok()?);
            self.mode = mode;
        }
        Some(self)
    }

    #[cfg(target_os = "linux")]
    fn source_sha256(&self) -> Option<&str> {
        match self.mode {
            Mode::Published => self.metadata["after_sha256"].as_str(),
            Mode::Baseline | Mode::Reproduce => Some(ORIGINAL),
        }
    }
}

fn digest(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}

pub(super) fn fixed_inputs() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("src/lib.rs".to_owned(), INTERFACE.to_owned()),
        ("checks.rs".to_owned(), CHECKS.to_owned()),
    ])
}

fn reproduction(
    path: &Path,
    key: &str,
    workspace: &Path,
) -> Option<(crate::runtime_config::RuntimeConfig, String, BuildIntent)> {
    use crate::workspace_read::{
        read_single_link_regular_bounded, MAX_WORKSPACE_VERIFICATION_BYTES,
    };
    if !valid_key(key) || digest(ORIGINAL_BYTES) != ORIGINAL {
        return None;
    }
    let bytes = read_single_link_regular_bounded(path, MAX_WORKSPACE_VERIFICATION_BYTES).ok()?;
    let config =
        crate::runtime_config::RuntimeConfig::from_json_str(std::str::from_utf8(&bytes).ok()?)
            .ok()?;
    let root = super::source_patch::identity(&config, workspace).ok()?;
    let metadata = json!({
        "schema": "empty-sum-v1:reproduce:1",
        "project_id": config.project_ref, "reproduction_key": key, "workspace_root_hash": root,
        "path": TARGET, "source_sha256": ORIGINAL, "fixed_inputs": fixed_inputs(), "recipe": recipe(),
    });
    let intent = BuildIntent {
        sha256: digest(&serde_json::to_vec(&metadata).ok()?),
        metadata,
        project_id: config.project_ref.clone(),
        artifact_policy: ArtifactPolicy::LocalBuildReceipt,
        mode: Mode::Reproduce,
    };
    Some((config, root, intent))
}

fn with_mode_intent<T>(
    config: &Path,
    key: &str,
    workspace: &Path,
    mode: Mode,
    new_request: Option<&str>,
    finish: impl FnOnce(BuildIntent, PinnedApprovalLedger<'_>, BTreeMap<String, String>) -> Option<T>,
) -> Option<T> {
    if mode == Mode::Reproduce {
        let (config, root, intent) = reproduction(config, key, workspace)?;
        if new_request.is_some_and(|expected| expected != intent.sha256) {
            return None;
        }
        return super::source_patch::with_original_inputs(
            &config,
            workspace,
            &root,
            TARGET,
            new_request.is_some(),
            || {
                read_verified_published_files(
                    workspace,
                    TARGET,
                    ORIGINAL,
                    Some(&fixed_inputs()),
                    &root,
                )
            },
            |ledger, inputs| finish(intent, ledger, inputs),
        );
    }
    with_intent(config, key, workspace, |intent, ledger, inputs| {
        finish(intent.for_mode(mode)?, ledger, inputs)
    })
}

fn with_intent<T>(
    config: &Path,
    key: &str,
    workspace: &Path,
    finish: impl FnOnce(BuildIntent, PinnedApprovalLedger<'_>, BTreeMap<String, String>) -> Option<T>,
) -> Option<T> {
    let inputs = fixed_inputs();
    // Proposals cover src/ only. The fixed checks.rs remains a local build input.
    let manifest = BTreeMap::from([
        ("src/lib.rs".to_owned(), INTERFACE.to_owned()),
        (TARGET.to_owned(), ORIGINAL.to_owned()),
    ]);
    let mut finish = Some(finish);
    for versions in [None, Some(&manifest)] {
        let result = verified_source_publication(
            config,
            key,
            workspace,
            versions,
            |publication| {
                (ArtifactPolicy::for_publication(publication).is_some()
                    && publication.proposal_source.is_some() == versions.is_some())
                .then_some(())?;
                read_verified_published_files(
                    workspace,
                    TARGET,
                    &publication.after_sha256,
                    Some(&inputs),
                    &publication.workspace_root_hash,
                )
            },
            |parent, ledger, sources| {
                let finish = finish.take()?;
                finish(build_intent(parent, &inputs)?, ledger, sources)
            },
        );
        // Trying the other publication format must never repeat an execution callback.
        if finish.is_none() {
            return result;
        }
    }
    None
}

fn recipe() -> Value {
    // Bind the exact offline recipe (including build limits and expected tools)
    // and its independent drivers. No script or workspace program is invoked.
    json!({
        "calibration": digest(include_bytes!("../../scripts/verify_empty_sum.sh")),
        "probe": digest(include_bytes!("../../scripts/empty_sum_probe.rs")),
        "oracle": digest(include_bytes!("../../scripts/check_empty_sum_oracle.sh")),
        "results": digest(include_bytes!("../../scripts/check_empty_sum_results.sh")),
        "publication": digest(include_bytes!("../../scripts/check_empty_sum_publication.sh")),
        "compiler": digest(include_bytes!("empty_sum/compiler.rs")),
        "runner": digest(include_bytes!("empty_sum/runner.rs")),
    })
}

fn build_intent(
    parent: VerifiedSourcePublication,
    inputs: &BTreeMap<String, String>,
) -> Option<BuildIntent> {
    let artifact_policy = ArtifactPolicy::for_publication(&parent)?;
    let mut metadata = json!({
        "schema": "empty-sum-v1:build:2",
        "project_id": parent.project_id,
        "loop_run_id": parent.loop_run_id,
        "task_run_id": parent.task_run_id,
        "attempt_id": parent.attempt_id,
        "verification_event_id": parent.verification_event_id,
        "verification_sequence": parent.verification_sequence,
        "workspace_root_hash": parent.workspace_root_hash,
        "path": TARGET, "before_sha256": ORIGINAL, "after_sha256": parent.after_sha256,
        "fixed_inputs": inputs, "recipe": recipe(),
    });
    if let Some(source) = parent.proposal_source {
        metadata["schema"] = json!("empty-sum-v1:build:3");
        metadata["source_binding"] = json!("verified_model_proposal");
        metadata["source_set_sha256"] = json!(parent.source_set_sha256?);
        metadata["proposal_source"] = json!(source);
    }
    if artifact_policy == ArtifactPolicy::LocalBuildReceipt {
        metadata["schema"] = json!("empty-sum-v1:build:4");
        metadata["artifact_policy"] = json!("local_build_receipt");
    }
    Some(BuildIntent {
        sha256: digest(&serde_json::to_vec(&metadata).ok()?),
        metadata,
        project_id: parent.project_id,
        artifact_policy,
        mode: Mode::Published,
    })
}

/// The intent is a review reference. Execution must recheck the actual
/// toolchain, isolation, inputs, and approval.
pub fn preflight(config: &Path, key: &str, workspace: &Path) -> Option<Value> {
    preflight_for(config, key, workspace, Mode::Published)
}

pub fn baseline_preflight(config: &Path, key: &str, workspace: &Path) -> Option<Value> {
    preflight_for(config, key, workspace, Mode::Baseline)
}

/// Inspect the actual original workspace, without requiring or inventing a publication.
pub fn reproduce_preflight(config: &Path, key: &str, workspace: &Path) -> Option<Value> {
    let (config, root, intent) = reproduction(config, key, workspace)?;
    let (_lock, metadata, _) = super::source_patch::original_history(&config, &root, TARGET)?;
    read_verified_published_files(workspace, TARGET, ORIGINAL, Some(&fixed_inputs()), &root)?;
    let current = crate::audit_store::AuditParent::open(&config.events_path(), false)
        .ok()??
        .open_read()
        .ok()??;
    if crate::recovery_inspector::metadata_changed(&metadata, &current.metadata().ok()?) {
        return None;
    }
    Some(json!({
        "status": "ready_for_approval", "build_authorized": false, "tests_authorized": false,
        "build_run": false, "tests_run": false, "isolation": "not_checked",
        "build_intent_sha256": intent.sha256, "build_intent": intent.metadata,
    }))
}

fn preflight_for(config: &Path, key: &str, workspace: &Path, mode: Mode) -> Option<Value> {
    let intent = with_intent(config, key, workspace, |intent, _, _| intent.for_mode(mode))?;
    Some(json!({
        "status": "ready_for_approval",
        "build_authorized": false, "tests_authorized": false,
        "build_run": false, "tests_run": false, "isolation": "not_checked",
        "verification_event_id": intent.metadata["verification_event_id"],
        "verification_sequence": intent.metadata["verification_sequence"],
        "build_intent_sha256": intent.sha256,
        "build_intent": intent.metadata,
    }))
}

fn build_request(
    intent: &BuildIntent,
    verification_key: &str,
    expected: &str,
) -> Option<ApprovalRequest> {
    if intent.sha256 != expected || !valid_key(verification_key) {
        return None;
    }
    let now = Utc::now();
    // Shared IDs make reusing a key with the other capability a conflict.
    let session = format!("verify-{verification_key}");
    let (capability, summary) = match intent.mode {
        Mode::Published if intent.metadata["schema"] == "empty-sum-v1:repair-build:1" => (
            "empty-sum-recheck-build-v1",
            "Compile the published empty-sum repair in isolation",
        ),
        Mode::Published => (
            "empty-sum-build-v1",
            "Compile the fixed empty-sum verification inputs in isolation",
        ),
        Mode::Baseline => (
            "empty-sum-baseline-build-v1",
            "Compile the original empty-sum baseline in isolation",
        ),
        Mode::Reproduce => (
            "empty-sum-reproduce-build-v1",
            "Compile the unmodified empty-sum workspace in isolation",
        ),
    };
    ApprovalRequest::at(
        format!("{session}:build:approval"),
        &intent.project_id,
        &session,
        &session,
        FIXED_BUILD_TOOL,
        format!("{capability}:{expected}"),
        "metadata_only",
        summary,
        now,
        now + FIXED_BUILD_TTL,
    )
    .ok()
}

/// Register or decide one build request. Neither operation consumes it.
pub fn build_approval(
    config: &Path,
    publication_key: &str,
    workspace: &Path,
    verification_key: &str,
    expected: &str,
    decision: Option<ApprovalDecision>,
) -> Option<Value> {
    build_approval_for(
        config,
        publication_key,
        workspace,
        verification_key,
        expected,
        decision,
        Mode::Published,
    )
}

pub fn baseline_build_approval(
    config: &Path,
    publication_key: &str,
    workspace: &Path,
    verification_key: &str,
    expected: &str,
    decision: Option<ApprovalDecision>,
) -> Option<Value> {
    build_approval_for(
        config,
        publication_key,
        workspace,
        verification_key,
        expected,
        decision,
        Mode::Baseline,
    )
}

pub fn reproduce_build_approval(
    config: &Path,
    task: &str,
    workspace: &Path,
    key: &str,
    expected: &str,
    decision: Option<ApprovalDecision>,
) -> Option<Value> {
    build_approval_for(
        config,
        task,
        workspace,
        key,
        expected,
        decision,
        Mode::Reproduce,
    )
}

fn build_approval_for(
    config: &Path,
    publication_key: &str,
    workspace: &Path,
    verification_key: &str,
    expected: &str,
    decision: Option<ApprovalDecision>,
    mode: Mode,
) -> Option<Value> {
    if !valid_key(verification_key) || verification_key == publication_key {
        return None;
    }
    with_mode_intent(
        config,
        publication_key,
        workspace,
        mode,
        decision.is_none().then_some(expected),
        |intent, ledger, _| {
            let request = build_request(&intent, verification_key, expected)?;
            let record = record_fixed_build(
                ledger.parent,
                ledger.metadata,
                ledger.raw_lines,
                ledger.records,
                request,
                decision,
            )
            .ok()?;
            Some(json!({
                "status": record.status, "scope": record.scope,
                "approval_request_id": record.request.request_id,
                "expires_at": record.request.expires_at,
                "build_intent_sha256": expected,
                "build_run": false, "tests_authorized": false, "tests_run": false,
            }))
        },
    )
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::runtime_config::RuntimeConfig;
    use std::{cell::Cell, fs, os::unix::fs::PermissionsExt};

    #[test]
    fn callback_returning_none_is_invoked_once_after_verified_publication() {
        fs::create_dir_all("/temp/steerbox").unwrap();
        let project = tempfile::Builder::new()
            .prefix("empty-sum-callback-")
            .tempdir_in("/temp/steerbox")
            .unwrap();
        let name = project.path().file_name().unwrap().to_str().unwrap();
        let config = RuntimeConfig::default_for_project(name).unwrap();
        config.write_json(config.config_path()).unwrap();
        let workspace = tempfile::tempdir().unwrap();
        fs::create_dir(workspace.path().join("src")).unwrap();
        for (path, bytes) in [
            (
                TARGET,
                include_bytes!("../../docs/fixtures/empty-sum-v1/src/totals.rs").as_slice(),
            ),
            (
                "src/lib.rs",
                include_bytes!("../../docs/fixtures/empty-sum-v1/src/lib.rs").as_slice(),
            ),
            (
                "checks.rs",
                include_bytes!("../../docs/fixtures/empty-sum-v1/checks.rs").as_slice(),
            ),
        ] {
            let path = workspace.path().join(path);
            fs::write(&path, bytes).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        super::super::source_patch::apply_once(
            &config.config_path(),
            "callback",
            workspace.path(),
            TARGET,
            ORIGINAL,
            COMMENT,
            br#"{"expected":"pub fn sum","replacement":"// comment only\npub fn sum"}"#.as_slice(),
        )
        .unwrap();
        let calls = Cell::new(0);
        let result: Option<()> = with_intent(
            &config.config_path(),
            "callback",
            workspace.path(),
            |intent, _, _| {
                calls.set(calls.get() + 1);
                assert_eq!(intent.metadata["schema"], "empty-sum-v1:build:2");
                None
            },
        );
        assert_eq!(result, None);
        assert_eq!(calls.get(), 1);
    }
}
