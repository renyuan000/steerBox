//! Linux build half of scripts/verify_empty_sum.sh. Never execute either artifact.
use super::{digest, CHECKS, COMMENT, FIXED, INTERFACE};
use crate::audit_store::AuditParent;
use crate::recovery_inspector::metadata_changed;
use crate::workspace_read::{read_single_link_regular_bounded, MAX_WORKSPACE_VERIFICATION_BYTES};
use serde_json::{json, Value};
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
const DIAGNOSTIC_LIMIT: usize = 1_048_576;
const DIAGNOSTIC_COUNT_LIMIT: usize = 16;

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

fn build_command(dir: &Path, driver: &str, diagnostics: bool) -> Command {
    let source = format!("{driver}.rs");
    let mut command = Command::new("/usr/bin/timeout");
    command
        .current_dir(dir)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(if diagnostics {
            Stdio::piped()
        } else {
            Stdio::null()
        })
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
    if diagnostics {
        command.arg("--error-format=json");
    }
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
    StageFailed {
        stage: &'static str,
        exit_code: i32,
        candidate_diagnostics: Option<Value>,
    },
    Uncertain,
}

fn bounded_stderr(mut stderr: impl Read) -> std::io::Result<(Vec<u8>, bool)> {
    let mut kept = Vec::with_capacity(DIAGNOSTIC_LIMIT.min(16 * 1024));
    let mut chunk = [0u8; 8192];
    let mut exceeded = false;
    loop {
        let count = stderr.read(&mut chunk)?;
        if count == 0 {
            break;
        }
        let retained = DIAGNOSTIC_LIMIT.saturating_sub(kept.len()).min(count);
        kept.extend_from_slice(&chunk[..retained]);
        exceeded |= retained != count;
    }
    Ok((kept, exceeded))
}

// Columns are one-based character positions; rustc byte ranges are half-open.
fn byte_position(source: &str, line: u64, column: u64) -> Option<usize> {
    let index = usize::try_from(line.checked_sub(1)?).ok()?;
    let col = usize::try_from(column.checked_sub(1)?).ok()?;
    let mut lines = source.split_inclusive('\n');
    let mut start = 0;
    for _ in 0..index {
        start += lines.next()?.len();
    }
    let row = lines.next()?.trim_end_matches(['\r', '\n']);
    let offset = row
        .char_indices()
        .map(|(i, _)| i)
        .chain([row.len()])
        .nth(col)?;
    Some(start + offset)
}

fn source_location(source: &str, line: u64, column: u64) -> Option<usize> {
    let offset = byte_position(source, line, column)?;
    let character = source.get(offset..)?.chars().next()?;
    (!matches!(character, '\r' | '\n')).then_some(offset)
}

// Construct the only representation permitted in a failure receipt. Inspection
// reconstructs it from the pinned intent and compares the entire object.
pub(super) fn projection(stage: &str, source: &str, diagnostics: &[Value]) -> Option<Value> {
    if !(1..=DIAGNOSTIC_COUNT_LIMIT).contains(&diagnostics.len()) {
        return None;
    }
    let first_code = diagnostics.first()?.get("code")?;
    for d in diagnostics {
        if d.as_object()?.len() != 3
            || &d["code"] != first_code
            || !matches!(d["code"].as_str()?, "E0308" | "E0425")
        {
            return None;
        }
        source_location(source, d["line"].as_u64()?, d["column"].as_u64()?)?;
    }
    let mut value = json!({
        "schema":"steerbox-rustc-candidate-diagnostic:1",
        "source_sha256":digest(source.as_bytes()), "stage":stage, "exit_code":1,
        "diagnostics":diagnostics,
    });
    let hash = digest(&serde_json::to_vec(&value).ok()?);
    value["sha256"] = json!(hash);
    Some(value)
}

