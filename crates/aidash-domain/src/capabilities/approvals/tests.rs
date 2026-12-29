use super::*;
use crate::policy::{Resource, SubjectKind};
use rstest::{fixture, rstest};

#[fixture]
fn bundle() -> PolicyBundle {
	serde_json::from_value(json!({"tenant":"tenant","subjects":{"user":{"kind":"user"},"deployment_administrator":{"kind":"user","attributes":{"capability_approver":true}},"agent":{"kind":"agent", "node": crate::nodes::NodeName::derived("acme"),"attributes":{"capability_approver":true}}},"policies":[{"id":"approve","effect":"allow","subjects":{"any":true},"actions":["capability.approve"],"resources":{"kinds":["outbound"]},"condition":{"op":"eq","left":{"source":"environment","path":"/transport"},"right":{"source":"literal","value":"api"}}}]})).unwrap()
}
fn evaluation(subject: &str) -> Evaluation {
	Evaluation {
		subject: subject.into(),
		action: "capability.approve".into(),
		resource: Resource {
			tenant: "tenant".into(),
			kind: "outbound".into(),
			id: "https://example.com".into(),
			attributes: json!({}),
		},
		environment: json!({"transport":"api"}),
	}
}

#[rstest]
#[case::requester("user", "user", true)]
#[case::designated("deployment_administrator", "user", true)]
#[case::ordinary_other_user("user", "another", false)]
#[case::agent("agent", "user", false)]
#[case::unknown("unknown", "user", false)]
fn an_approver_must_be_an_enabled_authorized_human(
	bundle: PolicyBundle,
	#[case] subject: &str,
	#[case] requester: &str,
	#[case] eligible: bool,
) {
	assert_eq!(
		approver_eligible(&bundle, &evaluation(subject), requester),
		eligible
	);
}

#[rstest]
#[case::disabled("disabled")]
#[case::no_allow("no_allow")]
#[case::explicit_deny("deny")]
#[case::worker_transport("worker")]
fn designation_never_overrides_current_policy_or_subject_state(
	mut bundle: PolicyBundle,
	#[case] changed: &str,
) {
	let mut request = evaluation("deployment_administrator");
	match changed {
		"disabled" => {
			bundle
				.subjects
				.get_mut("deployment_administrator")
				.unwrap()
				.enabled = false
		}
		"no_allow" => bundle.policies.clear(),
		"deny" => {
			let mut policy = bundle.policies[0].clone();
			policy.id = "deny".into();
			policy.effect = crate::policy::Effect::Deny;
			bundle.policies.push(policy);
		}
		"worker" => request.environment["transport"] = json!("worker"),
		_ => panic!("unknown fixture"),
	}
	assert!(!approver_eligible(&bundle, &request, "user"));
}

#[rstest]
fn a_nonhuman_cannot_approve_even_when_it_is_the_requester(mut bundle: PolicyBundle) {
	bundle.subjects.get_mut("user").unwrap().kind = SubjectKind::Service;
	assert!(!approver_eligible(&bundle, &evaluation("user"), "user"));
}

#[test]
fn workbench_preserves_a_conditional_deny_with_an_independent_matching_branch() {
	let bundle: PolicyBundle = serde_json::from_value(json!({"tenant":"tenant","subjects":{"user":{"kind":"user","attributes":{"contractor":true}}},"policies":[{"id":"approval","effect":"allow","subjects":{"ids":["user"]},"actions":["capability.approve"],"resources":{"kinds":["tool"]}},{"id":"contractor-deny","effect":"deny","subjects":{"ids":["user"]},"actions":["capability.approve"],"resources":{"kinds":["tool"]},"condition":{"op":"any","conditions":[{"op":"exists","value":{"source":"resource","path":"/thread_id"}},{"op":"eq","left":{"source":"subject","path":"/contractor"},"right":{"source":"literal","value":true}}]}}]})).unwrap();
	let target = Resource {
		tenant: "tenant".into(),
		kind: "tool".into(),
		id: "fixture".into(),
		attributes: json!({}),
	};
	assert!(!workbench_approver_eligible(&bundle, "user", &target));
}

