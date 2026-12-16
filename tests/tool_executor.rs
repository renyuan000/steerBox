use serde_json::json;
use sha2::Digest;
use steerbox::domain::{HumanSteeringMode, RiskLevel};
use steerbox::model_contracts::{ActionPathScope, ModelActionEnvelope, VerificationContract};
use steerbox::tool_executor::{
    ReadOnlyToolExecutor, StructuredToolAction, ToolCallInput, ToolExecutionError,
    WorkspaceToolExecutionError, WorkspaceToolExecutor,
};
use steerbox::tool_registry::{SideEffectClass, ToolProfile, ToolRegistry};

fn action(tool_id: &str, parameters: serde_json::Value, path: &str) -> ModelActionEnvelope {
    ModelActionEnvelope {
        schema_version: steerbox::model_contracts::MODEL_ACTION_SCHEMA_VERSION,
        action_id: "action-test".into(),
        tool_id: tool_id.into(),
        parameters,
        path_scope: ActionPathScope {
            root: std::env::current_dir()
                .expect("current directory exists")
                .display()
                .to_string(),
            allowed_paths: vec![path.into()],
        },
        verification: VerificationContract {
            verifier_tool_id: "markdown_link_check".into(),
            parameters: json!({"path": path}),
        },
    }
}

#[test]
fn git_status_recipe_executes_fixed_read_only_command() {
    let workspace = std::env::current_dir().expect("current directory exists");
    let output = ReadOnlyToolExecutor
        .execute(
            &ToolRegistry::baseline().expect("baseline tools register"),
            &workspace,
            ToolCallInput {
                tool_id: "git_status".into(),
                arguments: json!({}),
            },
        )
        .expect("fixture tool executes");
    assert!(output.result["executed"].as_bool().unwrap());
    assert_eq!(output.result["tool_id"], "git_status");
    assert!(output.result["stdout"].as_str().unwrap().contains("##"));
}

#[test]
fn git_diff_recipe_executes_fixed_argv_without_shell_interpolation() {
    let workspace = std::env::current_dir().expect("current directory exists");
    let output = ReadOnlyToolExecutor
        .execute(
            &ToolRegistry::baseline().expect("baseline tools register"),
            &workspace,
            ToolCallInput {
                tool_id: "git_diff".into(),
                arguments: json!({"scope": "workspace"}),
            },
        )
        .expect("fixture tool executes");
    assert_eq!(output.result["tool_id"], "git_diff");
    assert!(output.result["executed"].as_bool().unwrap());
    assert_eq!(output.result["scope"], "workspace");
    assert!(output.result["command"].as_array().is_some());
}

#[test]
fn baseline_read_only_recipes_execute_without_shell_arguments() {
    let workspace = std::env::current_dir().expect("current directory exists");
    let registry = ToolRegistry::baseline().expect("baseline tools register");
    let executor = ReadOnlyToolExecutor;

    let search = executor
        .execute(
            &registry,
            &workspace,
            ToolCallInput {
                tool_id: "rg_fixed".into(),
                arguments: json!({"query": "workspace", "path": "README.md"}),
            },
        )
        .expect("fixed search executes");
    assert_eq!(search.result["tool_id"], "rg_fixed");
    assert!(search.result["executed"].as_bool().unwrap());
    assert_eq!(search.result["query"], "workspace");

    let links = executor
        .execute(
            &registry,
            &workspace,
            ToolCallInput {
                tool_id: "markdown_link_check".into(),
                arguments: json!({"path": "README.md"}),
            },
        )
        .expect("markdown link check executes");
    assert_eq!(links.result["tool_id"], "markdown_link_check");
    assert!(links.result["executed"].as_bool().unwrap());

    let file = executor
        .execute(
            &registry,
            &workspace,
            ToolCallInput {
                tool_id: "read_file".into(),
                arguments: json!({"path": "README.md"}),
            },
        )
        .expect("bounded file read executes");
    assert_eq!(file.result["tool_id"], "read_file");
    assert!(file.result["executed"].as_bool().unwrap());
    assert!(file.result["content"]
        .as_str()
        .unwrap()
        .contains("steerBox"));
}

