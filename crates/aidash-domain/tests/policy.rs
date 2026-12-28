use aidash_domain::policy::{Evaluation, PolicyBundle};
use serde_json::{Value, json};

fn document() -> Value {
	json!({
		"tenant":"acme",
		"subjects":{
			"alice":{"kind":"user","groups":["writers"],"attributes":{"team":"research"}},
			"worker":{"kind":"agent", "node": aidash_domain::nodes::NodeName::derived("acme"),"roles":["reader"],"attributes":{"team":"research"},"delegated_by":"alice"}
		},
		"groups":{"writers":{"roles":["editor"]}},
		"roles":{"reader":{},"editor":{"inherits":["reader"]}},
		"policies":[{
			"id":"read","effect":"allow","subjects":{"roles":["reader"]},
			"actions":["thread.read"],"resources":{"kinds":["thread"]},
			"condition":{"op":"all","conditions":[
				{"op":"eq","left":{"source":"subject","path":"/team"},"right":{"source":"resource","path":"/team"}},
				{"op":"contains","left":{"source":"literal","value":["office","vpn"]},"right":{"source":"environment","path":"/network"}}
			]}
		}]
	})
}

fn input() -> Evaluation {
	serde_json::from_value(json!({"subject":"alice","action":"thread.read",
        "resource":{"tenant":"acme","kind":"thread","id":"w1","attributes":{"team":"research"}},
        "environment":{"network":"vpn"}}))
	.unwrap()
}

fn policy(value: Value) -> PolicyBundle {
	serde_json::from_value(value).unwrap()
}

#[rstest::rstest]
fn default_deny_and_tenant_boundary_apply_even_to_wildcard_policies() {
	let mut doc = document();
	doc["policies"] = json!([]);
	assert!(!policy(doc.clone()).evaluate(&input()).allowed);
	doc["policies"] = json!([{"id":"all","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}}]);
	let rules = policy(doc);
	assert!(rules.evaluate(&input()).allowed);
	let mut request = input();
	request.resource.tenant = "other".into();
	assert_eq!(rules.evaluate(&request).reason, "tenant_mismatch");
	request.resource.tenant = "acme".into();
	request.subject = "unknown".into();
	assert!(!rules.evaluate(&request).allowed);
	request.subject = "Alice".into();
	assert!(!rules.evaluate(&request).allowed);
}

#[rstest::rstest]
fn delegation_intersects_ancestors_and_honors_revocation() {
	let mut doc = document();
	let mut request = input();
	request.subject = "worker".into();
	assert!(policy(doc.clone()).evaluate(&request).allowed);
	doc["subjects"]["alice"]["attributes"]["team"] = json!("finance");
	assert_eq!(
		policy(doc.clone()).evaluate(&request).reason,
		"delegation_denied"
	);
	doc["subjects"]["alice"]["attributes"]["team"] = json!("research");
	doc["subjects"]["alice"]["enabled"] = json!(false);
	assert!(!policy(doc).evaluate(&request).allowed);
}

#[rstest::rstest]
fn cycles_and_dangling_authority_references_are_rejected() {
	for changed in [
		("/roles/reader/inherits", json!(["editor"])),
		("/roles/reader/inherits", json!(["missing"])),
		("/groups/writers/roles", json!(["missing"])),
		("/subjects/alice/groups", json!(["missing"])),
	] {
		let mut doc = document();
		if changed.0 == "/roles/reader/inherits" {
			doc["roles"]["reader"]["inherits"] = changed.1;
		} else {
			*doc.pointer_mut(changed.0).unwrap() = changed.1;
		}
		let rules = policy(doc);
		assert!(rules.validate().is_err(), "accepted {}", changed.0);
		assert!(
			!rules.evaluate(&input()).allowed,
			"unvalidated invalid policy must fail closed"
		);
	}
	let mut doc = document();
	doc["subjects"]["alice"]["delegated_by"] = json!("worker");
	assert!(policy(doc).validate().is_err());
}
