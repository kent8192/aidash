//! The domain policy suite covers evaluation and validation. Exercise the server re-export here.
use aidash_server::apps::identity::services::policy::{Evaluation, PolicyBundle};
use serde_json::{Value, json};

#[rstest::fixture]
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

#[rstest::fixture]
fn input() -> Evaluation {
	serde_json::from_value(json!({"subject":"alice","action":"thread.read",
        "resource":{"tenant":"acme","kind":"thread","id":"w1","attributes":{"team":"research"}},
        "environment":{"network":"vpn"}}))
	.unwrap()
}

fn policy_bundle(value: Value) -> PolicyBundle {
	serde_json::from_value(value).unwrap()
}

#[rstest::rstest]
fn may_allow_keeps_explicit_actions_out_of_a_wildcard(mut document: Value) {
	document["policies"][0]["actions"] = json!(["*"]);
	let bundle = policy_bundle(document);
	assert!(bundle.may_allow("alice", "thread.read"));
	assert!(!bundle.may_allow("alice", "approval.mode.bypass"));
}

#[rstest::rstest]
#[case::every_resource("alice", json!({"subjects":{"any":true},"resources":{"kinds":["*"]}}), false)]
#[case::every_resource_named_by_id("alice", json!({"subjects":{"ids":["alice"]},"resources":{"kinds":["*"],"ids":["*"]}}), false)]
#[case::a_delegator_denied("worker", json!({"subjects":{"ids":["alice"]},"resources":{"kinds":["*"]}}), false)]
#[case::another_subject("alice", json!({"subjects":{"ids":["worker"]},"resources":{"kinds":["*"]}}), true)]
#[case::another_action("alice", json!({"subjects":{"any":true},"actions":["thread.write"],"resources":{"kinds":["*"]}}), true)]
#[case::one_kind("alice", json!({"subjects":{"any":true},"resources":{"kinds":["thread"]}}), true)]
#[case::some_resources("alice", json!({"subjects":{"any":true},"resources":{"kinds":["*"],"ids":["w1"]}}), true)]
#[case::a_condition("alice", json!({"subjects":{"any":true},"resources":{"kinds":["*"]},
	"condition":{"op":"exists","value":{"source":"environment","path":"/network"}}}), true)]
fn may_allow_gives_way_to_a_deny_that_covers_every_resource(
	mut document: Value,
	#[case] subject: &str,
	#[case] deny: Value,
	#[case] expected: bool,
) {
	let mut policy = json!({"id":"deny","effect":"deny","actions":["thread.read"]});
	policy
		.as_object_mut()
		.unwrap()
		.extend(deny.as_object().unwrap().clone());
	document["policies"].as_array_mut().unwrap().push(policy);
	let bundle = policy_bundle(document);
	bundle.validate().unwrap();
	assert_eq!(bundle.may_allow(subject, "thread.read"), expected);
}
