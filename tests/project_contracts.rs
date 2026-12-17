use serde_json::json;
use steerbox::domain::project::{
    DependencyType, Portfolio, Project, ProjectContractError, TaskDependency,
};
use steerbox::domain::Task;

const TIME: &str = "2026-12-17T00:00:00Z";

fn portfolio(project_ids: Vec<String>) -> Portfolio {
    Portfolio {
        portfolio_id: "portfolio-1".into(),
        schema_version: 1,
        object_version: 1,
        name: "Portfolio".into(),
        policy_scope: "local".into(),
        project_ids,
        resource_budget: json!({"kind": "opaque-fixture"}),
        model_budget: json!({"kind": "opaque-fixture"}),
        status: "active".into(),
        created_at: TIME.into(),
        updated_at: TIME.into(),
    }
}

fn project(project_id: &str, portfolio_id: &str) -> Project {
    Project {
        project_id: project_id.into(),
        portfolio_id: portfolio_id.into(),
        schema_version: 1,
        object_version: 1,
        name: "Project".into(),
        workspace_ref: "workspace/demo".into(),
        policy_ref: "policy/demo".into(),
        default_model_policy: "model-policy/demo".into(),
        status: "active".into(),
        created_at: TIME.into(),
        updated_at: TIME.into(),
    }
}

fn task(task_id: &str, project_id: &str) -> Task {
    Task::new(task_id, project_id, "goal-1", "Task")
}

fn dependency() -> TaskDependency {
    TaskDependency {
        dependency_id: "dependency-1".into(),
        project_id: "project-1".into(),
        upstream_task_id: "task-1".into(),
        downstream_task_id: "task-2".into(),
        dependency_type: DependencyType::FinishToStart,
        required_artifact_refs: Some(vec!["artifact-1".into()]),
        schema_version: 1,
        object_version: 1,
        created_at: TIME.into(),
    }
}

#[test]
fn portfolio_and_project_validate_parent_membership_and_round_trip() {
    let portfolio = portfolio(vec!["project-1".into()]);
    let project = project("project-1", "portfolio-1");
    portfolio
        .validate_projects(std::slice::from_ref(&project))
        .unwrap();
    project.validate_parent(&portfolio).unwrap();

    let encoded = serde_json::to_string(&project).unwrap();
    let decoded: Project = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, project);
    assert_eq!(
        serde_json::to_value(DependencyType::FinishToStart).unwrap(),
        "finish_to_start"
    );
}

#[test]
fn portfolio_rejects_missing_duplicate_and_mismatched_projects() {
    let portfolio = portfolio(vec!["project-1".into()]);
    assert!(matches!(
        portfolio.validate_projects(&[]),
        Err(ProjectContractError::ChildMissing { .. })
    ));
    assert!(matches!(
        portfolio.validate_projects(&[project("project-1", "other-portfolio")]),
        Err(ProjectContractError::ParentMismatch { .. })
    ));
    assert!(matches!(
        portfolio.validate_projects(&[
            project("project-1", "portfolio-1"),
            project("project-1", "portfolio-1")
        ]),
        Err(ProjectContractError::DuplicateId { .. })
    ));
}

#[test]
fn objects_accept_opaque_ids_and_reject_invalid_versions_and_timestamps() {
    let mut invalid_project = project("provider:project/α", "portfolio:1");
    assert_eq!(invalid_project.validate(), Ok(()));

    for invalid_id in ["", "  ", " project-1", "project-1 "] {
        invalid_project = project(invalid_id, "portfolio-1");
        assert!(matches!(
            invalid_project.validate(),
            Err(ProjectContractError::InvalidId { .. })
        ));
    }

    invalid_project = project("project-1", "portfolio-1");
    invalid_project.schema_version = 2;
    assert_eq!(
        invalid_project.validate(),
        Err(ProjectContractError::UnsupportedSchemaVersion(2))
    );

    invalid_project = project("project-1", "portfolio-1");
    invalid_project.object_version = 0;
    assert_eq!(
        invalid_project.validate(),
        Err(ProjectContractError::InvalidObjectVersion)
    );

    invalid_project = project("project-1", "portfolio-1");
    invalid_project.created_at = "2026-12-17T08:00:00+08:00".into();
    assert!(matches!(
        invalid_project.validate(),
        Err(ProjectContractError::InvalidTimestamp { .. })
    ));
}

#[test]
fn dependency_validates_endpoints_project_scope_self_edge_and_duplicate_ids() {
    let edge = dependency();
    edge.validate_with_tasks(&[task("task-1", "project-1"), task("task-2", "project-1")])
        .unwrap();

    let mut invalid = dependency();
    invalid.downstream_task_id = invalid.upstream_task_id.clone();
    assert!(matches!(
        invalid.validate(),
        Err(ProjectContractError::SelfDependency { .. })
    ));

    assert!(matches!(
        edge.validate_with_tasks(&[task("task-1", "project-1"), task("task-2", "project-2")]),
        Err(ProjectContractError::CrossProjectDependency { .. })
    ));
    assert!(matches!(
        edge.validate_with_tasks(&[task("task-1", "project-1")]),
        Err(ProjectContractError::TaskNotFound { .. })
    ));

    assert!(matches!(
        TaskDependency::validate_unique_ids(&[edge.clone(), edge]),
        Err(ProjectContractError::DuplicateId { .. })
    ));
}

#[test]
fn artifact_references_accept_opaque_nonempty_reference_strings() {
    let mut edge = dependency();
    edge.required_artifact_refs = Some(vec!["artifact://store/item α".into()]);
    assert_eq!(edge.validate(), Ok(()));

    for invalid_ref in ["", "  ", " artifact://store/item", "artifact://store/item "] {
        edge.required_artifact_refs = Some(vec![invalid_ref.into()]);
        assert!(matches!(
            edge.validate(),
            Err(ProjectContractError::InvalidText {
                field: "required_artifact_refs"
            })
        ));
    }
}

#[test]
fn opaque_ids_are_preserved_in_membership_and_dependency_validation() {
    let project_id = "provider:project/α";
    let portfolio_id = "provider:portfolio/β";
    let mut parent = portfolio(vec![project_id.into()]);
    parent.portfolio_id = portfolio_id.into();
    parent
        .validate_projects(&[project(project_id, portfolio_id)])
        .unwrap();

    let mut edge = dependency();
    edge.dependency_id = "provider:dependency/γ".into();
    edge.project_id = project_id.into();
    edge.upstream_task_id = "provider:task/upstream".into();
    edge.downstream_task_id = "provider:task/downstream".into();
    let upstream = task(&edge.upstream_task_id, project_id);
    let downstream = task(&edge.downstream_task_id, project_id);
    assert_eq!(
        edge.validate_with_tasks(&[upstream.clone(), downstream.clone()]),
        Ok(())
    );
    assert!(matches!(
        edge.validate_with_tasks(&[upstream.clone(), upstream, downstream]),
        Err(ProjectContractError::DuplicateId {
            field: "tasks.task_id",
            ..
        })
    ));
}

#[test]
fn dependency_type_serializes_all_contract_values() {
    let values = [
        (DependencyType::FinishToStart, "finish_to_start"),
        (DependencyType::Data, "data"),
        (DependencyType::Verification, "verification"),
        (DependencyType::Approval, "approval"),
        (DependencyType::Resource, "resource"),
    ];
    for (kind, expected) in values {
        assert_eq!(serde_json::to_value(kind).unwrap(), expected);
        assert_eq!(
            serde_json::from_value::<DependencyType>(json!(expected)).unwrap(),
            kind
        );
    }
}
