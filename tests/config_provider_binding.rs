use std::sync::{Arc, Mutex};
use steerbox::http_transport::{CredentialError, CredentialResolver, ResolvedCredential};
use steerbox::runtime_config::{ConfigError, RuntimeConfig};

#[derive(Clone, Default)]
struct NeverCalledResolver {
    refs: Arc<Mutex<Vec<String>>>,
}

impl CredentialResolver for NeverCalledResolver {
    fn resolve(&self, auth_ref: &str) -> Result<ResolvedCredential, CredentialError> {
        self.refs
            .lock()
            .expect("resolver refs lock")
            .push(auth_ref.into());
        Err(CredentialError::Unavailable)
    }
}

fn config() -> RuntimeConfig {
    RuntimeConfig::from_json_str(
        r#"{
          "schema_version": 1,
          "project_ref": "binding-fixture",
          "data_root": "/temp/steerbox/binding-fixture",
          "model_profiles": [{
            "model_id": "logical-model",
            "provider": "fixture-provider",
            "endpoint": "https://fixture.example.test/v1",
            "auth_ref": "env:FIXTURE_PROVIDER_KEY",
            "capabilities": ["text"]
          }]
        }"#,
    )
    .expect("fixture config parses")
}

#[test]
fn profile_builds_provider_adapter_with_metadata_only_and_does_not_resolve_credentials() {
    let config = config();
    let resolver = NeverCalledResolver::default();
    let refs = Arc::clone(&resolver.refs);
    let adapter = config
        .build_http_provider_adapter("logical-model", resolver)
        .expect("profile builds HTTP provider adapter");

    assert_eq!(adapter.provider_id(), "fixture-provider");
    assert_eq!(
        adapter.endpoint_base_url(),
        "https://fixture.example.test/v1"
    );
    assert_eq!(adapter.model_id(), "logical-model");
    assert_eq!(adapter.auth_ref(), Some("env:FIXTURE_PROVIDER_KEY"));
    assert!(refs.lock().expect("resolver refs lock").is_empty());
}

#[test]
fn profile_lookup_rejects_unknown_model_without_constructing_a_transport() {
    let result =
        config().build_http_provider_adapter("missing-model", NeverCalledResolver::default());
    assert!(matches!(
        result,
        Err(ConfigError::ModelProfileNotFound { .. })
    ));
}

#[test]
fn duplicate_model_ids_are_rejected_when_loading_config() {
    for provider in ["fixture-provider", "another-relay"] {
        let mut encoded = serde_json::to_value(config()).unwrap();
        let mut duplicate = encoded["model_profiles"][0].clone();
        duplicate["provider"] = provider.into();
        duplicate["endpoint"] = "https://other.example.test/v1".into();
        duplicate["auth_ref"] = "env:OTHER_FIXTURE_KEY".into();
        encoded["model_profiles"]
            .as_array_mut()
            .unwrap()
            .push(duplicate);
        assert!(
            matches!(RuntimeConfig::from_json_str(&encoded.to_string()),
                Err(ConfigError::DuplicateModelProfile { model_id }) if model_id == "logical-model"),
            "model selection by ID must not silently pick the first backend"
        );
    }
}

#[test]
fn http_factory_rejects_mutated_duplicate_model_before_resolving_credentials() {
    let mut config = config();
    let mut duplicate = config.model_profiles[0].clone();
    duplicate.endpoint = "https://other.example.test/v1".into();
    config.model_profiles.push(duplicate);
    let resolver = NeverCalledResolver::default();
    let refs = Arc::clone(&resolver.refs);
    assert!(
        matches!(config.build_http_provider_adapter("logical-model", resolver),
            Err(ConfigError::DuplicateModelProfile { model_id }) if model_id == "logical-model"),
        "a directly mutated config must not bypass duplicate detection"
    );
    assert!(refs.lock().unwrap().is_empty());
}

#[test]
fn optional_profile_timeout_is_parsed_and_serialized() {
    let mut encoded = serde_json::to_value(config()).unwrap();
    assert!(encoded["model_profiles"][0].get("timeout_ms").is_none());
    encoded["model_profiles"][0]["timeout_ms"] = 120_000.into();
    let loaded = RuntimeConfig::from_json_str(&encoded.to_string()).unwrap();
    assert_eq!(loaded.model_profiles[0].timeout_ms, Some(120_000));
    assert_eq!(
        loaded.model_profiles[0].effective_timeout_ms(30_000),
        120_000
    );
    assert_eq!(
        config().model_profiles[0].effective_timeout_ms(120_000),
        120_000
    );
    let serialized = serde_json::to_value(&loaded).unwrap();
    assert_eq!(serialized["model_profiles"][0]["timeout_ms"], 120_000);
}

