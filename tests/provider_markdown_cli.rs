#![cfg(unix)]

use std::{fs, os::unix::fs::MetadataExt, path::PathBuf, process::Command};
use steerbox::runtime_config::{RuntimeConfig, OPENAI_COMPATIBLE_CHAT_PROTOCOL};

const SUCCESS: &str = "preflight=passed scope=markdown execution=disabled credentials=not_checked transport=not_checked history=not_checked\n";
const STORES: [&str; 12] = [
    "events.jsonl",
    "commands.jsonl",
    "model-calls.jsonl",
    "model-calls.failures.jsonl",
    "model-calls.jsonl.lock",
    "model-calls.failures.jsonl.lock",
    "tool-calls.jsonl",
    "tool-calls.jsonl.lock",
    "checkpoints.jsonl",
    "traces.jsonl",
    "side-effects.jsonl",
    "state.json",
];

struct Fixture {
    _directory: tempfile::TempDir,
    config: RuntimeConfig,
    workspace: PathBuf,
}

#[derive(Debug, PartialEq, Eq)]
struct Entry {
    path: PathBuf,
    device: u64,
    inode: u64,
    mode: u32,
    links: u64,
    bytes: Vec<u8>,
}

impl Fixture {
    fn new(protocol: &str) -> Self {
        fs::create_dir_all("/temp/steerbox").unwrap();
        let directory = tempfile::Builder::new()
            .prefix("markdown-preflight-cli-")
            .tempdir_in("/temp/steerbox")
            .unwrap();
        let workspace = directory.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("README.md"), b"# Synthetic fixture\n").unwrap();
        let config = RuntimeConfig::from_json_str(
            &serde_json::json!({
                "schema_version":1,
                "project_ref":directory.path().file_name().unwrap().to_str().unwrap(),
                "data_root":directory.path(),
                "model_profiles":[{
                    "model_id":"fixture-model",
                    "provider":if protocol == "anthropic-messages" {"anthropic"} else {"fixture"},
                    "endpoint_protocol":protocol,
                    "endpoint":"https://synthetic-hidden-endpoint.example.test/v1",
                    "auth_ref":"env:SYNTHETIC_MARKDOWN_PREFLIGHT_NOT_CONFIGURED",
                    "capabilities":["text"]
                }]
            })
            .to_string(),
        )
        .unwrap();
        config.write_json(config.config_path()).unwrap();
        fs::create_dir(config.events_path().parent().unwrap()).unwrap();
        Self {
            _directory: directory,
            config,
            workspace,
        }
    }

    fn args(&self) -> Vec<String> {
        vec![
            "loop".into(),
            "preflight-markdown".into(),
            self.config.config_path().display().to_string(),
            "project".into(),
            "goal".into(),
            "loop".into(),
            "task".into(),
            "fixture-model".into(),
            "synthetic-hidden-objective".into(),
            "synthetic-hidden-observation".into(),
            "--workspace".into(),
            self.workspace.display().to_string(),
            "--path".into(),
            "README.md".into(),
        ]
    }

    fn inventory(&self) -> Vec<Entry> {
        fn visit(path: PathBuf, entries: &mut Vec<Entry>) {
            let metadata = fs::symlink_metadata(&path).unwrap();
            let bytes = if metadata.is_file() {
                fs::read(&path).unwrap()
            } else if metadata.file_type().is_symlink() {
                fs::read_link(&path)
                    .unwrap()
                    .as_os_str()
                    .as_encoded_bytes()
                    .to_vec()
            } else {
                Vec::new()
            };
            if metadata.is_dir() {
                let mut children: Vec<_> = fs::read_dir(&path)
                    .unwrap()
                    .map(|child| child.unwrap().path())
                    .collect();
                children.sort();
                for child in children {
                    visit(child, entries);
                }
            }
            entries.push(Entry {
                path,
                device: metadata.dev(),
                inode: metadata.ino(),
                mode: metadata.mode(),
                links: metadata.nlink(),
                bytes,
            });
        }
        let mut entries = Vec::new();
        visit(self.config.data_root.clone(), &mut entries);
        entries
    }

    fn invoke(&self, args: Vec<String>) -> std::process::Output {
        let before = self.inventory();
        let output = Command::new(env!("CARGO_BIN_EXE_steerbox"))
            .args(args)
            .env_remove("SYNTHETIC_MARKDOWN_PREFLIGHT_NOT_CONFIGURED")
            .output()
            .unwrap();
        assert_eq!(self.inventory(), before, "preflight changed fixture files");
        for text in [&output.stdout, &output.stderr] {
            let text = String::from_utf8_lossy(text);
            for marker in [
                "synthetic-hidden-objective",
                "synthetic-hidden-observation",
                "synthetic-hidden-endpoint",
                "SYNTHETIC_MARKDOWN_PREFLIGHT_NOT_CONFIGURED",
                "untrusted-sensitive-value",
            ] {
                assert!(!text.contains(marker), "unexpected output: {text}");
            }
            assert!(!text.contains(self.config.data_root.to_str().unwrap()));
        }
        output
    }

    fn reject(&self, args: Vec<String>, prefix: &str) {
        let output = self.invoke(args);
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.starts_with(prefix), "{stderr}");
    }

    fn pass(&self, args: Vec<String>) {
        let output = self.invoke(args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(String::from_utf8(output.stdout).unwrap(), SUCCESS);
        assert!(output.stderr.is_empty());
    }
}

