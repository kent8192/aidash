// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! The Enterprise build's server. It composes the Community server library
//! and runs only the Cloud and Dedicated Offerings.

// The views that hold a database owner across an await nest futures deeply.
// The Community server library raises the limit for the same reason.
#![recursion_limit = "256"]

use aidash_application::federation::key::DeploymentKey;
use aidash_domain::offering::Offering;
use aidash_gcp::capability::{MetadataTokenSource, deployment_key::KmsDeploymentKey};
use aidash_server::authorization::sign_in::SignInProvider;
use aidash_server::bootstrap::build::{Build, Extension, ProvidedStore};
use aidash_server::database::classification::Table;
use std::sync::Arc;

pub mod billing;
pub mod classification;
pub mod gcip;
pub mod provider_credentials;

pub const BUILD: Build = Build {
	name: "Enterprise",
	offerings: &[Offering::Cloud, Offering::Dedicated],
	manifest_dir: env!("CARGO_MANIFEST_DIR"),
	package: env!("CARGO_PKG_NAME"),
	apps: &["gcip", "billing"],
	migrations: &["../enterprise/server/migrations"],
	extension: &Adapters,
};

/// The Google Cloud adapters of Cloud and Dedicated.
#[derive(Debug)]
pub struct Adapters;

#[async_trait::async_trait]
impl Extension for Adapters {
	async fn sign_workload_digest(
		&self,
		version: &str,
		digest: &[u8; 32],
	) -> aidash_server::Result<Vec<u8>> {
		use aidash_gcp::capability::KmsTokenSigner;
		let unavailable =
			|_| aidash_server::Error::Unavailable("Workload root KMS signer unavailable".into());
		let tokens = MetadataTokenSource::new().map_err(unavailable)?;
		KmsTokenSigner::new(version.to_owned(), Arc::new(tokens))
			.map_err(unavailable)?
			.sign_workload_digest(digest)
			.await
			.map_err(unavailable)
	}

	fn settings(
		&self,
		builder: reinhardt::conf::settings::builder::SettingsBuilder,
	) -> reinhardt::conf::settings::builder::SettingsBuilder {
		builder
			.add_source(gcip::ManagedGcipSource::from_env())
			.add_source(
				reinhardt::conf::settings::sources::DefaultSource::new()
					.with_value("billing", billing::settings::sandbox_defaults()),
			)
	}

	/// `[dashboard.gcip]`, which only this build reads, from the same sources
	/// as every other setting, including the managed one above.
	fn sign_in(&self) -> aidash_server::Result<Option<Arc<dyn SignInProvider>>> {
		let invalid = |error: reinhardt::conf::settings::builder::BuildError| {
			aidash_server::Error::Invalid(error.to_string())
		};
		let settings = aidash_server::config::settings::get_scoped_settings().map_err(invalid)?;
		settings
			.optional_path::<serde_json::Value>(&["dashboard", "gcip"])
			.map_err(invalid)?
			.map(
				|value| Ok(Arc::new(gcip::Gcip::from_settings(&value)?) as Arc<dyn SignInProvider>),
			)
			.transpose()
	}

	fn owns_issuer(&self, issuer: &str) -> bool {
		aidash_gcp::gcip::is_issuer(issuer)
	}

	/// `enterprise/server/routes.json` lists the routes per Offering: sign-in
	/// and the usage report serve both, Billing Accounts only Cloud.
	fn routes(&self, offering: Offering) -> Option<reinhardt::UnifiedRouter> {
		let router = reinhardt::UnifiedRouter::new()
			.mount_unified("/", gcip::routes())
			.mount_unified("/", billing::views::usage_routes());
		Some(match offering {
			Offering::Cloud => router.mount_unified("/", billing::views::account_routes()),
			Offering::Dedicated | Offering::SelfHosted => router,
		})
	}

	fn install(&self, store: &mut aidash_server::store::Store) -> aidash_server::Result<()> {
		billing::install(store, aidash_server::bootstrap::build::offering())
	}

	fn tier_limits(
		&self,
		store: &aidash_server::store::Store,
	) -> aidash_server::Result<Arc<dyn aidash_application::ports::nodes::TierLimits>> {
		billing::tier_limits(store, aidash_server::bootstrap::build::offering())
	}

	fn services(
		&self,
		federation: &aidash_server::federation::Federation,
		stopping: tokio::sync::watch::Receiver<bool>,
	) -> Vec<(&'static str, aidash_server::bootstrap::build::Service)> {
		let store = federation.store.clone();
		let Ok(billing) = billing::billing(federation) else {
			return Vec::new();
		};
		vec![(
			"billing.meter",
			Box::pin(aidash_server::database::run_service(
				"billing.meter",
				move |outside| {
					let (store, billing, stopping) =
						(store.clone(), billing.clone(), stopping.clone());
					Box::pin(async move {
						billing::meter::maintain(outside, store, billing, stopping).await
					})
				},
			)),
		)]
	}

	fn tables(&self) -> &'static [Table] {
		classification::TABLES
	}

	fn provider_credential_store(
		&self,
		store: &serde_json::Map<String, serde_json::Value>,
		broker: Option<&serde_json::Value>,
	) -> aidash_server::Result<ProvidedStore> {
		provider_credentials::store(store, broker)
	}

	fn tenant_secret_calls(
		&self,
		broker: Option<&serde_json::Value>,
		tenant_secret_broker: Option<&serde_json::Value>,
		worker: bool,
	) -> aidash_server::Result<Option<Arc<dyn aidash_application::tenant_secrets::SecretCalls>>> {
		provider_credentials::secret_calls(broker, tenant_secret_broker, worker)
	}

	fn connection_calls(
		&self,
		broker: Option<&serde_json::Value>,
		tenant_secret_broker: Option<&serde_json::Value>,
		worker: bool,
	) -> aidash_server::Result<Option<Arc<dyn aidash_application::connection_calls::ConnectionCalls>>>
	{
		provider_credentials::connection_calls(broker, tenant_secret_broker, worker)
	}

	fn managed_webhook_secrets(
		&self,
		store: &serde_json::Map<String, serde_json::Value>,
		tenant_secret_broker: Option<&serde_json::Value>,
	) -> aidash_server::Result<Option<Arc<dyn aidash_application::duties::ManagedWebhookSecrets>>>
	{
		provider_credentials::managed_webhook_secrets(store, tenant_secret_broker)
	}

	/// `[deployment.key] kms`: an Ed25519 key version in Cloud KMS, whose
	/// public key is fetched once for each immutable version the sender selects.
	async fn deployment_key(&self, kms: &str) -> aidash_server::Result<Arc<dyn DeploymentKey>> {
		let unavailable = || {
			aidash_server::Error::Invalid(
				"the Deployment Key in Cloud KMS is unavailable; check its key version, that its algorithm is EC_SIGN_ED25519, and the server's service account"
					.into(),
			)
		};
		let tokens = Arc::new(MetadataTokenSource::new().map_err(|_| unavailable())?);
		let key = KmsDeploymentKey::new(kms.to_owned(), tokens)
			.await
			.map_err(|_| unavailable())?;
		Ok(Arc::new(key))
	}
}
