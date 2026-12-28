use super::*;
use rstest::rstest;
#[test]
fn model_ids_match_capability_bounds_and_catalog_paths() {
	assert!(validate_model_id(&"a".repeat(256)).is_ok());
	for invalid in [
		"a".repeat(257),
		"vendor/../model".into(),
		"vendor//model".into(),
		"vendor/model?key=secret".into(),
	] {
		assert!(validate_model_id(&invalid).is_err());
	}
}
#[test]
fn model_and_embedding_configurations_reject_environment_keys() {
	// ADR 0006: no model-provider configuration can name an environment key.
	let model = serde_json::json!({
		"provider":"openrouter","model_id":"vendor/model","endpoint":"https://openrouter.ai/api/v1",
		"credential_env":"AIDASH_SECRET_OPENROUTER","context_window":1000,"provider_max_output_tokens": 1024,"modalities":["text"],"cost":{}
	});
	assert!(serde_json::from_value::<crate::model::ModelConfig>(model.clone()).is_err());
	let mut keyless = model;
	keyless.as_object_mut().unwrap().remove("credential_env");
	assert!(serde_json::from_value::<crate::model::ModelConfig>(keyless).is_ok());
	let embedding = serde_json::json!({
		"provider":"openai","endpoint":"http://localhost:8000/v1","credential_env":null,
		"model":"fixture","model_version":"1","dimensions":3
	});
	assert!(serde_json::from_value::<crate::semantic::EmbeddingConfig>(embedding).is_err());
}

#[rstest]
#[case("https://api.openai.com/v1", "chatgpt", None, Some("chatgpt"), true)]
#[case(
	"https://openrouter.ai/api/v1",
	"openrouter",
	Some("openrouter"),
	None,
	true
)]
#[case("http://localhost:8000/v1", "openrouter", None, None, true)]
// A Provider Credential never serves the plan entry, nor the reverse.
#[case("https://api.openai.com/v1", "chatgpt", Some("chatgpt"), None, false)]
#[case(
	"https://openrouter.ai/api/v1",
	"openrouter",
	None,
	Some("openrouter"),
	false
)]
#[case(
	"https://api.openai.com/v1",
	"chatgpt",
	Some("openrouter"),
	Some("chatgpt"),
	false
)]
// The plan entry fixes its provider and base URL.
#[case("https://api.openai.com/v1/", "chatgpt", None, Some("chatgpt"), false)]
#[case("https://attacker.test/v1", "chatgpt", None, Some("chatgpt"), false)]
#[case("https://api.openai.com/v1", "openai", None, Some("chatgpt"), false)]
fn models_name_at_most_one_grant(
	#[case] endpoint: &str,
	#[case] provider: &str,
	#[case] credential: Option<&str>,
	#[case] plan: Option<&str>,
	#[case] valid: bool,
) {
	assert_eq!(
		validate_grants(endpoint, provider, credential, plan).is_ok(),
		valid
	);
}
