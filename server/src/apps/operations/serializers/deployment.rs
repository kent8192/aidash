//! `[deployment]`: the identity and runtime settings of the whole Deployment.
use crate::config::validate_endpoint;
use aidash_domain::nodes::DeploymentId;
use aidash_domain::offering::Offering;
use reinhardt::conf::settings::fragment::SettingsValidation;
use reinhardt::conf::settings::profile::Profile;
use reinhardt::conf::settings::validation::{ValidationError, ValidationResult};
use reinhardt::core::validators::Validate as ValidateRules;
use reinhardt::{Validate, settings};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::net::SocketAddr;

#[settings(fragment = true, section = "deployment", validate = false)]
#[derive(Clone, Serialize, Deserialize, Validate)]
pub struct DeploymentSettings {
	/// Minimum Data Protection Level for every Tenant on this Deployment.
	#[setting(default = "aidash_domain::data_protection::Level::LOWEST", leaf)]
	pub data_protection_floor: aidash_domain::data_protection::Level,
	/// Forbid Plan Connections for all Tenants on Self-hosted.
	#[setting(default = "false")]
	pub forbid_plan_connections: bool,
	/// Origins of models hosted by this Deployment, not merely network-permitted.
	#[setting(default = "Vec::new()", leaf)]
	pub hosted_model_origins: Vec<String>,
	/// The Offering this Deployment runs. Each build accepts only its own
	/// Offerings, so Cloud and Dedicated must state theirs.
	#[setting(default = "Offering::SelfHosted", leaf)]
	pub offering: Offering,
	/// The Deployment id, `aidash://<name>`.
	#[setting(required)]
	pub id: String,
	#[setting(required)]
	pub endpoint: String,
	#[setting(default = "String::from(\"tls://127.0.0.1:4222\")")]
	pub nats_url: String,
	#[setting(default = "String::from(\"../web/dist\")")]
	pub web_dir: String,
	#[setting(default = "30")]
	#[validate(range(min = 3, max = 3600))]
	pub lease_seconds: i32,
	/// Worker slots: an upper bound. How many steps run at once is decided by
	/// Step Admission against the Work pool (ADR 0153), and startup logs it.
	#[setting(default = "64")]
	#[validate(range(min = 0, max = 64))]
	pub worker_count: usize,
	#[setting(default = "true")]
	pub background_enabled: bool,
	#[setting(default = "None", leaf)]
	pub probe_listen: Option<SocketAddr>,
	/// Whether this Deployment federates with other Deployments. Off, it
	/// refuses every token-bearing request and sends none, and still publishes
	/// its key. Exchange between Nodes of this Deployment never depends on it.
	#[setting(default = "true")]
	pub federation: bool,
	/// How long an unfinished upload is kept after its last part, in seconds
	/// (ADR 0168). Until it is removed it counts against Tenant storage, so a
	/// shorter time frees an abandoned upload's bytes sooner.
	#[setting(default = "86400")]
	#[validate(range(min = 60))]
	pub upload_expiry_seconds: u64,
	/// The Deployment's Scratch Space capacity ceiling, in bytes. Unset is no
	/// ceiling; a Deployment Administrator may set one for the Deployment or a
	/// Tenant through the API, which comes first (#1168 decision 4).
	#[setting(default = "None", leaf)]
	pub scratch_capacity_bytes: Option<u64>,
	/// Maximum file count of one Completion Message, before tenant overrides.
	#[serde(default = "default_completion_attachment_files")]
	pub completion_attachment_files: u64,
	/// Maximum total bytes of one Completion Message, before tenant overrides.
	#[serde(default = "default_completion_attachment_bytes")]
	pub completion_attachment_bytes: u64,
	/// How long one file search slice runs before it returns what it found so
	/// far with a cursor (#1168 decision 10).
	#[setting(default = "5")]
	pub file_search_seconds: u64,
	/// How full the volume of Local object storage may become before a write
	/// is refused with `object_storage_full` (#1168 decision 3).
	#[setting(default = "90")]
	pub object_storage_full_percent: u8,
	#[setting(default = "8000")]
	pub scratch_cpu_millis: u32,
	#[setting(default = "34359738368")]
	pub scratch_memory_bytes: u64,
	#[setting(default = "1099511627776")]
	pub scratch_daily_sent_bytes: u64,
	#[setting(default = "1099511627776")]
	pub scratch_daily_received_bytes: u64,
	/// USD nanocredits per GiB sent through the Egress gateway.
	#[setting(default = "200000000")]
	pub egress_sent_nanocredits_per_gib: u32,
	/// USD nanocredits per GiB received through the Egress gateway.
	#[setting(default = "60000000")]
	pub egress_received_nanocredits_per_gib: u32,
	/// Permit shared Task Pods once their isolation has been qualified.
	#[setting(default = "false")]
	pub scratch_shared_pods_allowed: bool,
	/// Enable phase-2 Conductor Request admissions (ADR 0240 §8). Keep `false`
	/// during the phase-1 reader-first rollout until every API, Worker and
	/// recovery process reads Conductor Request Journal and ledger shapes.
	#[setting(default = "false")]
	pub conductor_requests_enabled: bool,
	/// Enable phase-2 image-hold recovery migrations (ADR 0238 §6). Keep `false`
	/// during the phase-1 reader-first rollout until every API, Worker and
	/// recovery process replays held-item `ItemMigrated` Journal transitions.
	#[setting(default = "false")]
	pub image_hold_recovery_enabled: bool,
	/// Enable phase-2 Journal outer-edge transitions (ADR 0227 §6). Keep `false`
	/// during the phase-1 reader-first rollout until every API, Worker and
	/// recovery process replays `InterventionParked`,
	/// `InterventionResumeAuthorized`, `InterventionHoldCleared`, and scoped
	/// `HoldReleased` shapes.
	#[setting(default = "false")]
	pub journal_outer_edges_enabled: bool,
	/// Whether every Tenant on this Offering may enable Docker.
	#[setting(default = "false")]
	pub scratch_docker_allowed: bool,
	/// Operator-approved Tenants that may enable Docker.
	#[setting(default = "Vec::new()", leaf)]
	pub scratch_docker_tenants: Vec<String>,
	/// Whether this Deployment permits selecting all hosts.
	#[setting(default = "true")]
	pub scratch_all_hosts_allowed: bool,
	/// Per-Tenant allowed hosts. An absent entry or a single `*` permits all hosts.
	#[setting(default = "BTreeMap::new()", leaf)]
	pub scratch_tenant_hosts: BTreeMap<String, Vec<String>>,
	/// Execution image references approved for each Tenant.
	#[setting(default = "BTreeMap::new()", leaf)]
	pub scratch_tenant_images: BTreeMap<String, Vec<String>>,
	/// Task Pod capacity policy, independent of the Scratch Space ceilings.
	#[setting(default = "Default::default()", leaf)]
	pub task_pods: aidash_domain::scratch::execution_pod::PodCapacityPolicy,
	/// Optional outgoing mail for Catalog Approval Requests.
	#[setting(optional, node)]
	pub smtp: Option<SmtpSettings>,
	/// `[deployment.key]`: where the Deployment Key lives. Without it this
	/// Deployment cannot federate with other Deployments.
	#[setting(optional, node)]
	pub key: Option<DeploymentKeySettings>,
}

