//! Workload identities and the time bounds of their certificate chains.
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DatabaseAuthMode {
	#[default]
	WorkloadCertificate,
	CloudSqlIam,
	Local,
}

impl DatabaseAuthMode {
	pub fn parse(value: &str) -> crate::Result<Self> {
		match value.trim() {
			"workload_certificate" => Ok(Self::WorkloadCertificate),
			"cloud_sql_iam" => Ok(Self::CloudSqlIam),
			"local" => Ok(Self::Local),
			_ => Err(crate::Error::Invalid(
				"invalid database_auth_mode; expected workload_certificate, cloud_sql_iam, or local"
					.into(),
			)),
		}
	}

	pub const fn as_str(self) -> &'static str {
		match self {
			Self::WorkloadCertificate => "workload_certificate",
			Self::CloudSqlIam => "cloud_sql_iam",
			Self::Local => "local",
		}
	}
}

pub const KNOWN_DATABASE_ROLES: &[&str] = &[
	"aidash_owner",
	"aidash_server",
	"aidash_worker",
	"aidash_egress",
	"aidash_preview",
	"aidash_runner",
	"aidash_memory_recovery",
];

pub fn resolve_aidash_database_role(
	username: &str,
	configured_role: Option<&str>,
) -> crate::Result<String> {
	if let Some(role) = configured_role
		.map(str::trim)
		.filter(|role| !role.is_empty())
	{
		if KNOWN_DATABASE_ROLES.contains(&role) {
			return Ok(role.to_owned());
		}
		return Err(crate::Error::Invalid(format!(
			"unknown Aidash database role '{role}'"
		)));
	}
	if KNOWN_DATABASE_ROLES.contains(&username) {
		return Ok(username.to_owned());
	}
	let local_part = username.split('@').next().unwrap_or(username);
	for (prefix, role) in [
		("aidash-memory-recovery", "aidash_memory_recovery"),
		("aidash_memory_recovery", "aidash_memory_recovery"),
		("aidash-owner", "aidash_owner"),
		("aidash_owner", "aidash_owner"),
		("aidash-migration", "aidash_owner"),
		("aidash-server", "aidash_server"),
		("aidash_server", "aidash_server"),
		("aidash-worker", "aidash_worker"),
		("aidash_worker", "aidash_worker"),
		("aidash-egress", "aidash_egress"),
		("aidash_egress", "aidash_egress"),
		("aidash-preview", "aidash_preview"),
		("aidash_preview", "aidash_preview"),
		("aidash-runner", "aidash_runner"),
		("aidash_runner", "aidash_runner"),
	] {
		if local_part == prefix
			|| local_part
				.strip_prefix(prefix)
				.is_some_and(|rest| rest.starts_with('-') || rest.starts_with('_'))
		{
			return Ok(role.to_owned());
		}
	}
	Err(crate::Error::Invalid(
		"Cloud SQL IAM authentication requires workload.expected_database_role or a role-bound service account username".into(),
	))
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Workload {
	Server,
	Worker,
	Runner,
	Inspector,
	EgressGateway,
	PreviewGateway,
	Migration,
	MemoryRecovery,
	Activity,
	Postgres,
	Nats,
}

impl Workload {
	pub fn name(self) -> &'static str {
		match self {
			Self::Server => "server",
			Self::Worker => "worker",
			Self::Runner => "runner",
			Self::Inspector => "inspector",
			Self::EgressGateway => "egress-gateway",
			Self::PreviewGateway => "preview-gateway",
			Self::Migration => "migration",
			Self::MemoryRecovery => "memory-recovery",
			Self::Activity => "activity",
			Self::Postgres => "postgres",
			Self::Nats => "nats",
		}
	}

	pub fn may_call_runner(self) -> bool {
		matches!(self, Self::Server | Self::Worker)
	}

	pub fn may_connect_nats(self) -> bool {
		matches!(
			self,
			Self::Server | Self::Worker | Self::EgressGateway | Self::Migration
		)
	}

	pub fn may_use_root(self) -> bool {
		matches!(self, Self::Server | Self::Migration)
	}

	pub fn validity(self) -> CertificateValidity {
		match self {
			Self::Postgres | Self::Nats => CertificateValidity::CELL,
			_ => CertificateValidity {
				lifetime: TimeDelta::hours(1),
				renew_before: TimeDelta::minutes(20),
			},
		}
	}
}

/// Identity assigned by provisioning. Server and migration span the Deployment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Binding")]
pub struct WorkloadIdentity {
	workload: Workload,
	cell: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Binding {
	workload: Workload,
	cell: Option<String>,
}

impl TryFrom<Binding> for WorkloadIdentity {
	type Error = crate::Error;

