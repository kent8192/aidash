use super::*;
use ApprovalKind::{Generation, Outbound, ToolCall};
use ApprovalMode::{Auto, Bypass, DontAsk, Manual};
use Resolution::{Approve, Ask, Judge, Proceed, Refuse};
use rstest::rstest;
use serde_json::Value;

mod properties;

const TOOL: &str = "tool:crm#invoke";
const OPEN: Ceiling = Ceiling {
	may_approve: true,
	mode_allowed: true,
};
const NO_APPROVAL: Ceiling = Ceiling {
	may_approve: false,
	mode_allowed: true,
};
const NO_MODE: Ceiling = Ceiling {
	may_approve: true,
	mode_allowed: false,
};

fn id(n: u128) -> Uuid {
	Uuid::from_u128(n)
}

fn rule(n: u128, effect: RuleEffect) -> ApprovalRule {
	ApprovalRule {
		id: id(n),
		kind: ToolCall,
		target: RuleTarget::Exact(TOOL.into()),
		effect,
	}
}

fn settings(mode: ApprovalMode, rules: Vec<ApprovalRule>) -> Settings {
	Settings {
		mode,
		rules,
		bypass_accepted: true,
		auto_available: true,
	}
}

fn decide(settings: &Settings, ceiling: Ceiling) -> Resolution {
	resolve(
		TenantStance::NeedsApproval,
		Some(settings),
		ceiling,
		ToolCall,
		TOOL,
		false,
	)
}

#[rstest]
#[case::forbidden_beats_every_allowance(TenantStance::Forbidden, Refuse(RefusedBy::Tenant))]
#[case::direct_permission_needs_nothing(TenantStance::Direct, Proceed)]
fn the_tenant_policy_decides_before_any_rule_or_mode(
	#[case] stance: TenantStance,
	#[case] expected: Resolution,
) {
	let bypass = settings(Bypass, vec![rule(1, RuleEffect::Deny)]);

	assert_eq!(
		resolve(stance, Some(&bypass), OPEN, ToolCall, TOOL, false),
		expected
	);
	assert_eq!(
		resolve(stance, None, NO_APPROVAL, ToolCall, TOOL, false),
		expected
	);
}

#[rstest]
#[case::deny_beats_ask_and_allow(
	vec![rule(1, RuleEffect::Allow), rule(2, RuleEffect::Ask), rule(3, RuleEffect::Deny)],
	Refuse(RefusedBy::Rule(id(3)))
)]
#[case::ask_beats_allow(vec![rule(1, RuleEffect::Allow), rule(2, RuleEffect::Ask)], Ask)]
#[case::allow_alone_approves(vec![rule(1, RuleEffect::Allow)], Approve(GivenBy::Rule(id(1))))]
#[case::the_smallest_id_of_the_winning_effect_decides(
	vec![rule(9, RuleEffect::Deny), rule(4, RuleEffect::Deny), rule(2, RuleEffect::Allow)],
	Refuse(RefusedBy::Rule(id(4)))
)]
#[case::the_smallest_allow_names_the_approval(
	vec![rule(6, RuleEffect::Allow), rule(5, RuleEffect::Allow)],
	Approve(GivenBy::Rule(id(5)))
)]
fn rules_apply_deny_before_ask_before_allow(
	#[case] rules: Vec<ApprovalRule>,
	#[case] expected: Resolution,
) {
	assert_eq!(decide(&settings(Manual, rules), OPEN), expected);
}

#[rstest]
#[case::manual_within(Manual, OPEN, false, Ask)]
#[case::manual_beyond(Manual, NO_APPROVAL, false, Ask)]
#[case::dont_ask_within(DontAsk, OPEN, false, Refuse(RefusedBy::DontAsk))]
#[case::dont_ask_beyond(DontAsk, NO_APPROVAL, false, Refuse(RefusedBy::DontAsk))]
#[case::bypass_within(Bypass, OPEN, false, Approve(GivenBy::Bypass))]
#[case::bypass_beyond_the_ceiling(Bypass, NO_APPROVAL, false, Ask)]
#[case::bypass_not_allowed_acts_as_manual(Bypass, NO_MODE, false, Ask)]
#[case::auto_within(Auto, OPEN, false, Judge)]
#[case::auto_beyond_the_ceiling(Auto, NO_APPROVAL, false, Ask)]
#[case::auto_not_allowed_acts_as_manual(Auto, NO_MODE, false, Ask)]
#[case::auto_suspended_asks(Auto, OPEN, true, Ask)]
#[case::suspension_changes_nothing_else(Bypass, OPEN, true, Approve(GivenBy::Bypass))]
fn the_mode_decides_what_no_rule_covers(
	#[case] mode: ApprovalMode,
	#[case] ceiling: Ceiling,
	#[case] auto_suspended: bool,
	#[case] expected: Resolution,
) {
	let resolution = resolve(
		TenantStance::NeedsApproval,
		Some(&settings(mode, vec![])),
		ceiling,
		ToolCall,
		TOOL,
		auto_suspended,
	);

	assert_eq!(resolution, expected);
}

