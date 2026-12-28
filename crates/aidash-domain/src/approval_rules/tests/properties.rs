//! Properties of [`resolve`] over generated settings (#1200). The cases in
//! the parent module pin single examples; these hold for every combination of
//! stance, mode, ceiling and rules.
use super::super::*;
use proptest::prelude::*;

const TARGETS: [&str; 2] = ["tool:crm#invoke", "tool:mail#send"];

fn kind() -> impl Strategy<Value = ApprovalKind> {
	prop_oneof![
		Just(ApprovalKind::ToolCall),
		Just(ApprovalKind::Sampling),
		Just(ApprovalKind::Outbound),
		Just(ApprovalKind::Generation),
	]
}

fn effect() -> impl Strategy<Value = RuleEffect> {
	prop_oneof![
		Just(RuleEffect::Allow),
		Just(RuleEffect::Ask),
		Just(RuleEffect::Deny)
	]
}

fn target() -> impl Strategy<Value = RuleTarget> {
	prop_oneof![
		Just(RuleTarget::Every),
		(0..TARGETS.len()).prop_map(|i| RuleTarget::Exact(TARGETS[i].to_owned())),
	]
}

fn rule() -> impl Strategy<Value = ApprovalRule> {
	// Few ids, so rules of one effect often compete for the smallest id.
	(1u128..=8, kind(), target(), effect()).prop_map(|(id, kind, target, effect)| ApprovalRule {
		id: Uuid::from_u128(id),
		kind,
		target,
		effect,
	})
}

fn settings() -> impl Strategy<Value = Settings> {
	(
		prop_oneof![
			Just(ApprovalMode::Manual),
			Just(ApprovalMode::Auto),
			Just(ApprovalMode::DontAsk),
			Just(ApprovalMode::Bypass),
		],
		prop::collection::vec(rule(), 0..6),
		any::<bool>(),
		any::<bool>(),
	)
		.prop_map(|(mode, rules, bypass_accepted, auto_available)| Settings {
			mode,
			rules,
			bypass_accepted,
			auto_available,
		})
}

fn stance() -> impl Strategy<Value = TenantStance> {
	prop_oneof![
		Just(TenantStance::Forbidden),
		Just(TenantStance::Direct),
		Just(TenantStance::NeedsApproval),
	]
}

fn ceiling() -> impl Strategy<Value = Ceiling> {
	(any::<bool>(), any::<bool>()).prop_map(|(may_approve, mode_allowed)| Ceiling {
		may_approve,
		mode_allowed,
	})
}

/// One call of [`resolve`] with everything generated.
#[derive(Debug, Clone)]
struct Case {
	stance: TenantStance,
	settings: Option<Settings>,
	ceiling: Ceiling,
	kind: ApprovalKind,
	target: &'static str,
	auto_suspended: bool,
}

impl Case {
	fn resolve(&self) -> Resolution {
		resolve(
			self.stance,
			self.settings.as_ref(),
			self.ceiling,
			self.kind,
			self.target,
			self.auto_suspended,
		)
	}
}

fn case() -> impl Strategy<Value = Case> {
	(
		stance(),
		prop::option::of(settings()),
		ceiling(),
		kind(),
		0..TARGETS.len(),
		any::<bool>(),
	)
		.prop_map(
			|(stance, settings, ceiling, kind, target, auto_suspended)| Case {
				stance,
				settings,
				ceiling,
				kind,
				target: TARGETS[target],
				auto_suspended,
			},
		)
}

proptest! {
	#[test]
	fn a_forbidding_tenant_always_refuses(case in case()) {
		let case = Case { stance: TenantStance::Forbidden, ..case };
		prop_assert_eq!(case.resolve(), Resolution::Refuse(RefusedBy::Tenant));
	}

	#[test]
	fn a_matching_deny_refuses_once_a_person_decides(case in case(), settings in settings(), deny in rule()) {
		// A deny refuses only where the person's rules apply: the Tenant asks
		// for an approval and the Run's chain starts at a person.
		let deny = ApprovalRule {
			kind: case.kind,
			target: RuleTarget::Exact(case.target.to_owned()),
			effect: RuleEffect::Deny,
			..deny
		};
		let mut settings = settings;
		settings.rules.push(deny);
		let smallest = settings
			.rules
			.iter()
			.filter(|rule| {
				rule.effect == RuleEffect::Deny && rule.kind == case.kind && rule.target.matches(case.target)
			})
			.map(|rule| rule.id)
			.min()
			.unwrap();
		let case = Case { stance: TenantStance::NeedsApproval, settings: Some(settings), ..case };
		prop_assert_eq!(case.resolve(), Resolution::Refuse(RefusedBy::Rule(smallest)));
	}

	#[test]
	fn without_the_ceiling_nothing_is_approved_in_advance(case in case()) {
		let case = Case { ceiling: Ceiling { may_approve: false, ..case.ceiling }, ..case };
		prop_assert!(!matches!(case.resolve(), Resolution::Approve(_)), "{:?}", case.resolve());
	}

	#[test]
	fn an_allow_rule_never_lifts_a_tenant_or_rule_refusal(case in case(), allow in rule()) {
		// Only refusals by the Tenant or by a deny rule: Don't ask refuses a
		// call no rule matches, and an allow rule may then approve it.
		let before = case.resolve();
		prop_assume!(matches!(before, Resolution::Refuse(RefusedBy::Tenant | RefusedBy::Rule(_))));
		let mut case = case;
		if let Some(settings) = case.settings.as_mut() {
			settings.rules.push(ApprovalRule { effect: RuleEffect::Allow, ..allow });
		}
		prop_assert_eq!(case.resolve(), before);
	}
}