#[test]
fn markdown_preflight_accepts_both_protocols_without_resolving_credentials_or_writing() {
    for protocol in [OPENAI_COMPATIBLE_CHAT_PROTOCOL, "anthropic-messages"] {
        let fixture = Fixture::new(protocol);
        fixture.pass(fixture.args());
    }
}

#[test]
fn markdown_preflight_accepts_interleaved_workspace_and_path_flags() {
    let fixture = Fixture::new(OPENAI_COMPATIBLE_CHAT_PROTOCOL);
    fs::write(fixture.workspace.join("second.md"), "synthetic\n").unwrap();
    let mut args = fixture.args();
    args.truncate(10);
    args.extend([
        "--path".into(),
        "README.md".into(),
        "--workspace".into(),
        fixture.workspace.display().to_string(),
        "--path".into(),
        "second.md".into(),
    ]);
    fixture.pass(args);
}

#[test]
fn markdown_preflight_does_not_parse_workspace_contents_or_existing_bad_history() {
    let fixture = Fixture::new(OPENAI_COMPATIBLE_CHAT_PROTOCOL);
    fs::write(fixture.workspace.join("README.md"), [0xff, 0x00, 0xfe]).unwrap();
    for filename in STORES {
        fs::write(
            fixture
                .config
                .events_path()
                .parent()
                .unwrap()
                .join(filename),
            b"not-json\xff\n",
        )
        .unwrap();
    }
    fixture.pass(fixture.args());
}

#[test]
fn markdown_preflight_rejects_flags_before_loading_missing_config() {
    let fixture = Fixture::new(OPENAI_COMPATIBLE_CHAT_PROTOCOL);
    for flags in [
        vec![],
        vec!["--workspace"],
        vec!["--workspace", "relative", "--path", "README.md"],
        vec!["--workspace", "/tmp"],
        vec![
            "--workspace",
            "/tmp",
            "--workspace",
            "/tmp",
            "--path",
            "README.md",
        ],
        vec![
            "--workspace",
            "/tmp",
            "--path",
            "README.md",
            "--path",
            "README.md",
        ],
        vec![
            "--workspace",
            "/tmp",
            "--path",
            "README.md",
            "--approved",
            "true",
        ],
        vec![
            "--workspace",
            "/tmp",
            "--path",
            "README.md",
            "--credential-source",
            "env",
        ],
        vec![
            "--workspace",
            "/tmp",
            "--path",
            "README.md",
            "--max-iterations",
            "1",
        ],
        vec![
            "--workspace",
            "/tmp",
            "--path",
            "README.md",
            "--untrusted-sensitive-value",
            "untrusted-sensitive-value",
        ],
    ] {
        let mut args = fixture.args();
        args.truncate(10);
        args[2] = "/missing/config-untrusted-sensitive-value.json".into();
        args.extend(flags.into_iter().map(str::to_owned));
        fixture.reject(args, "steerbox: invalid preflight-markdown arguments");
    }
    for length in 0..8 {
        let mut args = fixture.args();
        args.truncate(2 + length);
        fixture.reject(args, "steerbox: invalid preflight-markdown arguments");
    }
}