#[rstest]
#[case::exact_target(
	ToolCall,
	RuleTarget::Exact(TOOL.into()),
	ToolCall,
	TOOL,
	Approve(GivenBy::Rule(id(1)))
)]
#[case::every_target_of_the_kind(
	ToolCall,
	RuleTarget::Every,
	ToolCall,
	"tool:other#invoke",
	Approve(GivenBy::Rule(id(1)))
)]
#[case::another_target(ToolCall, RuleTarget::Exact(TOOL.into()), ToolCall, "tool:other#invoke", Ask)]
#[case::another_operation(ToolCall, RuleTarget::Exact(TOOL.into()), ToolCall, "tool:crm#other", Ask)]
#[case::every_covers_no_other_kind(ToolCall, RuleTarget::Every, Outbound, TOOL, Ask)]
#[case::exact_target_of_another_kind(
	Outbound,
	RuleTarget::Exact("https://example.com".into()),
	Generation,
	"https://example.com",
	Ask
)]
#[case::generation_policy(
	Generation,
	RuleTarget::Every,
	Generation,
	"policy",
	Approve(GivenBy::Rule(id(1)))
)]
fn a_rule_covers_only_its_kind_and_its_target(
	#[case] rule_kind: ApprovalKind,
	#[case] target: RuleTarget,
	#[case] kind: ApprovalKind,
	#[case] name: &str,
	#[case] expected: Resolution,
) {
	let allowing = settings(
		Manual,
		vec![ApprovalRule {
			id: id(1),
			kind: rule_kind,
			target,
			effect: RuleEffect::Allow,
		}],
	);

	assert_eq!(
		resolve(
			TenantStance::NeedsApproval,
			Some(&allowing),
			OPEN,
			kind,
			name,
			false
		),
		expected
	);
}

#[rstest]
#[case::manual_needs_no_policy(Manual, true, true, true)]
#[case::dont_ask_needs_no_policy(DontAsk, true, true, true)]
#[case::auto_needs_the_policy(Auto, true, true, true)]
#[case::auto_without_the_policy(Auto, true, false, false)]
#[case::bypass_needs_the_policy_and_acceptance(Bypass, true, true, true)]
#[case::bypass_without_the_policy(Bypass, true, false, false)]
#[case::bypass_without_acceptance(Bypass, false, true, false)]
fn the_ceiling_follows_the_policy_and_the_recorded_acceptance(
	#[case] mode: ApprovalMode,
	#[case] accepted: bool,
	#[case] mode_policy: bool,
	#[case] allowed: bool,
) {
	let person = Settings {
		mode,
		rules: vec![],
		bypass_accepted: accepted,
		auto_available: true,
	};

	let ceiling = person.ceiling(Standing {
		approver: true,
		advance: true,
		mode: mode_policy,
	});

	assert_eq!(ceiling.mode_allowed, allowed);
	assert!(ceiling.may_approve);
}

fn decided(second: u32, state: &str, how: Value) -> Record {
	let mut data = json!({"decided_at": format!("2026-10-20T10:00:{second:02}Z")});
	for (key, value) in how.as_object().unwrap() {
		data[key] = value.clone();
	}
	Record {
		id: Uuid::from_u128(u128::from(second)),
		tenant: "tenant".into(),
		owner: "alice".into(),
		area_id: None,
		kind: "tool_call".into(),
		state: state.into(),
		revision: 2,
		data,
		expires_at: None,
	}
}
fn blocked(second: u32) -> Record {
	decided(
		second,
		"denied",
		json!({"refused_by":{"mode":"auto","reason":"destructive"}}),
	)
}
fn unavailable(second: u32) -> Record {
	decided(
		second,
		"denied",
		json!({"refused_by":{"mode":"auto","reason":"unavailable"}}),
	)
}
fn allowed(second: u32) -> Record {
	decided(
		second,
		"consumed",
		json!({"given_by":{"mode":"auto","decision":id(9)},"approval_mode":"advance"}),
	)
}
fn approved_by_a_person(second: u32) -> Record {
	decided(
		second,
		"consumed",
		json!({"decided_by":"alice","approval_mode":"allow_once"}),
	)
}

fn counts(records: &[Record]) -> (u32, u32) {
	let blocks = AutoBlocks::of(records);
	(blocks.trailing, blocks.since_person)
}

#[test]
fn blocks_count_in_a_row_and_in_all_until_a_person_approves() {
	assert_eq!(counts(&[]), (0, 0));
	assert_eq!(counts(&[blocked(1), blocked(2)]), (2, 2));
	assert_eq!(counts(&[blocked(1), allowed(2), blocked(3)]), (1, 2));
	assert_eq!(
		counts(&[blocked(1), blocked(2), approved_by_a_person(3)]),
		(0, 0)
	);
	assert_eq!(
		counts(&[blocked(1), approved_by_a_person(2), blocked(3), blocked(4)]),
		(2, 2)
	);
	assert!(AutoBlocks::of(&[blocked(1), blocked(2), blocked(3)]).suspended());
	assert!(!AutoBlocks::of(&[blocked(1), blocked(2), allowed(3), blocked(4)]).suspended());
}

#[test]
fn a_refusal_with_no_verdict_counts_in_all_but_neither_adds_to_nor_ends_the_blocks_in_a_row() {
	assert_eq!(counts(&[blocked(1), unavailable(2), blocked(3)]), (2, 3));
	assert_eq!(
		counts(&[unavailable(1), unavailable(2), unavailable(3)]),
		(0, 3)
	);
	assert!(!AutoBlocks::of(&[unavailable(1), unavailable(2), unavailable(3)]).suspended());
}
