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

#[cfg(target_os = "linux")]
mod repair_request {
    use super::*;
    use serde_json::json;

    const INVALID: &str = "invalid fixed repair request arguments";
    const UNCONFIRMED: &str =
        "fixed repair request unconfirmed, inspect journals before any further action";

    struct Request {
        dir: tempfile::TempDir,
        args: Vec<String>,
    }

    impl Request {
        fn new() -> Self {
            // Never initialize a project, model profile, approval or proposal directory.
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let build = format!("{:x}", Sha256::digest(b"private-build"));
            let review = format!("sha256:{:x}", Sha256::digest(b"private-review"));
            let tariff = json!({
                "identity": {
                    "provider_id":"private-relay", "model_id":"private-model",
                    "endpoint_id":"foreground:private-model"
                },
                "price_revision":"private-tariff-v1",
                "max_input_tokens":400, "max_output_tokens":100,
                "input_nusd_per_token":2, "output_nusd_per_token":4,
                "cache_read_nusd_per_token":1, "cache_write_nusd_per_token":3,
                "max_cost_nusd":2000
            });
            let path = |name: &str| root.join(name).to_str().unwrap().to_owned();
            let args = vec![
                path("missing-project/config.json"),
                TASK.into(),
                path("private-workspace"),
                VERIFY.into(),
                format!("sha256:{build}"),
                "--proposal-dir".into(),
                path("private-proposal"),
                "--credential-source".into(),
                "env".into(),
                "--authorize-fee-once".into(),
                review,
                "--model-call-id".into(),
                format!("call-p13-{build}-repair-step-1"),
                "--confirmed-tariff-json".into(),
                tariff.to_string(),
                "--local-limit-nusd".into(),
                "1600".into(), // 400 * max(2, 1, 3) + 100 * 4, below the tariff ceiling.
                "--accept-unverified-input".into(),
                "once".into(),
                "--accept-actual-invoice".into(),
                "once".into(),
            ];
            Self { dir, args }
        }

        #[track_caller]
        fn refused(&self, args: &[String], expected: &str) {
            let root = self.dir.path();
            assert!(snapshot(root).is_empty());
            let output = cli(root)
                .args(["dev", "request-empty-sum-repair"])
                .args(args)
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(1));
            assert!(output.stdout.is_empty());
            assert_eq!(output.stderr, format!("steerbox: {expected}\n").as_bytes());
            assert!(snapshot(root).is_empty());
        }

