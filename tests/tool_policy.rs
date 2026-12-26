use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use steerbox::domain::{GoalContract, HumanSteeringMode, LoopBudget, RiskLevel};
use steerbox::event_log::EventLog;
use steerbox::loop_controller::{LoopControllerError, ReadOnlyLoopController};
use steerbox::policy_gate::{PolicyDecision, PolicyGate, PolicyRequest};
use steerbox::tool_registry::{SideEffectClass, SideEffectDisposition, ToolProfile, ToolRegistry};

fn test_data_dir(label: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock is after epoch")
        .as_nanos();
    PathBuf::from(format!("/temp/steerbox/test-tool-policy-{label}-{nonce}"))
}

fn goal(allowed_tools: Vec<&str>, forbidden_tools: Vec<&str>) -> GoalContract {
    let mut goal = GoalContract::new(
        "goal-policy",
        "project-policy",
        "inspect repository",
        vec![".".into()],
        Vec::new(),
        vec!["cargo test".into()],
    );
    goal.allowed_tools = allowed_tools.into_iter().map(str::to_owned).collect();
    goal.forbidden_tools = forbidden_tools.into_iter().map(str::to_owned).collect();
    goal
}

fn request(tool_id: &str) -> PolicyRequest {
    request_in_mode(tool_id, HumanSteeringMode::HumanSteerableLoop)
}

fn request_in_mode(tool_id: &str, human_steering_mode: HumanSteeringMode) -> PolicyRequest {
    PolicyRequest {
        policy_event_id: format!("policy-event-{tool_id}"),
        tool_id: tool_id.into(),
        project_id: "project-policy".into(),
        goal_id: "goal-policy".into(),
        task_run_id: "task-run-policy".into(),
        loop_run_id: "loop-policy".into(),
        step_id: "step-policy".into(),
        correlation_id: "correlation-policy".into(),
        human_steering_mode,
    }
}

#[test]
fn baseline_registry_exposes_read_only_recipes() {
    let registry = ToolRegistry::baseline().expect("baseline tools register");

    for (tool_id, recipe_ref) in [
        ("git_status", "git-status-readonly"),
        ("git_diff", "git-diff-readonly"),
        ("file_write_verification", "file-write-verification"),
        ("rg_fixed", "rg-fixed-search"),
        ("markdown_link_check", "markdown-link-check"),
    ] {
        let profile = registry.get(tool_id).expect("baseline tool exists");
        assert_eq!(profile.side_effect_class, SideEffectClass::None);
        assert_eq!(profile.risk_level, RiskLevel::Low);
        assert_eq!(profile.recipe_ref.as_deref(), Some(recipe_ref));
    }
}

#[test]
fn shell_quoting_recipe_is_readable_guidance_not_an_executable_tool() {
    let registry = ToolRegistry::baseline().expect("baseline tools register");
    let capabilities_before = registry.capability_views();
    let profiles_before = capabilities_before
        .iter()
        .map(|view| registry.get(&view.tool_id).unwrap().clone())
        .collect::<Vec<_>>();
    let recipe = registry
        .recipe("shell-safe-quoting")
        .expect("baseline shell quoting recipe exists");

    assert_eq!(recipe.recipe_id, "shell-safe-quoting");
    assert_eq!(recipe.version, 1);
    assert_eq!(recipe.tool_id, None);
    assert_eq!(recipe.scope, "posix-shell-word");
    assert!(!recipe.use_case.is_empty());
    assert!(recipe.safe_usage.contains("argv"));
    assert!(recipe.safe_usage.contains("--"));
    assert!(recipe.safe_usage.contains("single quotes"));
    assert!(recipe.examples.iter().any(|example| {
        example.input == "it's $(not executed)" && example.quoted == "'it'\"'\"'s $(not executed)'"
    }));
    assert!(!recipe.known_pitfalls.is_empty());
    assert!(!recipe.preflight_checks.is_empty());

    assert_eq!(
        capabilities_before
            .iter()
            .map(|view| view.tool_id.as_str())
            .collect::<Vec<_>>(),
        [
            "edit_markdown",
            "file_write_verification",
            "git_diff",
            "git_status",
            "markdown_link_check",
            "read_file",
            "restore_workspace_snapshot",
            "rg_fixed",
        ]
    );
    assert!(registry.search("shell").is_empty());
    for tool_id in ["shell", "sh", "bash", "shell-safe-quoting"] {
        assert!(registry.get(tool_id).is_none());
        assert!(registry
            .search(tool_id)
            .iter()
            .all(|profile| profile.tool_id != tool_id));
        for mode in [
            HumanSteeringMode::AutonomousLoop,
            HumanSteeringMode::HumanSteerableLoop,
            HumanSteeringMode::HumanInTheLoop,
            HumanSteeringMode::ManualTakeover,
        ] {
            let mut scoped_goal = goal(vec![tool_id], Vec::new());
            scoped_goal.human_steering_mode = mode;
            let decision = PolicyGate::new().evaluate(
                &registry,
                &scoped_goal,
                &request_in_mode(tool_id, mode),
            );
            assert_eq!(decision.decision, PolicyDecision::Block);
            assert_eq!(decision.reason, "tool is not registered");
        }
    }
    assert_eq!(registry.capability_views(), capabilities_before);
    for profile in profiles_before {
        assert_eq!(registry.get(&profile.tool_id), Some(&profile));
    }
}