	fn try_from(binding: Binding) -> crate::Result<Self> {
		Self::new(binding.workload, binding.cell)
	}
}

impl WorkloadIdentity {
	pub fn new(workload: Workload, cell: Option<String>) -> crate::Result<Self> {
		if workload.may_use_root() != cell.is_none() {
			return Err(crate::Error::Invalid(
				"Workload has the wrong Cell scope".into(),
			));
		}
		if let Some(name) = &cell
			&& (name.is_empty()
				|| name.len() > 63
				|| name.starts_with('-')
				|| name.ends_with('-')
				|| !name
					.bytes()
					.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'))
		{
			return Err(crate::Error::Invalid("invalid permanent Cell name".into()));
		}
		Ok(Self { workload, cell })
	}

	pub fn workload(&self) -> Workload {
		self.workload
	}
	pub fn cell(&self) -> Option<&str> {
		self.cell.as_deref()
	}

	pub fn dns_name(&self) -> String {
		let role = self.workload.name();
		match self.cell() {
			Some(cell) => format!("{role}.{cell}.workload.aidash.internal"),
			None => format!("{role}.workload.aidash.internal"),
		}
	}
}

#[derive(Clone, Copy, Debug)]
pub struct CertificateValidity {
	pub lifetime: TimeDelta,
	pub renew_before: TimeDelta,
}

impl CertificateValidity {
	pub const CELL: Self = Self {
		lifetime: TimeDelta::hours(24),
		renew_before: TimeDelta::hours(12),
	};

	pub fn chain(
		self,
		issued_at: DateTime<Utc>,
		issuer_expires_at: DateTime<Utc>,
	) -> crate::Result<CertificateSchedule> {
		let expires_at = (issued_at + self.lifetime).min(issuer_expires_at);
		let renew_at = expires_at - self.renew_before;
		if renew_at <= issued_at {
			return Err(crate::Error::Invalid(
				"renew the issuing certificate first".into(),
			));
		}
		Ok(CertificateSchedule {
			renew_at,
			expires_at,
		})
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CertificateSchedule {
	pub renew_at: DateTime<Utc>,
	pub expires_at: DateTime<Utc>,
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn infrastructure_renewal_accounts_for_the_issuer_expiry() {
		let now = DateTime::UNIX_EPOCH;
		let cell_end = now + TimeDelta::hours(13);
		let schedule = Workload::Nats.validity().chain(now, cell_end).unwrap();
		assert_eq!(schedule.renew_at, now + TimeDelta::hours(1));
		assert_eq!(schedule.expires_at, cell_end);
		assert!(
			Workload::Postgres
				.validity()
				.chain(schedule.renew_at, cell_end)
				.is_err()
		);

		let worker = Workload::Worker.validity().chain(now, cell_end).unwrap();
		assert_eq!(worker.renew_at, now + TimeDelta::minutes(40));
		assert_eq!(worker.expires_at, now + TimeDelta::hours(1));
	}

	#[test]
	fn database_auth_modes_and_iam_role_resolution_fail_closed() {
		assert_eq!(
			DatabaseAuthMode::default(),
			DatabaseAuthMode::WorkloadCertificate
		);
		for (text, mode) in [
			(
				"workload_certificate",
				DatabaseAuthMode::WorkloadCertificate,
			),
			("cloud_sql_iam", DatabaseAuthMode::CloudSqlIam),
			("local", DatabaseAuthMode::Local),
		] {
			assert_eq!(DatabaseAuthMode::parse(text).unwrap(), mode);
			assert_eq!(mode.as_str(), text);
		}
		assert!(DatabaseAuthMode::parse("password").is_err());
		assert_eq!(
			resolve_aidash_database_role("aidash-server@aidash-prod.iam", None).unwrap(),
			"aidash_server"
		);
		assert_eq!(
			resolve_aidash_database_role("aidash-worker-pr-42@aidash-nonprod.iam", None).unwrap(),
			"aidash_worker"
		);
		assert_eq!(
			resolve_aidash_database_role("custom-sa@project.iam", Some("aidash_runner")).unwrap(),
			"aidash_runner"
		);
		assert!(resolve_aidash_database_role("custom-sa@project.iam", None).is_err());
		assert!(resolve_aidash_database_role("aidash_server", Some("postgres")).is_err());
	}

	#[test]
	fn nats_access_matches_broker_enrolment_roles() {
		for allowed in [
			Workload::Server,
			Workload::Worker,
			Workload::EgressGateway,
			Workload::Migration,
		] {
			assert!(allowed.may_connect_nats(), "{allowed:?}");
		}
		for denied in [
			Workload::Runner,
			Workload::Inspector,
			Workload::PreviewGateway,
			Workload::MemoryRecovery,
			Workload::Activity,
			Workload::Postgres,
			Workload::Nats,
		] {
			assert!(!denied.may_connect_nats(), "{denied:?}");
		}
	}

	#[test]
	fn inspector_workload_is_cell_scoped_and_names_its_dns_identity() {
		let identity = WorkloadIdentity::new(Workload::Inspector, Some("cell-a".into())).unwrap();
		assert_eq!(
			identity.dns_name(),
			"inspector.cell-a.workload.aidash.internal"
		);
		assert!(!Workload::Inspector.may_call_runner());
		assert!(!Workload::Inspector.may_connect_nats());
		assert!(!Workload::Inspector.may_use_root());
		assert!(WorkloadIdentity::new(Workload::Inspector, None).is_err());
		assert_eq!(
			serde_json::to_value(Workload::Inspector).unwrap(),
			serde_json::json!("inspector")
		);
	}
}
