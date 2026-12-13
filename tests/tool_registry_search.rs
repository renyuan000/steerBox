use steerbox::domain::{HumanSteeringMode, RiskLevel};
use steerbox::tool_registry::{SideEffectClass, ToolProfile, ToolRegistry};

fn profile(tool_id: &str, name: &str, description: &str) -> ToolProfile {
    ToolProfile {
        tool_id: tool_id.into(),
        name: name.into(),
        description: description.into(),
        input_schema: serde_json::json!({"arguments": "object"}),
        output_schema: serde_json::json!({"summary": "string"}),
        side_effect_class: SideEffectClass::None,
        risk_level: RiskLevel::Low,
        allowed_in_modes: vec![HumanSteeringMode::HumanSteerableLoop],
        recipe_ref: Some(format!("{tool_id}-recipe")),
        version: 1,
    }
}

#[test]
fn search_matches_registered_tool_id_name_and_description_case_insensitively() {
    let registry = ToolRegistry::baseline().expect("baseline tools register");

    assert_eq!(
        registry
            .search("RG_FIXED")
            .iter()
            .map(|tool| tool.tool_id.as_str())
            .collect::<Vec<_>>(),
        ["rg_fixed"]
    );
    assert_eq!(
        registry
            .search("FIXED-STRING SEARCH")
            .iter()
            .map(|tool| tool.tool_id.as_str())
            .collect::<Vec<_>>(),
        ["rg_fixed"]
    );
    assert_eq!(
        registry
            .search("REPOSITORY TEXT WITH FIXED-STRING SEMANTICS")
            .iter()
            .map(|tool| tool.tool_id.as_str())
            .collect::<Vec<_>>(),
        ["rg_fixed"]
    );
}

#[test]
fn search_returns_only_registered_matches_in_stable_tool_id_order() {
    let mut registry = ToolRegistry::new();
    registry
        .register(profile("zeta_tool", "Shared inspector", "search metadata"))
        .expect("zeta tool registers");
    registry
        .register(profile("alpha_tool", "Shared reader", "search metadata"))
        .expect("alpha tool registers");
    registry
        .register(profile("other_tool", "Unrelated", "no match"))
        .expect("other tool registers");

    let results = registry.search("shared");

    assert_eq!(
        results
            .iter()
            .map(|tool| tool.tool_id.as_str())
            .collect::<Vec<_>>(),
        ["alpha_tool", "zeta_tool"]
    );
    assert!(results
        .iter()
        .all(|tool| registry.get(&tool.tool_id).is_some()));
}

#[test]
fn search_treats_blank_query_as_no_matches() {
    let registry = ToolRegistry::baseline().expect("baseline tools register");

    assert!(registry.search(" \t\n ").is_empty());
}