fn candidate_diagnostic_projection(bytes: &[u8], stage: &str, source: &str) -> Option<Value> {
    if bytes.len() > DIAGNOSTIC_LIMIT || !bytes.ends_with(b"\n") {
        return None;
    }
    // Direct rustc emits newline-delimited diagnostics, not Cargo messages.
    let mut rows = std::str::from_utf8(bytes).ok()?.lines();
    let mut diagnostics: Vec<Value> = Vec::new();
    for line in rows.by_ref() {
        let row: Value = crate::recovery_input::decode_strict(line.as_bytes()).ok()?;
        if !supported_diagnostic_row(&row) {
            return None;
        }
        let spans = row.get("spans")?.as_array()?;
        let message = row.get("message")?.as_str()?;
        let code = row.get("code")?;
        if row.get("level")?.as_str()? != "error" {
            return None;
        }
        if code.is_null() && spans.is_empty() {
            let summary = match diagnostics.len() {
                0 => return None,
                1 => "aborting due to previous error".to_owned(),
                n => format!("aborting due to {n} previous errors"),
            };
            if message != summary || !row.get("children")?.as_array()?.is_empty() {
                return None;
            }
            let note: Value = crate::recovery_input::decode_strict(rows.next()?.as_bytes()).ok()?;
            if !supported_diagnostic_row(&note)
                || note.get("level")? != "failure-note"
                || !note.get("code")?.is_null()
                || !note.get("spans")?.as_array()?.is_empty()
                || !note.get("children")?.as_array()?.is_empty()
                || rows.next().is_some()
            {
                return None;
            }
            let first = diagnostics.first()?;
            let code = first.get("code")?.as_str()?;
            let expected =
                format!("For more information about this error, try `rustc --explain {code}`.");
            if note.get("message")?.as_str()? != expected {
                return None;
            }
            return projection(stage, source, &diagnostics);
        }
        if diagnostics.len() >= DIAGNOSTIC_COUNT_LIMIT {
            return None;
        }
        let mut primary = None;
        for span in spans {
            if !supported_span(span) {
                return None;
            }
            if span.get("is_primary")?.as_bool()? && primary.replace(span).is_some() {
                return None;
            }
        }
        let span = primary?;
        let start = source_location(
            source,
            span["line_start"].as_u64()?,
            span["column_start"].as_u64()?,
        )?;
        let end = byte_position(
            source,
            span["line_end"].as_u64()?,
            span["column_end"].as_u64()?,
        )?;
        if span.get("file_name")? != "src/totals.rs"
            || span["byte_start"].as_u64()? != start as u64
            || span["byte_end"].as_u64()? != end as u64
            || start >= end
        {
            return None;
        }
        diagnostics.push(json!({"code":code.get("code")?, "line":span.get("line_start")?, "column":span.get("column_start")?}));
    }
    None
}

fn supported_diagnostic_row(row: &Value) -> bool {
    let Some(object) = row.as_object() else {
        return false;
    };
    if object.len() != 6
        || !row.get("rendered").is_some_and(Value::is_string)
        || !row
            .get("children")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
    {
        return false;
    }
    let Some(code) = row.get("code") else {
        return false;
    };
    if let Some(code) = code.as_object() {
        if code
            .keys()
            .any(|key| !matches!(key.as_str(), "code" | "explanation"))
            || !code.get("code").is_some_and(Value::is_string)
            || !code.get("explanation").is_some_and(Value::is_string)
        {
            return false;
        }
    } else if !code.is_null() {
        return false;
    }
    true
}

fn supported_span(span: &Value) -> bool {
    let Some(object) = span.as_object() else {
        return false;
    };
    let fields = [
        "file_name",
        "byte_start",
        "byte_end",
        "line_start",
        "line_end",
        "column_start",
        "column_end",
        "is_primary",
        "text",
        "label",
        "suggested_replacement",
        "suggestion_applicability",
        "expansion",
    ];
    if object.len() != fields.len() || fields.iter().any(|field| !object.contains_key(*field)) {
        return false;
    }
    if !span["file_name"].is_string()
        || !span["byte_start"].is_u64()
        || !span["byte_end"].is_u64()
        || span["byte_end"].as_u64() < span["byte_start"].as_u64()
        || !span["line_start"].is_u64()
        || span["line_start"].as_u64() == Some(0)
        || span["line_end"].as_u64() < span["line_start"].as_u64()
        || !span["column_start"].is_u64()
        || span["column_start"].as_u64() == Some(0)
        || !span["column_end"].as_u64().is_some_and(|n| n > 0)
        || (span["line_start"] == span["line_end"]
            && span["column_end"].as_u64() < span["column_start"].as_u64())
        || !span["is_primary"].is_boolean()
        || !span["text"].as_array().is_some_and(|rows| {
            rows.iter().all(|row| {
                let Some(row) = row.as_object() else {
                    return false;
                };
                let (Some(text), Some(start), Some(end)) = (
                    row.get("text").and_then(Value::as_str),
                    row.get("highlight_start").and_then(Value::as_u64),
                    row.get("highlight_end").and_then(Value::as_u64),
                ) else {
                    return false;
                };
                row.len() == 3
                    && start > 0
                    && start <= end
                    && end <= text.chars().count() as u64 + 1
            })
        })
        || !(span["label"].is_null() || span["label"].is_string())
        || !(span["suggested_replacement"].is_null() || span["suggested_replacement"].is_string())
        || !(span["suggestion_applicability"].is_null()
            || span["suggestion_applicability"].is_string())
        || !span["expansion"].is_null()
    {
        return false;
    }
    true
}

