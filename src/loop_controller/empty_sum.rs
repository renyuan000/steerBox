//! Read-only build proposal for the two published empty-sum calibration variants.
use super::source_patch::verified_source_publication;
use crate::workspace_read::verify_published_files;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, path::Path};

const TARGET: &str = "src/totals.rs";
const ORIGINAL: &str = "sha256:b4e2df7be1472b3ae67c4c13c781df7d861cd77de9e363a22715222f84f40ed5";
const COMMENT: &str = "sha256:23d9eca3ea10366e65e07ccca7ffa419619c4cebe859797e45813f93a13b3b65";
const FIXED: &str = "sha256:1c1e7306578c35e6517eb861f3478a13319b40368ab93e73f75dcc28731c8980";
const INTERFACE: &str = "sha256:7e7d116607bd088c29699dd06ee6b3e43f2247966844a392a205baed82464746";
const CHECKS: &str = "sha256:4b7edd3e9687758415a5f1aa210252a628633c9448a097e1b0d92b8ce58bb43b";

fn digest(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}

/// The intent is a review reference only. Execution must recheck inputs,
/// the actual toolchain and isolation, and obtain independent approvals.
pub fn preflight(config: &Path, key: &str, workspace: &Path) -> Option<Value> {
    let inputs = BTreeMap::from([
        ("src/lib.rs".to_owned(), INTERFACE.to_owned()),
        ("checks.rs".to_owned(), CHECKS.to_owned()),
    ]);
    let parent = verified_source_publication(config, key, workspace, None, |publication| {
        publication.path == TARGET
            && publication.before_sha256 == ORIGINAL
            && matches!(publication.after_sha256.as_str(), COMMENT | FIXED)
            && publication.source_set_sha256.is_none()
            && verify_published_files(
                workspace,
                TARGET,
                &publication.after_sha256,
                Some(&inputs),
                &publication.workspace_root_hash,
            )
    })?;

    // Bind the exact offline recipe (including build limits and expected tools)
    // and its independent drivers. No script or workspace program is invoked.
    let recipe = json!({
        "calibration": digest(include_bytes!("../../scripts/verify_empty_sum.sh")),
        "probe": digest(include_bytes!("../../scripts/empty_sum_probe.rs")),
        "oracle": digest(include_bytes!("../../scripts/check_empty_sum_oracle.sh")),
        "results": digest(include_bytes!("../../scripts/check_empty_sum_results.sh")),
        "publication": digest(include_bytes!("../../scripts/check_empty_sum_publication.sh")),
    });
    let intent = json!({
        "schema": "empty-sum-v1:build:1",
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
    Some(json!({
        "status": "ready_for_approval",
        "build_authorized": false, "tests_authorized": false,
        "build_run": false, "tests_run": false, "isolation": "not_checked",
        "verification_event_id": parent.verification_event_id,
        "verification_sequence": parent.verification_sequence,
        "build_intent_sha256": digest(&serde_json::to_vec(&intent).ok()?),
        "build_intent": intent,
    }))
}
