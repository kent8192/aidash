use super::*;
use std::collections::BTreeSet;

#[test]
fn shared_pod_selection_requires_qualified_isolation_and_excludes_docker() {
	let mut settings = ScratchSettings::default();
	let mut legacy = serde_json::to_value(&settings).unwrap();
	legacy.as_object_mut().unwrap().remove("shared_pod");
	assert!(
		!serde_json::from_value::<ScratchSettings>(legacy)
			.unwrap()
			.shared_pod
	);
	let mut ceilings = ScratchCeilings::default();
	assert!(settings.shared_pod_refusal(&ceilings).is_none());
	settings.shared_pod = true;
	for (operator, docker, expected) in [
		(
			SharedPodRefusal::DeploymentDisabled,
			false,
			SharedPodRefusal::DeploymentDisabled,
		),
		(
			SharedPodRefusal::IsolationUnverified,
			false,
			SharedPodRefusal::IsolationUnverified,
		),
		(
			SharedPodRefusal::IsolationUnverified,
			true,
			SharedPodRefusal::DockerMode,
		),
	] {
		ceilings.shared_pod_refusal = operator;
		ceilings.docker_allowed = true;
		settings.docker_enabled = docker;
		let Err(Error::ScratchSettings(refusal)) =
			settings.validate(&ceilings, &HostAllowlist::All)
		else {
			panic!("shared Task Pod selection must be refused");
		};
		assert_eq!(
			refusal.violations,
			vec![ScratchSettingsViolation::SharedPodUnavailable { reason: expected }]
		);
	}
}

#[test]
fn daily_budgets_have_bounded_positive_values() {
	let limits = ScratchCeilings::default();
	let hosts = HostAllowlist::All;
	let mut settings = ScratchSettings::default();
	assert_eq!(settings.daily_sent_bytes, None);
	assert_eq!(settings.daily_received_bytes, None);
	let json = serde_json::to_value(&settings).unwrap();
	assert!(json.get("daily_sent_bytes").is_none());
	assert!(json.get("daily_received_bytes").is_none());
	assert_eq!(
		serde_json::from_value::<ScratchSettings>(json).unwrap(),
		settings
	);
	assert!(settings.validate(&limits, &hosts).is_ok());
	settings.daily_sent_bytes = Some(0);
	assert!(settings.validate(&limits, &hosts).is_err());
	settings.daily_sent_bytes = Some(1024 * 1024 * 1024 * 1024 + 1);
	assert!(settings.validate(&limits, &hosts).is_err());
	settings.daily_sent_bytes = Some(1024 * 1024 * 1024 * 1024);
	settings.daily_received_bytes = Some(0);
	assert!(settings.validate(&limits, &hosts).is_err());
	settings.daily_received_bytes = Some(1024 * 1024 * 1024 * 1024 + 1);
	assert!(settings.validate(&limits, &hosts).is_err());
	let mut tighter = limits;
	tighter.daily_sent_bytes = 50 * 1024 * 1024 * 1024;
	settings.daily_received_bytes = Some(1);
	assert!(settings.validate(&tighter, &hosts).is_err());
}

#[test]
fn default_policy_starts_with_public_registries_and_allows_widening_hosts() {
	let ceilings = ScratchCeilings::default();
	let tenant = HostAllowlist::All;
	let mut settings = ScratchSettings::for_policy(&ceilings, &tenant);
	assert_eq!(
		settings.allowed_hosts,
		HostAllowlist::Hosts(default_public_hosts())
	);
	settings.allowed_hosts = HostAllowlist::Hosts(BTreeSet::from(["api.x.com".into()]));
	assert!(settings.validate(&ceilings, &tenant).is_ok());
	settings.allowed_hosts = HostAllowlist::All;
	assert!(settings.validate(&ceilings, &tenant).is_ok());
}

#[test]
fn settings_cannot_expand_tenant_hosts_or_enable_disallowed_docker() {
	let ceiling = ScratchCeilings::default();
	let tenant = HostAllowlist::Hosts(BTreeSet::from(["example.com".to_owned()]));
	let mut settings = ScratchSettings {
		allowed_hosts: HostAllowlist::Hosts(BTreeSet::from(["other.com".to_owned()])),
		..ScratchSettings::default()
	};
	assert!(settings.validate(&ceiling, &tenant).is_err());
	settings.allowed_hosts = tenant.clone();
	settings.docker_enabled = true;
	assert!(settings.validate(&ceiling, &tenant).is_err());
	settings.docker_enabled = false;
	assert!(settings.validate(&ceiling, &tenant).is_ok());
}