#[test]
fn shell_quoting_recipe_does_not_claim_to_make_arbitrary_shell_execution_safe() {
    let registry = ToolRegistry::baseline().expect("baseline tools register");
    let recipe = registry
        .recipe("shell-safe-quoting")
        .expect("baseline shell quoting recipe exists");

    for required in [
        "Double quotes",
        "backslash inside single quotes",
        "Quoted leading '-'",
        "rg -F",
        "NUL",
        "eval",
        "sh -c",
        "PowerShell",
        "cmd.exe",
        "nested shell parsing",
        "here-document",
    ] {
        assert!(
            recipe
                .known_pitfalls
                .iter()
                .any(|pitfall| pitfall.contains(required)),
            "missing quoting limitation {required}"
        );
    }
    assert!(recipe
        .safe_usage
        .contains("quoting does not authorize execution"));
    assert!(registry.recipe("shell").is_none());
}

#[test]
fn shell_quoting_recipe_lookup_is_exact_and_independent_of_tool_registration() {
    let registry = ToolRegistry::new();
    assert!(registry.capability_views().is_empty());
    assert!(registry.recipe("shell-safe-quoting").is_some());
    for unknown in [
        "",
        "shell",
        "SHELL-SAFE-QUOTING",
        " shell-safe-quoting",
        "shell-safe-quoting\n",
        "shell-safe-quoting/../shell",
        "shell-safe-quoting\0",
    ] {
        assert!(
            registry.recipe(unknown).is_none(),
            "unexpected recipe {unknown:?}"
        );
    }
    assert!(registry.capability_views().is_empty());
}

#[test]
fn shell_quoting_recipe_includes_read_and_write_safety_checks() {
    let registry = ToolRegistry::baseline().unwrap();
    let recipe = registry.recipe("shell-safe-quoting").unwrap();
    for required in [
        "policy approval",
        "workspace scope",
        "NUL",
        "<<'EOF'",
        "delimiter absent from the body",
        "Never redirect command output into the input/source file",
        "credentials",
    ] {
        assert!(
            recipe
                .preflight_checks
                .iter()
                .any(|check| check.contains(required)),
            "missing preflight check {required}"
        );
    }
    for required in [
        "argument count",
        "exact literal bytes",
        "exit status",
        "failed",
    ] {
        assert!(
            recipe
                .postflight_checks
                .iter()
                .any(|check| check.contains(required)),
            "missing postflight check {required}"
        );
    }
}

#[cfg(unix)]
#[test]
fn shell_quoting_recipe_examples_round_trip_as_literal_posix_arguments() {
    let registry = ToolRegistry::baseline().unwrap();
    let recipe = registry.recipe("shell-safe-quoting").unwrap();
    assert_eq!(
        recipe
            .examples
            .iter()
            .map(|example| example.input)
            .collect::<Vec<_>>(),
        [
            "",
            "two words",
            "it's $(not executed)",
            "'",
            "a\tb\nc",
            "$HOME `id` ! * ? [x] | & ; < > (x) # ~ {x}",
            "a\\b\"c",
            "--help",
        ]
    );

    for example in recipe.examples {
        // Accept only literal single-quoted segments before invoking the shell.
        let literal_word = format!(
            "'{}'",
            example
                .input
                .split('\'')
                .collect::<Vec<_>>()
                .join("'\"'\"'")
        );
        assert_eq!(example.quoted, literal_word);
        assert!(!example.input.contains('\0'));
        let script = format!(
            "set -- {} 'after'; printf '%s\\000' \"$#\" \"$@\"",
            example.quoted
        );
        let output = std::process::Command::new("/bin/sh")
            .env_clear()
            .env("PATH", "/dev/null")
            .current_dir("/tmp")
            .stdin(std::process::Stdio::null())
            .args(["-c", &script, "recipe-argv-test"])
            .output()
            .expect("local POSIX shell starts");

        assert!(
            output.status.success(),
            "argv readback failed for {example:?}"
        );
        assert!(
            output.stderr.is_empty(),
            "unexpected shell stderr {output:?}"
        );
        let mut expected = b"2\0".to_vec();
        expected.extend_from_slice(example.input.as_bytes());
        expected.extend_from_slice(b"\0after\0");
        assert_eq!(
            output.stdout, expected,
            "literal argument changed for {example:?}"
        );
    }
}

