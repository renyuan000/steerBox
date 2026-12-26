//! Execute only the two freshly staged, approved empty-sum artifacts on Linux.
use super::{compiler, digest};
use crate::audit_store::AuditParent;
use crate::recovery_inspector::metadata_changed;
use serde::Serialize;
use serde_json::{json, Value};
use std::fs::{self, File, Metadata};
use std::io::{self, Read, Seek, Write};
use std::os::fd::FromRawFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, Stdio};

const LIMIT: u64 = 65_536;
const CASES: [(&str, &[&str]); 5] = [
    ("empty", &[]),
    ("singleton", &["7"]),
    ("mixed_signs", &["2147483647", "5", "-2"]),
    ("negatives", &["-7", "-2"]),
    ("nonempty_zero", &["-9", "9"]),
];

const RESULTS: &str = include_str!("../../../scripts/check_empty_sum_results.sh");
const ORACLE: &str = include_str!("../../../scripts/check_empty_sum_oracle.sh");
const INPUT: &str = "--stdin";

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum Stage {
    Root,
    Tools,
    ChecksArtifact,
    ProbeArtifact,
    Checks,
    Results,
    Probe,
    Oracle,
    Suite,
    FinalRoot,
    FinalChecksArtifact,
    FinalProbeArtifact,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum Category {
    Io,
    Missing,
    InvalidMetadata,
    MetadataChanged,
    ToolUnverified,
    AuthorizationUnconfirmed,
    Signal,
    StdoutLimit,
    StderrPresent,
    OutputChanged,
    UnexpectedExit,
    InvalidLabel,
}

// Only fixed labels and numeric observations may cross into a durable receipt.
#[derive(Debug, Serialize)]
pub(super) struct Failure {
    stage: Stage,
    category: Category,
    case: Option<&'static str>,
    exit_code: Option<i32>,
    signal: Option<i32>,
    errno: Option<i32>,
    stdout_bytes: Option<u64>,
    stderr_bytes: Option<u64>,
}

impl Failure {
    fn new(stage: Stage, category: Category) -> Self {
        Self {
            stage,
            category,
            case: None,
            exit_code: None,
            signal: None,
            errno: None,
            stdout_bytes: None,
            stderr_bytes: None,
        }
    }

    fn io(stage: Stage, error: io::Error) -> Self {
        let mut failure = Self::new(stage, Category::Io);
        failure.errno = error.raw_os_error();
        failure
    }

    fn observed(stage: Stage, category: Category, code: i32, bytes: usize) -> Self {
        let mut failure = Self::new(stage, category);
        failure.exit_code = Some(code);
        failure.stdout_bytes = Some(bytes as u64);
        failure.stderr_bytes = Some(0);
        failure
    }

    fn for_case(mut self, case: &'static str) -> Self {
        self.case = Some(case);
        self
    }

    #[cfg(test)]
    pub(super) fn synthetic_missing_check_artifact() -> Self {
        Self::new(Stage::ChecksArtifact, Category::Missing)
    }
}

type ExecutionResult<T> = Result<T, Failure>;

fn anonymous_file(stage: Stage) -> ExecutionResult<File> {
    // SAFETY: the name is static and NUL terminated. On success the returned
    // descriptor is new and owned exclusively by the File.
    let fd = unsafe { libc::memfd_create(c"empty-sum".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(Failure::io(stage, io::Error::last_os_error()));
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn limited() -> Command {
    let mut cmd = Command::new("/usr/bin/timeout");
    cmd.current_dir("/")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::null())
        .args(["-k", "1", "20", "/usr/bin/prlimit"])
        .args(["--core=0", "--nofile=128", "--cpu=3", "--as=268435456"])
        .arg(format!("--fsize={LIMIT}"))
        .arg("--");
    cmd
}

fn isolated(program: &Path, target: &str, args: &[&str]) -> Command {
    let mut cmd = limited();
    cmd.args(["/usr/bin/bwrap", "--unshare-all", "--unshare-user"])
        .args(["--disable-userns", "--assert-userns-disabled"])
        .args(["--new-session", "--die-with-parent", "--clearenv"])
        .args(["--cap-drop", "ALL"])
        .args(["--ro-bind", "/usr/lib", "/usr/lib"])
        .args(["--ro-bind", "/usr/lib64", "/usr/lib64"])
        .args(["--symlink", "usr/lib", "/lib"])
        .args(["--symlink", "usr/lib64", "/lib64"])
        .arg("--ro-bind")
        .arg(program)
        .args([target, "--remount-ro", "/", "--", target])
        .args(args);
    cmd
}

// Regular anonymous files enforce the same file-size limit as the calibration
// redirects. Reject a full buffer too: its final write might have been short.
fn capture(
    stage: Stage,
    mut cmd: Command,
    clear: impl FnOnce() -> bool,
) -> ExecutionResult<(i32, Vec<u8>)> {
    let mut stdout = anonymous_file(stage)?;
    let stderr = anonymous_file(stage)?;
    let io = |error| Failure::io(stage, error);
    cmd.stdout(stdout.try_clone().map_err(io)?)
        .stderr(stderr.try_clone().map_err(io)?);
    if !clear() {
        return Err(Failure::new(stage, Category::AuthorizationUnconfirmed));
    }
    let status = cmd.status().map_err(io)?;
    // Observe the wrapper's actual status, never infer a signal from an exit code.
    let out = stdout.metadata();
    let err = stderr.metadata();
    let failure = |category| Failure {
        exit_code: status.code(),
        signal: status.signal(),
        stdout_bytes: out.as_ref().ok().map(Metadata::len),
        stderr_bytes: err.as_ref().ok().map(Metadata::len),
        ..Failure::new(stage, category)
    };
    let capture_io = |error: &io::Error| Failure {
        errno: error.raw_os_error(),
        ..failure(Category::Io)
    };
    let code = status.code().ok_or_else(|| failure(Category::Signal))?;
    let len = out.as_ref().map_err(capture_io)?.len();
    if len >= LIMIT {
        return Err(failure(Category::StdoutLimit));
    }
    if err.as_ref().map_err(capture_io)?.len() != 0 {
        return Err(failure(Category::StderrPresent));
    }
    stdout.rewind().map_err(|error| capture_io(&error))?;
    let mut bytes = Vec::new();
    stdout
        .take(LIMIT)
        .read_to_end(&mut bytes)
        .map_err(|error| capture_io(&error))?;
    if bytes.len() as u64 != len {
        return Err(failure(Category::OutputChanged));
    }
    Ok((code, bytes))
}

fn check(
    stage: Stage,
    script: &'static str,
    args: &[&str],
    bytes: &[u8],
) -> ExecutionResult<Vec<u8>> {
    let mut input = anonymous_file(stage)?;
    input.write_all(bytes).map_err(|e| Failure::io(stage, e))?;
    input.rewind().map_err(|e| Failure::io(stage, e))?;
    let mut cmd = limited();
    cmd.stdin(input)
        .args([
            "/usr/bin/bash",
            "--noprofile",
            "--norc",
            "-c",
            script,
            "checker",
        ])
        .args(args);
    let (code, output) = capture(stage, cmd, || true)?;
    if code != 0 {
        return Err(Failure::observed(
            stage,
            Category::UnexpectedExit,
            code,
            output.len(),
        ));
    }
    Ok(output)
}

fn verify_artifact(
    stage: Stage,
    path: &Path,
    owner: u32,
    pinned: &Metadata,
) -> ExecutionResult<()> {
    let io = |error| Failure::io(stage, error);
    let missing = || Failure::new(stage, Category::Missing);
    let parent = AuditParent::open(path, false)
        .map_err(io)?
        .ok_or_else(missing)?;
    let dir = parent.directory_metadata().map_err(io)?;
    let meta = parent
        .open_read_candidate()
        .map_err(io)?
        .ok_or_else(missing)?
        .metadata()
        .map_err(io)?;
    if !(dir.uid() == owner
        && dir.mode() & 0o7022 == 0
        && meta.is_file()
        && meta.uid() == owner
        && meta.nlink() == 1
        && meta.mode() & 0o7022 == 0
        && meta.mode() & 0o100 != 0
        && (1..=33_554_432).contains(&meta.len()))
    {
        return Err(Failure::new(stage, Category::InvalidMetadata));
    }
    if metadata_changed(pinned, &meta) {
        return Err(Failure::new(stage, Category::MetadataChanged));
    }
    Ok(())
}

fn evaluate(
    exit: i32,
    transcript: &[u8],
    mut probe: impl FnMut(&[&str]) -> ExecutionResult<(i32, Vec<u8>)>,
) -> ExecutionResult<Value> {
    let (observed, verdict) = match exit {
        0 => ("fixed", "passed"),
        101 => ("defect", "failed"),
        _ => {
            return Err(Failure::observed(
                Stage::Checks,
                Category::UnexpectedExit,
                exit,
                transcript.len(),
            ))
        }
    };
    check(
        Stage::Results,
        RESULTS,
        &[observed, &exit.to_string(), INPUT],
        transcript,
    )?;

    let mut rows = String::new();
    let mut probes = Vec::new();
    for (name, args) in CASES {
        let (code, bytes) = probe(args).map_err(|failure| failure.for_case(name))?;
        let expected_exit = if exit == 101 && name == "empty" {
            42
        } else {
            0
        };
        if code != expected_exit {
            return Err(Failure::observed(
                Stage::Probe,
                Category::UnexpectedExit,
                code,
                bytes.len(),
            )
            .for_case(name));
        }
        let outcome = check(
            Stage::Oracle,
            ORACLE,
            &[name, &code.to_string(), INPUT],
            &bytes,
        )
        .map_err(|failure| failure.for_case(name))?;
        let invalid_label = || {
            Failure::observed(Stage::Oracle, Category::InvalidLabel, 0, outcome.len())
                .for_case(name)
        };
        let label = std::str::from_utf8(&outcome)
            .map_err(|_| invalid_label())?
            .trim_end_matches('\n');
        if label.is_empty() || label.contains(char::is_whitespace) {
            return Err(invalid_label());
        }
        rows.push_str(&format!(
            "{name} exit={code} verdict={label} argv={}\n",
            args.join(" ")
        ));
        probes.push(json!({
            "case": name, "exit": code, "argv": args, "stdout_sha256": digest(&bytes),
        }));
    }
    check(
        Stage::Suite,
        ORACLE,
        &["--suite", observed, INPUT],
        rows.as_bytes(),
    )?;
    Ok(json!({
        "verdict": verdict,
        "test_exit": exit,
        "transcript_sha256": digest(transcript),
        "probes": probes,
        "suite_sha256": digest(rows.as_bytes()),
    }))
}

/// The caller verifies the approved artifact hashes before handing off this
/// exclusive directory. Any missing or contradictory observation is inconclusive.
pub(super) fn execute(
    dir: &Path,
    verified: &[Metadata; 2],
    clear: impl Fn() -> bool,
) -> ExecutionResult<Value> {
    if !dir.is_absolute() {
        return Err(Failure::new(Stage::Root, Category::InvalidMetadata));
    }
    let root = fs::symlink_metadata(dir).map_err(|e| Failure::io(Stage::Root, e))?;
    // SAFETY: geteuid takes no arguments and cannot fail.
    let owner = unsafe { libc::geteuid() };
    if !root.is_dir() || root.uid() != owner || root.mode() & 0o7777 != 0o700 {
        return Err(Failure::new(Stage::Root, Category::InvalidMetadata));
    }
    let checks = dir.join("checks/program");
    let probe = dir.join("probe/program");
    let [first, second] = verified;
    if !compiler::tools_match() {
        return Err(Failure::new(Stage::Tools, Category::ToolUnverified));
    }
    verify_artifact(Stage::ChecksArtifact, &checks, owner, first)?;
    verify_artifact(Stage::ProbeArtifact, &probe, owner, second)?;
    let (exit, transcript) = capture(
        Stage::Checks,
        isolated(&checks, "/out/checks", &["--test-threads=1"]),
        &clear,
    )?;
    let result = evaluate(exit, &transcript, |args| {
        verify_artifact(Stage::ProbeArtifact, &probe, owner, second)?;
        capture(Stage::Probe, isolated(&probe, "/out/probe", args), &clear)
    })?;
    if metadata_changed(
        &root,
        &fs::symlink_metadata(dir).map_err(|e| Failure::io(Stage::FinalRoot, e))?,
    ) {
        return Err(Failure::new(Stage::FinalRoot, Category::MetadataChanged));
    }
    verify_artifact(Stage::FinalChecksArtifact, &checks, owner, first)?;
    verify_artifact(Stage::FinalProbeArtifact, &probe, owner, second)?;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unconfirmed_authorization_stops_checks_and_each_probe_before_spawn() {
        let calls = std::cell::Cell::new(0);
        let clear = || {
            calls.set(calls.get() + 1);
            false
        };
        // Any attempt to spawn this command would produce an I/O error.
        let denied = |stage| {
            let mut cmd = Command::new("/dev/null/not-a-command");
            cmd.env_clear().arg("SYNTHETIC_PRIVATE_ARGUMENT");
            capture(stage, cmd, clear).unwrap_err()
        };
        let expected = |stage: &str, case: Option<&str>| {
            json!({
                "stage":stage, "category":"authorization_unconfirmed", "case":case,
                "exit_code":null, "signal":null, "errno":null,
                "stdout_bytes":null, "stderr_bytes":null,
            })
        };
        assert_eq!(json!(denied(Stage::Checks)), expected("checks", None));
        for (name, _) in CASES {
            let failure = denied(Stage::Probe).for_case(name);
            assert_eq!(json!(failure), expected("probe", Some(name)));
        }
        assert_eq!(calls.get(), 1 + CASES.len());
    }

    #[test]
    fn capture_diagnostics_record_status_and_lengths_without_output_contents() {
        let mut command = Command::new("/usr/bin/bash");
        command.env_clear().args([
            "--noprofile",
            "--norc",
            "-c",
            "printf 'SYNTHETIC_STDOUT'; printf 'SYNTHETIC_STDERR' >&2; exit 7",
        ]);
        let failure = capture(Stage::Checks, command, || true).unwrap_err();
        assert_eq!(
            json!(failure),
            json!({
                "stage":"checks", "category":"stderr_present", "case":null,
                "exit_code":7, "signal":null, "errno":null,
                "stdout_bytes":16, "stderr_bytes":16,
            })
        );
    }

    #[test]
    fn capture_reports_signals_spawn_errno_and_full_buffers() {
        let mut command = Command::new("/usr/bin/bash");
        command
            .env_clear()
            .args(["--noprofile", "--norc", "-c", "kill -KILL $$"]);
        let failure = capture(Stage::Probe, command, || true)
            .unwrap_err()
            .for_case("empty");
        assert_eq!(
            json!(failure),
            json!({
                "stage":"probe", "category":"signal", "case":"empty",
                "exit_code":null, "signal":libc::SIGKILL, "errno":null,
                "stdout_bytes":0, "stderr_bytes":0,
            })
        );

        let mut missing = Command::new("/dev/null/not-a-command");
        missing.env_clear();
        let failure = capture(Stage::Checks, missing, || true).unwrap_err();
        assert_eq!(
            json!(failure),
            json!({
                "stage":"checks", "category":"io", "case":null,
                "exit_code":null, "signal":null, "errno":libc::ENOTDIR,
                "stdout_bytes":null, "stderr_bytes":null,
            })
        );

        let mut command = Command::new("/usr/bin/bash");
        command
            .env_clear()
            .args(["--noprofile", "--norc", "-c", "printf '%65536s' ''"]);
        let failure = capture(Stage::Results, command, || true).unwrap_err();
        assert_eq!(
            json!(failure),
            json!({
                "stage":"results", "category":"stdout_limit", "case":null,
                "exit_code":0, "signal":null, "errno":null,
                "stdout_bytes":LIMIT, "stderr_bytes":0,
            })
        );
    }

    #[test]
    fn checker_exit_and_io_messages_remain_metadata_only() {
        let failure = check(Stage::Oracle, "exit 9", &[], b"SYNTHETIC_INPUT")
            .unwrap_err()
            .for_case("singleton");
        assert_eq!(
            json!(failure),
            json!({
                "stage":"oracle", "category":"unexpected_exit", "case":"singleton",
                "exit_code":9, "signal":null, "errno":null,
                "stdout_bytes":0, "stderr_bytes":0,
            })
        );
        assert_eq!(
            json!(Failure::io(
                Stage::Root,
                io::Error::other("PRIVATE /path argv env body")
            )),
            json!({
                "stage":"root", "category":"io", "case":null,
                "exit_code":null, "signal":null, "errno":null,
                "stdout_bytes":null, "stderr_bytes":null,
            })
        );
    }

    #[test]
    fn invalid_artifacts_and_relative_roots_never_reach_execution() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("program");
        fs::write(&path, b"synthetic").unwrap();
        let pinned = fs::symlink_metadata(&path).unwrap();
        assert_eq!(
            json!(
                verify_artifact(Stage::ChecksArtifact, &path, pinned.uid(), &pinned).unwrap_err()
            )["category"],
            "invalid_metadata"
        );
        let failure = execute(Path::new("relative"), &[pinned.clone(), pinned], || {
            panic!("invalid root reached the launch guard")
        })
        .unwrap_err();
        assert_eq!(json!(failure)["stage"], "root");
    }

    #[test]
    fn missing_artifact_has_stable_metadata_only_diagnostic() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("missing-program");
        let pinned = fs::metadata(tmp.path()).unwrap();
        let failure =
            verify_artifact(Stage::ChecksArtifact, &missing, pinned.uid(), &pinned).unwrap_err();
        assert_eq!(json!(failure)["stage"], "checks_artifact");
        assert_eq!(json!(failure)["category"], "missing");
    }

    #[test]
    fn ambiguous_libtest_results_never_start_probes() {
        for exit in [0, 101, 124, 137] {
            assert!(evaluate(exit, b"test result: ok. 5 passed\n", |_| {
                panic!("invalid transcript reached a probe")
            })
            .is_err());
        }
    }

    #[test]
    fn oracle_checks_raw_bytes_and_the_empty_panic_boundary() {
        let verify = |name: &str, code: &str, bytes: &[u8]| {
            check(Stage::Oracle, ORACLE, &[name, code, INPUT], bytes).is_ok()
        };
        assert!(verify("empty", "0", b"0\n"));
        assert!(verify("empty", "42", b""));
        assert!(verify("mixed_signs", "0", b"2147483650\n"));
        assert!(!verify("singleton", "42", b""));
        assert!(!verify("empty", "42", b"0\n"));
        assert!(!verify("singleton", "0", b"7\n\0"));
        assert!(!verify("singleton", "0", b"7"));
    }

    #[test]
    fn probe_is_read_only_and_has_no_checks_or_workspace_mount() {
        let path = Path::new("/private/staged/probe/program");
        let cmd = isolated(path, "/out/probe", CASES[2].1);
        let args: Vec<_> = cmd.get_args().map(|s| s.to_str().unwrap()).collect();
        assert_eq!(cmd.get_program(), "/usr/bin/timeout");
        assert!(args
            .windows(2)
            .any(|w| w == ["/usr/bin/bwrap", "--unshare-all"]));
        assert!(!args.contains(&"--bind"));
        assert!(!args.iter().any(|s| s.contains("checks")));
        assert!(args.ends_with(&["--", "/out/probe", "2147483647", "5", "-2"]));
    }
}