#[test]
fn markdown_preflight_rejects_unsafe_relative_paths_before_loading_config() {
    let fixture = Fixture::new(OPENAI_COMPATIBLE_CHAT_PROTOCOL);
    for path in [
        "",
        "../README.md",
        "/README.md",
        "./README.md",
        "dir//README.md",
        "dir/../README.md",
        "dir\\README.md",
        "bad\nREADME.md",
        "README.txt",
        "--untrusted-sensitive-value.md",
    ] {
        let mut args = fixture.args();
        args[2] = "/missing/config.json".into();
        args[13] = path.into();
        fixture.reject(args, "steerbox: invalid preflight-markdown arguments");
    }
}

#[test]
fn markdown_preflight_sanitizes_config_and_profile_failures() {
    let fixture = Fixture::new(OPENAI_COMPATIBLE_CHAT_PROTOCOL);
    let mut args = fixture.args();
    args[2] = "/missing/untrusted-sensitive-value.json".into();
    fixture.reject(args, "steerbox: invalid preflight-markdown configuration");
    let mut args = fixture.args();
    args[7] = "untrusted-sensitive-value".into();
    fixture.reject(
        args,
        "steerbox: preflight-markdown scope or runtime check failed",
    );
    fs::write(
        fixture.config.config_path(),
        "{\"untrusted-sensitive-value\":bad-json",
    )
    .unwrap();
    fixture.reject(
        fixture.args(),
        "steerbox: invalid preflight-markdown configuration",
    );
}

#[test]
fn markdown_preflight_requires_existing_runtime_parent_without_creating_it() {
    let fixture = Fixture::new(OPENAI_COMPATIBLE_CHAT_PROTOCOL);
    fs::remove_dir(fixture.config.events_path().parent().unwrap()).unwrap();
    fixture.reject(
        fixture.args(),
        "steerbox: preflight-markdown scope or runtime check failed",
    );
    assert!(!fixture.config.events_path().parent().unwrap().exists());
}

#[test]
fn markdown_preflight_sanitizes_unknown_config_field_and_invalid_opaque_reference() {
    for unknown_field in [true, false] {
        let fixture = Fixture::new(OPENAI_COMPATIBLE_CHAT_PROTOCOL);
        let mut value = serde_json::to_value(&fixture.config).unwrap();
        if unknown_field {
            value["untrusted-sensitive-value"] = serde_json::json!(true);
        } else {
            value["model_profiles"][0]["auth_ref"] =
                serde_json::json!("env:untrusted-sensitive-value=invalid");
        }
        fs::write(fixture.config.config_path(), value.to_string()).unwrap();
        fixture.reject(
            fixture.args(),
            "steerbox: invalid preflight-markdown configuration",
        );
    }
}

#[test]
fn markdown_preflight_rejects_all_unsafe_store_destinations_without_writes() {
    use std::os::unix::fs::symlink;
    for filename in STORES {
        for kind in ["directory", "symlink", "hardlink"] {
            let fixture = Fixture::new(OPENAI_COMPATIBLE_CHAT_PROTOCOL);
            let target = fixture
                .config
                .events_path()
                .parent()
                .unwrap()
                .join(filename);
            let original = fixture.config.data_root.join("protected.md");
            fs::write(&original, "protected synthetic fixture\n").unwrap();
            match kind {
                "directory" => fs::create_dir(&target).unwrap(),
                "symlink" => symlink(&original, &target).unwrap(),
                "hardlink" => fs::hard_link(&original, &target).unwrap(),
                _ => unreachable!(),
            }
            fixture.reject(
                fixture.args(),
                "steerbox: preflight-markdown scope or runtime check failed",
            );
        }
    }
}