#[test]
fn invalid_profile_timeout_is_rejected_before_adapter_construction() {
    for invalid in [0, 300_001] {
        let mut encoded = serde_json::to_value(config()).unwrap();
        encoded["model_profiles"][0]["timeout_ms"] = invalid.into();
        assert!(matches!(
            RuntimeConfig::from_json_str(&encoded.to_string()),
            Err(ConfigError::InvalidModelTimeout { max }) if max == 300_000
        ));
    }
}

#[test]
fn profile_config_contains_only_opaque_auth_reference_not_credential_material() {
    let encoded = serde_json::to_string(&config()).expect("config serializes");
    assert!(encoded.contains("env:FIXTURE_PROVIDER_KEY"));
    for forbidden in ["fixture-token", "api_key", "password", "authorization"] {
        assert!(!encoded.contains(forbidden));
    }
}

#[test]
fn legacy_profile_without_protocol_normalizes_to_openai_compatible_chat() {
    let config = config();
    assert_eq!(
        config.model_profiles[0].endpoint_protocol,
        "openai-compatible-chat"
    );
}

#[test]
fn unsupported_protocol_is_rejected_before_http_adapter_construction() {
    let encoded = serde_json::json!({
        "schema_version": 1,
        "project_ref": "binding-fixture",
        "data_root": "/temp/steerbox/binding-fixture",
        "model_profiles": [{
            "model_id": "logical-model",
            "provider": "openai",
            "endpoint": "https://fixture.example.test/v1",
            "endpoint_protocol": "unsupported-fixture-protocol",
            "auth_ref": "env:FIXTURE_PROVIDER_KEY",
            "capabilities": ["text"]
        }]
    });
    assert!(matches!(
        RuntimeConfig::from_json_str(&encoded.to_string()),
        Err(ConfigError::UnsupportedEndpointProtocol { protocol })
            if protocol == "unsupported-fixture-protocol"
    ));
}

fn encoded_with_effect(effect: serde_json::Value) -> serde_json::Value {
    let mut encoded = serde_json::to_value(config()).unwrap();
    encoded["model_profiles"][0]["effect"] = effect;
    encoded
}

#[test]
fn optional_effect_defaults_to_absent_without_changing_schema_version() {
    let encoded = serde_json::to_value(config()).unwrap();
    assert_eq!(encoded["schema_version"], 1);
    assert!(encoded["model_profiles"][0].get("effect").is_none());
    assert_eq!(
        RuntimeConfig::from_json_str(&encoded.to_string()).unwrap(),
        config()
    );
}

#[test]
fn declared_sparse_effect_round_trips_and_builds_without_resolving_credentials() {
    let effect = serde_json::json!({
        "selected_level": "x_high",
        "mapping": {"fast": "low", "x_high": "xhigh"}
    });
    let config = RuntimeConfig::from_json_str(&encoded_with_effect(effect.clone()).to_string())
        .expect("optional typed effect parses");
    let resolver = NeverCalledResolver::default();
    let refs = Arc::clone(&resolver.refs);
    let adapter = config
        .build_http_provider_adapter("logical-model", resolver)
        .expect("declared effect builds");
    assert_eq!(adapter.model_id(), "logical-model");
    assert!(refs.lock().unwrap().is_empty());
    assert_eq!(
        serde_json::to_value(&config).unwrap()["model_profiles"][0]["effect"],
        effect
    );
}

#[test]
fn automatic_effect_upgrade_is_explicit_bounded_and_defaults_off() {
    let fixed_effect = serde_json::json!({
        "selected_level": "fast",
        "mapping": {"fast": "low", "balanced": "medium", "strong": "high"}
    });
    let fixed =
        RuntimeConfig::from_json_str(&encoded_with_effect(fixed_effect.clone()).to_string())
            .unwrap();
    assert!(
        !fixed.model_profiles[0]
            .effect
            .as_ref()
            .unwrap()
            .automatic_upgrade
    );
    assert_eq!(
        serde_json::to_value(&fixed).unwrap()["model_profiles"][0]["effect"],
        fixed_effect
    );

    let opted_in_effect = serde_json::json!({
        "selected_level": "fast",
        "maximum_level": "strong",
        "automatic_upgrade": true,
        "mapping": {"fast": "low", "balanced": "medium", "strong": "high"}
    });
    let opted_in =
        RuntimeConfig::from_json_str(&encoded_with_effect(opted_in_effect.clone()).to_string())
            .expect("bounded explicit upgrade parses");
    assert_eq!(
        serde_json::to_value(&opted_in).unwrap()["model_profiles"][0]["effect"],
        opted_in_effect
    );
    assert!(matches!(
        opted_in.build_http_provider_adapter("logical-model", NeverCalledResolver::default()),
        Err(ConfigError::InvalidModelEffect { .. })
    ));

    for invalid in [
        serde_json::json!({
            "selected_level":"fast", "automatic_upgrade":true,
            "mapping":{"fast":"low","balanced":"medium"}
        }),
        serde_json::json!({
            "selected_level":"balanced", "maximum_level":"fast", "automatic_upgrade":true,
            "mapping":{"fast":"low","balanced":"medium"}
        }),
        serde_json::json!({
            "selected_level":"strong", "maximum_level":"x_high", "automatic_upgrade":true,
            "mapping":{"strong":"high"}
        }),
        serde_json::json!({
            "selected_level":"fast", "maximum_level":"strong", "automatic_upgrade":true,
            "mapping":{"fast":"low","strong":"high"}
        }),
        serde_json::json!({
            "selected_level":"strong", "maximum_level":"strong", "automatic_upgrade":true,
            "mapping":{"strong":"high"}
        }),
        serde_json::json!({
            "selected_level":"fast", "maximum_level":"strong", "automatic_upgrade":false,
            "mapping":{"fast":"low","balanced":"medium","strong":"high"}
        }),
    ] {
        assert!(matches!(
            RuntimeConfig::from_json_str(&encoded_with_effect(invalid).to_string()),
            Err(ConfigError::InvalidModelEffect { .. })
        ));
    }
}

