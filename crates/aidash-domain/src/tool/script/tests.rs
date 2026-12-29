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

#[rstest]
#[case::null(json!({"name": "one", "input": {}, "expected_output": null}), Some(json!(null)))]
#[case::missing(json!({"name": "one", "input": {}, "expected_error": "boom"}), None)]
fn an_example_may_expect_null(#[case] raw: Value, #[case] expected: Option<Value>) {
	let example: ScriptExampleTest = serde_json::from_value(raw.clone()).unwrap();
	example.validate().unwrap();
	assert_eq!(example.expected_output, expected);
	assert_eq!(serde_json::to_value(&example).unwrap(), raw);
}

#[test]
fn bundled_effects_reject_external_and_agent_only() {
	let allowed = DeclaredEffects::new([
		DeclaredEffect::RecordsRead,
		DeclaredEffect::RecordsWrite,
		DeclaredEffect::Aidash(AidashDataKind::Tasks),
		DeclaredEffect::Notify,
		DeclaredEffect::EventsEmit,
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
		ScriptReplay::Idempotent,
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
			ScriptReplay::Idempotent,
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
			ScriptReplay::Idempotent,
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
			ScriptReplay::Idempotent,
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
			ScriptReplay::Idempotent,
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
			ScriptReplay::Idempotent,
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
			ScriptReplay::Idempotent,
			&schema,
			&schema,
			std::slice::from_ref(&example),
			None,
		)
		.is_err()
	);
}

#[rstest]
#[case("records:write", false)]
#[case("notify", false)]
#[case("events:emit", false)]
#[case("agent:triage", false)]
#[case("records:read", true)]
#[case("aidash:tasks", true)]
#[case("model:classifier", true)]
#[case("external:stripe", true)]
fn read_only_cannot_hide_an_effect_that_changes_something(
	#[case] effect: &str,
	#[case] accepted: bool,
) {
	let effects = parse_declared_effects(&[effect.to_owned()]).unwrap();
	assert_eq!(
		validate_replay(ScriptReplay::ReadOnly, &effects).is_ok(),
		accepted
	);
	validate_replay(ScriptReplay::Idempotent, &effects).unwrap();
	validate_replay(ScriptReplay::Unsafe, &effects).unwrap();
}
