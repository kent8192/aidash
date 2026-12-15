use super::*;
use rstest::rstest;

#[rstest]
#[case::plain("aidash://brave-otter")]
#[case::one_char("aidash://a")]
#[case::hundred(&format!("aidash://{}", "x".repeat(100)))]
fn deployment_ids_keep_the_settings_grammar(#[case] value: &str) {
	let id = DeploymentId::parse(value).unwrap();
	assert_eq!(id.to_string(), value);
	assert_eq!(id.name(), &value[9..]);
	assert!(value.len() <= DeploymentId::MAX_LEN);
}

#[rstest]
#[case::no_scheme("brave-otter")]
#[case::empty("aidash://")]
#[case::too_long(&format!("aidash://{}", "x".repeat(101)))]
#[case::slash("aidash://brave-otter/")]
#[case::node("aidash://brave-otter/able-oak-abcd1234")]
#[case::space("aidash://brave otter")]
fn deployment_ids_refuse_other_forms(#[case] value: &str) {
	assert!(DeploymentId::parse(value).is_err(), "{value}");
}

#[test]
fn node_names_are_drawn_like_tenant_names_and_parse_back() {
	let name = NodeName::from_entropy(*uuid::Uuid::new_v4().as_bytes());
	assert_eq!(NodeName::parse(name.as_str()).unwrap(), name);
	assert!(name.as_str().len() <= NodeName::MAX_LEN);
	let tenant = crate::identity::tenancy::TenantName::from_entropy([7; 16]);
	assert_eq!(NodeName::from_entropy([7; 16]).as_str(), tenant.as_str());
}

#[rstest]
#[case::upper("Able-oak-abcd1234")]
#[case::short_suffix("able-oak-abcd123")]
#[case::two_parts("able-abcd1234")]
#[case::four_parts("able-oak-tree-abcd1234")]
#[case::empty("")]
#[case::address("aidash://brave-otter/able-oak-abcd1234")]
fn node_names_refuse_other_forms(#[case] value: &str) {
	assert!(NodeName::parse(value).is_err(), "{value}");
}

#[rstest]
#[case::name("silent-owl-0civ1vjb")]
#[case::local_address("aidash://books/silent-owl-0civ1vjb")]
fn tool_nodes_accept_both_local_forms(#[case] value: &str) {
	let deployment = DeploymentId::parse("aidash://books").unwrap();
	assert_eq!(
		deployment.parse_tool_node(value).unwrap(),
		"silent-owl-0civ1vjb"
	);
}

#[rstest]
#[case::foreign(
	"aidash://other/silent-owl-0civ1vjb",
	"This tool can only use Nodes of this Deployment. Use another way to reach a Node of another Deployment."
)]
#[case::wrong_scheme(
	"https://books/silent-owl-0civ1vjb",
	r#"pass the Node name "silent-owl-0civ1vjb", not its address"#
)]
#[case::extra_segment(
	"aidash://books/extra/silent-owl-0civ1vjb",
	r#"pass the Node name "silent-owl-0civ1vjb", not its address"#
)]
#[case::missing_name("aidash://books/",
	r#"a Node name is <adjective>-<noun>-<8 characters>. Pass the Node name, for example "able-oak-abcd1234"."#)]
fn invalid_tool_nodes_explain_the_next_step(#[case] value: &str, #[case] message: &str) {
	let deployment = DeploymentId::parse("aidash://books").unwrap();
	assert_eq!(
		deployment.parse_tool_node(value),
		Err(Error::Invalid(message.into()))
	);
}

#[test]
fn node_addresses_round_trip() {
	let address = NodeAddress::parse("aidash://brave-otter/able-oak-abcd1234").unwrap();
	assert_eq!(address.deployment, "aidash://brave-otter");
	assert_eq!(address.node, "able-oak-abcd1234");
	assert_eq!(
		address.to_string(),
		"aidash://brave-otter/able-oak-abcd1234"
	);
	assert_eq!(
		address.deployment.node(address.node.clone()).to_string(),
		address.to_string()
	);
	let json = serde_json::to_string(&address).unwrap();
	assert_eq!(json, "\"aidash://brave-otter/able-oak-abcd1234\"");
	assert_eq!(serde_json::from_str::<NodeAddress>(&json).unwrap(), address);
	assert_eq!(
		NodeAddress::MAX_LEN,
		DeploymentId::MAX_LEN + 1 + NodeName::MAX_LEN
	);
}

#[rstest]
#[case::deployment_only("aidash://brave-otter")]
#[case::trailing_slash("aidash://brave-otter/able-oak-abcd1234/")]
#[case::trailing_path("aidash://brave-otter/able-oak-abcd1234/agents")]
#[case::tenant_segment("aidash://brave-otter/acme/able-oak-abcd1234")]
#[case::bad_node("aidash://brave-otter/node")]
#[case::bad_deployment("aidash://brave otter/able-oak-abcd1234")]
fn node_addresses_refuse_other_forms(#[case] value: &str) {
	assert!(NodeAddress::parse(value).is_err(), "{value}");
}

#[test]
fn key_ids_digest_the_raw_public_key() {
	let id = DeploymentKeyId::of_public_key(&[0; 32]);
	assert_eq!(id.as_str().len(), DeploymentKeyId::LEN);
	assert_eq!(DeploymentKeyId::parse(id.as_str()).unwrap(), id);
	assert_ne!(id, DeploymentKeyId::of_public_key(&[1; 32]));
	assert!(DeploymentKeyId::parse("short").is_err());
	assert!(DeploymentKeyId::parse(&format!("{}=", &id.as_str()[..42])).is_err());
}

