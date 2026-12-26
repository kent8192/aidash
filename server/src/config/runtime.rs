use crate::{Error, Result};
use reinhardt::conf::settings::{fragment::SettingsValidation, profile::Profile};
use std::env;

#[derive(Clone)]
pub struct Config {
	pub smtp: Option<crate::apps::operations::serializers::deployment::SmtpSettings>,
	pub scratch_policy: ScratchOperatorPolicy,
	pub egress_prices: aidash_domain::egress::price::EgressPrices,
	pub deployment: aidash_domain::nodes::DeploymentId,
	pub endpoint: String,
	pub database_url: String,
	pub database_auth_mode: aidash_domain::workload::DatabaseAuthMode,
	pub expected_database_role: Option<String>,
	pub nats_url: String,
	pub web_dir: String,
	pub lease_seconds: i32,
	pub tenancy: aidash_domain::identity::tenancy::TenancyRules,
	pub credential_max_seconds: i64,
	/// `[deployment] federation`: whether this Deployment federates with other
	/// Deployments. Exchange between Nodes of this Deployment never depends on it.
	pub federation: bool,
	/// The Deployment Key `[deployment.key]` names. `bootstrap::initialize`
	/// loads it, not `from_settings`, because a Cloud KMS key is fetched over the
	/// network. Without one this Deployment cannot federate with others.
	pub deployment_key:
		Option<std::sync::Arc<dyn aidash_application::federation::key::DeploymentKey>>,
	/// `[demo_data] enabled`: this Deployment may load Demo data and fulfil its
	/// Demo Reservations at sign-in.
	pub demo_data: bool,
	pub oidc: Option<OidcConfig>,
	pub marketplace: crate::config::marketplace::MarketplaceSettings,
	pub common_auth: Option<std::sync::Arc<aidash_integrations::authentication::Client>>,
	pub common_issuers: Option<crate::apps::identity::serializers::settings::CommonAuthSettings>,
	/// A sign-in that the build adds, from settings only that build reads.
	pub sign_in:
		Option<std::sync::Arc<dyn crate::apps::identity::services::sign_in::SignInProvider>>,
	/// The Tier's limits on a Tenant, which the Enterprise build supplies.
	pub tier_limits: std::sync::Arc<dyn aidash_application::ports::nodes::TierLimits>,
	/// `[preview]`: `None` when this Deployment offers no Previews.
	pub preview: Option<crate::apps::execution::serializers::preview::PreviewConfig>,
	/// The dashboard origin a ticket's `frame-ancestors` names when the request
	/// carries none.
	pub dashboard_origin: String,
	/// The key, derived from `core.secret_key`, from which a coordinator
	/// derives each atomic transaction's seed (ADR 0151). Deriving rather than
	/// drawing the seed lets a resubmission after a crash seal the manifest as
	/// the preflights it already sent did.
	pub transaction_seed_key: [u8; 32],
	/// `[deployment] upload_expiry_seconds`: how long an unfinished upload is
	/// kept after its last part (ADR 0168). It counts against Tenant storage
	/// until it is removed.
	pub upload_expiry_seconds: u64,
}

/// The transaction seed key for `secret_key`.
pub fn transaction_seed_key(secret_key: &str) -> Result<[u8; 32]> {
	use hmac::{Hmac, Mac};
	let mut mac = Hmac::<sha2::Sha256>::new_from_slice(secret_key.as_bytes())
		.map_err(|_| Error::Invalid("invalid core.secret_key".into()))?;
	mac.update(b"aidash/transaction-seed-key/1");
	Ok(mac.finalize().into_bytes().into())
}

#[derive(Clone, Default)]
pub struct ScratchOperatorPolicy {
	pub ceilings: aidash_domain::scratch::ScratchCeilings,
	pub docker_tenants: std::collections::BTreeSet<String>,
	pub tenant_hosts: std::collections::BTreeMap<String, Vec<String>>,
	pub tenant_images: std::collections::BTreeMap<String, Vec<String>>,
	pub task_pods: aidash_domain::scratch::execution_pod::PodCapacityPolicy,
}
pub use crate::apps::identity::serializers::settings::{OidcConfig, SessionConfig};

