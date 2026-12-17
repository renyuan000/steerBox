use super::Task;
use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Portfolio {
    pub portfolio_id: String,
    pub schema_version: u32,
    pub object_version: u64,
    pub name: String,
    pub policy_scope: String,
    pub project_ids: Vec<String>,
    pub resource_budget: Value,
    pub model_budget: Value,
    pub status: String,
    pub created_at: String,
    pub updated_at: String,
}

impl Portfolio {
    pub fn validate(&self) -> Result<(), ProjectContractError> {
        validate_id("portfolio_id", &self.portfolio_id)?;
        validate_version(self.schema_version, self.object_version)?;
        validate_text("name", &self.name)?;
        validate_text("policy_scope", &self.policy_scope)?;
        validate_text("status", &self.status)?;
        validate_unique_ids("project_ids", &self.project_ids)?;
        validate_utc("created_at", &self.created_at)?;
        validate_utc("updated_at", &self.updated_at)
    }

    pub fn validate_projects(&self, projects: &[Project]) -> Result<(), ProjectContractError> {
        self.validate()?;
        let mut seen: Vec<&str> = Vec::with_capacity(projects.len());
        for project in projects {
            project.validate()?;
            if project.portfolio_id != self.portfolio_id {
                return Err(ProjectContractError::ParentMismatch {
                    child_id: project.project_id.clone(),
                    expected_parent_id: self.portfolio_id.clone(),
                    actual_parent_id: project.portfolio_id.clone(),
                });
            }
            if !self.project_ids.contains(&project.project_id) {
                return Err(ProjectContractError::ChildNotListed {
                    child_id: project.project_id.clone(),
                });
            }
            if seen.contains(&project.project_id.as_str()) {
                return Err(ProjectContractError::DuplicateId {
                    field: "projects.project_id",
                    value: project.project_id.clone(),
                });
            }
            seen.push(project.project_id.as_str());
        }
        if let Some(project_id) = self
            .project_ids
            .iter()
            .find(|project_id| !seen.contains(&project_id.as_str()))
        {
            return Err(ProjectContractError::ChildMissing {
                child_id: project_id.clone(),
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Project {
    pub project_id: String,
    pub portfolio_id: String,
    pub schema_version: u32,
    pub object_version: u64,
    pub name: String,
    pub workspace_ref: String,
    pub policy_ref: String,
    pub default_model_policy: String,
    pub status: String,
    pub created_at: String,
    pub updated_at: String,
}

impl Project {
    pub fn validate(&self) -> Result<(), ProjectContractError> {
        validate_id("project_id", &self.project_id)?;
        validate_id("portfolio_id", &self.portfolio_id)?;
        validate_version(self.schema_version, self.object_version)?;
        validate_text("name", &self.name)?;
        validate_text("workspace_ref", &self.workspace_ref)?;
        validate_text("policy_ref", &self.policy_ref)?;
        validate_text("default_model_policy", &self.default_model_policy)?;
        validate_text("status", &self.status)?;
        validate_utc("created_at", &self.created_at)?;
        validate_utc("updated_at", &self.updated_at)
    }

    pub fn validate_parent(&self, portfolio: &Portfolio) -> Result<(), ProjectContractError> {
        self.validate()?;
        portfolio.validate()?;
        if self.portfolio_id != portfolio.portfolio_id {
            return Err(ProjectContractError::ParentMismatch {
                child_id: self.project_id.clone(),
                expected_parent_id: portfolio.portfolio_id.clone(),
                actual_parent_id: self.portfolio_id.clone(),
            });
        }
        if !portfolio.project_ids.contains(&self.project_id) {
            return Err(ProjectContractError::ChildNotListed {
                child_id: self.project_id.clone(),
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DependencyType {
    FinishToStart,
    Data,
    Verification,
    Approval,
    Resource,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TaskDependency {
    pub dependency_id: String,
    pub project_id: String,
    pub upstream_task_id: String,
    pub downstream_task_id: String,
    pub dependency_type: DependencyType,
    pub required_artifact_refs: Option<Vec<String>>,
    pub schema_version: u32,
    pub object_version: u64,
    pub created_at: String,
}

impl TaskDependency {
    pub fn validate(&self) -> Result<(), ProjectContractError> {
        validate_id("dependency_id", &self.dependency_id)?;
        validate_id("project_id", &self.project_id)?;
        validate_id("upstream_task_id", &self.upstream_task_id)?;
        validate_id("downstream_task_id", &self.downstream_task_id)?;
        if self.upstream_task_id == self.downstream_task_id {
            return Err(ProjectContractError::SelfDependency {
                task_id: self.upstream_task_id.clone(),
            });
        }
        validate_version(self.schema_version, self.object_version)?;
        if let Some(refs) = &self.required_artifact_refs {
            validate_text_list("required_artifact_refs", refs)?;
        }
        validate_utc("created_at", &self.created_at)
    }

    pub fn validate_with_tasks(&self, tasks: &[Task]) -> Result<(), ProjectContractError> {
        self.validate()?;
        let mut ids = Vec::with_capacity(tasks.len());
        for task in tasks {
            validate_id("tasks.task_id", &task.task_id)?;
            validate_id("tasks.project_id", &task.project_id)?;
            if task.project_id != self.project_id {
                return Err(ProjectContractError::CrossProjectDependency {
                    dependency_id: self.dependency_id.clone(),
                    task_id: task.task_id.clone(),
                    project_id: task.project_id.clone(),
                });
            }
            if ids.contains(&task.task_id.as_str()) {
                return Err(ProjectContractError::DuplicateId {
                    field: "tasks.task_id",
                    value: task.task_id.clone(),
                });
            }
            ids.push(task.task_id.as_str());
        }
        for task_id in [&self.upstream_task_id, &self.downstream_task_id] {
            if !ids.contains(&task_id.as_str()) {
                return Err(ProjectContractError::TaskNotFound {
                    task_id: task_id.clone(),
                });
            }
        }
        Ok(())
    }

    pub fn validate_unique_ids(dependencies: &[Self]) -> Result<(), ProjectContractError> {
        let mut ids = Vec::with_capacity(dependencies.len());
        for dependency in dependencies {
            dependency.validate()?;
            if ids.contains(&dependency.dependency_id.as_str()) {
                return Err(ProjectContractError::DuplicateId {
                    field: "dependency_id",
                    value: dependency.dependency_id.clone(),
                });
            }
            ids.push(dependency.dependency_id.as_str());
        }
        Ok(())
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ProjectContractError {
    #[error("{field} must be non-empty and have no surrounding whitespace")]
    InvalidText { field: &'static str },
    #[error("{field} must be non-empty and have no surrounding whitespace")]
    InvalidId { field: &'static str },
    #[error("unsupported schema version {0}")]
    UnsupportedSchemaVersion(u32),
    #[error("object_version must be greater than zero")]
    InvalidObjectVersion,
    #[error("{field} must be a UTC RFC 3339 timestamp")]
    InvalidTimestamp { field: &'static str },
    #[error("duplicate {field}: {value}")]
    DuplicateId { field: &'static str, value: String },
    #[error(
        "project {child_id} names portfolio {actual_parent_id}, expected {expected_parent_id}"
    )]
    ParentMismatch {
        child_id: String,
        expected_parent_id: String,
        actual_parent_id: String,
    },
    #[error("portfolio project_ids does not contain project {child_id}")]
    ChildNotListed { child_id: String },
    #[error("portfolio project_ids contains project {child_id} with no matching Project")]
    ChildMissing { child_id: String },
    #[error("task dependency cannot connect task {task_id} to itself")]
    SelfDependency { task_id: String },
    #[error("dependency {dependency_id} includes task {task_id} from project {project_id}")]
    CrossProjectDependency {
        dependency_id: String,
        task_id: String,
        project_id: String,
    },
    #[error("dependency endpoint task {task_id} is missing")]
    TaskNotFound { task_id: String },
}

fn validate_text(field: &'static str, value: &str) -> Result<(), ProjectContractError> {
    if value.trim().is_empty() || value.trim() != value {
        return Err(ProjectContractError::InvalidText { field });
    }
    Ok(())
}

fn validate_id(field: &'static str, value: &str) -> Result<(), ProjectContractError> {
    if value.trim().is_empty() || value.trim() != value {
        return Err(ProjectContractError::InvalidId { field });
    }
    Ok(())
}

fn validate_version(schema_version: u32, object_version: u64) -> Result<(), ProjectContractError> {
    if schema_version != 1 {
        return Err(ProjectContractError::UnsupportedSchemaVersion(
            schema_version,
        ));
    }
    if object_version == 0 {
        return Err(ProjectContractError::InvalidObjectVersion);
    }
    Ok(())
}

fn validate_utc(field: &'static str, value: &str) -> Result<(), ProjectContractError> {
    let timestamp = DateTime::<FixedOffset>::parse_from_rfc3339(value)
        .map_err(|_| ProjectContractError::InvalidTimestamp { field })?;
    if timestamp.offset().local_minus_utc() != 0 {
        return Err(ProjectContractError::InvalidTimestamp { field });
    }
    Ok(())
}

fn validate_text_list(field: &'static str, values: &[String]) -> Result<(), ProjectContractError> {
    for value in values {
        validate_text(field, value)?;
    }
    Ok(())
}

fn validate_unique_ids(field: &'static str, values: &[String]) -> Result<(), ProjectContractError> {
    let mut seen = Vec::with_capacity(values.len());
    for value in values {
        validate_id(field, value)?;
        if seen.contains(&value.as_str()) {
            return Err(ProjectContractError::DuplicateId {
                field,
                value: value.clone(),
            });
        }
        seen.push(value.as_str());
    }
    Ok(())
}