/// `[deployment.smtp]`: an optional outgoing mail server. Invalid or missing
/// connection details are reported on delivery, never during startup.
#[settings(fragment = true)]
#[derive(Clone, Serialize, Deserialize)]
pub struct SmtpSettings {
	#[setting(default = "String::new()")]
	pub host: String,
	#[setting(default = "587")]
	pub port: u16,
	#[setting(default = "String::new()")]
	pub from: String,
	#[setting(default = "None")]
	pub username: Option<String>,
	#[setting(default = "None", secret)]
	pub password: Option<String>,
	#[setting(default = "true")]
	pub starttls: bool,
}

impl fmt::Debug for SmtpSettings {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("SmtpSettings")
			.field("host", &self.host)
			.field("port", &self.port)
			.field("from", &self.from)
			.field("username", &self.username)
			.field("password", &self.password.as_ref().map(|_| "[redacted]"))
			.field("starttls", &self.starttls)
			.finish()
	}
}

/// `[deployment.key]`. Name exactly one of `file` and `kms`.
#[settings(fragment = true)]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeploymentKeySettings {
	/// An Ed25519 private key in a PKCS#8 PEM file that only the server's user
	/// can read. A relative path starts at `core.base_dir`.
	#[setting(default = "None")]
	pub file: Option<String>,
	/// A Cloud KMS CryptoKeyVersion, `projects/.../cryptoKeyVersions/<n>`. Only
	/// the Enterprise build holds keys there.
	#[setting(default = "None")]
	pub kms: Option<String>,
}

