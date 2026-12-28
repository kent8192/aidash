use super::*;
use crate::approval_rules::{MODE_BYPASS, MODE_RESOURCE};
use crate::identity::tenant_administration::{ACTIONS, ADMINISTRATION_ACTIONS};
use rstest::rstest;
use std::collections::BTreeSet;

fn entropy(seed: u128) -> [u8; 16] {
	seed.to_le_bytes()
}

fn allows(bundle: &PolicyBundle, subject: &str, action: &str) -> bool {
	bundle
		.evaluate(&Evaluation {
			subject: subject.into(),
			action: action.into(),
			resource: Resource {
				tenant: bundle.tenant.clone(),
				kind: administration::resource_kind(action).into(),
				id: COLLECTION.into(),
				attributes: json!({}),
			},
			environment: json!({}),
		})
		.allowed
}

#[rstest]
#[case::zero(0)]
#[case::ones(u128::MAX)]
#[case::mixed(0x0123_4567_89ab_cdef_fedc_ba98_7654_3210)]
fn names_are_adjective_noun_and_eight_characters(#[case] seed: u128) {
	let name = TenantName::from_entropy(entropy(seed));
	let parts: Vec<_> = name.as_str().split('-').collect();
	assert_eq!(parts.len(), 3, "{name}");
	assert!(words::ADJECTIVES.contains(&parts[0]));
	assert!(words::NOUNS.contains(&parts[1]));
	assert_eq!(parts[2].len(), 8);
	assert!(
		parts[2]
			.bytes()
			.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
	);
	assert!(name.as_str().len() <= 63);
	identifier(name.as_str()).unwrap();
}

#[test]
fn names_rarely_collide() {
	let names: BTreeSet<_> = (0..10_000u128)
		.map(|seed| TenantName::from_entropy(entropy(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15))))
		.collect();
	assert_eq!(names.len(), 10_000);
}

#[test]
fn word_lists_are_unique_short_and_lowercase() {
	for list in [&words::ADJECTIVES[..], &words::NOUNS[..]] {
		let unique: BTreeSet<_> = list.iter().collect();
		assert_eq!(unique.len(), list.len());
		assert!(
			list.iter()
				.all(|word| word.len() <= 9 && word.bytes().all(|b| b.is_ascii_lowercase()))
		);
	}
}

#[rstest]
#[case::trimmed("  Research team ", Some("Research team"))]
#[case::unicode("研究チーム", Some("研究チーム"))]
#[case::sixty_four(&"a".repeat(64), Some(&*"a".repeat(64)))]
#[case::empty("   ", None)]
#[case::too_long(&"a".repeat(65), None)]
#[case::control("team\u{7}", None)]
#[case::newline("team\nname", None)]
fn labels_are_trimmed_and_bounded(#[case] input: &str, #[case] expected: Option<&str>) {
	assert_eq!(label(input).ok().as_deref(), expected);
}

fn at(seconds: i64) -> DateTime<Utc> {
	DateTime::from_timestamp(1_800_000_000 + seconds, 0).unwrap()
}

fn open() -> TenancyRules {
	TenancyRules {
		tenant_creation: true,
		..TenancyRules::of(Offering::SelfHosted)
	}
}

/// #238's table: Dedicated has the Self-hosted column, Cloud lets people start
/// Tenants, and every Offering has Invitations and the same limits.
#[rstest]
#[case(Offering::SelfHosted, false)]
#[case(Offering::Cloud, true)]
#[case(Offering::Dedicated, false)]
fn each_offering_supplies_its_column_of_defaults(
	#[case] offering: Offering,
	#[case] self_service: bool,
) {
	assert_eq!(
		TenancyRules::of(offering),
		TenancyRules {
			personal_tenants: self_service,
			tenant_creation: self_service,
			creation_per_hour: 5,
			creation_total: 20,
			invitations: true,
			deletion_grace_days: 30,
			node_deletion_grace_days: 30,
			audit_retention_days: 365,
			nodes_per_tenant: 10,
		}
	);
}

#[test]
fn creation_needs_the_rule() {
	assert_eq!(
		check_creation(&TenancyRules::of(Offering::SelfHosted), at(0), &[], 0),
		Err(CreationRefusal::NotAllowed)
	);
	assert_eq!(check_creation(&open(), at(0), &[], 0), Ok(()));
}