#[test]
fn markdown_preflight_rejects_store_alias_without_parsing_existing_bytes() {
    let fixture = Fixture::new(OPENAI_COMPATIBLE_CHAT_PROTOCOL);
    fs::write(fixture.config.events_path(), "not-json\n").unwrap();
    fs::hard_link(
        fixture.config.events_path(),
        fixture.config.model_calls_path(),
    )
    .unwrap();
    fixture.reject(
        fixture.args(),
        "steerbox: preflight-markdown scope or runtime check failed",
    );
}

#[test]
fn markdown_preflight_rejects_symlink_runtime_parent_without_creating_any_files() {
    use std::os::unix::fs::symlink;
    let fixture = Fixture::new(OPENAI_COMPATIBLE_CHAT_PROTOCOL);
    let runtime = fixture.config.events_path().parent().unwrap().to_owned();
    fs::remove_dir(&runtime).unwrap();
    let alternate = fixture.config.data_root.join("alternate");
    fs::create_dir(&alternate).unwrap();
    symlink(alternate, &runtime).unwrap();
    fixture.reject(
        fixture.args(),
        "steerbox: preflight-markdown scope or runtime check failed",
    );
}

#[test]
fn markdown_preflight_rejects_symlink_workspace_root() {
    use std::os::unix::fs::symlink;
    let fixture = Fixture::new(OPENAI_COMPATIBLE_CHAT_PROTOCOL);
    let alias = fixture.config.data_root.join("workspace-alias");
    symlink(&fixture.workspace, &alias).unwrap();
    let mut args = fixture.args();
    args[11] = alias.display().to_string();
    fixture.reject(
        args,
        "steerbox: preflight-markdown scope or runtime check failed",
    );
}

#[test]
fn markdown_preflight_rejects_missing_directory_symlink_and_hardlink_scope() {
    use std::os::unix::fs::symlink;
    for kind in [
        "missing",
        "directory",
        "symlink",
        "hardlink",
        "symlink-parent",
    ] {
        let fixture = Fixture::new(OPENAI_COMPATIBLE_CHAT_PROTOCOL);
        let mut args = fixture.args();
        args[13] = "other.md".into();
        let target = fixture.workspace.join("other.md");
        match kind {
            "missing" => (),
            "directory" => fs::create_dir(&target).unwrap(),
            "symlink" => symlink(fixture.workspace.join("README.md"), target).unwrap(),
            "hardlink" => fs::hard_link(fixture.workspace.join("README.md"), target).unwrap(),
            "symlink-parent" => {
                symlink(&fixture.workspace, fixture.workspace.join("alias")).unwrap();
                args[13] = "alias/README.md".into();
            }
            _ => unreachable!(),
        }
        fixture.reject(
            args,
            "steerbox: preflight-markdown scope or runtime check failed",
        );
    }
}

#[test]
fn markdown_preflight_rejects_both_runtime_workspace_nesting_directions_and_equality() {
    for relation in [
        "same",
        "runtime-inside-workspace",
        "workspace-inside-runtime",
    ] {
        let fixture = Fixture::new(OPENAI_COMPATIBLE_CHAT_PROTOCOL);
        let runtime = fixture.config.events_path().parent().unwrap().to_owned();
        let workspace = match relation {
            "same" => runtime,
            "runtime-inside-workspace" => fixture.config.data_root.clone(),
            "workspace-inside-runtime" => {
                let child = runtime.join("workspace");
                fs::create_dir(&child).unwrap();
                child
            }
            _ => unreachable!(),
        };
        fs::write(workspace.join("README.md"), "synthetic\n").unwrap();
        let mut args = fixture.args();
        args[11] = workspace.display().to_string();
        fixture.reject(
            args,
            "steerbox: preflight-markdown scope or runtime check failed",
        );
    }
}

#[test]
fn markdown_preflight_accepts_sibling_prefix_and_unicode_space_path() {
    let fixture = Fixture::new(OPENAI_COMPATIBLE_CHAT_PROTOCOL);
    let workspace = fixture.config.data_root.join(".steerbox-other");
    fs::create_dir(&workspace).unwrap();
    fs::write(workspace.join("说明 文档.markdown"), "synthetic\n").unwrap();
    let mut args = fixture.args();
    args[11] = workspace.display().to_string();
    args[13] = "说明 文档.markdown".into();
    fixture.pass(args);
}