#[test]
fn side_effect_classes_have_conservative_dispositions() {
    assert_eq!(
        SideEffectClass::None.disposition(),
        SideEffectDisposition::ReadOnly
    );
    assert_eq!(
        SideEffectClass::WorkspaceRead.disposition(),
        SideEffectDisposition::ReadOnly
    );
    assert_eq!(
        SideEffectClass::WorkspaceWrite.disposition(),
        SideEffectDisposition::Reversible
    );
    assert!(SideEffectClass::None.automatic_execution_allowed());
    assert!(SideEffectClass::WorkspaceRead.automatic_execution_allowed());
    assert!(SideEffectClass::WorkspaceWrite.automatic_execution_allowed());
}

#[test]
fn external_and_unknown_side_effects_fail_closed() {
    for class in [
        SideEffectClass::ExternalNetwork,
        SideEffectClass::ExternalSystem,
        SideEffectClass::Unknown,
    ] {
        assert_eq!(class.disposition(), SideEffectDisposition::ManualRequired);
        assert!(!class.automatic_execution_allowed());
    }
}

#[test]
fn side_effect_labels_accept_existing_debug_and_snake_case_values() {
    for label in ["none", "read_only", "readonly"] {
        assert_eq!(
            SideEffectClass::from_audit_label(label),
            SideEffectClass::None,
            "label {label} should be read-only"
        );
    }
    for label in ["workspace_read", "workspaceread"] {
        assert_eq!(
            SideEffectClass::from_audit_label(label),
            SideEffectClass::WorkspaceRead,
            "label {label} should be a workspace read"
        );
    }
    for label in [
        "workspace_write",
        "workspacewrite",
        "reversible_local_change",
    ] {
        assert_eq!(
            SideEffectClass::from_audit_label(label),
            SideEffectClass::WorkspaceWrite,
            "label {label} should be a workspace write"
        );
    }
    assert_eq!(
        SideEffectClass::from_audit_label("future-external-class"),
        SideEffectClass::Unknown
    );
}

#[test]
fn baseline_registry_exposes_workspace_edit_as_approval_gated() {
    let registry = ToolRegistry::baseline().expect("baseline tools register");
    let profile = registry
        .get("edit_markdown")
        .expect("workspace edit profile exists");
    assert_eq!(profile.side_effect_class, SideEffectClass::WorkspaceWrite);
    assert_eq!(profile.risk_level, RiskLevel::Medium);
    assert_eq!(
        profile.recipe_ref.as_deref(),
        Some("markdown-edit-workspace")
    );

    let decision = PolicyGate::new().evaluate(
        &registry,
        &goal(vec!["edit_markdown"], Vec::new()),
        &request("edit_markdown"),
    );
    assert_eq!(decision.decision, PolicyDecision::RequireHumanApproval);
}

#[test]
fn registry_rejects_duplicate_without_replacing_original_profile() {
    let mut registry = ToolRegistry::baseline().expect("baseline tools register");
    let original = registry
        .get("git_status")
        .expect("baseline tool exists")
        .clone();
    let mut replacement = original.clone();
    replacement.description = "replacement must not be installed".into();

    let error = registry
        .register(replacement)
        .expect_err("duplicate is rejected");
    assert_eq!(error.to_string(), "tool is already registered: git_status");
    assert_eq!(registry.get("git_status"), Some(&original));
}

