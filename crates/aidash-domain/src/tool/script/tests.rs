use super::*;
use crate::app_api::AidashDataKind;
use rstest::rstest;
use serde_json::json;

fn sample_schema() -> Value {
	json!({
		"type": "object",
		"required": ["value"],
		"properties": { "value": { "type": "string" } },
		"additionalProperties": false
	})
}

fn sample_example() -> ScriptExampleTest {
	ScriptExampleTest {
		name: "normalizes".into(),
		input: json!({ "value": "inv-1" }),
		expected_output: Some(json!({ "value": "INV-1" })),
		expected_error: None,
		mock_models: BTreeMap::new(),
	}
}

#[rstest]
#[case(ScriptLanguage::Python, "python")]
#[case(ScriptLanguage::Shell, "shell")]
#[case(ScriptLanguage::TypeScript, "typescript")]
fn script_language_uses_snake_case_strings(#[case] language: ScriptLanguage, #[case] raw: &str) {
	assert_eq!(language.as_str(), raw);
	assert_eq!(ScriptLanguage::parse(raw).unwrap(), language);
	assert_eq!(serde_json::to_value(language).unwrap(), json!(raw));
	assert_eq!(
		serde_json::from_value::<ScriptLanguage>(json!(raw)).unwrap(),
		language
	);
}

#[rstest]
#[case(ScriptReplay::ReadOnly, "read_only", true)]
#[case(ScriptReplay::Idempotent, "idempotent", false)]
#[case(ScriptReplay::Unsafe, "unsafe", false)]
fn script_replay_matches_contract_strings(
	#[case] replay: ScriptReplay,
	#[case] raw: &str,
	#[case] read_only: bool,
) {
	assert_eq!(replay.as_str(), raw);
	assert_eq!(replay.is_read_only(), read_only);
	assert_eq!(serde_json::to_value(replay).unwrap(), json!(raw));
}

#[test]
fn bundled_effects_reject_external_and_agent_only() {
	let allowed = DeclaredEffects::new([
		DeclaredEffect::RecordsRead,
		DeclaredEffect::RecordsWrite,
		DeclaredEffect::Aidash(AidashDataKind::Tasks),
		DeclaredEffect::Notify,
		DeclaredEffect::Model("classifier".into()),
	]);
	validate_bundled_effects(&allowed).unwrap();
	let external = DeclaredEffects::new([DeclaredEffect::ExternalService("stripe".into())]);
	assert!(validate_bundled_effects(&external).is_err());
	let agent = DeclaredEffects::new([DeclaredEffect::Agent("policy:triage".into())]);
	assert!(validate_bundled_effects(&agent).is_err());
}

#[test]
fn script_config_validation_enforces_language_schemas_effects_and_examples() {
	let schema = sample_schema();
	let example = sample_example();
	let bundled = EntityRef {
		id: "reports".into(),
		version: "1.0.0".into(),
	};
	let effects = validate_script_config(
		ScriptLanguage::TypeScript,
		"console.log('{}')",
		&[],
		&["records:read".into(), "model:classifier".into()],
		&schema,
		&schema,
		std::slice::from_ref(&example),
		Some(&bundled),
	)
	.unwrap();
	assert!(effects.allows_records_read());
	assert!(effects.allows_model("classifier"));

	assert!(
		validate_script_config(
			ScriptLanguage::Shell,
			"cat",
			&[],
			&[],
			&schema,
			&schema,
			std::slice::from_ref(&example),
			Some(&bundled),
		)
		.is_err()
	);
	assert!(
		validate_script_config(
			ScriptLanguage::Python,
			"   ",
			&[],
			&[],
			&schema,
			&schema,
			std::slice::from_ref(&example),
			None,
		)
		.is_err()
	);
	assert!(
		validate_script_config(
			ScriptLanguage::Python,
			"print('{}')",
			&[],
			&[],
			&schema,
			&schema,
			&[],
			None,
		)
		.is_err()
	);
	assert!(
		validate_script_config(
			ScriptLanguage::Python,
			"print('{}')",
			&[],
			&[],
			&json!("not-an-object"),
			&schema,
			std::slice::from_ref(&example),
			None,
		)
		.is_err()
	);
	assert!(
		validate_script_config(
			ScriptLanguage::Python,
			"print('{}')",
			&[],
			&["external:stripe".into()],
			&schema,
			&schema,
			std::slice::from_ref(&example),
			Some(&bundled),
		)
		.is_err()
	);
	assert!(
		validate_script_config(
			ScriptLanguage::Python,
			"print('{}')",
			&[],
			&["records:read".into(), "records:read".into()],
			&schema,
			&schema,
			std::slice::from_ref(&example),
			None,
		)
		.is_err()
	);
}
