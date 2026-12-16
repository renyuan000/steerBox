//! Execute only the two freshly staged, approved empty-sum artifacts on Linux.
use super::{compiler, digest};
use crate::audit_store::AuditParent;
use crate::recovery_inspector::metadata_changed;
use serde_json::{json, Value};
use std::fs::{self, File, Metadata};
use std::io::{Read, Seek, Write};
use std::os::fd::FromRawFd;
use std::os::unix::fs::MetadataExt;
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

fn anonymous_file() -> Option<File> {
    // SAFETY: the name is static and NUL terminated. On success the returned
    // descriptor is new and owned exclusively by the File.
    let fd = unsafe { libc::memfd_create(c"empty-sum".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return None;
    }
    Some(unsafe { File::from_raw_fd(fd) })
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
fn capture(mut cmd: Command) -> Option<(i32, Vec<u8>)> {
    let mut stdout = anonymous_file()?;
    let stderr = anonymous_file()?;
    let code = cmd
        .stdout(stdout.try_clone().ok()?)
        .stderr(stderr.try_clone().ok()?)
        .status()
        .ok()?
        .code()?;
    let len = stdout.metadata().ok()?.len();
    if len >= LIMIT || stderr.metadata().ok()?.len() != 0 {
        return None;
    }
    stdout.rewind().ok()?;
    let mut bytes = Vec::new();
    stdout.take(LIMIT).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 == len).then_some((code, bytes))
}

fn check(script: &'static str, args: &[&str], bytes: &[u8]) -> Option<Vec<u8>> {
    let mut input = anonymous_file()?;
    input.write_all(bytes).ok()?;
    input.rewind().ok()?;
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
    let (code, output) = capture(cmd)?;
    (code == 0).then_some(output)
}

fn artifact(path: &Path, owner: u32) -> Option<Metadata> {
    let parent = AuditParent::open(path, false).ok()??;
    let dir = parent.directory_metadata().ok()?;
    let meta = parent.open_read_candidate().ok()??.metadata().ok()?;
    (dir.uid() == owner
        && dir.mode() & 0o7022 == 0
        && meta.is_file()
        && meta.uid() == owner
        && meta.nlink() == 1
        && meta.mode() & 0o7022 == 0
        && meta.mode() & 0o100 != 0
        && (1..=33_554_432).contains(&meta.len()))
    .then_some(meta)
}

fn evaluate(
    exit: i32,
    transcript: &[u8],
    mut probe: impl FnMut(&[&str]) -> Option<(i32, Vec<u8>)>,
) -> Option<Value> {
    let (observed, verdict) = match exit {
        0 => ("fixed", "passed"),
        101 => ("defect", "failed"),
        _ => return None,
    };
    check(RESULTS, &[observed, &exit.to_string(), INPUT], transcript)?;

    let mut rows = String::new();
    let mut probes = Vec::new();
    for (name, args) in CASES {
        let (code, bytes) = probe(args)?;
        let expected_exit = if exit == 101 && name == "empty" {
            42
        } else {
            0
        };
        if code != expected_exit {
            return None;
        }
        let outcome = check(ORACLE, &[name, &code.to_string(), INPUT], &bytes)?;
        let label = std::str::from_utf8(&outcome).ok()?.trim_end_matches('\n');
        if label.is_empty() || label.contains(char::is_whitespace) {
            return None;
        }
        rows.push_str(&format!(
            "{name} exit={code} verdict={label} argv={}\n",
            args.join(" ")
        ));
        probes.push(json!({
            "case": name, "exit": code, "argv": args, "stdout_sha256": digest(&bytes),
        }));
    }
    check(ORACLE, &["--suite", observed, INPUT], rows.as_bytes())?;
    Some(json!({
        "verdict": verdict,
        "test_exit": exit,
        "transcript_sha256": digest(transcript),
        "probes": probes,
        "suite_sha256": digest(rows.as_bytes()),
    }))
}

/// The caller verifies the approved artifact hashes before handing off this
/// exclusive directory. Any missing or contradictory observation is inconclusive.
pub(super) fn execute(dir: &Path, verified: &[Metadata; 2]) -> Option<Value> {
    if !dir.is_absolute() {
        return None;
    }
    let root = fs::symlink_metadata(dir).ok()?;
    // SAFETY: geteuid takes no arguments and cannot fail.
    let owner = unsafe { libc::geteuid() };
    if !root.is_dir() || root.uid() != owner || root.mode() & 0o7777 != 0o700 {
        return None;
    }
    let checks = dir.join("checks/program");
    let probe = dir.join("probe/program");
    let [first, second] = verified;
    if !compiler::tools_match()
        || metadata_changed(first, &artifact(&checks, owner)?)
        || metadata_changed(second, &artifact(&probe, owner)?)
    {
        return None;
    }
    let (exit, transcript) = capture(isolated(&checks, "/out/checks", &["--test-threads=1"]))?;
    let result = evaluate(exit, &transcript, |args| {
        if metadata_changed(second, &artifact(&probe, owner)?) {
            return None;
        }
        capture(isolated(&probe, "/out/probe", args))
    })?;
    if metadata_changed(&root, &fs::symlink_metadata(dir).ok()?)
        || metadata_changed(first, &artifact(&checks, owner)?)
        || metadata_changed(second, &artifact(&probe, owner)?)
    {
        return None;
    }
    Some(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ambiguous_libtest_results_never_start_probes() {
        for exit in [0, 101, 124, 137] {
            assert!(evaluate(exit, b"test result: ok. 5 passed\n", |_| {
                panic!("invalid transcript reached a probe")
            })
            .is_none());
        }
    }

    #[test]
    fn oracle_checks_raw_bytes_and_the_empty_panic_boundary() {
        let verify = |name: &str, code: &str, bytes: &[u8]| {
            check(ORACLE, &[name, code, INPUT], bytes).is_some()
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