#[test]
fn markdown_preflight_accepts_256_paths_and_rejects_257_before_config_io() {
    let fixture = Fixture::new(OPENAI_COMPATIBLE_CHAT_PROTOCOL);
    let mut args = fixture.args();
    args.truncate(12);
    for index in 0..256 {
        let path = format!("file-{index}.md");
        fs::write(fixture.workspace.join(&path), "synthetic\n").unwrap();
        args.extend(["--path".into(), path]);
    }
    fixture.pass(args.clone());
    args[2] = "/missing/config.json".into();
    args.extend(["--path".into(), "file-256.md".into()]);
    fixture.reject(args, "steerbox: invalid preflight-markdown arguments");
}

#[test]
fn markdown_execution_requires_scope_authorization_before_configuration_io() {
    let fixture = Fixture::new(OPENAI_COMPATIBLE_CHAT_PROTOCOL);
    let mut args = fixture.args();
    args[1] = "provider-markdown".into();
    args[2] = "/missing/untrusted-sensitive-value.json".into();
    fixture.reject(
        args.clone(),
        "steerbox: invalid provider-markdown arguments",
    );
    for flags in [
        vec!["--authorize-markdown"],
        vec!["--authorize-markdown", "always"],
        vec![
            "--authorize-markdown",
            "once",
            "--authorize-markdown",
            "once",
        ],
        vec!["--authorize-markdown", "once", "--approved", "true"],
        vec!["--authorize-markdown", "once", "--max-iterations", "2"],
        vec![
            "--authorize-markdown",
            "once",
            "--credential-source",
            "file",
        ],
        vec![
            "--authorize-markdown",
            "once",
            "--credential-source",
            "env",
            "--credential-source",
            "env",
        ],
    ] {
        let mut invalid = args.clone();
        invalid.extend(flags.into_iter().map(str::to_owned));
        fixture.reject(invalid, "steerbox: invalid provider-markdown arguments");
    }
}

#[test]
fn markdown_preflight_checks_draft_model_without_writing() {
    const INVALID: &str = "steerbox: invalid preflight-markdown arguments";
    const SCOPE: &str = "steerbox: preflight-markdown scope or runtime check failed";
    let mut fixture = Fixture::new(OPENAI_COMPATIBLE_CHAT_PROTOCOL);
    let mut alternate = fixture.config.model_profiles[0].clone();
    alternate.model_id = "alternate-model".into();
    fixture.config.model_profiles.push(alternate);
    fixture.config.reported_token_limit = Some(100);
    fixture
        .config
        .write_json(fixture.config.config_path())
        .unwrap();

    let mut args = fixture.args();
    args.extend(["--check-draft-model".into(), "alternate-model".into()]);
    let output = fixture.invoke(args.clone());
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!("{} draft_model=checked\n", SUCCESS.trim_end())
    );

    let mut single = fixture.args();
    single[5] = "step-2".into();
    fixture.pass(single);
    for id in ["step-1", "step-2"] {
        let mut conflict = args.clone();
        conflict[5] = id.into();
        fixture.reject(conflict, SCOPE);
    }

    for model in ["fixture-model", "unknown-model"] {
        let mut invalid = fixture.args();
        invalid.extend(["--check-draft-model".into(), model.into()]);
        fixture.reject(invalid, SCOPE);
    }

    let mut duplicate = args.clone();
    duplicate.extend(["--check-draft-model".into(), "alternate-model".into()]);
    fixture.reject(duplicate, INVALID);

    fs::write(fixture.workspace.join("second.md"), "synthetic\n").unwrap();
    let mut multiple = args.clone();
    multiple.extend(["--path".into(), "second.md".into()]);
    fixture.reject(multiple, INVALID);

    let mut execute = args.clone();
    execute[1] = "provider-markdown".into();
    execute.extend(["--authorize-markdown".into(), "once".into()]);
    fixture.reject(execute, "steerbox: invalid provider-markdown arguments");

    fixture.config.reported_token_limit = None;
    fixture
        .config
        .write_json(fixture.config.config_path())
        .unwrap();
    fixture.reject(args, SCOPE);
}

