use crate::domain::{GoalContract, RiskLevel};
use crate::model_contracts::ModelActionEnvelope;
use crate::redaction::{RedactionError, Redactor};
use crate::tool_registry::{SideEffectClass, ToolRegistry};
use crate::workspace_edit::{edit_markdown, EditResult, WorkspaceEditError};
use crate::workspace_read::read_regular_bounded;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use thiserror::Error;

pub mod source_patch;

const MAX_OUTPUT_BYTES: usize = 16 * 1024;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_VERIFICATION_BYTES: usize = 2 * 1024 * 1024;
const MAX_SOURCE_SEARCH_QUERY_BYTES: usize = 256;
const MAX_SOURCE_SEARCH_MATCHES: usize = 12;
const MAX_SOURCE_SEARCH_LINE_BYTES: usize = 512;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolCallInput {
    pub tool_id: String,
    pub arguments: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolCallOutput {
    pub summary: String,
    pub result: Value,
}

impl ToolCallOutput {
    /// Return a copy safe to embed in a future model request.
    ///
    /// Tool execution keeps the original result available to the trusted local
    /// caller. A multi-step model loop must use this boundary before placing
    /// tool output in prompt context; a redaction failure is returned instead
    /// of silently forwarding the original content.
    pub fn redacted_for_model(&self) -> Result<Self, RedactionError> {
        let redactor = Redactor::default();
        Ok(Self {
            summary: redactor.redact_text(&self.summary)?,
            result: redactor.redact_json_value(&self.result)?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StructuredToolAction {
    GitStatus,
    GitDiff,
    FileWriteVerification {
        path: String,
        expected_sha256: String,
    },
    ReadFile {
        path: String,
    },
    ReadFileVersion {
        path: String,
        expected_sha256: String,
    },
    RgFixed {
        query: String,
        path: String,
    },
    RgFixedVersion {
        query: String,
        path: String,
        expected_sha256: String,
    },
    MarkdownLinkCheck {
        path: String,
    },
    EditMarkdown {
        path: String,
        expected: String,
        replacement: String,
    },
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ToolExecutionError {
    #[error("tool is not registered: {0}")]
    NotRegistered(String),
    #[error("tool is not executable in this slice: {0}")]
    NotImplemented(String),
    #[error("tool arguments must be an object")]
    InvalidArguments,
    #[error("tool profile is not a safe read-only profile: {0}")]
    UnsafeToolProfile(String),
    #[error("workspace does not exist or is not a directory: {0}")]
    InvalidWorkspace(String),
    #[error("tool path is outside workspace: {0}")]
    OutsideWorkspace(String),
    #[error("git status command timed out")]
    TimedOut,
    #[error("failed to start git status command")]
    StartFailed,
    #[error("failed while waiting for git status command")]
    WaitFailed,
    #[error("failed to collect git status output")]
    OutputCollectionFailed,
    #[error("Markdown changed before verification")]
    VerificationContentMismatch,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct ReadOnlyToolExecutor;

pub(crate) enum VerificationBinding<'a> {
    Markdown(&'a str),
    Source { path: &'a str, digest: &'a str },
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum WorkspaceToolExecutionError {
    #[error("tool is not registered: {0}")]
    NotRegistered(String),
    #[error("tool arguments must be an object with the exact expected fields")]
    InvalidArguments,
    #[error("tool is not a workspace-write profile: {0}")]
    UnsafeToolProfile(String),
    #[error("workspace edit failed: {0}")]
    Edit(#[from] WorkspaceEditError),
}

#[derive(Debug, Default, Clone, Copy)]
pub struct WorkspaceToolExecutor;

impl ReadOnlyToolExecutor {
    /// Map a validated model action to one of the fixed read-only tool shapes.
    /// This performs no process execution and never accepts a shell command.
    pub fn map_action(
        &self,
        registry: &ToolRegistry,
        workspace: &Path,
        action: &ModelActionEnvelope,
    ) -> Result<StructuredToolAction, ToolExecutionError> {
        action
            .validate()
            .map_err(|_| ToolExecutionError::InvalidArguments)?;
        if !workspace.is_dir() {
            return Err(ToolExecutionError::InvalidWorkspace(
                workspace.display().to_string(),
            ));
        }
        if action.path_scope.root != workspace.display().to_string() {
            return Err(ToolExecutionError::OutsideWorkspace(
                action.path_scope.root.clone(),
            ));
        }
        let profile = registry
            .get(&action.tool_id)
            .ok_or_else(|| ToolExecutionError::NotRegistered(action.tool_id.clone()))?;
        ensure_read_only_profile(profile)?;
        match profile.recipe_ref.as_deref() {
            Some("git-status-readonly") => {
                require_exact_keys(&action.parameters, &["scope"])?;
                if action.parameters["scope"] != "workspace" {
                    return Err(ToolExecutionError::InvalidArguments);
                }
                Ok(StructuredToolAction::GitStatus)
            }
            Some("git-diff-readonly") => {
                require_exact_keys(&action.parameters, &["scope"])?;
                if action.parameters["scope"] != "workspace" {
                    return Err(ToolExecutionError::InvalidArguments);
                }
                Ok(StructuredToolAction::GitDiff)
            }
            Some("file-write-verification") => {
                require_exact_keys(&action.parameters, &["expected_sha256", "path"])?;
                let path = required_string(&action.parameters, "path")?;
                let expected_sha256 = required_string(&action.parameters, "expected_sha256")?;
                validate_sha256(&expected_sha256)?;
                Ok(StructuredToolAction::FileWriteVerification {
                    path,
                    expected_sha256,
                })
            }
            Some("rg-fixed-search") => {
                let path = required_string(&action.parameters, "path")?;
                let query = required_string(&action.parameters, "query")?;
                if action.parameters.get("expected_sha256").is_some() {
                    require_exact_keys(&action.parameters, &["expected_sha256", "path", "query"])?;
                    validate_source_search_query(&query)?;
                    let expected_sha256 = required_string(&action.parameters, "expected_sha256")?;
                    validate_source_digest(&expected_sha256)?;
                    Ok(StructuredToolAction::RgFixedVersion {
                        query,
                        path,
                        expected_sha256,
                    })
                } else {
                    require_exact_keys(&action.parameters, &["path", "query"])?;
                    Ok(StructuredToolAction::RgFixed { query, path })
                }
            }
            Some("read-file-readonly") => {
                let path = required_string(&action.parameters, "path")?;
                Ok(match source_digest(&action.parameters)? {
                    Some(expected_sha256) => StructuredToolAction::ReadFileVersion {
                        path,
                        expected_sha256,
                    },
                    None => StructuredToolAction::ReadFile { path },
                })
            }
            Some("markdown-link-check") => {
                require_exact_keys(&action.parameters, &["path"])?;
                let path = required_string(&action.parameters, "path")?;
                Ok(StructuredToolAction::MarkdownLinkCheck { path })
            }
            _ => Err(ToolExecutionError::NotImplemented(action.tool_id.clone())),
        }
    }

    pub fn execute(
        &self,
        registry: &ToolRegistry,
        workspace: &Path,
        input: ToolCallInput,
    ) -> Result<ToolCallOutput, ToolExecutionError> {
        self.execute_with_binding(registry, workspace, input, None)
    }

    pub(crate) fn execute_with_binding(
        &self,
        registry: &ToolRegistry,
        workspace: &Path,
        input: ToolCallInput,
        binding: Option<VerificationBinding<'_>>,
    ) -> Result<ToolCallOutput, ToolExecutionError> {
        let profile = registry
            .get(&input.tool_id)
            .ok_or_else(|| ToolExecutionError::NotRegistered(input.tool_id.clone()))?;
        ensure_read_only_profile(profile)?;
        let expected_hash = match (&binding, profile.recipe_ref.as_deref()) {
            (None, _)
            | (Some(VerificationBinding::Source { .. }), Some("file-write-verification")) => None,
            (Some(VerificationBinding::Markdown(hash)), Some("markdown-link-check")) => Some(*hash),
            _ => return Err(ToolExecutionError::InvalidArguments),
        };
        if !input.arguments.is_object() {
            return Err(ToolExecutionError::InvalidArguments);
        }
        if !workspace.is_dir() {
            return Err(ToolExecutionError::InvalidWorkspace(
                workspace.display().to_string(),
            ));
        }
        if profile.recipe_ref.as_deref() == Some("git-status-readonly") {
            let mut command = Command::new("git");
            command
                .args(["status", "--short", "--branch"])
                .current_dir(workspace)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let output = run_bounded_command(command)?;
            let summary = output.stdout.text.clone();
            return Ok(ToolCallOutput {
                summary: summary.clone(),
                result: serde_json::json!({
                    "tool_id": input.tool_id,
                    "workspace": workspace,
                    "executed": true,
                    "exit_code": output.status.code(),
                    "stdout": summary,
                    "stdout_truncated": output.stdout.truncated,
                    "stderr": output.stderr.text,
                    "stderr_truncated": output.stderr.truncated,
                }),
            });
        }
        if profile.recipe_ref.as_deref() == Some("git-diff-readonly") {
            require_exact_keys(&input.arguments, &["scope"])?;
            if input.arguments["scope"] != "workspace" {
                return Err(ToolExecutionError::InvalidArguments);
            }
            let mut command = Command::new("git");
            command
                .args(["diff", "--no-ext-diff", "--no-color", "--"])
                .current_dir(workspace)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let output = run_bounded_command(command)?;
            let summary = output.stdout.text.clone();
            return Ok(ToolCallOutput {
                summary: summary.clone(),
                result: serde_json::json!({
                    "tool_id": input.tool_id,
                    "workspace": workspace,
                    "scope": "workspace",
                    "executed": true,
                    "command": ["git", "diff", "--no-ext-diff", "--no-color", "--"],
                    "exit_code": output.status.code(),
                    "stdout": summary,
                    "stdout_truncated": output.stdout.truncated,
                    "stderr": output.stderr.text,
                    "stderr_truncated": output.stderr.truncated,
                }),
            });
        }
        if profile.recipe_ref.as_deref() == Some("file-write-verification") {
            require_exact_keys(&input.arguments, &["expected_sha256", "path"])?;
            let relative_path = required_string(&input.arguments, "path")?;
            let expected_sha256 = required_string(&input.arguments, "expected_sha256")?;
            validate_sha256(&expected_sha256)?;
            let actual_sha256 = if let Some(VerificationBinding::Source { path, digest }) = binding
            {
                if relative_path != path || expected_sha256 != digest {
                    return Err(ToolExecutionError::InvalidArguments);
                }
                // Repeat the original bounded read after the verifier's start callback.
                // Only a successful comparison can yield this digest; never expose new bytes.
                read_versioned_source(workspace, path, digest)?;
                digest.to_owned()
            } else {
                let path = resolve_workspace_path(workspace, &relative_path)?;
                hash_bounded_file(&path)?
            };
            let verified = actual_sha256 == expected_sha256;
            return Ok(ToolCallOutput {
                summary: format!(
                    "verified {relative_path}: {}",
                    if verified { "matched" } else { "mismatched" }
                ),
                result: serde_json::json!({
                    "tool_id": input.tool_id,
                    "workspace": workspace,
                    "path": relative_path,
                    "expected_sha256": expected_sha256,
                    "actual_sha256": actual_sha256,
                    "verified": verified,
                    "executed": true,
                }),
            });
        }
        if profile.recipe_ref.as_deref() == Some("rg-fixed-search") {
            let path = required_string(&input.arguments, "path")?;
            let query = required_string(&input.arguments, "query")?;
            if input.arguments.get("expected_sha256").is_some() {
                require_exact_keys(&input.arguments, &["expected_sha256", "path", "query"])?;
                validate_source_search_query(&query)?;
                let expected_sha256 = required_string(&input.arguments, "expected_sha256")?;
                validate_source_digest(&expected_sha256)?;
                let source = read_versioned_source(workspace, &path, &expected_sha256)?;
                return Ok(search_authorized_source(&path, &query, &source));
            }
            require_exact_keys(&input.arguments, &["path", "query"])?;
            let path = resolve_workspace_path(workspace, &path)?;
            let mut command = Command::new("rg");
            command
                .args([
                    "--fixed-strings",
                    "--line-number",
                    "--no-heading",
                    "--color",
                    "never",
                    "--",
                ])
                .arg(&query)
                .arg(&path)
                .current_dir(workspace)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let output = run_bounded_command(command)?;
            let summary = output.stdout.text.clone();
            return Ok(ToolCallOutput {
                summary: summary.clone(),
                result: serde_json::json!({
                    "tool_id": input.tool_id,
                    "workspace": workspace,
                    "path": path,
                    "query": query,
                    "executed": true,
                    "exit_code": output.status.code(),
                    "stdout": summary,
                    "stdout_truncated": output.stdout.truncated,
                    "stderr": output.stderr.text,
                    "stderr_truncated": output.stderr.truncated,
                }),
            });
        }
        if profile.recipe_ref.as_deref() == Some("read-file-readonly") {
            let digest = source_digest(&input.arguments)?;
            let relative_path = required_string(&input.arguments, "path")?;
            if let Some(digest) = digest {
                let content = read_versioned_source(workspace, &relative_path, &digest)?;
                return Ok(ToolCallOutput {
                    summary: "authorized source read".into(),
                    result: serde_json::json!({
                        "tool_id":input.tool_id, "path":relative_path,
                        "content":content, "executed":true
                    }),
                });
            }
            let path = resolve_workspace_path(workspace, &relative_path)?;
            let content = read_bounded_file(&path)?;
            return Ok(ToolCallOutput {
                summary: content.clone(),
                result: serde_json::json!({
                    "tool_id": input.tool_id,
                    "workspace": workspace,
                    "path": relative_path,
                    "executed": true,
                    "content": content,
                }),
            });
        }
        if profile.recipe_ref.as_deref() == Some("markdown-link-check") {
            require_exact_keys(&input.arguments, &["path"])?;
            let relative_path = required_string(&input.arguments, "path")?;
            let path = resolve_workspace_path(workspace, &relative_path)?;
            let bytes = read_regular_bounded(&path)
                .map_err(|_| ToolExecutionError::OutputCollectionFailed)?;
            let content =
                String::from_utf8(bytes).map_err(|_| ToolExecutionError::OutputCollectionFailed)?;
            if expected_hash.is_some_and(|expected| {
                expected
                    != crate::workspace_read::workspace_content_hash(
                        &relative_path,
                        content.as_bytes(),
                    )
            }) {
                return Err(ToolExecutionError::VerificationContentMismatch);
            }
            let missing = crate::workspace_edit::check_markdown_link_targets(
                workspace,
                &workspace.join(&relative_path),
                &content,
            )
            .missing_links;
            let summary = if missing.is_empty() {
                format!("checked {relative_path}: no missing local links")
            } else {
                format!(
                    "checked {relative_path}: {} missing local link(s)",
                    missing.len()
                )
            };
            return Ok(ToolCallOutput {
                summary,
                result: serde_json::json!({
                    "tool_id": input.tool_id,
                    "workspace": workspace,
                    "path": relative_path,
                    "executed": true,
                    "missing_local_links": missing,
                }),
            });
        }
        Err(ToolExecutionError::NotImplemented(input.tool_id))
    }
}

impl WorkspaceToolExecutor {
    /// Map a validated write action without executing it. The caller still
    /// needs a policy decision and explicit approval before `execute`.
    pub fn map_action(
        &self,
        registry: &ToolRegistry,
        workspace: &Path,
        action: &ModelActionEnvelope,
    ) -> Result<StructuredToolAction, WorkspaceToolExecutionError> {
        action
            .validate()
            .map_err(|_| WorkspaceToolExecutionError::InvalidArguments)?;
        if !workspace.is_dir() || action.path_scope.root != workspace.display().to_string() {
            return Err(WorkspaceToolExecutionError::InvalidArguments);
        }
        let profile = registry
            .get(&action.tool_id)
            .ok_or_else(|| WorkspaceToolExecutionError::NotRegistered(action.tool_id.clone()))?;
        ensure_workspace_write_profile(profile)?;
        if profile.recipe_ref.as_deref() != Some("markdown-edit-workspace") {
            return Err(WorkspaceToolExecutionError::UnsafeToolProfile(
                profile.tool_id.clone(),
            ));
        }
        require_exact_keys_write(&action.parameters, &["expected", "path", "replacement"])?;
        Ok(StructuredToolAction::EditMarkdown {
            path: required_write_string(&action.parameters, "path")?,
            expected: required_string_allow_empty(&action.parameters, "expected")?,
            replacement: required_string_allow_empty(&action.parameters, "replacement")?,
        })
    }

    /// Execute only the registered Markdown edit recipe. `approved` must be
    /// supplied by a trusted policy/interaction boundary; the helper itself
    /// remains atomic and workspace-scoped.
    pub fn execute(
        &self,
        registry: &ToolRegistry,
        workspace: &Path,
        goal: &GoalContract,
        input: ToolCallInput,
        approved: bool,
    ) -> Result<EditResult, WorkspaceToolExecutionError> {
        let profile = registry
            .get(&input.tool_id)
            .ok_or_else(|| WorkspaceToolExecutionError::NotRegistered(input.tool_id.clone()))?;
        ensure_workspace_write_profile(profile)?;
        if profile.recipe_ref.as_deref() != Some("markdown-edit-workspace") {
            return Err(WorkspaceToolExecutionError::UnsafeToolProfile(
                profile.tool_id.clone(),
            ));
        }
        require_exact_keys_write(&input.arguments, &["expected", "path", "replacement"])?;
        edit_markdown(
            workspace,
            goal,
            &required_write_string(&input.arguments, "path")?,
            &required_string_allow_empty(&input.arguments, "expected")?,
            &required_string_allow_empty(&input.arguments, "replacement")?,
            approved,
        )
        .map_err(WorkspaceToolExecutionError::from)
    }
}

fn ensure_workspace_write_profile(
    profile: &crate::tool_registry::ToolProfile,
) -> Result<(), WorkspaceToolExecutionError> {
    if profile.side_effect_class != SideEffectClass::WorkspaceWrite {
        return Err(WorkspaceToolExecutionError::UnsafeToolProfile(
            profile.tool_id.clone(),
        ));
    }
    Ok(())
}

fn ensure_read_only_profile(
    profile: &crate::tool_registry::ToolProfile,
) -> Result<(), ToolExecutionError> {
    if profile.side_effect_class != SideEffectClass::None || profile.risk_level != RiskLevel::Low {
        return Err(ToolExecutionError::UnsafeToolProfile(
            profile.tool_id.clone(),
        ));
    }
    Ok(())
}

fn require_exact_keys(value: &Value, expected: &[&str]) -> Result<(), ToolExecutionError> {
    let object = value
        .as_object()
        .ok_or(ToolExecutionError::InvalidArguments)?;
    if object.len() != expected.len() || expected.iter().any(|key| !object.contains_key(*key)) {
        return Err(ToolExecutionError::InvalidArguments);
    }
    Ok(())
}

fn require_exact_keys_write(
    value: &Value,
    expected: &[&str],
) -> Result<(), WorkspaceToolExecutionError> {
    let object = value
        .as_object()
        .ok_or(WorkspaceToolExecutionError::InvalidArguments)?;
    if object.len() != expected.len() || expected.iter().any(|key| !object.contains_key(*key)) {
        return Err(WorkspaceToolExecutionError::InvalidArguments);
    }
    Ok(())
}

fn required_string(value: &Value, key: &'static str) -> Result<String, ToolExecutionError> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
        .ok_or(ToolExecutionError::InvalidArguments)
}

fn validate_sha256(value: &str) -> Result<(), ToolExecutionError> {
    let Some(hex) = value.strip_prefix("sha256:") else {
        return Err(ToolExecutionError::InvalidArguments);
    };
    if hex.len() != 64 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(ToolExecutionError::InvalidArguments);
    }
    Ok(())
}

fn hash_bounded_file(path: &Path) -> Result<String, ToolExecutionError> {
    let file = fs::File::open(path).map_err(|_| ToolExecutionError::OutputCollectionFailed)?;
    let mut bytes = Vec::new();
    file.take((MAX_VERIFICATION_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| ToolExecutionError::OutputCollectionFailed)?;
    if bytes.len() > MAX_VERIFICATION_BYTES {
        return Err(ToolExecutionError::OutputCollectionFailed);
    }
    Ok(format!("sha256:{:x}", Sha256::digest(bytes)))
}

fn required_string_allow_empty(
    value: &Value,
    key: &'static str,
) -> Result<String, WorkspaceToolExecutionError> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or(WorkspaceToolExecutionError::InvalidArguments)
}

fn required_write_string(
    value: &Value,
    key: &'static str,
) -> Result<String, WorkspaceToolExecutionError> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(str::to_owned)
        .ok_or(WorkspaceToolExecutionError::InvalidArguments)
}

fn resolve_workspace_path(workspace: &Path, relative: &str) -> Result<PathBuf, ToolExecutionError> {
    if relative.trim().is_empty()
        || relative.starts_with('/')
        || relative.contains('\\')
        || relative.chars().any(char::is_control)
    {
        return Err(ToolExecutionError::OutsideWorkspace(relative.to_owned()));
    }
    let relative_path = Path::new(relative);
    if relative_path.components().any(|component| {
        matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        return Err(ToolExecutionError::OutsideWorkspace(relative.to_owned()));
    }
    let workspace = workspace
        .canonicalize()
        .map_err(|_| ToolExecutionError::InvalidWorkspace(workspace.display().to_string()))?;
    let candidate = workspace.join(relative_path);
    if candidate.exists() {
        let canonical = candidate
            .canonicalize()
            .map_err(|_| ToolExecutionError::OutsideWorkspace(relative.to_owned()))?;
        if !canonical.starts_with(&workspace) {
            return Err(ToolExecutionError::OutsideWorkspace(relative.to_owned()));
        }
        Ok(canonical)
    } else {
        Ok(candidate)
    }
}

fn read_versioned_source(
    workspace: &Path,
    path: &str,
    digest: &str,
) -> Result<String, ToolExecutionError> {
    let relative = Path::new(path);
    if !relative
        .components()
        .all(|part| matches!(part, Component::Normal(_)))
        || path.contains('\\')
        || path.chars().any(char::is_control)
    {
        return Err(ToolExecutionError::InvalidArguments);
    }
    read_authorized_source(&workspace.join(relative), digest)
}

fn source_digest(parameters: &Value) -> Result<Option<String>, ToolExecutionError> {
    if parameters.get("expected_sha256").is_none() {
        require_exact_keys(parameters, &["path"])?;
        return Ok(None);
    }
    require_exact_keys(parameters, &["path", "expected_sha256"])?;
    let digest = required_string(parameters, "expected_sha256")?;
    validate_source_digest(&digest)?;
    Ok(Some(digest))
}

fn validate_source_digest(digest: &str) -> Result<(), ToolExecutionError> {
    validate_sha256(digest)?;
    if digest.bytes().any(|byte| byte.is_ascii_uppercase()) {
        return Err(ToolExecutionError::InvalidArguments);
    }
    Ok(())
}

fn validate_source_search_query(query: &str) -> Result<(), ToolExecutionError> {
    if query.is_empty()
        || query.len() > MAX_SOURCE_SEARCH_QUERY_BYTES
        || query.chars().any(char::is_control)
    {
        return Err(ToolExecutionError::InvalidArguments);
    }
    Ok(())
}

fn search_authorized_source(path: &str, query: &str, source: &str) -> ToolCallOutput {
    let mut matches = Vec::new();
    let mut truncated = false;
    for (index, line) in source.lines().enumerate() {
        if !line.contains(query) {
            continue;
        }
        if matches.len() == MAX_SOURCE_SEARCH_MATCHES {
            truncated = true;
            break;
        }
        let match_start = line
            .find(query)
            .expect("matched source line contains query");
        let desired_start = match_start.saturating_sub(64);
        let start = line
            .char_indices()
            .map(|(offset, _)| offset)
            .take_while(|offset| *offset <= desired_start)
            .last()
            .unwrap_or(0);
        let prefix = if start > 0 { "..." } else { "" };
        let end_for_budget = |content_bytes: usize| {
            let limit = start.saturating_add(content_bytes).min(line.len());
            if limit == line.len() {
                line.len()
            } else {
                line.char_indices()
                    .map(|(offset, _)| offset)
                    .take_while(|offset| *offset <= limit)
                    .last()
                    .unwrap_or(start)
            }
        };
        let first_end = end_for_budget(MAX_SOURCE_SEARCH_LINE_BYTES - prefix.len());
        let suffix = if first_end < line.len() { "..." } else { "" };
        let end = end_for_budget(MAX_SOURCE_SEARCH_LINE_BYTES - prefix.len() - suffix.len());
        let line_truncated = start > 0 || end < line.len();
        truncated |= line_truncated;
        let excerpt = format!("{prefix}{}{suffix}", &line[start..end]);
        matches.push(serde_json::json!({
            "line": index + 1,
            "text": excerpt,
            "line_truncated": line_truncated,
        }));
    }
    ToolCallOutput {
        summary: format!(
            "fixed-string source search returned {} match(es){}",
            matches.len(),
            if truncated { "; result bounded" } else { "" }
        ),
        result: serde_json::json!({
            "tool_id": "rg_fixed",
            "path": path,
            "query": query,
            "match_count": matches.len(),
            "matches": matches,
            "result_truncated": truncated,
            "executed": true,
            "exit_code": 0,
        }),
    }
}

// Compare the very bytes returned to the model, even if the file changes
// between preflight, the action and the independent verifier.
pub(crate) fn read_authorized_source(
    path: &Path,
    digest: &str,
) -> Result<String, ToolExecutionError> {
    read_authorized_source_with(digest, |limit| {
        crate::workspace_read::read_single_link_regular_bounded(path, limit)
    })
}

pub(crate) fn read_authorized_source_with(
    digest: &str,
    read: impl FnOnce(usize) -> std::io::Result<Vec<u8>>,
) -> Result<String, ToolExecutionError> {
    validate_source_digest(digest)?;
    let bytes = read(MAX_OUTPUT_BYTES).map_err(|_| ToolExecutionError::OutputCollectionFailed)?;
    if format!("sha256:{:x}", Sha256::digest(&bytes)) != digest || bytes.contains(&0) {
        return Err(ToolExecutionError::InvalidArguments);
    }
    let source = String::from_utf8(bytes).map_err(|_| ToolExecutionError::InvalidArguments)?;
    if !crate::redaction::redact_text(&source).is_ok_and(|clean| clean == source) {
        return Err(ToolExecutionError::InvalidArguments);
    }
    Ok(source)
}

fn read_bounded_file(path: &Path) -> Result<String, ToolExecutionError> {
    let file = fs::File::open(path).map_err(|_| ToolExecutionError::OutputCollectionFailed)?;
    let mut bytes = Vec::new();
    file.take((MAX_OUTPUT_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| ToolExecutionError::OutputCollectionFailed)?;
    let truncated = bytes.len() > MAX_OUTPUT_BYTES;
    bytes.truncate(MAX_OUTPUT_BYTES);
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    while text.len() > MAX_OUTPUT_BYTES {
        text.pop();
    }
    if truncated {
        text.push_str("\n[truncated]");
    }
    Ok(text)
}

struct CapturedOutput {
    text: String,
    truncated: bool,
}

struct BoundedCommandOutput {
    status: std::process::ExitStatus,
    stdout: CapturedOutput,
    stderr: CapturedOutput,
}

fn run_bounded_command(mut command: Command) -> Result<BoundedCommandOutput, ToolExecutionError> {
    let mut child = command
        .spawn()
        .map_err(|_| ToolExecutionError::StartFailed)?;
    let stdout = child
        .stdout
        .take()
        .ok_or(ToolExecutionError::OutputCollectionFailed)?;
    let stderr = child
        .stderr
        .take()
        .ok_or(ToolExecutionError::OutputCollectionFailed)?;
    let stdout_reader = thread::spawn(move || read_bounded(stdout, MAX_OUTPUT_BYTES));
    let stderr_reader = thread::spawn(move || read_bounded(stderr, MAX_OUTPUT_BYTES));
    let deadline = Instant::now() + COMMAND_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                return Err(ToolExecutionError::TimedOut);
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                return Err(ToolExecutionError::WaitFailed);
            }
        }
    };
    let stdout = stdout_reader
        .join()
        .map_err(|_| ToolExecutionError::OutputCollectionFailed)?
        .map_err(|_| ToolExecutionError::OutputCollectionFailed)?;
    let stderr = stderr_reader
        .join()
        .map_err(|_| ToolExecutionError::OutputCollectionFailed)?
        .map_err(|_| ToolExecutionError::OutputCollectionFailed)?;
    Ok(BoundedCommandOutput {
        status,
        stdout,
        stderr,
    })
}

fn read_bounded<R: Read>(mut reader: R, max_bytes: usize) -> io::Result<CapturedOutput> {
    let mut retained = Vec::with_capacity(max_bytes.min(4096));
    let mut truncated = false;
    let mut buffer = [0u8; 4096];
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        let remaining = max_bytes.saturating_sub(retained.len());
        let retained_count = count.min(remaining);
        retained.extend_from_slice(&buffer[..retained_count]);
        if retained_count < count {
            truncated = true;
        }
    }
    let mut text = String::from_utf8_lossy(&retained).into_owned();
    while text.len() > max_bytes {
        text.pop();
    }
    Ok(CapturedOutput { text, truncated })
}

#[cfg(test)]
mod tests {
    use super::read_bounded;
    use std::io::Cursor;

    #[cfg(unix)]
    #[test]
    fn source_verification_requires_the_same_recipe_path_and_version() {
        use super::{ReadOnlyToolExecutor, ToolCallInput, ToolRegistry, VerificationBinding};
        use sha2::{Digest, Sha256};
        use std::os::unix::fs::PermissionsExt;
        let registry = ToolRegistry::baseline().unwrap();
        let root = tempfile::tempdir().unwrap();
        let original = b"fn original() {}";
        let changed = b"fn modified() {}";
        let digest = format!("sha256:{:x}", Sha256::digest(original));
        for name in ["a.rs", "b.rs"] {
            let path = root.path().join(name);
            std::fs::write(&path, original).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let verify = |tool: &str, path: &str, expected: &str| {
            ReadOnlyToolExecutor.execute_with_binding(
                &registry,
                root.path(),
                ToolCallInput {
                    tool_id: tool.into(),
                    arguments: serde_json::json!({"path":path,"expected_sha256":expected}),
                },
                Some(VerificationBinding::Source {
                    path: "a.rs",
                    digest: &digest,
                }),
            )
        };
        let verifier = "file_write_verification";
        let output = verify(verifier, "a.rs", &digest).unwrap();
        assert_eq!(output.result["actual_sha256"], digest);
        assert!(output.result.get("content").is_none());
        assert!(verify("read_file", "a.rs", &digest).is_err());
        assert!(verify(verifier, "b.rs", &digest).is_err());
        std::fs::write(root.path().join("a.rs"), changed).unwrap();
        assert!(verify(verifier, "a.rs", &digest).is_err());
        let newer = format!("sha256:{:x}", Sha256::digest(changed));
        assert!(verify(verifier, "a.rs", &newer).is_err());
    }

    #[test]
    fn bounded_reader_retains_only_limit_and_preserves_utf8() {
        let input = "你好世界".repeat(100);
        let captured = read_bounded(Cursor::new(input.as_bytes()), 9).unwrap();

        assert!(captured.truncated);
        assert!(captured.text.len() <= 9);
        assert!(captured.text.is_char_boundary(captured.text.len()));
    }
}