        #[track_caller]
        fn invalid_value(&self, index: usize, value: &str) {
            let mut args = self.args.clone();
            args[index] = value.into();
            self.refused(&args, INVALID);
        }
    }

    #[test]
    fn valid_repair_request_with_missing_config_is_unconfirmed_without_echo_or_writes() {
        let request = Request::new();
        request.refused(&request.args, UNCONFIRMED);
        let mut above = request.args.clone();
        above[16] = "1601".into();
        request.refused(&above, UNCONFIRMED);
    }

    #[test]
    fn repair_request_requires_ordered_options_absolute_paths_and_both_consents() {
        let request = Request::new();
        let args = &request.args;
        request.refused(&args[..args.len() - 1], INVALID);
        let mut extra = args.clone();
        extra.push("private-extra".into());
        request.refused(&extra, INVALID);
        for index in (5..args.len()).step_by(2) {
            request.invalid_value(index, "--private-unknown");
            let mut missing = args.clone();
            missing.drain(index..index + 2);
            request.refused(&missing, INVALID);
        }
        let mut reordered = args.clone();
        reordered[5..9].rotate_left(2);
        request.refused(&reordered, INVALID);
        request.invalid_value(19, "--accept-unverified-input");
        for index in [0, 1, 2, 3, 6] {
            for bad in ["", " \t ", "--private-option"] {
                request.invalid_value(index, bad);
            }
        }
        for index in [2, 6] {
            request.invalid_value(index, "private-relative-path");
        }
        request.invalid_value(8, "private-resolver");
        request.invalid_value(10, "once");
        for index in [18, 20] {
            for bad in ["", "true", "task", "session", "ONCE"] {
                request.invalid_value(index, bad);
            }
        }
    }

    #[test]
    fn repair_request_binds_lowercase_digests_and_exact_call_to_build_root() {
        let request = Request::new();
        for hex in [
            "a".repeat(63),
            "a".repeat(65),
            "A".repeat(64),
            "g".repeat(64),
        ] {
            request.invalid_value(10, &format!("sha256:{hex}"));
            // Keep the call consistent so a root mismatch cannot mask a malformed build.
            let mut bad = request.args.clone();
            bad[4] = format!("sha256:{hex}");
            bad[12] = format!("call-p13-{hex}-repair-step-1");
            request.refused(&bad, INVALID);
        }
        for index in [4, 10] {
            request.invalid_value(index, request.args[index].strip_prefix("sha256:").unwrap());
        }
        let other = request.args[10].strip_prefix("sha256:").unwrap();
        request.invalid_value(12, &format!("call-p13-{other}-repair-step-1"));
        let build = request.args[4].strip_prefix("sha256:").unwrap();
        request.invalid_value(12, &format!("call-p13-{build}-repair-step-2"));
        request.invalid_value(12, &format!("p13-{build}"));
    }

    #[test]
    fn repair_request_requires_sufficient_integer_limit_and_strict_inline_tariff() {
        let request = Request::new();
        for bad in [
            "0",
            "1599",
            "-1600",
            "1600.0",
            "1.6e3",
            "18446744073709551616",
        ] {
            request.invalid_value(16, bad);
        }
        let raw = &request.args[14];
        let tariff: Value = serde_json::from_str(raw).unwrap();
        let oversized = format!("{raw}{}", " ".repeat(4296 - raw.len()));
        request.invalid_value(14, &oversized);
        let id = &tariff["identity"];
        let mut positional = tariff.clone();
        positional["identity"] = json!([id["provider_id"], id["endpoint_id"], id["model_id"]]);
        request.invalid_value(14, &positional.to_string());
        for bad in ["private-tariff.json", "{", "null", "[]", "{}"] {
            request.invalid_value(14, bad);
        }
        request.invalid_value(14, &format!("{raw} {{}}"));
        let fields = raw.strip_prefix('{').unwrap();
        request.invalid_value(14, &format!(r#"{{"max_input_tokens":400,{fields}"#));
        let mut missing = tariff.clone();
        missing
            .as_object_mut()
            .unwrap()
            .remove("cache_write_nusd_per_token");
        request.invalid_value(14, &missing.to_string());
        for (field, value) in [
            ("extra", json!("private-tariff-marker")),
            ("input_nusd_per_token", json!(-1)),
            ("output_nusd_per_token", json!("4")),
            ("cache_read_nusd_per_token", json!(1.5)),
            ("cache_write_nusd_per_token", json!(4)),
            ("max_output_tokens", json!(0)),
            ("max_cost_nusd", json!(1599)),
            ("input_nusd_per_token", json!(u64::MAX)),
        ] {
            let mut bad = tariff.clone();
            bad[field] = value;
            request.invalid_value(14, &bad.to_string());
        }
        let mut nested = tariff;
        nested["identity"]["extra"] = json!("private-identity-marker");
        request.invalid_value(14, &nested.to_string());
    }
}

#[cfg(target_os = "linux")]
mod reproduction_history {
    use super::*;
    use steerbox::{
        domain::{AttemptReason, AttemptStatus, TaskRunStatus},
        event_log::EventLog,
        state_store::StateStore,
    };

    const BEGIN: &str = "begin-empty-sum-reproduction";
    const RECORD: &str = "record-empty-sum-failure";
    const QUOTE: &str = "quote-empty-sum-repair";
    const RESERVE: &str = "reserve-empty-sum-repair";
    const INSPECT_REPAIR: &str = "inspect-empty-sum-repair";
    const REQUEST_PUBLICATION: &str = "request-empty-sum-publication";
    const DECIDE_PUBLICATION: &str = "decide-empty-sum-publication";
    const PUBLISH_REPAIR: &str = "publish-empty-sum-repair";
    const PREFLIGHT_RECHECK: &str = "preflight-empty-sum-recheck";
    const REQUEST_RECHECK_BUILD: &str = "request-empty-sum-recheck-build";
    const DECIDE_RECHECK_BUILD: &str = "decide-empty-sum-recheck-build";
    const BUILD_RECHECK: &str = "build-empty-sum-recheck";
    const PREFLIGHT_RECHECK_TEST: &str = "preflight-empty-sum-recheck-test";
    const REQUEST_RECHECK_TEST: &str = "request-empty-sum-recheck-test";
    const DECIDE_RECHECK_TEST: &str = "decide-empty-sum-recheck-test";
    const TEST_RECHECK: &str = "test-empty-sum-recheck";
    const INSPECT_RECHECK: &str = "inspect-empty-sum-recheck";
    const CLOSE_RECHECK: &str = "close-empty-sum-recheck";
    const RECHECK_UNAVAILABLE: &str = "fixed recheck verification unavailable";
    const RECHECK_CLOSURE_UNAVAILABLE: &str =
        "fixed recheck closure unavailable; inspect persisted history before retrying";
    const REQUEST_DISCLOSURE: &str = "request-empty-sum-disclosure";
    const DECIDE_DISCLOSURE: &str = "decide-empty-sum-disclosure";
    const LIMIT: u64 = 7319;

    fn set_limit(f: &mut Fixture, limit: u64) {
        f.config.reported_token_limit = Some(limit);
        f.config.write_json(f.config.config_path()).unwrap();
    }

    fn begin(f: &Fixture, hash: &str) -> Command {
        let mut cmd = f.command(BEGIN, &[], TASK, f.work.path());
        cmd.arg(hash);
        cmd
    }

    fn repair_plan_refused(f: &Fixture, stage: &str, args: &[&str], expected: &str) {
        let roots = [f.project.path(), f.work.path()];
        let before = roots.map(snapshot);
        let output = cli(f.work.path())
            .args(["dev", stage])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        assert_eq!(output.stderr, format!("steerbox: {expected}\n").as_bytes());
        assert_eq!(roots.map(snapshot), before);
    }

    #[test]
    fn repair_plan_rejects_wrong_arity_empty_values_and_flags_before_reading_inputs() {
        let f = Fixture::new();
        let invalid = "invalid fixed repair arguments";
        let values = [
            "config",
            TASK,
            "/workspace",
            VERIFY,
            ORIGINAL,
            "/private-quote.json",
            "private-review",
            "private-extra",
        ];
        for (stage, count) in [(QUOTE, 6), (RESERVE, 7)] {
            let args = &values[..count];
            repair_plan_refused(&f, stage, &args[..args.len() - 1], invalid);
            repair_plan_refused(&f, stage, &values[..=count], invalid);
            for index in 0..args.len() {
                for value in ["", "--private-flag"] {
                    let mut bad = args.to_vec();
                    bad[index] = value;
                    repair_plan_refused(&f, stage, &bad, invalid);
                }
            }
        }
    }

    #[test]
    fn repair_quote_and_reservation_require_verified_failure_without_writing_history() {
        let mut f = Fixture::new();
        f.config.model_profiles.push(
            serde_json::from_value(serde_json::json!({
                "model_id":"fixture", "provider":"synthetic", "capabilities":["text"],
                "endpoint":"https://relay.invalid/v1", "endpoint_protocol":"openai-responses"
            }))
            .unwrap(),
        );
        set_limit(&mut f, LIMIT);
        let build = f.preflight();
        assert!(begin(&f, &build).output().unwrap().status.success());
        let quote = f.project.path().join("private-quote.json");
        let price = serde_json::json!({
            "identity":{"provider_id":"synthetic","endpoint_id":"foreground:fixture","model_id":"fixture"},
            "price_revision":"test-v1", "max_input_tokens":4096, "max_output_tokens":1024,
            "input_nusd_per_token":2, "output_nusd_per_token":4,
            "cache_read_nusd_per_token":1, "cache_write_nusd_per_token":3, "max_cost_nusd":16384
        });
        fs::write(&quote, serde_json::to_vec(&price).unwrap()).unwrap();
        let config = f.config.config_path();
        let mut args = vec![
            config.to_str().unwrap(),
            TASK,
            f.work.path().to_str().unwrap(),
            VERIFY,
            &build,
            quote.to_str().unwrap(),
        ];
        repair_plan_refused(&f, QUOTE, &args, "fixed repair quote unavailable");
        args.push(ORIGINAL);
        repair_plan_refused(
            &f,
            RESERVE,
            &args,
            "fixed repair reservation unconfirmed, inspect event history",
        );
    }

    fn repair_preflight_refused(f: &Fixture, args: &[&str]) {
        let roots = [f.project.path(), f.work.path()];
        let before = roots.map(snapshot);
        let output = f
            .command("preflight-empty-sum-repair", &[], TASK, f.work.path())
            .args(args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        assert_eq!(
            output.stderr,
            b"steerbox: fixed repair preflight unavailable\n"
        );
        assert_eq!(roots.map(snapshot), before);
    }

    #[test]
    fn repair_preflight_requires_a_reservation_even_with_build_approval() {
        let mut f = Fixture::new();
        let profile = serde_json::json!({
            "model_id":"fixture", "wire_model":"fixture-wire", "provider":"synthetic",
            "endpoint":"https://relay.example.test/v1", "endpoint_protocol":"openai-responses",
            "auth_ref":"secret-ref:synthetic-only", "capabilities":["text"]
        });
        f.config
            .model_profiles
            .push(serde_json::from_value(profile).unwrap());
        set_limit(&mut f, LIMIT);
        let build = f.preflight();
        let claim = format!("sha256:{:x}", Sha256::digest(b"absent claim"));
        let args = [VERIFY, build.as_str(), claim.as_str()];
        // Initialize both permitted lock files before comparing exact snapshots.
        let store =
            steerbox::model_call_store::ModelCallStore::open(f.config.model_calls_path()).unwrap();
        let (calls, failures) = store.read_sealed_history().unwrap();
        assert!(calls.is_empty() && failures.is_empty());
        repair_preflight_refused(&f, &args);
        assert!(begin(&f, &build).output().unwrap().status.success());
        repair_preflight_refused(&f, &args);
        f.success(REQUEST, &[VERIFY, &build], "pending");
        f.success(DECIDE, &[VERIFY, &build, "approve-once"], "approved");
        repair_preflight_refused(&f, &args);
    }

    #[test]
    fn repair_preflight_rejects_invalid_arguments_without_echoing_them() {
        let f = Fixture::new();
        let build = f.preflight();
        let marker = "private-preflight-marker";
        for args in [
            &[VERIFY, build.as_str()][..],
            &[VERIFY, &build, marker],
            &[VERIFY, &build, ORIGINAL, marker],
            &[REPRODUCE, &build, ORIGINAL],
            &["--baseline", &build, ORIGINAL],
        ] {
            repair_preflight_refused(&f, args);
        }
    }

    #[test]
    fn repair_inspection_rejects_invalid_arguments_without_echoing_or_writing() {
        let f = Fixture::new();
        let private = tempfile::tempdir().unwrap();
        let config = f.config.config_path();
        let args = [
            config.to_str().unwrap(),
            TASK,
            f.work.path().to_str().unwrap(),
            VERIFY,
            ORIGINAL,
            ORIGINAL,
            private.path().to_str().unwrap(),
        ];
        let invalid = |values: &[&str]| {
            repair_plan_refused(
                &f,
                INSPECT_REPAIR,
                values,
                "invalid fixed repair inspection arguments",
            );
            assert!(snapshot(private.path()).is_empty());
        };
        invalid(&args[..6]);
        let mut extra = args.to_vec();
        extra.push("private-extra");
        invalid(&extra);
        for index in 0..args.len() {
            for value in ["", " \t ", "--private-flag", "-x"] {
                let mut bad = args;
                bad[index] = value;
                invalid(&bad);
            }
        }
        for index in [2, 6] {
            let mut bad = args;
            bad[index] = "private-relative-directory";
            invalid(&bad);
        }
    }

    #[test]
    fn repair_inspection_requires_settled_evidence_and_preserves_private_files() {
        let mut f = Fixture::new();
        set_limit(&mut f, LIMIT);
        let build = f.preflight();
        assert!(begin(&f, &build).output().unwrap().status.success());
        let private = tempfile::tempdir().unwrap();
        fs::write(
            private.path().join("proposal.json"),
            br#"{"decision":"private-proposal-marker"}"#,
        )
        .unwrap();
        let before = snapshot(private.path());
        let config = f.config.config_path();
        let review = format!("sha256:{:x}", Sha256::digest(b"absent review"));
        repair_plan_refused(
            &f,
            INSPECT_REPAIR,
            &[
                config.to_str().unwrap(),
                TASK,
                f.work.path().to_str().unwrap(),
                VERIFY,
                &build,
                &review,
                private.path().to_str().unwrap(),
            ],
            "fixed repair proposal evidence unavailable",
        );
        assert_eq!(snapshot(private.path()), before);
    }

    #[test]
    fn publication_help_preserves_the_inspection_selectors() {
        let dir = tempfile::tempdir().unwrap();
        let output = cli(dir.path()).arg("--help").output().unwrap();
        assert!(output.status.success());
        let help = String::from_utf8(output.stderr).unwrap();
        let selectors = "<config.json> <reproduction-key> <absolute-workspace> <verification-key> <build-intent-sha256> <review-sha256> <absolute-private-directory>";
        for (stage, suffix) in [
            (INSPECT_REPAIR, "(read-only)"),
            (REQUEST_PUBLICATION, "<publication-sha256>"),
            (
                DECIDE_PUBLICATION,
                "<publication-sha256> <approve-once|reject>",
            ),
            (PUBLISH_REPAIR, "<publication-sha256>"),
            (
                PREFLIGHT_RECHECK,
                "<publication-sha256> (read-only, no approval consumption or build authorization)",
            ),
            (
                REQUEST_RECHECK_BUILD,
                "<publication-sha256> <new-verification-key> <recheck-build-sha256>",
            ),
            (
                DECIDE_RECHECK_BUILD,
                "<publication-sha256> <new-verification-key> <recheck-build-sha256> <approve-once|reject>",
            ),
            (
                BUILD_RECHECK,
                "<publication-sha256> <new-verification-key> <recheck-build-sha256>",
            ),
            (
                PREFLIGHT_RECHECK_TEST,
                "<publication-sha256> <new-verification-key> <recheck-build-sha256> (read-only, no approval, build or test execution)",
            ),
            (
                REQUEST_RECHECK_TEST,
                "<publication-sha256> <new-verification-key> <recheck-build-sha256> <recheck-test-sha256>",
            ),
            (
                DECIDE_RECHECK_TEST,
                "<publication-sha256> <new-verification-key> <recheck-build-sha256> <recheck-test-sha256> <approve-once|reject>",
            ),
            (
                TEST_RECHECK,
                "<publication-sha256> <new-verification-key> <recheck-build-sha256> <recheck-test-sha256>",
            ),
            (
                INSPECT_RECHECK,
                "<publication-sha256> <new-verification-key> <recheck-build-sha256> <recheck-test-sha256> (read-only)",
            ),
            (
                CLOSE_RECHECK,
                "<publication-sha256> <new-verification-key> <recheck-build-sha256> <recheck-test-sha256> (writes terminal evidence)",
            ),
        ] {
            let expected = format!("steerbox dev {stage} {selectors} {suffix}");
            assert!(help.lines().any(|line| line.trim() == expected));
        }
    }

    #[test]
    fn publication_approval_rejects_invalid_selectors_digests_and_broader_scopes() {
        let f = Fixture::new();
        let private = tempfile::tempdir().unwrap();
        let config = f.config.config_path();
        let invalid = "invalid fixed publication arguments";
        let values = [
            config.to_str().unwrap(),
            TASK,
            f.work.path().to_str().unwrap(),
            VERIFY,
            ORIGINAL,
            ORIGINAL,
            private.path().to_str().unwrap(),
            ORIGINAL,
            "approve-once",
            "private-extra",
        ];
        for (stage, count) in [
            (REQUEST_PUBLICATION, 8),
            (DECIDE_PUBLICATION, 9),
            (PUBLISH_REPAIR, 8),
            (PREFLIGHT_RECHECK, 8),
        ] {
            repair_plan_refused(&f, stage, &values[..count - 1], invalid);
            repair_plan_refused(&f, stage, &values[..=count], invalid);
            for index in 0..count {
                for value in ["", " private-marker ", "--private-flag", "-x"] {
                    let mut bad = values;
                    bad[index] = value;
                    repair_plan_refused(&f, stage, &bad[..count], invalid);
                }
            }
            for index in [2, 6] {
                let mut bad = values;
                bad[index] = "private-relative-directory";
                repair_plan_refused(&f, stage, &bad[..count], invalid);
            }
            for digest in [
                "private-publication",
                "sha256:abcd",
                &format!("sha256:{}", "A".repeat(64)),
                &format!("sha256:{}", "g".repeat(64)),
            ] {
                let mut bad = values;
                bad[7] = digest;
                repair_plan_refused(&f, stage, &bad[..count], invalid);
            }
        }
        for action in [
            "approve-task",
            "approve-session",
            "approve",
            "once",
            "private-action",
        ] {
            let mut bad = values;
            bad[8] = action;
            repair_plan_refused(&f, DECIDE_PUBLICATION, &bad[..9], invalid);
        }
        assert!(snapshot(private.path()).is_empty());
    }

    #[test]
    fn recheck_build_approval_requires_fresh_key_exact_digests_and_once_or_reject() {
        let f = Fixture::new();
        let config = f.config.config_path();
        let private = tempfile::tempdir().unwrap();
        let values = [
            config.to_str().unwrap(),
            TASK,
            f.work.path().to_str().unwrap(),
            VERIFY,
            ORIGINAL,
            ORIGINAL,
            private.path().to_str().unwrap(),
            ORIGINAL,
            "post-fix_1",
            ORIGINAL,
            "approve-once",
            "private-extra",
        ];
        for (stage, count) in [
            (REQUEST_RECHECK_BUILD, 10),
            (DECIDE_RECHECK_BUILD, 11),
            (BUILD_RECHECK, 10),
            (PREFLIGHT_RECHECK_TEST, 10),
            (REQUEST_RECHECK_TEST, 11),
            (DECIDE_RECHECK_TEST, 12),
            (TEST_RECHECK, 11),
            (INSPECT_RECHECK, 11),
            (CLOSE_RECHECK, 11),
        ] {
            let mut values = values.to_vec();
            let has_test_hash = matches!(
                stage,
                REQUEST_RECHECK_TEST
                    | DECIDE_RECHECK_TEST
                    | TEST_RECHECK
                    | INSPECT_RECHECK
                    | CLOSE_RECHECK
            );
            if has_test_hash {
                values.insert(10, ORIGINAL);
            }
            let invalid = match stage {
                INSPECT_RECHECK => RECHECK_UNAVAILABLE,
                CLOSE_RECHECK => RECHECK_CLOSURE_UNAVAILABLE,
                _ if has_test_hash => "invalid fixed recheck test arguments",
                _ => "invalid fixed recheck build arguments",
            };
            let refuse = |args: &[&str]| repair_plan_refused(&f, stage, args, invalid);
            refuse(&values[..7]);
            refuse(&values[..count - 1]);
            refuse(&values[..=count]);
            let bad_value = |index: usize, value: &str| {
                let mut bad = values.clone();
                bad[index] = value;
                refuse(&bad[..count]);
            };
            for index in [2, 6] {
                bad_value(index, "private-relative");
            }
            for index in [7, 9] {
                bad_value(index, "sha256:abcd");
                bad_value(index, &format!("sha256:{}", "A".repeat(64)));
            }
            for key in [
                TASK,
                VERIFY,
                "",
                "--baseline",
                "a.b",
                "a/b",
                " a",
                "键",
                &"x".repeat(65),
            ] {
                bad_value(8, key);
            }
            if has_test_hash {
                for digest in [
                    "",
                    "--reproduce",
                    "sha256:abcd",
                    &format!("sha256:{}", "A".repeat(64)),
                ] {
                    bad_value(10, digest);
                }
            }
            if matches!(stage, DECIDE_RECHECK_BUILD | DECIDE_RECHECK_TEST) {
                for action in ["approve-task", "approve-session", "once", "private-action"] {
                    bad_value(count - 1, action);
                }
            }
        }
        assert!(snapshot(private.path()).is_empty());
    }

    #[test]
    fn publication_approval_requires_a_settled_proposal_even_with_build_approval() {
        let mut f = Fixture::new();
        set_limit(&mut f, LIMIT);
        let build = f.preflight();
        assert!(begin(&f, &build).output().unwrap().status.success());
        f.success(REQUEST, &[VERIFY, &build], "pending");
        f.success(DECIDE, &[VERIFY, &build, "approve-once"], "approved");
        let private = tempfile::tempdir().unwrap();
        fs::write(
            private.path().join("proposal.json"),
            b"private-proposal-marker",
        )
        .unwrap();
        let before = snapshot(private.path());
        let config = f.config.config_path();
        let review = format!("sha256:{:x}", Sha256::digest(b"absent review"));
        let publication = format!("sha256:{:x}", Sha256::digest(b"absent publication"));
        let args = [
            config.to_str().unwrap(),
            TASK,
            f.work.path().to_str().unwrap(),
            VERIFY,
            &build,
            &review,
            private.path().to_str().unwrap(),
            &publication,
        ];
        let unavailable = "fixed publication approval unconfirmed, inspect approval history";
        repair_plan_refused(
            &f,
            PREFLIGHT_RECHECK,
            &args,
            "fixed repair recheck evidence unavailable",
        );
        let recheck = format!("sha256:{:x}", Sha256::digest(b"absent recheck build"));
        let unconfirmed = "fixed recheck build approval unconfirmed, inspect approval history";
        let mut request = args.to_vec();
        let new_key = "v".repeat(64);
        request.extend([new_key.as_str(), recheck.as_str()]);
        repair_plan_refused(
            &f,
            BUILD_RECHECK,
            &request,
            "fixed recheck build unconfirmed, inspect receipts and do not retry",
        );
        assert_eq!(snapshot(private.path()), before);
        repair_plan_refused(
            &f,
            PREFLIGHT_RECHECK_TEST,
            &request,
            "fixed recheck test evidence unavailable",
        );
        assert_eq!(snapshot(private.path()), before);
        repair_plan_refused(&f, REQUEST_RECHECK_BUILD, &request, unconfirmed);
        for action in ["approve-once", "reject"] {
            let mut decision = request.clone();
            decision.push(action);
            repair_plan_refused(&f, DECIDE_RECHECK_BUILD, &decision, unconfirmed);
        }
        assert_eq!(snapshot(private.path()), before);
        let test = format!("sha256:{:x}", Sha256::digest(b"absent recheck test"));
        request.push(&test);
        repair_plan_refused(
            &f,
            TEST_RECHECK,
            &request,
            "fixed recheck test unconfirmed, inspect receipts and do not retry",
        );
        assert_eq!(snapshot(private.path()), before);
        repair_plan_refused(&f, INSPECT_RECHECK, &request, RECHECK_UNAVAILABLE);
        assert_eq!(snapshot(private.path()), before);
        repair_plan_refused(&f, CLOSE_RECHECK, &request, RECHECK_CLOSURE_UNAVAILABLE);
        assert_eq!(snapshot(private.path()), before);
        let unconfirmed_test = "fixed recheck test approval unconfirmed, inspect approval history";
        repair_plan_refused(&f, REQUEST_RECHECK_TEST, &request, unconfirmed_test);
        for action in ["approve-once", "reject"] {
            let mut decision = request.clone();
            decision.push(action);
            repair_plan_refused(&f, DECIDE_RECHECK_TEST, &decision, unconfirmed_test);
        }
        assert_eq!(snapshot(private.path()), before);
        repair_plan_refused(&f, REQUEST_PUBLICATION, &args, unavailable);
        for action in ["approve-once", "reject"] {
            let mut decision = args.to_vec();
            decision.push(action);
            repair_plan_refused(&f, DECIDE_PUBLICATION, &decision, unavailable);
        }
        repair_plan_refused(
            &f,
            PUBLISH_REPAIR,
            &args,
            "fixed repair publication unconfirmed, inspect journals and do not retry",
        );
        assert_eq!(snapshot(private.path()), before);
    }

    #[test]
    fn disclosure_rejects_bad_arguments_and_broader_approval_scopes() {
        let f = Fixture::new();
        let invalid = "invalid fixed disclosure arguments";
        let mut values = [
            "config",
            TASK,
            "/workspace",
            VERIFY,
            ORIGINAL,
            "private-review",
            "approve-once",
            "private-extra",
        ];
        for (stage, count) in [(REQUEST_DISCLOSURE, 6), (DECIDE_DISCLOSURE, 7)] {
            repair_plan_refused(&f, stage, &values[..count - 1], invalid);
            repair_plan_refused(&f, stage, &values[..=count], invalid);
            for index in 0..count {
                for value in ["", "--private-flag"] {
                    let mut bad = values;
                    bad[index] = value;
                    repair_plan_refused(&f, stage, &bad[..count], invalid);
                }
            }
        }
        for scope in [
            "approve-task",
            "approve-session",
            "task",
            "session",
            "Task",
            "Session",
            "private-action",
        ] {
            values[6] = scope;
            repair_plan_refused(&f, DECIDE_DISCLOSURE, &values[..7], invalid);
        }
    }

    #[test]
    fn disclosure_requires_a_repair_reservation_even_with_build_approval() {
        let mut f = Fixture::new();
        f.config.model_profiles.push(
            serde_json::from_value(serde_json::json!({
                "model_id":"fixture", "provider":"synthetic", "capabilities":["text"],
                "endpoint":"https://relay.invalid/v1", "endpoint_protocol":"openai-responses"
            }))
            .unwrap(),
        );
        set_limit(&mut f, LIMIT);
        let build = f.preflight();
        assert!(begin(&f, &build).output().unwrap().status.success());
        f.success(REQUEST, &[VERIFY, &build], "pending");
        f.success(DECIDE, &[VERIFY, &build, "approve-once"], "approved");
        let store =
            steerbox::model_call_store::ModelCallStore::open(f.config.model_calls_path()).unwrap();
        let (calls, failures) = store.read_sealed_history().unwrap();
        assert!(calls.is_empty() && failures.is_empty());

        let config = f.config.config_path();
        let review = format!("sha256:{:x}", Sha256::digest(b"absent reservation"));
        let args = [
            config.to_str().unwrap(),
            TASK,
            f.work.path().to_str().unwrap(),
            VERIFY,
            build.as_str(),
            review.as_str(),
        ];
        let unavailable = "fixed disclosure approval unconfirmed, inspect approval history";
        repair_plan_refused(&f, REQUEST_DISCLOSURE, &args, unavailable);
        for action in ["approve-once", "reject"] {
            let mut decision = args.to_vec();
            decision.push(action);
            repair_plan_refused(&f, DECIDE_DISCLOSURE, &decision, unavailable);
        }
    }

    #[test]
    fn begin_replays_only_the_running_initial_attempt_and_requires_real_failure() {
        let mut f = Fixture::new();
        set_limit(&mut f, LIMIT);
        let preflight = f.success(PREFLIGHT, &[], "ready_for_approval");
        let hash = preflight["build_intent_sha256"].as_str().unwrap();
        let workspace = preflight["build_intent"]["workspace_root_hash"]
            .as_str()
            .unwrap();
        let root = format!("p13-{}", hash.strip_prefix("sha256:").unwrap());
        let attempt = format!("{root}:attempt:1");
        let before = snapshot(f.work.path());
        let mut project = snapshot(f.project.path());
        let output = begin(&f, hash).output().unwrap();
        assert!(output.status.success(), "{:?}", output.status);
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["status"], "started");
        assert_eq!(report["task_run_id"], root);
        assert_eq!(report["attempt_id"], attempt);
        assert_eq!(report["repair_authorized"], false);
        assert_eq!(snapshot(f.work.path()), before);
        let path = f.config.events_path();
        project.insert(path.clone(), Some(fs::read(&path).unwrap()));
        assert_eq!(snapshot(f.project.path()), project);
        assert!(!f.config.approvals_path().exists());
        assert!(!lock_path(&f).exists());

        let events = EventLog::read_existing(path).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].event_type, "task_run_started");
        assert_eq!(events[0].attempt_id, None);
        assert_eq!(events[1].event_type, "attempt_started");
        assert_eq!(events[1].attempt_id.as_ref(), Some(&attempt));
        for event in &events {
            assert_eq!(event.project_id.as_ref(), Some(&f.config.project_ref));
            assert_eq!(event.task_run_id.as_ref(), Some(&root));
            assert!(event.loop_run_id.is_none());
        }
        let state = StateStore::rebuild(&events).unwrap();
        let run = state.task_run(&root).unwrap();
        assert_eq!(run.task_id, TASK);
        assert_eq!(run.workspace_ref.as_deref(), Some(workspace));
        assert_eq!(run.status, TaskRunStatus::Running);
        assert_eq!(run.current_attempt_id.as_ref(), Some(&attempt));
        assert_eq!(run.attempts.len(), 1);
        assert_eq!(run.attempts[0].attempt_id, attempt);
        assert_eq!(run.attempts[0].reason, AttemptReason::Initial);
        assert_eq!(run.attempts[0].status, AttemptStatus::Running);
        assert_eq!(run.attempts[0].parent_attempt_id, None);
        assert_eq!(run.budget.attempts_used, 1);
        assert_eq!(run.budget.steps_used, 0);
        assert_eq!(run.budget.tool_calls_used, 0);
        assert_eq!(run.budget.model_calls_used, 0);
        assert_eq!(run.budget.consecutive_verification_failures, 0);
        let tokens = run.reported_token_budget().unwrap();
        assert_eq!(tokens.limit(), LIMIT);
        assert_eq!(tokens.known_total_tokens(), 0);
        assert!(tokens.records().is_empty());
        assert!(tokens.blocked().is_none());

        f.refused(&mut begin(&f, hash));
        let record = || f.command(RECORD, &[], TASK, f.work.path());
        f.refused(record().args([VERIFY, hash]));
        f.success(REQUEST, &[VERIFY, hash], "pending");
        f.success(DECIDE, &[VERIFY, hash, "approve-once"], "approved");
        f.refused(record().args([VERIFY, hash]));
    }

    #[test]
    fn begin_requires_positive_limit_matching_digest_and_all_original_inputs() {
        let mut f = Fixture::new();
        let hash = f.preflight();
        f.refused(&mut begin(&f, &hash));
        set_limit(&mut f, 0);
        f.refused(&mut begin(&f, &hash));
        set_limit(&mut f, LIMIT);
        assert_eq!(f.preflight(), hash);
        f.refused(&mut begin(&f, ORIGINAL));
        for (path, text) in INPUTS {
            let file = f.work.path().join(path);
            fs::write(&file, format!("{text}\n")).unwrap();
            f.refused(&mut begin(&f, &hash));
            fs::write(file, text).unwrap();
        }
        assert_eq!(f.preflight(), hash);
    }

    #[test]
    fn begin_never_backfills_a_parent_for_an_orphaned_build() {
        let mut f = Fixture::new();
        set_limit(&mut f, LIMIT);
        let hash = f.preflight();
        let dir = f
            .config
            .data_root
            .join(".steerbox")
            .join(format!("build-{}", hash.strip_prefix("sha256:").unwrap()));
        fs::create_dir(&dir).unwrap();
        f.refused(&mut begin(&f, &hash));
        fs::write(dir.join("planned.json"), b"{}").unwrap();
        f.refused(&mut begin(&f, &hash));
    }

    #[test]
    fn begin_rejects_a_build_already_requested_or_approved() {
        let mut f = Fixture::new();
        set_limit(&mut f, LIMIT);
        let hash = f.preflight();
        f.success(REQUEST, &[VERIFY, &hash], "pending");
        f.refused(&mut begin(&f, &hash));
        f.success(DECIDE, &[VERIFY, &hash, "approve-once"], "approved");
        f.refused(&mut begin(&f, &hash));
    }
}