#[rstest]
#[case::address("aidash://brave-otter/able-oak-abcd1234", "aidash://brave-otter")]
#[case::bare("aidash://brave-otter", "aidash://brave-otter")]
fn the_deployment_part_of_a_node_reference(#[case] value: &str, #[case] expected: &str) {
	assert_eq!(deployment_of(value), expected);
}

#[rstest]
#[case::address("aidash://brave-otter/able-oak-abcd1234", true)]
#[case::bare("aidash://brave-otter", true)]
#[case::no_scheme("brave-otter", false)]
#[case::bad_node("aidash://brave-otter/node", false)]
#[case::deeper("aidash://brave-otter/able-oak-abcd1234/x", false)]
fn a_peer_may_name_a_node_by_address_or_deployment(#[case] value: &str, #[case] valid: bool) {
	assert_eq!(validate_node_ref(value).is_ok(), valid, "{value}");
}

#[test]
fn a_home_is_local_only_for_its_own_node_in_its_own_deployment() {
	let node = NodeName::parse("able-oak-abcd1234").unwrap();
	let home = "aidash://brave-otter/able-oak-abcd1234";
	assert!(is_home(home, "aidash://brave-otter", node.as_str()));
	assert!(!is_home(home, "aidash://other", node.as_str()));
	assert!(!is_home(home, "aidash://brave-otter", "calm-elk-abcd1234"));
	assert!(!is_home(
		"aidash://brave-otter",
		"aidash://brave-otter",
		node.as_str()
	));
}

// Policy validation owns the subject-to-Node contract; transport fixtures do not.
#[rstest]
#[case::user("user", None, true)]
#[case::user_with_node("user", Some("able-oak-abcd1234"), false)]
#[case::agent("agent", Some("able-oak-abcd1234"), true)]
#[case::agent_without_node("agent", None, false)]
#[case::service("service", Some("able-oak-abcd1234"), true)]
#[case::service_without_node("service", None, false)]
#[case::node("node", Some("able-oak-abcd1234"), false)]
#[case::node_without_owner("node", None, false)]
fn policy_requires_explicit_node_ownership(
	#[case] kind: &str,
	#[case] node: Option<&str>,
	#[case] valid: bool,
) {
	let mut subject = serde_json::json!({"kind": kind});
	if let Some(node) = node {
		subject["node"] = node.into();
	}
	let bundle = serde_json::from_value::<crate::policy::PolicyBundle>(
		serde_json::json!({"tenant":"acme", "subjects":{"actor":subject}}),
	);
	assert_eq!(
		bundle
			.and_then(|bundle| bundle.validate().map_err(serde::de::Error::custom))
			.is_ok(),
		valid
	);
}

#[rstest]
#[case(1, true)]
#[case(30, true)]
#[case(90, true)]
#[case(0, false)]
#[case(91, false)]
fn node_grace_is_finite_and_bounded(#[case] days: u32, #[case] valid: bool) {
	assert_eq!(super::deletion::grace_days(days).is_ok(), valid);
}

#[test]
fn node_restore_ends_at_the_recorded_deadline() {
	use super::deletion::{self, Actor, Deletion};
	use chrono::{Duration, TimeZone, Utc};
	let now = Utc.with_ymd_and_hms(2026, 10, 23, 0, 0, 0).unwrap();
	let deadline = deletion::purge_after(now, 30).unwrap();
	assert_eq!(deadline, now + Duration::days(30));
	let deletion = Deletion {
		deleted_by: Actor::TenantAdministrator,
		purge_after: deadline,
		restored: false,
		purged: false,
	};
	assert!(
		deletion::check_restore(
			&deletion,
			Actor::TenantAdministrator,
			deadline - Duration::nanoseconds(1)
		)
		.is_ok()
	);
	assert!(deletion::check_restore(&deletion, Actor::TenantAdministrator, deadline).is_err());
	assert!(
		deletion::check_restore(
			&deletion,
			Actor::DeploymentAdministrator,
			deadline + Duration::nanoseconds(1)
		)
		.is_err()
	);
}

#[rstest]
#[case(false, 1, false)]
#[case(true, 2, false)]
#[case(false, 2, true)]
fn node_deletion_preserves_the_default_and_last_live_node(
	#[case] default: bool,
	#[case] live_count: u32,
	#[case] allowed: bool,
) {
	assert_eq!(
		super::deletion::check_delete(default, live_count).is_ok(),
		allowed
	);
}

#[test]
fn a_tenant_administrator_restores_a_node_an_agent_deleted() {
	use super::deletion::{self, Actor, Deletion};
	use chrono::{Duration, TimeZone, Utc};
	// Arrange
	let now = Utc.with_ymd_and_hms(2026, 11, 19, 0, 0, 0).unwrap();
	let deletion = Deletion {
		deleted_by: Actor::Agent,
		purge_after: deletion::purge_after(now, 30).unwrap(),
		restored: false,
		purged: false,
	};
	// Act
	let restored = deletion::check_restore(
		&deletion,
		Actor::TenantAdministrator,
		now + Duration::days(1),
	);
	// Assert
	assert!(restored.is_ok());
	assert_eq!(Actor::parse("agent").unwrap(), Actor::Agent);
	assert_eq!(Actor::Agent.as_str(), "agent");
}
