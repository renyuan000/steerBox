//! Content correspondence only. The host selects the workspace and file.
use super::{io, reconcile, validation, RecoveryInputError, AUDIT_CAP};
use crate::audit_store::CheckpointWithIntent;
use crate::loop_controller::workspace_file_hash;
use crate::workspace_snapshot::validate_content_hash;
use serde::Serialize;
use std::path::{Component, Path};

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentMatch {
    MatchesBefore,
    MatchesExpectedUnverified,
    NoContentChange,
    Conflict,
    ManualIntervention,
    Uncertain,
}

/// Compare one explicit target to exactly one pre-write intent. Even matching
/// bytes cannot establish who wrote them or whether verification succeeded.
pub fn compare(
    checkpoints: &Path,
    loop_id: &str,
    step_id: &str,
    workspace: &Path,
    relative: &str,
) -> Result<ContentMatch, RecoveryInputError> {
    compare_inner(checkpoints, loop_id, step_id, workspace, relative, None)
}

pub fn compare_with_snapshot(
    checkpoints: &Path,
    loop_id: &str,
    step_id: &str,
    workspace: &Path,
    relative: &str,
    root: &Path,
    project: &str,
) -> Result<ContentMatch, RecoveryInputError> {
    if !root.is_absolute() || project.trim().is_empty() {
        return Err(RecoveryInputError::InvalidRecord);
    }
    compare_inner(
        checkpoints,
        loop_id,
        step_id,
        workspace,
        relative,
        Some((root, project)),
    )
}

fn compare_inner(
    checkpoints: &Path,
    loop_id: &str,
    step_id: &str,
    workspace: &Path,
    relative: &str,
    snapshot: Option<(&Path, &str)>,
) -> Result<ContentMatch, RecoveryInputError> {
    let invalid = RecoveryInputError::InvalidRecord;
    let target = Path::new(relative);
    if loop_id.trim().is_empty()
        || step_id.trim().is_empty()
        || !workspace.is_absolute()
        || !target
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
        || !(relative.ends_with(".md")
            || relative.ends_with(".markdown")
            || target
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("md")))
    {
        return Err(invalid);
    }
    let bytes =
        io::read_source(checkpoints, AUDIT_CAP)?.ok_or(RecoveryInputError::UnsafeOrUnavailable)?;
    let id = format!("{step_id}:checkpoint:before-write");
    let mut selected = None;
    for line in reconcile::lines(&bytes)? {
        let record: CheckpointWithIntent = validation::decode(line)?;
        if record.checkpoint.loop_run_id == loop_id && record.checkpoint.checkpoint_id == id {
            if selected.is_some() {
                return Err(invalid);
            }
            selected = Some(record);
        }
    }
    let record = selected.ok_or(RecoveryInputError::InvalidRecord)?;
    let cp = record.checkpoint;
    if cp.step_id.as_deref() != Some(step_id)
        || cp.goal_id.trim().is_empty()
        || cp.files != [relative]
        || cp.recoverability != "local_workspace_restore_or_escalate"
        || cp.side_effect_refs.first() != Some(&format!("{step_id}:side-effect"))
    {
        return Err(invalid);
    }
    if snapshot.is_none() && record.expected_after_hash.is_none() {
        return Ok(ContentMatch::ManualIntervention);
    }
    let before = cp
        .diff_boundary
        .strip_prefix("before=")
        .and_then(|value| value.strip_suffix(";after=pending"))
        .ok_or(RecoveryInputError::InvalidRecord)?;
    validate_content_hash(before).map_err(|_| RecoveryInputError::InvalidRecord)?;
    if let Some((root, project)) = snapshot {
        let [_, reference] = cp.side_effect_refs.as_slice() else {
            return Err(invalid);
        };
        let id = reference
            .strip_prefix("snapshot:")
            .ok_or(RecoveryInputError::InvalidRecord)?;
        crate::workspace_snapshot::WorkspaceSnapshotStore::open(root)
            .verify_checkpoint(workspace, project, &cp.goal_id, id, relative, before)
            .map_err(|_| RecoveryInputError::UnsafeOrUnavailable)?;
    }
    let Some(expected) = record.expected_after_hash else {
        return Ok(ContentMatch::ManualIntervention);
    };
    validate_content_hash(&expected).map_err(|_| RecoveryInputError::InvalidRecord)?;
    let Ok(actual) = workspace_file_hash(workspace, relative) else {
        return Ok(ContentMatch::Uncertain);
    };
    Ok(
        match (
            actual.eq_ignore_ascii_case(before),
            actual.eq_ignore_ascii_case(&expected),
        ) {
            (true, true) => ContentMatch::NoContentChange,
            (true, false) => ContentMatch::MatchesBefore,
            (false, true) => ContentMatch::MatchesExpectedUnverified,
            (false, false) => ContentMatch::Conflict,
        },
    )
}