#[test]
fn draft_correction_model_rejects_invalid_requests_before_opening_stores() {
    const INVALID: &str = "steerbox: invalid provider-markdown arguments";
    const SCOPE: &str = "steerbox: provider-markdown scope or runtime check failed";
    let mut fixture = Fixture::new(OPENAI_COMPATIBLE_CHAT_PROTOCOL);
    let mut alternate = fixture.config.model_profiles[0].clone();
    alternate.model_id = "alternate-model".into();
    fixture.config.model_profiles.push(alternate);
    fixture.config.reported_token_limit = Some(100);
    fixture
        .config
        .write_json(fixture.config.config_path())
        .unwrap();

    let mut args = fixture.args();
    args[1] = "provider-markdown".into();
    args.extend([
        "--authorize-markdown".into(),
        "once".into(),
        "--authorize-source-sha256".into(),
        // SHA-256 of the fixture's "# Synthetic fixture\n".
        "8b18b138903d33c477eaba8b7f2c2a2ac82d76707b52e562983a6367b6ec3b0a".into(),
        "--draft-correction-model".into(),
        "alternate-model".into(),
    ]);
    fixture.reject(args.clone(), INVALID);

    args.extend(["--authorize-draft-correction".into(), "once".into()]);
    for id in ["step-1", "step-2"] {
        let mut conflict = args.clone();
        conflict[5] = id.into();
        fixture.reject(conflict, SCOPE);
    }
    let mut duplicate = args.clone();
    duplicate.extend(["--draft-correction-model".into(), "alternate-model".into()]);
    fixture.reject(duplicate, INVALID);

    for model in ["fixture-model", "unknown-model"] {
        let mut invalid = args.clone();
        let index = invalid
            .iter()
            .position(|arg| arg == "alternate-model")
            .unwrap();
        invalid[index] = model.into();
        fixture.reject(invalid, SCOPE);
    }

    fixture.config.reported_token_limit = None;
    fixture
        .config
        .write_json(fixture.config.config_path())
        .unwrap();
    fixture.reject(args, SCOPE);
}

#[test]
fn markdown_execution_rejects_bad_runtime_before_opening_stores() {
    let fixture = Fixture::new(OPENAI_COMPATIBLE_CHAT_PROTOCOL);
    let mut args = fixture.args();
    args[1] = "provider-markdown".into();
    args.extend(["--authorize-markdown".into(), "once".into()]);
    fs::create_dir(fixture.config.state_path()).unwrap();
    fixture.reject(
        args,
        "steerbox: provider-markdown scope or runtime check failed",
    );
}

#[test]
fn markdown_execution_sanitizes_configuration_failure_without_writes() {
    let fixture = Fixture::new(OPENAI_COMPATIBLE_CHAT_PROTOCOL);
    let mut args = fixture.args();
    args[1] = "provider-markdown".into();
    args[2] = "/missing/untrusted-sensitive-value.json".into();
    args.extend(["--authorize-markdown".into(), "once".into()]);
    fixture.reject(args, "steerbox: invalid provider-markdown configuration");
}

#[test]
fn markdown_preflight_never_accepts_execution_authorization() {
    let fixture = Fixture::new(OPENAI_COMPATIBLE_CHAT_PROTOCOL);
    let mut args = fixture.args();
    args[2] = "/missing/config.json".into();
    args.extend(["--authorize-markdown".into(), "once".into()]);
    fixture.reject(args, "steerbox: invalid preflight-markdown arguments");
}

