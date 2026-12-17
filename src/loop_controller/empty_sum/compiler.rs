//! Linux build half of scripts/verify_empty_sum.sh. Never execute either artifact.
use super::{digest, CHECKS, COMMENT, FIXED, INTERFACE};
use crate::audit_store::AuditParent;
use crate::recovery_inspector::metadata_changed;
use crate::workspace_read::{read_single_link_regular_bounded, MAX_WORKSPACE_VERIFICATION_BYTES};
use std::fs::{self, Metadata};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};

const RUSTC: &str = "/usr/bin/rustc";
const BWRAP: &str = "/usr/bin/bwrap";
const RUSTC_HASH: &str = "sha256:30f44b1c46d23f193558f3b7e31f2ac1cead33c076f72d9dc6efcb2800d2d327";
const BWRAP_HASH: &str = "sha256:e318903862396f96de3df57264e0158682b952fd3fb53ac23d876413e7b30f71";
const PROBE_HASH: &str = "sha256:1602a8ce634a9178553a80534fbefa3a368b5fa24954db008e9f66e2da49555a";
const PROGRAM_LIMIT: u64 = 33_554_432;

fn executable_hash(path: &Path, owner: u32, limit: u64, sync: bool) -> Option<String> {
    let parent = AuditParent::open(path, false).ok()??;
    let file = parent.open_read_candidate().ok()??;
    let before = file.metadata().ok()?;
    if !before.is_file()
        || before.nlink() != 1
        || before.uid() != owner
        || before.mode() & 0o7022 != 0
        || before.mode() & 0o100 == 0
        || !(1..=limit).contains(&before.len())
    {
        return None;
    }
    let mut bytes = Vec::with_capacity(before.len() as usize);
    (&file).take(limit + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 != before.len() {
        return None;
    }
    let hash = digest(&bytes);
    if sync {
        file.sync_all().ok()?;
        parent.sync_directory().ok()?;
    }
    if metadata_changed(&before, &file.metadata().ok()?)
        || metadata_changed(&before, &fs::symlink_metadata(path).ok()?)
    {
        return None;
    }
    Some(hash)
}

pub(super) fn tools_match() -> bool {
    [(RUSTC, RUSTC_HASH), (BWRAP, BWRAP_HASH)]
        .into_iter()
        .all(|(path, expected)| {
            executable_hash(Path::new(path), 0, 128 * 1024 * 1024, false).as_deref()
                == Some(expected)
        })
}

fn staged_inputs(dir: &Path) -> Option<String> {
    for (name, expected) in [
        ("checks.rs", CHECKS),
        ("probe.rs", PROBE_HASH),
        ("lib.rs", INTERFACE),
    ] {
        let bytes =
            read_single_link_regular_bounded(&dir.join(name), MAX_WORKSPACE_VERIFICATION_BYTES)
                .ok()?;
        if digest(&bytes) != expected {
            return None;
        }
    }
    let totals =
        read_single_link_regular_bounded(&dir.join("totals.rs"), MAX_WORKSPACE_VERIFICATION_BYTES)
            .ok()?;
    Some(digest(&totals))
}

fn build_command(dir: &Path, driver: &str) -> Command {
    let source = format!("{driver}.rs");
    let mut command = Command::new("/usr/bin/timeout");
    command
        .current_dir(dir)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .args([
            "-k",
            "1",
            "20",
            "/usr/bin/prlimit",
            "--core=0",
            "--nofile=128",
        ])
        .args(["--cpu=10", "--as=2147483648"])
        .arg(format!("--fsize={PROGRAM_LIMIT}"))
        .args(["--", BWRAP, "--unshare-all", "--unshare-user"])
        .args(["--disable-userns", "--assert-userns-disabled"])
        .args([
            "--new-session",
            "--die-with-parent",
            "--clearenv",
            "--cap-drop",
            "ALL",
        ])
        .args(["--ro-bind", "/usr/lib", "/usr/lib"])
        .args(["--ro-bind", "/usr/lib64", "/usr/lib64"])
        .args([
            "--symlink",
            "usr/lib",
            "/lib",
            "--symlink",
            "usr/lib64",
            "/lib64",
        ])
        .args([
            "--setenv", "PATH", "/usr/bin", "--dev", "/dev", "--proc", "/proc",
        ])
        .args(["--size", "67108864", "--tmpfs", "/tmp"])
        .args(["--ro-bind", RUSTC, RUSTC])
        .args(["--ro-bind", "/usr/bin/gcc-13", "/usr/bin/cc"])
        .args(["--ro-bind", "/usr/bin/ld", "/usr/bin/ld"])
        .args(["--ro-bind", "/usr/libexec/gcc", "/usr/libexec/gcc"])
        .arg("--ro-bind")
        .arg(dir.join(&source))
        .arg(format!("/src-check/{source}"))
        .arg("--ro-bind")
        .arg(dir.join("lib.rs"))
        .arg("/src-check/src/lib.rs")
        .arg("--ro-bind")
        .arg(dir.join("totals.rs"))
        .arg("/src-check/src/totals.rs")
        .arg("--bind")
        .arg(dir.join(driver))
        .args(["/out", "--chdir", "/src-check", "--remount-ro", "/", "--"])
        .args([RUSTC, "--edition=2021"]);
    if driver == "checks" {
        command.arg("--test");
    }
    command.args([source.as_str(), "-o", "/out/program"]);
    // SAFETY: only change the child umask; no allocation or locking after fork.
    unsafe {
        command.pre_exec(|| {
            libc::umask(0o077);
            Ok(())
        });
    }
    command
}

fn empty_output(path: &Path, owner: u32) -> Option<Metadata> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_dir()
        || meta.uid() != owner
        || meta.mode() & 0o7022 != 0
        || fs::read_dir(path).ok()?.next().is_some()
    {
        return None;
    }
    Some(meta)
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum CompileFailure {
    StageFailed { stage: &'static str, exit_code: i32 },
    Uncertain,
}

fn build(dir: &Path, driver: &'static str, before: &Metadata) -> Result<String, CompileFailure> {
    let output = dir.join(driver);
    if !tools_match()
        || metadata_changed(
            before,
            &fs::symlink_metadata(&output).map_err(|_| CompileFailure::Uncertain)?,
        )
    {
        return Err(CompileFailure::Uncertain);
    }
    // This is the wrapper's exit status, not a diagnosis of the candidate source.
    let status = build_command(dir, driver)
        .status()
        .map_err(|_| CompileFailure::Uncertain)?;
    if !status.success() {
        return Err(match status.code() {
            Some(exit_code) => CompileFailure::StageFailed {
                stage: driver,
                exit_code,
            },
            None => CompileFailure::Uncertain,
        });
    }
    let after = fs::symlink_metadata(&output).map_err(|_| CompileFailure::Uncertain)?;
    if (after.dev(), after.ino()) != (before.dev(), before.ino()) {
        return Err(CompileFailure::Uncertain);
    }
    executable_hash(&output.join("program"), before.uid(), PROGRAM_LIMIT, true)
        .ok_or(CompileFailure::Uncertain)
}

/// The caller owns this exclusive staging tree and the publication/approval binding.
pub(super) fn compile(dir: &Path, expected: &str) -> Result<(String, String), CompileFailure> {
    if !matches!(expected, COMMENT | FIXED) {
        return Err(CompileFailure::Uncertain);
    }
    compile_candidate(dir, expected)
}

/// The caller owns this exclusive staging tree and verifies provenance and approval
/// for the exact totals.rs digest.
pub(super) fn compile_candidate(
    dir: &Path,
    expected_sha256: &str,
) -> Result<(String, String), CompileFailure> {
    if !dir.is_absolute() {
        return Err(CompileFailure::Uncertain);
    }
    let root = AuditParent::open(&dir.join("checks.rs"), false)
        .ok()
        .flatten()
        .ok_or(CompileFailure::Uncertain)?;
    let meta = root
        .directory_metadata()
        .map_err(|_| CompileFailure::Uncertain)?;
    // SAFETY: geteuid has no arguments and cannot fail.
    if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o7777 != 0o700 {
        return Err(CompileFailure::Uncertain);
    }
    let checks = empty_output(&dir.join("checks"), meta.uid()).ok_or(CompileFailure::Uncertain)?;
    let probe = empty_output(&dir.join("probe"), meta.uid()).ok_or(CompileFailure::Uncertain)?;
    let version = staged_inputs(dir).ok_or(CompileFailure::Uncertain)?;
    if version != expected_sha256 {
        return Err(CompileFailure::Uncertain);
    }
    let checks_hash = build(dir, "checks", &checks)?;
    let program = dir.join("checks/program");
    let first = fs::symlink_metadata(&program).map_err(|_| CompileFailure::Uncertain)?;
    if staged_inputs(dir).as_deref() != Some(version.as_str()) {
        return Err(CompileFailure::Uncertain);
    }
    let probe_hash = build(dir, "probe", &probe)?;
    root.sync_directory()
        .map_err(|_| CompileFailure::Uncertain)?;
    let final_dir = fs::symlink_metadata(dir).map_err(|_| CompileFailure::Uncertain)?;
    let final_program = fs::symlink_metadata(program).map_err(|_| CompileFailure::Uncertain)?;
    if metadata_changed(&meta, &final_dir)
        || metadata_changed(&first, &final_program)
        || staged_inputs(dir).as_deref() != Some(version.as_str())
    {
        return Err(CompileFailure::Uncertain);
    }
    Ok((checks_hash, probe_hash))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use CompileFailure::{StageFailed, Uncertain};

    fn stage_candidate(totals: &[u8]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        for (name, bytes) in [
            (
                "lib.rs",
                include_bytes!("../../../docs/fixtures/empty-sum-v1/src/lib.rs").as_slice(),
            ),
            (
                "checks.rs",
                include_bytes!("../../../docs/fixtures/empty-sum-v1/checks.rs").as_slice(),
            ),
            (
                "probe.rs",
                include_bytes!("../../../scripts/empty_sum_probe.rs").as_slice(),
            ),
            ("totals.rs", totals),
        ] {
            let path = dir.path().join(name);
            fs::write(&path, bytes).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        for driver in ["checks", "probe"] {
            let path = dir.path().join(driver);
            fs::create_dir(&path).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        dir
    }

    fn assert_no_artifacts(dir: &Path) {
        for driver in ["checks", "probe"] {
            assert!(fs::read_dir(dir.join(driver)).unwrap().next().is_none());
        }
    }

    #[test]
    fn candidate_digest_is_unrestricted_but_all_other_inputs_remain_fixed() {
        let candidate =
            b"pub fn sum(values: &[i32]) -> i64 { values.iter().map(|&v| i64::from(v)).sum() }\n";
        let expected = digest(candidate);
        assert!(!matches!(expected.as_str(), COMMENT | FIXED));
        let dir = stage_candidate(candidate);
        assert_eq!(staged_inputs(dir.path()), Some(expected.clone()));
        for name in ["lib.rs", "checks.rs", "probe.rs"] {
            let dir = stage_candidate(candidate);
            fs::write(dir.path().join(name), b"// changed fixed input\n").unwrap();
            assert_eq!(staged_inputs(dir.path()), None, "{name}");
            assert_eq!(
                compile_candidate(dir.path(), &expected),
                Err(Uncertain),
                "{name}"
            );
            assert_no_artifacts(dir.path());
        }
    }

    #[test]
    fn legacy_whitelist_and_candidate_digest_mismatch_refuse_before_building() {
        let candidate = b"pub fn sum(_: &[i32]) -> i64 { 7 }\n";
        let dir = stage_candidate(candidate);
        let expected = digest(candidate);
        assert!(!matches!(expected.as_str(), COMMENT | FIXED));
        for hash in [&expected, COMMENT, FIXED] {
            assert_eq!(compile(dir.path(), hash), Err(Uncertain));
            assert_no_artifacts(dir.path());
        }
        for hash in ["", "invalid", COMMENT, FIXED] {
            assert_eq!(compile_candidate(dir.path(), hash), Err(Uncertain));
            assert_no_artifacts(dir.path());
        }
    }

    #[test]
    fn candidate_builds_checks_and_probe_without_running_either() {
        // Either artifact would fail if executed, while both must compile.
        let candidate = b"pub fn sum(_: &[i32]) -> i64 { panic!(\"must not execute\") }\n";
        let dir = stage_candidate(candidate);
        let expected = digest(candidate);
        let (checks, probe) = compile_candidate(dir.path(), &expected).unwrap();
        for (driver, hash) in [("checks", checks), ("probe", probe)] {
            assert_eq!(
                hash,
                digest(&fs::read(dir.path().join(driver).join("program")).unwrap())
            );
            assert_eq!(fs::read_dir(dir.path().join(driver)).unwrap().count(), 1);
        }
        assert_eq!(staged_inputs(dir.path()), Some(expected.clone()));
        assert_eq!(compile_candidate(dir.path(), &expected), Err(Uncertain));
    }

    #[test]
    fn failed_checks_compile_does_not_build_probe() {
        let candidate = b"pub fn sum(_: &[i32]) -> i64 { this is invalid Rust }\n";
        let dir = stage_candidate(candidate);
        assert!(
            tools_match(),
            "the fixed build toolchain must be calibrated"
        );
        assert_eq!(
            compile_candidate(dir.path(), &digest(candidate)),
            Err(StageFailed {
                stage: "checks",
                exit_code: 1,
            })
        );
        assert_no_artifacts(dir.path());
    }

    #[test]
    fn failed_probe_compile_keeps_checks_artifact_and_refuses_reentry() {
        let candidate = b"#[cfg(test)]\npub fn sum(_: &[i32]) -> i64 { 0 }\n";
        let dir = stage_candidate(candidate);
        let expected = digest(candidate);
        assert_eq!(
            compile_candidate(dir.path(), &expected),
            Err(StageFailed {
                stage: "probe",
                exit_code: 1,
            })
        );
        let checks = dir.path().join("checks/program");
        let checks_hash = executable_hash(
            &checks,
            dir.path().metadata().unwrap().uid(),
            PROGRAM_LIMIT,
            true,
        )
        .unwrap();
        assert!(fs::read_dir(dir.path().join("probe"))
            .unwrap()
            .next()
            .is_none());
        assert_eq!(staged_inputs(dir.path()), Some(expected.clone()));
        assert_eq!(compile_candidate(dir.path(), &expected), Err(Uncertain));
        assert_eq!(digest(&fs::read(checks).unwrap()), checks_hash);
    }

    #[test]
    fn drivers_have_separate_mounts_and_only_checks_uses_libtest() {
        let dir = Path::new("/private/stage with spaces");
        for (driver, other) in [("checks", "probe"), ("probe", "checks")] {
            let cmd = build_command(dir, driver);
            assert_eq!(cmd.get_program(), "/usr/bin/timeout");
            let args: Vec<_> = cmd.get_args().map(|s| s.to_str().unwrap()).collect();
            assert!(args.windows(2).any(|w| w == [BWRAP, "--unshare-all"]));
            assert_eq!(args.contains(&"--test"), driver == "checks");
            assert!(!args.iter().any(|a| a.contains(other)));
            let destination = dir.join(driver);
            let mounts: Vec<_> = args.windows(3).filter(|w| w[0] == "--bind").collect();
            assert_eq!(mounts.len(), 1);
            assert_eq!(mounts[0], ["--bind", destination.to_str().unwrap(), "/out"]);
        }
    }

    #[test]
    fn refuses_stale_outputs_and_unsafe_programs_without_spawning() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let owner = root.metadata().unwrap().uid();
        let path = root.join("program");
        let hash = || executable_hash(&path, owner, PROGRAM_LIMIT, true);
        assert!(empty_output(root, owner).is_some());
        fs::write(&path, b"synthetic").unwrap();
        assert!(empty_output(root, owner).is_none());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(hash().is_none());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(hash(), Some(digest(b"synthetic")));
        let alias = root.join("alias");
        fs::hard_link(&path, &alias).unwrap();
        assert!(hash().is_none());
        fs::remove_file(&alias).unwrap();
        symlink(&path, &alias).unwrap();
        assert!(executable_hash(&alias, owner, PROGRAM_LIMIT, true).is_none());
        let file = fs::File::create(&path).unwrap();
        assert!(hash().is_none());
        file.set_len(PROGRAM_LIMIT + 1).unwrap();
        assert!(hash().is_none());
    }
}
