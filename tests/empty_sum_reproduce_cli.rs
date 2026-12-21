#![cfg(unix)]

#[path = "empty_sum_reproduce/execution.rs"]
mod execution;

use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use steerbox::{
    approval_contract::{ApprovalScope, ApprovalStatus, ApprovalStore},
    runtime_config::RuntimeConfig,
};

const PREFLIGHT: &str = "preflight-empty-sum";
const REQUEST: &str = "request-empty-sum-build";
const DECIDE: &str = "decide-empty-sum-build";
const REPRODUCE: &str = "--reproduce";
const TASK: &str = "sum-original";
const VERIFY: &str = "sum-verify";
const ORIGINAL: &str = "sha256:b4e2df7be1472b3ae67c4c13c781df7d861cd77de9e363a22715222f84f40ed5";
const INPUTS: [(&str, &str); 3] = [
    (
        "src/totals.rs",
        include_str!("../docs/fixtures/empty-sum-v1/src/totals.rs"),
    ),
    (
        "src/lib.rs",
        include_str!("../docs/fixtures/empty-sum-v1/src/lib.rs"),
    ),
    (
        "checks.rs",
        include_str!("../docs/fixtures/empty-sum-v1/checks.rs"),
    ),
];

fn workspace() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("src")).unwrap();
    for (path, text) in INPUTS {
        fs::write(dir.path().join(path), text).unwrap();
    }
    dir
}

fn snapshot(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(root).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if entry.file_type().unwrap().is_dir() {
            files.extend(snapshot(&path));
            files.insert(path, None);
        } else {
            assert!(entry.file_type().unwrap().is_file());
            files.insert(path.clone(), Some(fs::read(path).unwrap()));
        }
    }
    files
}

fn cli(cwd: &Path) -> Command {
    let installed = std::env::var_os("STEERBOX_TEST_INSTALLED_BIN").map(PathBuf::from);
    if let Some(path) = &installed {
        use std::os::unix::fs::PermissionsExt;
        assert!(path.is_absolute());
        let meta = fs::symlink_metadata(path).unwrap();
        assert!(meta.is_file() && meta.permissions().mode() & 0o111 != 0);
    }
    let mut command = Command::new(
        installed
            .as_deref()
            .unwrap_or(Path::new(env!("CARGO_BIN_EXE_steerbox"))),
    );
    command.env_clear().current_dir(cwd).stdin(Stdio::null());
    command
}

struct Fixture {
    project: tempfile::TempDir,
    work: tempfile::TempDir,
    config: RuntimeConfig,
}

impl Fixture {
    fn new() -> Self {
        fs::create_dir_all("/temp/steerbox").unwrap();
        let project = tempfile::Builder::new()
            .prefix("sum-reproduce-")
            .tempdir_in("/temp/steerbox")
            .unwrap();
        let name = project.path().file_name().unwrap().to_str().unwrap();
        let init = cli(project.path()).args(["init", name]).output().unwrap();
        assert!(init.status.success());
        let config = RuntimeConfig::default_for_project(name).unwrap();
        assert!(config.config_path().is_file());
        assert!(!config.approvals_path().exists());
        Self {
            project,
            work: workspace(),
            config,
        }
    }

    fn command(&self, stage: &str, flags: &[&str], task: &str, root: &Path) -> Command {
        let mut cmd = cli(self.work.path());
        cmd.args(["dev", stage])
            .args(flags)
            .arg(self.config.config_path())
            .arg(task)
            .arg(root);
        cmd
    }

    fn reproduce(&self, stage: &str) -> Command {
        self.command(stage, &[REPRODUCE], TASK, self.work.path())
    }

    fn refused(&self, cmd: &mut Command) {
        let roots = [self.project.path(), self.work.path()];
        let before = roots.map(snapshot);
        let output = cmd.output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{cmd:?}");
        assert!(output.stdout.is_empty(), "{cmd:?}");
        assert!(
            roots.map(snapshot) == before,
            "refusal wrote files: {cmd:?}"
        );
    }

    fn success(&self, stage: &str, args: &[&str], status: &str) -> Value {
        let before = snapshot(self.work.path());
        let output = self.reproduce(stage).args(args).output().unwrap();
        assert!(output.status.success(), "{stage}: {:?}", output.status);
        assert_eq!(snapshot(self.work.path()), before);
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["status"], status);
        for field in ["build_run", "tests_run", "tests_authorized"] {
            assert_eq!(report[field], false, "{stage}: {field}");
        }
        report
    }

    fn preflight(&self) -> String {
        let before = snapshot(self.project.path());
        let report = self.success(PREFLIGHT, &[], "ready_for_approval");
        assert_eq!(snapshot(self.project.path()), before);
        assert_eq!(report["build_authorized"], false);
        assert_eq!(report["isolation"], "not_checked");
        let intent = &report["build_intent"];
        assert_eq!(intent["schema"], "empty-sum-v1:reproduce:1");
        assert_eq!(intent["project_id"], self.config.project_ref);
        assert_eq!(intent["reproduction_key"], TASK);
        assert!(intent.get("task_run_id").is_none());
        assert_eq!(intent["path"], "src/totals.rs");
        assert_eq!(intent["source_sha256"], ORIGINAL);
        let hash = Sha256::digest(serde_json::to_vec(intent).unwrap());
        let expected = format!("sha256:{hash:x}");
        assert_eq!(report["build_intent_sha256"], expected);
        expected
    }
}

