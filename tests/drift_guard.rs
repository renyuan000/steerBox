use steerbox::domain::GoalContract;
use steerbox::drift_guard::{
    check_goal_alignment, DiffRiskSummary, DriftDecision, DriftGuard, FileChange,
};

fn goal() -> GoalContract {
    GoalContract::new(
        "goal-drift",
        "project-drift",
        "update docs",
        vec!["docs".into()],
        Vec::new(),
        vec!["docs check".into()],
    )
}

#[test]
fn drift_guard_blocks_out_of_scope_and_escalates_stable_files() {
    let goal = goal();
    let guard = DriftGuard::default();
    let outside = guard.evaluate(
        &goal,
        &DiffRiskSummary {
            changed_files: vec!["src/main.rs".into()],
            changed_lines: 1,
            deleted_lines: 0,
            stable_artifacts: Vec::new(),
        },
    );
    assert_eq!(outside.decision, DriftDecision::Block);

    let stable = guard.evaluate(
        &goal,
        &DiffRiskSummary {
            changed_files: vec!["docs/PHASE_1_DESIGN.md".into()],
            changed_lines: 1,
            deleted_lines: 0,
            stable_artifacts: vec!["docs/PHASE_1_DESIGN.md".into()],
        },
    );
    assert_eq!(stable.decision, DriftDecision::RequireHumanApproval);
}

#[test]
fn goal_alignment_requires_stage_goal_and_in_scope_changes() {
    let goal = goal();
    let report = check_goal_alignment(&goal, Some("update docs only"), &["docs/README.md".into()]);
    assert!(report.aligned);
    let report = check_goal_alignment(&goal, None, &["src/main.rs".into()]);
    assert!(!report.aligned);
    assert!(report.missing_stage_goal);
    assert_eq!(report.out_of_scope_files, vec!["src/main.rs"]);
}

fn summary() -> DiffRiskSummary {
    DiffRiskSummary {
        changed_files: Vec::new(),
        changed_lines: 0,
        deleted_lines: 0,
        stable_artifacts: Vec::new(),
    }
}

fn rename(from: &str, to: &str) -> FileChange {
    FileChange::Rename {
        from: from.into(),
        to: to.into(),
    }
}

#[test]
fn zero_line_renames_count_once_and_escalate_above_the_file_limit() {
    let guard = DriftGuard::default();
    let mut changes = Vec::new();
    let mut diff = summary();
    for i in 0..guard.max_changed_files {
        let from = format!("docs/old-{i}");
        let to = format!("docs/new-{i}");
        changes.push(rename(&from, &to));
        diff.changed_files.extend([from, to]);
    }
    let assess = |diff: &DiffRiskSummary, changes: &[FileChange]| {
        guard.evaluate_with_changes(&goal(), diff, changes)
    };
    assert_eq!(assess(&diff, &changes).decision, DriftDecision::Allow);
    diff.changed_files.push("docs/other.md".into());
    assert_eq!(
        assess(&diff, &changes).decision,
        DriftDecision::RequireCheckpoint
    );
    changes.push(rename("docs/old", "docs/new"));
    let report = assess(&summary(), &changes);
    assert_eq!(report.decision, DriftDecision::RequireHumanApproval);
    assert!(report.reason.contains("rename"));
}

#[test]
fn repeated_rename_pairs_count_once_but_both_endpoints_and_direction_matter() {
    let guard = DriftGuard {
        max_changed_files: 1,
        ..DriftGuard::default()
    };
    let mut diff = summary();
    diff.changed_files = vec!["docs/./a".into(), "./docs/b".into(), "docs/b".into()];
    let mut changes = vec![
        rename("docs/a", "docs/b"),
        rename("docs/a", "docs/b"),
        rename("./docs//a", "docs/./b"),
    ];
    let assess = |changes: &[FileChange]| guard.evaluate_with_changes(&goal(), &diff, changes);
    assert_eq!(assess(&changes).decision, DriftDecision::Allow);
    for distinct in [
        rename("docs/a", "docs/c"),
        rename("docs/c", "docs/b"),
        rename("docs/b", "docs/a"),
    ] {
        changes.push(distinct);
        assert_eq!(
            assess(&changes).decision,
            DriftDecision::RequireHumanApproval
        );
        changes.pop();
    }
}

#[test]
fn deletion_aliases_do_not_inflate_the_unauthorized_deletion_count() {
    let guard = DriftGuard {
        max_changed_files: 1,
        ..DriftGuard::default()
    };
    let mut changes = vec![rename("docs/a", "docs/b")];
    for path in ["docs/a", "docs/a", "./docs//./a"] {
        changes.push(FileChange::Delete { path: path.into() });
    }
    let report = guard.evaluate_with_changes(&goal(), &summary(), &changes);
    assert_eq!(report.decision, DriftDecision::Block);
    assert_eq!(report.reason, "file deletion is not authorized");
    changes.push(FileChange::Delete {
        path: "docs/b".into(),
    });
    let report = guard.evaluate_with_changes(&goal(), &summary(), &changes);
    assert_eq!(report.reason, "large-scale file deletion is not authorized");
}

#[test]
fn ordinary_summary_counts_aliases_once_and_keeps_first_reported_spelling() {
    let guard = DriftGuard {
        max_changed_files: 1,
        ..DriftGuard::default()
    };
    let mut diff = summary();
    diff.changed_files = vec!["./docs/a".into(), "docs//a".into(), "docs/./a".into()];
    assert_eq!(
        guard.evaluate(&goal(), &diff).decision,
        DriftDecision::Allow
    );
    diff.changed_files.push("docs/b".into());
    assert_eq!(
        guard.evaluate(&goal(), &diff).decision,
        DriftDecision::RequireCheckpoint
    );
    diff.stable_artifacts.push("docs/a".into());
    let report = guard.evaluate(&goal(), &diff);
    assert_eq!(report.stable_artifacts_touched, ["./docs/a"]);
}

