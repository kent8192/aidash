//! Unit tests for services::skills.
use serde_json::json;
use uuid::Uuid;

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