#[test]
fn fresh_project_preflights_without_publication_and_approves_only_the_build() {
    let f = Fixture::new();
    let hash = f.preflight();
    assert_eq!(f.preflight(), hash);
    f.refused(f.reproduce(DECIDE).args([VERIFY, &hash, "approve-once"]));
    let pending = f.success(REQUEST, &[VERIFY, &hash], "pending");
    assert_eq!(pending["build_intent_sha256"], hash);
    for flags in [&[][..], &["--baseline"][..]] {
        f.refused(&mut f.command(PREFLIGHT, flags, TASK, f.work.path()));
        f.refused(
            f.command(REQUEST, flags, TASK, f.work.path())
                .args([VERIFY, &hash]),
        );
        f.refused(f.command(DECIDE, flags, TASK, f.work.path()).args([
            VERIFY,
            &hash,
            "approve-once",
        ]));
    }
    let approved = f.success(DECIDE, &[VERIFY, &hash, "approve-once"], "approved");
    assert_eq!(
        approved["approval_request_id"],
        pending["approval_request_id"]
    );
    assert_eq!(approved["build_intent_sha256"], hash);
    let records = ApprovalStore::inspect(f.config.approvals_path()).unwrap();
    assert_eq!(records.len(), 1);
    let grant = &records[0];
    assert_eq!(grant.status, ApprovalStatus::Approved);
    assert_eq!(grant.scope, Some(ApprovalScope::Once));
    assert_eq!(grant.request.request_id, approved["approval_request_id"]);
    assert_eq!(grant.request.task_run_id, format!("verify-{VERIFY}"));
    assert_eq!(grant.request.tool_id, "build_empty_sum_v1");
    assert_eq!(
        grant.request.capability,
        format!("empty-sum-reproduce-build-v1:{hash}")
    );
}

