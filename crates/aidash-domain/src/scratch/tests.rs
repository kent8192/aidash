use super::*;
use std::collections::BTreeSet;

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
	let workspace = HostAllowlist::All;
	let mut settings = ScratchSettings::for_policy(&ceilings, &workspace);
	assert_eq!(
		settings.allowed_hosts,
		HostAllowlist::Hosts(default_public_hosts())
	);
	settings.allowed_hosts = HostAllowlist::Hosts(BTreeSet::from(["api.x.com".into()]));
	assert!(settings.validate(&ceilings, &workspace).is_ok());
	settings.allowed_hosts = HostAllowlist::All;
	assert!(settings.validate(&ceilings, &workspace).is_ok());
}

#[test]
fn settings_cannot_expand_workspace_hosts_or_enable_disallowed_docker() {
	let ceiling = ScratchCeilings::default();
	let workspace = HostAllowlist::Hosts(BTreeSet::from(["example.com".to_owned()]));
	let mut settings = ScratchSettings {
		allowed_hosts: HostAllowlist::Hosts(BTreeSet::from(["other.com".to_owned()])),
		..ScratchSettings::default()
	};
	assert!(settings.validate(&ceiling, &workspace).is_err());
	settings.allowed_hosts = workspace.clone();
	settings.docker_enabled = true;
	assert!(settings.validate(&ceiling, &workspace).is_err());
	settings.docker_enabled = false;
	assert!(settings.validate(&ceiling, &workspace).is_ok());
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
		panic!("an all-hosts Deployment switch cannot override the Workspace's host list");
	};
	assert!(!refusal.all_hosts_allowed);
	assert_eq!(
		refusal.violations,
		vec![ScratchSettingsViolation::AllHostsNotAllowed {
			deployment_all_hosts_allowed: true,
			workspace_policy_allows_all_hosts: false,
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
fn workspace_defaults_never_expand_the_workspace_hosts() {
	let workspace = HostAllowlist::Hosts(BTreeSet::from([
		"pypi.org".to_owned(),
		"internal.example".to_owned(),
	]));
	let settings = ScratchSettings::for_workspace(&workspace);
	assert_eq!(
		settings.allowed_hosts,
		HostAllowlist::Hosts(BTreeSet::from(["pypi.org".to_owned()]))
	);
	settings
		.validate(&ScratchCeilings::default(), &workspace)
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
fn both_host_policies_must_permit_a_destination() {
	let hosts = |names: &[&str]| {
		HostAllowlist::Hosts(names.iter().map(|name| (*name).to_owned()).collect())
	};
	let some = hosts(&["a.example", "b.example"]);
	assert_eq!(HostAllowlist::All.intersection(&some), some);
	assert_eq!(some.intersection(&HostAllowlist::All), some);
	assert_eq!(
		some.intersection(&hosts(&["b.example", "c.example"])),
		hosts(&["b.example"])
	);
}

#[test]
fn an_address_is_accepted_only_in_its_canonical_form() {
	for host in ["pypi.org", "10.0.0.1", "[::1]"] {
		assert!(valid_host(host), "{host}");
	}
	for host in [
		"PyPI.org",
		"010.0.0.1",
		"[0:0::1]",
		"::1",
		"a..b",
		"-a.example",
		"a_b.example",
	] {
		assert!(!valid_host(host), "{host}");
	}
}

#[test]
fn a_refusal_tells_what_to_change_for_every_violation() {
	use ScratchSettingsViolation as V;
	let hosts: BTreeSet<String> = ["a.example".to_owned(), "b.example".to_owned()].into();
	let limit = |deployment_admin_can_raise| V::NumericLimit {
		field: "cpu_millis",
		value: 9,
		min: 100,
		max: 8000,
		deployment_admin_can_raise,
	};
	let say = |all_hosts_allowed, violation| {
		ScratchSettingsRefusal {
			all_hosts_allowed,
			violations: vec![violation],
		}
		.to_string()
	};
	for (violation, words) in [
		(
			V::OutsideWorkspaceHosts {
				hosts: hosts.clone(),
			},
			"host policy excludes a.example, b.example.",
		),
		(V::InvalidHosts { hosts }, "invalid host entries"),
		(
			V::AllHostsNotAllowed {
				deployment_all_hosts_allowed: true,
				workspace_policy_allows_all_hosts: false,
			},
			"switch is true. The Workspace policy's all-hosts permission is false.",
		),
		(
			limit(false),
			"cpu_millis is 9. Choose a value from 100 to 8000.",
		),
		(limit(true), "requires a Deployment Administrator"),
		(V::DockerNotAllowed, "Docker is disabled"),
		(V::InvalidExecutionImage, "pinned by its SHA-256 digest"),
	] {
		let said = say(false, violation);
		assert!(
			said.contains("This Workspace may not choose all hosts."),
			"{said}"
		);
		assert!(said.contains(words), "{said}");
	}
	let said = say(true, limit(false));
	assert!(
		said.contains("This Workspace may choose all hosts."),
		"{said}"
	);
	assert!(!said.contains("Deployment Administrator"), "{said}");
}
