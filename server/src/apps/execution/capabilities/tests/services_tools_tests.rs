//! Unit tests for services::tools.
use super::*;
#[rstest::rstest]
fn output_envelope_schema_accepts_the_serialized_wire_contract() {
	use crate::capabilities::contracts::*;
	let envelope = Envelope {
		operation_id: "read-only-call".into(),
		status: "completed".into(),
		policy_revision: 1,
		area_id: uuid::Uuid::nil(),
		generation: 1,
		revision: 1,
		result: CapabilityResult::Search(SearchResult {
			matches: vec![],
			unavailable: vec![SearchUnavailable {
				file_id: uuid::Uuid::nil(),
				error: "REPRESENTATION_UNAVAILABLE".into(),
			}],
			next_cursor: None,
			truncated: false,
		}),
	};
	let wire = serde_json::to_value(&envelope).unwrap();
	let schema = schema::<Envelope>();
	jsonschema::validator_for(&schema)
		.unwrap()
		.validate(&wire)
		.unwrap_or_else(|e| panic!("{e}: {schema}"));
	assert!(serde_json::from_value::<Envelope>(wire).is_ok());
}
#[rstest::rstest]
fn executable_contracts_are_derived_and_disabled_by_default() {
	let mut tools = BTreeMap::new();
	add(&mut tools, &CoreCapabilities::default());
	assert!(tools.is_empty());
	add(
		&mut tools,
		&CoreCapabilities {
			outbound: false,
			files: true,
			shell: true,
			python: true,
			patch: true,
			skills: true,
			sharing: true,
			external_agent: true,
		},
	);
	assert!(tools.contains_key("file_read"));
	assert!(tools.contains_key("file_search"));
	assert!(tools.contains_key("apply_patch"));
	for removed in ["file_save", "file_remove", "file_copy", "file_share"] {
		assert!(!tools.contains_key(removed), "{removed}");
	}
	for (name, tool) in &tools {
		let schema = tool.specification().parameters;
		assert!(!schema.to_string().contains("$ref"), "{name}");
		assert_eq!(schema["additionalProperties"], false, "{name}");
	}
	assert!(!tools.contains_key("python_install"));
}

#[test]
fn command_tools_explain_where_to_find_the_expected_revision() {
	let tools = implementations();
	for name in ["shell", "code_interpreter"] {
		let spec = tools[name].specification();
		let Some(revision) = spec.parameters["properties"].get("expected_revision") else {
			continue;
		};
		let description = revision["description"].as_str().unwrap_or_default();
		assert!(
			description.contains("previous result"),
			"{name}: {description}"
		);
	}
}
