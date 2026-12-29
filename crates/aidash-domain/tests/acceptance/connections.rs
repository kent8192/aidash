//! ADR 0286: consent to one exact call, inside what the Owner allowed.
use crate::fixtures::*;
use crate::operations::asked_for;
use aidash_domain::consent::{
	CallEffect, ConnectionScope, Consent, ConsentRefusal, ConsentStatus, Decision, ExactCall,
	decide,
};
use aidash_domain::external_operations::ExternalOperation;
use aidash_domain::ids::ConnectionId;
use aidash_domain::task::Task;
use aidash_domain::workspace::Access;
use rstest::rstest;
use serde_json::{Value, json};

pub const HOST: &str = "mail.example.com";

fn connection() -> ConnectionId {
	id(0x50)
}

pub fn call(arguments: &Value) -> ExactCall {
	ExactCall::new(
		connection(),
		HOST,
		"mail.send",
		"team@example.com",
		arguments,
	)
	.unwrap()
}

pub fn connection_scope() -> ConnectionScope {
	ConnectionScope {
		connection_id: connection(),
		workspace_id: shared_workspace().id,
		destinations: [HOST.to_owned()].into(),
		operations: ["mail.send".to_owned(), "mail.search".to_owned()].into(),
		revoked_at: None,
	}
}

/// An operation of the Task that waits for a consent, and the question about it.
fn asked(task: &Task) -> (ExternalOperation, Consent) {
	let (run, authority) = working(task, 1, at(0));
	let operation = asked_for(task, (&run, &authority), &json!({"text": "Hello"}));
	let consent = Consent::ask(id(0x85), &operation, at(0));
	(operation, consent)
}

/// Change the target or the arguments while consent is pending: the decision covers neither. A
/// revoked Connection stops the call that was allowed.
#[test]
fn consent_invalidated_on_target_or_arg_change_and_egress_revocation_cut() {
	let task = task();
	let (operation, mut consent) = asked(&task);
	let asked_for = operation.call();
	assert_eq!(
		consent.permits(&operation, &task, Some(requester())),
		Err(ConsentRefusal::Undecided)
	);
	let mut other_text = operation.clone();
	other_text.arguments_sha256 = call(&json!({"text": "Goodbye"})).arguments_sha256;
	let mut other_target = operation.clone();
	other_target.key.target_key = "all@example.com".into();
	let mut other_host = operation.clone();
	other_host.destination = "mirror.example.com".into();
	// Whoever looks at a changed call decides about nothing.
	assert!(
		consent
			.decide(requester(), &task, &other_text.call(), true, at(1))
			.is_err()
	);
	consent
		.decide(requester(), &task, &asked_for, true, at(1))
		.unwrap();
	assert_eq!(
		consent.permits(&operation, &task, Some(requester())),
		Ok(())
	);
	assert!(!consent.invalidate_if_changed(&operation));
	for changed in [&other_text, &other_target, &other_host] {
		assert_eq!(
			consent.permits(changed, &task, Some(requester())),
			Err(ConsentRefusal::OtherCall)
		);
		let mut void = consent.clone();
		assert!(void.invalidate_if_changed(changed));
		assert_eq!(void.status, ConsentStatus::Invalidated);
		// Not even the former call has its consent back.
		assert!(void.permits(&operation, &task, Some(requester())).is_err());
	}
	// The same arguments in another key order are the same call.
	let reordered: Value = serde_json::from_str(r#"{"b": 1, "a": 2}"#).unwrap();
	assert_eq!(call(&reordered), call(&json!({"a": 2, "b": 1})));

	let mut scope = connection_scope();
	assert_eq!(scope.covers(&asked_for), Ok(()));
	scope.revoked_at = Some(at(2));
	assert_eq!(
		scope.covers(&asked_for),
		Err(ConsentRefusal::ConnectionRevoked)
	);
}

#[rstest]
#[case::known_read(CallEffect::KnownRead, Ok(Decision::Allow))]
#[case::discloses(CallEffect::Discloses, Ok(Decision::Ask))]
#[case::changes(CallEffect::Changes, Ok(Decision::Ask))]
#[case::uncertain(CallEffect::Uncertain, Ok(Decision::Ask))]
fn inside_the_scope_the_effect_decides(
	#[case] effect: CallEffect,
	#[case] expected: Result<Decision, ConsentRefusal>,
) {
	assert_eq!(
		decide(&connection_scope(), &call(&json!({})), effect),
		expected
	);
}

#[rstest]
#[case::another_host("mail.send", "evil.example.com")]
#[case::another_operation("mail.delete", HOST)]
fn outside_the_scope_nobody_is_even_asked(#[case] operation: &str, #[case] host: &str) {
	let outside = ExactCall {
		destination: host.into(),
		operation: operation.into(),
		..call(&json!({}))
	};
	for effect in [CallEffect::KnownRead, CallEffect::Changes] {
		assert_eq!(
			decide(&connection_scope(), &outside, effect),
			Err(ConsentRefusal::OutsideScope)
		);
	}
}

#[test]
fn consent_ends_when_whoever_gave_it_leaves_and_a_bystander_gives_none() {
	let task = task();
	let (operation, mut consent) = asked(&task);
	let asked_for = operation.call();
	let workspace = shared_workspace();
	let bystander = Access::read(&workspace, Some(&member_of(&workspace, id(0xA3)))).unwrap();
	assert!(
		consent
			.decide(bystander, &task, &asked_for, true, at(1))
			.unwrap_err()
			.is_forbidden()
	);
	consent
		.decide(requester(), &task, &asked_for, true, at(1))
		.unwrap();
	// Another person's current access does not stand in for the one who decided.
	for current in [None, Some(owner())] {
		assert_eq!(
			consent.permits(&operation, &task, current),
			Err(ConsentRefusal::DeciderLeft)
		);
	}
}

#[test]
fn a_denied_call_stays_denied() {
	let task = task();
	let (operation, mut consent) = asked(&task);
	let asked_for = operation.call();
	consent
		.decide(owner(), &task, &asked_for, false, at(1))
		.unwrap();
	assert_eq!(
		consent.permits(&operation, &task, Some(owner())),
		Err(ConsentRefusal::Denied)
	);
	assert!(
		consent
			.decide(owner(), &task, &asked_for, true, at(2))
			.is_err()
	);
}
