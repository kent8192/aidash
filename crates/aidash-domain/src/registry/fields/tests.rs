use super::*;
use std::collections::BTreeSet;

/// The field names as JSON spells them.
fn properties<T: schemars::JsonSchema>() -> BTreeSet<String> {
	json!(schemars::schema_for!(T))["properties"]
		.as_object()
		.unwrap()
		.keys()
		.cloned()
		.collect()
}

fn names<C>(table: &[(&str, C)]) -> BTreeSet<String> {
	table.iter().map(|(name, _)| (*name).to_owned()).collect()
}

/// The tables are applied to JSON, so a serde rename would silently miss.
#[test]
fn tables_name_fields_as_definitions_spell_them() {
	assert_eq!(names(AGENT_REGISTRATION), properties::<AgentBindings>());
	assert_eq!(names(AGENT_INSTALLATION), properties::<AgentBindings>());
	assert_eq!(names(AGENT_SYSTEM), properties::<AgentBindings>());
	assert_eq!(names(MODEL_REGISTRATION), properties::<ModelConfig>());
	assert_eq!(names(MODEL_INSTALLATION), properties::<ModelConfig>());
	assert_eq!(
		names(SOURCE_REGISTRATION),
		properties::<SourceDeclaration>()
	);
	assert_eq!(
		names(SOURCE_INSTALLATION),
		properties::<SourceDeclaration>()
	);
}