fn run_candidate_compiler(
    dir: &Path,
    driver: &'static str,
    source_sha256: &str,
) -> Result<(std::process::ExitStatus, Option<Value>), CompileFailure> {
    let mut child = build_command(dir, driver, true)
        .spawn()
        .map_err(|_| CompileFailure::Uncertain)?;
    // Drain to EOF before waiting, even after exceeding the retention limit.
    let capture = child.stderr.take().map(bounded_stderr);
    let status = child.wait().map_err(|_| CompileFailure::Uncertain)?;
    let (bytes, exceeded) = capture
        .and_then(Result::ok)
        .ok_or(CompileFailure::Uncertain)?;
    let projection = match status.code() {
        Some(1) if !exceeded => {
            let totals = read_single_link_regular_bounded(
                &dir.join("totals.rs"),
                MAX_WORKSPACE_VERIFICATION_BYTES,
            )
            .map_err(|_| CompileFailure::Uncertain)?;
            if digest(&totals) != source_sha256 {
                return Err(CompileFailure::Uncertain);
            }
            std::str::from_utf8(&totals)
                .ok()
                .and_then(|source| candidate_diagnostic_projection(&bytes, driver, source))
        }
        _ => None,
    };
    Ok((status, projection))
}

fn build(
    dir: &Path,
    driver: &'static str,
    before: &Metadata,
    source_sha256: Option<&str>,
) -> Result<String, CompileFailure> {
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
    let (status, candidate_diagnostics) = if let Some(source) = source_sha256 {
        run_candidate_compiler(dir, driver, source)?
    } else {
        (
            build_command(dir, driver, false)
                .status()
                .map_err(|_| CompileFailure::Uncertain)?,
            None,
        )
    };
    let after = fs::symlink_metadata(&output).map_err(|_| CompileFailure::Uncertain)?;
    if (after.dev(), after.ino()) != (before.dev(), before.ino()) {
        return Err(CompileFailure::Uncertain);
    }
    if !status.success() {
        if let Some(source) = source_sha256 {
            if staged_inputs(dir).as_deref() != Some(source) || !tools_match() {
                return Err(CompileFailure::Uncertain);
            }
        }
        return Err(match status.code() {
            Some(exit_code) => CompileFailure::StageFailed {
                stage: driver,
                exit_code,
                candidate_diagnostics,
            },
            None => CompileFailure::Uncertain,
        });
    }
    executable_hash(&output.join("program"), before.uid(), PROGRAM_LIMIT, true)
        .ok_or(CompileFailure::Uncertain)
}

/// The caller owns this exclusive staging tree and the publication/approval binding.
pub(super) fn compile(dir: &Path, expected: &str) -> Result<(String, String), CompileFailure> {
    if !matches!(expected, COMMENT | FIXED) {
        return Err(CompileFailure::Uncertain);
    }
    compile_inner(dir, expected, false)
}

pub(super) fn compile_baseline(
    dir: &Path,
    expected: &str,
) -> Result<(String, String), CompileFailure> {
    if expected != super::ORIGINAL {
        return Err(CompileFailure::Uncertain);
    }
    compile_inner(dir, expected, false)
}

/// The caller owns this exclusive staging tree and verifies provenance and approval
/// for the exact totals.rs digest.
pub(super) fn compile_candidate(
    dir: &Path,
    expected_sha256: &str,
) -> Result<(String, String), CompileFailure> {
    compile_inner(dir, expected_sha256, true)
}