/// Where the Deployment Key is read from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeploymentKeySource<'a> {
	File(&'a str),
	Kms(&'a str),
}

impl DeploymentKeySettings {
	pub fn source(&self) -> Result<DeploymentKeySource<'_>, String> {
		match (
			self.file.as_deref().map(str::trim),
			self.kms.as_deref().map(str::trim),
		) {
			(Some(_), Some(_)) => Err("deployment.key names both file and kms; name one".into()),
			(Some(""), None) | (None, Some("")) => {
				Err("deployment.key.file and deployment.key.kms must not be blank".into())
			}
			(Some(file), None) => Ok(DeploymentKeySource::File(file)),
			(None, Some(kms)) => Ok(DeploymentKeySource::Kms(kms)),
			(None, None) => Err("deployment.key must name a file or a kms key version".into()),
		}
	}
}

impl fmt::Debug for DeploymentSettings {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("DeploymentSettings")
			.field("offering", &self.offering)
			.field("id", &self.id)
			.field("endpoint", &self.endpoint)
			.field("worker_count", &self.worker_count)
			.field("background_enabled", &self.background_enabled)
			.field("federation", &self.federation)
			.field("key", &self.key)
			.finish_non_exhaustive()
	}
}

impl DeploymentSettings {
	pub fn floor(&self) -> aidash_domain::data_protection::Floor {
		aidash_domain::data_protection::Floor {
			level: self.data_protection_floor,
			forbid_plan_connections: self.offering == Offering::SelfHosted
				&& self.forbid_plan_connections,
		}
	}

	/// The Deployment-wide capacity values (#1168).
	pub fn capacity(&self) -> crate::Result<aidash_domain::capacity::DeploymentCapacity> {
		let capacity = aidash_domain::capacity::DeploymentCapacity {
			search_seconds: self.file_search_seconds,
			object_storage_full_percent: self.object_storage_full_percent,
			scratch_capacity_bytes: self.scratch_capacity_bytes,
			completion_attachment_files: self.completion_attachment_files,
			completion_attachment_bytes: self.completion_attachment_bytes,
		};
		capacity
			.validate()
			.map_err(aidash_application::Error::from)?;
		Ok(capacity)
	}
}

impl SettingsValidation for DeploymentSettings {
	fn validate(&self, _profile: &Profile) -> ValidationResult {
		ValidateRules::validate(self)
			.map_err(|error| ValidationError::Constraint(error.to_string()))?;
		self.capacity()
			.map_err(|error| ValidationError::Constraint(error.to_string()))?;
		self.task_pods
			.validate()
			.map_err(|error| ValidationError::Constraint(error.to_string()))?;
		if self.scratch_cpu_millis < 8000
			|| self.scratch_memory_bytes < 34359738368
			|| self.scratch_daily_sent_bytes == 0
			|| self.scratch_daily_received_bytes == 0
		{
			return Err(ValidationError::Constraint(
				"scratch ceilings must accommodate resource defaults and daily ceilings must be positive"
					.into(),
			));
		}
		for hosts in self.scratch_tenant_hosts.values() {
			if hosts.iter().any(|host| host == "*") {
				if hosts.len() != 1 {
					return Err(ValidationError::Constraint(
						"scratch all-hosts Tenant policy must contain only *".into(),
					));
				}
				continue;
			}
			let settings = aidash_domain::scratch::ScratchSettings {
				allowed_hosts: aidash_domain::scratch::HostAllowlist::Hosts(
					hosts.iter().cloned().collect(),
				),
				..Default::default()
			};
			settings
				.validate(
					&Default::default(),
					&aidash_domain::scratch::HostAllowlist::All,
				)
				.map_err(|error| ValidationError::Constraint(error.to_string()))?;
		}
		self.hosted_origins()
			.map_err(|error| ValidationError::Constraint(error.to_string()))?;
		DeploymentId::parse(&self.id)
			.map_err(|error| ValidationError::Constraint(error.to_string()))?;
		validate_endpoint(&self.endpoint)
			.map_err(|error| ValidationError::Constraint(error.to_string()))?;
		if let Some(key) = &self.key {
			key.source().map_err(ValidationError::Constraint)?;
		}
		aidash_integrations::nats::connection::validate_address(&self.nats_url).map_err(
			|error| ValidationError::Constraint(format!("deployment.nats_url: {error}")),
		)?;
		if let Some(value) = std::env::var_os("AIDASH_ACTIVATION_NATS_URL") {
			aidash_integrations::nats::connection::validate_address(
				value.to_str().unwrap_or_default(),
			)
			.map_err(|error| {
				ValidationError::Constraint(format!("AIDASH_ACTIVATION_NATS_URL: {error}"))
			})?;
		}
		Ok(())
	}
}

