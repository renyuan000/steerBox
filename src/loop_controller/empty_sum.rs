//! Build intent and operator approval for the fixed empty-sum recipe.
use super::source_patch::{
    valid_key, verified_source_publication, PinnedApprovalLedger, VerifiedSourcePublication,
};
use crate::approval_contract::{
    record_fixed_build, ApprovalDecision, ApprovalRequest, FIXED_BUILD_TOOL, FIXED_BUILD_TTL,
};
use crate::workspace_read::read_verified_published_files;
#[cfg(target_os = "linux")]
mod compiler;
#[cfg(target_os = "linux")]
mod runner;
#[cfg(target_os = "linux")]
mod test_executor;
#[cfg(target_os = "linux")]
mod testing;
use chrono::Utc;
#[cfg(target_os = "linux")]
pub use runner::build;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, path::Path};
#[cfg(target_os = "linux")]
pub use testing::{test_stage, TestAction};

const TARGET: &str = "src/totals.rs";
const ORIGINAL: &str = "sha256:b4e2df7be1472b3ae67c4c13c781df7d861cd77de9e363a22715222f84f40ed5";
const COMMENT: &str = "sha256:23d9eca3ea10366e65e07ccca7ffa419619c4cebe859797e45813f93a13b3b65";
const FIXED: &str = "sha256:1c1e7306578c35e6517eb861f3478a13319b40368ab93e73f75dcc28731c8980";
const INTERFACE: &str = "sha256:7e7d116607bd088c29699dd06ee6b3e43f2247966844a392a205baed82464746";
const CHECKS: &str = "sha256:4b7edd3e9687758415a5f1aa210252a628633c9448a097e1b0d92b8ce58bb43b";

struct BuildIntent {
    metadata: Value,
    sha256: String,
    project_id: String,
}

fn digest(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}

fn with_intent<T>(
    config: &Path,
    key: &str,
    workspace: &Path,
    finish: impl FnOnce(BuildIntent, PinnedApprovalLedger<'_>, BTreeMap<String, String>) -> Option<T>,
) -> Option<T> {
    let inputs = BTreeMap::from([
        ("src/lib.rs".to_owned(), INTERFACE.to_owned()),
        ("checks.rs".to_owned(), CHECKS.to_owned()),
    ]);
    verified_source_publication(
        config,
        key,
        workspace,
        None,
        |publication| {
            (publication.path == TARGET
                && publication.before_sha256 == ORIGINAL
                && matches!(publication.after_sha256.as_str(), COMMENT | FIXED)
                && publication.source_set_sha256.is_none())
            .then_some(())?;
            read_verified_published_files(
                workspace,
                TARGET,
                &publication.after_sha256,
                Some(&inputs),
                &publication.workspace_root_hash,
            )
        },
        |parent, ledger, sources| finish(build_intent(parent, &inputs)?, ledger, sources),
    )
}

fn build_intent(
    parent: VerifiedSourcePublication,
    inputs: &BTreeMap<String, String>,
) -> Option<BuildIntent> {
    // Bind the exact offline recipe (including build limits and expected tools)
    // and its independent drivers. No script or workspace program is invoked.
    let recipe = json!({
        "calibration": digest(include_bytes!("../../scripts/verify_empty_sum.sh")),
        "probe": digest(include_bytes!("../../scripts/empty_sum_probe.rs")),
        "oracle": digest(include_bytes!("../../scripts/check_empty_sum_oracle.sh")),
        "results": digest(include_bytes!("../../scripts/check_empty_sum_results.sh")),
        "publication": digest(include_bytes!("../../scripts/check_empty_sum_publication.sh")),
        "compiler": digest(include_bytes!("empty_sum/compiler.rs")),
        "runner": digest(include_bytes!("empty_sum/runner.rs")),
    });
    let metadata = json!({
        "schema": "empty-sum-v1:build:2",
        "project_id": parent.project_id,
        "loop_run_id": parent.loop_run_id,
        "task_run_id": parent.task_run_id,
        "attempt_id": parent.attempt_id,
        "verification_event_id": parent.verification_event_id,
        "verification_sequence": parent.verification_sequence,
        "workspace_root_hash": parent.workspace_root_hash,
        "path": TARGET, "before_sha256": ORIGINAL, "after_sha256": parent.after_sha256,
        "fixed_inputs": inputs, "recipe": recipe,
    });
    Some(BuildIntent {
        sha256: digest(&serde_json::to_vec(&metadata).ok()?),
        metadata,
        project_id: parent.project_id,
    })
}

/// The intent is a review reference. Execution must recheck the actual
/// toolchain, isolation, inputs, and approval.
pub fn preflight(config: &Path, key: &str, workspace: &Path) -> Option<Value> {
    let intent = with_intent(config, key, workspace, |intent, _, _| Some(intent))?;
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
    let session = format!("verify-{verification_key}");
    ApprovalRequest::at(
        format!("{session}:build:approval"),
        &intent.project_id,
        &session,
        &session,
        FIXED_BUILD_TOOL,
        format!("empty-sum-build-v1:{expected}"),
        "metadata_only",
        "Compile the fixed empty-sum verification inputs in isolation",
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
    if !valid_key(verification_key) || verification_key == publication_key {
        return None;
    }
    with_intent(config, publication_key, workspace, |intent, ledger, _| {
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
    })
}
