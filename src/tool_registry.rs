use crate::domain::{HumanSteeringMode, RiskLevel};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SideEffectClass {
    None,
    WorkspaceRead,
    WorkspaceWrite,
    ExternalNetwork,
    ExternalSystem,
    Unknown,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SideEffectDisposition {
    ReadOnly,
    Reversible,
    Compensatable,
    Irreversible,
    ManualRequired,
}

impl SideEffectClass {
    pub const fn disposition(self) -> SideEffectDisposition {
        match self {
            Self::None | Self::WorkspaceRead => SideEffectDisposition::ReadOnly,
            Self::WorkspaceWrite => SideEffectDisposition::Reversible,
            Self::ExternalNetwork | Self::ExternalSystem | Self::Unknown => {
                SideEffectDisposition::ManualRequired
            }
        }
    }

    pub const fn automatic_execution_allowed(self) -> bool {
        matches!(
            self.disposition(),
            SideEffectDisposition::ReadOnly
                | SideEffectDisposition::Reversible
                | SideEffectDisposition::Compensatable
        )
    }

    pub const fn audit_label(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::WorkspaceRead => "workspace_read",
            Self::WorkspaceWrite => "workspace_write",
            Self::ExternalNetwork => "external_network",
            Self::ExternalSystem => "external_system",
            Self::Unknown => "unknown",
        }
    }

    pub fn from_audit_label(label: &str) -> Self {
        match label.trim().to_ascii_lowercase().as_str() {
            "none" | "read_only" | "readonly" => Self::None,
            "workspace_read" | "workspaceread" => Self::WorkspaceRead,
            "workspace_write" | "workspacewrite" | "reversible_local_change" => {
                Self::WorkspaceWrite
            }
            "external_network" | "externalnetwork" => Self::ExternalNetwork,
            "external_system" | "externalsystem" => Self::ExternalSystem,
            "unknown" => Self::Unknown,
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolProfile {
    pub tool_id: String,
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub output_schema: Value,
    pub side_effect_class: SideEffectClass,
    pub risk_level: RiskLevel,
    pub allowed_in_modes: Vec<HumanSteeringMode>,
    pub recipe_ref: Option<String>,
    pub version: u32,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityLifecycleState {
    Configured,
    Enabled,
    Running,
    Invoked,
}

impl CapabilityLifecycleState {
    fn display_label(self) -> &'static str {
        match self {
            Self::Configured => "⏸️ 配置",
            Self::Enabled => "✅ 启用",
            Self::Running => "▶️ 运行",
            Self::Invoked => "↗️ 已调用",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolCapabilityView {
    pub tool_id: String,
    pub name: String,
    pub version: u32,
    pub configured: bool,
    pub enabled: bool,
    pub lifecycle_state: CapabilityLifecycleState,
    pub startup_mode: String,
    pub resource_profile: String,
    pub use_case: String,
    pub side_effect_class: SideEffectClass,
    pub risk_level: RiskLevel,
    pub allowed_in_modes: Vec<HumanSteeringMode>,
    pub recipe_ref: Option<String>,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ToolRegistryError {
    #[error("tool id must not be empty")]
    EmptyToolId,
    #[error("tool is already registered: {0}")]
    DuplicateTool(String),
}

#[derive(Debug, Default, Clone)]
pub struct ToolRegistry {
    profiles: std::collections::BTreeMap<String, ToolProfile>,
}

pub const PROJECT_MEMORY_PROMOTION_TOOL: &str = "promote_project_memory";
pub const PROJECT_MEMORY_RETRIEVAL_TOOL: &str = "retrieve_project_memory";
pub const PROJECT_MEMORY_ADOPTION_TOOL: &str = "adopt_project_memory";
pub const MEMORY_CANDIDATE_RETRIEVAL_TOOL: &str = "retrieve_memory_candidates";
pub const PROJECT_WIKI_RETRIEVAL_TOOL: &str = "retrieve_project_wiki";

/// Built-in advisory content. Reading a recipe grants no tool permission.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ToolRecipe {
    pub recipe_id: &'static str,
    pub version: u32,
    pub tool_id: Option<&'static str>,
    pub scope: &'static str,
    pub use_case: &'static str,
    pub safe_usage: &'static str,
    pub examples: &'static [ShellQuotingExample],
    pub known_pitfalls: &'static [&'static str],
    pub preflight_checks: &'static [&'static str],
    pub postflight_checks: &'static [&'static str],
}

/// One literal argument and its POSIX shell word representation, never a command.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
pub struct ShellQuotingExample {
    pub input: &'static str,
    pub quoted: &'static str,
}

const SHELL_SAFE_QUOTING: ToolRecipe = ToolRecipe {
    recipe_id: "shell-safe-quoting",
    version: 1,
    tool_id: None,
    scope: "posix-shell-word",
    use_case: "Preserve one literal argument when reviewing POSIX shell command text",
    safe_usage: "Prefer a fixed executable with separate argv arguments and no shell. \
        When POSIX shell text is necessary, enclose each literal argument in single quotes. \
        For an embedded single quote, end the quoted section, add a double-quoted single quote, \
        then reopen single quotes, as shown in the examples. Preserve an empty argument as ''. \
        For tools that support it, use -- before operands to prevent option interpretation. \
        Use rg -F for fixed-string searches and still quote shell operands. \
        This is guidance only; quoting does not authorize execution or expand tool permissions.",
    examples: &[
        ShellQuotingExample { input: "", quoted: "''" },
        ShellQuotingExample { input: "two words", quoted: "'two words'" },
        ShellQuotingExample { input: "it's $(not executed)", quoted: "'it'\"'\"'s $(not executed)'" },
        ShellQuotingExample { input: "'", quoted: "''\"'\"''" },
        ShellQuotingExample { input: "a\tb\nc", quoted: "'a\tb\nc'" },
        ShellQuotingExample { input: "$HOME `id` ! * ? [x] | & ; < > (x) # ~ {x}", quoted: "'$HOME `id` ! * ? [x] | & ; < > (x) # ~ {x}'" },
        ShellQuotingExample { input: "a\\b\"c", quoted: "'a\\b\"c'" },
        ShellQuotingExample { input: "--help", quoted: "'--help'" },
    ],
    known_pitfalls: &[
        "Double quotes still permit parameter expansion, command substitution and some backslash processing in a POSIX shell.",
        "A backslash inside single quotes cannot escape a single quote.",
        "Quoted leading '-' operands can still be options. -- works only for programs that support it.",
        "rg -F disables regex interpretation, not shell expansion or option parsing.",
        "NUL cannot be represented in a process argument. Reject it instead of dropping or substituting it.",
        "Never reinterpret quoted data with eval or interpolate it into sh -c. Quoting a word does not validate a command, redirection, pipeline or executable.",
        "This recipe applies to POSIX shell words only, not PowerShell, cmd.exe, SQL, regex syntax or nested shell parsing.",
        "Do not place command text containing a quoted here-document inside an outer single-quoted shell command.",
    ],
    preflight_checks: &[
        "Confirm the intended executable, argv boundaries, policy approval and workspace scope independently of quoting.",
        "Keep literal input separate from shell syntax. Check for embedded single quotes, whitespace, newlines, NUL and leading '-'.",
        "For complex text use a structured argument API or an approved literal file. A quoted here-document delimiter such as <<'EOF' prevents body expansion; choose a delimiter absent from the body.",
        "Never redirect command output into the input/source file or treat quoting as authorization to read credentials.",
    ],
    postflight_checks: &[
        "Verify the argument count and exact literal bytes with fixed synthetic input before relying on command text.",
        "Check exit status and expected output. A failed quoting or here-document attempt supplies no successful execution evidence.",
    ],
};

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, profile: ToolProfile) -> Result<(), ToolRegistryError> {
        if profile.tool_id.trim().is_empty() {
            return Err(ToolRegistryError::EmptyToolId);
        }
        if self.profiles.contains_key(&profile.tool_id) {
            return Err(ToolRegistryError::DuplicateTool(profile.tool_id));
        }
        self.profiles.insert(profile.tool_id.clone(), profile);
        Ok(())
    }

    pub fn get(&self, tool_id: &str) -> Option<&ToolProfile> {
        self.profiles.get(tool_id)
    }

    /// Read built-in guidance by exact ID, independently of executable profiles.
    /// Existing tool recipe refs retain their executor-defined behavior.
    pub fn recipe(&self, recipe_id: &str) -> Option<&'static ToolRecipe> {
        match recipe_id {
            "shell-safe-quoting" => Some(&SHELL_SAFE_QUOTING),
            _ => None,
        }
    }

    /// Search registered tool metadata by id, name, or description.
    /// Results follow the registry's stable tool-id ordering. A blank query
    /// deliberately returns no matches rather than listing the full registry.
    pub fn search(&self, query: &str) -> Vec<&ToolProfile> {
        let query = query.trim().to_lowercase();
        if query.is_empty() {
            return Vec::new();
        }
        self.profiles
            .values()
            .filter(|profile| {
                profile.tool_id.to_lowercase().contains(&query)
                    || profile.name.to_lowercase().contains(&query)
                    || profile.description.to_lowercase().contains(&query)
            })
            .collect()
    }

    pub fn capability_views(&self) -> Vec<ToolCapabilityView> {
        self.profiles
            .values()
            .map(|profile| {
                let enabled = !profile.allowed_in_modes.is_empty();
                let (resource_profile, use_case) = capability_metadata(&profile.tool_id);
                ToolCapabilityView {
                    tool_id: profile.tool_id.clone(),
                    name: profile.name.clone(),
                    version: profile.version,
                    configured: true,
                    enabled,
                    lifecycle_state: if enabled {
                        CapabilityLifecycleState::Enabled
                    } else {
                        CapabilityLifecycleState::Configured
                    },
                    startup_mode: "on_demand".into(),
                    resource_profile: resource_profile.into(),
                    use_case: use_case.into(),
                    side_effect_class: profile.side_effect_class,
                    risk_level: profile.risk_level,
                    allowed_in_modes: profile.allowed_in_modes.clone(),
                    recipe_ref: profile.recipe_ref.clone(),
                }
            })
            .collect()
    }

    pub fn render_capability_table(&self) -> String {
        render_capability_table(&self.capability_views())
    }

    /// Host-only opt-in. Do not expose project memory writes to baseline tool selection.
    pub fn project_memory_promotion() -> Result<Self, ToolRegistryError> {
        let mut registry = Self::new();
        registry.register(ToolProfile {
            tool_id: PROJECT_MEMORY_PROMOTION_TOOL.into(),
            name: "Promote project memory".into(),
            description: "Accept one reviewed project candidate with one-time approval".into(),
            input_schema: serde_json::json!({"candidate_id":"string","review_id":"string"}),
            output_schema: serde_json::json!({"memory_id":"string"}),
            side_effect_class: SideEffectClass::WorkspaceWrite,
            risk_level: RiskLevel::High,
            allowed_in_modes: vec![
                HumanSteeringMode::HumanSteerableLoop,
                HumanSteeringMode::HumanInTheLoop,
                HumanSteeringMode::ManualTakeover,
            ],
            recipe_ref: Some("project-memory-promotion".into()),
            version: 1,
        })?;
        Ok(registry)
    }

    /// Host-only policy profile; never added to the model-facing baseline.
    /// Host-only adoption audit profile; never added to the model baseline.
    pub(crate) fn project_memory_adoption() -> Result<Self, ToolRegistryError> {
        let mut registry = Self::new();
        registry.register(readonly_profile(
            PROJECT_MEMORY_ADOPTION_TOOL,
            "Adopt project memory",
            "Record a host-attested project memory adoption at a committed consumer boundary",
            "project-memory-adoption",
        ))?;
        Ok(registry)
    }

    pub(crate) fn project_memory_retrieval() -> Result<Self, ToolRegistryError> {
        let mut registry = Self::new();
        registry.register(readonly_profile(
            PROJECT_MEMORY_RETRIEVAL_TOOL,
            "Retrieve project memory",
            "Read one currently applicable project memory",
            "project-memory-retrieval",
        ))?;
        Ok(registry)
    }

    /// Host-only published wiki retrieval; never added to the model-facing baseline.
    pub(crate) fn project_wiki_retrieval() -> Result<Self, ToolRegistryError> {
        let mut registry = Self::new();
        registry.register(readonly_profile(
            PROJECT_WIKI_RETRIEVAL_TOOL,
            "Retrieve project wiki",
            "Read one published project wiki topic for trusted-host review",
            "project-wiki-retrieval",
        ))?;
        Ok(registry)
    }

    /// Host-only candidate retrieval; separate from active project memory.
    pub(crate) fn memory_candidate_retrieval() -> Result<Self, ToolRegistryError> {
        let mut registry = Self::new();
        registry.register(readonly_profile(
            MEMORY_CANDIDATE_RETRIEVAL_TOOL,
            "Retrieve memory candidates",
            "Read scoped memory candidates for host review",
            "memory-candidate-retrieval",
        ))?;
        Ok(registry)
    }

    pub fn baseline() -> Result<Self, ToolRegistryError> {
        let mut registry = Self::new();
        for profile in [
            readonly_profile(
                "git_status",
                "git status",
                "read repository status without changing files",
                "git-status-readonly",
            ),
            readonly_profile(
                "git_diff",
                "git diff",
                "inspect tracked workspace changes without changing files",
                "git-diff-readonly",
            ),
            readonly_profile(
                "file_write_verification",
                "file write verification",
                "compare a bounded workspace file SHA-256 without returning file content",
                "file-write-verification",
            ),
            readonly_profile(
                "rg_fixed",
                "fixed-string search",
                "search repository text with fixed-string semantics",
                "rg-fixed-search",
            ),
            readonly_profile(
                "read_file",
                "read file",
                "read a bounded regular file within the workspace",
                "read-file-readonly",
            ),
            workspace_write_profile(
                "edit_markdown",
                "edit Markdown",
                "replace exact Markdown content after explicit approval",
                "markdown-edit-workspace",
            ),
            workspace_write_profile(
                "restore_workspace_snapshot",
                "restore workspace snapshot",
                "restore one controller-bound Markdown snapshot after explicit approval",
                "workspace-snapshot-restore",
            ),
            readonly_profile(
                "markdown_link_check",
                "Markdown link check",
                "check Markdown links without changing files",
                "markdown-link-check",
            ),
        ] {
            registry.register(profile)?;
        }
        Ok(registry)
    }
}

