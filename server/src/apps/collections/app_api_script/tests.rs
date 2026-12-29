use super::*;
use aidash_domain::app_api::{DeclaredEffect, DeclaredEffects};
use rstest::rstest;

fn script(effects: &[&str]) -> AppCallerScope {
	AppCallerScope {
		caller_kind: AppCallerKind::ScriptRun,
		declared_effects: Some(DeclaredEffects::new(
			effects
				.iter()
				.map(|effect| DeclaredEffect::parse(effect).unwrap()),
		)),
		..AppCallerScope::browser_session()
	}
}

fn inline() -> AppCallerScope {
	AppCallerScope::inline_script(
		NodeName::parse("calm-river-abcd1234").unwrap(),
		Uuid::nil(),
		None,
		Some(Uuid::nil()),
	)
}

#[rstest]
#[case::declared_by_name("model:fast", "fast@1.2.0", true)]
#[case::declared_version("model:fast@1.2.0", "fast@1.2.0", true)]
#[case::other_version("model:fast@1.2.0", "fast@1.3.0", false)]
#[case::newest_of_a_declared_version("model:fast@1.2.0", "fast", false)]
#[case::other_model("model:fast", "faster", false)]
fn a_script_asks_only_the_models_it_declares(
	#[case] declared: &str,
	#[case] asked: &str,
	#[case] allowed: bool,
) {
	assert_eq!(
		model::require_declared(&script(&[declared]), asked).is_ok(),
		allowed
	);
}

#[rstest]
fn inline_code_reaches_neither_models_nor_agents_nor_events() {
	assert!(model::require_declared(&inline(), "fast").is_err());
	assert!(agents::require_declared(&inline(), "writer").is_err());
	assert!(events::require_declared(&inline()).is_err());
}

#[rstest]
#[case::nothing(&[], false)]
#[case::another_effect(&["records:write", "notify"], false)]
#[case::the_effect(&["events:emit"], true)]
fn a_script_sends_events_only_when_it_declares_them(
	#[case] effects: &[&str],
	#[case] allowed: bool,
) {
	assert_eq!(events::require_declared(&script(effects)).is_ok(), allowed);
}

#[rstest]
fn a_key_belongs_to_its_caller_and_its_target() {
	let caller = |invocation| AppCallerScope {
		invocation_id: Some(invocation),
		..script(&["records:read"])
	};
	let id = |scope: &AppCallerScope, topic| {
		keyed_id("event", scope, ("acme", "alice"), &["default", topic, "k"])
	};
	let (first, second) = (caller(Uuid::from_u128(1)), caller(Uuid::from_u128(2)));

	assert_eq!(id(&first, "sales"), id(&first, "sales"));
	assert_ne!(id(&first, "sales"), id(&second, "sales"));
	assert_ne!(id(&first, "sales"), id(&first, "stock"));
	let person = AppCallerScope::browser_session();
	let of = |tenant| {
		keyed_id(
			"event",
			&person,
			(tenant, "alice"),
			&["default", "sales", "k"],
		)
	};
	assert_ne!(of("acme"), of("globex"), "alice is another person there");
}

#[rstest]
fn a_notices_key_belongs_to_its_recipient_and_its_duty() {
	let call = |duty, invocation| AppCallerScope {
		duty_id: Some(Uuid::from_u128(duty)),
		invocation_id: Some(Uuid::from_u128(invocation)),
		run_id: Some(Uuid::from_u128(invocation)),
		..script(&["notify"])
	};
	let id = |scope: &AppCallerScope, tenant, recipient| {
		notice_id(scope, tenant, recipient, "k").unwrap()
	};
	let first = id(&call(1, 1), "acme", "alice");

	assert_eq!(first, id(&call(1, 2), "acme", "alice"));
	assert_ne!(first, id(&call(2, 1), "acme", "alice"));
	assert_ne!(first, id(&call(1, 1), "acme", "bob"));
	assert_ne!(first, id(&call(1, 1), "beta", "alice"));
	assert!(notice_id(&call(1, 1), "acme", "alice", " ").is_err());
}

#[rstest]
fn a_viewers_key_belongs_to_one_app_and_one_placement() {
	let screen = |app: &str, version: &str, placement| AppCallerScope {
		app: Some(aidash_domain::registry::EntityRef {
			id: app.into(),
			version: version.into(),
		}),
		placement: Some(aidash_domain::app_api::PlacementScope::Node {
			placement_id: Some(Uuid::from_u128(placement)),
			node: NodeName::parse("calm-river-abcd1234").unwrap(),
		}),
		..script(&["agent:*"])
	};
	let id = |scope: &AppCallerScope| {
		keyed_id("agent-thread", scope, ("acme", "alice"), &["default", "k"])
	};
	let first = id(&screen("acme.board", "1.0.0", 1));

	assert_eq!(first, id(&screen("acme.board", "1.1.0", 1)));
	assert_ne!(first, id(&screen("acme.queue", "1.0.0", 1)));
	assert_ne!(first, id(&screen("acme.board", "1.0.0", 2)));
}
