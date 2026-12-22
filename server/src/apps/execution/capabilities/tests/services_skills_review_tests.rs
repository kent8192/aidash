//! Unit tests for services::skills.
use super::*;

#[rstest::rstest]
fn loaded_skill_reserve_matches_the_escaped_system_prompt() {
	let instructions = "---\nname: check\n---\nA quoted \"line\" and a newline\n";
	let metadata = SkillMetadata {
		skill_id: Uuid::new_v4(),
		name: "check".into(),
		description: "Inspect input".into(),
		origin: "test".into(),
		digest: "digest".into(),
		license: None,
	};
	let mut pinned = vec![Pinned {
		loaded: true,
		metadata: metadata.clone(),
		files: vec![FileEntry {
			file_id: Uuid::new_v4(),
			path: "SKILL.md".into(),
			digest: "digest".into(),
			size: instructions.len() as u64,
			media_type: "application/octet-stream".into(),
			scope: FileScope::References,
			provenance: json!({}),
		}],
		instruction_json_len: Some(escaped_instruction_len(instructions).unwrap()),
	}];
	let actual = format!(
		"\nPinned Skills (select by UUID and origin; use skill_load):\n{}\n{}\n",
		serde_json::to_string(&metadata).unwrap(),
		instructions
	);
	assert_eq!(
		pinned_context_reserve(&pinned).unwrap(),
		escaped_instruction_len(&actual).unwrap()
	);
	pinned[0].instruction_json_len = None;
	assert!(pinned_context_reserve(&pinned).unwrap() >= escaped_instruction_len(&actual).unwrap());
}

#[test]
fn skill_http_envelopes_round_trip_both_load_shapes_without_digests() {
	use super::super::contracts::{CapabilityResult, Envelope};
	let id = Uuid::new_v4();
	for fields in [
		json!({"loaded":true,"files":["guide.md"]}),
		json!({"path":"SKILL.md","content":"Body","next_offset":null,"truncated":false,"files":[{"path":"guide.md","size":10}]}),
	] {
		let mut response = json!({"operation_id":"load","status":"completed","policy_revision":1,"area_id":Uuid::nil(),"generation":0,"revision":1,"skill":{"skill_id":id,"name":"Guide","origin":"fixture","description":"Read","license":null}});
		response
			.as_object_mut()
			.unwrap()
			.extend(fields.as_object().unwrap().clone());
		let envelope: Envelope = serde_json::from_value(response.clone()).unwrap();
		assert!(matches!(&envelope.result, CapabilityResult::SkillLoad(_)));
		assert_eq!(json!(envelope), response);
	}
}
