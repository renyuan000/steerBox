//! Review one replacement against host-selected source versions.

use super::{read_authorized_source, MAX_OUTPUT_BYTES};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;
use thiserror::Error;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum PreviewError {
    #[error("invalid source patch input")]
    Input,
    #[error("source path or version unavailable")]
    Source,
    #[error("source patch must match exactly once")]
    Match,
    #[error("invalid source patch result")]
    Result,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Patch {
    expected: String,
    replacement: String,
}

#[derive(Debug, Serialize)]
pub struct SourcePreview {
    status: &'static str,
    before_sha256: String,
    after_sha256: String,
    start_line: usize,
    written: bool,
    tests_run: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Proposal {
    decision: String,
    summary: String,
    action: crate::model_contracts::ModelActionEnvelope,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProposedChange {
    path: String,
    expected: String,
    replacement: String,
}

/// Contains source text for private review. Do not persist in the audit log.
#[derive(Serialize)]
pub struct SourceProposal {
    #[serde(flatten)]
    preview: SourcePreview,
    patch: Patch,
}

#[derive(Serialize)]
pub struct ScopedProposal {
    pub(crate) path: String,
    #[serde(flatten)]
    proposal: SourceProposal,
}

fn reviewable(text: &str) -> bool {
    if text.chars().any(|c| {
        (c.is_control() && !matches!(c, '\n' | '\t' | '\r'))
            || matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    }) || text.split("\r\n").any(|line| line.contains('\r')) {
        return false;
    }
    let Ok(clean) = crate::redaction::redact_text(text) else {
        return false;
    };
    // Redaction also normalizes complete JSON fragments. Compare their values,
    // rejecting duplicate keys and retaining the original bytes for the patch.
    clean == text
        || crate::recovery_input::decode_strict::<serde_json::Value>(text.as_bytes()).is_ok_and(
            |value| {
                serde_json::from_str::<serde_json::Value>(&clean)
                    .is_ok_and(|redacted| redacted == value)
            },
        )
}

/// The host selects the protocol. A complete JSON document alone is not
/// evidence of a finished generation. Usage accounting remains with the host.
pub fn review_provider_response(
    workspace: &Path,
    relative: &str,
    digest: &str,
    protocol: &str,
    response: &crate::provider_adapter::ProviderResponse,
) -> Result<SourceProposal, PreviewError> {
    validate_provider_response(protocol, response)?;
    review(workspace, relative, digest, response.text.as_bytes())
}

/// Review the original decision against every version supplied to the provider.
pub fn review_scoped_provider_response(
    workspace: &Path,
    versions: &BTreeMap<String, String>,
    protocol: &str,
    response: &crate::provider_adapter::ProviderResponse,
) -> Result<ScopedProposal, PreviewError> {
    validate_provider_response(protocol, response)?;
    review_scoped(workspace, versions, response.text.as_bytes())
}

fn validate_provider_response(
    protocol: &str,
    response: &crate::provider_adapter::ProviderResponse,
) -> Result<(), PreviewError> {
    use crate::runtime_config::{
        ANTHROPIC_MESSAGES_PROTOCOL, OPENAI_COMPATIBLE_CHAT_PROTOCOL, OPENAI_RESPONSES_PROTOCOL,
    };
    let messages = match protocol {
        ANTHROPIC_MESSAGES_PROTOCOL => true,
        OPENAI_COMPATIBLE_CHAT_PROTOCOL | OPENAI_RESPONSES_PROTOCOL => false,
        _ => return Err(PreviewError::Input),
    };
    crate::provider_recovery::validate_generation(response, messages)
        .map_err(|_| PreviewError::Input)?;
    if !response
        .usage
        .as_ref()
        .is_some_and(|usage| usage.prompt_tokens.is_some() && usage.completion_tokens.is_some())
    {
        return Err(PreviewError::Input);
    }
    Ok(())
}

/// Validate the original response before duplicate keys can be lost in a JSON value.
pub fn review(
    workspace: &Path,
    relative: &str,
    digest: &str,
    input: impl Read,
) -> Result<SourceProposal, PreviewError> {
    let change = parse_change(input)?;
    if change.path != relative {
        return Err(PreviewError::Input);
    }
    if !valid_target(workspace, relative) {
        return Err(PreviewError::Source);
    }
    let source = read_authorized_source(&workspace.join(relative), digest)
        .map_err(|_| PreviewError::Source)?;
    review_change(change, digest, source)
}

/// Offline review against a caller-supplied set of exact file versions.
/// Only caller paths are opened, after checking the proposed target is a member.
pub fn review_scoped(
    workspace: &Path,
    versions: &BTreeMap<String, String>,
    input: impl Read,
) -> Result<ScopedProposal, PreviewError> {
    prepare_scoped(workspace, versions, input).map(|(proposal, _)| proposal)
}

pub(crate) fn validate_proposal_scope(
    workspace: &Path,
    versions: &BTreeMap<String, String>,
) -> Result<(), PreviewError> {
    if !(1..=8).contains(&versions.len())
        || versions
            .keys()
            .any(|path| !valid_target(workspace, path) || !reviewable(path))
    {
        return Err(PreviewError::Source);
    }
    Ok(())
}

pub(crate) fn prepare_scoped(
    workspace: &Path,
    versions: &BTreeMap<String, String>,
    input: impl Read,
) -> Result<(ScopedProposal, PreparedPatch), PreviewError> {
    validate_proposal_scope(workspace, versions)?;
    let change = parse_change(input)?;
    let (path, digest) = versions
        .get_key_value(&change.path)
        .ok_or(PreviewError::Input)?;
    let selected = read_version_set(workspace, versions, path)?;
    let patch = Patch {
        expected: change.expected,
        replacement: change.replacement,
    };
    let prepared = prepare_change(selected, &patch)?;
    let proposal = SourceProposal {
        preview: prepared.summary("proposed", digest),
        patch,
    };
    Ok((
        ScopedProposal {
            path: path.clone(),
            proposal,
        },
        prepared,
    ))
}

/// Replay a reviewed decision against caller-supplied original bytes, without
/// consulting the workspace where the candidate may already be published.
#[cfg(target_os = "linux")]
pub(crate) fn replay_candidate_digest(
    relative: &str,
    original: &str,
    decision: &[u8],
) -> Option<String> {
    let change = parse_change(decision).ok()?;
    if change.path != relative
        || !valid_target(Path::new("/workspace"), relative)
        || !reviewable(relative)
        || original.len() > MAX_OUTPUT_BYTES
        || original.contains('\0')
    {
        return None;
    }
    let patch = Patch {
        expected: change.expected,
        replacement: change.replacement,
    };
    let prepared = prepare_change(original.to_owned(), &patch).ok()?;
    Some(prepared.after_sha256)
}

// The controller rechecks the previously validated immutable map before publication.
pub(crate) fn read_version_set(
    workspace: &Path,
    versions: &BTreeMap<String, String>,
    path: &str,
) -> Result<String, PreviewError> {
    let mut selected = None;
    let mut total = 0;
    for (file, version) in versions {
        let source = read_authorized_source(&workspace.join(file), version)
            .map_err(|_| PreviewError::Source)?;
        total += source.len();
        if total > 32 * 1024 {
            return Err(PreviewError::Source);
        }
        if file == path {
            selected = Some(source);
        }
    }
    selected.ok_or(PreviewError::Source)
}

fn parse_change(input: impl Read) -> Result<ProposedChange, PreviewError> {
    let proposal: Proposal = crate::recovery_input::decode_strict(&read_input(input)?)
        .map_err(|_| PreviewError::Input)?;
    let action = proposal.action;
    if proposal.decision != "complete_loop"
        || proposal.summary.trim().is_empty()
        || !reviewable(&proposal.summary)
        || action.validate().is_err()
        || action.tool_id != "propose_source_patch"
        || action.path_scope.root != "/workspace"
        || action.verification.verifier_tool_id != "preview_source"
    {
        return Err(PreviewError::Input);
    }
    let change: ProposedChange =
        serde_json::from_value(action.parameters).map_err(|_| PreviewError::Input)?;
    if action.path_scope.allowed_paths != [change.path.as_str()]
        || action.verification.parameters != serde_json::json!({"path": change.path})
        || !reviewable(&change.expected)
        || !reviewable(&change.replacement)
    {
        return Err(PreviewError::Input);
    }
    Ok(change)
}

fn review_change(
    change: ProposedChange,
    digest: &str,
    source: String,
) -> Result<SourceProposal, PreviewError> {
    let patch = Patch {
        expected: change.expected,
        replacement: change.replacement,
    };
    let preview = prepare_change(source, &patch)?.summary("proposed", digest);
    Ok(SourceProposal { preview, patch })
}

/// The caller supplies the target and digest separately. Patch input cannot
/// redirect the read, authorize a write, or select a verification command.
pub fn preview(
    workspace: &Path,
    relative: &str,
    digest: &str,
    input: impl Read,
) -> Result<SourcePreview, PreviewError> {
    let patch = prepare(workspace, relative, digest, input)?;
    Ok(patch.summary("preview", digest))
}

pub(crate) struct PreparedPatch {
    pub source: String,
    pub candidate: String,
    pub after_sha256: String,
    start_line: usize,
}

impl PreparedPatch {
    fn summary(&self, status: &'static str, digest: &str) -> SourcePreview {
        SourcePreview {
            status,
            before_sha256: digest.to_owned(),
            after_sha256: self.after_sha256.clone(),
            start_line: self.start_line,
            written: false,
            tests_run: false,
        }
    }
}

pub(crate) fn valid_target(workspace: &Path, relative: &str) -> bool {
    const EXTENSIONS: &[&str] = &[
        "rs", "py", "go", "js", "ts", "tsx", "jsx", "c", "h", "cpp", "hpp", "java",
    ];
    let target = Path::new(relative);
    workspace.is_absolute()
        && workspace.parent().is_some()
        && workspace
            .components()
            .collect::<std::path::PathBuf>()
            .as_os_str()
            == workspace.as_os_str()
        && !workspace
            .components()
            .any(|c| c == std::path::Component::ParentDir)
        && relative.starts_with("src/")
        && !relative.chars().any(char::is_control)
        && crate::workspace_edit::safe_relative_path(relative).as_deref() == Some(relative)
        && !relative.split('/').any(|part| part.starts_with('.'))
        && target
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|ext| EXTENSIONS.contains(&ext))
}

pub(crate) fn prepare(
    workspace: &Path,
    relative: &str,
    digest: &str,
    input: impl Read,
) -> Result<PreparedPatch, PreviewError> {
    if !valid_target(workspace, relative) {
        return Err(PreviewError::Source);
    }
    let bytes = read_input(input)?;
    let patch: Patch = serde_json::from_slice(&bytes).map_err(|_| PreviewError::Input)?;
    let source = read_authorized_source(&workspace.join(relative), digest)
        .map_err(|_| PreviewError::Source)?;
    prepare_change(source, &patch)
}

fn prepare_change(source: String, patch: &Patch) -> Result<PreparedPatch, PreviewError> {
    let (candidate, start_line) = splice(&source, &patch.expected, &patch.replacement)?;
    Ok(PreparedPatch {
        after_sha256: format!("sha256:{:x}", Sha256::digest(candidate.as_bytes())),
        source,
        candidate,
        start_line,
    })
}

fn read_input(input: impl Read) -> Result<Vec<u8>, PreviewError> {
    const MAX_INPUT: usize = 64 * 1024;
    let mut bytes = Vec::new();
    input
        .take(MAX_INPUT as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| PreviewError::Input)?;
    if bytes.len() > MAX_INPUT || !bytes.trim_ascii_start().starts_with(b"{") {
        return Err(PreviewError::Input);
    }
    Ok(bytes)
}

fn splice(
    source: &str,
    expected: &str,
    replacement: &str,
) -> Result<(String, usize), PreviewError> {
    if expected.trim().is_empty() || expected == replacement {
        return Err(PreviewError::Input);
    }
    // The last match may overlap the first (e.g. "aa" in "aaa").
    let start = source.find(expected).ok_or(PreviewError::Match)?;
    if source.rfind(expected) != Some(start) {
        return Err(PreviewError::Match);
    }
    let size = source.len() - expected.len() + replacement.len();
    if size > MAX_OUTPUT_BYTES || replacement.contains('\0') {
        return Err(PreviewError::Result);
    }
    let prefix = &source[..start];
    let mut candidate = String::with_capacity(size);
    candidate.push_str(prefix);
    candidate.push_str(replacement);
    candidate.push_str(&source[start + expected.len()..]);
    if candidate.trim().is_empty()
        || !crate::redaction::redact_text(&candidate).is_ok_and(|clean| clean == candidate)
    {
        return Err(PreviewError::Result);
    }
    Ok((
        candidate,
        1 + prefix.bytes().filter(|&b| b == b'\n').count(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    const DECISION: &[u8] = br#"{
        "decision":"complete_loop", "summary":"Replace one expression",
        "action":{
            "schema_version":1, "action_id":"fix", "tool_id":"propose_source_patch",
            "parameters":{"path":"src/totals.rs","expected":"old","replacement":"new"},
            "path_scope":{"root":"/workspace","allowed_paths":["src/totals.rs"]},
            "verification":{"verifier_tool_id":"preview_source","parameters":{"path":"src/totals.rs"}}
        }
    }"#;

    #[cfg(target_os = "linux")]
    #[test]
    fn replay_candidate_digest_preserves_original_bytes_outside_the_replacement() {
        let expected = Sha256::digest("// é\r\n    new\r\n".as_bytes());
        assert_eq!(
            replay_candidate_digest("src/totals.rs", "// é\r\n    old\r\n", DECISION),
            Some(format!("sha256:{expected:x}"))
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn replay_candidate_digest_requires_exact_target_decision_and_unique_match() {
        let path = "src/totals.rs";
        assert!(replay_candidate_digest("src/other.rs", "old", DECISION).is_none());
        assert!(replay_candidate_digest(path, "new", DECISION).is_none());
        assert!(replay_candidate_digest(path, "old old", DECISION).is_none());
        let mut decision: serde_json::Value = serde_json::from_slice(DECISION).unwrap();
        decision["action"]["verification"]["parameters"]["path"] =
            serde_json::json!("src/other.rs");
        let mismatched = serde_json::to_vec(&decision).unwrap();
        assert!(replay_candidate_digest(path, "old", &mismatched).is_none());
    }

    #[test]
    fn review_distinguishes_formatting_from_redaction() {
        assert!(reviewable("[1, 2]"));
        assert!(reviewable("a\r\n\tb"));
        assert!(!reviewable("a\rb"));
        assert!(!reviewable(r#"{"password": "private-fake"}"#));
        assert!(!reviewable(r#"{"x":"password=private-fake","x":"safe"}"#));
    }

    #[test]
    fn ambiguous_even_when_occurrences_overlap() {
        for (source, expected) in [("aaa", "aa"), ("abc abc", "abc"), ("ababa", "aba")] {
            assert!(splice(source, expected, "ok").is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn scope_and_single_link_are_required_even_for_matching_content() {
        use std::{fs, os::unix::fs::symlink};
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::create_dir(root.join("src")).unwrap();
        fs::create_dir(root.join("src/.hidden")).unwrap();
        let digest = format!("sha256:{:x}", Sha256::digest(b"old"));
        let request = br#"{"expected":"old","replacement":"new"}"#;
        let check = |path| preview(&root, path, &digest, request.as_slice());
        for file in [
            "src/code.rs",
            "src/.hidden/code.rs",
            "src/code.md",
            "checks.rs",
        ] {
            fs::write(root.join(file), b"old").unwrap();
        }
        assert!(check("src/code.rs").is_ok());
        symlink("code.rs", root.join("src/link.rs")).unwrap();
        for file in [
            "src/.hidden/code.rs",
            "src/code.md",
            "checks.rs",
            "src/link.rs",
            "src//code.rs",
        ] {
            assert_eq!(check(file).unwrap_err(), PreviewError::Source, "{file}");
        }
        fs::hard_link(root.join("src/code.rs"), root.join("src/alias.rs")).unwrap();
        assert_eq!(check("src/code.rs").unwrap_err(), PreviewError::Source);
    }

    #[test]
    fn exact_span_preserves_newlines_and_multibyte_neighbors() {
        let (candidate, line) = splice("// \u{e9}\r\n  old\r\n", "old", "new").unwrap();
        assert_eq!(candidate, "// \u{e9}\r\n  new\r\n");
        assert_eq!(line, 2);
        assert_eq!(splice("a+b", "+b", "").unwrap(), ("a".into(), 1));
    }

    #[test]
    fn reject_no_op_missing_empty_binary_and_oversized_result() {
        for (before, after) in [("x", "x"), ("y", "z"), ("", "new"), ("x", "\0"), ("x", "")] {
            assert!(splice("x", before, after).is_err());
        }
        let full = "a".repeat(MAX_OUTPUT_BYTES - 1);
        let source = format!("{full}b");
        assert!(splice(&source, "b", "c").is_ok());
        assert!(splice(&source, "b", "cd").is_err());
    }
}