#[test]
fn the_hourly_limit_waits_for_the_oldest_creation_in_the_window() {
	let now = at(3_600);
	let recent = [at(600), at(100), at(1_200), at(2_000), at(3_000), at(-10)];
	assert_eq!(
		check_creation(&open(), now, &recent, 6),
		Err(CreationRefusal::HourlyLimit {
			retry_after_seconds: 100
		})
	);
	assert_eq!(check_creation(&open(), now, &recent[..4], 4), Ok(()));
}

#[test]
fn the_total_limit_counts_every_tenant_not_purged() {
	assert_eq!(
		check_creation(&open(), at(0), &[], 20),
		Err(CreationRefusal::TotalLimit)
	);
	assert_eq!(check_creation(&open(), at(0), &[], 19), Ok(()));
}

#[test]
fn a_zero_hourly_limit_allows_nothing() {
	let rules = TenancyRules {
		creation_per_hour: 0,
		..open()
	};
	assert_eq!(
		check_creation(&rules, at(0), &[], 0),
		Err(CreationRefusal::NotAllowed)
	);
}

#[test]
fn the_creator_administers_and_members_use() {
	let mut bundle = initial_policy("brave-otter-k3m9q2xa", true).unwrap();
	for action in ACTIONS.iter().chain(
		[
			TENANT_UPDATE,
			TENANT_DELETE,
			BILLING_ATTACH,
			"catalog.approve",
		]
		.iter(),
	) {
		assert!(allows(&bundle, OWNER, action), "{action}");
	}
	assert!(bundle.groups[ADMINISTRATORS].assignable);
	assert!(bundle.groups[MEMBERS].assignable);
	bundle.subjects.insert(
		"alice".into(),
		Subject {
			kind: SubjectKind::User,
			node: None,
			groups: [MEMBERS.to_owned()].into(),
			roles: BTreeSet::new(),
			attributes: json!({}),
			enabled: true,
			delegated_by: None,
		},
	);
	for action in [
		"thread.create",
		"scratch.create",
		"duty.create",
		"run.read",
		"registry.create",
		"marketplace.install",
		"installation.create",
		"tool.invoke",
		"credential.create",
		"semantic.index.manage",
	] {
		assert!(allows(&bundle, "alice", action), "{action}");
	}
	for action in ACTIONS.iter().chain(
		[
			TENANT_UPDATE,
			TENANT_DELETE,
			BILLING_ATTACH,
			"catalog.approve",
			"provider_credential.create",
			"research.disclose",
			"retention.update",
		]
		.iter(),
	) {
		assert!(!allows(&bundle, "alice", action), "{action}");
	}
}

#[test]
fn only_the_personal_tenant_owner_gets_bypass_by_default() {
	let personal = with_member(
		personal_initial_policy("personal").unwrap(),
		"alice",
		ADMINISTRATORS,
	);
	let personal = with_member(personal, "bob", MEMBERS);
	let shared = initial_policy("shared", true).unwrap();
	let permits = |bundle: &PolicyBundle, subject: &str| {
		bundle
			.evaluate(&Evaluation {
				subject: subject.into(),
				action: MODE_BYPASS.into(),
				resource: Resource {
					tenant: bundle.tenant.clone(),
					kind: MODE_RESOURCE.into(),
					id: "bypass".into(),
					attributes: json!({}),
				},
				environment: json!({}),
			})
			.allowed
	};
	assert!(permits(&personal, OWNER));
	assert!(!permits(&personal, "alice"));
	assert!(!permits(&personal, "bob"));
	assert!(!permits(&shared, OWNER));
}

#[test]
fn members_approve_tool_calls_and_nothing_else_they_could_be_asked_for() {
	let bundle = with_member(initial_policy("t", true).unwrap(), "alice", MEMBERS);
	let evaluate = |subject: &str, kind: &str, action: &str| {
		bundle
			.evaluate(&Evaluation {
				subject: subject.into(),
				action: action.into(),
				resource: Resource {
					tenant: bundle.tenant.clone(),
					kind: kind.into(),
					id: "tool-1".into(),
					attributes: json!({}),
				},
				environment: json!({}),
			})
			.allowed
	};
	assert!(evaluate("alice", "tool", "capability.approve"));
	for kind in ["outbound", "research", "generation"] {
		assert!(!evaluate("alice", kind, "capability.approve"), "{kind}");
	}
	// Calling without approval is never granted by default, not even by an
	// administrator's wildcard: the Tenant has to name it.
	assert!(!evaluate("alice", "tool", "tool.call_unapproved"));
	assert!(!evaluate(OWNER, "tool", "tool.call_unapproved"));
}

