use super::*;
use std::collections::BTreeSet;

#[test]
fn named_space_checks_membership_and_refuses_access_after_deletion() {
	use chrono::{TimeZone, Utc};
	let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
	let mut space = ScratchSpace {
		is_default: false,
		id: uuid::Uuid::nil(),
		node: crate::nodes::NodeName::derived("scratch-test"),
		name: "Example".into(),
		creator: "alice".into(),
		members: BTreeSet::from(["bob".into()]),
		state: ScratchState::Active,
		revision: 0,
		wipe_generation: 0,
		wipe_completed_generation: 0,
		settings: ScratchSettings::default(),
		created_at: now,
		last_used_at: now,
	};
	assert!(space.may_use("bob"));
	assert!(!space.may_use("eve"));
	space.tombstone();
	assert_eq!(space.state, ScratchState::Deleted);
	assert!(!space.may_use("alice"));
}

#[test]
fn ceilings_and_operator_control_bound_settings() {
	let mut settings = ScratchSettings::default();
	let mut ceilings = ScratchCeilings {
		all_hosts_allowed: false,
		..Default::default()
	};
	let hosts = HostAllowlist::All;
	settings.allowed_hosts = HostAllowlist::All;
	assert!(settings.validate(&ceilings, &hosts).is_err());
	ceilings.all_hosts_allowed = true;
	let restricted = HostAllowlist::Hosts(default_public_hosts());
	let Err(Error::ScratchSettings(refusal)) = settings.validate(&ceilings, &restricted) else {
		panic!("an all-hosts Deployment switch cannot override the Tenant's host list");
	};
	assert!(!refusal.all_hosts_allowed);
	assert_eq!(
		refusal.violations,
		vec![ScratchSettingsViolation::AllHostsNotAllowed {
			deployment_all_hosts_allowed: true,
			tenant_policy_allows_all_hosts: false,
		}]
	);
	assert!(settings.validate(&ceilings, &hosts).is_ok());
	// No ceiling: a space may take more than 1 TiB (#1168 decision 4).
	settings.capacity_bytes = 4 * 1024 * 1024 * 1024 * 1024;
	assert!(settings.validate(&ceilings, &hosts).is_ok());
	ceilings.capacity_bytes = Some(2 * 1024 * 1024 * 1024 * 1024);
	assert!(settings.validate(&ceilings, &hosts).is_err());
	settings.capacity_bytes = 2 * 1024 * 1024 * 1024 * 1024;
	assert!(settings.validate(&ceilings, &hosts).is_ok());
	settings.capacity_bytes = 0;
	assert!(settings.validate(&ceilings, &hosts).is_err());
}

#[test]
fn refusal_reports_every_numeric_violation_with_current_bounds() {
	let ceilings = ScratchCeilings {
		capacity_bytes: Some(100),
		cpu_millis: 1500,
		memory_bytes: 200,
		daily_sent_bytes: 300,
		daily_received_bytes: 400,
		all_hosts_allowed: true,
		..ScratchCeilings::default()
	};
	let settings = ScratchSettings {
		capacity_bytes: 101,
		cpu_millis: 2000,
		memory_bytes: 0,
		daily_sent_bytes: Some(301),
		daily_received_bytes: Some(401),
		..ScratchSettings::default()
	};
	let Err(Error::ScratchSettings(refusal)) = settings.validate(&ceilings, &HostAllowlist::All)
	else {
		panic!("expected a structured refusal for out-of-range settings");
	};
	assert!(refusal.all_hosts_allowed);
	for (field, value, max, deployment_admin_can_raise) in [
		("capacity_bytes", 101, 100, true),
		("cpu_millis", 2000, 1500, true),
		("memory_bytes", 0, 200, false),
		("daily_sent_bytes", 301, 300, true),
		("daily_received_bytes", 401, 400, true),
	] {
		assert!(
			refusal
				.violations
				.contains(&ScratchSettingsViolation::NumericLimit {
					field,
					value,
					min: 1,
					max,
					deployment_admin_can_raise,
				})
		);
	}
	assert_eq!(refusal.violations.len(), 5);
}
