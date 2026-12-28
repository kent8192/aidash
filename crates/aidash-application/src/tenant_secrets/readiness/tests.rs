//! Readiness classification: every status and repair, and the matching rules.
use super::{Availability, Fact, Kind, Repair, Status, Target, facts};
use crate::tenant_secrets::Metadata;
use chrono::Utc;
use uuid::Uuid;

fn secret(name: &str, hosts: &[&str]) -> Metadata {
	Metadata {
		owner: crate::tenant_secrets::Ownership::Tenant,
		id: Uuid::now_v7(),
		tenant: "acme".into(),
		name: name.into(),
		hosts: hosts.iter().map(|host| host.to_string()).collect(),
		fingerprint: "f".repeat(16),
		last4: "1234".into(),
		created_at: Utc::now(),
		updated_at: Utc::now(),
		revision: 2,
	}
}

fn target(name: Option<&str>, endpoint: Option<&str>) -> Target {
	Target {
		item: "crm@1.0.0".into(),
		kind: Kind::Tool,
		tenant_secret_name: name.map(str::to_owned),
		endpoint: endpoint.map(str::to_owned),
	}
}

fn one(availability: Availability, can_manage: bool, target: Target, secrets: &[Metadata]) -> Fact {
	facts(availability, can_manage, [target], secrets)
		.pop()
		.unwrap()
}

#[test]
fn deployment_wide_problems_are_deployment_administrator_repairs() {
	let secrets = [secret("crm-key", &["api.example.test"])];
	for (availability, status) in [
		(
			Availability::Unavailable,
			Status::SecretsUnavailableOnDeployment,
		),
		(
			Availability::BrokerNotConfigured,
			Status::BrokerNotConfigured,
		),
	] {
		for can_manage in [true, false] {
			let fact = one(
				availability,
				can_manage,
				target(Some("crm-key"), Some("https://api.example.test/")),
				&secrets,
			);
			assert_eq!(fact.status, status);
			assert_eq!(fact.repair, Repair::DeploymentAdministrator);
		}
	}
}

#[test]
fn a_slot_is_ready_when_any_active_secret_records_the_package_host() {
	let slot = Target {
		item: "search-key".into(),
		kind: Kind::Slot,
		tenant_secret_name: None,
		endpoint: Some("https://api.example.test/v1/".into()),
	};
	for can_manage in [true, false] {
		let missing = one(Availability::Available, can_manage, slot.clone(), &[]);
		assert_eq!(missing.status, Status::SecretMissing);
		assert_eq!(
			missing.repair,
			if can_manage {
				Repair::ManageSecret
			} else {
				Repair::AskAdministrator
			}
		);
		let mismatch = one(
			Availability::Available,
			can_manage,
			slot.clone(),
			&[secret("other-key", &["elsewhere.example.test"])],
		);
		assert_eq!(mismatch.status, Status::SecretHostsMismatch);
		let ready = one(
			Availability::Available,
			can_manage,
			slot.clone(),
			&[secret("crm-key", &["api.example.test"])],
		);
		assert_eq!(ready.status, Status::Ready);
		assert_eq!(ready.repair, Repair::None);
		assert_eq!(ready.tenant_secret_name, None);
	}
}