impl DeploymentSettings {
	pub fn hosted_origins(&self) -> crate::Result<aidash_domain::keyless::PermittedOrigins> {
		Ok(
			aidash_domain::keyless::PermittedOrigins::parse(&self.hosted_model_origins)
				.map_err(aidash_application::Error::from)?,
		)
	}
}

fn default_completion_attachment_files() -> u64 {
	aidash_domain::capacity::DEFAULT_COMPLETION_ATTACHMENT_FILES
}

fn default_completion_attachment_bytes() -> u64 {
	aidash_domain::capacity::DEFAULT_COMPLETION_ATTACHMENT_BYTES
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::json;

	fn raw_settings(extra: serde_json::Value) -> serde_json::Value {
		let mut value = json!({
			"id": "aidash://test", "endpoint": "http://localhost"
		});
		value
			.as_object_mut()
			.unwrap()
			.extend(extra.as_object().unwrap().clone());
		value
	}

	fn settings(extra: serde_json::Value) -> DeploymentSettings {
		serde_json::from_value(raw_settings(extra)).unwrap()
	}

	fn check(settings: &DeploymentSettings) -> ValidationResult {
		SettingsValidation::validate(settings, &Profile::parse("local"))
	}

	fn problem(extra: serde_json::Value) -> String {
		check(&settings(extra)).unwrap_err().to_string()
	}

	#[test]
	fn scratch_ceilings_and_tenant_host_policies_are_validated() {
		let defaults = settings(json!({}));
		check(&defaults).unwrap();
		assert!(defaults.scratch_all_hosts_allowed);
		assert!(defaults.scratch_tenant_hosts.is_empty());
		assert!(!settings(json!({"scratch_all_hosts_allowed": false})).scratch_all_hosts_allowed);
		// No upper bound: a Deployment may give a Scratch Space more than 1 TiB (#1168).
		check(&settings(json!({"scratch_capacity_bytes": 10_u64 << 40}))).unwrap();
		assert!(check(&settings(json!({"scratch_capacity_bytes": 0}))).is_err());
		assert_eq!(defaults.scratch_capacity_bytes, None);
		assert!(check(&settings(json!({"scratch_cpu_millis": 1000}))).is_err());
		check(&settings(json!({"scratch_daily_sent_bytes": 1}))).unwrap();
		assert!(check(&settings(json!({"scratch_daily_sent_bytes": 0}))).is_err());
		check(&settings(json!({"scratch_daily_received_bytes": 1}))).unwrap();
		assert!(check(&settings(json!({"scratch_daily_received_bytes": 0}))).is_err());
		assert!(
			check(&settings(
				json!({"scratch_tenant_hosts": {"example": ["*", "example.com"]}})
			))
			.is_err()
		);
		assert!(
			check(&settings(
				json!({"scratch_tenant_hosts": {"example": ["*.example.com"]}})
			))
			.is_err()
		);
		check(&settings(
			json!({"scratch_tenant_hosts": {"example": ["*"]}}),
		))
		.unwrap();
	}

	#[test]
	fn deployment_defaults_and_invalid_startup_settings() {
		let defaults = settings(json!({}));
		check(&defaults).unwrap();
		assert_eq!(defaults.lease_seconds, 30);
		assert_eq!(defaults.worker_count, 64);
		for invalid in [
			json!({"id": "wrong://node"}),
			json!({"endpoint": "file:///etc/passwd"}),
			json!({"lease_seconds": 2}),
			json!({"worker_count": 65}),
			json!({"nats_url": "file:///tmp/nats"}),
		] {
			assert!(check(&settings(invalid.clone())).is_err(), "{invalid}");
		}
		let invalid = raw_settings(json!({"probe_listen": "not-an-address"}));
		assert!(serde_json::from_value::<DeploymentSettings>(invalid).is_err());
	}

	#[test]
	fn capacity_settings_default_and_stay_inside_their_resources() {
		let capacity = settings(json!({})).capacity().unwrap();
		assert_eq!(capacity.search_seconds, 5);
		assert_eq!(capacity.object_storage_full_percent, 90);
		check(&settings(json!({"file_search_seconds": 20}))).unwrap();
		assert!(check(&settings(json!({"file_search_seconds": 21}))).is_err());
		assert!(check(&settings(json!({"file_search_seconds": 0}))).is_err());
		check(&settings(json!({"object_storage_full_percent": 100}))).unwrap();
		assert!(check(&settings(json!({"object_storage_full_percent": 0}))).is_err());
		assert!(check(&settings(json!({"object_storage_full_percent": 101}))).is_err());
	}

	#[test]
	fn federation_is_on_and_there_is_no_key_unless_the_settings_say_otherwise() {
		let defaults = settings(json!({}));
		assert!(defaults.federation);
		assert!(defaults.key.is_none());
		check(&defaults).unwrap();
		assert!(!settings(json!({"federation": false})).federation);
	}

	#[test]
	fn a_key_names_exactly_one_of_a_file_and_a_kms_version() {
		let file = settings(json!({"key": {"file": "keys/deployment.pem"}}));
		check(&file).unwrap();
		assert_eq!(
			file.key.as_ref().unwrap().source().unwrap(),
			DeploymentKeySource::File("keys/deployment.pem")
		);
		let kms = settings(json!({"key": {"kms": "projects/p/cryptoKeyVersions/1"}}));
		check(&kms).unwrap();
		assert_eq!(
			kms.key.as_ref().unwrap().source().unwrap(),
			DeploymentKeySource::Kms("projects/p/cryptoKeyVersions/1")
		);
		assert!(problem(json!({"key": {"file": "a", "kms": "b"}})).contains("both file and kms"));
		assert!(problem(json!({"key": {}})).contains("must name a file or a kms"));
		assert!(problem(json!({"key": {"file": "  "}})).contains("must not be blank"));
	}

	#[test]
	fn task_pod_storage_policy_validates_defaults_bounds_and_small_ceilings() {
		let defaults = settings(json!({}));
		check(&defaults).unwrap();
		let effective = defaults
			.task_pods
			.describe(&aidash_domain::scratch::execution_pod::PodCapacityOverride::default());
		assert_eq!(effective.capacity.storage_bytes, 20 << 30);
		assert_eq!(effective.start_storage_bytes, 2 << 30);
		assert_eq!(effective.floor_storage_bytes, 1 << 30);
		assert!(effective.adaptive_storage);

		let disabled_by_bound = settings(json!({
			"task_pods": {
				"maximum": { "adaptive_storage": false }
			}
		}));
		check(&disabled_by_bound).unwrap();
		assert!(
			!disabled_by_bound
				.task_pods
				.describe(&Default::default())
				.adaptive_storage
		);

		let small_ceiling = settings(json!({
			"task_pods": {
				"defaults": { "storage_bytes": 512_u64 << 20 }
			}
		}));
		check(&small_ceiling).unwrap();
		let small_effective = small_ceiling.task_pods.describe(&Default::default());
		assert_eq!(small_effective.start_storage_bytes, 512 << 20);
		assert_eq!(small_effective.floor_storage_bytes, 512 << 20);

		assert!(
			check(&settings(json!({
				"task_pods": {
					"defaults": { "adaptive_storage": true },
					"maximum": { "adaptive_storage": false }
				}
			})))
			.is_err()
		);
		assert!(
			check(&settings(json!({
				"task_pods": {
					"defaults": {
						"storage_bytes": 4_u64 << 30,
						"start_storage_bytes": 5_u64 << 30
					}
				}
			})))
			.is_err()
		);
	}
}