#[test]
fn members_may_approve_in_advance_and_use_auto_but_bypass_has_to_be_named() {
	let bundle = with_member(initial_policy("t", true).unwrap(), "alice", MEMBERS);
	let evaluate = |subject: &str, kind: &str, id: &str, action: &str| {
		bundle
			.evaluate(&Evaluation {
				subject: subject.into(),
				action: action.into(),
				resource: Resource {
					tenant: bundle.tenant.clone(),
					kind: kind.into(),
					id: id.into(),
					attributes: json!({}),
				},
				environment: json!({}),
			})
			.allowed
	};
	// Advancing is allowed on every kind, yet only what the member could
	// approve themselves is within the ceiling.
	for kind in ["tool", "outbound", "research", "generation"] {
		assert!(evaluate("alice", kind, "x", APPROVAL_ADVANCE), "{kind}");
	}
	assert!(!evaluate("alice", "outbound", "x", "capability.approve"));
	assert!(evaluate("alice", MODE_RESOURCE, "auto", MODE_AUTO));
	for subject in ["alice", OWNER] {
		assert!(
			!evaluate(subject, MODE_RESOURCE, "bypass", MODE_BYPASS),
			"{subject}"
		);
	}
}

#[test]
fn only_administrators_read_a_members_approval_settings() {
	// Arrange
	let bundle = with_member(initial_policy("t", true).unwrap(), "alice", MEMBERS);
	let read = administration::APPROVAL_READ;

	// Act + Assert: the action is judged on the member, and members never hold it.
	assert_eq!(administration::resource_kind(read), "subject");
	assert!(allows(&bundle, OWNER, read));
	assert!(!allows(&bundle, "alice", read));
	assert!(ACTIONS.contains(&read));
	assert!(!ADMINISTRATION_ACTIONS.contains(&read));
}

#[test]
fn the_mode_actions_are_judged_on_the_approval_mode_resource() {
	for action in [crate::approval_rules::MODE_AUTO, MODE_BYPASS] {
		assert_eq!(administration::resource_kind(action), MODE_RESOURCE);
	}
}

#[test]
fn a_wildcard_allow_never_grants_an_explicit_action_but_a_wildcard_deny_covers_it() {
	let mut bundle = initial_policy("t", true).unwrap();
	for action in crate::policy::EXPLICIT_ACTIONS {
		assert!(!allows(&bundle, OWNER, action), "{action}");
	}
	let mut named = bundle.policies[0].clone();
	named.id = "named".into();
	named.actions = crate::policy::EXPLICIT_ACTIONS
		.iter()
		.map(|action| (*action).to_owned())
		.collect();
	bundle.policies.push(named);
	for action in crate::policy::EXPLICIT_ACTIONS {
		assert!(allows(&bundle, OWNER, action), "{action}");
	}
	let mut deny = bundle.policies[0].clone();
	deny.id = "deny-all".into();
	deny.effect = crate::policy::Effect::Deny;
	deny.actions = ["*".to_owned()].into();
	bundle.policies.push(deny);
	for action in crate::policy::EXPLICIT_ACTIONS {
		assert!(!allows(&bundle, OWNER, action), "{action}");
	}
}

#[test]
fn a_tenant_without_a_creator_starts_empty() {
	let bundle = initial_policy("calm-heron-00000000", false).unwrap();
	assert!(bundle.subjects.is_empty());
	assert_eq!(bundle.policies.len(), 3);
}

fn with_member(mut bundle: PolicyBundle, name: &str, group: &str) -> PolicyBundle {
	bundle.subjects.insert(
		name.into(),
		Subject {
			kind: SubjectKind::User,
			node: None,
			groups: [group.to_owned()].into(),
			roles: BTreeSet::new(),
			attributes: json!({}),
			enabled: true,
			delegated_by: None,
		},
	);
	bundle
}

