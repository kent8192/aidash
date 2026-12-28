use super::*;
use rstest::rstest;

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
