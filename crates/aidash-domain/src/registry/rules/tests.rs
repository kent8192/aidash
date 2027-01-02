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

fn skill(config: Value) -> Entry {
	serde_json::from_value(json!({
		"id": "reader", "version": "1.0.0", "kind": "skill",
		"name": {"en": "Reader"}, "description": {"en": "Reads files"}, "config": config
	}))
	.unwrap()
}

fn refusal(result: Result<()>) -> String {
	result.unwrap_err().to_string()
}

#[test]
fn metadata_names_what_is_wrong_with_a_definition() {
	let valid = skill(json!({"instructions": "Read."}));
	validate_metadata(&valid, true).unwrap();

	let mut installed = valid.clone();
	installed.installation = Some(super::super::Projection {
		contract: 1,
		workspace_id: uuid::Uuid::from_u128(1).into(),
		installation: "copy".into(),
		revision: 1,
	});
	assert!(refusal(validate_metadata(&installed, true)).contains("Marketplace revision API"));
	validate_metadata(&installed, false).unwrap();

	for (change, message) in [
		(json!({"version": "1"}), "semantic versioning"),
		(json!({"name": {"not a tag": "Reader"}}), "BCP 47"),
		(json!({"name": {"en-toolongtag": "Reader"}}), "BCP 47"),
		(json!({"schema": {"type": 5}}), "invalid entity schema"),
		(json!({"id": "-reader"}), "does not match"),
		(json!({"name": {}}), ""),
	] {
		let mut raw = serde_json::to_value(&valid).unwrap();
		overlay_config(&mut raw, &change).unwrap();
		let entry: Entry = serde_json::from_value(raw).unwrap();
		let refused = refusal(validate_metadata(&entry, true));
		assert!(refused.contains(message), "{change}: {refused}");
	}
}

#[test]
fn a_skill_is_refused_by_the_first_limit_it_breaks() {
	let file = |path: &str, content: &str| json!({"path": path, "content": content});
	validate_skill(&skill(json!({"instructions": "Read.", "files": [
		file("notes/a.md", "a"),
		{"path": "logo.png", "content": "AAEC", "encoding": "base64"},
	]})))
	.unwrap();
	let many: Vec<_> = (0..65).map(|n| file(&format!("{n}.md"), "x")).collect();
	let large = "x".repeat(130_000);
	for (config, message) in [
		(json!({}), "requires instructions"),
		(json!({"instructions": "  "}), "requires instructions"),
		(json!({"instructions": "a\0"}), "64 KiB or contain NUL"),
		(
			json!({"instructions": "x".repeat(65_537)}),
			"64 KiB or contain NUL",
		),
		(
			json!({"instructions": "Read.", "files": {}}),
			"invalid skill files",
		),
		(
			json!({"instructions": "Read.", "files": many}),
			"exceed 64 files",
		),
		(
			json!({"instructions": "Read.", "files": [file("a", &large), file("b", &large)]}),
			"exceed 256 KB",
		),
		(
			json!({"instructions": "Read.", "files": [file("../a", "x")]}),
			"unique relative paths",
		),
		(
			json!({"instructions": "Read.", "files": [file("a", "x"), file("a", "y")]}),
			"unique relative paths",
		),
		(
			json!({"instructions": "Read.", "files": [file("a", "x\0")]}),
			"unique relative paths",
		),
	] {
		let refused = refusal(validate_skill(&skill(config)));
		assert!(refused.contains(message), "{message}: {refused}");
	}
}

#[test]
fn a_skill_preview_lists_files_and_marks_binary_ones() {
	let plain = skill(json!({"instructions": "Read."}));
	assert_eq!(skill_instructions(&plain).unwrap(), "Read.");
	assert!(!is_release_skill(&plain));
	let with_files = skill(json!({"instructions": "Read.", "files": [
		{"path": "a.md", "content": "a"},
		{"path": "logo.png", "content": "AAEC", "encoding": "base64"},
	]}));
	let shown = skill_instructions(&with_files).unwrap();
	assert!(shown.starts_with("Read.\n\n"));
	assert!(shown.ends_with("- a.md\n- logo.png (binary, base64 encoded)\n"));
	assert!(skill_instructions(&skill(json!({}))).is_err());
}

#[test]
fn an_overlay_replaces_top_level_fields_but_never_capability_settings() {
	let mut config = json!({"keep": 1, "change": {"old": true}});
	overlay_config(&mut config, &json!({"change": {"new": true}, "add": 2})).unwrap();
	assert_eq!(
		config,
		json!({"keep": 1, "change": {"new": true}, "add": 2})
	);
	for field in ["core_capabilities", "skill_attachments", "skill_roots"] {
		let refused = refusal(overlay_config(&mut config, &json!({field: []})));
		assert!(refused.contains("immutable capability settings"), "{field}");
	}
	assert!(overlay_config(&mut config, &json!([])).is_err());
	assert!(overlay_config(&mut json!([]), &json!({"add": 1})).is_err());
}