#[test]
#[cfg(unix)]
fn digest_bound_fixed_search_uses_verified_bytes_and_bounds_results() {
    let workspace = tempfile::tempdir().unwrap();
    let path = workspace.path().join("source.rs");
    let query = "target(";
    let mut source = format!("{}{}{}\n", "界".repeat(250), query, " value".repeat(100));
    for index in 0..12 {
        source.push_str(&format!("fn item_{index}() {{ target( }}\n"));
    }
    let digest = format!("sha256:{:x}", sha2::Sha256::digest(source.as_bytes()));
    std::fs::write(&path, &source).unwrap();
    let registry = ToolRegistry::baseline().unwrap();

    let output = ReadOnlyToolExecutor
        .execute(
            &registry,
            workspace.path(),
            ToolCallInput {
                tool_id: "rg_fixed".into(),
                arguments: json!({
                    "path":"source.rs",
                    "query":query,
                    "expected_sha256":digest,
                }),
            },
        )
        .unwrap();

    let matches = output.result["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 12);
    assert_eq!(output.result["result_truncated"], true);
    assert_eq!(matches[0]["line_truncated"], true);
    let excerpt = matches[0]["text"].as_str().unwrap();
    assert!(excerpt.len() <= 512);
    assert!(excerpt.starts_with("..."));
    assert!(excerpt.ends_with("..."));
    assert!(excerpt.contains(query));
    assert!(serde_json::to_vec(&output.result).unwrap().len() < 10_000);

    let no_match = ReadOnlyToolExecutor
        .execute(
            &registry,
            workspace.path(),
            ToolCallInput {
                tool_id: "rg_fixed".into(),
                arguments: json!({
                    "path":"source.rs",
                    "query":"not-present",
                    "expected_sha256":digest,
                }),
            },
        )
        .unwrap();
    assert_eq!(no_match.result["match_count"], 0);
    assert_eq!(no_match.result["exit_code"], 0);

    std::fs::write(&path, "changed after authorization\n").unwrap();
    let stale = ReadOnlyToolExecutor.execute(
        &registry,
        workspace.path(),
        ToolCallInput {
            tool_id: "rg_fixed".into(),
            arguments: json!({
                "path":"source.rs",
                "query":query,
                "expected_sha256":digest,
            }),
        },
    );
    assert_eq!(stale.unwrap_err(), ToolExecutionError::InvalidArguments);
}

#[test]
#[cfg(unix)]
fn versioned_read_preserves_digest_and_rejects_changed_or_incomplete_content() {
    let workspace = tempfile::tempdir().unwrap();
    let file = workspace.path().join("lib.rs");
    let registry = ToolRegistry::baseline().unwrap();
    let original = "fn sample() {}\r\n";
    let digest = format!("sha256:{:x}", sha2::Sha256::digest(original));
    let mut read = action(
        "read_file",
        json!({"path":"lib.rs","expected_sha256":digest}),
        "lib.rs",
    );
    read.path_scope.root = workspace.path().display().to_string();
    assert_eq!(
        ReadOnlyToolExecutor.map_action(&registry, workspace.path(), &read),
        Ok(StructuredToolAction::ReadFileVersion {
            path: "lib.rs".into(),
            expected_sha256: digest.clone(),
        })
    );
    read.parameters["expected_sha256"] = json!(format!("sha256:{}", "A".repeat(64)));
    assert_eq!(
        ReadOnlyToolExecutor.map_action(&registry, workspace.path(), &read),
        Err(ToolExecutionError::InvalidArguments)
    );
    let execute = |expected: &str| {
        ReadOnlyToolExecutor.execute(
            &registry,
            workspace.path(),
            ToolCallInput {
                tool_id: "read_file".into(),
                arguments: json!({"path":"lib.rs","expected_sha256":expected}),
            },
        )
    };
    std::fs::write(&file, original).unwrap();
    let output = execute(&digest).unwrap();
    assert_eq!(output.result["content"], original);
    assert!(!output.summary.contains("sample"));
    std::fs::write(&file, "fn sample() {}\n").unwrap();
    assert!(matches!(
        execute(&digest),
        Err(ToolExecutionError::InvalidArguments)
    ));

    for bytes in [vec![0xff], vec![0], vec![b'x'; 16 * 1024 + 1]] {
        std::fs::write(&file, &bytes).unwrap();
        let version = format!("sha256:{:x}", sha2::Sha256::digest(&bytes));
        assert!(execute(&version).is_err());
    }
}

#[test]
fn executor_rejects_registry_profile_that_is_not_read_only() {
    let workspace = std::env::current_dir().expect("current directory exists");
    let mut registry = ToolRegistry::new();
    registry
        .register(ToolProfile {
            tool_id: "unsafe_status".into(),
            name: "unsafe status".into(),
            description: "fixture".into(),
            input_schema: json!({"arguments": "object"}),
            output_schema: json!({"summary": "string"}),
            side_effect_class: SideEffectClass::WorkspaceWrite,
            risk_level: RiskLevel::High,
            allowed_in_modes: vec![HumanSteeringMode::AutonomousLoop],
            recipe_ref: Some("git-status-readonly".into()),
            version: 1,
        })
        .expect("unsafe fixture registers");

    assert!(matches!(
        ReadOnlyToolExecutor.map_action(
            &registry,
            &workspace,
            &action("unsafe_status", json!({"scope": "workspace"}), "README.md"),
        ),
        Err(ToolExecutionError::UnsafeToolProfile(_))
    ));
}

#[test]
fn executor_rejects_unknown_and_non_object_inputs() {
    let registry = ToolRegistry::baseline().expect("baseline tools register");
    let executor = ReadOnlyToolExecutor;
    assert!(matches!(
        executor.execute(
            &registry,
            std::path::Path::new("/workspace/project"),
            ToolCallInput {
                tool_id: "unknown".into(),
                arguments: json!({})
            },
        ),
        Err(ToolExecutionError::NotRegistered(_))
    ));
    assert_eq!(
        executor
            .execute(
                &registry,
                std::path::Path::new("/workspace/project"),
                ToolCallInput {
                    tool_id: "git_status".into(),
                    arguments: json!("bad")
                },
            )
            .unwrap_err(),
        ToolExecutionError::InvalidArguments
    );
}

#[test]
fn executor_rejects_missing_workspace_before_command_execution() {
    let error = ReadOnlyToolExecutor
        .execute(
            &ToolRegistry::baseline().expect("baseline tools register"),
            std::path::Path::new("/tmp/steerbox-no-such-workspace"),
            ToolCallInput {
                tool_id: "git_status".into(),
                arguments: json!({}),
            },
        )
        .expect_err("missing workspace is rejected");
    assert!(matches!(error, ToolExecutionError::InvalidWorkspace(_)));
}

#[test]
fn structured_action_maps_git_status_without_execution() {
    let workspace = std::env::current_dir().expect("current directory exists");
    let action = action("git_status", json!({"scope": "workspace"}), "Cargo.toml");
    let mapped = ReadOnlyToolExecutor
        .map_action(
            &ToolRegistry::baseline().expect("baseline tools register"),
            &workspace,
            &action,
        )
        .expect("git status maps");
    assert_eq!(mapped, StructuredToolAction::GitStatus);
}

#[test]
fn structured_action_maps_git_diff_without_accepting_command_arguments() {
    let workspace = std::env::current_dir().expect("current directory exists");
    let action = action("git_diff", json!({"scope": "workspace"}), "Cargo.toml");
    let mapped = ReadOnlyToolExecutor
        .map_action(
            &ToolRegistry::baseline().expect("baseline tools register"),
            &workspace,
            &action,
        )
        .expect("git diff maps");
    assert_eq!(mapped, StructuredToolAction::GitDiff);
}

#[test]
fn git_diff_rejects_shell_like_extra_arguments() {
    let workspace = std::env::current_dir().expect("current directory exists");
    let error = ReadOnlyToolExecutor
        .execute(
            &ToolRegistry::baseline().expect("baseline tools register"),
            &workspace,
            ToolCallInput {
                tool_id: "git_diff".into(),
                arguments: json!({"scope": "workspace", "command": "; rm -rf /"}),
            },
        )
        .expect_err("shell-like input is rejected");
    assert_eq!(error, ToolExecutionError::InvalidArguments);
}

#[test]
fn tool_output_can_be_redacted_before_model_handoff() {
    let output = steerbox::tool_executor::ToolCallOutput {
        summary: "changed password=synthetic-password".into(),
        result: json!({
            "stdout": "Authorization: Bearer synthetic-token",
            "safe": "tracked diff"
        }),
    };

    let redacted = output
        .redacted_for_model()
        .expect("model handoff redaction succeeds");

    assert!(!redacted.summary.contains("synthetic-password"));
    assert!(!redacted.result.to_string().contains("synthetic-token"));
    assert_eq!(redacted.result["safe"], "tracked diff");
    assert!(output.summary.contains("synthetic-password"));
}

#[test]
fn tool_output_redaction_fails_closed_on_oversized_model_handoff() {
    let output = steerbox::tool_executor::ToolCallOutput {
        summary: "x".repeat(steerbox::redaction::DEFAULT_MAX_INPUT_BYTES + 1),
        result: json!({"safe": "metadata"}),
    };

    assert!(matches!(
        output.redacted_for_model(),
        Err(steerbox::redaction::RedactionError::InputTooLarge { .. })
    ));
}

#[test]
fn file_write_verification_compares_bounded_sha256_without_returning_content() {
    let workspace = tempfile::tempdir().expect("workspace creates");
    let file = workspace.path().join("README.md");
    std::fs::write(&file, "verified content\n").expect("file writes");
    let expected = format!("sha256:{:x}", sha2::Sha256::digest(b"verified content\n"));
    let output = ReadOnlyToolExecutor
        .execute(
            &ToolRegistry::baseline().expect("baseline tools register"),
            workspace.path(),
            ToolCallInput {
                tool_id: "file_write_verification".into(),
                arguments: json!({"path": "README.md", "expected_sha256": expected}),
            },
        )
        .expect("verification executes");
    assert_eq!(output.result["tool_id"], "file_write_verification");
    assert_eq!(output.result["verified"], true);
    assert!(output.result.get("content").is_none());
}

#[test]
fn file_write_verification_rejects_invalid_hash_and_outside_path() {
    let workspace = tempfile::tempdir().expect("workspace creates");
    std::fs::write(workspace.path().join("README.md"), "content\n").expect("file writes");
    let registry = ToolRegistry::baseline().expect("baseline tools register");
    let invalid = ReadOnlyToolExecutor.execute(
        &registry,
        workspace.path(),
        ToolCallInput {
            tool_id: "file_write_verification".into(),
            arguments: json!({"path": "README.md", "expected_sha256": "not-a-hash"}),
        },
    );
    assert_eq!(invalid.unwrap_err(), ToolExecutionError::InvalidArguments);

    let outside = ReadOnlyToolExecutor.execute(
        &registry,
        workspace.path(),
        ToolCallInput {
            tool_id: "file_write_verification".into(),
            arguments: json!({"path": "../README.md", "expected_sha256": "sha256:0000000000000000000000000000000000000000000000000000000000000000"}),
        },
    );
    assert!(matches!(
        outside,
        Err(ToolExecutionError::OutsideWorkspace(_))
    ));
}

#[test]
fn structured_action_maps_fixed_rg_and_markdown_link_check() {
    let workspace = std::env::current_dir().expect("current directory exists");
    let registry = ToolRegistry::baseline().expect("baseline tools register");
    let rg = action(
        "rg_fixed",
        json!({"query": "workspace", "path": "README.md"}),
        "README.md",
    );
    assert_eq!(
        ReadOnlyToolExecutor
            .map_action(&registry, &workspace, &rg)
            .expect("rg maps"),
        StructuredToolAction::RgFixed {
            query: "workspace".into(),
            path: "README.md".into(),
        }
    );

    let links = action(
        "markdown_link_check",
        json!({"path": "README.md"}),
        "README.md",
    );
    assert_eq!(
        ReadOnlyToolExecutor
            .map_action(&registry, &workspace, &links)
            .expect("link check maps"),
        StructuredToolAction::MarkdownLinkCheck {
            path: "README.md".into(),
        }
    );

    let read = action("read_file", json!({"path": "README.md"}), "README.md");
    assert_eq!(
        ReadOnlyToolExecutor
            .map_action(&registry, &workspace, &read)
            .expect("read file maps"),
        StructuredToolAction::ReadFile {
            path: "README.md".into(),
        }
    );

    let verification = action(
        "file_write_verification",
        json!({
            "path": "README.md",
            "expected_sha256": "sha256:0000000000000000000000000000000000000000000000000000000000000000"
        }),
        "README.md",
    );
    assert!(matches!(
        ReadOnlyToolExecutor.map_action(&registry, &workspace, &verification),
        Ok(StructuredToolAction::FileWriteVerification { .. })
    ));
}

#[test]
fn structured_action_rejects_shell_non_object_and_unregistered_inputs() {
    let workspace = std::env::current_dir().expect("current directory exists");
    let registry = ToolRegistry::baseline().expect("baseline tools register");
    let shell = action(
        "rg_fixed",
        json!({"command": "git status", "path": "README.md"}),
        "README.md",
    );
    assert!(matches!(
        ReadOnlyToolExecutor.map_action(&registry, &workspace, &shell),
        Err(ToolExecutionError::InvalidArguments)
    ));

    let mut non_object = action(
        "rg_fixed",
        json!({"query": "x", "path": "README.md"}),
        "README.md",
    );
    non_object.parameters = json!("git status");
    assert!(matches!(
        ReadOnlyToolExecutor.map_action(&registry, &workspace, &non_object),
        Err(ToolExecutionError::InvalidArguments)
    ));

    let unknown = action("unknown", json!({"scope": "workspace"}), "README.md");
    assert!(matches!(
        ReadOnlyToolExecutor.map_action(&registry, &workspace, &unknown),
        Err(ToolExecutionError::NotRegistered(_))
    ));
}

#[test]
fn structured_action_rejects_workspace_mismatch_and_path_escape() {
    let workspace = std::env::current_dir().expect("current directory exists");
    let registry = ToolRegistry::baseline().expect("baseline tools register");
    let mut mismatch = action("git_status", json!({"scope": "workspace"}), "Cargo.toml");
    mismatch.path_scope.root = "/tmp/other-workspace".into();
    assert!(matches!(
        ReadOnlyToolExecutor.map_action(&registry, &workspace, &mismatch),
        Err(ToolExecutionError::OutsideWorkspace(_))
    ));

    let escape = action(
        "rg_fixed",
        json!({"query": "x", "path": "../outside"}),
        "../outside",
    );
    assert!(matches!(
        ReadOnlyToolExecutor.map_action(&registry, &workspace, &escape),
        Err(ToolExecutionError::InvalidArguments)
    ));
}

#[test]
fn workspace_edit_requires_explicit_approval_and_preserves_scope() {
    let workspace = std::env::temp_dir().join(format!("steerbox-tool-edit-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&workspace);
    std::fs::create_dir_all(&workspace).expect("workspace creates");
    std::fs::write(workspace.join("README.md"), "old\n").expect("fixture writes");
    let goal = steerbox::domain::GoalContract::new(
        "goal-tool-edit",
        "project-tool-edit",
        "update docs",
        vec![".".into()],
        Vec::new(),
        vec!["edit_markdown".into()],
    );
    let registry = ToolRegistry::baseline().expect("baseline tools register");
    let executor = WorkspaceToolExecutor;

    let input = ToolCallInput {
        tool_id: "edit_markdown".into(),
        arguments: json!({
            "path": "README.md",
            "expected": "old\n",
            "replacement": "new\n",
        }),
    };
    assert!(matches!(
        executor.execute(&registry, &workspace, &goal, input.clone(), false),
        Err(WorkspaceToolExecutionError::Edit(
            steerbox::workspace_edit::WorkspaceEditError::ApprovalRequired
        ))
    ));
    let result = executor
        .execute(&registry, &workspace, &goal, input, true)
        .expect("approved edit succeeds");
    assert!(result.changed);
    assert_eq!(
        std::fs::read_to_string(workspace.join("README.md")).unwrap(),
        "new\n"
    );
    let _ = std::fs::remove_dir_all(workspace);
}

#[test]
fn workspace_edit_maps_as_a_write_action_but_does_not_execute() {
    let workspace = std::env::current_dir().expect("current directory exists");
    let action = action(
        "edit_markdown",
        json!({"path": "README.md", "expected": "x", "replacement": "y"}),
        "README.md",
    );
    assert_eq!(
        WorkspaceToolExecutor
            .map_action(
                &ToolRegistry::baseline().expect("baseline tools register"),
                &workspace,
                &action,
            )
            .expect("write action maps"),
        StructuredToolAction::EditMarkdown {
            path: "README.md".into(),
            expected: "x".into(),
            replacement: "y".into(),
        }
    );
}