#[test]
fn markdown_execution_rechecks_all_destinations_and_workspace_runtime_separation() {
    use std::os::unix::fs::symlink;
    for filename in STORES {
        for kind in ["directory", "symlink", "hardlink"] {
            let fixture = Fixture::new(OPENAI_COMPATIBLE_CHAT_PROTOCOL);
            let target = fixture
                .config
                .events_path()
                .parent()
                .unwrap()
                .join(filename);
            let protected = fixture.config.data_root.join("protected.md");
            fs::write(&protected, "protected synthetic content\n").unwrap();
            match kind {
                "directory" => fs::create_dir(&target).unwrap(),
                "symlink" => symlink(&protected, &target).unwrap(),
                "hardlink" => fs::hard_link(&protected, &target).unwrap(),
                _ => unreachable!(),
            }
            let mut args = fixture.args();
            args[1] = "provider-markdown".into();
            args.extend(["--authorize-markdown".into(), "once".into()]);
            fixture.reject(
                args,
                "steerbox: provider-markdown scope or runtime check failed",
            );
        }
    }
    for relation in [
        "same",
        "runtime-inside-workspace",
        "workspace-inside-runtime",
    ] {
        let fixture = Fixture::new(OPENAI_COMPATIBLE_CHAT_PROTOCOL);
        let runtime = fixture.config.events_path().parent().unwrap().to_owned();
        let workspace = match relation {
            "same" => runtime,
            "runtime-inside-workspace" => fixture.config.data_root.clone(),
            "workspace-inside-runtime" => {
                let child = runtime.join("workspace");
                fs::create_dir(&child).unwrap();
                child
            }
            _ => unreachable!(),
        };
        fs::write(workspace.join("README.md"), "synthetic\n").unwrap();
        let mut args = fixture.args();
        args[1] = "provider-markdown".into();
        args[11] = workspace.display().to_string();
        args.extend(["--authorize-markdown".into(), "once".into()]);
        fixture.reject(
            args,
            "steerbox: provider-markdown scope or runtime check failed",
        );
    }
}

const APPEND_MARKER: &str = "synthetic-private-append-source-92b7";

fn append_fixture() -> (Fixture, Vec<String>) {
    let mut fixture = Fixture::new(OPENAI_COMPATIBLE_CHAT_PROTOCOL);
    // Keep even a parser regression behind a zero budget and a loopback-only endpoint.
    fixture.config.reported_token_limit = Some(0);
    fixture.config.model_profiles[0].endpoint = "https://127.0.0.1:1/v1".into();
    fixture
        .config
        .write_json(fixture.config.config_path())
        .unwrap();
    fs::write(fixture.workspace.join("README.md"), APPEND_MARKER).unwrap();
    let mut args = fixture.args();
    args[1] = "provider-markdown".into();
    (fixture, args)
}

fn reject_append(args: &[String], error: &str) -> std::process::Output {
    let output = Command::new(env!("CARGO_BIN_EXE_steerbox"))
        .env_clear()
        .args(args)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    for stream in [&output.stdout, &output.stderr] {
        assert!(!String::from_utf8_lossy(stream).contains(APPEND_MARKER));
    }
    assert!(String::from_utf8_lossy(&output.stderr).starts_with(error));
    output
}

#[test]
fn markdown_append_rejects_invalid_arguments_without_writes() {
    let (fixture, base) = append_fixture();
    let before = fixture.inventory();
    let mut authorized = base.clone();
    authorized.extend(["--authorize-markdown".into(), "once".into()]);
    let mut append = authorized.clone();
    append.extend(["--append-only".into(), "once".into()]);
    let digest = "a".repeat(64);
    for (prefix, flags) in [
        (&base, vec!["--append-only", "once"]),
        (&authorized, vec!["--append-only"]),
        (&authorized, vec!["--append-only", "always"]),
        (&append, vec!["--append-only", "once"]),
        (&append, vec!["--path", "OTHER.md"]),
        (&append, vec!["--authorize-source-sha256", digest.as_str()]),
        (&append, vec!["--authorize-feedback", "once"]),
        (&append, vec!["--authorize-snapshot", "once"]),
        (&append, vec!["--authorize-draft-correction", "once"]),
    ] {
        let mut args = prefix.clone();
        args.extend(flags.into_iter().map(str::to_owned));
        let output = reject_append(&args, "steerbox: invalid provider-markdown arguments");
        assert!(output.stdout.is_empty());
        assert!(
            fixture.inventory() == before,
            "invalid arguments changed files"
        );
    }
}