#[test]
fn an_administrator_counts_and_a_member_does_not() {
	let bundle = with_member(initial_policy("t", true).unwrap(), "alice", MEMBERS);
	assert!(has_unconditional_administrator(&bundle, [OWNER]));
	assert!(!has_unconditional_administrator(&bundle, ["alice"]));
	assert!(!has_unconditional_administrator(&bundle, ["missing"]));
	assert!(!has_unconditional_administrator(&bundle, []));
}

#[test]
fn an_administrator_who_cannot_delete_the_tenant_does_not_count() {
	let mut bundle = with_member(initial_policy("t", true).unwrap(), "alice", MEMBERS);
	bundle.policies.push(Policy {
		id: "alice-administers".into(),
		effect: Effect::Allow,
		subjects: SubjectSelector {
			ids: ["alice".into()].into(),
			..Default::default()
		},
		actions: ADMINISTRATION_ACTIONS
			.iter()
			.filter(|action| **action != TENANT_DELETE)
			.map(|action| (*action).to_owned())
			.collect(),
		resources: ResourceSelector {
			kinds: ["*".into()].into(),
			ids: BTreeSet::new(),
		},
		condition: None,
	});
	bundle.validate().unwrap();
	assert!(!has_unconditional_administrator(&bundle, ["alice"]));
}

#[test]
fn conditional_or_narrowed_administration_does_not_count() {
	let mut bundle = with_member(initial_policy("t", false).unwrap(), "bob", MEMBERS);
	let mut conditional = bundle.policies[0].clone();
	conditional.id = "conditional".into();
	conditional.subjects = SubjectSelector {
		ids: ["bob".into()].into(),
		..Default::default()
	};
	conditional.condition = Some(
		serde_json::from_value(json!({
		"op":"eq","left":{"source":"environment","path":"/transport"},
		"right":{"source":"literal","value":"api"}}))
		.unwrap(),
	);
	bundle.policies.push(conditional.clone());
	bundle.validate().unwrap();
	assert!(!has_unconditional_administrator(&bundle, ["bob"]));
	let mut narrowed = conditional;
	narrowed.id = "narrowed".into();
	narrowed.condition = None;
	narrowed.resources.ids = [COLLECTION.to_owned()].into();
	bundle.policies.push(narrowed);
	bundle.validate().unwrap();
	assert!(!has_unconditional_administrator(&bundle, ["bob"]));
}

#[test]
fn any_deny_on_an_administration_action_counts_against() {
	let mut bundle = initial_policy("t", true).unwrap();
	bundle.policies.push(Policy {
		id: "no-invites-on-weekends".into(),
		effect: Effect::Deny,
		subjects: SubjectSelector {
			ids: [OWNER.into()].into(),
			..Default::default()
		},
		actions: [ADMINISTRATION_ACTIONS[6].to_owned()].into(),
		resources: ResourceSelector {
			kinds: ["invitation".into()].into(),
			ids: ["someone-else".into()].into(),
		},
		condition: Some(
			serde_json::from_value(json!({
				"op":"eq","left":{"source":"environment","path":"/day"},
				"right":{"source":"literal","value":"sunday"}}))
			.unwrap(),
		),
	});
	bundle.validate().unwrap();
	assert!(!has_unconditional_administrator(&bundle, [OWNER]));
}

#[test]
fn an_administrator_who_cannot_repair_the_policy_does_not_count() {
	let mut bundle = initial_policy("t", true).unwrap();
	assert!(ADMINISTRATION_ACTIONS.contains(&"policy.update"));
	bundle.policies.push(Policy {
		id: "no-policy-writes".into(),
		effect: Effect::Deny,
		subjects: SubjectSelector {
			ids: [OWNER.into()].into(),
			..Default::default()
		},
		actions: ["policy.update".to_owned()].into(),
		resources: ResourceSelector {
			kinds: ["policy".into()].into(),
			ids: BTreeSet::new(),
		},
		condition: None,
	});
	bundle.validate().unwrap();
	assert!(!has_unconditional_administrator(&bundle, [OWNER]));
}