#[test]
fn policy_gate_allows_an_explicitly_allowed_read_only_tool_and_records_event() {
    let registry = ToolRegistry::baseline().expect("baseline tools register");
    let goal = goal(vec!["git_status"], Vec::new());
    let request = request("git_status");
    let gate = PolicyGate::new();
    let decision = gate.evaluate(&registry, &goal, &request);

    assert_eq!(decision.decision, PolicyDecision::Allow);
    assert_eq!(decision.side_effect_class, Some(SideEffectClass::None));

    let directory = test_data_dir("allow");
    fs::create_dir_all(&directory).expect("test directory creates");
    let mut log = EventLog::open(directory.join("events.jsonl")).expect("event log opens");
    gate.record_decision(&mut log, &request, &decision)
        .expect("policy event records");
    let events = log.read_all().expect("events read");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].event_type, "policy_decision");
    assert_eq!(events[0].project_id.as_deref(), Some("project-policy"));
    assert_eq!(events[0].goal_id.as_deref(), Some("goal-policy"));
    assert_eq!(events[0].payload["decision"], "allow");
    assert_eq!(events[0].payload["tool_id"], "git_status");
}

#[test]
fn policy_gate_blocks_unregistered_and_forbidden_tools() {
    let registry = ToolRegistry::baseline().expect("baseline tools register");
    let gate = PolicyGate::new();

    let unregistered = gate.evaluate(
        &registry,
        &goal(vec!["unknown_tool"], Vec::new()),
        &request("unknown_tool"),
    );
    assert_eq!(unregistered.decision, PolicyDecision::Block);
    assert!(unregistered.reason.contains("not registered"));

    let forbidden = gate.evaluate(
        &registry,
        &goal(vec!["git_status"], vec!["git_status"]),
        &request("git_status"),
    );
    assert_eq!(forbidden.decision, PolicyDecision::Block);
    assert!(forbidden.reason.contains("forbidden"));
}

#[test]
fn policy_gate_requires_human_approval_for_workspace_write() {
    let mut registry = ToolRegistry::new();
    registry
        .register(ToolProfile {
            tool_id: "write_file".into(),
            name: "write_file".into(),
            description: "write a file in the workspace".into(),
            input_schema: serde_json::json!({"path": "string", "content": "string"}),
            output_schema: serde_json::json!({"changed": "boolean"}),
            side_effect_class: SideEffectClass::WorkspaceWrite,
            risk_level: RiskLevel::High,
            allowed_in_modes: vec![HumanSteeringMode::HumanSteerableLoop],
            recipe_ref: Some("file-write-verification".into()),
            version: 1,
        })
        .expect("write tool registers");

    let decision = PolicyGate::new().evaluate(
        &registry,
        &goal(vec!["write_file"], Vec::new()),
        &request("write_file"),
    );
    assert_eq!(decision.decision, PolicyDecision::RequireHumanApproval);
    assert!(decision.reason.contains("approval"));
}

#[test]
fn autonomous_mode_allows_scoped_medium_workspace_write() {
    let mut registry = ToolRegistry::new();
    registry
        .register(ToolProfile {
            tool_id: "edit_markdown".into(),
            name: "edit_markdown".into(),
            description: "edit a bounded workspace Markdown file".into(),
            input_schema: serde_json::json!({"path": "string", "expected": "string", "replacement": "string"}),
            output_schema: serde_json::json!({"changed": "boolean"}),
            side_effect_class: SideEffectClass::WorkspaceWrite,
            risk_level: RiskLevel::Medium,
            allowed_in_modes: vec![HumanSteeringMode::AutonomousLoop],
            recipe_ref: Some("markdown-edit-workspace".into()),
            version: 1,
        })
        .expect("workspace edit registers");

    let mut autonomous_goal = goal(vec!["edit_markdown"], Vec::new());
    autonomous_goal.human_steering_mode = HumanSteeringMode::AutonomousLoop;
    let decision = PolicyGate::new().evaluate(
        &registry,
        &autonomous_goal,
        &request_in_mode("edit_markdown", HumanSteeringMode::AutonomousLoop),
    );

    assert_eq!(decision.decision, PolicyDecision::Allow);
    assert!(decision.reason.contains("autonomous"));
}

#[test]
fn autonomous_mode_still_requires_approval_for_high_risk_write() {
    let mut registry = ToolRegistry::new();
    registry
        .register(ToolProfile {
            tool_id: "write_file".into(),
            name: "write_file".into(),
            description: "write a file".into(),
            input_schema: serde_json::json!({"path": "string"}),
            output_schema: serde_json::json!({"changed": "boolean"}),
            side_effect_class: SideEffectClass::WorkspaceWrite,
            risk_level: RiskLevel::High,
            allowed_in_modes: vec![HumanSteeringMode::AutonomousLoop],
            recipe_ref: Some("file-write-verification".into()),
            version: 1,
        })
        .expect("high-risk write registers");

    let mut autonomous_goal = goal(vec!["write_file"], Vec::new());
    autonomous_goal.human_steering_mode = HumanSteeringMode::AutonomousLoop;
    let decision = PolicyGate::new().evaluate(
        &registry,
        &autonomous_goal,
        &request_in_mode("write_file", HumanSteeringMode::AutonomousLoop),
    );

    assert_eq!(decision.decision, PolicyDecision::RequireHumanApproval);
}