#[test]
fn named_space_membership_uses_the_conversation_starter() {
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
	assert!(space.agent_may_use("bob"));
	assert!(!space.agent_may_use("eve"));
	space.tombstone();
	assert_eq!(space.state, ScratchState::Deleted);
	assert!(!space.may_use("alice"));
}

#[test]
fn a_duty_refusal_names_the_space_and_why() {
	use chrono::{TimeZone, Utc};
	let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
	let mut space = ScratchSpace {
		is_default: false,
		id: uuid::Uuid::nil(),
		node: crate::nodes::NodeName::derived("scratch-test"),
		name: "Reports".into(),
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
	assert_eq!(space.duty_refusal("alice"), None);
	assert_eq!(space.duty_refusal("bob"), None);
	assert_eq!(
		space.duty_refusal("eve").as_deref(),
		Some("the Requester is no longer a member of the Duty's Scratch Space \"Reports\"")
	);
	space.state = ScratchState::Cleared;
	assert_eq!(
		space.duty_refusal("alice").as_deref(),
		Some("the Duty's Scratch Space \"Reports\" was cleared and can no longer be used")
	);
	space.tombstone();
	assert_eq!(
		space.duty_refusal("alice").as_deref(),
		Some("the Duty's Scratch Space \"Reports\" was deleted")
	);
}

#[test]
fn a_cleared_space_is_not_a_deleted_one() {
	// An automatic wipe leaves the space `cleared`; only `tombstone` marks a
	// deletion, so decision 6 refuses writing only after that (#724).
	assert_eq!(
		serde_json::to_value(ScratchState::Cleared).unwrap(),
		serde_json::json!("cleared")
	);
	assert_eq!(
		serde_json::to_value(ScratchState::Deleted).unwrap(),
		serde_json::json!("deleted")
	);
}

#[test]
fn external_service_registry_ids_round_trip_in_settings() {
	let mut settings = ScratchSettings::default();
	settings.external_services.insert("weather.forecast".into());
	let json = serde_json::to_string(&settings).unwrap();
	let decoded: ScratchSettings = serde_json::from_str(&json).unwrap();
	assert_eq!(
		decoded.external_services,
		BTreeSet::from(["weather.forecast".into()])
	);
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
fn a_lowered_ceiling_never_shrinks_an_existing_space() {
	let settings = ScratchSettings {
		capacity_bytes: 300 * GIB,
		..ScratchSettings::default()
	};
	let ceilings = ScratchCeilings {
		capacity_bytes: Some(100 * GIB),
		..ScratchCeilings::default()
	};
	let effective = settings.effective_for(&ceilings, &HostAllowlist::All);
	assert_eq!(effective.capacity_bytes, 300 * GIB);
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

#[test]
fn unset_daily_allowances_are_not_checked_against_the_ceilings() {
	let ceilings = ScratchCeilings {
		daily_sent_bytes: 300,
		daily_received_bytes: 400,
		all_hosts_allowed: true,
		..ScratchCeilings::default()
	};
	let settings = ScratchSettings {
		daily_sent_bytes: None,
		daily_received_bytes: None,
		..ScratchSettings::default()
	};
	assert!(settings.validate(&ceilings, &HostAllowlist::All).is_ok());
}

#[test]
fn wildcard_text_cannot_bypass_the_all_hosts_operator_gate() {
	let settings = ScratchSettings {
		allowed_hosts: HostAllowlist::Hosts(BTreeSet::from(["*".into()])),
		..ScratchSettings::default()
	};
	assert!(
		settings
			.validate(&ScratchCeilings::default(), &HostAllowlist::All)
			.is_err()
	);
}

#[test]
fn default_hosts_cover_major_package_and_container_registries() {
	let HostAllowlist::Hosts(hosts) = ScratchSettings::default().allowed_hosts else {
		panic!("defaults must be bounded")
	};
	for host in [
		"registry.npmjs.org",
		"registry.yarnpkg.com",
		"pypi.org",
		"releases.astral.sh",
		"crates.io",
		"static.rust-lang.org",
		"repo.maven.apache.org",
		"rubygems.org",
		"ports.ubuntu.com",
		"proxy.golang.org",
		"github.com",
		"deb.debian.org",
		"registry-1.docker.io",
		"ghcr.io",
		"quay.io",
	] {
		assert!(hosts.contains(host), "missing {host}");
	}
}

#[test]
fn execution_image_must_be_pinned_by_digest() {
	let mut settings = ScratchSettings::default();
	let ceilings = ScratchCeilings::default();
	settings.execution_image = Some("example/image:latest".into());
	assert!(settings.validate(&ceilings, &HostAllowlist::All).is_err());
	settings.execution_image = Some(format!("example/image@sha256:{}", "a".repeat(64)));
	assert!(settings.validate(&ceilings, &HostAllowlist::All).is_ok());
}

#[test]
fn tenant_defaults_never_expand_the_tenant_hosts() {
	let tenant = HostAllowlist::Hosts(BTreeSet::from([
		"pypi.org".to_owned(),
		"internal.example".to_owned(),
	]));
	let settings = ScratchSettings::for_tenant(&tenant);
	assert_eq!(
		settings.allowed_hosts,
		HostAllowlist::Hosts(BTreeSet::from(["pypi.org".to_owned()]))
	);
	settings
		.validate(&ScratchCeilings::default(), &tenant)
		.unwrap();
}

#[test]
fn a_new_space_starts_at_the_default_or_a_lower_ceiling() {
	let hosts = HostAllowlist::All;
	let open = ScratchCeilings::default();
	assert_eq!(
		ScratchSettings::for_policy(&open, &hosts).capacity_bytes,
		100 * GIB
	);
	let low = ScratchCeilings {
		capacity_bytes: Some(50 * GIB),
		..ScratchCeilings::default()
	};
	assert_eq!(
		ScratchSettings::for_policy(&low, &hosts).capacity_bytes,
		50 * GIB
	);
	// A space made before the ceiling was lowered stays usable as it is.
	let existing = ScratchSettings {
		capacity_bytes: 300 * GIB,
		..ScratchSettings::default()
	};
	assert!(existing.validate(&low, &hosts).is_err());
	assert!(existing.validate_existing(&low, &hosts).is_ok());
}

#[test]
fn fold_verification_requires_nonempty_policy_and_is_refused_on_default_space() {
	let ceilings = ScratchCeilings::default();
	let hosts = HostAllowlist::All;
	let empty = FoldVerificationPolicy {
		command: Some("   ".into()),
		integration_criteria: None,
	};
	assert!(!empty.is_valid());
	assert!(empty.normalized().is_none());

	let both_valid = FoldVerificationPolicy {
		command: Some("  cargo test  ".into()),
		integration_criteria: Some("  Keep terminology consistent.  ".into()),
	};
	assert!(both_valid.is_valid());
	assert_eq!(
		both_valid.normalized(),
		Some(FoldVerificationPolicy {
			command: Some("cargo test".into()),
			integration_criteria: Some("Keep terminology consistent.".into()),
		})
	);

	let settings = ScratchSettings {
		fold_verification: Some(both_valid),
		completion_review: true,
		..ScratchSettings::default()
	};
	assert!(
		settings
			.validate_for_space(false, &ceilings, &hosts)
			.is_ok()
	);

	let Err(Error::ScratchSettings(refusal)) = settings.validate_for_space(true, &ceilings, &hosts)
	else {
		panic!("Default Scratch Space must reject fold_verification");
	};
	assert_eq!(
		refusal.violations,
		vec![ScratchSettingsViolation::FoldVerificationOnDefaultSpace]
	);

	let invalid_settings = ScratchSettings {
		fold_verification: Some(empty),
		..ScratchSettings::default()
	};
	let Err(Error::ScratchSettings(refusal)) =
		invalid_settings.validate_for_space(false, &ceilings, &hosts)
	else {
		panic!("Empty fold_verification policy must be rejected");
	};
	assert_eq!(
		refusal.violations,
		vec![ScratchSettingsViolation::InvalidFoldVerification]
	);

	assert_eq!(ScratchSettings::for_node().fold_verification, None);
	assert!(!ScratchSettings::for_node().completion_review);
}