fn compile_inner(
    dir: &Path,
    expected_sha256: &str,
    capture_diagnostics: bool,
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
    let candidate_source_sha256 = capture_diagnostics.then_some(version.as_str());
    let checks_hash = build(dir, "checks", &checks, candidate_source_sha256)?;
    let program = dir.join("checks/program");
    let first = fs::symlink_metadata(&program).map_err(|_| CompileFailure::Uncertain)?;
    if staged_inputs(dir).as_deref() != Some(version.as_str()) {
        return Err(CompileFailure::Uncertain);
    }
    let probe_hash = build(dir, "probe", &probe, candidate_source_sha256)?;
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
    fn bounded_stderr_drains_excess_but_never_returns_it() {
        let input = vec![b'x'; DIAGNOSTIC_LIMIT + 17];
        let mut unread = input.as_slice();
        let (kept, exceeded) = bounded_stderr(&mut unread).unwrap();
        assert!(unread.is_empty());
        assert_eq!(
            bounded_stderr(kept.as_slice()).unwrap(),
            (kept.clone(), false)
        );
        assert_eq!(kept.len(), DIAGNOSTIC_LIMIT);
        assert!(exceeded);
        assert!(kept.iter().all(|byte| *byte == b'x'));

        let (kept, exceeded) = bounded_stderr(b"small diagnostic".as_slice()).unwrap();
        assert_eq!(kept, b"small diagnostic");
        assert!(!exceeded);
    }

    #[test]
    fn large_rustc_stderr_preserves_only_the_candidate_location() {
        let padding = "x".repeat(131_072);
        let source = format!("pub fn sum(_: &[i32]) -> i64 {{ missing_name /*{padding}*/ }}\n");
        let dir = stage_candidate(source.as_bytes());
        let Err(StageFailed {
            stage: "checks",
            exit_code: 1,
            candidate_diagnostics: Some(report),
        }) = compile_candidate(dir.path(), &digest(source.as_bytes()))
        else {
            panic!("missing large E0425 projection");
        };
        assert_eq!(
            report["diagnostics"],
            json!([{"code":"E0425","line":1,"column":32}])
        );
        assert!(!report.to_string().contains("missing_name"));
        assert_no_artifacts(dir.path());
    }

    #[test]
    fn byte_position_uses_utf8_offsets_and_crlf_lines() {
        let source = "\u{754c}x\r\ny\n";
        assert_eq!(byte_position(source, 1, 2), Some(3));
        assert_eq!(byte_position(source, 2, 1), Some(6));
        assert_eq!(byte_position(source, 3, 1), None);
        assert_eq!(byte_position(source, 4, 1), None);
        assert_eq!(byte_position("\tlast", 1, 6), Some(5));
        assert_eq!(byte_position("\tlast", 1, 7), None);
        assert_eq!(source_location("x\n", 1, 1), Some(0));
        assert_eq!(source_location("x\n", 1, 2), None);
        assert_eq!(source_location("\u{754c}\r\n", 1, 2), None);
    }

    #[test]
    fn diagnostic_projection_rejects_unknown_codes_and_extra_fields() {
        for diagnostic in [
            json!({"code":"E9999", "line":1, "column":1}),
            json!({"code":"E0308", "line":1, "column":1, "message":"leak"}),
            json!({"code":"E0308", "line":0, "column":1}),
        ] {
            assert!(projection("checks", "candidate", &[diagnostic]).is_none());
        }
    }

    #[test]
    fn diagnostic_rows_reject_unknown_fields_and_nested_children() {
        let valid = json!({
            "message":"mismatched types", "code":{"code":"E0308", "explanation":"details"},
            "level":"error", "spans":[], "children":[], "rendered":"untrusted rendering"
        });
        assert!(supported_diagnostic_row(&valid));

        let mut unknown = valid.clone();
        unknown["future_field"] = json!(true);
        assert!(!supported_diagnostic_row(&unknown));

        let mut child = valid;
        child["children"] = json!([{"message":"unclassified note"}]);
        assert!(!supported_diagnostic_row(&child));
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
    fn fixed_compiler_projects_only_recognized_candidate_failures() {
        assert!(
            tools_match(),
            "the fixed build toolchain must be calibrated"
        );
        let baseline = stage_candidate(super::super::ORIGINAL_BYTES);
        assert!(compile_baseline(baseline.path(), super::super::ORIGINAL).is_ok());

        let source = b"pub fn sum(_: &[i32]) -> i64 { missing_name }\n";
        let dir = stage_candidate(source);
        let hash = digest(source);
        assert_eq!(compile_baseline(dir.path(), &hash), Err(Uncertain));
        let Err(StageFailed {
            stage: "checks",
            exit_code: 1,
            candidate_diagnostics: Some(report),
        }) = compile_candidate(dir.path(), &hash)
        else {
            panic!("missing E0425 projection");
        };
        assert_eq!(report["source_sha256"], hash);
        assert_eq!(report["diagnostics"][0]["code"], "E0425");
        assert_no_artifacts(dir.path());

        let mixed = b"pub fn sum(_: &[i32]) -> i64 { let _: i64 = \"bad\"; not::found() }\n";
        let dir = stage_candidate(mixed);
        assert_eq!(
            compile_candidate(dir.path(), &digest(mixed)),
            Err(StageFailed {
                stage: "checks",
                exit_code: 1,
                candidate_diagnostics: None,
            })
        );
        assert_no_artifacts(dir.path());
    }

    #[test]
    fn fixed_compiler_binds_unicode_span_columns_to_candidate_bytes() {
        let source = "pub fn sum(_: &[i32]) -> i64 { let _猫 = 1; missing_name }\n";
        let dir = stage_candidate(source.as_bytes());
        let Err(StageFailed {
            stage: "checks",
            exit_code: 1,
            candidate_diagnostics: Some(report),
        }) = compile_candidate(dir.path(), &digest(source.as_bytes()))
        else {
            panic!("missing Unicode E0425 projection");
        };
        let byte_column = source.find("missing_name").unwrap();
        let expected_column = source[..byte_column].chars().count();
        assert_ne!(byte_column, expected_column);
        assert_eq!(
            report["diagnostics"],
            json!([{"code":"E0425","line":1,"column":expected_column + 1}])
        );
        assert_no_artifacts(dir.path());
    }

    #[test]
    fn diagnostic_stream_requires_a_complete_consistent_trailer() {
        let error = json!({
            "level":"error", "code":{"code":"E0308", "explanation":"private"},
            "message":"private", "children":[], "rendered":"private",
            "spans":[{
                "file_name":"src/totals.rs", "byte_start":23, "byte_end":24,
                "line_start":2, "line_end":2, "column_start":22, "column_end":23,
                "is_primary":true, "text":[{"text":"012345678901234567890x", "highlight_start":22, "highlight_end":23}],
                "label":null, "suggested_replacement":null,
                "suggestion_applicability":null, "expansion":null
            }]
        });
        let summary = json!({
            "level":"error", "code":null, "message":"aborting due to previous error",
            "spans":[], "children":[], "rendered":"private"
        });
        let note = json!({
            "level":"failure-note", "code":null, "children":[], "spans":[], "rendered":"private",
            "message":"For more information about this error, try \x60rustc --explain E0308\x60."
        });
        let source = "a\n012345678901234567890x\n";
        let parse = |s: &str| candidate_diagnostic_projection(s.as_bytes(), "checks", source);
        let stream = format!("{error}\n{summary}\n{note}\n");
        let report = parse(&stream).unwrap();
        assert_eq!(
            report["diagnostics"],
            json!([{"code":"E0308","line":2,"column":22}])
        );
        assert!(!report.to_string().contains("private"));
        assert!(parse(stream.trim_end()).is_none());
        assert!(parse(&format!("{error}\n{summary}\n")).is_none());
        assert!(parse(&format!("{stream}{error}\n")).is_none());
        let mut bad_note = note.clone();
        bad_note["unknown"] = json!(true);
        assert!(parse(&format!("{error}\n{summary}\n{bad_note}\n")).is_none());
        let duplicate = format!("{{\"level\":\"error\",{}", &error.to_string()[1..]);
        assert!(parse(&format!("{duplicate}\n{summary}\n{note}\n")).is_none());
        let mut foreign = error.clone();
        foreign["spans"][0]["file_name"] = json!("../totals.rs");
        assert!(parse(&format!("{foreign}\n{summary}\n{note}\n")).is_none());
        let mut extended_span = error.clone();
        extended_span["spans"][0]["future_field"] = json!(true);
        assert!(parse(&format!("{extended_span}\n{summary}\n{note}\n")).is_none());
        let mut shifted = error.clone();
        shifted["spans"][0]["byte_start"] = json!(22);
        assert!(parse(&format!("{shifted}\n{summary}\n{note}\n")).is_none());
        let mut extended_text = error.clone();
        extended_text["spans"][0]["text"][0]["future_field"] = json!(true);
        assert!(parse(&format!("{extended_text}\n{summary}\n{note}\n")).is_none());
        let mut out_of_bounds_highlight = error.clone();
        out_of_bounds_highlight["spans"][0]["text"][0]["text"] = json!("source");
        assert!(parse(&format!("{out_of_bounds_highlight}\n{summary}\n{note}\n")).is_none());
        let mut different = error.clone();
        different["code"]["code"] = json!("E0425");
        let mut two = summary.clone();
        two["message"] = json!("aborting due to 2 previous errors");
        assert!(parse(&format!("{error}\n{different}\n{two}\n{note}\n")).is_none());
        for n in [2, DIAGNOSTIC_COUNT_LIMIT, DIAGNOSTIC_COUNT_LIMIT + 1] {
            let mut end = summary.clone();
            end["message"] = json!(format!("aborting due to {n} previous errors"));
            let rows = format!("{error}\n").repeat(n);
            let result = parse(&format!("{rows}{end}\n{note}\n"));
            assert_eq!(result.is_some(), n <= DIAGNOSTIC_COUNT_LIMIT);
        }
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
                candidate_diagnostics: None,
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
                candidate_diagnostics: None,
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
            let cmd = build_command(dir, driver, false);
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