fn capability_metadata(tool_id: &str) -> (&'static str, &'static str) {
    match tool_id {
        "git_status" => ("极低/按需", "查看仓库状态"),
        "git_diff" => ("极低/按需", "查看受限工作区变更"),
        "file_write_verification" => ("极低/按需", "验证受控文件写入结果"),
        "rg_fixed" => ("极低/按需", "搜索受限工作区文本"),
        "read_file" => ("极低/按需", "读取受限工作区文件"),
        "edit_markdown" => ("极低/按需", "审批后修改 Markdown"),
        "restore_workspace_snapshot" => ("极低/按需", "审批后恢复受控 Markdown 快照"),
        "markdown_link_check" => ("极低/按需", "检查 Markdown 链接"),
        _ => ("未测/未知", "未定义使用场景"),
    }
}

pub fn render_capability_table(views: &[ToolCapabilityView]) -> String {
    let headers = ["工具/能力", "默认状态", "运行资源", "使用场景"];
    let rows: Vec<[String; 4]> = views
        .iter()
        .map(|view| {
            [
                view.tool_id.clone(),
                view.lifecycle_state.display_label().into(),
                view.resource_profile.clone(),
                view.use_case.clone(),
            ]
        })
        .collect();
    let widths = (0..headers.len())
        .map(|index| {
            rows.iter()
                .map(|row| display_width(&row[index]))
                .chain(std::iter::once(display_width(headers[index])))
                .max()
                .unwrap_or(0)
        })
        .collect::<Vec<_>>();

    let border = |left: char, middle: char, right: char| {
        let mut line = String::new();
        line.push(left);
        for (index, width) in widths.iter().enumerate() {
            line.push_str(&"─".repeat(width + 2));
            line.push(if index + 1 == widths.len() {
                right
            } else {
                middle
            });
        }
        line
    };
    let row = |cells: &[String]| {
        let mut line = String::from("│");
        for (index, cell) in cells.iter().enumerate() {
            line.push(' ');
            line.push_str(cell);
            line.push_str(&" ".repeat(widths[index] - display_width(cell) + 1));
            line.push('│');
        }
        line
    };

    let mut output = vec![border('┌', '┬', '┐')];
    output.push(row(&headers
        .iter()
        .map(|header| (*header).to_owned())
        .collect::<Vec<_>>()));
    output.push(border('├', '┼', '┤'));
    for capability in rows {
        output.push(row(&capability));
    }
    output.push(border('└', '┴', '┘'));
    output.join("\n")
}

