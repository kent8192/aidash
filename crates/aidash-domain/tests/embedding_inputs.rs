use aidash_domain::semantic::EmbeddingConfig;
use serde_json::json;

#[test]
fn omitted_inputs_are_text_only_and_text_is_required() {
	let mut value = json!({"provider":"openai_compatible","endpoint":"https://example.com/v1", "model":"fixture", "model_version":"1", "dimensions":2});
	let config: EmbeddingConfig = serde_json::from_value(value.clone()).unwrap();
	assert_eq!(
		serde_json::to_value(config).unwrap()["inputs"],
		json!(["text"])
	);
	value["inputs"] = json!(["image"]);
	let config: EmbeddingConfig = serde_json::from_value(value).unwrap();
	assert!(config.validate_parameters().is_err());
}