#[test]
fn duplicate_reports_never_hide_invalid_paths() {
    let guard = DriftGuard::default();
    for invalid in ["docs/../docs/a", "/docs/a", "docs\\a", "docs/a\0", ""] {
        let mut diff = summary();
        let valid = rename("docs/a", "docs/b");
        diff.changed_files = vec!["docs/a".into(), invalid.into(), invalid.into()];
        let report = guard.evaluate_with_changes(&goal(), &diff, std::slice::from_ref(&valid));
        assert_eq!(report.decision, DriftDecision::Block, "{invalid:?}");
        assert_eq!(report.out_of_scope_files, [invalid]);

        diff.changed_files = vec!["docs/a".into(), "docs/b".into()];
        for change in [
            rename(invalid, "docs/b"),
            rename("docs/a", invalid),
            FileChange::Delete {
                path: invalid.into(),
            },
        ] {
            let changes = [valid.clone(), change.clone(), change];
            let report = guard.evaluate_with_changes(&goal(), &diff, &changes);
            assert_eq!(report.decision, DriftDecision::Block, "{invalid:?}");
            assert_eq!(report.out_of_scope_files, [invalid]);
        }
    }
}

#[test]
fn both_rename_endpoints_obey_scope_and_stable_artifact_rules() {
    let guard = DriftGuard::default();
    let mut goal = goal();
    goal.out_of_scope.push("docs/private".into());
    let mut diff = summary();
    diff.stable_artifacts.push("docs/core".into());
    for outside in ["src/x", "docs/private/x", "docs/../x", "/docs/x", ""] {
        for change in [rename(outside, "docs/core"), rename("docs/core", outside)] {
            let report = guard.evaluate_with_changes(&goal, &diff, &[change]);
            assert_eq!(report.decision, DriftDecision::Block);
            assert_eq!(report.out_of_scope_files, [outside]);
            assert_eq!(report.stable_artifacts_touched, ["docs/core"]);
        }
    }
    for change in [
        rename("./docs/core", "docs/x"),
        rename("docs/x", "./docs/core"),
    ] {
        let report = guard.evaluate_with_changes(&goal, &diff, &[change]);
        assert_eq!(report.decision, DriftDecision::RequireHumanApproval);
        assert_eq!(report.stable_artifacts_touched, ["./docs/core"]);
    }
}

#[test]
fn whole_file_deletions_block_even_without_deleted_lines() {
    let guard = DriftGuard {
        max_changed_files: 1,
        ..DriftGuard::default()
    };
    let mut diff = summary();
    diff.stable_artifacts.push("docs/core".into());
    let mut changes = vec![FileChange::Delete {
        path: "docs/core".into(),
    }];
    let report = guard.evaluate_with_changes(&goal(), &diff, &changes);
    assert_eq!(report.decision, DriftDecision::Block);
    assert_eq!(report.stable_artifacts_touched, ["docs/core"]);
    assert_eq!(report.reason, "file deletion is not authorized");

    changes.push(FileChange::Delete {
        path: "docs/empty".into(),
    });
    let report = guard.evaluate_with_changes(&goal(), &diff, &changes);
    assert_eq!(report.decision, DriftDecision::Block);
    assert_eq!(report.reason, "large-scale file deletion is not authorized");

    changes.push(rename("docs/a", "docs/b"));
    changes.push(FileChange::Delete {
        path: "src/x".into(),
    });
    let report = guard.evaluate_with_changes(&goal(), &diff, &changes);
    assert_eq!(report.decision, DriftDecision::Block);
    assert_eq!(report.out_of_scope_files, ["src/x"]);
    assert_eq!(report.reason, "changed files exceed goal scope");
}

#[test]
fn deletion_blocks_even_when_renames_already_require_approval() {
    let guard = DriftGuard {
        max_changed_files: 1,
        ..DriftGuard::default()
    };
    let mut changes = vec![rename("docs/a", "docs/b"), rename("docs/c", "docs/d")];
    let assess = |changes: &[FileChange]| guard.evaluate_with_changes(&goal(), &summary(), changes);
    assert_eq!(
        assess(&changes).decision,
        DriftDecision::RequireHumanApproval
    );
    changes.push(FileChange::Delete {
        path: "docs/empty".into(),
    });
    let report = assess(&changes);
    assert_eq!(report.decision, DriftDecision::Block);
    assert_eq!(report.reason, "file deletion is not authorized");
}

#[test]
fn ordinary_edits_keep_line_and_checkpoint_boundaries() {
    let guard = DriftGuard::default();
    let mut diff = summary();
    diff.changed_files.push("docs/note.md".into());
    diff.changed_lines = 1;
    assert_eq!(
        guard.evaluate(&goal(), &diff).decision,
        DriftDecision::Allow
    );
    diff.changed_lines = guard.max_changed_lines;
    diff.deleted_lines = 100;
    assert_eq!(
        guard.evaluate(&goal(), &diff).decision,
        DriftDecision::Allow
    );
    diff.deleted_lines += 1;
    assert_eq!(guard.evaluate(&goal(), &diff).decision, DriftDecision::Warn);
    diff.changed_lines += 1;
    assert_eq!(
        guard.evaluate(&goal(), &diff).decision,
        DriftDecision::RequireCheckpoint
    );
}