fn display_width(value: &str) -> usize {
    value
        .chars()
        .map(|character| if character.is_ascii() { 1 } else { 2 })
        .sum()
}

fn readonly_profile(tool_id: &str, name: &str, description: &str, recipe_ref: &str) -> ToolProfile {
    ToolProfile {
        tool_id: tool_id.into(),
        name: name.into(),
        description: description.into(),
        input_schema: serde_json::json!({"arguments": "object"}),
        output_schema: serde_json::json!({"summary": "string"}),
        side_effect_class: SideEffectClass::None,
        risk_level: RiskLevel::Low,
        allowed_in_modes: vec![
            HumanSteeringMode::AutonomousLoop,
            HumanSteeringMode::HumanSteerableLoop,
            HumanSteeringMode::HumanInTheLoop,
            HumanSteeringMode::ManualTakeover,
        ],
        recipe_ref: Some(recipe_ref.into()),
        version: 1,
    }
}

fn workspace_write_profile(
    tool_id: &str,
    name: &str,
    description: &str,
    recipe_ref: &str,
) -> ToolProfile {
    ToolProfile {
        tool_id: tool_id.into(),
        name: name.into(),
        description: description.into(),
        input_schema: serde_json::json!({"arguments": "object"}),
        output_schema: serde_json::json!({"relative_path": "string", "changed": "boolean"}),
        side_effect_class: SideEffectClass::WorkspaceWrite,
        risk_level: RiskLevel::Medium,
        allowed_in_modes: vec![
            HumanSteeringMode::AutonomousLoop,
            HumanSteeringMode::HumanSteerableLoop,
            HumanSteeringMode::HumanInTheLoop,
            HumanSteeringMode::ManualTakeover,
        ],
        recipe_ref: Some(recipe_ref.into()),
        version: 1,
    }
}
