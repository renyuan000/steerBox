use crate::domain::GoalContract;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::Path;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DriftDecision {
    Allow,
    Warn,
    RequireCheckpoint,
    RequireHumanApproval,
    Block,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiffRiskSummary {
    pub changed_files: Vec<String>,
    pub changed_lines: u32,
    pub deleted_lines: u32,
    pub stable_artifacts: Vec<String>,
}

/// Structural changes in a diff, not instructions to modify the workspace.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FileChange {
    Rename { from: String, to: String },
    Delete { path: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DriftReport {
    pub decision: DriftDecision,
    pub out_of_scope_files: Vec<String>,
    pub stable_artifacts_touched: Vec<String>,
    pub reason: String,
}

#[derive(Debug, Clone, Copy)]
pub struct DriftGuard {
    pub max_changed_files: usize,
    pub max_changed_lines: u32,
}

impl Default for DriftGuard {
    fn default() -> Self {
        Self {
            max_changed_files: 5,
            max_changed_lines: 300,
        }
    }
}

impl DriftGuard {
    /// Ordinary edits only. A summary cannot identify renames or whole-file
    /// deletions; use `evaluate_with_changes` for a diff containing either.
    pub fn evaluate(&self, goal: &GoalContract, diff: &DiffRiskSummary) -> DriftReport {
        self.evaluate_with_changes(goal, diff, &[])
    }

    /// Callers must supply every rename (both endpoints) and whole-file deletion,
    /// even if the same paths appear in changed_files. Repeated reports count
    /// once. This API carries no deletion authorization, so any deletion blocks.
    pub fn evaluate_with_changes(
        &self,
        goal: &GoalContract,
        diff: &DiffRiskSummary,
        changes: &[FileChange],
    ) -> DriftReport {
        let mut renames = BTreeSet::new();
        let mut deletions = BTreeSet::new();
        let mut seen = BTreeSet::new();
        let mut out_of_scope_files = Vec::new();
        let mut stable_artifacts_touched = Vec::new();
        let mut check = |path: &str| {
            // Validate the raw spelling first: a valid alias must not mask a rejected path.
            let in_scope = !path.contains('\0') && goal.is_within_scope(path);
            let key = artifact(path);
            if !seen.insert((key.to_path_buf(), in_scope)) {
                return false;
            }
            if !in_scope {
                out_of_scope_files.push(path.to_owned());
            }
            if diff.stable_artifacts.iter().any(|p| artifact(p) == key) {
                stable_artifacts_touched.push(path.to_owned());
            }
            true
        };
        for change in changes {
            match change {
                FileChange::Rename { from, to } => {
                    check(from);
                    check(to);
                    renames.insert((artifact(from), artifact(to)));
                }
                FileChange::Delete { path } => {
                    check(path);
                    deletions.insert(artifact(path));
                }
            }
        }
        // A rename counts once, not once per endpoint repeated in the summary.
        let mut files = renames.len() + deletions.len();
        for path in &diff.changed_files {
            if check(path) {
                files += 1;
            }
        }
        let (decision, reason) = if !out_of_scope_files.is_empty() {
            (DriftDecision::Block, "changed files exceed goal scope")
        } else if deletions.len() > self.max_changed_files {
            (
                DriftDecision::Block,
                "large-scale file deletion is not authorized",
            )
        } else if !deletions.is_empty() {
            (DriftDecision::Block, "file deletion is not authorized")
        } else if !stable_artifacts_touched.is_empty() {
            (
                DriftDecision::RequireHumanApproval,
                "stable artifact was modified",
            )
        } else if renames.len() > self.max_changed_files {
            (
                DriftDecision::RequireHumanApproval,
                "large-scale file rename requires review",
            )
        } else if files > self.max_changed_files || diff.changed_lines > self.max_changed_lines {
            (
                DriftDecision::RequireCheckpoint,
                "diff exceeds configured size threshold",
            )
        } else if diff.deleted_lines > 100 {
            (DriftDecision::Warn, "large deletion requires review")
        } else {
            (DriftDecision::Allow, "diff is within configured boundaries")
        };
        DriftReport {
            decision,
            out_of_scope_files,
            stable_artifacts_touched,
            reason: reason.into(),
        }
    }
}

fn artifact(path: &str) -> &Path {
    let path = Path::new(path);
    path.strip_prefix(".").unwrap_or(path)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct GoalAlignmentReport {
    pub aligned: bool,
    pub out_of_scope_files: Vec<String>,
    pub missing_stage_goal: bool,
    pub reason: String,
}

pub fn check_goal_alignment(
    goal: &GoalContract,
    stage_goal: Option<&str>,
    changed_files: &[String],
) -> GoalAlignmentReport {
    let out_of_scope_files = changed_files
        .iter()
        .filter(|path| !goal.is_within_scope(path))
        .cloned()
        .collect::<Vec<_>>();
    let missing_stage_goal = stage_goal.map(str::trim).is_none_or(str::is_empty);
    let aligned = out_of_scope_files.is_empty() && !missing_stage_goal;
    let reason = if !out_of_scope_files.is_empty() {
        "changed files exceed goal scope"
    } else if missing_stage_goal {
        "stage goal is missing"
    } else {
        "changed files and stage goal are within root goal boundary"
    };
    GoalAlignmentReport {
        aligned,
        out_of_scope_files,
        missing_stage_goal,
        reason: reason.into(),
    }
}