#[rstest]
#[case::default(None, Some(7 * 24 * 3600))]
#[case::shorter(Some(3600), Some(3600))]
#[case::too_short(Some(59), None)]
#[case::too_long(Some(7 * 24 * 3600 + 1), None)]
fn invitations_last_at_most_seven_days(
	#[case] requested: Option<i64>,
	#[case] expected: Option<i64>,
) {
	assert_eq!(
		invitation::lifetime(requested)
			.ok()
			.map(|duration| duration.num_seconds()),
		expected
	);
}

#[test]
fn members_and_their_agents_create_subnodes_without_a_named_grant() {
	use crate::identity::tenant_administration::{SUBNODE_CREATE, add_agent_subject};
	let mut bundle = initial_policy("tenant", true).unwrap();
	add_agent_subject(
		&mut bundle,
		"worker",
		&crate::nodes::NodeName::derived("fixture"),
		&[MEMBERS.to_owned()].into(),
	)
	.unwrap();
	// #1012, ADR 0143: an ordinary member action, which the administrators'
	// wildcard also covers.
	assert!(allows(&bundle, "worker", SUBNODE_CREATE));
	assert!(allows(&bundle, OWNER, SUBNODE_CREATE));
	assert!(!crate::policy::EXPLICIT_ACTIONS.contains(&SUBNODE_CREATE));
}

#[test]
fn declining_a_paused_call_is_the_administrators_unless_the_tenant_names_it() {
	let bundle = with_member(initial_policy("t", true).unwrap(), "alice", MEMBERS);
	// Every member may control a Run, so control alone must not let a colleague push on
	// someone else's Run.
	assert!(allows(&bundle, "alice", "run.control"));
	assert!(!allows(&bundle, "alice", "run.decline_call"));
	assert!(allows(&bundle, OWNER, "run.decline_call"));
	assert!(!MEMBER_ACTIONS.contains(&"run.decline_call"));
	assert!(!crate::policy::EXPLICIT_ACTIONS.contains(&"run.decline_call"));
}

/// #966: Bootstrap keeps a usable reserved subject, falls back to `owner`,
/// and never restores an unusable `owner`.
#[rstest]
#[case::fresh_tenant_adds_owner(None, None, BootstrapSubject::New(OWNER.into()))]
#[case::usable_owner_is_kept(Some(true), None, BootstrapSubject::Existing(OWNER.into()))]
#[case::disabled_owner_gets_a_new_subject(
	Some(false),
	None,
	BootstrapSubject::New(HOST_ADMINISTRATOR.into())
)]
#[case::disabled_owner_keeps_the_reserved_subject(
	Some(false),
	Some(HOST_ADMINISTRATOR),
	BootstrapSubject::Existing(HOST_ADMINISTRATOR.into())
)]
#[case::reserved_owner_that_is_disabled_moves(
	Some(false),
	Some(OWNER),
	BootstrapSubject::New(HOST_ADMINISTRATOR.into())
)]
fn bootstrap_chooses_a_usable_administrator_subject(
	#[case] owner_enabled: Option<bool>,
	#[case] reserved: Option<&str>,
	#[case] expected: BootstrapSubject,
) {
	let mut bundle = initial_policy("t", false).unwrap();
	bundle.subjects.remove(OWNER);
	if let Some(enabled) = owner_enabled {
		administration::add_user_subject(
			&mut bundle,
			OWNER,
			&BTreeSet::from([ADMINISTRATORS.to_owned()]),
		)
		.unwrap();
		bundle.subjects.get_mut(OWNER).unwrap().enabled = enabled;
	}
	if reserved == Some(HOST_ADMINISTRATOR) {
		administration::add_user_subject(
			&mut bundle,
			HOST_ADMINISTRATOR,
			&BTreeSet::from([ADMINISTRATORS.to_owned()]),
		)
		.unwrap();
	}
	assert_eq!(
		bootstrap_subject(&bundle, reserved, &BTreeSet::new()),
		expected
	);
}