#[test]
fn policy_gate_blocks_cross_project_requests() {
    let registry = ToolRegistry::baseline().expect("baseline tools register");
    let mut request = request("git_status");
    request.project_id = "other-project".into();
    let decision =
        PolicyGate::new().evaluate(&registry, &goal(vec!["git_status"], Vec::new()), &request);

    assert_eq!(decision.decision, PolicyDecision::Block);
    assert!(decision.reason.contains("project"));
}

#[test]
fn policy_gate_binds_goal_and_steering_mode_before_tool_rules() {
    let registry = ToolRegistry::baseline().unwrap();
    let gate = PolicyGate::new();
    let mut target = goal(vec!["edit_markdown"], Vec::new());
    target.human_steering_mode = HumanSteeringMode::HumanInTheLoop;
    let mut req = request_in_mode("edit_markdown", HumanSteeringMode::AutonomousLoop);
    let mismatch = gate.evaluate(&registry, &target, &req);
    assert_eq!(mismatch.decision, PolicyDecision::Block);
    assert_eq!(
        mismatch.reason,
        "request steering mode does not match goal steering mode"
    );
    target.human_steering_mode = HumanSteeringMode::AutonomousLoop;
    assert_eq!(
        gate.evaluate(&registry, &target, &req).decision,
        PolicyDecision::Allow
    );

    req.human_steering_mode = HumanSteeringMode::HumanInTheLoop;
    assert_eq!(
        gate.evaluate(&registry, &target, &req).decision,
        PolicyDecision::Block
    );
    req.human_steering_mode = HumanSteeringMode::AutonomousLoop;
    req.goal_id = "other-goal".into();
    target.forbidden_tools.push("edit_markdown".into());
    let wrong_goal = gate.evaluate(&registry, &target, &req);
    assert_eq!(wrong_goal.decision, PolicyDecision::Block);
    assert_eq!(
        wrong_goal.reason,
        "request goal does not match goal identity"
    );
    req.project_id = "other-project".into();
    assert_eq!(
        gate.evaluate(&registry, &target, &req).reason,
        "request project does not match goal project"
    );
    req.project_id.clone_from(&target.project_id);
    req.goal_id.clone_from(&target.goal_id);
    assert_eq!(
        gate.evaluate(&registry, &target, &req).reason,
        "tool is forbidden by the goal"
    );

    let directory = tempfile::tempdir().unwrap();
    let mut log = EventLog::open(directory.path().join("events.jsonl")).unwrap();
    req.goal_id = "other-goal".into();
    let blocked = gate.evaluate(&registry, &target, &req);
    gate.record_decision(&mut log, &req, &blocked).unwrap();
    let events = log.read_all().unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].goal_id.as_deref(), Some("other-goal"));
    assert_eq!(events[0].payload["decision"], "block");
    assert_eq!(
        events[0].payload["reason"],
        "request goal does not match goal identity"
    );
}

#[test]
fn policy_audit_failure_stops_before_tool_request() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("events.jsonl");
    let mut controller = ReadOnlyLoopController::start(
        EventLog::open(&path).unwrap(),
        goal(vec!["git_status"], Vec::new()),
        "loop-policy",
        "task-run-policy",
        LoopBudget::new(2, 2, 0, 1, 0, 1, 1, 1),
    )
    .unwrap();
    let saved = directory.path().join("saved.jsonl");
    fs::rename(&path, &saved).unwrap();
    fs::create_dir(&path).unwrap();
    let failure = controller
        .request_tool_call(
            &ToolRegistry::baseline().unwrap(),
            &PolicyGate::new(),
            "git_status",
            "step-policy",
        )
        .unwrap_err();
    assert!(matches!(failure, LoopControllerError::PolicyGate(_)));
    let events = EventLog::read_existing(&saved).unwrap();
    assert!(!events.iter().any(|e| matches!(
        e.event_type.as_str(),
        "policy_decision" | "tool_call_requested"
    )));
}
