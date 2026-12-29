use super::*;

#[test]
fn a_workspace_definition_cannot_register_a_provider_for_memory() {
	let mut entry: Entry = serde_json::from_value(json!({
		"id": "private-reader", "version": "1.0.0", "kind": "skill",
		"name": {"en": "Reader"}, "description": {"en": "Reader"}
	}))
	.unwrap();
	validate_metadata(&entry, true).unwrap();
	entry.kind = "memory".into();
	assert!(validate_metadata(&entry, true).is_err());
}