#[test]
fn workbench_approver_uses_only_the_approval_resource() {
	let mut bundle: PolicyBundle = serde_json::from_value(json!({"tenant":"tenant","subjects":{"user":{"kind":"user"}},"policies":[{"id":"approval","effect":"allow","subjects":{"ids":["user"]},"actions":["capability.approve"],"resources":{"kinds":["tool"]}}]})).unwrap();
	let target = Resource {
		tenant: "tenant".into(),
		kind: "tool".into(),
		id: "fixture".into(),
		attributes: json!({"operation":"invoke"}),
	};
	assert!(workbench_approver_eligible(&bundle, "user", &target));
	let mut invalid = bundle.clone();
	let mut malformed = invalid.policies[0].clone();
	malformed.id.clear();
	malformed.condition = Some(crate::policy::Condition::Exists {
		value: crate::policy::Operand::Resource {
			path: "/run_id".into(),
		},
	});
	invalid.policies.push(malformed);
	assert!(!workbench_approver_eligible(&invalid, "user", &target));
	bundle.subjects.get_mut("user").unwrap().enabled = false;
	assert!(!workbench_approver_eligible(&bundle, "user", &target));
	bundle.subjects.get_mut("user").unwrap().enabled = true;
	let mut denial = bundle.policies[0].clone();
	denial.id = "deny".into();
	denial.effect = crate::policy::Effect::Deny;
	bundle.policies.push(denial);
	assert!(!workbench_approver_eligible(&bundle, "user", &target));
	bundle.policies.pop();
	bundle.policies[0].condition = Some(crate::policy::Condition::Exists {
		value: crate::policy::Operand::Resource {
			path: "/thread_id".into(),
		},
	});
	assert!(!workbench_approver_eligible(&bundle, "user", &target));
	assert!(!workbench_approver_eligible(&bundle, "unknown", &target));
	bundle.policies[0].condition = Some(crate::policy::Condition::Exists {
		value: crate::policy::Operand::Resource {
			path: "/run_id".into(),
		},
	});
	assert!(!workbench_approver_eligible(&bundle, "user", &target));
	let mut forged = target.clone();
	forged.attributes["run_id"] = json!(uuid::Uuid::new_v4());
	assert!(!workbench_approver_eligible(&bundle, "user", &forged));
	bundle.policies[0].condition = Some(serde_json::from_value(json!({"op":"any","conditions":[{"op":"exists","value":{"source":"resource","path":"/thread_id"}},{"op":"eq","left":{"source":"literal","value":true},"right":{"source":"literal","value":true}}]})).unwrap());
	assert!(!workbench_approver_eligible(&bundle, "user", &target));
}

#[rstest]
#[case::ordinary(true, false, false, "approved")]
#[case::grant(false, true, false, "approved")]
#[case::approval(false, false, true, "pending")]
#[case::unapprovable(false, false, false, "blocked")]
fn requests_preserve_ordinary_grant_and_human_approval_precedence(
	#[case] direct: bool,
	#[case] grant: bool,
	#[case] designated: bool,
	#[case] state: &str,
) {
	assert_eq!(requested_state(direct, grant, designated).as_str(), state);
}

#[rstest]
#[case::pending("pending", false, "approval_required", "pending")]
#[case::expired("pending", true, "blocked", "expired")]
#[case::denied("denied", false, "blocked", "denied")]
#[case::approved("approved", false, "running", "approved")]
#[case::attempted("attempted", true, "running", "attempted")]
#[case::completed("completed", true, "completed", "completed")]
fn projection_keeps_the_existing_status_and_expiry_contract(
	#[case] state: &str,
	#[case] expired: bool,
	#[case] status: &str,
	#[case] approval_state: &str,
) {
	let record = Record {
		id: Uuid::from_u128(1),
		tenant: "tenant".into(),
		owner: "user".into(),
		area_id: None,
		kind: "outbound".into(),
		state: state.into(),
		revision: 7,
		data: json!({"targets":["https://example.com"],"approver":"deployment_administrator","attempted_at":"saved-timestamp"}),
		expires_at: None,
	};
	let value = projection(&record, expired).unwrap();
	assert_eq!(value["status"], status);
	assert_eq!(value["approval_state"], approval_state);
	assert_eq!(value["approval_revision"], 7);
	assert_eq!(value["effects_may_have_occurred"], true);
	assert_eq!(value["targets"], record.data["targets"]);
}