pub const PROTOCOL_VERSION: &str = aidash_domain::federation::protocol::CURRENT;

impl Config {
	pub fn dashboard_session(&self) -> Option<SessionConfig<'_>> {
		self.sign_in
			.as_ref()
			.map(|sign_in| sign_in.session())
			.or_else(|| self.oidc.as_ref().map(Into::into))
	}
	pub fn dashboard_policy(
		&self,
	) -> Option<aidash_application::ports::authorization::dashboard::AccountPolicy> {
		use aidash_application::ports::authorization::dashboard::{AccountPolicy, Issuer};
		if let (Some(authority), Some(issuers)) = (&self.common_auth, &self.common_issuers) {
			return Some(AccountPolicy {
				authority: Some(authority.clone()),
				issuers: std::sync::Arc::new(issuers.clone()),
				personal_tenants: self.tenancy.personal_tenants,
				demo_data: self.demo_data,
			});
		}
		self.sign_in
			.as_ref()
			.map(|sign_in| AccountPolicy {
				authority: None,
				issuers: sign_in.issuers(),
				personal_tenants: self.tenancy.personal_tenants,
				demo_data: self.demo_data,
			})
			.or_else(|| {
				self.oidc.as_ref().map(|oidc| AccountPolicy {
					authority: None,
					issuers: std::sync::Arc::new(Issuer(oidc.issuer.clone())),
					personal_tenants: self.tenancy.personal_tenants,
					demo_data: self.demo_data,
				})
			})
	}

	pub fn from_settings(settings: &super::settings::ProjectSettings) -> Result<Self> {
		settings
			.deployment
			.validate(&Profile::parse("local"))
			.map_err(|error| Error::Invalid(error.to_string()))?;
		settings
			.dashboard
			.validate(&Profile::parse("local"))
			.map_err(|error| Error::Invalid(error.to_string()))?;
		settings
			.tenancy
			.validate(&Profile::parse("local"))
			.map_err(|error| Error::Invalid(error.to_string()))?;
		settings
			.workload
			.validate(&Profile::parse("local"))
			.map_err(|error| Error::Invalid(error.to_string()))?;
		let database = settings
			.core
			.databases
			.get("default")
			.ok_or_else(|| Error::Invalid("core.databases.default is required".into()))?;
		if !matches!(
			database.engine.as_str(),
			"postgresql" | "postgres" | "reinhardt.db.backends.postgresql"
		) {
			return Err(Error::Invalid("Aidash requires PostgreSQL".into()));
		}
		let extension = crate::bootstrap::build::current().extension;
		let common = settings.dashboard.common_auth.as_ref();
		if common.is_some()
			&& settings.deployment.offering != aidash_domain::offering::Offering::Cloud
		{
			return Err(Error::Invalid(
				"dashboard.common_auth is restricted to Cloud".into(),
			));
		}
		let sign_in = extension.sign_in()?;
		if common.is_some() && sign_in.is_some() {
			return Err(Error::Invalid(
				"dashboard.common_auth cannot be combined with the build's own sign-in".into(),
			));
		}
		let common_auth = common
			.map(|common| {
				let oidc = settings.dashboard.oidc.as_ref().ok_or_else(|| {
					Error::Invalid("dashboard.common_auth requires dashboard.oidc".into())
				})?;
				common.client(&oidc.client_id).map(std::sync::Arc::new)
			})
			.transpose()?;
		if sign_in.is_some() && settings.dashboard.oidc.is_some() {
			return Err(Error::Invalid(
				"dashboard.oidc cannot be combined with the build's own sign-in".into(),
			));
		}
		let dashboard_origin = settings
			.dashboard
			.oidc
			.as_ref()
			.map(|oidc| oidc.public_origin.clone())
			.unwrap_or_else(|| settings.deployment.endpoint.clone());
		let dashboard_origin = reqwest::Url::parse(&dashboard_origin)
			.map(|url| url.origin().ascii_serialization())
			.map_err(|_| Error::Invalid("the dashboard origin is not an HTTP(S) URL".into()))?;
		let preview = settings.preview.configured(&dashboard_origin)?;
		let node = &settings.deployment;
		node.task_pods.validate()?;
		let web_dir = settings.core.base_dir.join(&node.web_dir);
		Ok(Self {
			smtp: node.smtp.clone(),
			egress_prices: aidash_domain::egress::price::EgressPrices {
				sent: node.egress_sent_nanocredits_per_gib,
				received: node.egress_received_nanocredits_per_gib,
			},
			scratch_policy: ScratchOperatorPolicy {
				ceilings: aidash_domain::scratch::ScratchCeilings {
					capacity_bytes: node.scratch_capacity_bytes,
					cpu_millis: node.scratch_cpu_millis,
					memory_bytes: node.scratch_memory_bytes,
					daily_sent_bytes: node.scratch_daily_sent_bytes,
					daily_received_bytes: node.scratch_daily_received_bytes,
					shared_pod_refusal: if node.scratch_shared_pods_allowed {
						aidash_domain::scratch::SharedPodRefusal::IsolationUnverified
					} else {
						aidash_domain::scratch::SharedPodRefusal::DeploymentDisabled
					},
					docker_allowed: node.scratch_docker_allowed,
					all_hosts_allowed: node.scratch_all_hosts_allowed,
				},
				docker_tenants: node.scratch_docker_tenants.iter().cloned().collect(),
				tenant_hosts: node.scratch_tenant_hosts.clone(),
				tenant_images: node.scratch_tenant_images.clone(),
				task_pods: node.task_pods.clone(),
			},
			deployment: aidash_domain::nodes::DeploymentId::parse(&node.id)?,
			endpoint: node.endpoint.clone(),
			database_url: database.to_url(),
			database_auth_mode: settings.workload.database_auth_mode,
			expected_database_role: (!settings.workload.expected_database_role.trim().is_empty())
				.then(|| settings.workload.expected_database_role.trim().to_owned()),
			nats_url: node.nats_url.clone(),
			web_dir: web_dir.to_string_lossy().into_owned(),
			lease_seconds: node.lease_seconds,
			tenancy: settings.tenancy.rules(settings.deployment.offering),
			credential_max_seconds: i64::from(settings.tenancy.credential_max_days) * 24 * 60 * 60,
			federation: node.federation,
			deployment_key: None,
			demo_data: settings.demo_data.enabled,
			marketplace: settings.marketplace.configured(&settings.core.base_dir)?,
			common_auth,
			common_issuers: common.cloned(),
			sign_in,
			tier_limits: std::sync::Arc::new(aidash_application::ports::nodes::NoTierLimits),
			oidc: settings
				.dashboard
				.oidc
				.as_ref()
				.map(OidcConfig::normalized)
				.transpose()?,
			preview,
			dashboard_origin,
			transaction_seed_key: transaction_seed_key(&settings.core.secret_key)?,
			upload_expiry_seconds: node.upload_expiry_seconds,
		})
	}
	/// What `/.well-known/aidash` publishes: this Deployment and its public key,
	/// never its Nodes.
	pub fn deployment_identity(&self) -> DeploymentIdentity {
		DeploymentIdentity {
			id: self.deployment.to_string(),
			endpoint: self.endpoint.clone(),
			protocol_version: PROTOCOL_VERSION.into(),
			key_rollover: None,
			key: self
				.deployment_key
				.as_ref()
				.map(|key| DeploymentKeyIdentity {
					id: key.key_id().to_string(),
					public_key_pem: key.public_key_pem().to_owned(),
				}),
		}
	}
}

pub fn validate_endpoint(value: &str) -> Result<()> {
	aidash_domain::configuration::validate_endpoint(value).map_err(Into::into)
}

pub fn validate_secret_reference(value: &str) -> Result<()> {
	aidash_domain::configuration::validate_secret_reference(value).map_err(Into::into)
}
pub fn secret(name: &str) -> Result<String> {
	validate_secret_reference(name)?;
	env::var(name)
		.map_err(|_| Error::Invalid(format!("credential reference {name} is not configured")))
}

pub use crate::apps::federation::peer::serializers::identity::{
	DeploymentIdentity, DeploymentKeyIdentity,
};

#[cfg(test)]
#[path = "../apps/execution/tests/config_runtime.rs"]
mod tests;