#[rstest]
#[case::not_an_administrator(|s: &mut Subject| { s.groups.remove(ADMINISTRATORS); })]
#[case::disabled(|s: &mut Subject| s.enabled = false)]
#[case::agent(|s: &mut Subject| s.kind = SubjectKind::Agent)]
fn an_unusable_subject_is_skipped_for_the_next_free_name(#[case] spoil: fn(&mut Subject)) {
	let mut bundle = initial_policy("t", true).unwrap();
	let admins = BTreeSet::from([ADMINISTRATORS.to_owned()]);
	administration::add_user_subject(&mut bundle, HOST_ADMINISTRATOR, &admins).unwrap();
	spoil(bundle.subjects.get_mut(OWNER).unwrap());
	spoil(bundle.subjects.get_mut(HOST_ADMINISTRATOR).unwrap());
	assert!(!usable_administrator(&bundle, OWNER));
	assert_eq!(
		bootstrap_subject(&bundle, Some(HOST_ADMINISTRATOR), &BTreeSet::new()),
		BootstrapSubject::New(format!("{HOST_ADMINISTRATOR}-2"))
	);
}

/// The bundle an integration writes when it keeps only its own subjects
/// (#1170): the Initial Policy without `administrators` and what allows it.
fn without_administrators(creator: bool) -> PolicyBundle {
	let mut bundle = initial_policy("t", creator).unwrap();
	bundle.subjects.remove(OWNER);
	bundle.groups.remove(ADMINISTRATORS);
	bundle.policies.retain(|policy| policy.id != ADMINISTRATORS);
	bundle.validate().unwrap();
	bundle
}

/// A deny of `policy.update` to everyone in `administrators`.
fn deny_policy_update() -> Policy {
	Policy {
		id: "no-policy-writers".into(),
		effect: Effect::Deny,
		subjects: SubjectSelector {
			groups: [ADMINISTRATORS.to_owned()].into(),
			..Default::default()
		},
		actions: ["policy.update".to_owned()].into(),
		resources: ResourceSelector {
			kinds: ["*".into()].into(),
			ids: BTreeSet::new(),
		},
		condition: None,
	}
}

#[test]
fn the_initial_policy_has_an_administrator_group() {
	assert!(has_administrator_group(
		&initial_policy("t", false).unwrap()
	));
}

#[rstest]
#[case::group_dropped(|b: &mut PolicyBundle| {
	b.subjects.remove(OWNER);
	b.groups.remove(ADMINISTRATORS);
	b.policies.retain(|p| p.id != ADMINISTRATORS);
})]
#[case::allow_dropped(|b: &mut PolicyBundle| b.policies.retain(|p| p.id != ADMINISTRATORS))]
#[case::denied(|b: &mut PolicyBundle| b.policies.push(deny_policy_update()))]
#[case::conditional(|b: &mut PolicyBundle| {
	let allow = b.policies.iter_mut().find(|p| p.id == ADMINISTRATORS).unwrap();
	allow.condition = Some(
		serde_json::from_value(json!({
		"op":"eq","left":{"source":"environment","path":"/transport"},
		"right":{"source":"literal","value":"api"}}))
		.unwrap(),
	);
})]
fn a_policy_without_an_unconditional_administrator_group_is_flagged(
	#[case] spoil: fn(&mut PolicyBundle),
) {
	let mut bundle = initial_policy("t", true).unwrap();
	spoil(&mut bundle);
	assert!(!has_administrator_group(&bundle));
}

/// The probe subject must not push a policy that is already at the subject
/// limit past it, or the warning would flag a working policy.
#[test]
fn a_policy_at_the_subject_limit_keeps_its_administrator_group() {
	let mut bundle = initial_policy("t", true).unwrap();
	let user = |delegated_by: Option<&str>| Subject {
		kind: SubjectKind::User,
		node: None,
		groups: [MEMBERS.to_owned()].into(),
		roles: BTreeSet::new(),
		attributes: json!({}),
		enabled: true,
		delegated_by: delegated_by.map(str::to_owned),
	};
	// The first subjects by name: a delegator, and one a policy selects alone.
	bundle.subjects.insert("aaa".into(), user(None));
	bundle.subjects.insert("aab".into(), user(Some("aaa")));
	bundle.policies.push(Policy {
		id: "aab-only".into(),
		effect: Effect::Allow,
		subjects: SubjectSelector {
			ids: ["aab".into()].into(),
			..Default::default()
		},
		actions: ["policy.read".to_owned()].into(),
		resources: ResourceSelector {
			kinds: ["*".into()].into(),
			ids: BTreeSet::new(),
		},
		condition: None,
	});
	let mut n = 0;
	while bundle.subjects.len() < 512 {
		bundle.subjects.insert(format!("user-{n}"), user(None));
		n += 1;
	}
	bundle.validate().unwrap();
	assert!(has_administrator_group(&bundle));
	bundle.policies.retain(|p| p.id != ADMINISTRATORS);
	assert!(!has_administrator_group(&bundle));
}