#[rstest]
fn the_decision_defaults_and_unknown_fields_match_the_http_contract() {
	let key = Uuid::from_u128(1);
	let value = json!({"idempotency_key":key,"expected_revision":3});
	let decision: ApprovalDecision = serde_json::from_value(value.clone()).unwrap();
	assert!(matches!(decision.choice, ApprovalChoice::AllowOnce));
	let mut unexpected = value;
	unexpected["unexpected"] = json!(true);
	assert!(serde_json::from_value::<ApprovalDecision>(unexpected).is_err());
}

#[rstest]
#[case::once("allow_once", |c: &ApprovalChoice| matches!(c, ApprovalChoice::AllowOnce))]
#[case::run("allow_run", |c: &ApprovalChoice| matches!(c, ApprovalChoice::AllowRun))]
#[case::always("allow_always", |c: &ApprovalChoice| matches!(c, ApprovalChoice::AllowAlways))]
#[case::deny("deny", |c: &ApprovalChoice| matches!(c, ApprovalChoice::Deny))]
fn the_decision_choices_use_their_wire_names(
	#[case] name: &str,
	#[case] is: fn(&ApprovalChoice) -> bool,
) {
	let choice: ApprovalChoice = serde_json::from_value(json!(name)).unwrap();
	assert!(is(&choice), "{name}");
}

#[rstest]
fn the_homes_person_approves_only_explicitly() {
	let who = Some("alice");
	assert_eq!(home_verdict(None, who), HomeVerdict::Pending);
	for approved in [
		json!({"approved":true}),
		json!({"choice":"allow_once"}),
		json!({"choice":"allow_run"}),
		json!({"choice":"allow_always"}),
	] {
		assert_eq!(
			home_verdict(Some(&approved), who),
			HomeVerdict::Approved {
				by: Some("alice".into())
			}
		);
	}
	for declined in [
		json!({"approved":false}),
		json!({"choice":"deny"}),
		json!({"approved":true,"choice":"deny"}),
		json!({"answer":"yes please"}),
		json!("approved"),
		json!({}),
	] {
		assert_eq!(home_verdict(Some(&declined), who), HomeVerdict::Declined);
	}
}
#[rstest]
fn an_unanswered_deadline_is_an_expiry_and_not_a_decline() {
	assert_eq!(
		home_verdict(Some(&answer_deadline()), None),
		HomeVerdict::Expired
	);
	// What the Home answers for a request nobody answered within 15 minutes.
	assert_eq!(
		home_verdict(Some(&json!({"approved":false,"expired":true})), None),
		HomeVerdict::Expired
	);
}
fn answer_deadline() -> Value {
	json!({"answered": false, "reason": "answer_deadline"})
}
#[rstest]
fn the_homes_prompt_names_one_https_url_and_its_own_origin() {
	let prompt = outbound_prompt("https://example.com/a?b=1", "https://example.com");
	assert!(check_outbound_prompt(&prompt).is_ok());
	for bad in [
		outbound_prompt("http://example.com/a", "http://example.com"),
		outbound_prompt("https://example.com/a", "https://other.example"),
		outbound_prompt("https://user:pw@example.com/a", "https://example.com"),
		outbound_prompt("https://example.com:8443/a", "https://example.com:8443"),
		json!({"tool":"connection_request","url":"https://example.com/a","origin":"https://example.com"}).to_string(),
		"not json".to_owned(),
	] {
		assert!(check_outbound_prompt(&bad).is_err(), "{bad}");
	}
}
