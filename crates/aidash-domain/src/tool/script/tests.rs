use super::fixtures::script;
use super::*;
use rstest::rstest;
use serde_json::json;

#[rstest]
#[case::null(json!({"name": "one", "input": {}, "expected_output": null}), Some(json!(null)))]
#[case::missing(json!({"name": "one", "input": {}, "expected_error": "boom"}), None)]
fn an_example_may_expect_null(#[case] raw: Value, #[case] expected: Option<Value>) {
	let example: ScriptExampleTest = serde_json::from_value(raw.clone()).unwrap();

	example.validate().unwrap();

	assert_eq!(example.expected_output, expected);
	assert_eq!(serde_json::to_value(&example).unwrap(), raw);
}

#[rstest]
#[case::both(json!({"name": "one", "input": {}, "expected_output": 1, "expected_error": "x"}))]
#[case::neither(json!({"name": "one", "input": {}}))]
#[case::empty_error(json!({"name": "one", "input": {}, "expected_error": " "}))]
#[case::no_name(json!({"name": " ", "input": {}, "expected_output": 1}))]
fn an_example_says_exactly_how_it_ends(#[case] raw: Value) {
	let example: ScriptExampleTest = serde_json::from_value(raw).unwrap();

	assert!(example.validate().is_err());
}

#[rstest]
#[case("records:read")]
#[case("records:write")]
#[case("scripts:invoke")]
#[case("aidash:tasks")]
#[case("aidash:usage")]
#[case("external:stripe")]
fn a_declared_effect_has_one_text(#[case] text: &str) {
	let effect: DeclaredEffect = serde_json::from_value(json!(text)).unwrap();

	assert_eq!(serde_json::to_value(&effect).unwrap(), json!(text));
}

/// Product data is read-only to Scripts, and what an app version could declare is gone with apps.
#[rstest]
#[case("aidash:write")]
#[case("aidash:tasks:write")]
#[case("notify")]
#[case("events:emit")]
#[case("model:classifier")]
#[case("agent:triage")]
#[case("external:")]
#[case("external:two words")]
#[case("")]
fn an_effect_nobody_can_grant_is_not_accepted(#[case] text: &str) {
	assert!(serde_json::from_value::<DeclaredEffect>(json!(text)).is_err());
}

#[rstest]
#[case("records:write", false)]
#[case("scripts:invoke", false)]
#[case("records:read", true)]
#[case("aidash:tasks", true)]
#[case("external:stripe", true)]
fn read_only_cannot_hide_an_effect_that_changes_something(
	#[case] effect: &str,
	#[case] accepted: bool,
) {
	assert_eq!(
		script(Replay::ReadOnly, &[effect]).validate().is_ok(),
		accepted
	);
	script(Replay::Idempotent, &[effect]).validate().unwrap();
	script(Replay::Unsafe, &[effect]).validate().unwrap();
}

#[rstest]
#[case::empty_source(|script: &mut ScriptToolConfig| script.source = "   ".into())]
#[case::no_example(|script: &mut ScriptToolConfig| script.examples.clear())]
#[case::schema_not_an_object(
	|script: &mut ScriptToolConfig| script.input_schema = json!("not-an-object")
)]
#[case::broken_schema(
	|script: &mut ScriptToolConfig| script.output_schema = json!({"type": "no-such-type"})
)]
#[case::input_outside_schema(
	|script: &mut ScriptToolConfig| script.examples[0].input = json!({"value": 1})
)]
#[case::output_outside_schema(
	|script: &mut ScriptToolConfig| script.examples[0].expected_output = Some(json!({}))
)]
#[case::unpinned_dependency(|script: &mut ScriptToolConfig| {
	script.dependencies.push(ScriptDependency {
		ecosystem: "pypi".into(),
		name: "sums".into(),
		version: String::new(),
		sha256: None,
		integrity: None,
	})
})]
fn a_version_that_could_not_run_as_declared_is_not_saved(
	#[case] change: fn(&mut ScriptToolConfig),
) {
	let mut changed = script(Replay::Idempotent, &[]);
	changed.validate().unwrap();

	change(&mut changed);

	assert!(changed.validate().is_err());
}