#[test]
fn markdown_append_zero_budget_fails_before_model_or_workspace_activity() {
    let (fixture, mut args) = append_fixture();
    args.extend(["--authorize-markdown", "once", "--append-only", "once"].map(String::from));
    let workspace = || {
        fixture
            .inventory()
            .into_iter()
            .filter(|entry| entry.path.starts_with(&fixture.workspace))
            .collect::<Vec<_>>()
    };
    let before = workspace();
    let output = reject_append(&args, "steerbox: provider-markdown execution failed;");
    assert_eq!(String::from_utf8_lossy(&output.stderr).lines().count(), 1);
    assert!(!String::from_utf8_lossy(&output.stdout).contains("decision="));
    assert!(workspace() == before, "zero budget changed the workspace");

    // A failed loop may persist metadata, but not a call, checkpoint or source body.
    let events = fs::read_to_string(fixture.config.events_path()).unwrap();
    let kinds: Vec<_> = events
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .map(|event| event["event_type"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        kinds,
        [
            "task_run_started",
            "attempt_started",
            "loop_started",
            "loop_failed",
            "attempt_finished",
            "task_run_failed"
        ]
    );
    assert!(fixture.config.state_path().is_file());
    let state = steerbox::state_store::StateStore::load(fixture.config.state_path()).unwrap();
    let task = state.task_run("task").unwrap();
    assert_eq!(task.status, steerbox::domain::TaskRunStatus::Failed);
    assert_eq!(task.budget.model_calls_used, 0);
    assert_eq!(task.budget.tool_calls_used, 0);
    let tokens = task.reported_token_budget().unwrap();
    assert_eq!(tokens.limit(), 0);
    assert!(tokens.records().is_empty());
    let runtime = fixture.config.data_root.join(".steerbox");
    for entry in fixture.inventory() {
        if entry.path.starts_with(&runtime) {
            assert!(!String::from_utf8_lossy(&entry.bytes).contains(APPEND_MARKER));
        }
    }
    for name in [
        "model-calls.jsonl",
        "model-calls.failures.jsonl",
        "tool-calls.jsonl",
        "checkpoints.jsonl",
        "side-effects.jsonl",
    ] {
        let path = runtime.join(name);
        assert!(
            !path.try_exists().unwrap() || fs::read(path).unwrap().is_empty(),
            "{name}"
        );
    }
}

#[test]
fn markdown_execution_default_credentials_fail_closed_with_safe_lifecycle_only() {
    for protocol in [OPENAI_COMPATIBLE_CHAT_PROTOCOL, "anthropic-messages"] {
        let fixture = Fixture::new(protocol);
        let original = fs::read(fixture.workspace.join("README.md")).unwrap();
        let mut args = fixture.args();
        args[1] = "provider-markdown".into();
        args.extend(["--authorize-markdown".into(), "once".into()]);
        let output = Command::new(env!("CARGO_BIN_EXE_steerbox"))
            .args(args)
            .env_remove("SYNTHETIC_MARKDOWN_PREFLIGHT_NOT_CONFIGURED")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.starts_with("steerbox: provider-markdown execution failed; audit or workspace may have changed; no automatic rollback\n"), "{stderr}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(!stdout.contains("decision="));
        for line in stdout.lines() {
            let fields: Vec<_> = line.split_whitespace().collect();
            assert_eq!(fields.len(), 3, "{line}");
            assert_eq!(fields[1], "bounded-markdown");
            assert!(["step", "tool", "model", "action", "loop"].contains(&fields[0]));
            assert!([
                "started",
                "progress",
                "completed",
                "failed",
                "paused",
                "resumed",
                "cancelled"
            ]
            .contains(&fields[2]));
        }
        assert_eq!(
            fs::read(fixture.workspace.join("README.md")).unwrap(),
            original
        );
        assert!(fixture.config.state_path().is_file());
        for marker in [
            "synthetic-hidden",
            "SYNTHETIC_MARKDOWN_PREFLIGHT_NOT_CONFIGURED",
            "untrusted-sensitive-value",
        ] {
            assert!(!stdout.contains(marker));
            assert!(!stderr.contains(marker));
        }
    }
}
