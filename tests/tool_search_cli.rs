use std::process::Command;

#[test]
fn tool_search_cli_displays_only_matching_registered_metadata() {
    let binary = env!("CARGO_BIN_EXE_steerbox");
    let output = Command::new(binary)
        .args(["tool", "search", "fixed-string"])
        .output()
        .expect("tool search command starts");

    assert!(
        output.status.success(),
        "tool search stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("rg_fixed"));
    assert!(stdout.contains("fixed-string search"));
    assert!(stdout.contains("search repository text with fixed-string semantics"));
    assert!(stdout.contains("side_effect_class=none"));
    assert!(stdout.contains("risk_level=Low"));
    assert!(!stdout.contains("read_file"));
    assert!(!stdout.contains("allowed_tools"));
}

#[test]
fn tool_search_cli_handles_blank_query_without_listing_every_tool() {
    let binary = env!("CARGO_BIN_EXE_steerbox");
    let output = Command::new(binary)
        .args(["tool", "search", "   "])
        .output()
        .expect("tool search command starts");

    assert!(
        output.status.success(),
        "tool search stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("no matching tools"));
    assert!(!stdout.contains("git_status"));
    assert!(!stdout.contains("rg_fixed"));
}