#[test]
fn restoring_original_bytes_after_publication_cannot_reopen_reproduction() {
    let f = Fixture::new();
    let hash = f.preflight();
    f.success(REQUEST, &[VERIFY, &hash], "pending");
    steerbox::loop_controller::source_patch::apply_once(
        &f.config.config_path(),
        "prior",
        f.work.path(),
        "src/totals.rs",
        ORIGINAL,
        "sha256:23d9eca3ea10366e65e07ccca7ffa419619c4cebe859797e45813f93a13b3b65",
        br#"{"expected":"pub fn sum","replacement":"// comment only\npub fn sum"}"#.as_slice(),
    )
    .unwrap();
    fs::write(f.work.path().join("src/totals.rs"), INPUTS[0].1).unwrap();
    f.refused(&mut f.reproduce(PREFLIGHT));
    f.refused(f.reproduce(DECIDE).args([VERIFY, &hash, "approve-once"]));
    f.refused(&mut f.command(PREFLIGHT, &[REPRODUCE], "other", f.work.path()));
    let other = workspace();
    let output = f
        .command(PREFLIGHT, &[REPRODUCE], TASK, other.path())
        .output()
        .unwrap();
    assert!(output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_ne!(report["build_intent_sha256"], hash);
}

fn lock_path(f: &Fixture) -> PathBuf {
    let mut path = f.config.approvals_path().into_os_string();
    path.push(".lock");
    path.into()
}

#[test]
fn reproduction_does_not_recreate_partial_approval_history() {
    let f = Fixture::new();
    let hash = f.preflight();
    f.success(REQUEST, &[VERIFY, &hash], "pending");
    for file in [
        lock_path(&f),
        f.config.approvals_path(),
        f.config.events_path(),
    ] {
        let moved = file.with_extension("saved");
        fs::rename(&file, &moved).unwrap();
        f.refused(f.reproduce(DECIDE).args([VERIFY, &hash, "approve-once"]));
        f.refused(f.reproduce(REQUEST).args(["another", &hash]));
        fs::rename(moved, file).unwrap();
    }
}

#[test]
fn locked_or_malformed_history_prevents_changes() {
    let f = Fixture::new();
    let hash = f.preflight();
    f.success(REQUEST, &[VERIFY, &hash], "pending");
    let check = || {
        f.refused(f.reproduce(REQUEST).args(["another", &hash]));
        f.refused(f.reproduce(DECIDE).args([VERIFY, &hash, "approve-once"]));
    };
    for path in [f.config.events_path(), lock_path(&f)] {
        let file = fs::File::open(&path).unwrap();
        file.try_lock().unwrap();
        if path == f.config.events_path() {
            f.refused(&mut f.reproduce(PREFLIGHT));
        }
        check();
    }
    for path in [f.config.events_path(), f.config.approvals_path()] {
        let original = fs::read(&path).unwrap();
        fs::write(&path, b"{}\n").unwrap();
        if path == f.config.events_path() {
            f.refused(&mut f.reproduce(PREFLIGHT));
        }
        check();
        fs::write(path, original).unwrap();
    }
    f.success(DECIDE, &[VERIFY, &hash, "approve-once"], "approved");
}

#[test]
fn hardlinked_source_cannot_authorize_a_build() {
    let f = Fixture::new();
    let hash = f.preflight();
    fs::hard_link(
        f.work.path().join("src/totals.rs"),
        f.work.path().join("alias"),
    )
    .unwrap();
    f.refused(&mut f.reproduce(PREFLIGHT));
    f.refused(f.reproduce(REQUEST).args([VERIFY, &hash]));
}

#[test]
fn reproduction_refuses_out_of_scope_keys_workspaces_and_mismatched_approvals() {
    let f = Fixture::new();
    let hash = f.preflight();
    let root = f.work.path();
    let other = workspace();
    for key in ["../outside", "", &"a".repeat(65)] {
        f.refused(&mut f.command(PREFLIGHT, &[REPRODUCE], key, root));
    }
    f.refused(&mut f.command(PREFLIGHT, &[REPRODUCE], TASK, Path::new(".")));
    for key in [TASK, "../outside", &"b".repeat(65)] {
        f.refused(f.reproduce(REQUEST).args([key, &hash]));
    }
    f.refused(f.reproduce(REQUEST).args([VERIFY, ORIGINAL]));
    f.success(REQUEST, &[VERIFY, &hash], "pending");
    for (task, workspace) in [("other-task", root), (TASK, other.path())] {
        f.refused(f.command(DECIDE, &[REPRODUCE], task, workspace).args([
            VERIFY,
            &hash,
            "approve-once",
        ]));
    }
    f.refused(
        f.reproduce(DECIDE)
            .args(["other-key", &hash, "approve-once"]),
    );
    f.refused(f.reproduce(DECIDE).args([VERIFY, ORIGINAL, "approve-once"]));
    f.refused(f.reproduce(DECIDE).args([VERIFY, &hash, "approve-task"]));
    f.success(DECIDE, &[VERIFY, &hash, "reject"], "rejected");
}

#[test]
fn reproduction_rechecks_each_original_input_before_request_and_decision() {
    let f = Fixture::new();
    let hash = f.preflight();
    f.success(REQUEST, &[VERIFY, &hash], "pending");
    for (path, text) in INPUTS {
        let file = f.work.path().join(path);
        fs::write(&file, format!("{text}\n")).unwrap();
        f.refused(&mut f.reproduce(PREFLIGHT));
        f.refused(f.reproduce(REQUEST).args(["second-key", &hash]));
        f.refused(f.reproduce(DECIDE).args([VERIFY, &hash, "approve-once"]));
        fs::write(file, text).unwrap();
        assert_eq!(f.preflight(), hash);
    }
    f.success(DECIDE, &[VERIFY, &hash, "approve-once"], "approved");
}

#[test]
fn reproduction_refuses_identical_source_outside_the_workspace() {
    let f = Fixture::new();
    let hash = f.preflight();
    f.success(REQUEST, &[VERIFY, &hash], "pending");
    let outside = tempfile::tempdir().unwrap();
    let original = outside.path().join("totals.rs");
    let source = f.work.path().join("src/totals.rs");
    fs::rename(&source, &original).unwrap();
    std::os::unix::fs::symlink(&original, &source).unwrap();
    let before = snapshot(f.project.path());
    for (stage, args) in [
        (PREFLIGHT, &[][..]),
        (REQUEST, &["second-key", &hash]),
        (DECIDE, &[VERIFY, &hash, "approve-once"]),
    ] {
        let output = f.reproduce(stage).args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{stage}");
        assert!(output.stdout.is_empty());
        assert_eq!(fs::read_link(&source).unwrap(), original);
        assert_eq!(fs::read_to_string(&original).unwrap(), INPUTS[0].1);
        assert_eq!(snapshot(f.project.path()), before);
    }
}

#[test]
fn reproduce_flag_must_be_leading_and_exclusive_at_every_stage() {
    let f = Fixture::new();
    let hash = f.preflight();
    for stage in [PREFLIGHT, REQUEST, DECIDE] {
        if stage == DECIDE {
            f.success(REQUEST, &[VERIFY, &hash], "pending");
        }
        for flags in [
            &[REPRODUCE, "--baseline"][..],
            &["--baseline", REPRODUCE],
            &[REPRODUCE, REPRODUCE],
            &[],
        ] {
            let mut cmd = f.command(stage, flags, TASK, f.work.path());
            if stage != PREFLIGHT {
                cmd.args([VERIFY, &hash]);
            }
            if stage == DECIDE {
                cmd.arg("approve-once");
            }
            if flags.is_empty() {
                cmd.arg(REPRODUCE);
            }
            f.refused(&mut cmd);
        }
    }
}
