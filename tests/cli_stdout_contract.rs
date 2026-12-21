use serde_json::Value;
use std::process::{Command, Output};
use steerbox::runtime_config::RuntimeConfig;

fn cli(columns: &str) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_steerbox"));
    cmd.env_clear().env("LC_ALL", "C").env("COLUMNS", columns);
    cmd
}

fn captured(run: impl Fn(&str) -> Output) -> Output {
    let narrow = run("40");
    let wide = run("160");
    assert_eq!(narrow.status.code(), wide.status.code());
    assert_eq!(narrow.stderr, wide.stderr);
    assert_eq!(narrow.stdout, wide.stdout);
    narrow
}

fn query(args: &[&str]) -> Output {
    captured(|columns| {
        let dir = tempfile::tempdir().unwrap();
        cli(columns)
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap()
    })
}

fn success(output: Output) -> Vec<u8> {
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    output.stdout
}

#[test]
fn search_preserves_the_full_result_and_policy_notice() {
    let stdout = success(query(&["tool", "search", "git_status"]));
    let expected = concat!(
        "git_status \u{2014} git status \u{2014} read repository status without changing files ",
        "\u{2014} side_effect_class=none risk_level=Low\n\n",
        "发现结果不授予调用权限；实际调用仍须经过 PolicyGate。\n",
    );
    assert_eq!(stdout, expected.as_bytes());
}

#[test]
fn recipe_is_one_complete_json_value_without_progress() {
    let stdout = success(query(&["tool", "recipe", "shell-safe-quoting"]));
    assert!(stdout.ends_with(b"}\n"));
    let recipe: Value = serde_json::from_slice(&stdout).unwrap();
    assert_eq!(recipe["recipe_id"], "shell-safe-quoting");
    assert_eq!(recipe["version"], 1);
    assert_eq!(recipe["execution_authorized"], false);
    assert!(!recipe["examples"].as_array().unwrap().is_empty());
    assert!(!recipe["safe_usage"].as_str().unwrap().is_empty());
}

#[test]
fn missing_preflight_arguments_only_emit_the_fixed_diagnostic() {
    let output = query(&["loop", "preflight-readonly"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert_eq!(
        output.stderr,
        b"steerbox: invalid provider-readonly arguments\n"
    );
}

fn readonly(loop_id: &str, step_id: &str) -> Output {
    std::fs::create_dir_all("/temp/steerbox").unwrap();
    captured(|columns| {
        // Separate histories let both invocations use identical IDs.
        let dir = tempfile::Builder::new()
            .prefix("cli-stdout-")
            .tempdir_in("/temp/steerbox")
            .unwrap();
        let project = dir.path().file_name().unwrap().to_str().unwrap();
        let config = RuntimeConfig::default_for_project(project).unwrap();
        config.write_json(config.config_path()).unwrap();
        cli(columns)
            .current_dir(dir.path())
            .args(["loop", "readonly"])
            .arg(config.config_path())
            .args([
                "project-cli",
                "goal-cli",
                loop_id,
                "task-cli",
                step_id,
                "synthetic objective",
                "synthetic observation",
            ])
            .output()
            .unwrap()
    })
}

#[test]
fn readonly_preserves_lifecycle_order_and_the_final_result() {
    let output = readonly("loop-cli", "step-1");
    let expected = concat!(
        "loop loop-cli started - loop started\n",
        "step step-1 started - step started\n",
        "step step-1 completed - step completed\n",
        "loop loop-cli completed - loop completed\n",
        "loop=loop-cli status=Completed step=step-1 step_status=Completed\n",
    );
    assert_eq!(success(output), expected.as_bytes());
}

#[test]
fn readonly_redacts_custom_ids_in_progress_and_final_result() {
    let output = readonly("loop-private-marker", "step-private-marker\r\n\x1b[2J");
    let expected = concat!(
        "loop [REDACTED] started - loop started\n",
        "step [REDACTED] started - step started\n",
        "step [REDACTED] completed - step completed\n",
        "loop [REDACTED] completed - loop completed\n",
        "loop=[REDACTED] status=Completed step=[REDACTED] step_status=Completed\n",
    );
    assert_eq!(success(output), expected.as_bytes());
}

#[test]
fn readonly_identity_rejection_does_not_echo_custom_ids() {
    let id = "private-marker\r\n\x1b[2J";
    let output = readonly(id, id);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert_eq!(
        output.stderr,
        b"steerbox: readonly run requires nonempty identities and distinct loop and step IDs\n"
    );
}