#[test]
fn invalid_effect_declarations_fail_closed_with_effect_errors() {
    for effect in [
        serde_json::json!({"selected_level":"fast", "mapping":{}}),
        serde_json::json!({"selected_level":"strong", "mapping":{"fast":"low"}}),
        serde_json::json!({"selected_level":"fast", "mapping":{"fast":"high","strong":"low"}}),
        serde_json::json!({"selected_level":"fast", "mapping":{"fast":"low","strong":"low"}}),
    ] {
        let error = RuntimeConfig::from_json_str(&encoded_with_effect(effect).to_string())
            .expect_err("invalid effect is rejected");
        assert!(
            matches!(error, ConfigError::InvalidModelEffect { .. }),
            "{error:?}"
        );
    }
}

#[test]
fn effect_keeps_nested_unknown_fields_and_enum_values_fail_closed() {
    let encoded = encoded_with_effect(serde_json::json!({
        "selected_level":"fast", "mapping":{"fast":"low"}, "automatic":true
    }));
    assert!(matches!(
        RuntimeConfig::from_json_str(&encoded.to_string()),
        Err(ConfigError::UnknownField { field }) if field == "automatic"
    ));
    for effect in [
        serde_json::json!({"selected_level":"xhigh", "mapping":{"fast":"low"}}),
        serde_json::json!({"selected_level":"fast", "mapping":{"turbo":"low"}}),
        serde_json::json!({"selected_level":"fast", "mapping":{"fast":"turbo"}}),
        serde_json::json!({"mapping":{"fast":"low"}}),
        serde_json::json!({"selected_level":"fast"}),
    ] {
        assert!(matches!(
            RuntimeConfig::from_json_str(&encoded_with_effect(effect).to_string()),
            Err(ConfigError::InvalidJson { .. })
        ));
    }
}

#[test]
fn factory_revalidates_mutated_profile_effect_without_resolving_credentials() {
    let encoded = encoded_with_effect(serde_json::json!({
        "selected_level":"strong", "mapping":{"fast":"low"}
    }));
    let mut config = config();
    // Profile deserialization alone does not run RuntimeConfig's validation.
    config.model_profiles[0] =
        serde_json::from_value(encoded["model_profiles"][0].clone()).unwrap();
    let resolver = NeverCalledResolver::default();
    let refs = Arc::clone(&resolver.refs);
    let error = config
        .build_http_provider_adapter("logical-model", resolver)
        .err()
        .expect("mutated effect is rejected");
    assert!(matches!(error, ConfigError::InvalidModelEffect { .. }));
    assert!(refs.lock().unwrap().is_empty());
}

#[test]
fn duplicate_effect_mapping_keys_are_rejected_in_raw_json() {
    for encoded in [
        r#"{"schema_version":1,"project_ref":"binding-fixture","data_root":"/temp/steerbox/binding-fixture",
            "model_profiles":[{"model_id":"logical-model","provider":"fixture-provider",
            "endpoint":"https://fixture.example.test/v1",
            "effect":{"selected_level":"fast","mapping":{"fast":"low","fast":"medium"}}}]}"#,
        r#"{"schema_version":1,"project_ref":"binding-fixture","data_root":"/temp/steerbox/binding-fixture",
            "model_profiles":[{"model_id":"logical-model","provider":"fixture-provider",
            "endpoint":"https://fixture.example.test/v1",
            "effect":{"selected_level":"fast","mapping":{"fast":"low","fast":"low"}}}]}"#,
    ] {
        assert!(matches!(
            RuntimeConfig::from_json_str(encoded),
            Err(ConfigError::InvalidJson { message }) if message.contains("duplicate effect mapping level")
        ));
    }
}