#[test]
fn an_administrator_subject_outside_every_group_does_not_count_as_a_group() {
	let mut bundle = without_administrators(false);
	administration::add_user_subject(&mut bundle, "root", &BTreeSet::new()).unwrap();
	bundle.policies.push(Policy {
		id: "root-administers".into(),
		effect: Effect::Allow,
		subjects: SubjectSelector {
			ids: ["root".into()].into(),
			..Default::default()
		},
		actions: ["*".to_owned()].into(),
		resources: ResourceSelector {
			kinds: ["*".into()].into(),
			ids: BTreeSet::new(),
		},
		condition: None,
	});
	assert!(has_unconditional_administrator(&bundle, ["root"]));
	assert!(!has_administrator_group(&bundle));
}

#[test]
fn bootstrap_leaves_a_working_policy_unchanged() {
	let mut bundle = initial_policy("t", true).unwrap();
	let before = bundle.clone();
	let chosen = BootstrapSubject::Existing(OWNER.to_owned());
	assert!(!make_bootstrap_administrator(&mut bundle, &chosen).unwrap());
	assert_eq!(
		serde_json::to_value(&bundle).unwrap(),
		serde_json::to_value(&before).unwrap()
	);
}

#[test]
fn bootstrap_restores_a_dropped_administrators_group() {
	let mut bundle = without_administrators(false);
	let chosen = bootstrap_subject(&bundle, None, &BTreeSet::new());
	assert_eq!(chosen, BootstrapSubject::New(OWNER.to_owned()));
	assert!(make_bootstrap_administrator(&mut bundle, &chosen).unwrap());
	assert!(bundle.groups[ADMINISTRATORS].assignable);
	assert!(bundle.policies.iter().any(|p| p.id == ADMINISTRATORS));
	assert!(has_unconditional_administrator(&bundle, [OWNER]));
	assert!(has_administrator_group(&bundle));
}

#[test]
fn bootstrap_does_not_restore_members() {
	let mut bundle = without_administrators(false);
	bundle.groups.remove(MEMBERS);
	bundle
		.policies
		.retain(|p| p.id != MEMBERS && p.id != MEMBER_TOOL_APPROVAL);
	bundle.validate().unwrap();
	let chosen = bootstrap_subject(&bundle, None, &BTreeSet::new());
	make_bootstrap_administrator(&mut bundle, &chosen).unwrap();
	assert!(!bundle.groups.contains_key(MEMBERS));
}

#[test]
fn bootstrap_allows_a_kept_group_under_the_next_free_policy_id() {
	let mut bundle = initial_policy("t", true).unwrap();
	// The group survived, but the policy named `administrators` now grants
	// something else.
	let allow = bundle
		.policies
		.iter_mut()
		.find(|p| p.id == ADMINISTRATORS)
		.unwrap();
	allow.actions = ["tenant.update".to_owned()].into();
	let chosen = BootstrapSubject::Existing(OWNER.to_owned());
	assert!(!has_unconditional_administrator(&bundle, [OWNER]));
	assert!(make_bootstrap_administrator(&mut bundle, &chosen).unwrap());
	assert!(bundle.policies.iter().any(|p| p.id == "administrators-2"));
	assert!(has_unconditional_administrator(&bundle, [OWNER]));
}

#[test]
fn bootstrap_never_removes_a_deny() {
	let mut bundle = initial_policy("t", true).unwrap();
	bundle.policies.push(deny_policy_update());
	let chosen = BootstrapSubject::Existing(OWNER.to_owned());
	let error = make_bootstrap_administrator(&mut bundle, &chosen).unwrap_err();
	assert!(matches!(error, Error::Conflict(reason) if reason.contains("denies")));
}
